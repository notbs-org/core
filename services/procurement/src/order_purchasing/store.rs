//! Purchase orders raised for Sales orders: drafts per supplier, issue, supplier confirmation,
//! received quantities and cancellation.
//!
//! Every write runs in one transaction behind the Procurement write guard of the Sales order
//! (draft creation) or of the purchase order (issue, confirm, cancel, receipt), so concurrent
//! writes to the same target serialize. Commands carry a client `command_id`; a retry returns
//! the original result and the same ID with another intent is a conflict. Issue and
//! cancellation of an issued order append their event to the order's outbox in the same write.
use super::{
    Amount, OnOrder, Part, ProposedLine, ProposedOrder, UnresolvedPart, events, expected_date,
};
use crate::{
    Scope,
    db::{DB_TIMEOUT, TransactionError, WriteGuard, majority_collection},
    letterhead::Letterheads,
    manual_drafts::optional_id,
    partners::Supplier,
    wire::canonical_id,
};
use futures_util::TryStreamExt;
use jiff::civil::Date;
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, DateTime, Document, doc},
};
use nabs_issued_documents::IssuedDocuments;
use nabs_values::{Currency, Money, Rounding, UnitPrice, line_net};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, io};
use tokio::time::Instant;
use uuid::Uuid;

const ORDERS: &str = "order_purchase_orders";
const COMMANDS: &str = "order_purchase_commands";
const SCHEMA_VERSION: i32 = 1;
pub(crate) const MAX_PAGE: usize = 50;

mod delivery_times;
mod price_history;
pub(crate) mod timeline;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Failure {
    Invalid,
    NotFound,
    Conflict,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Draft,
    /// Sent to the supplier, nothing received yet.
    Issued,
    /// Some, not all, of the ordered quantity is received.
    PartlyReceived,
    /// Every line is received in full.
    Received,
    Cancelled,
}

impl State {
    /// Issued and still waiting for goods.
    pub(crate) fn open(self) -> bool {
        matches!(self, Self::Issued | Self::PartlyReceived)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct Line {
    #[serde(with = "canonical_id")]
    pub line_id: Uuid,
    #[serde(flatten)]
    pub line: ProposedLine,
    /// What Inventory reports as received into the warehouse for this line.
    #[serde(default)]
    pub received: Amount,
    /// The day (UTC) the line was complete, only stored: see `delivery_times`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_on: Option<String>,
    /// When the line is due, only in the API view: the supplier's confirmed date for the line,
    /// else for the order, else the expected date.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub due_date: Option<String>,
}

/// The receipt state of an issued order with these lines. Text lines are never received into
/// the warehouse, so only article lines count; an order of text lines only is received at issue.
fn receipt_state(lines: &[Line]) -> State {
    let mut stocked = lines.iter().filter(|line| line.line.part.is_some());
    if stocked
        .clone()
        .all(|line| line.received >= line.line.quantity)
    {
        State::Received
    } else if stocked.any(|line| line.received.0 > 0) {
        State::PartlyReceived
    } else {
        State::Issued
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Issued {
    /// Retain the original order when the buyer accepts revised terms.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    original_lines: Vec<Line>,
    number: String,
    issued_at: DateTime,
    #[serde(with = "canonical_id")]
    actor_id: Uuid,
    /// The actor's display name from the token at the time, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor_name: Option<String>,
    #[serde(with = "canonical_id")]
    command_id: Uuid,
    /// Orders issued before printing existed have none.
    #[serde(default)]
    printed: Printed,
}

/// What an issued order prints with, taken at issue so every print renders the same bytes.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Printed {
    /// The company profile revision of the letterhead; none if no profile was set up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub letterhead_revision: Option<u32>,
    /// The supplier's postal address; none if the supplier has no profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_address: Option<PostalAddress>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PostalAddress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact: Option<String>,
    pub street: String,
    pub postal_code: String,
    pub city: String,
    pub country: String,
    /// The supplier's document language when the order was issued, e.g. `de`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Cancelled {
    reason: String,
    cancelled_at: DateTime,
    #[serde(with = "canonical_id")]
    actor_id: Uuid,
    /// The actor's display name from the token at the time, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor_name: Option<String>,
    #[serde(with = "canonical_id")]
    command_id: Uuid,
}

/// Replaced confirmations an order keeps for its file.
const MAX_EARLIER_CONFIRMATIONS: i32 = 20;

/// The supplier's order confirmation: when it will deliver, for the order and per line.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Confirmed {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    amendments: Vec<Amendment>,
    delivery_date: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supplier_reference: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lines: Vec<ConfirmedLine>,
    /// The received mail the confirmation came with, when it came by mail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mail_id: Option<String>,
    confirmed_at: DateTime,
    #[serde(with = "canonical_id")]
    actor_id: Uuid,
    /// The actor's display name from the token at the time, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor_name: Option<String>,
    #[serde(with = "canonical_id")]
    command_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfirmedLine {
    #[serde(with = "canonical_id")]
    line_id: Uuid,
    delivery_date: String,
}

/// One event in a purchase order's outbox.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OutboxEvent {
    #[serde(with = "canonical_id")]
    pub message_id: Uuid,
    pub envelope_json: String,
    pub pending: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(rename = "_id", with = "canonical_id")]
    purchase_order_id: Uuid,
    #[serde(with = "canonical_id")]
    tenant_id: Uuid,
    #[serde(with = "canonical_id")]
    organization_id: Uuid,
    /// None for a purchase order for stock.
    #[serde(default, with = "optional_id", skip_serializing_if = "Option::is_none")]
    sales_order_id: Option<Uuid>,
    /// The Sales order a stated purchase counts for. Unlike `sales_order_id` it covers none of
    /// the order's missing parts.
    #[serde(default, with = "optional_id", skip_serializing_if = "Option::is_none")]
    for_sales_order_id: Option<Uuid>,
    revision: i32,
    state: State,
    supplier: Supplier,
    currency: Currency,
    total: Money,
    lines: Vec<Line>,
    expected_date: String,
    created_at: DateTime,
    #[serde(with = "canonical_id")]
    created_by: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issued: Option<Issued>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cancelled: Option<Cancelled>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed: Option<Confirmed>,
    /// The confirmations a later one replaced, oldest first: the order's file keeps each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier_confirmations: Vec<Confirmed>,
    /// The latest confirmed delivery date of the order or any of its lines; the due date once
    /// confirmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed_date: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    events: Vec<OutboxEvent>,
    schema_version: i32,
}

/// A purchase order as the API shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct PurchaseOrder {
    pub purchase_order_id: Uuid,
    pub purchase_order_number: Option<String>,
    /// None for a purchase order for stock.
    pub sales_order_id: Option<Uuid>,
    /// The Sales order a purchase for stock was stated for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub for_sales_order_id: Option<Uuid>,
    pub revision: i32,
    pub state: State,
    pub supplier: Supplier,
    pub currency: Currency,
    pub total: Money,
    /// When the goods are due: issue date plus the longest lead time (for a draft: if it were
    /// issued on the day it was created).
    pub expected_date: String,
    /// When the goods are due: the supplier's latest confirmed date, else the expected date.
    /// Every reader shows this one date, with due_date_source saying where it comes from.
    pub due_date: String,
    pub due_date_source: DueDateSource,
    /// Issued, not fully received and the due date has passed.
    pub overdue: bool,
    pub lines: Vec<Line>,
    pub created_at: String,
    pub issued_at: Option<String>,
    /// Who issued the order, and their display name when the token had one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issued_by: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issued_by_name: Option<String>,
    pub confirmation: Option<Confirmation>,
    pub cancellation: Option<Cancellation>,
    /// The company profile revision the order prints its letterhead from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub letterhead_revision: Option<u32>,
    #[serde(skip)]
    pub supplier_address: Option<PostalAddress>,
    /// The order's tags, on reads.
    #[serde(skip_serializing_if = "nabs_record_tags::untagged")]
    pub tags: Option<Vec<String>>,
}

/// Where an order's due date comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DueDateSource {
    /// The supplier confirmed it.
    Confirmed,
    /// Issue date plus the longest lead time; no confirmation yet.
    Expected,
}

/// The supplier's confirmation as the API shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Confirmation {
    pub delivery_date: String,
    pub supplier_reference: Option<String>,
    pub lines: Vec<LineDate>,
    /// The received mail it came with; absent when a person entered it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mail_id: Option<String>,
    pub confirmed_at: String,
    pub confirmed_by: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmed_by_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LineDate {
    #[serde(with = "canonical_id")]
    pub line_id: Uuid,
    pub delivery_date: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Cancellation {
    pub reason: String,
    pub cancelled_at: String,
    pub cancelled_by: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelled_by_name: Option<String>,
}

fn rfc3339(value: DateTime) -> Result<String, Failure> {
    value
        .try_to_rfc3339_string()
        .map_err(|_| Failure::Unavailable)
}

impl Record {
    fn consistent(&self) -> bool {
        self.schema_version == SCHEMA_VERSION
            && !self.lines.is_empty()
            && (self.state == State::Draft) == (self.issued.is_none() && self.cancelled.is_none())
            && (self.state == State::Cancelled) == self.cancelled.is_some()
            && (self.issued.is_some() || self.confirmed.is_none())
            && (self.confirmed.is_some() == self.confirmed_date.is_some())
            && self.lines.iter().all(|line| {
                line.received <= line.line.quantity
                    && (line.line.part.is_some() || line.received.0 == 0)
            })
            && (self.state == State::Cancelled
                || (self.state == State::Draft
                    && self.lines.iter().all(|line| line.received.0 == 0))
                || (self.issued.is_some() && self.state == receipt_state(&self.lines)))
    }

    /// When one line is due: the supplier's confirmed date for the line, else for the order,
    /// else the expected date.
    fn line_due(&self, line_id: Uuid) -> &str {
        match &self.confirmed {
            Some(confirmed) => confirmed
                .lines
                .iter()
                .find(|confirmed| confirmed.line_id == line_id)
                .map_or(&confirmed.delivery_date, |confirmed| {
                    &confirmed.delivery_date
                }),
            None => &self.expected_date,
        }
    }

    /// When the goods are due: the confirmed delivery date, else the expected date.
    fn due_date(&self) -> &str {
        self.confirmed_date
            .as_deref()
            .unwrap_or(&self.expected_date)
    }

    fn view(self, today: Date) -> Result<PurchaseOrder, Failure> {
        if !self.consistent() {
            return Err(Failure::Unavailable);
        }
        let overdue = self.state.open() && self.due_date() < today.to_string().as_str();
        let due_date = self.due_date().to_owned();
        let due_date_source = if self.confirmed.is_some() {
            DueDateSource::Confirmed
        } else {
            DueDateSource::Expected
        };
        let lines = self
            .lines
            .iter()
            .map(|line| Line {
                received_on: None,
                due_date: Some(self.line_due(line.line_id).to_owned()),
                ..line.clone()
            })
            .collect();
        Ok(PurchaseOrder {
            tags: None,
            purchase_order_id: self.purchase_order_id,
            purchase_order_number: self.issued.as_ref().map(|issued| issued.number.clone()),
            letterhead_revision: self
                .issued
                .as_ref()
                .and_then(|issued| issued.printed.letterhead_revision),
            supplier_address: self
                .issued
                .as_ref()
                .and_then(|issued| issued.printed.supplier_address.clone()),
            sales_order_id: self.sales_order_id,
            for_sales_order_id: self.for_sales_order_id,
            revision: self.revision,
            state: self.state,
            supplier: self.supplier,
            currency: self.currency,
            total: self.total,
            expected_date: self.expected_date,
            due_date,
            due_date_source,
            overdue,
            lines,
            created_at: rfc3339(self.created_at)?,
            issued_by: self.issued.as_ref().map(|issued| issued.actor_id),
            issued_by_name: self
                .issued
                .as_ref()
                .and_then(|issued| issued.actor_name.clone()),
            issued_at: self
                .issued
                .map(|issued| rfc3339(issued.issued_at))
                .transpose()?,
            confirmation: self
                .confirmed
                .map(|confirmed| {
                    Ok(Confirmation {
                        delivery_date: confirmed.delivery_date,
                        supplier_reference: confirmed.supplier_reference,
                        lines: confirmed
                            .lines
                            .into_iter()
                            .map(|line| LineDate {
                                line_id: line.line_id,
                                delivery_date: line.delivery_date,
                            })
                            .collect(),
                        mail_id: confirmed.mail_id,
                        confirmed_at: rfc3339(confirmed.confirmed_at)?,
                        confirmed_by: confirmed.actor_id,
                        confirmed_by_name: confirmed.actor_name,
                    })
                })
                .transpose()?,
            cancellation: self
                .cancelled
                .map(|cancelled| {
                    Ok(Cancellation {
                        reason: cancelled.reason,
                        cancelled_at: rfc3339(cancelled.cancelled_at)?,
                        cancelled_by: cancelled.actor_id,
                        cancelled_by_name: cancelled.actor_name,
                    })
                })
                .transpose()?,
        })
    }
}

/// The receipt of a draft creation command.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    #[serde(rename = "_id")]
    key: Document,
    #[serde(default, with = "optional_id", skip_serializing_if = "Option::is_none")]
    sales_order_id: Option<Uuid>,
    #[serde(with = "canonical_id")]
    actor_id: Uuid,
    purchase_order_ids: Vec<String>,
    unresolved: Vec<UnresolvedPart>,
    created_at: DateTime,
    schema_version: i32,
}

