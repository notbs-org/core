//! The assistant's typed reads over customer quotations, orders and invoices.
//! Registry discovers it at `GET /v1/assistant/tools`; it runs with the caller's own
//! credentials and permission.
use crate::{
    READ, Sales,
    domain::{
        Draft, calculation::changes, offer_changes, payment::RecordPayment, similar::fitting,
    },
    invoice::VIEW,
    store::invoice::Revenue,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use nabs_assistant_tools::{
    CATALOG_PATH, Catalog, Column, ColumnType, Param, ParamType, Spec, Sum, Table, money, quantity,
};
use nabs_identity::Denial;
use nabs_record_file::Timeline;
use nabs_values::{Currency, Money};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, time::Duration};
use time::{Date, Month, OffsetDateTime};
use uuid::Uuid;

/// Confirmed orders one answer considers at most.
const MAX_ORDERS: i64 = 5000;
const PAYMENTS: &str = "invoice_payments";
const DELIVERIES: &str = "deliveries";
const ORDER_COSTS: &str = "order_costs";
const ORDER_HISTORY: &str = "order_history";
const BY_REVENUE: &str = "top_customers_by_revenue";
const PERIODS: [&str; 5] = [
    "this_month",
    "last_month",
    "this_year",
    "last_year",
    "last_12_months",
];

fn top_customers() -> Spec {
    Spec {
        name: "top_customers".into(),
        description: "The customers with the highest order value in a period: the net total \
                      of their confirmed orders (cancelled orders do not count), by the date \
                      each order was confirmed. Without a period: this year."
            .into(),
        permission: READ.into(),
        kind: "customer".into(),
        parameters: vec![
            Param::new(
                "period",
                ParamType::Choice,
                "The period, counted by calendar",
            )
            .choices(&PERIODS),
            Param::new(
                "from",
                ParamType::Text,
                "Orders confirmed on or after this date, YYYY-MM-DD; replaces the period",
            )
            .maximum(10),
            Param::new(
                "until",
                ParamType::Text,
                "Orders confirmed on or before this date, YYYY-MM-DD (default today)",
            )
            .maximum(10),
            Param::new(
                "limit",
                ParamType::Integer,
                "At most this many customers (default 10)",
            )
            .maximum(50),
        ],
        columns: vec![
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("customer_code", "Customer code", ColumnType::Text),
            Column::new("order_value", "Order value", ColumnType::Money),
            Column::new("orders", "Orders", ColumnType::Number),
            Column::new("customer_id", "Customer ID", ColumnType::Id),
        ],
    }
}

/// The same ranking by what was invoiced: revenue, not orders.
fn top_customers_by_revenue() -> Spec {
    let mut parameters = top_customers().parameters;
    for (parameter, description) in parameters.iter_mut().skip(1).zip([
        "Invoiced on or after this date, YYYY-MM-DD; replaces the period",
        "Invoiced on or before this date, YYYY-MM-DD (default today)",
    ]) {
        parameter.description = description.into();
    }
    Spec {
        name: BY_REVENUE.into(),
        description: "The customers with the highest invoiced revenue (Umsatz) in a period: the \
                      net total of the invoices issued in it, paid or not, less what was credited or \
                      cancelled in it; and the revenue with all customers. Without a period: this \
                      year. For the value of orders use \
                      top_customers."
            .into(),
        permission: VIEW.into(),
        kind: "customer".into(),
        parameters,
        columns: vec![
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("customer_code", "Customer code", ColumnType::Text),
            Column::new("revenue", "Net revenue", ColumnType::Money),
            Column::new("invoices", "Invoices", ColumnType::Number),
            Column::new("customer_id", "Customer ID", ColumnType::Id),
        ],
    }
}

fn open_quotations() -> Spec {
    Spec {
        name: "open_quotations".into(),
        description: "Open sales quotations (offene Angebote) to customers: issued, still valid \
                      and awaiting a customer decision. Up to 50, highest number first."
            .into(),
        permission: crate::quotation::READ.into(),
        kind: "quotation".into(),
        parameters: vec![],
        columns: vec![
            Column::new("quotation_number", "Quotation", ColumnType::Text),
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("total", "Net total", ColumnType::Money),
            Column::new("valid_until", "Valid until", ColumnType::Text),
            Column::new("quotation_id", "Quotation ID", ColumnType::Id),
        ],
    }
}

fn orders_to_bill() -> Spec {
    Spec {
        name: "orders_to_bill".into(),
        description: "What can be billed now (abrechnen, noch nicht berechnet): sales orders of \
                      which something was delivered or a service done that no invoice bills yet, \
                      also partly delivered ones, and recurring invoices (Abos, Lizenzen, \
                      Wartung) that are due. Only rows with a recurring_invoice are recurring; the others are \
                      billed once. Longest waiting first, up to 50."
            .into(),
        permission: READ.into(),
        kind: "order".into(),
        parameters: vec![],
        columns: vec![
            Column::new("order_number", "Order", ColumnType::Text),
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("amount", "To bill", ColumnType::Money),
            Column::new("delivered_since", "Waiting since", ColumnType::Date),
            Column::new(
                "more_to_deliver",
                "Goods or services still to come",
                ColumnType::Text,
            ),
            Column::new("recurring_invoice", "Recurring invoice", ColumnType::Text),
            Column::new(
                "recurring_invoice_id",
                "Recurring invoice ID",
                ColumnType::Id,
            ),
            Column::new("order_id", "Order ID", ColumnType::Id),
        ],
    }
}

fn recurring_invoices() -> Spec {
    Spec {
        name: "recurring_invoices".into(),
        description: "Every agreement on recurring invoices (Abos, Serien, Wartung, Hosting, \
                      Lizenzen): what is billed to whom, up to which day it is billed already, \
                      with which invoice, and when the next period starts. due: a period started \
                      and is not billed; active: the next one starts later; ended: nothing more \
                      will be billed. Up to 50."
            .into(),
        permission: VIEW.into(),
        kind: "recurring_invoice".into(),
        parameters: vec![],
        columns: vec![
            Column::new("recurring_invoice", "Recurring invoice", ColumnType::Text),
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("amount", "Amount", ColumnType::Money),
            Column::new("billed_until", "Billed until", ColumnType::Date),
            Column::new("invoice_number", "Last invoice", ColumnType::Text),
            Column::new("next_period", "Next period from", ColumnType::Date),
            Column::new("status", "Status", ColumnType::Text),
            Column::new(
                "recurring_invoice_id",
                "Recurring invoice ID",
                ColumnType::Id,
            ),
        ],
    }
}

