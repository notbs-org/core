//! Purchase order events Inventory reads, the receipt event it publishes, the durable
//! consumer of the one and the relay of the other.
use super::{Applied, ArticleVersion, ConflictingMessage, MAX_LINES, OrderedLine, PurchaseFact};
use crate::{
    consumer::{Step, retry_delay, valid_date},
    preview::{self, Warehouses},
    quarantine,
    values::{is_pieces, steps},
};
use futures_util::StreamExt;
use mongodb::Database;
use nabs_messaging::{
    AckKind, Actor, ConnectOptions, Connection, Contract, Delivery, Envelope, Error, HeaderMap,
    JetStream, Kind, Layer, Route, Scope, Version, consumer, stream,
};
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use std::{io, time::Duration};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

const STREAM: &str = "NABS_BUSINESS_EVENTS_V1";
const DURABLE: &str = "inventory-purchase-orders-v1";
const QUARANTINE: &str = "purchase_order_quarantine";
const PROCUREMENT: &str = "nabs.procurement";
const SOURCE: &str = "nabs.inventory";
const ACK_WAIT: Duration = Duration::from_secs(30);
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(5);

fn valid_item(sku: &str, revision: Option<&str>) -> bool {
    nabs_article_code::is_valid(sku)
        && revision.is_none_or(|revision| {
            (1..=32).contains(&revision.len())
                && revision
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

fn valid_number(number: &str) -> bool {
    (1..=32).contains(&number.len())
        && number
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
}

fn unique(ids: &[Uuid]) -> bool {
    ids.iter()
        .enumerate()
        .all(|(index, id)| !ids[..index].contains(id))
}

/// One line of an issued purchase order.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct IssuedLine {
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_version: Option<ArticleVersion>,
    quantity: Quantity,
}

/// `procurement.event.purchase-order.issued.v1`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PurchaseOrderIssued {
    purchase_order_id: Uuid,
    purchase_order_number: String,
    revision: i64,
    /// Absent for a purchase order for stock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sales_order_id: Option<Uuid>,
    supplier_id: Uuid,
    expected_date: String,
    lines: Vec<IssuedLine>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(transparent)]
struct PurchaseOrderAmended(PurchaseOrderIssued);

/// `procurement.event.purchase-order.cancelled.v1`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PurchaseOrderCancelled {
    purchase_order_id: Uuid,
    purchase_order_number: String,
    revision: i64,
    reason: String,
}

/// One received line: this receipt's quantity and the line's running total.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RecordedLine {
    pub line_id: Uuid,
    pub sku: String,
    pub product_revision: Option<String>,
    pub quantity: Quantity,
    pub received_total: Quantity,
}

/// `inventory.event.purchase-receipt.recorded.v1`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PurchaseReceiptRecorded {
    pub receipt_id: Uuid,
    pub purchase_order_id: Uuid,
    /// The day the goods arrived, when they were booked later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_on: Option<String>,
    pub lines: Vec<RecordedLine>,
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

contract!(
    PurchaseOrderIssued,
    "procurement",
    "purchase-order",
    "issued",
    "1.2.0",
    ">=1.0.0, <1.3.0",
    |event| {
        !event.purchase_order_id.is_nil()
            && event.sales_order_id.is_none_or(|id| !id.is_nil())
            && !event.supplier_id.is_nil()
            && valid_number(&event.purchase_order_number)
            && event.revision >= 2
            && valid_date(&event.expected_date)
            && (1..=MAX_LINES).contains(&event.lines.len())
            && unique(
                &event
                    .lines
                    .iter()
                    .map(|line| line.line_id)
                    .collect::<Vec<_>>(),
            )
            && event.lines.iter().all(|line| {
                !line.line_id.is_nil()
                    && valid_item(&line.sku, line.product_revision.as_deref())
                    && line
                        .article_version
                        .as_ref()
                        .is_none_or(ArticleVersion::valid)
                    && steps(&line.quantity).is_some()
            })
    }
);

