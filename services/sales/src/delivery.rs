//! The Sales order events and the relay that publishes the order-owned outbox through the
//! shared JetStream wire library.
//!
//! Orders publish `order.confirmed.v2`, `order.changed.v1` and `order.cancelled.v1`. Each
//! carries the order revision and its complete line set, so a consumer can apply the latest
//! revision and ignore older or repeated ones. Partial-delivery orders still publish the
//! per-line `order.confirmed.v1`.
use crate::{
    domain::{MAX_LINES, Unit, from_v1_pieces, valid_pieces, valid_product_revision, valid_sku},
    required,
    store::{Store, partial},
};
use nabs_identity::Scope as IdentityScope;
use nabs_messaging::{
    Actor, ConnectOptions, Connection, Contract, Delivery, Envelope, Error, JetStream, Kind, Layer,
    Route, Scope, Subject, Version,
};
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use std::{io, time::Duration};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

const STREAM: &str = "NABS_BUSINESS_EVENTS_V1";
const SOURCE: &str = "nabs.sales";
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfirmedOrder {
    pub order_id: Uuid,
    pub revision: u32,
    pub line_id: Uuid,
    pub sku: String,
    pub product_revision: String,
    pub unit: Unit,
    pub pieces: String,
}

impl Contract for ConfirmedOrder {
    const ROUTE: Route<'static> = Route {
        layer: Layer::Business,
        domain: "sales",
        kind: Kind::Event,
        resource: "order",
        action: "confirmed",
    };
    const SCHEMA_VERSION: &'static str = "1.0.0";
    const PROTOCOL_SUPPORT: &'static str = "=1.0.0";
    const SCHEMA_SUPPORT: &'static str = "=1.0.0";
    const DELIVERY: Delivery = Delivery::JetStream(STREAM);

    fn validate(&self) -> Result<(), Error> {
        if self.order_id.is_nil()
            || self.line_id.is_nil()
            || self.revision != 2
            || !valid_sku(&self.sku)
            || !valid_product_revision(&self.product_revision)
            || from_v1_pieces(&self.pieces).is_none()
        {
            return Err(Error::InvalidEnvelope("confirmed sales order"));
        }
        Ok(())
    }
}

/// One goods line in an order event: what Inventory reserves. A Master Data article sold
/// without a Manufacturing product revision has no `productRevision`. Service lines are not
/// in order events.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct OrderLine {
    pub line_id: Uuid,
    pub sku: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub article_version: Option<OfferedVersion>,
    pub quantity: Quantity,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct OfferedVersion {
    article_id: Uuid,
    version_id: Uuid,
    label: String,
}

impl From<&crate::domain::ArticleVersion> for OfferedVersion {
    fn from(version: &crate::domain::ArticleVersion) -> Self {
        Self {
            article_id: version.article_id,
            version_id: version.version_id,
            label: version.label.clone(),
        }
    }
}

impl OfferedVersion {
    fn valid(&self) -> bool {
        let Some((line, order)) = self
            .label
            .strip_prefix('v')
            .and_then(|label| label.split_once('.'))
        else {
            return false;
        };
        let (Ok(line), Ok(order)) = (line.parse::<u32>(), order.parse::<u32>()) else {
            return false;
        };
        !self.article_id.is_nil()
            && !self.version_id.is_nil()
            && line > 0
            && self.label.len() <= 16
            && self.label == format!("v{line}.{order}")
    }
}

/// The order at one revision: every line and the delivery date.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct OrderLines {
    pub order_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_id: Option<Uuid>,
    pub revision: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_date: Option<String>,
    pub lines: Vec<OrderLine>,
}

/// The goods lines of an order: none when it sells only services.
fn valid_lines(lines: &[OrderLine]) -> bool {
    lines.len() <= MAX_LINES
        && lines.iter().enumerate().all(|(index, line)| {
            !line.line_id.is_nil()
                && valid_sku(&line.sku)
                && line
                    .product_revision
                    .as_deref()
                    .is_none_or(valid_product_revision)
                && valid_pieces(&line.quantity)
                && line
                    .article_version
                    .as_ref()
                    .is_none_or(|version| line.product_revision.is_none() && version.valid())
                && lines[..index]
                    .iter()
                    .all(|other| other.line_id != line.line_id)
        })
}

impl OrderLines {
    fn original(&self) -> bool {
        self.customer_id.is_none() && self.lines.iter().all(|line| line.article_version.is_none())
    }

