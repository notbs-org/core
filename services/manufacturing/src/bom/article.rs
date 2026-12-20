use axum::http::{HeaderValue, StatusCode};
use nabs_article_catalog::{
    Article, AsyncClient, CATALOG_PATH, CatalogOptions, CatalogRequest, ClientError, Lifecycle,
    NewDocumentUse, OwnerError, Scope as OwnerScope,
};
use nabs_identity::Scope;
use nabs_owner_http::{
    Method, Request,
    hyper_transport::{
        Error as TransportError, JsonResponseError, Peer, check_no_store_json_response,
    },
};
use serde::Deserialize;
use std::{collections::BTreeMap, env, sync::OnceLock, time::Duration};
use tokio::task::JoinSet;
use uuid::Uuid;

const CONCURRENT_LOOKUPS: usize = 8;

/// Where Manufacturing reaches the Article owner; override it for a standalone run.
pub(crate) fn peer() -> Option<&'static Peer> {
    static PEER: OnceLock<Option<Peer>> = OnceLock::new();
    PEER.get_or_init(|| {
        let configured = env::var("MANUFACTURING_MASTER_DATA_ADDR").unwrap_or_default();
        let (host, port) = configured
            .rsplit_once(':')
            .and_then(|(host, port)| Some((host, port.parse::<u16>().ok()?)))
            .filter(|(host, _)| !host.is_empty())
            .unwrap_or(("master-data", 8080));
        // The enclosing BOM operation still bounds the complete batch of lookups.
        Peer::new(&format!("{host}:{port}"), host, Duration::from_secs(10)).ok()
    })
    .as_ref()
}

fn client(bearer: &HeaderValue, scope: Scope) -> Result<AsyncClient<'_>, StatusCode> {
    Ok(AsyncClient::new(
        peer().ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        bearer,
        owner_scope(scope),
    ))
}

pub(crate) fn owner_scope(scope: Scope) -> OwnerScope {
    OwnerScope {
        tenant_id: scope.tenant,
        organization_id: scope.organization,
    }
}

