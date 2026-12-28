use crate::order_receipt::{ArticleVersion, MAX_PIECES};
use crate::preview::{self, Rule, Warehouses};
use crate::quarantine;
use crate::sales_order;
use crate::stock_admission;
use crate::values::{CountUnit, counted, whole_count};
use futures_util::StreamExt;
use nabs_messaging::{
    AckKind, ConnectOptions, Connection, Contract, Delivery, Envelope, Error, HeaderMap, Kind,
    Layer, Route, Subject, consumer, stream,
};
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use std::{io, time::Duration};
use uuid::Uuid;

const STREAM: &str = "NABS_BUSINESS_EVENTS_V1";
const DURABLE: &str = "inventory-sales-v1";
const QUARANTINE: &str = "sales_quarantine";
const SALES: &str = "nabs.sales";
const ACK_WAIT: Duration = Duration::from_secs(30);
const RETRY: [u64; 4] = [1, 2, 4, 8];

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ConfirmedOrder {
    pub order_id: Uuid,
    pub line_id: Uuid,
    revision: u32,
    pub sku: String,
    pub product_revision: String,
    unit: CountUnit,
    pieces: String,
}

impl ConfirmedOrder {
    /// The v1 Sales event carries whole pieces of the count unit as text.
    pub(super) fn quantity(&self) -> Option<i32> {
        whole_count(&self.pieces, 1000)
    }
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
            || !nabs_article_code::is_valid(&self.sku)
            || !(1..=32).contains(&self.product_revision.len())
            || !self
                .product_revision
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || self.quantity().is_none()
        {
            return Err(Error::InvalidEnvelope("Sales confirmation payload"));
        }
        Ok(())
    }
}

/// One order line in a Sales order event. A Master Data article sold without a Manufacturing
/// product revision has none; its stock is kept without one.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OrderLine {
    line_id: Uuid,
    sku: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_version: Option<ArticleVersion>,
    quantity: Quantity,
}

/// The Sales order at one revision with every line.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OrderLines {
    order_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    customer_id: Option<Uuid>,
    revision: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_date: Option<String>,
    lines: Vec<OrderLine>,
}

/// `sales.event.order.confirmed.v2`.
#[derive(Clone, Deserialize, Serialize)]
#[serde(transparent)]
pub(super) struct OrderConfirmed(OrderLines);

/// `sales.event.order.changed.v1`: all lines after the change.
#[derive(Clone, Deserialize, Serialize)]
#[serde(transparent)]
pub(super) struct OrderChanged(OrderLines);

/// `sales.event.order.cancelled.v1`: the lines the order had before.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OrderCancelled {
    order_id: Uuid,
    revision: u32,
    reason: String,
    lines: Vec<OrderLine>,
}

/// Sales rule: an order has 1 to 50 lines.
const MAX_LINES: usize = 50;

/// The goods lines of an order. An order of service lines only has none: Inventory keeps
/// nothing reserved for it.
fn valid_lines(lines: &[OrderLine]) -> bool {
    lines.len() <= MAX_LINES
        && lines.iter().enumerate().all(|(index, line)| {
            !line.line_id.is_nil()
                && valid_item(&line.sku, line.product_revision.as_deref())
                && line
                    .article_version
                    .as_ref()
                    .is_none_or(|version| line.product_revision.is_none() && version.valid())
                && counted(&line.quantity, MAX_PIECES).is_some()
                && lines[..index]
                    .iter()
                    .all(|other| other.line_id != line.line_id)
        })
}

