//! Backend proof of scoped discovery and lifecycle intent for a reviewed observer, the
//! workspace assistant, and the users and roles of each company.
mod access;
mod bundle;
mod functions;
mod lifecycle;
mod notifications;
mod preferences;
mod store;
mod workspace;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use lifecycle::{Approval, Phase, Transition};
use nabs_identity::{Auth, Denial, Scope};
use nabs_service_runtime::{config, lifecycle::ShutdownSignal, mongo};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{env, io, net::Ipv4Addr, sync::Arc, time::Duration};
use store::{Failure, Record, Store};
use tokio::net::TcpListener;
use tracing_subscriber::{
    filter::{LevelFilter, Targets},
    layer::SubscriberExt,
    util::SubscriberInitExt,
};
use uuid::Uuid;

const MANAGE: &str = "registry.observer.manage";
const DISCOVER: &str = "registry.observer.discover";

struct Registry {
    auth: Auth,
    approval: Approval,
    store: Store,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Discovery<'a> {
    publisher_id: &'a str,
    bundle_sha256: &'a str,
    manifest: &'a Value,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Registration<'a> {
    revision: Uuid,
    phase: Phase,
    #[serde(flatten)]
    metadata: Discovery<'a>,
    observed_state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_blocker: Option<&'static str>,
}

impl<'a> Discovery<'a> {
    fn from_record(record: &'a Record) -> Self {
        Self {
            publisher_id: &record.publisher_id,
            bundle_sha256: &record.bundle_sha256,
            manifest: &record.manifest,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Change {
    expected_revision: Uuid,
}

impl Registry {
    fn operator(&self, headers: &HeaderMap) -> Result<Scope, StatusCode> {
        let scope = self
            .auth
            .authorize(headers, MANAGE)
            .map_err(denial_status)?;
        self.approval
            .matches_operator(scope)
            .then_some(scope)
            .ok_or(StatusCode::FORBIDDEN)
    }
}

fn registration_json(record: &Record) -> Json<Registration<'_>> {
    Json(Registration {
        revision: record.revision,
        phase: record.phase,
        metadata: Discovery::from_record(record),
        observed_state: "unknown",
        // Article Registered v1 routes by tenant alone. No organization-scoped
        // runtime grant can be derived from this registration or its phase.
        runtime_blocker: (record.phase == Phase::Active)
            .then_some("organization_isolation_unavailable"),
    })
}

fn store_status(failure: Failure) -> StatusCode {
    match failure {
        Failure::Missing => StatusCode::NOT_FOUND,
        Failure::Conflict => StatusCode::CONFLICT,
        Failure::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// Parallel reads that one Registry serves at once. A small office has several people with a
/// few tabs each; their pages ask together when they open or come back.
const READ_SLOTS: usize = 32;

/// A read slot: a burst waits briefly for a free one instead of failing at once.
async fn read_slot(
    slots: &tokio::sync::Semaphore,
) -> Result<tokio::sync::SemaphorePermit<'_>, StatusCode> {
    tokio::time::timeout(Duration::from_secs(5), slots.acquire())
        .await
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

fn denial_status(denial: Denial) -> StatusCode {
    match denial {
        Denial::Unauthenticated => StatusCode::UNAUTHORIZED,
        Denial::InvalidScope => StatusCode::BAD_REQUEST,
        Denial::Forbidden => StatusCode::FORBIDDEN,
    }
}

fn scope_header(headers: &HeaderMap, name: &str) -> Option<Uuid> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    Uuid::try_parse(value)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == value)
}

async fn request_json<T: DeserializeOwned>(request: Request) -> Result<T, StatusCode> {
    let Json(body) = tokio::time::timeout(Duration::from_secs(5), Json::from_request(request, &()))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|error| error.status())?;
    Ok(body)
}

async fn register(
    State(registry): State<Arc<Registry>>,
    request: Request,
) -> Result<Response, StatusCode> {
    let scope = registry.operator(request.headers())?;
    let submission: bundle::Submission = request_json(request).await?;
    if submission.publisher_id != registry.approval.publisher_id {
        return Err(StatusCode::FORBIDDEN);
    }
    let manifest = submission
        .verify(&registry.approval.bundle_sha256)
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let (record, created) = registry
        .store
        .register(scope, &registry.approval, manifest)
        .await
        .map_err(store_status)?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, registration_json(&record)).into_response())
}

async fn registration(
    State(registry): State<Arc<Registry>>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let scope = registry.operator(&headers)?;
    let record = registry
        .store
        .get(scope, &registry.approval)
        .await
        .map_err(store_status)?;
    Ok(registration_json(&record).into_response())
}

async fn discover(
    State(registry): State<Arc<Registry>>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let scope = registry
        .auth
        .authorize(&headers, DISCOVER)
        .map_err(denial_status)?;
    if !registry.approval.matches_scope(scope) {
        return Err(StatusCode::NOT_FOUND);
    }
    let record = registry
        .store
        .get(scope, &registry.approval)
        .await
        .map_err(store_status)?;
    if record.phase != Phase::Active {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(Discovery::from_record(&record)).into_response())
}

async fn change(
    registry: Arc<Registry>,
    request: Request,
    transition: Transition,
) -> Result<Response, StatusCode> {
    let scope = registry.operator(request.headers())?;
    let change: Change = request_json(request).await?;
    let record = registry
        .store
        .transition(
            scope,
            &registry.approval,
            transition,
            change.expected_revision,
        )
        .await
        .map_err(store_status)?;
    Ok(registration_json(&record).into_response())
}

async fn response_headers(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    if response.status() == StatusCode::UNAUTHORIZED
        && !response.headers().contains_key(header::WWW_AUTHENTICATE)
    {
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
    }
    response
}

