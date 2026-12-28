//! Managed Kanban: an empty signal records demand, and only explicit
//! fulfillment moves stock. The request outcome shares the movement transaction.
use super::{
    Layout, Reject, journal, relocation,
    stock::{self, CountSnapshot},
    store, transfer,
};
use crate::{item, preview, stock_admission};
use futures_util::{FutureExt, TryStreamExt};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, DateTime, Document, doc},
    error::{Error, Result},
    options::{Hint, IndexOptions},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::HashSet;
use uuid::Uuid;

const SCHEMA: i32 = 1;
const ID: &str = "_id.id";
const POINT: &str = "value.point_id";
const STATUS: &str = "value.status";
const POINTS_INDEX: &str = "kanban_point_scope_v1";
const SCOPE_INDEX: &str = "kanban_request_scope_v1";
const POINT_INDEX: &str = "kanban_request_point_v1";
const STATUS_INDEX: &str = "kanban_request_status_v1";
const POINT_STATUS_INDEX: &str = "kanban_request_point_status_v1";

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Bin {
    warehouse_id: Uuid,
    location_id: Uuid,
}

impl Bin {
    fn valid(self) -> bool {
        !self.warehouse_id.is_nil() && !self.location_id.is_nil()
    }

    fn check_active(self, layout: &Layout) -> Result<()> {
        let location = layout.location(self.location_id).map_err(Error::custom)?;
        if !layout.warehouse.active || !location.active {
            return Err(Error::custom(Reject::Conflict));
        }
        Ok(())
    }

