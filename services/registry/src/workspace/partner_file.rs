//! The partner file (Kundenakte, Lieferantenakte): what is going on with one customer or
//! supplier right now and what to do. Registry stores only the notes; every other part is read from
//! its owner's published list with the caller's own token, so each part needs the caller's read
//! permission there. A part the caller may not read is left out and named in `omitted`, never
//! read some other way. Reading books nothing.
use super::{
    Workspace,
    owner::{Owner, Owners},
    partner_notes::Note,
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
};
use futures_util::future::join_all;
use nabs_identity::Scope;
use nabs_record_file::{Actor, Entry, RecordRef, Severity, Source, Title};
use nabs_values::Money;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};
use time::{Date, OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

#[cfg(test)]
mod tests;

/// Reading a partner's file starts with reading the partner.
pub(super) const READ: &str = "master-data.partner.read";
const PAGE: u8 = 50;
/// Lists are read up to this many pages; a partner with more records shows the newest pages.
const MAX_PAGES: u8 = 6;
/// Received purchase orders whose receipts are read for delivery reliability.
const MAX_RECEIVED: usize = 20;
const DEFAULT_LIMIT: usize = 30;
const MAX_LIMIT: usize = 100;
/// Unanswered mails named as exceptions at most.
const MAX_UNANSWERED: usize = 5;
/// Customer orders read for delayed purchase orders at most.
const MAX_DELAYED: usize = 5;

#[derive(Debug, Serialize)]
pub(super) struct Partner {
    pub(super) id: Uuid,
    pub(super) code: String,
    pub(super) name: String,
    pub(super) roles: Vec<String>,
}

/// One header figure. `amounts` holds one sum per currency.
#[derive(Debug, Default, PartialEq, Serialize)]
pub(super) struct Figure {
    pub(super) key: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) year: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) count: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) amounts: Vec<Money>,
    /// With `amounts` of open purchase orders: the part still to come, per currency.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) outstanding: Vec<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) overdue: Option<u64>,
    /// With `count`: how many of these (e.g. delivered purchase orders came on time of `of`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) of: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) percent: Option<u64>,
    /// Month by month, oldest first; empty where the records do not say how it developed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) history: Vec<Month>,
}

/// What came in during one month: how many records and their sums per currency.
#[derive(Debug, Default, PartialEq, Serialize)]
pub(super) struct Month {
    /// `YYYY-MM`.
    pub(super) month: String,
    pub(super) count: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) amounts: Vec<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) of: Option<u64>,
}

/// Something that needs a person, most severe first: the record, what is wrong and what to do.
#[derive(Debug, PartialEq, Serialize)]
pub(super) struct Exception {
    pub(super) severity: Severity,
    pub(super) record: RecordRef,
    pub(super) title: Title,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) next: Option<Title>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) due: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Reason {
    Denied,
    Unavailable,
}

/// A part that is not in the file, and why, in plain words.
#[derive(Debug, PartialEq, Serialize)]
pub(super) struct Omitted {
    pub(super) section: &'static str,
    pub(super) reason: Reason,
    pub(super) text: String,
}

#[derive(Debug, Serialize)]
pub(super) struct File {
    pub(super) partner: Partner,
    pub(super) figures: Vec<Figure>,
    pub(super) exceptions: Vec<Exception>,
    pub(super) entries: Vec<Entry>,
    pub(super) next_before: Option<String>,
    pub(super) omitted: Vec<Omitted>,
}

/// The parts of a file before paging.
#[derive(Default)]
pub(super) struct Parts {
    pub(super) figures: Vec<Figure>,
    pub(super) exceptions: Vec<Exception>,
    pub(super) entries: Vec<Entry>,
    pub(super) omitted: Vec<Omitted>,
}

