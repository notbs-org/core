//! Goods receipt for purchase orders raised for Sales orders.
//!
//! Procurement announces each issued purchase order (`purchase-order.issued.v1`); Inventory
//! keeps it as the goods it expects, line by line, in its one warehouse. A receipt command
//! books full or partial line quantities into stock and, in the same transaction, allocates
//! the free stock of each received article to the Sales order lines still waiting for it:
//! earliest requested delivery date first (orders without a date last), then the earliest
//! reservation, then order and line ID. Receiving more than is still open on a line is
//! rejected; a cancelled purchase order receives nothing more. The receipt and its
//! `purchase-receipt.recorded.v1` event commit together; the relay publishes the event so
//! Procurement can record the received quantities. Goods that were delivered and not accepted
//! are kept on the receipt with their reason: they change no stock and the line stays open.
pub(crate) mod events;
pub(crate) mod http;
pub(crate) mod received;
pub(crate) mod releases;
pub(crate) mod stock;
pub(crate) mod timeline;

use crate::warehouse::journal;
use crate::{
    preview, sales_order, stock_admission,
    values::{amount, count_unit, is_pieces, pieces_unit, unit_of},
};
use futures_util::{FutureExt, TryStreamExt};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, Bson, DateTime, Document, doc},
    error::{Error, Result},
    options::IndexOptions,
};
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

pub(crate) const ORDERS: &str = "purchase_order_receipts";
pub(crate) const RECEIPTS: &str = "purchase_receipts";
const INBOX: &str = "purchase_order_inbox";
/// Bound on one line quantity; far above any real order and within `i32` stock balances.
pub(crate) const MAX_PIECES: i32 = 1_000_000;
/// What one purchase order can have; Procurement issues no more either.
pub(crate) const MAX_LINES: usize = 50;
/// A line split over shelves is received in several parts.
pub(crate) const MAX_PARTS: usize = 100;
const SCHEMA_VERSION: i32 = 1;

/// Why a receipt is refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Rejected {
    /// No issued purchase order with this ID in the caller's scope.
    NotFound,
    /// The order is cancelled, or the command ID was used for another receipt.
    Conflict,
    /// A line is not on the order or more than its open quantity would be received.
    OverReceipt,
    /// A stored row does not have the shape Inventory writes.
    Inconsistent,
}

/// A receipt names a line in another unit than it was ordered in.
#[derive(Clone, Debug)]
pub(crate) struct OtherUnit {
    sku: String,
    ordered: String,
    received: String,
}

impl std::fmt::Display for OtherUnit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            sku,
            ordered,
            received,
        } = self;
        write!(
            f,
            "{sku} is ordered in {ordered}, not in {received}. Name the received quantity in {ordered}."
        )
    }
}

fn reject(rule: Rejected) -> Error {
    Error::custom(rule)
}