fn valid_item(sku: &str, revision: Option<&str>) -> bool {
    nabs_article_code::is_valid(sku)
        && revision.is_none_or(|revision| {
            (1..=32).contains(&revision.len())
                && revision
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

macro_rules! order_contract {
    ($name:ty, $action:literal, $version:literal, $support:literal, |$payload:ident| $valid:expr) => {
        impl Contract for $name {
            const ROUTE: Route<'static> = Route {
                layer: Layer::Business,
                domain: "sales",
                kind: Kind::Event,
                resource: "order",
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
                    Err(Error::InvalidEnvelope(concat!("Sales order ", $action)))
                }
            }
        }
    };
}

impl OrderLines {
    fn valid(&self, first_revision: u32) -> bool {
        !self.order_id.is_nil()
            && self.customer_id.is_none_or(|id| !id.is_nil())
            && self.revision >= first_revision
            && self.delivery_date.as_deref().is_none_or(valid_date)
            && valid_lines(&self.lines)
    }

    fn matches_schema(&self, minor: u64, patch: u64) -> bool {
        patch == 0
            && match minor {
                0 => {
                    self.customer_id.is_none()
                        && self.lines.iter().all(|line| line.article_version.is_none())
                }
                1 => self.customer_id.is_some(),
                _ => false,
            }
    }
}

/// A canonical `YYYY-MM-DD` calendar date: it sorts as text.
pub(super) fn valid_date(date: &str) -> bool {
    let bytes = date.as_bytes();
    let number = |range: std::ops::Range<usize>| {
        bytes[range.clone()]
            .iter()
            .all(u8::is_ascii_digit)
            .then(|| date[range].parse::<i32>().ok())
            .flatten()
    };
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let (Some(year), Some(month), Some(day)) = (number(0..4), number(5..7), number(8..10)) else {
        return false;
    };
    u8::try_from(month)
        .ok()
        .and_then(|month| time::Month::try_from(month).ok())
        .zip(u8::try_from(day).ok())
        .is_some_and(|(month, day)| time::Date::from_calendar_date(year, month, day).is_ok())
}

order_contract!(
    OrderConfirmed,
    "confirmed",
    "2.1.0",
    ">=2.0.0, <2.2.0",
    |event| event.0.valid(2)
);
order_contract!(
    OrderChanged,
    "changed",
    "1.1.0",
    ">=1.0.0, <1.2.0",
    |event| event.0.valid(3)
);
order_contract!(OrderCancelled, "cancelled", "1.0.0", "=1.0.0", |event| {
    !event.order_id.is_nil()
        && event.revision >= 3
        && !event.reason.trim().is_empty()
        && event
            .lines
            .iter()
            .all(|line| line.article_version.is_none())
        && valid_lines(&event.lines)
});

/// What a Sales order event asks of Inventory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Intent {
    Confirmed,
    Changed,
    Cancelled,
}

impl Intent {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Changed => "changed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// One line Inventory reserves for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FactLine {
    pub line_id: Uuid,
    pub sku: String,
    /// `None` for a Master Data article sold without a Manufacturing product revision.
    pub product_revision: Option<String>,
    pub article_version: Option<ArticleVersion>,
    pub requested: i32,
}

/// A Sales order event in the shape Inventory applies: the order at `revision` and the lines
/// it should hold reservations for (none once cancelled).
#[derive(Clone, Debug)]
pub(super) struct OrderFact {
    pub message_id: Uuid,
    pub correlation_id: Uuid,
    pub order_id: Uuid,
    pub customer_id: Option<Uuid>,
    pub revision: u32,
    pub intent: Intent,
    /// The order's lines at this revision; for a cancellation, the lines it had.
    pub lines: Vec<FactLine>,
    /// False for a v1 line confirmation: it names one line, not the order's line set.
    pub whole_order: bool,
    /// The requested delivery date of a confirmed or changed order, if agreed.
    pub delivery_date: Option<String>,
}

/// A decoded Sales order event of any version Inventory reads.
pub(super) enum SalesEvent {
    LineConfirmed(Envelope<ConfirmedOrder>),
    Confirmed(Envelope<OrderConfirmed>),
    Changed(Envelope<OrderChanged>),
    Cancelled(Envelope<OrderCancelled>),
}

fn fact_lines(lines: &[OrderLine]) -> Option<Vec<FactLine>> {
    lines
        .iter()
        .map(|line| {
            Some(FactLine {
                line_id: line.line_id,
                sku: line.sku.clone(),
                product_revision: line.product_revision.clone(),
                article_version: line.article_version.clone(),
                requested: counted(&line.quantity, MAX_PIECES)?,
            })
        })
        .collect()
}

