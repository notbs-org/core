//! Additive partial-order storage. Legacy readers continue to see only the
//! original single-line collection, including if rolled back to older code.
use super::{ConfirmOrder, Store, duplicate_key, scoped};
use crate::{
    CONFIRM, CREATE, READ, Sales, catalog, command_rejection,
    delivery::{self, ConfirmedOrder},
    domain::{
        Customer, LegacyEur, LegacyLine, Line, stored, stored_all, valid_pieces,
        valid_product_revision, valid_sku,
    },
    scope, storage,
};
use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, Document, doc},
    error::{Error, Result as MongoResult},
    options::{CollectionOptions, IndexOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use nabs_messaging::Envelope;
use nabs_values::{Currency, Money, Quantity, ValueError};
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

const ROOT: &str = "/v1/sales/partial-orders";
const MAX_LINES: usize = 8;

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route(ROOT, post(create))
        .route("/v1/sales/partial-orders/{id}", get(detail))
        .route(
            "/v1/sales/partial-orders/by-number/{number}",
            get(by_number),
        )
        .route("/v1/sales/partial-orders/{id}/confirmation", post(confirm))
        .route("/v1/sales/partial-orders/{id}/lines/{line}", get(line))
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct DraftInput {
    id: Uuid,
    customer_id: Uuid,
    shipment_terms: PartialDelivery,
    lines: Vec<LineInput>,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
enum PartialDelivery {
    #[serde(rename = "partial-delivery")]
    Allowed,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct LineInput {
    sku: String,
    product_revision: String,
    quantity: Quantity,
}

/// The stored command; lines may still use the shape from before exact values.
#[derive(Deserialize)]
struct StoredDraftInput {
    id: Uuid,
    customer_id: Uuid,
    shipment_terms: PartialDelivery,
    #[serde(deserialize_with = "stored_all::<_, LineInput, LegacyLineInput>")]
    lines: Vec<LineInput>,
}

#[derive(Deserialize)]
struct LegacyLineInput {
    sku: String,
    product_revision: String,
    pieces: String,
}

impl TryFrom<LegacyLineInput> for LineInput {
    type Error = ValueError;

    fn try_from(old: LegacyLineInput) -> Result<Self, ValueError> {
        Ok(Self {
            sku: old.sku,
            product_revision: old.product_revision,
            quantity: Quantity::parse(&old.pieces, "EA")?,
        })
    }
}

fn stored_input<'de, D: serde::Deserializer<'de>>(value: D) -> Result<DraftInput, D::Error> {
    let saved = StoredDraftInput::deserialize(value)?;
    Ok(DraftInput {
        id: saved.id,
        customer_id: saved.customer_id,
        shipment_terms: saved.shipment_terms,
        lines: saved.lines,
    })
}

#[derive(Deserialize, Serialize)]
pub(super) struct Order {
    #[serde(rename = "_id")]
    key: Document,
    tenant: String,
    organization: String,
    creator: Uuid,
    #[serde(deserialize_with = "stored_input")]
    input: DraftInput,
    customer: Customer,
    #[serde(deserialize_with = "stored_all::<_, Line, LegacyLine>")]
    lines: Vec<Line>,
    #[serde(deserialize_with = "stored::<_, Money, LegacyEur>")]
    total: Money,
    created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmation: Option<Confirmation>,
}

#[derive(Deserialize, Serialize)]
struct Confirmation {
    number: String,
    #[serde(with = "uuid::serde::hyphenated")]
    actor: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    command_id: Uuid,
    confirmed_at: String,
    events: Vec<Fact>,
}

#[derive(Deserialize, Serialize)]
struct Fact {
    message_id: String,
    envelope: String,
    pending: bool,
}

#[derive(Serialize)]
pub(crate) struct View {
    pub(super) id: Uuid,
    status: &'static str,
    revision: u32,
    created_at: String,
    customer: Customer,
    shipment_terms: PartialDelivery,
    lines: Vec<Line>,
    currency: Currency,
    total: Money,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) order_number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmed_at: Option<String>,
}

impl Order {
    fn response(self, status: StatusCode, saved_confirmation: bool) -> (StatusCode, Json<View>) {
        (status, Json(self.into_view(saved_confirmation)))
    }

    pub(super) fn into_view(self, saved_confirmation: bool) -> View {
        let confirmation = self.confirmation.filter(|_| saved_confirmation);
        View {
            id: self.input.id,
            status: if confirmation.is_some() {
                "confirmed"
            } else {
                "draft"
            },
            revision: if confirmation.is_some() { 2 } else { 1 },
            created_at: self.created_at,
            customer: self.customer,
            shipment_terms: self.input.shipment_terms,
            lines: self.lines,
            currency: Currency::EUR,
            total: self.total,
            order_number: confirmation.as_ref().map(|saved| saved.number.clone()),
            confirmed_at: confirmation.map(|saved| saved.confirmed_at),
        }
    }

    fn confirm_retry(&self, scope: Scope, input: &ConfirmOrder) -> bool {
        input.expected_revision == 1
            && self.confirmation.as_ref().is_some_and(|saved| {
                saved.actor == scope.actor
                    && saved.command_id == input.command_id
                    && replayable(&saved.confirmed_at)
            })
    }
}

pub(super) fn collection(db: &Database) -> Collection<Order> {
    db.collection_with_options(
        "partial_orders",
        CollectionOptions::builder()
            .read_concern(ReadConcern::majority())
            .write_concern(WriteConcern::majority())
            .build(),
    )
}

pub(super) async fn index(db: &Database) -> MongoResult<()> {
    let orders = collection(db);
    orders
        .create_index(
            IndexModel::builder()
                .keys(doc! {"confirmation.events.pending": 1})
                .options(
                    IndexOptions::builder()
                        .partial_filter_expression(doc! {"confirmation.events.pending": true})
                        .build(),
                )
                .build(),
        )
        .await?;
    orders
        .create_indexes(super::directory::partial_indexes())
        .await?;
    Ok(())
}

fn key(scope: Scope, id: Uuid) -> Document {
    let mut key = scoped(scope);
    key.insert("id", id.to_string());
    key
}

async fn load(store: &Store, scope: Scope, id: Uuid) -> Result<Order, StatusCode> {
    if id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    collection(store.database())
        .find_one(doc! {"_id": key(scope, id)})
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)
}

type Reply = Result<(StatusCode, Json<View>), StatusCode>;

async fn create(
    State(app): State<Sales>,
    headers: HeaderMap,
    payload: Result<Json<DraftInput>, JsonRejection>,
) -> Result<(StatusCode, Json<View>), crate::refusal::Refusal> {
    let scope = scope(&app.auth, &headers, CREATE)?;
    let Json(input) = payload.map_err(command_rejection)?;
    if input.id.is_nil()
        || input.customer_id.is_nil()
        || !(2..=MAX_LINES).contains(&input.lines.len())
    {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    if !input.lines.iter().all(|line| {
        valid_sku(&line.sku)
            && valid_product_revision(&line.product_revision)
            && valid_pieces(&line.quantity)
    }) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    let orders = collection(app.orders.database());
    let order_key = key(scope, input.id);
    if let Some(saved) = orders
        .find_one(doc! {"_id": &order_key})
        .await
        .map_err(storage)?
    {
        return Ok(create_retry(saved, scope, &input)?);
    }
    let wanted: Vec<catalog::Wanted> = input
        .lines
        .iter()
        .map(|line| (line.sku.as_str(), Some(line.product_revision.as_str())))
        .collect();
    let (customer, products) =
        catalog::snapshots(&headers, scope, input.customer_id, &wanted).await?;
    let mut lines = Vec::with_capacity(input.lines.len());
    for line in &input.lines {
        let product = products
            .iter()
            .find(|product| product.is(&line.sku, Some(&line.product_revision)))
            .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        lines.push(
            Line::priced(product.clone(), line.quantity.clone())
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        );
    }
    // One currency per document: the sum rejects a line in another currency.
    let total = Money::sum(Currency::EUR, lines.iter().map(Line::net))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let order = Order {
        key: order_key,
        tenant: scope.tenant.to_string(),
        organization: scope.organization.to_string(),
        creator: scope.actor,
        input,
        customer,
        lines,
        total,
        created_at: OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        confirmation: None,
    };
    match orders.insert_one(&order).await {
        Ok(_) => Ok(order.response(StatusCode::CREATED, false)),
        Err(error) if duplicate_key(&error) => {
            let saved = load(&app.orders, scope, order.input.id).await?;
            Ok(create_retry(saved, scope, &order.input)?)
        }
        Err(error) => Err(storage(error).into()),
    }
}

fn create_retry(saved: Order, scope: Scope, input: &DraftInput) -> Reply {
    if saved.creator != scope.actor || saved.input != *input || !replayable(&saved.created_at) {
        return Err(StatusCode::CONFLICT);
    }
    Ok(saved.response(StatusCode::OK, false))
}

fn replayable(recorded_at: &str) -> bool {
    OffsetDateTime::parse(recorded_at, &Rfc3339)
        .is_ok_and(|at| OffsetDateTime::now_utc() - at < time::Duration::days(7))
}

async fn detail(State(app): State<Sales>, headers: HeaderMap, Path(id): Path<Uuid>) -> Reply {
    let scope = scope(&app.auth, &headers, READ)?;
    let order = load(&app.orders, scope, id).await?;
    Ok(order.response(StatusCode::OK, true))
}

/// The confirmed partial-delivery order with this business number, read like the read by ID.
async fn by_number(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(number): Path<String>,
) -> Reply {
    let scope = scope(&app.auth, &headers, READ)?;
    if !crate::directory::valid_number(&number) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let order = collection(app.orders.database())
        .find_one(doc! {
            "_id.tenant_id": scope.tenant.to_string(),
            "_id.organization_id": scope.organization.to_string(),
            "confirmation.number": {"$eq": number, "$type": "string"},
        })
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(order.response(StatusCode::OK, true))
}

async fn confirm(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    payload: Result<Json<ConfirmOrder>, JsonRejection>,
) -> Reply {
    let scope = scope(&app.auth, &headers, CONFIRM)?;
    let Json(input) = payload.map_err(command_rejection)?;
    if id.is_nil() || input.command_id.is_nil() || input.expected_revision == 0 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let saved = load(&app.orders, scope, id).await?;
    if input.expected_revision != 1
        || (saved.confirmation.is_some() && !saved.confirm_retry(scope, &input))
    {
        return Err(StatusCode::CONFLICT);
    }
    if saved.confirmation.is_some() {
        return Ok(saved.response(StatusCode::OK, true));
    }
    let store = &app.orders;
    store
        .initialize_order_sequence(scope)
        .await
        .map_err(storage)?;
    let trace = crate::traceparent(&headers);
    let saved = store
        .db
        .client()
        .start_session()
        .await
        .map_err(storage)?
        .start_transaction()
        .read_concern(ReadConcern::snapshot())
        .write_concern(WriteConcern::majority())
        .and_run((store, &input, trace), |session, (store, input, trace)| {
            Box::pin(confirm_once(store, session, scope, id, input, *trace))
        })
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if !saved.confirm_retry(scope, &input) {
        return Err(StatusCode::CONFLICT);
    }
    Ok(saved.response(StatusCode::OK, true))
}

async fn confirm_once(
    store: &Store,
    session: &mut ClientSession,
    scope: Scope,
    id: Uuid,
    input: &ConfirmOrder,
    trace: Option<&str>,
) -> MongoResult<Option<Order>> {
    let orders = collection(store.database());
    let mut selector = doc! {"_id": key(scope, id)};
    let Some(order) = orders
        .find_one(selector.clone())
        .session(&mut *session)
        .await?
    else {
        return Ok(None);
    };
    if order.confirmation.is_some() {
        return Ok(Some(order));
    }
    let confirmed_at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(Error::custom)?;
    let mut events = Vec::with_capacity(order.lines.len());
    for line in &order.lines {
        let payload = line
            .confirmation_payload(id)
            .ok_or_else(|| Error::custom("Partial order line outside the v1 event range"))?;
        let mut event =
            delivery::event(scope, payload, trace.map(str::to_owned)).map_err(Error::custom)?;
        event.timestamp.clone_from(&confirmed_at);
        events.push(Fact {
            message_id: event.message_id.to_string(),
            envelope: serde_json::to_string(&event).map_err(Error::custom)?,
            pending: true,
        });
    }
    let confirmation = Confirmation {
        number: store.next_order_number(session, scope).await?,
        actor: scope.actor,
        command_id: input.command_id,
        confirmed_at,
        events,
    };
    selector.insert("confirmation", doc! {"$exists": false});
    let saved = orders.find_one_and_update(
        selector, doc! {"$set": {"confirmation": bson::to_document(&confirmation).map_err(Error::custom)?}},
    )
    .return_document(mongodb::options::ReturnDocument::After)
    .session(session).await?
    .ok_or_else(|| Error::custom("Partial order disappeared during confirmation"))?;
    Ok(Some(saved))
}

#[derive(Serialize)]
struct ConfirmedLine {
    order_id: Uuid,
    line_id: Uuid,
    order_revision: u32,
    confirmation_event_id: Uuid,
    sku: String,
    product_revision: String,
    pieces: String,
    unit: crate::domain::Unit,
    shipment_terms: PartialDelivery,
}

async fn line(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path((id, line_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<ConfirmedLine>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let order = load(&app.orders, scope, id).await?;
    let index = order
        .lines
        .iter()
        .position(|line| line.id == line_id)
        .ok_or(StatusCode::NOT_FOUND)?;
    let confirmation = order.confirmation.as_ref().ok_or(StatusCode::CONFLICT)?;
    let fact = confirmation
        .events
        .get(index)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let event = order.event(fact).map_err(storage)?;
    if event.payload.line_id != line_id {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok(Json(ConfirmedLine {
        order_id: id,
        line_id,
        order_revision: event.payload.revision,
        confirmation_event_id: event.message_id,
        sku: event.payload.sku,
        product_revision: event.payload.product_revision,
        pieces: event.payload.pieces,
        unit: event.payload.unit,
        shipment_terms: order.input.shipment_terms,
    }))
}

impl Order {
    fn event(&self, fact: &Fact) -> MongoResult<Envelope<ConfirmedOrder>> {
        let event: Envelope<ConfirmedOrder> =
            serde_json::from_str(&fact.envelope).map_err(Error::custom)?;
        if event.tenant_id.map(|id| id.to_string()).as_ref() != Some(&self.tenant)
            || event.organization_id.map(|id| id.to_string()).as_ref() != Some(&self.organization)
            || event.payload.order_id != self.input.id
            || !self.lines.iter().any(|line| {
                line.confirmation_payload(self.input.id).as_ref() == Some(&event.payload)
            })
            || event.message_id.to_string() != fact.message_id
        {
            return Err(Error::custom("Partial order outbox identity"));
        }
        event.validate().map_err(Error::custom)?;
        Ok(event)
    }
}

pub(crate) struct Pending {
    key: Document,
    pub(crate) envelope: Envelope<ConfirmedOrder>,
}

pub(crate) async fn pending(store: &Store) -> MongoResult<Option<Pending>> {
    let order = collection(store.database())
        .find_one(doc! {"confirmation.events.pending": true})
        .await?;
    order
        .map(|order| {
            let fact = order
                .confirmation
                .as_ref()
                .and_then(|saved| saved.events.iter().find(|fact| fact.pending))
                .ok_or_else(|| Error::custom("Missing pending partial order event"))?;
            let envelope = order.event(fact)?;
            if envelope.tenant_id.map(|id| id.to_string()).as_ref() != Some(&order.tenant) {
                return Err(Error::custom("Partial order outbox scope"));
            }
            Ok(Pending {
                key: order.key,
                envelope,
            })
        })
        .transpose()
}

pub(crate) async fn mark_sent(store: &Store, pending: &Pending) -> MongoResult<()> {
    collection(store.database())
        .update_one(
            doc! {
                "_id": &pending.key,
                "confirmation.events": { "$elemMatch": {
                    "message_id": pending.envelope.message_id.to_string(),
                    "pending": true,
                } },
            },
            doc! {"$set": {"confirmation.events.$.pending": false}},
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_update_decodes_from_raw_bson() {
        let saved = Confirmation {
            number: "SO-00000001".into(),
            actor: Uuid::new_v4(),
            command_id: Uuid::new_v4(),
            confirmed_at: "2026-12-13T12:00:00Z".into(),
            events: Vec::new(),
        };
        // The update sends a BSON document, but find_one_and_update decodes
        // the embedded confirmation directly from the returned BSON bytes.
        let update = bson::to_document(&saved).unwrap();
        let bytes = bson::to_vec(&update).unwrap();
        let read: Confirmation = bson::from_slice(&bytes).unwrap();
        assert_eq!(
            (read.actor, read.command_id),
            (saved.actor, saved.command_id)
        );
    }

    #[test]
    fn reads_partial_orders_stored_before_exact_values() {
        let line = |sku: &str, pieces: &str| {
            doc! {
                "id": Uuid::new_v4().to_string(), "sku": sku, "product_revision": "A",
                "name": "Part", "unit": "EA", "pieces": pieces, "unit_price": "1.50",
            }
        };
        let address =
            doc! {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"};
        // The driver writes plain UUID fields as generic binary.
        let uuid = |id: Uuid| bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: id.as_bytes().to_vec(),
        };
        let id = Uuid::new_v4();
        let old = doc! {
            "_id": {"tenant_id": "t", "organization_id": "o", "id": id.to_string()},
            "tenant": "t",
            "organization": "o",
            "creator": uuid(Uuid::new_v4()),
            "input": {
                "id": uuid(id),
                "customer_id": uuid(Uuid::new_v4()),
                "shipment_terms": "partial-delivery",
                "lines": [
                    {"sku": "PART-1", "product_revision": "A", "pieces": "2"},
                    {"sku": "PART-2", "product_revision": "A", "pieces": "3"},
                ],
            },
            "customer": {
                "id": Uuid::new_v4().to_string(), "revision": 1, "code": "CUS-SYNTH",
                "name": "Synthetic Customer",
                "profile": {
                    "contact": "Synthetic Buyer", "address": address.clone(),
                    "delivery_address": address, "payment_days": 30, "currency": "EUR",
                    "language": "de",
                },
            },
            "lines": [line("PART-1", "2"), line("PART-2", "3")],
            "total": "7.50",
            "created_at": "2026-12-01T09:00:00Z",
        };
        let order: Order = bson::from_slice(&bson::to_vec(&old).unwrap()).unwrap();
        assert_eq!(
            order.input.lines[1].quantity,
            Quantity::parse("3", "EA").unwrap()
        );
        let view = serde_json::to_value(order.into_view(false)).unwrap();
        assert_eq!(view["lines"][0]["net"]["amount"], "3.00");
        assert_eq!(view["lines"][1]["quantity"]["value"], "3");
        assert_eq!(
            view["total"],
            serde_json::json!({"amount": "7.50", "currency": "EUR"})
        );
    }
}