/// Whole pieces, as everything sold and built is counted.
pub(crate) fn pieces(value: i32) -> Option<Quantity> {
    amount(value, count_unit())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct OrderKey {
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    purchase_order_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReceiptKey {
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    receipt_id: Uuid,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OrderState {
    /// Issued; goods are expected.
    Open,
    /// Every line is received in full.
    Received,
    /// Cancelled by Procurement; nothing more is received.
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ArticleVersion {
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) article_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) version_id: Uuid,
    pub(crate) label: String,
}

/// The product revision stock is kept under. A revision that is an article version names none:
/// the stock records the version of its pieces itself.
pub(crate) fn stocked_under(revision: Option<String>) -> Option<String> {
    revision.filter(|revision| version_numbers(revision).is_none())
}

/// `v1.2` as major and minor.
fn version_numbers(label: &str) -> Option<(u32, u32)> {
    let (line, order) = label.strip_prefix('v')?.split_once('.')?;
    let (line, order) = (line.parse::<u32>().ok()?, order.parse::<u32>().ok()?);
    (line > 0 && label.len() <= 16 && label == format!("v{line}.{order}")).then_some((line, order))
}

impl ArticleVersion {
    fn numbers(&self) -> Option<(u32, u32)> {
        version_numbers(&self.label)
            .filter(|_| !self.article_id.is_nil() && !self.version_id.is_nil())
    }

    pub(crate) fn valid(&self) -> bool {
        self.numbers().is_some()
    }

    pub(crate) fn read(row: &Document, field: &str) -> Result<Option<Self>> {
        row.get(field)
            .map(|stored| {
                bson::from_bson::<Self>(stored.clone())
                    .ok()
                    .filter(Self::valid)
                    .ok_or_else(|| reject(Rejected::Inconsistent))
            })
            .transpose()
    }

    /// Sales promises at least the offered release. Orders predating versions need v1.
    pub(crate) fn satisfies(stock: Option<&Self>, offered: Option<&Self>) -> bool {
        let Some(stock) = stock else {
            return offered.is_none();
        };
        let Some((major, minor)) = stock.numbers() else {
            return false;
        };
        let Some(offered) = offered else {
            return major == 1;
        };
        stock == offered
            || (stock.article_id == offered.article_id
                && stock.version_id != offered.version_id
                && offered
                    .numbers()
                    .is_some_and(|(line, order)| major == line && minor > order))
    }

    /// Which releases the demand of a reservation row takes. A row that names the bill of
    /// materials revision and no release takes every piece built from that revision; one marked
    /// `exactVersion` takes no later release.
    pub(crate) fn taken_by(row: &Document) -> Result<impl Fn(Option<&Self>) -> bool + use<>> {
        let offered = Self::read(row, "offeredVersion")?;
        let any = offered.is_none()
            && row
                .get_document("stock")
                .is_ok_and(|stock| stock.get_str("productRevision").is_ok());
        let exact = row.get_bool("exactVersion").unwrap_or(false);
        Ok(move |stock: Option<&Self>| {
            if exact {
                stock == offered.as_ref()
            } else {
                any || Self::satisfies(stock, offered.as_ref())
            }
        })
    }

    pub(crate) fn document(&self) -> Document {
        doc! {
            "articleId": self.article_id.to_string(),
            "versionId": self.version_id.to_string(),
            "label": &self.label,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OrderedLine {
    pub(crate) line_id: Uuid,
    pub(crate) sku: String,
    pub(crate) product_revision: Option<String>,
    pub(crate) article_version: Option<ArticleVersion>,
    /// In steps of the unit.
    pub(crate) ordered: i32,
    pub(crate) unit: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExpectedLine {
    #[serde(with = "uuid::serde::hyphenated")]
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_version: Option<ArticleVersion>,
    /// The warehouse stock the line is received into. Its unit is the line's.
    stock: Document,
    ordered: i32,
    received: i32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Cancellation {
    reason: String,
    #[serde(with = "uuid::serde::hyphenated")]
    message_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct OutboxEvent {
    #[serde(with = "uuid::serde::hyphenated")]
    message_id: Uuid,
    envelope_json: String,
    pending: bool,
}

/// A purchase order as Inventory expects it. A cancellation that arrives before the issue is
/// kept as a record without lines, so the late issue is ignored.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExpectedOrder {
    #[serde(rename = "_id")]
    key: OrderKey,
    #[serde(default)]
    purchase_order_number: Option<String>,
    #[serde(default, with = "optional_id")]
    sales_order_id: Option<Uuid>,
    #[serde(default)]
    expected_date: Option<String>,
    /// The Procurement revision of the last applied event.
    revision: i64,
    state: OrderState,
    #[serde(default)]
    lines: Vec<ExpectedLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cancellation: Option<Cancellation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    events: Vec<OutboxEvent>,
    schema_version: i32,
}

mod optional_id {
    use serde::{Deserialize, Deserializer, Serializer};
    use uuid::Uuid;

    pub fn serialize<S: Serializer>(id: &Option<Uuid>, output: S) -> Result<S::Ok, S::Error> {
        match id {
            Some(id) => output.serialize_str(&id.hyphenated().to_string()),
            None => output.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Uuid>, D::Error> {
        Option::<String>::deserialize(input)?
            .map(|id| Uuid::parse_str(&id).map_err(serde::de::Error::custom))
            .transpose()
    }
}

impl ExpectedOrder {
    fn amend(&mut self, fact: &PurchaseFact) -> Result<()> {
        let PurchaseFact::Issued {
            amended: true,
            revision,
            expected_date,
            number,
            sales_order_id,
            lines,
            ..
        } = fact
        else {
            return Err(Error::custom(ConflictingMessage));
        };
        if !self.consistent()
            || self.state == OrderState::Cancelled
            || self.purchase_order_number.as_ref() != Some(number)
            || self.sales_order_id != *sales_order_id
            || self.lines.len() != lines.len()
        {
            return Err(Error::custom(ConflictingMessage));
        }
        for line in &mut self.lines {
            let Some(updated) = lines.iter().find(|item| {
                item.line_id == line.line_id
                    && item.sku == line.sku
                    && item.product_revision == line.product_revision
                    && unit_of(&line.stock).is_ok_and(|unit| unit == item.unit)
            }) else {
                return Err(Error::custom(ConflictingMessage));
            };
            if updated.ordered < line.received
                || updated.ordered <= 0
                || (line.article_version.is_some()
                    && line.article_version != updated.article_version)
            {
                return Err(Error::custom(ConflictingMessage));
            }
            line.article_version.clone_from(&updated.article_version);
            line.ordered = updated.ordered;
        }
        self.state = if self.lines.iter().all(|l| l.received == l.ordered) {
            OrderState::Received
        } else {
            OrderState::Open
        };
        self.revision = *revision;
        self.expected_date = Some(expected_date.clone());
        Ok(())
    }

    fn consistent(&self) -> bool {
        self.schema_version == SCHEMA_VERSION
            && self.lines.iter().all(|line| {
                (0..=line.ordered).contains(&line.received)
                    && line.ordered > 0
                    && line
                        .article_version
                        .as_ref()
                        .is_none_or(ArticleVersion::valid)
            })
            && (self.state != OrderState::Received
                || (!self.lines.is_empty()
                    && self.lines.iter().all(|line| line.received == line.ordered)))
            && (self.state == OrderState::Cancelled) == self.cancellation.is_some()
    }
}

/// One line of a receipt command.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReceivedQuantity {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) version_id: Option<Uuid>,
    pub quantity: i32,
    #[serde(default = "pieces_unit", skip_serializing_if = "is_pieces")]
    pub unit: String,
    /// The shelf the pieces go onto; none leaves them on no shelf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location_id: Option<Uuid>,
    /// The supplier's lot. Stock is not kept apart by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lot: Option<String>,
}

/// Why delivered goods were not accepted. Too few needs no reason: the rest stays open.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    Damaged,
    WrongArticle,
    Surplus,
}

/// Delivered for one line and not accepted.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NotAccepted {
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) line_id: Uuid,
    pub(crate) quantity: i32,
    pub(crate) unit: String,
    pub(crate) reason: Reason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) note: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct NotAcceptedLine {
    sku: String,
    goods: NotAccepted,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReceiptLine {
    #[serde(with = "uuid::serde::hyphenated")]
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_version: Option<ArticleVersion>,
    quantity: i32,
    received_total: i32,
    ordered: i32,
    #[serde(default = "pieces_unit", skip_serializing_if = "is_pieces")]
    unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lot: Option<String>,
}

/// Received stock given to a waiting Sales order line.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Allocation {
    #[serde(with = "uuid::serde::hyphenated")]
    sales_order_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    quantity: i32,
    #[serde(default = "pieces_unit", skip_serializing_if = "is_pieces")]
    unit: String,
    delivery_date: Option<String>,
}

/// A recorded receipt: the command, what it booked and where the stock went.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    #[serde(rename = "_id")]
    key: ReceiptKey,
    #[serde(with = "uuid::serde::hyphenated")]
    purchase_order_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    actor_id: Uuid,
    /// The actor's display name from the token at the time, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor_name: Option<String>,
    request: Vec<ReceivedQuantity>,
    lines: Vec<ReceiptLine>,
    /// Delivered and not accepted; it changed no stock.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    not_accepted: Vec<NotAcceptedLine>,
    /// Whether nothing of the purchase order was open after it. Receipts recorded before this
    /// was kept have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completes_order: Option<bool>,
    allocations: Vec<Allocation>,
    /// None when nothing was accepted: then there is nothing to publish.
    #[serde(default, with = "optional_id")]
    message_id: Option<Uuid>,
    recorded_at: DateTime,
    schema_version: i32,
}

fn orders(db: &Database) -> Collection<ExpectedOrder> {
    db.collection(ORDERS)
}

fn receipts(db: &Database) -> Collection<Receipt> {
    db.collection(RECEIPTS)
}

/// The lots of an article that arrived last, the newest first.
pub(crate) async fn lots(
    db: &Database,
    scope: nabs_identity::Scope,
    sku: &str,
) -> Result<Vec<String>> {
    const SHOWN: usize = 10;
    let mut cursor = receipts(db)
        .find(doc! {
            "_id.tenantId": scope.tenant.to_string(),
            "_id.organizationId": scope.organization.to_string(),
            "lines": {"$elemMatch": {"sku": sku, "lot": {"$exists": true}}},
        })
        .sort(doc! {"recordedAt": -1})
        .limit(50)
        .await?;
    let mut lots: Vec<String> = Vec::new();
    while let Some(receipt) = cursor.try_next().await? {
        for line in receipt.lines.into_iter().filter(|line| line.sku == sku) {
            if let Some(lot) = line.lot
                && !lots.contains(&lot)
                && lots.len() < SHOWN
            {
                lots.push(lot);
            }
        }
    }
    Ok(lots)
}

fn order_key(tenant: Uuid, organization: Uuid, purchase_order_id: Uuid) -> Result<Bson> {
    bson::to_bson(&OrderKey {
        tenant_id: tenant,
        organization_id: organization,
        purchase_order_id,
    })
    .map_err(Error::custom)
}

/// Indexes for receipts by order, for the relay and for reservations.
pub(crate) async fn indexes(db: &Database) -> Result<()> {
    preview::reservations(db)
        .create_indexes([
            // The lines of an order.
            IndexModel::builder()
                .keys(doc! {"_id.tenantId": 1, "_id.organizationId": 1, "_id.orderId": 1})
                .build(),
            // The lines waiting for one stock, see `waiting_filter`.
            IndexModel::builder()
                .keys(doc! {"stock": 1, "requested": 1})
                .build(),
            // The lines waiting for an article, whatever its warehouse or revision.
            IndexModel::builder()
                .keys(doc! {
                    "stock.tenantId": 1, "stock.organizationId": 1, "stock.catalogSku": 1,
                    "outstanding": 1,
                })
                .build(),
        ])
        .await?;
    orders(db)
        .create_indexes([
            IndexModel::builder()
                .keys(doc! {"events.pending": 1})
                .options(
                    IndexOptions::builder()
                        .partial_filter_expression(doc! {"events.pending": true})
                        .build(),
                )
                .build(),
            IndexModel::builder()
                .keys(doc! {"_id.tenantId": 1, "_id.organizationId": 1, "lines.stock": 1})
                .build(),
            IndexModel::builder()
                .keys(doc! {"_id.tenantId": 1, "_id.organizationId": 1, "salesOrderId": 1})
                .build(),
        ])
        .await?;
    receipts(db)
        .create_indexes([
            IndexModel::builder()
                .keys(doc! {
                    "_id.tenantId": 1, "_id.organizationId": 1, "purchaseOrderId": 1, "recordedAt": 1,
                })
                .build(),
            // The receipts that reserved stock for a Sales order, for its order file.
            IndexModel::builder()
                .keys(doc! {
                    "_id.tenantId": 1, "_id.organizationId": 1, "allocations.salesOrderId": 1,
                })
                .build(),
        ])
        .await?;
    Ok(())
}

/// A purchase order event as Inventory applies it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PurchaseFact {
    Issued {
        amended: bool,
        purchase_order_id: Uuid,
        number: String,
        revision: i64,
        /// None for a purchase order for stock.
        sales_order_id: Option<Uuid>,
        expected_date: String,
        lines: Vec<OrderedLine>,
    },
    Cancelled {
        purchase_order_id: Uuid,
        number: String,
        revision: i64,
        reason: String,
    },
}

impl PurchaseFact {
    fn purchase_order_id(&self) -> Uuid {
        match self {
            Self::Issued {
                purchase_order_id, ..
            }
            | Self::Cancelled {
                purchase_order_id, ..
            } => *purchase_order_id,
        }
    }

    fn revision(&self) -> i64 {
        match self {
            Self::Issued { revision, .. } | Self::Cancelled { revision, .. } => *revision,
        }
    }

    fn intent(&self) -> Document {
        let kind = match self {
            Self::Issued { amended: true, .. } => "amended",
            Self::Issued { .. } => "issued",
            Self::Cancelled { .. } => "cancelled",
        };
        let mut intent = doc! {
            "kind": kind, "purchaseOrderId": self.purchase_order_id().to_string(),
            "revision": self.revision(),
        };
        // Retain the original inbox intent for issues recorded without versions.
        if let Self::Issued {
            amended,
            number,
            sales_order_id,
            expected_date,
            lines,
            ..
        } = self
            && (*amended
                || lines
                    .iter()
                    .any(|line| line.article_version.is_some() || !is_pieces(&line.unit)))
        {
            intent.insert("number", number);
            intent.insert("salesOrderId", sales_order_id.map(|id| id.to_string()));
            intent.insert("expectedDate", expected_date);
            let rows: Vec<_> = lines
                .iter()
                .map(|line| {
                    let mut row = doc! {
                        "id": line.line_id.to_string(), "sku": &line.sku,
                        "version": &line.product_revision, "pieces": line.ordered,
                    };
                    if let Some(version) = &line.article_version {
                        row.insert("articleVersion", version.document());
                    }
                    if !is_pieces(&line.unit) {
                        row.insert("unit", &line.unit);
                    }
                    row
                })
                .collect();
            intent.insert("lines", rows);
        }
        intent
    }
}

/// What applying a purchase order event did.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Applied {
    Applied,
    /// Already applied, or older than what is applied.
    Ignored,
}

/// The same message ID arrived with another content.
#[derive(Debug)]
pub(crate) struct ConflictingMessage;

/// Applies one purchase order event once.
pub(crate) async fn apply(
    db: &Database,
    warehouse: preview::Warehouse,
    message_id: Uuid,
    fact: &PurchaseFact,
) -> Result<Applied> {
    stock_admission::transaction(db, (db, warehouse, message_id, fact), |session, ctx| {
        apply_once(session, *ctx).boxed()
    })
    .await
}

async fn apply_once(
    session: &mut ClientSession,
    (db, warehouse, message_id, fact): (&Database, preview::Warehouse, Uuid, &PurchaseFact),
) -> Result<Applied> {
    let mut inbox_key = preview::scoped(warehouse.tenant, warehouse.organization);
    inbox_key.insert("messageId", message_id.to_string());
    let inbox = db.collection::<Document>(INBOX);
    let intent = fact.intent();
    if let Some(seen) = inbox
        .find_one(doc! {"_id": &inbox_key})
        .session(&mut *session)
        .await?
    {
        if seen.get_document("intent") == Ok(&intent) {
            return Ok(Applied::Ignored);
        }
        return Err(Error::custom(ConflictingMessage));
    }
    let key = order_key(
        warehouse.tenant,
        warehouse.organization,
        fact.purchase_order_id(),
    )?;
    let record = orders(db)
        .find_one(doc! {"_id": &key})
        .session(&mut *session)
        .await?;
    let outcome = match (fact, record) {
        (_, Some(record)) if record.revision >= fact.revision() => Applied::Ignored,
        (PurchaseFact::Issued { amended: true, .. }, Some(mut record)) => {
            record.amend(fact)?;
            // Keep receipt outbox entries, including their publication metadata, untouched.
            let set = doc! {
                "revision": record.revision, "expectedDate": record.expected_date,
                "lines": bson::to_bson(&record.lines).map_err(Error::custom)?,
                "state": bson::to_bson(&record.state).map_err(Error::custom)?,
                "updatedAt": DateTime::now(),
            };
            orders(db)
                .update_one(doc! {"_id": &key}, doc! {"$set": set})
                .session(&mut *session)
                .await?;
            Applied::Applied
        }
        // An order is issued once; a later issue of the same order is not a new order.
        (PurchaseFact::Issued { .. }, Some(_)) => Applied::Ignored,
        (
            PurchaseFact::Issued {
                amended: _,
                purchase_order_id,
                number,
                revision,
                sales_order_id,
                expected_date,
                lines,
            },
            None,
        ) => {
            let record = ExpectedOrder {
                key: OrderKey {
                    tenant_id: warehouse.tenant,
                    organization_id: warehouse.organization,
                    purchase_order_id: *purchase_order_id,
                },
                purchase_order_number: Some(number.clone()),
                sales_order_id: *sales_order_id,
                expected_date: Some(expected_date.clone()),
                revision: *revision,
                state: OrderState::Open,
                lines: lines
                    .iter()
                    .map(|line| ExpectedLine {
                        line_id: line.line_id,
                        sku: line.sku.clone(),
                        product_revision: line.product_revision.clone(),
                        article_version: line.article_version.clone(),
                        stock: warehouse.stock_in(
                            &line.sku,
                            line.product_revision.as_deref(),
                            &line.unit,
                        ),
                        ordered: line.ordered,
                        received: 0,
                    })
                    .collect(),
                cancellation: None,
                events: Vec::new(),
                schema_version: SCHEMA_VERSION,
            };
            orders(db)
                .insert_one(&record)
                .session(&mut *session)
                .await
                .map_err(stock_admission::retry_first_write)?;
            Applied::Applied
        }
        (
            PurchaseFact::Cancelled {
                number,
                revision,
                reason,
                ..
            },
            record,
        ) => {
            let cancellation = bson::to_bson(&Cancellation {
                reason: reason.clone(),
                message_id,
            })
            .map_err(Error::custom)?;
            let mut set = doc! {
                "state": "cancelled", "revision": revision, "cancellation": cancellation,
                "updatedAt": DateTime::now(),
            };
            if record.is_none() {
                set.insert("purchaseOrderNumber", number.clone());
                set.insert("schemaVersion", SCHEMA_VERSION);
                set.insert("lines", Bson::Array(Vec::new()));
            }
            orders(db)
                .update_one(doc! {"_id": &key}, doc! {"$set": set})
                .upsert(true)
                .session(&mut *session)
                .await
                .map_err(stock_admission::retry_first_write)?;
            Applied::Applied
        }
    };
    let name = match outcome {
        Applied::Applied => "applied",
        Applied::Ignored => "ignored",
    };
    inbox
        .insert_one(doc! {
            "_id": inbox_key, "intent": intent, "outcome": name,
            "processedAt": DateTime::now(), "schemaVersion": SCHEMA_VERSION,
        })
        .session(session)
        .await
        .map_err(stock_admission::retry_first_write)?;
    Ok(outcome)
}

/// A Sales order line waiting for stock of one article.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Waiting {
    pub(crate) row: usize,
    pub(crate) order_id: Uuid,
    pub(crate) line_id: Uuid,
    pub(crate) delivery_date: Option<String>,
    pub(crate) reserved_since: i64,
    pub(crate) outstanding: i32,
}

/// Who is served first: the earliest delivery date (none last), then the earliest
/// reservation, then order and line ID.
pub(crate) fn priority(waiting: &mut [Waiting]) {
    waiting.sort_by(|a, b| {
        (
            a.delivery_date.is_none(),
            &a.delivery_date,
            a.reserved_since,
        )
            .cmp(&(
                b.delivery_date.is_none(),
                &b.delivery_date,
                b.reserved_since,
            ))
            .then_with(|| (a.order_id, a.line_id).cmp(&(b.order_id, b.line_id)))
    });
}

/// How much of `free` each waiting line gets, in priority order.
pub(crate) fn share(mut free: i32, waiting: &mut [Waiting]) -> Vec<(usize, i32)> {
    priority(waiting);
    let mut takes = Vec::new();
    for (index, line) in waiting.iter().enumerate() {
        if free == 0 {
            break;
        }
        let take = free.min(line.outstanding);
        if take > 0 {
            takes.push((index, take));
            free -= take;
        }
    }
    takes
}

pub(crate) fn row_ids(row: &Document) -> Option<(Uuid, Uuid)> {
    let key = row.get_document("_id").ok()?;
    Some((
        Uuid::parse_str(key.get_str("orderId").ok()?).ok()?,
        Uuid::parse_str(key.get_str("lineId").ok()?).ok()?,
    ))
}

/// Requested delivery dates of the given Sales orders, as Inventory last applied them.
pub(crate) async fn delivery_dates(
    db: &Database,
    tenant: Uuid,
    organization: Uuid,
    order_ids: impl Iterator<Item = Uuid>,
    session: Option<&mut ClientSession>,
) -> Result<HashMap<Uuid, Option<String>>> {
    let ids: Vec<Bson> = order_ids
        .map(|id| {
            let mut key = preview::scoped(tenant, organization);
            key.insert("orderId", id.to_string());
            Bson::Document(key)
        })
        .collect();
    let filter = doc! {"_id": {"$in": ids}};
    let collection = db.collection::<Document>("sales_orders");
    let records: Vec<Document> = match session {
        Some(session) => {
            collection
                .find(filter)
                .session(&mut *session)
                .await?
                .stream(&mut *session)
                .try_collect()
                .await?
        }
        None => collection.find(filter).await?.try_collect().await?,
    };
    Ok(records
        .iter()
        .filter_map(|record| {
            let id =
                Uuid::parse_str(record.get_document("_id").ok()?.get_str("orderId").ok()?).ok()?;
            Some((id, record.get_str("deliveryDate").ok().map(str::to_owned)))
        })
        .collect())
}

/// Open reservation rows of Sales order lines on this stock.
pub(crate) fn waiting_filter(stock: &Document, short_only: bool) -> Document {
    let mut filter = doc! {
        "stock": stock, "sourceEventId": {"$exists": true}, "cancellation": {"$exists": false},
        // A fully shipped line waits for nothing.
        "requested": {"$gt": 0},
    };
    if short_only {
        filter.insert("outstanding", doc! {"$gt": 0});
    }
    filter
}

fn waiting_lines(rows: &[Document], dates: &HashMap<Uuid, Option<String>>) -> Result<Vec<Waiting>> {
    let mut waiting = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        // A line that warehouse work holds is not changed here; a partly shipped one is.
        if !sales_order::plain_or_shipped(row) {
            continue;
        }
        let (order_id, line_id) = row_ids(row).ok_or_else(|| reject(Rejected::Inconsistent))?;
        waiting.push(Waiting {
            row: index,
            order_id,
            line_id,
            delivery_date: dates.get(&order_id).cloned().flatten(),
            reserved_since: row
                .get_datetime("createdAt")
                .map(|at| at.timestamp_millis())
                .unwrap_or(i64::MAX),
            outstanding: row
                .get_i32("outstanding")
                .map_err(|_| reject(Rejected::Inconsistent))?,
        });
    }
    Ok(waiting)
}

