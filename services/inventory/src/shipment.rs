//! Shipments of confirmed Sales orders.
//!
//! Only stock reserved (allocated) for an order line can ship. A shipment command books out
//! full or partial line quantities in one transaction: the line's reservation shrinks by the
//! shipped quantity and records it as `shipped`, and the physical stock of the article goes
//! down by the same amount (free stock does not change; reserved stock was never free). The
//! shipment gets the next delivery note number and its `shipment.recorded.v1` event commits
//! with it; the relay publishes the event so Sales can show shipped and open quantities and
//! print the delivery note.
//!
//! A serial-numbered article (Master Data says so) ships with one serial number per unit; a
//! number ships once per article. The numbers stay on the shipment and travel with its event,
//! so the delivery note prints them.
//!
//! A reservation row keeps `requested` as what is still to ship, so reserved plus outstanding
//! stays equal to it; the line ordered `requested + shipped`. A line held by other warehouse
//! work (admission, material plan, fulfillment) does not ship here.
pub(crate) mod articles;
pub(crate) mod building;
pub(crate) mod cases;
pub(crate) mod changes;
pub(crate) mod components;
pub(crate) mod events;
pub(crate) mod http;
pub(crate) mod instances;
mod maintenance;
mod parcels;
mod tools;
mod warranty;

use crate::warehouse::journal;
use crate::{
    order_receipt::{ArticleVersion, MAX_LINES, MAX_PIECES, pieces},
    order_usage::Taken,
    preview, sales_order, stock_admission,
    values::{count_unit, most, pieces_unit, unit_of},
};
use futures_util::{FutureExt, TryStreamExt};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, Bson, DateTime, Document, doc},
    error::{Error, Result},
    options::{IndexOptions, ReturnDocument},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

pub(crate) const SHIPMENTS: &str = "shipments";
/// One row per numbered unit, built here or shipped; its key makes a number unique per article.
pub(crate) const SERIAL_NUMBERS: &str = "shipped_serial_numbers";
/// Bound on the serial numbers of one shipment.
pub(crate) const MAX_SERIAL_NUMBERS: usize = 200;
const SEQUENCES: &str = "delivery_note_sequences";
const SCHEMA_VERSION: i32 = 1;
/// Removed lines stay as released rows; far above 50 open lines.
const MAX_ROWS: i64 = 200;
/// Bound on the shipments read for one order.
pub(crate) const MAX_SHIPMENTS: i64 = 100;

/// Why a shipment is refused.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Rejected {
    /// No confirmed lines of this order in the caller's scope.
    NotFound,
    /// The order is cancelled or waits for a change, a line is held by warehouse work, or the
    /// command ID was used for another shipment.
    Conflict,
    /// A line is not on the order or more than is reserved for it would ship.
    OverShipment,
    /// A stored row does not have the shape Inventory writes.
    Inconsistent,
    /// Serial numbers are missing, do not match the quantity, or name an article without them.
    SerialNumbers(&'static str),
    /// This serial number already shipped for the article.
    SerialShipped(String),
}

fn reject(rule: Rejected) -> Error {
    Error::custom(rule)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ShipmentKey {
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    shipment_id: Uuid,
}

/// One line of a shipment command.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShippedQuantity {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    pub quantity: i32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub serial_numbers: Vec<String>,
    /// Parallel to serial_numbers only when the shipper supplied the pairing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub version_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<Vec<components::Component>>,
    /// The shelf the pieces are taken from; none takes them from the pieces on no shelf first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location_id: Option<Uuid>,
}

/// One shipped unit by its serial number; an object so later facts about the unit can join it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Serial {
    pub serial_number: String,
}

impl Serial {
    pub(crate) fn all(numbers: &[String]) -> Vec<Self> {
        numbers
            .iter()
            .map(|number| Self {
                serial_number: number.clone(),
            })
            .collect()
    }
}

/// A serial number as entered: trimmed, 1 to 64 characters, no control characters.
pub(crate) fn serial_number(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && value.chars().count() <= 64 && !value.chars().any(char::is_control))
        .then(|| value.to_owned())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Pick {
    pub article_version: ArticleVersion,
    pub quantity: i32,
}

/// One shipped line: this shipment's quantity, the line's running total and what it ordered.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ShipmentLine {
    #[serde(with = "uuid::serde::hyphenated")]
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    versions: Vec<Pick>,
    quantity: i32,
    shipped_total: i32,
    ordered: i32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    serials: Vec<Serial>,
}

