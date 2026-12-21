//! The sales price catalog: the products a company sells, one price per product revision.

use crate::{App, PLAN_READ, authorize};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::get,
};
use mongodb::{Collection, bson::doc};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
pub(crate) struct Record {
    catalog: Catalog,
}

#[derive(Deserialize)]
struct Catalog {
    #[serde(default)]
    products: Vec<Product>,
}

#[derive(Deserialize, Serialize)]
struct Product {
    sku: String,
    name: String,
    revision: String,
    price_eur: String,
}

pub(crate) fn collection(database: &mongodb::Database) -> Collection<Record> {
    database.collection("catalogs")
}

pub(crate) fn routes() -> Router<App> {
    Router::new().route("/v1/manufacturing/products", get(products))
}

async fn products(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<Json<Vec<Product>>, StatusCode> {
    let scope = authorize(&app.auth, &headers, PLAN_READ)?;
    let id =
        doc! { "tenant": scope.tenant.to_string(), "organization": scope.organization.to_string() };
    app.catalogs
        .find_one(doc! { "_id": id })
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map(|record| Json(record.catalog.products))
        .ok_or(StatusCode::NOT_FOUND)
}