fn overdue_orders() -> Spec {
    Spec {
        name: "overdue_orders".into(),
        description:
            "Overdue sales orders of customers (überfällige Aufträge; not Bestellungen at \
                      suppliers, see late_purchase_orders): confirmed orders past their \
                      delivery date with goods not yet fully shipped. \
                      Most overdue first, up to 50."
                .into(),
        permission: READ.into(),
        kind: "order".into(),
        parameters: vec![],
        columns: vec![
            Column::new("order_number", "Order", ColumnType::Text),
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("delivery_date", "Delivery date", ColumnType::Date),
            Column::new("days_overdue", "Days overdue", ColumnType::Number),
            Column::new("shipping", "Shipping status", ColumnType::Text),
            Column::new("order_id", "Order ID", ColumnType::Id),
        ],
    }
}

fn deliveries() -> Spec {
    Spec {
        name: DELIVERIES.into(),
        description:
            "What was delivered to customers (ausgeliefert, verschickt, Lieferscheine) in \
                      a period, one row per delivery note with the goods on it. Newest first, up \
                      to 50. Without a date: the last twelve months. It says that goods left, not that they \
                      arrived. What still has to go out: list_records with orders."
                .into(),
        permission: READ.into(),
        kind: "order".into(),
        parameters: vec![
            Param::new("from", ParamType::Text, "On or after this day, YYYY-MM-DD").maximum(10),
            Param::new(
                "until",
                ParamType::Text,
                "On or before this day, YYYY-MM-DD (default today)",
            )
            .maximum(10),
            Param::new(
                "customer",
                ParamType::Text,
                "Only to this customer: name or customer code",
            )
            .maximum(200),
        ],
        columns: vec![
            Column::new("shipped_on", "Delivered on", ColumnType::Date),
            Column::new("delivery_note", "Delivery note", ColumnType::Text),
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("items", "Goods", ColumnType::Text),
            Column::new("order_number", "Order", ColumnType::Text),
            Column::new("order_id", "Order ID", ColumnType::Id),
        ],
    }
}

/// An invoice number as people say it: `INV-00000012`, or just `12`.
fn invoice_number(given: &str) -> String {
    given
        .parse::<u32>()
        .map_or_else(|_| given.to_owned(), |number| format!("INV-{number:08}"))
}

/// What was paid on one invoice, and what is still open.
fn invoice_payments() -> Spec {
    Spec {
        name: PAYMENTS.into(),
        description: "Payments recorded in NABS on one invoice (Zahlungseingänge), oldest first, \
                      with the balance after each. An unpaid invoice has one row without a payment. \
                      Nobody here sees the bank account: without a row say that no payment is \
                      recorded, never that none came in."
            .into(),
        permission: VIEW.into(),
        kind: "invoice".into(),
        parameters: vec![
            Param::new(
                "invoice_number",
                ParamType::Text,
                "Invoice number as the person or a result gives it, or just its digits",
            )
            .required()
            .maximum(40),
        ],
        columns: vec![
            Column::new("invoice_number", "Invoice", ColumnType::Text),
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("items", "Items billed", ColumnType::Text),
            Column::new("total", "Invoice total", ColumnType::Money),
            Column::new("paid_on", "Paid on", ColumnType::Date),
            Column::new("paid", "Payment", ColumnType::Money),
            Column::new("reference", "Payment reference", ColumnType::Text),
            Column::new("remaining", "Balance", ColumnType::Money),
            Column::new("due_date", "Due date", ColumnType::Date),
            Column::new("status", "Status", ColumnType::Text),
            Column::new("invoice_id", "Invoice ID", ColumnType::Id),
        ],
    }
}

fn payment_rows(
    saved: &crate::store::invoice::SavedInvoice,
    today: Date,
) -> Result<Vec<Map<String, Value>>, StatusCode> {
    let Ok(Value::Object(mut item)) = serde_json::to_value(saved.item(today)) else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let names = saved.invoice.lines.iter().map(|line| line.name.as_str());
    let items: String = names.collect::<Vec<_>>().join(", ");
    item.insert(
        "items".into(),
        items.chars().take(200).collect::<String>().into(),
    );
    let mut rows: Vec<_> = saved
        .payments
        .iter()
        .map(|saved| {
            let mut row = item.clone();
            let entry = &saved.entry;
            row.extend(cells([
                ("paid_on", Some(entry.payment.payment_date.clone().into())),
                ("paid", Some(paid(&entry.payment))),
                ("reference", Some(entry.payment.reference.clone().into())),
                ("remaining", Some(amount(&entry.remaining))),
            ]));
            row
        })
        .collect();
    if rows.is_empty() {
        rows.push(item);
    }
    Ok(rows)
}

fn invoice_tools() -> [Spec; 3] {
    let balances = |name: &str, description: &str| Spec {
        name: name.into(),
        description: description.into(),
        permission: VIEW.into(),
        kind: "invoice".into(),
        parameters: vec![
            Param::new(
                "customer",
                ParamType::Text,
                "Only this customer, by name or customer code. Always give it when the \
                 question is about one customer",
            )
            .maximum(200),
        ],
        columns: vec![
            Column::new("invoice_number", "Invoice", ColumnType::Text),
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("total", "Invoice total", ColumnType::Money),
            Column::new("remaining", "Balance", ColumnType::Money),
            Column::new("due_date", "Due date", ColumnType::Date),
            Column::new("status", "Status", ColumnType::Text),
            Column::new("invoice_id", "Invoice ID", ColumnType::Id),
        ],
    };
    [
        balances("open_invoices","Unpaid invoices, including partly paid and overdue invoices: what customers, or one customer, still owe (offene Posten, Saldo). Earliest due first, up to 50: the first row has been owed the longest. Use it for who owes the longest or the most, also when nothing is overdue."),
        balances("overdue_invoices","Invoices with an outstanding balance after the due date. Earliest due first, up to 50."),
        Spec {name:"monthly_revenue".into(),description:"Net revenue invoiced this calendar month to date in UTC, paid or not (never call it received, eingenommen), less invoices credited or cancelled in it; to compare, the previous month up to the same day and as a whole.".into(),
            permission:VIEW.into(),kind:"revenue".into(),parameters:vec![],
            columns:vec![
                Column::new("net","Net revenue",ColumnType::Money),
                Column::new("previous_to_date","Previous month to the same day",ColumnType::Money),
                Column::new("previous","Previous month",ColumnType::Money),
            ]}
    ]
}

