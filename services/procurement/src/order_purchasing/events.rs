//! Events of purchase orders raised for Sales orders.
//!
//! Procurement publishes `purchase-order.issued.v1` (the issued order with its lines, so that
//! Inventory expects the goods), `purchase-order.amended.v1` (the same order as the supplier
//! confirmed it, with the confirmed date) and `purchase-order.cancelled.v1` (the remainder
//! will not come). Each event is appended to the order's outbox in the same write as the
//! change; the relay publishes them in order with the persisted message ID and marks one sent
//! only after the broker acknowledged it. Inventory's `purchase-receipt.recorded.v1` reports what was
//! received per line as a running total, so applying it again or late changes nothing.
use super::{
    Amount,
    store::{self, Failure, Line, Received},
};
use crate::{
    Scope,
    db::{self, WriteGuard},
    required,
};
use nabs_messaging::{
    Actor, ConnectOptions, Connection, Contract, Delivery, Envelope, Error, JetStream, Kind, Layer,
    Outcome, Quarantine, Route, Scope as Subject, Version, Worker, consumer,
};
use serde::{Deserialize, Serialize};
use std::{io, time::Duration};
use tokio::time::{Instant, sleep, timeout};
use uuid::Uuid;

pub(crate) const STREAM: &str = "NABS_BUSINESS_EVENTS_V1";
const SOURCE: &str = "nabs.procurement";
const INVENTORY: &str = "nabs.inventory";
const DURABLE: &str = "procurement-purchase-receipts-v1";
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(5);
const ACK_WAIT: Duration = Duration::from_secs(30);
const BACKOFF: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];
const APPLY_TIMEOUT: Duration = Duration::from_secs(8);
/// What one purchase order can have; Inventory receives no more either.
pub(super) const MAX_LINES: usize = 50;

fn valid_sku(sku: &str) -> bool {
    nabs_article_code::is_valid(sku)
}

fn valid_revision(revision: Option<&str>) -> bool {
    revision.is_none_or(|revision| {
        (1..=32).contains(&revision.len())
            && revision
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    })
}

fn valid_date(date: &str) -> bool {
    date.parse::<jiff::civil::Date>()
        .is_ok_and(|parsed| parsed.to_string() == date)
}

fn unique<T: PartialEq>(ids: impl Iterator<Item = T> + Clone) -> bool {
    ids.clone()
        .enumerate()
        .all(|(index, id)| ids.clone().take(index).all(|other| other != id))
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct IssuedVersion {
    #[serde(with = "uuid::serde::hyphenated")]
    article_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    version_id: Uuid,
    label: String,
}

/// One line of an issued purchase order: what Inventory expects to receive.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct IssuedLine {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    pub sku: String,
    pub product_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_version: Option<IssuedVersion>,
    pub quantity: Amount,
}

impl IssuedLine {
    /// What Inventory is to receive for this line; nothing for a text line.
    pub(crate) fn of(line: &Line) -> Option<Self> {
        let part = line.line.part.as_ref()?;
        Some(Self {
            line_id: line.line_id,
            sku: part.sku.clone(),
            product_revision: part.product_revision.clone(),
            article_version: line
                .line
                .article_version
                .as_ref()
                .map(|version| IssuedVersion {
                    article_id: version.article_id,
                    version_id: version.version_id,
                    label: version.label.clone(),
                }),
            quantity: line.line.quantity,
        })
    }
}

/// `procurement.event.purchase-order.issued.v1`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PurchaseOrderIssued {
    #[serde(with = "uuid::serde::hyphenated")]
    pub purchase_order_id: Uuid,
    pub purchase_order_number: String,
    pub revision: i32,
    /// Absent for a purchase order for stock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sales_order_id: Option<Uuid>,
    #[serde(with = "uuid::serde::hyphenated")]
    pub supplier_id: Uuid,
    pub expected_date: String,
    pub lines: Vec<IssuedLine>,
}

/// A full snapshot also works when the amendment arrives before the issue.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct PurchaseOrderAmended(pub PurchaseOrderIssued);

