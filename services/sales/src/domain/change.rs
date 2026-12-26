//! Changing or cancelling an order before anything ships. A change names the complete new
//! line set: kept lines by ID with a new quantity (price and discount stay; a catalog price
//! moves to the article's matching quantity break), new lines by
//! article like a quotation line. Lines not named are removed. The document discount stays and
//! the totals are computed again. Once something shipped, only the open rest can be cancelled:
//! a line shrinks down to what shipped, never below.
use super::{
    Cancellation, DeliveryPlace, Draft, HOURS, Line, LineInput, MAX_LINES, Product, Shipment,
    Status,
    offer::{self, OfferError},
    parse_date,
    shipment::{ServiceDone, shipped},
    valid_delivery_date, valid_line_quantity,
};
use nabs_values::{Decimal, FormattedText, Quantity, UnitPrice};
use serde::{Deserialize, Serialize};
use time::Date;
use uuid::Uuid;

/// Sales rule: a cancellation reason has 1 to 500 characters.
const MAX_REASON: usize = 500;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChangeOrder {
    pub command_id: Uuid,
    pub expected_revision: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<ChangeLine>>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChangeLine {
    /// A line of the order to keep; omitted for a new line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sku: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_revision: Option<String>,
    pub quantity: Quantity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_price: Option<UnitPrice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discount_percent: Option<Decimal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<FormattedText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Corrects what an order says without touching what is delivered: the customer's order number,
/// where the goods go, the prices of lines no valid invoice bills and the hours of services not
/// done yet. Also after shipping.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AmendOrder {
    pub command_id: Uuid,
    pub expected_revision: u32,
    /// Empty removes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_address: Option<DeliveryPlace>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prices: Vec<LinePrice>,
    /// The hours to be billed of services sold by the hour, such as the ones worked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hours: Vec<LineHours>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LineHours {
    pub id: Uuid,
    pub quantity: Quantity,
}

/// A line's price and discount after the correction; without `discount_percent` it has none.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LinePrice {
    pub id: Uuid,
    pub unit_price: UnitPrice,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discount_percent: Option<Decimal>,
}

/// A customer's order number fits in one line of a letter.
const MAX_REFERENCE: usize = 60;

pub(crate) fn valid_reference(reference: &str) -> bool {
    super::valid_title(reference) && reference.chars().count() <= MAX_REFERENCE
}

impl AmendOrder {
    pub(crate) fn well_formed(&self) -> bool {
        !self.command_id.is_nil()
            && self.expected_revision > 0
            && (self.customer_reference.is_some()
                || self.delivery_address.is_some()
                || !self.prices.is_empty()
                || !self.hours.is_empty())
            && self.hours.len() <= MAX_LINES
            && self.hours.iter().enumerate().all(|(index, own)| {
                !own.id.is_nil() && self.hours[..index].iter().all(|other| other.id != own.id)
            })
            && self.prices.len() <= MAX_LINES
            && self.prices.iter().enumerate().all(|(index, price)| {
                !price.id.is_nil()
                    && self.prices[..index]
                        .iter()
                        .all(|other| other.id != price.id)
            })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CancelOrder {
    pub command_id: Uuid,
    pub expected_revision: u32,
    pub reason: String,
}

/// Cancels the open rest of a confirmed order: the named lines shrink to `quantity`, or every
/// line to what shipped when no line is named.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReduceOrder {
    pub command_id: Uuid,
    pub expected_revision: u32,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<ReducedLine>>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReducedLine {
    pub id: Uuid,
    /// The line's new ordered quantity: at least what shipped, less than before.
    pub quantity: Quantity,
}

/// Who recorded a step: the verified actor ID and the display name its token gave, if any.
pub(crate) struct Actor {
    pub id: String,
    pub name: Option<String>,
}

/// One cancelled open rest, as the order keeps it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct Reduction {
    pub reason: String,
    pub reduced_at: String,
    pub reduced_by: String,
    /// The actor's display name from the token at the time, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduced_by_name: Option<String>,
    pub revision: u32,
    pub lines: Vec<ReducedQuantity>,
}

/// A line's ordered quantity before and after; `to` 0 removes a line nothing shipped of.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct ReducedQuantity {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    /// The line's SKU and name at the reduction; absent on reductions recorded before they
    /// were kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sku: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub from: Quantity,
    pub to: Quantity,
}

/// Why the order cannot take a change.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Rejected {
    /// The order is cancelled.
    State,
    /// The new lines or delivery date break a Sales rule.
    Invalid,
}

impl ChangeLine {
    fn well_formed(&self) -> bool {
        match self.id {
            Some(id) => {
                !id.is_nil()
                    && self.sku.is_none()
                    && self.product_revision.is_none()
                    && self.unit_price.is_none()
                    && self.discount_percent.is_none()
                    && self.text.is_none()
                    && self.title.is_none()
            }
            None => self.sku.is_some() || self.title.is_some(),
        }
    }

    fn new_line(&self) -> Option<LineInput> {
        if self.id.is_some() {
            return None;
        }
        Some(LineInput {
            sku: self.sku.clone().unwrap_or_default(),
            title: self.title.clone(),
            product_revision: self.product_revision.clone(),
            quantity: self.quantity.clone(),
            unit_price: self.unit_price.clone(),
            discount_percent: self.discount_percent,
            text: self.text.clone(),
        })
    }
}