/// A recorded shipment with its outbox event.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Shipment {
    #[serde(rename = "_id")]
    key: ShipmentKey,
    #[serde(with = "uuid::serde::hyphenated")]
    sales_order_id: Uuid,
    delivery_note_number: String,
    #[serde(with = "uuid::serde::hyphenated")]
    actor_id: Uuid,
    /// The actor's display name from the token at the time, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor_name: Option<String>,
    request: Vec<ShippedQuantity>,
    lines: Vec<ShipmentLine>,
    /// What it travels in, noted after the goods left.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parcels: Vec<parcels::Parcel>,
    shipped_at: DateTime,
    #[serde(with = "uuid::serde::hyphenated")]
    message_id: Uuid,
    envelope_json: String,
    pending: bool,
    schema_version: i32,
}

fn shipments(db: &Database) -> Collection<Shipment> {
    db.collection(SHIPMENTS)
}

/// Indexes for an order's shipments, its delivered units and their service changes, and for the relay.
pub(crate) async fn indexes(db: &Database) -> Result<()> {
    instances::indexes(db).await?;
    changes::indexes(db).await?;
    cases::indexes(db).await?;
    maintenance::indexes(db).await?;
    shipments(db)
        .create_indexes([
            IndexModel::builder()
                .keys(doc! {"pending": 1, "shippedAt": 1})
                .options(
                    IndexOptions::builder()
                        .partial_filter_expression(doc! {"pending": true})
                        .build(),
                )
                .build(),
            IndexModel::builder()
                .keys(doc! {
                    "_id.tenantId": 1, "_id.organizationId": 1, "salesOrderId": 1, "shippedAt": 1,
                })
                .build(),
            IndexModel::builder()
                .keys(doc! {
                    "_id.tenantId": 1, "_id.organizationId": 1, "deliveryNoteNumber": 1,
                })
                .build(),
        ])
        .await?;
    Ok(())
}

/// The command as the API receives it, validated.
pub(crate) struct Command {
    pub scope: nabs_identity::Scope,
    pub order_id: Uuid,
    pub shipment_id: Uuid,
    pub lines: Vec<ShippedQuantity>,
    /// The day the goods left, when they are booked later.
    pub shipped_on: Option<time::Date>,
    /// The actor's display name from the token, recorded with the shipment.
    pub actor_name: Option<String>,
    /// The SKUs among the shipped lines that Master Data marks serial-numbered.
    pub serial_numbered: BTreeSet<String>,
}

/// What may ship from a reservation row: its line, what is still to ship, what is reserved and
/// what shipped before.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OpenLine {
    pub reserved_versions: Vec<Pick>,
    pub line_id: Uuid,
    pub sku: String,
    pub product_revision: Option<String>,
    pub requested: i32,
    pub reserved: i32,
    pub outstanding: i32,
    pub shipped: i32,
}

impl OpenLine {
    /// The row as a shippable line; `None` if the row is not one Inventory writes.
    pub(crate) fn of(row: &Document) -> Option<Self> {
        let stock = row.get_document("stock").ok()?;
        // A component of an assembly may be measured; its counts are steps of its unit.
        let unit = unit_of(stock).unwrap_or(count_unit());
        let count = |field| {
            row.get_i32(field)
                .ok()
                .filter(|n| (0..=most(unit)).contains(n))
        };
        let (requested, reserved, outstanding) = (
            count("requested")?,
            count("reserved")?,
            count("outstanding")?,
        );
        let shipped = match row.get("shipped") {
            None => 0,
            Some(_) => count("shipped")?,
        };
        if reserved.checked_add(outstanding)? != requested
            || requested.checked_add(shipped)? > most(unit)
        {
            return None;
        }
        Some(Self {
            reserved_versions: crate::order_receipt::stock::Hold::read(row)
                .ok()?
                .into_picks(),
            line_id: Uuid::parse_str(row.get_document("_id").ok()?.get_str("lineId").ok()?).ok()?,
            sku: stock.get_str("catalogSku").ok()?.to_owned(),
            product_revision: stock.get_str("productRevision").ok().map(str::to_owned),
            requested,
            reserved,
            outstanding,
            shipped,
        })
    }

    pub(crate) fn ordered(&self) -> i32 {
        self.requested + self.shipped
    }
}