/// `procurement.event.purchase-order.cancelled.v1`: what is not received yet will not come.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PurchaseOrderCancelled {
    #[serde(with = "uuid::serde::hyphenated")]
    pub purchase_order_id: Uuid,
    pub purchase_order_number: String,
    pub revision: i32,
    pub reason: String,
}

fn valid_number(number: &str) -> bool {
    (1..=32).contains(&number.len())
        && number
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
}

macro_rules! contract {
    ($name:ty, $domain:literal, $resource:literal, $action:literal, $version:literal, $support:literal, |$payload:ident| $valid:expr) => {
        impl Contract for $name {
            const ROUTE: Route<'static> = Route {
                layer: Layer::Business,
                domain: $domain,
                kind: Kind::Event,
                resource: $resource,
                action: $action,
            };
            const SCHEMA_VERSION: &'static str = $version;
            const PROTOCOL_SUPPORT: &'static str = "=1.0.0";
            const SCHEMA_SUPPORT: &'static str = $support;
            const DELIVERY: Delivery = Delivery::JetStream(STREAM);

            fn validate(&self) -> Result<(), Error> {
                let $payload = self;
                if $valid {
                    Ok(())
                } else {
                    Err(Error::InvalidEnvelope(concat!($resource, " ", $action)))
                }
            }
        }
    };
}

/// The same event with a line that is not in pieces. An older reader takes only pieces, so an
/// order of pieces stays at 1.1.0; the messaging crate ties one version to one type.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct Measured<T>(pub T);

contract!(
    PurchaseOrderIssued,
    "procurement",
    "purchase-order",
    "issued",
    "1.1.0",
    "=1.1.0",
    |event| event.whole() && event.consistent()
);

contract!(
    Measured<PurchaseOrderIssued>,
    "procurement",
    "purchase-order",
    "issued",
    "1.2.0",
    "=1.2.0",
    |event| !event.0.whole() && event.0.consistent()
);

contract!(
    PurchaseOrderAmended,
    "procurement",
    "purchase-order",
    "amended",
    "1.1.0",
    "=1.1.0",
    |event| event.0.whole() && event.consistent()
);

contract!(
    Measured<PurchaseOrderAmended>,
    "procurement",
    "purchase-order",
    "amended",
    "1.2.0",
    "=1.2.0",
    |event| !event.0.0.whole() && event.0.consistent()
);

impl PurchaseOrderAmended {
    fn consistent(&self) -> bool {
        self.0.revision >= 3
            && self.0.consistent()
            && self.0.lines.iter().all(|line| line.quantity.orderable())
    }
}

impl PurchaseOrderIssued {
    fn whole(&self) -> bool {
        self.lines.iter().all(|line| line.quantity.whole())
    }

    fn consistent(&self) -> bool {
        !self.purchase_order_id.is_nil()
            && self.sales_order_id.is_none_or(|id| !id.is_nil())
            && !self.supplier_id.is_nil()
            && valid_number(&self.purchase_order_number)
            && self.revision >= 2
            && valid_date(&self.expected_date)
            && (1..=MAX_LINES).contains(&self.lines.len())
            && unique(self.lines.iter().map(|line| line.line_id))
            && self.lines.iter().all(|line| {
                !line.line_id.is_nil()
                    && valid_sku(&line.sku)
                    && valid_revision(line.product_revision.as_deref())
                    && line.article_version.as_ref().is_none_or(|version| {
                        !version.article_id.is_nil()
                            && !version.version_id.is_nil()
                            && super::owners::valid_label(&version.label)
                    })
                    && line.quantity.0 > 0
            })
    }
}

contract!(
    PurchaseOrderCancelled,
    "procurement",
    "purchase-order",
    "cancelled",
    "1.0.0",
    "=1.0.0",
    |event| {
        !event.purchase_order_id.is_nil()
            && valid_number(&event.purchase_order_number)
            && event.revision >= 3
            && event.reason.trim() == event.reason
            && (1..=500).contains(&event.reason.chars().count())
            && !event.reason.chars().any(char::is_control)
    }
);

