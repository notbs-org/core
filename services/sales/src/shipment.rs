//! Inventory's shipments of Sales orders: the event Sales reads, its durable consumer and the
//! delivery note of a recorded shipment.
//!
//! Inventory books a shipment out of reserved stock and publishes
//! `inventory.event.shipment.recorded.v1` from its outbox. Sales keeps each shipment on its
//! order once (by shipment ID), so a repeated delivery changes nothing; the order then shows
//! shipped and open quantities per line and takes no further change or cancellation. Serial
//! numbers of serial-numbered articles (schema 1.1.0) are kept for the delivery note.
use crate::{
    READ, Sales,
    domain::{Serial, Shipment, ShippedLine, parcel_label},
    quotation::{pdf_headers, printed},
    required, scope, storage,
    store::{SavedOrder, Shipped, Store, issued::Paper},
};
use axum::{
    Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use futures_util::StreamExt;
use nabs_identity::Scope;
use nabs_messaging::{
    AckKind, ConnectOptions, Connection, Contract, Delivery, Envelope, Error, Kind, Layer, Route,
    consumer, stream,
};
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use std::{io, time::Duration};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

const STREAM: &str = "NABS_BUSINESS_EVENTS_V1";
const DURABLE: &str = "sales-shipments-v1";
const INVENTORY: &str = "nabs.inventory";
const INBOX: &str = "_INBOX.sales-shipments";
const ACK_WAIT: Duration = Duration::from_secs(30);
const RETRY: [u64; 4] = [1, 2, 4, 8];
const QUARANTINE: &str = "shipment_quarantine";

/// One shipped line as Inventory reports it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RecordedLine {
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    quantity: Quantity,
    shipped_total: Quantity,
    /// One per unit of a serial-numbered article (schema 1.1.0).
    #[serde(default)]
    serials: Vec<RecordedSerial>,
}

/// One shipped unit by its serial number.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RecordedSerial {
    serial_number: String,
}

/// `inventory.event.shipment.recorded.v1`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ShipmentRecorded {
    shipment_id: Uuid,
    delivery_note_number: String,
    sales_order_id: Uuid,
    shipped_at: String,
    lines: Vec<RecordedLine>,
}

fn valid_number(number: &str) -> bool {
    number.len() == 11
        && number.starts_with("DN-")
        && number[3..].bytes().all(|b| b.is_ascii_digit())
}