    fn valid(&self) -> bool {
        !self.order_id.is_nil()
            && self.revision >= 2
            && self
                .delivery_date
                .as_deref()
                .is_none_or(|date| crate::domain::parse_date(date).is_some())
            && valid_lines(&self.lines)
    }
}

/// `sales.event.order.confirmed.v2`: the order at its confirmed revision.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub(crate) struct OrderConfirmed(pub OrderLines);

/// `sales.event.order.changed.v1`: the confirmed order after a change, with all its lines.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub(crate) struct OrderChanged(pub OrderLines);

// Pending outbox entries retain their original wire contract on retry.
#[derive(Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct OriginalConfirmed(OrderLines);

#[derive(Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct OriginalChanged(OrderLines);

/// `sales.event.order.cancelled.v1`: the confirmed order was cancelled; `lines` are the lines
/// it had before.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct OrderCancelled {
    pub order_id: Uuid,
    pub revision: u32,
    pub reason: String,
    pub lines: Vec<OrderLine>,
}

macro_rules! sales_contract {
    ($name:ty, $resource:literal, $action:literal, $version:literal, $support:literal, |$payload:ident| $valid:expr) => {
        impl Contract for $name {
            const ROUTE: Route<'static> = Route {
                layer: Layer::Business,
                domain: "sales",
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
                    Err(Error::InvalidEnvelope(concat!(
                        "sales ", $resource, " ", $action
                    )))
                }
            }
        }
    };
}

