//! Payables for the open-items view and the export of supplier invoices for the tax advisor.
//! Not Another Business System keeps no ledger (ROADMAP): an approved invoice is open until it is marked paid, and an
//! export is a logged run whose files are generated on demand from the stored invoices.
use super::{
    Api, LOOKUP_TIMEOUT, SAVE_TIMEOUT, actor_name, authorize, bounded, canonical_identity,
    order_purchasing_http::{id, today},
};
use crate::{
    Scope,
    supplier_invoices::{
        cents,
        einvoice::{DocumentKind, Invoice},
        exports::{Exported, Exports, Overlap, Run, Saved},
        money_text,
        store::{Record, Status, Store},
    },
};
use axum::{
    Extension, Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State, rejection::JsonRejection, rejection::QueryRejection,
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use jiff::civil::Date;
use mongodb::bson::DateTime;
use nabs_booking_batch::{
    AccountCase, Archive, Batch, Created, Date as BatchDate, Direction, Document, Settings,
    account_cases, category_key, document_path,
};
use nabs_owner_http::problem::Problem;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};
use tokio::time::Instant;
use uuid::Uuid;

const READ_PERMISSION: &str = "procurement.supplier-invoice.read";
const EXPORT_PERMISSION: &str = "procurement.supplier-invoice.export";
const MAX_OPEN: i64 = 500;
/// Most invoices one export holds; a longer period is split.
const MAX_EXPORTED: i64 = 300;
/// Largest sum of original files one export holds.
const MAX_ARCHIVE_BYTES: i64 = 100 * 1024 * 1024;
/// Reading every original of a large export takes longer than a lookup.
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(60);
const LABEL: &str = "Eingangsrechnungen";

#[derive(Clone)]
struct Exporting {
    invoices: Store,
    exports: Exports,
}

pub(super) fn routes(invoices: Store, exports: Exports) -> Router<Api> {
    Router::new()
        .route(
            "/v1/procurement/supplier-invoices/open-items",
            get(open_items),
        )
        .route(
            "/v1/procurement/supplier-invoice-exports",
            get(list).post(start).layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route(
            "/v1/procurement/supplier-invoice-exports/preview",
            get(preview),
        )
        .route(
            "/v1/procurement/supplier-invoice-exports/{id}/booking-batch",
            get(batch),
        )
        .route(
            "/v1/procurement/supplier-invoice-exports/{id}/archive",
            get(archive),
        )
        .layer(Extension(Exporting { invoices, exports }))
}

fn problem(status: StatusCode, detail: impl Into<String>) -> Response {
    Problem::new(status).with_detail(detail).into_response()
}

fn scope(api: &Api, headers: &HeaderMap, permission: &str) -> Result<Scope, StatusCode> {
    Ok(canonical_identity(authorize(&api.auth, headers, permission)?, headers)?.into())
}

/// Amounts as Sales shows them: `{"amount": "119.00", "currency": "EUR"}`.
#[derive(Clone, Serialize)]
struct Amount {
    amount: String,
    currency: String,
}

// --- open items ------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenQuery {
    #[serde(default)]
    overdue: bool,
    /// Only items due on or before this date (overdue ones included).
    due_until: Option<String>,
}

/// One payable, in the shape Sales uses for receivables so a view can merge both.
#[derive(Serialize)]
struct OpenItem {
    invoice_id: Uuid,
    direction: &'static str,
    document_number: String,
    partner_name: String,
    invoice_date: String,
    due_date: Option<String>,
    /// Days past the due date; 0 when not overdue.
    overdue_days: i32,
    /// Negative for a credit note.
    total: Amount,
    open_amount: Amount,
    /// `open` or `overdue`; an approved invoice is paid in full or not at all.
    status: &'static str,
    credit_note: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cash_discount_until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    purchase_order_number: Option<String>,
}

#[derive(Serialize)]
struct Total {
    currency: String,
    count: u64,
    open: Amount,
    overdue_count: u64,
    overdue: Amount,
}

