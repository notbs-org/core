//! A commercial offer: its customer, 1 to [`MAX_LINES`] priced lines, optional discounts and one
//! currency. Quotations and orders share it; an order is a copy of the accepted offer.
//!
//! Discounts are exact percentages with at most two fractional digits. A line net is
//! `quantity × unit_price / per × (1 − discount / 100)`, rounded once, half-up (commercial
//! rounding, [`Rounding::COMMERCIAL`]), to the currency's minor digits. The document discount
//! amount is `subtotal × discount / 100`, rounded once, half-up; `total = subtotal − discount`.
//! Saved offers keep their amounts; they are never recalculated on read.
//!
//! An offer is net, or its prices include VAT (`prices_include_vat`, frozen when the document is
//! created). Then every price, line amount, discount and total is gross, by the same arithmetic,
//! and `net_total` is the total without VAT for figures that must be net.
use super::{
    Customer, FLAT_RATE, HOURS, Line, Product, Prospect, invoice::standard_vat, sales_values,
    valid_line_quantity, valid_product_revision, valid_sku, valid_title, vat,
};
use nabs_values::{
    Currency, Decimal, FormattedText, Money, Quantity, Rounding, UnitPrice, ValueError, line_net,
    percent_of,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Sales rule: a quotation has at most 50 lines.
pub(crate) const MAX_LINES: usize = 50;
/// Percentages carry at most two fractional digits.
const PERCENT_SCALE: u8 = 2;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OfferInput {
    /// Absent while a quotation is estimated before its customer is settled.
    #[serde(
        default,
        with = "uuid::serde::hyphenated::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub customer_id: Option<Uuid>,
    pub lines: Vec<LineInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discount_percent: Option<Decimal>,
    /// The delivery date the customer asked for, `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_date: Option<String>,
    /// What the quotation is about, printed under its number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LineInput {
    /// Omitted for a free line: a service of the project with a title and its own price.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sku: String,
    /// Replaces the article's name on this line; required for a free line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The Manufacturing product revision. Omitted for a Master Data article, which is priced
    /// from its Master Data sales price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_revision: Option<String>,
    pub quantity: Quantity,
    /// Overrides the catalog sales price for this line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_price: Option<UnitPrice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discount_percent: Option<Decimal>,
    /// What the line covers, printed under the article name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<FormattedText>,
}

pub(super) fn valid_percent(percent: Option<&Decimal>) -> bool {
    percent.is_none_or(|percent| {
        !percent.is_negative()
            && percent.scale() <= PERCENT_SCALE
            && Decimal::new(100, 0).is_ok_and(|hundred| *percent <= hundred)
    })
}

/// Sales prices are EUR per a positive whole number of EA, H or LS (the price basis, e.g. per
/// 100 EA) and never negative.
pub(super) fn valid_price(price: &UnitPrice) -> bool {
    !price.amount.is_negative()
        && price.per.value.scale() == 0
        && sales_values().is_ok_and(|values| values.check_price(price).is_ok())
}

/// A subject prints in one line of the letter.
pub(crate) fn valid_subject(subject: &str) -> bool {
    valid_title(subject) && subject.chars().count() <= 80
}

impl OfferInput {
    pub(crate) fn is_valid(&self) -> bool {
        self.customer_id.is_none_or(|id| !id.is_nil())
            // A draft may start empty, to be filled from its calculation.
            && self.lines.len() <= MAX_LINES
            && self.subject.as_deref().is_none_or(valid_subject)
            && valid_percent(self.discount_percent.as_ref())
            && self.lines.iter().all(LineInput::is_valid)
    }
}

impl LineInput {
    pub(super) fn is_valid(&self) -> bool {
        (if self.sku.is_empty() {
            // Nothing says what a free line is but its title, and nobody else prices it.
            self.title.is_some()
                && self.product_revision.is_none()
                && self.unit_price.is_some()
                && [HOURS, FLAT_RATE].contains(&self.quantity.unit.as_str())
        } else {
            valid_sku(&self.sku)
        }) && self.title.as_deref().is_none_or(valid_title)
            && self
                .product_revision
                .as_deref()
                .is_none_or(valid_product_revision)
            && valid_line_quantity(&self.quantity)
            && self.unit_price.as_ref().is_none_or(valid_price)
            && valid_percent(self.discount_percent.as_ref())
    }
}

/// `price × (1 − percent / 100)` written as an exact price on a larger basis, so that
/// [`line_net`] rounds the discounted line once.
pub(super) fn discounted(price: &UnitPrice, percent: &Decimal) -> Result<UnitPrice, ValueError> {
    let hundred = 100 * 10i128.pow(u32::from(percent.scale()));
    let remaining = hundred - percent.units();
    let amount = price
        .amount
        .units()
        .checked_mul(remaining)
        .ok_or(ValueError::Overflow)?;
    let per = price
        .per
        .value
        .units()
        .checked_mul(hundred)
        .ok_or(ValueError::Overflow)?;
    UnitPrice::new(
        Decimal::new(amount, price.amount.scale())?,
        price.currency,
        Quantity::new(
            Decimal::new(per, price.per.value.scale())?,
            price.per.unit.clone(),
        ),
    )
}

/// The line net: `quantity × price / per × (1 − percent / 100)`, rounded once, half-up.
pub(super) fn net(
    quantity: &Quantity,
    price: &UnitPrice,
    percent: Option<&Decimal>,
) -> Result<Money, ValueError> {
    match percent {
        Some(percent) => line_net(quantity, &discounted(price, percent)?, Rounding::COMMERCIAL),
        None => line_net(quantity, price, Rounding::COMMERCIAL),
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Discount {
    percent: Decimal,
    amount: Money,
}

/// Who an offer is for. An order always has its customer with an address; a quotation has one
/// at the latest when it is issued.
pub(crate) trait Buyer: Clone {
    fn open(&self) -> bool {
        false
    }
}

impl Buyer for Customer {}

impl Buyer for Option<Prospect> {
    fn open(&self) -> bool {
        self.is_none()
    }
}

/// The offer of a quotation, whose customer may still be open.
pub(crate) type QuotedOffer = Offer<Option<Prospect>>;

/// Its customer, 1 to [`MAX_LINES`] priced lines in one currency, the sum of the line nets,
/// an optional document discount and the total.
#[derive(Clone, Deserialize, Serialize)]
#[serde(try_from = "StoredOffer<C>")]
pub(crate) struct Offer<C: Buyer = Customer> {
    #[serde(skip_serializing_if = "Buyer::open")]
    customer: C,
    lines: Vec<Line>,
    currency: Currency,
    subtotal: Money,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discount: Option<Discount>,
    total: Money,
    /// The delivery date the customer asked for in the quotation; an order keeps its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_date: Option<String>,
    /// What the quotation is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subject: Option<String>,
    /// The prices, line amounts, discount and totals include VAT.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    prices_include_vat: bool,
    /// The total without VAT, at the articles' VAT rates when it was priced; only for an offer
    /// whose prices include VAT.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    net_total: Option<Money>,
}

/// What MongoDB holds, checked before it becomes an [`Offer`].
#[derive(Deserialize)]
struct StoredOffer<C> {
    customer: C,
    lines: Vec<Line>,
    currency: Currency,
    subtotal: Money,
    #[serde(default)]
    discount: Option<Discount>,
    total: Money,
    #[serde(default)]
    delivery_date: Option<String>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    prices_include_vat: bool,
    #[serde(default)]
    net_total: Option<Money>,
}

impl<C: Buyer> TryFrom<StoredOffer<C>> for Offer<C> {
    type Error = ValueError;

    fn try_from(saved: StoredOffer<C>) -> Result<Self, ValueError> {
        if saved.currency != Currency::EUR {
            return Err(ValueError::Syntax("currency"));
        }
        Ok(Self {
            customer: saved.customer,
            lines: saved.lines,
            currency: saved.currency,
            subtotal: saved.subtotal,
            discount: saved.discount,
            total: saved.total,
            delivery_date: saved.delivery_date,
            subject: saved.subject,
            prices_include_vat: saved.prices_include_vat,
            net_total: saved.net_total,
        })
    }
}

/// Why an offer cannot be priced.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OfferError {
    /// A line names an article that the catalog does not offer.
    UnknownArticle { sku: String },
    /// The article has no sales price and the line names none.
    NoPrice { sku: String },
    /// The line counts the article in a unit it is not sold in, or prices it in another one.
    Unit { sku: String },
    /// The article is counted in `unit`, not in pieces: no stock could be reserved for a line.
    Measured { sku: String, unit: String },
    /// The article's sales price is net and the document's prices include VAT, or the reverse:
    /// the company switched after the document was created.
    PriceBasis { sku: String },
    /// A new line of an order breaks a Sales line rule.
    Line,
    /// A value is outside what Sales can represent.
    Value(ValueError),
}

impl From<ValueError> for OfferError {
    fn from(error: ValueError) -> Self {
        Self::Value(error)
    }
}

impl QuotedOffer {
    /// The input that writes this offer again, line by line at its own price.
    pub(crate) fn reworded(&self, lines: Vec<LineInput>) -> OfferInput {
        OfferInput {
            customer_id: self.customer.as_ref().map(Prospect::id),
            lines,
            discount_percent: self.discount.as_ref().map(|discount| discount.percent),
            delivery_date: self.delivery_date.clone(),
            subject: self.subject.clone(),
        }
    }

    /// The same offer for this customer.
    pub(crate) fn addressed_to(self, customer: Prospect) -> Self {
        Self {
            customer: Some(customer),
            ..self
        }
    }

    /// The same offer about this subject.
    pub(crate) fn about(self, subject: String) -> Self {
        Self {
            subject: Some(subject),
            ..self
        }
    }

    /// The offer as it can be printed or ordered; `None` while the customer or
    /// the address is missing.
    pub(crate) fn sold(&self) -> Option<Offer> {
        Some(Offer {
            customer: self.customer.as_ref()?.sold()?,
            lines: self.lines.clone(),
            currency: self.currency,
            subtotal: self.subtotal,
            discount: self.discount.clone(),
            total: self.total,
            delivery_date: self.delivery_date.clone(),
            subject: self.subject.clone(),
            prices_include_vat: self.prices_include_vat,
            net_total: self.net_total,
        })
    }

    pub(crate) fn customer(&self) -> Option<&Prospect> {
        self.customer.as_ref()
    }
}

impl Offer {
    pub(crate) fn customer(&self) -> &Customer {
        &self.customer
    }

    /// The same offer, delivered to another place.
    pub(super) fn delivered_to(self, place: super::DeliveryPlace) -> Self {
        Self {
            customer: self.customer.delivered_to(place),
            ..self
        }
    }

    /// A single catalog-priced line without discounts.
    #[cfg(test)]
    pub(crate) fn single(customer: Customer, line: Line) -> Result<Self, ValueError> {
        Self::total(customer, vec![line], None, false)
    }
}

impl<C: Buyer> Offer<C> {
    /// An offer with net prices.
    pub(crate) fn new(
        input: &OfferInput,
        customer: C,
        products: &[Product],
    ) -> Result<Self, OfferError> {
        Self::priced(input, customer, products, false)
    }

    /// Prices every line from the catalog snapshot unless the line overrides the price; with
    /// `gross` all prices include VAT.
    pub(crate) fn priced(
        input: &OfferInput,
        customer: C,
        products: &[Product],
        gross: bool,
    ) -> Result<Self, OfferError> {
        let lines = input
            .lines
            .iter()
            .map(|line| Line::quoted(Uuid::new_v4(), line, products, gross))
            .collect::<Result<Vec<_>, OfferError>>()?;
        Ok(Self {
            delivery_date: input.delivery_date.clone(),
            subject: input.subject.clone(),
            ..Self::total(customer, lines, input.discount_percent, gross)?
        })
    }

    /// Gives the lines these IDs, in order, so a line can be followed from version to version.
    pub(crate) fn with_line_ids(mut self, ids: impl IntoIterator<Item = Uuid>) -> Self {
        for (line, id) in self.lines.iter_mut().zip(ids) {
            line.id = id;
        }
        self
    }

    pub(super) fn total(
        customer: C,
        lines: Vec<Line>,
        percent: Option<Decimal>,
        gross: bool,
    ) -> Result<Self, ValueError> {
        let currency = Currency::EUR;
        let subtotal = Money::sum(currency, lines.iter().map(|line| &line.net))?;
        let discount = percent
            .map(|percent| {
                percent_of(&subtotal, &percent, Rounding::COMMERCIAL)
                    .map(|amount| Discount { percent, amount })
            })
            .transpose()?;
        let total = match &discount {
            Some(discount) => Money::from_minor(
                subtotal.minor_units() - discount.amount.minor_units(),
                currency,
            )?,
            None => subtotal,
        };
        let net_total = if gross {
            let standard = standard_vat().ok_or(ValueError::Overflow)?;
            let amounts: Vec<_> = lines
                .iter()
                .map(|line| {
                    let percent = line.vat_percent.unwrap_or(standard);
                    (percent, line.net.minor_units())
                })
                .collect();
            let net = vat::net_total(&amounts, subtotal.minor_units(), total.minor_units());
            Some(net.ok_or(ValueError::Overflow)?)
        } else {
            None
        };
        Ok(Self {
            customer,
            lines,
            currency,
            subtotal,
            discount,
            total,
            delivery_date: None,
            subject: None,
            prices_include_vat: gross,
            net_total,
        })
    }

    /// The same offer with other lines, totalled again with the same document discount.
    pub(super) fn with_lines(&self, lines: Vec<Line>) -> Result<Self, ValueError> {
        Ok(Self {
            delivery_date: self.delivery_date.clone(),
            subject: self.subject.clone(),
            ..Self::total(
                self.customer.clone(),
                lines,
                self.discount.as_ref().map(|discount| discount.percent),
                self.prices_include_vat,
            )?
        })
    }

    /// A copy with new line IDs, for the order made from an accepted quotation.
    pub(crate) fn copy_for_order(&self) -> Self {
        let mut copy = self.clone();
        copy.delivery_date = None;
        for line in &mut copy.lines {
            line.id = Uuid::new_v4();
        }
        copy
    }

    /// Leaves the line texts out: pages of many documents stay small, a single read has them.
    pub(crate) fn drop_texts(&mut self) {
        self.lines.iter_mut().for_each(Line::drop_text);
    }

    /// The delivery date the customer asked for in the quotation, `YYYY-MM-DD`.
    pub(crate) fn delivery_date(&self) -> Option<&str> {
        self.delivery_date.as_deref()
    }

    pub(crate) fn subject(&self) -> Option<&str> {
        self.subject.as_deref()
    }

    pub(crate) fn lines(&self) -> &[Line] {
        &self.lines
    }

    #[cfg(test)]
    pub(super) fn lines_mut(&mut self) -> &mut [Line] {
        &mut self.lines
    }

    pub(crate) fn subtotal(&self) -> &Money {
        &self.subtotal
    }

    pub(crate) fn discount(&self) -> Option<(&Decimal, &Money)> {
        self.discount
            .as_ref()
            .map(|discount| (&discount.percent, &discount.amount))
    }

    /// What the customer reads as the total: net, or with VAT when the prices include it.
    pub(crate) fn total_amount(&self) -> &Money {
        &self.total
    }

    /// The total without VAT, for figures.
    pub(crate) fn net_total(&self) -> &Money {
        self.net_total.as_ref().unwrap_or(&self.total)
    }

    pub(crate) fn prices_include_vat(&self) -> bool {
        self.prices_include_vat
    }
}

impl Line {
    /// A quotation line: catalog price unless overridden, optional line discount.
    pub(super) fn quoted(
        id: Uuid,
        input: &LineInput,
        products: &[Product],
        gross: bool,
    ) -> Result<Self, OfferError> {
        if input.sku.is_empty() {
            let (Some(title), Some(price)) = (&input.title, &input.unit_price) else {
                return Err(OfferError::Line);
            };
            let mut line = Self::new(
                id,
                String::new(),
                None,
                title.clone(),
                input.quantity.clone(),
                price.clone(),
                input.discount_percent,
            )?;
            line.manual_price = true;
            line.own_title = true;
            line.vat_percent = standard_vat().filter(|_| gross);
            line.text.clone_from(&input.text);
            return Ok(line);
        }
        let product = products
            .iter()
            .find(|product| product.is(&input.sku, input.product_revision.as_deref()))
            .ok_or_else(|| OfferError::UnknownArticle {
                sku: input.sku.clone(),
            })?;
        if let Some(unit) = &product.measured_in {
            return Err(OfferError::Measured {
                sku: input.sku.clone(),
                unit: unit.clone(),
            });
        }
        if input.unit_price.is_none() && product.other_basis(gross) {
            return Err(OfferError::PriceBasis {
                sku: input.sku.clone(),
            });
        }
        let (price, from) = match &input.unit_price {
            Some(price) => (price.clone(), None),
            None => product
                .price_for(&input.quantity)
                .ok_or_else(|| OfferError::NoPrice {
                    sku: input.sku.clone(),
                })?,
        };
        if !product.sold_in(input.quantity.unit.as_str()) || price.per.unit != input.quantity.unit {
            return Err(OfferError::Unit {
                sku: input.sku.clone(),
            });
        }
        let mut line = Self::new(
            id,
            input.sku.clone(),
            input.product_revision.clone(),
            input.title.as_ref().unwrap_or(&product.name).clone(),
            input.quantity.clone(),
            price,
            input.discount_percent,
        )?;
        line.article_version.clone_from(&product.article_version);
        line.price_break_from = from;
        line.manual_price = input.unit_price.is_some();
        line.own_title = input.title.is_some();
        line.vat_percent = product.vat_percent.or_else(standard_vat).filter(|_| gross);
        line.text.clone_from(&input.text);
        Ok(line)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{PriceBreak, each};
    use super::*;
    use serde_json::json;

    fn product(sku: &str, price: &str) -> Product {
        Product::revision_of(sku.into(), "A".into(), format!("Synthetic {sku}"), price).unwrap()
    }

    #[test]
    fn an_article_counted_in_metres_is_not_sold_by_the_piece() {
        let mut cable = Product::article("CABLE-10".into(), "Cable".into(), None, false);
        let mut line = input(
            json!({"lines": [{"sku": "CABLE-10", "quantity": each("1").unwrap(),
            "unit_price": {"amount": "2", "currency": "EUR", "per": each("1").unwrap()}}]}),
        );
        let line = line.lines.remove(0);
        let quoted = |product: &Product| {
            Line::quoted(Uuid::new_v4(), &line, std::slice::from_ref(product), false).map(drop)
        };
        assert_eq!(quoted(&cable), Ok(()));
        cable.measured_in = Some("M".into());
        assert_eq!(
            quoted(&cable),
            Err(OfferError::Measured {
                sku: "CABLE-10".into(),
                unit: "M".into()
            })
        );
    }

    fn customer() -> Customer {
        serde_json::from_value(json!({
            "id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "revision": 1,
            "code": "CUS-SYNTH",
            "name": "Synthetic Customer",
            "profile": {
                "contact": "Synthetic Buyer",
                "address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "delivery_address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "payment_days": 30,
                "currency": "EUR",
                "language": "de",
            },
        }))
        .unwrap()
    }

    fn input(value: serde_json::Value) -> OfferInput {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn prices_several_lines_with_exact_discounts() {
        let offer = input(json!({
            "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "lines": [
                {"sku": "NM-1000", "product_revision": "A", "quantity": {"value": "3", "unit": "EA"}},
                {"sku": "NM-2000", "product_revision": "A", "quantity": {"value": "7", "unit": "EA"},
                 "discount_percent": "12.5"},
                {"sku": "NM-2000", "product_revision": "A", "quantity": {"value": "1", "unit": "EA"},
                 "unit_price": {"amount": "0.105", "currency": "EUR", "per": {"value": "1", "unit": "EA"}}},
            ],
            "discount_percent": "2.5",
        }));
        assert!(offer.is_valid());
        let products = [product("NM-1000", "2490.00"), product("NM-2000", "0.07")];
        let priced = Offer::new(&offer, customer(), &products).unwrap();
        let view = serde_json::to_value(&priced).unwrap();
        let nets: Vec<_> = view["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line["net"]["amount"].as_str().unwrap().to_owned())
            .collect();
        // 7 × 0.07 × 0.875 = 0.42875 → 0.43; 0.105 → 0.11 (half-up, not 0.10).
        assert_eq!(nets, ["7470.00", "0.43", "0.11"]);
        assert_eq!(view["lines"][1]["discount_percent"], "12.5");
        assert_eq!(view["lines"][1]["unit_price"]["amount"], "0.07");
        assert_eq!(view["lines"][2]["unit_price"]["amount"], "0.105");
        assert_eq!(
            view["subtotal"],
            json!({"amount": "7470.54", "currency": "EUR"})
        );
        // 7470.54 × 2.5 % = 186.7635 → 186.76.
        assert_eq!(
            view["discount"],
            json!({"percent": "2.5", "amount": {"amount": "186.76", "currency": "EUR"}})
        );
        assert_eq!(
            view["total"],
            json!({"amount": "7283.78", "currency": "EUR"})
        );
        assert_eq!(view["currency"], "EUR");

        let stored: Offer = serde_json::from_value(view.clone()).unwrap();
        assert_eq!(serde_json::to_value(stored).unwrap(), view);

        // An offer saved under half-even reads back with its saved amounts, not recalculated.
        let mut saved = view;
        saved["lines"][2]["net"]["amount"] = json!("0.10");
        saved["subtotal"]["amount"] = json!("7470.53");
        saved["total"]["amount"] = json!("7283.77");
        let read: Offer = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(serde_json::to_value(read).unwrap(), saved);
    }

    #[test]
    fn prices_master_data_articles_from_their_sales_price() {
        let price = |amount: &str, per: &str| -> UnitPrice {
            serde_json::from_value(json!({"amount": amount, "currency": "EUR",
                                          "per": {"value": per, "unit": "EA"}}))
            .unwrap()
        };
        let article = |sku: &str, amount| {
            Product::article(
                sku.into(),
                format!("Synthetic {sku}"),
                Some(price(amount, "1")),
                false,
            )
        };
        let offer = input(json!({
            "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "lines": [
                {"sku": "MCH-1001", "quantity": {"value": "2", "unit": "EA"}},
                {"sku": "SPR-2001", "quantity": {"value": "8", "unit": "EA"}, "discount_percent": "10"},
            ],
        }));
        assert!(offer.is_valid());
        let products = [article("MCH-1001", "20100"), article("SPR-2001", "183.32")];
        let view =
            serde_json::to_value(Offer::new(&offer, customer(), &products).unwrap()).unwrap();
        assert_eq!(view["lines"][0]["net"]["amount"], "40200.00");
        // 8 × 183.32 × 0.9 = 1319.904 → 1319.90.
        assert_eq!(view["lines"][1]["net"]["amount"], "1319.90");
        assert_eq!(view["lines"][0]["name"], "Synthetic MCH-1001");
        assert!(view["lines"][0].get("product_revision").is_none());
        let stored: Offer = serde_json::from_value(view.clone()).unwrap();
        assert_eq!(serde_json::to_value(stored).unwrap(), view);

        // A product revision names the Manufacturing product only, and no revision the article.
        let revision = input(json!({
            "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "lines": [{"sku": "MCH-1001", "product_revision": "A", "quantity": {"value": "1", "unit": "EA"}}],
        }));
        assert!(Offer::new(&revision, customer(), &products).is_err());
        let bare = input(json!({
            "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "lines": [{"sku": "NM-1000", "quantity": {"value": "1", "unit": "EA"}}],
        }));
        assert!(Offer::new(&bare, customer(), &[product("NM-1000", "2490.00")]).is_err());
    }

    #[test]
    fn prices_articles_sold_per_a_basis_of_several_each() {
        let price = |amount: &str, per: &str| -> UnitPrice {
            serde_json::from_value(json!({"amount": amount, "currency": "EUR",
                                          "per": {"value": per, "unit": "EA"}}))
            .unwrap()
        };
        // The seeded machine-builder part PRT-3028 sells at EUR 23.78 per 100 EA.
        let screws = Product::article(
            "PRT-3028".into(),
            "Socket head screw M5 x30 12.9".into(),
            Some(price("23.78", "100")),
            false,
        );
        let washers = Product::article(
            "PRT-3101".into(),
            "Washer".into(),
            Some(price("4.5", "100")),
            false,
        );
        for (amount, per) in [("1", "1.5"), ("-1", "100")] {
            assert!(
                Product::article(
                    "PRT-3102".into(),
                    "X".into(),
                    Some(price(amount, per)),
                    false
                )
                .price_for(&each("1").unwrap())
                .is_none()
            );
        }
        let offer = input(json!({
            "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "lines": [
                {"sku": "PRT-3028", "quantity": {"value": "250", "unit": "EA"}},
                {"sku": "PRT-3028", "quantity": {"value": "250", "unit": "EA"}, "discount_percent": "10"},
                {"sku": "PRT-3028", "quantity": {"value": "3", "unit": "EA"}},
                {"sku": "PRT-3101", "quantity": {"value": "5", "unit": "EA"}},
                {"sku": "PRT-3101", "quantity": {"value": "15", "unit": "EA"}},
                {"sku": "PRT-3101", "quantity": {"value": "40", "unit": "EA"},
                 "unit_price": {"amount": "2", "currency": "EUR", "per": {"value": "50", "unit": "EA"}}},
            ],
        }));
        assert!(offer.is_valid());
        let view =
            serde_json::to_value(Offer::new(&offer, customer(), &[screws, washers]).unwrap())
                .unwrap();
        let nets: Vec<_> = view["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line["net"]["amount"].as_str().unwrap().to_owned())
            .collect();
        // 250 × 23.78 / 100 = 59.45; × 0.9 = 53.505 → 53.51 and 3 × 23.78 / 100 = 0.7134 → 0.71;
        // 5 × 4.5 / 100 = 0.225 → 0.23 and 15 × 4.5 / 100 = 0.675 → 0.68 (half-up);
        // 40 × 2 / 50 = 1.60.
        assert_eq!(nets, ["59.45", "53.51", "0.71", "0.23", "0.68", "1.60"]);
        assert_eq!(view["subtotal"]["amount"], "116.18");
        // The line keeps the price with its basis; the quantity stays in EA.
        assert_eq!(
            view["lines"][0]["unit_price"],
            json!({"amount": "23.78", "currency": "EUR", "per": {"value": "100", "unit": "EA"}})
        );
        assert_eq!(
            view["lines"][0]["quantity"],
            json!({"value": "250", "unit": "EA"})
        );
        assert_eq!(view["lines"][5]["unit_price"]["per"]["value"], "50");
        let stored: Offer = serde_json::from_value(view.clone()).unwrap();
        assert_eq!(serde_json::to_value(stored).unwrap(), view);
    }

    #[test]
    fn a_catalog_line_takes_the_quantity_break_it_reaches() {
        let price = |amount: &str| -> UnitPrice {
            serde_json::from_value(json!({"amount": amount, "currency": "EUR",
                                          "per": {"value": "1", "unit": "EA"}}))
            .unwrap()
        };
        let step = |from: &str, amount: &str| PriceBreak {
            from: each(from).unwrap(),
            price: price(amount),
        };
        // A break in another currency, and every break after it, is not used.
        let mut dollars = step("500", "8");
        dollars.price.currency = "USD".parse().unwrap();
        let sensor = Product::article(
            "NM-SENSOR".into(),
            "Sensor".into(),
            Some(price("11.2")),
            false,
        )
        .with_breaks(vec![
            step("10", "10.5"),
            step("50", "9.8"),
            dollars,
            step("1000", "7"),
        ]);
        let line = |quantity: &str, manual: Option<&str>| {
            let mut input =
                json!({"sku": "NM-SENSOR", "quantity": {"value": quantity, "unit": "EA"}});
            if let Some(amount) = manual {
                input["unit_price"] = serde_json::to_value(price(amount)).unwrap();
            }
            let input: LineInput = serde_json::from_value(input).unwrap();
            serde_json::to_value(
                Line::quoted(Uuid::nil(), &input, std::slice::from_ref(&sensor), false).unwrap(),
            )
            .unwrap()
        };
        let single = line("9", None);
        assert_eq!(single["unit_price"]["amount"], "11.2");
        assert!(single.get("price_break_from").is_none() && single.get("manual_price").is_none());
        let forty = line("40", None);
        assert_eq!(forty["unit_price"]["amount"], "10.5");
        assert_eq!(
            forty["price_break_from"],
            json!({"value": "10", "unit": "EA"})
        );
        assert_eq!(forty["net"]["amount"], "420.00");
        assert_eq!(line("1000", None)["unit_price"]["amount"], "9.8");
        let manual = line("40", Some("10"));
        assert_eq!(manual["unit_price"]["amount"], "10");
        assert_eq!(manual["manual_price"], true);
        assert!(manual.get("price_break_from").is_none());

        // A changed quantity moves a catalog line to its break; a manual price stays.
        let stored: Line = serde_json::from_value(forty).unwrap();
        let more = stored
            .requantified(each("60").unwrap(), Some(&sensor))
            .unwrap();
        assert_eq!(more.unit_price().amount.to_string(), "9.8");
        let fewer = stored
            .requantified(each("5").unwrap(), Some(&sensor))
            .unwrap();
        assert_eq!(fewer.unit_price().amount.to_string(), "11.2");
        assert!(
            serde_json::to_value(&fewer)
                .unwrap()
                .get("price_break_from")
                .is_none()
        );
        let manual: Line = serde_json::from_value(manual).unwrap();
        let kept = manual
            .requantified(each("60").unwrap(), Some(&sensor))
            .unwrap();
        assert_eq!(kept.unit_price().amount.to_string(), "10");
    }

    #[test]
    fn percent_rounding_is_half_up_once() {
        let percent = |text: &str| text.parse::<Decimal>().unwrap();
        let eur = |minor| Money::from_minor(minor, Currency::EUR).unwrap();
        let rounded =
            |minor, text: &str| percent_of(&eur(minor), &percent(text), Rounding::COMMERCIAL);
        assert_eq!(rounded(50, "1"), Ok(eur(1)));
        assert_eq!(rounded(150, "1"), Ok(eur(2)));
        assert_eq!(rounded(250, "1"), Ok(eur(3)));
        assert_eq!(rounded(12345, "100"), Ok(eur(12345)));
        assert_eq!(rounded(12345, "0"), Ok(eur(0)));
        // VAT-like 19 % of 0.50 = 0.095 → 0.10.
        assert_eq!(rounded(50, "19"), Ok(eur(10)));
        let price = super::super::price_per_each("0.05").unwrap();
        let line = |quantity: &str, discount: &str| {
            line_net(
                &each(quantity).unwrap(),
                &discounted(&price, &percent(discount)).unwrap(),
                Rounding::COMMERCIAL,
            )
            .unwrap()
        };
        // 1 × 0.05 × 0.5 = 0.025 → 0.03, 3 × 0.05 × 0.5 = 0.075 → 0.08.
        assert_eq!(line("1", "50"), eur(3));
        assert_eq!(line("3", "50"), eur(8));
        assert_eq!(line("3", "100"), eur(0));
        assert_eq!(line("1000", "0.01"), eur(5000));
    }

    #[test]
    fn rejects_offers_outside_the_sales_rules() {
        let line = json!({"sku": "NM-1000", "product_revision": "A", "quantity": {"value": "3", "unit": "EA"}});
        let offer = |lines: Vec<serde_json::Value>, extra: serde_json::Value| {
            let mut value =
                json!({"customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10", "lines": lines});
            for (key, item) in extra.as_object().unwrap() {
                value[key] = item.clone();
            }
            input(value)
        };
        assert!(offer(vec![line.clone(); MAX_LINES], json!({})).is_valid());
        assert!(!offer(vec![line.clone(); MAX_LINES + 1], json!({})).is_valid());
        // An empty draft can be saved and filled from its calculation; it cannot be issued.
        assert!(offer(vec![], json!({})).is_valid());
        for percent in ["100.01", "-1", "0.125"] {
            assert!(!offer(vec![line.clone()], json!({"discount_percent": percent})).is_valid());
            let mut discounted = line.clone();
            discounted["discount_percent"] = percent.into();
            assert!(!offer(vec![discounted], json!({})).is_valid());
        }
        for price in [
            json!({"amount": "-1", "currency": "EUR", "per": {"value": "1", "unit": "EA"}}),
            json!({"amount": "1", "currency": "USD", "per": {"value": "1", "unit": "EA"}}),
            json!({"amount": "1", "currency": "EUR", "per": {"value": "1.5", "unit": "EA"}}),
            json!({"amount": "1", "currency": "EUR", "per": {"value": "1", "unit": "KG"}}),
        ] {
            let mut priced = line.clone();
            priced["unit_price"] = price;
            assert!(!offer(vec![priced], json!({})).is_valid());
        }
        let mut unknown = line.clone();
        unknown["pieces"] = "3".into();
        assert!(
            serde_json::from_value::<OfferInput>(json!({
                "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10", "lines": [unknown],
            }))
            .is_err()
        );
        let missing = offer(vec![line], json!({}));
        assert_eq!(
            Offer::new(&missing, customer(), &[product("NM-2000", "1.00")]).err(),
            Some(OfferError::UnknownArticle {
                sku: "NM-1000".into()
            })
        );
    }

    #[test]
    fn a_line_with_its_own_price_and_text_needs_no_catalog_price() {
        let cabinet = Product::article("LE-B-001".into(), "Cabinet".into(), None, false);
        let project = Product::article("LE-D-003".into(), "Assembly".into(), None, true);
        let quote = |sku: &str, quantity: &str, unit: &str, price: Option<&str>| {
            let mut line = json!({"sku": sku, "quantity": {"value": quantity, "unit": unit},
                                  "text": "Mit **Industrie-PC**\r\n\r\n\r\n- Aufbau "});
            if let Some(amount) = price {
                line["unit_price"] = json!({"amount": amount, "currency": "EUR",
                                            "per": {"value": "1", "unit": unit}});
            }
            let offer = input(json!({
                "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10", "lines": [line]}));
            assert!(offer.is_valid(), "{sku} {quantity} {unit}");
            Offer::new(&offer, customer(), &[cabinet.clone(), project.clone()])
                .map(|offer| offer.lines()[0].clone())
        };
        let line = quote("LE-B-001", "1", "EA", Some("8900")).unwrap();
        assert!(line.manual_price() && !line.is_service());
        assert_eq!(line.net().amount(), "8900.00");
        let text = line.text().unwrap();
        assert_eq!(text.as_str(), "Mit **Industrie-PC**\n\n- Aufbau");
        let hours = quote("LE-D-003", "1.5", "H", Some("110")).unwrap();
        assert_eq!(hours.net().amount(), "165.00");
        let flat = quote("LE-D-003", "1", "LS", Some("55200")).unwrap();
        assert_eq!(flat.net().amount(), "55200.00");
        assert!(hours.is_service() && flat.is_service());
        let sku = |sku: &str| sku.to_owned();
        assert_eq!(
            quote("LE-B-001", "1", "EA", None).err(),
            Some(OfferError::NoPrice {
                sku: sku("LE-B-001")
            })
        );
        for (article, unit) in [("LE-B-001", "LS"), ("LE-D-003", "EA")] {
            assert_eq!(
                quote(article, "1", unit, Some("1")).err(),
                Some(OfferError::Unit { sku: sku(article) })
            );
        }
        // Half a flat rate is no quantity, and HTML is no text.
        let line = json!({"sku": "LE-D-003", "quantity": {"value": "0.5", "unit": "LS"}});
        assert!(
            !serde_json::from_value::<LineInput>(line)
                .unwrap()
                .is_valid()
        );
        let line = json!({"sku": "LE-D-003", "quantity": {"value": "1", "unit": "LS"},
                          "text": "<b>x</b>"});
        assert!(serde_json::from_value::<LineInput>(line).is_err());
    }

    #[test]
    fn matches_the_published_multi_line_example() {
        let example: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../contracts/examples/sales/quotation-multi-line-v1.json"
        ))
        .unwrap();
        let offer = input(example["create_quotation"]["offer"].clone());
        assert!(offer.is_valid());
        let products = [
            Product::revision_of(
                "NM-1000".into(),
                "A".into(),
                "Synthetic module".into(),
                "2490.50",
            )
            .unwrap(),
            Product::revision_of(
                "NM-2000".into(),
                "A".into(),
                "Synthetic frame kit".into(),
                "890.00",
            )
            .unwrap(),
        ];
        let expected = &example["quotation"]["offer"];
        let customer: Customer = serde_json::from_value(expected["customer"].clone()).unwrap();
        let mut priced =
            serde_json::to_value(Offer::new(&offer, customer, &products).unwrap()).unwrap();
        for (line, published) in priced["lines"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .zip(expected["lines"].as_array().unwrap())
        {
            line["id"] = published["id"].clone();
        }
        assert_eq!(&priced, expected);
        let stored: Offer = serde_json::from_value(expected.clone()).unwrap();
        assert_eq!(&serde_json::to_value(stored).unwrap(), expected);
    }

    #[test]
    fn a_quotation_can_wait_for_its_customer_but_an_order_cannot() {
        let one = json!({"value": "1", "unit": "LS"});
        let open = input(json!({"subject": "Press line", "lines": [
            {"title": "Robot", "quantity": one,
             "unit_price": {"amount": "55200", "currency": "EUR", "per": one}}]}));
        assert!(open.is_valid());
        let offer = QuotedOffer::new(&open, None, &[]).unwrap();
        let view = serde_json::to_value(&offer).unwrap();
        assert!(view.get("customer").is_none());
        let stored: QuotedOffer = serde_json::from_value(view.clone()).unwrap();
        assert_eq!(serde_json::to_value(&stored).unwrap(), view);
        assert!(serde_json::from_value::<Offer>(view.clone()).is_err());
        assert!(stored.sold().is_none());
        assert_eq!(stored.reworded(open.lines.clone()), open);
        // The customer is all that changes.
        let addressed = stored.addressed_to(serde_json::from_value(json!(customer())).unwrap());
        let mut named = serde_json::to_value(&addressed).unwrap();
        assert_eq!(
            serde_json::to_value(addressed.sold().unwrap()).unwrap(),
            named
        );
        named.as_object_mut().unwrap().remove("customer");
        assert_eq!(named, view);
    }

    #[test]
    fn an_order_copies_every_line_with_new_ids() {
        let offer = input(json!({
            "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "lines": [
                {"sku": "NM-1000", "product_revision": "A", "quantity": {"value": "3", "unit": "EA"}},
                {"sku": "NM-1000", "product_revision": "A", "quantity": {"value": "1", "unit": "EA"},
                 "discount_percent": "10"},
            ],
            "discount_percent": "2",
        }));
        let priced = Offer::new(&offer, customer(), &[product("NM-1000", "0.07")]).unwrap();
        let quoted = serde_json::to_value(&priced).unwrap();
        let mut order = serde_json::to_value(priced.copy_for_order()).unwrap();
        for (line, quoted) in order["lines"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .zip(quoted["lines"].as_array().unwrap())
        {
            assert_ne!(line["id"], quoted["id"]);
            line["id"] = quoted["id"].clone();
        }
        assert_eq!(order, quoted);
        assert_eq!(order["discount"]["amount"]["amount"], "0.01");
    }
}
