//! Open items and the tax-advisor export as Registry tools, read from both owners with the
//! caller's own credentials: what is overdue (customer invoices in Sales, supplier invoices in
//! Procurement), and the export runs of one month. Registry keeps no invoices; preparing an
//! export only reads, the person starts the run with the owner's export endpoint.
use super::super::owner::{Owner, Owners};
use axum::http::{HeaderValue, StatusCode};
use nabs_assistant_tools::{Column, ColumnType, Param, ParamType, Spec, Table, canonical};
use nabs_identity::Scope;
use serde_json::{Map, Value};
use time::{Date, Duration, Month};

pub(super) const OVERDUE: &str = "overdue_items";
pub(super) const EXPORT: &str = "invoice_export";
const SALES_READ: &str = "sales.invoice.read";
const SALES_EXPORT: &str = "sales.invoice.export";
const SUPPLIER_READ: &str = "procurement.supplier-invoice.read";
const SUPPLIER_EXPORT: &str = "procurement.supplier-invoice.export";
/// Supplier invoices due within this many days are due soon, as on Today.
const DUE_SOON_DAYS: i64 = 7;
/// Rows listed per side; a table holds at most 100.
const PER_SIDE: usize = 50;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

/// Whose invoices the caller may read, or export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::workspace) struct Sides {
    sales: bool,
    procurement: bool,
}

impl Sides {
    /// The sides the configured owners serve and the caller holds `permissions` for.
    pub(super) fn granted(
        owners: &Owners,
        may: impl Fn(&str) -> bool,
        export: bool,
    ) -> Option<Self> {
        let sales =
            owners.serves(Owner::Sales) && may(SALES_READ) && (!export || may(SALES_EXPORT));
        let procurement = owners.serves(Owner::Procurement)
            && may(SUPPLIER_READ)
            && (!export || may(SUPPLIER_EXPORT));
        (sales || procurement).then_some(Self { sales, procurement })
    }

    /// A permission the caller holds for this tool; each owner checks its own again.
    fn permission(self, export: bool) -> &'static str {
        match (self.sales, export) {
            (true, false) => SALES_READ,
            (true, true) => SALES_EXPORT,
            (false, false) => SUPPLIER_READ,
            (false, true) => SUPPLIER_EXPORT,
        }
    }
}

pub(super) fn overdue_spec(sides: Sides) -> Spec {
    Spec {
        name: OVERDUE.into(),
        description: "What is overdue (was ist überfällig, offene Posten): what customers owe us \
                      past its due date, and what we owe suppliers, overdue or due within \
                      7 days. Earliest due first, up to 50 of each."
            .into(),
        permission: sides.permission(false).into(),
        kind: "open_item".into(),
        parameters: Vec::new(),
        columns: vec![
            Column::new("kind", "Kind", ColumnType::Text),
            Column::new("invoice_number", "Invoice", ColumnType::Text),
            Column::new("partner", "Partner", ColumnType::Text),
            Column::new("open_amount", "Open amount", ColumnType::Money),
            Column::new("due_date", "Due date", ColumnType::Date),
            Column::new("days_overdue", "Days overdue", ColumnType::Number),
            Column::new("status", "Status", ColumnType::Text),
            Column::new("invoice_id", "Invoice ID", ColumnType::Id),
        ],
    }
}

pub(super) fn export_spec(sides: Sides) -> Spec {
    Spec {
        name: EXPORT.into(),
        description: "The export of customer and supplier invoices for the tax advisor \
                      (Export für den Steuerberater) for one month: whether it was exported, \
                      the download paths of the booking batch and the documents, or the path \
                      that starts it. Without a year, the latest such month up to today."
            .into(),
        permission: sides.permission(true).into(),
        kind: "invoice_export".into(),
        parameters: vec![
            Param::new("month", ParamType::Integer, "The month, 1 to 12")
                .required()
                .maximum(12),
            Param::new("year", ParamType::Integer, "The year, for example 2026").maximum(9999),
        ],
        columns: vec![
            Column::new("invoices", "Kind", ColumnType::Text),
            Column::new("from", "From", ColumnType::Date),
            Column::new("to", "To", ColumnType::Date),
            Column::new("status", "Status", ColumnType::Text),
            Column::new("exported_at", "Exported at", ColumnType::Date),
            Column::new("invoice_count", "Invoices", ColumnType::Number),
            Column::new("booking_batch", "Booking batch", ColumnType::Text),
            Column::new("archive", "Documents (ZIP)", ColumnType::Text),
            Column::new("start", "Start export", ColumnType::Text),
            Column::new("export_id", "Export ID", ColumnType::Id),
        ],
    }
}

pub(super) fn today() -> Date {
    nabs_company_day::today()
}