/// What the assistant may say about calculations. They need the calculation permission, so an
/// answer never shows hours, cost or margin to somebody who may only read quotations.
fn calculation_tools() -> [Spec; 3] {
    let number = || {
        Param::new(
            "quotation_number",
            ParamType::Text,
            "The quotation number as the person or a result gives it",
        )
        .maximum(32)
        .required()
    };
    [
        Spec {
            name: "similar_calculations".into(),
            description: "Work and other costs of similar earlier internal calculations \
                          (Kalkulation), with their hours or amounts and the quotation they \
                          are from. Use it for how long something took before."
                .into(),
            permission: crate::calculation::READ.into(),
            kind: "calculation".into(),
            parameters: vec![
                Param::new(
                    "text",
                    ParamType::Text,
                    "What the work is about, a few words",
                )
                .maximum(200)
                .required(),
            ],
            columns: vec![
                Column::new("item", "Item", ColumnType::Text),
                Column::new("package", "Package", ColumnType::Text),
                Column::new("sku", "SKU", ColumnType::Text),
                Column::new("quantity", "Quantity", ColumnType::Quantity),
                Column::new("amount", "Amount", ColumnType::Money),
                Column::new("quotation_number", "Quotation", ColumnType::Text),
                Column::new("customer", "Customer", ColumnType::Text),
                Column::new("subject", "Subject", ColumnType::Text),
                Column::new("quotation_id", "Quotation ID", ColumnType::Id),
            ],
        },
        Spec {
            name: "quotation_calculation".into(),
            description: "The internal calculation (Kalkulation) of one quotation per package: \
                          material, hours, price, cost and margin. Internal, never for the \
                          customer."
                .into(),
            permission: crate::calculation::READ.into(),
            kind: "calculation".into(),
            parameters: vec![number()],
            columns: vec![
                Column::new("package", "Package", ColumnType::Text),
                Column::new("material", "Material", ColumnType::Money),
                Column::new("hours", "Hours", ColumnType::Quantity),
                Column::new("price", "Price", ColumnType::Money),
                Column::new("cost", "Cost", ColumnType::Money),
                Column::new("margin", "Margin", ColumnType::Money),
                Column::new("quotation_id", "Quotation ID", ColumnType::Id),
            ],
        },
        Spec {
            name: "calculation_changes".into(),
            description: "Why the price of a quotation differs from its version before: the \
                          internal cost lines that were added, removed or changed. Internal, \
                          never for the customer."
                .into(),
            permission: crate::calculation::READ.into(),
            kind: "calculation".into(),
            parameters: vec![number()],
            columns: vec![
                Column::new("item", "Item", ColumnType::Text),
                Column::new("package", "Package", ColumnType::Text),
                Column::new("change", "Change", ColumnType::Text),
                Column::new("before", "Before", ColumnType::Money),
                Column::new("after", "After", ColumnType::Money),
                Column::new("quantity_before", "Quantity before", ColumnType::Quantity),
                Column::new("quantity_after", "Quantity after", ColumnType::Quantity),
                Column::new("quotation_id", "Quotation ID", ColumnType::Id),
            ],
        },
    ]
}

/// What one order was to cost and has cost so far.
fn order_costs() -> Spec {
    Spec {
        name: ORDER_COSTS.into(),
        description: "Planned and actual costs of one sales order (Soll/Ist, Nachkalkulation): \
                      hours booked against hours calculated, material, labour, other costs and \
                      what is more or less than planned. Internal, never for the customer."
            .into(),
        permission: crate::calculation::READ.into(),
        kind: "calculation".into(),
        parameters: vec![
            Param::new(
                "order_number",
                ParamType::Text,
                "The order number as the person or a result gives it",
            )
            .maximum(32)
            .required(),
        ],
        columns: vec![
            Column::new("item", "Item", ColumnType::Text),
            Column::new("planned_hours", "Hours planned", ColumnType::Quantity),
            Column::new("actual_hours", "Hours booked", ColumnType::Quantity),
            Column::new("planned", "Planned", ColumnType::Money),
            Column::new("actual", "So far", ColumnType::Money),
            Column::new("difference", "Difference", ColumnType::Money),
            Column::new("note", "Note", ColumnType::Text),
            Column::new("order_id", "Order ID", ColumnType::Id),
        ],
    }
}

/// The order file as rows: what is on record, so nobody has to conclude it.
fn order_history() -> Spec {
    Spec {
        name: ORDER_HISTORY.into(),
        description: "What is on record for one customer's order, newest first, with day and \
                      person: quotation, purchase orders, dates suppliers confirmed, goods \
                      receipts, deliveries, invoices, payments, mail and documents. Use it for \
                      what was sent, received or proven, how often, when and by whom, and where \
                      the goods came from."
            .into(),
        permission: READ.into(),
        kind: "order".into(),
        parameters: vec![
            Param::new(
                "order_number",
                ParamType::Text,
                "The order number as the person or a result gives it",
            )
            .maximum(32)
            .required(),
        ],
        columns: vec![
            Column::new("day", "Day", ColumnType::Date),
            Column::new("event", "Event", ColumnType::Text),
            Column::new("record", "Record", ColumnType::Text),
            Column::new("person", "Person", ColumnType::Text),
            Column::new("order_id", "Order ID", ColumnType::Id),
        ],
    }
}

/// The entries of the order file, and what it cannot tell: a delivery note proves that goods
/// left, not that they arrived.
fn history_rows(file: &Timeline) -> Vec<Map<String, Value>> {
    let id = || Some(Value::from(file.record.id.to_string()));
    let said = |event: String| cells([("event", Some(event.into())), ("order_id", id())]);
    let mut rows = Vec::new();
    if file
        .entries
        .iter()
        .any(|entry| entry.title.key == "sales-order.shipped")
    {
        rows.push(said(
            "Not recorded anywhere: whether the customer received the goods, and who took them"
                .to_owned(),
        ));
    }
    if !file.incomplete.is_empty() {
        rows.push(said(format!(
            "Could not be read, so more may have happened there: {}",
            file.incomplete.join(", ")
        )));
    }
    rows.extend(file.entries.iter().map(|entry| {
        cells([
            ("day", entry.at.get(..10).map(Into::into)),
            ("event", Some(entry.title.text.clone().into())),
            ("record", entry.record.number.clone().map(Into::into)),
            (
                "person",
                entry
                    .actor
                    .as_ref()
                    .and_then(|actor| actor.name.clone())
                    .map(Into::into),
            ),
            ("order_id", id()),
        ])
    }));
    rows
}

fn version_changes_tool() -> Spec {
    Spec {
        name: "quotation_version_changes".into(),
        description: "What changed for the customer between the last two versions of a \
                      quotation: lines, texts and prices, without internal reasons."
            .into(),
        permission: crate::quotation::READ.into(),
        kind: "quotation".into(),
        parameters: vec![
            Param::new(
                "quotation_number",
                ParamType::Text,
                "The quotation number as the person or a result gives it",
            )
            .maximum(32)
            .required(),
        ],
        columns: vec![
            Column::new("item", "Item", ColumnType::Text),
            Column::new("change", "Change", ColumnType::Text),
            Column::new("before", "Before", ColumnType::Money),
            Column::new("after", "After", ColumnType::Money),
            Column::new("quotation_id", "Quotation ID", ColumnType::Id),
        ],
    }
}