impl ChangeOrder {
    /// The command shape (400 when not). Business rules are checked against the order.
    pub(crate) fn well_formed(&self) -> bool {
        !self.command_id.is_nil()
            && self.expected_revision > 0
            && (self.delivery_date.is_some() || self.lines.is_some())
            && self
                .delivery_date
                .as_deref()
                .is_none_or(|date| parse_date(date).is_some())
            && self
                .lines
                .as_ref()
                .is_none_or(|lines| lines.iter().all(ChangeLine::well_formed))
    }

    /// The new lines, in order, to price from the catalog.
    pub(crate) fn new_lines(&self) -> Vec<LineInput> {
        self.lines
            .iter()
            .flatten()
            .filter_map(ChangeLine::new_line)
            .collect()
    }
}

/// Prices new lines like quotation lines. Every input must satisfy the quotation line rules.
pub(crate) fn price_new_lines(
    inputs: &[LineInput],
    products: &[super::Product],
    gross: bool,
) -> Result<Vec<Line>, OfferError> {
    inputs
        .iter()
        .map(|input| {
            if !input.is_valid() {
                return Err(OfferError::Line);
            }
            Line::quoted(Uuid::new_v4(), input, products, gross)
        })
        .collect()
}

impl CancelOrder {
    pub(crate) fn well_formed(&self) -> bool {
        let reason = self.reason.trim();
        !self.command_id.is_nil()
            && self.expected_revision > 0
            && reason == self.reason
            && (1..=MAX_REASON).contains(&reason.chars().count())
            && !reason.chars().any(char::is_control)
    }
}

fn valid_reason(reason: &str) -> bool {
    let trimmed = reason.trim();
    trimmed == reason
        && (1..=MAX_REASON).contains(&trimmed.chars().count())
        && !trimmed.chars().any(char::is_control)
}

impl ReduceOrder {
    pub(crate) fn well_formed(&self) -> bool {
        !self.command_id.is_nil()
            && self.expected_revision > 0
            && valid_reason(&self.reason)
            && self.lines.as_ref().is_none_or(|lines| {
                (1..=MAX_LINES).contains(&lines.len())
                    && lines.iter().enumerate().all(|(index, line)| {
                        !line.id.is_nil() && lines[..index].iter().all(|other| other.id != line.id)
                    })
            })
    }
}

impl Draft {
    /// The confirmed order after cancelling the open rest named by `reduce`, given what
    /// `shipments` shipped of each line. Lines nothing shipped of and reduced to zero are
    /// removed; an order left without lines is a cancellation instead (rejected).
    pub(crate) fn reduced(
        &self,
        reduce: &ReduceOrder,
        shipments: &[Shipment],
        services_done: &[ServiceDone],
        actor: Actor,
        at: String,
    ) -> Result<Self, Rejected> {
        if self.status != Status::Confirmed {
            return Err(Rejected::State);
        }
        let zero = Decimal::new(0, 0).map_err(|_| Rejected::Invalid)?;
        // What the customer already got: shipped goods, or a whole service line marked done.
        let wanted = |line: &Line| -> Result<Option<Quantity>, Rejected> {
            let done = if line.is_service() {
                if services_done.iter().any(|done| done.line_id == line.id) {
                    line.quantity().value
                } else {
                    zero
                }
            } else {
                shipped(shipments, line.id).unwrap_or(zero)
            };
            let target = match &reduce.lines {
                None => Quantity::new(done, line.quantity().unit.clone()),
                Some(lines) => match lines.iter().find(|wanted| wanted.id == line.id) {
                    None => return Ok(None),
                    Some(wanted) => wanted.quantity.clone(),
                },
            };
            if target.unit != line.quantity().unit
                || target.value < done
                || target.value.is_negative()
                || target.value > line.quantity().value
            {
                return Err(Rejected::Invalid);
            }
            Ok((target.value < line.quantity().value).then_some(target))
        };
        if let Some(lines) = &reduce.lines
            && lines
                .iter()
                .any(|wanted| self.offer.lines().iter().all(|line| line.id != wanted.id))
        {
            return Err(Rejected::Invalid);
        }
        let mut kept = Vec::with_capacity(self.offer.lines().len());
        let mut reduced = Vec::new();
        for line in self.offer.lines() {
            match wanted(line)? {
                None => kept.push(line.clone()),
                Some(target) => {
                    reduced.push(ReducedQuantity {
                        line_id: line.id,
                        sku: line.article().map(str::to_owned),
                        name: Some(line.name().to_owned()),
                        from: line.quantity().clone(),
                        to: target.clone(),
                    });
                    if !target.value.is_zero() {
                        kept.push(line.with_quantity(target).map_err(|_| Rejected::Invalid)?);
                    }
                }
            }
        }
        if reduced.is_empty() || kept.is_empty() {
            return Err(Rejected::Invalid);
        }
        let mut order = self.clone();
        order.offer = self.offer.with_lines(kept).map_err(|_| Rejected::Invalid)?;
        order.revision = self.revision.checked_add(1).ok_or(Rejected::Invalid)?;
        order.updated_at = Some(at.clone());
        order.reductions.push(Reduction {
            reason: reduce.reason.clone(),
            reduced_at: at,
            reduced_by: actor.id,
            reduced_by_name: actor.name,
            revision: order.revision,
            lines: reduced,
        });
        Ok(order)
    }