/// Books `quantity` of one line into its stock and allocates the free stock to waiting
/// Sales order lines. Returns the allocations.
async fn book(
    session: &mut ClientSession,
    db: &Database,
    scope: nabs_identity::Scope,
    line: &ExpectedLine,
    actual: Option<&ArticleVersion>,
    initial: Option<&ArticleVersion>,
    quantity: i32,
) -> Result<(Option<ArticleVersion>, Vec<Allocation>)> {
    let stock = &line.stock;
    let unit = unit_of(stock)?;
    for (field, expected) in [
        ("tenantId", scope.tenant),
        ("organizationId", scope.organization),
    ] {
        if stock.get_str(field) != Ok(expected.to_string().as_str()) {
            return Err(reject(Rejected::Inconsistent));
        }
    }
    // The first receipt of an article opens its stock.
    let balance = crate::warehouse::pool_row(db, session, stock, true)
        .await?
        .ok_or_else(|| reject(Rejected::Inconsistent))?;
    let mut pool = stock::Pool::read(&balance)?;
    let (version, adopted) = pool.receive(actual, quantity, initial)?;
    if let Some(initial) = adopted {
        stock::adopt_holds(db, stock, &initial.document(), session).await?;
    }
    let served = serve(
        session,
        db,
        (scope.tenant, scope.organization),
        &balance,
        pool,
    )
    .await?;
    Ok((
        version,
        served
            .into_iter()
            .map(|served| Allocation {
                sales_order_id: served.sales_order_id,
                line_id: served.line_id,
                sku: line.sku.clone(),
                product_revision: line.product_revision.clone(),
                quantity: served.quantity,
                unit: unit.to_owned(),
                delivery_date: served.delivery_date,
            })
            .collect(),
    ))
}