fn versions_tool() -> Spec {
    Spec {
        name: "quotation_versions".into(),
        description: "Every version (Fassung) of one quotation, newest first, and which one is \
                      valid for the customer: a later draft changes nothing until it is issued, \
                      then it replaces the version before."
            .into(),
        permission: crate::quotation::READ.into(),
        kind: "quotation".into(),
        parameters: version_changes_tool().parameters,
        columns: vec![
            Column::new("version", "Version", ColumnType::Number),
            Column::new("state", "State", ColumnType::Text),
            Column::new("total", "Total as on its paper", ColumnType::Money),
            Column::new("valid_until", "Valid until", ColumnType::Date),
            Column::new("quotation_id", "Quotation ID", ColumnType::Id),
        ],
    }
}

fn lines_tool() -> Spec {
    Spec {
        name: "quotation_lines".into(),
        description: "What stands on one quotation as the customer sees it: every line with its \
                      price, then the total; also a draft before it is issued. No internal \
                      calculation."
            .into(),
        permission: crate::quotation::READ.into(),
        kind: "quotation".into(),
        parameters: vec![
            Param::new(
                "quotation",
                ParamType::Text,
                "Its number, or the ID of a draft from an earlier result",
            )
            .maximum(36)
            .required(),
        ],
        columns: vec![
            Column::new("position", "Position", ColumnType::Number),
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("item", "Item", ColumnType::Text),
            Column::new("quantity", "Quantity", ColumnType::Quantity),
            Column::new("unit_price", "Unit price", ColumnType::Text),
            Column::new("amount", "Amount", ColumnType::Money),
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("subject", "Subject", ColumnType::Text),
            Column::new("state", "State", ColumnType::Text),
            Column::new("quotation_id", "Quotation ID", ColumnType::Id),
        ],
    }
}

/// The lines of the version that is written now, else of the valid one, and its total.
async fn line_rows(
    app: &Sales,
    headers: &HeaderMap,
    scope: nabs_identity::Scope,
    named: &str,
) -> Result<Vec<Map<String, Value>>, StatusCode> {
    let named = named.trim();
    let quotation = match Uuid::try_parse(named) {
        Ok(id) => match crate::quotation::readable(app, headers, scope, id).await {
            Ok(quotation) => quotation,
            Err(StatusCode::NOT_FOUND) => return Ok(Vec::new()),
            Err(status) => return Err(status),
        },
        Err(_) => {
            let number = named.to_ascii_uppercase();
            let digits = number.strip_prefix("SQ-").unwrap_or(&number);
            let number = digits
                .parse::<u64>()
                .map_or_else(|_| number.clone(), |own| format!("SQ-{own:08}"));
            let found = app.orders.quotation_by_number(scope, &number).await;
            match found.map_err(crate::storage)? {
                Some(quotation) => quotation,
                None => return Ok(Vec::new()),
            }
        }
    };
    let version = quotation
        .working()
        .map_or(quotation.version(), |(version, _)| version);
    let offer = crate::quotation::offer_of(app, scope, &quotation, version).await?;
    let state = quotation
        .versions(OffsetDateTime::now_utc())
        .map_err(crate::storage)?
        .into_iter()
        .find(|summary| summary.version == version)
        .map(|summary| standing(summary.status));
    let id = Some(Value::from(quotation.id().to_string()));
    let offer = serde_json::to_value(&offer).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let text = |value: &Value| {
        value
            .as_str()
            .filter(|said| !said.is_empty())
            .map(Value::from)
    };
    let mut rows: Vec<_> = (1u64..)
        .zip(offer["lines"].as_array().into_iter().flatten())
        .map(|(position, line)| {
            cells([
                ("position", Some(position.into())),
                ("sku", text(&line["sku"])),
                ("item", text(&line["title"]).or_else(|| text(&line["name"]))),
                ("quantity", Some(line["quantity"].clone())),
                ("unit_price", unit_price(&line["unit_price"])),
                ("amount", Some(line["net"].clone())),
                ("quotation_id", id.clone()),
            ])
        })
        .collect();
    let word = if offer["prices_include_vat"] == true {
        "Total incl. VAT"
    } else {
        "Total net"
    };
    rows.push(cells([
        ("item", Some(word.into())),
        ("amount", Some(offer["total"].clone())),
        ("customer", text(&offer["customer"]["name"])),
        ("subject", text(&offer["subject"])),
        ("state", state.map(Value::from)),
        ("quotation_id", id),
    ]));
    Ok(rows)
}

/// "12.5 EUR per 1 EA".
fn unit_price(price: &Value) -> Option<Value> {
    let said = |value: &Value| value.as_str().map(str::to_owned);
    Some(
        format!(
            "{} {} per {} {}",
            said(&price["amount"])?,
            said(&price["currency"])?,
            said(&price["per"]["value"])?,
            said(&price["per"]["unit"])?
        )
        .into(),
    )
}

/// What a version means for the customer, in words a model cannot misread.
fn standing(status: crate::quotation::VersionStatus) -> &'static str {
    use crate::quotation::VersionStatus;
    match status {
        VersionStatus::Draft => "draft, not issued, not valid",
        VersionStatus::Issued => "issued, valid now",
        VersionStatus::Accepted => "accepted by the customer",
        VersionStatus::Declined => "declined by the customer",
        VersionStatus::Expired => "expired, no longer valid",
        VersionStatus::Replaced => "replaced by a later version, not valid",
    }
}