/// A new tenant-scoped Procurement event by the verified actor; it starts a correlation.
fn envelope<T: Contract>(scope: Scope, actor: Uuid, payload: T) -> Result<Envelope<T>, Error> {
    let message_id = Uuid::new_v4();
    let schema = Version::parse(T::SCHEMA_VERSION).map_err(|_| Error::InvalidContract)?;
    let event = Envelope {
        message_id,
        message_type: T::ROUTE.subject(1, Subject::Tenant(scope.tenant_id), schema.major)?,
        protocol_version: Version::new(1, 0, 0),
        schema_version: schema,
        service_version: Version::parse(env!("CARGO_PKG_VERSION"))
            .map_err(|_| Error::InvalidContract)?,
        timestamp: jiff::Timestamp::now().to_string(),
        source_service: SOURCE.into(),
        tenant_id: Some(scope.tenant_id),
        organization_id: Some(scope.organization_id),
        actor: Some(Actor {
            id: actor.to_string(),
            kind: "user".into(),
        }),
        correlation_id: message_id,
        causation_id: None,
        traceparent: None,
        tracestate: None,
        payload,
    };
    event.validate()?;
    Ok(event)
}

fn issued(
    scope: Scope,
    actor: Uuid,
    payload: PurchaseOrderIssued,
) -> Result<Envelope<PurchaseOrderIssued>, Error> {
    envelope(scope, actor, payload)
}

fn cancelled(
    scope: Scope,
    actor: Uuid,
    payload: PurchaseOrderCancelled,
) -> Result<Envelope<PurchaseOrderCancelled>, Error> {
    envelope(scope, actor, payload)
}

/// A purchase order event with its message ID, as the outbox keeps it.
pub(crate) enum Change {
    Issued(PurchaseOrderIssued),
    Amended(PurchaseOrderIssued),
    Cancelled(PurchaseOrderCancelled),
}

impl Change {
    pub(crate) fn event(self, scope: Scope, actor: Uuid) -> Result<(Uuid, String), Error> {
        fn kept<T: Contract + Serialize>(event: Envelope<T>) -> Result<(Uuid, String), Error> {
            let json = serde_json::to_string(&event).map_err(Error::Serialize)?;
            Ok((event.message_id, json))
        }
        match self {
            Self::Issued(order) if order.whole() => kept(issued(scope, actor, order)?),
            Self::Issued(order) => kept(envelope(scope, actor, Measured(order))?),
            Self::Amended(order) if order.whole() => {
                kept(envelope(scope, actor, PurchaseOrderAmended(order))?)
            }
            Self::Amended(order) => kept(envelope(
                scope,
                actor,
                Measured(PurchaseOrderAmended(order)),
            )?),
            Self::Cancelled(order) => kept(cancelled(scope, actor, order)?),
        }
    }
}

