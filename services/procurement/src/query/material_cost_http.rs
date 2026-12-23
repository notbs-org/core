//! What the material a Sales order used has cost. A read; the rule is in
//! `order_purchasing::material_cost`. Every figure in it is a purchase price, so
//! `prices::layer` refuses it to whoever may not see them.
use super::{
    Api, LOOKUP_TIMEOUT, authorize, bounded,
    order_purchasing_http::{ARTICLE_READ_PERMISSION, bearer, id, reader},
};
use crate::order_purchasing::{
    material_cost::{MaterialCost, Price, from_stock, material_cost},
    owners,
};
use crate::supplier_invoices::store::Store;
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use futures_util::{StreamExt, TryStreamExt, stream};
use std::collections::HashMap;
use tokio::time::Instant;

const PARALLEL_LOOKUPS: usize = 8;

pub(super) fn routes(invoices: Store) -> Router<Api> {
    Router::new()
        .route(super::prices::MATERIAL_COST, get(read))
        .layer(Extension(invoices))
}

async fn read(
    State(api): State<Api>,
    Extension(invoices): Extension<Store>,
    headers: HeaderMap,
    Path(order_id): Path<String>,
) -> Result<Json<MaterialCost>, StatusCode> {
    let scope = reader(&api, &headers, false)?;
    authorize(&api.auth, &headers, ARTICLE_READ_PERMISSION)?;
    let order_id = id(&order_id)?;
    let bearer = bearer(&headers)?;
    let deadline = Instant::now() + LOOKUP_TIMEOUT;
    bounded(&api.operations.clone(), deadline, async move {
        let used = api
            .inventory
            .used_material(&bearer, scope, order_id)
            .await?;
        let bought = api.order_purchases.bought_for(scope, order_id).await?;
        let stock = from_stock(&used.lines, &bought);
        let mut prices: HashMap<String, Price> = stream::iter(stock.clone())
            .map(|line| {
                let store = api.order_purchases.clone();
                async move { store.price_before(scope, line).await }
            })
            .buffer_unordered(PARALLEL_LOOKUPS)
            .try_filter_map(|found| async move { Ok(found) })
            .try_collect()
            .await?;
        let agreed = bought
            .iter()
            .map(|line| &line.agreed)
            .chain(prices.values().filter_map(|price| price.agreed.as_ref()));
        let billed = invoices
            .billed(scope, agreed.map(|agreed| agreed.order.id))
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let never_bought: Vec<String> = stock
            .iter()
            .filter(|line| !prices.contains_key(&line.sku))
            .map(|line| line.sku.clone())
            .collect();
        let articles = owners::articles(&bearer, scope, never_bought.into_iter()).await?;
        prices.extend(articles.into_iter().filter_map(|(sku, facts)| {
            let facts = facts?;
            let price = Price {
                name: facts.name,
                unit_price: facts.purchase_price,
                agreed: None,
            };
            Some((sku, price))
        }));
        material_cost(order_id, &used.lines, &bought, &prices, &billed)
            .map(Json)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    })
    .await
}
