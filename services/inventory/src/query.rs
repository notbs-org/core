use crate::values::count_unit;
use crate::{line_key, material_plan, preview, stock_threshold};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::Response,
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
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct Inventory {
    pub db: Database,
    pub auth: Auth,
    pub stock_warehouse: Option<preview::Warehouse>,
}

impl Inventory {
    pub(super) fn reservation_filter(
        &self,
        scope: Scope,
        line: &Document,
    ) -> Result<Document, StatusCode> {
        let mut filter = doc! {"_id": line, "sourceEventId": {"$exists": true}};
        if let Some(warehouse) = self.automation_warehouse_for(scope)? {
            filter.insert(
                "stock",
                warehouse.stock_key(
                    preview::AUTOMATION_PRODUCT,
                    Some(preview::AUTOMATION_REVISION),
                ),
            );
        }
        Ok(filter)
    }

    pub(super) fn automation_warehouse_for(
        &self,
        scope: Scope,
    ) -> Result<Option<preview::Warehouse>, StatusCode> {
        let warehouse = self
            .stock_warehouse
            .filter(|warehouse| *warehouse == preview::AUTOMATION_WAREHOUSE);
        if warehouse.is_some_and(|warehouse| {
            scope.tenant != warehouse.tenant || scope.organization != warehouse.organization
        }) {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(warehouse)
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
    let count = |name| row.get_i32(name).ok().filter(|n| (0..=1000).contains(n));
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
    let selector = state.reservation_filter(scope, &key)?;
    let row = preview::reservations(&state.db)
        .find_one(selector)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    view(order, line, &row)
        .map(Json)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

pub(super) async fn serve(automation: Option<preview::Warehouse>) -> io::Result<()> {
    let auth = Auth::load(
        &preview::required("NABS_IDENTITY_POLICY")?,
        &preview::required("NABS_ISSUER_JWKS")?,
    )?;
    let db = preview::open().await?;
    let client = db.client().clone();
    let lifecycle = Lifecycle::default();
    let probe_lifecycle = lifecycle.clone();
    let ping = Arc::new(Ping::new(db.clone()));
    let shortage_notifications = if automation.is_none() {
        material_plan::shortage_notification::configured_scope()?
    } else {
        None
    };
    let router = Router::new()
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
                    StatusCode::NO_CONTENT
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }),
        )
        .route(
            "/v1/inventory/reservations/{order_id}/{line_id}",
            get(lookup),
        )
        .route(stock_threshold::PATH, get(stock_threshold::get))
        .route(crate::order_coverage::PATH, get(crate::order_coverage::get))
        .route(
            "/v1/inventory/reservations/{order_id}/{line_id}/material-plan",
            get(material_plan::get)
                .post(material_plan::create)
                .layer(Extension(shortage_notifications)),
        );
    let router = crate::shipment::http::routes(crate::order_receipt::http::routes(router)).route(
        "/v1/inventory/reservations/{order_id}/{line_id}/material-plan/procurement-handoff",
        get(material_plan::handoff::get).post(material_plan::handoff::send),
    );
    let router = if automation.is_some() {
        router
    } else {
        let warehouses = preview::Warehouses::serving();
        let router = crate::stock_correction::http::routes(router, warehouses);
        let router = crate::stock_import::routes(router, warehouses);
        crate::warehouse::stock_run::routes(crate::warehouse::routes(router))?
            .layer(Extension(crate::warehouse::order_admission::sales_peer()?))
            .route(
                material_plan::shortages::PATH,
                get(material_plan::shortages::get),
            )
    };
    let router = router
        .layer(DefaultBodyLimit::max(1024))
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
            auth,
            stock_warehouse: automation.or_else(|| preview::Warehouse::load_legacy().ok()),
        });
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