/// `registry access ...` against the configured database and Keycloak client.
async fn access_command(words: &[String]) -> io::Result<()> {
    let invocation =
        access::cli::parse(words).ok_or_else(|| io::Error::other(access::cli::USAGE))?;
    let uri = config::required("NABS_REGISTRY_MONGO_URI").map_err(io::Error::other)?;
    let client = mongo::open_client(&uri, Duration::from_secs(5))
        .await
        .map_err(io::Error::other)?;
    let policy = config::required("NABS_IDENTITY_POLICY").map_err(io::Error::other)?;
    let auth = Auth::load(
        &policy,
        &config::required("NABS_ISSUER_JWKS").map_err(io::Error::other)?,
    )?;
    let access = access::Access::load(auth, &policy, &client.database("registry"))?
        .ok_or_else(|| io::Error::other("User management is not configured"))?;
    let (answer, success) = access::cli::run(&access, invocation).await;
    access::cli::print(&answer, success)?;
    if success {
        Ok(())
    } else {
        std::process::exit(1)
    }
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let arguments: Vec<String> = env::args().skip(1).collect();
    if arguments.first().map(String::as_str) == Some("access") {
        // Standard output carries the command's JSON answer; logs go to standard error.
        tracing_subscriber::fmt()
            .json()
            .with_writer(io::stderr)
            .try_init()
            .map_err(|_| io::Error::other("Could not initialize Registry tracing"))?;
        return access_command(&arguments[1..]).await;
    }
    // The observer fixture discovers the ephemeral port from the JSON startup log on stdout.
    // The MCP library reports every request with what the program says of itself; Registry logs
    // each tool call itself.
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().json())
        .with(
            Targets::new()
                .with_default(LevelFilter::INFO)
                .with_target("rmcp", LevelFilter::WARN),
        )
        .try_init()
        .map_err(|_| io::Error::other("Could not initialize Registry tracing"))?;
    match arguments.first().map(String::as_str) {
        None => {}
        Some("provision-model-ledger") => {
            let path = workspace::provision_ledger()?;
            tracing::info!(ledger = %path.display(), "Model budget ledger provisioned");
            return Ok(());
        }
        Some(_) => return Err(io::Error::other("Unknown command")),
    }
    let uri = config::required("NABS_REGISTRY_MONGO_URI").map_err(io::Error::other)?;
    let client = mongo::open_client(&uri, Duration::from_secs(5))
        .await
        .map_err(io::Error::other)?;
    let database = client.database("registry");
    let policy = config::required("NABS_IDENTITY_POLICY").map_err(io::Error::other)?;
    let registry = Arc::new(Registry {
        auth: Auth::load(
            &policy,
            &config::required("NABS_ISSUER_JWKS").map_err(io::Error::other)?,
        )?,
        approval: Approval::load(
            &config::required("NABS_OBSERVER_APPROVAL").map_err(io::Error::other)?,
        )?,
        store: Store::new(&database),
    });
    let port = config::parse::<u16>("NABS_REGISTRY_PORT").map_err(io::Error::other)?;
    let access = access::Access::load(registry.auth.clone(), &policy, &database)?;
    if let Some(access) = &access {
        access.start().await?;
    }
    let (workspace, notices) = workspace::load(registry.auth.clone(), &database, access.clone())?;
    if let Some(notices) = &notices
        && let Err(error) = notices.restore_proposals().await
    {
        tracing::warn!(%error, "Waiting assistant proposals could not be read back");
    }
    if let Some(notices) = &notices
        && let Err(error) = notices.index_working_time().await
    {
        tracing::warn!(%error, "Working time is not indexed");
    }
    let preferences = preferences::routes(registry.auth.clone(), &database);
    let functions = functions::routes(registry.auth.clone(), &database);
    let ready = database.clone();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let port = listener.local_addr()?.port();
    let signal = ShutdownSignal::install()?;
    let (notifications, worker) = notifications::load(registry.auth.clone(), database, notices)?;
    tracing::info!(port, "Observer registry listening");
    let result = axum::serve(
        listener,
        Router::new()
            .route("/health/live", get(|| async { StatusCode::NO_CONTENT }))
            .route(
                "/health/ready",
                get(move || async move {
                    let ping = ready.run_command(mongodb::bson::doc! { "ping": 1 });
                    match tokio::time::timeout(Duration::from_secs(1), ping).await {
                        Ok(Ok(_)) => StatusCode::NO_CONTENT,
                        _ => StatusCode::SERVICE_UNAVAILABLE,
                    }
                }),
            )
            .merge(nabs_service_runtime::version::router("registry"))
            .route("/v1/registry/observer", get(discover))
            .route(
                "/v1/registry/observer/registration",
                get(registration).post(register),
            )
            .route(
                "/v1/registry/observer/activate",
                post(|State(registry), request| change(registry, request, Transition::Activate)),
            )
            .route(
                "/v1/registry/observer/deactivate",
                post(|State(registry), request| change(registry, request, Transition::Deactivate)),
            )
            .layer(DefaultBodyLimit::max(64 * 1024))
            .with_state(registry)
            .merge(workspace)
            .merge(preferences)
            .merge(functions)
            .merge(notifications)
            .merge(access::routes(access))
            .layer(middleware::map_response(response_headers))
            .layer(axum::middleware::map_response(
                nabs_owner_http::problem::fill_empty_errors,
            )),
    )
    .with_graceful_shutdown(signal.recv())
    .await;
    if let Some(worker) = worker {
        worker.abort();
        let _ = worker.await;
    }
    if let Err(error) = mongo::shutdown(client, Duration::from_secs(5)).await {
        tracing::warn!(%error, "Registry storage cleanup did not complete");
    }
    result
}
