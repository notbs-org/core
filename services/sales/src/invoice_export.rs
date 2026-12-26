//! Receivables for the open-items view and the export of customer invoices for the tax
//! advisor. The system keeps no ledger (ROADMAP): open items are read from the invoices and their
//! recorded payments, and an export is a logged run whose files are generated on demand.
use crate::{
    Sales, command_rejection,
    domain::{
        invoice::{Invoice, Tax},
        parse_date,
        payment::{Item, Status},
    },
    invoice::VIEW,
    named_scope, scope, storage,
    store::{
        invoice::SavedInvoice,
        invoice_export::{ExportRun, Exported, Overlap, Saved},
        issued::Paper,
    },
};
use axum::{
    Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use nabs_booking_batch::{
    AccountCase, Archive, Batch, Created, DISCOUNT, Date as BatchDate, Direction, Document,
    PROGRESS, Settings, account_cases, document_path, rate_key,
};
use nabs_identity::{NamedScope, Scope};
use nabs_owner_http::problem::Problem;
use nabs_values::{Currency, Money};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use time::{Date, UtcOffset};
use uuid::Uuid;

pub(crate) const EXPORT: &str = "sales.invoice.export";
/// Most open items one answer lists.
const MAX_OPEN: usize = 500;
/// Most invoices one export holds; a longer period is split.
const MAX_EXPORTED: usize = 1000;
const LABEL: &str = "Ausgangsrechnungen";

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route("/v1/sales/invoices/open-items", get(open_items))
        .route("/v1/sales/invoice-exports", get(exports).post(start))
        .route("/v1/sales/invoice-exports/preview", get(preview))
        .route("/v1/sales/invoice-exports/{id}", get(export))
        .route("/v1/sales/invoice-exports/{id}/booking-batch", get(batch))
        .route("/v1/sales/invoice-exports/{id}/archive", get(archive))
}

fn problem(status: StatusCode, detail: impl Into<String>) -> Response {
    Problem::new(status).with_detail(detail).into_response()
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

/// One receivable, in the shape Procurement uses for payables so a view can merge both.
#[derive(Serialize)]
struct OpenItem {
    invoice_id: Uuid,
    direction: &'static str,
    document_number: String,
    partner_name: String,
    invoice_date: String,
    due_date: String,
    /// Days past the due date; 0 when not overdue.
    overdue_days: i64,
    total: Money,
    open_amount: Money,
    status: Status,
    order_id: Uuid,
    order_number: String,
}

#[derive(Serialize)]
struct Total {
    currency: Currency,
    count: u64,
    open: Money,
    overdue_count: u64,
    overdue: Money,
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

fn overdue_days(due: &str, today: Date) -> i64 {
    parse_date(due).map_or(0, |due| (today - due).whole_days().max(0))
}

fn open_item(item: Item, today: Date) -> OpenItem {
    OpenItem {
        invoice_id: item.invoice_id,
        direction: "receivable",
        overdue_days: if item.status == Status::Overdue {
            overdue_days(&item.due_date, today)
        } else {
            0
        },
        document_number: item.invoice_number,
        partner_name: item.customer,
        invoice_date: item.issued_at.chars().take(10).collect(),
        due_date: item.due_date,
        total: item.total,
        open_amount: item.remaining,
        status: item.status,
        order_id: item.order_id,
        order_number: item.order_number,
    }
}

fn totals(items: &[OpenItem]) -> Option<Vec<Total>> {
    let mut totals = BTreeMap::<Currency, Total>::new();
    for item in items {
        let currency = item.open_amount.currency();
        let total = match totals.get_mut(&currency) {
            Some(total) => total,
            None => totals.entry(currency).or_insert(Total {
                currency,
                count: 0,
                open: Money::zero(currency).ok()?,
                overdue_count: 0,
                overdue: Money::zero(currency).ok()?,
            }),
        };
        total.count += 1;
        total.open = total.open.checked_add(&item.open_amount).ok()?;
        if item.status == Status::Overdue {
            total.overdue_count += 1;
            total.overdue = total.overdue.checked_add(&item.open_amount).ok()?;
        }
    }
    Some(totals.into_values().collect())
}

/// Customer invoices with a balance, earliest due date first.
async fn open_items(
    State(app): State<Sales>,
    headers: HeaderMap,
    query: Result<Query<OpenQuery>, QueryRejection>,
) -> Result<Json<OpenItems>, StatusCode> {
    let caller = scope(&app.auth, &headers, VIEW)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let due_until = query
        .due_until
        .as_deref()
        .map(|text| parse_date(text).ok_or(StatusCode::BAD_REQUEST))
        .transpose()?;
    let today = app
        .orders
        .company_now(caller)
        .await
        .map_err(storage)?
        .date();
    let mut saved = app
        .orders
        .open_invoices(caller, today, query.overdue, due_until, MAX_OPEN)
        .await
        .map_err(storage)?;
    let truncated = saved.len() > MAX_OPEN;
    saved.truncate(MAX_OPEN);
    let items: Vec<OpenItem> = saved
        .iter()
        .map(|invoice| open_item(invoice.item(today), today))
        .collect();
    Ok(Json(OpenItems {
        as_of: today.to_string(),
        totals: totals(&items).ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        items,
        truncated,
    }))
}

// --- exports ---------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartExport {
    command_id: Uuid,
    /// First invoice date of the period, `YYYY-MM-DD`.
    from: String,
    /// Last invoice date of the period; the same calendar year as `from`, not in the future.
    to: String,
    #[serde(default)]
    settings: Settings,
    /// Required when an earlier export overlaps the period.
    overlap: Option<Overlap>,
}

#[derive(Serialize)]
struct RunView {
    #[serde(flatten)]
    run: ExportRun,
    invoice_count: usize,
}

fn run_view(status: StatusCode, run: ExportRun) -> Response {
    let view = RunView {
        invoice_count: run.papers(),
        run,
    };
    (status, Json(view)).into_response()
}

/// Both export permissions: the export shows every invoice it holds.
fn exporter(app: &Sales, headers: &HeaderMap) -> Result<NamedScope, StatusCode> {
    scope(&app.auth, headers, VIEW)?;
    named_scope(&app.auth, headers, EXPORT)
}

/// The period of an export: valid dates in one calendar year, `to` not after today.
fn period(from: &str, to: &str, today: Date) -> Option<(Date, Date)> {
    let (from, to) = (parse_date(from)?, parse_date(to)?);
    (from <= to && from.year() == to.year() && to <= today).then_some((from, to))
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
        format!("The period holds more than {MAX_EXPORTED} invoices; export a shorter one"),
    )
}