/// A stored outbox envelope.
enum Outgoing {
    Issued(Envelope<PurchaseOrderIssued>),
    MeasuredIssued(Envelope<Measured<PurchaseOrderIssued>>),
    Amended(Envelope<PurchaseOrderAmended>),
    MeasuredAmended(Envelope<Measured<PurchaseOrderAmended>>),
    Cancelled(Envelope<PurchaseOrderCancelled>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageType {
    message_type: String,
    schema_version: Version,
}

fn decode<T: Contract>(json: &str) -> Result<Envelope<T>, Error> {
    let event: Envelope<T> = serde_json::from_str(json).map_err(Error::Deserialize)?;
    event.validate()?;
    Ok(event)
}

impl Outgoing {
    fn decode(json: &str) -> Result<Self, Error> {
        let probe: MessageType = serde_json::from_str(json).map_err(Error::Deserialize)?;
        let subject: nabs_messaging::Subject = probe.message_type.parse()?;
        let measured = probe.schema_version >= Version::new(1, 2, 0);
        match (
            subject.resource.as_str(),
            subject.action.as_str(),
            subject.schema_major,
        ) {
            ("purchase-order", "issued", 1) if measured => decode(json).map(Self::MeasuredIssued),
            ("purchase-order", "amended", 1) if measured => decode(json).map(Self::MeasuredAmended),
            ("purchase-order", "issued", 1) => decode(json).map(Self::Issued),
            ("purchase-order", "amended", 1) => decode(json).map(Self::Amended),
            ("purchase-order", "cancelled", 1) => decode(json).map(Self::Cancelled),
            _ => Err(Error::InvalidEnvelope("procurement purchase order event")),
        }
    }

    /// Message ID, tenant, organization and purchase order of the event.
    fn identity(&self) -> (Uuid, Option<Uuid>, Option<Uuid>, Uuid) {
        fn of<T>(event: &Envelope<T>, order: Uuid) -> (Uuid, Option<Uuid>, Option<Uuid>, Uuid) {
            (
                event.message_id,
                event.tenant_id,
                event.organization_id,
                order,
            )
        }
        match self {
            Self::Issued(event) => of(event, event.payload.purchase_order_id),
            Self::MeasuredIssued(event) => of(event, event.payload.0.purchase_order_id),
            Self::Amended(event) => of(event, event.payload.0.purchase_order_id),
            Self::MeasuredAmended(event) => of(event, event.payload.0.0.purchase_order_id),
            Self::Cancelled(event) => of(event, event.payload.purchase_order_id),
        }
    }

    async fn publish(&self, jetstream: &JetStream) -> Result<(), Error> {
        match self {
            Self::Issued(event) => jetstream.publish(event).await.map(drop),
            Self::MeasuredIssued(event) => jetstream.publish(event).await.map(drop),
            Self::MeasuredAmended(event) => jetstream.publish(event).await.map(drop),
            Self::Amended(event) => jetstream.publish(event).await.map(drop),
            Self::Cancelled(event) => jetstream.publish(event).await.map(drop),
        }
    }
}

fn outgoing(pending: &store::Pending) -> Result<Outgoing, Error> {
    let event = pending
        .next()
        .ok_or(Error::InvalidEnvelope("procurement outbox"))?;
    let outgoing = Outgoing::decode(&event.envelope_json)?;
    if outgoing.identity()
        != (
            event.message_id,
            Some(pending.tenant_id),
            Some(pending.organization_id),
            pending.purchase_order_id,
        )
    {
        return Err(Error::InvalidEnvelope("procurement outbox identity"));
    }
    Ok(outgoing)
}

async fn connect(user: &str, inbox: &str, retry: bool) -> io::Result<Connection> {
    let mut options =
        ConnectOptions::with_user_and_password(user.into(), required("NATS_PASSWORD")?)
            .custom_inbox_prefix(inbox)
            .connection_timeout(Duration::from_secs(3));
    if retry {
        options = options.retry_on_initial_connect();
    }
    Connection::connect(&required("NATS_URL")?, options)
        .await
        .map_err(|_| io::Error::other("Procurement broker operation unavailable"))
}

async fn open_store() -> io::Result<(db::Store, store::Store)> {
    let db = db::Store::open().await?;
    let orders = store::Store::open(db.database()).await?;
    Ok((db, orders))
}

/// Publishes the order purchase outbox of every tenant; each event goes to its own tenant's
/// subject.
pub(crate) async fn relay() -> io::Result<()> {
    #[derive(Debug)]
    enum Stage {
        Read,
        Invalid,
        Timeout,
        Publish,
        Mark,
    }

    let (_drafts, orders) = open_store().await?;
    let broker = connect("procurement_relay", "_INBOX.procurement-relay", true).await?;
    let jetstream = broker.jetstream(PUBLISH_TIMEOUT);
    let idle = Duration::from_millis(300);
    let mut backoff = idle;
    loop {
        let result: Result<bool, Stage> = async {
            let Some(pending) = orders.next_event().await.map_err(|_| Stage::Read)? else {
                return Ok(false);
            };
            let event = outgoing(&pending).map_err(|_| Stage::Invalid)?;
            timeout(PUBLISH_TIMEOUT, event.publish(&jetstream))
                .await
                .map_err(|_| Stage::Timeout)?
                .map_err(|_| Stage::Publish)?;
            orders.mark_sent(&pending).await.map_err(|_| Stage::Mark)?;
            Ok(true)
        }
        .await;
        match result {
            Ok(true) => backoff = idle,
            Ok(false) => {
                backoff = idle;
                sleep(idle).await;
            }
            Err(stage) => {
                tracing::warn!(?stage, "Procurement outbox pending; backing off");
                sleep(backoff).await;
                backoff = (backoff * 2).min(PUBLISH_TIMEOUT);
            }
        }
    }
}

/// One line of an Inventory receipt: this receipt's quantity and the running total.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReceivedLine {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    pub sku: String,
    pub product_revision: Option<String>,
    pub quantity: Amount,
    pub received_total: Amount,
}

/// `inventory.event.purchase-receipt.recorded.v1` as Procurement reads it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PurchaseReceiptRecorded {
    #[serde(with = "uuid::serde::hyphenated")]
    pub receipt_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    pub purchase_order_id: Uuid,
    /// The day the goods arrived, when they were booked later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_on: Option<String>,
    pub lines: Vec<ReceivedLine>,
}