#[derive(Serialize)]
struct OpenItems {
    as_of: String,
    items: Vec<OpenItem>,
    /// Per currency, over the listed items.
    totals: Vec<Total>,
    /// More items match than one answer lists; narrow with `due_until` or `overdue`.
    truncated: bool,
}

fn overdue_days(due: Option<&str>, today: Date) -> i32 {
    due.and_then(|due| due.parse::<Date>().ok())
        .and_then(|due| due.until(today).ok())
        .map_or(0, |span| span.get_days().max(0))
}

/// The amount due in cents, negative for a credit note.
fn signed_due(record: &Record) -> Option<i128> {
    let due = cents(&record.invoice.totals.due)?;
    Some(if record.invoice.kind == DocumentKind::CreditNote {
        -due.abs()
    } else {
        due
    })
}

fn open_item(record: &Record, today: Date) -> Option<OpenItem> {
    let invoice = &record.invoice;
    let days = overdue_days(invoice.due_date.as_deref(), today);
    let amount = |cents| Amount {
        amount: money_text(cents),
        currency: invoice.currency.clone(),
    };
    let gross = cents(&invoice.totals.gross)?;
    let credit_note = invoice.kind == DocumentKind::CreditNote;
    Some(OpenItem {
        invoice_id: record.id,
        direction: "payable",
        document_number: invoice.number.clone(),
        partner_name: invoice.seller.name.clone(),
        invoice_date: invoice.issue_date.clone(),
        due_date: invoice.due_date.clone(),
        overdue_days: days,
        total: amount(if credit_note { -gross.abs() } else { gross }),
        open_amount: amount(signed_due(record)?),
        status: if days > 0 { "overdue" } else { "open" },
        credit_note,
        cash_discount_until: invoice.cash_discount.as_ref().map(|d| d.until.clone()),
        purchase_order_number: record
            .check
            .purchase_order
            .as_ref()
            .map(|order| order.purchase_order_number.clone()),
    })
}

fn totals(records: &[Record], items: &[OpenItem]) -> Option<Vec<Total>> {
    let mut sums = BTreeMap::<String, (u64, i128, u64, i128)>::new();
    for (record, item) in records.iter().zip(items) {
        let due = signed_due(record)?;
        let sum = sums.entry(record.invoice.currency.clone()).or_default();
        sum.0 += 1;
        sum.1 += due;
        if item.overdue_days > 0 {
            sum.2 += 1;
            sum.3 += due;
        }
    }
    Some(
        sums.into_iter()
            .map(|(currency, (count, open, overdue_count, overdue))| Total {
                open: Amount {
                    amount: money_text(open),
                    currency: currency.clone(),
                },
                overdue: Amount {
                    amount: money_text(overdue),
                    currency: currency.clone(),
                },
                currency,
                count,
                overdue_count,
            })
            .collect(),
    )
}

/// Approved, unpaid supplier invoices, earliest due date first; those without one last.
async fn open_items(
    State(api): State<Api>,
    Extension(exporting): Extension<Exporting>,
    headers: HeaderMap,
    query: Result<Query<OpenQuery>, QueryRejection>,
) -> Result<Json<OpenItems>, StatusCode> {
    let scope = scope(&api, &headers, READ_PERMISSION)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let due_until = query
        .due_until
        .map(|text| {
            text.parse::<Date>()
                .map(|date| date.to_string())
                .map_err(|_| StatusCode::BAD_REQUEST)
        })
        .transpose()?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let today = today();
            let mut records = exporting
                .invoices
                .payable(
                    scope,
                    &today.to_string(),
                    query.overdue,
                    due_until.as_deref(),
                    MAX_OPEN,
                )
                .await?;
            let truncated = records.len() > MAX_OPEN as usize;
            records.truncate(MAX_OPEN as usize);
            // Invoices without a due date sort first in the store; show them last.
            records.sort_by_key(|record| record.invoice.due_date.is_none());
            let items = records
                .iter()
                .map(|record| open_item(record, today))
                .collect::<Option<Vec<_>>>()
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            Ok(Json(OpenItems {
                as_of: today.to_string(),
                totals: totals(&records, &items).ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
                items,
                truncated,
            }))
        },
    )
    .await
}