fn command_key(scope: Scope, command_id: Uuid) -> Document {
    doc! {
        "tenantId": scope.tenant_id.to_string(),
        "organizationId": scope.organization_id.to_string(),
        "commandId": command_id.to_string(),
    }
}

fn scoped(scope: Scope) -> Document {
    doc! {
        "tenantId": scope.tenant_id.to_string(),
        "organizationId": scope.organization_id.to_string(),
        "schemaVersion": SCHEMA_VERSION,
    }
}

/// Bought for this Sales order: its missing parts or what somebody stated for it.
fn for_order(id: Uuid) -> Document {
    let id = id.to_string();
    doc! {"$and": [{"$or": [{"salesOrderId": &id}, {"forSalesOrderId": &id}]}]}
}

fn open_orders(scope: Scope) -> Document {
    let mut filter = scoped(scope);
    filter.insert("state", doc! {"$in": ["issued", "partly_received"]});
    filter
}

fn overdue(today: Date) -> Document {
    let today = today.to_string();
    doc! {"$or": [
        {"confirmedDate": {"$exists": false}, "expectedDate": {"$lt": &today}},
        {"confirmedDate": {"$lt": &today}},
    ]}
}

fn unconfirmed() -> Document {
    doc! {"confirmed": {"$exists": false}}
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Attention {
    overdue: u64,
    unconfirmed: u64,
}

/// A purchase order not sent yet, to open it.
#[derive(Debug, Serialize)]
pub(crate) struct OpenDraft {
    #[serde(with = "canonical_id")]
    purchase_order_id: Uuid,
    supplier: Supplier,
}

/// What a draft creation compares, inside its transaction, with what the proposal subtracted.
pub(crate) enum Basis {
    /// The open purchase quantities of this Sales order, per part.
    Order(Uuid, HashMap<Part, OnOrder>),
    /// The open purchase quantities of these SKUs on any purchase order.
    Stock(HashMap<String, OnOrder>),
    /// A person stated the lines, maybe for a Sales order; nothing was subtracted.
    Stated(Option<Uuid>),
}

impl Basis {
    fn sales_order_id(&self) -> Option<Uuid> {
        match self {
            Self::Order(id, _) => Some(*id),
            Self::Stock(_) | Self::Stated(_) => None,
        }
    }

    fn for_sales_order_id(&self) -> Option<Uuid> {
        match self {
            Self::Stated(id) => *id,
            _ => None,
        }
    }
}

/// What a draft creation command did.
pub(crate) struct Created {
    pub replay: bool,
    pub purchase_order_ids: Vec<Uuid>,
    pub unresolved: Vec<UnresolvedPart>,
}

/// Open orders the assistant's open purchase lines consider.
pub(crate) const MAX_OPEN_ORDERS: i64 = 500;

/// Received orders the suppliers' reliability considers.
const MAX_DELIVERED: i64 = 500;

/// How one supplier delivered.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SupplierDeliveries {
    pub code: String,
    pub name: String,
    /// Orders received completely, and those of them that came by their due date.
    pub delivered: u32,
    pub on_time: u32,
    /// Open orders past their due date.
    pub overdue: u32,
}

/// An article line of an issued purchase order that still waits for goods.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OpenLine {
    pub purchase_order_id: Uuid,
    pub purchase_order_number: String,
    pub supplier: String,
    pub sku: String,
    pub name: String,
    /// Ordered and not yet received.
    pub outstanding: Amount,
    /// The confirmed delivery date of the line or order, else the expected date.
    pub due_date: String,
    pub confirmed: bool,
}

/// An open purchase order line that orders another version of an article than the current one.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct OtherVersionLine {
    pub purchase_order_id: Uuid,
    pub purchase_order_number: Option<String>,
    pub state: State,
    pub supplier: Supplier,
    pub line_id: Uuid,
    pub name: String,
    pub quantity: Amount,
    pub received: Amount,
    /// None for a line from before versions existed.
    pub article_version: Option<super::ArticleVersion>,
}

/// A list query.
#[derive(Default)]
pub(crate) struct Selection {
    pub sales_order_id: Option<Uuid>,
    pub supplier_id: Option<Uuid>,
    pub state: Option<State>,
    pub overdue: bool,
    pub unconfirmed: bool,
    pub purchase_order_number: Option<String>,
    /// Only orders with a line of this article.
    pub sku: Option<String>,
    /// Only these orders, such as the ones carrying a tag.
    pub ids: Option<Vec<String>>,
    pub after: Option<Uuid>,
    pub limit: usize,
}

/// A supplier's order confirmation as a command states it; dates are valid calendar dates.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SupplierConfirmation {
    pub amendments: Vec<Amendment>,
    pub delivery_date: Date,
    pub supplier_reference: Option<String>,
    pub lines: Vec<(Uuid, Date)>,
    /// The received mail the confirmation came with.
    pub mail_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Amendment {
    #[serde(with = "canonical_id")]
    line_id: Uuid,
    quantity: Amount,
    unit_price: UnitPrice,
}

fn revised_lines(
    record: &Record,
    confirmation: &SupplierConfirmation,
) -> Result<(Vec<Line>, Money), Failure> {
    let mut lines = record.lines.clone();
    for (i, change) in confirmation.amendments.iter().enumerate() {
        let line = lines
            .iter_mut()
            .find(|line| line.line_id == change.line_id)
            .ok_or(Failure::Invalid)?;
        let price = &change.unit_price;
        if line.line.part.is_none()
            || !change.quantity.orderable()
            || change.quantity.1 != line.line.quantity.1
            || price.currency != record.currency
            || price.amount.is_negative()
            || price.per != line.line.unit_price.per
            || !confirmation
                .lines
                .iter()
                .any(|(id, _)| *id == change.line_id)
            || confirmation.amendments[..i]
                .iter()
                .any(|a| a.line_id == change.line_id)
        {
            return Err(Failure::Invalid);
        }
        if line.line.quantity != change.quantity && line.received.0 > 0 {
            return Err(Failure::Conflict);
        }
        // The supplier's confirmed price replaces the proposal; its quantity-break notes no
        // longer describe it.
        if line.line.quantity != change.quantity || line.line.unit_price != *price {
            line.line.price_break_from = None;
            line.line.cheaper_break = None;
        }
        if line.line.quantity != change.quantity {
            line.line.packed = None;
        }
        line.line.quantity = change.quantity;
        line.line.unit_price = price.clone();
        let quantity = change.quantity.quantity().map_err(|_| Failure::Invalid)?;
        line.line.net =
            line_net(&quantity, price, Rounding::COMMERCIAL).map_err(|_| Failure::Invalid)?;
    }
    let total = Money::sum(record.currency, lines.iter().map(|l| &l.line.net))
        .map_err(|_| Failure::Invalid)?;
    Ok((lines, total))
}

pub(crate) enum Change {
    /// With the day it was ordered, when it is only recorded later.
    Issue(Printed, Option<Date>),
    Confirm(SupplierConfirmation),
    Cancel(String),
}

/// The time a step stated only by its day is kept with.
fn noon(day: Date) -> Result<DateTime, Failure> {
    day.at(12, 0, 0, 0)
        .in_tz("UTC")
        .map(|at| DateTime::from_millis(at.timestamp().as_millisecond()))
        .map_err(|_| Failure::Invalid)
}

/// What recording a receipt from Inventory did.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Received {
    Applied,
    /// The received quantities were already at least as high.
    Unchanged,
}

/// A purchase order with an unpublished event, for the relay.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Pending {
    #[serde(rename = "_id", with = "canonical_id")]
    pub purchase_order_id: Uuid,
    #[serde(with = "canonical_id")]
    pub tenant_id: Uuid,
    #[serde(with = "canonical_id")]
    pub organization_id: Uuid,
    events: Vec<OutboxEvent>,
}

impl Pending {
    /// The oldest unpublished event of the order.
    pub(crate) fn next(&self) -> Option<&OutboxEvent> {
        self.events.iter().find(|event| event.pending)
    }
}

#[derive(Clone)]
pub(crate) struct Store {
    orders: Collection<Record>,
    commands: Collection<Receipt>,
    letterheads: Letterheads,
    issued: IssuedDocuments,
    tags: nabs_record_tags::RecordTags,
}