contract!(
    PurchaseOrderAmended,
    "procurement",
    "purchase-order",
    "amended",
    "1.2.0",
    ">=1.0.0, <1.3.0",
    |event| event.0.revision >= 3 && event.0.validate().is_ok()
);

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
    }
);

/// The same event with a line that is not in pieces. An older reader takes only pieces, so a
/// receipt of pieces stays at 1.0.0; the messaging crate ties one version to one type.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(transparent)]
struct MeasuredReceiptRecorded(PurchaseReceiptRecorded);

contract!(
    PurchaseReceiptRecorded,
    "inventory",
    "purchase-receipt",
    "recorded",
    "1.0.0",
    "=1.0.0",
    |event| event.whole() && event.consistent()
);

contract!(
    MeasuredReceiptRecorded,
    "inventory",
    "purchase-receipt",
    "recorded",
    "1.1.0",
    "=1.1.0",
    |event| !event.0.whole() && event.0.consistent()
);

impl PurchaseReceiptRecorded {
    fn whole(&self) -> bool {
        self.lines
            .iter()
            .all(|line| is_pieces(line.quantity.unit.as_str()))
    }

    fn consistent(&self) -> bool {
        let event = self;
        !event.receipt_id.is_nil()
            && !event.purchase_order_id.is_nil()
            && (1..=MAX_LINES).contains(&event.lines.len())
            && unique(
                &event
                    .lines
                    .iter()
                    .map(|line| line.line_id)
                    .collect::<Vec<_>>(),
            )
            && event.lines.iter().all(|line| {
                let quantity = steps(&line.quantity);
                let total = steps(&line.received_total);
                !line.line_id.is_nil()
                    && line.quantity.unit == line.received_total.unit
                    && valid_item(&line.sku, line.product_revision.as_deref())
                    && quantity.zip(total).is_some_and(|(q, t)| q <= t)
            })
    }
}

/// An event as the outbox keeps it.
pub(super) struct Outgoing {
    pub(super) message_id: Uuid,
    pub(super) json: String,
}

/// The receipt event of a receipt by the verified actor; it starts a correlation.
pub(super) fn recorded(
    scope: nabs_identity::Scope,
    payload: PurchaseReceiptRecorded,
) -> Result<Outgoing, Error> {
    if payload.whole() {
        enveloped(scope, payload)
    } else {
        enveloped(scope, MeasuredReceiptRecorded(payload))
    }
}

fn enveloped<T: Contract + Serialize>(
    scope: nabs_identity::Scope,
    payload: T,
) -> Result<Outgoing, Error> {
    let message_id = Uuid::new_v4();
    let schema = Version::parse(T::SCHEMA_VERSION).map_err(|_| Error::InvalidContract)?;
    let event = Envelope {
        message_id,
        message_type: T::ROUTE.subject(1, Scope::Tenant(scope.tenant), schema.major)?,
        protocol_version: Version::new(1, 0, 0),
        schema_version: schema,
        service_version: Version::parse(env!("CARGO_PKG_VERSION"))
            .map_err(|_| Error::InvalidContract)?,
        timestamp: OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(|_| Error::InvalidEnvelope("timestamp"))?,
        source_service: SOURCE.into(),
        tenant_id: Some(scope.tenant),
        organization_id: Some(scope.organization),
        actor: Some(Actor {
            id: scope.actor.to_string(),
            kind: "user".into(),
        }),
        correlation_id: message_id,
        causation_id: None,
        traceparent: None,
        tracestate: None,
        payload,
    };
    event.validate()?;
    let json = serde_json::to_string(&event).map_err(Error::Serialize)?;
    Ok(Outgoing { message_id, json })
}

/// The company (tenant, organization) of a purchase order event and the event as Inventory
/// applies it, if it is a valid Procurement fact. The tenant is the subject's (equal to the
/// envelope's, checked by decoding); the organization is the envelope's.
type Scoped = ((Uuid, Uuid), Uuid, PurchaseFact);