// --- exports ---------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartExport {
    command_id: Uuid,
    /// First invoice date of the period, `YYYY-MM-DD`.
    from: String,
    /// Last invoice date; the same calendar year as `from`, not in the future.
    to: String,
    #[serde(default)]
    settings: Settings,
    /// Required when an earlier export overlaps the period.
    overlap: Option<Overlap>,
}

#[derive(Serialize)]
struct RunView {
    id: Uuid,
    from: String,
    to: String,
    created_at: String,
    created_by: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_by_name: Option<String>,
    settings: Settings,
    #[serde(skip_serializing_if = "Option::is_none")]
    overlap: Option<Overlap>,
    earlier_exports: Vec<String>,
    documents: Vec<Exported>,
    invoice_count: usize,
    undecided: u64,
    not_in_eur: Vec<Exported>,
}

impl From<Run> for RunView {
    fn from(run: Run) -> Self {
        Self {
            id: run.id,
            from: run.from,
            to: run.to,
            created_at: run.created_at.try_to_rfc3339_string().unwrap_or_default(),
            created_by: run.created_by,
            created_by_name: run.created_by_name,
            settings: run.settings,
            overlap: run.overlap,
            earlier_exports: run.earlier_exports,
            invoice_count: run.documents.len(),
            documents: run.documents,
            undecided: run.undecided,
            not_in_eur: run.not_in_eur,
        }
    }
}

fn run_view(status: StatusCode, run: Run) -> Response {
    (status, Json(RunView::from(run))).into_response()
}

/// The period of an export: valid dates in one calendar year, `to` not after today.
fn period(from: &str, to: &str, today: Date) -> Option<(Date, Date)> {
    let (from, to) = (from.parse::<Date>().ok()?, to.parse::<Date>().ok()?);
    (from <= to && from.year() == to.year() && to <= today).then_some((from, to))
}

fn exported(record: &Record) -> Exported {
    Exported {
        invoice_id: record.id,
        document_number: record.invoice.number.clone(),
        partner_name: record.invoice.seller.name.clone(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewQuery {
    from: String,
    to: String,
}

/// What an export of a period would hold, so that a missing account shows before it.
#[derive(Serialize)]
struct Preview {
    document_count: usize,
    account_cases: Vec<AccountCase>,
}

fn bad_period() -> Response {
    problem(
        StatusCode::UNPROCESSABLE_ENTITY,
        "The period must be valid dates within one calendar year and must not end in the future",
    )
}

fn too_many() -> Response {
    problem(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
            "The period holds more than {MAX_EXPORTED} supplier invoices; export a shorter one"
        ),
    )
}

async fn preview(
    State(api): State<Api>,
    Extension(exporting): Extension<Exporting>,
    headers: HeaderMap,
    query: Result<Query<PreviewQuery>, QueryRejection>,
) -> Result<Response, StatusCode> {
    let scope = exporter(&api, &headers)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let Some((from, to)) = period(&query.from, &query.to, today()) else {
        return Ok(bad_period());
    };
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let mut records = exporting
                .invoices
                .dated_between(
                    scope,
                    (&from.to_string(), &to.to_string()),
                    &[Status::Approved, Status::Paid],
                    MAX_EXPORTED,
                )
                .await?;
            if records.len() > MAX_EXPORTED as usize {
                return Ok(too_many());
            }
            records.retain(|record| record.invoice.currency == "EUR");
            let documents = records
                .iter()
                .map(|record| document(&record.invoice))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Json(Preview {
                document_count: documents.len(),
                account_cases: account_cases(&documents),
            })
            .into_response())
        },
    )
    .await
}

