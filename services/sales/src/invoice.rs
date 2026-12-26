use crate::{
    PageQuery, READ, Sales, catalog, command_rejection,
    domain::{
        Letterhead,
        credit::{Amounts, Credit, CreditInvoice, Creditable},
        invoice::{Cancel, Cancellation, Invoice, Issue, Preview, seller_missing},
        local,
        payment::{Item, Payment, RecordPayment, ReversePayment, Reversed},
        small_business,
    },
    letterhead, named_scope,
    quotation::{pdf_headers, printed},
    refusal::Refusal,
    scope, storage,
    store::{
        invoice::{
            self as saved_invoice, Balances, CancelResult, CreditResult, PaymentResult,
            ResultOfIssue, ReversalResult, SavedInvoice,
        },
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

pub(crate) const ISSUE: &str = "sales.invoice.issue";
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
        .route(
            "/v1/sales/invoices/{id}/payments/{payment_id}/reversal",
            post(reverse),
        )
        .route("/v1/sales/invoice-numbers", get(numbers).put(start_numbers))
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
        .route("/v1/sales/invoices/{id}/credits", get(credits).post(credit))
        .route(
            "/v1/sales/invoices/{id}/credits:preview",
            post(preview_credit),
        )
        .route(
            "/v1/sales/invoices/{id}/credits/{credit_id}/pdf",
            get(credit_pdf),
        )
        .route(
            "/v1/sales/invoices/{id}/credits/{credit_id}/xml",
            get(credit_xml),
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
    } = named_scope(&app.auth, &headers, ISSUE)?;
    scope(&app.auth, &headers, VIEW)?;
    let Json(input) = body.map_err(command_rejection)?;
    if !input.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    let issuing = issuing(&app, &headers, caller).await?;
    match app
        .orders
        .cancel_invoice(
            (caller, actor_name.as_deref()),
            id,
            &input,
            (issuing.revision, issuing.now),
        )
        .await
        .map_err(storage)?
    {
        CancelResult::Created(own) => Ok((StatusCode::CREATED, Json(own))),
        CancelResult::Replay(own) => Ok((StatusCode::OK, Json(own))),
        CancelResult::Already => Err(StatusCode::CONFLICT.into()),
        CancelResult::Paid => Err(Refusal::invoice_paid()),
        CancelResult::Credited => Err(Refusal::invoice_credited()),
        CancelResult::Deducted => Err(Refusal::progress_deducted()),
        CancelResult::Missing => Err(StatusCode::NOT_FOUND.into()),
    }
}

#[derive(Serialize)]
struct Credits {
    items: Vec<Credit>,
    creditable: Vec<Creditable>,
}

/// The credit notes over parts of an invoice and what is left to credit.
async fn credits(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Credits>, StatusCode> {
    let caller = scope(&app.auth, &headers, VIEW)?;
    let saved = app
        .orders
        .invoice(caller, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let order = app.orders.get(caller, saved.invoice.order_id).await;
    let order = order.map_err(storage)?.ok_or(StatusCode::NOT_FOUND)?;
    let creditable = match &saved.cancellation {
        Some(_) => Vec::new(),
        None => {
            let progress = order.progress(id);
            let creditable = saved.invoice.creditable(&saved.credits, progress);
            creditable.ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        }
    };
    Ok(Json(Credits {
        items: saved.credits.into_iter().map(|own| own.entry).collect(),
        creditable,
    }))
}

/// What the same body would credit now; nothing is written.
async fn preview_credit(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Result<Json<CreditInvoice>, JsonRejection>,
) -> Result<Json<Amounts>, StatusCode> {
    let caller = scope(&app.auth, &headers, ISSUE)?;
    scope(&app.auth, &headers, VIEW)?;
    let Json(input) = body.map_err(command_rejection)?;
    if !input.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let saved = app
        .orders
        .invoice(caller, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if saved.cancellation.is_some() {
        return Err(StatusCode::CONFLICT);
    }
    let order = app.orders.get(caller, saved.invoice.order_id).await;
    let order = order.map_err(storage)?.ok_or(StatusCode::NOT_FOUND)?;
    let amounts = saved.credit(&order, &input);
    amounts.map(Json).ok_or(StatusCode::UNPROCESSABLE_ENTITY)
}

/// Credits a part of an invoice with a document of its own. Whoever may issue invoices may do
/// that.
async fn credit(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Result<Json<CreditInvoice>, JsonRejection>,
) -> Result<(StatusCode, Json<Credit>), StatusCode> {
    let NamedScope {
        scope: caller,
        actor_name,
    } = named_scope(&app.auth, &headers, ISSUE)?;
    scope(&app.auth, &headers, VIEW)?;
    let Json(input) = body.map_err(command_rejection)?;
    if !input.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let issuing = issuing(&app, &headers, caller).await?;
    let (by, issuing) = (
        (caller, actor_name.as_deref()),
        (issuing.revision, issuing.now),
    );
    match app
        .orders
        .credit_invoice(by, id, &input, issuing)
        .await
        .map_err(storage)?
    {
        CreditResult::Created(own) => Ok((StatusCode::CREATED, Json(*own))),
        CreditResult::Replay(own) => Ok((StatusCode::OK, Json(*own))),
        CreditResult::Conflict => Err(StatusCode::CONFLICT),
        CreditResult::Invalid => Err(StatusCode::UNPROCESSABLE_ENTITY),
        CreditResult::Missing => Err(StatusCode::NOT_FOUND),
    }
}

/// The invoice with one of its credit notes.
async fn credited(
    app: &Sales,
    headers: &HeaderMap,
    (id, credit): (Uuid, Uuid),
) -> Result<(Scope, Invoice, Credit), StatusCode> {
    let caller = scope(&app.auth, headers, VIEW)?;
    let saved = app
        .orders
        .invoice(caller, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let mut credits = saved.credits.into_iter().map(|own| own.entry);
    let own = credits.find(|own| own.id == credit);
    Ok((caller, saved.invoice, own.ok_or(StatusCode::NOT_FOUND)?))
}

async fn credit_pdf(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(path): Path<(Uuid, Uuid)>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let (caller, invoice, own) = credited(&app, &headers, path).await?;
    let document = printed(&app, caller, Paper::Credit(&invoice, &own)).await?;
    Ok((pdf_headers(&own.credit_number)?, document))
}

async fn credit_xml(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(path): Path<(Uuid, Uuid)>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let (caller, invoice, own) = credited(&app, &headers, path).await?;
    let paper = Paper::ECredit(&invoice, &own);
    exported_xml(&app, caller, paper, &own.credit_number).await
}

/// Who issues a document, and when on the company's clocks.
pub(crate) struct Issuing {
    pub revision: Option<u32>,
    pub seller: Option<Letterhead>,
    pub now: OffsetDateTime,
}

pub(crate) async fn issuing(
    app: &Sales,
    headers: &HeaderMap,
    caller: Scope,
) -> Result<Issuing, StatusCode> {
    let revision = letterhead::current(headers, caller, &app.orders).await?;
    let seller = app
        .orders
        .printed_letterhead(caller, revision)
        .await
        .map_err(storage)?;
    let country = seller.as_ref().map(|own| own.address.country.as_str());
    Ok(Issuing {
        revision,
        now: local(OffsetDateTime::now_utc(), country),
        seller,
    })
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
    let today = app
        .orders
        .company_now(caller)
        .await
        .map_err(storage)?
        .date();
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
    /// Payments taken back; they count nowhere.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    reversed: Vec<Reversed>,
}

impl Ledger {
    fn of(saved: SavedInvoice, now: OffsetDateTime) -> Self {
        Self {
            item: saved.item(now.date()),
            payments: saved.payments.into_iter().map(|p| p.entry).collect(),
            reversed: saved.reversed_payments,
        }
    }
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
    let now = app.orders.company_now(caller).await.map_err(storage)?;
    Ok(Json(Ledger::of(saved, now)))
}

/// Takes back a payment somebody recorded wrongly. Whoever may record payments may do that.
async fn reverse(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path((id, payment)): Path<(Uuid, Uuid)>,
    body: Result<Json<ReversePayment>, JsonRejection>,
) -> Result<Json<Ledger>, StatusCode> {
    let NamedScope {
        scope: caller,
        actor_name,
    } = named_scope(&app.auth, &headers, "sales.payment.record")?;
    scope(&app.auth, &headers, VIEW)?;
    let Json(input) = body.map_err(command_rejection)?;
    if !input.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let now = app.orders.company_now(caller).await.map_err(storage)?;
    match app
        .orders
        .reverse_payment((caller, actor_name.as_deref()), (id, payment), &input)
        .await
        .map_err(storage)?
    {
        ReversalResult::Saved(saved) => Ok(Json(Ledger::of(*saved, now))),
        ReversalResult::Missing => Err(StatusCode::NOT_FOUND),
        ReversalResult::Conflict => Err(StatusCode::CONFLICT),
    }
}

#[derive(Serialize)]
struct Numbers {
    /// What the next invoice will be called.
    next_number: String,
    next: i64,
    /// Whether the start can still be set.
    changeable: bool,
}

async fn numbers(
    State(app): State<Sales>,
    headers: HeaderMap,
) -> Result<Json<Numbers>, StatusCode> {
    let caller = scope(&app.auth, &headers, VIEW)?;
    let (last, changeable) = app.orders.invoice_numbers(caller).await.map_err(storage)?;
    Ok(Json(Numbers {
        next_number: format!("INV-{:08}", last + 1),
        next: last + 1,
        changeable,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartNumbers {
    next: i64,
}

/// A company that moves here continues the invoice numbers it had, before its first invoice.
async fn start_numbers(
    State(app): State<Sales>,
    headers: HeaderMap,
    body: Result<Json<StartNumbers>, JsonRejection>,
) -> Result<Json<Numbers>, StatusCode> {
    let caller = scope(&app.auth, &headers, ISSUE)?;
    scope(&app.auth, &headers, VIEW)?;
    let Json(input) = body.map_err(command_rejection)?;
    if !(1..=99_999_999).contains(&input.next) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    if !app
        .orders
        .start_invoice_numbers(caller, input.next)
        .await
        .map_err(storage)?
    {
        return Err(StatusCode::CONFLICT);
    }
    numbers(State(app), headers).await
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
    let now = app.orders.company_now(caller).await.map_err(storage)?;
    if !input.valid(now.date()) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    match app
        .orders
        .record_payment((caller, actor_name.as_deref()), id, input, now)
        .await
        .map_err(storage)?
    {
        PaymentResult::Saved(payment) => Ok(Json(*payment)),
        PaymentResult::Repeated => Err(Refusal::payment_repeated()),
        PaymentResult::DiscountLate => Err(Refusal::cash_discount_late()),
        PaymentResult::Conflict => Err(StatusCode::CONFLICT.into()),
        PaymentResult::Missing => Err(StatusCode::NOT_FOUND.into()),
    }
}

async fn issue(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(order): Path<Uuid>,
    input: Result<Json<Issue>, JsonRejection>,
) -> Result<(StatusCode, Json<Invoice>), Refusal> {
    let NamedScope {
        scope: caller,
        actor_name,
    } = named_scope(&app.auth, &headers, ISSUE)?;
    scope(&app.auth, &headers, READ)?;
    let Json(input) = input.map_err(command_rejection)?;
    if order.is_nil() || !input.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    let result = if let Some(old) = app
        .orders
        .invoice(caller, input.command_id)
        .await
        .map_err(storage)?
    {
        old.replay(caller, order, &input)
    } else {
        let issuing = issuing(&app, &headers, caller).await?;
        let needs_vat_id = input
            .vat_rates
            .iter()
            .any(|rate| rate.tax_case.needs_vat_id());
        if !seller_missing(issuing.seller.as_ref(), needs_vat_id).is_empty() {
            return Err(Refusal::seller_incomplete());
        }
        // Lines the command leaves unrated take their article's VAT rate from Master Data.
        let saved = app
            .orders
            .get(caller, order)
            .await
            .map_err(storage)?
            .ok_or(StatusCode::NOT_FOUND)?;
        let unrated = saved.unrated_articles(&saved.billable(&input));
        let customer = saved.current().offer().customer().id();
        let (article_vat, customer) = tokio::try_join!(
            catalog::vat_rates(&headers, caller, &unrated),
            catalog::customer_now(&headers, caller, customer),
        )?;
        app.orders
            .issue(
                (caller, actor_name.as_deref()),
                order,
                &input,
                (issuing.revision, issuing.now),
                (
                    &article_vat,
                    customer.as_ref(),
                    small_business(issuing.seller.as_ref()),
                ),
            )
            .await
            .map_err(storage)?
    };
    match result {
        ResultOfIssue::Created(value) => Ok((StatusCode::CREATED, Json(*value))),
        ResultOfIssue::Replay(value) => Ok((StatusCode::OK, Json(*value))),
        ResultOfIssue::Conflict => Err(StatusCode::CONFLICT.into()),
        ResultOfIssue::Missing => Err(StatusCode::NOT_FOUND.into()),
        ResultOfIssue::CustomerVatId => Err(Refusal::customer_vat_id_missing()),
        ResultOfIssue::ProgressLeft => Err(Refusal::progress_left()),
        ResultOfIssue::TotalChanged(total) => Err(Refusal::invoice_total_changed(&total)),
        ResultOfIssue::Invalid => Err(StatusCode::UNPROCESSABLE_ENTITY.into()),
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
    let caller = scope(&app.auth, &headers, ISSUE)?;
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
    let (article_vat, customer, issuing) = tokio::try_join!(
        catalog::vat_rates(&headers, caller, &billed),
        catalog::customer_now(&headers, caller, customer),
        issuing(&app, &headers, caller),
    )?;
    let small = small_business(issuing.seller.as_ref());
    let master_data = (&article_vat, customer.as_ref(), small);
    match saved_invoice::preview(&saved, caller, &input, master_data, issuing.now)
        .map_err(storage)?
    {
        ResultOfIssue::Created(invoice) => {
            let seller = issuing.seller.as_ref();
            let left = saved.progress_left(&invoice);
            let earlier_final = if invoice.final_invoice {
                let earlier = app.orders.earlier_final(caller, order).await;
                earlier.map_err(storage)?
            } else {
                None
            };
            let preview = Preview::new(*invoice, seller, &article_vat, left);
            Ok(Json(Preview {
                earlier_final,
                ..preview
            }))
        }
        ResultOfIssue::Invalid | ResultOfIssue::CustomerVatId => {
            Err(StatusCode::UNPROCESSABLE_ENTITY)
        }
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