sales_contract!(
    OriginalConfirmed,
    "order",
    "confirmed",
    "2.0.0",
    "=2.0.0",
    |event| event.0.valid() && event.0.original()
);
sales_contract!(
    OriginalChanged,
    "order",
    "changed",
    "1.0.0",
    "=1.0.0",
    |event| event.0.valid() && event.0.original() && event.0.revision >= 3
);
sales_contract!(
    OrderConfirmed,
    "order",
    "confirmed",
    "2.1.0",
    "=2.1.0",
    |event| event.0.valid() && event.0.customer_id.is_some_and(|id| !id.is_nil())
);
sales_contract!(
    OrderChanged,
    "order",
    "changed",
    "1.1.0",
    "=1.1.0",
    |event| event.0.valid()
        && event.0.revision >= 3
        && event.0.customer_id.is_some_and(|id| !id.is_nil())
);
sales_contract!(
    OrderCancelled,
    "order",
    "cancelled",
    "1.0.0",
    "=1.0.0",
    |event| {
        let reason = event.reason.trim();
        !event.order_id.is_nil()
            && event.revision >= 3
            && reason == event.reason
            && (1..=500).contains(&reason.chars().count())
            && event
                .lines
                .iter()
                .all(|line| line.article_version.is_none())
            && valid_lines(&event.lines)
    }
);

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InvoiceIssued {
    pub invoice_id: Uuid,
    pub order_id: Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PaymentRecorded {
    pub invoice_id: Uuid,
    pub payment_id: Uuid,
}

sales_contract!(
    InvoiceIssued,
    "invoice",
    "issued",
    "1.0.0",
    "=1.0.0",
    |event| !event.invoice_id.is_nil() && !event.order_id.is_nil()
);
sales_contract!(
    PaymentRecorded,
    "payment",
    "recorded",
    "1.0.0",
    "=1.0.0",
    |event| !event.invoice_id.is_nil() && !event.payment_id.is_nil()
);

pub(crate) enum BillingEvent {
    Issued(Envelope<InvoiceIssued>),
    Recorded(Envelope<PaymentRecorded>),
}

impl BillingEvent {
    async fn publish(&self, jetstream: &JetStream) -> Result<(), Error> {
        match self {
            Self::Issued(event) => jetstream.publish(event).await.map(drop),
            Self::Recorded(event) => jetstream.publish(event).await.map(drop),
        }
    }
}

/// A stored outbox envelope, in whichever Sales order event it holds.
pub(crate) enum Outgoing {
    LineConfirmed(Envelope<ConfirmedOrder>),
    OriginalConfirmed(Envelope<OriginalConfirmed>),
    OriginalChanged(Envelope<OriginalChanged>),
    Confirmed(Envelope<OrderConfirmed>),
    Changed(Envelope<OrderChanged>),
    Cancelled(Envelope<OrderCancelled>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageType {
    message_type: String,
    schema_version: String,
}

fn decode<T: Contract>(json: &str) -> Result<Envelope<T>, Error> {
    let event: Envelope<T> = serde_json::from_str(json).map_err(Error::Deserialize)?;
    event.validate()?;
    Ok(event)
}

impl Outgoing {
    pub(crate) fn decode(json: &str) -> Result<Self, Error> {
        let probe: MessageType = serde_json::from_str(json).map_err(Error::Deserialize)?;
        let subject: Subject = probe.message_type.parse()?;
        match (subject.action.as_str(), subject.schema_major) {
            ("confirmed", 1) => decode(json).map(Self::LineConfirmed),
            ("confirmed", 2) if probe.schema_version == "2.0.0" => {
                decode(json).map(Self::OriginalConfirmed)
            }
            ("changed", 1) if probe.schema_version == "1.0.0" => {
                decode(json).map(Self::OriginalChanged)
            }
            ("confirmed", 2) => decode(json).map(Self::Confirmed),
            ("changed", 1) => decode(json).map(Self::Changed),
            ("cancelled", 1) => decode(json).map(Self::Cancelled),
            _ => Err(Error::InvalidEnvelope("sales order event type")),
        }
    }

    /// Message ID, tenant, organization and order of the event.
    pub(crate) fn identity(&self) -> (Uuid, Option<Uuid>, Option<Uuid>, Uuid) {
        fn of<T>(event: &Envelope<T>, order: Uuid) -> (Uuid, Option<Uuid>, Option<Uuid>, Uuid) {
            (
                event.message_id,
                event.tenant_id,
                event.organization_id,
                order,
            )
        }
        match self {
            Self::LineConfirmed(event) => of(event, event.payload.order_id),
            Self::OriginalConfirmed(event) => of(event, event.payload.0.order_id),
            Self::OriginalChanged(event) => of(event, event.payload.0.order_id),
            Self::Confirmed(event) => of(event, event.payload.0.order_id),
            Self::Changed(event) => of(event, event.payload.0.order_id),
            Self::Cancelled(event) => of(event, event.payload.order_id),
        }
    }

    async fn publish(&self, jetstream: &JetStream) -> Result<(), Error> {
        match self {
            Self::LineConfirmed(event) => jetstream.publish(event).await.map(drop),
            Self::OriginalConfirmed(event) => jetstream.publish(event).await.map(drop),
            Self::OriginalChanged(event) => jetstream.publish(event).await.map(drop),
            Self::Confirmed(event) => jetstream.publish(event).await.map(drop),
            Self::Changed(event) => jetstream.publish(event).await.map(drop),
            Self::Cancelled(event) => jetstream.publish(event).await.map(drop),
        }
    }
}

/// The per-line v1 confirmation of a partial-delivery order.
pub(crate) fn event(
    scope: IdentityScope,
    payload: ConfirmedOrder,
    traceparent: Option<String>,
) -> Result<Envelope<ConfirmedOrder>, Error> {
    envelope(scope, payload, traceparent)
}

/// A new tenant-scoped Sales event by the verified actor.
pub(crate) fn envelope<T: Contract>(
    scope: IdentityScope,
    payload: T,
    traceparent: Option<String>,
) -> Result<Envelope<T>, Error> {
    dated_envelope(
        scope,
        payload,
        traceparent,
        Uuid::new_v4(),
        OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(|_| Error::InvalidEnvelope("timestamp"))?,
    )
}

pub(crate) fn dated_envelope<T: Contract>(
    scope: IdentityScope,
    payload: T,
    traceparent: Option<String>,
    message_id: Uuid,
    timestamp: String,
) -> Result<Envelope<T>, Error> {
    let schema = Version::parse(T::SCHEMA_VERSION).map_err(|_| Error::InvalidContract)?;
    let event = Envelope {
        message_id,
        message_type: T::ROUTE.subject(1, Scope::Tenant(scope.tenant), schema.major)?,
        protocol_version: Version::new(1, 0, 0),
        schema_version: schema,
        service_version: Version::parse(env!("CARGO_PKG_VERSION"))
            .map_err(|_| Error::InvalidContract)?,
        timestamp,
        source_service: SOURCE.into(),
        tenant_id: Some(scope.tenant),
        organization_id: Some(scope.organization),
        actor: Some(Actor {
            id: scope.actor.to_string(),
            kind: "user".into(),
        }),
        correlation_id: message_id,
        causation_id: None,
        traceparent,
        tracestate: None,
        payload,
    };
    event.validate()?;
    Ok(event)
}

/// Publishes the outbox of every tenant; each event goes to its own tenant's subject.
pub(crate) async fn relay(orders: Store) -> io::Result<()> {
    #[derive(Debug)]
    enum Stage {
        Read,
        Invalid,
        Timeout,
        Publish,
        Mark,
    }

    let broker = Connection::connect(
        &required("NATS_URL")?,
        ConnectOptions::with_user_and_password("sales_relay".into(), required("NATS_PASSWORD")?)
            .custom_inbox_prefix("_INBOX.sales-relay")
            .connection_timeout(Duration::from_secs(2))
            .retry_on_initial_connect(),
    )
    .await
    .map_err(|_| io::Error::other("Could not initialize Sales broker connection"))?;
    let jetstream = broker.jetstream(PUBLISH_TIMEOUT);
    let idle = Duration::from_millis(300);
    let mut backoff = idle;
    loop {
        let result: Result<bool, Stage> = async {
            let mut sent = false;
            // Confirmations first: a change event waits for its order's confirmation.
            if let Some(pending) = orders.next_event().await.map_err(|_| Stage::Read)? {
                let envelope = pending.envelope().map_err(|_| Stage::Invalid)?;
                timeout(PUBLISH_TIMEOUT, envelope.publish(&jetstream))
                    .await
                    .map_err(|_| Stage::Timeout)?
                    .map_err(|_| Stage::Publish)?;
                orders.mark_sent(&pending).await.map_err(|_| Stage::Mark)?;
                sent = true;
            }
            if let Some(pending) = orders.next_change_event().await.map_err(|_| Stage::Read)? {
                let envelope = pending.envelope().map_err(|_| Stage::Invalid)?;
                timeout(PUBLISH_TIMEOUT, envelope.publish(&jetstream))
                    .await
                    .map_err(|_| Stage::Timeout)?
                    .map_err(|_| Stage::Publish)?;
                orders
                    .mark_change_sent(&pending)
                    .await
                    .map_err(|_| Stage::Mark)?;
                sent = true;
            }
            if let Some(pending) = partial::pending(&orders).await.map_err(|_| Stage::Read)? {
                timeout(PUBLISH_TIMEOUT, jetstream.publish(&pending.envelope))
                    .await
                    .map_err(|_| Stage::Timeout)?
                    .map_err(|_| Stage::Publish)?;
                partial::mark_sent(&orders, &pending)
                    .await
                    .map_err(|_| Stage::Mark)?;
                sent = true;
            }
            if let Some(pending) = orders.pending_billing().await.map_err(|_| Stage::Read)? {
                timeout(PUBLISH_TIMEOUT, pending.event.publish(&jetstream))
                    .await
                    .map_err(|_| Stage::Timeout)?
                    .map_err(|_| Stage::Publish)?;
                orders
                    .mark_billing_sent(&pending)
                    .await
                    .map_err(|_| Stage::Mark)?;
                sent = true;
            }
            Ok(sent)
        }
        .await;
        match result {
            Ok(true) => backoff = idle,
            Ok(false) => {
                backoff = idle;
                sleep(idle).await;
            }
            Err(stage) => {
                tracing::warn!(?stage, "Sales outbox delivery pending; backing off");
                sleep(backoff).await;
                backoff = (backoff * 2).min(PUBLISH_TIMEOUT);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_order_events_keep_their_original_wire_identity() {
        let original =
            include_str!("../../../contracts/examples/nats/sales-order-confirmed-v2.json");
        let event = Outgoing::decode(original).unwrap();
        assert!(matches!(event, Outgoing::OriginalConfirmed(_)));
        let identity = event.identity();
        let mut current: serde_json::Value = serde_json::from_str(original).unwrap();
        current["payload"]["customerId"] = serde_json::json!(Uuid::from_u128(12));
        assert!(Outgoing::decode(&current.to_string()).is_err());
        current["schemaVersion"] = "2.1.0".into();
        let read = Outgoing::decode(&current.to_string()).unwrap();
        assert!(matches!(read, Outgoing::Confirmed(_)));
        assert_eq!(read.identity(), identity);
        assert!(matches!(
            Outgoing::decode(include_str!(
                "../../../contracts/examples/nats/sales-order-changed-v1.json"
            )),
            Ok(Outgoing::OriginalChanged(_))
        ));
    }

    #[test]
    fn validates_the_published_order_event_fixture() {
        let encoded =
            include_str!("../../../contracts/examples/nats/sales-order-confirmed-v1.json");
        let mut message: Envelope<ConfirmedOrder> = serde_json::from_str(encoded).unwrap();
        assert!(message.validate().is_ok());
        assert_eq!(message.payload.pieces, "10");
        message.payload.pieces = "10.0".into();
        assert!(message.validate().is_err());
    }
}
