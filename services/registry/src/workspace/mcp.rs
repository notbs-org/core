//! Reading with one's own AI program: the assistant's read tools over the Model Context
//! Protocol, one address per company, off until an administrator switches it on (ADR 0010).
//!
//! A program signs a person in through Keycloak and gets a token that is valid only here. Every
//! request checks that token, the person's membership and the company's switch, then exchanges
//! the token for one the owners accept, so they decide with the person's own rights. The
//! program never sees that second token, and no command is reachable.
mod programs;
mod store;

use super::{Grants, Workspace, assistant::Readable, assistant::readable, typed_tools};
use crate::{
    access::{Access, keycloak::MCP, keycloak::NoExchange},
    preferences::membership,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, delete, get, post},
};
use nabs_identity::{Auth, ORGANIZATION_HEADER, Scope, Session, TENANT_HEADER};
use nabs_mcp::{Called, Output, Refusal, Server, Tool, Tools};
use nabs_owner_http::problem::Problem;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use store::Store;
use tokio::sync::Semaphore;
use tower::ServiceExt;
use uuid::Uuid;

const MANAGE: &str = "registry.mcp.manage";
const MINUTE: Duration = Duration::from_secs(60);
/// Requests of one person with one program per minute.
const REQUESTS_PER_MINUTE: u32 = 120;
/// Requests served at once, so that programs never starve the Workspace.
const SLOTS: usize = 4;
/// How long an exchanged token is reused before Keycloak confirms the session again.
const REUSE: Duration = Duration::from_secs(60);
const MAX_RESULT_BYTES: usize = 48 * 1024;
const INSTRUCTIONS: &str = "Reads the business records of one company in Not Another Business \
    System with the rights of the person signed in: articles, stock, customers and suppliers, \
    quotations, orders, purchase orders, invoices and documents. It cannot change anything. IDs \
    come from earlier results; money and quantities are exact decimals and must be repeated \
    exactly.";

type Service = axum::routing::RouterIntoService<axum::body::Body>;

struct Mcp {
    workspace: Arc<Workspace>,
    access: Arc<Access>,
    /// Accepts only tokens issued for this endpoint.
    auth: Auth,
    store: Store,
    /// `https://host` as people reach the installation.
    origin: String,
    slots: Semaphore,
    requests: Limiter<(Uuid, String)>,
    registrations: Limiter<()>,
    exchanged: Exchanged,
}

/// Counts per key in the current minute.
struct Limiter<K>(Mutex<HashMap<K, (Instant, u32)>>);

impl<K: Eq + Hash> Limiter<K> {
    fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    fn allow(&self, key: K, maximum: u32) -> bool {
        let now = Instant::now();
        let mut counts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        counts.retain(|_, (since, _)| now.duration_since(*since) < MINUTE);
        let (_, count) = counts.entry(key).or_insert((now, 0));
        *count += 1;
        *count <= maximum
    }
}

/// The owners' token per person and program, for as long as the same MCP token is presented.
#[derive(Default)]
struct Exchanged(Mutex<HashMap<(String, String), Held>>);

struct Held {
    presented: [u8; 32],
    bearer: HeaderValue,
    program: Option<String>,
    until: Instant,
}

impl Exchanged {
    fn get(
        &self,
        key: &(String, String),
        presented: &[u8; 32],
    ) -> Option<(HeaderValue, Option<String>)> {
        let held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        held.get(key)
            .filter(|held| held.presented == *presented && Instant::now() < held.until)
            .map(|held| (held.bearer.clone(), held.program.clone()))
    }

    fn put(&self, key: (String, String), entry: Held) {
        let now = Instant::now();
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        held.retain(|_, held| now < held.until);
        held.insert(key, entry);
    }

    fn forget(&self, key: &(String, String)) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
    }
}

/// A verified person with their program, as the tools see them.
#[derive(Clone)]
struct Caller {
    scope: Scope,
    /// The owners' bearer and the company, as a request of the person's own would carry them.
    headers: HeaderMap,
    bearer: HeaderValue,
    /// The program's OAuth client and the name it registered with.
    client: String,
    program: Option<String>,
}

#[derive(Clone)]
struct Reads(Arc<Workspace>);

impl Tools for Reads {
    type Caller = Caller;
    type Entry = Readable;

    fn may(&self, caller: &Caller, permission: &str) -> bool {
        self.0.auth.authorize(&caller.headers, permission).is_ok()
    }