type Tx<T> = Result<T, TransactionError<Failure>>;

/// The papers of a purchase order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Paper {
    /// The purchase order as the supplier got it.
    Issued,
    /// The same order marked as cancelled.
    Cancelled,
}

impl Paper {
    fn key(self, order: Uuid) -> String {
        match self {
            Self::Issued => format!("purchase-order/{order}"),
            Self::Cancelled => format!("purchase-order/{order}/cancelled"),
        }
    }
}

impl Record {
    /// The order as its paper shows it. What the supplier confirmed later is its answer and
    /// never part of what it was sent.
    fn on_paper(&self, paper: Paper) -> Result<PurchaseOrder, Failure> {
        let mut record = self.clone();
        record.confirmed = None;
        record.confirmed_date = None;
        if let Some(issued) = record.issued.as_mut()
            && !issued.original_lines.is_empty()
        {
            record.lines = std::mem::take(&mut issued.original_lines);
            record.total = Money::sum(record.currency, record.lines.iter().map(|l| &l.line.net))
                .map_err(|_| Failure::Unavailable)?;
        }
        if record.state != State::Cancelled && record.issued.is_some() {
            record.state = receipt_state(&record.lines);
        }
        // Being overdue is not printed, so the day does not matter.
        let mut order = record.view(Date::MIN)?;
        if paper == Paper::Issued {
            order.cancellation = None;
        }
        Ok(order)
    }
}

impl Store {
    /// A paper of the order as it was issued; a draft has none, and only a cancelled order has
    /// the cancellation.
    pub(crate) async fn paper(
        &self,
        scope: Scope,
        id: Uuid,
        paper: Option<Paper>,
    ) -> Result<(String, Vec<u8>), Failure> {
        let mut filter = scoped(scope);
        filter.insert("_id", id.to_string());
        let record = self
            .orders
            .find_one(filter)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .ok_or(Failure::NotFound)?;
        let number = record
            .issued
            .as_ref()
            .map(|issued| issued.number.clone())
            .ok_or(Failure::Conflict)?;
        let paper = paper.unwrap_or(match record.state {
            State::Cancelled => Paper::Cancelled,
            _ => Paper::Issued,
        });
        Ok((number, self.kept(scope, &record, paper).await?))
    }

    /// The stored paper. One issued before papers were stored is rendered once more and kept.
    async fn kept(&self, scope: Scope, record: &Record, paper: Paper) -> Result<Vec<u8>, Failure> {
        let owner = (scope.tenant_id, scope.organization_id);
        let key = paper.key(record.purchase_order_id);
        if let Some(content) = self
            .issued
            .get(owner, &key)
            .await
            .map_err(|_| Failure::Unavailable)?
        {
            return Ok(content);
        }
        let content = self.render(scope, record, paper).await?;
        self.issued
            .keep(owner, &key, content)
            .await
            .map_err(|_| Failure::Unavailable)
    }

    async fn render(
        &self,
        scope: Scope,
        record: &Record,
        paper: Paper,
    ) -> Result<Vec<u8>, Failure> {
        let order = record.on_paper(paper)?;
        let letterhead = self
            .letterheads
            .printed(scope, order.letterhead_revision)
            .await
            .map_err(|_| Failure::Unavailable)?;
        super::document::render(&order, letterhead.as_ref()).ok_or(Failure::Conflict)
    }

    /// Keeps the papers issued before Procurement stored them, once after the update.
    pub(crate) async fn keep_earlier_papers(&self) -> Result<(), mongodb::error::Error> {
        if self.issued.complete().await? {
            return Ok(());
        }
        let (mut kept, mut failed) = (0_u64, 0_u64);
        let mut orders = self
            .orders
            .find(doc! { "issued": { "$exists": true } })
            .await?;
        while orders.advance().await? {
            let record: Record = orders.deserialize_current()?;
            let scope = Scope {
                tenant_id: record.tenant_id,
                organization_id: record.organization_id,
            };
            let cancelled = (record.state == State::Cancelled).then_some(Paper::Cancelled);
            for paper in [Some(Paper::Issued), cancelled].into_iter().flatten() {
                match self.kept(scope, &record, paper).await {
                    Ok(_) => kept += 1,
                    Err(_) => failed += 1,
                }
            }
        }
        tracing::info!(
            kept,
            failed,
            "Procurement keeps the documents issued before"
        );
        // What failed is tried again at the next start, or when somebody opens it.
        if failed == 0 {
            self.issued.mark_complete().await?;
        }
        Ok(())
    }