impl Parts {
    fn omit(&mut self, section: &'static str, reason: Reason) {
        if self.omitted.iter().any(|known| known.section == section) {
            return;
        }
        let what = match section {
            "orders" => "orders and deliveries",
            "quotations" => "quotations",
            "invoices" => "invoices",
            "purchase_orders" => "purchase orders",
            "goods_receipts" => "goods receipts",
            "supplier_invoices" => "supplier invoices",
            "service_cases" => "service cases",
            "notes" => "notes",
            _ => "mail",
        };
        let text = match reason {
            Reason::Denied => format!("You may not read {what}, so they are left out."),
            Reason::Unavailable => {
                format!("The {what} could not be read right now, so they are left out.")
            }
        };
        self.omitted.push(Omitted {
            section,
            reason,
            text,
        });
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failed {
    Denied,
    Unavailable,
}

impl From<Failed> for Reason {
    fn from(failed: Failed) -> Self {
        match failed {
            Failed::Denied => Self::Denied,
            Failed::Unavailable => Self::Unavailable,
        }
    }
}

// --- Small readers of owner JSON ----------------------------------------------------------

fn text(value: &Value, pointer: &str) -> Option<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn id(value: &Value, pointer: &str) -> Option<Uuid> {
    value.pointer(pointer)?.as_str()?.parse().ok()
}

fn money(value: &Value) -> Option<Money> {
    serde_json::from_value(value.clone()).ok()
}

/// An e-invoice amount (decimal text in the invoice currency) at the currency's scale.
fn invoice_money(amount: &str, currency: &str) -> Option<Money> {
    let (whole, fraction) = amount.split_once('.').unwrap_or((amount, ""));
    let digits = currency
        .parse::<nabs_values::Currency>()
        .ok()?
        .minor_digits()?;
    let digits = usize::from(digits);
    if fraction.len() > digits {
        let (kept, rest) = fraction.split_at(digits);
        if rest.bytes().any(|b| b != b'0') {
            return None;
        }
        return Money::parse(&format!("{whole}.{kept}"), currency).ok();
    }
    let padded = format!("{fraction:0<digits$}");
    let amount = if digits == 0 {
        whole.to_owned()
    } else {
        format!("{whole}.{padded}")
    };
    Money::parse(&amount, currency).ok()
}

/// Sums per currency, in currency order.
#[derive(Default)]
struct Sums(BTreeMap<String, Money>);

impl Sums {
    fn add(&mut self, money: Money) {
        let key = money.currency().to_string();
        match self.0.get(&key) {
            Some(sum) => {
                if let Ok(total) = sum.checked_add(&money) {
                    self.0.insert(key, total);
                }
            }
            None => {
                self.0.insert(key, money);
            }
        }
    }

    fn list(self) -> Vec<Money> {
        self.0.into_values().collect()
    }
}

fn title(key: &str, text: String, params: &[(&str, &str)]) -> Title {
    Title {
        key: key.to_owned(),
        params: params
            .iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
        text,
    }
}

/// A timeline entry of one record: its date, number, a short text and its state.
fn entry(record: &RecordRef, fact: &str, at: &str, key: &str, text: String) -> Entry {
    Entry::new(record, fact, at, Source::System, key, text)
}

/// `YYYY-MM-DD` as the start of that day, for records that carry only a date.
fn day_start(date: &str) -> String {
    if date.len() == 10 {
        format!("{date}T00:00:00Z")
    } else {
        date.to_owned()
    }
}

fn year_of(at: &str) -> Option<i32> {
    at.get(..4)?.parse().ok()
}

// --- History (pure) -------------------------------------------------------------------------

/// The twelve months up to and including this one, oldest first.
fn last_months(today: Date) -> Vec<String> {
    let now = today.year() * 12 + i32::from(u8::from(today.month())) - 1;
    (now - 11..=now)
        .map(|month| {
            format!(
                "{:04}-{:02}",
                month.div_euclid(12),
                month.rem_euclid(12) + 1
            )
        })
        .collect()
}

/// The months of a year that have begun.
fn months_of(year: i32, today: Date) -> Vec<String> {
    let last = if year == today.year() {
        u8::from(today.month())
    } else {
        12
    };
    (1..=last)
        .map(|month| format!("{year:04}-{month:02}"))
        .collect()
}

/// Counts and sums dated records per month; a month without records counts zero.
fn by_month(months: Vec<String>, records: &[(String, Option<Money>)]) -> Vec<Month> {
    months
        .into_iter()
        .map(|month| {
            let mut count = 0;
            let mut sums = Sums::default();
            for (at, amount) in records {
                if at.starts_with(&month) {
                    count += 1;
                    if let Some(amount) = amount {
                        sums.add(*amount);
                    }
                }
            }
            Month {
                month,
                count,
                amounts: sums.list(),
                of: None,
            }
        })
        .collect()
}

/// Gives a figure its history. A list read only up to `MAX_PAGES` starts after the month of its
/// oldest record, so no month shows less than there was.
fn history(
    key: &str,
    items: &[Value],
    today: Date,
    record: impl Fn(&Value) -> Option<(String, Option<Money>)>,
    parts: &mut Parts,
) {
    let records: Vec<_> = items.iter().filter_map(record).collect();
    let cut = (items.len() >= usize::from(MAX_PAGES) * usize::from(PAGE))
        .then(|| records.iter().filter_map(|(at, _)| at.get(..7)).min())
        .flatten();
    for figure in &mut parts.figures {
        if figure.key == key {
            let mut months = figure
                .year
                .map_or_else(|| last_months(today), |year| months_of(year, today));
            months.retain(|month| cut.is_none_or(|cut| month.as_str() > cut));
            figure.history = by_month(months, &records);
        }
    }
}

/// The total of an order or an offer without VAT: `net_total` when its prices include VAT.
fn net_total(offer: &Value) -> Option<Money> {
    money(&offer["net_total"]).or_else(|| money(&offer["total"]))
}

/// A cancelled invoice is no revenue.
fn invoiced(invoice: &Value) -> Option<(String, Option<Money>)> {
    (invoice["status"] != "cancelled").then_some(())?;
    Some((text(invoice, "/issued_at")?, money(&invoice["net"])))
}

fn ordered(item: &Value) -> Option<(String, Option<Money>)> {
    let order = &item["order"];
    let status = text(order, "/status")?;
    (status == "confirmed").then_some(())?;
    Some((text(order, "/confirmed_at")?, net_total(order)))
}

fn quoted(quotation: &Value) -> Option<(String, Option<Money>)> {
    Some((
        text(quotation, "/issued_at")?,
        net_total(&quotation["offer"]),
    ))
}

fn purchased(order: &Value) -> Option<(String, Option<Money>)> {
    (text(order, "/state")? != "cancelled").then_some(())?;
    Some((text(order, "/issued_at")?, money(&order["total"])))
}

fn billed(invoice: &Value) -> Option<(String, Option<Money>)> {
    Some((text(invoice, "/invoice/issue_date")?, amount_due(invoice)))
}

/// What a supplier invoice asks for; what a credit note gives back is negative.
fn amount_due(invoice: &Value) -> Option<Money> {
    let mut amount = text(invoice, "/invoice/totals/due")?;
    if invoice["invoice"]["kind"] == "credit_note" {
        amount = format!("-{}", amount.trim_start_matches('-'));
    }
    invoice_money(&amount, &text(invoice, "/invoice/currency")?)
}

// --- Customer parts (pure) ------------------------------------------------------------------

/// Orders and their deliveries from Sales' combined order directory: the open orders and one
/// entry per order and per delivery note.
pub(super) fn orders(items: &[Value], parts: &mut Parts) {
    let mut open = 0;
    let mut value = Sums::default();
    for item in items {
        let order = &item["order"];
        let Some(order_id) = id(order, "/id") else {
            continue;
        };
        let number = text(item, "/order_number").or_else(|| text(order, "/order_number"));
        let record = RecordRef::new("sales-order", order_id, number.as_deref());
        let status = text(order, "/status").unwrap_or_default();
        let shipped = text(order, "/fulfillment/status").unwrap_or_default();
        let state = match (status.as_str(), shipped.as_str()) {
            ("confirmed", "shipped") => "shipped",
            ("confirmed", "partly_shipped") => "partly_shipped",
            (status, _) => status,
        }
        .to_owned();
        let total = money(&order["total"]);
        if status == "confirmed" && shipped != "shipped" {
            open += 1;
            if let Some(net) = net_total(order) {
                value.add(net);
            }
        }
        let at = text(order, "/confirmed_at")
            .or_else(|| text(order, "/created_at"))
            .unwrap_or_default();
        let shown = number.clone().unwrap_or_else(|| "draft".to_owned());
        let amount = total.map(|total| total.amount()).unwrap_or_default();
        let currency = total
            .map(|total| total.currency().to_string())
            .unwrap_or_default();
        let late = item.get("late").and_then(Value::as_bool) == Some(true);
        let mut order_entry = entry(
            &record,
            "file",
            &at,
            "partner-file.sales-order",
            format!("Order {shown}"),
        )
        .param("state", &state)
        .param("total", amount)
        .param("currency", currency);
        if let Some(number) = &number {
            order_entry = order_entry.param("number", number);
        }
        if let Some(due) = text(order, "/delivery_date") {
            order_entry = order_entry.param("due_date", due);
        }
        if late {
            order_entry = order_entry.severity(Severity::Warning);
        }
        parts.entries.push(order_entry);
        for shipment in order
            .pointer("/fulfillment/shipments")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(shipment_id), Some(note), Some(at)) = (
                text(shipment, "/shipment_id"),
                text(shipment, "/delivery_note_number"),
                text(shipment, "/shipped_at"),
            ) else {
                continue;
            };
            parts.entries.push(
                entry(
                    &record,
                    &format!("shipment:{shipment_id}"),
                    &at,
                    "partner-file.delivery",
                    format!("Delivered with delivery note {note}"),
                )
                .param("delivery_note", &note)
                .param("state", "shipped"),
            );
        }
    }
    parts.figures.push(Figure {
        key: "open_orders",
        count: Some(open),
        amounts: value.list(),
        ..Figure::default()
    });
}