fn permitted(subject: &str, headers: &HeaderMap, body: &[u8]) -> Option<Scoped> {
    fn header<T: Contract>(event: &Envelope<T>) -> Option<(Uuid, Uuid)> {
        let valid = event.source_service == PROCUREMENT
            && event
                .actor
                .as_ref()
                .is_some_and(|actor| Uuid::parse_str(&actor.id).is_ok_and(|id| !id.is_nil()));
        valid.then_some((event.tenant_id?, event.organization_id?))
    }
    let parsed: nabs_messaging::Subject = subject.parse().ok()?;
    if parsed.domain != "procurement" || parsed.resource != "purchase-order" {
        return None;
    }
    match (parsed.action.as_str(), parsed.schema_major) {
        (action @ ("issued" | "amended"), 1) => {
            let amended = action == "amended";
            let (scope, message_id, schema, order) = if amended {
                let event: Envelope<PurchaseOrderAmended> =
                    Envelope::decode(subject, headers, body).ok()?;
                (
                    header(&event)?,
                    event.message_id,
                    event.schema_version,
                    event.payload.0,
                )
            } else {
                let event: Envelope<PurchaseOrderIssued> =
                    Envelope::decode(subject, headers, body).ok()?;
                (
                    header(&event)?,
                    event.message_id,
                    event.schema_version,
                    event.payload,
                )
            };
            if schema.patch != 0
                || order.lines.iter().any(|line| {
                    (schema.minor == 0 && line.article_version.is_some())
                        || (schema.minor < 2 && !is_pieces(line.quantity.unit.as_str()))
                })
            {
                return None;
            }
            let lines = order
                .lines
                .into_iter()
                .map(|line| {
                    Some(OrderedLine {
                        line_id: line.line_id,
                        sku: line.sku,
                        product_revision: line.product_revision,
                        article_version: line.article_version,
                        ordered: steps(&line.quantity)?,
                        unit: line.quantity.unit.to_string(),
                    })
                })
                .collect::<Option<_>>()?;
            Some((
                scope,
                message_id,
                PurchaseFact::Issued {
                    amended,
                    purchase_order_id: order.purchase_order_id,
                    number: order.purchase_order_number,
                    revision: order.revision,
                    sales_order_id: order.sales_order_id,
                    expected_date: order.expected_date,
                    lines,
                },
            ))
        }
        ("cancelled", 1) => {
            let event: Envelope<PurchaseOrderCancelled> =
                Envelope::decode(subject, headers, body).ok()?;
            let scope = header(&event)?;
            let order = event.payload;
            Some((
                scope,
                event.message_id,
                PurchaseFact::Cancelled {
                    purchase_order_id: order.purchase_order_id,
                    number: order.purchase_order_number,
                    revision: order.revision,
                    reason: order.reason,
                },
            ))
        }
        _ => None,
    }
}

/// Purchase order subjects of every tenant.
fn filter_subjects() -> Result<Vec<String>, Error> {
    Ok(vec![
        PurchaseOrderIssued::ROUTE.all_scopes(1, 1)?,
        PurchaseOrderAmended::ROUTE.all_scopes(1, 1)?,
        PurchaseOrderCancelled::ROUTE.all_scopes(1, 1)?,
    ])
}

fn unavailable<E>(_: E) -> io::Error {
    io::Error::other("Inventory broker operation unavailable")
}

async fn connect(user: &str, inbox: &str, retry: bool) -> io::Result<Connection> {
    let mut options =
        ConnectOptions::with_user_and_password(user.into(), preview::required("NATS_PASSWORD")?)
            .custom_inbox_prefix(inbox)
            .connection_timeout(Duration::from_secs(3));
    if retry {
        options = options.retry_on_initial_connect();
    }
    Connection::connect(&preview::required("NATS_URL")?, options)
        .await
        .map_err(unavailable)
}

