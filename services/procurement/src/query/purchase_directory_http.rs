use super::{Api, LOOKUP_TIMEOUT, bounded, purchase_identity};
use crate::{
    material_plan::{canonical_uuid, sku},
    order_purchasing::document,
    purchase_store::directory::{Entry, Position, Search},
    terms::Supplier,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    routing::get,
};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use uuid::Uuid;

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/v1/procurement/purchase-orders", get(read))
        .route("/v1/procurement/purchase-orders/{id}", get(read_order))
        .route("/v1/procurement/purchase-orders/{id}/pdf", get(pdf))
        .route(
            "/v1/procurement/purchase-orders/{id}/document-attach-check",
            get(check_document_attachment),
        )
}

async fn read_order(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(order_id): Path<String>,
) -> Result<Json<Entry>, StatusCode> {
    scoped_order(api, headers, order_id, false).await.map(Json)
}

/// The printed purchase order of a batch, with the letterhead and supplier address taken at
/// issue. Batches issued before printing existed print without them.
async fn pdf(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(order_id): Path<String>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let scope = purchase_identity(&api.auth, &headers, false)?.into();
    let letterheads = api.letterheads.clone();
    let entry = scoped_order(api, headers, order_id, false).await?;
    let number = entry
        .purchase_order_number
        .clone()
        .ok_or(StatusCode::CONFLICT)?;
    let letterhead = letterheads
        .printed(scope, entry.order.printed.letterhead_revision)
        .await?;
    let printable = entry
        .order
        .printable(&number, &entry.issued_at)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let document = document::print(&printable, letterhead.as_ref());
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/pdf"),
    );
    let disposition = HeaderValue::try_from(format!("inline; filename=\"{number}.pdf\""))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    Ok((headers, document))
}

async fn check_document_attachment(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(order_id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    scoped_order(api, headers, order_id, true).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn scoped_order(
    api: Api,
    headers: HeaderMap,
    order_id: String,
    attach: bool,
) -> Result<Entry, StatusCode> {
    let scope = purchase_identity(&api.auth, &headers, attach)?.into();
    let order_id = id(&order_id)?;
    let search = Search {
        number: None,
        order_id: Some(order_id),
        supplier_id: None,
        supplier_code: None,
        sku: None,
    };
    bounded(
        &api.operations,
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let mut rows = api
                .terms
                .purchases()
                .directory(scope, search, None, 1)
                .await?;
            if rows.len() > 1 {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            rows.pop().ok_or(StatusCode::NOT_FOUND)
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    purchase_order_number: Option<String>,
    purchase_order_id: Option<String>,
    supplier_id: Option<String>,
    supplier_code: Option<String>,
    sku: Option<String>,
    #[serde(rename = "state")]
    _state: Option<StateFilter>,
    after: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum StateFilter {
    Issued,
}

fn id(value: &str) -> Result<Uuid, StatusCode> {
    canonical_uuid(value).ok_or(StatusCode::BAD_REQUEST)
}

impl Selection {
    fn validate(self) -> Result<(Search, Option<Position>, usize), StatusCode> {
        let limit = self.limit.unwrap_or(10);
        if !(1..=25).contains(&limit)
            || self.purchase_order_number.as_deref().is_some_and(|number| {
                !number.strip_prefix("PO-").is_some_and(|digits| {
                    (8..=19).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
                })
            })
            || self
                .supplier_code
                .as_deref()
                .is_some_and(|code| !Supplier::valid_code(code))
            || self.sku.as_deref().is_some_and(|value| !sku(value))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        let after = self
            .after
            .as_deref()
            .map(|cursor| {
                let (plan, order) = cursor.split_once(':').ok_or(StatusCode::BAD_REQUEST)?;
                Ok::<_, StatusCode>(Position {
                    plan_id: id(plan)?,
                    order_id: id(order)?,
                })
            })
            .transpose()?;
        Ok((
            Search {
                number: self.purchase_order_number,
                order_id: self.purchase_order_id.as_deref().map(id).transpose()?,
                supplier_id: self.supplier_id.as_deref().map(id).transpose()?,
                supplier_code: self.supplier_code,
                sku: self.sku,
            },
            after,
            limit,
        ))
    }
}

#[derive(Serialize)]
struct Page {
    items: Vec<Item>,
    next_cursor: Option<String>,
}

#[derive(Serialize)]
struct Item {
    #[serde(flatten)]
    entry: Entry,
    /// The latest delivery date the lines ask for.
    expected_date: Option<String>,
    /// The latest date the supplier confirmed, once every line is confirmed.
    confirmed_date: Option<String>,
    /// The due date (confirmed, else expected) has passed.
    overdue: bool,
    receipt_evidence: Vec<ReceiptEvidence>,
}

#[derive(Serialize)]
struct ReceiptEvidence {
    purchase_line_id: Uuid,
    state: &'static str,
    received_pieces: Option<String>,
    through_receipt_sequence: Option<u32>,
    projected_at: Option<String>,
}

async fn read(
    State(api): State<Api>,
    headers: HeaderMap,
    query: Result<Query<Selection>, QueryRejection>,
) -> Result<Json<Page>, StatusCode> {
    let scope = purchase_identity(&api.auth, &headers, false)?.into();
    let Query(selection) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let (search, after, limit) = selection.validate()?;
    let deadline = Instant::now() + LOOKUP_TIMEOUT;
    bounded(&api.operations.clone(), deadline, async move {
        let mut entries = api
            .terms
            .purchases()
            .directory(scope, search, after, limit)
            .await?;
        let more = entries.len() > limit;
        entries.truncate(limit);
        let next_cursor = entries
            .last()
            .filter(|_| more)
            .map(|entry| entry.position().encode());
        let orders: Vec<_> = entries
            .iter()
            .map(|entry| (entry.plan_id, entry.order.purchase_order_id))
            .collect();
        let confirmed = api
            .terms
            .confirmations()
            .confirmed_dates(scope, &orders)
            .await?;
        let today = super::order_purchasing_http::today().to_string();
        let items = entries
            .into_iter()
            .map(|entry| {
                let expected_date = entry.order.requested_delivery.clone();
                let confirmed_date = entry
                    .order
                    .lines
                    .iter()
                    .map(|line| {
                        confirmed.get(&(entry.order.purchase_order_id, line.purchase_line_id))
                    })
                    .collect::<Option<Vec<_>>>()
                    .and_then(|dates| dates.into_iter().max().cloned());
                let overdue = confirmed_date
                    .as_ref()
                    .or(expected_date.as_ref())
                    .is_some_and(|due| due.as_str() < today.as_str());
                // No owner observes receipts per purchase line yet.
                let receipt_evidence = entry
                    .order
                    .lines
                    .iter()
                    .map(|line| ReceiptEvidence {
                        purchase_line_id: line.purchase_line_id,
                        state: "unknown",
                        received_pieces: None,
                        through_receipt_sequence: None,
                        projected_at: None,
                    })
                    .collect();
                Item {
                    entry,
                    expected_date,
                    confirmed_date,
                    overdue,
                    receipt_evidence,
                }
            })
            .collect();
        Ok(Json(Page { items, next_cursor }))
    })
    .await
}