/// Pieces handed to one waiting Sales order line.
pub(crate) struct Served {
    pub(crate) sales_order_id: Uuid,
    pub(crate) line_id: Uuid,
    pub(crate) quantity: i32,
    pub(crate) delivery_date: Option<String>,
}

/// The lines waiting for this stock with their rows, in the order they are served.
pub(crate) async fn in_turn(
    session: &mut ClientSession,
    db: &Database,
    (tenant, organization): (Uuid, Uuid),
    stock: &Document,
) -> Result<Vec<(Waiting, Document)>> {
    let rows: Vec<Document> = preview::reservations(db)
        .find(waiting_filter(stock, true))
        .session(&mut *session)
        .await?
        .stream(&mut *session)
        .try_collect()
        .await?;
    let order_ids: Vec<Uuid> = rows
        .iter()
        .filter_map(|row| row_ids(row).map(|ids| ids.0))
        .collect();
    let dates = delivery_dates(
        db,
        tenant,
        organization,
        order_ids.into_iter(),
        Some(session),
    )
    .await?;
    let mut waiting = waiting_lines(&rows, &dates)?;
    priority(&mut waiting);
    Ok(waiting
        .into_iter()
        .map(|line| {
            let row = rows[line.row].clone();
            (line, row)
        })
        .collect())
}

