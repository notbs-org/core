//! Reference revisions: released structures known to be right, that the plausibility check
//! compares other revisions of the same family with.
use super::{
    Api, RELEASE, Reply, Summary, body,
    model::{BomDoc, Status},
    path_key,
    plausibility::valid_family,
    query, require, store, within,
};
use crate::{App, PLAN_READ};
use axum::{
    Json,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, Uri},
};
use mongodb::bson::{DateTime, Uuid as BsonUuid, doc};
use serde::{Deserialize, Serialize};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Mark {
    family: Option<String>,
}

/// Marks a released revision as reference of `family`, by default of its own article.
pub(super) async fn mark(
    State(app): State<App>,
    Path((sku, revision)): Path<(String, String)>,
    request: Request,
) -> Reply<Json<Summary>> {
    let headers = request.headers().clone();
    let scope = require(&app, &headers, RELEASE)?;
    let key = path_key(&sku, &revision)?;
    let command: Mark = body(request).await?;
    let family = command.family.unwrap_or_else(|| key.0.clone());
    if !valid_family(&family) {
        return Err(Api::invalid(
            "invalid_family",
            "family has 1 to 64 printable characters",
        ));
    }
    within(async {
        let mut document = released_stored(&app, scope, &key.0, &key.1).await?;
        let reference = super::model::Reference {
            family,
            marked_by: BsonUuid::from_bytes(*scope.actor.as_bytes()),
            marked_at: DateTime::now(),
        };
        let set = mongodb::bson::to_bson(&reference).map_err(|_| {
            Api::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "encoding_failed",
                "The reference could not be stored",
            )
        })?;
        let mut filter = store::pin(scope, &key.0, &key.1);
        filter.insert("status", Status::Released.name());
        app.boms
            .update_one(filter, doc! { "$set": { "reference": set } })
            .await?;
        document.reference = Some(reference);
        Ok(Json(Summary::new(&document, None)))
    })
    .await
}

pub(super) async fn unmark(
    State(app): State<App>,
    Path((sku, revision)): Path<(String, String)>,
    headers: HeaderMap,
) -> Reply<StatusCode> {
    let scope = require(&app, &headers, RELEASE)?;
    let key = path_key(&sku, &revision)?;
    within(async {
        released_stored(&app, scope, &key.0, &key.1).await?;
        app.boms
            .update_one(
                store::pin(scope, &key.0, &key.1),
                doc! { "$unset": { "reference": "" } },
            )
            .await?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Only released revisions authored through this API can be references; seeded ones are fixed.
async fn released_stored(
    app: &App,
    scope: nabs_identity::Scope,
    sku: &str,
    revision: &str,
) -> Reply<BomDoc> {
    let document = store::get(&app.boms, scope, sku, revision)
        .await?
        .ok_or_else(|| Api::not_found("No such stored BOM revision"))?;
    if document.status != Status::Released {
        return Err(Api::conflict(
            "not_released",
            "Only a released revision can be a reference",
        ));
    }
    Ok(document)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListQuery {
    family: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Listing {
    items: Vec<Summary>,
}

/// Every reference revision, or those of one family, by family and identifier.
pub(super) async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
) -> Reply<Json<Listing>> {
    let scope = require(&app, &headers, PLAN_READ)?;
    let params: ListQuery = query(&uri)?;
    let mut filter = store::base(scope);
    match &params.family {
        Some(family) if !valid_family(family) => {
            return Err(Api::new(
                StatusCode::BAD_REQUEST,
                "invalid_query",
                "family has 1 to 64 printable characters",
            ));
        }
        Some(family) => {
            filter.insert("reference.family", family);
        }
        None => {
            filter.insert("reference", doc! { "$exists": true });
        }
    }
    within(async {
        let mut found = app
            .boms
            .find(filter)
            .sort(doc! { "reference.family": 1, "sku": 1, "revision": 1 })
            .limit(200)
            .projection(doc! { "lines": 0 })
            .await?;
        let mut items = Vec::new();
        while found.advance().await? {
            let document: BomDoc = found.deserialize_current()?;
            items.push(Summary::new(&document, None));
        }
        Ok(Json(Listing { items }))
    })
    .await
}