async fn preview(
    State(app): State<Sales>,
    headers: HeaderMap,
    query: Result<Query<PreviewQuery>, QueryRejection>,
) -> Result<Response, StatusCode> {
    let NamedScope { scope: caller, .. } = exporter(&app, &headers)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let now = app.orders.company_now(caller).await.map_err(storage)?;
    let Some((from, to)) = period(&query.from, &query.to, now.date()) else {
        return Ok(bad_period());
    };
    let invoices = app
        .orders
        .issued_between(caller, (from, to), MAX_EXPORTED)
        .await
        .map_err(storage)?;
    if invoices.len() > MAX_EXPORTED {
        return Ok(too_many());
    }
    let exported = exported(&invoices, &from.to_string(), &format!("{to}~"));
    let invoices = invoices
        .into_iter()
        .map(|saved| (saved.invoice.id, saved))
        .collect();
    let listed = listed(&exported, &invoices)?;
    let documents = documents(&listed)?;
    Ok(Json(Preview {
        document_count: listed.iter().filter(|own| own.papers.is_some()).count(),
        account_cases: account_cases(&documents),
    })
    .into_response())
}

/// Logs an export of the customer invoices issued in a period. The files are read from the
/// run afterwards. An earlier export of an overlapping period is a conflict unless `overlap`
/// says whether to skip or repeat what it holds.
async fn start(
    State(app): State<Sales>,
    headers: HeaderMap,
    body: Result<Json<StartExport>, JsonRejection>,
) -> Result<Response, StatusCode> {
    let NamedScope {
        scope: caller,
        actor_name,
    } = exporter(&app, &headers)?;
    let Json(input) = body.map_err(command_rejection)?;
    let now = app.orders.company_now(caller).await.map_err(storage)?;
    if input.command_id.is_nil() || !input.settings.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let Some((from, to)) = period(&input.from, &input.to, now.date()) else {
        return Ok(bad_period());
    };
    if let Some(old) = app
        .orders
        .export(caller, input.command_id)
        .await
        .map_err(storage)?
    {
        return replay(caller, old, &input);
    }
    let (from_text, to_text) = (from.to_string(), to.to_string());
    let earlier = app
        .orders
        .overlapping_exports(caller, &from_text, &to_text)
        .await
        .map_err(storage)?;
    if !earlier.is_empty() && input.overlap.is_none() {
        let runs: Vec<String> = earlier
            .iter()
            .map(|run| {
                format!(
                    "{} to {} on {}{} (export {})",
                    run.from,
                    run.to,
                    run.created_at.chars().take(10).collect::<String>(),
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
                "Customer invoices of this period were exported before: {}. Send overlap skip_exported to export only invoices not exported yet, or repeat to export all again",
                runs.join("; ")
            ),
        ));
    }
    let invoices = app
        .orders
        .issued_between(caller, (from, to), MAX_EXPORTED)
        .await
        .map_err(storage)?;
    if invoices.len() > MAX_EXPORTED {
        return Ok(too_many());
    }
    let mut documents = exported(&invoices, &from_text, &format!("{to_text}~"));
    if input.overlap == Some(Overlap::SkipExported) {
        documents.retain(|document| {
            let mut runs = earlier.iter();
            !runs.any(|run| run.documents.contains(document))
        });
    }
    if documents.is_empty() {
        return Ok(problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "There are no customer invoices to export in this period",
        ));
    }
    let run = ExportRun {
        id: input.command_id,
        from: from_text,
        to: to_text,
        created_at: crate::store::after_timestamp(now.to_offset(UtcOffset::UTC))
            .map_err(storage)?,
        created_by: caller.actor,
        created_by_name: actor_name,
        settings: input.settings,
        overlap: input.overlap,
        earlier_exports: earlier.iter().map(|run| run.id.to_string()).collect(),
        documents,
    };
    match app
        .orders
        .save_export(caller, &run)
        .await
        .map_err(storage)?
    {
        Saved::Created => Ok(run_view(StatusCode::CREATED, run)),
        Saved::Exists(old) => {
            let request = StartExport {
                settings: run.settings,
                ..input
            };
            replay(caller, *old, &request)
        }
    }
}