    /// The order after `amend`; `billed` tells the lines a valid invoice bills.
    pub(crate) fn amended(
        &self,
        amend: &AmendOrder,
        billed: impl Fn(Uuid) -> bool,
        at: String,
    ) -> Result<Self, Rejected> {
        if self.status == Status::Cancelled {
            return Err(Rejected::State);
        }
        if self.internal && !amend.prices.is_empty() {
            return Err(Rejected::Invalid);
        }
        let mut order = self.clone();
        if let Some(reference) = &amend.customer_reference {
            if !reference.is_empty() && !valid_reference(reference) {
                return Err(Rejected::Invalid);
            }
            order.customer_reference = Some(reference.clone()).filter(|text| !text.is_empty());
        }
        if !(amend.prices.is_empty() && amend.hours.is_empty()) {
            let mut lines = self.offer.lines().to_vec();
            for price in &amend.prices {
                let line = lines
                    .iter_mut()
                    .find(|line| line.id == price.id)
                    .ok_or(Rejected::Invalid)?;
                if billed(price.id)
                    || !offer::valid_price(&price.unit_price)
                    || price.unit_price.per.unit != line.quantity().unit
                    || !offer::valid_percent(price.discount_percent.as_ref())
                {
                    return Err(Rejected::Invalid);
                }
                *line = line
                    .repriced(price.unit_price.clone(), price.discount_percent)
                    .map_err(|_| Rejected::Invalid)?;
            }
            for own in &amend.hours {
                let line = lines
                    .iter_mut()
                    .find(|line| line.id == own.id)
                    .ok_or(Rejected::Invalid)?;
                if billed(own.id)
                    || line.quantity().unit.as_str() != HOURS
                    || own.quantity.unit != line.quantity().unit
                    || !valid_line_quantity(&own.quantity)
                {
                    return Err(Rejected::Invalid);
                }
                *line = line
                    .with_quantity(own.quantity.clone())
                    .map_err(|_| Rejected::Invalid)?;
            }
            order.offer = self
                .offer
                .with_lines(lines)
                .map_err(|_| Rejected::Invalid)?;
        }
        if let Some(place) = &amend.delivery_address {
            if !place.valid() {
                return Err(Rejected::Invalid);
            }
            order.offer = order.offer.delivered_to(place.clone());
        }
        order.revision = self.revision.checked_add(1).ok_or(Rejected::Invalid)?;
        order.updated_at = Some(at);
        Ok(order)
    }

    /// The order after `change`. `priced` holds the change's new lines, priced, in order.
    #[cfg(test)]
    pub(crate) fn changed(
        &self,
        change: &ChangeOrder,
        priced: &[Line],
        today: Date,
        at: String,
    ) -> Result<Self, Rejected> {
        self.changed_at(change, priced, &[], today, at)
    }

    /// The order after `change`. `priced` holds the change's new lines, priced, in order;
    /// `current` the articles of kept lines as the catalog sells them now, so a kept line whose
    /// quantity changes takes the matching quantity break.
    pub(crate) fn changed_at(
        &self,
        change: &ChangeOrder,
        priced: &[Line],
        current: &[Product],
        today: Date,
        at: String,
    ) -> Result<Self, Rejected> {
        if !matches!(self.status, Status::Draft | Status::Confirmed) {
            return Err(Rejected::State);
        }
        let mut order = self.clone();
        if let Some(date) = &change.delivery_date {
            if !valid_delivery_date(date, today) {
                return Err(Rejected::Invalid);
            }
            order.delivery_date = Some(date.clone());
        }
        if let Some(lines) = &change.lines {
            if self.internal {
                return Err(Rejected::Invalid);
            }
            order.offer = self
                .offer
                .with_lines(self.lines_after(lines, priced, current)?)
                .map_err(|_| Rejected::Invalid)?;
        }
        order.revision = self.revision.checked_add(1).ok_or(Rejected::Invalid)?;
        order.updated_at = Some(at);
        Ok(order)
    }

    fn lines_after(
        &self,
        wanted: &[ChangeLine],
        priced: &[Line],
        current: &[Product],
    ) -> Result<Vec<Line>, Rejected> {
        if !(1..=MAX_LINES).contains(&wanted.len()) {
            return Err(Rejected::Invalid);
        }
        let mut new_lines = priced.iter();
        let mut kept: Vec<Uuid> = Vec::new();
        let mut lines = Vec::with_capacity(wanted.len());
        for line in wanted {
            if !valid_line_quantity(&line.quantity) {
                return Err(Rejected::Invalid);
            }
            let next = match line.id {
                Some(id) => {
                    if kept.contains(&id) {
                        return Err(Rejected::Invalid);
                    }
                    kept.push(id);
                    let saved = self
                        .offer
                        .lines()
                        .iter()
                        .find(|saved| saved.id == id)
                        .ok_or(Rejected::Invalid)?;
                    let product = current
                        .iter()
                        .find(|product| product.is(saved.sku(), saved.product_revision()));
                    saved
                        .requantified(line.quantity.clone(), product)
                        .map_err(|_| Rejected::Invalid)?
                }
                None => new_lines.next().cloned().ok_or(Rejected::Invalid)?,
            };
            lines.push(next);
        }
        if new_lines.next().is_some() {
            return Err(Rejected::Invalid);
        }
        Ok(lines)
    }