fn durable_config(filters: Vec<String>) -> consumer::pull::Config {
    consumer::pull::Config {
        durable_name: Some(DURABLE.into()),
        filter_subjects: filters,
        deliver_policy: consumer::DeliverPolicy::All,
        ack_policy: consumer::AckPolicy::Explicit,
        ack_wait: ACK_WAIT,
        max_ack_pending: 1,
        max_deliver: -1,
        ..Default::default()
    }
}

/// Creates the durable that reads the purchase order events of every tenant. An existing
/// single-tenant durable is widened in place and keeps its position.
pub(crate) async fn provision() -> io::Result<()> {
    let filters = filter_subjects().map_err(unavailable)?;
    let broker = connect("provisioner", "_INBOX.inventory-purchases", false).await?;
    let jetstream = broker.jetstream(Duration::from_secs(5));
    let stream = jetstream
        .operations()
        .get_stream_no_info(STREAM)
        .await
        .map_err(unavailable)?;
    let durable: consumer::PullConsumer = stream
        .create_consumer(durable_config(filters.clone()))
        .await
        .map_err(unavailable)?;
    let actual = &durable.cached_info().config;
    if actual.filter_subjects != filters
        || actual.ack_policy != consumer::AckPolicy::Explicit
        || actual.max_ack_pending != 1
        || actual.ack_wait != ACK_WAIT
    {
        return Err(io::Error::other(
            "Inventory purchase order durable policy does not match configuration",
        ));
    }
    Ok(())
}

/// Applies one purchase order event in its company's warehouse.
async fn handle(
    db: &Database,
    warehouses: Warehouses,
    subject: &str,
    headers: Option<&HeaderMap>,
    payload: &[u8],
) -> Step {
    let Some(((tenant, organization), message_id, fact)) =
        headers.and_then(|headers| permitted(subject, headers, payload))
    else {
        return Step::Quarantine(quarantine::FOREIGN);
    };
    let warehouse = match warehouses.for_event(db, tenant, organization).await {
        Ok(Some(warehouse)) => warehouse,
        Ok(None) => return Step::Quarantine(quarantine::FOREIGN),
        Err(_) => return Step::Retry,
    };
    match super::apply(db, warehouse, message_id, &fact).await {
        Ok(Applied::Applied | Applied::Ignored) => Step::Done,
        Err(error) if error.get_custom::<ConflictingMessage>().is_some() => {
            Step::Quarantine("conflicting-message")
        }
        Err(_) => Step::Retry,
    }
}

/// Applies the purchase order events of every company: the goods to expect in the company's
/// warehouse.
pub(crate) async fn consume(warehouses: Warehouses) -> io::Result<()> {
    let db = preview::open().await?;
    super::indexes(&db).await.map_err(unavailable)?;
    crate::warehouse::code_index(&db)
        .await
        .map_err(unavailable)?;
    let broker = connect("inventory_sales", "_INBOX.inventory-purchases", false).await?;
    let jetstream = broker.jetstream(Duration::from_secs(5));
    let stream: stream::Stream<()> = jetstream
        .operations()
        .get_stream_no_info(STREAM)
        .await
        .map_err(unavailable)?;
    quarantine::recover(&db, &stream, QUARANTINE, |subject, headers, payload| {
        let db = &db;
        async move { handle(db, warehouses, &subject, Some(&headers), &payload).await }
    })
    .await;
    let durable: consumer::PullConsumer =
        stream.get_consumer(DURABLE).await.map_err(unavailable)?;
    let mut messages = durable
        .stream()
        .max_messages_per_batch(1)
        .messages()
        .await
        .map_err(unavailable)?;
    while let Some(message) = messages.next().await {
        let message = message.map_err(unavailable)?;
        let info = message.info().map_err(unavailable)?;
        let step = handle(
            &db,
            warehouses,
            message.subject.as_str(),
            message.headers.as_ref(),
            &message.payload,
        )
        .await;
        let reason = match step {
            Step::Done => {
                message.double_ack().await.map_err(unavailable)?;
                continue;
            }
            Step::Retry => match retry_delay(info.delivered) {
                Some(delay) => {
                    message
                        .ack_with(AckKind::Nak(Some(delay)))
                        .await
                        .map_err(unavailable)?;
                    continue;
                }
                None => "inventory-retry-exhausted",
            },
            Step::Quarantine(reason) => reason,
        };
        let place = (STREAM, info.stream_sequence);
        if quarantine::keep(&db, QUARANTINE, place, reason, info.delivered)
            .await
            .is_ok()
        {
            tracing::warn!(reason, "Inventory quarantined a purchase order event");
            message.ack_with(AckKind::Term).await.map_err(unavailable)?;
        } else {
            message
                .ack_with(AckKind::Nak(Some(Duration::from_secs(10))))
                .await
                .map_err(unavailable)?;
        }
    }
    Err(io::Error::other("Inventory purchase order consumer ended"))
}

