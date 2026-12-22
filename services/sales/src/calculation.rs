//! The internal calculation of a quotation over HTTP. It has permissions of its own: nothing
//! here is part of what `sales.quotation.read` shows, and no other read, event or document
//! mentions that a calculation exists.
use crate::{
    Sales, catalog, command_rejection,
    domain::{
        EACH, LineInput, Offer, OfferInput,
        calculation::{
            Calculation, CalculationChanges, CalculationInput, CostInput, Package, Source, changes,
        },
        calculation_document,
        similar::{Suggestion, suggestions},
    },
    quotation::{self, Quotation, check_id, check_revision, found, pdf_headers},
    refusal::Refusal,
    scope, storage,
    store::{SavedQuotation, calculation::SavedCalculation},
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
use nabs_identity::Scope;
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

pub(crate) fn router() -> Router<Sales> {
    const PATH: &str = "/v1/sales/quotations/{id}/calculation";
    Router::new()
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
    customer_id: Uuid,
    #[serde(default)]
    version: Option<u32>,
}

/// Whether the offer says what the calculation comes to.
#[derive(Serialize)]
struct OfferState {
    total: Money,
    matches: bool,
}

#[derive(Serialize)]
pub(crate) struct CalculationView {
    quotation_id: Uuid,
    version: u32,
    revision: u32,
    updated_at: String,
    updated_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    frozen_at: Option<String>,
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
fn matches(offer: &Offer, calculation: &Calculation) -> bool {
    offer.discount().is_none()
        && offer.lines().len() == calculation.packages.len()
        && offer
            .lines()
            .iter()
            .zip(&calculation.packages)
            .all(|(line, package)| {
                line.name() == package.title
                    && line.net() == &package.figures.price
                    && line.article() == package.sku.as_deref()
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
            matches: matches(offer, &saved.state),
        });
    CalculationView {
        quotation_id: saved.quotation_id,
        version: saved.version,
        revision: saved.revision,
        updated_at: saved.updated_at,
        updated_by: saved.updated_by,
        frozen_at: saved.frozen_at,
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

fn now() -> Result<String, StatusCode> {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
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
    let scope = scope(&app.auth, &headers, WRITE)?;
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
        .save_calculation(scope, (id, version), command.expected_revision, state)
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
    /// Absent when the earlier quotation was never issued.
    #[serde(skip_serializing_if = "Option::is_none")]
    quotation_number: Option<String>,
    customer: String,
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
            let (quotation_number, customer) = names.get(&suggestion.quotation_id)?.clone();
            Some(Named {
                suggestion,
                quotation_number,
                customer,
            })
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
    let scope = scope(&app.auth, &headers, WRITE)?;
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
        .save_calculation(scope, (id, version), input.expected_revision, state)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::CONFLICT)?;
    Ok(Json(view(&quotation, saved)))
}

/// An amount of money as the price of one piece.
fn cents(amount: &Money) -> Option<Decimal> {
    Decimal::new(amount.minor_units(), 2).ok()
}

/// The offer line of a package: one piece of its article, else a flat rate, at the calculated
/// price. The text the customer already reads stays where the package has none of its own.
fn line(package: &Package, offer: &Offer, unit: &str) -> Option<LineInput> {
    let one = Quantity::parse("1", unit).ok()?;
    let price = package.figures.price;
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
        quantity: one.clone(),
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
    let saved = load(&app, selected, &quotation, version).await?;
    if saved.revision != input.expected_revision {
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
    let (customer, products) =
        catalog::snapshots(&headers, selected, offer.customer().id(), &skus).await?;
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
    let written = Offer::new(&offer.reworded(lines), customer, &products)?
        .with_line_ids(packages.iter().map(|package| package.id));
    Ok(app
        .orders
        .update_quotation(selected, id, input.expected_quotation_revision, written)
        .await
        .map_err(storage)?
        .response()?)
}

/// Starts a quotation for any customer from this calculation. The offer stays empty until it
/// is written from the copy.
async fn copy(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<CopyCalculation>, JsonRejection>,
) -> Result<(StatusCode, Json<Quotation>), Refusal> {
    let selected = scope(&app.auth, &headers, WRITE)?;
    scope(&app.auth, &headers, READ)?;
    scope(&app.auth, &headers, quotation::WRITE_DRAFT)?;
    let Json(command) = input.map_err(command_rejection)?;
    check_id(command.quotation_id)?;
    check_id(command.customer_id)?;
    let source = found(&app, selected, id).await?;
    let version = wanted(&source, command.version)?;
    let saved = load(&app, selected, &source, version).await?;
    let subject = source
        .working()
        .map_or(source.offer(), |(_, offer)| offer)
        .subject()
        .map(str::to_owned);
    let offer_input = OfferInput {
        customer_id: command.customer_id,
        lines: Vec::new(),
        discount_percent: None,
        delivery_date: None,
        subject,
    };
    let offer = quotation::price(&offer_input, &headers, selected).await?;
    let state = saved
        .state
        .renewed()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let created = app
        .orders
        .insert_quotation(selected, command.quotation_id, &offer_input, offer)
        .await
        .map_err(storage)?;
    let (status, quotation) = match created {
        Some(quotation) => (StatusCode::CREATED, quotation),
        None => found(&app, selected, command.quotation_id)
            .await?
            .create_retry(selected, &offer_input)
            .map(|original| (StatusCode::OK, original))
            .ok_or(StatusCode::CONFLICT)?,
    };
    // A retry finds the calculation in place and leaves it as it is.
    app.orders
        .save_calculation(selected, (command.quotation_id, 1), 0, state)
        .await
        .map_err(storage)?;
    Ok((status, Json(quotation)))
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
