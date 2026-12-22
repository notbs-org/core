use crate::{
    PageQuery, Sales, catalog, command_rejection,
    domain::{
        OfferChanges, OfferInput, OrderView, QuotedOffer, Replaced, keep_ids, offer_changes,
        parse_date, valid_delivery_date, valid_subject,
    },
    named_scope,
    refusal::Refusal,
    scope, storage,
    store::{NumberFilter, Pending, SavedQuotation, Validity, issued::Paper},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    routing::{get, post, put},
};
use nabs_identity::{NamedScope, Scope};
use nabs_values::{FormattedText, Money};
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

pub(crate) const READ: &str = "sales.quotation.read";
pub(crate) const WRITE_DRAFT: &str = "sales.quotation.draft.write";
const ISSUE: &str = "sales.quotation.issue";
const DECIDE: &str = "sales.quotation.record-decision";
const CONVERT: &str = "sales.quotation.convert";

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route("/v1/sales/quotations", get(list).post(create))
        .route("/v1/sales/quotations/{id}", get(detail).put(update))
        .route("/v1/sales/quotations/by-number/{number}", get(by_number))
        .route(
            "/v1/sales/quotations/{id}/document-attach-check",
            get(check_document_attachment),
        )
        .route("/v1/sales/quotations/{id}/heading", put(set_heading))
        .route("/v1/sales/quotations/{id}/issue", post(issue))
        .route("/v1/sales/quotations/{id}/accept", post(accept))
        .route("/v1/sales/quotations/{id}/decline", post(decline))
        .route("/v1/sales/quotations/{id}/conversion", post(convert))
        .route("/v1/sales/quotations/{id}/pdf", get(pdf))
        .route(
            "/v1/sales/quotations/{id}/versions",
            get(versions).post(start_version),
        )
        .route("/v1/sales/quotations/{id}/versions/{version}", get(version))
        .route(
            "/v1/sales/quotations/{id}/versions/{version}/pdf",
            get(version_pdf),
        )
        .route(
            "/v1/sales/quotations/{id}/draft-version/discard",
            post(discard_version),
        )
        .route("/v1/sales/quotation-line-texts", get(line_texts))
        .layer(DefaultBodyLimit::max(crate::LINES_BODY_LIMIT))
}

