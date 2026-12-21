//! Today's open purchase orders for the workspace and the assistant. Procurement owns both
//! the counts and the matching list filters. No page of orders is a substitute for a count.
use super::{
    Workspace,
    owner::{Owner, Owners},
};
use axum::{
    Json,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
};
use nabs_identity::Scope;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) const TOOL: &str = "attention_today";
pub(super) const READ: &str = "procurement.purchase-order.read";
const PATH: &str = "/v1/procurement/order-purchase-orders/attention-today";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Counts {
    pub overdue: u64,
    pub unconfirmed: u64,
}

pub(super) async fn read(
    owners: &Owners,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Counts, StatusCode> {
    match owners.get(Owner::Procurement, PATH, scope, bearer).await {
        Ok(Some(data)) => serde_json::from_value(data).map_err(|_| StatusCode::SERVICE_UNAVAILABLE),
        Err(status @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)) => Err(status),
        // A missing route or a rejected fixed request cannot establish either count.
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

pub(super) async fn today(
    State(workspace): State<Arc<Workspace>>,
    request: Request,
) -> Result<Json<Value>, StatusCode> {
    let _slot = crate::read_slot(&workspace.reads).await?;
    let scope = workspace
        .auth
        .authorize(request.headers(), READ)
        .map_err(crate::denial_status)?;
    if request.uri().query().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut bearer = request
        .headers()
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?
        .clone();
    bearer.set_sensitive(true);
    let counts = read(&workspace.owners, scope, &bearer).await?;
    Ok(Json(json!({"items": [
        {"key": "overdue_purchase_orders", "count": counts.overdue, "filter": {"overdue": true}},
        {"key": "unconfirmed_purchase_orders", "count": counts.unconfirmed, "filter": {"unconfirmed": true}}
    ]})))
}