/// Late and blocked orders from Sales' order board, with Sales' own reason and next step.
/// Orders waiting for payment are left to the invoices, which name the overdue invoice.
pub(super) fn order_exceptions(board: &Value, parts: &mut Parts) {
    for card in board
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let severity = match card.get("severity").and_then(Value::as_str) {
            Some("blocked") => Severity::Problem,
            Some("at_risk") => Severity::Warning,
            _ => continue,
        };
        if card.get("stage").and_then(Value::as_str) == Some("payment") {
            continue;
        }
        let Some(record) = card
            .get("record")
            .and_then(|record| serde_json::from_value::<RecordRef>(record.clone()).ok())
        else {
            continue;
        };
        let reasons: Vec<(Severity, Title)> = card
            .get("reasons")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|reason| {
                let level = match reason.get("severity").and_then(Value::as_str) {
                    Some("blocked") => Severity::Problem,
                    Some("at_risk") => Severity::Warning,
                    _ => severity,
                };
                Some((level, serde_json::from_value(reason.clone()).ok()?))
            })
            .collect();
        let number = record.number.clone().unwrap_or_default();
        let next = card
            .get("next_step")
            .and_then(|step| serde_json::from_value::<Title>(step.clone()).ok());
        let due = text(card, "/due");
        if reasons.is_empty() {
            parts.exceptions.push(Exception {
                severity,
                record,
                title: title(
                    "partner-file.order-at-risk",
                    format!("Order {number} is at risk"),
                    &[("order", &number)],
                ),
                next,
                due,
            });
            continue;
        }
        // Every reason shows, so a date risk is not hidden behind a missing part; Sales' next
        // step goes with the first.
        let mut next = next;
        for (level, reason) in reasons {
            parts.exceptions.push(Exception {
                severity: level,
                record: record.clone(),
                title: reason,
                next: next.take(),
                due: due.clone(),
            });
        }
    }
}

/// Issued quotations waiting for the customer's answer, and one entry per quotation.
pub(super) fn quotations(items: &[Value], parts: &mut Parts) {
    let mut open = 0;
    let mut value = Sums::default();
    for quotation in items {
        let Some(quotation_id) = id(quotation, "/id") else {
            continue;
        };
        let number = text(quotation, "/quotation_number");
        let record = RecordRef::new("sales-quotation", quotation_id, number.as_deref());
        let state = text(quotation, "/status").unwrap_or_default();
        let total = money(&quotation["offer"]["total"]);
        if state == "issued" {
            open += 1;
            if let Some(net) = net_total(&quotation["offer"]) {
                value.add(net);
            }
        }
        let at = text(quotation, "/issued_at")
            .or_else(|| text(quotation, "/created_at"))
            .unwrap_or_default();
        let shown = number.clone().unwrap_or_else(|| "draft".to_owned());
        let mut item = entry(
            &record,
            "file",
            &at,
            "partner-file.sales-quotation",
            format!("Quotation {shown}"),
        )
        .param("state", &state);
        if let Some(number) = &number {
            item = item.param("number", number);
        }
        if let Some(total) = total {
            item = item
                .param("total", total.amount())
                .param("currency", total.currency().to_string());
        }
        if let Some(until) = text(quotation, "/valid_through") {
            item = item.param("valid_until", until);
        }
        parts.entries.push(item);
    }
    parts.figures.push(Figure {
        key: "open_quotations",
        count: Some(open),
        amounts: value.list(),
        ..Figure::default()
    });
}