    pub(crate) async fn open(db: &Database) -> io::Result<Self> {
        let orders: Collection<Record> = db.collection_with_options(ORDERS, majority_collection());
        let index = |keys| IndexModel::builder().keys(keys).build();
        orders
            .create_indexes([
                index(doc! {"tenantId": 1, "organizationId": 1, "salesOrderId": 1, "_id": 1}),
                index(doc! {"tenantId": 1, "organizationId": 1, "forSalesOrderId": 1, "_id": 1}),
                index(doc! {"tenantId": 1, "organizationId": 1, "state": 1, "expectedDate": 1}),
                index(doc! {"tenantId": 1, "organizationId": 1, "supplier.id": 1, "_id": 1}),
                index(doc! {"tenantId": 1, "organizationId": 1, "createdAt": -1, "_id": -1}),
                index(doc! {"tenantId": 1, "organizationId": 1, "state": 1, "confirmedDate": 1}),
                index(doc! {"tenantId": 1, "organizationId": 1, "issued.number": 1}),
                index(doc! {"tenantId": 1, "organizationId": 1, "lines.sku": 1, "issued.issuedAt": -1}),
                index(doc! {
                    "tenantId": 1, "organizationId": 1, "lines.sku": 1, "issued.issuedAt": -1, "_id": -1,
                }),
                IndexModel::builder()
                    .keys(doc! {"events.pending": 1, "_id": 1})
                    .options(
                        mongodb::options::IndexOptions::builder()
                            .partial_filter_expression(doc! {"events.pending": true})
                            .build(),
                    )
                    .build(),
            ])
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| {
                io::Error::other("Cannot initialize Procurement order purchase indexes")
            })?;
        crate::db::ensure_collection(db, COMMANDS)
            .await
            .map_err(|_| {
                io::Error::other("Cannot initialize Procurement order purchase commands")
            })?;
        let tags = nabs_record_tags::RecordTags::open(db, "purchase_order")
            .await
            .map_err(|_| io::Error::other("Cannot initialize Procurement purchase order tags"))?;
        let issued = IssuedDocuments::open(db)
            .await
            .map_err(|_| io::Error::other("Cannot initialize Procurement issued documents"))?;
        Ok(Self {
            orders,
            commands: db.collection_with_options(COMMANDS, majority_collection()),
            letterheads: Letterheads::open(db).await?,
            issued,
            tags,
        })
    }

    pub(crate) fn tags(&self) -> &nabs_record_tags::RecordTags {
        &self.tags
    }

    /// Adds each order's tags with one read.
    pub(crate) async fn with_tags(
        &self,
        scope: Scope,
        orders: &mut [PurchaseOrder],
    ) -> Result<(), Failure> {
        let mut tags = self
            .tags
            .of(
                scope.tenant_id,
                scope.organization_id,
                orders
                    .iter()
                    .map(|order| order.purchase_order_id.to_string()),
            )
            .await
            .map_err(|_| Failure::Unavailable)?;
        for order in orders {
            order.tags = Some(
                tags.remove(&order.purchase_order_id.to_string())
                    .unwrap_or_default(),
            );
        }
        Ok(())
    }

    /// The ids among `ids` of purchase orders in the scope.
    pub(crate) async fn existing(
        &self,
        scope: Scope,
        ids: Vec<String>,
    ) -> mongodb::error::Result<Vec<String>> {
        let mut filter = scoped(scope);
        filter.insert("_id", doc! {"$in": ids});
        let mut cursor = self
            .orders
            .clone_with_type::<Document>()
            .find(filter)
            .projection(doc! {"_id": 1})
            .max_time(DB_TIMEOUT)
            .await?;
        let mut found = Vec::new();
        while cursor.advance().await? {
            if let Ok(id) = cursor.deserialize_current()?.get_str("_id") {
                found.push(id.to_owned());
            }
        }
        Ok(found)
    }

    fn open_filter(scope: Scope, sales_order_id: Uuid) -> Document {
        let mut filter = scoped(scope);
        filter.insert("salesOrderId", sales_order_id.to_string());
        filter.insert(
            "state",
            doc! {"$in": ["draft", "issued", "partly_received"]},
        );
        filter
    }

    fn sum(records: &[Record]) -> Result<HashMap<Part, OnOrder>, Failure> {
        let mut open: HashMap<Part, OnOrder> = HashMap::new();
        for record in records {
            for line in &record.lines {
                let Some(part) = &line.line.part else {
                    continue;
                };
                let entry = open.entry(part.clone()).or_default();
                let (field, open) = match record.state {
                    State::Draft => (&mut entry.drafted, line.line.quantity),
                    // What is received is in the warehouse, not on order any more.
                    State::Issued | State::PartlyReceived => {
                        (&mut entry.ordered, line.line.quantity.less(line.received))
                    }
                    State::Received | State::Cancelled => continue,
                };
                // An article counted in another unit since: what comes in the old one covers
                // nothing of what is needed now.
                if field.0 != 0 && field.1 != open.1 {
                    continue;
                }
                *field = field.checked_add(open).ok_or(Failure::Unavailable)?;
            }
        }
        Ok(open)
    }

    /// What this Sales order's draft and issued purchase orders cover, per part.
    pub(crate) async fn on_order(
        &self,
        scope: Scope,
        sales_order_id: Uuid,
    ) -> Result<HashMap<Part, OnOrder>, Failure> {
        let records: Vec<Record> = self
            .orders
            .find(Self::open_filter(scope, sales_order_id))
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)?;
        Self::sum(&records)
    }

    fn stock_filter(scope: Scope, skus: &[String]) -> Document {
        let mut filter = scoped(scope);
        filter.insert("lines.sku", doc! {"$in": skus});
        filter.insert(
            "state",
            doc! {"$in": ["draft", "issued", "partly_received"]},
        );
        filter
    }

    /// Still to come per SKU, any revision, on the draft and issued purchase orders of any Sales
    /// order or for stock.
    fn sum_by_sku(
        records: &[Record],
        skus: &[String],
    ) -> Result<HashMap<String, OnOrder>, Failure> {
        let mut open: HashMap<String, OnOrder> = HashMap::new();
        for (part, totals) in Self::sum(records)? {
            if skus.contains(&part.sku) {
                let entry = open.entry(part.sku).or_default();
                for (sum, more) in [
                    (&mut entry.drafted, totals.drafted),
                    (&mut entry.ordered, totals.ordered),
                ] {
                    if sum.0 != 0 && sum.1 != more.1 {
                        continue;
                    }
                    *sum = sum.checked_add(more).ok_or(Failure::Unavailable)?;
                }
            }
        }
        Ok(open)
    }

    /// What all open purchase orders still bring of these SKUs.
    pub(crate) async fn on_order_by_sku(
        &self,
        scope: Scope,
        skus: &[String],
    ) -> Result<HashMap<String, OnOrder>, Failure> {
        let records: Vec<Record> = self
            .orders
            .find(Self::stock_filter(scope, skus))
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)?;
        Self::sum_by_sku(&records, skus)
    }

    /// The drafts that would bring any of these SKUs, oldest first.
    pub(crate) async fn drafts_of(
        &self,
        scope: Scope,
        skus: &[String],
    ) -> Result<Vec<OpenDraft>, Failure> {
        if skus.is_empty() {
            return Ok(Vec::new());
        }
        let mut filter = Self::stock_filter(scope, skus);
        filter.insert("state", "draft");
        let records: Vec<Record> = self
            .orders
            .find(filter)
            .sort(doc! {"createdAt": 1, "_id": 1})
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)?;
        Ok(records
            .into_iter()
            .map(|record| OpenDraft {
                purchase_order_id: record.purchase_order_id,
                supplier: record.supplier,
            })
            .collect())
    }

    async fn basis_in(&self, scope: Scope, basis: &Basis, session: &mut ClientSession) -> Tx<bool> {
        let filter = match basis {
            Basis::Order(sales_order_id, _) => Self::open_filter(scope, *sales_order_id),
            Basis::Stock(open) => {
                let skus: Vec<String> = open.keys().cloned().collect();
                Self::stock_filter(scope, &skus)
            }
            Basis::Stated(_) => return Ok(true),
        };
        let records: Vec<Record> = self
            .orders
            .find(filter)
            .session(&mut *session)
            .await?
            .stream(&mut *session)
            .try_collect()
            .await?;
        Ok(match basis {
            Basis::Order(_, open) => Self::sum(&records).map_err(TransactionError::Rule)? == *open,
            Basis::Stock(open) => {
                let skus: Vec<String> = open.keys().cloned().collect();
                let now = Self::sum_by_sku(&records, &skus).map_err(TransactionError::Rule)?;
                // A draft sent meanwhile covers the same pieces.
                skus.iter().all(|sku| {
                    now.get(sku).copied().unwrap_or_default().total() == open[sku].total()
                })
            }
            Basis::Stated(_) => true,
        })
    }

    /// A replayed draft creation, if this command was already applied.
    pub(crate) async fn created(
        &self,
        scope: Scope,
        actor_id: Uuid,
        sales_order_id: Option<Uuid>,
        command_id: Uuid,
    ) -> Result<Option<Created>, Failure> {
        let receipt = self
            .commands
            .find_one(doc! {"_id": command_key(scope, command_id)})
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?;
        receipt
            .map(|receipt| replayed(receipt, actor_id, sales_order_id))
            .transpose()
    }

    /// Creates one draft per proposed purchase order. `basis` is what the proposal subtracted
    /// as already on order; if another command changed it meanwhile, nothing is created.
    pub(crate) async fn create_drafts(
        &self,
        guard: &WriteGuard,
        (scope, actor_id, command_id): (Scope, Uuid, Uuid),
        basis: Basis,
        proposal: (Vec<ProposedOrder>, Vec<UnresolvedPart>),
        deadline: Instant,
    ) -> Result<Created, Failure> {
        // Drafts for stock serialize on one key per organization.
        let key = basis.sales_order_id().unwrap_or(Uuid::nil());
        let context = (self, scope, actor_id, command_id, basis, proposal);
        guard
            .write(
                (scope, key),
                deadline,
                Failure::Unavailable,
                &context,
                |context, session| Box::pin(Self::apply_create(context, session)),
            )
            .await
    }

    #[allow(clippy::type_complexity)]
    async fn apply_create(
        (store, scope, actor_id, command_id, basis, (orders, unresolved)): &(
            &Self,
            Scope,
            Uuid,
            Uuid,
            Basis,
            (Vec<ProposedOrder>, Vec<UnresolvedPart>),
        ),
        session: &mut ClientSession,
    ) -> Tx<Created> {
        let key = command_key(*scope, *command_id);
        if let Some(receipt) = store
            .commands
            .find_one(doc! {"_id": &key})
            .session(&mut *session)
            .await?
        {
            return replayed(receipt, *actor_id, basis.sales_order_id())
                .map_err(TransactionError::Rule);
        }
        if !store.basis_in(*scope, basis, session).await? {
            return Err(TransactionError::Rule(Failure::Conflict));
        }
        let sales_order_id = basis.sales_order_id();
        let now = DateTime::now();
        let mut ids = Vec::with_capacity(orders.len());
        for order in orders {
            let id = Uuid::new_v4();
            let record = Record {
                purchase_order_id: id,
                tenant_id: scope.tenant_id,
                organization_id: scope.organization_id,
                sales_order_id,
                for_sales_order_id: basis.for_sales_order_id(),
                revision: 1,
                state: State::Draft,
                supplier: order.supplier.clone(),
                currency: order.currency,
                total: order.total,
                lines: order
                    .lines
                    .iter()
                    .map(|line| Line {
                        line_id: Uuid::new_v4(),
                        line: line.clone(),
                        received: Amount(0, line.quantity.1),
                        received_on: None,
                        due_date: None,
                    })
                    .collect(),
                expected_date: order.expected_date.clone(),
                created_at: now,
                created_by: *actor_id,
                issued: None,
                cancelled: None,
                confirmed: None,
                earlier_confirmations: Vec::new(),
                confirmed_date: None,
                events: Vec::new(),
                schema_version: SCHEMA_VERSION,
            };
            store
                .orders
                .insert_one(&record)
                .session(&mut *session)
                .await?;
            ids.push(id);
        }
        let receipt = Receipt {
            key,
            sales_order_id,
            actor_id: *actor_id,
            purchase_order_ids: ids.iter().map(Uuid::to_string).collect(),
            unresolved: unresolved.clone(),
            created_at: now,
            schema_version: SCHEMA_VERSION,
        };
        store
            .commands
            .insert_one(&receipt)
            .session(&mut *session)
            .await?;
        Ok(Created {
            replay: false,
            purchase_order_ids: ids,
            unresolved: receipt.unresolved,
        })
    }

    pub(crate) async fn get(
        &self,
        scope: Scope,
        id: Uuid,
        today: Date,
    ) -> Result<PurchaseOrder, Failure> {
        let mut filter = scoped(scope);
        filter.insert("_id", id.to_string());
        self.orders
            .find_one(filter)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .ok_or(Failure::NotFound)?
            .view(today)
    }

    /// When the open lines of these issued purchase orders are due, per (order, line): the
    /// supplier's confirmed date for the line, else for the order, else the expected date.
    /// `true` marks a confirmed date. Orders that are not open are left out.
    pub(crate) async fn due_dates(
        &self,
        scope: Scope,
        ids: &[Uuid],
    ) -> Result<HashMap<(Uuid, Uuid), (String, bool)>, Failure> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut filter = scoped(scope);
        let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        filter.insert("_id", doc! {"$in": ids});
        filter.insert("state", doc! {"$in": ["issued", "partly_received"]});
        let records: Vec<Record> = self
            .orders
            .find(filter)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let mut due = HashMap::new();
        for record in records {
            if !record.consistent() {
                return Err(Failure::Unavailable);
            }
            for line in &record.lines {
                due.insert(
                    (record.purchase_order_id, line.line_id),
                    (
                        record.line_due(line.line_id).to_owned(),
                        record.confirmed.is_some(),
                    ),
                );
            }
        }
        Ok(due)
    }

    /// The article lines of open purchase orders that still wait for goods, at most
    /// [`MAX_OPEN_ORDERS`] orders with the earliest expected dates.
    pub(crate) async fn open_lines(&self, scope: Scope) -> Result<Vec<OpenLine>, Failure> {
        let records: Vec<Record> = self
            .orders
            .find(open_orders(scope))
            .sort(doc! {"expectedDate": 1, "_id": 1})
            .limit(MAX_OPEN_ORDERS)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let mut open = Vec::new();
        for record in records {
            if !record.consistent() {
                return Err(Failure::Unavailable);
            }
            let Some(issued) = &record.issued else {
                return Err(Failure::Unavailable);
            };
            for line in &record.lines {
                let Some(part) = &line.line.part else {
                    continue;
                };
                let outstanding = line.line.quantity.less(line.received);
                if outstanding.0 == 0 {
                    continue;
                }
                open.push(OpenLine {
                    purchase_order_id: record.purchase_order_id,
                    purchase_order_number: issued.number.clone(),
                    supplier: record.supplier.name.clone(),
                    sku: part.sku.clone(),
                    name: line.line.name.clone(),
                    outstanding,
                    due_date: record.line_due(line.line_id).to_owned(),
                    confirmed: record.confirmed.is_some(),
                });
            }
        }
        Ok(open)
    }

    /// Per supplier: how many of its completely received orders came on time, by the last goods
    /// receipt, and how many open orders are overdue. The most recently issued received orders
    /// count, at most [`MAX_DELIVERED`].
    pub(crate) async fn supplier_deliveries(
        &self,
        scope: Scope,
        today: Date,
    ) -> Result<Vec<SupplierDeliveries>, Failure> {
        let mut received = scoped(scope);
        received.insert("state", "received");
        let mut late = open_orders(scope);
        late.extend(overdue(today));
        let mut suppliers: HashMap<Uuid, SupplierDeliveries> = HashMap::new();
        for (filter, limit) in [(received, MAX_DELIVERED), (late, MAX_OPEN_ORDERS)] {
            let records: Vec<Record> = self
                .orders
                .find(filter)
                .sort(doc! {"issued.issuedAt": -1, "_id": 1})
                .limit(limit)
                .max_time(DB_TIMEOUT)
                .await
                .map_err(|_| Failure::Unavailable)?
                .try_collect()
                .await
                .map_err(|_| Failure::Unavailable)?;
            for record in records {
                if !record.consistent() {
                    return Err(Failure::Unavailable);
                }
                let entry =
                    suppliers
                        .entry(record.supplier.id)
                        .or_insert_with(|| SupplierDeliveries {
                            code: record.supplier.code.clone(),
                            name: record.supplier.name.clone(),
                            delivered: 0,
                            on_time: 0,
                            overdue: 0,
                        });
                if record.state.open() {
                    entry.overdue += 1;
                } else if let Some(last) = record
                    .lines
                    .iter()
                    .filter_map(|line| line.received_on.as_deref())
                    .max()
                {
                    entry.delivered += 1;
                    entry.on_time += u32::from(last <= record.due_date());
                }
            }
        }
        Ok(suppliers.into_values().collect())
    }

    /// Count orders, not lines. Both facets see the same open orders, without a page or
    /// assistant row limit. MongoDB's $count emits an empty array for a facet with no matches.
    pub(crate) async fn attention(&self, scope: Scope, today: Date) -> Result<Attention, Failure> {
        self.orders
            .aggregate([
                doc! {"$match": open_orders(scope)},
                doc! {"$facet": {
                    "overdue": [{"$match": overdue(today)}, {"$count": "n"}],
                    "unconfirmed": [{"$match": unconfirmed()}, {"$count": "n"}],
                }},
                doc! {"$project": {
                    "overdue": {"$ifNull": [{"$first": "$overdue.n"}, 0]},
                    "unconfirmed": {"$ifNull": [{"$first": "$unconfirmed.n"}, 0]},
                }},
            ])
            .with_type::<Attention>()
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_next()
            .await
            .map_err(|_| Failure::Unavailable)?
            .ok_or(Failure::Unavailable)
    }

    /// One page, newest first, plus one more row if there is a next page.
    pub(crate) async fn list(
        &self,
        scope: Scope,
        selection: &Selection,
        today: Date,
    ) -> Result<Vec<PurchaseOrder>, Failure> {
        let mut filter = if selection.overdue || selection.unconfirmed {
            if selection.state.is_some_and(|state| !state.open()) {
                return Ok(Vec::new());
            }
            open_orders(scope)
        } else {
            scoped(scope)
        };
        if let Some(id) = selection.sales_order_id {
            filter.extend(for_order(id));
        }
        if let Some(id) = selection.supplier_id {
            filter.insert("supplier.id", id.to_string());
        }
        if let Some(number) = &selection.purchase_order_number {
            filter.insert("issued.number", number);
        }
        if let Some(sku) = &selection.sku {
            filter.insert("lines.sku", sku);
        }
        if selection.overdue {
            filter.extend(overdue(today));
        }
        if selection.unconfirmed {
            filter.extend(unconfirmed());
        }
        if let Some(state) = selection.state {
            filter.insert(
                "state",
                bson::to_bson(&state).map_err(|_| Failure::Unavailable)?,
            );
        }
        if let Some(ids) = &selection.ids {
            filter.insert("_id", doc! {"$in": ids});
        }
        if let Some(after) = selection.after {
            let mut last = scoped(scope);
            last.insert("_id", after.to_string());
            let Some(last) = self
                .orders
                .find_one(last)
                .max_time(DB_TIMEOUT)
                .await
                .map_err(|_| Failure::Unavailable)?
            else {
                return Ok(Vec::new());
            };
            filter.insert(
                "$and",
                vec![doc! {"$or": [
                    {"createdAt": {"$lt": last.created_at}},
                    {"createdAt": last.created_at, "_id": {"$lt": after.to_string()}},
                ]}],
            );
        }
        let records: Vec<Record> = self
            .orders
            .find(filter)
            .sort(doc! {"createdAt": -1, "_id": -1})
            .limit(selection.limit as i64 + 1)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)?;
        records
            .into_iter()
            .map(|record| record.view(today))
            .collect()
    }

    /// The open lines (draft, issued or partly received orders) of this SKU that order another
    /// version than `version_id`, or no version (lines from before versions existed), and
    /// whether more than `MAX_OPEN_ORDERS` orders had to be left out.
    pub(crate) async fn other_version_lines(
        &self,
        scope: Scope,
        sku: &str,
        version_id: Uuid,
        today: Date,
    ) -> Result<(Vec<OtherVersionLine>, bool), Failure> {
        let records: Vec<Record> = self
            .orders
            .find(Self::stock_filter(scope, &[sku.to_owned()]))
            .sort(doc! {"_id": 1})
            .limit(MAX_OPEN_ORDERS + 1)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let truncated = records.len() > MAX_OPEN_ORDERS as usize;
        let mut lines = Vec::new();
        for record in records.into_iter().take(MAX_OPEN_ORDERS as usize) {
            let order = record.view(today)?;
            for line in &order.lines {
                let ordered = &line.line;
                if ordered.part.as_ref().is_none_or(|part| part.sku != sku)
                    || ordered
                        .article_version
                        .as_ref()
                        .is_some_and(|version| version.version_id == version_id)
                    || (order.state != State::Draft && line.received >= ordered.quantity)
                {
                    continue;
                }
                lines.push(OtherVersionLine {
                    purchase_order_id: order.purchase_order_id,
                    purchase_order_number: order.purchase_order_number.clone(),
                    state: order.state,
                    supplier: order.supplier.clone(),
                    line_id: line.line_id,
                    name: ordered.name.clone(),
                    quantity: ordered.quantity,
                    received: line.received,
                    article_version: ordered.article_version.clone(),
                });
            }
        }
        Ok((lines, truncated))
    }

    /// Issues a draft (assigning its number) or cancels a draft or issued order.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn change(
        &self,
        guard: &WriteGuard,
        numbers: &crate::numbers::Numbers,
        scope: Scope,
        (actor_id, actor_name): (Uuid, Option<String>),
        id: Uuid,
        command_id: Uuid,
        expected_revision: i32,
        change: Change,
        today: Date,
        deadline: Instant,
    ) -> Result<PurchaseOrder, Failure> {
        if matches!(change, Change::Issue(..)) {
            numbers
                .ensure_numbers(scope)
                .await
                .map_err(|_| Failure::Unavailable)?;
        }
        let context = (
            self,
            numbers,
            scope,
            (actor_id, actor_name),
            id,
            command_id,
            expected_revision,
            change,
            today,
        );
        guard
            .write(
                (scope, id),
                deadline,
                Failure::Unavailable,
                &context,
                |context, session| Box::pin(Self::apply_change(context, session)),
            )
            .await
    }

    #[allow(clippy::type_complexity)]
    async fn apply_change(
        (
            store,
            numbers,
            scope,
            (actor_id, actor_name),
            id,
            command_id,
            expected_revision,
            change,
            today,
        ): &(
            &Self,
            &crate::numbers::Numbers,
            Scope,
            (Uuid, Option<String>),
            Uuid,
            Uuid,
            i32,
            Change,
            Date,
        ),
        session: &mut ClientSession,
    ) -> Tx<PurchaseOrder> {
        let mut filter = scoped(*scope);
        filter.insert("_id", id.to_string());
        let record = store
            .orders
            .find_one(filter.clone())
            .session(&mut *session)
            .await?
            .ok_or(TransactionError::Rule(Failure::NotFound))?;
        let rule = TransactionError::Rule;
        if !record.consistent() {
            return Err(rule(Failure::Unavailable));
        }
        // A retry of the command that made the current state returns it unchanged.
        let applied = match change {
            Change::Issue(..) => record.issued.as_ref().map(|i| (i.command_id, i.actor_id)),
            Change::Confirm(_) => record
                .confirmed
                .as_ref()
                .map(|c| (c.command_id, c.actor_id)),
            Change::Cancel(_) => record
                .cancelled
                .as_ref()
                .map(|c| (c.command_id, c.actor_id)),
        };
        if let Some((applied_command, applied_actor)) = applied
            && applied_command == *command_id
        {
            if applied_actor != *actor_id {
                return Err(rule(Failure::Conflict));
            }
            if let (Change::Confirm(request), Some(saved)) = (change, &record.confirmed)
                && (saved.amendments != request.amendments
                    || saved.delivery_date != request.delivery_date.to_string()
                    || saved.supplier_reference != request.supplier_reference
                    || saved.mail_id != request.mail_id
                    || saved.lines.len() != request.lines.len()
                    || saved
                        .lines
                        .iter()
                        .zip(&request.lines)
                        .any(|(line, (id, date))| {
                            line.line_id != *id || line.delivery_date != date.to_string()
                        }))
            {
                return Err(rule(Failure::Conflict));
            }
            return record.view(*today).map_err(rule);
        }
        if record.revision != *expected_revision {
            return Err(rule(Failure::Conflict));
        }
        let now = DateTime::now();
        let revision = record
            .revision
            .checked_add(1)
            .ok_or(rule(Failure::Conflict))?;
        let update = match change {
            Change::Issue(printed, issued_on) => {
                if record.state != State::Draft {
                    return Err(rule(Failure::Conflict));
                }
                let lead = record
                    .lines
                    .iter()
                    .map(|line| line.line.lead_time_days)
                    .max()
                    .unwrap_or(0);
                let expected = expected_date(issued_on.unwrap_or(*today), lead)
                    .ok_or(rule(Failure::Invalid))?
                    .to_string();
                let number = numbers
                    .next_number(*scope, session)
                    .await?
                    .ok_or(rule(Failure::Unavailable))?;
                // Inventory expects only article lines; text lines are never stocked.
                let lines: Vec<_> = record
                    .lines
                    .iter()
                    .filter_map(events::IssuedLine::of)
                    .collect();
                let event = if lines.is_empty() {
                    None
                } else {
                    Some(
                        events::Change::Issued(events::PurchaseOrderIssued {
                            purchase_order_id: record.purchase_order_id,
                            purchase_order_number: number.clone(),
                            revision,
                            sales_order_id: record.sales_order_id,
                            supplier_id: record.supplier.id,
                            expected_date: expected.clone(),
                            lines,
                        })
                        .event(*scope, *actor_id)
                        .map_err(|_| rule(Failure::Unavailable))?,
                    )
                };
                let issued = Issued {
                    original_lines: Vec::new(),
                    number,
                    issued_at: match issued_on {
                        Some(day) => noon(*day).map_err(rule)?,
                        None => now,
                    },
                    actor_id: *actor_id,
                    actor_name: actor_name.clone(),
                    command_id: *command_id,
                    printed: printed.clone(),
                };
                let state = match receipt_state(&record.lines) {
                    State::Received => "received",
                    _ => "issued",
                };
                let mut update = doc! {
                    "$set": {
                        "state": state, "revision": revision, "expectedDate": expected,
                        "issued": bson::to_bson(&issued).map_err(|_| rule(Failure::Unavailable))?,
                    },
                };
                if let Some(event) = event {
                    update.insert("$push", doc! {"events": outbox(event).map_err(rule)?});
                }
                update
            }
            Change::Confirm(confirmation) => {
                if !record.state.open() {
                    return Err(rule(Failure::Conflict));
                }
                let confirmed = confirm(
                    &record,
                    confirmation,
                    now,
                    (*actor_id, actor_name.clone()),
                    *command_id,
                )
                .map_err(rule)?;
                let latest = confirmation
                    .lines
                    .iter()
                    .map(|(_, date)| *date)
                    .chain([confirmation.delivery_date])
                    .max()
                    .unwrap_or(confirmation.delivery_date);
                let mut set = doc! {
                    "revision": revision, "confirmedDate": latest.to_string(),
                    "confirmed": bson::to_bson(&confirmed).map_err(|_| rule(Failure::Unavailable))?,
                };
                let mut update = Document::new();
                let mut push = Document::new();
                // The replaced confirmation stays in the file; the newest few are enough.
                if let Some(earlier) = &record.confirmed {
                    push.insert(
                        "earlierConfirmations",
                        doc! {
                            "$each": [bson::to_bson(earlier).map_err(|_| rule(Failure::Unavailable))?],
                            "$slice": -MAX_EARLIER_CONFIRMATIONS,
                        },
                    );
                }
                let issued = record.issued.as_ref().ok_or(rule(Failure::Conflict))?;
                let (lines, total) = revised_lines(&record, confirmation).map_err(rule)?;
                if !confirmation.amendments.is_empty() {
                    if issued.original_lines.is_empty() {
                        set.insert(
                            "issued.originalLines",
                            bson::to_bson(&record.lines).map_err(|_| rule(Failure::Unavailable))?,
                        );
                    }
                    set.insert(
                        "lines",
                        bson::to_bson(&lines).map_err(|_| rule(Failure::Unavailable))?,
                    );
                    set.insert(
                        "total",
                        bson::to_bson(&total).map_err(|_| rule(Failure::Unavailable))?,
                    );
                }
                // Inventory expects the article lines on the confirmed date from now on.
                let lines: Vec<_> = lines.iter().filter_map(events::IssuedLine::of).collect();
                if !lines.is_empty() {
                    let event = events::Change::Amended(events::PurchaseOrderIssued {
                        purchase_order_id: record.purchase_order_id,
                        purchase_order_number: issued.number.clone(),
                        revision,
                        sales_order_id: record.sales_order_id,
                        supplier_id: record.supplier.id,
                        expected_date: latest.to_string(),
                        lines,
                    })
                    .event(*scope, *actor_id)
                    .map_err(|_| rule(Failure::Invalid))?;
                    push.insert("events", outbox(event).map_err(rule)?);
                }
                update.insert("$set", set);
                if !push.is_empty() {
                    update.insert("$push", push);
                }
                update
            }
            Change::Cancel(reason) => {
                if matches!(record.state, State::Cancelled | State::Received) {
                    return Err(rule(Failure::Conflict));
                }
                let cancelled = Cancelled {
                    reason: reason.clone(),
                    cancelled_at: now,
                    actor_id: *actor_id,
                    actor_name: actor_name.clone(),
                    command_id: *command_id,
                };
                let mut update = doc! {"$set": {
                    "state": "cancelled", "revision": revision,
                    "cancelled": bson::to_bson(&cancelled).map_err(|_| rule(Failure::Unavailable))?,
                }};
                // Only an issued order was announced; a draft is cancelled silently.
                if record.state.open() {
                    let event = events::Change::Cancelled(events::PurchaseOrderCancelled {
                        purchase_order_id: record.purchase_order_id,
                        purchase_order_number: record
                            .issued
                            .as_ref()
                            .map(|issued| issued.number.clone())
                            .ok_or(rule(Failure::Unavailable))?,
                        revision,
                        reason: reason.clone(),
                    })
                    .event(*scope, *actor_id)
                    .map_err(|_| rule(Failure::Unavailable))?;
                    update.insert("$push", doc! {"events": outbox(event).map_err(rule)?});
                }
                update
            }
        };
        filter.insert("revision", record.revision);
        let updated = store
            .orders
            .find_one_and_update(filter, update)
            .return_document(mongodb::options::ReturnDocument::After)
            .session(&mut *session)
            .await?
            .ok_or(rule(Failure::Conflict))?;
        let paper = match change {
            Change::Issue(..) => Some(Paper::Issued),
            Change::Cancel(_) if updated.issued.is_some() => Some(Paper::Cancelled),
            _ => None,
        };
        if let Some(paper) = paper {
            let content = store.render(*scope, &updated, paper).await.map_err(rule)?;
            store
                .issued
                .issue(
                    session,
                    (scope.tenant_id, scope.organization_id),
                    &paper.key(updated.purchase_order_id),
                    content,
                )
                .await?;
        }
        updated.view(*today).map_err(rule)
    }
}

