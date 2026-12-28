//! Explicit Inventory commitments against one located balance.
//! Allocation and settlement are immutable ledger facts. Only a settlement
//! referencing this allocation can release or consume its held quantity.
use super::{Reject, journal, stock, store};
use crate::values::{shown, unit_of};
use crate::{
    item::{self, Item},
    stock_admission,
};
use futures_util::FutureExt;
use mongodb::{
    ClientSession, Collection, Database,
    bson::{self, DateTime, Document, doc},
    error::{Error, Result},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(super) const ALLOCATION: &str = "located-allocation";
pub(super) const SETTLEMENT: &str = "located-allocation-settlement";

#[derive(Deserialize, Serialize)]
pub(super) struct Hold {
    pub location_id: Uuid,
    pub expected_revision: i32,
    pub item: Item,
    pub requested: i32,
    pub business_reference: String,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Action {
    Release,
    Consume,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Close {
    pub action: Action,
    pub reason: String,
}

#[derive(Serialize)]
pub(super) struct Allocation {
    reservation_id: Uuid,
    location_id: Uuid,
    #[serde(flatten, serialize_with = "item::with_unit")]
    item: Item,
    requested: String,
    allocated: String,
    shortage: String,
    business_reference: String,
    #[serde(flatten)]
    audit: Audit,
}

#[derive(Serialize)]
pub(super) struct Settlement {
    #[serde(flatten)]
    command: Close,
    quantity: String,
    physical_delta: String,
    #[serde(flatten)]
    audit: Audit,
}

#[derive(Serialize)]
pub(super) struct Reservation {
    allocation: Allocation,
    settlement: Option<Settlement>,
}

#[derive(Serialize)]
struct Audit {
    actor: String,
    recorded_at: String,
}

impl Audit {
    fn read(row: &Document) -> Result<Self> {
        Ok(Self {
            actor: row.get_str("actor").map_err(Error::custom)?.to_owned(),
            recorded_at: journal::timestamp(
                *row.get_datetime("createdAt").map_err(Error::custom)?,
            )?,
        })
    }
}

fn ledger_key(key: &Document, kind: &str, id: Uuid) -> Document {
    // Keep scoped point reads on _id without adding commitment history to
    // either of the existing v1 journal's warehouse index ranges.
    doc! {"warehouse": key, "kind": kind, "reservationId": id.to_string()}
}

fn record<T: Serialize>(key: Document, command: &T, scope: Scope) -> Result<Document> {
    Ok(doc! {
        "_id": key, "schemaVersion": stock::SCHEMA,
        "intent": bson::to_document(command).map_err(Error::custom)?,
        "actor": scope.actor.to_string(), "createdAt": DateTime::now(),
    })
}

async fn load(
    ledger: &Collection<Document>,
    session: &mut ClientSession,
    id: &Document,
) -> Result<Option<Document>> {
    let row = ledger.find_one(doc! {"_id": id}).session(session).await?;
    if row
        .as_ref()
        .is_some_and(|row| row.get_i32("schemaVersion") != Ok(stock::SCHEMA))
    {
        return Err(Error::custom("Unsupported located commitment"));
    }
    Ok(row)
}

fn intent<T: serde::de::DeserializeOwned>(row: &Document) -> Result<T> {
    let intent = row.get_document("intent").map_err(Error::custom)?;
    bson::from_document(intent.clone()).map_err(Error::custom)
}

fn verify_replay(saved: &Document, submitted: &Document) -> Result<()> {
    if saved.get("actor") == submitted.get("actor")
        && saved.get("intent") == submitted.get("intent")
    {
        Ok(())
    } else {
        Err(Error::custom(Reject::Conflict))
    }
}

fn held(row: &Document) -> Result<(Hold, i32)> {
    let command: Hold = intent(row)?;
    let allocated = row.get_i32("allocated").map_err(Error::custom)?;
    if command.requested <= 0 || !(0..=command.requested).contains(&allocated) {
        return Err(Error::custom("Invalid recorded allocation"));
    }
    Ok((command, allocated))
}

fn allocation(row: &Document, reservation_id: Uuid) -> Result<Allocation> {
    let (hold, allocated) = held(row)?;
    let text = |steps| shown(steps, &hold.item.unit);
    Ok(Allocation {
        reservation_id,
        location_id: hold.location_id,
        requested: text(hold.requested),
        allocated: text(allocated),
        shortage: text(hold.requested - allocated),
        item: hold.item,
        business_reference: hold.business_reference,
        audit: Audit::read(row)?,
    })
}

fn settlement(row: &Document) -> Result<Settlement> {
    let unit = unit_of(row.get_document("stock").map_err(Error::custom)?)?;
    let text = |field| {
        row.get_i32(field)
            .map(|steps| shown(steps, unit))
            .map_err(Error::custom)
    };
    Ok(Settlement {
        command: intent(row)?,
        quantity: text("quantity")?,
        physical_delta: text("physicalDelta")?,
        audit: Audit::read(row)?,
    })
}

pub(super) async fn reserve(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    id: Uuid,
    hold: Hold,
) -> Result<(Allocation, bool)> {
    stock_admission::transaction(db, (db, scope, warehouse, id, hold), |session, ctx| {
        reserve_once(session, ctx).boxed()
    })
    .await
}

async fn reserve_once(
    session: &mut ClientSession,
    (db, scope, warehouse, id, hold): &(&Database, Scope, Uuid, Uuid, Hold),
) -> Result<(Allocation, bool)> {
    let key = store::key(*scope, *warehouse);
    let layout = store::load_for_update(db, &key, session).await?;
    let ledger = store::ledger(db);
    let id_key = ledger_key(&key, ALLOCATION, *id);
    let mut row = record(id_key.clone(), hold, *scope)?;
    if let Some(saved) = load(&ledger, session, &id_key).await? {
        verify_replay(&saved, &row)?;
        return Ok((allocation(&saved, *id)?, false));
    }
    let location = layout.location(hold.location_id).map_err(Error::custom)?;
    if !layout.warehouse.active
        || !location.active
        || layout.warehouse.revision != hold.expected_revision
    {
        return Err(Error::custom(Reject::Conflict));
    }
    let pool = stock::stock_key(*scope, *warehouse, &hold.item).balance_id();
    let (allocated, held) =
        stock::hold(db, session, &pool, hold.location_id, hold.requested).await?;
    row.insert("allocated", allocated);
    row.insert("hold", held);
    let result = allocation(&row, *id)?;
    ledger.insert_one(row).session(session).await?;
    Ok((result, true))
}

pub(super) async fn get(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    id: Uuid,
) -> Result<Reservation> {
    let key = store::key(scope, warehouse);
    let mut session = db.client().start_session().snapshot(true).await?;
    let ledger = store::ledger(db);
    let row = load(&ledger, &mut session, &ledger_key(&key, ALLOCATION, id))
        .await?
        .ok_or_else(|| Error::custom(Reject::Missing))?;
    let closure = load(&ledger, &mut session, &ledger_key(&key, SETTLEMENT, id)).await?;
    Ok(Reservation {
        allocation: allocation(&row, id)?,
        settlement: closure.as_ref().map(settlement).transpose()?,
    })
}

pub(super) async fn close(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    id: Uuid,
    command: Close,
) -> Result<(Settlement, bool)> {
    stock_admission::transaction(db, (db, scope, warehouse, id, command), |session, ctx| {
        close_once(session, ctx).boxed()
    })
    .await
}

async fn close_once(
    session: &mut ClientSession,
    (db, scope, warehouse, id, command): &(&Database, Scope, Uuid, Uuid, Close),
) -> Result<(Settlement, bool)> {
    let key = store::key(*scope, *warehouse);
    store::load_for_update(db, &key, session).await?;
    let ledger = store::ledger(db);
    let id_key = ledger_key(&key, SETTLEMENT, *id);
    let mut row = record(id_key.clone(), command, *scope)?;
    if let Some(saved) = load(&ledger, session, &id_key).await? {
        verify_replay(&saved, &row)?;
        return Ok((settlement(&saved)?, false));
    }
    let original = load(&ledger, session, &ledger_key(&key, ALLOCATION, *id))
        .await?
        .ok_or_else(|| Error::custom(Reject::Missing))?;
    let (hold, quantity) = held(&original)?;
    let consume = command.action == Action::Consume;
    if consume && quantity == 0 {
        return Err(Error::custom(Reject::Conflict));
    }
    let physical_delta = if consume { -quantity } else { 0 };
    let stock = stock::stock_key(*scope, *warehouse, &hold.item);
    let bucket = stock.located_balance_id(hold.location_id);
    if quantity > 0 {
        // An allocation from before releases were recorded names only its quantity.
        let held = original
            .get_document("hold")
            .cloned()
            .unwrap_or_else(|_| doc! {"reserved": quantity});
        let pool = stock.balance_id();
        stock::settle_hold(db, session, &pool, hold.location_id, &held, consume).await?;
    }
    row.extend(doc! {
        "stock": bucket, "quantity": quantity, "physicalDelta": physical_delta,
    });
    let result = settlement(&row)?;
    ledger.insert_one(row).session(session).await?;
    Ok((result, true))
}
