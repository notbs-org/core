//! The assistant's typed read tools over purchase orders (which ordered articles are still to
//! come and when) and supplier invoices (open for payment, or waiting to be checked). Registry
//! discovers them at `GET /v1/assistant/tools`; they run with the caller's own credentials and
//! permission.
use super::{
    Api, LOOKUP_TIMEOUT, READ_PURCHASE_PERMISSION, bounded, order_purchasing_http::today,
    purchase_identity,
};
use crate::{
    order_purchasing::store::{OpenLine, SupplierDeliveries},
    supplier_invoices::{
        cents,
        einvoice::DocumentKind,
        money_text,
        store::{Record, Status, Store as SupplierInvoices},
    },
};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use jiff::{ToSpan, civil::Date};
use nabs_assistant_tools::{
    CATALOG_PATH, Catalog, Column, ColumnType, Param, ParamType, Spec, Table, money, quantity,
};
use nabs_identity::Denial;
use procurement::values::count_unit;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

const WHEN: [&str; 5] = ["overdue", "today", "tomorrow", "this_week", "next_week"];

fn open_po_lines() -> Spec {
    Spec {
        name: "open_po_lines".into(),
        description: "What arrives when from suppliers (offene Bestellpositionen, Wareneingang). \
                      Ordered articles that have not arrived yet, by the date they are due \
                      (the supplier's confirmed date, else the expected date): what arrives \
                      when, and when a given article comes. Filter by words of the SKU or name, \
                      by SKUs and by a period."
            .into(),
        permission: READ_PURCHASE_PERMISSION.into(),
        kind: "purchase_line".into(),
        parameters: vec![
            Param::new("text", ParamType::Text, "Words or the SKU of the article"),
            Param::new("skus", ParamType::Texts, "Only these SKUs").maximum(50),
            Param::new(
                "when",
                ParamType::Choice,
                "Only lines due in this period; weeks run Monday to Sunday",
            )
            .choices(&WHEN),
            Param::new(
                "from",
                ParamType::Text,
                "Due on or after this date, YYYY-MM-DD",
            )
            .maximum(10),
            Param::new(
                "until",
                ParamType::Text,
                "Due on or before this date, YYYY-MM-DD",
            )
            .maximum(10),
            Param::new(
                "limit",
                ParamType::Integer,
                "At most this many rows (default 25)",
            )
            .maximum(100),
        ],
        columns: vec![
            Column::new("due_date", "Due", ColumnType::Date),
            Column::new("date_basis", "Date basis", ColumnType::Text),
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("name", "Name", ColumnType::Text),
            Column::new("open_quantity", "Still to come", ColumnType::Quantity),
            Column::new("supplier", "Supplier", ColumnType::Text),
            Column::new("purchase_order_number", "Purchase order", ColumnType::Text),
            Column::new("purchase_order_id", "Purchase order ID", ColumnType::Id),
        ],
    }
}

const READ_INVOICE_PERMISSION: &str = "procurement.supplier-invoice.read";
/// Supplier invoices one answer lists at most.
const MAX_INVOICES: i64 = 50;

/// Approved supplier invoices not yet paid, or those waiting to be checked.
fn supplier_invoices(name: &str, description: &str, date: Column, amount: Column) -> Spec {
    Spec {
        name: name.into(),
        description: description.into(),
        permission: READ_INVOICE_PERMISSION.into(),
        kind: "supplier_invoice".into(),
        parameters: Vec::new(),
        columns: vec![
            Column::new("invoice_number", "Invoice", ColumnType::Text),
            Column::new("supplier", "Supplier", ColumnType::Text),
            date,
            amount,
            Column::new("status", "Status", ColumnType::Text),
            Column::new("purchase_order_number", "Purchase order", ColumnType::Text),
            Column::new("invoice_id", "Invoice ID", ColumnType::Id),
        ],
    }
}