/// Hands the free stock after a receipt or a release to the waiting
/// Sales order lines: the earliest delivery date first, then the earliest reservation. The
/// caller holds the pool's admission guard in `session`.
pub(crate) async fn serve(
    session: &mut ClientSession,
    db: &Database,
    (tenant, organization): (Uuid, Uuid),
    balance: &Document,
    mut pool: stock::Pool,
) -> Result<Vec<Served>> {
    let stock = balance
        .get_document("_id")
        .map_err(|_| reject(Rejected::Inconsistent))?;
    if pool.unversioned() {
        let mut first = waiting_filter(stock, true);
        first.insert("offeredVersion.label", stock::INITIAL);
        let waiting = preview::reservations(db)
            .find_one(first)
            .session(&mut *session)
            .await?;
        if let Some(row) = waiting
            && let Some(offered) = ArticleVersion::read(&row, "offeredVersion")?
            && pool.adopt(&offered)
        {
            stock::adopt_holds(db, stock, &offered.document(), session).await?;
        }
    }
    let mut served = Vec::new();
    for (line_waiting, row) in &in_turn(session, db, (tenant, organization), stock).await? {
        if pool.taken_by(ArticleVersion::taken_by(row)?).1 == 0 {
            continue;
        }
        let reserved = row
            .get_i32("reserved")
            .map_err(|_| reject(Rejected::Inconsistent))?;
        let outstanding = line_waiting.outstanding;
        let requested = reserved
            .checked_add(outstanding)
            .filter(|n| row.get_i32("requested") == Ok(*n))
            .ok_or_else(|| reject(Rejected::Inconsistent))?;
        let hold = pool.resize(row, requested)?;
        let take = hold.reserved - reserved;
        if take <= 0 || take > outstanding {
            return Err(reject(Rejected::Inconsistent));
        }
        let mut filter = doc! {"_id": row.get("_id")};
        for field in ["requested", "reserved", "outstanding"] {
            filter.insert(
                field,
                row.get_i32(field)
                    .map_err(|_| reject(Rejected::Inconsistent))?,
            );
        }
        let set = doc! {
            "outstanding": outstanding - take,
            "updatedAt": DateTime::now(),
        };
        let result = preview::reservations(db)
            .update_one(filter, hold.update(set)?)
            .session(&mut *session)
            .await?;
        if result.matched_count != 1 {
            return Err(Error::custom(
                "reservation changed while serving waiting orders",
            ));
        }
        served.push(Served {
            sales_order_id: line_waiting.order_id,
            line_id: line_waiting.line_id,
            quantity: take,
            delivery_date: line_waiting.delivery_date.clone(),
        });
    }
    pool.save(session, db, balance).await?;
    Ok(served)
}

