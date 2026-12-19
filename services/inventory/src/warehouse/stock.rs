use super::{Reject, store};
use crate::values::count_unit;
use crate::{legacy_stock, netting::Item, stock_admission, stock_identity::CatalogStock};
use futures_util::FutureExt;
use mongodb::{
    ClientSession, Database,
    bson::{DateTime, Document, doc},
    error::{Error, Result},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) const SCHEMA: i32 = 1;

pub(super) fn located_pieces(row: &Document) -> Result<i32> {
    Ok(Balance::read(row, true)?.count_state()?.physical)
}

#[derive(Clone, Copy)]
struct Balance {
    available: i32,
    physical: Option<i32>,
    stock_revision: Option<i32>,
}

impl Balance {
    fn read(row: &Document, located: bool) -> Result<Self> {
        let invalid = || Error::custom("Unsupported or inconsistent stock balance");
        let available = legacy_stock::available(row).map_err(|_| invalid())?;
        let physical = row
            .get("onHand")
            .map(|value| {
                value
                    .as_i32()
                    .filter(|n| *n >= available)
                    .ok_or_else(invalid)
            })
            .transpose()?;
        if located && (row.get_i32("schemaVersion") != Ok(SCHEMA) || physical.is_none()) {
            return Err(invalid());
        }
        let stock_revision = located
            .then(|| match row.get("stockRevision") {
                None => Ok(0), // Historical located balances have not been revised by this binary.
                Some(revision) => revision.as_i32().filter(|n| *n > 0).ok_or_else(invalid),
            })
            .transpose()?;
        Ok(Self {
            available,
            physical,
            stock_revision,
        })
    }

    fn change(self, available_delta: i32, physical_delta: i32) -> Result<Balance> {
        let conflict = || Error::custom(Reject::Conflict);
        let available = self
            .available
            .checked_add(available_delta)
            .filter(|n| *n >= 0)
            .ok_or_else(conflict)?;
        let physical = self
            .physical
            .and_then(|n| n.checked_add(physical_delta))
            .filter(|n| *n >= available)
            .ok_or_else(conflict)?;
        Ok(Balance {
            available,
            physical: Some(physical),
            stock_revision: self.stock_revision,
        })
    }