fn subject_of(action: &str, schema: u64) -> Option<SubjectKind> {
    match (action, schema) {
        ("confirmed", 1) => Some(SubjectKind::LineConfirmed),
        ("confirmed", 2) => Some(SubjectKind::Confirmed),
        ("changed", 1) => Some(SubjectKind::Changed),
        ("cancelled", 1) => Some(SubjectKind::Cancelled),
        _ => None,
    }
}

enum SubjectKind {
    LineConfirmed,
    Confirmed,
    Changed,
    Cancelled,
}

impl SalesEvent {
    pub(super) fn decode(subject: &str, headers: &HeaderMap, payload: &[u8]) -> Option<Self> {
        let parsed: Subject = subject.parse().ok()?;
        if parsed.domain != "sales" || parsed.resource != "order" {
            return None;
        }
        match subject_of(&parsed.action, parsed.schema_major)? {
            SubjectKind::LineConfirmed => Envelope::decode(subject, headers, payload)
                .ok()
                .map(Self::LineConfirmed),
            SubjectKind::Confirmed => Envelope::decode(subject, headers, payload)
                .ok()
                .map(Self::Confirmed),
            SubjectKind::Changed => Envelope::decode(subject, headers, payload)
                .ok()
                .map(Self::Changed),
            SubjectKind::Cancelled => Envelope::decode(subject, headers, payload)
                .ok()
                .map(Self::Cancelled),
        }
    }

    fn header(&self) -> Header<'_> {
        match self {
            Self::LineConfirmed(event) => Header::of(event),
            Self::Confirmed(event) => Header::of(event),
            Self::Changed(event) => Header::of(event),
            Self::Cancelled(event) => Header::of(event),
        }
    }

    pub(super) fn fact(&self) -> Option<OrderFact> {
        match self {
            Self::LineConfirmed(event) => line_fact(event),
            Self::Confirmed(event) => {
                let order = &event.payload.0;
                if !order.matches_schema(event.schema_version.minor, event.schema_version.patch) {
                    return None;
                }
                let lines = fact_lines(&order.lines)?;
                let mut fact = OrderFact::new(
                    event,
                    order.order_id,
                    order.revision,
                    Intent::Confirmed,
                    lines,
                );
                fact.delivery_date = order.delivery_date.clone();
                fact.customer_id = order.customer_id;
                Some(fact)
            }
            Self::Changed(event) => {
                let order = &event.payload.0;
                if !order.matches_schema(event.schema_version.minor, event.schema_version.patch) {
                    return None;
                }
                let lines = fact_lines(&order.lines)?;
                let mut fact = OrderFact::new(
                    event,
                    order.order_id,
                    order.revision,
                    Intent::Changed,
                    lines,
                );
                fact.delivery_date = order.delivery_date.clone();
                fact.customer_id = order.customer_id;
                Some(fact)
            }
            Self::Cancelled(event) => {
                let order = &event.payload;
                let lines = fact_lines(&order.lines)?;
                Some(OrderFact::new(
                    event,
                    order.order_id,
                    order.revision,
                    Intent::Cancelled,
                    lines,
                ))
            }
        }
    }
}

/// A v1 line confirmation as an order confirmation with one line at revision 2.
pub(super) fn line_fact(event: &Envelope<ConfirmedOrder>) -> Option<OrderFact> {
    let line = &event.payload;
    let lines = vec![FactLine {
        line_id: line.line_id,
        sku: line.sku.clone(),
        product_revision: Some(line.product_revision.clone()),
        article_version: None,
        requested: line.quantity()?,
    }];
    let mut fact = OrderFact::new(
        event,
        line.order_id,
        line.revision,
        Intent::Confirmed,
        lines,
    );
    fact.whole_order = false;
    Some(fact)
}

