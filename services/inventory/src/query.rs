use crate::values::count_unit;
use crate::{line_key, order_receipt::MAX_PIECES, preview, stock_threshold};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use mongodb::{
    Database,
    bson::{Document, doc},
};
use nabs_identity::{Auth, Denial, Scope};
use nabs_service_runtime::{
    config,
    lifecycle::{Lifecycle, ShutdownSignal},
    mongo::{self, Ping},
};
use serde::Serialize;
use std::{io, sync::Arc, time::Duration};
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct Inventory {
    pub db: Database,
    pub auth: Auth,
    pub stock_warehouse: Option<preview::Warehouse>,
}

impl Inventory {
    pub(super) fn reservation_filter(line: &Document) -> Document {
        doc! {"_id": line, "sourceEventId": {"$exists": true}}
    }
}

pub(super) fn authorize(
    auth: &Auth,
    headers: &HeaderMap,
    permission: &str,
) -> Result<Scope, StatusCode> {
    auth.authorize(headers, permission).map_err(denied)
}

/// The scope and the actor's display name from the token, for commands that record a step.
pub(super) fn authorize_named(
    auth: &Auth,
    headers: &HeaderMap,
    permission: &str,
) -> Result<(Scope, Option<String>), StatusCode> {
    auth.authorize_named(headers, permission)
        .map(|named| (named.scope, named.actor_name))
        .map_err(denied)
}

fn denied(error: Denial) -> StatusCode {
    match error {
        Denial::Unauthenticated => StatusCode::UNAUTHORIZED,
        Denial::InvalidScope => StatusCode::BAD_REQUEST,
        Denial::Forbidden => StatusCode::FORBIDDEN,
    }
}

#[derive(Serialize)]
struct Reservation {
    order_id: Uuid,
    line_id: Uuid,
    warehouse_id: Uuid,
    sku: String,
    /// `None` for an article kept without a product revision.
    product_revision: Option<String>,
    unit: &'static str,
    /// What is still to ship: it is lowered with every shipment, so reserved plus outstanding
    /// stays equal to it.
    requested: String,
    reserved: String,
    outstanding: String,
    /// What the line ordered: `requested + shipped`.
    ordered: String,
    shipped: String,
    source_event_id: Uuid,
}

fn view(order_id: Uuid, line_id: Uuid, row: &Document) -> Option<Reservation> {
    let stock = row.get_document("stock").ok()?;
    if stock.get_str("unit") != Ok(count_unit()) {
        return None;
    }
    let count = |name| {
        row.get_i32(name)
            .ok()
            .filter(|n| (0..=MAX_PIECES).contains(n))
    };
    let quantity = |name| count(name).map(|n| n.to_string());
    let shipped = match row.get("shipped") {
        None => 0,
        Some(_) => count("shipped")?,
    };
    let ordered = count("requested")?.checked_add(shipped)?;
    Some(Reservation {
        order_id,
        line_id,
        warehouse_id: Uuid::parse_str(stock.get_str("warehouseId").ok()?).ok()?,
        sku: stock.get_str("catalogSku").ok()?.into(),
        product_revision: match stock.get("productRevision")? {
            mongodb::bson::Bson::String(revision) => Some(revision.clone()),
            mongodb::bson::Bson::Null => None,
            _ => return None,
        },
        unit: count_unit(),
        requested: quantity("requested")?,
        reserved: quantity("reserved")?,
        outstanding: quantity("outstanding")?,
        ordered: ordered.to_string(),
        shipped: shipped.to_string(),
        source_event_id: Uuid::parse_str(row.get_str("sourceEventId").ok()?).ok()?,
    })
}

