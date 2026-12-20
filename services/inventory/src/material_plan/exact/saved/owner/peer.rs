//! Loopback owner proof. The second bearer and grant are fixture bindings,
//! pending a reviewed SDK/Platform delegation contract.

use super::{handoff::buy_evidence, select_allocation};
use crate::{
    material_plan::{PlanPath, PlanView, READ, UNAVAILABLE, key, plans, project},
    query::{Inventory, authorize},
};
use axum::{
    Router,
    extract::{Path, State, rejection::PathRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use mongodb::{bson::doc, options::ReadConcern};
use nabs_identity::{ORGANIZATION_HEADER, Scope, TENANT_HEADER};
use std::time::Duration;
use uuid::Uuid;

const PROCUREMENT_HEADER: &str = "x-nabs-test-procurement";
const PEER_READ: &str = "inventory.material-plan.buy-allocation.peer-read";
const MAX_REPLY_BYTES: usize = 7 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) fn router(inventory: Inventory, procurement_actor: Uuid) -> Router {
    Router::new()
        .route(
            "/v1/inventory/reservations/{order_id}/{line_id}/material-plan/allocations/{allocation_id}",
            get(allocation),
        )
        .with_state((inventory, procurement_actor))
        .layer(axum::middleware::map_response(
            nabs_owner_http::problem::fill_empty_errors,
        ))
}

fn delegated_scope(
    state: &Inventory,
    procurement_actor: Uuid,
    mut headers: HeaderMap,
) -> Result<Scope, StatusCode> {
    let caller = authorize(&state.auth, &headers, READ)?;
    for (name, id) in [
        (TENANT_HEADER, caller.tenant),
        (ORGANIZATION_HEADER, caller.organization),
    ] {
        if id.is_nil()
            || headers.get(name).and_then(|value| value.to_str().ok())
                != Some(id.to_string().as_str())
        {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    let mut credentials = headers.get_all(PROCUREMENT_HEADER).iter();
    let mut bearer = credentials.next().cloned().ok_or(StatusCode::FORBIDDEN)?;
    if credentials.next().is_some() {
        return Err(StatusCode::FORBIDDEN);
    }
    bearer.set_sensitive(true);
    headers.insert(header::AUTHORIZATION, bearer);
    let peer = authorize(&state.auth, &headers, PEER_READ).map_err(|_| StatusCode::FORBIDDEN)?;
    if procurement_actor.is_nil()
        || peer.actor != procurement_actor
        || caller.actor.is_nil()
        || caller.actor == peer.actor
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(caller)
}

async fn allocation(
    State((state, procurement_actor)): State<(Inventory, Uuid)>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid, Uuid)>, PathRejection>,
) -> Response {
    let result = tokio::time::timeout(READ_TIMEOUT, async {
        let scope = delegated_scope(&state, procurement_actor, headers)?;
        let Path((order, line, allocation)) = path.map_err(|_| StatusCode::BAD_REQUEST)?;
        lookup(&state, scope, order, line, allocation).await
    })
    .await
    .unwrap_or(Err(UNAVAILABLE));
    let mut response = match result {
        Ok(bytes) => ([(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Err(status) => status.into_response(),
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn lookup(
    state: &Inventory,
    scope: Scope,
    order: Uuid,
    line: Uuid,
    allocation_id: Uuid,
) -> Result<Vec<u8>, StatusCode> {
    if allocation_id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let row = plans(&state.db)
        .find_one(doc! {"_id": key(scope, order, line)?})
        .max_time(READ_TIMEOUT)
        .read_concern(ReadConcern::majority())
        .await
        .map_err(|_| UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let PlanView::ExactSaved(view) = project(row, order, line, PlanPath::Exact)? else {
        return Err(StatusCode::NOT_FOUND);
    };
    let plan = view.plan_id;
    let (allocation, leaf) = select_allocation(view, allocation_id)?;
    let body = buy_evidence(scope, plan, allocation, leaf)?;
    if body.len() > MAX_REPLY_BYTES {
        return Err(UNAVAILABLE);
    }
    Ok(body)
}
