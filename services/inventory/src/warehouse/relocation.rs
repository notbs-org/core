//! Atomic transfers of located stock between two warehouses of one scope.
//! Holds, the unlocated pool and ownership stay untouched: only free
//! physical stock moves from one bin to another.
use super::{Layout, Reject, journal, stock, store};
use crate::values::count_unit;
use crate::{item::Item, stock_admission};
use futures_util::FutureExt;
use mongodb::{
    ClientSession, Database,
    bson::{self, DateTime, Document, doc},
    error::{Error, Result},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(super) struct Site {
    pub warehouse: Uuid,
    pub location: Uuid,
    pub expected_revision: i32,
}

pub(super) struct Relocation {
    pub movement_id: Uuid,
    pub source: Site,
    pub destination: Site,
    pub item: Item,
    pub quantity: i32,
    pub business_reference: String,
    pub reason: Option<String>,
}

pub(super) async fn post(
    db: &Database,
    scope: Scope,
    command: Relocation,
) -> Result<(stock::Posted, bool)> {
    let movement_id = command.movement_id;
    let created =
        stock_admission::transaction(db, (db, scope, command), |session, (db, scope, command)| {
            post_once(db, session, *scope, command, None).boxed()
        })
        .await?;
    Ok((stock::Posted { movement_id }, created))
}

pub(super) async fn lock_layouts(
    db: &Database,
    session: &mut ClientSession,
    scope: Scope,
    from: Uuid,
    to: Uuid,
) -> Result<(Layout, Layout)> {
    let source_key = store::key(scope, from);
    let destination_key = store::key(scope, to);
    // Both warehouse fences are taken in one global order.
    if from < to {
        let source = store::load_for_update(db, &source_key, session).await?;
        Ok((
            source,
            store::load_for_update(db, &destination_key, session).await?,
        ))
    } else {
        let destination = store::load_for_update(db, &destination_key, session).await?;
        Ok((
            store::load_for_update(db, &source_key, session).await?,
            destination,
        ))
    }
}

pub(super) async fn post_once(
    db: &Database,
    session: &mut ClientSession,
    scope: Scope,
    command: &Relocation,
    expected_stock: Option<[i32; 2]>,
) -> Result<bool> {
    let (from, to) = (&command.source, &command.destination);
    if from.warehouse == to.warehouse || command.quantity <= 0 {
        return Err(Error::custom(Reject::Invalid));
    }
    let source_key = store::key(scope, from.warehouse);
    let destination_key = store::key(scope, to.warehouse);
    let (source_layout, destination_layout) =
        lock_layouts(db, session, scope, from.warehouse, to.warehouse).await?;
    let from_stock = stock::stock_key(scope, from.warehouse, &command.item);
    let to_stock = stock::stock_key(scope, to.warehouse, &command.item);
    let source = from_stock.located_balance_id(from.location);
    let destination = to_stock.located_balance_id(to.location);
    let mut intent = doc! {
        "source": &source,
        "destination": &destination,
        "quantity": command.quantity,
        "businessReference": &command.business_reference,
        "warehouseRevision": from.expected_revision,
        "destinationWarehouseRevision": to.expected_revision,
        "actor": scope.actor.to_string(),
    };
    if let Some(reason) = &command.reason {
        intent.insert("reason", reason);
    }
    let ledger = store::ledger(db);
    let issue = store::movement_key(&source_key, store::TRANSFER, command.movement_id);
    if let Some(row) = ledger
        .find_one(doc! {"_id": &issue})
        .session(&mut *session)
        .await?
    {
        if row.get_i32("schemaVersion") == Ok(stock::SCHEMA)
            && row.get_document("intent") == Ok(&intent)
        {
            return Ok(false);
        }
        return Err(Error::custom(Reject::Conflict));
    }
    for key in [&source_key, &destination_key] {
        store::reject_reused_movement_id(&ledger, session, key, command.movement_id).await?;
    }
    for (layout, site) in [(&source_layout, from), (&destination_layout, to)] {
        let location = layout.location(site.location).map_err(Error::custom)?;
        if !layout.warehouse.active
            || !location.active
            || layout.warehouse.revision != site.expected_revision
        {
            return Err(Error::custom(Reject::Conflict));
        }
    }
    let [issued, received] = stock::move_free(
        db,
        session,
        [&source, &destination],
        command.quantity,
        expected_stock,
    )
    .await?;
    let reconciliation = Reconciliation {
        source: PositionChange::read(issued)?,
        destination: PositionChange::read(received)?,
    };
    let reconciliation = bson::to_document(&reconciliation).map_err(Error::custom)?;
    let now = DateTime::now();
    // The receipt row makes the movement visible in the destination journal.
    // Replay is decided by the issue row, which is always written with it.
    let receipt = store::movement_key(&destination_key, store::RECEIPT, command.movement_id);
    let rows = [issue, receipt].map(|id| {
        doc! {
            "_id": id, "intent": &intent, "schemaVersion": stock::SCHEMA, "createdAt": now,
            "reconciliation": &reconciliation,
        }
    });
    ledger.insert_many(rows).session(session).await?;
    Ok(true)
}

#[derive(Deserialize, Serialize)]
struct Reconciliation {
    source: PositionChange,
    destination: PositionChange,
}

#[derive(Deserialize, Serialize)]
struct PositionChange {
    before: Option<PositionBalance>,
    after: PositionBalance,
}

impl PositionChange {
    fn read(shift: stock::Shift) -> Result<Self> {
        let (before, after) = shift.located_states()?;
        Ok(Self {
            before: before.map(PositionBalance::from),
            after: after.into(),
        })
    }
}

#[derive(Deserialize, Serialize)]
struct PositionBalance {
    stock_revision: i32,
    #[serde(flatten)]
    quantities: stock::Quantities,
}

impl From<stock::CountState> for PositionBalance {
    fn from(state: stock::CountState) -> Self {
        Self {
            stock_revision: state.stock_revision,
            quantities: stock::Quantities::located(state.physical, state.reserved),
        }
    }
}

#[derive(Serialize)]
struct Endpoint {
    warehouse_id: Uuid,
    location_id: Uuid,
    warehouse_revision: i32,
}

impl Endpoint {
    fn read(key: &Document, warehouse_revision: i32) -> Result<Self> {
        Ok(Self {
            warehouse_id: required_id(key, "warehouseId")?,
            location_id: required_id(key, "locationId")?,
            warehouse_revision,
        })
    }
}

#[derive(Serialize)]
pub(super) struct Detail {
    movement_id: Uuid,
    source: Endpoint,
    destination: Endpoint,
    #[serde(flatten)]
    item: Item,
    unit: &'static str,
    quantity: String,
    business_reference: String,
    reason: Option<String>,
    actor: Uuid,
    recorded_at: String,
    reconciliation: Option<Reconciliation>,
}

pub(super) async fn get(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    movement_id: Uuid,
) -> Result<Detail> {
    let key = store::key(scope, warehouse);
    let keys =
        [store::TRANSFER, store::RECEIPT].map(|kind| store::movement_key(&key, kind, movement_id));
    let mut session = db.client().start_session().snapshot(true).await?;
    let row = store::ledger(db)
        .find_one(doc! {
            "_id": {"$in": Vec::from(keys)},
            "intent.destinationWarehouseRevision": {"$exists": true},
        })
        .session(&mut session)
        .await?
        .ok_or_else(|| Error::custom(Reject::Missing))?;
    if row.get_i32("schemaVersion") != Ok(stock::SCHEMA) {
        return Err(Error::custom("Unsupported inter-warehouse transfer"));
    }
    let intent = row.get_document("intent").map_err(Error::custom)?;
    let source = intent.get_document("source").map_err(Error::custom)?;
    let destination = intent.get_document("destination").map_err(Error::custom)?;
    let item_key = source.get_document("item").map_err(Error::custom)?;
    let journal::Item::Catalog { sku, revision } = journal::Item::read(item_key)? else {
        return Err(Error::custom("Unsupported inter-warehouse stock item"));
    };
    Ok(Detail {
        movement_id,
        source: Endpoint::read(
            source,
            intent.get_i32("warehouseRevision").map_err(Error::custom)?,
        )?,
        destination: Endpoint::read(
            destination,
            intent
                .get_i32("destinationWarehouseRevision")
                .map_err(Error::custom)?,
        )?,
        item: Item { sku, revision },
        unit: count_unit(),
        quantity: intent
            .get_i32("quantity")
            .map_err(Error::custom)?
            .to_string(),
        business_reference: journal::string(intent, "businessReference")?,
        reason: journal::optional_string(intent, "reason")?,
        actor: required_id(intent, "actor")?,
        recorded_at: journal::timestamp(*row.get_datetime("createdAt").map_err(Error::custom)?)?,
        reconciliation: row
            .get("reconciliation")
            .cloned()
            .map(bson::from_bson)
            .transpose()
            .map_err(Error::custom)?,
    })
}

fn required_id(row: &Document, field: &str) -> Result<Uuid> {
    Uuid::parse_str(row.get_str(field).map_err(Error::custom)?).map_err(Error::custom)
}
