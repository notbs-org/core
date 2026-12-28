mod assembly;
mod bom;
mod export;
mod measured_run;
mod products;
mod settings;
mod stock_run;
mod structure;
mod workload;

use axum::{
    Router,
    extract::{DefaultBodyLimit, Request},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::get,
};
use mongodb::{Collection, Database, bson::Document};
use nabs_identity::{Auth, Denial, Scope};
use nabs_owner_http::set_no_store_bearer_headers;
use nabs_service_runtime::{
    config,
    lifecycle::{Lifecycle, ShutdownSignal},
    mongo::{self, Ping},
    telemetry,
};
use std::{env, io, sync::Arc, time::Duration};

const PLAN_READ: &str = "manufacturing.plan.read";
const MONGO_DEADLINE: Duration = Duration::from_secs(5);
const READY_DEADLINE: Duration = Duration::from_secs(1);

#[derive(Clone)]
struct App {
    auth: Auth,
    catalogs: Collection<products::Record>,
    boms: Collection<structure::model::BomDoc>,
    claims: Collection<Document>,
    imports: Collection<structure::import::Record>,
    stock_runs: Collection<stock_run::Saved>,
    measured_runs: measured_run::Records,
    assembly: assembly::Records,
    settings: Collection<settings::Saved>,
    workload: workload::Records,
    bom_tags: nabs_record_tags::RecordTags,
}

#[tokio::main]
async fn main() -> io::Result<()> {
    telemetry::init_json().map_err(|error| io::Error::other(error.to_string()))?;
    let uri = required("MANUFACTURING_MONGODB_URI")?;
    let client = mongo::open_client(&uri, MONGO_DEADLINE)
        .await
        .map_err(|error| io::Error::other(error.to_string()))?;
    let result = run(client.database("manufacturing")).await;
    if let Err(error) = mongo::shutdown(client, MONGO_DEADLINE).await {
        tracing::warn!(%error, "Manufacturing storage cleanup did not complete");
    }
    result
}

async fn run(database: Database) -> io::Result<()> {
    match env::args().nth(1) {
        None => serve(database).await,
        Some(_) => Err(io::Error::other("Unknown manufacturing command")),
    }
}

async fn serve(database: Database) -> io::Result<()> {
    let auth = Auth::load(
        &required("NABS_IDENTITY_POLICY")?,
        &required("NABS_ISSUER_JWKS")?,
    )?;
    let catalogs = products::collection(&database);
    let boms = database.collection("bom_revisions");
    let claims = database.collection("bom_pin_claims");
    let imports = database.collection("bom_imports");
    let stock_runs = stock_run::records(&database);
    let measured_runs = measured_run::Records::new(&database);
    let assembly = assembly::Records::new(&database);
    let settings = settings::collection(&database);
    let workload = workload::Records::new(&database);
    assembly.ensure_indexes().await.map_err(storage_failure)?;
    structure::store::ensure_indexes(&boms)
        .await
        .map_err(storage_failure)?;
    structure::store::ensure_claim_index(&claims)
        .await
        .map_err(storage_failure)?;
    structure::import::ensure_index(&imports)
        .await
        .map_err(storage_failure)?;
    let bom_tags = nabs_record_tags::RecordTags::open(&database, "bom")
        .await
        .map_err(storage_failure)?;
    let lifecycle = Lifecycle::default();
    let probe_lifecycle = lifecycle.clone();
    let ping = Arc::new(Ping::new(database));
    let router = Router::new()
        .route("/health/live", get(|| async { StatusCode::NO_CONTENT }))
        .merge(nabs_service_runtime::version::router("manufacturing"))
        .route(
            "/health/ready",
            get(move || async move { ready(&probe_lifecycle, &ping).await }),
        )
        .merge(products::routes())
        .merge(structure::routes())
        .merge(stock_run::routes())
        .merge(measured_run::routes())
        .merge(assembly::routes())
        .merge(settings::routes())
        .merge(workload::routes())
        .layer(middleware::from_fn(
            |request: Request, next: Next| async move {
                let mut response: Response = next.run(request).await;
                set_no_store_bearer_headers(&mut response);
                response
            },
        ))
        .layer(DefaultBodyLimit::max(4096))
        .with_state(App {
            auth: auth.clone(),
            catalogs,
            boms,
            claims,
            imports,
            stock_runs,
            measured_runs,
            assembly,
            settings,
            workload,
            bom_tags,
        });
    let router = nabs_table_export::with_exports(router, &auth, &[], export::RECORDS);

    // Keep hostname resolution and the existing fallback for non-Unicode values.
    let bind = env::var("NABS_BIND").unwrap_or_else(|_| "127.0.0.1:8090".into());
    let signal = ShutdownSignal::install()?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    lifecycle.mark_started();
    tracing::info!("Manufacturing planning listening");
    axum::serve(
        listener,
        router.layer(axum::middleware::map_response(
            nabs_owner_http::problem::fill_empty_errors,
        )),
    )
    .with_graceful_shutdown(async move {
        signal.recv().await;
        lifecycle.begin_shutdown();
    })
    .await
}

async fn ready(lifecycle: &Lifecycle, ping: &Ping) -> StatusCode {
    if lifecycle
        .readiness(READY_DEADLINE, async || ping.check().await)
        .await
        .is_ok()
    {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

fn required(key: &'static str) -> io::Result<String> {
    config::required(key).map_err(|error| io::Error::other(error.to_string()))
}

fn storage_failure(_: mongodb::error::Error) -> io::Error {
    io::Error::other("Manufacturing storage is unavailable")
}

fn authorize(auth: &Auth, headers: &HeaderMap, permission: &str) -> Result<Scope, StatusCode> {
    auth.authorize(headers, permission)
        .map_err(Denial::scoped_http_status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn readiness_is_unavailable_during_startup_mongo_stall_and_shutdown() {
        // Accept TCP connections without completing MongoDB's handshake.
        let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!(
            "mongodb://{}/?serverSelectionTimeoutMS=10000",
            stalled.local_addr().unwrap()
        );
        let client = mongo::open_client(&uri, MONGO_DEADLINE).await.unwrap();
        let ping = Ping::new(client.database("manufacturing"));
        let lifecycle = Lifecycle::default();
        assert_eq!(
            ready(&lifecycle, &ping).await,
            StatusCode::SERVICE_UNAVAILABLE
        );

        assert!(lifecycle.mark_started());
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), ready(&lifecycle, &ping))
                .await
                .expect("readiness must return before MongoDB's own selection deadline"),
            StatusCode::SERVICE_UNAVAILABLE
        );

        lifecycle.begin_shutdown();
        assert_eq!(
            ready(&lifecycle, &ping).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