/// Reservation rows of a Sales order's confirmed lines, oldest first.
pub(crate) async fn order_rows(
    db: &Database,
    tenant: Uuid,
    organization: Uuid,
    order_id: Uuid,
    session: Option<&mut ClientSession>,
) -> Result<Vec<Document>> {
    let filter = doc! {
        "_id.tenantId": tenant.to_string(),
        "_id.organizationId": organization.to_string(),
        "_id.orderId": order_id.to_string(),
        "sourceEventId": {"$exists": true},
        // Assembly components are consumed, never shipped.
        "assemblyOrderId": {"$exists": false},
    };
    let sort = doc! {"createdAt": 1, "_id.lineId": 1};
    let reservations = preview::reservations(db);
    match session {
        Some(session) => {
            reservations
                .find(filter)
                .sort(sort)
                .limit(MAX_ROWS)
                .session(&mut *session)
                .await?
                .stream(&mut *session)
                .try_collect()
                .await
        }
        None => {
            reservations
                .find(filter)
                .sort(sort)
                .limit(MAX_ROWS)
                .await?
                .try_collect()
                .await
        }
    }
}

/// Read the customer from the same order snapshot used to guard shipment.
async fn shipping_customer(
    session: &mut ClientSession,
    db: &Database,
    scope: nabs_identity::Scope,
    order_id: Uuid,
) -> Result<Option<Uuid>> {
    let mut key = preview::scoped(scope.tenant, scope.organization);
    key.insert("orderId", order_id.to_string());
    let record = db
        .collection::<Document>("sales_orders")
        .find_one(doc! {"_id": key})
        .session(&mut *session)
        .await?;
    let Some(record) = record else {
        return Ok(None);
    };
    if record.get_str("state") == Ok("cancelled") || record.contains_key("blocked") {
        return Err(reject(Rejected::Conflict));
    }
    record
        .get("customerId")
        .map(|value| {
            value
                .as_str()
                .and_then(|id| Uuid::try_parse(id).ok())
                .filter(|id| !id.is_nil())
                .ok_or_else(|| reject(Rejected::Inconsistent))
        })
        .transpose()
}

/// Records a shipment once. Returns the shipment and whether this call recorded it.
pub(crate) async fn ship(db: &Database, command: &Command) -> Result<(http::ShipmentView, bool)> {
    // Create the counter outside the transaction so concurrent first shipments share it.
    db.collection::<Document>(SEQUENCES)
        .update_one(
            doc! {"_id": preview::scoped(command.scope.tenant, command.scope.organization)},
            doc! {"$setOnInsert": {"last": 0_i64}},
        )
        .upsert(true)
        .await?;
    let (shipment, created) =
        stock_admission::transaction(db, (db, command), |session, (db, command)| {
            ship_once(session, db, command).boxed()
        })
        .await?;
    let view = http::ShipmentView::of(&shipment)
        .ok_or_else(|| reject(Rejected::Inconsistent))?
        .with_instances(db, command.scope)
        .await?;
    Ok((view, created))
}

fn shipment_key(command: &Command) -> Result<Bson> {
    bson::to_bson(&ShipmentKey {
        tenant_id: command.scope.tenant,
        organization_id: command.scope.organization,
        shipment_id: command.shipment_id,
    })
    .map_err(Error::custom)
}

async fn next_number(
    session: &mut ClientSession,
    db: &Database,
    scope: nabs_identity::Scope,
) -> Result<String> {
    let sequence = db
        .collection::<Document>(SEQUENCES)
        .find_one_and_update(
            doc! {
                "_id": preview::scoped(scope.tenant, scope.organization),
                "last": {"$gte": 0_i64, "$lt": 99_999_999_i64},
            },
            doc! {"$inc": {"last": 1_i64}},
        )
        .return_document(ReturnDocument::After)
        .session(session)
        .await?
        .ok_or_else(|| Error::custom("delivery note sequence missing or exhausted"))?;
    let last = sequence
        .get_i64("last")
        .map_err(|_| reject(Rejected::Inconsistent))?;
    Ok(format!("DN-{last:08}"))
}