/// The documents of a period: invoices issued in it, then credit notes and cancellations on
/// their own date, and the cash discounts on the day their payment was recorded.
fn exported(invoices: &[SavedInvoice], from: &str, until: &str) -> Vec<Exported> {
    let within = |at: &str| at >= from && at < until;
    let document = |saved: &SavedInvoice, number: &str| Exported {
        invoice_id: saved.invoice.id,
        document_number: number.to_owned(),
        cancellation: false,
        credit_id: None,
        cash_discount_payment_id: None,
        reversed: false,
    };
    let mut documents: Vec<Exported> = invoices
        .iter()
        .filter(|saved| within(&saved.invoice.issued_at))
        .map(|saved| document(saved, &saved.invoice.invoice_number))
        .collect();
    for saved in invoices {
        let credits = saved.credits.iter().map(|own| &own.entry);
        for own in credits.filter(|own| within(&own.issued_at)) {
            documents.push(Exported {
                credit_id: Some(own.id),
                ..document(saved, &own.credit_number)
            });
        }
        if let Some(own) = &saved.cancellation
            && within(&own.cancelled_at)
        {
            documents.push(Exported {
                cancellation: true,
                ..document(saved, &own.cancellation_number)
            });
        }
        let taken_back = saved.reversed_payments.iter().map(|own| &own.entry);
        let recorded = saved.payments.iter().map(|own| &own.entry);
        let granted = recorded
            .chain(taken_back)
            .map(|own| (own, &own.recorded_at, false));
        let undone = saved.reversed_payments.iter();
        let undone = undone.map(|own| (&own.entry, &own.reversed_at, true));
        for (own, at, reversed) in granted.chain(undone) {
            if own.cash_discount.is_some() && within(at) {
                documents.push(Exported {
                    cash_discount_payment_id: Some(own.payment.command_id),
                    reversed,
                    ..document(saved, &saved.invoice.invoice_number)
                });
            }
        }
    }
    documents
}

/// The same command again by the same person answers the run it made.
fn replay(caller: Scope, old: ExportRun, input: &StartExport) -> Result<Response, StatusCode> {
    if old.created_by == caller.actor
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
    limit: Option<u8>,
}

#[derive(Serialize)]
struct Runs {
    items: Vec<RunView>,
}