impl Store {
    /// Records the received totals Inventory reports for lines of an issued order. Totals only
    /// grow, so a repeated or older report changes nothing.
    pub(crate) async fn record_receipt(
        &self,
        guard: &WriteGuard,
        scope: Scope,
        id: Uuid,
        totals: Vec<events::ReceivedLine>,
        on: Date,
        deadline: Instant,
    ) -> Result<Received, Failure> {
        let context = (self, scope, id, totals, on);
        guard
            .write(
                (scope, id),
                deadline,
                Failure::Unavailable,
                &context,
                |context, session| Box::pin(Self::apply_receipt(context, session)),
            )
            .await
    }

    async fn apply_receipt(
        (store, scope, id, totals, on): &(&Self, Scope, Uuid, Vec<events::ReceivedLine>, Date),
        session: &mut ClientSession,
    ) -> Tx<Received> {
        let rule = TransactionError::Rule;
        let mut filter = scoped(*scope);
        filter.insert("_id", id.to_string());
        let mut record = store
            .orders
            .find_one(filter.clone())
            .session(&mut *session)
            .await?
            .ok_or(rule(Failure::NotFound))?;
        if !record.consistent() {
            return Err(rule(Failure::Unavailable));
        }
        if record.issued.is_none() {
            return Err(rule(Failure::Conflict));
        }
        let mut changed = false;
        for total in totals {
            let line = record
                .lines
                .iter_mut()
                .find(|line| line.line_id == total.line_id)
                .ok_or(rule(Failure::Conflict))?;
            if line.line.part.as_ref().is_none_or(|part| {
                part.sku != total.sku || part.product_revision != total.product_revision
            }) || total.received_total.1 != line.line.quantity.1
                || total.received_total > line.line.quantity
            {
                return Err(rule(Failure::Conflict));
            }
            if total.received_total > line.received {
                line.received = total.received_total;
                if line.received == line.line.quantity {
                    line.received_on = Some(on.to_string());
                }
                changed = true;
            }
        }
        if !changed {
            return Ok(Received::Unchanged);
        }
        // A cancelled order keeps its state; what arrived before the cancellation is recorded.
        let state = if record.state == State::Cancelled {
            State::Cancelled
        } else {
            receipt_state(&record.lines)
        };
        let revision = record
            .revision
            .checked_add(1)
            .ok_or(rule(Failure::Conflict))?;
        filter.insert("revision", record.revision);
        let result = store
            .orders
            .update_one(
                filter,
                doc! {"$set": {
                    "revision": revision,
                    "state": bson::to_bson(&state).map_err(|_| rule(Failure::Unavailable))?,
                    "lines": bson::to_bson(&record.lines).map_err(|_| rule(Failure::Unavailable))?,
                }},
            )
            .session(&mut *session)
            .await?;
        if result.matched_count != 1 {
            return Err(rule(Failure::Conflict));
        }
        Ok(Received::Applied)
    }

