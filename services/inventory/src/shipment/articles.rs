//! Which shipped articles are serial-numbered, as Master Data says, read with the caller's
//! token and scope. An SKU Master Data does not know (a Manufacturing product) has no serial
//! numbers.
use crate::owner_http;
use axum::http::{HeaderMap, StatusCode, header};
use futures_util::{StreamExt, TryStreamExt, stream};
use nabs_identity::Scope;
use nabs_owner_http::{
    Method, Request, Scope as OwnerScope,
    hyper_transport::{JsonResponseError, check_no_store_json_response},
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const MASTER_DATA: (&str, &str) = ("master-data:8080", "master-data");
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const PARALLEL_LOOKUPS: usize = 8;

/// The parts of a Master Data Article Inventory reads.
#[derive(Deserialize)]
struct Article {
    #[serde(default)]
    id: Option<Uuid>,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    sku: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    commercial: Option<Commercial>,
    #[serde(default)]
    current_version: Option<Version>,
}

#[derive(Deserialize)]
struct Version {
    id: Uuid,
}

#[derive(Deserialize)]
struct Commercial {
    #[serde(default)]
    serial_numbered: bool,
    #[serde(default)]
    lot_tracked: bool,
    #[serde(default)]
    kind: String,
}

/// What Inventory needs to know about an article.
#[derive(Clone, Default)]
pub(crate) struct Known {
    pub(crate) article: Option<Uuid>,
    pub(crate) version: Option<Uuid>,
    pub(crate) name: String,
    pub(crate) serial_numbered: bool,
    pub(crate) lot_tracked: bool,
    /// Work by the hour or at a flat rate: nothing to put on a shelf.
    pub(crate) service: bool,
}

/// The SKUs among `skus` whose units ship with serial numbers.
pub(crate) async fn serial_numbered(
    headers: &HeaderMap,
    scope: Scope,
    skus: BTreeSet<String>,
) -> Result<BTreeSet<String>, StatusCode> {
    let mut found = known(headers, scope, skus).await?;
    found.retain(|_, article| article.serial_numbered);
    Ok(found.into_keys().collect())
}

/// Refuses a first stock for a number no article has, since nobody would find it, and for a
/// service, which has no stock. A Manufacturing product, named with its revision, may be unknown
/// to Master Data.
pub(crate) async fn stockable(
    headers: &HeaderMap,
    scope: Scope,
    sku: &str,
    revision: Option<&str>,
) -> Result<(), StatusCode> {
    if revision.is_some() {
        return Ok(());
    }
    let known = known(headers, scope, BTreeSet::from([sku.to_owned()])).await?;
    if known.values().all(|article| article.service) {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(())
}

/// The articles among `skus` that Master Data knows.
pub(crate) async fn known(
    headers: &HeaderMap,
    scope: Scope,
    skus: BTreeSet<String>,
) -> Result<BTreeMap<String, Known>, StatusCode> {
    if skus.is_empty() {
        return Ok(BTreeMap::new());
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let scope = OwnerScope {
        tenant_id: scope.tenant,
        organization_id: scope.organization,
    };
    let peer = owner_http::peer(MASTER_DATA.0, MASTER_DATA.1)?;
    let peer = &peer;
    let found = stream::iter(skus)
        .map(|sku| async move {
            let request = Request {
                method: Method::Get,
                path: "/v1/articles:find-by-sku".into(),
                query: Some(serde_json::json!({ "sku": &sku })),
                body: None,
            };
            let reply = peer
                .send(bearer, scope, request, MAX_RESPONSE_BYTES, &[200])
                .await;
            match check_no_store_json_response::<Article>(reply, MAX_RESPONSE_BYTES, &[200]) {
                Ok(article) => checked(article, scope, &sku).map(|known| Some((sku, known))),
                Err(JsonResponseError::Status(404)) => Ok(None),
                Err(JsonResponseError::Status(401)) => Err(StatusCode::UNAUTHORIZED),
                Err(JsonResponseError::Status(403)) => Err(StatusCode::FORBIDDEN),
                Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
            }
        })
        .buffer_unordered(PARALLEL_LOOKUPS)
        .try_collect::<Vec<_>>()
        .await?;
    Ok(found.into_iter().flatten().collect())
}

/// The article number and name of each ID. What Master Data does not say to this caller is left
/// out: the parts are Inventory's fact, their names only make them readable.
pub(crate) async fn names(
    headers: &HeaderMap,
    scope: Scope,
    ids: BTreeSet<String>,
) -> BTreeMap<String, (String, String)> {
    let (Some(bearer), Ok(peer)) = (
        headers.get(header::AUTHORIZATION),
        owner_http::peer(MASTER_DATA.0, MASTER_DATA.1),
    ) else {
        return BTreeMap::new();
    };
    let scope = OwnerScope {
        tenant_id: scope.tenant,
        organization_id: scope.organization,
    };
    let peer = &peer;
    stream::iter(ids)
        .map(|id| async move {
            let request = Request {
                method: Method::Get,
                path: format!("/v1/articles/{id}"),
                query: None,
                body: None,
            };
            let reply = peer
                .send(bearer, scope, request, MAX_RESPONSE_BYTES, &[200])
                .await;
            check_no_store_json_response::<Article>(reply, MAX_RESPONSE_BYTES, &[200])
                .ok()
                .filter(|article| {
                    (article.tenant_id, article.organization_id)
                        == (scope.tenant_id, scope.organization_id)
                })
                .map(|article| (id, (article.sku, article.name)))
        })
        .buffer_unordered(PARALLEL_LOOKUPS)
        .filter_map(|found| async move { found })
        .collect()
        .await
}

fn checked(article: Article, scope: OwnerScope, sku: &str) -> Result<Known, StatusCode> {
    if (article.tenant_id, article.organization_id) != (scope.tenant_id, scope.organization_id)
        || article.sku != sku
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let commercial = article.commercial.as_ref();
    Ok(Known {
        article: article.id,
        version: article.current_version.map(|version| version.id),
        name: article.name,
        serial_numbered: commercial.is_some_and(|known| known.serial_numbered),
        lot_tracked: commercial.is_some_and(|known| known.lot_tracked),
        service: commercial.is_some_and(|known| known.kind == "service"),
    })
}
