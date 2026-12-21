//! Tags on BOMs: one set per product (SKU), shared by its revisions.
use super::{Reply, recipes, require, store};
use crate::{App, PLAN_READ};
use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use mongodb::bson::doc;
use nabs_identity::Scope;
use nabs_record_tags::TagChange;

const ASSIGN: &str = "manufacturing.tag.assign";

pub(super) async fn tag(
    State(app): State<App>,
    headers: HeaderMap,
    body: Result<Json<TagChange>, JsonRejection>,
) -> Response {
    let scope =
        match require(&app, &headers, PLAN_READ).and_then(|_| require(&app, &headers, ASSIGN)) {
            Ok(scope) => scope,
            Err(refusal) => return refusal.into_response(),
        };
    nabs_record_tags::tag(
        &app.bom_tags,
        scope.tenant,
        scope.organization,
        body,
        |skus| existing(&app, scope, skus),
    )
    .await
}

/// The SKUs among `skus` that have a BOM revision in the scope, stored or seeded.
async fn existing(
    app: &App,
    scope: Scope,
    skus: Vec<String>,
) -> mongodb::error::Result<Vec<String>> {
    let legacy = recipes(app, scope, Vec::new())
        .await
        .map_err(|_| mongodb::error::Error::custom("BOM catalog unavailable"))?;
    let mut found: Vec<String> = legacy
        .values()
        .map(|document| document.sku.clone())
        .filter(|sku| skus.contains(sku))
        .collect();
    let mut filter = store::base(scope);
    filter.insert("sku", doc! { "$in": &skus });
    found.extend(
        app.boms
            .distinct("sku", filter)
            .await?
            .into_iter()
            .filter_map(|sku| sku.as_str().map(str::to_owned)),
    );
    Ok(found)
}

/// The tags of these SKUs.
pub(super) async fn of(
    app: &App,
    scope: Scope,
    skus: impl IntoIterator<Item = String>,
) -> Reply<std::collections::BTreeMap<String, Vec<String>>> {
    Ok(app
        .bom_tags
        .of(scope.tenant, scope.organization, skus)
        .await?)
}

/// The SKUs carrying `tag`.
pub(super) async fn tagged(app: &App, scope: Scope, tag: &str) -> Reply<Vec<String>> {
    Ok(app
        .bom_tags
        .tagged(scope.tenant, scope.organization, tag)
        .await?)
}