/// Books out `quantity` of one line: the reservation and the physical stock shrink.
pub(crate) async fn book_out(
    session: &mut ClientSession,
    db: &Database,
    scope: nabs_identity::Scope,
    row: &Document,
    line: &OpenLine,
    quantity: i32,
) -> Result<Vec<Pick>> {
    let stock = row
        .get_document("stock")
        .map_err(|_| reject(Rejected::Inconsistent))?;
    for (field, expected) in [
        ("tenantId", scope.tenant),
        ("organizationId", scope.organization),
    ] {
        if stock.get_str(field) != Ok(expected.to_string().as_str()) {
            return Err(reject(Rejected::Inconsistent));
        }
    }
    stock_admission::legacy(db, stock, session).await?;
    let balances = db.collection::<Document>("balances");
    let balance = balances
        .find_one(doc! {"_id": stock})
        .session(&mut *session)
        .await?
        .ok_or_else(|| reject(Rejected::Inconsistent))?;
    let mut pool = crate::order_receipt::stock::Pool::read(&balance)?;
    let (hold, shipped) = pool.ship(row, quantity)?;
    pool.save(session, db, &balance).await?;
    let mut filter = doc! {"_id": row.get("_id")};
    for (field, value) in [
        ("requested", line.requested),
        ("reserved", line.reserved),
        ("outstanding", line.outstanding),
    ] {
        filter.insert(field, value);
    }
    let result = preview::reservations(db)
        .update_one(
            filter,
            hold.update(doc! {
                "requested": line.requested - quantity,
                "shipped": line.shipped + quantity,
                "updatedAt": DateTime::now(),
            })?,
        )
        .session(&mut *session)
        .await?;
    if result.matched_count != 1 {
        return Err(Error::custom("reservation changed during the shipment"));
    }
    Ok(shipped)
}

async fn ship_once(
    session: &mut ClientSession,
    db: &Database,
    command: &Command,
) -> Result<(Shipment, bool)> {
    let scope = command.scope;
    let key = shipment_key(command)?;
    if let Some(shipment) = shipments(db)
        .find_one(doc! {"_id": &key})
        .session(&mut *session)
        .await?
    {
        if shipment.sales_order_id != command.order_id
            || shipment.actor_id != scope.actor
            || shipment.request != command.lines
        {
            return Err(reject(Rejected::Conflict));
        }
        return Ok((shipment, false));
    }
    let rows = order_rows(
        db,
        scope.tenant,
        scope.organization,
        command.order_id,
        Some(&mut *session),
    )
    .await?;
    if rows.is_empty() {
        return Err(reject(Rejected::NotFound));
    }
    let customer = shipping_customer(session, db, scope, command.order_id).await?;
    let shipped_at = crate::values::happened_at(command.shipped_on);
    let mut lines = Vec::with_capacity(command.lines.len());
    let mut moved = Vec::with_capacity(command.lines.len());
    for shipped in &command.lines {
        let row = rows
            .iter()
            .find(|row| {
                row.get_document("_id")
                    .ok()
                    .and_then(|key| key.get_str("lineId").ok())
                    == Some(shipped.line_id.to_string().as_str())
            })
            .ok_or_else(|| reject(Rejected::OverShipment))?;
        if row.contains_key("cancellation") {
            return Err(reject(Rejected::OverShipment));
        }
        if !sales_order::plain_or_shipped(row) {
            return Err(reject(Rejected::Conflict));
        }
        let line = OpenLine::of(row).ok_or_else(|| reject(Rejected::Inconsistent))?;
        if shipped.quantity > line.reserved {
            return Err(reject(Rejected::OverShipment));
        }
        serials_match(
            command.serial_numbered.contains(&line.sku),
            shipped.quantity,
            &shipped.serial_numbers,
        )?;
        let stock = row
            .get_document("stock")
            .map_err(|_| reject(Rejected::Inconsistent))?;
        if let Some(location) = shipped.location_id {
            crate::warehouse::shelf::take_from(db, session, stock, location, shipped.quantity)
                .await?;
        }
        let versions = book_out(session, db, scope, row, &line, shipped.quantity).await?;
        moved.push((stock, shipped));
        let delivery = instances::Delivery {
            command,
            customer,
            shipped_at,
            sku: &line.sku,
        };
        claim_serial_numbers(session, db, delivery, shipped, &versions).await?;
        lines.push(ShipmentLine {
            versions,
            line_id: line.line_id,
            sku: line.sku.clone(),
            product_revision: line.product_revision.clone(),
            quantity: shipped.quantity,
            shipped_total: line.shipped + shipped.quantity,
            ordered: line.ordered(),
            serials: Serial::all(&shipped.serial_numbers),
        });
    }
    let number = next_number(session, db, scope).await?;
    for (line, (stock, shipped)) in moved.into_iter().enumerate() {
        journal::book(
            session,
            db,
            journal::Booked {
                kind: journal::SHIPMENT,
                id: command.shipment_id,
                line,
                stock,
                location: shipped.location_id,
                delta: -shipped.quantity,
                actor: scope.actor,
                at: shipped_at,
                number: Some(&number),
                reason: None,
            },
        )
        .await?;
    }
    let event = events::recorded(
        scope,
        events::ShipmentRecorded {
            shipment_id: command.shipment_id,
            delivery_note_number: number.clone(),
            sales_order_id: command.order_id,
            shipped_at: shipped_at
                .try_to_rfc3339_string()
                .map_err(|_| reject(Rejected::Inconsistent))?,
            lines: lines
                .iter()
                .map(|line| {
                    Ok(events::ShippedLine {
                        line_id: line.line_id,
                        sku: line.sku.clone(),
                        product_revision: line.product_revision.clone(),
                        quantity: pieces(line.quantity)
                            .ok_or_else(|| reject(Rejected::Inconsistent))?,
                        shipped_total: pieces(line.shipped_total)
                            .ok_or_else(|| reject(Rejected::Inconsistent))?,
                        serials: line.serials.clone(),
                    })
                })
                .collect::<Result<_>>()?,
        },
    )
    .map_err(Error::custom)?;
    let shipment = Shipment {
        key: ShipmentKey {
            tenant_id: scope.tenant,
            organization_id: scope.organization,
            shipment_id: command.shipment_id,
        },
        sales_order_id: command.order_id,
        delivery_note_number: number,
        actor_id: scope.actor,
        actor_name: command.actor_name.clone(),
        request: command.lines.clone(),
        lines,
        parcels: vec![],
        shipped_at,
        message_id: event.message_id,
        envelope_json: serde_json::to_string(&event).map_err(Error::custom)?,
        pending: true,
        schema_version: SCHEMA_VERSION,
    };
    shipments(db)
        .insert_one(&shipment)
        .session(&mut *session)
        .await
        .map_err(stock_admission::retry_first_write)?;
    Ok((shipment, true))
}

