//! What a Sales order is missing, the purchase proposal for it, and the purchase orders raised
//! for it. Reads never write; drafts, issue and cancellation are explicit commands.
use super::{
    Api, ISSUE_PURCHASE_PERMISSION, LOOKUP_TIMEOUT, READ_PARTNERS_PERMISSION, SAVE_TIMEOUT,
    actor_name, authorize, before, bounded, purchase_identity,
};
use crate::{
    Scope,
    order_purchasing::{
        Availability, Proposal, UnresolvedPart, availability, owners, propose,
        store::{
            Amendment, Attention, Basis, Change, Failure, LineDate, MAX_PAGE, OtherVersionLine,
            Paper, Printed, PurchaseOrder, Selection, State as OrderState, SupplierConfirmation,
        },
    },
    partners,
    wire::JsonObject,
    wire::{canonical_id, canonical_uuid},
};
use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, FromRequest, Path, Query, Request, State, rejection::QueryRejection,
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    routing::{get, post},
};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use uuid::Uuid;

pub(super) const DRAFT_PERMISSION: &str = "procurement.purchase-order.draft.write";
const TAG_PERMISSION: &str = "procurement.tag.assign";
pub(super) const CONFIRMATION_PERMISSION: &str = "procurement.purchase-order.confirmation.write";
const MAX_REFERENCE: usize = 64;
const MAX_LINES: usize = 50;
pub(super) const ARTICLE_READ_PERMISSION: &str = "master-data.article.read";
const INVENTORY_READ_PERMISSION: &str = "inventory.reservation.read";
const BODY_LIMIT: usize = 2 * 1024;
const MAX_REASON: usize = 500;

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route(
            "/v1/procurement/sales-orders/{order_id}/availability",
            get(read_availability),
        )
        .route(
            "/v1/procurement/sales-orders/{order_id}/purchase-proposal",
            get(read_proposal),
        )
        .route(
            "/v1/procurement/sales-orders/{order_id}/purchase-orders",
            post(create_drafts).layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route(
            "/v1/procurement/order-purchase-orders",
            get(list)
                .post(super::stock_purchasing_http::create_stated)
                .layer(DefaultBodyLimit::max(
                    super::stock_purchasing_http::STATED_BODY_LIMIT,
                )),
        )
        .route(
            "/v1/procurement/order-purchase-orders:tag",
            post(tag).layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route(
            "/v1/procurement/order-purchase-orders/attention-today",
            get(attention_today),
        )
        .route(
            "/v1/procurement/order-purchase-orders/{id}",
            get(read_order),
        )
        .route(
            "/v1/procurement/order-purchase-orders/{id}/document-attach-check",
            get(check_document_attachment),
        )
        .route(
            "/v1/procurement/order-purchase-orders/by-number/{number}",
            get(read_order_by_number),
        )
        .route(
            "/v1/procurement/order-purchase-orders:other-version-lines",
            get(other_version_lines),
        )
        .route(super::prices::PDF, get(pdf))
        .route(super::prices::ISSUED_PDF, get(issued_pdf))
        .route("/v1/procurement/timeline/{kind}/{id}", get(read_timeline))
        .route(
            "/v1/procurement/order-purchase-orders/{id}/issue",
            post(issue).layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route(
            "/v1/procurement/order-purchase-orders/{id}/cancellation",
            post(cancel).layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route(
            "/v1/procurement/order-purchase-orders/{id}/supplier-confirmation",
            post(confirm).layer(DefaultBodyLimit::max(CONFIRMATION_BODY_LIMIT)),
        )
}

const RECEIVE_GOODS_PERMISSION: &str = "inventory.purchase-receipt.write";
/// Up to 50 dates and 50 reviewed quantity and price changes.
const CONFIRMATION_BODY_LIMIT: usize = 24 * 1024;

impl From<Failure> for StatusCode {
    fn from(error: Failure) -> Self {
        match error {
            Failure::Invalid => Self::BAD_REQUEST,
            Failure::NotFound => Self::NOT_FOUND,
            Failure::Conflict => Self::CONFLICT,
            Failure::Unavailable => Self::SERVICE_UNAVAILABLE,
        }
    }
}

/// Business dates of purchase orders are days on the company's clocks.
pub(super) fn today() -> Date {
    nabs_company_day::zone(Some("DE")).map_or_else(
        || Timestamp::now().to_zoned_datetime(TimeZone::UTC).date(),
        |zone| Timestamp::now().to_zoned_datetime(zone).date(),
    )
}

pub(super) fn id(value: &str) -> Result<Uuid, StatusCode> {
    canonical_uuid(value).ok_or(StatusCode::BAD_REQUEST)
}

pub(super) fn bearer(headers: &HeaderMap) -> Result<HeaderValue, StatusCode> {
    headers
        .get(header::AUTHORIZATION)
        .cloned()
        .ok_or(StatusCode::UNAUTHORIZED)
}

/// The caller must be allowed to read what the answer is made of, in each owner.
pub(super) fn reader(api: &Api, headers: &HeaderMap, proposal: bool) -> Result<Scope, StatusCode> {
    let identity = purchase_identity(&api.auth, headers, false)?;
    authorize(&api.auth, headers, INVENTORY_READ_PERMISSION)?;
    if proposal {
        authorize(&api.auth, headers, ARTICLE_READ_PERMISSION)?;
        authorize(&api.auth, headers, READ_PARTNERS_PERMISSION)?;
    }
    Ok(identity.into())
}

async fn current_availability(
    api: &Api,
    bearer: &HeaderValue,
    scope: Scope,
    order_id: Uuid,
) -> Result<
    (
        Availability,
        std::collections::HashMap<crate::order_purchasing::Part, crate::order_purchasing::OnOrder>,
    ),
    StatusCode,
> {
    let coverage = api.inventory.coverage(bearer, scope, order_id).await?;
    let on_order = api.order_purchases.on_order(scope, order_id).await?;
    let view = availability(&coverage, &on_order).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok((view, on_order))
}

async fn current_proposal(
    api: &Api,
    bearer: &HeaderValue,
    view: &Availability,
    scope: Scope,
    deadline: Instant,
) -> Result<Proposal, StatusCode> {
    let mut skus: Vec<String> = view
        .parts
        .iter()
        .filter(|part| part.missing.0 > 0)
        .map(|part| part.part.sku.clone())
        .collect();
    skus.sort();
    skus.dedup();
    let mut facts = owners::articles(bearer, scope, skus.iter().cloned()).await?;
    before(deadline)?;
    let own: Vec<String> = view
        .parts
        .iter()
        .filter(|part| part.built_first)
        .map(|part| part.part.sku.clone())
        .collect();
    api.manufacturing
        .mark_assembled(bearer, scope, &mut facts, &skus, &own)
        .await?;
    owners::add_purchase_units(bearer, scope, &mut facts, &skus).await?;
    before(deadline)?;
    let suppliers = owners::suppliers(
        bearer,
        scope,
        facts
            .values()
            .flatten()
            .filter_map(|facts| facts.preferred_supplier.as_ref())
            .map(|supplier| supplier.partner_id),
    )
    .await?;
    propose(view, &facts, &suppliers, today()).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn read_availability(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(order_id): Path<String>,
) -> Result<Json<Availability>, StatusCode> {
    let scope = reader(&api, &headers, false)?;
    let order_id = id(&order_id)?;
    let bearer = bearer(&headers)?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let (view, _) = current_availability(&api, &bearer, scope, order_id).await?;
            Ok(Json(view))
        },
    )
    .await
}

async fn read_proposal(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(order_id): Path<String>,
) -> Result<Json<Proposal>, StatusCode> {
    let scope = reader(&api, &headers, true)?;
    let order_id = id(&order_id)?;
    let bearer = bearer(&headers)?;
    let deadline = Instant::now() + LOOKUP_TIMEOUT;
    bounded(&api.operations.clone(), deadline, async move {
        let (view, _) = current_availability(&api, &bearer, scope, order_id).await?;
        before(deadline)?;
        Ok(Json(
            current_proposal(&api, &bearer, &view, scope, deadline).await?,
        ))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateDrafts {
    #[serde(with = "canonical_id")]
    command_id: Uuid,
}

#[derive(Serialize)]
struct CreatedDrafts {
    sales_order_id: Uuid,
    command_id: Uuid,
    purchase_orders: Vec<PurchaseOrder>,
    unresolved: Vec<UnresolvedPart>,
}

pub(super) async fn body<T: for<'de> Deserialize<'de>>(
    api: &Api,
    request: Request,
) -> Result<T, StatusCode> {
    let Json(JsonObject(command)) = Json::<JsonObject<T>>::from_request(request, api)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(command)
}

async fn create_drafts(
    State(api): State<Api>,
    Path(order_id): Path<String>,
    request: Request,
) -> Result<(StatusCode, Json<CreatedDrafts>), StatusCode> {
    let headers = request.headers().clone();
    let identity = purchase_identity(&api.auth, &headers, false)?;
    authorize(&api.auth, &headers, DRAFT_PERMISSION)?;
    let scope = reader(&api, &headers, true)?;
    let order_id = id(&order_id)?;
    let bearer = bearer(&headers)?;
    let command: CreateDrafts = body(&api, request).await?;
    let actor = identity.actor;
    let deadline = Instant::now() + SAVE_TIMEOUT;
    bounded(&api.operations.clone(), deadline, async move {
        let created = match api
            .order_purchases
            .created(scope, actor, Some(order_id), command.command_id)
            .await?
        {
            Some(created) => created,
            None => {
                let (view, basis) = current_availability(&api, &bearer, scope, order_id).await?;
                before(deadline)?;
                let proposal = current_proposal(&api, &bearer, &view, scope, deadline).await?;
                before(deadline)?;
                api.order_purchases
                    .create_drafts(
                        &api.guard,
                        (scope, actor, command.command_id),
                        Basis::Order(order_id, basis),
                        (proposal.purchase_orders, proposal.unresolved),
                        deadline,
                    )
                    .await?
            }
        };
        let today = today();
        let mut purchase_orders = Vec::with_capacity(created.purchase_order_ids.len());
        for id in &created.purchase_order_ids {
            purchase_orders.push(api.order_purchases.get(scope, *id, today).await?);
        }
        let status = if created.replay {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        };
        Ok((
            status,
            Json(CreatedDrafts {
                sales_order_id: order_id,
                command_id: command.command_id,
                purchase_orders,
                unresolved: created.unresolved,
            }),
        ))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    sales_order_id: Option<String>,
    supplier_id: Option<String>,
    state: Option<OrderState>,
    overdue: Option<bool>,
    unconfirmed: Option<bool>,
    purchase_order_number: Option<String>,
    /// Only orders with a line of this article.
    sku: Option<String>,
    /// Only orders carrying this tag (any case).
    tag: Option<String>,
    after: Option<String>,
    limit: Option<usize>,
}

/// `PO-` and eight to nineteen digits, as issued.
fn purchase_order_number(number: &str) -> bool {
    number.strip_prefix("PO-").is_some_and(|digits| {
        (8..=19).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

#[derive(Serialize)]
struct Page {
    items: Vec<PurchaseOrder>,
    next_cursor: Option<Uuid>,
}

/// Adds and removes tags on purchase orders.
async fn tag(
    State(api): State<Api>,
    headers: HeaderMap,
    body: Result<Json<nabs_record_tags::TagChange>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let scope: Scope = match purchase_identity(&api.auth, &headers, false)
        .and_then(|identity| authorize(&api.auth, &headers, TAG_PERMISSION).map(|_| identity))
    {
        Ok(identity) => identity.into(),
        Err(status) => return status.into_response(),
    };
    nabs_record_tags::tag(
        api.order_purchases.tags(),
        scope.tenant_id,
        scope.organization_id,
        body,
        |ids| api.order_purchases.existing(scope, ids),
    )
    .await
}

async fn attention_today(
    State(api): State<Api>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Result<Json<Attention>, StatusCode> {
    let scope = purchase_identity(&api.auth, &headers, false)?.into();
    if uri.query().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move { Ok(Json(api.order_purchases.attention(scope, today()).await?)) },
    )
    .await
}

async fn list(
    State(api): State<Api>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Page>, StatusCode> {
    let scope: Scope = purchase_identity(&api.auth, &headers, false)?.into();
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let limit = query.limit.unwrap_or(20);
    if !(1..=MAX_PAGE).contains(&limit)
        || query
            .purchase_order_number
            .as_deref()
            .is_some_and(|number| !purchase_order_number(number))
        || query
            .sku
            .as_deref()
            .is_some_and(|sku| !nabs_article_code::is_valid(sku))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let ids = match &query.tag {
        Some(tag) => Some(
            api.order_purchases
                .tags()
                .tagged(scope.tenant_id, scope.organization_id, tag)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        ),
        None => None,
    };
    let selection = Selection {
        purchase_order_number: query.purchase_order_number,
        sku: query.sku,
        ids,
        sales_order_id: query.sales_order_id.as_deref().map(id).transpose()?,
        supplier_id: query.supplier_id.as_deref().map(id).transpose()?,
        state: query.state,
        overdue: query.overdue.unwrap_or(false),
        unconfirmed: query.unconfirmed.unwrap_or(false),
        after: query.after.as_deref().map(id).transpose()?,
        limit,
    };
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let mut items = api.order_purchases.list(scope, &selection, today()).await?;
            let more = items.len() > limit;
            items.truncate(limit);
            api.order_purchases.with_tags(scope, &mut items).await?;
            let next_cursor = items
                .last()
                .filter(|_| more)
                .map(|order| order.purchase_order_id);
            Ok(Json(Page { items, next_cursor }))
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OtherVersionQuery {
    sku: String,
    version_id: String,
}

#[derive(Serialize)]
struct OtherVersionLines {
    items: Vec<OtherVersionLine>,
    /// More open orders of the article exist than one answer reads.
    truncated: bool,
}

/// After a version is released: the open purchase order lines of the article that still order
/// another version, so a buyer can tell the supplier. A read.
async fn other_version_lines(
    State(api): State<Api>,
    headers: HeaderMap,
    query: Result<Query<OtherVersionQuery>, QueryRejection>,
) -> Result<Json<OtherVersionLines>, StatusCode> {
    let scope: Scope = purchase_identity(&api.auth, &headers, false)?.into();
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    if !nabs_article_code::is_valid(&query.sku) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let version_id = id(&query.version_id)?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let (items, truncated) = api
                .order_purchases
                .other_version_lines(scope, &query.sku, version_id, today())
                .await?;
            Ok(Json(OtherVersionLines { items, truncated }))
        },
    )
    .await
}

async fn read_order(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(order): Path<String>,
) -> Result<Json<PurchaseOrder>, StatusCode> {
    let scope: Scope = purchase_identity(&api.auth, &headers, false)?.into();
    let order = id(&order)?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let mut order = [api.order_purchases.get(scope, order, today()).await?];
            api.order_purchases.with_tags(scope, &mut order).await?;
            let [order] = order;
            Ok(Json(order))
        },
    )
    .await
}

/// Documents asks this before it links a file to the purchase order: the caller must be allowed
/// to issue purchase orders in this scope, and the order must exist there.
async fn check_document_attachment(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(order): Path<String>,
) -> Result<StatusCode, StatusCode> {
    let scope: Scope = purchase_identity(&api.auth, &headers, false)?.into();
    // Who receives the goods holds the supplier's delivery note.
    super::authorize(&api.auth, &headers, super::ISSUE_PURCHASE_PERMISSION)
        .or_else(|_| super::authorize(&api.auth, &headers, RECEIVE_GOODS_PERMISSION))?;
    let order = id(&order)?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            api.order_purchases.get(scope, order, today()).await?;
            Ok(StatusCode::NO_CONTENT)
        },
    )
    .await
}

/// The issued purchase order with this business number, read like `read_order`.
async fn read_order_by_number(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(number): Path<String>,
) -> Result<Json<PurchaseOrder>, StatusCode> {
    let scope: Scope = purchase_identity(&api.auth, &headers, false)?.into();
    if !purchase_order_number(&number) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let selection = Selection {
        purchase_order_number: Some(number),
        limit: 1,
        ..Selection::default()
    };
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let mut order = api
                .order_purchases
                .list(scope, &selection, today())
                .await?
                .into_iter()
                .next()
                .map(|order| [order])
                .ok_or(StatusCode::NOT_FOUND)?;
            api.order_purchases.with_tags(scope, &mut order).await?;
            let [order] = order;
            Ok(Json(order))
        },
    )
    .await
}

/// The timeline of a purchase order, or of the purchase orders raised for a Sales order.
async fn read_timeline(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((kind, record)): Path<(String, String)>,
) -> Result<Json<nabs_record_file::Timeline>, StatusCode> {
    let scope: Scope = purchase_identity(&api.auth, &headers, false)?.into();
    let record = id(&record)?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            Ok(Json(
                api.order_purchases.timeline(scope, &kind, record).await?,
            ))
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue {
    #[serde(with = "canonical_id")]
    command_id: Uuid,
    expected_revision: i32,
    /// The day it was ordered, for example by phone, when it is recorded later.
    #[serde(default)]
    issued_on: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cancel {
    #[serde(with = "canonical_id")]
    command_id: Uuid,
    expected_revision: i32,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    #[serde(with = "canonical_id")]
    command_id: Uuid,
    expected_revision: i32,
    delivery_date: String,
    #[serde(default)]
    supplier_reference: Option<String>,
    #[serde(default)]
    lines: Vec<LineDate>,
    #[serde(default)]
    amendments: Vec<Amendment>,
    /// The received mail the confirmation came with (Documents).
    #[serde(default)]
    mail_id: Option<String>,
}

/// A calendar date in its canonical `YYYY-MM-DD` form.
fn date(value: &str) -> Result<Date, StatusCode> {
    value
        .parse::<Date>()
        .ok()
        .filter(|date| date.to_string() == value)
        .ok_or(StatusCode::BAD_REQUEST)
}

fn valid_reference(reference: &str) -> bool {
    (1..=MAX_REFERENCE).contains(&reference.chars().count())
        && reference.trim() == reference
        && !reference.chars().any(char::is_control)
}

impl Confirm {
    fn confirmation(self) -> Result<(Uuid, i32, SupplierConfirmation), StatusCode> {
        if self.lines.len() > MAX_LINES
            || self.amendments.len() > MAX_LINES
            || self
                .supplier_reference
                .as_deref()
                .is_some_and(|reference| !valid_reference(reference))
            || self.mail_id.as_deref().is_some_and(|id| {
                !(1..=64).contains(&id.len())
                    || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        let lines = self
            .lines
            .iter()
            .map(|line| Ok((line.line_id, date(&line.delivery_date)?)))
            .collect::<Result<_, StatusCode>>()?;
        Ok((
            self.command_id,
            self.expected_revision,
            SupplierConfirmation {
                delivery_date: date(&self.delivery_date)?,
                supplier_reference: self.supplier_reference,
                amendments: self.amendments,
                lines,
                mail_id: self.mail_id,
            },
        ))
    }
}

fn valid_reason(reason: &str) -> bool {
    (1..=MAX_REASON).contains(&reason.chars().count())
        && reason.trim() == reason
        && !reason.chars().any(char::is_control)
}

#[derive(Clone, Copy)]
enum Kind {
    Issue,
    Confirm,
    Cancel,
}

/// A canonical day, today (UTC) at the latest.
fn past_day(value: &str) -> Result<Date, StatusCode> {
    value
        .parse::<Date>()
        .ok()
        .filter(|day| day.to_string() == value && *day <= today())
        .ok_or(StatusCode::BAD_REQUEST)
}

async fn change(
    api: Api,
    path: String,
    request: Request,
    kind: Kind,
) -> Result<Json<PurchaseOrder>, StatusCode> {
    let (identity, name) = match kind {
        Kind::Issue | Kind::Cancel => {
            let identity = purchase_identity(&api.auth, request.headers(), true)?;
            let name = actor_name(&api.auth, request.headers(), ISSUE_PURCHASE_PERMISSION)?;
            (identity, name)
        }
        Kind::Confirm => {
            let identity = purchase_identity(&api.auth, request.headers(), false)?;
            let name = actor_name(&api.auth, request.headers(), CONFIRMATION_PERMISSION)?;
            (identity, name)
        }
    };
    let order = id(&path)?;
    let bearer = bearer(request.headers())?;
    let (command_id, expected_revision, change) = match kind {
        Kind::Cancel => {
            let command: Cancel = body(&api, request).await?;
            if !valid_reason(&command.reason) {
                return Err(StatusCode::BAD_REQUEST);
            }
            (
                command.command_id,
                command.expected_revision,
                Change::Cancel(command.reason),
            )
        }
        Kind::Issue => {
            let command: Issue = body(&api, request).await?;
            let issued_on = command.issued_on.as_deref().map(past_day).transpose()?;
            (
                command.command_id,
                command.expected_revision,
                Change::Issue(Printed::default(), issued_on),
            )
        }
        Kind::Confirm => {
            let headers = request.headers().clone();
            let command: Confirm = body(&api, request).await?;
            if !command.amendments.is_empty() {
                authorize(&api.auth, &headers, ISSUE_PURCHASE_PERMISSION)?;
            }
            let (command_id, expected_revision, confirmation) = command.confirmation()?;
            (command_id, expected_revision, Change::Confirm(confirmation))
        }
    };
    if expected_revision < 1 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let scope: Scope = identity.into();
    let deadline = Instant::now() + SAVE_TIMEOUT;
    bounded(&api.operations.clone(), deadline, async move {
        let change = match change {
            Change::Issue(_, issued_on) => {
                Change::Issue(printed(&api, &bearer, scope, order).await?, issued_on)
            }
            change => change,
        };
        let order = api
            .order_purchases
            .change(
                &api.guard,
                &api.numbers,
                scope,
                (identity.actor, name),
                order,
                command_id,
                expected_revision,
                change,
                today(),
                deadline,
            )
            .await?;
        Ok(Json(order))
    })
    .await
}

/// What a draft will print with once issued: the current letterhead and the supplier's postal
/// address, both read with the caller's credentials. An order that is no draft any more keeps
/// what it was issued with; the store answers a retry or rejects the change.
async fn printed(
    api: &Api,
    bearer: &HeaderValue,
    scope: Scope,
    order: Uuid,
) -> Result<Printed, StatusCode> {
    let draft = api.order_purchases.get(scope, order, today()).await?;
    if draft.state != OrderState::Draft {
        return Ok(Printed::default());
    }
    let supplier_address = match partners::address(bearer, scope, draft.supplier.id).await {
        Ok(address) => address,
        // The supplier is gone or no longer a supplier.
        Err(partners::Failure::Invalid) => return Err(StatusCode::CONFLICT),
        Err(failure) => return Err(failure.into()),
    };
    Ok(Printed {
        letterhead_revision: api.letterheads.current(bearer, scope).await?,
        supplier_address,
    })
}

/// The printed purchase order, or its cancellation once the order is cancelled. Drafts have
/// none (409).
async fn pdf(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(order): Path<String>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    paper(api, &headers, &order, None).await
}

/// The purchase order as it was issued, also after it was cancelled.
async fn issued_pdf(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(order): Path<String>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    paper(api, &headers, &order, Some(Paper::Issued)).await
}

async fn paper(
    api: Api,
    headers: &HeaderMap,
    order: &str,
    paper: Option<Paper>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let scope: Scope = purchase_identity(&api.auth, headers, false)?.into();
    let order = id(order)?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let (number, document) = api.order_purchases.paper(scope, order, paper).await?;
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/pdf"),
            );
            let disposition = HeaderValue::try_from(format!("inline; filename=\"{number}.pdf\""))
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            headers.insert(header::CONTENT_DISPOSITION, disposition);
            Ok((headers, document))
        },
    )
    .await
}

async fn issue(
    State(api): State<Api>,
    Path(order): Path<String>,
    request: Request,
) -> Result<Json<PurchaseOrder>, StatusCode> {
    change(api, order, request, Kind::Issue).await
}

async fn cancel(
    State(api): State<Api>,
    Path(order): Path<String>,
    request: Request,
) -> Result<Json<PurchaseOrder>, StatusCode> {
    change(api, order, request, Kind::Cancel).await
}

async fn confirm(
    State(api): State<Api>,
    Path(order): Path<String>,
    request: Request,
) -> Result<Json<PurchaseOrder>, StatusCode> {
    change(api, order, request, Kind::Confirm).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancellation_reason_is_plain_bounded_text() {
        assert!(valid_reason("Customer withdrew the order"));
        for invalid in ["", " padded", "line\nbreak", &"x".repeat(MAX_REASON + 1)] {
            assert!(!valid_reason(invalid), "{invalid:?}");
        }
    }

    #[test]
    fn an_order_is_recorded_for_today_or_an_earlier_day() {
        assert!(past_day("2024-02-29").is_ok());
        for invalid in ["2024-02-30", "29.02.2024", "9000-01-01"] {
            assert!(past_day(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn list_queries_are_strict() {
        let parse = |query: &str| {
            Query::<ListQuery>::try_from_uri(&format!("/x?{query}").parse().unwrap()).is_ok()
        };
        assert!(parse("overdue=true&state=issued&limit=5"));
        assert!(parse("state=partly_received&overdue=true"));
        assert!(parse("state=partly_received&unconfirmed=true&overdue=true"));
        assert!(!parse("unconfirmed=yes"));
        assert!(parse("state=received"));
        assert!(!parse("state=delivered"));
        assert!(!parse("tenant_id=x"));
        assert!(!parse("overdue=yes"));
        assert!(parse("purchase_order_number=PO-00000007"));
        assert!(purchase_order_number("PO-00000007"));
        assert!(parse("sku=NM-MOTOR&state=issued"));
        assert!(!purchase_order_number("PO-7") && !purchase_order_number("SQ-00000007"));
    }

    #[test]
    fn a_confirmation_has_canonical_dates_and_a_plain_reference() {
        let command = |value: serde_json::Value| {
            serde_json::from_value::<Confirm>(value)
                .map_err(|_| StatusCode::BAD_REQUEST)
                .and_then(Confirm::confirmation)
        };
        let base = serde_json::json!({
            "command_id": Uuid::from_u128(1), "expected_revision": 2,
            "delivery_date": "2027-01-20", "supplier_reference": "AB-778",
            "lines": [{"line_id": Uuid::from_u128(3), "delivery_date": "2027-01-27"}],
        });
        let (_, revision, confirmation) = command(base.clone()).unwrap();
        assert_eq!(revision, 2);
        assert_eq!(confirmation.lines[0].1, Date::constant(2027, 1, 27));
        for (field, value) in [
            ("delivery_date", serde_json::json!("2027-1-20")),
            ("delivery_date", serde_json::json!("2027-02-30")),
            ("supplier_reference", serde_json::json!(" padded")),
            ("supplier_reference", serde_json::json!("")),
            ("tenant_id", serde_json::json!(Uuid::from_u128(9))),
        ] {
            let mut bad = base.clone();
            bad[field] = value;
            assert_eq!(command(bad).err(), Some(StatusCode::BAD_REQUEST), "{field}");
        }
    }
}