/// Prices an offer. An existing document keeps its price basis in `gross`; a new one (`None`)
/// takes the company's.
pub(crate) async fn price(
    input: &OfferInput,
    headers: &HeaderMap,
    scope: Scope,
    gross: Option<bool>,
) -> Result<QuotedOffer, Refusal> {
    if !input.is_valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    if input.customer_id.is_none() && input.subject.is_none() {
        return Err(Refusal::unnamed());
    }
    if let Some(date) = input.delivery_date.as_deref() {
        if parse_date(date).is_none() {
            return Err(StatusCode::BAD_REQUEST.into());
        }
        if !valid_delivery_date(date, OffsetDateTime::now_utc().date()) {
            return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
        }
    }
    let wanted: Vec<catalog::Wanted> = input
        .lines
        .iter()
        .filter(|line| !line.sku.is_empty())
        .map(|line| (line.sku.as_str(), line.product_revision.as_deref()))
        .collect();
    let gross = match gross {
        Some(gross) => gross,
        None => crate::letterhead::prices_include_vat(headers, scope).await?,
    };
    let (customer, products) =
        catalog::snapshots(headers, scope, input.customer_id, &wanted).await?;
    QuotedOffer::priced(input, customer, &products, gross).map_err(Refusal::from)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateQuotation {
    id: Uuid,
    offer: OfferInput,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateQuotation {
    expected_revision: u32,
    offer: OfferInput,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetHeading {
    expected_revision: u32,
    #[serde(default)]
    customer_id: Option<Uuid>,
    #[serde(default)]
    subject: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueQuotation {
    expected_revision: u32,
    valid_until: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordDecision {
    expected_revision: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConvertQuotation {
    pub expected_revision: u32,
    pub command_id: Uuid,
    /// The new order's ID; the command ID when left out.
    #[serde(default)]
    pub order_id: Option<Uuid>,
    /// The requested or promised delivery date of the new order, `YYYY-MM-DD`.
    #[serde(default)]
    pub delivery_date: Option<String>,
    /// The company profile revision Sales keeps for printing; not part of the request.
    #[serde(skip)]
    pub letterhead_revision: Option<u32>,
    #[serde(skip)]
    pub traceparent: Option<String>,
}

impl ConvertQuotation {
    pub(crate) fn order_id(&self) -> Uuid {
        self.order_id.unwrap_or(self.command_id)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Draft,
    Issued,
    Accepted,
    Declined,
    Expired,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Decision {
    Accepted,
    Declined,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Issuance {
    pub quotation_number: String,
    pub issued_at: String,
    pub issued_by: String,
    /// The actor's display name from the token at the time, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_by_name: Option<String>,
    /// The last day the offer is valid, `YYYY-MM-DD`: what the paper and every screen show.
    #[serde(default)]
    pub valid_through: String,
    /// The moment that day ends for the company.
    pub valid_until: String,
    pub issued_revision: u32,
    /// The company profile revision the quotation prints its letterhead from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub letterhead_revision: Option<u32>,
    /// The issued version this one replaces; absent for the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<Replaced>,
}

/// The next version of an issued quotation, while it is written.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct DraftVersion {
    pub version: u32,
    pub offer: QuotedOffer,
    pub created_at: String,
    pub created_by: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum VersionStatus {
    Draft,
    Issued,
    Accepted,
    Declined,
    Expired,
    /// A later version was issued: it is only read now.
    Replaced,
}

impl From<Status> for VersionStatus {
    fn from(status: Status) -> Self {
        match status {
            Status::Draft => Self::Draft,
            Status::Issued => Self::Issued,
            Status::Accepted => Self::Accepted,
            Status::Declined => Self::Declined,
            Status::Expired => Self::Expired,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct VersionSummary {
    pub version: u32,
    pub status: VersionStatus,
    pub total: Money,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub issuance: Option<Issuance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<CustomerDecision>,
}

#[derive(Serialize)]
struct Versions {
    items: Vec<VersionSummary>,
}

/// One version with its offer and what it changed for the customer.
#[derive(Serialize)]
struct VersionView {
    #[serde(flatten)]
    summary: VersionSummary,
    offer: QuotedOffer,
    /// Against the version before; absent for the first.
    #[serde(skip_serializing_if = "Option::is_none")]
    changes: Option<OfferChanges>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct CustomerDecision {
    pub outcome: Decision,
    pub decided_at: String,
    pub recorded_by: String,
    /// The actor's display name from the token at the time, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_by_name: Option<String>,
    pub revision: u32,
}

#[derive(Serialize)]
pub(crate) struct ConversionView {
    pub order_id: Uuid,
    pub converted_at: String,
    pub converted_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub converted_by_name: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct Quotation {
    pub id: Uuid,
    pub revision: u32,
    pub status: Status,
    pub created_at: String,
    pub updated_at: String,
    /// No offer was written from its calculation yet; only shown to who may calculate.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub calculation_only: bool,
    /// The offer of `version`: the first draft, then the version issued last.
    pub offer: QuotedOffer,
    pub version: u32,
    /// The next version while it is written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<DraftVersion>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub issuance: Option<Issuance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<CustomerDecision>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversion: Option<ConversionView>,
    /// The quotation's tags, on reads.
    #[serde(skip_serializing_if = "nabs_record_tags::untagged")]
    pub tags: Option<Vec<String>>,
}

#[derive(Serialize)]
struct Page {
    items: Vec<Quotation>,
    next_after: Option<Uuid>,
}

pub(crate) fn check_id(id: Uuid) -> Result<(), StatusCode> {
    if id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

pub(crate) fn check_revision(revision: u32) -> Result<(), StatusCode> {
    if revision == 0 {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

pub(crate) enum Change<T> {
    Saved(T),
    Missing,
    Conflict,
    /// The state forbids the command for a business reason: an expired offer, or a delivery
    /// date in the past.
    Rejected,
}

impl<T> Change<T> {
    pub(crate) fn response(self) -> Result<Json<T>, StatusCode> {
        match self {
            Self::Saved(value) => Ok(Json(value)),
            Self::Missing => Err(StatusCode::NOT_FOUND),
            Self::Conflict => Err(StatusCode::CONFLICT),
            Self::Rejected => Err(StatusCode::UNPROCESSABLE_ENTITY),
        }
    }
}

pub(crate) enum Conversion {
    Created(OrderView),
    Replayed(OrderView),
}

async fn create(
    State(app): State<Sales>,
    headers: HeaderMap,
    input: Result<Json<CreateQuotation>, JsonRejection>,
) -> Result<(StatusCode, Json<Quotation>), Refusal> {
    let scope = scope(&app.auth, &headers, WRITE_DRAFT)?;
    let Json(input) = input.map_err(command_rejection)?;
    check_id(input.id)?;
    let saved = app
        .orders
        .get_quotation(scope, input.id)
        .await
        .map_err(storage)?;
    if let Some(saved) = saved {
        return saved
            .create_retry(scope, &input.offer)
            .map(|original| (StatusCode::OK, Json(original)))
            .ok_or(StatusCode::CONFLICT.into());
    }

    let offer = price(&input.offer, &headers, scope, None).await?;
    let saved = app
        .orders
        .insert_quotation(scope, input.id, (&input.offer, offer), false)
        .await
        .map_err(storage)?;
    match saved {
        Some(quotation) => Ok((StatusCode::CREATED, Json(quotation))),
        None => app
            .orders
            .get_quotation(scope, input.id)
            .await
            .map_err(storage)?
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
            .create_retry(scope, &input.offer)
            .map(|original| (StatusCode::OK, Json(original)))
            .ok_or(StatusCode::CONFLICT.into()),
    }
}

async fn detail(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Quotation>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let saved = readable(&app, &headers, scope, id).await?;
    let mut quotation = saved.view(OffsetDateTime::now_utc()).map_err(storage)?;
    quotation.tags = Some(
        app.orders
            .quotation_tags()
            .one(scope.tenant, scope.organization, &id.to_string())
            .await
            .map_err(storage)?,
    );
    Ok(Json(quotation))
}

/// Adds each quotation's tags with one read for the page.
async fn with_tags(app: &Sales, scope: Scope, items: &mut [Quotation]) -> Result<(), StatusCode> {
    let mut tags = app
        .orders
        .quotation_tags()
        .of(
            scope.tenant,
            scope.organization,
            items.iter().map(|item| item.id.to_string()),
        )
        .await
        .map_err(storage)?;
    for item in items {
        item.tags = Some(tags.remove(&item.id.to_string()).unwrap_or_default());
    }
    Ok(())
}

async fn check_document_attachment(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, StatusCode> {
    let verified = scope(&app.auth, &headers, READ)?;
    scope(&app.auth, &headers, WRITE_DRAFT)?;
    readable(&app, &headers, verified, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    after: Option<Uuid>,
    limit: Option<u8>,
    /// Selects the one issued quotation with this number.
    quotation_number: Option<String>,
    /// Issued quotations whose number starts with this part of `SQ-00000000`.
    number_prefix: Option<String>,
    /// Quotations waiting for a step: `issue` (drafts) or `convert` (accepted, no order yet).
    pending: Option<Pending>,
    /// Only the quotations of this customer; combines with the other filters.
    customer_id: Option<Uuid>,
    /// Only quotations carrying this tag (any case); combines with the other filters.
    tag: Option<String>,
}

/// A beginning of a quotation number, `S` up to a whole `SQ-` number, case ignored; in
/// canonical upper case.
fn number_prefix(prefix: &str) -> Option<String> {
    let prefix = prefix.to_ascii_uppercase();
    let canonical = match prefix.strip_prefix("SQ-") {
        Some(digits) => digits.len() <= 19 && digits.bytes().all(|b| b.is_ascii_digit()),
        None => !prefix.is_empty() && "SQ-".starts_with(prefix.as_str()),
    };
    canonical.then_some(prefix)
}

/// `SQ-` and eight digits, or nine to nineteen without a leading zero; never all zeros.
fn quotation_number(number: &str) -> bool {
    number.strip_prefix("SQ-").is_some_and(|digits| {
        digits.bytes().all(|b| b.is_ascii_digit())
            && (digits.len() == 8 && digits != "00000000"
                || (9..=19).contains(&digits.len()) && !digits.starts_with('0'))
    })
}

async fn list(
    State(app): State<Sales>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Page>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let (after, limit) = PageQuery {
        after: query.after,
        limit: query.limit,
    }
    .bounds()?;
    if query.customer_id.is_some_and(|id| id.is_nil()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if query.pending.is_some()
        && (query.quotation_number.is_some() || query.number_prefix.is_some())
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let filter = match (query.quotation_number, query.number_prefix) {
        (None, None) => query.pending.map(NumberFilter::Pending),
        (Some(number), None) => {
            if !quotation_number(&number) {
                return Err(StatusCode::BAD_REQUEST);
            }
            Some(NumberFilter::Exact(number))
        }
        (None, Some(prefix)) => Some(NumberFilter::Prefix(
            number_prefix(&prefix).ok_or(StatusCode::BAD_REQUEST)?,
        )),
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    let ids = match &query.tag {
        Some(tag) => Some(
            app.orders
                .quotation_tags()
                .tagged(scope.tenant, scope.organization, tag)
                .await
                .map_err(storage)?,
        ),
        None => None,
    };
    let (mut items, next_after) = app
        .orders
        .quotation_page(scope, after, limit, filter, query.customer_id, ids)
        .await
        .map_err(storage)?;
    with_tags(&app, scope, &mut items).await?;
    for item in &mut items {
        item.offer.drop_texts();
        if let Some(draft) = &mut item.draft {
            draft.offer.drop_texts();
        }
    }
    Ok(Json(Page { items, next_after }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LineTextsQuery {
    sku: String,
}

/// A text a quotation line of the article had, with where it was used last.
#[derive(Serialize)]
pub(crate) struct UsedText {
    pub text: FormattedText,
    /// Absent while the customer is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub customer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub used_at: String,
    pub quotation_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quotation_number: Option<String>,
}

#[derive(Serialize)]
struct UsedTexts {
    items: Vec<UsedText>,
}

/// The texts quotation lines of an article had last, each once, to start a new line from.
async fn line_texts(
    State(app): State<Sales>,
    headers: HeaderMap,
    query: Result<Query<LineTextsQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<UsedTexts>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    if !crate::domain::valid_sku(&query.sku) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let items = app
        .orders
        .used_texts(scope, &query.sku)
        .await
        .map_err(storage)?;
    Ok(Json(UsedTexts { items }))
}

/// The issued quotation with this number, for a link that names the business number.
async fn by_number(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(number): Path<String>,
) -> Result<Json<Quotation>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    if !quotation_number(&number) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let (items, _) = app
        .orders
        .quotation_page(
            scope,
            None,
            1,
            Some(NumberFilter::Exact(number)),
            None,
            None,
        )
        .await
        .map_err(storage)?;
    let mut items = items;
    with_tags(&app, scope, &mut items).await?;
    items
        .into_iter()
        .next()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn update(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<UpdateQuotation>, JsonRejection>,
) -> Result<Json<Quotation>, Refusal> {
    let scope = scope(&app.auth, &headers, WRITE_DRAFT)?;
    let Json(input) = input.map_err(command_rejection)?;
    check_revision(input.expected_revision)?;
    let saved = readable(&app, &headers, scope, id).await?;
    if !saved.can_edit(input.expected_revision) {
        return Err(StatusCode::CONFLICT.into());
    }
    if !saved.may_address(input.offer.customer_id) {
        return Err(Refusal::customer_kept());
    }
    let (_, before) = saved.working().ok_or(StatusCode::CONFLICT)?;
    let gross = Some(before.prices_include_vat());
    let offer = keep_ids(before, price(&input.offer, &headers, scope, gross).await?);
    Ok(app
        .orders
        .update_quotation(scope, id, input.expected_revision, offer)
        .await
        .map_err(storage)?
        .response()?)
}

/// Names or changes who and what a draft is for. Lines, texts, prices and the calculation stay
/// exactly as they are.
async fn set_heading(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<SetHeading>, JsonRejection>,
) -> Result<Json<Quotation>, Refusal> {
    let scope = scope(&app.auth, &headers, WRITE_DRAFT)?;
    let Json(input) = input.map_err(command_rejection)?;
    check_revision(input.expected_revision)?;
    if input.customer_id.is_none() && input.subject.is_none() {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    if input.subject.as_deref().is_some_and(|s| !valid_subject(s)) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    let saved = readable(&app, &headers, scope, id).await?;
    let mut offer = match saved.working() {
        Some((_, offer)) if saved.can_edit(input.expected_revision) => offer.clone(),
        _ => return Err(StatusCode::CONFLICT.into()),
    };
    if let Some(id) = input.customer_id {
        check_id(id)?;
        if !saved.may_address(Some(id)) {
            return Err(Refusal::customer_kept());
        }
        offer = offer.addressed_to(catalog::customer(&headers, scope, id).await?);
    }
    if let Some(subject) = input.subject {
        offer = offer.about(subject);
    }
    Ok(app
        .orders
        .update_quotation(scope, id, input.expected_revision, offer)
        .await
        .map_err(storage)?
        .response()?)
}

async fn issue(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<IssueQuotation>, JsonRejection>,
) -> Result<Json<Quotation>, Refusal> {
    let NamedScope { scope, actor_name } = named_scope(&app.auth, &headers, ISSUE)?;
    let Json(input) = input.map_err(command_rejection)?;
    check_id(id)?;
    check_revision(input.expected_revision)?;
    let valid = if parse_date(&input.valid_until).is_some() {
        Validity::Day(input.valid_until)
    } else {
        let until = OffsetDateTime::parse(&input.valid_until, &Rfc3339)
            .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        if until <= OffsetDateTime::now_utc() {
            return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
        }
        Validity::Until(until)
    };
    let saved = readable(&app, &headers, scope, id).await?;
    let mut revision = input.expected_revision;
    if saved.can_edit(revision)
        && let Some((_, offer)) = saved.working()
        && offer.sold().is_none()
    {
        // The address may have been entered since the customer was chosen.
        let chosen = offer.customer().ok_or_else(Refusal::customer_missing)?;
        let customer = catalog::customer(&headers, scope, chosen.id()).await?;
        if customer.sold().is_none() {
            return Err(Refusal::address_missing(Some(&customer)));
        }
        let offer = offer.clone().addressed_to(customer);
        let Json(renewed) = app
            .orders
            .update_quotation(scope, id, revision, offer)
            .await
            .map_err(storage)?
            .response()?;
        revision = renewed.revision;
    }
    let letterhead = crate::letterhead::current(&headers, scope, &app.orders).await?;
    Ok(app
        .orders
        .issue_quotation(
            scope,
            id,
            revision,
            &valid,
            (letterhead, actor_name.as_deref()),
        )
        .await
        .map_err(storage)?
        .response()?)
}

async fn accept(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<RecordDecision>, JsonRejection>,
) -> Result<Json<Quotation>, StatusCode> {
    record_decision(app, headers, id, input, Decision::Accepted).await
}

async fn decline(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<RecordDecision>, JsonRejection>,
) -> Result<Json<Quotation>, StatusCode> {
    record_decision(app, headers, id, input, Decision::Declined).await
}

async fn record_decision(
    app: Sales,
    headers: HeaderMap,
    id: Uuid,
    input: Result<Json<RecordDecision>, JsonRejection>,
    decision: Decision,
) -> Result<Json<Quotation>, StatusCode> {
    let NamedScope { scope, actor_name } = named_scope(&app.auth, &headers, DECIDE)?;
    let Json(input) = input.map_err(command_rejection)?;
    check_id(id)?;
    check_revision(input.expected_revision)?;
    app.orders
        .decide_quotation(
            scope,
            id,
            input.expected_revision,
            decision,
            actor_name.as_deref(),
        )
        .await
        .map_err(storage)?
        .response()
}

async fn convert(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<ConvertQuotation>, JsonRejection>,
) -> Result<(StatusCode, Json<OrderView>), StatusCode> {
    let selected = named_scope(&app.auth, &headers, CONVERT)?;
    scope(&app.auth, &headers, crate::CREATE)?;
    // The new order is confirmed at once.
    scope(&app.auth, &headers, crate::CONFIRM)?;
    let Json(mut input) = input.map_err(command_rejection)?;
    check_id(id)?;
    check_id(input.command_id)?;
    check_id(input.order_id())?;
    check_revision(input.expected_revision)?;
    if input
        .delivery_date
        .as_deref()
        .is_some_and(|date| parse_date(date).is_none())
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    // An unknown quotation is a 404 before the company profile is read.
    app.orders
        .get_quotation(selected.scope, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    input.letterhead_revision =
        crate::letterhead::current(&headers, selected.scope, &app.orders).await?;
    input.traceparent = crate::traceparent(&headers).map(str::to_owned);
    match app
        .orders
        .convert_quotation(selected.scope, id, &input, selected.actor_name.as_deref())
        .await
        .map_err(storage)?
        .response()?
        .0
    {
        Conversion::Created(order) => Ok((StatusCode::CREATED, Json(order))),
        Conversion::Replayed(order) => Ok((StatusCode::OK, Json(order))),
    }
}

/// The printable quotation of an issued revision. Drafts have no document yet.
async fn pdf(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let saved = readable(&app, &headers, scope, id).await?;
    let (number, paper) = saved
        .number()
        .zip(saved.paper())
        .ok_or(StatusCode::CONFLICT)?;
    Ok((pdf_headers(number)?, printed(&app, scope, paper).await?))
}

/// The paper as it was issued; 409 when the record has none.
pub(crate) async fn printed(
    app: &Sales,
    scope: Scope,
    paper: Paper<'_>,
) -> Result<Vec<u8>, StatusCode> {
    app.orders
        .paper(scope, paper)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::CONFLICT)
}

pub(crate) fn pdf_headers(name: &str) -> Result<HeaderMap, StatusCode> {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/pdf"),
    );
    let disposition = HeaderValue::try_from(format!("inline; filename=\"{name}.pdf\""))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    Ok(headers)
}

/// The quotation in the caller's company, or a refusal.
pub(crate) async fn found(
    app: &Sales,
    scope: Scope,
    id: Uuid,
) -> Result<SavedQuotation, StatusCode> {
    check_id(id)?;
    app.orders
        .get_quotation(scope, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)
}

async fn versions(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Versions>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let items = readable(&app, &headers, scope, id)
        .await?
        .versions(OffsetDateTime::now_utc())
        .map_err(storage)?;
    Ok(Json(Versions { items }))
}

/// The quotation for who may read quotations. While it is only a calculation it does not exist
/// for anybody who may not calculate.
pub(crate) async fn readable(
    app: &Sales,
    headers: &HeaderMap,
    verified: Scope,
    id: Uuid,
) -> Result<SavedQuotation, StatusCode> {
    let saved = found(app, verified, id).await?;
    if saved.calculation_only() && scope(&app.auth, headers, crate::calculation::READ).is_err() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(saved)
}

/// The offer of a version, whether it is replaced, current or still a draft.
pub(crate) async fn offer_of(
    app: &Sales,
    scope: Scope,
    saved: &SavedQuotation,
    version: u32,
) -> Result<QuotedOffer, StatusCode> {
    if version == saved.version() {
        return Ok(saved.offer().clone());
    }
    if let Some((_, offer)) = saved.working().filter(|(working, _)| *working == version) {
        return Ok(offer.clone());
    }
    app.orders
        .archived_version(scope, saved.id(), version)
        .await
        .map_err(storage)?
        .map(|archived| archived.offer)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn version(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path((id, version)): Path<(Uuid, u32)>,
) -> Result<Json<VersionView>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let saved = readable(&app, &headers, scope, id).await?;
    let summary = saved
        .versions(OffsetDateTime::now_utc())
        .map_err(storage)?
        .into_iter()
        .find(|summary| summary.version == version)
        .ok_or(StatusCode::NOT_FOUND)?;
    let offer = offer_of(&app, scope, &saved, version).await?;
    let changes = match version {
        1 => None,
        later => {
            let before = offer_of(&app, scope, &saved, later - 1).await?;
            Some(offer_changes(&before, &offer))
        }
    };
    Ok(Json(VersionView {
        summary,
        offer,
        changes,
    }))
}

/// The PDF of an issued version as it was sent, also after another one replaced it.
async fn version_pdf(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path((id, version)): Path<(Uuid, u32)>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let saved = readable(&app, &headers, scope, id).await?;
    let headers = |number: &str| pdf_headers(&format!("{number}-v{version}"));
    if version == saved.version() {
        let (number, paper) = saved
            .number()
            .zip(saved.paper())
            .ok_or(StatusCode::CONFLICT)?;
        return Ok((headers(number)?, printed(&app, scope, paper).await?));
    }
    if saved
        .working()
        .is_some_and(|(working, _)| working == version)
    {
        return Err(StatusCode::CONFLICT);
    }
    let archived = app
        .orders
        .archived_version(scope, id, version)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let number = &archived.issuance.quotation_number;
    Ok((
        headers(number)?,
        printed(&app, scope, archived.paper()).await?,
    ))
}

async fn start_version(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<RecordDecision>, JsonRejection>,
) -> Result<(StatusCode, Json<Quotation>), StatusCode> {
    let scope = scope(&app.auth, &headers, WRITE_DRAFT)?;
    let Json(input) = input.map_err(command_rejection)?;
    check_id(id)?;
    check_revision(input.expected_revision)?;
    let started = app
        .orders
        .start_version(scope, id, input.expected_revision)
        .await
        .map_err(storage)?
        .response()?;
    Ok((StatusCode::CREATED, started))
}

async fn discard_version(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<RecordDecision>, JsonRejection>,
) -> Result<Json<Quotation>, StatusCode> {
    let scope = scope(&app.auth, &headers, WRITE_DRAFT)?;
    let Json(input) = input.map_err(command_rejection)?;
    check_id(id)?;
    check_revision(input.expected_revision)?;
    app.orders
        .discard_version(scope, id, input.expected_revision)
        .await
        .map_err(storage)?
        .response()
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_canonical_quotation_numbers_select_a_quotation() {
        for number in ["SQ-00000012", "SQ-123456789"] {
            assert!(super::quotation_number(number), "{number}");
        }
        for number in [
            "SQ-00000000",
            "SQ-12",
            "sq-00000012",
            "SQ-0123456789",
            "PO-00000012",
        ] {
            assert!(!super::quotation_number(number), "{number}");
        }
    }
}

#[cfg(test)]
mod number_tests {
    use super::number_prefix;

    #[test]
    fn a_prefix_is_a_beginning_of_a_quotation_number() {
        for (given, canonical) in [
            ("S", "S"),
            ("sq", "SQ"),
            ("SQ-", "SQ-"),
            ("sq-0000", "SQ-0000"),
            ("SQ-00000012", "SQ-00000012"),
        ] {
            assert_eq!(number_prefix(given).as_deref(), Some(canonical));
        }
        for wrong in [
            "",
            "Q",
            "SO-1",
            "SQ1",
            "SQ-1a",
            "SQ-.*",
            "SQ-ü",
            "SÜ",
            &format!("SQ-{}", "1".repeat(20)),
        ] {
            assert_eq!(number_prefix(wrong), None, "{wrong}");
        }
    }
}