    /// The order after `cancel`. A cancelled order takes no further command.
    pub(crate) fn cancel(
        &self,
        cancel: &CancelOrder,
        actor: Actor,
        at: String,
    ) -> Result<Self, Rejected> {
        if !matches!(self.status, Status::Draft | Status::Confirmed) {
            return Err(Rejected::State);
        }
        self.clone()
            .cancelled(Cancellation {
                reason: cancel.reason.clone(),
                cancelled_at: at,
                cancelled_by: actor.id,
                cancelled_by_name: actor.name,
            })
            .ok_or(Rejected::Invalid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Customer, Offer, OfferInput, Product, QuotationSource};
    use serde_json::json;

    fn actor() -> Actor {
        Actor {
            id: "actor".into(),
            name: None,
        }
    }

    fn date(text: &str) -> Date {
        parse_date(text).unwrap()
    }

    fn product(sku: &str, price: &str) -> Product {
        Product::revision_of(sku.into(), "A".into(), format!("Synthetic {sku}"), price).unwrap()
    }

    fn order() -> Draft {
        let customer: Customer = serde_json::from_value(json!({
            "id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10", "revision": 1, "code": "CUS-SYNTH",
            "name": "Synthetic Customer",
            "profile": {
                "contact": "Synthetic Buyer",
                "address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "delivery_address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "payment_days": 30, "currency": "EUR", "language": "de",
            },
        }))
        .unwrap();
        let input: OfferInput = serde_json::from_value(json!({
            "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "lines": [
                {"sku": "NM-1000", "product_revision": "A", "quantity": {"value": "2", "unit": "EA"}},
                {"sku": "NM-2000", "product_revision": "A", "quantity": {"value": "3", "unit": "EA"},
                 "discount_percent": "12.5"},
            ],
            "discount_percent": "5",
        }))
        .unwrap();
        let products = [product("NM-1000", "2490.00"), product("NM-2000", "890.00")];
        let offer = Offer::new(&input, customer, &products).unwrap();
        let source = QuotationSource {
            id: Uuid::from_u128(1),
            quotation_number: "SQ-00000001".into(),
            accepted_revision: 3,
        };
        Draft::from_quotation(
            Uuid::from_u128(2),
            &offer,
            "2026-12-14T09:00:00Z".into(),
            source,
            Some("2027-01-15".into()),
        )
    }

    /// A service at 95 EUR an hour.
    fn hours(value: &str) -> Line {
        let hourly: UnitPrice = serde_json::from_value(
            json!({"amount": "95", "currency": "EUR", "per": {"value": "1", "unit": "H"}}),
        )
        .unwrap();
        let service = Product::article(
            "SRV-1000".into(),
            "Commissioning".into(),
            Some(hourly),
            true,
        );
        Line::priced(service, Quantity::parse(value, "H").unwrap()).unwrap()
    }

    fn change(value: serde_json::Value) -> ChangeOrder {
        serde_json::from_value(value).unwrap()
    }

    const TODAY: &str = "2026-12-14";

    fn reduce(value: serde_json::Value) -> ReduceOrder {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn the_open_rest_shrinks_to_what_shipped_and_never_below() {
        let order = order().confirmed("2026-12-14T10:00:00Z".into(), Uuid::from_u128(4));
        let (machines, parts) = (order.offer.lines()[0].id, order.offer.lines()[1].id);
        // One of two machines shipped; nothing of the three parts.
        let shipments = [crate::domain::shipment::tests::shipment(
            1,
            "DN-00000001",
            &[(machines, "1", "1")],
        )];
        let rest = reduce(
            json!({"command_id": Uuid::from_u128(5), "expected_revision": 2,
                                 "reason": "The customer no longer wants the rest"}),
        );
        assert!(rest.well_formed());
        let reduced = order
            .reduced(
                &rest,
                &shipments,
                &[],
                actor(),
                "2026-12-16T09:00:00Z".into(),
            )
            .unwrap();
        assert_eq!(reduced.revision(), 3);
        // The parts line shipped nothing and goes; the machine line keeps what shipped.
        let lines = reduced.offer.lines();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].id, machines);
        assert_eq!(lines[0].quantity().to_string(), "1 EA");
        let view = serde_json::to_value(reduced.clone().into_view()).unwrap();
        assert_eq!(view["subtotal"]["amount"], "2490.00");
        assert_eq!(
            view["reductions"][0]["reason"],
            "The customer no longer wants the rest"
        );
        assert_eq!(
            view["reductions"][0]["lines"],
            json!([
                {"line_id": machines, "sku": "NM-1000", "name": "Synthetic NM-1000",
                 "from": {"value": "2", "unit": "EA"}, "to": {"value": "1", "unit": "EA"}},
                {"line_id": parts, "sku": "NM-2000", "name": "Synthetic NM-2000",
                 "from": {"value": "3", "unit": "EA"}, "to": {"value": "0", "unit": "EA"}},
            ])
        );
        assert_eq!(reduced.fact().lines.len(), 1);
        // Reductions kept before the line's SKU and name were recorded still read.
        let old: ReducedQuantity = serde_json::from_value(json!({"line_id": parts,
            "from": {"value": "3", "unit": "EA"}, "to": {"value": "0", "unit": "EA"}}))
        .unwrap();
        assert_eq!((old.sku, old.name), (None, None));
        // Nothing open any more: nothing to cancel.
        assert_eq!(
            reduced
                .reduced(&rest, &shipments, &[], actor(), "later".into())
                .err(),
            Some(Rejected::Invalid)
        );

