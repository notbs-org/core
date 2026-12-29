//! The internal calculation of a quotation over HTTP. It has permissions of its own: nothing
//! here is part of what `sales.quotation.read` shows, and no other read, event or document
//! mentions that a calculation exists.
use crate::{
    Sales, catalog, command_rejection,
    domain::{
        EACH, LineInput, OfferInput, Prospect, QuotedOffer,
        calculation::{
            Calculation, CalculationChanges, CalculationInput, CostInput, Package, Source, changes,
        },
        calculation_document,
        similar::{Suggestion, suggestions},
    },
    named_scope,
    quotation::{self, Quotation, check_id, check_revision, found, pdf_headers},
    refusal::Refusal,
    scope, storage,
    store::{
        SavedQuotation,
        calculation::{Listed, QuotationName, SavedCalculation, Sort, Stage, Wanted},
    },
};
use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use nabs_identity::{NamedScope, Scope};
use nabs_values::{Decimal, Money, Quantity, UnitPrice};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

pub(crate) const READ: &str = "sales.calculation.read";
const WRITE: &str = "sales.calculation.write";
/// Up to 400 cost lines and 50 package texts.
const BODY_LIMIT: usize = 512 * 1024;
/// The calculations saved last that are searched for similar work.
pub(crate) const SIMILAR_AMONG: i64 = 200;
/// How far a list can be paged; a search narrows it before.
const MAX_OFFSET: u32 = 10_000;

