use super::{
    Inventory, Refused, acknowledge, authorize, body, bounded, bounded_with, id, page_limit,
    refused, revision,
};
use crate::warehouse::kanban;
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    routing::{get, put},
};
use serde::Deserialize;
use uuid::Uuid;

pub(in crate::warehouse) const READ: &str = "inventory.kanban.read";
const SETUP: &str = "inventory.kanban.setup";
const SIGNAL: &str = "inventory.kanban.signal";
const FULFILL: &str = "inventory.kanban.fulfill";

pub(super) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    router
        .route("/v1/inventory/kanban/replenishment-points", get(points))
        .route(
            "/v1/inventory/kanban/replenishment-points/{point_id}",
            get(point).put(setup),
        )
        .route("/v1/inventory/kanban/requests", get(list).post(signal))
        .route("/v1/inventory/kanban/requests/{request_id}", get(request))
        .route(
            "/v1/inventory/kanban/requests/{request_id}/fulfillment",
            put(fulfill),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowsePoints {
    after: Option<Uuid>,
    limit: Option<usize>,
}

async fn points(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Query(browse): Query<BrowsePoints>,
) -> Result<Json<kanban::PointPage>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    bounded(kanban::list_points(
        &state.db,
        scope,
        browse.after.map(id).transpose()?,
        page_limit(browse.limit)?,
    ))
    .await
    .map(Json)
}

async fn point(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(point): Path<Uuid>,
) -> Result<Json<kanban::Point>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    bounded(kanban::read_point(&state.db, scope, id(point)?))
        .await
        .map(Json)
}

async fn setup(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(point): Path<Uuid>,
    payload: Result<Json<kanban::Setup>, JsonRejection>,
) -> Result<(StatusCode, Json<kanban::Point>), Refused> {
    let scope = authorize(&state.auth, &headers, SETUP)?;
    bounded_with(
        kanban::setup(&state.db, scope, id(point)?, body(payload)?),
        refused,
    )
    .await
    .map(acknowledge)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Browse {
    point_id: Option<Uuid>,
    status: Option<kanban::Status>,
    after: Option<Uuid>,
    limit: Option<usize>,
}

async fn list(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Query(browse): Query<Browse>,
) -> Result<Json<kanban::Page>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    bounded(kanban::list(
        &state.db,
        scope,
        browse.point_id.map(id).transpose()?,
        browse.status,
        browse.after.map(id).transpose()?,
        page_limit(browse.limit)?,
    ))
    .await
    .map(Json)
}

async fn signal(
    State(state): State<Inventory>,
    headers: HeaderMap,
    payload: Result<Json<kanban::Signal>, JsonRejection>,
) -> Result<(StatusCode, Json<kanban::Request>), StatusCode> {
    let scope = authorize(&state.auth, &headers, SIGNAL)?;
    let signal = body(payload)?;
    id(signal.request_id)?;
    id(signal.point_id)?;
    revision(signal.expected_point_revision)?;
    bounded(kanban::signal(&state.db, scope, signal))
        .await
        .map(acknowledge)
}

async fn request(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(request): Path<Uuid>,
) -> Result<Json<kanban::Request>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    bounded(kanban::read_request(&state.db, scope, id(request)?))
        .await
        .map(Json)
}

async fn fulfill(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(request): Path<Uuid>,
    payload: Result<Json<kanban::Fulfill>, JsonRejection>,
) -> Result<(StatusCode, Json<kanban::Request>), Refused> {
    let scope = authorize(&state.auth, &headers, FULFILL)?;
    let snapshots = body(payload)?;
    for snapshot in [snapshots.source_snapshot, snapshots.destination_snapshot] {
        revision(snapshot.warehouse_revision)?;
        if snapshot.stock_revision < 0 {
            return Err(StatusCode::BAD_REQUEST.into());
        }
    }
    bounded_with(
        kanban::fulfill(&state.db, scope, id(request)?, snapshots),
        refused,
    )
    .await
    .map(acknowledge)
}
