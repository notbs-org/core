use crate::{
    PageQuery, READ, Sales, catalog, command_rejection,
    domain::invoice::{Cancel, Cancellation, Invoice, Issue, Preview},
    domain::payment::{Item, Payment, RecordPayment},
    letterhead, named_scope,
    quotation::{pdf_headers, printed},
    refusal::Refusal,
    scope, storage,
    store::{
        invoice::{self as saved_invoice, Balances, CancelResult, PaymentResult, ResultOfIssue},
        issued::Paper,
    },
};
use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    routing::{get, post},
};
use nabs_identity::{NamedScope, Scope};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

pub(crate) const VIEW: &str = "sales.invoice.read";

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route("/v1/sales/orders/{id}/invoices", post(issue))
        .route("/v1/sales/orders/{id}/invoices:preview", post(preview))
        .route("/v1/sales/invoices", get(list))
        .route(
            "/v1/sales/invoices/{id}/payments",
            get(payments).post(record),
        )
        .route("/v1/sales/invoices/{id}", get(detail))
        .route("/v1/sales/invoices/by-number/{number}", get(by_number))
        .route("/v1/sales/invoices/{id}/pdf", get(pdf))
        .route("/v1/sales/invoices/{id}/xml", get(xml))
        .route("/v1/sales/invoices/{id}/cancellation", post(cancel))
        .route(
            "/v1/sales/invoices/{id}/cancellation/pdf",
            get(cancellation_pdf),
        )
        .route(
            "/v1/sales/invoices/{id}/cancellation/xml",
            get(cancellation_xml),
        )
        .layer(DefaultBodyLimit::max(16 * 1024))
}

async fn xml(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let caller = scope(&app.auth, &headers, VIEW)?;
    let invoice = app
        .orders
        .invoice(caller, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?
        .invoice;
    exported_xml(
        &app,
        caller,
        Paper::EInvoice(&invoice),
        &invoice.invoice_number,
    )
    .await
}

async fn exported_xml(
    app: &Sales,
    caller: Scope,
    paper: Paper<'_>,
    number: &str,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let xml = app
        .orders
        .paper(caller, paper)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let mut response = HeaderMap::new();
    response.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    response.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::try_from(format!("attachment; filename=\"{number}.xml\""))
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
    );
    Ok((response, xml))
}