fn supplier_reliability() -> Spec {
    Spec {
        name: "supplier_reliability".into(),
        description: "How reliably every supplier delivers (Liefertreue, zuverlässig, \
                      unzuverlässig, pünktlich): completely received purchase orders, those of \
                      them on time by their due date, open ones overdue now, and the share of late \
                      and overdue ones. Highest share first; a share of one or two orders says \
                      little."
            .into(),
        permission: READ_PURCHASE_PERMISSION.into(),
        kind: "supplier".into(),
        parameters: Vec::new(),
        columns: vec![
            Column::new("supplier", "Supplier", ColumnType::Text),
            Column::new("code", "Code", ColumnType::Text),
            Column::new("delivered", "Received orders", ColumnType::Number),
            Column::new("on_time", "On time", ColumnType::Number),
            Column::new("overdue", "Overdue now", ColumnType::Number),
            Column::new(
                "late_percent",
                "Late or overdue in percent",
                ColumnType::Number,
            ),
        ],
    }
}

fn open_supplier_invoices() -> Spec {
    supplier_invoices(
        "open_supplier_invoices",
        "Open supplier invoices (offene Lieferantenrechnungen, Eingangsrechnungen): approved \
         for payment and not yet paid, status open or overdue. Earliest due first, up to 50.",
        Column::new("due_date", "Due date", ColumnType::Date),
        Column::new("open_amount", "Open amount", ColumnType::Money),
    )
}

fn supplier_invoices_to_check() -> Spec {
    supplier_invoices(
        "supplier_invoices_to_check",
        "Supplier invoices to check (zu prüfende Lieferantenrechnungen): received and checked \
         against the purchase order, waiting for approval (matched) or for a decision on \
         deviations (exception). Oldest received first, up to 50.",
        Column::new("invoice_date", "Invoice date", ColumnType::Date),
        Column::new("total", "Invoice total", ColumnType::Money),
    )
}

/// One supplier invoice by its number, in any state: due, discount and whether it is paid.
fn supplier_invoice_by_number() -> Spec {
    Spec {
        name: "supplier_invoice_by_number".into(),
        description: "One supplier invoice (Lieferantenrechnung, Eingangsrechnung) by the \
                      supplier's invoice number, in any state; for every question about one \
                      invoice: total, due date, cash discount (Skonto), payment, how it differs \
                      from the purchase order (Abweichung: article, price, quantity) and why it \
                      was approved or disputed (Beanstandung). Two suppliers may use the same \
                      number."
            .into(),
        permission: READ_INVOICE_PERMISSION.into(),
        kind: "supplier_invoice".into(),
        parameters: vec![
            Param::new("number", ParamType::Text, "The whole invoice number")
                .maximum(100)
                .required(),
        ],
        columns: vec![
            Column::new("invoice_number", "Invoice", ColumnType::Text),
            Column::new("supplier", "Supplier", ColumnType::Text),
            Column::new("status", "Status", ColumnType::Text),
            Column::new("invoice_date", "Invoice date", ColumnType::Date),
            Column::new("total", "Invoice total", ColumnType::Money),
            Column::new("due_date", "Due date", ColumnType::Date),
            Column::new("discount_percent", "Cash discount %", ColumnType::Text),
            Column::new("discount_until", "Cash discount until", ColumnType::Date),
            Column::new("paid_on", "Paid on", ColumnType::Date),
            Column::new("purchase_order_number", "Purchase order", ColumnType::Text),
            Column::new("deviations", "Differs from the order", ColumnType::Text),
            Column::new("net_difference", "Net difference", ColumnType::Money),
            Column::new(
                "price_differences",
                "Quantity × price difference",
                ColumnType::Text,
            ),
            Column::new("reason", "Reason given", ColumnType::Text),
            Column::new("invoice_id", "Invoice ID", ColumnType::Id),
        ],
    }
}

pub(super) fn routes(invoices: SupplierInvoices) -> Router<Api> {
    Router::new()
        .route(CATALOG_PATH, get(catalog))
        .route("/v1/assistant/tools/{name}", post(run))
        .layer(Extension(invoices))
}