    /// The order with the oldest unpublished event in the tenant.
    pub(crate) async fn next_event(&self) -> Result<Option<Pending>, Failure> {
        self.orders
            .clone_with_type::<Pending>()
            .find_one(doc! {"events.pending": true})
            .projection(doc! {"_id": 1, "tenantId": 1, "organizationId": 1, "events": 1})
            .sort(doc! {"_id": 1})
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)
    }

    pub(crate) async fn mark_sent(&self, pending: &Pending) -> Result<(), Failure> {
        let Some(event) = pending.next() else {
            return Ok(());
        };
        self.orders
            .update_one(
                doc! {
                    "_id": pending.purchase_order_id.to_string(),
                    "tenantId": pending.tenant_id.to_string(),
                    "organizationId": pending.organization_id.to_string(),
                    "events": {"$elemMatch": {
                        "messageId": event.message_id.to_string(), "pending": true,
                    }},
                },
                doc! {"$set": {"events.$.pending": false, "events.$.publishedAt": DateTime::now()}},
            )
            .await
            .map_err(|_| Failure::Unavailable)?;
        Ok(())
    }
}

fn outbox((message_id, envelope_json): (Uuid, String)) -> Result<Document, Failure> {
    let entry = OutboxEvent {
        message_id,
        envelope_json,
        pending: true,
    };
    bson::to_document(&entry).map_err(|_| Failure::Unavailable)
}

/// The confirmation record; every confirmed line must be a line of the order, once.
fn confirm(
    record: &Record,
    confirmation: &SupplierConfirmation,
    now: DateTime,
    (actor_id, actor_name): (Uuid, Option<String>),
    command_id: Uuid,
) -> Result<Confirmed, Failure> {
    let mut lines = Vec::with_capacity(confirmation.lines.len());
    for (index, (line_id, date)) in confirmation.lines.iter().enumerate() {
        if !record.lines.iter().any(|line| line.line_id == *line_id)
            || confirmation.lines[..index]
                .iter()
                .any(|(other, _)| other == line_id)
        {
            return Err(Failure::Invalid);
        }
        lines.push(ConfirmedLine {
            line_id: *line_id,
            delivery_date: date.to_string(),
        });
    }
    Ok(Confirmed {
        amendments: confirmation.amendments.clone(),
        delivery_date: confirmation.delivery_date.to_string(),
        supplier_reference: confirmation.supplier_reference.clone(),
        lines,
        mail_id: confirmation.mail_id.clone(),
        confirmed_at: now,
        actor_id,
        actor_name,
        command_id,
    })
}

