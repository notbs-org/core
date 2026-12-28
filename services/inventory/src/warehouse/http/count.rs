use super::{
    Inventory, Refused, acknowledge, authorize, body, bounded, bounded_with, id, item_in, name,
    page_limit, refused, revision, stock, stock_item,
};
use crate::warehouse::stock_count::{self, ConflictCode, Position};
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const READ: &str = "inventory.warehouse-stock.count.read";
const RECORD: &str = "inventory.warehouse-stock.count.record";
const RECONCILE: &str = "inventory.warehouse-stock.count.reconcile";

pub(super) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    router
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/stock-counts",
            get(list).post(record),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/stock-counts/{count_id}/reconciliation",
            get(movement).put(reconcile),
        )
}

enum Failure {
    Refused(Refused),
    Conflict(ConflictCode),
}

impl From<StatusCode> for Failure {
    fn from(status: StatusCode) -> Self {
        Self::Refused(status.into())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        #[derive(Serialize)]
        struct Problem {
            code: ConflictCode,
        }
        match self {
            Self::Refused(refused) => refused.into_response(),
            Self::Conflict(code) => (StatusCode::CONFLICT, Json(Problem { code })).into_response(),
        }
    }
}

fn classify(error: mongodb::error::Error) -> Failure {
    match error.get_custom::<ConflictCode>() {
        Some(code) => Failure::Conflict(*code),
        None => Failure::Refused(refused(error)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Browse {
    location_id: Option<Uuid>,
    sku: Option<String>,
    revision: Option<String>,
    after: Option<Uuid>,
    limit: Option<usize>,
}

async fn list(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
    Query(query): Query<Browse>,
) -> Result<Json<stock_count::Page>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let position = match (query.location_id, query.sku, query.revision) {
        (None, None, None) => None,
        (Some(location), Some(sku), revision) => Some(Position {
            location_id: id(location)?,
            item: stock_item(sku, revision)?,
        }),
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    bounded(stock_count::list(
        &state.db,
        scope,
        id(warehouse)?,
        position,
        query.after.map(id).transpose()?,
        page_limit(query.limit)?,
    ))
    .await
    .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordCount {
    count_id: Uuid,
    location_id: Uuid,
    sku: String,
    revision: Option<String>,
    unit: String,
    snapshot: stock::CountSnapshot,
    observed_physical: String,
    reason: String,
}

async fn record(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
    payload: Result<Json<RecordCount>, JsonRejection>,
) -> Result<(StatusCode, Json<stock_count::Count>), Failure> {
    let scope = authorize(&state.auth, &headers, RECORD)?;
    let request = body(payload)?;
    name(&request.reason)?;
    revision(request.snapshot.warehouse_revision)?;
    if request.snapshot.stock_revision < 0 {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let item = item_in(request.sku, request.revision, request.unit)?;
    let observed = stock_count::quantity(&request.observed_physical, &item.unit)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let command = stock_count::Record {
        count_id: id(request.count_id)?,
        position: Position {
            location_id: id(request.location_id)?,
            item,
        },
        snapshot: request.snapshot,
        observed,
        reason: request.reason,
    };
    bounded_with(
        stock_count::record(&state.db, scope, id(warehouse)?, command),
        classify,
    )
    .await
    .map(acknowledge)
}

async fn movement(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((warehouse, count)): Path<(Uuid, Uuid)>,
) -> Result<Json<stock_count::Movement>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    bounded(stock_count::read_movement(
        &state.db,
        scope,
        id(warehouse)?,
        id(count)?,
    ))
    .await
    .map(Json)
}

async fn reconcile(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((warehouse, count)): Path<(Uuid, Uuid)>,
    payload: Result<Json<stock_count::Reconcile>, JsonRejection>,
) -> Result<(StatusCode, Json<stock_count::Movement>), Failure> {
    let scope = authorize(&state.auth, &headers, RECONCILE)?;
    let command = body(payload)?;
    id(command.movement_id)?;
    name(&command.reason)?;
    bounded_with(
        stock_count::reconcile(&state.db, scope, id(warehouse)?, id(count)?, command),
        classify,
    )
    .await
    .map(acknowledge)
}
