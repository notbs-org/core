//! What left the warehouse for an order. Inventory books shipments out of reserved stock and
//! reports each one; Sales keeps them on the order to show shipped and open quantities and to
//! print the delivery note.
use super::{Draft, Line, Status, valid_pieces};
use nabs_values::{Decimal, Quantity};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One line of a shipment: this shipment's quantity and the line's running total.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct ShippedLine {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    pub sku: String,
    pub product_revision: Option<String>,
    pub quantity: Quantity,
    pub shipped_total: Quantity,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub serials: Vec<Serial>,
}

/// One shipped unit by its serial number.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct Serial {
    pub serial_number: String,
}

/// A shipment as Inventory recorded it, with its delivery note number.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct Shipment {
    #[serde(with = "uuid::serde::hyphenated")]
    pub shipment_id: Uuid,
    pub delivery_note_number: String,
    pub shipped_at: String,
    pub lines: Vec<ShippedLine>,
}

impl Shipment {
    /// Whole EA within the Sales line rule, and never more in this shipment than in total.
    pub(crate) fn valid(&self) -> bool {
        (1..=super::MAX_LINES).contains(&self.lines.len())
            && self.lines.iter().all(|line| {
                valid_pieces(&line.quantity)
                    && valid_pieces(&line.shipped_total)
                    && line.quantity.value <= line.shipped_total.value
                    && line
                        .serials
                        .iter()
                        .map(|serial| &serial.serial_number)
                        .all(|serial| {
                            (1..=64).contains(&serial.chars().count())
                                && serial.trim() == serial
                                && !serial.chars().any(char::is_control)
                        })
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ShipmentStatus {
    NotShipped,
    PartlyShipped,
    Shipped,
}

/// Ordered, shipped and still open quantity of one order line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct LineFulfillment {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    pub ordered: Quantity,
    pub shipped: Quantity,
    pub open: Quantity,
}

/// A service line someone marked done.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct ServiceDone {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    pub done_at: String,
    #[serde(with = "uuid::serde::hyphenated")]
    pub done_by: Uuid,
    /// The actor's display name from the token at the time, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_by_name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ServiceStatus {
    Open,
    Done,
}

/// A service line of the order: open until someone marks it done. It has no delivery note.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ServiceFulfillment {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    pub ordered: Quantity,
    pub status: ServiceStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_at: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "uuid::serde::hyphenated::option"
    )]
    pub done_by: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_by_name: Option<String>,
}

/// The shipping state of a confirmed order: its goods lines and shipments, and whether its
/// service lines are done.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Fulfillment {
    pub status: ShipmentStatus,
    pub lines: Vec<LineFulfillment>,
    pub shipments: Vec<Shipment>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<ServiceFulfillment>,
}

/// The highest running total the shipments report for a line, if any shipped.
pub(crate) fn shipped(shipments: &[Shipment], line_id: Uuid) -> Option<Decimal> {
    shipments
        .iter()
        .flat_map(|shipment| &shipment.lines)
        .filter(|line| line.line_id == line_id)
        .map(|line| line.shipped_total.value)
        .max()
}

fn line_fulfillment(line: &Line, shipments: &[Shipment]) -> Option<LineFulfillment> {
    let ordered = line.quantity().clone();
    let done = shipped(shipments, line.id).unwrap_or(Decimal::new(0, 0).ok()?);
    let open = ordered
        .value
        .checked_sub(&done)
        .ok()
        .filter(|open| !open.is_negative())
        .unwrap_or(Decimal::new(0, 0).ok()?);
    Some(LineFulfillment {
        line_id: line.id,
        shipped: Quantity::new(done, ordered.unit.clone()),
        open: Quantity::new(open, ordered.unit.clone()),
        ordered,
    })
}

/// Per goods line of the order: ordered, shipped and open after `shipments`.
fn lines(order: &Draft, shipments: &[Shipment]) -> Option<Vec<LineFulfillment>> {
    order
        .offer()
        .lines()
        .iter()
        .filter(|line| !line.is_service())
        .map(|line| line_fulfillment(line, shipments))
        .collect()
}

/// Per service line of the order: open or done.
fn services(order: &Draft, done: &[ServiceDone]) -> Vec<ServiceFulfillment> {
    order
        .offer()
        .lines()
        .iter()
        .filter(|line| line.is_service())
        .map(|line| {
            let done = done.iter().find(|done| done.line_id == line.id);
            ServiceFulfillment {
                line_id: line.id,
                ordered: line.quantity().clone(),
                status: if done.is_some() {
                    ServiceStatus::Done
                } else {
                    ServiceStatus::Open
                },
                done_at: done.map(|done| done.done_at.clone()),
                done_by: done.map(|done| done.done_by),
                done_by_name: done.and_then(|done| done.done_by_name.clone()),
            }
        })
        .collect()
}