/// Invoiced revenue (net, without cancelled invoices) this and last year, the open items, overdue invoices and one entry
/// per invoice.
pub(super) fn invoices(items: &[Value], today: Date, parts: &mut Parts) {
    let year = today.year();
    let mut current = Sums::default();
    let mut previous = Sums::default();
    let mut open = 0;
    let mut overdue = 0;
    let mut remaining = Sums::default();
    for invoice in items {
        let Some(invoice_id) = id(invoice, "/invoice_id") else {
            continue;
        };
        let number = text(invoice, "/invoice_number").unwrap_or_default();
        let record = RecordRef::new("sales-invoice", invoice_id, Some(&number));
        let at = text(invoice, "/issued_at").unwrap_or_default();
        let state = text(invoice, "/status").unwrap_or_default();
        if state != "cancelled"
            && let Some(net) = money(&invoice["net"])
        {
            match year_of(&at) {
                Some(issued) if issued == year => current.add(net),
                Some(issued) if issued == year - 1 => previous.add(net),
                _ => {}
            }
        }
        let due = text(invoice, "/due_date").unwrap_or_default();
        let rest = money(&invoice["remaining"]);
        if !matches!(state.as_str(), "paid" | "cancelled") {
            open += 1;
            if let Some(rest) = rest {
                remaining.add(rest);
            }
        }
        let total = money(&invoice["total"]);
        let mut item = entry(
            &record,
            "file",
            &at,
            "partner-file.sales-invoice",
            format!("Invoice {number}"),
        )
        .param("number", &number)
        .param("state", &state)
        .param("due_date", &due);
        if let Some(total) = total {
            item = item
                .param("total", total.amount())
                .param("currency", total.currency().to_string());
        }
        if state == "overdue" {
            overdue += 1;
            item = item.severity(Severity::Problem);
            let rest = rest.map(|rest| rest.amount()).unwrap_or_default();
            parts.exceptions.push(Exception {
                severity: Severity::Problem,
                record: record.clone(),
                title: title(
                    "partner-file.invoice-overdue",
                    format!("Invoice {number} was due on {due}"),
                    &[
                        ("invoice", &number),
                        ("due_date", &due),
                        ("remaining", &rest),
                    ],
                ),
                next: Some(title(
                    "partner-file.next.remind-invoice",
                    format!("Remind the customer of invoice {number}."),
                    &[("invoice", &number)],
                )),
                due: Some(due.clone()),
            });
        }
        parts.entries.push(item);
    }
    parts.figures.push(Figure {
        key: "revenue",
        year: Some(year),
        amounts: current.list(),
        ..Figure::default()
    });
    parts.figures.push(Figure {
        key: "revenue",
        year: Some(year - 1),
        amounts: previous.list(),
        ..Figure::default()
    });
    parts.figures.push(Figure {
        key: "open_items",
        count: Some(open),
        amounts: remaining.list(),
        overdue: Some(overdue),
        ..Figure::default()
    });
}

// --- Supplier parts (pure) ------------------------------------------------------------------

/// The date a purchase order is due, as Procurement states it for every reader: the
/// supplier's latest confirmed date, else the expected one.
fn due_of(order: &Value) -> Option<String> {
    text(order, "/due_date")
}

/// The supplier's confirmed due date, when the due date is one.
fn confirmed_due(order: &Value) -> Option<String> {
    (order["due_date_source"] == "confirmed")
        .then(|| text(order, "/due_date"))
        .flatten()
}

/// Open and overdue purchase orders, the overdue ones as exceptions, one entry per order.
pub(super) fn purchase_orders(items: &[Value], parts: &mut Parts) {
    let mut open = 0;
    let mut overdue = 0;
    let mut value = Sums::default();
    let mut outstanding = Sums::default();
    for order in items {
        let Some(order_id) = id(order, "/purchase_order_id") else {
            continue;
        };
        let number = text(order, "/purchase_order_number");
        let record = RecordRef::new("order-purchase-order", order_id, number.as_deref());
        let state = text(order, "/state").unwrap_or_default();
        let late = order.get("overdue").and_then(Value::as_bool) == Some(true);
        let due = due_of(order).unwrap_or_default();
        let total = money(&order["total"]);
        if matches!(state.as_str(), "issued" | "partly_received") {
            open += 1;
            if let Some(total) = total {
                value.add(total);
            }
            for rest in order
                .get("lines")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(still_to_come)
            {
                outstanding.add(rest);
            }
        }
        let at = text(order, "/issued_at")
            .or_else(|| text(order, "/created_at"))
            .unwrap_or_default();
        let shown = number.clone().unwrap_or_else(|| "draft".to_owned());
        let mut item = entry(
            &record,
            "file",
            &at,
            "partner-file.purchase-order",
            format!("Purchase order {shown}"),
        )
        .param("state", &state)
        .param("due_date", &due);
        if let Some(number) = &number {
            item = item.param("number", number);
        }
        if let Some(total) = total {
            item = item
                .param("total", total.amount())
                .param("currency", total.currency().to_string());
        }
        if late {
            overdue += 1;
            item = item.severity(Severity::Problem);
            parts.exceptions.push(Exception {
                severity: Severity::Problem,
                record: record.clone(),
                title: title(
                    "partner-file.purchase-overdue",
                    format!("Purchase order {shown} was due on {due}"),
                    &[("purchase_order", &shown), ("due_date", &due)],
                ),
                next: Some(title(
                    "partner-file.next.chase-purchase-order",
                    format!("Ask the supplier when {shown} will arrive."),
                    &[("purchase_order", &shown)],
                )),
                due: Some(due.clone()),
            });
        }
        parts.entries.push(item);
    }
    parts.figures.push(Figure {
        key: "open_purchase_orders",
        count: Some(open),
        amounts: value.list(),
        outstanding: outstanding.list(),
        overdue: Some(overdue),
        ..Figure::default()
    });
}

/// The net value of an article line not received yet: its net times the share still to come,
/// rounded half up to the currency's minor unit. Text lines are never received; they count
/// with the order value only.
fn still_to_come(line: &Value) -> Option<Money> {
    line.get("sku")?;
    let count = |pointer: &str| -> Option<i128> { text(line, pointer)?.parse().ok() };
    let (ordered, received) = (count("/quantity/value")?, count("/received/value")?);
    let net = money(&line["net"])?;
    if ordered <= 0 {
        return None;
    }
    let rest = (ordered - received).max(0);
    let minor = (net.minor_units() * rest * 2 + ordered) / (2 * ordered);
    Money::from_minor(minor, net.currency()).ok()
}

