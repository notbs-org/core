use super::{
    intent::{Intent, PartnerRole},
    quote::Handoff,
};
use axum::http::{HeaderValue, Method, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use nabs_identity::{ORGANIZATION_HEADER, Scope, TENANT_HEADER};
use serde_json::Value;
use std::{net::SocketAddr, time::Duration};
use tokio::{net::TcpStream, task::JoinSet, time::timeout};
use uuid::Uuid;

const OWNER_TIMEOUT: Duration = Duration::from_secs(6);
/// An owner reads the whole list to count it.
const COUNT_TIMEOUT: Duration = Duration::from_secs(30);
/// A page of 50 orders with 50 lines each is about 1.5 MB.
const MAX_OWNER_BYTES: usize = 4 * 1024 * 1024;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const QUOTE_PREVIEW: &str = "/v1/procurement/supplier-quote-draft-preview/policy-versioned";
const ARTICLE_SEARCH: &str = "/v1/articles:search";
const PARTNER_SEARCH: &str = "/v1/partners:search";
const SEARCH_LIMIT: usize = 10;
const DOCUMENT_SEARCH: &str = "/v1/documents/search";

pub(super) enum ArticleRanking {
    Literal,
    ExactSkuFirst,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owner {
    Registry,
    MasterData,
    Inventory,
    Sales,
    Procurement,
    Manufacturing,
    Documents,
}

impl Owner {
    pub(super) const fn service(self) -> &'static str {
        match self {
            Self::Registry => "registry",
            Self::MasterData => "master-data",
            Self::Inventory => "inventory",
            Self::Sales => "sales",
            Self::Procurement => "procurement",
            Self::Manufacturing => "manufacturing",
            Self::Documents => "documents",
        }
    }
}

pub(super) struct Owners {
    master_data: SocketAddr,
    inventory: SocketAddr,
    procurement: Option<SocketAddr>,
    sales: Option<SocketAddr>,
    manufacturing: Option<SocketAddr>,
    documents: Option<SocketAddr>,
    /// Registry's own records that commands are prepared from.
    time: Option<super::working_time::Store>,
    notes: Option<super::partner_notes::Store>,
}

/// An owner's answer to a command, passed through to the person who confirmed it.
pub(super) struct Delivered {
    pub(super) status: StatusCode,
    /// The owner's JSON body; `Null` when it sent none or no JSON.
    pub(super) body: Value,
}

pub(super) struct Read {
    target: SocketAddr,
    pub(super) evidence: String,
    missing: Missing,
}

#[derive(Clone, Copy)]
pub(super) enum Missing {
    Article,
    StockEvidence,
}

pub(super) enum Observation {
    Answer(Value),
    Missing(Missing),
}

impl Owners {
    pub(super) fn new(
        master_data: SocketAddr,
        inventory: SocketAddr,
        procurement: Option<SocketAddr>,
        sales: Option<SocketAddr>,
        manufacturing: Option<SocketAddr>,
        documents: Option<SocketAddr>,
    ) -> Option<Self> {
        [master_data, inventory]
            .into_iter()
            .chain(procurement)
            .chain(sales)
            .chain(manufacturing)
            .chain(documents)
            .all(|address| address.ip().is_loopback() && address.port() != 0)
            .then_some(Self {
                master_data,
                inventory,
                procurement,
                sales,
                manufacturing,
                documents,
                time: None,
                notes: None,
            })
    }

    pub(super) fn with_time(mut self, time: Option<super::working_time::Store>) -> Self {
        self.time = time;
        self
    }

    pub(super) fn time(&self) -> Option<&super::working_time::Store> {
        self.time.as_ref()
    }

    pub(super) fn with_notes(mut self, notes: Option<super::partner_notes::Store>) -> Self {
        self.notes = notes;
        self
    }

    pub(super) fn notes(&self) -> Option<&super::partner_notes::Store> {
        self.notes.as_ref()
    }

    fn address(&self, owner: Owner) -> Option<SocketAddr> {
        match owner {
            Owner::Registry => None,
            Owner::MasterData => Some(self.master_data),
            Owner::Inventory => Some(self.inventory),
            Owner::Sales => self.sales,
            Owner::Procurement => self.procurement,
            Owner::Manufacturing => self.manufacturing,
            Owner::Documents => self.documents,
        }
    }

    /// Whether the operator configured this owner for the workspace.
    pub(super) fn serves(&self, owner: Owner) -> bool {
        self.address(owner).is_some()
    }

    pub(super) fn quote_enabled(&self) -> bool {
        self.procurement.is_some()
    }

    pub(super) async fn search_articles(
        &self,
        text: &str,
        ranking: ArticleRanking,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<(String, Value, bool), StatusCode> {
        let mut body = serde_json::json!({"query": text, "limit": SEARCH_LIMIT});
        if matches!(ranking, ArticleRanking::ExactSkuFirst) {
            body["exact_sku_first"] = Value::Bool(true);
        }
        self.search(ARTICLE_SEARCH, body, scope, bearer).await
    }

    pub(super) async fn search_partners(
        &self,
        role: PartnerRole,
        text: &str,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<(String, Value, bool), StatusCode> {
        self.search(
            PARTNER_SEARCH,
            serde_json::json!({
                "query": text, "role": role, "limit": SEARCH_LIMIT
            }),
            scope,
            bearer,
        )
        .await
    }

    /// Documents' answer to a passage search, with the caller's own credentials. The
    /// retrieval provider in `knowledge` checks its shape.
    pub(super) async fn search_documents(
        &self,
        text: &str,
        keywords_only: bool,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<(String, Value), StatusCode> {
        let target = self.documents.ok_or(UNAVAILABLE)?;
        let mut body = serde_json::json!({"query": text, "limit": super::knowledge::MAX_PASSAGES});
        if keywords_only {
            body["ranking"] = "keyword".into();
        }
        let body = serde_json::to_vec(&body).map_err(|_| UNAVAILABLE)?;
        let request =
            Request::post(DOCUMENT_SEARCH).header(header::CONTENT_TYPE, "application/json");
        let data = observe(target, request, body.into(), scope, bearer)
            .await
            .map_err(|status| match status {
                StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::UNPROCESSABLE_ENTITY => status,
                _ => UNAVAILABLE,
            })?;
        Ok((DOCUMENT_SEARCH.to_owned(), data))
    }

    async fn search(
        &self,
        path: &'static str,
        body: Value,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<(String, Value, bool), StatusCode> {
        let body = serde_json::to_vec(&body).map_err(|_| UNAVAILABLE)?;
        let request = Request::post(path).header(header::CONTENT_TYPE, "application/json");
        let data = observe(self.master_data, request, body.into(), scope, bearer)
            .await
            .map_err(|status| match status {
                StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::UNPROCESSABLE_ENTITY => status,
                _ => UNAVAILABLE,
            })?;
        let matches = data["matches"].as_array().ok_or(UNAVAILABLE)?;
        let truncated = data["truncated"].as_bool().ok_or(UNAVAILABLE)?;
        if matches.len() > SEARCH_LIMIT {
            return Err(UNAVAILABLE);
        }
        let empty = matches.is_empty() && !truncated;
        Ok((path.to_owned(), data, empty))
    }

    pub(super) async fn preview_quote(
        &self,
        handoff: &mut Handoff,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<(), StatusCode> {
        if !handoff.missing.is_empty() {
            return Ok(());
        }
        let target = self.procurement.ok_or(UNAVAILABLE)?;
        let terms = serde_json::to_value(&handoff.terms).map_err(|_| UNAVAILABLE)?;
        let body = serde_json::to_vec(&terms).map_err(|_| UNAVAILABLE)?;
        let request = Request::post(QUOTE_PREVIEW).header(header::CONTENT_TYPE, "application/json");
        let calculation = observe(target, request, body.into(), scope, bearer).await?;
        let rounding = serde_json::json!({
            "policy": "supplier-quote-net-line", "revision": 2, "mode": "half-up", "scale": 2
        });
        let fields = [
            "terms",
            "supplier",
            "pack_rule",
            "stock_quantity",
            "unrounded_net",
            "rounded_net",
            "rounding",
        ];
        let rule = &calculation["pack_rule"];
        if !calculation.as_object().is_some_and(|object| {
            object.len() == fields.len() && fields.iter().all(|field| object.contains_key(*field))
        }) || calculation["terms"] != terms
            || calculation["rounding"] != rounding
            || rule["tenant_id"].as_str() != Some(&scope.tenant.to_string())
            || rule["organization_id"].as_str() != Some(&scope.organization.to_string())
            || rule["article_id"] != terms["article_id"]
            || rule["purchase_unit"] != terms["quantity"]["unit"]
            || !rule["revision"]
                .as_u64()
                .is_some_and(|revision| revision > 0)
            || calculation["supplier"]["id"] != terms["supplier_id"]
        {
            return Err(UNAVAILABLE);
        }
        if let Some(size) = &handoff.reported_pack_size
            && rule["stock_per_purchase"]["value"]
                .as_str()
                .ok_or(UNAVAILABLE)?
                != size
        {
            return Err(StatusCode::CONFLICT);
        }
        handoff.preview = Some(calculation);
        Ok(())
    }

    /// One authorized read by owner-built path. `Ok(None)` means the owner found no record
    /// in the verified scope; 409 and 422 are surfaced so the caller can report a rejected selector.
    pub(super) async fn get(
        &self,
        owner: Owner,
        path: &str,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<Option<Value>, StatusCode> {
        let target = self.address(owner).ok_or(UNAVAILABLE)?;
        match observe(target, Request::get(path), Bytes::new(), scope, bearer).await {
            Ok(data) => Ok(Some(data)),
            Err(StatusCode::NOT_FOUND) => Ok(None),
            Err(
                status @ (StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::CONFLICT
                | StatusCode::UNPROCESSABLE_ENTITY),
            ) => Err(status),
            Err(_) => Err(UNAVAILABLE),
        }
    }

    /// Whether the owner has this file for the caller now; the file itself is not read.
    pub(super) async fn offers(
        &self,
        owner: Owner,
        path: &str,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> bool {
        let Some(target) = self.address(owner) else {
            return false;
        };
        let Ok(request) = scoped(target, Request::get(path), Bytes::new(), scope, bearer) else {
            return false;
        };
        let status = async {
            let stream = TcpStream::connect(target).await.ok()?;
            let (mut client, connection) = http1::Builder::new()
                .handshake(TokioIo::new(stream))
                .await
                .ok()?;
            let mut connection_task = JoinSet::new();
            connection_task.spawn(connection);
            Some(client.send_request(request).await.ok()?.status())
        };
        timeout(OWNER_TIMEOUT, status).await.ok().flatten() == Some(StatusCode::OK)
    }

    /// How many rows an export would have; `None` when it is too large for one file. The owner
    /// answers without the file.
    pub(super) async fn rows(
        &self,
        owner: Owner,
        path: &str,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<Option<u64>, StatusCode> {
        let target = self.address(owner).ok_or(UNAVAILABLE)?;
        let request = scoped(target, Request::get(path), Bytes::new(), scope, bearer)?;
        let count = async {
            let stream = TcpStream::connect(target).await.ok()?;
            let (mut client, connection) = http1::Builder::new()
                .handshake(TokioIo::new(stream))
                .await
                .ok()?;
            let mut connection_task = JoinSet::new();
            connection_task.spawn(connection);
            client.send_request(request).await.ok()
        };
        let response = timeout(COUNT_TIMEOUT, count).await.ok().flatten();
        let response = response.ok_or(UNAVAILABLE)?;
        match response.status() {
            StatusCode::NO_CONTENT => response
                .headers()
                .get("nabs-rows")
                .and_then(|rows| rows.to_str().ok()?.parse().ok())
                .map(Some)
                .ok_or(UNAVAILABLE),
            StatusCode::UNPROCESSABLE_ENTITY => Ok(None),
            status @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => Err(status),
            _ => Err(UNAVAILABLE),
        }
    }

    /// The answer about the rows of a whole list, which the owner reads page by page.
    pub(super) async fn list(
        &self,
        owner: Owner,
        path: &str,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<Value, StatusCode> {
        let target = self.address(owner).ok_or(UNAVAILABLE)?;
        let request = scoped(target, Request::get(path), Bytes::new(), scope, bearer)?;
        match timeout(COUNT_TIMEOUT, exchange(target, request)).await {
            Ok(Ok(data)) => Ok(data),
            Ok(Err(
                status @ (StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::UNPROCESSABLE_ENTITY),
            )) => Err(status),
            _ => Err(UNAVAILABLE),
        }
    }

    /// One authorized read whose question is a JSON body (a `POST` that writes nothing at the
    /// owner), with the same outcomes as [`Self::get`].
    pub(super) async fn ask(
        &self,
        owner: Owner,
        path: &str,
        body: &Value,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<Option<Value>, StatusCode> {
        let target = self.address(owner).ok_or(UNAVAILABLE)?;
        let body = serde_json::to_vec(body).map_err(|_| UNAVAILABLE)?;
        let request = Request::post(path).header(header::CONTENT_TYPE, "application/json");
        match observe(target, request, body.into(), scope, bearer).await {
            Ok(data) => Ok(Some(data)),
            Err(StatusCode::NOT_FOUND) => Ok(None),
            Err(
                status @ (StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::CONFLICT
                | StatusCode::UNPROCESSABLE_ENTITY),
            ) => Err(status),
            Err(_) => Err(UNAVAILABLE),
        }
    }

    /// Send one confirmed command to its owner with the confirming person's own bearer and
    /// scope. Every definite answer of the owner is returned as it is; `Err` means the
    /// outcome is unknown (no connection, timeout or a server error), so the same command
    /// may be sent again.
    pub(super) async fn send(
        &self,
        owner: Owner,
        method: Method,
        path: &str,
        body: &Value,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<Delivered, StatusCode> {
        let target = self.address(owner).ok_or(UNAVAILABLE)?;
        let body = serde_json::to_vec(body).map_err(|_| UNAVAILABLE)?;
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json");
        let request = scoped(target, request, body.into(), scope, bearer)?;
        let (status, body) = timeout(OWNER_TIMEOUT, deliver(target, request))
            .await
            .map_err(|_| UNAVAILABLE)??;
        if status.is_server_error() || !(status.is_success() || status.is_client_error()) {
            return Err(UNAVAILABLE);
        }
        Ok(Delivered { status, body })
    }

    /// Have Master Data check a table of articles or partners as it checks an uploaded file:
    /// nothing but the import itself is stored until it is applied.
    pub(super) async fn check_table(
        &self,
        csv: String,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<Value, StatusCode> {
        let request = Request::post("/v1/imports").header(header::CONTENT_TYPE, "text/csv");
        let request = scoped(self.master_data, request, csv.into(), scope, bearer)?;
        match timeout(OWNER_TIMEOUT, deliver(self.master_data, request)).await {
            Ok(Ok((StatusCode::CREATED, import))) => Ok(import),
            Ok(Ok((status @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN), _))) => Err(status),
            _ => Err(UNAVAILABLE),
        }
    }

    pub(super) fn read(&self, intent: Intent, warehouse: Option<Uuid>) -> Option<Read> {
        fn query(key: &str, value: &str) -> String {
            form_urlencoded::Serializer::new(String::new())
                .append_pair(key, value)
                .finish()
        }
        let (target, evidence, missing) = match intent {
            Intent::Sku(sku) => (
                self.master_data,
                format!("/v1/articles:find-by-sku?{}", query("sku", &sku)),
                Missing::Article,
            ),
            Intent::Name(name) => (
                self.master_data,
                format!("/v1/articles:find-by-name?{}", query("name", &name)),
                Missing::Article,
            ),
            Intent::Stock(threshold) => (
                self.inventory,
                format!(
                    "/v1/inventory/warehouses/{}/stock-threshold?unit=EA&threshold={threshold}",
                    warehouse?
                ),
                Missing::StockEvidence,
            ),
            Intent::ArticleSearch(_) | Intent::Partner(..) | Intent::Quote(_) => {
                return None;
            }
        };
        Some(Read {
            target,
            evidence,
            missing,
        })
    }
}

impl Read {
    pub(super) async fn observe(
        &self,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<Observation, StatusCode> {
        match observe(
            self.target,
            Request::get(&self.evidence),
            Bytes::new(),
            scope,
            bearer,
        )
        .await
        {
            Ok(data) => Ok(Observation::Answer(data)),
            Err(StatusCode::NOT_FOUND) => Ok(Observation::Missing(self.missing)),
            Err(StatusCode::CONFLICT) => Err(UNAVAILABLE),
            Err(status) => Err(status),
        }
    }
}

fn scoped(
    target: SocketAddr,
    request: hyper::http::request::Builder,
    body: Bytes,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Request<Full<Bytes>>, StatusCode> {
    request
        .header(header::HOST, target.to_string())
        .header(header::CONNECTION, "close")
        .header(header::AUTHORIZATION, bearer)
        .header(TENANT_HEADER, scope.tenant.to_string())
        .header(ORGANIZATION_HEADER, scope.organization.to_string())
        .body(Full::new(body))
        .map_err(|_| UNAVAILABLE)
}

async fn observe(
    target: SocketAddr,
    request: hyper::http::request::Builder,
    body: Bytes,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Value, StatusCode> {
    let request = scoped(target, request, body, scope, bearer)?;
    timeout(OWNER_TIMEOUT, exchange(target, request))
        .await
        .map_err(|_| UNAVAILABLE)?
}

/// One exchange whose status and JSON body (or `Null`) are returned whatever the status.
async fn deliver(
    target: SocketAddr,
    request: Request<Full<Bytes>>,
) -> Result<(StatusCode, Value), StatusCode> {
    let stream = TcpStream::connect(target).await.map_err(|_| UNAVAILABLE)?;
    let (mut client, connection) = http1::Builder::new()
        .max_buf_size(16 * 1024)
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|_| UNAVAILABLE)?;
    let mut connection_task = JoinSet::new();
    connection_task.spawn(connection);
    let response = client
        .send_request(request)
        .await
        .map_err(|_| UNAVAILABLE)?;
    let status = response.status();
    let bytes = Limited::new(response.into_body(), MAX_OWNER_BYTES)
        .collect()
        .await
        .map_err(|_| UNAVAILABLE)?
        .to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    Ok((status, body))
}

async fn exchange(target: SocketAddr, request: Request<Full<Bytes>>) -> Result<Value, StatusCode> {
    let stream = TcpStream::connect(target).await.map_err(|_| UNAVAILABLE)?;
    let (mut client, connection) = http1::Builder::new()
        .max_buf_size(16 * 1024)
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|_| UNAVAILABLE)?;
    // The socket driver is aborted when the request finishes, times out or is dropped.
    let mut connection_task = JoinSet::new();
    connection_task.spawn(connection);
    let response = client
        .send_request(request)
        .await
        .map_err(|_| UNAVAILABLE)?;
    match response.status() {
        StatusCode::OK => {
            let bytes = Limited::new(response.into_body(), MAX_OWNER_BYTES)
                .collect()
                .await
                .map_err(|_| UNAVAILABLE)?
                .to_bytes();
            let data: Value = serde_json::from_slice(&bytes).map_err(|_| UNAVAILABLE)?;
            if !data.is_object() {
                return Err(UNAVAILABLE);
            }
            Ok(data)
        }
        status @ (StatusCode::UNAUTHORIZED
        | StatusCode::FORBIDDEN
        | StatusCode::NOT_FOUND
        | StatusCode::CONFLICT
        | StatusCode::UNPROCESSABLE_ENTITY) => Err(status),
        _ => Err(UNAVAILABLE),
    }
}