fn owner_status(error: ClientError<TransportError>) -> StatusCode {
    match error {
        ClientError::Owner(OwnerError::Unauthorized) => StatusCode::UNAUTHORIZED,
        ClientError::Owner(OwnerError::Forbidden) => StatusCode::FORBIDDEN,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

#[derive(Deserialize)]
pub(crate) struct StockRoles {
    article_id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    pub(crate) revision: i32,
    pub(crate) stock: StockUnit,
}

#[derive(Deserialize)]
pub(crate) struct StockUnit {
    pub(crate) unit: String,
    pub(crate) increment: String,
}

/// Read the stock configuration of the exact Article pinned by the BOM.
/// A BOM expressed in EA is not by itself evidence that this Article stocks in EA.
pub(crate) async fn whole_ea_revision(
    bearer: &HeaderValue,
    scope: Scope,
    article: Uuid,
) -> Result<i32, StatusCode> {
    let roles = stock_roles(bearer, scope, article).await?;
    if roles.stock.unit != "EA" || roles.stock.increment != "1" {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    Ok(roles.revision)
}

pub(crate) async fn stock_roles(
    bearer: &HeaderValue,
    scope: Scope,
    article: Uuid,
) -> Result<StockRoles, StatusCode> {
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let limit = 4096;
    let reply = peer()
        .ok_or(unavailable)?
        .send(
            bearer,
            owner_scope(scope),
            Request {
                method: Method::Get,
                path: format!("/v1/articles/{article}/unit-roles"),
                query: None,
                body: None,
            },
            limit,
            &[200],
        )
        .await;
    let roles: StockRoles =
        check_no_store_json_response(reply, limit, &[200]).map_err(|error| match error {
            JsonResponseError::Status(401) => StatusCode::UNAUTHORIZED,
            JsonResponseError::Status(403) => StatusCode::FORBIDDEN,
            JsonResponseError::Status(404) => StatusCode::UNPROCESSABLE_ENTITY,
            _ => unavailable,
        })?;
    if roles.article_id != article
        || roles.tenant_id != scope.tenant
        || roles.organization_id != scope.organization
        || roles.revision < 1
    {
        return Err(unavailable);
    }
    Ok(roles)
}

/// The caller bounds the complete series of lookups with one deadline.
pub(crate) async fn lookup(
    bearer: &HeaderValue,
    scope: Scope,
    sku: &str,
) -> Result<Article, StatusCode> {
    match client(bearer, scope)?.find_by_sku(sku).await {
        Ok(detail) => Ok(detail.article),
        Err(ClientError::Owner(OwnerError::NotFound)) => Err(StatusCode::UNPROCESSABLE_ENTITY),
        Err(error) => Err(owner_status(error)),
    }
}

/// What the Article owner currently says about an Article.
#[derive(Clone, Debug)]
pub(crate) struct Facts {
    pub(crate) id: Uuid,
    pub(crate) name: String,
    pub(crate) lifecycle: Lifecycle,
    pub(crate) new_document_use: NewDocumentUse,
    pub(crate) replacement_count: u32,
}

/// Reads the exact SKU from the Article catalog; `None` means no such Article in the scope.
pub(crate) async fn facts(
    bearer: &HeaderValue,
    scope: Scope,
    sku: &str,
) -> Result<Option<Facts>, StatusCode> {
    if super::valid_sku(sku) && sku.bytes().all(|byte| byte == b'-') {
        return reject_hyphen_only_catalog_query(bearer, scope, sku).await;
    }
    let request = CatalogRequest::new(CatalogOptions {
        query: Some(sku.to_owned()),
        limit: Some(10),
        ..CatalogOptions::default()
    })
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let page = client(bearer, scope)?
        .catalog(&request)
        .await
        .map_err(owner_status)?;
    Ok(page
        .page
        .items
        .into_iter()
        .find(|item| item.article.sku == sku)
        .map(|item| Facts {
            id: item.article.id,
            name: item.article.name,
            lifecycle: item.management.facts.lifecycle,
            new_document_use: item.management.new_document_use,
            replacement_count: item.management.replacement_count,
        }))
}

/// An all-hyphen SKU is valid for exact lookup, but has no catalog search terms.
/// The SDK rejects it locally; Master Data authorizes it before returning 422.
/// Keep that owner decision observable even when the local policy permits the call.
async fn reject_hyphen_only_catalog_query(
    bearer: &HeaderValue,
    scope: Scope,
    sku: &str,
) -> Result<Option<Facts>, StatusCode> {
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let request = Request::encode(
        Method::Post,
        CATALOG_PATH.into(),
        Some(&serde_json::json!({ "query": sku, "limit": 10 })),
    )
    .map_err(|_| unavailable)?;
    let reply = peer()
        .ok_or(unavailable)?
        .send(bearer, owner_scope(scope), request, 65_536, &[401, 403])
        .await
        .map_err(|_| unavailable)?;
    Err(owner_status(ClientError::Owner(OwnerError::from_status(
        reply.response.status,
    ))))
}

/// Looks up distinct SKUs with bounded concurrency; one failure fails the batch.
pub(crate) async fn facts_many(
    bearer: &HeaderValue,
    scope: Scope,
    skus: &[String],
) -> Result<BTreeMap<String, Option<Facts>>, StatusCode> {
    let mut found = BTreeMap::new();
    for chunk in skus.chunks(CONCURRENT_LOOKUPS) {
        let mut tasks = JoinSet::new();
        for sku in chunk {
            let (bearer, sku) = (bearer.clone(), sku.clone());
            tasks.spawn(async move { (sku.clone(), facts(&bearer, scope, &sku).await) });
        }
        while let Some(joined) = tasks.join_next().await {
            let (sku, result) = joined.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            found.insert(sku, result?);
        }
    }
    Ok(found)
}

/// One Master Data call for the import: the status and the JSON body, if any.
async fn exchange(
    bearer: &HeaderValue,
    scope: Scope,
    method: Method,
    path: &str,
    payload: Option<&serde_json::Value>,
) -> Result<(u16, serde_json::Value), StatusCode> {
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let request = Request::encode(method, path.to_owned(), payload).map_err(|_| unavailable)?;
    let reply = peer()
        .ok_or(unavailable)?
        .send(
            bearer,
            owner_scope(scope),
            request,
            262_144,
            &[200, 201, 404, 409, 422],
        )
        .await
        .map_err(|_| unavailable)?;
    let status = reply.response.status;
    match status {
        401 => Err(StatusCode::UNAUTHORIZED),
        403 => Err(StatusCode::FORBIDDEN),
        200 | 201 | 404 | 409 | 422 => Ok((
            status,
            serde_json::from_slice(&reply.response.body).unwrap_or(serde_json::Value::Null),
        )),
        _ => Err(unavailable),
    }
}

/// The Article with this exact SKU as Master Data returns it, commercial facts included.
pub(crate) async fn find_by_sku(
    bearer: &HeaderValue,
    scope: Scope,
    sku: &str,
) -> Result<Option<serde_json::Value>, StatusCode> {
    let query = serde_json::json!({ "sku": sku });
    match exchange(
        bearer,
        scope,
        Method::Get,
        "/v1/articles:find-by-sku",
        Some(&query),
    )
    .await?
    {
        (200, article) if article["sku"] == sku => Ok(Some(article)),
        (404, _) => Ok(None),
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

/// Registers an active Article; `None` when another request registered the SKU first.
pub(crate) async fn register(
    bearer: &HeaderValue,
    scope: Scope,
    sku: &str,
    name: &str,
) -> Result<Option<serde_json::Value>, StatusCode> {
    let body = serde_json::json!({ "sku": sku, "name": name });
    match exchange(
        bearer,
        scope,
        Method::Post,
        "/v1/articles:register",
        Some(&body),
    )
    .await?
    {
        (201, article) => Ok(Some(article)),
        (409, _) => Ok(None),
        (422, _) => Err(StatusCode::UNPROCESSABLE_ENTITY),
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

/// Replaces the commercial facts; `Err(409)` when the Article changed meanwhile, `Err(422)`
/// when Master Data refuses the values.
pub(crate) async fn set_commercial(
    bearer: &HeaderValue,
    scope: Scope,
    article: Uuid,
    body: &serde_json::Value,
) -> Result<Result<(), u16>, StatusCode> {
    let path = format!("/v1/articles/{article}/set-commercial");
    match exchange(bearer, scope, Method::Post, &path, Some(body)).await? {
        (200, _) => Ok(Ok(())),
        (status @ (404 | 409 | 422), _) => Ok(Err(status)),
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

/// The supplier with exactly this business code.
pub(crate) async fn supplier(
    bearer: &HeaderValue,
    scope: Scope,
    code: &str,
) -> Result<Option<Uuid>, StatusCode> {
    let query = serde_json::json!({ "role": "supplier", "query": code, "limit": 50 });
    match exchange(bearer, scope, Method::Get, "/v1/partners", Some(&query)).await? {
        (200, page) => Ok(page["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|partner| partner["code"].as_str() == Some(code))
            .and_then(|partner| partner["id"].as_str())
            .and_then(|id| Uuid::try_parse(id).ok())),
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}