/// A supplier's confirmed date later than the date the purchase order first expected, for a
/// customer order: an announced delay, apart from the history the reliability counts. `orders`
/// are Sales' orders of these purchase orders as far as the caller may read them; a delay
/// shows when it lands after the customer's date, or when the order cannot be read.
pub(super) fn delays(items: &[Value], orders: &BTreeMap<Uuid, Value>, parts: &mut Parts) {
    for order in items {
        let state = text(order, "/state").unwrap_or_default();
        let (Some(order_id), Some(sales_order), Some(expected), Some(confirmed)) = (
            id(order, "/purchase_order_id"),
            id(order, "/sales_order_id"),
            text(order, "/expected_date"),
            confirmed_due(order),
        ) else {
            continue;
        };
        // An overdue order is already named as overdue; the delay adds nothing to it.
        if !matches!(state.as_str(), "issued" | "partly_received")
            || confirmed <= expected
            || order["overdue"] == Value::Bool(true)
        {
            continue;
        }
        let number = text(order, "/purchase_order_number").unwrap_or_default();
        let record = RecordRef::new("order-purchase-order", order_id, Some(&number));
        let customer = orders.get(&sales_order);
        let customer_number = customer.and_then(|found| text(found, "/order_number"));
        let customer_due = customer.and_then(|found| text(found, "/delivery_date"));
        if customer.is_some() && customer_due.as_ref().is_none_or(|due| confirmed <= *due) {
            continue;
        }
        let (title_of, next) = match (&customer_number, &customer_due) {
            (Some(sales), Some(due)) => (
                title(
                    "partner-file.purchase-delays-order",
                    format!(
                        "Purchase order {number} comes on {confirmed} instead of {expected}, after the delivery date {due} of order {sales}"
                    ),
                    &[
                        ("purchase_order", &number),
                        ("confirmed_date", &confirmed),
                        ("expected_date", &expected),
                        ("order", sales),
                        ("due_date", due),
                    ],
                ),
                title(
                    "partner-file.next.expedite-purchase-order",
                    format!(
                        "Ask the supplier to deliver {number} earlier, or agree a new date for {sales} with the customer."
                    ),
                    &[("purchase_order", &number), ("order", sales)],
                ),
            ),
            _ => (
                title(
                    "partner-file.purchase-delayed",
                    format!("Purchase order {number} comes on {confirmed} instead of {expected}"),
                    &[
                        ("purchase_order", &number),
                        ("confirmed_date", &confirmed),
                        ("expected_date", &expected),
                    ],
                ),
                title(
                    "partner-file.next.check-customer-order",
                    format!(
                        "Ask the supplier to deliver {number} earlier, or check the date of the customer order."
                    ),
                    &[("purchase_order", &number)],
                ),
            ),
        };
        parts.exceptions.push(Exception {
            severity: Severity::Warning,
            record,
            title: title_of,
            next: Some(next),
            due: customer_due.or(Some(confirmed)),
        });
    }
}

/// The customer orders of open purchase orders the supplier confirmed later than expected.
fn delayed_orders(items: &[Value]) -> Vec<Uuid> {
    let mut found: Vec<Uuid> = items
        .iter()
        .filter(|order| {
            matches!(
                order.get("state").and_then(Value::as_str),
                Some("issued" | "partly_received")
            ) && order["overdue"] != Value::Bool(true)
                && confirmed_due(order) > text(order, "/expected_date")
        })
        .filter_map(|order| id(order, "/sales_order_id"))
        .collect();
    found.sort();
    found.dedup();
    found.truncate(MAX_DELAYED);
    found
}

/// The received purchase orders whose receipts tell how reliably the supplier delivers: the
/// most recently issued first.
pub(super) fn received(items: &[Value]) -> Vec<(Uuid, String)> {
    let mut done: Vec<(&Value, Uuid)> = items
        .iter()
        .filter(|order| order.get("state").and_then(Value::as_str) == Some("received"))
        .filter_map(|order| Some((order, id(order, "/purchase_order_id")?)))
        .collect();
    done.sort_by_key(|(order, _)| std::cmp::Reverse(text(order, "/issued_at")));
    done.into_iter()
        .take(MAX_RECEIVED)
        .filter_map(|(order, id)| Some((id, due_of(order)?)))
        .collect()
}

/// On time means the last receipt of a received purchase order came on or before its due date.
/// `receipts` are Inventory's timelines of those orders, as `(due date, timeline)`.
pub(super) fn reliability(receipts: &[(String, Value)], today: Date, parts: &mut Parts) {
    let mut delivered = 0;
    let mut on_time = 0;
    let mut days = Vec::new();
    for (due, timeline) in receipts {
        let mut last: Option<String> = None;
        for receipt in timeline
            .get("entries")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Ok(found) = serde_json::from_value::<Entry>(receipt.clone()) {
                if found.record.kind != "goods-receipt" {
                    continue;
                }
                let day = found.at.get(..10).unwrap_or_default().to_owned();
                if last.as_ref().is_none_or(|last| *last < day) {
                    last = Some(day);
                }
                let complete = found.title.params.get("complete").map(String::as_str);
                let state = if complete == Some("false") {
                    "partly_received"
                } else {
                    "received"
                };
                let mut item = entry(
                    &found.record,
                    "file",
                    &found.at,
                    "partner-file.goods-receipt",
                    found.title.text.clone(),
                )
                .param("state", state);
                for (name, value) in &found.title.params {
                    item = item.param(name, value);
                }
                for record in found.refs {
                    item = item.refer(record);
                }
                parts.entries.push(item);
            }
        }
        if let Some(last) = last {
            delivered += 1;
            if last <= *due {
                on_time += 1;
            }
            days.push((last <= *due, last));
        }
    }
    parts.figures.push(Figure {
        key: "delivery_reliability",
        count: Some(on_time),
        of: Some(delivered),
        percent: (delivered > 0).then(|| (on_time * 100 + delivered / 2) / delivered),
        history: last_months(today)
            .into_iter()
            .map(|month| {
                let came: Vec<_> = days
                    .iter()
                    .filter(|(_, day)| day.starts_with(&month))
                    .collect();
                Month {
                    count: came.iter().filter(|(on_time, _)| *on_time).count() as u64,
                    of: Some(came.len() as u64),
                    month,
                    ..Month::default()
                }
            })
            .collect(),
        ..Figure::default()
    });
}

