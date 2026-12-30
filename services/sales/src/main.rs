mod abroad;
mod assistant_tools;
mod bank_statement;
mod calculation;
mod catalog;
mod costs;
mod delivery;
mod direct;
mod directory;
mod domain;
mod export;
mod internal;
mod invoice;
mod invoice_export;
mod letterhead;
mod order;
mod quotation;
mod recurring;
mod refusal;
mod shipment;
mod stage;
mod store;
mod tags;
mod timeline;
mod workload;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use domain::{CreateDraft, Draft, OrderView};
use nabs_identity::{Auth, Denial, NamedScope, Scope};
use nabs_owner_http::set_no_store_bearer_headers;
use nabs_service_runtime::{
    config,
    lifecycle::{Lifecycle, ShutdownSignal},
    mongo::{self, Ping},
    telemetry,
};
use serde::{Deserialize, Serialize};
use std::{env, io, sync::Arc, time::Duration};
use store::{Confirm, ConfirmOrder, Insert, SavedOrder, Store};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

#[derive(Clone)]
struct Sales {
    auth: Auth,
    orders: Store,
    boards: stage::Boards,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PageQuery {
    after: Option<Uuid>,
    limit: Option<u8>,
}

#[derive(Serialize)]
struct Page {
    items: Vec<OrderView>,
    next_after: Option<Uuid>,
}

impl PageQuery {
    fn bounds(&self) -> Result<(Option<Uuid>, usize), StatusCode> {
        let limit = self.limit.unwrap_or(25);
        if !(1..=50).contains(&limit) || self.after.is_some_and(|id| id.is_nil()) {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok((self.after, usize::from(limit)))
    }
}

/// Bodies with up to 50 lines, each with a text of up to 2000 characters. The largest order stays
/// below what Inventory and the registry read of it (256 KiB).
const LINES_BODY_LIMIT: usize = 128 * 1024;

const READ: &str = "sales.order.read";
const CREATE: &str = "sales.order.draft.create";
const CONFIRM: &str = "sales.order.confirm";

fn scope(auth: &Auth, headers: &HeaderMap, permission: &str) -> Result<Scope, StatusCode> {
    auth.authorize(headers, permission)
        .map_err(Denial::scoped_http_status)
}

/// The scope and the actor's display name from the token, for commands that record a step.
fn named_scope(
    auth: &Auth,
    headers: &HeaderMap,
    permission: &str,
) -> Result<NamedScope, StatusCode> {
    auth.authorize_named(headers, permission)
        .map_err(Denial::scoped_http_status)
}

async fn create(
    State(app): State<Sales>,
    headers: HeaderMap,
    input: Result<Json<CreateDraft>, JsonRejection>,
) -> Result<(StatusCode, Json<OrderView>), refusal::Refusal> {
    let scope = scope(&app.auth, &headers, CREATE)?;
    let Json(input) = input.map_err(command_rejection)?;
    if !input.is_valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    // An identical retry returns the original snapshots even if an upstream owner is down.
    if let Some(old) = app.orders.get(scope, input.id()).await.map_err(storage)? {
        return Ok(retry(old, scope, &input)?);
    }
    let offer = quotation::price(&input.offer(), &headers, scope, None).await?;
    let offer = offer
        .sold()
        .ok_or_else(|| refusal::Refusal::address_missing(offer.customer()))?;
    let created_at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let draft = Draft::new(input.id(), &offer, created_at);
    let order = SavedOrder::new(scope, input, draft);
    match app.orders.insert(&order).await.map_err(storage)? {
        Insert::Created => Ok((StatusCode::CREATED, Json(order.draft_view()))),
        Insert::AlreadyExists => {
            let saved = app
                .orders
                .get(scope, order.draft.id)
                .await
                .map_err(storage)?
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            if order.is_same_command_as(&saved) {
                Ok((StatusCode::OK, Json(saved.draft_view())))
            } else {
                Err(StatusCode::CONFLICT.into())
            }
        }
    }
}

fn command_rejection(err: JsonRejection) -> StatusCode {
    match err.status() {
        StatusCode::PAYLOAD_TOO_LARGE | StatusCode::UNSUPPORTED_MEDIA_TYPE => err.status(),
        _ => StatusCode::BAD_REQUEST,
    }
}

async fn confirm(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<ConfirmOrder>, JsonRejection>,
) -> Result<(HeaderMap, Json<OrderView>), StatusCode> {
    let scope = scope(&app.auth, &headers, CONFIRM)?;
    let Json(mut input) = input.map_err(command_rejection)?;
    if id.is_nil() || input.command_id.is_nil() || input.expected_revision == 0 {
        return Err(StatusCode::BAD_REQUEST);
    }
    input.letterhead_revision = letterhead::current(&headers, scope, &app.orders).await?;
    match app
        .orders
        .confirm(scope, id, input, traceparent(&headers).map(str::to_owned))
        .await
        .map_err(storage)?
    {
        Confirm::Saved(entry) => {
            let mut headers = HeaderMap::new();
            if let Some(number) = entry.order_number {
                let value =
                    HeaderValue::try_from(number).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
                headers.insert("sales-order-number", value);
            }
            Ok((headers, Json(entry.order)))
        }
        Confirm::Missing => Err(StatusCode::NOT_FOUND),
        Confirm::Conflict => Err(StatusCode::CONFLICT),
    }
}

fn traceparent(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all("traceparent").iter();
    values
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|value| values.next().is_none() && nabs_messaging::valid_traceparent(value))
}

fn retry(
    old: SavedOrder,
    scope: Scope,
    input: &CreateDraft,
) -> Result<(StatusCode, Json<OrderView>), StatusCode> {
    if old.is_retry(scope, input) {
        Ok((StatusCode::OK, Json(old.draft_view())))
    } else {
        Err(StatusCode::CONFLICT)
    }
}

async fn detail(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<OrderView>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    if id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let order = app
        .orders
        .get(scope, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    order_read(&app, &headers, scope, order).await
}

/// The confirmed order with this business number, read like `GET /v1/sales/orders/{id}`.
async fn by_number(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(number): Path<String>,
) -> Result<Json<OrderView>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    if !directory::valid_number(&number) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let order = app
        .orders
        .order_by_number(scope, &number)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    order_read(&app, &headers, scope, order).await
}

async fn order_read(
    app: &Sales,
    headers: &HeaderMap,
    scope: Scope,
    order: SavedOrder,
) -> Result<Json<OrderView>, StatusCode> {
    // Invoices show only to callers who may read them; billed notes are order facts.
    let invoices = if self::scope(&app.auth, headers, invoice::VIEW).is_ok() {
        let today = app.orders.company_today(scope).await.map_err(storage)?;
        Some(
            app.orders
                .order_invoices(scope, order.draft.id, today)
                .await
                .map_err(storage)?,
        )
    } else {
        None
    };
    let billed = (
        order.billed_shipments().to_vec(),
        order.billed_services().to_vec(),
    );
    let tags = app
        .orders
        .order_tags()
        .one(
            scope.tenant,
            scope.organization,
            &order.draft.id.to_string(),
        )
        .await
        .map_err(storage)?;
    Ok(Json(
        order
            .view()
            .with_billing((&billed.0, &billed.1), invoices)
            .with_tags(tags),
    ))
}

async fn check_order_document_attachment(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, StatusCode> {
    let verified = scope(&app.auth, &headers, READ)?;
    scope(&app.auth, &headers, CREATE)?;
    if id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    app.orders
        .get(verified, id)
        .await
        .map_err(storage)?
        .map(|_| StatusCode::NO_CONTENT)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn list(
    State(app): State<Sales>,
    headers: HeaderMap,
    Query(query): Query<PageQuery>,
) -> Result<Json<Page>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let (after, limit) = query.bounds()?;
    let (mut items, next_after) = app
        .orders
        .page(scope, after, limit)
        .await
        .map_err(storage)?;
    items.iter_mut().for_each(OrderView::drop_texts);
    Ok(Json(Page { items, next_after }))
}

fn storage(_: mongodb::error::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

fn required(key: &'static str) -> io::Result<String> {
    config::required(key).map_err(io::Error::other)
}

#[tokio::main]
async fn main() -> io::Result<()> {
    telemetry::init_json().map_err(io::Error::other)?;
    match env::args().nth(1).as_deref() {
        None => serve().await,
        Some("relay") => delivery::relay(open_orders().await?).await,
        Some("provision-shipments") => shipment::provision().await,
        Some("consume-shipments") => shipment::consume(open_orders().await?).await,
        Some(_) => Err(io::Error::other("Unknown Sales role")),
    }
}

async fn open_orders() -> io::Result<Store> {
    let uri = required("SALES_MONGODB_URI")?;
    let db = mongo::open_client(&uri, Duration::from_secs(5))
        .await
        .map_err(io::Error::other)?
        .database("sales");
    Store::open(db)
        .await
        .map_err(|_| io::Error::other("Could not initialize Sales storage"))
}

async fn serve() -> io::Result<()> {
    let orders = open_orders().await?;
    let auth = Auth::load(
        &required("NABS_IDENTITY_POLICY")?,
        &required("NABS_ISSUER_JWKS")?,
    )?;
    let client = orders.database().client().clone();
    let ping = Arc::new(Ping::new(orders.database().clone()));
    let lifecycle = Lifecycle::default();
    let probe_lifecycle = lifecycle.clone();
    let bind =
        config::parse_or("NABS_BIND", String::from("127.0.0.1:8092")).map_err(io::Error::other)?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let signal = ShutdownSignal::install()?;
    let router = Router::new()
        .route("/health/live", get(|| async { StatusCode::NO_CONTENT }))
        .merge(nabs_service_runtime::version::router("sales"))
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
            "/v1/sales/orders",
            get(list)
                .post(create)
                .layer(DefaultBodyLimit::max(LINES_BODY_LIMIT)),
        )
        .route("/v1/sales/orders/{id}", get(detail))
        .route("/v1/sales/orders/by-number/{number}", get(by_number))
        .route(
            "/v1/sales/orders/{id}/document-attach-check",
            get(check_order_document_attachment),
        )
        .route("/v1/sales/orders/{id}/confirmation", post(confirm))
        .merge(order::router())
        .merge(costs::router())
        .merge(workload::router())
        .merge(abroad::router())
        .merge(invoice::router())
        .merge(direct::router())
        .merge(recurring::router())
        .merge(internal::router())
        .merge(bank_statement::router())
        .merge(invoice_export::router())
        .merge(assistant_tools::router())
        .merge(shipment::router())
        .merge(timeline::router())
        .merge(stage::router())
        .route("/v1/sales/order-directory", get(directory::list))
        .route(
            "/v1/sales/order-directory/combined",
            get(directory::combined),
        )
        .merge(quotation::router())
        .merge(calculation::router())
        .merge(tags::router())
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::from_fn(refusal::explain))
        .layer(middleware::from_fn(
            |request: Request, next: Next| async move {
                let mut response: Response = next.run(request).await;
                set_no_store_bearer_headers(&mut response);
                response
            },
        ))
        .with_state(Sales {
            auth: auth.clone(),
            orders: orders.clone(),
            boards: stage::Boards::default(),
        });
    let router = nabs_table_export::with_exports(router, &auth, export::LISTS, export::RECORDS);
    let earlier = orders;
    lifecycle.mark_started();
    tokio::spawn(async move {
        if let Err(error) = earlier.keep_earlier_papers().await {
            tracing::warn!(%error, "Sales keeps the documents issued before later");
        }
    });
    tracing::info!("Sales listening");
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
        tracing::warn!(%error, "Sales storage cleanup did not complete");
    }
    result
}