    async fn list(&self, caller: &Caller) -> Result<Vec<(Tool, Readable)>, Refusal> {
        let workspace = &self.0;
        let quotes = workspace.owners.quote_enabled();
        let mut grants = match Grants::resolve(&workspace.auth, &caller.headers, quotes) {
            Ok(grants) => grants,
            // Nothing the assistant could read either.
            Err(StatusCode::FORBIDDEN) => return Ok(Vec::new()),
            Err(_) => return Err(Refusal::Unavailable),
        };
        grants.local = workspace.local.offer(&caller.headers, &workspace.owners);
        let typed = typed_tools(workspace, &grants, &caller.bearer).await;
        Ok(readable(&typed, &grants.catalog, &workspace.owners)
            .into_iter()
            .map(|tool| (tool.describe(), tool))
            .collect())
    }

    async fn call(
        &self,
        caller: &Caller,
        tool: Readable,
        arguments: Map<String, Value>,
    ) -> Result<Output, Refusal> {
        tool.run(&self.0.owners, arguments, caller.scope, &caller.bearer)
            .await
    }

    /// Who called which tool through which program; never an argument or a result.
    fn called(&self, caller: &Caller, call: Called<'_>) {
        tracing::info!(
            event = "mcp_tool_called",
            tenant = %caller.scope.tenant,
            organization = %caller.scope.organization,
            actor = %caller.scope.actor,
            client = caller.client,
            program = caller.program,
            tool = call.tool,
            outcome = call.outcome,
            bytes = call.bytes,
            milliseconds = u64::try_from(call.took.as_millis()).unwrap_or(u64::MAX),
        );
    }
}

fn canonical(text: &str) -> Option<Uuid> {
    nabs_assistant_tools::canonical(text)
}

/// The path of a company's address, or `None` unless both IDs are canonical.
fn company((tenant, organization): &(String, String)) -> Option<String> {
    let (tenant, organization) = (canonical(tenant)?, canonical(organization)?);
    Some(format!("/mcp/{tenant}/{organization}"))
}

fn problem(status: StatusCode, detail: &str) -> Response {
    Problem::new(status).with_detail(detail).into_response()
}

impl Mcp {
    /// 401 as the MCP authorization specification asks: where to learn how to sign in.
    fn challenge(&self, path: &str, presented: bool) -> Response {
        let mut response = problem(
            StatusCode::UNAUTHORIZED,
            "Sign in with your account of this installation.",
        );
        let error = if presented {
            "error=\"invalid_token\", "
        } else {
            ""
        };
        let value = format!(
            "Bearer {error}resource_metadata=\"{}/.well-known/oauth-protected-resource{path}\", scope=\"{MCP}\"",
            self.origin
        );
        if let Ok(value) = HeaderValue::from_str(&value) {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, value);
        }
        response
    }

    /// The caller of one request, or the answer that refuses it.
    async fn caller(
        &self,
        path: &str,
        company: &(String, String),
        presented: &HeaderMap,
    ) -> Result<Caller, Box<Response>> {
        let Some(authorization) = presented.get(header::AUTHORIZATION) else {
            return Err(self.challenge(path, false).into());
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, authorization.clone());
        for (name, id) in [
            (TENANT_HEADER, &company.0),
            (ORGANIZATION_HEADER, &company.1),
        ] {
            headers.insert(
                name,
                HeaderValue::from_str(id)
                    .map_err(|_| Box::new(StatusCode::NOT_FOUND.into_response()))?,
            );
        }
        // The company in the address is only a selector: the person must be a member of it.
        let scope = membership(&self.auth, &headers).map_err(|status| {
            Box::new(match status {
                StatusCode::UNAUTHORIZED => self.challenge(path, true),
                StatusCode::FORBIDDEN => problem(status, "You are not a member of this company."),
                status => status.into_response(),
            })
        })?;
        let Ok(Session {
            subject,
            client: Some(client),
            ..
        }) = self.auth.session(&headers)
        else {
            return Err(self.challenge(path, true).into());
        };
        if !self
            .store
            .enabled(scope)
            .await
            .map_err(|status| Box::new(status.into_response()))?
        {
            return Err(problem(
                StatusCode::FORBIDDEN,
                "Reading with your own AI program is switched off for this company. An \
                 administrator can switch it on in Administration.",
            )
            .into());
        }
        if !self
            .requests
            .allow((scope.actor, client.clone()), REQUESTS_PER_MINUTE)
        {
            let mut response = problem(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many requests from this program. Wait a minute.",
            );
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
            return Err(response.into());
        }
        let (bearer, program) = self
            .exchange(&subject, &client, authorization)
            .await
            .map_err(|failure| {
                Box::new(match failure {
                    NoExchange::Ended => self.challenge(path, true),
                    NoExchange::Unavailable => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                })
            })?;
        headers.insert(header::AUTHORIZATION, bearer.clone());
        Ok(Caller {
            scope,
            headers,
            bearer,
            client,
            program,
        })
    }

    async fn exchange(
        &self,
        subject: &str,
        client: &str,
        authorization: &HeaderValue,
    ) -> Result<(HeaderValue, Option<String>), NoExchange> {
        let token = authorization
            .to_str()
            .ok()
            .and_then(|value| value.split_once(' '))
            .map(|(_, token)| token)
            .ok_or(NoExchange::Ended)?;
        let presented: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let key = (subject.to_owned(), client.to_owned());
        if let Some(held) = self.exchanged.get(&key, &presented) {
            return Ok(held);
        }
        let (bearer, lifetime) = self.access.keycloak().exchange(token).await?;
        let program = self.store.used(client).await.unwrap_or_default();
        self.exchanged.put(
            key,
            Held {
                presented,
                bearer: bearer.clone(),
                program: program.clone(),
                until: Instant::now() + REUSE.min(lifetime.saturating_sub(Duration::from_secs(10))),
            },
        );
        Ok((bearer, program))
    }
}