/// The command as the API receives it, validated.
pub(crate) struct Command {
    pub scope: nabs_identity::Scope,
    pub purchase_order_id: Uuid,
    pub receipt_id: Uuid,
    pub lines: Vec<ReceivedQuantity>,
    pub(crate) not_accepted: Vec<NotAccepted>,
    /// The day the goods arrived, when they are booked later.
    pub received_on: Option<time::Date>,
    pub(crate) verified: HashMap<Uuid, ArticleVersion>,
    /// The first release of articles whose stock predates versions, looked up beforehand.
    pub(crate) initial: HashMap<String, ArticleVersion>,
    /// The actor's display name from the token, recorded with the receipt.
    pub actor_name: Option<String>,
}

/// Books a receipt once. Returns the receipt and whether this call recorded it.
pub(crate) async fn receive(db: &Database, command: &Command) -> Result<(http::ReceiptView, bool)> {
    let (receipt, created) =
        stock_admission::transaction(db, (db, command), |session, (db, command)| {
            receive_once(session, db, command).boxed()
        })
        .await?;
    let number = orders(db)
        .find_one(doc! {"_id": order_key(
            command.scope.tenant,
            command.scope.organization,
            command.purchase_order_id,
        )?})
        .await?
        .and_then(|order| order.purchase_order_number);
    let view =
        http::ReceiptView::of(&receipt, number).ok_or_else(|| reject(Rejected::Inconsistent))?;
    Ok((view, created))
}

fn receipt_key(command: &Command) -> Result<Bson> {
    bson::to_bson(&ReceiptKey {
        tenant_id: command.scope.tenant,
        organization_id: command.scope.organization,
        receipt_id: command.receipt_id,
    })
    .map_err(Error::custom)
}

/// The receipt as others learn it: one row per ordered line, whatever shelves it went onto.
fn recorded_lines(lines: &[ReceiptLine]) -> Result<Vec<events::RecordedLine>> {
    let mut whole: Vec<ReceiptLine> = Vec::with_capacity(lines.len());
    for part in lines {
        match whole.iter_mut().find(|line| line.line_id == part.line_id) {
            Some(line) => {
                line.quantity += part.quantity;
                line.received_total = part.received_total;
            }
            None => whole.push(part.clone()),
        }
    }
    whole
        .into_iter()
        .map(|line| {
            Ok(events::RecordedLine {
                quantity: amount(line.quantity, &line.unit)
                    .ok_or_else(|| reject(Rejected::Inconsistent))?,
                received_total: amount(line.received_total, &line.unit)
                    .ok_or_else(|| reject(Rejected::Inconsistent))?,
                line_id: line.line_id,
                sku: line.sku,
                product_revision: line.product_revision,
            })
        })
        .collect()
}

/// The unit the line is ordered in, which is also how its goods are counted.
fn ordered_in(line: &ExpectedLine, counted: &str) -> Result<String> {
    let unit = unit_of(&line.stock)?;
    if unit != counted {
        return Err(Error::custom(OtherUnit {
            sku: line.sku.clone(),
            ordered: unit.to_owned(),
            received: counted.to_owned(),
        }));
    }
    Ok(unit.to_owned())
}