/// The export log, newest first.
async fn exports(
    State(app): State<Sales>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Runs>, StatusCode> {
    let NamedScope { scope: caller, .. } = exporter(&app, &headers)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let limit = query.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let runs = app
        .orders
        .exports_page(caller, i64::from(limit))
        .await
        .map_err(storage)?;
    Ok(Json(Runs {
        items: runs
            .into_iter()
            .map(|run| RunView {
                invoice_count: run.papers(),
                run,
            })
            .collect(),
    }))
}

async fn run(app: &Sales, headers: &HeaderMap, id: Uuid) -> Result<(Scope, ExportRun), StatusCode> {
    let NamedScope { scope: caller, .. } = exporter(app, headers)?;
    let run = app
        .orders
        .export(caller, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok((caller, run))
}

async fn export(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Response, StatusCode> {
    let (_, run) = run(&app, &headers, id).await?;
    Ok(run_view(StatusCode::OK, run))
}

/// The invoices the run's documents belong to, by ID.
async fn invoices(
    app: &Sales,
    caller: Scope,
    run: &ExportRun,
) -> Result<HashMap<Uuid, SavedInvoice>, StatusCode> {
    let ids: Vec<Uuid> = run.documents.iter().map(|d| d.invoice_id).collect();
    let found = app
        .orders
        .invoices_by_id(caller, &ids)
        .await
        .map_err(storage)?;
    Ok(found
        .into_iter()
        .map(|saved| (saved.invoice.id, saved))
        .collect())
}

/// One document of a run as the batch and the archive need it.
struct Listed<'a> {
    number: &'a str,
    at: &'a str,
    due: Option<&'a str>,
    customer: &'a str,
    credit_note: bool,
    /// Amounts with VAT by the key of their account.
    amounts: Vec<(String, i128)>,
    /// The PDF and the electronic invoice; a cash discount has none of its own.
    papers: Option<(Paper<'a>, Paper<'a>)>,
}

/// The documents in their order.
fn listed<'a>(
    documents: &[Exported],
    invoices: &'a HashMap<Uuid, SavedInvoice>,
) -> Result<Vec<Listed<'a>>, StatusCode> {
    documents
        .iter()
        .map(|document| {
            let saved = invoices.get(&document.invoice_id)?;
            let invoice = &saved.invoice;
            let issued = Listed {
                number: &invoice.invoice_number,
                at: &invoice.issued_at,
                due: Some(&invoice.due_date),
                customer: invoice.customer.name(),
                credit_note: false,
                amounts: billed(invoice),
                papers: Some((Paper::Invoice(invoice), Paper::EInvoice(invoice))),
            };
            if let Some(id) = document.cash_discount_payment_id {
                let mut undone = saved.reversed_payments.iter();
                let undone = undone.find(|own| own.entry.payment.command_id == id);
                let mut payments = saved.payments.iter().map(|own| &own.entry);
                let payment = undone
                    .map(|own| &own.entry)
                    .or_else(|| payments.find(|own| own.payment.command_id == id))?;
                return Some(Listed {
                    at: match undone {
                        Some(own) if document.reversed => &own.reversed_at,
                        _ => &payment.recorded_at,
                    },
                    due: None,
                    credit_note: !document.reversed,
                    amounts: keyed(DISCOUNT, &payment.cash_discount.as_ref()?.taxes).collect(),
                    papers: None,
                    ..issued
                });
            }
            if let Some(id) = document.credit_id {
                let mut credits = saved.credits.iter().map(|own| &own.entry);
                let own = credits.find(|own| own.id == id)?;
                return Some(Listed {
                    number: &own.credit_number,
                    at: &own.issued_at,
                    due: None,
                    credit_note: true,
                    amounts: keyed(advance(invoice), &own.amounts.taxes).collect(),
                    papers: Some((Paper::Credit(invoice, own), Paper::ECredit(invoice, own))),
                    ..issued
                });
            }
            if document.cancellation {
                let own = saved.cancellation.as_ref()?;
                return Some(Listed {
                    number: &own.cancellation_number,
                    at: &own.cancelled_at,
                    due: None,
                    credit_note: true,
                    papers: Some((
                        Paper::Cancellation(invoice, own),
                        Paper::ECancellation(invoice, own),
                    )),
                    ..issued
                });
            }
            Some(issued)
        })
        .collect::<Option<_>>()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

fn batch_date(date: &str) -> Result<BatchDate, StatusCode> {
    BatchDate::parse(date).ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

/// The account key of a tax: its rate, or the reason it is free of VAT.
fn tax_key(tax: &Tax) -> String {
    let rate = || rate_key(&tax.percent.to_string());
    tax.tax_case.key().map_or_else(rate, str::to_owned)
}

/// The amounts with VAT of taxes, their keys with this prefix.
fn keyed<'a>(prefix: &'a str, taxes: &'a [Tax]) -> impl Iterator<Item = (String, i128)> + 'a {
    let key = move |tax| format!("{prefix}{}", tax_key(tax));
    taxes.iter().map(move |tax| (key(tax), tax.total()))
}

/// What is billed in advance is no revenue yet.
fn advance(invoice: &Invoice) -> &'static str {
    if invoice.progress.is_some() {
        PROGRESS
    } else {
        ""
    }
}

/// An invoice in full, and against it what it deducts of progress invoices.
fn billed(invoice: &Invoice) -> Vec<(String, i128)> {
    let mut amounts: Vec<_> = keyed(advance(invoice), &invoice.taxes).collect();
    let mut advances = BTreeMap::new();
    for tax in invoice.deductions.iter().flat_map(|own| &own.taxes) {
        for (key, cents) in keyed("", std::slice::from_ref(tax)) {
            if let Some(own) = amounts.iter_mut().find(|own| own.0 == key) {
                own.1 += cents;
            }
            *advances.entry(format!("{PROGRESS}{key}")).or_insert(0) -= cents;
        }
    }
    amounts.extend(advances);
    amounts
}

fn documents(listed: &[Listed<'_>]) -> Result<Vec<Document>, StatusCode> {
    listed
        .iter()
        .map(|own| {
            Ok(Document {
                number: own.number.to_owned(),
                date: batch_date(own.at)?,
                due: own.due.map(batch_date).transpose()?,
                partner: own.customer.to_owned(),
                credit_note: own.credit_note,
                gross_by_rate: own.amounts.clone(),
            })
        })
        .collect()
}

/// The booking batch and its file name.
fn render(run: &ExportRun, listed: &[Listed<'_>]) -> Result<(String, Vec<u8>), StatusCode> {
    let batch = Batch {
        direction: Direction::Outgoing,
        created: Created::parse(&run.created_at).ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        exported_by: run.created_by_name.as_deref().unwrap_or_default(),
        from: batch_date(&run.from)?,
        to: batch_date(&run.to)?,
        label: LABEL,
        settings: &run.settings,
    };
    Ok((batch.file_name(LABEL), batch.render(&documents(listed)?)))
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
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Response, StatusCode> {
    let (caller, run) = run(&app, &headers, id).await?;
    let invoices = invoices(&app, caller, &run).await?;
    let (name, csv) = render(&run, &listed(&run.documents, &invoices)?)?;
    download("text/csv; charset=windows-1252", &name, csv)
}

/// Names the documents of the archive without an electronic invoice, one number per line.
const WITHOUT_E_INVOICE: &str = "Ohne_E-Rechnung.txt";

/// A ZIP with the booking batch and, per invoice, `documents/<number>.pdf` and, when there is
/// one, `documents/<number>.xml` (EN 16931).
async fn archive(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Response, StatusCode> {
    let (caller, run) = run(&app, &headers, id).await?;
    let invoices = invoices(&app, caller, &run).await?;
    let listed = listed(&run.documents, &invoices)?;
    let (name, csv) = render(&run, &listed)?;
    let mut files = vec![(name, csv)];
    let mut without = String::new();
    for own in listed {
        let number = own.number;
        let Some((pdf, xml)) = own.papers else {
            continue;
        };
        for (paper, extension) in [(pdf, "pdf"), (xml, "xml")] {
            if let Some(bytes) = app.orders.paper(caller, paper).await.map_err(storage)? {
                files.push((document_path(number, extension), bytes));
            } else if extension == "xml" {
                without.push_str(&format!("{number}\r\n"));
            }
        }
    }
    if !without.is_empty() {
        files.push((WITHOUT_E_INVOICE.to_owned(), without.into_bytes()));
    }
    let bytes = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        let mut archive = Archive::default();
        for (name, bytes) in files {
            archive.add(&name, &bytes)?;
        }
        archive.finish()
    })
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let file = format!("{LABEL}_{}_{}.zip", run.from, run.to);
    download("application/zip", &file, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_stay_in_one_year_and_not_in_the_future() {
        let today = parse_date("2026-12-18").unwrap();
        assert!(period("2026-11-01", "2026-11-30", today).is_some());
        assert!(period("2026-11-30", "2026-11-01", today).is_none());
        assert!(period("2025-12-01", "2026-01-31", today).is_none());
        assert!(period("2026-12-01", "2026-12-19", today).is_none());
        assert_eq!(overdue_days("2026-12-08", today), 10);
        assert_eq!(overdue_days("2026-12-28", today), 0);
    }
}