impl OrderFact {
    fn new<T: Contract>(
        event: &Envelope<T>,
        order_id: Uuid,
        revision: u32,
        intent: Intent,
        lines: Vec<FactLine>,
    ) -> Self {
        Self {
            message_id: event.message_id,
            correlation_id: event.correlation_id,
            order_id,
            customer_id: None,
            revision,
            intent,
            lines,
            whole_order: true,
            delivery_date: None,
        }
    }
}

struct Header<'a> {
    source_service: &'a str,
    tenant_id: Option<Uuid>,
    organization_id: Option<Uuid>,
    actor: Option<&'a str>,
}

impl<'a> Header<'a> {
    fn of<T: Contract>(event: &'a Envelope<T>) -> Self {
        Self {
            source_service: &event.source_service,
            tenant_id: event.tenant_id,
            organization_id: event.organization_id,
            actor: event.actor.as_ref().map(|actor| actor.id.as_str()),
        }
    }
}

fn permitted(company: (Uuid, Uuid), event: &SalesEvent) -> Option<OrderFact> {
    let fact = event.fact()?;
    allowed(company, &event.header()).then_some(fact)
}

fn allowed((tenant, organization): (Uuid, Uuid), header: &Header<'_>) -> bool {
    header.source_service == SALES
        && header.tenant_id == Some(tenant)
        && header.organization_id == Some(organization)
        && header
            .actor
            .is_some_and(|actor| Uuid::parse_str(actor).is_ok_and(|id| !id.is_nil()))
}

/// Every Sales order subject this consumer reads, of every tenant.
fn filter_subjects() -> Result<Vec<String>, Error> {
    Ok(vec![
        ConfirmedOrder::ROUTE.all_scopes(1, 1)?,
        OrderConfirmed::ROUTE.all_scopes(1, 2)?,
        OrderChanged::ROUTE.all_scopes(1, 1)?,
        OrderCancelled::ROUTE.all_scopes(1, 1)?,
    ])
}

/// Applies one Sales order event in its company's warehouse, if it is a permitted Sales fact.
/// The company is the subject's tenant (equal to the envelope's, checked by decoding) and the
/// envelope's organization.
async fn handle(
    db: &mongodb::Database,
    warehouses: Warehouses,
    subject: &str,
    headers: Option<&HeaderMap>,
    payload: &[u8],
) -> Step {
    const FOREIGN: Step = Step::Quarantine(quarantine::FOREIGN);
    let Some(event) = headers.and_then(|headers| SalesEvent::decode(subject, headers, payload))
    else {
        return FOREIGN;
    };
    let header = event.header();
    let (Some(tenant), Some(organization)) = (header.tenant_id, header.organization_id) else {
        return FOREIGN;
    };
    let Some(fact) = permitted((tenant, organization), &event) else {
        return FOREIGN;
    };
    let warehouse = match warehouses.for_event(db, tenant, organization).await {
        Ok(Some(warehouse)) => warehouse,
        Ok(None) => return FOREIGN,
        Err(_) => return Step::Retry,
    };
    apply(db, warehouse, &fact).await
}

/// Applies a permitted fact, or says what to do with its event.
pub(super) async fn apply(
    db: &mongodb::Database,
    warehouse: preview::Warehouse,
    fact: &OrderFact,
) -> Step {
    match sales_order::apply(db, warehouse, fact).await {
        Ok(_) => Step::Done,
        Err(error) => match error.get_custom::<Rule>() {
            Some(Rule::ConflictingLine | Rule::ConflictingMessage) => {
                Step::Quarantine("conflicting-confirmation")
            }
            // A sale counts pieces; an article kept in metres stays that way.
            _ if stock_admission::refusal(&error).is_some() => Step::Quarantine("other-unit"),
            // Repeating it soon cannot help; it is applied once the stock has joined.
            _ => match waits_for_stock(db, warehouse, fact).await {
                Ok(true) => Step::Quarantine(quarantine::UNJOINED),
                _ => Step::Retry,
            },
        },
    }
}