contract!(
    PurchaseReceiptRecorded,
    "inventory",
    "purchase-receipt",
    "recorded",
    "1.0.0",
    // 1.1.0 has a line that is not in pieces.
    ">=1.0.0, <1.2.0",
    |event| {
        !event.receipt_id.is_nil()
            && !event.purchase_order_id.is_nil()
            && (1..=MAX_LINES).contains(&event.lines.len())
            && unique(event.lines.iter().map(|line| line.line_id))
            && event.lines.iter().all(|line| {
                !line.line_id.is_nil()
                    && valid_sku(&line.sku)
                    && valid_revision(line.product_revision.as_deref())
                    && line.quantity.0 > 0
                    && line.quantity.1 == line.received_total.1
                    && line.quantity <= line.received_total
            })
    }
);

/// Inventory's receipts of every tenant.
fn receipt_filter() -> Result<String, Error> {
    PurchaseReceiptRecorded::ROUTE.all_scopes(1, 1)
}

fn durable_config(filter: String) -> consumer::pull::Config {
    consumer::pull::Config {
        durable_name: Some(DURABLE.into()),
        filter_subject: filter,
        deliver_policy: consumer::DeliverPolicy::All,
        ack_policy: consumer::AckPolicy::Explicit,
        ack_wait: ACK_WAIT,
        max_ack_pending: 1,
        max_deliver: -1,
        ..Default::default()
    }
}

/// Creates the durable that reads Inventory's receipts of every tenant. An existing
/// single-tenant durable is widened in place and keeps its position.
pub(crate) async fn provision() -> io::Result<()> {
    let filter = receipt_filter().map_err(|_| io::Error::other("Invalid receipt subject"))?;
    let broker = connect("provisioner", "_INBOX.procurement-receipts", false).await?;
    let jetstream = broker.jetstream(Duration::from_secs(5));
    let stream = jetstream
        .operations()
        .get_stream_no_info(STREAM)
        .await
        .map_err(|_| io::Error::other("Procurement broker operation unavailable"))?;
    let durable: consumer::PullConsumer = stream
        .create_consumer(durable_config(filter.clone()))
        .await
        .map_err(|_| io::Error::other("Procurement broker operation unavailable"))?;
    let actual = &durable.cached_info().config;
    if actual.filter_subject != filter
        || actual.ack_policy != consumer::AckPolicy::Explicit
        || actual.max_ack_pending != 1
        || actual.ack_wait != ACK_WAIT
    {
        return Err(io::Error::other(
            "Procurement receipt durable policy does not match configuration",
        ));
    }
    Ok(())
}

const INVALID: &str = "invalid-or-forbidden-envelope";

/// The receipt and its scope, if the decoded event is an Inventory fact. The scope is the
/// subject's tenant (equal to the envelope's, checked by decoding) and the envelope's
/// organization; the purchase order is then looked up in that scope only.
fn permitted(event: Envelope<PurchaseReceiptRecorded>) -> Option<(Scope, PurchaseReceiptRecorded)> {
    let scope = Scope {
        tenant_id: event.tenant_id?,
        organization_id: event.organization_id?,
    };
    (event.source_service == INVENTORY
        && event
            .actor
            .as_ref()
            .is_some_and(|actor| Uuid::parse_str(&actor.id).is_ok_and(|id| !id.is_nil())))
    .then_some((scope, event.payload))
}