/// Overdue customer invoices, then supplier invoices overdue or due soon.
pub(super) async fn overdue(
    spec: &Spec,
    arguments: Map<String, Value>,
    sides: Sides,
    owners: &Owners,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Table, StatusCode> {
    let mut rows = Vec::new();
    let mut total = 0;
    if sides.sales {
        let path = "/v1/sales/invoices/open-items?overdue=true";
        let data = owners.get(Owner::Sales, path, scope, bearer).await?;
        total += open_items(data, "customer_invoice", &mut rows)?;
    }
    if sides.procurement {
        let until = today() + Duration::days(DUE_SOON_DAYS);
        let path = format!("/v1/procurement/supplier-invoices/open-items?due_until={until}");
        let data = owners.get(Owner::Procurement, &path, scope, bearer).await?;
        total += open_items(data, "supplier_invoice", &mut rows)?;
    }
    Ok(Table::new(spec, arguments, rows, total))
}

/// The first rows of one owner's open items; returns how many there are.
fn open_items(
    data: Option<Value>,
    kind: &str,
    rows: &mut Vec<Map<String, Value>>,
) -> Result<u64, StatusCode> {
    let data = data.ok_or(UNAVAILABLE)?;
    let items = data["items"].as_array().ok_or(UNAVAILABLE)?;
    for item in items.iter().take(PER_SIDE) {
        rows.push(open_item(item, kind).ok_or(UNAVAILABLE)?);
    }
    Ok(items.len() as u64)
}

fn open_item(item: &Value, kind: &str) -> Option<Map<String, Value>> {
    let id = canonical(item["invoice_id"].as_str()?)?;
    let amount = &item["open_amount"];
    amount["amount"].as_str()?;
    amount["currency"].as_str()?;
    let mut row = Map::from_iter([
        ("kind".into(), kind.into()),
        (
            "invoice_number".into(),
            item["document_number"].as_str()?.into(),
        ),
        ("partner".into(), item["partner_name"].as_str()?.into()),
        ("open_amount".into(), amount.clone()),
        (
            "days_overdue".into(),
            item["overdue_days"].as_u64().unwrap_or(0).into(),
        ),
        ("status".into(), item["status"].as_str()?.into()),
        // Only approved supplier invoices are open items.
        (
            "who_owes".into(),
            if kind == "supplier_invoice" {
                "we owe the supplier this money and still have to pay it; nothing to send"
            } else {
                "the customer owes it to us and has not paid yet"
            }
            .into(),
        ),
        ("invoice_id".into(), id.to_string().into()),
    ]);
    if let Some(due) = item["due_date"].as_str() {
        row.insert("due_date".into(), due.into());
    }
    Some(row)
}

/// The period of one month: in the given year, else the latest such month that has begun.
/// A month in progress ends today; a month in the future has no period.
pub(super) fn period(month: u8, year: Option<i32>, today: Date) -> Option<(Date, Date)> {
    let month = Month::try_from(month).ok()?;
    let year = year.unwrap_or(if month <= today.month() {
        today.year()
    } else {
        today.year() - 1
    });
    let from = Date::from_calendar_date(year, month, 1).ok()?;
    let last = Date::from_calendar_date(year, month, month.length(year)).ok()?;
    (from <= today).then_some((from, last.min(today)))
}

/// One row per side the caller may export: the newest run of exactly this period with its
/// downloads, or the path that starts one. The tool echoes the resolved year.
pub(super) async fn export(
    spec: &Spec,
    mut arguments: Map<String, Value>,
    sides: Sides,
    owners: &Owners,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Table, StatusCode> {
    let today = today();
    let month = arguments.get("month").and_then(Value::as_u64);
    let year = arguments
        .get("year")
        .and_then(Value::as_u64)
        .and_then(|year| i32::try_from(year).ok());
    let month = month
        .and_then(|month| u8::try_from(month).ok())
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let Some((from, to)) = period(month, year, today) else {
        return Ok(Table::new(spec, arguments, Vec::new(), 0));
    };
    arguments.insert("year".into(), from.year().into());
    let (from, to) = (from.to_string(), to.to_string());
    let mut rows = Vec::new();
    for (served, owner, invoices, base) in [
        (
            sides.sales,
            Owner::Sales,
            "customer_invoices",
            "/v1/sales/invoice-exports",
        ),
        (
            sides.procurement,
            Owner::Procurement,
            "supplier_invoices",
            "/v1/procurement/supplier-invoice-exports",
        ),
    ] {
        if !served {
            continue;
        }
        let data = owners
            .get(owner, &format!("{base}?limit=50"), scope, bearer)
            .await?
            .ok_or(UNAVAILABLE)?;
        let runs = data["items"].as_array().ok_or(UNAVAILABLE)?;
        rows.push(export_row(runs, invoices, base, &from, &to).ok_or(UNAVAILABLE)?);
    }
    let total = rows.len() as u64;
    Ok(Table::new(spec, arguments, rows, total))
}

/// The state of one side's export of the period, from its export log (newest first).
fn export_row(
    runs: &[Value],
    invoices: &str,
    base: &str,
    from: &str,
    to: &str,
) -> Option<Map<String, Value>> {
    let mut row = Map::from_iter([
        ("invoices".into(), invoices.into()),
        ("from".into(), from.into()),
        ("to".into(), to.into()),
    ]);
    let mut overlapping = false;
    for run in runs {
        let (run_from, run_to) = (run["from"].as_str()?, run["to"].as_str()?);
        if run_from == from && run_to == to {
            let id = canonical(run["id"].as_str()?)?;
            let exported_at: String = run["created_at"].as_str()?.chars().take(10).collect();
            row.extend([
                ("status".into(), "exported".into()),
                ("exported_at".into(), exported_at.into()),
                (
                    "invoice_count".into(),
                    run["invoice_count"].as_u64()?.into(),
                ),
                (
                    "booking_batch".into(),
                    format!("{base}/{id}/booking-batch").into(),
                ),
                ("archive".into(), format!("{base}/{id}/archive").into()),
                ("export_id".into(), id.to_string().into()),
            ]);
            return Some(row);
        }
        overlapping |= run_from <= to && run_to >= from;
    }
    let status = if overlapping {
        "partly_exported"
    } else {
        "not_exported"
    };
    row.extend([
        ("status".into(), status.into()),
        ("start".into(), base.into()),
    ]);
    Some(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn date(year: i32, month: u8, day: u8) -> Date {
        Date::from_calendar_date(year, Month::try_from(month).unwrap(), day).unwrap()
    }

    #[test]
    fn a_month_without_a_year_is_the_latest_that_has_begun() {
        let today = date(2026, 12, 19);
        assert_eq!(
            period(11, None, today),
            Some((date(2026, 11, 1), date(2026, 11, 30)))
        );
        // December is in progress: it ends today. January is last year's.
        assert_eq!(period(12, None, today), Some((date(2026, 12, 1), today)));
        let january = date(2027, 1, 5);
        assert_eq!(
            period(11, None, january),
            Some((date(2026, 11, 1), date(2026, 11, 30)))
        );
        assert_eq!(
            period(2, Some(2028), today),
            None,
            "a month in the future has nothing to export"
        );
        assert_eq!(
            period(2, Some(2024), today),
            Some((date(2024, 2, 1), date(2024, 2, 29)))
        );
        assert_eq!(period(13, None, today), None);
    }

    #[test]
    fn only_a_run_of_exactly_the_period_offers_downloads() {
        let base = "/v1/sales/invoice-exports";
        let id = "00000000-0000-4000-8000-000000000042";
        let runs = [
            json!({"id": "00000000-0000-4000-8000-000000000043", "from": "2026-11-15",
                   "to": "2026-12-10", "created_at": "2026-12-11T08:00:00Z", "invoice_count": 3}),
            json!({"id": id, "from": "2026-11-01", "to": "2026-11-30",
                   "created_at": "2026-12-02T09:30:00Z", "invoice_count": 14}),
        ];
        let row = export_row(&runs, "customer_invoices", base, "2026-11-01", "2026-11-30");
        assert_eq!(
            Value::Object(row.unwrap()),
            json!({"invoices": "customer_invoices", "from": "2026-11-01", "to": "2026-11-30",
                   "status": "exported", "exported_at": "2026-12-02", "invoice_count": 14,
                   "booking_batch": format!("{base}/{id}/booking-batch"),
                   "archive": format!("{base}/{id}/archive"), "export_id": id})
        );
        let row = export_row(
            &runs[..1],
            "customer_invoices",
            base,
            "2026-11-01",
            "2026-11-30",
        );
        assert_eq!(row.as_ref().unwrap()["status"], "partly_exported");
        assert_eq!(row.as_ref().unwrap()["start"], base);
        let row = export_row(&runs, "customer_invoices", base, "2026-10-01", "2026-10-31");
        assert_eq!(row.unwrap()["status"], "not_exported");
    }

    #[test]
    fn the_specs_are_valid() {
        let both = Sides {
            sales: true,
            procurement: true,
        };
        assert!(overdue_spec(both).valid());
        assert!(export_spec(both).valid());
        let buyer = Sides {
            sales: false,
            procurement: true,
        };
        assert_eq!(overdue_spec(buyer).permission, SUPPLIER_READ);
        assert_eq!(export_spec(buyer).permission, SUPPLIER_EXPORT);
    }
}