async fn pdf(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let caller = scope(&app.auth, &headers, VIEW)?;
    let invoice = app
        .orders
        .invoice(caller, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?
        .invoice;
    let document = printed(&app, caller, Paper::Invoice(&invoice)).await?;
    Ok((pdf_headers(&invoice.invoice_number)?, document))
}

/// The invoice with its cancellation; 404 while it is not cancelled.
async fn cancelled(
    app: &Sales,
    headers: &HeaderMap,
    id: Uuid,
) -> Result<(Scope, Invoice, Cancellation), StatusCode> {
    let caller = scope(&app.auth, headers, VIEW)?;
    let saved = app
        .orders
        .invoice(caller, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let cancellation = saved.cancellation.ok_or(StatusCode::NOT_FOUND)?;
    Ok((caller, saved.invoice, cancellation))
}

async fn cancellation_pdf(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let (caller, invoice, own) = cancelled(&app, &headers, id).await?;
    let document = printed(&app, caller, Paper::Cancellation(&invoice, &own)).await?;
    Ok((pdf_headers(&own.cancellation_number)?, document))
}

async fn cancellation_xml(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let (caller, invoice, own) = cancelled(&app, &headers, id).await?;
    let paper = Paper::ECancellation(&invoice, &own);
    exported_xml(&app, caller, paper, &own.cancellation_number).await
}

/// Cancels a whole invoice with a document of its own. Whoever may issue invoices may cancel
/// them.
async fn cancel(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Result<Json<Cancel>, JsonRejection>,
) -> Result<(StatusCode, Json<Cancellation>), Refusal> {
    let NamedScope {
        scope: caller,
        actor_name,
    } = named_scope(&app.auth, &headers, "sales.invoice.issue")?;
    scope(&app.auth, &headers, VIEW)?;
    let Json(input) = body.map_err(command_rejection)?;
    if !input.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    let letterhead = letterhead::current(&headers, caller, &app.orders).await?;
    match app
        .orders
        .cancel_invoice((caller, actor_name.as_deref()), id, &input, letterhead)
        .await
        .map_err(storage)?
    {
        CancelResult::Created(own) => Ok((StatusCode::CREATED, Json(own))),
        CancelResult::Replay(own) => Ok((StatusCode::OK, Json(own))),
        CancelResult::Already => Err(StatusCode::CONFLICT.into()),
        CancelResult::Paid => Err(Refusal::invoice_paid()),
        CancelResult::Missing => Err(StatusCode::NOT_FOUND.into()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    after: Option<Uuid>,
    limit: Option<u8>,
    #[serde(default)]
    unpaid: bool,
    #[serde(default)]
    overdue: bool,
    #[serde(default)]
    paid: bool,
    /// Answer only `count`, with no items.
    #[serde(default)]
    count_only: bool,
    /// Only the invoices of this customer.
    customer_id: Option<Uuid>,
}

#[derive(Serialize)]
struct Page {
    items: Vec<Item>,
    next_after: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    count: Option<u64>,
}

async fn list(
    State(app): State<Sales>,
    headers: HeaderMap,
    query: Result<Query<List>, QueryRejection>,
) -> Result<Json<Page>, StatusCode> {
    let caller = scope(&app.auth, &headers, VIEW)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let wanted = Balances {
        unpaid: query.unpaid,
        overdue: query.overdue,
        paid: query.paid,
        customer: query.customer_id,
    };
    if query.customer_id.is_some_and(|id| id.is_nil()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Settled invoices have no balance, so a paid filter excludes the other two.
    if wanted.paid && (wanted.unpaid || wanted.overdue) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let (after, limit) = PageQuery {
        after: query.after,
        limit: query.limit,
    }
    .bounds()?;
    let today = OffsetDateTime::now_utc().date();
    if query.count_only {
        let count = app
            .orders
            .count_items(caller, today, wanted)
            .await
            .map_err(storage)?;
        return Ok(Json(Page {
            items: Vec::new(),
            next_after: None,
            count: Some(count),
        }));
    }
    let (items, next_after) = app
        .orders
        .items(caller, after, limit, today, wanted)
        .await
        .map_err(storage)?;
    Ok(Json(Page {
        items,
        next_after,
        count: None,
    }))
}

#[derive(Serialize)]
struct Ledger {
    item: Item,
    payments: Vec<Payment>,
}

async fn payments(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Ledger>, StatusCode> {
    let caller = scope(&app.auth, &headers, VIEW)?;
    let saved = app
        .orders
        .invoice(caller, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(Ledger {
        item: saved.item(OffsetDateTime::now_utc().date()),
        payments: saved.payments.into_iter().map(|p| p.entry).collect(),
    }))
}

async fn record(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Result<Json<RecordPayment>, JsonRejection>,
) -> Result<Json<Payment>, Refusal> {
    let NamedScope {
        scope: caller,
        actor_name,
    } = named_scope(&app.auth, &headers, "sales.payment.record")?;
    scope(&app.auth, &headers, VIEW)?;
    let Json(input) = body.map_err(command_rejection)?;
    if !input.valid(OffsetDateTime::now_utc().date()) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    match app
        .orders
        .record_payment((caller, actor_name.as_deref()), id, input)
        .await
        .map_err(storage)?
    {
        PaymentResult::Saved(payment) => Ok(Json(*payment)),
        PaymentResult::Repeated => Err(Refusal::payment_repeated()),
        PaymentResult::Conflict => Err(StatusCode::CONFLICT.into()),
        PaymentResult::Missing => Err(StatusCode::NOT_FOUND.into()),
    }
}

async fn issue(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(order): Path<Uuid>,
    input: Result<Json<Issue>, JsonRejection>,
) -> Result<(StatusCode, Json<Invoice>), StatusCode> {
    let NamedScope {
        scope: caller,
        actor_name,
    } = named_scope(&app.auth, &headers, "sales.invoice.issue")?;
    scope(&app.auth, &headers, READ)?;
    let Json(input) = input.map_err(command_rejection)?;
    if order.is_nil() || !input.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let result = if let Some(old) = app
        .orders
        .invoice(caller, input.command_id)
        .await
        .map_err(storage)?
    {
        old.replay(caller, order, &input)
    } else {
        let revision = letterhead::current(&headers, caller, &app.orders).await?;
        // Lines the command leaves unrated take their article's VAT rate from Master Data.
        let saved = app
            .orders
            .get(caller, order)
            .await
            .map_err(storage)?
            .ok_or(StatusCode::NOT_FOUND)?;
        let unrated = saved.unrated_articles(&saved.billable(&input));
        let customer = saved.current().offer().customer().id();
        let (article_vat, vat_id) = tokio::try_join!(
            catalog::vat_rates(&headers, caller, &unrated),
            catalog::vat_id(&headers, caller, customer),
        )?;
        app.orders
            .issue(
                (caller, actor_name.as_deref()),
                order,
                &input,
                revision,
                (&article_vat, vat_id.as_deref()),
            )
            .await
            .map_err(storage)?
    };
    match result {
        ResultOfIssue::Created(value) => Ok((StatusCode::CREATED, Json(*value))),
        ResultOfIssue::Replay(value) => Ok((StatusCode::OK, Json(*value))),
        ResultOfIssue::Conflict => Err(StatusCode::CONFLICT),
        ResultOfIssue::Missing => Err(StatusCode::NOT_FOUND),
        ResultOfIssue::Invalid => Err(StatusCode::UNPROCESSABLE_ENTITY),
    }
}

/// What issuing the same body now would invoice, so a person sees the total before the invoice
/// is final. Nothing is written.
async fn preview(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(order): Path<Uuid>,
    input: Result<Json<Issue>, JsonRejection>,
) -> Result<Json<Preview>, StatusCode> {
    let caller = scope(&app.auth, &headers, "sales.invoice.issue")?;
    scope(&app.auth, &headers, READ)?;
    let Json(input) = input.map_err(command_rejection)?;
    if order.is_nil() || !input.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let saved = app
        .orders
        .get(caller, order)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    // The rated lines too: a hint tells where the rate is not the article's.
    let billed = saved.billed_articles(&saved.billable(&input), |_| true);
    let customer = saved.current().offer().customer().id();
    let (article_vat, vat_id) = tokio::try_join!(
        catalog::vat_rates(&headers, caller, &billed),
        catalog::vat_id(&headers, caller, customer),
    )?;
    match saved_invoice::preview(&saved, caller, &input, &article_vat, vat_id.as_deref())
        .map_err(storage)?
    {
        ResultOfIssue::Created(invoice) => {
            let revision = letterhead::current(&headers, caller, &app.orders).await?;
            let seller = app
                .orders
                .printed_letterhead(caller, revision)
                .await
                .map_err(storage)?;
            Ok(Json(Preview::new(*invoice, seller.as_ref(), &article_vat)))
        }
        ResultOfIssue::Invalid => Err(StatusCode::UNPROCESSABLE_ENTITY),
        _ => Err(StatusCode::CONFLICT),
    }
}

async fn by_number(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(number): Path<String>,
) -> Result<Json<Invoice>, StatusCode> {
    let caller = scope(&app.auth, &headers, VIEW)?;
    app.orders
        .invoice_by_number(caller, &number)
        .await
        .map_err(storage)?
        .map(|saved| Json(saved.invoice))
        .ok_or(StatusCode::NOT_FOUND)
}

async fn detail(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Invoice>, StatusCode> {
    let caller = scope(&app.auth, &headers, VIEW)?;
    app.orders
        .invoice(caller, id)
        .await
        .map_err(storage)?
        .map(|saved| Json(saved.invoice))
        .ok_or(StatusCode::NOT_FOUND)
}