/// What to do with one receipt once it was applied or refused.
fn outcome(result: Result<Received, Failure>) -> Outcome {
    match result {
        Ok(_) => Outcome::Ack,
        Err(Failure::NotFound) => Outcome::Quarantine("unknown-purchase-order"),
        Err(Failure::Conflict | Failure::Invalid) => Outcome::Quarantine("conflicting-receipt"),
        Err(Failure::Unavailable) => Outcome::Retry,
    }
}

/// Redeliver unavailable storage with backoff; quarantine definite failures and the fifth.
fn worker() -> Worker<'static> {
    Worker::new(STREAM, DURABLE, &BACKOFF).invalid_reason(INVALID)
}

/// Records Inventory's receipts on the purchase orders of the receipt's own scope.
pub(crate) async fn consume_receipts() -> io::Result<()> {
    let (drafts, orders) = open_store().await?;
    let guard = WriteGuard::open(drafts.database()).await?;
    let broker = connect(
        "procurement_inventory",
        "_INBOX.procurement-receipts",
        false,
    )
    .await?;
    let jetstream = broker.jetstream(Duration::from_secs(5));
    let stopped = worker()
        .run::<PurchaseReceiptRecorded>(
            &jetstream,
            async |received| {
                let recorded = received.envelope.timestamp.parse::<jiff::Timestamp>();
                let (Some((scope, receipt)), Ok(recorded)) =
                    (permitted(received.envelope), recorded)
                else {
                    return Outcome::Quarantine(INVALID);
                };
                let Ok(received_on) = receipt.received_on.as_deref().map_or_else(
                    || Ok(recorded.to_zoned_datetime(jiff::tz::TimeZone::UTC).date()),
                    str::parse::<jiff::civil::Date>,
                ) else {
                    return Outcome::Quarantine(INVALID);
                };
                outcome(
                    orders
                        .record_receipt(
                            &guard,
                            scope,
                            receipt.purchase_order_id,
                            receipt.lines,
                            received_on,
                            Instant::now() + APPLY_TIMEOUT,
                        )
                        .await,
                )
            },
            async |record: Quarantine<'_>| {
                let delivered = i64::try_from(record.delivered).unwrap_or(i64::MAX);
                let stored = drafts
                    .quarantine(
                        record.stream,
                        record.stream_sequence,
                        delivered,
                        record.reason,
                    )
                    .await
                    .is_ok();
                if stored {
                    let reason = record.reason;
                    tracing::warn!(reason, "Procurement quarantined an Inventory receipt");
                }
                stored
            },
        )
        .await;
    Err(io::Error::other(match stopped {
        Error::ConsumerEnded => "Procurement receipt consumer stream ended",
        _ => "Procurement broker operation unavailable",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order_purchasing::{pieces, tests::metres};

    fn scope() -> Scope {
        Scope {
            tenant_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
        }
    }

    fn issued_payload() -> PurchaseOrderIssued {
        PurchaseOrderIssued {
            purchase_order_id: Uuid::from_u128(3),
            purchase_order_number: "PO-00000042".into(),
            revision: 2,
            sales_order_id: Some(Uuid::from_u128(4)),
            supplier_id: Uuid::from_u128(5),
            expected_date: "2027-01-03".into(),
            lines: vec![IssuedLine {
                line_id: Uuid::from_u128(6),
                sku: "MB-GUIDE".into(),
                product_revision: Some("A".into()),
                article_version: Some(IssuedVersion {
                    article_id: Uuid::from_u128(7),
                    version_id: Uuid::from_u128(8),
                    label: "v1.2".into(),
                }),
                quantity: pieces(5),
            }],
        }
    }

    #[test]
    fn issued_and_cancelled_events_round_trip_through_the_outbox() {
        let event = issued(scope(), Uuid::from_u128(9), issued_payload()).unwrap();
        assert_eq!(
            event.message_type,
            "v1.business.00000000-0000-0000-0000-000000000001.procurement.event.purchase-order.issued.v1"
        );
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["schemaVersion"], "1.1.0");
        assert_eq!(
            json["payload"]["lines"][0]["articleVersion"]["versionId"],
            Uuid::from_u128(8).to_string()
        );
        assert_eq!(
            json["payload"]["lines"][0]["quantity"],
            serde_json::json!({"value": "5", "unit": "EA"})
        );
        assert!(matches!(
            Outgoing::decode(&json.to_string()).unwrap(),
            Outgoing::Issued(_)
        ));
        let cancel = cancelled(
            scope(),
            Uuid::from_u128(9),
            PurchaseOrderCancelled {
                purchase_order_id: Uuid::from_u128(3),
                purchase_order_number: "PO-00000042".into(),
                revision: 3,
                reason: "Supplier cannot deliver".into(),
            },
        )
        .unwrap();
        let decoded = Outgoing::decode(&serde_json::to_string(&cancel).unwrap()).unwrap();
        assert_eq!(
            decoded.identity(),
            (
                cancel.message_id,
                Some(Uuid::from_u128(1)),
                Some(Uuid::from_u128(2)),
                Uuid::from_u128(3)
            )
        );
    }

    #[test]
    fn the_published_examples_are_what_both_sides_read() {
        let versioned = include_str!(
            "../../../../contracts/examples/nats/procurement-purchase-order-issued-v1.1.json"
        );
        assert!(matches!(
            Outgoing::decode(versioned),
            Ok(Outgoing::Issued(_))
        ));
        assert!(Outgoing::decode(&versioned.replace("1.1.0", "1.0.0")).is_err());
        let cancelled = include_str!(
            "../../../../contracts/examples/nats/procurement-purchase-order-cancelled-v1.json"
        );
        assert!(matches!(
            Outgoing::decode(cancelled),
            Ok(Outgoing::Cancelled(_))
        ));
        let recorded = include_str!(
            "../../../../contracts/examples/nats/inventory-purchase-receipt-recorded-v1.json"
        );
        let receipt = decode::<PurchaseReceiptRecorded>(recorded).unwrap();
        assert_eq!(receipt.payload.lines[0].received_total, pieces(1));
    }

    #[test]
    fn amendments_fit_the_receiving_warehouse_contract() {
        let mut order = issued_payload();
        order.revision = 3;
        order.lines[0].quantity = pieces(1_000_000);
        assert!(PurchaseOrderAmended(order.clone()).validate().is_ok());
        order.lines[0].quantity = pieces(1_000_001);
        assert!(PurchaseOrderAmended(order).validate().is_err());
    }

    #[test]
    fn only_an_order_with_a_measured_line_is_sent_in_the_new_version() {
        let sent = |change: Change| {
            let (id, json) = change.event(scope(), Uuid::from_u128(9)).unwrap();
            assert_eq!(Outgoing::decode(&json).unwrap().identity().0, id);
            let event: serde_json::Value = serde_json::from_str(&json).unwrap();
            let line = event["payload"]["lines"]
                .as_array()
                .unwrap()
                .last()
                .unwrap();
            (event["schemaVersion"].clone(), line["quantity"].clone())
        };
        let mut order = issued_payload();
        order.revision = 3;
        assert_eq!(sent(Change::Issued(order.clone())).0, "1.1.0");
        assert_eq!(sent(Change::Amended(order.clone())).0, "1.1.0");
        let mut cable = order.lines[0].clone();
        cable.line_id = Uuid::from_u128(16);
        cable.quantity = metres("2.35");
        order.lines.push(cable);
        for change in [Change::Issued(order.clone()), Change::Amended(order)] {
            let (version, quantity) = sent(change);
            assert_eq!(version, "1.2.0");
            assert_eq!(quantity, serde_json::json!({"value": "2.35", "unit": "M"}));
        }
    }

    #[test]
    fn the_receipt_of_a_measured_line_is_read() {
        let mut event: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../contracts/examples/nats/inventory-purchase-receipt-recorded-v1.json"
        ))
        .unwrap();
        event["schemaVersion"] = "1.1.0".into();
        let line = &mut event["payload"]["lines"][0];
        line["quantity"] = serde_json::json!({"value": "2.35", "unit": "M"});
        line["receivedTotal"] = serde_json::json!({"value": "100", "unit": "M"});
        let receipt = decode::<PurchaseReceiptRecorded>(&event.to_string()).unwrap();
        assert_eq!(receipt.payload.lines[0].received_total, metres("100"));
        event["payload"]["lines"][0]["receivedTotal"]["unit"] = "KG".into();
        assert!(decode::<PurchaseReceiptRecorded>(&event.to_string()).is_err());
    }

    #[test]
    fn issued_events_outside_the_rules_are_rejected() {
        let mut no_lines = issued_payload();
        no_lines.lines.clear();
        let mut empty_line = issued_payload();
        empty_line.lines[0].quantity = pieces(0);
        let mut twice = issued_payload();
        twice.lines.push(twice.lines[0].clone());
        let mut bad_date = issued_payload();
        bad_date.expected_date = "2027-02-30".into();
        let mut draft = issued_payload();
        draft.revision = 1;
        for payload in [no_lines, empty_line, twice, bad_date, draft] {
            assert!(issued(scope(), Uuid::from_u128(9), payload).is_err());
        }
    }

    #[test]
    fn receipts_go_back_to_inventory_only_for_unavailable_storage() {
        use nabs_messaging::Settlement;
        let action = |delivered, result| worker().settle(delivered, outcome(result));
        assert_eq!(action(1, Ok(Received::Applied)), Settlement::Ack);
        assert_eq!(action(3, Ok(Received::Unchanged)), Settlement::Ack);
        assert_eq!(
            action(1, Err(Failure::Unavailable)),
            Settlement::Nak(Duration::from_secs(1))
        );
        assert_eq!(
            action(4, Err(Failure::Unavailable)),
            Settlement::Nak(Duration::from_secs(8))
        );
        assert_eq!(
            action(5, Err(Failure::Unavailable)),
            Settlement::Quarantine("retry-exhausted")
        );
        assert_eq!(
            action(1, Err(Failure::NotFound)),
            Settlement::Quarantine("unknown-purchase-order")
        );
        assert_eq!(
            action(1, Err(Failure::Conflict)),
            Settlement::Quarantine("conflicting-receipt")
        );
    }

    #[test]
    fn a_receipt_line_never_exceeds_its_running_total() {
        let receipt = |quantity, total| PurchaseReceiptRecorded {
            receipt_id: Uuid::from_u128(7),
            purchase_order_id: Uuid::from_u128(3),
            received_on: None,
            lines: vec![ReceivedLine {
                line_id: Uuid::from_u128(6),
                sku: "MB-GUIDE".into(),
                product_revision: Some("A".into()),
                quantity: pieces(quantity),
                received_total: pieces(total),
            }],
        };
        assert!(receipt(2, 5).validate().is_ok());
        assert!(receipt(3, 2).validate().is_err());
        assert!(receipt(0, 2).validate().is_err());
    }

    #[test]
    fn a_receipt_is_read_in_the_scope_of_its_envelope() {
        let example = include_str!(
            "../../../../contracts/examples/nats/inventory-purchase-receipt-recorded-v1.json"
        );
        let event: Envelope<PurchaseReceiptRecorded> = serde_json::from_str(example).unwrap();
        let tenant = event.tenant_id.unwrap();
        let organization = event.organization_id;
        let payload = event.payload.clone();
        assert_eq!(
            receipt_filter().unwrap().replace('*', &tenant.to_string()),
            event.message_type
        );
        let (scope, receipt) = permitted(event).unwrap();
        assert_eq!(scope.tenant_id, tenant);
        assert_eq!(Some(scope.organization_id), organization);
        assert_eq!(receipt, payload);
        let mut other: Envelope<PurchaseReceiptRecorded> = serde_json::from_str(example).unwrap();
        other.source_service = "nabs.sales".into();
        assert!(permitted(other).is_none());
        let mut unscoped: Envelope<PurchaseReceiptRecorded> =
            serde_json::from_str(example).unwrap();
        unscoped.organization_id = None;
        assert!(permitted(unscoped).is_none());
    }
}