/// Supplier invoices to pay or check, the overdue ones as exceptions, one entry per invoice.
pub(super) fn supplier_invoices(items: &[Value], parts: &mut Parts) {
    let mut open = 0;
    let mut overdue = 0;
    let mut due_sum = Sums::default();
    for invoice in items {
        let Some(invoice_id) = id(invoice, "/id") else {
            continue;
        };
        let number = text(invoice, "/invoice/number").unwrap_or_default();
        let record = RecordRef::new("supplier-invoice", invoice_id, Some(&number));
        let state = text(invoice, "/status").unwrap_or_default();
        let amount = amount_due(invoice);
        let due = text(invoice, "/invoice/due_date").unwrap_or_default();
        let late = invoice.get("overdue").and_then(Value::as_bool) == Some(true);
        if matches!(state.as_str(), "matched" | "exception" | "approved") {
            open += 1;
            if let Some(amount) = amount {
                due_sum.add(amount);
            }
        }
        let at = text(invoice, "/invoice/issue_date")
            .map(|date| day_start(&date))
            .unwrap_or_default();
        let mut item = entry(
            &record,
            "file",
            &at,
            "partner-file.supplier-invoice",
            format!("Supplier invoice {number}"),
        )
        .param("number", &number)
        .param("state", &state)
        .param("due_date", &due);
        if let Some(amount) = amount {
            item = item
                .param("total", amount.amount())
                .param("currency", amount.currency().to_string());
        }
        let exception = if late {
            overdue += 1;
            Some((
                Severity::Problem,
                title(
                    "partner-file.supplier-invoice-overdue",
                    format!("Invoice {number} was due for payment on {due}"),
                    &[("invoice", &number), ("due_date", &due)],
                ),
                title(
                    "partner-file.next.pay-invoice",
                    format!("Pay invoice {number}."),
                    &[("invoice", &number)],
                ),
            ))
        } else if state == "exception" {
            Some((
                Severity::Warning,
                title(
                    "partner-file.supplier-invoice-deviation",
                    format!("Invoice {number} does not match the purchase order"),
                    &[("invoice", &number)],
                ),
                title(
                    "partner-file.next.check-invoice",
                    format!("Check invoice {number} and approve or dispute it."),
                    &[("invoice", &number)],
                ),
            ))
        } else {
            None
        };
        if let Some((severity, title, next)) = exception {
            item = item.severity(severity);
            parts.exceptions.push(Exception {
                severity,
                record: record.clone(),
                title,
                next: Some(next),
                due: (!due.is_empty()).then(|| due.clone()),
            });
        }
        parts.entries.push(item);
    }
    parts.figures.push(Figure {
        key: "open_supplier_invoices",
        count: Some(open),
        amounts: due_sum.list(),
        overdue: Some(overdue),
        ..Figure::default()
    });
}

// --- Service -----------------------------------------------------------------------------------

/// Service cases that are not done yet: who looks after each and until when.
pub(super) fn service_cases(items: &[Value], today: Date, parts: &mut Parts) {
    let today = today.to_string();
    for case in items {
        let Some(case_id) = id(case, "/id") else {
            continue;
        };
        let get = |pointer| text(case, pointer).unwrap_or_default();
        let (number, serial, problem) = (get("/number"), get("/serial_number"), get("/problem"));
        let assignee = get("/assignee");
        let due = text(case, "/due_on");
        let next = if assignee.is_empty() {
            title(
                "partner-file.next.assign-service-case",
                format!("Say who looks after {number}."),
                &[("number", &number)],
            )
        } else {
            title(
                "partner-file.next.do-service-case",
                format!("{assignee} looks after {number}."),
                &[("number", &number), ("assignee", &assignee)],
            )
        };
        parts.exceptions.push(Exception {
            severity: if due.as_deref().is_some_and(|due| due < today.as_str()) {
                Severity::Problem
            } else {
                Severity::Warning
            },
            record: RecordRef::new("service-case", case_id, Some(&number)),
            title: title(
                "partner-file.service-case",
                format!("Service case {number} on {serial}: {problem}"),
                &[
                    ("number", &number),
                    ("serial_number", &serial),
                    ("problem", &problem),
                ],
            ),
            next: Some(next),
            due,
        });
    }
}

// --- Both roles -------------------------------------------------------------------------------