async fn publish<T: Contract + Serialize>(
    jetstream: &JetStream,
    event: &Envelope<T>,
) -> Result<(), &'static str> {
    event.validate().map_err(|_| "invalid")?;
    timeout(PUBLISH_TIMEOUT, jetstream.publish(event))
        .await
        .map_err(|_| "timeout")?
        .map_err(|_| "publish")?;
    Ok(())
}

/// Publishes the receipt and shipment events of every tenant; each goes to its own tenant's
/// subject.
pub(crate) async fn relay() -> io::Result<()> {
    let db = preview::open().await?;
    super::indexes(&db).await.map_err(unavailable)?;
    crate::shipment::indexes(&db).await.map_err(unavailable)?;
    crate::stock_correction::indexes(&db)
        .await
        .map_err(unavailable)?;
    let broker = connect("inventory_relay", "_INBOX.inventory-relay", true).await?;
    let jetstream = broker.jetstream(PUBLISH_TIMEOUT);
    let idle = Duration::from_millis(300);
    let mut backoff = idle;
    loop {
        let result: Result<bool, &'static str> = async {
            let shipped =
                crate::shipment::events::relay_next(&db, &jetstream, PUBLISH_TIMEOUT).await?;
            let Some(order) = super::next_event(&db).await.map_err(|_| "read")? else {
                return Ok(shipped);
            };
            let pending = order
                .events
                .iter()
                .find(|event| event.pending)
                .ok_or("outbox")?;
            let event: Envelope<PurchaseReceiptRecorded> =
                serde_json::from_str(&pending.envelope_json).map_err(|_| "decode")?;
            if event.message_id != pending.message_id
                || event.tenant_id != Some(order.key.tenant_id)
                || event.organization_id != Some(order.key.organization_id)
                || event.payload.purchase_order_id != order.key.purchase_order_id
            {
                return Err("identity");
            }
            if event.payload.whole() {
                publish(&jetstream, &event).await?;
            } else {
                let event: Envelope<MeasuredReceiptRecorded> =
                    serde_json::from_str(&pending.envelope_json).map_err(|_| "decode")?;
                publish(&jetstream, &event).await?;
            }
            super::mark_sent(&db, &order, pending.message_id)
                .await
                .map_err(|_| "mark")?;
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
                tracing::warn!(
                    stage,
                    "Inventory receipt or shipment outbox pending; backing off"
                );
                sleep(backoff).await;
                backoff = (backoff * 2).min(PUBLISH_TIMEOUT);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::Warehouse;

    const WAREHOUSE: Warehouse = Warehouse {
        tenant: Uuid::from_u128(1),
        organization: Uuid::from_u128(2),
        id: Uuid::from_u128(3),
    };

    fn quantity(value: &str) -> Quantity {
        serde_json::from_value(serde_json::json!({"value": value, "unit": "EA"})).unwrap()
    }

    #[test]
    fn the_receipt_event_is_a_tenant_fact_of_the_receiving_actor() {
        let scope = nabs_identity::Scope {
            tenant: WAREHOUSE.tenant,
            organization: WAREHOUSE.organization,
            actor: Uuid::from_u128(9),
        };
        let payload = PurchaseReceiptRecorded {
            receipt_id: Uuid::from_u128(4),
            purchase_order_id: Uuid::from_u128(5),
            received_on: Some("2026-06-30".into()),
            lines: vec![RecordedLine {
                line_id: Uuid::from_u128(6),
                sku: "NM-1000".into(),
                product_revision: Some("A".into()),
                quantity: quantity("2"),
                received_total: quantity("3"),
            }],
        };
        let event = recorded(scope, payload.clone()).unwrap();
        let event: Envelope<PurchaseReceiptRecorded> = serde_json::from_str(&event.json).unwrap();
        event.validate().unwrap();
        assert_eq!(
            event.message_type,
            "v1.business.00000000-0000-0000-0000-000000000001.inventory.event.purchase-receipt.recorded.v1"
        );
        assert_eq!(event.correlation_id, event.message_id);
        let mut over = payload.clone();
        over.lines[0].quantity = quantity("4");
        assert!(recorded(scope, over).is_err());
        // Only a receipt with a measured line has the newer schema.
        let mut measured = payload;
        measured.lines[0].quantity = Quantity::parse("2.35", "M").unwrap();
        assert!(recorded(scope, measured.clone()).is_err());
        measured.lines[0].received_total = Quantity::parse("100", "M").unwrap();
        let event = recorded(scope, measured).unwrap();
        let event: Envelope<MeasuredReceiptRecorded> = serde_json::from_str(&event.json).unwrap();
        event.validate().unwrap();
        assert_eq!(event.schema_version.to_string(), "1.1.0");
        assert_eq!(
            serde_json::to_value(&event.payload).unwrap()["lines"][0]["quantity"],
            serde_json::json!({"value": "2.35", "unit": "M"})
        );
    }

    #[test]
    fn reads_purchase_order_subjects_of_every_tenant() {
        let filters = filter_subjects().unwrap();
        assert_eq!(
            filters,
            [
                "v1.business.*.procurement.event.purchase-order.issued.v1",
                "v1.business.*.procurement.event.purchase-order.amended.v1",
                "v1.business.*.procurement.event.purchase-order.cancelled.v1",
            ]
        );
    }

    #[test]
    fn the_published_examples_are_what_both_sides_read() {
        fn decoded<T: Contract + serde::de::DeserializeOwned>(json: &str) -> Envelope<T> {
            let event: Envelope<T> = serde_json::from_str(json).unwrap();
            event.validate().unwrap();
            event
        }
        decoded::<PurchaseOrderIssued>(include_str!(
            "../../../../contracts/examples/nats/procurement-purchase-order-issued-v1.json"
        ));
        decoded::<PurchaseOrderAmended>(include_str!(
            "../../../../contracts/examples/nats/procurement-purchase-order-amended-v1.json"
        ));
        decoded::<PurchaseOrderCancelled>(include_str!(
            "../../../../contracts/examples/nats/procurement-purchase-order-cancelled-v1.json"
        ));
        let recorded = decoded::<PurchaseReceiptRecorded>(include_str!(
            "../../../../contracts/examples/nats/inventory-purchase-receipt-recorded-v1.json"
        ));
        assert_eq!(recorded.payload.lines[0].received_total, quantity("1"));
    }

    #[test]
    fn ordered_version_is_independent_of_the_product_revision() {
        let raw = include_str!(
            "../../../../contracts/examples/nats/procurement-purchase-order-issued-v1.1.json"
        );
        let event: Envelope<PurchaseOrderIssued> = serde_json::from_str(raw).unwrap();
        let mut headers = HeaderMap::new();
        for (key, value) in [
            ("Nabs-Protocol-Version", event.protocol_version.to_string()),
            ("Nabs-Schema-Version", event.schema_version.to_string()),
            ("Nabs-Service-Version", event.service_version.to_string()),
            ("Nabs-Message-Id", event.message_id.to_string()),
            ("Nats-Msg-Id", event.message_id.to_string()),
            ("Nabs-Correlation-Id", event.correlation_id.to_string()),
            ("Nabs-Source", event.source_service),
            ("Nabs-Tenant-Id", event.tenant_id.unwrap().to_string()),
            (
                "Nabs-Organization-Id",
                event.organization_id.unwrap().to_string(),
            ),
            ("Content-Type", "application/json".into()),
        ] {
            headers.insert(key, value);
        }
        let decode = |body: &str| permitted(&event.message_type, &headers, body.as_bytes());
        let Some((_, _, PurchaseFact::Issued { lines, .. })) = decode(raw) else {
            panic!("expected a versioned purchase order")
        };
        assert_eq!(lines[0].product_revision.as_deref(), Some("A"));
        let version = lines[0].article_version.as_ref().unwrap();
        assert_eq!(version.label, "v1.2");
        assert_ne!(version.version_id, version.article_id);
        // Metres need the schema that allows them.
        let metres = raw.replace("\"EA\"", "\"M\"");
        assert!(decode(&metres).is_none());
        let mut newer = headers.clone();
        newer.insert("Nabs-Schema-Version", "1.2.0");
        let metres = metres.replace(
            "\"schemaVersion\": \"1.1.0\"",
            "\"schemaVersion\": \"1.2.0\"",
        );
        let Some((_, _, PurchaseFact::Issued { lines: metres, .. })) =
            permitted(&event.message_type, &newer, metres.as_bytes())
        else {
            panic!("expected a measured purchase order")
        };
        assert_eq!(metres[0].unit, "M");
        assert_eq!(metres[0].ordered, 1000 * lines[0].ordered);
        for invalid in ["v0.1", "v1.02", "v1.2.0", "v1.-1"] {
            assert!(decode(&raw.replace("v1.2", invalid)).is_none());
        }
        assert!(
            decode(&raw.replace(&version.version_id.to_string(), &Uuid::nil().to_string()))
                .is_none()
        );
    }

    #[test]
    fn issued_orders_follow_the_procurement_rules() {
        let issued = |lines: serde_json::Value| -> PurchaseOrderIssued {
            serde_json::from_value(serde_json::json!({
                "purchaseOrderId": Uuid::from_u128(3), "purchaseOrderNumber": "PO-00000042",
                "revision": 2, "salesOrderId": Uuid::from_u128(4), "supplierId": Uuid::from_u128(5),
                "expectedDate": "2027-01-03", "lines": lines,
            }))
            .unwrap()
        };
        let line = serde_json::json!({
            "lineId": Uuid::from_u128(6), "sku": "NM-1000", "productRevision": "A",
            "quantity": {"value": "2", "unit": "EA"},
        });
        assert!(issued(serde_json::json!([line.clone()])).validate().is_ok());
        // A purchase order for stock names no Sales order.
        let mut stock = issued(serde_json::json!([line.clone()]));
        stock.sales_order_id = None;
        assert!(stock.validate().is_ok());
        stock.sales_order_id = Some(Uuid::nil());
        assert!(stock.validate().is_err());
        assert!(issued(serde_json::json!([])).validate().is_err());
        assert!(
            issued(serde_json::json!([line.clone(), line.clone()]))
                .validate()
                .is_err()
        );
        let mut half = line;
        half["quantity"]["value"] = "1.5".into();
        assert!(issued(serde_json::json!([half])).validate().is_err());
        half["quantity"]["unit"] = "M".into();
        assert!(issued(serde_json::json!([half])).validate().is_ok());
        half["quantity"]["value"] = "1.5005".into();
        assert!(issued(serde_json::json!([half])).validate().is_err());
    }
}