async fn receive_once(
    session: &mut ClientSession,
    db: &Database,
    command: &Command,
) -> Result<(Receipt, bool)> {
    let scope = command.scope;
    let key = receipt_key(command)?;
    if let Some(receipt) = receipts(db)
        .find_one(doc! {"_id": &key})
        .session(&mut *session)
        .await?
    {
        if receipt.purchase_order_id != command.purchase_order_id
            || receipt.actor_id != scope.actor
            || receipt.request != command.lines
            || !receipt
                .not_accepted
                .iter()
                .map(|line| &line.goods)
                .eq(&command.not_accepted)
        {
            return Err(reject(Rejected::Conflict));
        }
        return Ok((receipt, false));
    }
    let order_key = order_key(scope.tenant, scope.organization, command.purchase_order_id)?;
    let mut order = orders(db)
        .find_one(doc! {"_id": &order_key})
        .session(&mut *session)
        .await?
        .ok_or_else(|| reject(Rejected::NotFound))?;
    if !order.consistent() {
        return Err(reject(Rejected::Inconsistent));
    }
    if order.lines.is_empty() {
        return Err(reject(Rejected::NotFound));
    }
    if order.state == OrderState::Cancelled {
        return Err(reject(Rejected::Conflict));
    }
    let recorded_at = crate::values::happened_at(command.received_on);
    let mut lines = Vec::with_capacity(command.lines.len());
    let mut allocations = Vec::new();
    let mut not_accepted = Vec::with_capacity(command.not_accepted.len());
    for goods in &command.not_accepted {
        let line = order
            .lines
            .iter()
            .find(|line| line.line_id == goods.line_id)
            .ok_or_else(|| reject(Rejected::OverReceipt))?;
        ordered_in(line, &goods.unit)?;
        not_accepted.push(NotAcceptedLine {
            sku: line.sku.clone(),
            goods: goods.clone(),
        });
    }
    for received in &command.lines {
        let line = order
            .lines
            .iter_mut()
            .find(|line| line.line_id == received.line_id)
            .ok_or_else(|| reject(Rejected::OverReceipt))?;
        let unit = ordered_in(line, &received.unit)?;
        let total = line
            .received
            .checked_add(received.quantity)
            .filter(|total| *total <= line.ordered)
            .ok_or_else(|| reject(Rejected::OverReceipt))?;
        let ordered = line.article_version.as_ref();
        let actual = match received.version_id {
            None => ordered,
            Some(id) => {
                let expected = ordered.ok_or_else(|| reject(Rejected::Conflict))?;
                let verified = command
                    .verified
                    .get(&id)
                    .filter(|v| {
                        v.version_id == id && v.article_id == expected.article_id && v.valid()
                    })
                    .ok_or_else(|| reject(Rejected::Conflict))?;
                Some(verified)
            }
        };
        if let Some(location) = received.location_id {
            crate::warehouse::shelf::receive_onto(
                db,
                session,
                &line.stock,
                location,
                received.quantity,
            )
            .await?;
        }
        journal::book(
            session,
            db,
            journal::Booked {
                kind: journal::GOODS_RECEIPT,
                id: command.receipt_id,
                line: lines.len(),
                stock: &line.stock,
                location: received.location_id,
                delta: received.quantity,
                actor: scope.actor,
                at: recorded_at,
                number: order.purchase_order_number.as_deref(),
                reason: None,
            },
        )
        .await?;
        let initial = command.initial.get(&line.sku);
        let (article_version, served) =
            book(session, db, scope, line, actual, initial, received.quantity).await?;
        allocations.extend(served);
        line.received = total;
        lines.push(ReceiptLine {
            article_version,
            line_id: line.line_id,
            sku: line.sku.clone(),
            product_revision: line.product_revision.clone(),
            quantity: received.quantity,
            received_total: total,
            ordered: line.ordered,
            unit,
            lot: received.lot.clone(),
        });
    }
    let state = if order.lines.iter().all(|line| line.received == line.ordered) {
        OrderState::Received
    } else {
        OrderState::Open
    };
    let mut update = doc! {
        "$set": {
            "lines": bson::to_bson(&order.lines).map_err(Error::custom)?,
            "state": bson::to_bson(&state).map_err(Error::custom)?,
            "updatedAt": DateTime::now(),
        },
    };
    let mut message_id = None;
    if !lines.is_empty() {
        let event = events::recorded(
            scope,
            events::PurchaseReceiptRecorded {
                receipt_id: command.receipt_id,
                purchase_order_id: command.purchase_order_id,
                received_on: command.received_on.map(|day| day.to_string()),
                lines: recorded_lines(&lines)?,
            },
        )
        .map_err(Error::custom)?;
        message_id = Some(event.message_id);
        let outbox = OutboxEvent {
            message_id: event.message_id,
            envelope_json: event.json,
            pending: true,
        };
        update.insert(
            "$push",
            doc! {"events": bson::to_bson(&outbox).map_err(Error::custom)?},
        );
    }
    let result = orders(db)
        .update_one(doc! {"_id": &order_key, "state": "open"}, update)
        .session(&mut *session)
        .await?;
    if result.matched_count != 1 {
        // Fully received meanwhile: nothing is open any more.
        return Err(reject(Rejected::OverReceipt));
    }
    let receipt = Receipt {
        key: ReceiptKey {
            tenant_id: scope.tenant,
            organization_id: scope.organization,
            receipt_id: command.receipt_id,
        },
        purchase_order_id: command.purchase_order_id,
        actor_id: scope.actor,
        actor_name: command.actor_name.clone(),
        request: command.lines.clone(),
        lines,
        not_accepted,
        completes_order: Some(state == OrderState::Received),
        allocations,
        message_id,
        recorded_at,
        schema_version: SCHEMA_VERSION,
    };
    receipts(db)
        .insert_one(&receipt)
        .session(&mut *session)
        .await
        .map_err(stock_admission::retry_first_write)?;
    Ok((receipt, true))
}

/// The purchase order with the oldest unpublished receipt event in the tenant.
async fn next_event(db: &Database) -> Result<Option<ExpectedOrder>> {
    orders(db).find_one(doc! {"events.pending": true}).await
}