/// Whether old stock that could not join concerns this order: an article it names now, or one it
/// still has a reservation for, such as a line it no longer has or a part of its assembly.
async fn waits_for_stock(
    db: &mongodb::Database,
    warehouse: preview::Warehouse,
    fact: &OrderFact,
) -> mongodb::error::Result<bool> {
    let mut skus = sales_order::reserved_skus(db, warehouse, fact.order_id).await?;
    skus.extend(fact.lines.iter().map(|line| line.sku.clone()));
    crate::warehouse::waits(db, warehouse.tenant, warehouse.organization, &skus).await
}

/// What became of one delivery.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Step {
    Done,
    Retry,
    Quarantine(&'static str),
}

/// The redelivery delay of a failed attempt, until the retries are used up.
pub(super) fn retry_delay(delivered: i64) -> Option<Duration> {
    usize::try_from(delivered.saturating_sub(1))
        .ok()
        .and_then(|index| RETRY.get(index))
        .map(|seconds| Duration::from_secs(*seconds))
}

async fn connect(user: &str) -> io::Result<Connection> {
    Connection::connect(
        &preview::required("NATS_URL")?,
        ConnectOptions::with_user_and_password(user.into(), preview::required("NATS_PASSWORD")?)
            .custom_inbox_prefix("_INBOX.inventory-sales")
            .connection_timeout(Duration::from_secs(3)),
    )
    .await
    .map_err(unavailable)
}