/// A serial-numbered article ships one number per unit; any other article ships none.
fn serials_match(serial_numbered: bool, quantity: i32, serials: &[String]) -> Result<()> {
    let rule = match (serial_numbered, serials.len()) {
        (false, 0) => return Ok(()),
        (false, _) => "This article has no serial numbers",
        (true, given) if usize::try_from(quantity).is_ok_and(|units| units == given) => {
            return Ok(());
        }
        (true, _) => "Enter one serial number per unit",
    };
    Err(reject(Rejected::SerialNumbers(rule)))
}

/// Records the delivery of each numbered unit. A unit built here has its file already and keeps
/// what was written down; a number shipped before refuses the shipment.
async fn claim_serial_numbers(
    session: &mut ClientSession,
    db: &Database,
    delivery: instances::Delivery<'_>,
    line: &ShippedQuantity,
    picks: &[Pick],
) -> Result<()> {
    let rows = db.collection::<Document>(SERIAL_NUMBERS);
    let scope = delivery.command.scope;
    for shipped in delivery.records(line, picks)? {
        let serial = shipped.names().1.to_owned();
        let key = serial_key(scope, delivery.sku, &serial);
        let known = rows
            .find_one(doc! {"_id": &key})
            .session(&mut *session)
            .await?;
        let Some(known) = known else {
            building::link(
                session,
                db,
                scope,
                &shipped.instance_id,
                (&[], &shipped.components),
            )
            .await
            .map_err(taken_part)?;
            let row = bson::to_document(&shipped).map_err(Error::custom)?;
            match rows.insert_one(row).session(&mut *session).await {
                Ok(_) => continue,
                Err(error) if duplicate(&error) => {
                    return Err(reject(Rejected::SerialShipped(serial)));
                }
                Err(error) => return Err(error),
            }
        };
        if known.contains_key("shipmentId") {
            return Err(reject(Rejected::SerialShipped(serial)));
        }
        if known.contains_key("installedIn") {
            return Err(reject(Rejected::SerialNumbers(
                "This unit is built into another one; take it out there first",
            )));
        }
        if !shipped.components.is_empty() {
            return Err(reject(Rejected::SerialNumbers(
                "This unit was built here; write its parts down in its product file",
            )));
        }
        let unit: instances::Instance = bson::from_document(known)?;
        let parts = changes::current_in(session, db, scope, &unit.instance_id, unit.components)
            .await?
            .parts;
        let mut set = bson::to_document(&shipped).map_err(Error::custom)?;
        for kept in ["_id", "instanceId"] {
            set.remove(kept);
        }
        if unit.article_version.is_some() {
            set.remove("articleVersion");
        }
        set.insert("components", bson::to_bson(&parts).map_err(Error::custom)?);
        // A tool that is sold is none any more.
        rows.update_one(
            doc! {"_id": key},
            doc! {"$set": set, "$unset": {"tool": ""}},
        )
        .session(&mut *session)
        .await?;
    }
    Ok(())
}