fn replayed(
    receipt: Receipt,
    actor_id: Uuid,
    sales_order_id: Option<Uuid>,
) -> Result<Created, Failure> {
    if receipt.schema_version != SCHEMA_VERSION {
        return Err(Failure::Unavailable);
    }
    if receipt.actor_id != actor_id || receipt.sales_order_id != sales_order_id {
        return Err(Failure::Conflict);
    }
    let purchase_order_ids = receipt
        .purchase_order_ids
        .iter()
        .map(|id| crate::wire::canonical_uuid(id).ok_or(Failure::Unavailable))
        .collect::<Result<_, _>>()?;
    Ok(Created {
        replay: true,
        purchase_order_ids,
        unresolved: receipt.unresolved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order_purchasing::{pieces, tests::supplier};
    use serde_json::json;

    fn record(state: State) -> Record {
        let line: ProposedLine = serde_json::from_value(json!({
            "sku": "MB-GUIDE", "product_revision": "A", "name": "Guide",
            "quantity": {"value": "5", "unit": "EA"},
            "unit_price": {"amount": "7.25", "currency": "EUR", "per": {"value": "1", "unit": "EA"}},
            "net": {"amount": "36.25", "currency": "EUR"}, "lead_time_days": 14,
        }))
        .unwrap();
        let actor = Uuid::from_u128(8);
        Record {
            purchase_order_id: Uuid::from_u128(1),
            tenant_id: Uuid::from_u128(2),
            organization_id: Uuid::from_u128(3),
            sales_order_id: Some(Uuid::from_u128(4)),
            for_sales_order_id: None,
            revision: 2,
            state,
            supplier: supplier(5, "SUP-A"),
            currency: Currency::EUR,
            total: Money::parse("36.25", "EUR").unwrap(),
            lines: vec![Line {
                line_id: Uuid::from_u128(6),
                line,
                received: pieces(0),
                received_on: None,
                due_date: None,
            }],
            expected_date: "2027-01-03".into(),
            created_at: DateTime::from_millis(0),
            created_by: actor,
            issued: (state != State::Draft).then(|| Issued {
                original_lines: Vec::new(),
                number: "PO-00000042".into(),
                issued_at: DateTime::from_millis(1000),
                actor_id: actor,
                actor_name: Some("Alex Example".into()),
                command_id: Uuid::from_u128(9),
                printed: Printed::default(),
            }),
            cancelled: (state == State::Cancelled).then(|| Cancelled {
                reason: "Customer withdrew".into(),
                cancelled_at: DateTime::from_millis(2000),
                actor_id: actor,
                actor_name: None,
                command_id: Uuid::from_u128(10),
            }),
            confirmed: None,
            earlier_confirmations: Vec::new(),
            confirmed_date: None,
            events: Vec::new(),
            schema_version: SCHEMA_VERSION,
        }
    }

    #[test]
    fn an_issued_order_prints_its_supplier_address_and_article_numbers_the_same_every_time() {
        let mut issued = record(State::Issued);
        issued.lines[0].line.supplier_article_number = Some("SUP-4711".into());
        if let Some(issued) = issued.issued.as_mut() {
            issued.printed.supplier_address = Some(PostalAddress {
                contact: Some("Erika Muster".into()),
                street: "Lieferweg 1".into(),
                postal_code: "12345".into(),
                city: "Musterstadt".into(),
                country: "DE".into(),
                language: None,
            });
        }
        let back: Record = bson::from_document(bson::to_document(&issued).unwrap()).unwrap();
        assert_eq!(back, issued);
        let today = Date::constant(2027, 1, 1);
        let order = issued.view(today).unwrap();
        assert_eq!(order.letterhead_revision, None);
        let pdf = super::super::document::render(&order, None).unwrap();
        let text = String::from_utf8_lossy(&pdf);
        for expected in [
            "PO-00000042",
            "Attn. Erika Muster",
            "Lieferweg 1",
            "12345 Musterstadt",
            "Your art. no. SUP-4711",
            "MB-GUIDE rev. A",
            "5 EA",
            "36.25 EUR",
        ] {
            assert!(text.contains(expected), "{expected}");
        }
        assert_eq!(super::super::document::render(&order, None).unwrap(), pdf);
        // A German supplier gets a German purchase order.
        let mut german = order.clone();
        if let Some(address) = german.supplier_address.as_mut() {
            address.language = Some("de".into());
        }
        let pdf = super::super::document::render(&german, None).unwrap();
        let text = String::from_utf8_lossy(&pdf);
        for expected in [
            "Bestellung PO-00000042",
            "z. Hd. Erika Muster",
            "Ihre Art.-Nr. SUP-4711",
            "36,25 EUR",
            "Summe (netto)",
            "Seite 1 von 1",
        ] {
            assert!(text.contains(expected), "{expected}");
        }
        assert!(!text.contains("Purchase order") && !text.contains("Total (net)"));
        assert!(
            super::super::document::render(&record(State::Draft).view(today).unwrap(), None)
                .is_none()
        );
        let json = serde_json::to_value(&order).unwrap();
        assert!(
            json.get("supplier_address").is_none() && json.get("letterhead_revision").is_none()
        );
    }

    #[test]
    fn the_paper_stays_what_the_supplier_got() {
        let sent = record(State::Issued);
        let text = |record: &Record, paper| {
            super::super::document::render(&record.on_paper(paper).unwrap(), None).unwrap()
        };
        let issued = text(&sent, Paper::Issued);
        // The supplier confirms another day, quantity and price, and the goods arrive.
        let mut later = sent.clone();
        later.issued.as_mut().unwrap().original_lines = sent.lines.clone();
        later.lines[0].line.quantity = pieces(4);
        later.lines[0].line.net = Money::parse("30.00", "EUR").unwrap();
        later.lines[0].received = pieces(4);
        later.total = Money::parse("30.00", "EUR").unwrap();
        later.state = State::Received;
        later.confirmed_date = Some("2027-02-10".into());
        later.confirmed = Some(Confirmed {
            amendments: Vec::new(),
            delivery_date: "2027-02-10".into(),
            supplier_reference: Some("AB-77".into()),
            lines: Vec::new(),
            mail_id: None,
            confirmed_at: DateTime::from_millis(3000),
            actor_id: Uuid::from_u128(8),
            actor_name: None,
            command_id: Uuid::from_u128(11),
        });
        assert_eq!(text(&later, Paper::Issued), issued);
        // The cancellation is a paper of its own; the order it cancels stays.
        let cancelled = record(State::Cancelled);
        assert_eq!(text(&cancelled, Paper::Issued), issued);
        let cancellation = text(&cancelled, Paper::Cancelled);
        assert!(String::from_utf8_lossy(&cancellation).contains("Customer withdrew"));
    }

    #[test]
    fn a_later_supplier_date_shows_as_a_warning_in_the_purchase_order_timeline() {
        let mut order = record(State::Issued);
        order.confirmed = Some(Confirmed {
            amendments: Vec::new(),
            delivery_date: "2027-01-10".into(),
            supplier_reference: Some("AB-77".into()),
            lines: Vec::new(),
            mail_id: None,
            confirmed_at: DateTime::from_millis(3000),
            actor_id: Uuid::from_u128(8),
            actor_name: None,
            command_id: Uuid::from_u128(11),
        });
        let entries = order.entries().unwrap();
        let keys: Vec<&str> = entries.iter().map(|e| e.title.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "order-purchase-order.drafted",
                "order-purchase-order.issued",
                "order-purchase-order.confirmed"
            ]
        );
        let confirmed = &entries[2];
        assert_eq!(
            confirmed.source,
            nabs_record_file::Source::SupplierConfirmation
        );
        assert_eq!(confirmed.severity, nabs_record_file::Severity::Warning);
        assert_eq!(confirmed.title.params["delivery_date"], "2027-01-10");
        assert_eq!(confirmed.title.params["expected_date"], "2027-01-03");
        assert_eq!(confirmed.record.number.as_deref(), Some("PO-00000042"));
        assert_eq!(confirmed.refs[0].kind, "sales-order");
        assert_eq!(confirmed.title.params["late_parts"], "MB-GUIDE");
        let issued = &entries[1];
        assert_eq!(
            issued.actor.as_ref().and_then(|a| a.name.as_deref()),
            Some("Alex Example")
        );
        // A later confirmation back on time replaces it; the file keeps both.
        let late = order.confirmed.take().unwrap();
        order.earlier_confirmations.push(late);
        order.confirmed = Some(Confirmed {
            delivery_date: "2027-01-03".into(),
            confirmed_at: DateTime::from_millis(4000),
            command_id: Uuid::from_u128(12),
            ..order.earlier_confirmations[0].clone()
        });
        let entries = order.entries().unwrap();
        let confirmations: Vec<_> = entries
            .iter()
            .filter(|e| e.title.key == "order-purchase-order.confirmed")
            .map(|e| (e.title.params["delivery_date"].as_str(), e.severity))
            .collect();
        assert_eq!(
            confirmations,
            [
                ("2027-01-10", nabs_record_file::Severity::Warning),
                ("2027-01-03", nabs_record_file::Severity::Info)
            ]
        );
        assert_ne!(entries[2].id, entries[3].id);
    }

    #[test]
    fn records_round_trip_through_bson_and_show_overdue_only_when_issued_and_late() {
        let issued = record(State::Issued);
        let document = bson::to_document(&issued).unwrap();
        assert_eq!(
            document.get_str("_id"),
            Ok(Uuid::from_u128(1).to_string().as_str())
        );
        assert_eq!(document.get_str("expectedDate"), Ok("2027-01-03"));
        let back: Record = bson::from_document(document).unwrap();
        assert_eq!(back, issued);
        let before = Date::constant(2027, 1, 3);
        let after = Date::constant(2027, 1, 4);
        assert!(!issued.clone().view(before).unwrap().overdue);
        let late = issued.view(after).unwrap();
        assert!(late.overdue);
        assert_eq!(late.purchase_order_number.as_deref(), Some("PO-00000042"));
        let view = serde_json::to_value(&late).unwrap();
        assert_eq!(
            view["lines"][0]["quantity"],
            json!({"value": "5", "unit": "EA"})
        );
        assert_eq!(view["supplier"]["code"], "SUP-A");
        assert!(!record(State::Draft).view(after).unwrap().overdue);
        let cancelled = record(State::Cancelled).view(after).unwrap();
        assert!(!cancelled.overdue && cancelled.cancellation.is_some());
    }

    #[test]
    fn received_quantities_set_the_state_and_leave_the_open_remainder_on_order() {
        let part = Part {
            offered_version: None,
            sku: "MB-GUIDE".into(),
            product_revision: Some("A".into()),
        };
        let mut partly = record(State::PartlyReceived);
        partly.lines[0].received = pieces(2);
        assert_eq!(receipt_state(&partly.lines), State::PartlyReceived);
        assert_eq!(
            Store::sum(&[partly.clone()]).unwrap()[&part].ordered,
            pieces(3)
        );
        let mut full = record(State::Received);
        full.lines[0].received = pieces(5);
        assert_eq!(receipt_state(&full.lines), State::Received);
        // A received order is not on order any more.
        assert_eq!(
            Store::sum(&[full.clone()])
                .unwrap()
                .get(&part)
                .copied()
                .unwrap_or_default(),
            OnOrder::default()
        );
        let late = Date::constant(2027, 2, 1);
        assert!(partly.clone().view(late).unwrap().overdue);
        assert!(!full.clone().view(late).unwrap().overdue);
        let json = serde_json::to_value(full.view(late).unwrap()).unwrap();
        assert_eq!(json["state"], "received");
        assert_eq!(
            json["lines"][0]["received"],
            json!({"value": "5", "unit": "EA"})
        );
        // The state must match the received quantities.
        let mut wrong = record(State::Issued);
        wrong.lines[0].received = pieces(1);
        assert_eq!(wrong.view(late), Err(Failure::Unavailable));
        let mut over = record(State::Received);
        over.lines[0].received = pieces(6);
        assert_eq!(over.view(late), Err(Failure::Unavailable));
    }

    #[test]
    fn amendments_reprice_exactly_and_do_not_rewrite_received_quantities() {
        let mut order = record(State::Issued);
        let mut change = SupplierConfirmation {
            delivery_date: Date::constant(2027, 1, 7),
            supplier_reference: None,
            lines: vec![(Uuid::from_u128(6), Date::constant(2027, 1, 7))],
            mail_id: None,
            amendments: vec![Amendment {
                line_id: Uuid::from_u128(6),
                quantity: pieces(3),
                unit_price: serde_json::from_value(
                    json!({"amount":"7.225","currency":"EUR","per":{"value":"1","unit":"EA"}}),
                )
                .unwrap(),
            }],
        };
        let (lines, total) = revised_lines(&order, &change).unwrap();
        assert_eq!(lines[0].line.quantity, pieces(3));
        assert_eq!(total, Money::parse("21.68", "EUR").unwrap());
        assert_eq!(order.lines[0].line.quantity, pieces(5));
        order.lines[0].received = pieces(1);
        assert_eq!(revised_lines(&order, &change), Err(Failure::Conflict));
        change.amendments[0].quantity = pieces(5);
        assert!(revised_lines(&order, &change).is_ok());
        change.amendments.push(change.amendments[0].clone());
        assert_eq!(revised_lines(&order, &change), Err(Failure::Invalid));
        change.amendments.pop();
        for invalid in [0, 1_000_001] {
            change.amendments[0].quantity = pieces(invalid);
            assert_eq!(revised_lines(&order, &change), Err(Failure::Invalid));
        }
    }

    #[test]
    fn a_purchase_shows_the_agreed_price_per_piece_and_text_lines_are_no_article() {
        let mut order = record(State::Issued);
        order.lines[0].line.unit_price = serde_json::from_value(
            json!({"amount":"690","currency":"EUR","per":{"value":"100","unit":"EA"}}),
        )
        .unwrap();
        let mut text = order.lines[0].clone();
        text.line.part = None;
        order.lines.push(text);
        let [purchase] = &order.purchases("MB-GUIDE").unwrap()[..] else {
            panic!("one line buys the article");
        };
        assert_eq!(purchase.unit_price.amount, "6.9".parse().unwrap());
        assert_eq!(purchase.issued_on, Date::constant(1970, 1, 1));
        assert_eq!(purchase.purchase_order_number, "PO-00000042");
        assert_eq!(order.purchases("MB-OTHER"), Ok(Vec::new()));
        assert!(record(State::Draft).purchases("MB-GUIDE").is_err());
    }

    #[test]
    fn a_confirmed_delivery_date_replaces_the_expected_date_for_overdue() {
        let mut confirmed = record(State::Issued);
        let supplier = SupplierConfirmation {
            amendments: Vec::new(),
            delivery_date: Date::constant(2027, 1, 10),
            supplier_reference: Some("AB-778".into()),
            lines: vec![(Uuid::from_u128(6), Date::constant(2027, 1, 12))],
            mail_id: Some("mail-4711".into()),
        };
        confirmed.confirmed = Some(
            confirm(
                &confirmed,
                &supplier,
                DateTime::from_millis(3000),
                (Uuid::from_u128(8), Some("Sam Example".into())),
                Uuid::from_u128(11),
            )
            .unwrap(),
        );
        confirmed.confirmed_date = Some("2027-01-12".into());
        // Expected on the 3rd, confirmed for the 12th: not overdue on the 5th.
        let view = confirmed.clone().view(Date::constant(2027, 1, 5)).unwrap();
        assert!(!view.overdue);
        // One due date for every reader: the confirmed one, said so, per order and line.
        assert_eq!(view.expected_date, "2027-01-03");
        assert_eq!(view.due_date, "2027-01-12");
        assert_eq!(view.due_date_source, DueDateSource::Confirmed);
        assert_eq!(view.lines[0].due_date.as_deref(), Some("2027-01-12"));
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["due_date_source"], "confirmed");
        assert_eq!(json["lines"][0]["due_date"], "2027-01-12");
        assert_eq!(json["confirmation"]["mail_id"], "mail-4711");
        let stored: Record = bson::from_document(bson::to_document(&confirmed).unwrap()).unwrap();
        assert!(
            stored.lines[0].due_date.is_none(),
            "the due date is never stored"
        );
        let open = record(State::Issued)
            .view(Date::constant(2027, 1, 5))
            .unwrap();
        assert_eq!(
            (open.due_date.as_str(), open.due_date_source),
            ("2027-01-03", DueDateSource::Expected)
        );
        let confirmation = view.confirmation.unwrap();
        assert_eq!(confirmation.lines[0].delivery_date, "2027-01-12");
        assert_eq!(confirmation.confirmed_by, Uuid::from_u128(8));
        assert_eq!(
            confirmation.confirmed_by_name.as_deref(),
            Some("Sam Example")
        );
        assert!(confirmed.view(Date::constant(2027, 1, 13)).unwrap().overdue);
        let foreign = SupplierConfirmation {
            lines: vec![(Uuid::from_u128(99), Date::constant(2027, 1, 12))],
            ..supplier.clone()
        };
        let base = record(State::Issued);
        let at = DateTime::from_millis(0);
        assert_eq!(
            confirm(
                &base,
                &foreign,
                at,
                (Uuid::from_u128(8), None),
                Uuid::from_u128(1)
            ),
            Err(Failure::Invalid)
        );
        let twice = SupplierConfirmation {
            lines: vec![supplier.lines[0], supplier.lines[0]],
            ..supplier
        };
        assert_eq!(
            confirm(
                &base,
                &twice,
                at,
                (Uuid::from_u128(8), None),
                Uuid::from_u128(1)
            ),
            Err(Failure::Invalid)
        );
    }

    #[test]
    fn each_step_shows_who_did_it_and_older_steps_without_a_name_still_read() {
        let cancelled = record(State::Cancelled);
        let view =
            serde_json::to_value(cancelled.clone().view(Date::constant(2027, 1, 1)).unwrap())
                .unwrap();
        let actor = Uuid::from_u128(8).to_string();
        assert_eq!(view["issued_by"], actor);
        assert_eq!(view["issued_by_name"], "Alex Example");
        assert_eq!(view["cancellation"]["cancelled_by"], actor);
        assert!(view["cancellation"].get("cancelled_by_name").is_none());
        // Stored before names were recorded: no actorName at all.
        let mut stored = bson::to_document(&cancelled).unwrap();
        stored
            .get_document_mut("issued")
            .unwrap()
            .remove("actorName")
            .unwrap();
        let old: Record = bson::from_document(stored).unwrap();
        let view = serde_json::to_value(old.view(Date::constant(2027, 1, 1)).unwrap()).unwrap();
        assert_eq!(view["issued_by"], actor);
        assert!(view.get("issued_by_name").is_none());
    }

    #[test]
    fn inconsistent_records_fail_closed() {
        let mut draft_with_number = record(State::Draft);
        draft_with_number.issued = record(State::Issued).issued;
        let mut no_lines = record(State::Draft);
        no_lines.lines.clear();
        let mut future = record(State::Draft);
        future.schema_version = 2;
        for broken in [draft_with_number, no_lines, future] {
            assert_eq!(
                broken.view(Date::constant(2027, 1, 1)),
                Err(Failure::Unavailable)
            );
        }
    }

    #[test]
    fn open_quantities_count_drafts_and_issued_orders_but_not_cancelled_ones() {
        let records = [
            record(State::Draft),
            record(State::Issued),
            record(State::Cancelled),
        ];
        let open = Store::sum(&records).unwrap();
        let part = Part {
            offered_version: None,
            sku: "MB-GUIDE".into(),
            product_revision: Some("A".into()),
        };
        assert_eq!(
            open[&part],
            OnOrder {
                drafted: pieces(5),
                ordered: pieces(5)
            }
        );
    }

    #[test]
    fn a_replayed_command_must_come_from_the_same_actor_and_order() {
        let receipt = || Receipt {
            key: command_key(
                Scope {
                    tenant_id: Uuid::from_u128(1),
                    organization_id: Uuid::from_u128(2),
                },
                Uuid::from_u128(3),
            ),
            sales_order_id: Some(Uuid::from_u128(4)),
            actor_id: Uuid::from_u128(5),
            purchase_order_ids: vec![Uuid::from_u128(6).to_string()],
            unresolved: Vec::new(),
            created_at: DateTime::from_millis(0),
            schema_version: SCHEMA_VERSION,
        };
        let created = replayed(receipt(), Uuid::from_u128(5), Some(Uuid::from_u128(4))).unwrap();
        assert!(created.replay && created.purchase_order_ids == [Uuid::from_u128(6)]);
        assert!(matches!(
            replayed(receipt(), Uuid::from_u128(7), Some(Uuid::from_u128(4))),
            Err(Failure::Conflict)
        ));
        assert!(matches!(
            replayed(receipt(), Uuid::from_u128(5), Some(Uuid::from_u128(7))),
            Err(Failure::Conflict)
        ));
        // A command for stock is not one for a Sales order.
        assert!(matches!(
            replayed(receipt(), Uuid::from_u128(5), None),
            Err(Failure::Conflict)
        ));
    }

    #[test]
    fn text_lines_are_never_received_and_a_stock_order_names_no_sales_order() {
        let mut order = record(State::Issued);
        order.sales_order_id = None;
        let text: ProposedLine = serde_json::from_value(json!({
            "name": "Torque wrench", "quantity": {"value": "1", "unit": "EA"},
            "unit_price": {"amount": "89", "currency": "EUR", "per": {"value": "1", "unit": "EA"}},
            "net": {"amount": "89.00", "currency": "EUR"}, "lead_time_days": 0,
        }))
        .unwrap();
        assert_eq!(text.part, None);
        order.lines.push(Line {
            line_id: Uuid::from_u128(7),
            line: text,
            received: pieces(0),
            received_on: None,
            due_date: None,
        });
        order.total = Money::parse("125.25", "EUR").unwrap();
        let stored = bson::to_document(&order).unwrap();
        assert!(!stored.contains_key("salesOrderId"));
        let back: Record = bson::from_document(stored).unwrap();
        assert_eq!(back, order);
        assert!(order.consistent());
        let view = order.clone().view(Date::constant(2026, 12, 20)).unwrap();
        assert_eq!(view.sales_order_id, None);
        assert_eq!(Store::sum(std::slice::from_ref(&order)).unwrap().len(), 1);
        // The article line alone decides the receipt state.
        order.lines[0].received = pieces(5);
        assert_eq!(receipt_state(&order.lines), State::Received);
        // Only text lines: received as soon as issued. A received text line is inconsistent.
        let only_text = vec![order.lines[1].clone()];
        assert_eq!(receipt_state(&only_text), State::Received);
        order.state = State::Received;
        order.lines[1].received = pieces(1);
        assert!(!order.consistent());
        assert_eq!(
            events::IssuedLine::of(&order.lines[1]),
            None,
            "Inventory never expects a text line"
        );
    }
}