fn unavailable<E>(_: E) -> io::Error {
    io::Error::other("Inventory broker operation unavailable")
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

fn matches_policy(actual: &consumer::Config, filters: &[String]) -> bool {
    actual.filter_subject.is_empty()
        && actual.filter_subjects == filters
        && actual.ack_wait == ACK_WAIT
        && actual.ack_policy == consumer::AckPolicy::Explicit
        && actual.deliver_policy == consumer::DeliverPolicy::All
        && actual.max_ack_pending == 1
        && actual.max_deliver == -1
}

/// Creates the durable, or widens an existing one to every Sales order subject of every
/// tenant. The durable name and its position stay.
pub(super) async fn provision() -> io::Result<()> {
    let filters = filter_subjects().map_err(unavailable)?;
    let broker = connect("provisioner").await?;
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
    if !matches_policy(&durable.cached_info().config, &filters) {
        return Err(io::Error::other(
            "Inventory durable policy does not match configuration",
        ));
    }
    // Purchase orders raised for Sales orders: the goods the warehouse expects.
    crate::order_receipt::events::provision().await
}

/// Applies the Sales order events of every company Inventory serves, each in its own warehouse.
pub(super) async fn consume(warehouses: Warehouses) -> io::Result<()> {
    let db = preview::open().await?;
    crate::warehouse::code_index(&db)
        .await
        .map_err(unavailable)?;
    let broker = connect("inventory_sales").await?;
    let jetstream = broker.jetstream(Duration::from_secs(5));
    let stream: stream::Stream<()> = jetstream
        .operations()
        .get_stream_no_info(STREAM)
        .await
        .map_err(unavailable)?;
    // Orders confirmed during the update wait in the stream until the old stock has joined.
    crate::warehouse::join_first(&db).await;
    let recheck = || {
        quarantine::recover(&db, &stream, QUARANTINE, |subject, headers, payload| {
            let db = &db;
            async move { handle(db, warehouses, &subject, Some(&headers), &payload).await }
        })
    };
    recheck().await;
    let durable: consumer::PullConsumer =
        stream.get_consumer(DURABLE).await.map_err(unavailable)?;
    let mut messages = durable
        .stream()
        .max_messages_per_batch(1)
        .messages()
        .await
        .map_err(unavailable)?;
    let mut due = tokio::time::Instant::now() + crate::warehouse::RECHECK;
    loop {
        if tokio::time::Instant::now() >= due {
            if quarantine::stock_joined_since(&db, QUARANTINE).await {
                recheck().await;
            }
            due = tokio::time::Instant::now() + crate::warehouse::RECHECK;
        }
        let message = match tokio::time::timeout_at(due, messages.next()).await {
            Err(_) => continue,
            Ok(None) => break,
            Ok(Some(message)) => message.map_err(unavailable)?,
        };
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
            tracing::warn!(reason, "Inventory quarantined a Sales order event");
            message.ack_with(AckKind::Term).await.map_err(unavailable)?;
        } else {
            message
                .ack_with(AckKind::Nak(Some(Duration::from_secs(10))))
                .await
                .map_err(unavailable)?;
        }
    }
    Err(io::Error::other("Inventory consumer stream ended"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_permitted(company: (Uuid, Uuid), envelope: &Envelope<ConfirmedOrder>) -> bool {
        line_fact(envelope).is_some() && allowed(company, &Header::of(envelope))
    }

    #[test]
    fn validates_wire_example_and_rejects_unconfigured_scope() {
        let mut envelope: Envelope<ConfirmedOrder> = serde_json::from_str(include_str!(
            "../../../contracts/examples/nats/sales-order-confirmed-v1.json"
        ))
        .unwrap();
        envelope.validate().unwrap();
        let company = (
            envelope.tenant_id.unwrap(),
            envelope.organization_id.unwrap(),
        );
        assert!(line_permitted(company, &envelope));
        envelope.organization_id = Some(Uuid::nil());
        assert!(!line_permitted(company, &envelope));
        envelope.payload.pieces = "1.0".into();
        assert!(envelope.validate().is_err());
    }

    #[test]
    fn reads_every_order_event_as_the_order_at_one_revision() {
        let confirmed: Envelope<OrderConfirmed> = serde_json::from_str(include_str!(
            "../../../contracts/examples/nats/sales-order-confirmed-v2.json"
        ))
        .unwrap();
        let changed: Envelope<OrderChanged> = serde_json::from_str(include_str!(
            "../../../contracts/examples/nats/sales-order-changed-v1.json"
        ))
        .unwrap();
        let cancelled: Envelope<OrderCancelled> = serde_json::from_str(include_str!(
            "../../../contracts/examples/nats/sales-order-cancelled-v1.json"
        ))
        .unwrap();
        confirmed.validate().unwrap();
        changed.validate().unwrap();
        cancelled.validate().unwrap();
        let subjects = [
            confirmed.message_type.clone(),
            changed.message_type.clone(),
            cancelled.message_type.clone(),
        ];
        let company = (
            confirmed.tenant_id.unwrap(),
            confirmed.organization_id.unwrap(),
        );
        let tenant = confirmed.tenant_id.unwrap().to_string();
        let filters: Vec<String> = filter_subjects()
            .unwrap()
            .into_iter()
            .map(|filter| filter.replace('*', &tenant))
            .collect();
        assert!(subjects.iter().all(|subject| filters.contains(subject)));
        assert_eq!(filters.len(), 4);
        let facts: Vec<OrderFact> = [
            SalesEvent::Confirmed(confirmed),
            SalesEvent::Changed(changed),
            SalesEvent::Cancelled(cancelled),
        ]
        .iter()
        .map(|event| permitted(company, event).unwrap())
        .collect();
        let order = facts[0].order_id;
        assert!(facts.iter().all(|fact| fact.order_id == order));
        assert_eq!(
            facts
                .iter()
                .map(|fact| (fact.intent, fact.revision, fact.lines.len()))
                .collect::<Vec<_>>(),
            [
                (Intent::Confirmed, 2, 2),
                (Intent::Changed, 3, 2),
                (Intent::Cancelled, 4, 2)
            ]
        );
        assert_eq!(facts[0].lines[0].requested, 10);
        assert_eq!(
            facts[1]
                .lines
                .iter()
                .map(|line| (line.sku.as_str(), line.requested))
                .collect::<Vec<_>>(),
            [("NM-1000", 8), ("NM-1100", 1)]
        );
        assert!(subject_of("confirmed", 3).is_none());
    }

    #[test]
    fn an_order_of_services_only_has_no_goods_lines_to_reserve() {
        let text = include_str!("../../../contracts/examples/nats/sales-order-confirmed-v2.json");
        let mut event: serde_json::Value = serde_json::from_str(text).unwrap();
        event["payload"]["lines"] = serde_json::json!([]);
        let event: Envelope<OrderConfirmed> = serde_json::from_value(event).unwrap();
        event.validate().unwrap();
        let company = (event.tenant_id.unwrap(), event.organization_id.unwrap());
        let fact = permitted(company, &SalesEvent::Confirmed(event)).unwrap();
        assert!(fact.lines.is_empty());
    }

    #[test]
    fn keeps_master_data_articles_without_a_product_revision() {
        let text = include_str!("../../../contracts/examples/nats/sales-order-confirmed-v2.json");
        let mut event: serde_json::Value = serde_json::from_str(text).unwrap();
        let line = event["payload"]["lines"][0].as_object_mut().unwrap();
        line.remove("productRevision");
        line.insert("sku".into(), "MCH-1001".into());
        let event: Envelope<OrderConfirmed> = serde_json::from_value(event).unwrap();
        event.validate().unwrap();
        let company = (event.tenant_id.unwrap(), event.organization_id.unwrap());
        let fact = permitted(company, &SalesEvent::Confirmed(event)).unwrap();
        assert_eq!(
            (
                fact.lines[0].sku.as_str(),
                fact.lines[0].product_revision.as_deref()
            ),
            ("MCH-1001", None)
        );
        assert_eq!(fact.lines[1].product_revision.as_deref(), Some("A"));
        // Its stock pool is the article's pool without a revision, as for received parts.
        let pool = crate::preview::Warehouse {
            tenant: company.0,
            organization: company.1,
            id: Uuid::from_u128(7),
        }
        .stock_key("MCH-1001", None);
        assert_eq!(
            pool.get("productRevision"),
            Some(&mongodb::bson::Bson::Null)
        );
    }

    #[test]
    fn keeps_the_customer_and_offered_version_only_on_the_new_wire() {
        let text = include_str!("../../../contracts/examples/nats/sales-order-confirmed-v2.1.json");
        let decode = || serde_json::from_str::<Envelope<OrderConfirmed>>(text).unwrap();
        let event = decode();
        event.validate().unwrap();
        let customer = event.payload.0.customer_id;
        let fact = SalesEvent::Confirmed(event).fact().unwrap();
        assert_eq!(fact.customer_id, customer);
        assert!(fact.customer_id.is_some());
        assert_eq!(
            fact.lines[0]
                .article_version
                .as_ref()
                .unwrap()
                .document()
                .get_str("label"),
            Ok("v1.2")
        );
        let mut event = decode();
        event.schema_version.minor = 0;
        assert!(SalesEvent::Confirmed(event).fact().is_none());
        let mut event = decode();
        event.payload.0.lines[0].product_revision = Some("A".into());
        assert!(event.validate().is_err());
    }

    #[test]
    fn rejects_order_events_outside_the_sales_rules() {
        let text = include_str!("../../../contracts/examples/nats/sales-order-changed-v1.json");
        let base: serde_json::Value = serde_json::from_str(text).unwrap();
        let line = base["payload"]["lines"][0].clone();
        for (path, value) in [
            ("/payload/revision", serde_json::json!(2)),
            (
                "/payload/lines",
                serde_json::json!([line.clone(), line.clone()]),
            ),
            ("/payload/lines/0/quantity/value", serde_json::json!("0.5")),
            (
                "/payload/lines/0/quantity/value",
                serde_json::json!("1000001"),
            ),
            ("/payload/lines/0/quantity/unit", serde_json::json!("KG")),
            ("/payload/lines/0/quantity/unit", serde_json::json!("H")),
            ("/payload/lines/0/sku", serde_json::json!("not valid")),
        ] {
            let mut changed = base.clone();
            *changed.pointer_mut(path).unwrap() = value;
            let event: Envelope<OrderChanged> = serde_json::from_value(changed).unwrap();
            assert!(event.validate().is_err(), "{path}");
        }
    }
}