/// An order of services only has nothing to ship: it counts as shipped once all are done.
fn status(lines: &[LineFulfillment], services: &[ServiceFulfillment]) -> ShipmentStatus {
    if lines.is_empty() {
        let done = services
            .iter()
            .all(|service| service.status == ServiceStatus::Done);
        if done {
            ShipmentStatus::Shipped
        } else {
            ShipmentStatus::NotShipped
        }
    } else if lines.iter().all(|line| line.shipped.value.is_zero()) {
        ShipmentStatus::NotShipped
    } else if lines.iter().all(|line| line.open.value.is_zero()) {
        ShipmentStatus::Shipped
    } else {
        ShipmentStatus::PartlyShipped
    }
}

/// The shipping state of a confirmed or cancelled order; drafts have none.
pub(crate) fn fulfillment(
    order: &Draft,
    shipments: &[Shipment],
    done: &[ServiceDone],
) -> Option<Fulfillment> {
    if order.status() == Status::Draft {
        return None;
    }
    let lines = lines(order, shipments)?;
    let services = services(order, done);
    Some(Fulfillment {
        status: status(&lines, &services),
        lines,
        shipments: shipments.to_vec(),
        services,
    })
}

/// One printed line of a delivery note.
pub(crate) struct NoteLine {
    pub name: String,
    pub sku: String,
    pub product_revision: Option<String>,
    pub ordered: Option<Quantity>,
    pub delivered: Quantity,
    pub delivered_total: Quantity,
    pub open: Option<Quantity>,
    pub serial_numbers: Vec<String>,
}

/// The delivery note of the shipment at `index`, as the order stood after it.
pub(crate) struct DeliveryNote<'a> {
    pub order_number: &'a str,
    pub order: &'a Draft,
    pub shipment: &'a Shipment,
    pub lines: Vec<NoteLine>,
    /// Every order line is shipped in full with this shipment.
    pub complete: bool,
}

pub(crate) fn delivery_note<'a>(
    order_number: &'a str,
    order: &'a Draft,
    shipments: &'a [Shipment],
    index: usize,
) -> Option<DeliveryNote<'a>> {
    let shipment = shipments.get(index)?;
    let until = &shipments[..=index];
    let after = lines(order, until)?;
    let lines = shipment
        .lines
        .iter()
        .map(|shipped| {
            let line = order
                .offer()
                .lines()
                .iter()
                .find(|line| line.id == shipped.line_id);
            let state = after.iter().find(|line| line.line_id == shipped.line_id);
            NoteLine {
                name: line.map_or_else(|| shipped.sku.clone(), |line| line.name().to_owned()),
                sku: shipped.sku.clone(),
                product_revision: shipped.product_revision.clone(),
                ordered: state.map(|state| state.ordered.clone()),
                delivered: shipped.quantity.clone(),
                delivered_total: shipped.shipped_total.clone(),
                open: state.map(|state| state.open.clone()),
                serial_numbers: shipped
                    .serials
                    .iter()
                    .map(|serial| serial.serial_number.clone())
                    .collect(),
            }
        })
        .collect();
    Some(DeliveryNote {
        order_number,
        order,
        shipment,
        lines,
        complete: status(&after, &[]) == ShipmentStatus::Shipped,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn each(value: &str) -> Quantity {
        Quantity::parse(value, "EA").unwrap()
    }

    pub(crate) fn shipment(id: u128, number: &str, lines: &[(Uuid, &str, &str)]) -> Shipment {
        Shipment {
            shipment_id: Uuid::from_u128(id),
            delivery_note_number: number.into(),
            shipped_at: "2026-12-16T09:00:00Z".into(),
            lines: lines
                .iter()
                .map(|(line_id, quantity, total)| ShippedLine {
                    line_id: *line_id,
                    sku: "NM-1000".into(),
                    product_revision: Some("A".into()),
                    quantity: each(quantity),
                    shipped_total: each(total),
                    serials: Vec::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn a_shipment_ships_whole_each_and_never_more_than_its_total() {
        let line = Uuid::from_u128(1);
        assert!(shipment(1, "DN-00000001", &[(line, "2", "3")]).valid());
        assert!(!shipment(1, "DN-00000001", &[(line, "3", "2")]).valid());
        assert!(!shipment(1, "DN-00000001", &[]).valid());
        let mut half = shipment(1, "DN-00000001", &[(line, "1", "1")]);
        half.lines[0].quantity = Quantity::parse("0.5", "EA").unwrap();
        assert!(!half.valid());
    }
}
