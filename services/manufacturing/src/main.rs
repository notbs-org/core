mod assembly;
mod bom;
mod domain;
mod measured_run;
mod settings;
mod stock_run;
mod structure;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use domain::{Catalog, Demand, PlanError};
use mongodb::{
    Collection, Database,
    bson::{Document, doc},
};
use nabs_identity::{Auth, Denial, Scope};
use nabs_owner_http::set_no_store_bearer_headers;
use nabs_service_runtime::{
    config,
    lifecycle::{Lifecycle, ShutdownSignal},
    mongo::{self, Ping},
    telemetry,
};
use serde::Deserialize;
use std::{env, io, sync::Arc, time::Duration};
use uuid::Uuid;

const PLAN_READ: &str = "manufacturing.plan.read";
const MONGO_DEADLINE: Duration = Duration::from_secs(5);
const READY_DEADLINE: Duration = Duration::from_secs(1);

#[derive(Deserialize)]
struct Record {
    catalog: Catalog,
    #[serde(default, rename = "authoredRecipes")]
    authored_recipes: Vec<domain::Recipe>,
}

#[derive(Clone)]
struct App {
    auth: Auth,
    catalogs: Collection<Record>,
    boms: Collection<structure::model::BomDoc>,
    claims: Collection<Document>,
    imports: Collection<structure::import::Record>,
    stock_runs: Collection<stock_run::Saved>,
    measured_runs: measured_run::Records,
    assembly: assembly::Records,
    settings: Collection<settings::Saved>,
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
    let catalogs = database.collection("catalogs");
    let boms = database.collection("bom_revisions");
    let claims = database.collection("bom_pin_claims");
    let imports = database.collection("bom_imports");
    let stock_runs = stock_run::records(&database);
    let measured_runs = measured_run::Records::new(&database);
    let assembly = assembly::Records::new(&database);
    let settings = settings::collection(&database);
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
        .route("/v1/manufacturing/products", get(products))
        .route("/v1/manufacturing/requirements:preview", post(plan))
        .merge(bom::routes())
        .merge(structure::routes())
        .merge(stock_run::routes())
        .merge(measured_run::routes())
        .merge(assembly::routes())
        .merge(settings::routes())
        .layer(middleware::from_fn(
            |request: Request, next: Next| async move {
                let mut response: Response = next.run(request).await;
                set_no_store_bearer_headers(&mut response);
                response
            },
        ))
        .layer(DefaultBodyLimit::max(4096))
        .with_state(App {
            auth,
            catalogs,
            boms,
            claims,
            imports,
            stock_runs,
            measured_runs,
            assembly,
            settings,
            bom_tags,
        });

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

fn scope_filter(tenant: Uuid, organization: Uuid) -> Document {
    doc! { "_id": { "tenant": tenant.to_string(), "organization": organization.to_string() } }
}

fn authorize(auth: &Auth, headers: &HeaderMap, permission: &str) -> Result<Scope, StatusCode> {
    auth.authorize(headers, permission)
        .map_err(Denial::scoped_http_status)
}

async fn load_record(app: &App, scope: Scope) -> Result<Option<Record>, StatusCode> {
    app.catalogs
        .find_one(scope_filter(scope.tenant, scope.organization))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

/// The legacy catalog plus the released structure revisions below `roots`.
async fn load_catalog(
    app: &App,
    scope: Scope,
    roots: Vec<(String, String)>,
) -> Result<Option<Catalog>, StatusCode> {
    let record = load_record(app, scope).await?;
    let mut catalog = record.map(|mut record| {
        record.catalog.recipes.extend(record.authored_recipes);
        record.catalog
    });
    if !roots.is_empty() {
        let known = |key: &(String, String)| {
            catalog
                .as_ref()
                .and_then(|catalog| catalog.pins_of(&key.0, &key.1))
        };
        let released = structure::store::closure(&app.boms, scope, roots, &known, false)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if !released.is_empty() {
            let catalog = catalog.get_or_insert_with(Catalog::default);
            for document in released.values() {
                catalog.recipes.push(
                    document
                        .to_recipe()
                        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
                );
            }
        }
    }
    Ok(catalog)
}

async fn load(
    app: App,
    headers: HeaderMap,
    roots: Vec<(String, String)>,
) -> Result<Catalog, StatusCode> {
    let scope = authorize(&app.auth, &headers, PLAN_READ)?;
    load_catalog(&app, scope, roots)
        .await?
        .ok_or(StatusCode::NOT_FOUND)
}

async fn products(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<Json<Vec<domain::Product>>, StatusCode> {
    Ok(Json(load(app, headers, Vec::new()).await?.products))
}

async fn plan(
    State(app): State<App>,
    headers: HeaderMap,
    Json(request): Json<Demand>,
) -> Result<Json<domain::Plan>, StatusCode> {
    let root = request.key();
    load(app, headers, vec![root])
        .await?
        .plan(request)
        .map(Json)
        .map_err(|error| match error {
            PlanError::UnknownProduct => StatusCode::NOT_FOUND,
            PlanError::InvalidQuantity | PlanError::Overflow => StatusCode::UNPROCESSABLE_ENTITY,
            PlanError::Cycle | PlanError::InvalidStructure => StatusCode::CONFLICT,
        })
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
