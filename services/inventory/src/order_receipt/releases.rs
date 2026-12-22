//! Verify delivery deviations before the transaction. The purchase line, never the
//! caller, identifies the article whose released versions can be received.
use super::{ArticleVersion, Command, order_key, orders, receipt_key, receipts, stock::INITIAL};
use crate::owner_http;
use axum::http::{HeaderMap, StatusCode, header};
use futures_util::{StreamExt, TryStreamExt, stream};
use mongodb::{
    Database,
    bson::{self, Document, doc},
};
use nabs_owner_http::{
    Method, Request, Scope,
    hyper_transport::{JsonResponseError, check_no_store_json_response},
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const LIMIT: usize = 1024 * 1024;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

#[derive(Deserialize)]
struct Versions {
    article_id: Uuid,
    items: Vec<Version>,
}

#[derive(Deserialize)]
struct Version {
    article_id: Uuid,
    id: Uuid,
    label: Option<String>,
    state: String,
}

impl Versions {
    /// A draft has no label yet; it is no release.
    fn only_first(&self) -> bool {
        let mut labels = self.items.iter().filter_map(|item| item.label.as_deref());
        labels.next() == Some(INITIAL) && labels.next().is_none()
    }

    fn checked(
        self,
        article: Uuid,
        mut ids: BTreeSet<Uuid>,
    ) -> Result<Vec<ArticleVersion>, StatusCode> {
        if self.article_id != article {
            return Err(UNAVAILABLE);
        }
        let mut found = Vec::new();
        let mut seen = BTreeSet::new();
        for item in self.items {
            if item.article_id != article || !seen.insert(item.id) {
                return Err(UNAVAILABLE);
            }
            if !ids.remove(&item.id) {
                continue;
            }
            if !matches!(item.state.as_str(), "released" | "spare_parts_only") {
                return Err(StatusCode::CONFLICT);
            }
            let version = ArticleVersion {
                article_id: article,
                version_id: item.id,
                label: item.label.ok_or(UNAVAILABLE)?,
            };
            if !version.valid() {
                return Err(UNAVAILABLE);
            }
            found.push(version);
        }
        if !ids.is_empty() {
            return Err(StatusCode::CONFLICT);
        }
        Ok(found)
    }
}

pub(super) async fn verify(
    db: &Database,
    headers: &HeaderMap,
    command: &mut Command,
) -> Result<(), StatusCode> {
    // A replay uses the original receipt even if the released version has retired.
    let key = receipt_key(command).map_err(|_| UNAVAILABLE)?;
    if receipts(db)
        .find_one(doc! {"_id": key})
        .await
        .map_err(|_| UNAVAILABLE)?
        .is_some()
    {
        return Ok(());
    }
    let scope = Scope {
        tenant_id: command.scope.tenant,
        organization_id: command.scope.organization,
    };
    let key = order_key(
        scope.tenant_id,
        scope.organization_id,
        command.purchase_order_id,
    )
    .map_err(|_| UNAVAILABLE)?;
    let order = orders(db)
        .find_one(doc! {"_id": key})
        .await
        .map_err(|_| UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if !order.consistent() {
        return Err(UNAVAILABLE);
    }
    let mut wanted = BTreeMap::<Uuid, BTreeSet<Uuid>>::new();
    for line in &command.lines {
        let Some(id) = line.version_id else { continue };
        let expected = order
            .lines
            .iter()
            .find(|l| l.line_id == line.line_id)
            .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        let ordered = expected
            .article_version
            .as_ref()
            .ok_or(StatusCode::CONFLICT)?;
        if id == ordered.version_id {
            command.verified.insert(id, ordered.clone());
        } else {
            wanted.entry(ordered.article_id).or_default().insert(id);
        }
    }
    for (id, version) in resolve(headers, scope, wanted).await? {
        if command.verified.insert(id, version).is_some() {
            return Err(UNAVAILABLE);
        }
    }
    Ok(())
}

/// Check version identities against the owning articles with the caller's grants.
pub(crate) async fn resolve(
    headers: &HeaderMap,
    scope: Scope,
    wanted: BTreeMap<Uuid, BTreeSet<Uuid>>,
) -> Result<BTreeMap<Uuid, ArticleVersion>, StatusCode> {
    let mut verified = BTreeMap::new();
    if wanted.is_empty() {
        return Ok(verified);
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let peer = owner_http::peer("master-data:8080", "master-data")?;
    let peer = &peer;
    let batches = stream::iter(wanted)
        .map(|(article, ids)| async move {
            let request = Request {
                method: Method::Get,
                path: format!("/v1/articles/{article}/versions"),
                query: None,
                body: None,
            };
            let reply = peer.send(bearer, scope, request, LIMIT, &[200]).await;
            match check_no_store_json_response::<Versions>(reply, LIMIT, &[200]) {
                Ok(versions) => versions.checked(article, ids),
                Err(JsonResponseError::Status(401)) => Err(StatusCode::UNAUTHORIZED),
                Err(JsonResponseError::Status(403)) => Err(StatusCode::FORBIDDEN),
                Err(JsonResponseError::Status(404)) => Err(StatusCode::CONFLICT),
                Err(_) => Err(UNAVAILABLE),
            }
        })
        .buffer_unordered(8)
        .try_collect::<Vec<_>>()
        .await?;
    for version in batches.into_iter().flatten() {
        if verified.insert(version.version_id, version).is_some() {
            return Err(UNAVAILABLE);
        }
    }
    Ok(verified)
}

/// Whether the first release of an article is its only one, read with the caller's grants. If
/// that cannot be read, nobody knows: false.
pub(crate) async fn only_first(headers: &HeaderMap, scope: Scope, article: Uuid) -> bool {
    let answer = async {
        let bearer = headers.get(header::AUTHORIZATION)?;
        let request = Request {
            method: Method::Get,
            path: format!("/v1/articles/{article}/versions"),
            query: None,
            body: None,
        };
        let peer = owner_http::peer("master-data:8080", "master-data").ok()?;
        let reply = peer.send(bearer, scope, request, LIMIT, &[200]).await;
        check_no_store_json_response::<Versions>(reply, LIMIT, &[200]).ok()
    };
    let Some(versions) = answer.await else {
        tracing::warn!(%article, "Inventory could not read the releases of a built article");
        return false;
    };
    versions.article_id == article && versions.only_first()
}

/// Stock kept before article versions counts as the first release. When neither the
/// purchase line nor the delivered release is that release, look it up beforehand.
pub(super) async fn initials(
    db: &Database,
    headers: &HeaderMap,
    command: &mut Command,
) -> Result<(), StatusCode> {
    let key = receipt_key(command).map_err(|_| UNAVAILABLE)?;
    if receipts(db)
        .find_one(doc! {"_id": key})
        .await
        .map_err(|_| UNAVAILABLE)?
        .is_some()
    {
        return Ok(());
    }
    let (tenant, organization) = (command.scope.tenant, command.scope.organization);
    let key =
        order_key(tenant, organization, command.purchase_order_id).map_err(|_| UNAVAILABLE)?;
    let Some(order) = orders(db)
        .find_one(doc! {"_id": key})
        .await
        .map_err(|_| UNAVAILABLE)?
    else {
        return Ok(());
    };
    let mut skus = BTreeSet::new();
    for received in &command.lines {
        let Some(line) = order.lines.iter().find(|l| l.line_id == received.line_id) else {
            continue;
        };
        let actual = match received.version_id {
            Some(id) => command.verified.get(&id),
            None => line.article_version.as_ref(),
        };
        let Some(balance) = db
            .collection::<Document>("balances")
            .find_one(doc! {"_id": &line.stock})
            .await
            .map_err(|_| UNAVAILABLE)?
        else {
            continue;
        };
        let pool = super::stock::Pool::read(&balance).map_err(|_| UNAVAILABLE)?;
        if pool.needs_initial(actual) {
            skus.insert(line.sku.clone());
        }
    }
    let skus: Vec<String> = skus.into_iter().collect();
    for (sku, version) in initial(headers, (tenant, organization), &skus).await? {
        let version = bson::from_document(version).map_err(|_| UNAVAILABLE)?;
        command.initial.insert(sku, version);
    }
    Ok(())
}

/// The first release of each article, as the explicit stock migration assigns it.
#[derive(Deserialize)]
pub(crate) struct Initials {
    pub(crate) tenant_id: Uuid,
    pub(crate) organization_id: Uuid,
    pub(crate) items: Vec<Initial>,
}

#[derive(Deserialize)]
pub(crate) struct Initial {
    pub(crate) sku: String,
    pub(crate) article_id: Uuid,
    pub(crate) version_id: Uuid,
}

impl Initials {
    pub(crate) fn checked(
        self,
        (tenant, organization): (Uuid, Uuid),
        skus: &[String],
    ) -> Result<BTreeMap<String, Document>, StatusCode> {
        let mut versions = BTreeMap::new();
        let mut articles = BTreeSet::new();
        let mut ids = BTreeSet::new();
        if (self.tenant_id, self.organization_id) != (tenant, organization) {
            return Err(UNAVAILABLE);
        }
        for item in self.items {
            if !skus.contains(&item.sku)
                || versions.contains_key(&item.sku)
                || item.article_id.is_nil()
                || item.version_id.is_nil()
                || !articles.insert(item.article_id)
                || !ids.insert(item.version_id)
            {
                return Err(UNAVAILABLE);
            }
            let version = ArticleVersion {
                article_id: item.article_id,
                version_id: item.version_id,
                label: INITIAL.into(),
            };
            versions.insert(item.sku, version.document());
        }
        Ok(versions)
    }
}

/// Look up the first release of each SKU with the caller's grants.
pub(crate) async fn initial(
    headers: &HeaderMap,
    (tenant, organization): (Uuid, Uuid),
    skus: &[String],
) -> Result<BTreeMap<String, Document>, StatusCode> {
    if skus.is_empty() {
        return Ok(BTreeMap::new());
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let scope = Scope {
        tenant_id: tenant,
        organization_id: organization,
    };
    let request = Request {
        method: Method::Get,
        path: "/v1/articles:initial-versions".into(),
        query: Some(serde_json::json!({"skus": skus.join(",")})),
        body: None,
    };
    let peer = owner_http::peer("master-data:8080", "master-data")?;
    let reply = peer.send(bearer, scope, request, 16384, &[200]).await;
    match check_no_store_json_response::<Initials>(reply, 16384, &[200]) {
        Ok(versions) => versions.checked((tenant, organization), skus),
        Err(JsonResponseError::Status(401)) => Err(StatusCode::UNAUTHORIZED),
        Err(JsonResponseError::Status(403)) => Err(StatusCode::FORBIDDEN),
        Err(_) => Err(UNAVAILABLE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_known_release_of_the_ordered_article_is_evidence() {
        let article = Uuid::from_u128(1);
        let id = Uuid::from_u128(2);
        let check = |owner, state: &str, wanted| {
            Versions {
                article_id: article,
                items: vec![Version {
                    article_id: owner,
                    id,
                    label: Some("v1.4".into()),
                    state: state.into(),
                }],
            }
            .checked(article, BTreeSet::from([wanted]))
        };
        assert_eq!(check(article, "released", id).unwrap()[0].label, "v1.4");
        assert!(check(article, "draft", id).is_err());
        assert!(check(article, "discontinued", id).is_err());
        assert!(check(id, "released", id).is_err());
        assert!(check(article, "released", article).is_err());
    }
}
