//! Tagging of quotations and orders; the tags are read with the records.
use crate::{Sales, scope};
use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::post,
};
use nabs_record_tags::TagChange;

const ASSIGN: &str = "sales.tag.assign";

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route("/v1/sales/orders:tag", post(tag_orders))
        .route("/v1/sales/quotations:tag", post(tag_quotations))
}

async fn tag_orders(
    State(app): State<Sales>,
    headers: HeaderMap,
    body: Result<Json<TagChange>, JsonRejection>,
) -> Response {
    let scope = match scope(&app.auth, &headers, ASSIGN) {
        Ok(scope) => scope,
        Err(status) => return status.into_response(),
    };
    nabs_record_tags::tag(
        app.orders.order_tags(),
        scope.tenant,
        scope.organization,
        body,
        |ids| app.orders.existing_orders(scope, ids),
    )
    .await
}

async fn tag_quotations(
    State(app): State<Sales>,
    headers: HeaderMap,
    body: Result<Json<TagChange>, JsonRejection>,
) -> Response {
    let scope = match scope(&app.auth, &headers, ASSIGN) {
        Ok(scope) => scope,
        Err(status) => return status.into_response(),
    };
    nabs_record_tags::tag(
        app.orders.quotation_tags(),
        scope.tenant,
        scope.organization,
        body,
        |ids| app.orders.existing_quotations(scope, ids),
    )
    .await
}
