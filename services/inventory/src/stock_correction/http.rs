//! Stock corrections over HTTP. The preview and the list never write; a correction is an
//! explicit, idempotent command.
use super::{Command, Correction, LineChange, MAX_COUNTED, Outcome, Rejected, Request};
use crate::{
    order_receipt::{http::valid_revision, pieces},
    preview::{Warehouse, Warehouses},
    query::{Inventory, authorize},
    shipment::articles,
    values::{count_or_zero, count_unit},
};
use axum::{
    Extension, Json, Router,
    extract::{
        DefaultBodyLimit, Query, State, rejection::JsonRejection, rejection::QueryRejection,
    },
    http::{HeaderMap, StatusCode},
    routing::get,
};
use nabs_values::{Decimal, Quantity};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

const READ: &str = "inventory.reservation.read";
const CORRECT: &str = "inventory.stock-correction.write";
const PATH: &str = "/v1/inventory/stock-corrections";
const PREVIEW: &str = "/v1/inventory/stock-corrections/preview";
const BODY_LIMIT: usize = 2 * 1024;
const MAX_REASON_CHARS: usize = 200;
const DB_TIME: Duration = Duration::from_secs(8);

pub(crate) fn routes(router: Router<Inventory>, warehouses: Warehouses) -> Router<Inventory> {
    let corrections = Router::new()
        .route(
            PATH,
            get(list)
                .post(correct)
                .layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route(PREVIEW, get(preview))
        .route_layer(Extension(warehouses));
    router.merge(corrections)
}

fn status(error: &mongodb::error::Error) -> StatusCode {
    match error.get_custom::<Rejected>() {
        Some(Rejected::NoDifference) => StatusCode::UNPROCESSABLE_ENTITY,
        Some(Rejected::Conflict | Rejected::VersionRequired) => StatusCode::CONFLICT,
        Some(Rejected::Inconsistent) | None => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn bounded<T>(
    operation: impl Future<Output = mongodb::error::Result<T>>,
) -> Result<T, StatusCode> {
    tokio::time::timeout(DB_TIME, operation)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|error| status(&error))
}

/// The count of a quantity in the configured unit, `0..=MAX_COUNTED`.
fn count(quantity: &Quantity) -> Result<i32, StatusCode> {
    (quantity.unit.as_str() == count_unit())
        .then(|| count_or_zero(&quantity.value.to_string(), MAX_COUNTED))
        .flatten()
        .ok_or(StatusCode::BAD_REQUEST)
}

fn article(sku: &str, revision: Option<&str>) -> Result<(), StatusCode> {
    if nabs_article_code::is_valid(sku) && revision.is_none_or(valid_revision) {
        Ok(())
    } else {
        Err(StatusCode::BAD_REQUEST)
    }
}

/// The company's warehouse; none when all of its warehouses are closed.
async fn warehouse(
    state: &Inventory,
    warehouses: Warehouses,
    scope: nabs_identity::Scope,
) -> Result<Warehouse, StatusCode> {
    bounded(warehouses.of(&state.db, scope.tenant, scope.organization))
        .await?
        .ok_or(StatusCode::CONFLICT)
}

#[derive(Debug, PartialEq, Serialize)]
struct LineView {
    sales_order_id: Uuid,
    line_id: Uuid,
    delivery_date: Option<String>,
    quantity: Quantity,
}

/// A count and what it books: the difference, free stock afterwards, the order lines that get
/// pieces and the order lines that lose reserved pieces and wait for them again.
#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct OutcomeView {
    sku: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    article_version: Option<crate::order_receipt::http::VersionView>,
    product_revision: Option<String>,
    warehouse_id: Uuid,
    expected: Quantity,
    counted: Quantity,
    difference: Quantity,
    available: Quantity,
    allocations: Vec<LineView>,
    withdrawals: Vec<LineView>,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct CorrectionView {
    correction_id: Uuid,
    #[serde(flatten)]
    outcome: OutcomeView,
    reason: String,
    recorded_at: String,
    recorded_by: Uuid,
}

fn signed(value: i32) -> Option<Quantity> {
    Some(Quantity::new(
        Decimal::new(i128::from(value), 0).ok()?,
        count_unit().parse().ok()?,
    ))
}

fn lines(changes: &[LineChange], positive: bool) -> Option<Vec<LineView>> {
    changes
        .iter()
        .filter(|change| (change.quantity > 0) == positive)
        .map(|change| {
            Some(LineView {
                sales_order_id: change.sales_order_id,
                line_id: change.line_id,
                delivery_date: change.delivery_date.clone(),
                quantity: pieces(change.quantity.abs())?,
            })
        })
        .collect()
}

pub(crate) fn outcome_view(
    sku: &str,
    revision: Option<&str>,
    version: Option<&super::ArticleVersion>,
    outcome: &Outcome,
) -> Option<OutcomeView> {
    Some(OutcomeView {
        sku: sku.to_owned(),
        article_version: version.map(Into::into),
        product_revision: revision.map(str::to_owned),
        warehouse_id: outcome.warehouse_id,
        expected: signed(outcome.expected)?,
        counted: signed(outcome.counted)?,
        difference: signed(outcome.difference())?,
        available: signed(outcome.available)?,
        allocations: lines(&outcome.changes, true)?,
        withdrawals: lines(&outcome.changes, false)?,
    })
}

pub(crate) fn correction_view(correction: &Correction) -> Option<CorrectionView> {
    Some(CorrectionView {
        correction_id: correction.id(),
        outcome: outcome_view(
            &correction.sku,
            correction.product_revision.as_deref(),
            correction.article_version.as_ref(),
            &correction.outcome,
        )?,
        reason: correction.reason.clone(),
        recorded_at: correction.recorded_at.try_to_rfc3339_string().ok()?,
        recorded_by: correction.actor_id,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewQuery {
    sku: String,
    version_id: Option<String>,
    product_revision: Option<String>,
    counted: String,
}

async fn preview(
    State(state): State<Inventory>,
    Extension(warehouses): Extension<Warehouses>,
    headers: HeaderMap,
    query: Result<Query<PreviewQuery>, QueryRejection>,
) -> Result<Json<OutcomeView>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    article(&query.sku, query.product_revision.as_deref())?;
    let counted = count_or_zero(&query.counted, MAX_COUNTED).ok_or(StatusCode::BAD_REQUEST)?;
    let warehouse = warehouse(&state, warehouses, scope).await?;
    let revision = query.product_revision.as_deref();
    let version_id = query.version_id.as_deref().map(command_id).transpose()?;
    let (outcome, version) = bounded(super::preview(
        &state.db, warehouse, &query.sku, revision, version_id, counted,
    ))
    .await?;
    if outcome.expected == 0 && counted > 0 {
        articles::stockable(&headers, scope, &query.sku, revision).await?;
    }
    outcome_view(&query.sku, revision, version.as_ref(), &outcome)
        .map(Json)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Correct {
    command_id: String,
    version_id: Option<String>,
    sku: String,
    #[serde(default)]
    product_revision: Option<String>,
    counted: Quantity,
    #[serde(default)]
    expected: Option<Quantity>,
    reason: String,
}

fn command_id(value: &str) -> Result<Uuid, StatusCode> {
    Uuid::try_parse(value)
        .ok()
        .filter(|id| !id.is_nil() && id.hyphenated().to_string() == value)
        .ok_or(StatusCode::BAD_REQUEST)
}

impl Correct {
    fn request(&self) -> Result<Request, StatusCode> {
        article(&self.sku, self.product_revision.as_deref())?;
        let reason = self.reason.trim();
        if reason.is_empty() || reason.chars().count() > MAX_REASON_CHARS {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(Request {
            sku: self.sku.clone(),
            version_id: self.version_id.as_deref().map(command_id).transpose()?,
            product_revision: self.product_revision.clone(),
            counted: count(&self.counted)?,
            expected: self.expected.as_ref().map(count).transpose()?,
            reason: reason.to_owned(),
        })
    }
}

async fn correct(
    State(state): State<Inventory>,
    Extension(warehouses): Extension<Warehouses>,
    headers: HeaderMap,
    payload: Result<Json<Correct>, JsonRejection>,
) -> Result<(StatusCode, Json<CorrectionView>), StatusCode> {
    let scope = authorize(&state.auth, &headers, CORRECT)?;
    if scope.actor.is_nil() {
        return Err(StatusCode::FORBIDDEN);
    }
    let Json(body) = payload.map_err(|_| StatusCode::BAD_REQUEST)?;
    let request = body.request()?;
    // Only a count that finds no stock yet can put pieces under a new number.
    if request.counted > 0 && request.expected.is_none_or(|expected| expected == 0) {
        let revision = request.product_revision.as_deref();
        articles::stockable(&headers, scope, &request.sku, revision).await?;
    }
    let command = Command {
        warehouse: bounded(warehouses.ensure(&state.db, scope.tenant, scope.organization)).await?,
        actor: scope.actor,
        correction_id: command_id(&body.command_id)?,
        request,
    };
    let (correction, created) = bounded(super::correct(&state.db, &command)).await?;
    let view = correction_view(&correction).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(view)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    sku: String,
}

#[derive(Debug, PartialEq, Serialize)]
struct Corrections {
    items: Vec<CorrectionView>,
}

async fn list(
    State(state): State<Inventory>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Corrections>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    article(&query.sku, None)?;
    let found = bounded(super::list(&state.db, scope, &query.sku)).await?;
    let items = found
        .iter()
        .map(correction_view)
        .collect::<Option<_>>()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(Corrections { items }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_correction_counts_whole_pieces_and_names_a_reason() {
        let parse = |value: serde_json::Value| {
            serde_json::from_value::<Correct>(value)
                .map_err(|_| StatusCode::BAD_REQUEST)
                .and_then(|body| body.request())
        };
        let each = |value: &str| serde_json::json!({"value": value, "unit": "EA"});
        let body = |counted, reason: &str| {
            serde_json::json!({
                "command_id": Uuid::from_u128(1), "sku": "NM-1000", "product_revision": "A",
                "counted": counted, "reason": reason,
            })
        };
        assert_eq!(
            parse(body(each("0"), " Broken in transport ")).unwrap(),
            Request {
                sku: "NM-1000".into(),
                version_id: None,
                product_revision: Some("A".into()),
                counted: 0,
                expected: None,
                reason: "Broken in transport".into(),
            }
        );
        let mut expected = body(each("3"), "Count");
        expected["expected"] = each("5");
        assert_eq!(parse(expected).unwrap().expected, Some(5));
        for bad in [
            body(each("1.5"), "Count"),
            body(each("-1"), "Count"),
            body(serde_json::json!({"value": "3", "unit": "KG"}), "Count"),
            body(each("3"), " "),
            body(each("3"), &"x".repeat(201)),
            serde_json::json!({"command_id": Uuid::from_u128(1), "sku": "bad sku", "counted": each("1"), "reason": "x"}),
            serde_json::json!({"command_id": Uuid::from_u128(1), "sku": "NM-1000", "counted": each("1"), "reason": "x", "tenant_id": "x"}),
        ] {
            assert_eq!(
                parse(bad.clone()).err(),
                Some(StatusCode::BAD_REQUEST),
                "{bad}"
            );
        }
    }
}