async fn lookup(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((order, line)): Path<(Uuid, Uuid)>,
) -> Result<Json<Reservation>, StatusCode> {
    let scope = authorize(&state.auth, &headers, "inventory.reservation.read")?;
    if order.is_nil() || line.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let key = line_key(
        &preview::scoped(scope.tenant, scope.organization),
        order,
        line,
    );
    let selector = Inventory::reservation_filter(&key);
    let row = preview::reservations(&state.db)
        .find_one(selector)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    view(order, line, &row)
        .map(Json)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

/// No answer before the stock of older releases has joined: a request waits a moment for it.
async fn joined(
    State(mut state): State<watch::Receiver<Option<usize>>>,
    request: Request,
    next: Next,
) -> Response {
    let ready = state.wait_for(Option::is_some);
    if !matches!(tokio::time::timeout(JOIN_WAIT, ready).await, Ok(Ok(_))) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    next.run(request).await
}

const JOIN_WAIT: Duration = Duration::from_secs(5);
/// Tells system health how many articles have old stock that could not join.
const UNJOINED: &str = "x-nabs-unjoined-articles";

pub(super) async fn serve() -> io::Result<()> {
    let auth = Auth::load(
        &preview::required("NABS_IDENTITY_POLICY")?,
        &preview::required("NABS_ISSUER_JWKS")?,
    )?;
    let db = preview::open().await?;
    let client = db.client().clone();
    let lifecycle = Lifecycle::default();
    let probe_lifecycle = lifecycle.clone();
    let ping = Arc::new(Ping::new(db.clone()));
    let stock = crate::warehouse::keep_joined(db.clone());
    let refused = stock.clone();
    let health = Router::new()
        .route("/health/live", get(|| async { StatusCode::NO_CONTENT }))
        .merge(nabs_service_runtime::version::router("inventory"))
        .route(
            "/health/ready",
            get(move || async move {
                if probe_lifecycle
                    .readiness(Duration::from_secs(1), async || ping.check().await)
                    .await
                    .is_ok()
                {
                    let mut ready = StatusCode::NO_CONTENT.into_response();
                    if let Some(articles) = refused.borrow().filter(|articles| *articles > 0) {
                        ready
                            .headers_mut()
                            .insert(UNJOINED, HeaderValue::from(articles));
                    }
                    ready
                } else {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
            }),
        );
    let router = Router::new()
        .route(
            "/v1/inventory/reservations/{order_id}/{line_id}",
            get(lookup),
        )
        .route(stock_threshold::PATH, get(stock_threshold::get))
        .route(crate::order_coverage::PATH, get(crate::order_coverage::get))
        .route(crate::order_usage::PATH, get(crate::order_usage::get));
    let router = crate::assembly::routes(crate::shipment::http::routes(
        crate::order_receipt::http::routes(router),
    ));
    let warehouses = preview::Warehouses::serving();
    let router = crate::stock_correction::http::routes(router, warehouses);
    let router = crate::stock_import::routes(router, warehouses);
    let router = crate::warehouse::stock_run::routes(crate::warehouse::routes(router))?;
    let router = router
        .route_layer(middleware::from_fn_with_state(stock, joined))
        .merge(health)
        .layer(DefaultBodyLimit::max(1024))
        .layer(middleware::from_fn(crate::refusal::explain))
        .layer(middleware::from_fn(
            |request: Request, next: Next| async move {
                let mut response: Response = next.run(request).await;
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                if response.status() == StatusCode::UNAUTHORIZED {
                    response
                        .headers_mut()
                        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
                }
                response
            },
        ))
        .with_state(Inventory {
            db,
            auth: auth.clone(),
            stock_warehouse: preview::Warehouse::load().ok(),
        });
    let router = nabs_table_export::with_exports(router, &auth, crate::export::LISTS, &[]);
    // Keep hostnames as well as numeric bind addresses.
    let bind =
        config::parse_or("NABS_BIND", String::from("127.0.0.1:8093")).map_err(io::Error::other)?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let signal = ShutdownSignal::install()?;
    lifecycle.mark_started();
    let result = axum::serve(
        listener,
        router.layer(axum::middleware::map_response(
            nabs_owner_http::problem::fill_empty_errors,
        )),
    )
    .with_graceful_shutdown(async move {
        signal.recv().await;
        lifecycle.begin_shutdown();
    })
    .await;
    if let Err(error) = mongo::shutdown(client, Duration::from_secs(5)).await {
        tracing::warn!(%error, "Inventory storage cleanup did not complete");
    }
    result
}