/// Logs an export of the approved and paid supplier invoices dated in a period. Invoices still
/// waiting for a decision are counted, not exported. An earlier export of an overlapping
/// period is a conflict unless `overlap` says whether to skip or repeat what it holds.
async fn start(
    State(api): State<Api>,
    Extension(exporting): Extension<Exporting>,
    headers: HeaderMap,
    body: Result<Json<StartExport>, JsonRejection>,
) -> Result<Response, StatusCode> {
    scope(&api, &headers, READ_PERMISSION)?;
    let identity =
        canonical_identity(authorize(&api.auth, &headers, EXPORT_PERMISSION)?, &headers)?;
    let name = actor_name(&api.auth, &headers, EXPORT_PERMISSION)?;
    let scope: Scope = identity.into();
    let Json(input) = body.map_err(|_| StatusCode::BAD_REQUEST)?;
    if input.command_id.is_nil() || !input.settings.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let Some((from, to)) = period(&input.from, &input.to, today()) else {
        return Ok(bad_period());
    };
    bounded(
        &api.operations.clone(),
        Instant::now() + SAVE_TIMEOUT,
        async move {
            let Exporting { invoices, exports } = exporting;
            if let Some(old) = exports.get(scope, input.command_id).await? {
                return replay(identity.actor, old, &input);
            }
            let (from, to) = (from.to_string(), to.to_string());
            let earlier = exports.overlapping(scope, &from, &to).await?;
            if !earlier.is_empty() && input.overlap.is_none() {
                let runs: Vec<String> = earlier
                    .iter()
                    .map(|run| {
                        format!(
                            "{} to {} on {}{} (export {})",
                            run.from,
                            run.to,
                            run.created_at
                                .try_to_rfc3339_string()
                                .unwrap_or_default()
                                .chars()
                                .take(10)
                                .collect::<String>(),
                            run.created_by_name
                                .as_deref()
                                .map(|name| format!(" by {name}"))
                                .unwrap_or_default(),
                            run.id
                        )
                    })
                    .collect();
                return Ok(problem(
                    StatusCode::CONFLICT,
                    format!(
                        "Supplier invoices of this period were exported before: {}. Send overlap skip_exported to export only invoices not exported yet, or repeat to export all again",
                        runs.join("; ")
                    ),
                ));
            }
            let period = (from.as_str(), to.as_str());
            let mut records = invoices
                .dated_between(scope, period, &[Status::Approved, Status::Paid], MAX_EXPORTED)
                .await?;
            if records.len() > MAX_EXPORTED as usize {
                return Ok(too_many());
            }
            let undecided = invoices
                .count_dated_between(scope, period, &[Status::Matched, Status::Exception])
                .await?;
            if input.overlap == Some(Overlap::SkipExported) {
                let done: Vec<Uuid> = earlier
                    .iter()
                    .flat_map(|run| run.documents.iter().map(|d| d.invoice_id))
                    .collect();
                records.retain(|record| !done.contains(&record.id));
            }
            let (records, foreign): (Vec<_>, Vec<_>) = records
                .into_iter()
                .partition(|record| record.invoice.currency == "EUR");
            if records.is_empty() {
                return Ok(problem(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "There are no approved or paid supplier invoices in EUR to export in this period",
                ));
            }
            if records.iter().map(|r| r.file.size_bytes).sum::<i64>() > MAX_ARCHIVE_BYTES {
                return Ok(problem(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "The original files of this period exceed 100 MB; export a shorter one",
                ));
            }
            let run = Run {
                id: input.command_id,
                tenant_id: scope.tenant_id.to_string(),
                organization_id: scope.organization_id.to_string(),
                from,
                to,
                created_at: DateTime::now(),
                created_by: identity.actor,
                created_by_name: name,
                settings: input.settings.clone(),
                overlap: input.overlap,
                earlier_exports: earlier.iter().map(|run| run.id.to_string()).collect(),
                documents: records.iter().map(exported).collect(),
                undecided,
                not_in_eur: foreign.iter().map(exported).collect(),
            };
            match exports.save(scope, &run).await? {
                Saved::Created => Ok(run_view(StatusCode::CREATED, run)),
                Saved::Exists(old) => replay(identity.actor, *old, &input),
            }
        },
    )
    .await
}