/// Mail tied to the partner (Documents' timeline of the partner). Received mail newer than the
/// last mail sent to the partner is unanswered.
pub(super) fn mail(timeline: &Value, parts: &mut Parts) {
    let entries: Vec<Entry> = timeline
        .get("entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| serde_json::from_value::<Entry>(entry.clone()).ok())
        .filter(|entry| entry.record.kind == "mail")
        .collect();
    let instant = |at: &str| OffsetDateTime::parse(at, &Rfc3339).ok();
    let last_sent = entries
        .iter()
        .filter(|entry| entry.title.key == "mail.sent")
        .filter_map(|entry| instant(&entry.at))
        .max();
    let mut unanswered = 0;
    for found in entries {
        let state = match found.title.key.as_str() {
            "mail.received" => "received",
            "mail.sent" => "sent",
            "mail.failed" => "failed",
            _ => continue,
        };
        let open = state == "received"
            && instant(&found.at).is_some_and(|at| last_sent.is_none_or(|sent| at > sent));
        if open && unanswered < MAX_UNANSWERED {
            unanswered += 1;
            let subject = found
                .title
                .params
                .get("subject")
                .cloned()
                .unwrap_or_default();
            let received = found.at.get(..10).unwrap_or_default().to_owned();
            parts.exceptions.push(Exception {
                severity: Severity::Warning,
                record: found.record.clone(),
                title: title(
                    "partner-file.mail-unanswered",
                    format!("Mail not answered yet: {subject}"),
                    &[("subject", &subject), ("received", &received)],
                ),
                next: Some(title(
                    "partner-file.next.answer-mail",
                    "Answer the mail.".to_owned(),
                    &[],
                )),
                due: None,
            });
        }
        let mut item = found.param("state", state);
        if open {
            item = item.severity(Severity::Warning);
        }
        parts.entries.push(item);
    }
}

/// What people noted; a reminder whose day has come says so for everybody, because its author
/// may be away.
pub(super) fn notes(notes: &[Note], today: Date, parts: &mut Parts) {
    let today = today.to_string();
    for note in notes {
        let Ok(id) = note.id.parse() else { continue };
        let record = RecordRef::new("partner-note", id, None);
        let name = note.person_name.clone().unwrap_or_default();
        let text = note.short(400);
        let mut item = Entry::new(
            &record,
            "noted",
            &note.at,
            Source::User,
            "partner-file.note",
            text.clone(),
        )
        .param("text", &text);
        item.actor = Some(Actor {
            id: Some(note.person.clone()),
            name: note.person_name.clone(),
        });
        if let Some(day) = &note.remind_on {
            item = item.param("remind_on", day);
            if *day <= today {
                parts.exceptions.push(Exception {
                    severity: Severity::Warning,
                    record: record.clone(),
                    title: title(
                        "partner-file.reminder",
                        format!("Reminder: {text}"),
                        &[("text", &text)],
                    ),
                    next: Some(title(
                        "partner-file.next.reminder",
                        format!("{name} wanted to come back to it."),
                        &[("name", &name)],
                    )),
                    due: Some(day.clone()),
                });
            }
        }
        parts.entries.push(item);
    }
}

// --- Assembling and paging --------------------------------------------------------------------

fn instant(at: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(at, &Rfc3339).ok()
}

/// Problems first, then warnings; within a level the earliest due first.
pub(super) fn sort_exceptions(exceptions: &mut [Exception]) {
    exceptions.sort_by(|a, b| {
        let level = |severity: Severity| match severity {
            Severity::Problem => 0,
            Severity::Warning => 1,
            Severity::Info => 2,
        };
        level(a.severity)
            .cmp(&level(b.severity))
            .then_with(|| a.due.is_none().cmp(&b.due.is_none()))
            .then_with(|| a.due.cmp(&b.due))
    });
}

fn cursor(entry: &Entry) -> String {
    format!("{}|{}", entry.at, entry.id)
}

/// Newest first, the same entry once; the page after `before` (a cursor this endpoint gave)
/// and the cursor of the next page, if there is one.
pub(super) fn page(
    mut entries: Vec<Entry>,
    limit: usize,
    before: Option<&str>,
) -> Result<(Vec<Entry>, Option<String>), StatusCode> {
    let mut seen = std::collections::HashSet::new();
    entries.retain(|entry| seen.insert(entry.id.clone()));
    entries.sort_by(|a, b| {
        instant(&b.at)
            .cmp(&instant(&a.at))
            .then_with(|| a.id.cmp(&b.id))
    });
    let start = match before {
        None => 0,
        Some(cursor) => {
            let (at, id) = cursor.split_once('|').ok_or(StatusCode::BAD_REQUEST)?;
            let at = instant(at).ok_or(StatusCode::BAD_REQUEST)?;
            entries
                .iter()
                .position(|entry| {
                    let this = instant(&entry.at);
                    this < Some(at) || (this == Some(at) && entry.id.as_str() > id)
                })
                .unwrap_or(entries.len())
        }
    };
    let rest = entries.split_off(start);
    let more = rest.len() > limit;
    let shown: Vec<Entry> = rest.into_iter().take(limit).collect();
    let next = more.then(|| shown.last().map(cursor)).flatten();
    Ok((shown, next))
}

// --- Reading the owners -----------------------------------------------------------------------

async fn get(
    owners: &Owners,
    owner: Owner,
    path: String,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Option<Value>, Failed> {
    if !owners.serves(owner) {
        return Err(Failed::Unavailable);
    }
    match owners.get(owner, &path, scope, bearer).await {
        Ok(found) => Ok(found),
        Err(StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED) => Err(Failed::Denied),
        Err(_) => Err(Failed::Unavailable),
    }
}

/// The items of an owner list, page by page: `cursor` names the field of the next cursor.
async fn pages(
    owners: &Owners,
    owner: Owner,
    path: String,
    cursor: &str,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Vec<Value>, Failed> {
    let mut items = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut target = format!("{path}&limit={PAGE}");
        if let Some(after) = &after {
            target.push_str("&after=");
            target.extend(form_urlencoded::byte_serialize(after.as_bytes()));
        }
        let page = get(owners, owner, target, scope, bearer)
            .await?
            .ok_or(Failed::Unavailable)?;
        items.extend(
            page.get("items")
                .and_then(Value::as_array)
                .ok_or(Failed::Unavailable)?
                .iter()
                .cloned(),
        );
        match page.get(cursor).and_then(Value::as_str) {
            Some(next) => after = Some(next.to_owned()),
            None => break,
        }
    }
    Ok(items)
}

fn partner(value: &Value) -> Option<Partner> {
    Some(Partner {
        id: id(value, "/id")?,
        code: text(value, "/code")?,
        name: text(value, "/name")?,
        roles: value
            .get("roles")?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    })
}

/// Reads the partner and every part of its file the caller may read.
pub(super) async fn collect(
    owners: &Owners,
    scope: Scope,
    bearer: &HeaderValue,
    partner_id: Uuid,
    today: Date,
) -> Result<(Partner, Parts), StatusCode> {
    let found = match owners
        .get(
            Owner::MasterData,
            &format!("/v1/partners/{partner_id}"),
            scope,
            bearer,
        )
        .await
    {
        Ok(Some(found)) => found,
        Ok(None) => return Err(StatusCode::NOT_FOUND),
        Err(status @ (StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED)) => return Err(status),
        Err(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
    };
    let partner = partner(&found).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    // An owner the operator did not configure has nothing to say about the partner.
    let customer =
        owners.serves(Owner::Sales) && partner.roles.iter().any(|role| role == "customer");
    let supplier =
        owners.serves(Owner::Procurement) && partner.roles.iter().any(|role| role == "supplier");
    let (o, s, b) = (owners, scope, bearer);
    let mut parts = Parts::default();
    if let Some(store) = owners.notes() {
        match store.of(scope, partner_id).await {
            Ok(found) => notes(&found, today, &mut parts),
            Err(_) => parts.omit("notes", Reason::Unavailable),
        }
    }
    if customer {
        let (orders, board, quotations, invoices, cases) = tokio::join!(
            pages(
                o,
                Owner::Sales,
                format!("/v1/sales/order-directory/combined?customer_id={partner_id}"),
                "next_after",
                s,
                b
            ),
            get(
                o,
                Owner::Sales,
                format!("/v1/sales/board/sales-order?customer_id={partner_id}"),
                s,
                b
            ),
            pages(
                o,
                Owner::Sales,
                format!("/v1/sales/quotations?customer_id={partner_id}"),
                "next_after",
                s,
                b
            ),
            pages(
                o,
                Owner::Sales,
                format!("/v1/sales/invoices?customer_id={partner_id}"),
                "next_after",
                s,
                b
            ),
            get(
                o,
                Owner::Inventory,
                format!(
                    "/v1/inventory/service-cases?customer_id={partner_id}&state=open&order=due"
                ),
                s,
                b
            ),
        );
        match orders {
            Ok(items) => {
                self::orders(&items, &mut parts);
                history("open_orders", &items, today, ordered, &mut parts);
            }
            Err(failed) => parts.omit("orders", failed.into()),
        }
        match board {
            Ok(Some(board)) => order_exceptions(&board, &mut parts),
            Ok(None) => parts.omit("orders", Reason::Unavailable),
            Err(failed) => parts.omit("orders", failed.into()),
        }
        match quotations {
            Ok(items) => {
                self::quotations(&items, &mut parts);
                history("open_quotations", &items, today, quoted, &mut parts);
            }
            Err(failed) => parts.omit("quotations", failed.into()),
        }
        match invoices {
            Ok(items) => {
                self::invoices(&items, today, &mut parts);
                history("revenue", &items, today, invoiced, &mut parts);
            }
            Err(failed) => parts.omit("invoices", failed.into()),
        }
        match cases {
            Ok(Some(page)) if page["items"].is_array() => {
                let items = page["items"].as_array().map(Vec::as_slice);
                self::service_cases(items.unwrap_or_default(), today, &mut parts);
            }
            // Without Inventory there is no service.
            _ if !owners.serves(Owner::Inventory) => {}
            Ok(_) => parts.omit("service_cases", Reason::Unavailable),
            Err(failed) => parts.omit("service_cases", failed.into()),
        }
    }
    if supplier {
        let (orders, invoices) = tokio::join!(
            pages(
                o,
                Owner::Procurement,
                format!("/v1/procurement/order-purchase-orders?supplier_id={partner_id}"),
                "next_cursor",
                s,
                b
            ),
            pages(
                o,
                Owner::Procurement,
                format!("/v1/procurement/supplier-invoices?supplier_id={partner_id}"),
                "next_cursor",
                s,
                b
            ),
        );
        match orders {
            Ok(items) => {
                purchase_orders(&items, &mut parts);
                history("open_purchase_orders", &items, today, purchased, &mut parts);
                let delayed = delayed_orders(&items);
                let read =
                    join_all(delayed.iter().map(|order| {
                        get(o, Owner::Sales, format!("/v1/sales/orders/{order}"), s, b)
                    }))
                    .await;
                let orders: BTreeMap<Uuid, Value> = delayed
                    .into_iter()
                    .zip(read)
                    .filter_map(|(order, found)| Some((order, found.ok()??)))
                    .collect();
                delays(&items, &orders, &mut parts);
                let wanted = received(&items);
                let read = join_all(wanted.iter().map(|(order, _)| {
                    get(
                        o,
                        Owner::Inventory,
                        format!("/v1/inventory/timeline/order-purchase-order/{order}"),
                        s,
                        b,
                    )
                }))
                .await;
                let mut receipts = Vec::new();
                for ((_, due), timeline) in wanted.into_iter().zip(read) {
                    match timeline {
                        Ok(Some(timeline)) => receipts.push((due, timeline)),
                        // Inventory does not know the order: no receipt to count.
                        Ok(None) => {}
                        Err(failed) => {
                            parts.omit("goods_receipts", failed.into());
                            receipts.clear();
                            break;
                        }
                    }
                }
                if !parts
                    .omitted
                    .iter()
                    .any(|known| known.section == "goods_receipts")
                {
                    reliability(&receipts, today, &mut parts);
                }
            }
            Err(failed) => parts.omit("purchase_orders", failed.into()),
        }
        match invoices {
            Ok(items) => {
                supplier_invoices(&items, &mut parts);
                history("open_supplier_invoices", &items, today, billed, &mut parts);
            }
            Err(failed) => parts.omit("supplier_invoices", failed.into()),
        }
    }
    if !owners.serves(Owner::Documents) {
        sort_exceptions(&mut parts.exceptions);
        return Ok((partner, parts));
    }
    match get(
        o,
        Owner::Documents,
        format!("/v1/documents/timeline/partner/{partner_id}"),
        s,
        b,
    )
    .await
    {
        Ok(Some(timeline)) => mail(&timeline, &mut parts),
        Ok(None) => {}
        Err(failed) => parts.omit("mail", failed.into()),
    }
    sort_exceptions(&mut parts.exceptions);
    Ok((partner, parts))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FileQuery {
    limit: Option<usize>,
    before: Option<String>,
}

fn bearer(headers: &HeaderMap) -> Result<HeaderValue, StatusCode> {
    let mut bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?
        .clone();
    bearer.set_sensitive(true);
    Ok(bearer)
}

/// `GET /v1/workspace/partners/{id}/file`.
pub(super) async fn file(
    State(workspace): State<Arc<Workspace>>,
    headers: HeaderMap,
    Path(partner_id): Path<String>,
    query: Result<Query<FileQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<File>, StatusCode> {
    let _slot = crate::read_slot(&workspace.reads).await?;
    let scope = workspace
        .auth
        .authorize(&headers, READ)
        .map_err(crate::denial_status)?;
    let partner_id = super::canonical_id(&partner_id)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let bearer = bearer(&headers)?;
    let today = OffsetDateTime::now_utc().date();
    let (partner, parts) = collect(&workspace.owners, scope, &bearer, partner_id, today).await?;
    let (entries, next_before) = page(parts.entries, limit, query.before.as_deref())?;
    Ok(Json(File {
        partner,
        figures: parts.figures,
        exceptions: parts.exceptions,
        entries,
        next_before,
        omitted: parts.omitted,
    }))
}