fn cells(entries: impl IntoIterator<Item = (&'static str, Option<Value>)>) -> Map<String, Value> {
    let entries = entries.into_iter();
    entries
        .filter_map(|(key, value)| Some((key.to_owned(), value?)))
        .collect()
}

/// What came in; money that went back is below zero.
fn paid(payment: &RecordPayment) -> Value {
    let paid = Money::from_minor(payment.received(), payment.amount.currency());
    amount(&paid.unwrap_or(payment.amount))
}

fn amount(value: &Money) -> Value {
    money(&value.amount(), &value.currency().to_string())
}

fn count(value: &nabs_values::Quantity) -> Value {
    quantity(&value.value.to_string(), value.unit.as_str())
}

/// The name of a kind of change as the API writes it.
fn word<T: serde::Serialize>(kind: T) -> Option<Value> {
    serde_json::to_value(kind).ok()
}

/// The rows of the tools about calculations and versions; a quotation without what is asked
/// for has none.
async fn calculation_rows(
    app: &Sales,
    scope: nabs_identity::Scope,
    name: &str,
    arguments: &Map<String, Value>,
) -> Result<Vec<Map<String, Value>>, StatusCode> {
    let text = |key: &str| arguments.get(key).and_then(Value::as_str).unwrap_or("");
    if name == "similar_calculations" {
        let earlier = app
            .orders
            .recent_calculations(scope, crate::calculation::SIMILAR_AMONG)
            .await
            .map_err(crate::storage)?;
        let fits = fitting(text("text"), &earlier, 30);
        let ids = fits
            .iter()
            .map(|fit| fit.earlier.quotation_id.to_string())
            .collect();
        let names = app
            .orders
            .quotation_names(scope, ids)
            .await
            .map_err(crate::storage)?;
        return Ok(fits
            .into_iter()
            .filter_map(|fit| {
                let id = fit.earlier.quotation_id;
                let name = names.get(&id)?;
                Some(cells([
                    ("item", Some(fit.cost.name.clone().into())),
                    ("package", fit.package.map(Into::into)),
                    ("sku", fit.cost.input.sku.clone().map(Into::into)),
                    ("quantity", fit.cost.input.quantity.as_ref().map(count)),
                    ("amount", fit.cost.input.amount.as_ref().map(amount)),
                    (
                        "quotation_number",
                        name.quotation_number.clone().map(Into::into),
                    ),
                    ("customer", name.customer.clone().map(Into::into)),
                    ("subject", name.subject.clone().map(Into::into)),
                    ("quotation_id", Some(id.to_string().into())),
                ]))
            })
            .collect());
    }
    let number = text("quotation_number").trim().to_ascii_uppercase();
    let Some(quotation) = app
        .orders
        .quotation_by_number(scope, &number)
        .await
        .map_err(crate::storage)?
    else {
        return Ok(Vec::new());
    };
    let id = Some(Value::from(quotation.id().to_string()));
    if name == "quotation_versions" {
        return Ok(quotation
            .versions(OffsetDateTime::now_utc())
            .map_err(crate::storage)?
            .into_iter()
            .map(|version| {
                cells([
                    ("version", Some(version.version.into())),
                    ("state", Some(standing(version.status).into())),
                    ("total", Some(amount(&version.total))),
                    (
                        "valid_until",
                        version.issuance.map(|issued| issued.valid_through.into()),
                    ),
                    ("quotation_id", id.clone()),
                ])
            })
            .collect());
    }
    let version = quotation
        .working()
        .map_or(quotation.version(), |(version, _)| version);
    if name == "quotation_version_changes" {
        if version == 1 {
            return Ok(Vec::new());
        }
        let after = crate::quotation::offer_of(app, scope, &quotation, version).await?;
        let before = crate::quotation::offer_of(app, scope, &quotation, version - 1).await?;
        return Ok(offer_changes(&before, &after)
            .lines
            .iter()
            .filter_map(|line| {
                let side = line.after.as_ref().or(line.before.as_ref())?;
                Some(cells([
                    ("item", Some(side.name.clone().into())),
                    ("change", word(line.kind)),
                    ("before", line.before.as_ref().map(|side| amount(&side.net))),
                    ("after", line.after.as_ref().map(|side| amount(&side.net))),
                    ("quotation_id", id.clone()),
                ]))
            })
            .collect());
    }
    let read = async |version: u32| {
        app.orders
            .calculation(scope, quotation.id(), version)
            .await
            .map_err(crate::storage)
    };
    let Some(saved) = read(version).await? else {
        return Ok(Vec::new());
    };
    if name == "quotation_calculation" {
        return Ok(saved
            .state
            .packages
            .iter()
            .map(|package| {
                let figures = &package.figures;
                cells([
                    ("package", Some(package.title.clone().into())),
                    ("material", Some(amount(&figures.material))),
                    ("hours", Some(quantity(&figures.hours.to_string(), "H"))),
                    ("price", Some(amount(&figures.price))),
                    ("cost", figures.cost.as_ref().map(amount)),
                    ("margin", figures.margin.as_ref().map(amount)),
                    ("quotation_id", id.clone()),
                ])
            })
            .collect());
    }
    let before = match version {
        1 => None,
        later => read(later - 1).await?,
    };
    let Some(before) = before else {
        return Ok(Vec::new());
    };
    Ok(changes(&before.state, &saved.state)
        .costs
        .iter()
        .map(|cost| {
            let (was, is) = (cost.before.as_ref(), cost.after.as_ref());
            cells([
                ("item", Some(cost.name.clone().into())),
                ("package", cost.package.clone().map(Into::into)),
                ("change", word(cost.kind)),
                (
                    "before",
                    was.and_then(|side| side.value.as_ref()).map(amount),
                ),
                ("after", is.and_then(|side| side.value.as_ref()).map(amount)),
                (
                    "quantity_before",
                    was.and_then(|side| side.quantity.as_ref()).map(count),
                ),
                (
                    "quantity_after",
                    is.and_then(|side| side.quantity.as_ref()).map(count),
                ),
                ("quotation_id", id.clone()),
            ])
        })
        .collect())
}

async fn sales_table(
    app: &Sales,
    (scope, invoices): (nabs_identity::Scope, bool),
    spec: &Spec,
    mut arguments: Map<String, Value>,
) -> Result<Table, StatusCode> {
    let today = app
        .orders
        .company_today(scope)
        .await
        .map_err(crate::storage)?;
    let mut sums = Vec::new();
    let (rows, count) = if spec.name == "open_quotations" {
        let (items, count) = app
            .orders
            .open_quotations(scope, OffsetDateTime::now_utc())
            .await
            .map_err(crate::storage)?;
        let mut rows = Vec::with_capacity(items.len());
        for item in items {
            let issued = item.issuance.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            let total = item.offer.net_total();
            rows.push(cells([
                ("quotation_number", Some(issued.quotation_number.into())),
                (
                    "customer",
                    item.offer.customer().map(|customer| customer.name().into()),
                ),
                ("total", Some(amount(total))),
                ("valid_until", Some(issued.valid_through.into())),
                ("quotation_id", Some(item.id.to_string().into())),
            ]));
        }
        (rows, count)
    } else if spec.name == "orders_to_bill" {
        let (items, mut count) = app
            .orders
            .orders_to_bill(scope)
            .await
            .map_err(crate::storage)?;
        let mut rows: Vec<_> = items
            .into_iter()
            .map(|item| {
                cells([
                    ("order_number", Some(item.number.into())),
                    ("customer", Some(item.customer.into())),
                    ("amount", Some(amount(&item.amount))),
                    ("delivered_since", Some(item.since.into())),
                    ("more_to_deliver", Some(item.partly.to_string().into())),
                    ("order_id", Some(item.id.to_string().into())),
                ])
            })
            .collect();
        if invoices {
            let today = today.to_string();
            let (due, _, more) = app
                .orders
                .recurring_page(scope, None, 50, Some(&today), None)
                .await
                .map_err(crate::storage)?;
            count += more;
            rows.extend(due.into_iter().map(|own| {
                cells([
                    ("customer", Some(own.customer.name.into())),
                    ("amount", Some(amount(&own.total))),
                    (
                        "delivered_since",
                        own.next_period.map(|next| next.from.into()),
                    ),
                    ("recurring_invoice", Some(own.terms.title.into())),
                    ("recurring_invoice_id", Some(own.id.to_string().into())),
                ])
            }));
            rows.sort_by_cached_key(|row| row.get("delivered_since").map(Value::to_string));
            rows.truncate(50);
        }
        (rows, count)
    } else if spec.name == "recurring_invoices" {
        let today = today.to_string();
        let (items, _, count) = app
            .orders
            .recurring_page(scope, None, 50, None, None)
            .await
            .map_err(crate::storage)?;
        let rows = items
            .into_iter()
            .map(|own| {
                let state = own.state(&today);
                let next = own.next_period.map(|next| next.from);
                let billed = next
                    .as_deref()
                    .filter(|_| own.billed_periods > 0)
                    .and_then(|from| date(from)?.previous_day());
                cells([
                    ("recurring_invoice", Some(own.terms.title.into())),
                    ("customer", Some(own.customer.name.into())),
                    ("amount", Some(amount(&own.total))),
                    ("billed_until", billed.map(|day| day.to_string().into())),
                    (
                        "invoice_number",
                        own.last_invoice.map(|last| last.invoice_number.into()),
                    ),
                    ("next_period", next.map(Into::into)),
                    ("status", Some(json!(state))),
                    ("recurring_invoice_id", Some(own.id.to_string().into())),
                ])
            })
            .collect();
        (rows, count)
    } else if spec.name == "overdue_orders" {
        let (items, count) = app
            .orders
            .overdue_orders(scope, &today.to_string())
            .await
            .map_err(crate::storage)?;
        let rows = items
            .into_iter()
            .map(|item| {
                let days = date(&item.delivery_date).map_or(0, |due| (today - due).whole_days());
                match json!({
                    "order_number": item.number,
                    "customer": item.customer,
                    "delivery_date": item.delivery_date,
                    "days_overdue": days,
                    "shipping": item.status,
                    "order_id": item.id,
                }) {
                    Value::Object(cells) => cells,
                    _ => Map::new(),
                }
            })
            .collect();
        (rows, count)
    } else if spec.name == DELIVERIES {
        let mut asked = arguments.clone();
        asked.insert("period".into(), "last_12_months".into());
        let (from, until) = period(&asked, today).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        let days = (from.to_string(), until.to_string());
        let customer = arguments.get("customer").and_then(Value::as_str);
        let (items, count) = app
            .orders
            .deliveries(scope, (&days.0, &days.1), customer)
            .await
            .map_err(crate::storage)?;
        // The answer says which dates it covers.
        arguments.insert("from".into(), days.0.into());
        arguments.insert("until".into(), days.1.into());
        let rows = items
            .into_iter()
            .map(|item| {
                cells([
                    ("shipped_on", Some(item.shipped_on.into())),
                    ("delivery_note", Some(item.delivery_note.into())),
                    ("customer", Some(item.customer.into())),
                    ("items", Some(item.items.into())),
                    ("order_number", item.order_number.map(Into::into)),
                    ("order_id", Some(item.order_id.to_string().into())),
                ])
            })
            .collect();
        (rows, count)
    } else if spec.name == "monthly_revenue" {
        let first = today
            .replace_day(1)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let last = first
            .previous_day()
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
        let before = last
            .replace_day(1)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let same_day = last.replace_day(today.day()).unwrap_or(last);
        let (net, to_date, previous) = tokio::try_join!(
            app.orders.net_revenue(scope, first, today),
            app.orders.net_revenue(scope, before, same_day),
            app.orders.net_revenue(scope, before, last),
        )
        .map_err(crate::storage)?;
        let cell = |sum: &Money| money(&sum.amount(), &sum.currency().to_string());
        (
            vec![Map::from_iter([
                ("net".to_owned(), cell(&net)),
                ("previous_to_date".to_owned(), cell(&to_date)),
                ("previous".to_owned(), cell(&previous)),
            ])],
            1,
        )
    } else {
        let customer = arguments
            .get("customer")
            .and_then(Value::as_str)
            .filter(|customer| !customer.trim().is_empty());
        let (items, count) = app
            .orders
            .outstanding(scope, today, spec.name == "overdue_invoices", customer)
            .await
            .map_err(crate::storage)?;
        // What one customer owes. Nothing is only said about a customer who has invoices: a
        // name nobody has is no settled account.
        if let Some(customer) = customer
            && items.len() as u64 == count
        {
            let open = match items.split_first() {
                Some((first, rest)) => rest.iter().try_fold(first.remaining, |sum, item| {
                    sum.checked_add(&item.remaining).ok()
                }),
                None => app
                    .orders
                    .invoiced(scope, customer)
                    .await
                    .map_err(crate::storage)?
                    .and_then(|currency| Money::from_minor(0, currency).ok()),
            };
            sums.extend(open.map(|open| Sum {
                key: "remaining".into(),
                label: "Balance".into(),
                sum: amount(&open),
            }));
        }
        let rows = items
            .into_iter()
            .map(|item| match serde_json::to_value(item) {
                Ok(Value::Object(cells)) => Ok(cells),
                _ => Err(StatusCode::SERVICE_UNAVAILABLE),
            })
            .collect::<Result<Vec<_>, StatusCode>>()?;
        (rows, count)
    };
    let mut table = Table::new(spec, arguments, rows, count);
    table.sums = sums;
    Ok(table)
}

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route(CATALOG_PATH, get(catalog))
        .route("/v1/assistant/tools/{name}", post(run))
}