/// The same command again by the same person answers the run it made.
fn replay(actor: Uuid, old: Run, input: &StartExport) -> Result<Response, StatusCode> {
    if old.created_by == actor
        && old.from == input.from
        && old.to == input.to
        && old.settings == input.settings
        && old.overlap == input.overlap
    {
        Ok(run_view(StatusCode::OK, old))
    } else {
        Err(StatusCode::CONFLICT)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    limit: Option<i64>,
}

#[derive(Serialize)]
struct Runs {
    items: Vec<RunView>,
}

fn exporter(api: &Api, headers: &HeaderMap) -> Result<Scope, StatusCode> {
    scope(api, headers, READ_PERMISSION)?;
    scope(api, headers, EXPORT_PERMISSION)
}

/// The export log, newest first.
async fn list(
    State(api): State<Api>,
    Extension(exporting): Extension<Exporting>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Runs>, StatusCode> {
    let scope = exporter(&api, &headers)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let limit = query.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let runs = exporting
                .exports
                .list(scope, mongodb::bson::Document::new(), limit)
                .await?;
            Ok(Json(Runs {
                items: runs.into_iter().map(RunView::from).collect(),
            }))
        },
    )
    .await
}

/// The run and its invoices, in the order the run lists them.
async fn load(
    exporting: &Exporting,
    scope: Scope,
    run: Uuid,
) -> Result<(Run, Vec<Record>), StatusCode> {
    let run = exporting
        .exports
        .get(scope, run)
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;
    let ids: Vec<Uuid> = run.documents.iter().map(|d| d.invoice_id).collect();
    let mut records = exporting.invoices.by_ids(scope, &ids).await?;
    if records.len() != ids.len() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    records.sort_by_key(|record| ids.iter().position(|id| *id == record.id));
    Ok((run, records))
}

fn batch_date(date: &str) -> Result<BatchDate, StatusCode> {
    BatchDate::parse(date).ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

/// One row per VAT breakdown with its gross amount, by rate or by the reason why there is no
/// VAT; one zero-rated row without a breakdown.
/// Some suppliers write the amounts of a credit note as negative ones: it is a credit either way.
fn document(invoice: &Invoice) -> Result<Document, StatusCode> {
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let credit_note = invoice.kind == DocumentKind::CreditNote;
    let total = cents(&invoice.totals.gross).ok_or(unavailable)?;
    let mut gross_by_rate = if invoice.vat.is_empty() {
        vec![("0".to_owned(), total)]
    } else {
        invoice
            .vat
            .iter()
            .map(|vat| {
                let percent = vat.percent.map_or_else(|| "0".into(), |p| p.to_string());
                let rate = category_key(&vat.category, &percent);
                let gross = cents(&vat.basis)
                    .zip(cents(&vat.amount))
                    .map(|(basis, amount)| basis + amount)
                    .ok_or(unavailable)?;
                Ok((rate, gross))
            })
            .collect::<Result<Vec<_>, StatusCode>>()?
    };
    if credit_note && total < 0 {
        for (_, gross) in &mut gross_by_rate {
            *gross = -*gross;
        }
    }
    Ok(Document {
        number: invoice.number.clone(),
        date: batch_date(&invoice.issue_date)?,
        due: invoice.due_date.as_deref().map(batch_date).transpose()?,
        partner: invoice.seller.name.clone(),
        credit_note,
        gross_by_rate,
    })
}

fn render(run: &Run, records: &[Record]) -> Result<(String, Vec<u8>), StatusCode> {
    let created = run
        .created_at
        .try_to_rfc3339_string()
        .ok()
        .and_then(|text| Created::parse(&text))
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let batch = Batch {
        direction: Direction::Incoming,
        created,
        exported_by: run.created_by_name.as_deref().unwrap_or_default(),
        from: batch_date(&run.from)?,
        to: batch_date(&run.to)?,
        label: LABEL,
        settings: &run.settings,
    };
    let documents = records
        .iter()
        .map(|record| document(&record.invoice))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((batch.file_name(LABEL), batch.render(&documents)))
}

fn download(media_type: &'static str, name: &str, bytes: Vec<u8>) -> Result<Response, StatusCode> {
    let mut response = (StatusCode::OK, bytes).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::try_from(format!("attachment; filename=\"{name}\""))
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
    );
    Ok(response)
}