    fn site(self, expected_revision: i32) -> relocation::Site {
        relocation::Site {
            warehouse: self.warehouse_id,
            location: self.location_id,
            expected_revision,
        }
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Terms {
    source: Bin,
    destination: Bin,
    sku: String,
    /// None is stock without a version, as goods usually are.
    revision: Option<String>,
    unit: String,
    container_quantity: String,
}

impl Terms {
    fn item(&self) -> item::Item {
        item::Item {
            sku: self.sku.clone(),
            revision: self.revision.clone(),
            unit: self.unit.clone(),
        }
    }

    fn quantity(&self) -> Option<i32> {
        if self.source.valid()
            && self.destination.valid()
            && self.source != self.destination
            && self.item().valid()
        {
            item::positive(&self.container_quantity, &self.unit)
        } else {
            None
        }
    }

    async fn check_bins(
        &self,
        db: &Database,
        session: &mut ClientSession,
        scope: Scope,
    ) -> Result<()> {
        let (source, destination) = (self.source, self.destination);
        if source.warehouse_id == destination.warehouse_id {
            let layout =
                store::load_for_update(db, &store::key(scope, source.warehouse_id), session)
                    .await?;
            source.check_active(&layout)?;
            destination.check_active(&layout)
        } else {
            let (source_layout, destination_layout) = relocation::lock_layouts(
                db,
                session,
                scope,
                source.warehouse_id,
                destination.warehouse_id,
            )
            .await?;
            source.check_active(&source_layout)?;
            destination.check_active(&destination_layout)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Setup {
    expected_revision: i32,
    active: bool,
    terms: Terms,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Point {
    point_id: Uuid,
    revision: i32,
    active: bool,
    terms: Terms,
    configured_by: Uuid,
    configured_at: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Signal {
    pub request_id: Uuid,
    pub point_id: Uuid,
    pub expected_point_revision: i32,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Fulfill {
    pub source_snapshot: CountSnapshot,
    pub destination_snapshot: CountSnapshot,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    Outstanding,
    Completed,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Outstanding => "outstanding",
            Self::Completed => "completed",
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Completion {
    movement_id: Uuid,
    fulfilled_by: Uuid,
    fulfilled_at: String,
    source_snapshot: CountSnapshot,
    destination_snapshot: CountSnapshot,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Request {
    request_id: Uuid,
    point_id: Uuid,
    point_revision: i32,
    terms: Terms,
    status: Status,
    signaled_by: Uuid,
    signaled_at: String,
    completion: Option<Completion>,
}

fn points(db: &Database) -> Collection<Document> {
    db.collection("kanban_points")
}

fn requests(db: &Database) -> Collection<Document> {
    db.collection("kanban_requests")
}

pub(super) async fn provision(db: &Database) -> Result<()> {
    let indexes = [
        (SCOPE_INDEX, doc! {}),
        (STATUS_INDEX, doc! { STATUS: 1 }),
        (POINT_INDEX, doc! { POINT: 1 }),
        (POINT_STATUS_INDEX, doc! { POINT: 1, STATUS: 1 }),
    ];
    requests(db)
        .create_indexes(indexes.map(|(name, predicates)| {
            let mut keys = doc! {"_id.tenantId": 1, "_id.organizationId": 1};
            keys.extend(predicates);
            keys.insert(ID, 1);
            IndexModel::builder()
                .keys(keys)
                .options(IndexOptions::builder().name(name.to_owned()).build())
                .build()
        }))
        .await?;
    points(db)
        .create_index(
            IndexModel::builder()
                .keys(doc! {"_id.tenantId": 1, "_id.organizationId": 1, ID: 1})
                .options(
                    IndexOptions::builder()
                        .name(POINTS_INDEX.to_owned())
                        .build(),
                )
                .build(),
        )
        .await?;
    Ok(())
}

fn key(scope: Scope, id: Uuid) -> Document {
    let mut key = preview::scoped(scope.tenant, scope.organization);
    key.insert("id", id.to_string());
    key
}

fn record<T: Serialize>(key: &Document, value: &T) -> Result<Document> {
    let value = bson::to_document(value).map_err(Error::custom)?;
    Ok(doc! {"_id": key, "schemaVersion": SCHEMA, "value": value})
}

fn decode<T: DeserializeOwned>(mut row: Document) -> Result<T> {
    if row.get_i32("schemaVersion") != Ok(SCHEMA) {
        return Err(Error::custom("Unsupported Kanban record"));
    }
    bson::from_bson(
        row.remove("value")
            .ok_or_else(|| Error::custom("Missing Kanban value"))?,
    )
    .map_err(Error::custom)
}

async fn load<T: DeserializeOwned>(
    collection: &Collection<Document>,
    session: &mut ClientSession,
    key: &Document,
) -> Result<Option<T>> {
    collection
        .find_one(doc! {"_id": key})
        .session(session)
        .await?
        .map(decode)
        .transpose()
}

async fn lock_point(
    db: &Database,
    session: &mut ClientSession,
    key: &Document,
) -> Result<Option<Point>> {
    points(db)
        .find_one_and_update(
            doc! {"_id": key},
            doc! {"$set": {"writeToken": Uuid::new_v4().to_string()}},
        )
        .session(session)
        .await?
        .map(decode)
        .transpose()
}

pub(super) async fn read_point(db: &Database, scope: Scope, id: Uuid) -> Result<Point> {
    let mut session = db.client().start_session().snapshot(true).await?;
    load(&points(db), &mut session, &key(scope, id))
        .await?
        .ok_or_else(|| Error::custom(Reject::Missing))
}

#[derive(Serialize)]
pub(super) struct PointPage {
    rows: Vec<Point>,
    next_after: Option<Uuid>,
}

pub(super) async fn list_points(
    db: &Database,
    scope: Scope,
    after: Option<Uuid>,
    limit: usize,
) -> Result<PointPage> {
    let mut filter = doc! {
        "_id.tenantId": scope.tenant.to_string(),
        "_id.organizationId": scope.organization.to_string(),
    };
    if let Some(after) = after {
        filter.insert(ID, doc! {"$gt": after.to_string()});
    }
    let mut cursor = points(db)
        .find(filter)
        .hint(Hint::Name(POINTS_INDEX.into()))
        .sort(doc! {ID: 1})
        .limit((limit + 1) as i64)
        .await?;
    let mut rows: Vec<Point> = Vec::new();
    while let Some(row) = cursor.try_next().await? {
        rows.push(decode(row)?);
    }
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    let next_after = rows.last().filter(|_| has_more).map(|row| row.point_id);
    Ok(PointPage { rows, next_after })
}

/// A bin that is refilled, in words: what, from where, to where, and how many requests wait.
pub(super) struct Refill {
    pub sku: String,
    pub source: String,
    pub destination: String,
    pub container: String,
    pub unit: String,
    pub active: bool,
    pub waiting: usize,
}

/// The refilled bins, those somebody waits for first.
pub(super) async fn refills(db: &Database, scope: Scope, limit: usize) -> Result<Vec<Refill>> {
    let points = list_points(db, scope, None, limit).await?.rows;
    let open = list(db, scope, None, Some(Status::Outstanding), None, limit).await?;
    let mut warehouses: Vec<Uuid> = points
        .iter()
        .flat_map(|point| [point.terms.source, point.terms.destination])
        .map(|bin| bin.warehouse_id)
        .collect();
    warehouses.sort_unstable();
    warehouses.dedup();
    let mut session = db.client().start_session().snapshot(true).await?;
    let layouts = store::snapshot_many(db, scope, &warehouses, &mut session).await?;
    let place = |bin: Bin| {
        layouts
            .get(&bin.warehouse_id)
            .map_or_else(String::new, |layout| {
                let code = layout.location(bin.location_id);
                let code = code.map_or("", |location| location.code.as_str());
                format!("{} {code}", layout.warehouse.name)
            })
    };
    let mut refills: Vec<Refill> = points
        .into_iter()
        .map(|point| Refill {
            source: place(point.terms.source),
            destination: place(point.terms.destination),
            waiting: open
                .rows
                .iter()
                .filter(|row| row.request.point_id == point.point_id)
                .count(),
            sku: point.terms.sku,
            container: point.terms.container_quantity,
            unit: point.terms.unit,
            active: point.active,
        })
        .collect();
    refills.sort_by(|a, b| b.waiting.cmp(&a.waiting).then_with(|| a.sku.cmp(&b.sku)));
    Ok(refills)
}

pub(super) async fn setup(
    db: &Database,
    scope: Scope,
    point_id: Uuid,
    command: Setup,
) -> Result<(Point, bool)> {
    if command.terms.quantity().is_none()
        || command.expected_revision < 0
        || (command.expected_revision == 0 && !command.active)
    {
        return Err(Error::custom(Reject::Invalid));
    }
    if command.active {
        let item = command.terms.item();
        for bin in [command.terms.source, command.terms.destination] {
            let pool = stock::stock_key(scope, bin.warehouse_id, &item).balance_id();
            stock_admission::check_unit(db, &pool).await?;
        }
    }
    stock_admission::transaction(
        db,
        (db, scope, point_id, command),
        |session, (db, scope, id, command)| {
            async move {
                let key = key(*scope, *id);
                let previous = lock_point(db, session, &key).await?;
                let created = previous.is_none();
                match previous {
                    Some(point)
                        if point.revision != command.expected_revision
                            || (!command.active && point.terms != command.terms) =>
                    {
                        return Err(Error::custom(Reject::Conflict));
                    }
                    None if command.expected_revision != 0 => {
                        return Err(Error::custom(Reject::Missing));
                    }
                    _ => (),
                }
                if command.active {
                    command.terms.check_bins(db, session, *scope).await?;
                }
                let point = Point {
                    point_id: *id,
                    revision: command
                        .expected_revision
                        .checked_add(1)
                        .ok_or_else(|| Error::custom(Reject::Conflict))?,
                    active: command.active,
                    terms: command.terms.clone(),
                    configured_by: scope.actor,
                    configured_at: journal::timestamp(DateTime::now())?,
                };
                let points = points(db);
                let row = record(&key, &point)?;
                if created {
                    points
                        .insert_one(row)
                        .session(session)
                        .await
                        .map_err(stock_admission::retry_first_write)?;
                } else {
                    points
                        .replace_one(doc! {"_id": key}, row)
                        .session(session)
                        .await?;
                }
                Ok((point, created))
            }
            .boxed()
        },
    )
    .await
}

pub(super) async fn signal(db: &Database, scope: Scope, signal: Signal) -> Result<(Request, bool)> {
    stock_admission::transaction(db, (db, scope, signal), |session, (db, scope, signal)| {
        async move {
            let request_key = key(*scope, signal.request_id);
            let requests = requests(db);
            if let Some(saved) = load::<Request>(&requests, session, &request_key).await? {
                if saved.signaled_by == scope.actor
                    && saved.point_id == signal.point_id
                    && saved.point_revision == signal.expected_point_revision
                {
                    return Ok((saved, false));
                }
                return Err(Error::custom(Reject::Conflict));
            }
            let point = lock_point(db, session, &key(*scope, signal.point_id))
                .await?
                .ok_or_else(|| Error::custom(Reject::Missing))?;
            if !point.active || point.revision != signal.expected_point_revision {
                return Err(Error::custom(Reject::Conflict));
            }
            point.terms.check_bins(db, session, *scope).await?;
            let request = Request {
                request_id: signal.request_id,
                point_id: signal.point_id,
                point_revision: point.revision,
                terms: point.terms,
                status: Status::Outstanding,
                signaled_by: scope.actor,
                signaled_at: journal::timestamp(DateTime::now())?,
                completion: None,
            };
            requests
                .insert_one(record(&request_key, &request)?)
                .session(session)
                .await
                .map_err(stock_admission::retry_first_write)?;
            Ok((request, true))
        }
        .boxed()
    })
    .await
}

pub(super) async fn read_request(db: &Database, scope: Scope, id: Uuid) -> Result<Request> {
    let mut session = db.client().start_session().snapshot(true).await?;
    load(&requests(db), &mut session, &key(scope, id))
        .await?
        .ok_or_else(|| Error::custom(Reject::Missing))
}

#[derive(Serialize)]
struct Listed {
    #[serde(flatten)]
    request: Request,
    /// A paused point refuses its refills.
    point_active: bool,
}

#[derive(Serialize)]
pub(super) struct Page {
    rows: Vec<Listed>,
    next_after: Option<Uuid>,
}

pub(super) async fn list(
    db: &Database,
    scope: Scope,
    point: Option<Uuid>,
    status: Option<Status>,
    after: Option<Uuid>,
    limit: usize,
) -> Result<Page> {
    let mut filter = doc! {
        "_id.tenantId": scope.tenant.to_string(),
        "_id.organizationId": scope.organization.to_string(),
    };
    if let Some(point) = point {
        filter.insert(POINT, point.to_string());
    }
    if let Some(status) = status {
        filter.insert(STATUS, status.as_str());
    }
    if let Some(after) = after {
        filter.insert(ID, doc! {"$gt": after.to_string()});
    }
    let index = match (point, status) {
        (None, None) => SCOPE_INDEX,
        (Some(_), None) => POINT_INDEX,
        (None, Some(_)) => STATUS_INDEX,
        (Some(_), Some(_)) => POINT_STATUS_INDEX,
    };
    let mut session = db.client().start_session().snapshot(true).await?;
    let mut cursor = requests(db)
        .find(filter)
        .hint(Hint::Name(index.into()))
        .sort(doc! {ID: 1})
        .limit((limit + 1) as i64)
        .session(&mut session)
        .await?;
    let mut rows: Vec<Request> = Vec::new();
    while let Some(row) = cursor.next(&mut session).await {
        rows.push(decode(row?)?);
    }
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    let next_after = rows.last().filter(|_| has_more).map(|row| row.request_id);
    let asked: Vec<Document> = rows.iter().map(|row| key(scope, row.point_id)).collect();
    let mut cursor = points(db)
        .find(doc! {"_id": {"$in": asked}})
        .session(&mut session)
        .await?;
    let mut paused = HashSet::new();
    while let Some(row) = cursor.next(&mut session).await {
        let point: Point = decode(row?)?;
        if !point.active {
            paused.insert(point.point_id);
        }
    }
    let rows = rows
        .into_iter()
        .map(|request| Listed {
            point_active: !paused.contains(&request.point_id),
            request,
        })
        .collect();
    Ok(Page { rows, next_after })
}

pub(super) async fn fulfill(
    db: &Database,
    scope: Scope,
    request_id: Uuid,
    snapshots: Fulfill,
) -> Result<(Request, bool)> {
    let movement_id = Uuid::new_v4();
    stock_admission::transaction(
        db,
        (db, scope, request_id, snapshots, movement_id),
        |session, (db, scope, id, snapshots, movement_id)| {
            async move {
                let request_key = key(*scope, *id);
                let requests = requests(db);
                let mut request: Request = load(&requests, session, &request_key)
                    .await?
                    .ok_or_else(|| Error::custom(Reject::Missing))?;
                match (&request.status, &request.completion) {
                    (Status::Completed, Some(saved)) => {
                        if saved.fulfilled_by == scope.actor
                            && saved.source_snapshot == snapshots.source_snapshot
                            && saved.destination_snapshot == snapshots.destination_snapshot
                        {
                            return Ok((request, false));
                        }
                        return Err(Error::custom(Reject::Conflict));
                    }
                    (Status::Outstanding, None) => (),
                    _ => return Err(Error::custom("Inconsistent Kanban request")),
                }
                let point = lock_point(db, session, &key(*scope, request.point_id))
                    .await?
                    .ok_or_else(|| Error::custom(Reject::Missing))?;
                if !point.active {
                    return Err(Error::custom(Reject::Conflict));
                }
                request
                    .move_container(db, session, *scope, *movement_id, *snapshots)
                    .await?;
                request.status = Status::Completed;
                request.completion = Some(Completion {
                    movement_id: *movement_id,
                    fulfilled_by: scope.actor,
                    fulfilled_at: journal::timestamp(DateTime::now())?,
                    source_snapshot: snapshots.source_snapshot,
                    destination_snapshot: snapshots.destination_snapshot,
                });
                requests
                    .replace_one(doc! {"_id": &request_key}, record(&request_key, &request)?)
                    .session(session)
                    .await?;
                Ok((request, true))
            }
            .boxed()
        },
    )
    .await
}

impl Request {
    async fn move_container(
        &self,
        db: &Database,
        session: &mut ClientSession,
        scope: Scope,
        movement_id: Uuid,
        snapshots: Fulfill,
    ) -> Result<()> {
        let terms = &self.terms;
        let quantity = terms
            .quantity()
            .ok_or_else(|| Error::custom("Invalid saved Kanban terms"))?;
        let business_reference = format!("kanban:{}", self.request_id);
        let (source, destination) = (terms.source, terms.destination);
        let (from, to) = (snapshots.source_snapshot, snapshots.destination_snapshot);
        let expected_stock = Some([from.stock_revision, to.stock_revision]);
        let created = if source.warehouse_id == destination.warehouse_id {
            if from.warehouse_revision != to.warehouse_revision {
                return Err(Error::custom(Reject::Conflict));
            }
            let command = transfer::Command {
                movement_id,
                expected_revision: from.warehouse_revision,
                action: transfer::Action::Transfer(transfer::Transfer {
                    source: source.location_id,
                    destination: destination.location_id,
                    item: terms.item(),
                    quantity,
                    business_reference,
                }),
            };
            transfer::post_once(
                db,
                session,
                scope,
                source.warehouse_id,
                &command,
                expected_stock,
            )
            .await?
        } else {
            let command = relocation::Relocation {
                movement_id,
                source: source.site(from.warehouse_revision),
                destination: destination.site(to.warehouse_revision),
                item: terms.item(),
                quantity,
                business_reference,
                reason: None,
            };
            relocation::post_once(db, session, scope, &command, expected_stock).await?
        };
        if !created {
            return Err(Error::custom(Reject::Conflict));
        }
        Ok(())
    }
}
