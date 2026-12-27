//! Working with one's own AI program: the assistant's read tools over the Model Context
//! Protocol, one address per company, off until an administrator switches it on (ADR 0010).
//! With a second switch a program may also prepare the assistant's commands.
//!
//! A program signs a person in through Keycloak and gets a token that is valid only here. Every
//! request checks that token, the person's membership and the company's switch, then exchanges
//! the token for one the owners accept, so they decide with the person's own rights. The
//! program never sees that second token. It cannot confirm what it prepared: that takes the person
//! in the Workspace.
mod limits;
mod programs;
mod store;

use super::{
    Grants, Workspace,
    assistant::{Proposable, Readable, proposable, readable},
    typed_tools,
};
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
use limits::{Limiter, Turns};
use nabs_identity::{Auth, ORGANIZATION_HEADER, Scope, Session, TENANT_HEADER};
use nabs_mcp::{Called, Effect, Output, Refusal, Server, Tool, Tools};
use nabs_owner_http::problem::Problem;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use store::{Allowed, Store, Used};
use tower::ServiceExt;
use uuid::Uuid;

const MANAGE: &str = "registry.mcp.manage";
/// Requests of one person with one program per minute.
const REQUESTS_PER_MINUTE: u32 = 120;
/// The longest a call may run: a few owners in a row, each with its own shorter limit.
const LONGEST_CALL: Duration = Duration::from_secs(30);
/// How long an exchanged token is reused before Keycloak confirms the session again.
const REUSE: Duration = Duration::from_secs(60);
/// Proposals that may wait for the person before a program can add another. It stays below what a
/// person may keep, so that a program does not push out what the assistant prepared.
const MAX_WAITING: usize = 48;
const MAX_RESULT_BYTES: usize = 48 * 1024;
const INSTRUCTIONS: &str = "Reads the business records of one company in Not Another Business \
    System with the rights of the person signed in: articles, prices, stock, customers and \
    suppliers, quotations, orders, purchase orders, invoices, open items, revenue and \
    documents. Tools named propose_ exist only where the company allows them. They prepare a \
    change and return a link; nothing is written until the person opens it and confirms, so \
    give them the link and never say that something was created, booked or sent. Ask \
    proposal_status before the next step that builds on it, and open_proposals for what still \
    waits. IDs \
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
    turns: Turns,
    requests: Limiter<(Uuid, String)>,
    registrations: Limiter<()>,
    /// Refusals already logged this minute: the kind and whose request it was.
    refusals: Limiter<(&'static str, Option<Uuid>)>,
    exchanged: Exchanged,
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

/// Why a verified person's program gets nothing.
enum NoAccess {
    Exchange(NoExchange),
    TooManyPrograms,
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
    /// Whether the company lets programs prepare changes.
    proposals: bool,
}

#[derive(Clone)]
struct Offer {
    workspace: Arc<Workspace>,
    /// `https://host` as people reach the installation.
    origin: String,
}

enum Entry {
    Read(Readable),
    /// What became of a proposal.
    Status,
    /// What still waits for the person.
    Waiting,
    Propose(Proposable, Grants),
}

impl Offer {
    /// Where the person confirms a proposal.
    fn link(&self, scope: Scope, id: impl std::fmt::Display) -> String {
        format!(
            "{}/?proposal={id}&tenant={}&organization={}",
            self.origin, scope.tenant, scope.organization
        )
    }

    /// Store the command for the person and say where they confirm it.
    async fn prepare(
        &self,
        caller: &Caller,
        command: Proposable,
        grants: Grants,
        arguments: Map<String, Value>,
    ) -> Result<Output, Refusal> {
        let scope = caller.scope;
        if self.workspace.proposals.pending(scope).len() >= MAX_WAITING {
            let said = "Too many proposals already wait for the person. They confirm or discard \
                        some in Not Another Business System first.";
            return Ok(output(json!({"prepared": false, "answer": said})));
        }
        let mut answer = command
            .prepare(
                &self.workspace.owners,
                &grants.catalog,
                &grants.denied,
                arguments,
                scope,
                &caller.bearer,
            )
            .await?;
        answer.prepared_by(caller.program.as_deref().unwrap_or(&caller.client));
        self.workspace
            .propose(scope, &mut answer)
            .map_err(|_| Refusal::Unavailable)?;
        let mut data = json!({
            "prepared": answer.proposed().is_some(),
            "answer": answer.text(),
        });
        if let Some((id, expires)) = answer.proposed() {
            data["confirm_at"] = json!(self.link(scope, id));
            data["expires_at"] = json!(expires);
            data["proposal_id"] = json!(id);
        }
        if !answer.candidates().is_empty() {
            data["candidates"] = json!(answer.candidates());
        }
        Ok(output(data))
    }
}

const PROPOSAL_STATUS: &str = "proposal_status";
const OPEN_PROPOSALS: &str = "open_proposals";

/// How a program picks up where it, or another session, stopped.
fn open_proposals() -> Tool {
    let input = json!({"type": "object", "properties": {}, "additionalProperties": false});
    Tool {
        name: OPEN_PROPOSALS.into(),
        purpose: "The prepared changes that still wait for the person's decision, newest first, \
                  each with its proposal_id and the link to confirm it. Look here before \
                  preparing something again."
            .into(),
        input: input.as_object().cloned().unwrap_or_default(),
        output: None,
        permissions: Vec::new(),
        effect: Effect::Read,
    }
}

/// How a program learns that the person decided.
fn proposal_status() -> Tool {
    let input = json!({
        "type": "object",
        "properties": {"proposal_id": {
            "type": "string", "format": "uuid",
            "description": "The proposal_id a propose_ tool returned",
        }},
        "required": ["proposal_id"],
        "additionalProperties": false,
    });
    Tool {
        name: PROPOSAL_STATUS.into(),
        purpose: "What became of a prepared change: pending (the person has not decided yet), \
                  confirmed with the numbers and IDs of the records, rejected with the reason, \
                  cancelled by the person, or expired; lines holds every line it would write. \
                  Known for a day after it was decided."
            .into(),
        input: input.as_object().cloned().unwrap_or_default(),
        output: None,
        permissions: Vec::new(),
        effect: Effect::Read,
    }
}

fn output(data: Value) -> Output {
    Output {
        data,
        truncated: false,
    }
}

impl Tools for Offer {
    type Caller = Caller;
    type Entry = Entry;

    fn may(&self, caller: &Caller, permission: &str) -> bool {
        self.workspace
            .auth
            .authorize(&caller.headers, permission)
            .is_ok()
    }

    async fn list(&self, caller: &Caller) -> Result<Vec<(Tool, Entry)>, Refusal> {
        let workspace = &self.workspace;
        let quotes = workspace.owners.quote_enabled();
        let mut grants = match Grants::resolve(&workspace.auth, &caller.headers, quotes) {
            Ok(grants) => grants,
            // Nothing the assistant could read either.
            Err(StatusCode::FORBIDDEN) => return Ok(Vec::new()),
            Err(_) => return Err(Refusal::Unavailable),
        };
        grants.local = workspace.local.offer(&caller.headers, &workspace.owners);
        let typed = typed_tools(workspace, &grants, &caller.bearer).await;
        let mut offered: Vec<(Tool, Entry)> = readable(&typed, &grants.catalog, &workspace.owners)
            .into_iter()
            .map(|tool| (tool.describe(), Entry::Read(tool)))
            .collect();
        if caller.proposals {
            offered.push((proposal_status(), Entry::Status));
            offered.push((open_proposals(), Entry::Waiting));
            for tool in proposable(&grants.catalog, &workspace.owners) {
                offered.push((tool.describe(), Entry::Propose(tool, grants.clone())));
            }
        }
        Ok(offered)
    }

    async fn call(
        &self,
        caller: &Caller,
        entry: Entry,
        arguments: Map<String, Value>,
    ) -> Result<Output, Refusal> {
        match entry {
            Entry::Read(tool) => {
                let owners = &self.workspace.owners;
                tool.run(owners, arguments, caller.scope, &caller.bearer)
                    .await
            }
            Entry::Status => {
                let id = arguments
                    .get("proposal_id")
                    .and_then(Value::as_str)
                    .filter(|_| arguments.len() == 1)
                    .and_then(|id| Uuid::try_parse(id).ok())
                    .ok_or(Refusal::InvalidArguments)?;
                let proposals = &self.workspace.proposals;
                let mut report = proposals
                    .report(id, caller.scope)
                    .ok_or(Refusal::NotFound)?;
                if let Some(lines) = proposals.lines(id, caller.scope) {
                    report["lines"] = lines;
                }
                Ok(output(report))
            }
            Entry::Waiting => {
                if !arguments.is_empty() {
                    return Err(Refusal::InvalidArguments);
                }
                let mut waiting = self.workspace.proposals.prepared_at(caller.scope);
                waiting.sort_by(|a, b| b.2.cmp(&a.2));
                let proposals: Vec<Value> = waiting
                    .into_iter()
                    .map(|(id, summary, at)| {
                        json!({
                            "proposal_id": id,
                            "summary": summary.chars().take(300).collect::<String>(),
                            "prepared_at": at,
                            "confirm_at": self.link(caller.scope, id),
                        })
                    })
                    .collect();
                Ok(output(json!({"proposals": proposals})))
            }
            Entry::Propose(command, grants) => {
                self.prepare(caller, command, grants, arguments).await
            }
        }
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

    /// Log a refusal, once a minute per kind and person.
    fn refused(&self, reason: &'static str, company: &(String, String), actor: Option<Uuid>) {
        if self.refusals.allow((reason, actor), 1) {
            tracing::warn!(
                event = "mcp_refused",
                reason,
                tenant = company.0,
                organization = company.1,
                actor = actor.map(|actor| actor.to_string()),
            );
        }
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
                StatusCode::FORBIDDEN => {
                    let session = self.auth.session(&headers).ok();
                    let actor = session.map(|session| session.principal.actor_id());
                    self.refused("not_a_member", company, actor);
                    problem(status, "You are not a member of this company.")
                }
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
        let allowed = self
            .store
            .allowed(scope)
            .await
            .map_err(|status| Box::new(status.into_response()))?;
        if !allowed.reads {
            self.refused("switched_off", company, Some(scope.actor));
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
            self.refused("too_many_requests", company, Some(scope.actor));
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
                    NoAccess::Exchange(NoExchange::Ended) => self.challenge(path, true),
                    NoAccess::Exchange(NoExchange::Unavailable) => {
                        StatusCode::SERVICE_UNAVAILABLE.into_response()
                    }
                    NoAccess::TooManyPrograms => {
                        self.refused("too_many_programs", company, Some(scope.actor));
                        problem(
                            StatusCode::FORBIDDEN,
                            "You connected too many different programs in the last months.",
                        )
                    }
                })
            })?;
        headers.insert(header::AUTHORIZATION, bearer.clone());
        Ok(Caller {
            scope,
            headers,
            bearer,
            client,
            program,
            proposals: allowed.proposals,
        })
    }

    async fn exchange(
        &self,
        subject: &str,
        client: &str,
        authorization: &HeaderValue,
    ) -> Result<(HeaderValue, Option<String>), NoAccess> {
        let token = authorization
            .to_str()
            .ok()
            .and_then(|value| value.split_once(' '))
            .map(|(_, token)| token)
            .ok_or(NoAccess::Exchange(NoExchange::Ended))?;
        let presented: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let key = (subject.to_owned(), client.to_owned());
        if let Some(held) = self.exchanged.get(&key, &presented) {
            return Ok(held);
        }
        let (bearer, lifetime) = self
            .access
            .keycloak()
            .exchange(token)
            .await
            .map_err(NoAccess::Exchange)?;
        let program = match self.store.used(client, subject).await {
            Ok(Used::Program(name)) => name,
            Ok(Used::TooMany) => return Err(NoAccess::TooManyPrograms),
            Err(_) => return Err(NoAccess::Exchange(NoExchange::Unavailable)),
        };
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
    request: Request,
) -> Response {
    let Some(path) = company(&ids) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let caller = match mcp.caller(&path, &ids, request.headers()).await {
        Ok(caller) => caller,
        Err(refused) => return *refused,
    };
    // Read first: only a complete request may take a turn.
    let mut request = match limits::received(request).await {
        Ok(request) => request,
        Err(status) => return status.into_response(),
    };
    let actor = caller.scope.actor;
    let Some(_turn) = mcp.turns.take(actor).await else {
        mcp.refused("busy", &ids, Some(actor));
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    // The tools see the verified caller; the program's token goes no further.
    request.headers_mut().remove(header::AUTHORIZATION);
    request.extensions_mut().insert(caller);
    match tokio::time::timeout(LONGEST_CALL, service.oneshot(request)).await {
        Ok(Ok(response)) => response,
        Ok(Err(never)) => match never {},
        Err(_) => {
            mcp.refused("took_too_long", &ids, Some(actor));
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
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
    /// Whether programs may also prepare changes that the person confirms in the Workspace.
    #[serde(default)]
    proposals: bool,
}

impl From<Allowed> for Switch {
    fn from(allowed: Allowed) -> Self {
        Self {
            enabled: allowed.reads,
            proposals: allowed.proposals,
        }
    }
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
    Ok(Json(mcp.store.allowed(scope).await?.into()))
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
    let allowed = Allowed {
        reads: switch.enabled,
        proposals: switch.enabled && switch.proposals,
    };
    mcp.store.switch(scope, allowed).await?;
    tracing::info!(
        event = "mcp_access_switched",
        tenant = %scope.tenant,
        organization = %scope.organization,
        actor = %scope.actor,
        enabled = allowed.reads,
        proposals = allowed.proposals,
    );
    Ok(Json(allowed.into()))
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
    proposals: bool,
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
    let allowed = mcp.store.allowed(scope).await?;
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
        enabled: allowed.reads,
        proposals: allowed.proposals,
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
    let offer = Offer {
        workspace: workspace.clone(),
        origin: origin.clone(),
    };
    let service = Router::new()
        .fallback_service(nabs_mcp::service(offer, server))
        .into_service();
    let mcp = Arc::new(Mcp {
        auth: workspace.auth.for_audience(&format!("{origin}/mcp")),
        workspace,
        access,
        store: Store::new(database),
        origin,
        turns: Turns::new(),
        requests: Limiter::new(),
        registrations: Limiter::new(),
        refusals: Limiter::new(),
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
    fn an_exchanged_token_is_reused_only_for_the_same_token() {
        let exchanged = Exchanged::default();
        let key = ("subject".to_owned(), "program".to_owned());
        exchanged.put(
            key.clone(),
            Held {
                presented: [1; 32],
                bearer: HeaderValue::from_static("Bearer synthetic"),
                program: None,
                until: Instant::now() + REUSE,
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