        // One named line, down to a quantity; not below what shipped, not above the order.
        let named = |quantity: &str| {
            reduce(
                json!({"command_id": Uuid::from_u128(6), "expected_revision": 2,
                          "reason": "Fewer machines",
                          "lines": [{"id": machines, "quantity": {"value": quantity, "unit": "EA"}}]}),
            )
        };
        let one = order
            .reduced(&named("1"), &shipments, &[], actor(), "t".into())
            .unwrap();
        assert_eq!(one.offer.lines().len(), 2);
        for wrong in ["0", "3"] {
            assert_eq!(
                order
                    .reduced(&named(wrong), &shipments, &[], actor(), "t".into())
                    .err(),
                Some(Rejected::Invalid),
                "{wrong}"
            );
        }
        // Nothing shipped at all: cancelling every line is a cancellation, not this command.
        assert_eq!(
            order.reduced(&rest, &[], &[], actor(), "t".into()).err(),
            Some(Rejected::Invalid)
        );
        // Drafts are changed instead.
        assert_eq!(order_draft_reduced(&rest), Some(Rejected::State));
        for invalid in [
            json!({"command_id": Uuid::from_u128(5), "expected_revision": 2, "reason": " "}),
            json!({"command_id": Uuid::from_u128(5), "expected_revision": 2, "reason": "x",
                   "lines": []}),
            json!({"command_id": Uuid::from_u128(5), "expected_revision": 2, "reason": "x",
                   "lines": [{"id": machines, "quantity": {"value": "1", "unit": "EA"}},
                             {"id": machines, "quantity": {"value": "1", "unit": "EA"}}]}),
        ] {
            assert!(!reduce(invalid.clone()).well_formed(), "{invalid}");
        }
    }

    #[test]
    fn a_service_line_marked_done_stays_and_an_open_one_goes_with_the_rest() {
        let order = order().confirmed("2026-12-14T10:00:00Z".into(), Uuid::from_u128(4));
        let mut lines = order.offer.lines().to_vec();
        lines.push(hours("2.5"));
        lines.push(hours("4"));
        let mut order = order;
        order.offer = order.offer.with_lines(lines).unwrap();
        let ids: Vec<Uuid> = order.offer.lines().iter().map(|line| line.id).collect();
        let shipments = [crate::domain::shipment::tests::shipment(
            1,
            "DN-00000001",
            &[(ids[0], "1", "1")],
        )];
        let done = [ServiceDone {
            line_id: ids[2],
            done_at: "2026-12-15T12:00:00Z".into(),
            done_by: Uuid::from_u128(7),
            done_by_name: None,
        }];
        let rest = reduce(
            json!({"command_id": Uuid::from_u128(5), "expected_revision": 2,
                                 "reason": "The customer no longer wants the rest"}),
        );
        let reduced = order
            .reduced(&rest, &shipments, &done, actor(), "t".into())
            .unwrap();
        let kept: Vec<(Uuid, String)> = reduced
            .offer
            .lines()
            .iter()
            .map(|line| (line.id, line.quantity().to_string()))
            .collect();
        assert_eq!(kept, [(ids[0], "1 EA".into()), (ids[2], "2.5 H".into())]);
        // A service marked done cannot be reduced below its hours.
        let named = reduce(
            json!({"command_id": Uuid::from_u128(6), "expected_revision": 2,
                                  "reason": "Fewer hours",
                                  "lines": [{"id": ids[2], "quantity": {"value": "1", "unit": "H"}}]}),
        );
        assert_eq!(
            order
                .reduced(&named, &shipments, &done, actor(), "t".into())
                .err(),
            Some(Rejected::Invalid)
        );
    }

    #[test]
    fn a_service_by_the_hour_is_billed_with_the_hours_worked_and_nothing_else_is() {
        let order = order();
        let mut lines = order.offer.lines().to_vec();
        lines.push(hours("8"));
        let mut order = order;
        order.offer = order.offer.with_lines(lines).unwrap();
        let last = order.offer.lines().last().unwrap().clone();
        let goods = order.offer.lines()[0].id;
        let amend = |id: Uuid, value: &str, unit: &str| -> AmendOrder {
            serde_json::from_value(json!({
                "command_id": Uuid::from_u128(5), "expected_revision": 2,
                "hours": [{"id": id, "quantity": {"value": value, "unit": unit}}],
            }))
            .unwrap()
        };
        let input = amend(last.id, "13.25", "H");
        assert!(input.well_formed());
        let worked = order.amended(&input, |_| false, "t".into()).unwrap();
        let line = worked.offer.lines().last().unwrap();
        assert_eq!(line.quantity().to_string(), "13.25 H");
        assert_eq!(line.id, last.id);
        assert!(
            worked.offer.total_amount().minor_units() > order.offer.total_amount().minor_units()
        );
        assert!(order.amended(&input, |_| true, "t".into()).is_err());
        for (id, value, unit) in [
            (goods, "13", "H"),
            (goods, "13", "EA"),
            (last.id, "0", "H"),
            (last.id, "2", "LS"),
        ] {
            let input = amend(id, value, unit);
            assert!(order.amended(&input, |_| false, "t".into()).is_err());
        }
        order.internal = true;
        let input = change(
            json!({"command_id": Uuid::from_u128(5), "expected_revision": 2,
                                  "lines": [{"id": last.id, "quantity": {"value": "8", "unit": "H"}}]}),
        );
        assert!(
            order
                .changed(&input, &[], parse_date("2026-12-01").unwrap(), "t".into())
                .is_err()
        );
    }

    fn order_draft_reduced(command: &ReduceOrder) -> Option<Rejected> {
        order()
            .reduced(command, &[], &[], actor(), "t".into())
            .err()
    }

    #[test]
    fn changes_quantities_removes_and_adds_lines_and_totals_again() {
        let order = order();
        let view = serde_json::to_value(order.clone().into_view()).unwrap();
        assert_eq!(view["subtotal"]["amount"], "7316.25");
        assert_eq!(view["discount"]["amount"]["amount"], "365.81");
        assert_eq!(view["delivery_date"], "2027-01-15");
        assert!(view.get("line").is_none(), "no single-line alias");
        let kept = order.offer.lines()[0].id;
        let command = change(json!({
            "command_id": Uuid::from_u128(3), "expected_revision": 1,
            "delivery_date": "2027-02-01",
            "lines": [
                {"id": kept, "quantity": {"value": "4", "unit": "EA"}},
                {"sku": "NM-2000", "product_revision": "A", "quantity": {"value": "1", "unit": "EA"},
                 "discount_percent": "50"},
            ],
        }));
        assert!(command.well_formed());
        let priced =
            price_new_lines(&command.new_lines(), &[product("NM-2000", "890.00")], false).unwrap();
        let changed = order
            .changed(
                &command,
                &priced,
                date(TODAY),
                "2026-12-15T09:00:00Z".into(),
            )
            .unwrap();
        let view = serde_json::to_value(changed.clone().into_view()).unwrap();
        assert_eq!(changed.revision(), 2);
        assert_eq!(view["status"], "draft");
        assert_eq!(view["delivery_date"], "2027-02-01");
        assert_eq!(view["updated_at"], "2026-12-15T09:00:00Z");
        let nets: Vec<_> = view["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line["net"]["amount"].as_str().unwrap())
            .collect();
        // 4 × 2490 = 9960.00; 1 × 890 × 0.5 = 445.00.
        assert_eq!(nets, ["9960.00", "445.00"]);
        assert_eq!(view["lines"][0]["id"], kept.to_string());
        assert_eq!(view["subtotal"]["amount"], "10405.00");
        // 10405.00 × 5 % = 520.25; the document discount stays.
        assert_eq!(view["discount"]["amount"]["amount"], "520.25");
        assert_eq!(view["total"]["amount"], "9884.75");
        let fact = changed.fact();
        assert_eq!(fact.lines.len(), 2);
        assert_eq!(fact.delivery_date.as_deref(), Some("2027-02-01"));
    }

    #[test]
    fn rejects_changes_outside_the_sales_rules() {
        let order = order();
        let kept = order.offer.lines()[0].id;
        let line = |id: Uuid, quantity: &str| json!({"id": id, "quantity": {"value": quantity, "unit": "EA"}});
        let at = || "2026-12-15T09:00:00Z".to_owned();
        for (lines, priced) in [
            (json!([]), 0),
            (json!([line(Uuid::from_u128(99), "1")]), 0),
            (json!([line(kept, "1"), line(kept, "2")]), 0),
            (json!([line(kept, "1000001")]), 0),
            (json!([line(kept, "1")]), 1),
        ] {
            let command = change(json!({
                "command_id": Uuid::from_u128(3), "expected_revision": 1, "lines": lines,
            }));
            let extra = vec![order.offer.lines()[1].clone(); priced];
            assert_eq!(
                order.changed(&command, &extra, date(TODAY), at()).err(),
                Some(Rejected::Invalid),
                "{lines}"
            );
        }
        let past = change(json!({
            "command_id": Uuid::from_u128(3), "expected_revision": 1, "delivery_date": "2026-12-13",
        }));
        assert_eq!(
            order.changed(&past, &[], date(TODAY), at()).err(),
            Some(Rejected::Invalid)
        );
        let today = change(json!({
            "command_id": Uuid::from_u128(3), "expected_revision": 1, "delivery_date": TODAY,
        }));
        assert!(order.changed(&today, &[], date(TODAY), at()).is_ok());

        for malformed in [
            json!({"command_id": Uuid::nil(), "expected_revision": 1, "delivery_date": TODAY}),
            json!({"command_id": Uuid::from_u128(3), "expected_revision": 0, "delivery_date": TODAY}),
            json!({"command_id": Uuid::from_u128(3), "expected_revision": 1}),
            json!({"command_id": Uuid::from_u128(3), "expected_revision": 1, "delivery_date": "2027-02-30"}),
            json!({"command_id": Uuid::from_u128(3), "expected_revision": 1, "delivery_date": "15.01.2027"}),
            json!({"command_id": Uuid::from_u128(3), "expected_revision": 1,
                   "lines": [{"id": kept, "sku": "NM-1000", "quantity": {"value": "1", "unit": "EA"}}]}),
            json!({"command_id": Uuid::from_u128(3), "expected_revision": 1,
                   "lines": [{"product_revision": "A", "quantity": {"value": "1", "unit": "EA"}}]}),
        ] {
            assert!(!change(malformed.clone()).well_formed(), "{malformed}");
        }
        // A new line of a Master Data article names no product revision.
        assert!(
            change(
                json!({"command_id": Uuid::from_u128(3), "expected_revision": 1,
                          "lines": [{"sku": "MCH-1001", "quantity": {"value": "1", "unit": "EA"}}]})
            )
            .well_formed()
        );
        assert!(
            serde_json::from_value::<ChangeOrder>(json!({
                "command_id": Uuid::from_u128(3), "expected_revision": 1, "delivery_date": TODAY,
                "status": "confirmed",
            }))
            .is_err()
        );
        let unknown: [LineInput; 1] = [serde_json::from_value(json!({
            "sku": "NM-9999", "product_revision": "A", "quantity": {"value": "1", "unit": "EA"},
        }))
        .unwrap()];
        assert!(price_new_lines(&unknown, &[product("NM-2000", "1.00")], false).is_err());
    }

    #[test]
    fn cancels_once_with_a_reason() {
        let order = order().confirmed("2026-12-14T10:00:00Z".into(), Uuid::from_u128(5));
        assert_eq!(order.revision(), 2);
        let cancel: CancelOrder = serde_json::from_value(json!({
            "command_id": Uuid::from_u128(4), "expected_revision": 2,
            "reason": "Customer withdrew the order",
        }))
        .unwrap();
        assert!(cancel.well_formed());
        let cancelled = order
            .cancel(&cancel, actor(), "2026-12-15T09:00:00Z".into())
            .unwrap();
        let view = serde_json::to_value(cancelled.clone().into_view()).unwrap();
        assert_eq!(view["status"], "cancelled");
        assert_eq!(view["revision"], 3);
        assert_eq!(
            view["cancellation"]["reason"],
            "Customer withdrew the order"
        );
        assert_eq!(view["confirmed_at"], "2026-12-14T10:00:00Z");
        assert_eq!(
            cancelled.cancel(&cancel, actor(), "later".into()).err(),
            Some(Rejected::State)
        );
        let any = change(json!({
            "command_id": Uuid::from_u128(3), "expected_revision": 3, "delivery_date": TODAY,
        }));
        assert_eq!(
            cancelled
                .changed(&any, &[], date(TODAY), "later".into())
                .err(),
            Some(Rejected::State)
        );
        for reason in ["", " padded", "line\nbreak", &"x".repeat(501)] {
            let invalid = CancelOrder {
                reason: reason.into(),
                ..cancel.clone()
            };
            assert!(!invalid.well_formed(), "{reason:?}");
        }
    }

    #[test]
    fn a_correction_reprices_unbilled_lines_and_names_the_place_of_delivery() {
        let customer: Customer = serde_json::from_value(json!({
            "id": Uuid::new_v4(), "revision": 1, "code": "K-1", "name": "Example GmbH",
            "profile": {
                "address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "delivery_address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "payment_days": 30, "currency": "EUR", "language": "de"
            }
        }))
        .unwrap();
        let price = |amount: &str| -> UnitPrice {
            serde_json::from_value(json!({
                "amount": amount, "currency": "EUR", "per": {"value": "1", "unit": "EA"}
            }))
            .unwrap()
        };
        let line = |amount| {
            Line::new(
                Uuid::new_v4(),
                "NM-1".into(),
                None,
                "Motor".into(),
                Quantity::parse("2", "EA").unwrap(),
                price(amount),
                None,
            )
            .unwrap()
        };
        let lines = vec![line("10"), line("20")];
        let offer = Offer::total(customer, lines, None, false).unwrap();
        let order =
            Draft::new(Uuid::new_v4(), &offer, String::new()).confirmed(String::new(), Uuid::nil());
        let lines = order.offer().lines();
        let (open, billed) = (lines[0].id, lines[1].id);
        let amend = |id: Uuid, amount: &str| AmendOrder {
            command_id: Uuid::new_v4(),
            expected_revision: 2,
            customer_reference: Some("4500012345".into()),
            delivery_address: serde_json::from_value(json!({
                "name": "Halle 3", "street": "Hafen 7", "postal_code": "20457",
                "city": "Hamburg", "country": "DE"
            }))
            .unwrap(),
            prices: vec![LinePrice {
                id,
                unit_price: price(amount),
                discount_percent: None,
            }],
            hours: Vec::new(),
        };
        let after = |amend: &AmendOrder| order.amended(amend, |id| id == billed, String::new());
        let input = amend(open, "12.5");
        assert!(input.well_formed());
        let changed = after(&input).ok().unwrap();
        assert_eq!(changed.revision(), 3);
        assert_eq!(changed.offer().total_amount().minor_units(), 6_500);
        assert!(changed.offer().lines()[0].manual_price());
        assert_eq!(changed.customer_reference(), Some("4500012345"));
        let place = changed.offer().customer();
        assert_eq!(place.delivery_name.as_deref(), Some("Halle 3"));
        assert_eq!(place.profile.delivery_address.city, "Hamburg");
        assert_eq!(place.profile.address.city, "Berlin");
        assert!(after(&amend(billed, "1")).is_err(), "billed already");
        assert!(after(&amend(Uuid::new_v4(), "1")).is_err());
        let mut nothing = amend(open, "1");
        nothing.prices.clear();
        nothing.delivery_address = None;
        nothing.customer_reference = Some(String::new());
        assert_eq!(after(&nothing).ok().unwrap().customer_reference(), None);
        nothing.customer_reference = None;
        assert!(!nothing.well_formed());
    }

    #[test]
    fn matches_the_published_change_example() {
        let example: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../contracts/examples/sales/order-change-v1.json"
        ))
        .unwrap();
        let products = [
            product("NM-1000", "2490.00"),
            product("NM-2000", "890.00"),
            product("NM-1100", "640.00"),
        ];
        let input: OfferInput = serde_json::from_value(json!({
            "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "lines": [
                {"sku": "NM-1000", "product_revision": "A", "quantity": {"value": "10", "unit": "EA"}},
                {"sku": "NM-2000", "product_revision": "A", "quantity": {"value": "2", "unit": "EA"},
                 "discount_percent": "10"},
            ],
            "discount_percent": "2",
        }))
        .unwrap();
        let mut quoted = order();
        quoted.offer = Offer::new(&input, quoted.offer.customer().clone(), &products).unwrap();
        let order_id: Uuid = "acf27f04-dfdf-445b-b38d-55514cc9c433".parse().unwrap();
        let ids: [Uuid; 3] = [
            "5b83b773-f8b2-42e0-b995-64d565c0ae2d".parse().unwrap(),
            "0f5b2c1e-6d3a-4e8b-9a71-3c2d4e5f6a7b".parse().unwrap(),
            "1a6c3d2f-7e4b-4f9c-8b82-4d3e5f6a7b8c".parse().unwrap(),
        ];
        let mut confirmed = Draft::from_quotation(
            order_id,
            &quoted.offer,
            "2026-12-14T08:30:00Z".into(),
            QuotationSource {
                id: "9e8d7c6b-5a49-4382-a716-b5c4d3e2f1a0".parse().unwrap(),
                quotation_number: "SQ-00000042".into(),
                accepted_revision: 3,
            },
            Some("2027-01-15".into()),
        );
        for (line, id) in confirmed.offer.lines_mut().iter_mut().zip(ids) {
            line.id = id;
        }
        let confirmed = confirmed.confirmed(
            "2026-12-14T09:00:00Z".into(),
            "6c1d2e3f-4a5b-4c6d-8e7f-90a1b2c3d4e5".parse().unwrap(),
        );
        let change: ChangeOrder = serde_json::from_value(example["change"].clone()).unwrap();
        assert!(change.well_formed());
        let priced: Vec<Line> = change
            .new_lines()
            .iter()
            .map(|input| Line::quoted(ids[2], input, &products, false).unwrap())
            .collect();
        let changed = confirmed
            .changed(&change, &priced, date(TODAY), "2026-12-15T10:30:00Z".into())
            .unwrap();
        let cancel: CancelOrder = serde_json::from_value(example["cancel"].clone()).unwrap();
        assert!(cancel.well_formed());
        let cancelled = changed
            .cancel(
                &cancel,
                Actor {
                    id: "142a290f-4bbc-438e-aefe-e3697a8bcd16".into(),
                    name: Some("Alex Example".into()),
                },
                "2026-12-16T08:15:00Z".into(),
            )
            .unwrap();
        let actual = json!({
            "confirmed": confirmed.clone().into_view(),
            "change": change,
            "changed": changed.clone().into_view(),
            "cancel": cancel,
            "cancelled": cancelled.into_view(),
        });
        assert_eq!(
            actual,
            example,
            "{}",
            serde_json::to_string_pretty(&actual).unwrap()
        );
        // The order events carry the same lines.
        let events: serde_json::Value = json!([confirmed.fact(), changed.fact(),]);
        for (index, name) in [(0, "confirmed-v2"), (1, "changed-v1")] {
            let wire: serde_json::Value = serde_json::from_str(match name {
                "confirmed-v2" => include_str!(
                    "../../../../contracts/examples/nats/sales-order-confirmed-v2.json"
                ),
                _ => {
                    include_str!("../../../../contracts/examples/nats/sales-order-changed-v1.json")
                }
            })
            .unwrap();
            let mut payload = wire["payload"].clone();
            payload["customerId"] = example["confirmed"]["customer"]["id"].clone();
            assert_eq!(payload, events[index], "{name}");
        }
    }
}