fn specs() -> impl Iterator<Item = Spec> {
    [
        top_customers(),
        top_customers_by_revenue(),
        open_quotations(),
        overdue_orders(),
        orders_to_bill(),
        deliveries(),
    ]
    .into_iter()
    .chain(invoice_tools())
    .chain([invoice_payments(), recurring_invoices()])
    .chain([lines_tool(), version_changes_tool(), versions_tool()])
    .chain(calculation_tools())
    .chain([order_costs(), order_history()])
}

/// The tools the caller may run in the requested scope.
async fn catalog(
    State(app): State<Sales>,
    headers: HeaderMap,
) -> Result<Json<Catalog>, StatusCode> {
    let mut tools = Vec::new();
    for spec in specs() {
        match app.auth.authorize(&headers, &spec.permission) {
            Ok(_) => tools.push(spec),
            Err(Denial::Forbidden) => {}
            Err(denial) => return Err(denial.scoped_http_status()),
        }
    }
    Ok(Json(Catalog { tools }))
}

async fn run(
    State(app): State<Sales>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Table>, StatusCode> {
    let spec = specs()
        .find(|spec| spec.name == name)
        .ok_or(StatusCode::NOT_FOUND)?;
    let scope = crate::scope(&app.auth, &headers, &spec.permission)?;
    let mut arguments = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|arguments| spec.arguments(&arguments).ok())
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    if [ORDER_COSTS, ORDER_HISTORY].contains(&spec.name.as_str()) {
        // Costs need both rights: the order's and the calculation's.
        let orders = crate::scope(&app.auth, &headers, READ)?;
        let given = arguments["order_number"].as_str().unwrap_or_default();
        let number = given.trim().parse::<u32>().map_or_else(
            |_| given.trim().to_uppercase(),
            |own| format!("SO-{own:08}"),
        );
        let order = app.orders.order_by_number(orders, &number).await;
        let mut rows = match order.map_err(crate::storage)? {
            Some(order) if spec.name == ORDER_HISTORY => {
                let id = order.current().id;
                let file = crate::timeline::order_file(&app, &headers, orders, id);
                history_rows(
                    &tokio::time::timeout(Duration::from_secs(7), file)
                        .await
                        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??,
                )
            }
            Some(order) => crate::costs::rows(&app, &headers, order.current().id).await?,
            None => Vec::new(),
        };
        let total = rows.len() as u64;
        rows.truncate(50);
        return Ok(Json(Table::new(&spec, arguments, rows, total)));
    }
    if spec.name == lines_tool().name {
        let named = arguments["quotation"].as_str().unwrap_or_default();
        let rows = tokio::time::timeout(
            Duration::from_secs(5),
            line_rows(&app, &headers, scope, named),
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??;
        let total = rows.len() as u64;
        return Ok(Json(Table::new(&spec, arguments, rows, total)));
    }
    if [version_changes_tool().name, versions_tool().name].contains(&spec.name)
        || spec.permission == crate::calculation::READ
    {
        let rows = tokio::time::timeout(
            Duration::from_secs(5),
            calculation_rows(&app, scope, &spec.name, &arguments),
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??;
        let total = rows.len() as u64;
        return Ok(Json(Table::new(&spec, arguments, rows, total)));
    }
    if spec.name == PAYMENTS {
        let number = invoice_number(arguments["invoice_number"].as_str().unwrap_or_default());
        let saved = tokio::time::timeout(
            Duration::from_secs(5),
            app.orders.invoice_by_number(scope, &number),
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(crate::storage)?;
        let rows = match saved {
            Some(saved) => payment_rows(
                &saved,
                app.orders
                    .company_today(scope)
                    .await
                    .map_err(crate::storage)?,
            )?,
            None => Vec::new(),
        };
        let total = rows.len() as u64;
        return Ok(Json(Table::new(&spec, arguments, rows, total)));
    }
    let by_revenue = spec.name == BY_REVENUE;
    if spec.name != "top_customers" && !by_revenue {
        // Recurring invoices only for callers who may read invoices.
        let invoices = crate::scope(&app.auth, &headers, VIEW).is_ok();
        return tokio::time::timeout(
            Duration::from_secs(5),
            sales_table(&app, (scope, invoices), &spec, arguments),
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map(Json);
    }
    let (from, until) = period(
        &arguments,
        app.orders
            .company_today(scope)
            .await
            .map_err(crate::storage)?,
    )
    .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;
    let ranked = async {
        if by_revenue {
            let revenue = app.orders.revenue(scope, from, until).await.ok()?;
            let sum = total_revenue(&revenue)?;
            let (rows, total) = rank_revenue(revenue, limit)?;
            return Some((rows, total, vec![sum]));
        }
        let (from, until) = (from.to_string(), until.to_string());
        let orders = app
            .orders
            .confirmed_between(scope, &from, &until, MAX_ORDERS)
            .await
            .ok()?;
        let (rows, total) = rank(&orders, limit)?;
        Some((rows, total, Vec::new()))
    };
    let (rows, total, sums) = tokio::time::timeout(Duration::from_secs(5), ranked)
        .await
        .ok()
        .flatten()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    // The answer says which dates it covers.
    arguments.insert("from".into(), from.to_string().into());
    arguments.insert("until".into(), until.to_string().into());
    let mut table = Table::new(&spec, arguments, rows, total);
    table.sums = sums;
    Ok(Json(table))
}

fn date(text: &str) -> Option<Date> {
    crate::domain::parse_date(text)
}

fn first_of(year: i32, month: Month) -> Option<Date> {
    Date::from_calendar_date(year, month, 1).ok()
}

/// The first and last day the arguments ask for; explicit dates win over the period.
fn period(arguments: &Map<String, Value>, today: Date) -> Option<(Date, Date)> {
    let text = |key: &str| arguments.get(key).and_then(Value::as_str);
    let until = match text("until") {
        Some(until) => date(until)?,
        None => today,
    };
    let from = match (text("from"), text("period")) {
        (Some(from), _) => date(from)?,
        (None, Some("this_month")) => first_of(today.year(), today.month())?,
        (None, Some("last_month")) => {
            let this = first_of(today.year(), today.month())?;
            let last = this.previous_day()?;
            return Some((first_of(last.year(), last.month())?, last.min(until)));
        }
        (None, Some("last_year")) => {
            let start = first_of(today.year() - 1, Month::January)?;
            let end = first_of(today.year(), Month::January)?.previous_day()?;
            return Some((start, end.min(until)));
        }
        // From the day after the same day a year ago (1 March after a 29 February).
        (None, Some("last_12_months")) => match today.replace_year(today.year() - 1) {
            Ok(year_ago) => year_ago.next_day()?,
            Err(_) => first_of(today.year() - 1, Month::March)?,
        },
        (None, _) => first_of(today.year(), Month::January)?,
    };
    (from <= until).then_some((from, until))
}

/// Order value per customer and currency, highest first, at most `limit` rows; and how many
/// rows there are in all. `None` if a total cannot be added exactly.
fn rank(orders: &[Draft], limit: usize) -> Option<(Vec<Map<String, Value>>, u64)> {
    let mut customers: BTreeMap<(Uuid, String), (String, String, Money, u64)> = BTreeMap::new();
    for order in orders {
        let offer = order.offer();
        let customer = offer.customer();
        let total = offer.net_total();
        let key = (customer.id(), total.currency().to_string());
        match customers.get_mut(&key) {
            Some((_, _, sum, count)) => {
                *sum = sum.checked_add(total).ok()?;
                *count += 1;
            }
            None => {
                customers.insert(
                    key,
                    (
                        customer.name().to_owned(),
                        customer.code().to_owned(),
                        *total,
                        1,
                    ),
                );
            }
        }
    }
    let mut ranked: Vec<_> = customers.into_iter().collect();
    ranked.sort_by(
        |((_, l_currency), (l_name, _, l_sum, _)), ((_, r_currency), (r_name, _, r_sum, _))| {
            l_currency
                .cmp(r_currency)
                .then_with(|| r_sum.minor_units().cmp(&l_sum.minor_units()))
                .then_with(|| l_name.cmp(r_name))
        },
    );
    let total = ranked.len() as u64;
    let rows = ranked
        .into_iter()
        .take(limit)
        .map(|((id, currency), (name, code, sum, count))| {
            match json!({
                "customer": name,
                "customer_code": code,
                "order_value": money(&sum.amount(), &currency),
                "orders": count,
                "customer_id": id,
            }) {
                Value::Object(cells) => cells,
                _ => Map::new(),
            }
        })
        .collect();
    Some((rows, total))
}

/// What was invoiced to all customers together.
fn total_revenue(customers: &[Revenue]) -> Option<Sum> {
    let cents = customers
        .iter()
        .try_fold(0_i128, |sum, customer| sum.checked_add(customer.cents))?;
    Some(Sum {
        key: "revenue".into(),
        label: "Net revenue".into(),
        sum: amount(&Money::from_minor(cents, Currency::EUR).ok()?),
    })
}

/// Customers with revenue, highest first, at most `limit` rows; and how many there are.
fn rank_revenue(
    mut customers: Vec<Revenue>,
    limit: usize,
) -> Option<(Vec<Map<String, Value>>, u64)> {
    customers.retain(|customer| customer.cents != 0);
    customers.sort_by(|left, right| {
        let revenue = right.cents.cmp(&left.cents);
        revenue.then_with(|| left.name.cmp(&right.name))
    });
    let total = customers.len() as u64;
    let rows = customers.into_iter().take(limit).map(|customer| {
        let revenue = Money::from_minor(customer.cents, Currency::EUR).ok()?;
        Some(cells([
            ("customer", Some(customer.name.into())),
            ("customer_code", Some(customer.code.into())),
            ("revenue", Some(amount(&revenue))),
            ("invoices", Some(customer.invoices.into())),
            ("customer_id", Some(customer.id.into())),
        ]))
    });
    Some((rows.collect::<Option<Vec<_>>>()?, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    #[test]
    fn the_history_of_a_shipped_order_does_not_say_that_it_arrived() {
        use nabs_record_file::{Entry, RecordRef, Source};
        let order = RecordRef::new("sales-order", Uuid::from_u128(1), Some("SO-00000001"));
        let entry = |fact, key, text: &str| {
            Entry::new(
                &order,
                fact,
                "1970-01-01T08:00:00Z",
                Source::User,
                key,
                text,
            )
        };
        let mut file = Timeline::new(order.clone());
        file.entries = vec![entry("confirmed", "sales-order.confirmed", "Confirmed")];
        let rows = history_rows(&file);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["day"], "1970-01-01");
        assert_eq!(rows[0]["record"], "SO-00000001");
        file.entries
            .push(entry("shipped:1", "sales-order.shipped", "Shipped"));
        file.missing("inventory");
        let rows = history_rows(&file);
        assert_eq!(rows.len(), 4);
        assert!(rows[0]["event"].as_str().unwrap().contains("Not recorded"));
        assert!(rows[1]["event"].as_str().unwrap().contains("inventory"));
    }

    #[test]
    fn customers_rank_by_what_was_invoiced() {
        let customer = |name: &str, cents| Revenue {
            id: Uuid::nil().to_string(),
            code: "K-1".into(),
            name: name.into(),
            cents,
            invoices: 1,
        };
        let customers = vec![
            customer("Beta", 10_050),
            customer("Cancelled", 0),
            customer("Alpha", 10_050),
            customer("Gamma", 99_999),
        ];
        assert_eq!(
            total_revenue(&customers).unwrap().sum,
            json!({"amount": "1200.99", "currency": "EUR"})
        );
        let (rows, total) = rank_revenue(customers, 2).unwrap();
        assert_eq!(total, 3);
        assert_eq!(rows[0]["customer"], "Gamma");
        assert_eq!(rows[1]["customer"], "Alpha");
        assert_eq!(
            rows[1]["revenue"],
            json!({"amount": "100.50", "currency": "EUR"})
        );
    }

    fn range(arguments: Value) -> Option<(String, String)> {
        let arguments = top_customers().arguments(&arguments).ok()?;
        let (from, until) = period(&arguments, date!(2026 - 12 - 16))?;
        Some((from.to_string(), until.to_string()))
    }

    #[test]
    fn the_catalog_is_valid() {
        assert!(specs().all(|spec| spec.valid()));
        // Whatever shows hours, cost or margin asks for the calculation permission.
        for spec in specs() {
            let internal = spec
                .columns
                .iter()
                .any(|column| ["hours", "cost", "margin"].contains(&column.key.as_str()));
            assert!(
                !internal || spec.permission == crate::calculation::READ,
                "{}",
                spec.name
            );
            assert_eq!(
                spec.kind == "calculation",
                spec.permission == crate::calculation::READ,
                "{}",
                spec.name
            );
        }
    }

    #[test]
    fn an_invoice_is_found_by_its_bare_number_too() {
        assert_eq!(invoice_number("12"), "INV-00000012");
        assert_eq!(invoice_number("INV-00000012"), "INV-00000012");
    }

    #[test]
    fn periods_count_by_calendar() {
        let pair = |from: &str, until: &str| Some((from.to_owned(), until.to_owned()));
        assert_eq!(range(json!({})), pair("2026-01-01", "2026-12-16"));
        assert_eq!(
            range(json!({"period": "this_month"})),
            pair("2026-12-01", "2026-12-16")
        );
        assert_eq!(
            range(json!({"period": "last_month"})),
            pair("2026-11-01", "2026-11-30")
        );
        assert_eq!(
            range(json!({"period": "last_year"})),
            pair("2025-01-01", "2025-12-31")
        );
        assert_eq!(
            range(json!({"period": "last_12_months"})),
            pair("2025-12-17", "2026-12-16")
        );
        assert_eq!(
            range(json!({"from": "2026-03-01", "until": "2026-03-31"})),
            pair("2026-03-01", "2026-03-31")
        );
        assert_eq!(range(json!({"from": "2026-02-30"})), None);
        assert_eq!(range(json!({"from": "2026-12-17"})), None);
    }
}