impl ShipmentRecorded {
    /// The shipment as Sales keeps it.
    fn shipment(&self) -> Shipment {
        Shipment {
            shipment_id: self.shipment_id,
            delivery_note_number: self.delivery_note_number.clone(),
            shipped_at: self.shipped_at.clone(),
            lines: self
                .lines
                .iter()
                .map(|line| ShippedLine {
                    line_id: line.line_id,
                    sku: line.sku.clone(),
                    product_revision: line.product_revision.clone(),
                    quantity: line.quantity.clone(),
                    shipped_total: line.shipped_total.clone(),
                    serials: line
                        .serials
                        .iter()
                        .map(|serial| Serial {
                            serial_number: serial.serial_number.clone(),
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

impl Contract for ShipmentRecorded {
    const ROUTE: Route<'static> = Route {
        layer: Layer::Business,
        domain: "inventory",
        kind: Kind::Event,
        resource: "shipment",
        action: "recorded",
    };
    const SCHEMA_VERSION: &'static str = "1.0.0";
    const PROTOCOL_SUPPORT: &'static str = "=1.0.0";
    const SCHEMA_SUPPORT: &'static str = ">=1.0.0, <1.2.0";
    const DELIVERY: Delivery = Delivery::JetStream(STREAM);

    fn validate(&self) -> Result<(), Error> {
        let lines = &self.lines;
        let valid = !self.shipment_id.is_nil()
            && !self.sales_order_id.is_nil()
            && valid_number(&self.delivery_note_number)
            && OffsetDateTime::parse(&self.shipped_at, &Rfc3339).is_ok()
            && lines.iter().enumerate().all(|(index, line)| {
                !line.line_id.is_nil()
                    && lines[..index]
                        .iter()
                        .all(|other| other.line_id != line.line_id)
                    && crate::domain::valid_sku(&line.sku)
                    && line
                        .product_revision
                        .as_deref()
                        .is_none_or(crate::domain::valid_product_revision)
            })
            && self.shipment().valid();
        if valid {
            Ok(())
        } else {
            Err(Error::InvalidEnvelope("inventory shipment recorded"))
        }
    }
}

/// Inventory's shipments of every tenant.
fn filter() -> Result<String, Error> {
    ShipmentRecorded::ROUTE.all_scopes(1, 1)
}

fn unavailable<E>(_: E) -> io::Error {
    io::Error::other("Sales broker operation unavailable")
}

async fn connect(user: &str) -> io::Result<Connection> {
    Connection::connect(
        &required("NATS_URL")?,
        ConnectOptions::with_user_and_password(user.into(), required("NATS_PASSWORD")?)
            .custom_inbox_prefix(INBOX)
            .connection_timeout(Duration::from_secs(3)),
    )
    .await
    .map_err(unavailable)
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

/// Creates the durable that reads Inventory's shipments of every tenant. An existing
/// single-tenant durable is widened in place and keeps its position.
pub(crate) async fn provision() -> io::Result<()> {
    let filter = filter().map_err(unavailable)?;
    let broker = connect("provisioner").await?;
    let jetstream = broker.jetstream(Duration::from_secs(5));
    let stream = jetstream
        .operations()
        .get_stream_no_info(STREAM)
        .await
        .map_err(unavailable)?;
    let durable: consumer::PullConsumer = stream
        .create_consumer(durable_config(filter.clone()))
        .await
        .map_err(unavailable)?;
    let actual = &durable.cached_info().config;
    if actual.filter_subject != filter
        || actual.ack_policy != consumer::AckPolicy::Explicit
        || actual.max_ack_pending != 1
        || actual.ack_wait != ACK_WAIT
    {
        return Err(io::Error::other(
            "Sales shipment durable policy does not match configuration",
        ));
    }
    Ok(())
}

/// The shipment and its scope, if it is a valid Inventory fact. The scope is the subject's
/// tenant (equal to the envelope's, checked by decoding) and the envelope's organization; the
/// order is then looked up in that scope only.
fn permitted(
    subject: &str,
    headers: &nabs_messaging::HeaderMap,
    body: &[u8],
) -> Option<(Scope, ShipmentRecorded)> {
    let event: Envelope<ShipmentRecorded> = Envelope::decode(subject, headers, body).ok()?;
    let actor = event
        .actor
        .as_ref()
        .and_then(|actor| Uuid::parse_str(&actor.id).ok())
        .filter(|id| !id.is_nil())?;
    let scope = Scope {
        tenant: event.tenant_id?,
        organization: event.organization_id?,
        actor,
    };
    (event.source_service == INVENTORY).then_some((scope, event.payload))
}

/// What to do with one delivery.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Ack,
    Retry(Duration),
    Quarantine(&'static str),
}

fn action(delivered: i64, result: Result<Shipped, mongodb::error::Error>) -> Action {
    match result {
        Ok(Shipped::Recorded | Shipped::Unchanged) => Action::Ack,
        Ok(Shipped::Missing) => Action::Quarantine("unknown-order"),
        Ok(Shipped::Conflict) => Action::Quarantine("conflicting-shipment"),
        Err(_) => usize::try_from(delivered.saturating_sub(1))
            .ok()
            .and_then(|index| RETRY.get(index))
            .map_or(Action::Quarantine("retry-exhausted"), |delay| {
                Action::Retry(Duration::from_secs(*delay))
            }),
    }
}

/// Records Inventory's shipments on the orders of the shipment's own scope.
pub(crate) async fn consume(orders: Store) -> io::Result<()> {
    let broker = connect("sales_inventory").await?;
    let jetstream = broker.jetstream(Duration::from_secs(5));
    let stream: stream::Stream<()> = jetstream
        .operations()
        .get_stream_no_info(STREAM)
        .await
        .map_err(unavailable)?;
    let durable: consumer::PullConsumer =
        stream.get_consumer(DURABLE).await.map_err(unavailable)?;
    let mut messages = durable
        .stream()
        .max_messages_per_batch(1)
        .messages()
        .await
        .map_err(unavailable)?;
    let quarantine = orders
        .database()
        .collection::<mongodb::bson::Document>(QUARANTINE);
    while let Some(message) = messages.next().await {
        let message = message.map_err(unavailable)?;
        let info = message.info().map_err(unavailable)?;
        let shipment = message
            .headers
            .as_ref()
            .and_then(|headers| permitted(message.subject.as_str(), headers, &message.payload));
        let action = match shipment {
            None => Action::Quarantine("invalid-or-forbidden-envelope"),
            Some((scope, event)) => action(
                info.delivered,
                orders
                    .record_shipment(scope, event.sales_order_id, &event.shipment())
                    .await,
            ),
        };
        let ack = match action {
            Action::Ack => AckKind::Ack,
            Action::Retry(delay) => AckKind::Nak(Some(delay)),
            Action::Quarantine(reason) => {
                let key = format!("{STREAM}:{}", info.stream_sequence);
                match quarantine
                    .update_one(
                        mongodb::bson::doc! {"_id": key},
                        mongodb::bson::doc! {"$setOnInsert": {
                            "reason": reason, "delivery_count": info.delivered,
                            "recorded_at": mongodb::bson::DateTime::now(),
                        }},
                    )
                    .upsert(true)
                    .await
                {
                    Ok(_) => {
                        tracing::warn!(reason, "Sales quarantined an Inventory shipment");
                        AckKind::Term
                    }
                    Err(_) => AckKind::Nak(Some(Duration::from_secs(10))),
                }
            }
        };
        message.ack_with(ack).await.map_err(unavailable)?;
    }
    Err(io::Error::other("Sales shipment consumer stream ended"))
}

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route(
            "/v1/sales/orders/{id}/shipments/{shipment_id}/delivery-note",
            get(pdf),
        )
        .route(
            "/v1/sales/orders/{id}/shipments/{shipment_id}/label",
            get(label),
        )
}

/// The order and the delivery note number of one of its shipments.
async fn shipped(
    app: &Sales,
    scope: Scope,
    id: Uuid,
    shipment_id: Uuid,
) -> Result<(SavedOrder, String), StatusCode> {
    if id.is_nil() || shipment_id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let saved = app
        .orders
        .get(scope, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let number = saved
        .shipments
        .iter()
        .find(|shipment| shipment.shipment_id == shipment_id)
        .ok_or(StatusCode::NOT_FOUND)?
        .delivery_note_number
        .clone();
    Ok((saved, number))
}

/// The delivery note of a recorded shipment.
async fn pdf(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path((id, shipment_id)): Path<(Uuid, Uuid)>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let (saved, number) = shipped(&app, scope, id, shipment_id).await?;
    let document = printed(&app, scope, Paper::DeliveryNote(&saved, shipment_id)).await?;
    Ok((pdf_headers(&number)?, document))
}

/// The address label for the parcel of a recorded shipment, made anew on every read.
async fn label(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path((id, shipment_id)): Path<(Uuid, Uuid)>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let (saved, number) = shipped(&app, scope, id, shipment_id).await?;
    let order_number = saved.document_number().ok_or(StatusCode::CONFLICT)?;
    let letterhead = app
        .orders
        .printed_letterhead(scope, saved.letterhead_revision())
        .await
        .map_err(storage)?;
    let label = parcel_label(
        saved.current().offer().customer(),
        letterhead.as_ref(),
        &number,
        &order_number,
    );
    Ok(nabs_label::response(
        &format!("{number}-label"),
        nabs_label::parcel(&label),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Envelope<ShipmentRecorded> {
        serde_json::from_str(include_str!(
            "../../../contracts/examples/nats/inventory-shipment-recorded-v1.json"
        ))
        .unwrap()
    }

    #[test]
    fn reads_the_published_inventory_example() {
        let event = example();
        event.validate().unwrap();
        let shipment = event.payload.shipment();
        assert_eq!(shipment.delivery_note_number, "DN-00000002");
        assert_eq!(shipment.lines[0].shipped_total.to_string(), "2 EA");
        let tenant = event.tenant_id.unwrap().to_string();
        assert_eq!(filter().unwrap().replace('*', &tenant), event.message_type);
    }

    #[test]
    fn the_scope_comes_from_the_subject_and_envelope() {
        let event = example();
        let body = serde_json::to_vec(&event).unwrap();
        let mut headers = nabs_messaging::HeaderMap::new();
        for (key, value) in [
            ("Nabs-Protocol-Version", event.protocol_version.to_string()),
            ("Nabs-Schema-Version", event.schema_version.to_string()),
            ("Nabs-Service-Version", event.service_version.to_string()),
            ("Nabs-Message-Id", event.message_id.to_string()),
            ("Nabs-Correlation-Id", event.correlation_id.to_string()),
            ("Nabs-Source", event.source_service.clone()),
            ("Nabs-Tenant-Id", event.tenant_id.unwrap().to_string()),
            (
                "Nabs-Organization-Id",
                event.organization_id.unwrap().to_string(),
            ),
            ("Content-Type", "application/json".into()),
            ("Nats-Msg-Id", event.message_id.to_string()),
        ] {
            headers.insert(key, value.as_str());
        }
        if let Some(causation) = event.causation_id {
            headers.insert("Nabs-Causation-Id", causation.to_string().as_str());
        }
        let (scope, _) = permitted(&event.message_type, &headers, &body).unwrap();
        assert_eq!(scope.tenant, event.tenant_id.unwrap());
        assert_eq!(scope.organization, event.organization_id.unwrap());
        // Another tenant's subject does not match the envelope.
        let foreign = event.message_type.replace(
            &event.tenant_id.unwrap().to_string(),
            &Uuid::from_u128(7).to_string(),
        );
        assert!(permitted(&foreign, &headers, &body).is_none());
    }

    #[test]
    fn shipments_outside_the_rules_are_rejected() {
        let mut event = example().payload;
        event.lines[0].quantity = Quantity::parse("3", "EA").unwrap();
        assert!(event.validate().is_err());
        let mut event = example().payload;
        event.delivery_note_number = "SO-00000001".into();
        assert!(event.validate().is_err());
        let mut event = example().payload;
        event.lines.push(event.lines[0].clone());
        assert!(event.validate().is_err());
        let mut event = example().payload;
        event.lines[0].shipped_total = Quantity::parse("2", "KG").unwrap();
        assert!(event.validate().is_err());
    }

    #[test]
    fn storage_failures_retry_and_unknown_orders_are_quarantined() {
        assert_eq!(action(1, Ok(Shipped::Recorded)), Action::Ack);
        assert_eq!(action(9, Ok(Shipped::Unchanged)), Action::Ack);
        assert_eq!(
            action(1, Ok(Shipped::Missing)),
            Action::Quarantine("unknown-order")
        );
        assert_eq!(
            action(1, Ok(Shipped::Conflict)),
            Action::Quarantine("conflicting-shipment")
        );
        let failed = || Err(mongodb::error::Error::custom("down"));
        assert_eq!(action(2, failed()), Action::Retry(Duration::from_secs(2)));
        assert_eq!(action(5, failed()), Action::Quarantine("retry-exhausted"));
    }
}