    fn count_state(&self) -> Result<CountState> {
        let physical = self
            .physical
            .ok_or_else(|| Error::custom("Missing physical stock for count"))?;
        let stock_revision = self
            .stock_revision
            .ok_or_else(|| Error::custom("Missing located stock revision"))?;
        Ok(CountState {
            physical,
            reserved: physical - self.available,
            stock_revision,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CountSnapshot {
    pub warehouse_revision: i32,
    pub stock_revision: i32,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CountState {
    pub physical: i32,
    pub reserved: i32,
    pub stock_revision: i32,
}

pub(super) async fn count_state(
    db: &Database,
    session: &mut ClientSession,
    position: &Document,
) -> Result<Option<CountState>> {
    store::balances(db)
        .find_one(doc! {"_id": position})
        .session(session)
        .await?
        .map(|row| Balance::read(&row, true)?.count_state())
        .transpose()
}

pub(super) fn stock_key(scope: Scope, warehouse: Uuid, item: &Item) -> CatalogStock<'_> {
    CatalogStock {
        tenant: scope.tenant,
        organization: scope.organization,
        warehouse,
        sku: &item.sku,
        revision: item.revision.as_deref(),
    }
}

#[derive(Serialize)]
pub(super) struct Observation {
    warehouse_id: Uuid,
    location_id: Option<Uuid>,
    #[serde(flatten)]
    item: Item,
    unit: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    count_snapshot: Option<CountSnapshot>,
    total: Option<Quantities>,
    buckets: Vec<Bucket>,
}

#[derive(Serialize)]
struct Bucket {
    location_id: Option<Uuid>,
    #[serde(flatten)]
    quantities: Quantities,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Quantities {
    physical: Option<String>,
    reserved: Option<String>,
    available: String,
}

impl Quantities {
    fn new(available: i64, physical: Option<i64>) -> Self {
        Self {
            physical: physical.map(|quantity| quantity.to_string()),
            reserved: physical.map(|quantity| (quantity - available).to_string()),
            available: available.to_string(),
        }
    }

    pub(super) fn from_row(row: &Document, located: bool) -> Result<Self> {
        let balance = Balance::read(row, located)?;
        Ok(Self::new(
            i64::from(balance.available),
            balance.physical.map(i64::from),
        ))
    }

    pub(super) fn located(physical: i32, reserved: i32) -> Self {
        Self::new(i64::from(physical - reserved), Some(i64::from(physical)))
    }
}

pub(super) async fn observe(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    item: Item,
    location: Option<Uuid>,
) -> Result<Observation> {
    let mut session = db.client().start_session().snapshot(true).await?;
    let layout = store::snapshot(db, &store::key(scope, warehouse), &mut session).await?;
    let stock = stock_key(scope, warehouse, &item);
    let lookup = match (location, &layout) {
        (Some(id), Some(layout)) => {
            layout.location(id).map_err(Error::custom)?;
            vec![stock.located_balance_id(id)]
        }
        (Some(_), None) => return Err(Error::custom(Reject::Missing)),
        (None, _) => std::iter::once(stock.balance_id())
            .chain(layout.iter().flat_map(|layout| {
                layout
                    .locations
                    .iter()
                    .map(|loc| stock.located_balance_id(loc.id))
            }))
            .collect(),
    };
    let balances = store::balances(db);
    let mut cursor = balances
        .find(doc! {"_id": {"$in": lookup}})
        .session(&mut session)
        .await?;
    let mut by_location = BTreeMap::new();
    while let Some(row) = cursor.next(&mut session).await {
        let row = row?;
        let key = row.get_document("_id").map_err(Error::custom)?;
        let location = key
            .get("locationId")
            .map(|value| {
                value
                    .as_str()
                    .and_then(|id| Uuid::parse_str(id).ok())
                    .ok_or_else(|| Error::custom("Invalid stock location"))
            })
            .transpose()?;
        by_location.insert(location, Balance::read(&row, location.is_some())?);
    }
    if layout.is_none() && by_location.is_empty() {
        return Err(Error::custom(Reject::Missing));
    }
    let count_snapshot = location.and_then(|id| {
        let layout = layout.as_ref()?;
        let bin = layout.location(id).ok()?;
        let stock_revision = by_location.get(&location)?.stock_revision?;
        (layout.warehouse.active && bin.active).then_some(CountSnapshot {
            warehouse_revision: layout.warehouse.revision,
            stock_revision,
        })
    });
    let mut available = 0_i64;
    let mut physical = Some(0_i64);
    let buckets: Vec<_> = by_location
        .into_iter()
        .map(|(location_id, balance)| {
            available += i64::from(balance.available);
            physical = physical
                .zip(balance.physical)
                .map(|(sum, n)| sum + i64::from(n));
            Bucket {
                location_id,
                quantities: Quantities::new(
                    i64::from(balance.available),
                    balance.physical.map(i64::from),
                ),
            }
        })
        .collect();
    Ok(Observation {
        warehouse_id: warehouse,
        location_id: location,
        item,
        unit: count_unit(),
        count_snapshot,
        total: (!buckets.is_empty()).then(|| Quantities::new(available, physical)),
        buckets,
    })
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Direction {
    PutAway,
    ReturnToPool,
}

pub(super) struct Placement {
    pub movement_id: Uuid,
    pub location_id: Uuid,
    pub expected_revision: i32,
    pub item: Item,
    pub direction: Direction,
    pub quantity: i32,
}

#[derive(Serialize)]
pub(super) struct Posted {
    pub movement_id: Uuid,
}

pub(super) async fn place(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    command: Placement,
) -> Result<(Posted, bool)> {
    let id = command.movement_id;
    let created = stock_admission::transaction(
        db,
        (db, scope, warehouse, command),
        |session, (db, scope, warehouse, command)| {
            place_once(db, session, *scope, *warehouse, command).boxed()
        },
    )
    .await?;
    Ok((Posted { movement_id: id }, created))
}

async fn place_once(
    db: &Database,
    session: &mut ClientSession,
    scope: Scope,
    warehouse: Uuid,
    command: &Placement,
) -> Result<bool> {
    let key = store::key(scope, warehouse);
    let movement_id = store::movement_key(&key, store::PLACEMENT, command.movement_id);
    let stock = stock_key(scope, warehouse, &command.item);
    let pool = stock.balance_id();
    let located = stock.located_balance_id(command.location_id);
    let (source, destination) = match command.direction {
        Direction::PutAway => (&pool, &located),
        Direction::ReturnToPool => (&located, &pool),
    };
    let intent = doc! {
        "source": source, "destination": destination, "quantity": command.quantity,
        "warehouseRevision": command.expected_revision, "actor": scope.actor.to_string(),
    };
    let ledger = store::ledger(db);
    if let Some(row) = ledger
        .find_one(doc! {"_id": &movement_id})
        .session(&mut *session)
        .await?
    {
        if row.get_i32("schemaVersion") == Ok(SCHEMA) && row.get_document("intent") == Ok(&intent) {
            return Ok(false);
        }
        return Err(Error::custom(Reject::Conflict));
    }
    let layout = store::load_for_update(db, &key, session).await?;
    store::reject_reused_movement_id(&ledger, session, &key, command.movement_id).await?;
    let location = layout
        .location(command.location_id)
        .map_err(Error::custom)?;
    if !layout.warehouse.active
        || !location.active
        || layout.warehouse.revision != command.expected_revision
    {
        return Err(Error::custom(Reject::Conflict));
    }
    stock_admission::legacy(db, &pool, session).await?;
    let delta = match command.direction {
        Direction::PutAway => -command.quantity,
        Direction::ReturnToPool => command.quantity,
    };
    shift(db, session, &pool, false, delta).await?;
    shift(db, session, &located, true, -delta).await?;
    ledger.insert_one(doc! {
        "_id": movement_id, "intent": intent, "schemaVersion": SCHEMA, "createdAt": DateTime::now(),
    }).session(session).await?;
    Ok(true)
}

pub(super) struct Shift {
    before: Option<Balance>,
    after: Balance,
}

impl Shift {
    pub(super) fn located_states(self) -> Result<(Option<CountState>, CountState)> {
        let before = self
            .before
            .map(|balance| balance.count_state())
            .transpose()?;
        Ok((before, self.after.count_state()?))
    }
}

pub(super) async fn shift(
    db: &Database,
    session: &mut ClientSession,
    key: &Document,
    located: bool,
    delta: i32,
) -> Result<Shift> {
    change(db, session, key, located, delta, delta).await
}

// Callers hold the participating layout fences. Validate both stock revisions
// before changing either position; a missing position has no revisions yet.
pub(super) async fn move_free(
    db: &Database,
    session: &mut ClientSession,
    positions: [&Document; 2],
    quantity: i32,
    expected: Option<[i32; 2]>,
) -> Result<[Shift; 2]> {
    if let Some(expected) = expected {
        for (position, revision) in positions.into_iter().zip(expected) {
            let actual = count_state(db, session, position)
                .await?
                .map_or(0, |state| state.stock_revision);
            if actual != revision {
                return Err(Error::custom(Reject::Conflict));
            }
        }
    }
    let [source, destination] = positions;
    Ok([
        shift(db, session, source, true, -quantity).await?,
        shift(db, session, destination, true, quantity).await?,
    ])
}

async fn change(
    db: &Database,
    session: &mut ClientSession,
    key: &Document,
    located: bool,
    available_delta: i32,
    physical_delta: i32,
) -> Result<Shift> {
    let balances = store::balances(db);
    let selector = doc! {"_id": key};
    let current = balances
        .find_one(selector.clone())
        .session(&mut *session)
        .await?
        .map(|row| Balance::read(&row, located))
        .transpose()?;
    let updated = match current {
        Some(balance) => balance.change(available_delta, physical_delta)?,
        None if located
            && (0..=physical_delta).contains(&available_delta)
            && physical_delta > 0 =>
        {
            Balance {
                available: available_delta,
                physical: Some(physical_delta),
                stock_revision: Some(0),
            }
        }
        None => return Err(Error::custom(Reject::Conflict)),
    };
    let after = write_balance(&balances, session, selector, updated, located).await?;
    Ok(Shift {
        before: current,
        after,
    })
}

// Located writers take the warehouse fence before changing any bucket.
pub(super) async fn hold(
    db: &Database,
    session: &mut ClientSession,
    key: &Document,
    requested: i32,
) -> Result<i32> {
    let balances = store::balances(db);
    let selector = doc! {"_id": key};
    let Some(row) = balances
        .find_one(selector.clone())
        .session(&mut *session)
        .await?
    else {
        return Ok(0);
    };
    let current = Balance::read(&row, true)?;
    let allocated = current.available.min(requested);
    if allocated > 0 {
        let updated = current.change(-allocated, 0)?;
        write_balance(&balances, session, selector, updated, false).await?;
    }
    Ok(allocated)
}

pub(super) async fn settle_hold(
    db: &Database,
    session: &mut ClientSession,
    key: &Document,
    available_delta: i32,
    physical_delta: i32,
) -> Result<()> {
    let balances = store::balances(db);
    let selector = doc! {"_id": key};
    let row = balances
        .find_one(selector.clone())
        .session(&mut *session)
        .await?
        .ok_or_else(|| Error::custom("Missing allocated bin balance"))?;
    let updated = Balance::read(&row, true)?.change(available_delta, physical_delta)?;
    write_balance(&balances, session, selector, updated, false).await?;
    Ok(())
}

async fn write_balance(
    balances: &mongodb::Collection<Document>,
    session: &mut ClientSession,
    selector: Document,
    mut balance: Balance,
    upsert: bool,
) -> Result<Balance> {
    let physical = balance
        .physical
        .ok_or_else(|| Error::custom(Reject::Conflict))?;
    let mut counters = doc! {"available": balance.available, "onHand": physical};
    if let Some(revision) = balance.stock_revision {
        let next = revision
            .checked_add(1)
            .ok_or_else(|| Error::custom("Located stock revision exhausted"))?;
        counters.insert("stockRevision", next);
        balance.stock_revision = Some(next);
    }
    let result = balances
        .update_one(
            selector,
            doc! {
                "$set": counters, "$setOnInsert": {"schemaVersion": SCHEMA},
            },
        )
        .upsert(upsert)
        .session(session)
        .await?;
    if result.matched_count == 0 && result.upserted_id.is_none() {
        return Err(Error::custom(Reject::Conflict));
    }
    Ok(balance)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn located_movements_preserve_holds_and_cannot_take_held_stock() {
        let row = doc! {"available": 3, "onHand": 10, "schemaVersion": SCHEMA};
        let remaining = Balance::read(&row, true).unwrap().change(-3, -3).unwrap();
        assert_eq!((remaining.available, remaining.physical), (0, Some(7)));
        assert!(remaining.change(-1, -1).is_err());
        assert!(
            Balance::read(
                &doc! {"available": 3, "onHand": 2, "schemaVersion": SCHEMA},
                true
            )
            .is_err()
        );
        assert!(Balance::read(&doc! {"available": 3, "schemaVersion": SCHEMA}, true).is_err());
    }
}