/// The run's booking-batch CSV (Windows-1252).
async fn batch(
    State(api): State<Api>,
    Extension(exporting): Extension<Exporting>,
    headers: HeaderMap,
    Path(run): Path<String>,
) -> Result<Response, StatusCode> {
    let scope = exporter(&api, &headers)?;
    let run = id(&run)?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let (run, records) = load(&exporting, scope, run).await?;
            let (name, csv) = render(&run, &records)?;
            download("text/csv; charset=windows-1252", &name, csv)
        },
    )
    .await
}

/// A ZIP with the booking batch and each invoice's original file, unchanged, as
/// `documents/<invoice number>.<pdf|xml>`.
async fn archive(
    State(api): State<Api>,
    Extension(exporting): Extension<Exporting>,
    headers: HeaderMap,
    Path(run): Path<String>,
) -> Result<Response, StatusCode> {
    let scope = exporter(&api, &headers)?;
    let run = id(&run)?;
    bounded(
        &api.operations.clone(),
        Instant::now() + ARCHIVE_TIMEOUT,
        async move {
            let (run, records) = load(&exporting, scope, run).await?;
            let (name, csv) = render(&run, &records)?;
            let mut files = Vec::with_capacity(records.len());
            for record in &records {
                let bytes = exporting.invoices.original(scope, record.id).await?;
                let extension = if record.file.media_type == "application/pdf" {
                    "pdf"
                } else {
                    "xml"
                };
                files.push((document_path(&record.invoice.number, extension), bytes));
            }
            let zip = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
                let mut archive = Archive::default();
                archive.add(&name, &csv)?;
                for (path, bytes) in &files {
                    archive.add(path, bytes)?;
                }
                archive.finish()
            })
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let file = format!("{LABEL}_{}_{}.zip", run.from, run.to);
            download("application/zip", &file, zip)
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_and_overdue_days() {
        let today: Date = "2026-12-18".parse().unwrap();
        assert!(period("2026-11-01", "2026-11-30", today).is_some());
        assert!(period("2025-12-01", "2026-01-31", today).is_none());
        assert!(period("2026-12-01", "2026-12-19", today).is_none());
        assert_eq!(overdue_days(Some("2026-12-08"), today), 10);
        assert_eq!(overdue_days(Some("2026-12-20"), today), 0);
        assert_eq!(overdue_days(None, today), 0);
    }

    #[test]
    fn a_credit_note_is_a_credit_whichever_sign_its_amounts_have() {
        let xml = crate::supplier_invoices::einvoice::tests::cii_invoice(
            "R-1",
            &[("NM-SENSOR", "10", "10.00")],
        );
        let mut invoice = crate::supplier_invoices::einvoice::parse(xml.as_bytes()).unwrap();
        let exported = |invoice: &Invoice| {
            let document = document(invoice).unwrap();
            (document.credit_note, document.gross_by_rate)
        };
        let row = |rate: &str, cents: i128| vec![(rate.to_owned(), cents)];
        assert_eq!(exported(&invoice), (false, row("19", 11900)));
        invoice.kind = DocumentKind::CreditNote;
        assert_eq!(exported(&invoice), (true, row("19", 11900)));

        invoice.vat[0].basis = "-100".parse().unwrap();
        invoice.vat[0].amount = "-19".parse().unwrap();
        invoice.totals.gross = "-119".parse().unwrap();
        assert_eq!(exported(&invoice), (true, row("19", 11900)));
        invoice.kind = DocumentKind::Invoice;
        assert_eq!(exported(&invoice), (false, row("19", -11900)));

        // Without a VAT breakdown the sign counts the same.
        invoice.vat.clear();
        assert_eq!(exported(&invoice), (false, row("0", -11900)));
        invoice.kind = DocumentKind::CreditNote;
        assert_eq!(exported(&invoice), (true, row("0", 11900)));
    }
}