/// The tools the caller may run in the requested scope.
async fn catalog(State(api): State<Api>, headers: HeaderMap) -> Result<Json<Catalog>, StatusCode> {
    let mut tools = Vec::new();
    for spec in [
        open_po_lines(),
        supplier_reliability(),
        open_supplier_invoices(),
        supplier_invoices_to_check(),
        supplier_invoice_by_number(),
    ] {
        match api.auth.authorize(&headers, &spec.permission) {
            Ok(_) => tools.push(spec),
            Err(Denial::Forbidden) => {}
            Err(denial) => return Err(denial.scoped_http_status()),
        }
    }
    Ok(Json(Catalog { tools }))
}

/// Everything asked about one invoice, whatever its state.
fn invoice_facts(record: &Record, today: Date) -> Option<Map<String, Value>> {
    let invoice = &record.invoice;
    let gross = cents(&invoice.totals.gross)?;
    let gross = if invoice.kind == DocumentKind::CreditNote {
        -gross.abs()
    } else {
        gross
    };
    let due = invoice.due_date.as_deref();
    let overdue = due
        .and_then(|due| due.parse::<Date>().ok())
        .is_some_and(|due| due < today);
    let status = match record.status {
        Status::Approved if overdue => "overdue",
        Status::Approved => "open",
        Status::Matched => "matched",
        Status::Exception => "exception",
        Status::Disputed => "disputed",
        Status::Paid => "paid",
    };
    let mut row = Map::from_iter([
        ("invoice_number".to_owned(), invoice.number.clone().into()),
        ("supplier".to_owned(), invoice.seller.name.clone().into()),
        ("status".to_owned(), status.into()),
        ("invoice_date".to_owned(), invoice.issue_date.clone().into()),
        (
            "total".to_owned(),
            money(&money_text(gross), &invoice.currency),
        ),
        ("invoice_id".to_owned(), record.id.to_string().into()),
    ]);
    let discount = invoice.cash_discount.as_ref();
    let order = record.check.purchase_order.as_ref();
    let deviations = &record.check.deviations;
    let price_differences = record.check.price_differences(invoice);
    if let Some(difference) = record
        .check
        .expected_net
        .as_deref()
        .filter(|_| !deviations.is_empty())
        .and_then(|expected| Some(cents(&invoice.totals.net)? - cents(&expected.parse().ok()?)?))
    {
        row.insert(
            "net_difference".into(),
            money(&money_text(difference), &invoice.currency),
        );
    }
    for (key, value) in [
        (
            "deviations",
            (!deviations.is_empty()).then(|| {
                let said: Vec<_> = deviations.iter().map(|d| d.message.as_str()).collect();
                said.join("; ")
            }),
        ),
        (
            "price_differences",
            (!price_differences.is_empty()).then(|| price_differences.join("; ")),
        ),
        (
            "reason",
            record
                .decision
                .as_ref()
                .and_then(|decision| decision.reason.clone()),
        ),
        ("due_date", due.map(str::to_owned)),
        (
            "discount_percent",
            discount.map(|discount| discount.percent.to_string()),
        ),
        (
            "discount_until",
            discount.map(|discount| discount.until.clone()),
        ),
        (
            "paid_on",
            record
                .payment
                .as_ref()
                .map(|payment| payment.paid_on.clone()),
        ),
        (
            "purchase_order_number",
            order.map(|order| order.purchase_order_number.clone()),
        ),
    ] {
        if let Some(value) = value {
            row.insert(key.into(), value.into());
        }
    }
    Some(row)
}

/// One supplier invoice as a row; amounts are negative for a credit note.
fn invoice_row(record: &Record, today: Date) -> Option<Map<String, Value>> {
    let invoice = &record.invoice;
    let signed = |cents: i128| {
        if invoice.kind == DocumentKind::CreditNote {
            -cents.abs()
        } else {
            cents
        }
    };
    let amount = |cents| money(&money_text(cents), &invoice.currency);
    let mut row = Map::from_iter([
        ("invoice_number".to_owned(), invoice.number.clone().into()),
        ("supplier".to_owned(), invoice.seller.name.clone().into()),
        ("invoice_id".to_owned(), record.id.to_string().into()),
    ]);
    if let Some(order) = &record.check.purchase_order {
        row.insert(
            "purchase_order_number".into(),
            order.purchase_order_number.clone().into(),
        );
    }
    let status = match record.status {
        Status::Approved => {
            if let Some(due) = &invoice.due_date {
                row.insert("due_date".into(), due.clone().into());
            }
            row.insert(
                "open_amount".into(),
                amount(signed(cents(&invoice.totals.due)?)),
            );
            let overdue = invoice
                .due_date
                .as_deref()
                .and_then(|due| due.parse::<Date>().ok())
                .is_some_and(|due| due < today);
            if overdue { "overdue" } else { "open" }
        }
        Status::Matched | Status::Exception => {
            row.insert("invoice_date".into(), invoice.issue_date.clone().into());
            row.insert(
                "total".into(),
                amount(signed(cents(&invoice.totals.gross)?)),
            );
            if record.status == Status::Matched {
                "matched"
            } else {
                "exception"
            }
        }
        Status::Disputed | Status::Paid => return None,
    };
    row.insert("status".into(), status.into());
    Some(row)
}