pub(crate) fn router() -> Router<Sales> {
    const PATH: &str = "/v1/sales/quotations/{id}/calculation";
    Router::new()
        .route("/v1/sales/calculations", get(list).post(create))
        .route("/v1/sales/calculations/{id}/discard", post(discard))
        .route(PATH, get(detail).put(save))
        .route(&format!("{PATH}/price-changes"), get(price_changes))
        .route(&format!("{PATH}/changes"), get(version_changes))
        .route(&format!("{PATH}/suggestions"), get(suggest))
        .route(&format!("{PATH}/recalculate"), post(recalculate))
        .route(&format!("{PATH}/offer"), post(write_offer))
        .route(&format!("{PATH}/copy"), post(copy))
        .route(&format!("{PATH}/pdf"), get(pdf))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VersionQuery {
    /// Absent for the version that is written now, else the one issued last.
    version: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PdfQuery {
    version: Option<u32>,
    #[serde(default)]
    language: PdfLanguage,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum PdfLanguage {
    #[default]
    De,
    En,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveCalculation {
    /// The revision this input was made from; 0 for the first calculation of the quotation.
    expected_revision: u32,
    calculation: CalculationInput,
}

/// A calculation to start with: its quotation is made with it and shows once an offer is
/// written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateCalculation {
    /// The new quotation, chosen by the client.
    quotation_id: Uuid,
    #[serde(default)]
    customer_id: Option<Uuid>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    delivery_date: Option<String>,
    /// New calculations start from it; it is never offered itself.
    #[serde(default)]
    template: bool,
    calculation: CalculationInput,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    #[serde(default)]
    offset: u32,
    limit: Option<u32>,
    /// Part of the subject, the customer's name or code, or the quotation number.
    text: Option<String>,
    status: Option<Stage>,
    #[serde(default)]
    without_customer: bool,
    /// The templates instead of the calculations.
    #[serde(default)]
    templates: bool,
    #[serde(default)]
    sort: Sort,
    descending: Option<bool>,
}

#[derive(Serialize)]
struct Page {
    items: Vec<Listed>,
    total: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recalculate {
    expected_revision: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteOffer {
    /// The calculation's revision.
    expected_revision: u32,
    expected_quotation_revision: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CopyCalculation {
    /// The new quotation, chosen by the client.
    quotation_id: Uuid,
    /// Absent while the customer is open.
    #[serde(default)]
    customer_id: Option<Uuid>,
    /// Replaces the subject of the quotation it is copied from.
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    version: Option<u32>,
    /// The copy is a template.
    #[serde(default)]
    template: bool,
}

/// Whether the offer says what the calculation comes to.
#[derive(Serialize)]
struct OfferState {
    total: Money,
    /// The quotation's prices include VAT, so the calculation cannot be written into it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    prices_include_vat: bool,
    matches: bool,
}

#[derive(Serialize)]
pub(crate) struct CalculationView {
    quotation_id: Uuid,
    /// Absent until a version was issued.
    #[serde(skip_serializing_if = "Option::is_none")]
    quotation_number: Option<String>,
    version: u32,
    revision: u32,
    updated_at: String,
    updated_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_by_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    frozen_at: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    template: bool,
    /// The offer of the same version; absent for a version that was replaced.
    #[serde(skip_serializing_if = "Option::is_none")]
    offer: Option<OfferState>,
    #[serde(flatten)]
    calculation: Calculation,
}

#[derive(Serialize)]
struct Changes {
    /// The version before, for the changes between two versions.
    #[serde(skip_serializing_if = "Option::is_none")]
    since_version: Option<u32>,
    #[serde(flatten)]
    changes: CalculationChanges,
}

/// The offer says what the calculation does: one line per package, in order, at its price.
fn matches(offer: &QuotedOffer, calculation: &Calculation) -> bool {
    !offer.prices_include_vat()
        && offer.discount().is_none()
        && offer.lines().len() == calculation.packages.len()
        && offer
            .lines()
            .iter()
            .zip(&calculation.packages)
            .all(|(line, package)| {
                line.name() == package.title
                    && line.net() == &package.figures.price
                    && line.article() == package.sku.as_deref()
                    && line.quantity().value.to_string() == package.pieces.to_string()
            })
}

fn view(quotation: &SavedQuotation, saved: SavedCalculation) -> CalculationView {
    let offer = quotation
        .working()
        .into_iter()
        .chain([(quotation.version(), quotation.offer())])
        .find(|(version, _)| *version == saved.version)
        .map(|(_, offer)| OfferState {
            total: *offer.total_amount(),
            prices_include_vat: offer.prices_include_vat(),
            matches: matches(offer, &saved.state),
        });
    CalculationView {
        quotation_id: saved.quotation_id,
        quotation_number: quotation.number().map(str::to_owned),
        version: saved.version,
        revision: saved.revision,
        updated_at: saved.updated_at,
        updated_by: saved.updated_by,
        updated_by_name: saved.updated_by_name,
        frozen_at: saved.frozen_at,
        template: saved.template,
        offer,
        calculation: saved.state,
    }
}

/// The version a read is about: the named one, else what is written now, else the last issued.
fn wanted(quotation: &SavedQuotation, version: Option<u32>) -> Result<u32, StatusCode> {
    match version {
        Some(version) if quotation.has_version(version) => Ok(version),
        Some(_) => Err(StatusCode::NOT_FOUND),
        None => Ok(quotation
            .working()
            .map_or(quotation.version(), |(version, _)| version)),
    }
}

async fn load(
    app: &Sales,
    scope: Scope,
    quotation: &SavedQuotation,
    version: u32,
) -> Result<SavedCalculation, StatusCode> {
    app.orders
        .calculation(scope, quotation.id(), version)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)
}

/// The calculation behind the version the customer accepted; most quotations have none.
pub(crate) async fn accepted(
    app: &Sales,
    scope: Scope,
    quotation: Uuid,
) -> Result<Option<Calculation>, StatusCode> {
    let version = found(app, scope, quotation).await?.version();
    let saved = app.orders.calculation(scope, quotation, version).await;
    Ok(saved.map_err(storage)?.map(|saved| saved.state))
}

fn now() -> Result<String, StatusCode> {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

/// The calculations of the company, one per quotation in its latest version.
async fn list(
    State(app): State<Sales>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Page>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let limit = query.limit.unwrap_or(25);
    let text = query.text.map(|text| text.trim().to_owned());
    if !(1..=50).contains(&limit)
        || query.offset > MAX_OFFSET
        || text.as_ref().is_some_and(|text| text.chars().count() > 80)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    // The newest and the largest come first unless asked otherwise.
    let largest = matches!(query.sort, Sort::Updated | Sort::Price | Sort::Margin);
    let wanted = Wanted {
        text: text.filter(|text| !text.is_empty()),
        status: query.status,
        without_customer: query.without_customer,
        templates: query.templates,
        sort: query.sort,
        descending: query.descending.unwrap_or(largest),
        offset: query.offset,
        limit,
    };
    let (items, total) = app
        .orders
        .calculation_page(scope, &wanted)
        .await
        .map_err(storage)?;
    Ok(Json(Page { items, total }))
}

/// Starts a calculation before anything is offered, also before its customer is known.
async fn create(
    State(app): State<Sales>,
    headers: HeaderMap,
    input: Result<Json<CreateCalculation>, JsonRejection>,
) -> Result<(StatusCode, Json<Quotation>), Refusal> {
    let by = named_scope(&app.auth, &headers, WRITE)?;
    scope(&app.auth, &headers, READ)?;
    scope(&app.auth, &headers, quotation::WRITE_DRAFT)?;
    let Json(command) = input.map_err(command_rejection)?;
    check_id(command.quotation_id)?;
    let input = command.calculation;
    if !input.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    let lines = input.costs().filter(|line| line.sku.is_some()).collect();
    let sources = catalog::cost_sources(&headers, by.scope, lines, &now()?).await?;
    let state = Calculation::new(&input, &sources).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let offer = OfferInput {
        customer_id: command.customer_id,
        lines: Vec::new(),
        discount_percent: None,
        delivery_date: command.delivery_date,
        subject: command.subject,
    };
    let state = (state, command.template);
    begin(&app, &headers, &by, (command.quotation_id, offer), state).await
}

/// Saves a quotation without lines and its calculation. An exact retry finds both in place.
async fn begin(
    app: &Sales,
    headers: &HeaderMap,
    by: &NamedScope,
    (id, input): (Uuid, OfferInput),
    state: (Calculation, bool),
) -> Result<(StatusCode, Json<Quotation>), Refusal> {
    let offer = quotation::price(&input, headers, by.scope, None).await?;
    let created = app
        .orders
        .insert_quotation(by.scope, id, (&input, offer), true)
        .await
        .map_err(storage)?;
    let (status, quotation) = match created {
        Some(quotation) => (StatusCode::CREATED, quotation),
        None => found(app, by.scope, id)
            .await?
            .create_retry(by.scope, &input)
            .map(|original| (StatusCode::OK, original))
            .ok_or(StatusCode::CONFLICT)?,
    };
    app.orders
        .save_calculation((by.scope, by.actor_name.as_deref()), (id, 1), 0, state)
        .await
        .map_err(storage)?;
    Ok((status, Json(quotation)))
}

/// Deletes a calculation whose quotation was never issued, and the quotation with it.
async fn discard(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<WriteOffer>, JsonRejection>,
) -> Result<StatusCode, StatusCode> {
    let selected = scope(&app.auth, &headers, WRITE)?;
    scope(&app.auth, &headers, READ)?;
    scope(&app.auth, &headers, quotation::WRITE_DRAFT)?;
    let Json(input) = input.map_err(command_rejection)?;
    check_revision(input.expected_revision)?;
    check_revision(input.expected_quotation_revision)?;
    found(&app, selected, id).await?;
    let revisions = (input.expected_quotation_revision, input.expected_revision);
    let discarded = app
        .orders
        .discard_calculation(selected, id, revisions.0, revisions.1)
        .await
        .map_err(storage)?;
    if discarded {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::CONFLICT)
    }
}

async fn detail(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    query: Result<Query<VersionQuery>, QueryRejection>,
) -> Result<Json<CalculationView>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let quotation = found(&app, scope, id).await?;
    let version = wanted(&quotation, query.version)?;
    let saved = load(&app, scope, &quotation, version).await?;
    Ok(Json(view(&quotation, saved)))
}

/// Saves the lines of the version that is written now. A known line keeps the prices it was
/// calculated with; a new one takes them from its article or bill of materials.
async fn save(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<SaveCalculation>, JsonRejection>,
) -> Result<Json<CalculationView>, Refusal> {
    let NamedScope { scope, actor_name } = named_scope(&app.auth, &headers, WRITE)?;
    let Json(command) = input.map_err(command_rejection)?;
    let input = command.calculation;
    if !input.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    let quotation = found(&app, scope, id).await?;
    let (version, _) = quotation.working().ok_or(StatusCode::CONFLICT)?;
    let old = app
        .orders
        .calculation(scope, id, version)
        .await
        .map_err(storage)?;
    if old.as_ref().map_or(0, |old| old.revision) != command.expected_revision {
        return Err(StatusCode::CONFLICT.into());
    }
    let template = old.as_ref().is_some_and(|old| old.template);
    let known: HashMap<Uuid, (&CostInput, Option<&Source>)> = old
        .iter()
        .flat_map(|old| old.state.costs())
        .map(|cost| (cost.input.id, (&cost.input, cost.source.as_ref())))
        .collect();
    let mut sources = HashMap::new();
    let mut unknown = Vec::new();
    for line in input.costs().filter(|line| line.sku.is_some()) {
        match known.get(&line.id) {
            Some((was, Some(source))) if was.reference() == line.reference() => {
                sources.insert(line.id, (*source).clone());
            }
            _ => unknown.push(line),
        }
    }
    sources.extend(catalog::cost_sources(&headers, scope, unknown, &now()?).await?);
    let state = Calculation::new(&input, &sources).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let saved = app
        .orders
        .save_calculation(
            (scope, actor_name.as_deref()),
            (id, version),
            command.expected_revision,
            (state, template),
        )
        .await
        .map_err(storage)?
        .ok_or(StatusCode::CONFLICT)?;
    Ok(Json(view(&quotation, saved)))
}

/// The state with what every article and bill of materials costs now.
async fn refreshed(
    headers: &HeaderMap,
    scope: Scope,
    state: &Calculation,
) -> Result<Calculation, Refusal> {
    let input = state.input();
    let lines = input.costs().filter(|line| line.sku.is_some()).collect();
    let sources = catalog::cost_sources(headers, scope, lines, &now()?).await?;
    state
        .with_sources(&sources)
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY.into())
}

/// What a recalculation would change, without changing anything.
async fn price_changes(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Changes>, Refusal> {
    let scope = scope(&app.auth, &headers, READ)?;
    let quotation = found(&app, scope, id).await?;
    let version = wanted(&quotation, None)?;
    let saved = load(&app, scope, &quotation, version).await?;
    let current = refreshed(&headers, scope, &saved.state).await?;
    Ok(Json(Changes {
        since_version: None,
        changes: changes(&saved.state, &current),
    }))
}

/// A suggestion with the quotation it is taken from, in words a person knows.
#[derive(Serialize)]
struct Named {
    #[serde(flatten)]
    suggestion: Suggestion,
    #[serde(flatten)]
    name: QuotationName,
}

#[derive(Serialize)]
struct Suggestions {
    items: Vec<Named>,
}

/// What similar earlier calculations had that this one lacks, and what the same work took
/// there. A person takes each one over or not; nothing is written here.
async fn suggest(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Suggestions>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let quotation = found(&app, scope, id).await?;
    let version = wanted(&quotation, None)?;
    let saved = load(&app, scope, &quotation, version).await?;
    let mut earlier = app
        .orders
        .recent_calculations(scope, SIMILAR_AMONG)
        .await
        .map_err(storage)?;
    earlier.retain(|earlier| earlier.quotation_id != id);
    let found = suggestions(&saved.state, &earlier);
    let ids = found.iter().map(|s| s.quotation_id.to_string()).collect();
    let names = app
        .orders
        .quotation_names(scope, ids)
        .await
        .map_err(storage)?;
    let items = found
        .into_iter()
        .filter_map(|suggestion| {
            let name = names.get(&suggestion.quotation_id)?.clone();
            Some(Named { suggestion, name })
        })
        .collect();
    Ok(Json(Suggestions { items }))
}

/// Why the price differs from the version before.
async fn version_changes(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    query: Result<Query<VersionQuery>, QueryRejection>,
) -> Result<Json<Changes>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let quotation = found(&app, scope, id).await?;
    let version = wanted(&quotation, query.version)?;
    let after = load(&app, scope, &quotation, version).await?;
    let before = load(&app, scope, &quotation, version - 1).await?;
    Ok(Json(Changes {
        since_version: Some(before.version),
        changes: changes(&before.state, &after.state),
    }))
}

async fn recalculate(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<Recalculate>, JsonRejection>,
) -> Result<Json<CalculationView>, Refusal> {
    let NamedScope { scope, actor_name } = named_scope(&app.auth, &headers, WRITE)?;
    let Json(input) = input.map_err(command_rejection)?;
    check_revision(input.expected_revision)?;
    let quotation = found(&app, scope, id).await?;
    let (version, _) = quotation.working().ok_or(StatusCode::CONFLICT)?;
    let saved = load(&app, scope, &quotation, version).await?;
    if saved.revision != input.expected_revision {
        return Err(StatusCode::CONFLICT.into());
    }
    let state = refreshed(&headers, scope, &saved.state).await?;
    let saved = app
        .orders
        .save_calculation(
            (scope, actor_name.as_deref()),
            (id, version),
            input.expected_revision,
            (state, saved.template),
        )
        .await
        .map_err(storage)?
        .ok_or(StatusCode::CONFLICT)?;
    Ok(Json(view(&quotation, saved)))
}

/// An amount of money as the price of one piece.
fn cents(amount: &Money) -> Option<Decimal> {
    Decimal::new(amount.minor_units(), 2).ok()
}

/// The offer line of a package: the pieces of its article, else a flat rate, at the calculated
/// price. The text the customer already reads stays where the package has none of its own.
fn line(package: &Package, offer: &QuotedOffer, unit: &str) -> Option<LineInput> {
    let one = Quantity::parse("1", unit).ok()?;
    let total = package.figures.price;
    // A package is rounded per piece, so this divides exactly.
    let each = total.minor_units() / i128::from(package.pieces);
    let price = Money::from_minor(each, total.currency()).ok()?;
    let text = package.text.clone().or_else(|| {
        let mut lines = offer.lines().iter();
        lines
            .find(|line| line.id == package.id)
            .and_then(|line| line.text().cloned())
    });
    Some(LineInput {
        sku: package.sku.clone().unwrap_or_default(),
        title: Some(package.title.clone()),
        product_revision: None,
        quantity: Quantity::parse(&package.pieces.to_string(), unit).ok()?,
        unit_price: Some(UnitPrice::new(cents(&price)?, price.currency(), one).ok()?),
        discount_percent: None,
        text,
    })
}

/// Writes the packages, their texts and prices into the draft of the quotation. The prices
/// count for this quotation only; no article changes.
async fn write_offer(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<WriteOffer>, JsonRejection>,
) -> Result<Json<Quotation>, Refusal> {
    let selected = scope(&app.auth, &headers, READ)?;
    scope(&app.auth, &headers, quotation::WRITE_DRAFT)?;
    let Json(input) = input.map_err(command_rejection)?;
    check_revision(input.expected_revision)?;
    check_revision(input.expected_quotation_revision)?;
    let quotation = found(&app, selected, id).await?;
    if !quotation.can_edit(input.expected_quotation_revision) {
        return Err(StatusCode::CONFLICT.into());
    }
    let (version, offer) = quotation.working().ok_or(StatusCode::CONFLICT)?;
    if offer.prices_include_vat() {
        return Err(Refusal::calculation_gross());
    }
    let saved = load(&app, selected, &quotation, version).await?;
    if saved.revision != input.expected_revision || saved.template {
        return Err(StatusCode::CONFLICT.into());
    }
    if !saved.state.offerable() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    let packages = &saved.state.packages;
    let skus: Vec<catalog::Wanted<'_>> = packages
        .iter()
        .filter_map(|package| Some((package.sku.as_deref()?, None)))
        .collect();
    let customer = offer.customer().map(Prospect::id);
    let (customer, products) = catalog::snapshots(&headers, selected, customer, &skus).await?;
    let lines = packages
        .iter()
        .map(|package| {
            let goods = package.sku.as_deref().is_some_and(|sku| {
                let mut products = products.iter();
                products.any(|product| product.is(sku, None) && product.sold_in(EACH))
            });
            line(package, offer, if goods { EACH } else { "LS" })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let written = QuotedOffer::new(&offer.reworded(lines), customer, &products)?
        .with_line_ids(packages.iter().map(|package| package.id));
    Ok(app
        .orders
        .update_quotation(selected, id, input.expected_quotation_revision, written)
        .await
        .map_err(storage)?
        .response()?)
}

/// Starts a quotation for any customer, or none yet, from this calculation. The offer stays empty until it
/// is written from the copy.
async fn copy(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<CopyCalculation>, JsonRejection>,
) -> Result<(StatusCode, Json<Quotation>), Refusal> {
    let by = named_scope(&app.auth, &headers, WRITE)?;
    let selected = by.scope;
    scope(&app.auth, &headers, READ)?;
    scope(&app.auth, &headers, quotation::WRITE_DRAFT)?;
    let Json(command) = input.map_err(command_rejection)?;
    check_id(command.quotation_id)?;
    let source = found(&app, selected, id).await?;
    let version = wanted(&source, command.version)?;
    let saved = load(&app, selected, &source, version).await?;
    let known = source
        .working()
        .map_or(source.offer(), |(_, offer)| offer)
        .subject()
        .map(str::to_owned);
    let offer_input = OfferInput {
        customer_id: command.customer_id,
        lines: Vec::new(),
        discount_percent: None,
        delivery_date: None,
        subject: command.subject.or(known),
    };
    // A template is older than what it starts: today's prices count, where they can be read.
    let state = if saved.template {
        refreshed(&headers, selected, &saved.state).await
    } else {
        Ok(saved.state.clone())
    };
    let state = state
        .unwrap_or(saved.state)
        .renewed()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let state = (state, command.template);
    let new = (command.quotation_id, offer_input);
    begin(&app, &headers, &by, new, state).await
}

/// The calculation on paper, marked as internal.
async fn pdf(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    query: Result<Query<PdfQuery>, QueryRejection>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let quotation = found(&app, scope, id).await?;
    let version = wanted(&quotation, query.version)?;
    let saved = load(&app, scope, &quotation, version).await?;
    let number = quotation.number();
    let german = matches!(query.language, PdfLanguage::De);
    let document = calculation_document::print(
        &calculation_document::Heading {
            number,
            version,
            updated_at: &saved.updated_at,
            offer: quotation
                .working()
                .filter(|(working, _)| *working == version)
                .map_or(quotation.offer(), |(_, offer)| offer),
            german,
        },
        &saved.state,
    );
    let name = match number {
        Some(number) => format!("{number}-v{version}-intern"),
        None => format!("kalkulation-{id}-intern"),
    };
    Ok((pdf_headers(&name)?, document))
}
