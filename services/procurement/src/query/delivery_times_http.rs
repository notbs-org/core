//! How long an article really took to arrive. A read without prices; the rule is in
//! `order_purchasing::delivery_times`.
use super::{Api, LOOKUP_TIMEOUT, bounded, purchase_identity};
use crate::{
    Scope,
    order_purchasing::delivery_times::{DeliveryTimes, delivery_times},
};
use axum::{
    Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use serde::Deserialize;
use tokio::time::Instant;

pub(super) fn routes() -> Router<Api> {
    Router::new().route("/v1/procurement/delivery-times", get(read))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asked {
    sku: String,
}

async fn read(
    State(api): State<Api>,
    headers: HeaderMap,
    query: Result<Query<Asked>, QueryRejection>,
) -> Result<Json<DeliveryTimes>, StatusCode> {
    let scope: Scope = purchase_identity(&api.auth, &headers, false)?.into();
    let Query(Asked { sku }) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    if !nabs_article_code::is_valid(&sku) {
        return Err(StatusCode::BAD_REQUEST);
    }
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let deliveries = api
                .order_purchases
                .deliveries(scope, &sku)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            Ok(Json(delivery_times(sku, deliveries)))
        },
    )
    .await
}