fn taken_part(error: Error) -> Error {
    if error.get_custom::<building::Refused>().is_some() {
        reject(Rejected::SerialNumbers(
            "A numbered part is built into another unit; take it out there first",
        ))
    } else {
        error
    }
}

pub(crate) fn serial_key(scope: nabs_identity::Scope, sku: &str, serial: &str) -> Document {
    let mut key = preview::scoped(scope.tenant, scope.organization);
    key.insert("sku", sku);
    key.insert("serialNumber", serial);
    key
}

fn duplicate(error: &Error) -> bool {
    use mongodb::error::{ErrorKind, WriteFailure};
    !error.contains_label("TransientTransactionError")
        && match &*error.kind {
            ErrorKind::Command(error) => error.code == 11000,
            ErrorKind::Write(WriteFailure::WriteError(error)) => error.code == 11000,
            _ => false,
        }
}

/// The recorded shipments of one order, oldest first.
async fn of_order(
    db: &Database,
    scope: nabs_identity::Scope,
    order_id: Uuid,
) -> Result<Vec<Shipment>> {
    shipments(db)
        .find(doc! {
            "_id.tenantId": scope.tenant.to_string(),
            "_id.organizationId": scope.organization.to_string(),
            "salesOrderId": order_id.to_string(),
        })
        .sort(doc! {"shippedAt": 1})
        .limit(MAX_SHIPMENTS)
        .await?
        .try_collect()
        .await
}

/// The pieces shipped for the order.
pub(crate) async fn taken(
    db: &Database,
    scope: nabs_identity::Scope,
    order_id: Uuid,
) -> Result<Vec<Taken>> {
    Ok(of_order(db, scope, order_id)
        .await?
        .into_iter()
        .flat_map(|shipment| {
            let at = shipment.shipped_at;
            shipment.lines.into_iter().map(move |line| Taken {
                sku: line.sku,
                unit: pieces_unit(),
                steps: i64::from(line.quantity),
                at,
            })
        })
        .collect())
}

/// The oldest shipment with an unpublished event, of any tenant.
async fn next_event(db: &Database) -> Result<Option<Shipment>> {
    shipments(db)
        .find_one(doc! {"pending": true})
        .sort(doc! {"shippedAt": 1})
        .await
}

