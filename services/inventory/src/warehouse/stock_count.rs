//! A count freezes physical evidence; only a separate reconciliation can
//! post its signed variance. Both commands serialize with located writers.
use super::{Layout, Reject, journal, stock, store};
use crate::values::{count_or_zero, is_pieces, read_steps, shown};
use crate::{
    item::{self, Item},
    stock_admission,
};
use futures_util::{FutureExt, TryStreamExt};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, DateTime, Document, doc},
    error::{Error, Result},
    options::{Hint, IndexOptions},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const SCHEMA: i32 = 1;
const WAREHOUSE_INDEX: &str = "stock_counts_warehouse_newest";
const POSITION_INDEX: &str = "stock_counts_position_newest";

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ConflictCode {
    StaleSnapshot,
    ReservationConflict,
    ReplayConflict,
    InactivePosition,
    NoDiscrepancy,
}

fn conflict(reason: ConflictCode) -> Error {
    Error::custom(reason)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Position {
    pub location_id: Uuid,
    #[serde(flatten, serialize_with = "item::with_unit")]
    pub item: Item,
}

pub(super) struct Record {
    pub count_id: Uuid,
    pub position: Position,
    pub snapshot: stock::CountSnapshot,
    pub observed: i32,
    pub reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reconcile {
    pub movement_id: Uuid,
    pub reason: String,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Matched,
    Discrepancy,
    Reconciled,
}

#[derive(Deserialize, Serialize)]
struct Observation {
    count_id: Uuid,
    warehouse_id: Uuid,
    #[serde(flatten)]
    position: Position,
    snapshot: stock::CountSnapshot,
    expected_physical: String,
    expected_reserved: String,
    observed_physical: String,
    variance: String,
    reason: String,
    actor: Uuid,
    recorded_at: String,
}

#[derive(Deserialize)]
struct Saved {
    observation: Observation,
    movement_id: Option<Uuid>,
    #[serde(rename = "schemaVersion")]
    schema_version: i32,
}

#[derive(Serialize)]
pub(super) struct Count {
    #[serde(flatten)]
    observation: Observation,
    movement_id: Option<Uuid>,
    status: Status,
}

impl Saved {
    fn view(self) -> Count {
        let status = match (self.movement_id, self.observation.variance.as_str()) {
            (Some(_), _) => Status::Reconciled,
            (None, "0") => Status::Matched,
            (None, _) => Status::Discrepancy,
        };
        Count {
            observation: self.observation,
            movement_id: self.movement_id,
            status,
        }
    }

    fn decode(row: Document) -> Result<Self> {
        let saved: Self = bson::from_document(row).map_err(Error::custom)?;
        if saved.schema_version != SCHEMA || !saved.observation.position.item.valid() {
            return Err(Error::custom("Unsupported stock count"));
        }
        Ok(saved)
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Movement {
    kind: String,
    movement_id: Uuid,
    count_id: Uuid,
    warehouse_id: Uuid,
    #[serde(flatten)]
    position: Position,
    snapshot: stock::CountSnapshot,
    recorded_at: String,
    actor: Uuid,
    reason: String,
    warehouse_delta: String,
    before: stock::Quantities,
    after: stock::Quantities,
}

pub(super) fn quantity(text: &str, unit: &str) -> Option<i32> {
    if is_pieces(unit) {
        count_or_zero(text, i32::MAX)
    } else {
        read_steps(text, unit)
    }
}

fn counts(db: &Database) -> Collection<Document> {
    db.collection("stock_counts")
}

pub(super) async fn provision(db: &Database) -> Result<()> {
    let scope_prefix = doc! {"_id.tenantId": 1, "_id.organizationId": 1, "_id.warehouseId": 1};
    let indexes = [
        (WAREHOUSE_INDEX, doc! {}),
        (
            POSITION_INDEX,
            doc! {"observation.location_id": 1, "observation.sku": 1, "observation.revision": 1},
        ),
    ];
    counts(db)
        .create_indexes(indexes.map(|(name, position)| {
            let mut keys = scope_prefix.clone();
            keys.extend(position);
            keys.extend(doc! {"observation.recorded_at": -1, "_id.countId": -1});
            IndexModel::builder()
                .keys(keys)
                .options(IndexOptions::builder().name(name.to_owned()).build())
                .build()
        }))
        .await?;
    Ok(())
}

fn count_key(key: &Document, count_id: Uuid) -> Document {
    let mut scoped = key.clone();
    scoped.insert("countId", count_id.to_string());
    scoped
}

async fn load(db: &Database, key: &Document, session: Option<&mut ClientSession>) -> Result<Saved> {
    let collection = counts(db);
    let query = collection.find_one(doc! {"_id": key});
    let row = match session {
        Some(session) => query.session(session).await?,
        None => query.await?,
    };
    Saved::decode(row.ok_or_else(|| Error::custom(Reject::Missing))?)
}

#[derive(Serialize)]
pub(super) struct Page {
    rows: Vec<Count>,
    next_after: Option<Uuid>,
}

/// The counts of a warehouse or of one position, newest first.
pub(super) async fn list(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    position: Option<Position>,
    after: Option<Uuid>,
    limit: usize,
) -> Result<Page> {
    let key = store::key(scope, warehouse);
    let layout = store::load(db, &key).await?;
    let mut filter = store::scoped_warehouse(&key);
    let index = if let Some(position) = position {
        layout
            .location(position.location_id)
            .map_err(Error::custom)?;
        filter.extend(doc! {
            "observation.location_id": position.location_id.to_string(),
            "observation.sku": position.item.sku,
            "observation.revision": position.item.revision,
        });
        POSITION_INDEX
    } else {
        WAREHOUSE_INDEX
    };
    if let Some(after) = after {
        let last = load(db, &count_key(&key, after), None).await?.observation;
        filter.insert(
            "$or",
            vec![
                doc! {"observation.recorded_at": {"$lt": &last.recorded_at}},
                doc! {
                    "observation.recorded_at": &last.recorded_at,
                    "_id.countId": {"$lt": after.to_string()},
                },
            ],
        );
    }
    let mut cursor = counts(db)
        .find(filter)
        .hint(Hint::Name(index.into()))
        .sort(doc! {"observation.recorded_at": -1, "_id.countId": -1})
        .limit((limit + 1) as i64)
        .await?;
    let mut rows = Vec::new();
    while let Some(row) = cursor.try_next().await? {
        rows.push(Saved::decode(row)?.view());
    }
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    let next_after = rows
        .last()
        .filter(|_| has_more)
        .map(|row| row.observation.count_id);
    Ok(Page { rows, next_after })
}

fn validate_layout(layout: &Layout, position: &Position, revision: i32) -> Result<()> {
    let location = layout
        .location(position.location_id)
        .map_err(Error::custom)?;
    if !layout.warehouse.active || !location.active {
        return Err(conflict(ConflictCode::InactivePosition));
    }
    if layout.warehouse.revision != revision {
        return Err(conflict(ConflictCode::StaleSnapshot));
    }
    Ok(())
}

pub(super) async fn record(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    command: Record,
) -> Result<(Count, bool)> {
    let pool = stock::stock_key(scope, warehouse, &command.position.item).balance_id();
    stock_admission::check_unit(db, &pool).await?;
    stock_admission::transaction(db, (db, scope, warehouse, command), |session, ctx| {
        let (db, scope, warehouse, command) = ctx;
        record_once(db, session, *scope, *warehouse, command).boxed()
    })
    .await
}

async fn record_once(
    db: &Database,
    session: &mut ClientSession,
    scope: Scope,
    warehouse: Uuid,
    command: &Record,
) -> Result<(Count, bool)> {
    let key = store::key(scope, warehouse);
    let layout = store::load_for_update(db, &key, session).await?;
    let id = count_key(&key, command.count_id);
    let text = |steps| shown(steps, &command.position.item.unit);
    let observed_physical = text(command.observed);
    let collection = counts(db);
    if let Some(row) = collection
        .find_one(doc! {"_id": &id})
        .session(&mut *session)
        .await?
    {
        let saved = Saved::decode(row)?;
        let observation = &saved.observation;
        if observation.actor == scope.actor
            && observation.position == command.position
            && observation.snapshot == command.snapshot
            && observation.observed_physical == observed_physical
            && observation.reason == command.reason
        {
            return Ok((saved.view(), false));
        }
        return Err(conflict(ConflictCode::ReplayConflict));
    }
    validate_layout(
        &layout,
        &command.position,
        command.snapshot.warehouse_revision,
    )?;
    let position = stock::stock_key(scope, warehouse, &command.position.item)
        .located_balance_id(command.position.location_id);
    let balance = stock::count_state(db, session, &position)
        .await?
        .ok_or_else(|| Error::custom(Reject::Missing))?;
    if balance.stock_revision != command.snapshot.stock_revision {
        return Err(conflict(ConflictCode::StaleSnapshot));
    }
    let observation = Observation {
        count_id: command.count_id,
        warehouse_id: warehouse,
        position: command.position.clone(),
        snapshot: command.snapshot,
        expected_physical: text(balance.physical),
        expected_reserved: text(balance.reserved),
        observed_physical,
        variance: text(command.observed - balance.physical),
        reason: command.reason.clone(),
        actor: scope.actor,
        recorded_at: journal::timestamp(DateTime::now())?,
    };
    collection
        .insert_one(doc! {
            "_id": id, "schemaVersion": SCHEMA, "observation": bson::to_document(&observation).map_err(Error::custom)?,
        })
        .session(session)
        .await?;
    Ok((
        Saved {
            observation,
            movement_id: None,
            schema_version: SCHEMA,
        }
        .view(),
        true,
    ))
}

pub(super) async fn read_movement(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    id: Uuid,
) -> Result<Movement> {
    let key = store::key(scope, warehouse);
    // Read the pointer and the ledger row at one committed snapshot.
    let mut session = db.client().start_session().snapshot(true).await?;
    let saved = load(db, &count_key(&key, id), Some(&mut session)).await?;
    get_movement(db, &mut session, &key, &saved).await
}

async fn get_movement(
    db: &Database,
    session: &mut ClientSession,
    key: &Document,
    saved: &Saved,
) -> Result<Movement> {
    let movement_id = saved
        .movement_id
        .ok_or_else(|| Error::custom(Reject::Missing))?;
    let id = store::movement_key(key, store::COUNT_ADJUSTMENT, movement_id);
    let row = store::ledger(db)
        .find_one(doc! {"_id": id, "schemaVersion": SCHEMA})
        .session(session)
        .await?
        .ok_or_else(|| Error::custom("Missing posted count adjustment"))?;
    let movement: Movement =
        bson::from_document(row.get_document("movement").map_err(Error::custom)?.clone())
            .map_err(Error::custom)?;
    if movement.count_id != saved.observation.count_id || movement.movement_id != movement_id {
        return Err(Error::custom("Invalid count adjustment reference"));
    }
    Ok(movement)
}

pub(super) async fn reconcile(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    count_id: Uuid,
    command: Reconcile,
) -> Result<(Movement, bool)> {
    stock_admission::transaction(
        db,
        (db, scope, warehouse, count_id, command),
        |session, (db, scope, warehouse, count_id, command)| {
            reconcile_once(db, session, *scope, *warehouse, *count_id, command).boxed()
        },
    )
    .await
}

async fn reconcile_once(
    db: &Database,
    session: &mut ClientSession,
    scope: Scope,
    warehouse: Uuid,
    count_id: Uuid,
    command: &Reconcile,
) -> Result<(Movement, bool)> {
    let key = store::key(scope, warehouse);
    let layout = store::load_for_update(db, &key, session).await?;
    let id = count_key(&key, count_id);
    let saved = load(db, &id, Some(session)).await?;
    if saved.movement_id.is_some() {
        let movement = get_movement(db, session, &key, &saved).await?;
        if movement.movement_id == command.movement_id
            && movement.actor == scope.actor
            && movement.reason == command.reason
        {
            return Ok((movement, false));
        }
        return Err(conflict(ConflictCode::ReplayConflict));
    }
    let count = saved.observation;
    if count.variance == "0" {
        return Err(conflict(ConflictCode::NoDiscrepancy));
    }
    validate_layout(&layout, &count.position, count.snapshot.warehouse_revision)?;
    let position = stock::stock_key(scope, warehouse, &count.position.item)
        .located_balance_id(count.position.location_id);
    let balance = stock::count_state(db, session, &position)
        .await?
        .ok_or_else(|| conflict(ConflictCode::StaleSnapshot))?;
    let unit = count.position.item.unit.clone();
    let observed = quantity(&count.observed_physical, &unit)
        .ok_or_else(|| Error::custom("Invalid stored observation"))?;
    // Give the approver the concrete reservation blocker even when the hold
    // was created after counting. Releasing it still requires a recount.
    if observed < balance.held {
        return Err(conflict(ConflictCode::ReservationConflict));
    }
    if balance.stock_revision != count.snapshot.stock_revision
        || count.expected_physical != shown(balance.physical, &unit)
    {
        return Err(conflict(ConflictCode::StaleSnapshot));
    }
    let ledger = store::ledger(db);
    let movement_key = store::movement_key(&key, store::COUNT_ADJUSTMENT, command.movement_id);
    store::reject_reused_movement_id(&ledger, session, &key, command.movement_id)
        .await
        .map_err(|error| {
            if error.get_custom::<Reject>() == Some(&Reject::Conflict) {
                conflict(ConflictCode::ReplayConflict)
            } else {
                error
            }
        })?;
    let delta = observed - balance.physical;
    let pool = stock::stock_key(scope, warehouse, &count.position.item).balance_id();
    let location = count.position.location_id;
    if delta < 0 {
        // Pieces that are missing cannot be reserved; the approver releases them first.
        stock::lose(db, session, &pool, location, -delta, false)
            .await?
            .map_err(|_| conflict(ConflictCode::ReservationConflict))?;
    } else {
        stock::gain(db, session, &pool, location, &[(None, delta)]).await?;
    }
    let after = stock::count_state(db, session, &position)
        .await?
        .ok_or_else(|| Error::custom("Missing counted stock"))?;
    let now = DateTime::now();
    let movement = Movement {
        kind: store::COUNT_ADJUSTMENT.to_owned(),
        movement_id: command.movement_id,
        count_id,
        warehouse_id: warehouse,
        position: count.position,
        snapshot: count.snapshot,
        recorded_at: journal::timestamp(now)?,
        actor: scope.actor,
        reason: command.reason.clone(),
        warehouse_delta: shown(delta, &unit),
        before: stock::Quantities::located(balance.physical, balance.reserved, &unit),
        after: stock::Quantities::located(after.physical, after.reserved, &unit),
    };
    ledger
        .insert_one(doc! {
            "_id": movement_key, "schemaVersion": SCHEMA, "createdAt": now, "quantity": delta,
            "movement": bson::to_document(&movement).map_err(Error::custom)?,
        })
        .session(&mut *session)
        .await?;
    let linked = counts(db)
        .update_one(
            doc! {"_id": id},
            doc! {"$set": {"movement_id": command.movement_id.to_string()}},
        )
        .session(session)
        .await?;
    if linked.matched_count != 1 {
        return Err(Error::custom("Missing count for adjustment"));
    }
    Ok((movement, true))
}