async fn mark_sent(db: &Database, order: &ExpectedOrder, message_id: Uuid) -> Result<()> {
    orders(db)
        .update_one(
            doc! {
                "_id": bson::to_bson(&order.key).map_err(Error::custom)?,
                "events": {"$elemMatch": {"messageId": message_id.to_string(), "pending": true}},
            },
            doc! {"$set": {"events.$.pending": false, "events.$.publishedAt": DateTime::now()}},
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod version_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting(
        row: usize,
        order: u128,
        date: Option<&str>,
        since: i64,
        outstanding: i32,
    ) -> Waiting {
        Waiting {
            row,
            order_id: Uuid::from_u128(order),
            line_id: Uuid::from_u128(100 + order),
            delivery_date: date.map(str::to_owned),
            reserved_since: since,
            outstanding,
        }
    }

    #[test]
    fn received_stock_goes_to_the_earliest_delivery_date_first() {
        let mut lines = vec![
            waiting(0, 1, None, 1, 4),
            waiting(1, 2, Some("2027-03-01"), 5, 2),
            waiting(2, 3, Some("2027-02-01"), 9, 3),
            waiting(3, 4, Some("2027-02-01"), 2, 1),
        ];
        let takes = share(5, &mut lines);
        let served: Vec<_> = takes
            .iter()
            .map(|(index, take)| (lines[*index].order_id.as_u128(), *take))
            .collect();
        // Same date: the earlier reservation first; no date last.
        assert_eq!(served, [(4, 1), (3, 3), (2, 1)]);
        assert!(share(0, &mut lines).is_empty());
        let all = share(100, &mut lines);
        assert_eq!(all.iter().map(|(_, take)| take).sum::<i32>(), 10);
    }

    #[test]
    fn a_component_takes_only_versions_that_fit() {
        let version = |id: u128, label: &str| ArticleVersion {
            article_id: Uuid::from_u128(1),
            version_id: Uuid::from_u128(id),
            label: label.into(),
        };
        let wanted = version(11, "v1.1");
        let stock = [
            version(10, "v1.0"),
            wanted.clone(),
            version(12, "v1.2"),
            version(20, "v2.0"),
        ];
        let fits = |row: &Document| {
            let takes = ArticleVersion::taken_by(row).unwrap();
            stock
                .iter()
                .filter(|version| takes(Some(version)))
                .map(|version| version.label.as_str())
                .collect::<Vec<_>>()
        };
        let mut row = doc! { "offeredVersion": wanted.document() };
        assert_eq!(fits(&row), ["v1.1", "v1.2"]);
        row.insert("exactVersion", true);
        assert_eq!(fits(&row), ["v1.1"]);
        assert_eq!(stocked_under(Some("v1.1".into())), None);
        assert_eq!(stocked_under(Some("A".into())), Some("A".into()));
    }

    #[test]
    fn expected_orders_are_consistent_or_unavailable() {
        let line = ExpectedLine {
            article_version: None,
            line_id: Uuid::from_u128(6),
            sku: "MB-GUIDE".into(),
            product_revision: Some("A".into()),
            stock: doc! {"tenantId": "t", "unit": "EA"},
            ordered: 5,
            received: 2,
        };
        let mut order = ExpectedOrder {
            key: OrderKey {
                tenant_id: Uuid::from_u128(1),
                organization_id: Uuid::from_u128(2),
                purchase_order_id: Uuid::from_u128(3),
            },
            purchase_order_number: Some("PO-00000042".into()),
            sales_order_id: Some(Uuid::from_u128(4)),
            expected_date: Some("2027-01-03".into()),
            revision: 2,
            state: OrderState::Open,
            lines: vec![line],
            cancellation: None,
            events: Vec::new(),
            schema_version: SCHEMA_VERSION,
        };
        assert!(order.consistent());
        let stored = bson::to_document(&order).unwrap();
        assert_eq!(
            stored
                .get_document("_id")
                .unwrap()
                .get_str("purchaseOrderId"),
            Ok(Uuid::from_u128(3).to_string().as_str())
        );
        assert_eq!(bson::from_document::<ExpectedOrder>(stored).unwrap(), order);
        let amendment = |count| PurchaseFact::Issued {
            amended: true,
            purchase_order_id: Uuid::from_u128(3),
            number: "PO-00000042".into(),
            sales_order_id: Some(Uuid::from_u128(4)),
            revision: 3,
            expected_date: "2027-01-05".into(),
            lines: vec![OrderedLine {
                line_id: Uuid::from_u128(6),
                sku: "MB-GUIDE".into(),
                product_revision: Some("A".into()),
                article_version: None,
                ordered: count,
                unit: "EA".into(),
            }],
        };
        let mut changed = order.clone();
        assert_ne!(amendment(2).intent(), amendment(3).intent());
        let version = ArticleVersion {
            article_id: Uuid::from_u128(10),
            version_id: Uuid::from_u128(11),
            label: "v1.1".into(),
        };
        let mut versioned = amendment(4);
        if let PurchaseFact::Issued { lines, .. } = &mut versioned {
            lines[0].article_version = Some(version.clone());
        }
        assert_ne!(versioned.intent(), amendment(4).intent());
        changed.amend(&versioned).unwrap();
        assert_eq!(changed.lines[0].article_version.as_ref(), Some(&version));
        assert!(changed.amend(&amendment(4)).is_err());
        if let PurchaseFact::Issued { lines, .. } = &mut versioned {
            lines[0].article_version.as_mut().unwrap().version_id = Uuid::from_u128(12);
        }
        assert!(changed.amend(&versioned).is_err());
        assert_eq!(
            bson::from_document::<ExpectedOrder>(bson::to_document(&changed).unwrap()).unwrap(),
            changed
        );
        // The unit of a line stays; the kept intent names it only when it is not pieces.
        let mut measured = amendment(4);
        if let PurchaseFact::Issued { lines, .. } = &mut measured {
            lines[0].unit = "M".into();
        }
        assert!(order.clone().amend(&measured).is_err());
        assert_ne!(measured.intent(), amendment(4).intent());
        changed.state = OrderState::Cancelled;
        changed.cancellation = Some(Cancellation {
            reason: "Cancelled".into(),
            message_id: Uuid::from_u128(8),
        });
        assert!(changed.amend(&amendment(5)).is_err());
        let mut changed = order.clone();
        assert!(changed.amend(&amendment(1)).is_err());
        changed.amend(&amendment(2)).unwrap();
        assert_eq!(changed.state, OrderState::Received);
        assert_eq!(changed.lines[0].received, 2);
        assert_eq!(changed.revision, 3);
        assert!(changed.consistent());
        order.state = OrderState::Received;
        assert!(!order.consistent());
        order.lines[0].received = 5;
        assert!(order.consistent());
        order.lines[0].received = 6;
        assert!(!order.consistent());
    }

    #[test]
    fn a_receipt_shows_who_recorded_it_and_older_receipts_still_read() {
        let receipt = Receipt {
            key: ReceiptKey {
                tenant_id: Uuid::from_u128(1),
                organization_id: Uuid::from_u128(2),
                receipt_id: Uuid::from_u128(3),
            },
            purchase_order_id: Uuid::from_u128(4),
            actor_id: Uuid::from_u128(5),
            actor_name: Some("Sam Example".into()),
            request: vec![ReceivedQuantity {
                line_id: Uuid::from_u128(6),
                version_id: None,
                quantity: 2,
                unit: "EA".into(),
                location_id: None,
                lot: None,
            }],
            lines: Vec::new(),
            not_accepted: Vec::new(),
            completes_order: None,
            allocations: Vec::new(),
            message_id: Some(Uuid::from_u128(7)),
            recorded_at: DateTime::from_millis(0),
            schema_version: SCHEMA_VERSION,
        };
        let stored = bson::to_document(&receipt).unwrap();
        assert_eq!(
            bson::from_document::<Receipt>(stored.clone()).unwrap(),
            receipt
        );
        let view = serde_json::to_value(http::ReceiptView::of(&receipt, None).unwrap()).unwrap();
        assert_eq!(view["recorded_by"], Uuid::from_u128(5).to_string());
        assert_eq!(view["recorded_by_name"], "Sam Example");
        let mut old = stored;
        old.remove("actorName").unwrap();
        let old = bson::from_document::<Receipt>(old).unwrap();
        let view = serde_json::to_value(http::ReceiptView::of(&old, None).unwrap()).unwrap();
        assert!(view.get("recorded_by_name").is_none());
    }
}
