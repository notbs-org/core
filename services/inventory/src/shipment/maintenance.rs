//! How often a delivered unit wants maintenance. Only the interval is stored: when the next one
//! is due follows from the last recorded maintenance (see `changes`) or, before the first, from
//! the delivery, so recording the work moves the date by itself.
use super::{SERIAL_NUMBERS, components, instances::Instance};
use crate::query::{Inventory, authorize};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    routing::{get, put},
};
use mongodb::{
    Database, IndexModel,
    bson::{self, DateTime, Document, doc},
    error::Error,
    options::IndexOptions,
};
use nabs_assistant_tools::canonical;
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::time::Duration;

const INTERVALS: &str = "maintenance_intervals";
const READ: &str = "inventory.instance.read";
const WRITE: &str = "inventory.instance.change";
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const DB_TIME: Duration = Duration::from_secs(8);
const PAGE: i64 = 50;
/// Ten years.
const MAX_MONTHS: u32 = 120;

pub(super) async fn indexes(db: &Database) -> Result<(), Error> {
    db.collection::<Document>(INTERVALS)
        .create_index(
            IndexModel::builder()
                .keys(doc! {"tenant": 1, "organization": 1, "instance_id": 1})
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .await?;
    Ok(())
}

pub(super) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    router.route("/v1/inventory/maintenance", get(due)).route(
        "/v1/inventory/instances/{instance_id}/maintenance",
        put(set).delete(end).layer(DefaultBodyLimit::max(1024)),
    )
}

/// The interval of a unit and when its next maintenance is due.
#[derive(Deserialize, Serialize)]
pub(super) struct Maintenance {
    every_months: u32,
    due_on: String,
}

#[derive(Deserialize, Serialize)]
struct Due {
    instance_id: String,
    serial_number: String,
    sku: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    customer_id: Option<String>,
    #[serde(flatten)]
    maintenance: Maintenance,
}

#[derive(Deserialize, Serialize)]
struct Page {
    items: Vec<Due>,
    total: u64,
}

fn scoped(scope: Scope) -> Document {
    doc! {"tenant": scope.tenant.to_string(), "organization": scope.organization.to_string()}
}

fn one_unit(scope: Scope, id: &str) -> Document {
    let mut filter = scoped(scope);
    filter.insert("instance_id", id);
    filter
}

/// The matching intervals with the day the next maintenance is due.
fn with_due(scope: Scope, filter: Document) -> Vec<Document> {
    let day = |date: &str| doc! {"$dateToString": {"date": date, "format": "%Y-%m-%d"}};
    let mut maintained = scoped(scope);
    maintained.insert("change.command.kind", "maintenance");
    vec![
        doc! {"$match": filter},
        doc! {"$lookup": {
            "from": SERIAL_NUMBERS, "localField": "instance_id", "foreignField": "instanceId", "as": "unit",
        }},
        doc! {"$unwind": "$unit"},
        doc! {"$lookup": {
            "from": super::changes::CHANGES,
            "localField": "instance_id",
            "foreignField": "instance_id",
            "pipeline": [
                {"$match": maintained},
                {"$project": {"_id": 0, "day": {"$ifNull": [
                    "$change.command.performed_on", {"$substrBytes": ["$change.changed_at", 0, 10]},
                ]}}},
                {"$sort": {"day": -1}},
                {"$limit": 1},
            ],
            "as": "last",
        }},
        // Adding months keeps to the end of a shorter month: 31 January plus one is 28 February.
        doc! {"$set": {"due": {"$dateAdd": {
            "startDate": {"$dateFromString": {
                "dateString": {"$ifNull": [{"$first": "$last.day"}, day("$unit.shippedAt")]},
                "format": "%Y-%m-%d",
            }},
            "unit": "month",
            "amount": "$every_months",
        }}}},
        doc! {"$project": {
            "_id": 0, "instance_id": 1, "every_months": 1, "due_on": day("$due"),
            "serial_number": "$unit._id.serialNumber", "sku": "$unit._id.sku", "customer_id": "$unit.customerId",
        }},
    ]
}

/// The maintenance of one unit; none when nobody set an interval.
pub(super) async fn of_unit(
    db: &Database,
    scope: Scope,
    id: &str,
) -> Result<Option<Maintenance>, Error> {
    let mut found = db
        .collection::<Document>(INTERVALS)
        .aggregate(with_due(scope, one_unit(scope, id)))
        .await?;
    if !found.advance().await? {
        return Ok(None);
    }
    let row: Due = bson::from_document(found.deserialize_current()?)?;
    Ok(Some(row.maintenance))
}

async fn bounded<T>(work: impl Future<Output = Result<T, Error>>) -> Result<T, StatusCode> {
    tokio::time::timeout(DB_TIME, work)
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(|_| UNAVAILABLE)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Listing {
    due_by: String,
}

/// Units whose maintenance is due by a day, the longest due first.
async fn due(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Query(query): Query<Listing>,
) -> Result<Json<Page>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    if !crate::consumer::valid_date(&query.due_by) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut pipeline = with_due(scope, scoped(scope));
    pipeline.extend([
        doc! {"$match": {"due_on": {"$lte": query.due_by}}},
        doc! {"$facet": {
            "items": [{"$sort": {"due_on": 1, "instance_id": 1}}, {"$limit": PAGE}],
            "counts": [{"$count": "total"}],
        }},
        doc! {"$project": {"items": 1, "total": {"$ifNull": [{"$first": "$counts.total"}, 0]}}},
    ]);
    bounded(async {
        let mut found = state
            .db
            .collection::<Document>(INTERVALS)
            .aggregate(pipeline)
            .max_time(Duration::from_secs(5))
            .await?;
        if !found.advance().await? {
            return Err(Error::custom("Missing maintenance result"));
        }
        Ok(Json(bson::from_document(found.deserialize_current()?)?))
    })
    .await
}

/// Who may record work on a unit also decides how often it wants maintenance.
fn writer(state: &Inventory, headers: &HeaderMap, id: &str) -> Result<Scope, StatusCode> {
    let scope = authorize(&state.auth, headers, WRITE)?;
    authorize(&state.auth, headers, READ)?;
    if scope.actor.is_nil() {
        return Err(StatusCode::FORBIDDEN);
    }
    canonical(id).ok_or(StatusCode::BAD_REQUEST)?;
    Ok(scope)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Interval {
    every_months: u32,
}

async fn set(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<Interval>, JsonRejection>,
) -> Result<Json<Maintenance>, StatusCode> {
    let scope = writer(&state, &headers, &id)?;
    let Json(Interval { every_months }) = body.map_err(|e| e.status())?;
    if !(1..=MAX_MONTHS).contains(&every_months) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let db = &state.db;
    bounded(async {
        let unit = db
            .collection::<Instance>(SERIAL_NUMBERS)
            .find_one(components::filter(scope, &id))
            .await?;
        if unit.is_none() {
            return Ok(None);
        }
        db.collection::<Document>(INTERVALS)
            .update_one(
                one_unit(scope, &id),
                doc! {"$set": {
                    "every_months": every_months,
                    "set_by": scope.actor.to_string(),
                    "set_at": DateTime::now(),
                }},
            )
            .upsert(true)
            .await?;
        of_unit(db, scope, &id).await
    })
    .await?
    .map(Json)
    .ok_or(StatusCode::NOT_FOUND)
}

/// The unit wants no regular maintenance any more; what was done stays in its history.
async fn end(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    let scope = writer(&state, &headers, &id)?;
    bounded(async {
        state
            .db
            .collection::<Document>(INTERVALS)
            .delete_one(one_unit(scope, &id))
            .await
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