async fn invoice_table(
    api: &Api,
    invoices: SupplierInvoices,
    headers: &HeaderMap,
    spec: &Spec,
) -> Result<Table, StatusCode> {
    let scope = super::canonical_identity(
        super::authorize(&api.auth, headers, &spec.permission)?,
        headers,
    )?
    .into();
    let (statuses, sort) = if spec.name == "open_supplier_invoices" {
        (
            vec![Status::Approved],
            mongodb::bson::doc! {"invoice.due_date": 1, "_id": 1},
        )
    } else {
        (
            vec![Status::Matched, Status::Exception],
            mongodb::bson::doc! {"received.at": 1, "_id": 1},
        )
    };
    let (mut records, total) = bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            Ok(invoices
                .in_states(scope, &statuses, sort, MAX_INVOICES)
                .await?)
        },
    )
    .await?;
    // Invoices without a due date sort first in the store; show them last.
    if spec.name == "open_supplier_invoices" {
        records.sort_by_key(|record| record.invoice.due_date.is_none());
    }
    let today = today();
    let rows = records
        .iter()
        .map(|record| invoice_row(record, today))
        .collect::<Option<Vec<_>>>()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Table::new(spec, Map::new(), rows, total))
}

async fn run(
    State(api): State<Api>,
    Extension(invoices): Extension<SupplierInvoices>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Table>, StatusCode> {
    if let Some(spec) = [open_supplier_invoices(), supplier_invoices_to_check()]
        .into_iter()
        .find(|spec| spec.name == name)
    {
        serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|arguments| spec.arguments(&arguments).ok())
            .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        return invoice_table(&api, invoices, &headers, &spec)
            .await
            .map(Json);
    }
    let spec = supplier_invoice_by_number();
    if spec.name == name {
        let scope = super::canonical_identity(
            super::authorize(&api.auth, &headers, &spec.permission)?,
            &headers,
        )?
        .into();
        let arguments = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|arguments| spec.arguments(&arguments).ok())
            .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        let number = arguments["number"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let records = bounded(
            &api.operations.clone(),
            Instant::now() + LOOKUP_TIMEOUT,
            async move { Ok(invoices.by_number(scope, &number).await?) },
        )
        .await?;
        let rows = records
            .iter()
            .map(|record| invoice_facts(record, today()))
            .collect::<Option<Vec<_>>>()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let total = rows.len() as u64;
        return Ok(Json(Table::new(&spec, arguments, rows, total)));
    }
    let spec = supplier_reliability();
    if spec.name == name {
        let scope = purchase_identity(&api.auth, &headers, false)?.into();
        let arguments = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|arguments| spec.arguments(&arguments).ok())
            .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        let mut suppliers = bounded(
            &api.operations.clone(),
            Instant::now() + LOOKUP_TIMEOUT,
            async move {
                Ok(api
                    .order_purchases
                    .supplier_deliveries(scope, today())
                    .await?)
            },
        )
        .await?;
        suppliers.retain(|one| one.delivered + one.overdue > 0);
        let share = |one: &SupplierDeliveries| {
            let all = one.delivered + one.overdue;
            (100 * (one.delivered - one.on_time + one.overdue) + all / 2) / all
        };
        suppliers.sort_by_key(|one| {
            let all = one.delivered + one.overdue;
            (std::cmp::Reverse((share(one), all)), one.code.clone())
        });
        let total = suppliers.len() as u64;
        let rows = suppliers
            .into_iter()
            .take(100)
            .map(|one| {
                let late = share(&one);
                Map::from_iter([
                    ("supplier".to_owned(), one.name.into()),
                    ("code".to_owned(), one.code.into()),
                    ("delivered".to_owned(), one.delivered.into()),
                    ("on_time".to_owned(), one.on_time.into()),
                    ("overdue".to_owned(), one.overdue.into()),
                    ("late_percent".to_owned(), late.into()),
                ])
            })
            .collect();
        return Ok(Json(Table::new(&spec, arguments, rows, total)));
    }
    let spec = open_po_lines();
    if spec.name != name {
        return Err(StatusCode::NOT_FOUND);
    }
    let scope = purchase_identity(&api.auth, &headers, false)?.into();
    let arguments = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|arguments| spec.arguments(&arguments).ok())
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let filter = Filter::new(&arguments, today()).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let lines = bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move { Ok(api.order_purchases.open_lines(scope).await?) },
    )
    .await?;
    let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(25) as usize;
    let (rows, total) = filter.table(lines, limit);
    Ok(Json(Table::new(&spec, arguments, rows, total)))
}