/// `/mcp/{tenant}/{organization}`: the MCP endpoint of one company.
async fn endpoint(
    State((mcp, service)): State<(Arc<Mcp>, Service)>,
    Path(ids): Path<(String, String)>,
    mut request: Request,
) -> Response {
    let Some(path) = company(&ids) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let caller = match mcp.caller(&path, &ids, request.headers()).await {
        Ok(caller) => caller,
        Err(refused) => return *refused,
    };
    let _slot = match tokio::time::timeout(Duration::from_secs(5), mcp.slots.acquire()).await {
        Ok(Ok(slot)) => slot,
        _ => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    // The tools see the verified caller; the program's token goes no further.
    request.headers_mut().remove(header::AUTHORIZATION);
    request.extensions_mut().insert(caller);
    match service.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

/// OAuth 2.0 Protected Resource Metadata (RFC 9728). It says nothing about the company.
async fn metadata(
    State((mcp, _)): State<(Arc<Mcp>, Service)>,
    Path(ids): Path<(String, String)>,
) -> Response {
    let Some(path) = company(&ids) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    Json(json!({
        "resource": format!("{}{path}", mcp.origin),
        "authorization_servers": [mcp.access.issuer()],
        "scopes_supported": [MCP],
        "bearer_methods_supported": ["header"],
        "resource_name": "Not Another Business System",
    }))
    .into_response()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Switch {
    enabled: bool,
}

async fn read_switch(
    State((mcp, _)): State<(Arc<Mcp>, Service)>,
    headers: HeaderMap,
) -> Result<Json<Switch>, StatusCode> {
    let scope = mcp
        .workspace
        .auth
        .authorize(&headers, MANAGE)
        .map_err(crate::denial_status)?;
    let enabled = mcp.store.enabled(scope).await?;
    Ok(Json(Switch { enabled }))
}

async fn save_switch(
    State((mcp, _)): State<(Arc<Mcp>, Service)>,
    request: Request,
) -> Result<Json<Switch>, StatusCode> {
    let scope = mcp
        .workspace
        .auth
        .authorize(request.headers(), MANAGE)
        .map_err(crate::denial_status)?;
    let switch: Switch = crate::request_json(request).await?;
    mcp.store.switch(scope, switch.enabled).await?;
    tracing::info!(
        event = "mcp_access_switched",
        tenant = %scope.tenant,
        organization = %scope.organization,
        actor = %scope.actor,
        enabled = switch.enabled,
    );
    Ok(Json(switch))
}

#[derive(Serialize)]
struct Connection {
    id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    connected_at: Option<String>,
}

/// The person's own view: whether the company allows it, the address and their programs.
#[derive(Serialize)]
struct Connections {
    enabled: bool,
    address: String,
    programs: Vec<Connection>,
}

/// A member of the company with the account Keycloak knows.
fn member(mcp: &Mcp, headers: &HeaderMap) -> Result<(Scope, Uuid), StatusCode> {
    let auth = &mcp.workspace.auth;
    let scope = membership(auth, headers)?;
    let session = auth.session(headers).map_err(crate::denial_status)?;
    let subject = canonical(&session.subject).ok_or(StatusCode::FORBIDDEN)?;
    Ok((scope, subject))
}

async fn connections(
    State((mcp, _)): State<(Arc<Mcp>, Service)>,
    headers: HeaderMap,
) -> Result<Json<Connections>, StatusCode> {
    let (scope, subject) = member(&mcp, &headers)?;
    let enabled = mcp.store.enabled(scope).await?;
    let consents = mcp
        .access
        .keycloak()
        .mcp_consents(subject)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let ids: Vec<&str> = consents.iter().map(|c| c.client_id.as_str()).collect();
    let names = mcp.store.names(&ids).await?;
    let mut programs: Vec<Connection> = consents
        .iter()
        .map(|consent| Connection {
            id: consent.client_id.clone(),
            name: names
                .get(&consent.client_id)
                .unwrap_or(&consent.client_id)
                .clone(),
            connected_at: consent.created_date.and_then(|at| {
                time::OffsetDateTime::from_unix_timestamp(at / 1000)
                    .ok()?
                    .format(&time::format_description::well_known::Rfc3339)
                    .ok()
            }),
        })
        .collect();
    programs.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    Ok(Json(Connections {
        enabled,
        address: format!("{}/mcp/{}/{}", mcp.origin, scope.tenant, scope.organization),
        programs,
    }))
}

/// Disconnect one of the person's own programs, in every company.
async fn disconnect(
    State((mcp, _)): State<(Arc<Mcp>, Service)>,
    Path(client): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    use crate::access::keycloak::Failure;
    let (scope, subject) = member(&mcp, &headers)?;
    let keycloak = mcp.access.keycloak();
    let connected = keycloak
        .mcp_consents(subject)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .iter()
        .any(|consent| consent.client_id == client);
    if !connected {
        return Err(StatusCode::NOT_FOUND);
    }
    keycloak
        .revoke_consent(subject, &client)
        .await
        .map_err(|failure| match failure {
            Failure::NotFound => StatusCode::NOT_FOUND,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        })?;
    mcp.exchanged.forget(&(subject.to_string(), client.clone()));
    tracing::info!(event = "mcp_program_disconnected", actor = %scope.actor, client);
    Ok(StatusCode::NO_CONTENT)
}

/// The routes, when user management and with it Keycloak is configured.
pub(super) fn routes(
    workspace: Arc<Workspace>,
    access: Option<Arc<Access>>,
    database: &mongodb::Database,
) -> Router {
    let Some(access) = access else {
        return Router::new();
    };
    let Some((origin, _)) = access.issuer().rsplit_once("/realms/") else {
        return Router::new();
    };
    let origin = origin.to_owned();
    let server = Server {
        name: "not-another-business-system".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        instructions: INSTRUCTIONS.into(),
        hosts: vec![origin.trim_start_matches("https://").to_owned()],
        max_result_bytes: MAX_RESULT_BYTES,
    };
    let service = Router::new()
        .fallback_service(nabs_mcp::service(Reads(workspace.clone()), server))
        .into_service();
    let mcp = Arc::new(Mcp {
        auth: workspace.auth.for_audience(&format!("{origin}/mcp")),
        workspace,
        access,
        store: Store::new(database),
        origin,
        slots: Semaphore::new(SLOTS),
        requests: Limiter::new(),
        registrations: Limiter::new(),
        exchanged: Exchanged::default(),
    });
    Router::new()
        .route("/mcp/{tenant}/{organization}", any(endpoint))
        .route(
            "/.well-known/oauth-protected-resource/mcp/{tenant}/{organization}",
            get(metadata),
        )
        .route("/mcp/programs", post(programs::register))
        .route("/v1/admin/mcp-access", get(read_switch).put(save_switch))
        .route("/v1/workspace/mcp", get(connections))
        .route("/v1/workspace/mcp/programs/{program}", delete(disconnect))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state((mcp, service))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_limited_per_minute_and_person() {
        let limiter = Limiter::new();
        let (alice, bob) = (Uuid::from_u128(1), Uuid::from_u128(2));
        for _ in 0..3 {
            assert!(limiter.allow((alice, "p".to_owned()), 3));
        }
        assert!(!limiter.allow((alice, "p".to_owned()), 3));
        assert!(limiter.allow((bob, "p".to_owned()), 3));
        assert!(limiter.allow((alice, "q".to_owned()), 3));
    }

    #[test]
    fn an_exchanged_token_is_reused_only_for_the_same_token() {
        let exchanged = Exchanged::default();
        let key = ("subject".to_owned(), "program".to_owned());
        exchanged.put(
            key.clone(),
            Held {
                presented: [1; 32],
                bearer: HeaderValue::from_static("Bearer synthetic"),
                program: None,
                until: Instant::now() + MINUTE,
            },
        );
        assert!(exchanged.get(&key, &[1; 32]).is_some());
        assert!(exchanged.get(&key, &[2; 32]).is_none());
        exchanged.forget(&key);
        assert!(exchanged.get(&key, &[1; 32]).is_none());
    }

    #[test]
    fn an_address_names_canonical_ids() {
        let id = "00000000-0000-4000-8000-000000000001";
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(company(&pair(id, id)), Some(format!("/mcp/{id}/{id}")));
        assert_eq!(company(&pair(id, "x")), None);
        assert_eq!(
            company(&pair("00000000-0000-0000-0000-000000000000", id)),
            None
        );
    }
}