async fn mark_sent(db: &Database, shipment: &Shipment) -> Result<()> {
    shipments(db)
        .update_one(
            doc! {
                "_id": bson::to_bson(&shipment.key).map_err(Error::custom)?,
                "messageId": shipment.message_id.to_string(),
                "pending": true,
            },
            doc! {"$set": {"pending": false, "publishedAt": DateTime::now()}},
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(requested: i32, reserved: i32, shipped: Option<i32>) -> Document {
        let mut row = doc! {
            "_id": {"tenantId": "t", "organizationId": "o", "orderId": Uuid::from_u128(1).to_string(),
                    "lineId": Uuid::from_u128(2).to_string()},
            "stock": {"tenantId": "t", "catalogSku": "NM-1000", "productRevision": "A"},
            "requested": requested, "reserved": reserved, "outstanding": requested - reserved,
            "schemaVersion": 1, "sourceEventId": "x",
        };
        if let Some(shipped) = shipped {
            row.insert("shipped", shipped);
        }
        row
    }

    #[test]
    fn a_line_ordered_what_is_still_to_ship_plus_what_shipped() {
        let line = OpenLine::of(&row(3, 2, Some(2))).unwrap();
        assert_eq!(
            (
                line.requested,
                line.reserved,
                line.outstanding,
                line.shipped
            ),
            (3, 2, 1, 2)
        );
        assert_eq!(line.ordered(), 5);
        assert_eq!(line.sku, "NM-1000");
        assert_eq!(line.product_revision.as_deref(), Some("A"));
        assert_eq!(OpenLine::of(&row(4, 4, None)).unwrap().ordered(), 4);
        // Fully shipped: nothing is left to ship.
        assert_eq!(OpenLine::of(&row(0, 0, Some(4))).unwrap().ordered(), 4);
        let mut broken = row(3, 2, None);
        broken.insert("outstanding", 2);
        assert!(OpenLine::of(&broken).is_none());
        let mut negative = row(3, 2, None);
        negative.insert("shipped", -1);
        assert!(OpenLine::of(&negative).is_none());
    }

    #[test]
    fn shipments_are_stored_in_their_own_shape() {
        let shipment = Shipment {
            key: ShipmentKey {
                tenant_id: Uuid::from_u128(1),
                organization_id: Uuid::from_u128(2),
                shipment_id: Uuid::from_u128(3),
            },
            sales_order_id: Uuid::from_u128(4),
            delivery_note_number: "DN-00000001".into(),
            actor_id: Uuid::from_u128(5),
            actor_name: Some("Sam Example".into()),
            request: vec![ShippedQuantity {
                line_id: Uuid::from_u128(6),
                quantity: 2,
                serial_numbers: vec!["SN-1".into(), "SN-2".into()],
                version_ids: vec![],
                components: vec![],
                location_id: None,
            }],
            lines: vec![ShipmentLine {
                versions: vec![],
                line_id: Uuid::from_u128(6),
                sku: "NM-1000".into(),
                product_revision: Some("A".into()),
                quantity: 2,
                shipped_total: 3,
                ordered: 5,
                serials: Serial::all(&["SN-1".into(), "SN-2".into()]),
            }],
            parcels: vec![],
            shipped_at: DateTime::from_millis(0),
            message_id: Uuid::from_u128(7),
            envelope_json: "{}".into(),
            pending: true,
            schema_version: SCHEMA_VERSION,
        };
        let stored = bson::to_document(&shipment).unwrap();
        assert_eq!(
            stored.get_document("_id").unwrap().get_str("shipmentId"),
            Ok(Uuid::from_u128(3).to_string().as_str())
        );
        assert_eq!(
            stored.get_str("salesOrderId"),
            Ok(Uuid::from_u128(4).to_string().as_str())
        );
        assert_eq!(
            bson::from_document::<Shipment>(stored.clone()).unwrap(),
            shipment
        );
        let view = serde_json::to_value(http::ShipmentView::of(&shipment).unwrap()).unwrap();
        assert_eq!(view["shipped_by"], Uuid::from_u128(5).to_string());
        assert_eq!(view["shipped_by_name"], "Sam Example");
        assert_eq!(
            view["lines"][0]["serials"],
            serde_json::json!([{"serial_number": "SN-1"}, {"serial_number": "SN-2"}])
        );
        // Shipments recorded before names and serial numbers were stored read as before.
        let mut old = stored;
        old.remove("actorName").unwrap();
        for (field, key) in [("request", "serialNumbers"), ("lines", "serials")] {
            for line in old.get_array_mut(field).unwrap() {
                line.as_document_mut().unwrap().remove(key).unwrap();
            }
        }
        let old = bson::from_document::<Shipment>(old).unwrap();
        let view = serde_json::to_value(http::ShipmentView::of(&old).unwrap()).unwrap();
        assert!(view.get("shipped_by_name").is_none());
        assert!(view["lines"][0].get("serials").is_none());
    }

    #[test]
    fn serial_numbers_go_one_per_unit_with_serial_numbered_articles_only() {
        let serials = |n: usize| (1..=n).map(|i| format!("SN-{i}")).collect::<Vec<_>>();
        assert!(serials_match(true, 2, &serials(2)).is_ok());
        assert!(serials_match(false, 2, &[]).is_ok());
        for (numbered, given) in [(true, 1), (true, 3), (true, 0), (false, 2)] {
            let error = serials_match(numbered, 2, &serials(given)).unwrap_err();
            assert!(matches!(
                error.get_custom::<Rejected>(),
                Some(Rejected::SerialNumbers(_))
            ));
        }
        assert_eq!(
            serial_number("  M-2026-001 ").as_deref(),
            Some("M-2026-001")
        );
        for bad in ["", "   ", "A\nB", &"x".repeat(65)] {
            assert_eq!(serial_number(bad), None, "{bad:?}");
        }
    }
}