/// Which open lines the caller asks for; dates are `YYYY-MM-DD` and compare as text.
#[derive(Debug, Default, PartialEq)]
struct Filter {
    words: Vec<String>,
    skus: Option<Vec<String>>,
    from: Option<String>,
    until: Option<String>,
}

/// A given date as text, `Err` when it is not a valid `YYYY-MM-DD` date.
fn date(text: Option<&str>) -> Result<Option<String>, ()> {
    text.map(|text| match text.parse::<Date>() {
        Ok(_) if text.len() == 10 => Ok(text.to_owned()),
        _ => Err(()),
    })
    .transpose()
}

impl Filter {
    fn new(arguments: &Map<String, Value>, today: Date) -> Option<Self> {
        let text = |key: &str| arguments.get(key).and_then(Value::as_str);
        let mut filter = Self {
            words: text("text")
                .map(|text| text.split_whitespace().map(str::to_lowercase).collect())
                .unwrap_or_default(),
            skus: arguments.get("skus").and_then(Value::as_array).map(|skus| {
                skus.iter()
                    .filter_map(|sku| sku.as_str().map(str::to_ascii_uppercase))
                    .collect()
            }),
            from: date(text("from")).ok()?,
            until: date(text("until")).ok()?,
        };
        if let Some(when) = text("when") {
            let monday = today
                .checked_sub((i64::from(today.weekday().to_monday_zero_offset())).days())
                .ok()?;
            let (from, until) = match when {
                "overdue" => (None, Some(today.yesterday().ok()?)),
                "today" => (Some(today), Some(today)),
                "tomorrow" => {
                    let tomorrow = today.tomorrow().ok()?;
                    (Some(tomorrow), Some(tomorrow))
                }
                "this_week" => (Some(monday), Some(monday.checked_add(6.days()).ok()?)),
                _ => (
                    Some(monday.checked_add(7.days()).ok()?),
                    Some(monday.checked_add(13.days()).ok()?),
                ),
            };
            // A period narrows explicit dates; it never widens them.
            if let Some(from) = from.map(|date| date.to_string()) {
                filter.from = Some(filter.from.map_or(from.clone(), |given| given.max(from)));
            }
            if let Some(until) = until.map(|date| date.to_string()) {
                filter.until = Some(filter.until.map_or(until.clone(), |given| given.min(until)));
            }
        }
        Some(filter)
    }

    /// A word matches when the SKU or name contains it, or its singular ("motors").
    fn matches(&self, line: &OpenLine) -> bool {
        let haystack = format!("{} {}", line.sku, line.name).to_lowercase();
        self.words.iter().all(|word| {
            haystack.contains(word.as_str())
                || word
                    .strip_suffix('s')
                    .is_some_and(|stem| stem.chars().count() >= 3 && haystack.contains(stem))
        }) && self
            .skus
            .as_ref()
            .is_none_or(|skus| skus.contains(&line.sku))
            && self
                .from
                .as_ref()
                .is_none_or(|from| line.due_date.as_str() >= from.as_str())
            && self
                .until
                .as_ref()
                .is_none_or(|until| line.due_date.as_str() <= until.as_str())
    }

    /// The matching lines by due date, at most `limit` of them, and how many match.
    fn table(&self, mut lines: Vec<OpenLine>, limit: usize) -> (Vec<Map<String, Value>>, u64) {
        lines.retain(|line| self.matches(line));
        lines.sort_by(|l, r| {
            (&l.due_date, &l.purchase_order_number, &l.sku).cmp(&(
                &r.due_date,
                &r.purchase_order_number,
                &r.sku,
            ))
        });
        let total = lines.len() as u64;
        let rows = lines
            .into_iter()
            .take(limit)
            .map(|line| {
                let row = json!({
                    "due_date": line.due_date,
                    "date_basis": if line.confirmed { "confirmed" } else { "expected" },
                    "sku": line.sku,
                    "name": line.name,
                    "open_quantity": quantity(&line.outstanding.to_string(), count_unit()),
                    "supplier": line.supplier,
                    "purchase_order_number": line.purchase_order_number,
                    "purchase_order_id": line.purchase_order_id,
                });
                match row {
                    Value::Object(cells) => cells,
                    _ => Map::new(),
                }
            })
            .collect();
        (rows, total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn line(sku: &str, name: &str, due: &str) -> OpenLine {
        OpenLine {
            purchase_order_id: Uuid::from_u128(1),
            purchase_order_number: "PO-00000001".into(),
            supplier: "Synthetic Supplies".into(),
            sku: sku.into(),
            name: name.into(),
            outstanding: 4,
            due_date: due.into(),
            confirmed: false,
        }
    }

    fn filter(arguments: Value) -> Option<Filter> {
        let spec = open_po_lines();
        let arguments = spec.arguments(&arguments).ok()?;
        // A Wednesday.
        Filter::new(&arguments, Date::constant(2026, 12, 16))
    }

    #[test]
    fn the_catalog_is_valid() {
        assert!(open_po_lines().valid());
        assert!(open_supplier_invoices().valid());
        assert!(supplier_invoices_to_check().valid());
        assert!(supplier_invoice_by_number().valid());
    }

    #[test]
    fn periods_resolve_against_today() {
        let range = |when: &str| {
            let filter = filter(json!({"when": when})).unwrap();
            (filter.from, filter.until)
        };
        let day = |text: &str| Some(text.to_owned());
        assert_eq!(range("tomorrow"), (day("2026-12-17"), day("2026-12-17")));
        assert_eq!(range("overdue"), (None, day("2026-12-15")));
        assert_eq!(range("this_week"), (day("2026-12-14"), day("2026-12-20")));
        assert_eq!(range("next_week"), (day("2026-12-21"), day("2026-12-27")));
        assert!(filter(json!({"from": "2026-02-30"})).is_none());
        assert!(filter(json!({"until": "tomorrow"})).is_none());
    }

    #[test]
    fn lines_match_words_and_dates_and_sort_by_due_date() {
        let lines = vec![
            line("NM-MOTOR-48", "Synthetic motor 48 V", "2026-12-20"),
            line("NM-FRAME-1", "Synthetic frame", "2026-12-17"),
            line("NM-MOTOR-24", "Synthetic motor 24 V", "2026-12-17"),
        ];
        let motors = filter(json!({"text": "Motors"})).unwrap();
        let (rows, total) = motors.table(lines.clone(), 25);
        assert_eq!(total, 2);
        assert_eq!(rows[0]["sku"], "NM-MOTOR-24");
        assert_eq!(
            rows[0]["open_quantity"],
            json!({"value": "4", "unit": "EA"})
        );
        assert_eq!(rows[0]["date_basis"], "expected");
        let tomorrow = filter(json!({"when": "tomorrow"})).unwrap();
        let (rows, total) = tomorrow.table(lines, 1);
        assert_eq!((rows.len(), total), (1, 2));
        assert_eq!(rows[0]["sku"], "NM-FRAME-1");
    }
}
