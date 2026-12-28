use nabs_values::{
    Currency, Decimal, FormattedText, Money, Quantity, UnitPrice, ValueContext, ValueError,
};
use serde::{Deserialize, Serialize};
use time::{Date, Month};
use uuid::Uuid;

pub(crate) mod bank_match;
pub(crate) mod bank_statement;
pub(crate) mod calculation;
pub(crate) mod calculation_document;
pub(crate) mod cash_discount;
mod change;
pub(crate) mod credit;
mod document;
pub(crate) mod einvoice;
pub(crate) mod invoice;
pub(crate) mod progress;
pub(crate) mod recurring;
#[cfg(test)]
pub(crate) use shipment::tests::shipment as shipment_fixture;
mod letterhead;
mod offer;
pub(crate) mod payment;
mod shipment;
pub(crate) mod similar;
pub(crate) mod tax_case;
mod validity;
pub(crate) mod vat;
mod version;

use cash_discount::Terms;
pub(crate) use change::{
    Actor, AmendOrder, CancelOrder, ChangeOrder, ReduceOrder, Rejected, price_new_lines,
};
pub(crate) use document::{
    Heading, parcel_label, render as render_document, render_delivery_note, render_invoice,
};
pub(crate) use letterhead::{Letterhead, small_business};
pub(crate) use nabs_company_day::local;
pub(crate) use validity::{end_of, whole_day};
pub(crate) use version::{OfferChanges, changes as offer_changes, keep_ids};

/// A synthetic letterhead with a logo, for store tests.
#[cfg(test)]
pub(crate) fn letterhead_fixture() -> Letterhead {
    let mut letterhead = letterhead::tests::letterhead();
    letterhead.logo = Some(letterhead::tests::logo());
    letterhead
}
pub(crate) use offer::{
    LineInput, MAX_LINES, Offer, OfferError, OfferInput, QuotedOffer, valid_subject,
};
pub(crate) use shipment::{
    DeliveryNote, Fulfillment, Serial, ServiceDone, ServiceStatus, Shipment, ShipmentStatus,
    ShippedLine, delivery_note, fulfillment,
};

/// Goods are sold in whole pieces.
pub(crate) const EACH: &str = "EA";
/// Services (installation, commissioning, training) are sold in hours, to the hundredth.
pub(crate) const HOURS: &str = "H";
/// Services at a fixed price are sold as whole flat rates (UN/ECE lump sum).
const FLAT_RATE: &str = "LS";
/// Sales rule: one line has at most 1,000,000 EA, as Inventory and Procurement count them.
const MAX_EACH: i128 = 1_000_000;
/// Sales rule: one line has at most 1000 H or 1000 LS.
const MAX_SERVICE: i128 = 1000;

/// What Sales accepts on the wire: whole `EA`, hours (`H`, two decimals) or whole flat rates
/// (`LS`) priced in `EUR`.
fn sales_values() -> Result<ValueContext, ValueError> {
    ValueContext::new()
        .with_unit(EACH.parse()?, 0)
        .with_unit(HOURS.parse()?, 2)
        .with_unit(FLAT_RATE.parse()?, 0)
        .with_currency(Currency::EUR)
}

/// Sales rule for an order or quotation line: 1 to 1,000,000 whole EA, 1 to 1000 whole LS, or
/// more than 0 and up to 1000 H.
pub(crate) fn valid_line_quantity(quantity: &Quantity) -> bool {
    let most = if quantity.unit.as_str() == EACH {
        MAX_EACH
    } else {
        MAX_SERVICE
    };
    sales_values().is_ok_and(|values| values.check_positive(quantity).is_ok())
        && Decimal::new(most, 0).is_ok_and(|max| quantity.value <= max)
}

/// Sales rule for what Inventory reserves and ships: 1 to 1,000,000 whole EA.
pub(crate) fn valid_pieces(quantity: &Quantity) -> bool {
    quantity.unit.as_str() == EACH && valid_line_quantity(quantity)
}

fn each(value: &str) -> Result<Quantity, ValueError> {
    Quantity::parse(value, EACH)
}

/// The product owner publishes `price_eur` as EUR text per one EA. This is the only place
/// Sales turns it into a [`UnitPrice`].
fn price_per_each(price_eur: &str) -> Option<UnitPrice> {
    let money = Money::parse(price_eur, "EUR")
        .ok()
        .filter(|price| price.minor_units() >= 0)?;
    let amount = Decimal::new(money.minor_units(), 2).ok()?;
    let price = UnitPrice::new(amount, money.currency(), each("1").ok()?).ok()?;
    sales_values().ok()?.check_price(&price).ok()?;
    Some(price)
}

/// A new order: the offer a quotation would carry, without the quotation, or a single
/// Manufacturing product revision.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub(crate) enum CreateDraft {
    Offer(CreateFromOffer),
    Product(CreateFromProduct),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateFromOffer {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    pub offer: OfferInput,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateFromProduct {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    pub customer_id: Uuid,
    pub sku: String,
    pub product_revision: String,
    pub quantity: Quantity,
}

impl CreateDraft {
    pub(crate) fn id(&self) -> Uuid {
        match self {
            Self::Offer(input) => input.id,
            Self::Product(input) => input.id,
        }
    }

    pub(crate) fn is_valid(&self) -> bool {
        !self.id().is_nil()
            && match self {
                // An order sells something to somebody; only a quotation may start without.
                Self::Offer(input) => {
                    !input.offer.lines.is_empty()
                        && input.offer.customer_id.is_some()
                        && input.offer.is_valid()
                }
                Self::Product(input) => {
                    !input.customer_id.is_nil()
                        && valid_sku(&input.sku)
                        && valid_product_revision(&input.product_revision)
                        && valid_pieces(&input.quantity)
                }
            }
    }

    /// What Sales prices: the offer of the order.
    pub(crate) fn offer(&self) -> OfferInput {
        match self {
            Self::Offer(input) => input.offer.clone(),
            Self::Product(input) => OfferInput {
                customer_id: Some(input.customer_id),
                lines: vec![LineInput {
                    sku: input.sku.clone(),
                    title: None,
                    product_revision: Some(input.product_revision.clone()),
                    quantity: input.quantity.clone(),
                    unit_price: None,
                    discount_percent: None,
                    text: None,
                }],
                discount_percent: None,
                delivery_date: None,
                subject: None,
            },
        }
    }
}

pub(crate) fn valid_sku(value: &str) -> bool {
    nabs_article_code::is_valid(value)
}

pub(crate) fn valid_product_revision(value: &str) -> bool {
    (1..=32).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Address {
    street: String,
    postal_code: String,
    city: String,
    country: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Profile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    contact: Option<String>,
    address: Address,
    delivery_address: Address,
    payment_days: u16,
    currency: String,
    language: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cash_discount: Option<Terms>,
}

impl Address {
    pub(crate) fn country(&self) -> &str {
        &self.country
    }
}

impl From<nabs_partner_catalog::Address> for Address {
    fn from(address: nabs_partner_catalog::Address) -> Self {
        Self {
            street: address.street,
            postal_code: address.postal_code,
            city: address.city,
            country: address.country,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Customer {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    revision: u32,
    code: String,
    name: String,
    profile: Profile,
    /// Who takes the goods where the order goes to another place, such as a building site.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_name: Option<String>,
}

/// Where the goods of one order go instead of the customer's usual delivery address.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeliveryPlace {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    street: String,
    postal_code: String,
    city: String,
    country: String,
}

impl DeliveryPlace {
    fn valid(&self) -> bool {
        self.name.as_deref().is_none_or(valid_title)
            && [&self.street, &self.postal_code, &self.city]
                .into_iter()
                .all(|text| valid_title(text))
            && self.country.len() == 2
            && self.country.bytes().all(|b| b.is_ascii_uppercase())
    }
}

impl Customer {
    pub(crate) fn id(&self) -> Uuid {
        self.id
    }

    pub(crate) fn code(&self) -> &str {
        &self.code
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// The company as the customer of an order for itself.
    pub(crate) fn itself(organization: Uuid, name: String, address: Address) -> Self {
        let german = address.country == tax_case::HOME;
        Self {
            id: organization,
            revision: 1,
            code: "INTERN".into(),
            name,
            profile: Profile {
                contact: None,
                delivery_address: address.clone(),
                address,
                payment_days: 0,
                currency: "EUR".into(),
                language: if german { "de" } else { "en" }.into(),
                vat_id: None,
                cash_discount: None,
            },
            delivery_name: None,
        }
    }

    /// Where the goods go.
    pub(crate) fn delivery_country(&self) -> &str {
        &self.profile.delivery_address.country
    }

    /// The discount for paying early, unless it runs longer than the payment days.
    pub(crate) fn cash_discount(&self, payment_days: u16) -> Option<Terms> {
        let terms = self.profile.cash_discount;
        terms.filter(|terms| terms.valid(payment_days))
    }

    pub(crate) fn vat_id(&self) -> Option<&str> {
        self.profile.vat_id.as_deref()
    }

    /// The customer as an invoice addresses it: name, contact, billing address and VAT ID as
    /// Master Data has them now. Terms and the place of delivery stay as ordered.
    pub(crate) fn billed_as(mut self, now: Option<&Customer>) -> Self {
        if let Some(now) = now {
            self.revision = now.revision;
            self.name = now.name.clone();
            self.profile.contact = now.profile.contact.clone();
            self.profile.address = now.profile.address.clone();
            if now.profile.vat_id.is_some() {
                self.profile.vat_id = now.profile.vat_id.clone();
            }
        }
        self
    }

    fn delivered_to(mut self, place: DeliveryPlace) -> Self {
        self.delivery_name = place.name;
        self.profile.delivery_address = Address {
            street: place.street,
            postal_code: place.postal_code,
            city: place.city,
            country: place.country,
        };
        self
    }
}

/// The customer of a quotation. A new one may have only a number and a name; the address is
/// needed when the quotation is issued.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Prospect {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    revision: u32,
    code: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<Profile>,
}

impl Prospect {
    pub(crate) fn id(&self) -> Uuid {
        self.id
    }

    pub(crate) fn code(&self) -> &str {
        &self.code
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// The customer as a document or an order needs it; `None` without an address.
    pub(crate) fn sold(&self) -> Option<Customer> {
        Some(Customer {
            id: self.id,
            revision: self.revision,
            code: self.code.clone(),
            name: self.name.clone(),
            profile: self.profile.clone()?,
            delivery_name: None,
        })
    }

    /// The customer Sales can quote to: an active customer who bills in EUR.
    pub(crate) fn from_partner(
        partner: nabs_partner_catalog::Partner,
        expected: Uuid,
    ) -> Result<Self, NotQuotable> {
        if !(partner.id == expected
            && partner.revision > 0
            && partner
                .roles
                .contains(&nabs_partner_catalog::Role::Customer))
        {
            return Err(NotQuotable::Customer);
        }
        if let Some(profile) = &partner.profile
            && profile.details.currency != "EUR"
        {
            return Err(NotQuotable::Currency {
                customer: partner.code,
                currency: profile.details.currency.clone(),
            });
        }
        Ok(Self {
            id: partner.id,
            revision: partner.revision,
            code: partner.code,
            name: partner.name,
            profile: partner.profile.map(|profile| Profile {
                contact: profile.details.contact,
                address: profile.address.into(),
                delivery_address: profile.delivery_address.into(),
                payment_days: profile.details.payment_days,
                currency: profile.details.currency,
                language: profile.details.language,
                vat_id: profile.details.vat_id,
                cash_discount: (profile.details.cash_discount.as_ref()).and_then(Terms::agreed),
            }),
        })
    }
}

/// Why a partner cannot be quoted or sold to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotQuotable {
    /// Not an active customer.
    Customer,
    /// The customer bills in a currency other than EUR.
    Currency { customer: String, currency: String },
}

/// The release offered to the customer, independent of later catalog changes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ArticleVersion {
    #[serde(with = "uuid::serde::hyphenated")]
    pub article_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    pub version_id: Uuid,
    pub label: String,
}

/// A Master Data quantity break of a sales price: from `from` on, `price` applies.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct PriceBreak {
    pub from: Quantity,
    pub price: UnitPrice,
}

/// A sellable article with its current sales price: a Manufacturing product revision, or a
/// Master Data article sold as it is (no product revision). A Master Data service is sold per
/// hour or as a flat rate; everything else per EA. A Master Data article may add quantity
/// breaks, or have no price Sales can use; its lines then name their own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Product {
    pub sku: String,
    pub revision: Option<String>,
    pub article_version: Option<ArticleVersion>,
    name: String,
    service: bool,
    price: Option<UnitPrice>,
    breaks: Vec<PriceBreak>,
    /// Whether the sales price and its breaks include VAT; unknown for a Manufacturing
    /// product, whose price is read as the document's prices are.
    includes_vat: Option<bool>,
    vat_percent: Option<Decimal>,
    /// The unit Master Data counts the article in, when that is not pieces.
    pub(crate) measured_in: Option<String>,
}

impl Product {
    /// A Manufacturing catalog product revision; `price_eur` is EUR text per one EA. `None` when
    /// the published price breaks the Sales price rule.
    pub(crate) fn revision_of(
        sku: String,
        revision: String,
        name: String,
        price_eur: &str,
    ) -> Option<Self> {
        Some(Self {
            sku,
            revision: Some(revision),
            article_version: None,
            name,
            service: false,
            price: Some(price_per_each(price_eur)?),
            breaks: Vec::new(),
            includes_vat: None,
            vat_percent: None,
            measured_in: None,
        })
    }

    /// A Master Data article with its sales price, which may be per more than one EA (e.g. EUR
    /// 4.50 per 100 EA). A price that breaks the Sales price rule (EUR, not negative, per a
    /// positive whole number of H or LS for a `service`, else of EA) counts as none.
    pub(crate) fn article(
        sku: String,
        name: String,
        price: Option<UnitPrice>,
        service: bool,
    ) -> Self {
        let mut article = Self {
            sku,
            revision: None,
            article_version: None,
            name,
            service,
            price: None,
            breaks: Vec::new(),
            includes_vat: Some(false),
            vat_percent: None,
            measured_in: None,
        };
        article.price = price
            .filter(|price| offer::valid_price(price) && article.sold_in(price.per.unit.as_str()));
        article
    }

    /// Whether a line can count the article in `unit`: a service in hours or flat rates,
    /// everything else in pieces.
    pub(crate) fn sold_in(&self, unit: &str) -> bool {
        if self.service {
            unit == HOURS || unit == FLAT_RATE
        } else {
            unit == EACH
        }
    }

    /// The article with its quantity breaks. A break Sales cannot use (another currency or
    /// unit, not above the one before) is left out, and so is every break after it.
    pub(crate) fn with_breaks(mut self, breaks: Vec<PriceBreak>) -> Self {
        let Some(price) = &self.price else {
            return self;
        };
        let unit = price.per.unit.clone();
        let mut previous = Quantity::new(Decimal::new(1, 0).unwrap_or(price.per.value), unit);
        self.breaks = breaks
            .into_iter()
            .take_while(|step| {
                let usable = offer::valid_price(&step.price)
                    && step.price.currency == price.currency
                    && step.price.per.unit == previous.unit
                    && step.from.unit == previous.unit
                    && step.from.value.cmp(&previous.value).is_gt();
                if usable {
                    previous = step.from.clone();
                }
                usable
            })
            .collect();
        self
    }

    /// The article with its VAT rate and whether its sales price includes it.
    pub(crate) fn with_vat(mut self, percent: Option<Decimal>, included: bool) -> Self {
        self.vat_percent = percent;
        self.includes_vat = Some(included);
        self
    }

    /// Whether the catalog price cannot be used in a document whose prices are `gross` or net.
    fn other_basis(&self, gross: bool) -> bool {
        self.price.is_some() && self.includes_vat.is_some_and(|included| included != gross)
    }

    pub(crate) fn has_breaks(&self) -> bool {
        !self.breaks.is_empty()
    }

    /// The price for `quantity`: that of the highest break it reaches, with the break's start,
    /// else the single price. `None` for an article without a price.
    pub(crate) fn price_for(&self, quantity: &Quantity) -> Option<(UnitPrice, Option<Quantity>)> {
        self.breaks
            .iter()
            .rev()
            .find(|step| {
                step.from.unit == quantity.unit && step.from.value.cmp(&quantity.value).is_le()
            })
            .map(|step| (step.price.clone(), Some(step.from.clone())))
            .or_else(|| Some((self.price.clone()?, None)))
    }

    /// Whether this is the article a line names: same SKU and the same product revision, or no
    /// revision on either side.
    pub(crate) fn is(&self, sku: &str, revision: Option<&str>) -> bool {
        self.sku == sku && self.revision.as_deref() == revision
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Line {
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) id: Uuid,
    /// The article; absent for a free line, which only has a title and its own price.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    sku: String,
    /// The Manufacturing product revision; absent for a Master Data article.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_version: Option<ArticleVersion>,
    name: String,
    quantity: Quantity,
    unit_price: UnitPrice,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discount_percent: Option<Decimal>,
    net: Money,
    /// Where the catalog price came from a quantity break: the quantity the break starts at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    price_break_from: Option<Quantity>,
    /// The price was entered for this line instead of taken from the catalog.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    manual_price: bool,
    /// What the line covers, printed under the article name; a copy, never linked to the
    /// article's sales text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<FormattedText>,
    /// `name` was written for this line instead of taken from the article.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    own_title: bool,
    /// The article's VAT rate when the line was priced, on a document whose prices include VAT.
    /// The invoice takes the rate that applies when it is issued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vat_percent: Option<Decimal>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Draft,
    Confirmed,
    Cancelled,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Cancellation {
    pub reason: String,
    pub cancelled_at: String,
    pub cancelled_by: String,
    /// The actor's display name from the token at the time, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled_by_name: Option<String>,
}

/// The order: its state, revision and commercial snapshot. Every change, confirmation and
/// cancellation increments the revision.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Draft {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    status: Status,
    revision: u32,
    created_at: String,
    #[serde(flatten)]
    offer: Offer,
    /// The requested or promised delivery date (`YYYY-MM-DD`) for the whole order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed_at: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "uuid::serde::hyphenated::option"
    )]
    confirmation_event_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_quotation: Option<QuotationSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cancellation: Option<Cancellation>,
    /// The customer's own number for this order, printed on every document of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    customer_reference: Option<String>,
    /// Open quantities the customer no longer wants, cancelled after shipping started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reductions: Vec<change::Reduction>,
    /// The company's own project: it collects hours and purchases and is never billed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    internal: bool,
}

/// The order as the API returns it.
#[derive(Serialize)]
pub(crate) struct OrderView {
    #[serde(flatten)]
    order: Draft,
    /// The business number, from the confirmation on; absent for drafts.
    #[serde(skip_serializing_if = "Option::is_none")]
    order_number: Option<String>,
    /// Deprecated: the only line of a single-line order, for readers of the one-line shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<Line>,
    /// Shipped and open quantities of a confirmed order.
    #[serde(skip_serializing_if = "Option::is_none")]
    fulfillment: Option<Fulfillment>,
    /// Delivery notes already billed on an invoice.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    billed_shipment_ids: Vec<Uuid>,
    /// Service lines already billed on an invoice.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    billed_service_ids: Vec<Uuid>,
    /// The order's invoices, for callers who may read invoices.
    #[serde(skip_serializing_if = "Option::is_none")]
    invoices: Option<Vec<payment::Item>>,
    /// The order's tags, on reads.
    #[serde(skip_serializing_if = "nabs_record_tags::untagged")]
    tags: Option<Vec<String>>,
}

impl OrderView {
    pub(crate) fn id(&self) -> Uuid {
        self.order.id
    }

    pub(crate) fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags = Some(tags);
        self
    }

    /// Leaves the line texts out, as pages of orders show it.
    pub(crate) fn drop_texts(&mut self) {
        self.order.offer.drop_texts();
        if let Some(line) = &mut self.line {
            line.drop_text();
        }
    }

    pub(crate) fn set_tags(&mut self, tags: Vec<String>) {
        self.tags = Some(tags);
    }

    pub(crate) fn with_number(mut self, number: Option<String>) -> Self {
        self.order_number = number;
        self
    }

    pub(crate) fn with_shipments(mut self, shipments: &[Shipment], done: &[ServiceDone]) -> Self {
        self.fulfillment = fulfillment(&self.order, shipments, done);
        self
    }

    pub(crate) fn with_billing(
        mut self,
        (shipments, services): (&[String], &[String]),
        invoices: Option<Vec<payment::Item>>,
    ) -> Self {
        let ids = |billed: &[String]| billed.iter().filter_map(|id| id.parse().ok()).collect();
        self.billed_shipment_ids = ids(shipments);
        self.billed_service_ids = ids(services);
        self.invoices = invoices;
        self
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct QuotationSource {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    pub quotation_number: String,
    pub accepted_revision: u32,
}

/// Sales rule: a title has 1 to 120 characters, trimmed, without control characters.
pub(crate) fn valid_title(title: &str) -> bool {
    title.trim() == title
        && (1..=120).contains(&title.chars().count())
        && !title.chars().any(char::is_control)
}

/// The issued version a later version of a quotation replaces.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct Replaced {
    pub version: u32,
    pub issued_at: String,
}

/// `YYYY-MM-DD`, a real calendar date.
pub(crate) fn parse_date(text: &str) -> Option<Date> {
    let bytes = text.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !text
            .bytes()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        return None;
    }
    let year = text.get(..4)?.parse().ok()?;
    let month = Month::try_from(text.get(5..7)?.parse::<u8>().ok()?).ok()?;
    let day = text.get(8..)?.parse().ok()?;
    Date::from_calendar_date(year, month, day).ok()
}

/// A delivery date the user may set today: a real date, not in the past.
pub(crate) fn valid_delivery_date(text: &str, today: Date) -> bool {
    parse_date(text).is_some_and(|date| date >= today)
}

impl Line {
    pub(crate) fn new(
        id: Uuid,
        sku: String,
        product_revision: Option<String>,
        name: String,
        quantity: Quantity,
        unit_price: UnitPrice,
        discount_percent: Option<Decimal>,
    ) -> Result<Self, ValueError> {
        let net = offer::net(&quantity, &unit_price, discount_percent.as_ref())?;
        Ok(Self {
            id,
            sku,
            product_revision,
            article_version: None,
            name,
            quantity,
            unit_price,
            discount_percent,
            net,
            price_break_from: None,
            manual_price: false,
            text: None,
            own_title: false,
            vat_percent: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn priced(product: Product, quantity: Quantity) -> Option<Self> {
        let (price, from) = product.price_for(&quantity)?;
        let mut line = Self::new(
            Uuid::new_v4(),
            product.sku,
            product.revision,
            product.name,
            quantity,
            price,
            None,
        )
        .ok()?;
        line.article_version = product.article_version;
        line.price_break_from = from;
        Some(line)
    }

    /// The same line with another quantity. A catalog-priced line takes the price of the
    /// article's quantity break for it when `current` (the article now) has breaks or the line
    /// was priced from one; otherwise, for a manual price, and when the article's price now
    /// includes VAT and the line's does not or the reverse, price and discount stay.
    pub(crate) fn requantified(
        &self,
        quantity: Quantity,
        current: Option<&Product>,
    ) -> Result<Self, ValueError> {
        let current = current.filter(|product| {
            !self.manual_price
                && product.is(&self.sku, self.product_revision.as_deref())
                && !product.other_basis(self.vat_percent.is_some())
                && (product.has_breaks() || self.price_break_from.is_some())
                && quantity != self.quantity
        });
        let Some((unit_price, from)) = current.and_then(|product| product.price_for(&quantity))
        else {
            return self.with_quantity(quantity);
        };
        let net = offer::net(&quantity, &unit_price, self.discount_percent.as_ref())?;
        Ok(Self {
            quantity,
            unit_price,
            net,
            price_break_from: from,
            ..self.clone()
        })
    }

    /// The same line with another quantity; price and discount stay.
    pub(crate) fn with_quantity(&self, quantity: Quantity) -> Result<Self, ValueError> {
        let net = offer::net(&quantity, &self.unit_price, self.discount_percent.as_ref())?;
        Ok(Self {
            quantity,
            net,
            ..self.clone()
        })
    }

    /// The same line at another price; the price is then this line's own.
    pub(crate) fn repriced(
        &self,
        unit_price: UnitPrice,
        discount_percent: Option<Decimal>,
    ) -> Result<Self, ValueError> {
        let net = offer::net(&self.quantity, &unit_price, discount_percent.as_ref())?;
        Ok(Self {
            unit_price,
            discount_percent,
            net,
            price_break_from: None,
            manual_price: true,
            ..self.clone()
        })
    }

    pub(crate) fn sku(&self) -> &str {
        &self.sku
    }

    /// A service line, sold in hours or as a flat rate: never reserved or shipped, only marked
    /// done and then invoiced.
    pub(crate) fn is_service(&self) -> bool {
        self.quantity.unit.as_str() != EACH
    }

    /// The article's SKU; `None` for a free line.
    pub(crate) fn article(&self) -> Option<&str> {
        Some(self.sku.as_str()).filter(|sku| !sku.is_empty())
    }

    pub(crate) fn text(&self) -> Option<&FormattedText> {
        self.text.as_ref()
    }

    /// Leaves the text out, for pages of many documents.
    fn drop_text(&mut self) {
        self.text = None;
    }

    pub(crate) fn product_revision(&self) -> Option<&str> {
        self.product_revision.as_deref()
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn quantity(&self) -> &Quantity {
        &self.quantity
    }

    pub(crate) fn unit_price(&self) -> &UnitPrice {
        &self.unit_price
    }

    /// The price was entered for this line, not taken from the catalog.
    pub(crate) fn manual_price(&self) -> bool {
        self.manual_price
    }

    pub(crate) fn discount_percent(&self) -> Option<&Decimal> {
        self.discount_percent.as_ref()
    }

    pub(crate) fn net(&self) -> &Money {
        &self.net
    }

    fn fact(&self) -> crate::delivery::OrderLine {
        crate::delivery::OrderLine {
            line_id: self.id,
            sku: self.sku.clone(),
            product_revision: self.product_revision.clone(),
            article_version: self.article_version.as_ref().map(Into::into),
            quantity: self.quantity.clone(),
        }
    }
}

impl Draft {
    /// An order draft with the priced offer; the delivery date belongs to the order itself.
    pub(crate) fn new(id: Uuid, offer: &Offer, created_at: String) -> Self {
        let mut order = Self::from_offer(id, offer.copy_for_order(), created_at);
        order.delivery_date = offer.delivery_date().map(str::to_owned);
        order
    }

    fn from_offer(id: Uuid, offer: Offer, created_at: String) -> Self {
        Self {
            id,
            status: Status::Draft,
            revision: 1,
            created_at,
            offer,
            delivery_date: None,
            confirmed_at: None,
            confirmation_event_id: None,
            source_quotation: None,
            updated_at: None,
            cancellation: None,
            customer_reference: None,
            reductions: Vec::new(),
            internal: false,
        }
    }

    /// The order behind an invoice issued without one. Its ID and those of its lines come from
    /// the command, so that a preview names the lines the invoice will have.
    pub(crate) fn direct(
        command: Uuid,
        offer: Offer,
        created_at: String,
        customer_reference: Option<String>,
    ) -> Self {
        let line = |index: usize| Uuid::new_v5(&command, index.to_string().as_bytes());
        let ids: Vec<Uuid> = (0..offer.lines().len()).map(line).collect();
        let mut order = Self::from_offer(command, offer.with_line_ids(ids), created_at);
        order.customer_reference = customer_reference;
        order
    }

    /// An order of the company for itself, such as a development project: one piece of work with
    /// no price.
    pub(crate) fn for_itself(
        command: Uuid,
        title: String,
        company: Customer,
        created_at: String,
    ) -> Result<Self, offer::OfferError> {
        let one = Quantity::new(Decimal::new(1, 0)?, FLAT_RATE.parse()?);
        let work = LineInput {
            sku: String::new(),
            title: Some(title),
            product_revision: None,
            quantity: one.clone(),
            unit_price: Some(UnitPrice::new(Decimal::ZERO, Currency::EUR, one)?),
            discount_percent: None,
            text: None,
        };
        let input = OfferInput {
            customer_id: None,
            lines: vec![work],
            discount_percent: None,
            delivery_date: None,
            subject: None,
        };
        if !input.is_valid() {
            return Err(offer::OfferError::Line);
        }
        let offer = Offer::priced(&input, company, &[], false)?;
        let mut order = Self::direct(command, offer, created_at, None);
        order.internal = true;
        Ok(order)
    }

    pub(crate) fn is_internal(&self) -> bool {
        self.internal
    }

    /// An order draft with every line, price, discount and total of the accepted offer.
    pub(crate) fn from_quotation(
        id: Uuid,
        offer: &Offer,
        created_at: String,
        source: QuotationSource,
        delivery_date: Option<String>,
    ) -> Self {
        let mut order = Self::from_offer(id, offer.copy_for_order(), created_at);
        order.source_quotation = Some(source);
        order.delivery_date = delivery_date;
        order
    }

    pub(crate) fn has_quotation_source(&self) -> bool {
        self.source_quotation.is_some()
    }

    pub(crate) fn quotation_number(&self) -> Option<&str> {
        self.source_quotation
            .as_ref()
            .map(|source| source.quotation_number.as_str())
    }

    pub(crate) fn status(&self) -> Status {
        self.status
    }

    pub(crate) fn revision(&self) -> u32 {
        self.revision
    }

    pub(crate) fn offer(&self) -> &Offer {
        &self.offer
    }

    pub(crate) fn delivery_date(&self) -> Option<&str> {
        self.delivery_date.as_deref()
    }

    pub(crate) fn customer_reference(&self) -> Option<&str> {
        self.customer_reference.as_deref()
    }

    pub(crate) fn confirmed_at(&self) -> Option<&str> {
        self.confirmed_at.as_deref()
    }

    pub(crate) fn cancellation(&self) -> Option<&Cancellation> {
        self.cancellation.as_ref()
    }

    pub(crate) fn created_at(&self) -> &str {
        &self.created_at
    }

    pub(crate) fn source_quotation(&self) -> Option<&QuotationSource> {
        self.source_quotation.as_ref()
    }

    /// Open rests cancelled after shipping started, oldest first.
    pub(crate) fn reductions(&self) -> &[change::Reduction] {
        &self.reductions
    }

    /// The line of a single-line order.
    pub(crate) fn single_line(&self) -> Option<&Line> {
        match self.offer.lines() {
            [line] => Some(line),
            _ => None,
        }
    }

    pub(crate) fn confirmed(mut self, timestamp: String, message_id: Uuid) -> Self {
        self.status = Status::Confirmed;
        self.revision = self.revision.saturating_add(1);
        self.confirmed_at = Some(timestamp);
        self.confirmation_event_id = Some(message_id);
        self
    }

    pub(crate) fn cancelled(mut self, cancellation: Cancellation) -> Option<Self> {
        self.status = Status::Cancelled;
        self.revision = self.revision.checked_add(1)?;
        self.updated_at = Some(cancellation.cancelled_at.clone());
        self.cancellation = Some(cancellation);
        Some(self)
    }

    /// The order's current lines as an event payload.
    pub(crate) fn fact(&self) -> crate::delivery::OrderLines {
        crate::delivery::OrderLines {
            order_id: self.id,
            customer_id: Some(self.offer.customer().id),
            revision: self.revision,
            delivery_date: self.delivery_date.clone(),
            // Inventory reserves and ships goods; service lines are only marked done in Sales.
            lines: self
                .offer
                .lines()
                .iter()
                .filter(|line| !line.is_service())
                .map(Line::fact)
                .collect(),
        }
    }

    pub(crate) fn into_view(self) -> OrderView {
        let line = self.single_line().cloned();
        OrderView {
            order: self,
            order_number: None,
            line,
            fulfillment: None,
            billed_shipment_ids: Vec::new(),
            billed_service_ids: Vec::new(),
            invoices: None,
            tags: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::{self, doc};
    use serde_json::json;

    #[test]
    fn product_price_is_eur_per_one_each() {
        let price = price_per_each("2490.00").unwrap();
        assert_eq!(
            serde_json::to_value(&price).unwrap(),
            json!({"amount": "2490", "currency": "EUR", "per": {"value": "1", "unit": "EA"}})
        );
        assert_eq!(
            serde_json::to_value(price_per_each("0.07").unwrap()).unwrap()["amount"],
            "0.07"
        );
        for invalid in ["2490", "02.00", "2.999", "-1.00", "+1.00", "2.5"] {
            assert_eq!(price_per_each(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn line_quantity_is_one_to_a_million_whole_each() {
        for valid in ["1", "10", "1001", "1000000"] {
            assert!(valid_line_quantity(&each(valid).unwrap()), "{valid}");
        }
        for (value, unit) in [("0", "EA"), ("1000001", "EA"), ("1.5", "EA"), ("-1", "EA")] {
            let quantity = Quantity::parse(value, unit).unwrap();
            assert!(!valid_line_quantity(&quantity), "{value} {unit}");
        }
        assert!(!valid_line_quantity(&Quantity::parse("10", "KG").unwrap()));
    }

    #[test]
    fn service_lines_are_hours_to_the_hundredth_and_never_pieces() {
        for valid in ["16", "2.5", "0.25", "1000"] {
            let hours = Quantity::parse(valid, "H").unwrap();
            assert!(valid_line_quantity(&hours), "{valid}");
            assert!(!valid_pieces(&hours), "{valid}");
        }
        for invalid in ["0", "0.125", "1000.01", "-1"] {
            let hours = Quantity::parse(invalid, "H").unwrap();
            assert!(!valid_line_quantity(&hours), "{invalid}");
        }
        assert!(valid_pieces(&each("1000").unwrap()));
    }

    #[test]
    fn an_order_publishes_only_its_goods_lines_and_marks_services_done() {
        let hourly: UnitPrice = serde_json::from_value(
            json!({"amount": "95", "currency": "EUR", "per": {"value": "1", "unit": "H"}}),
        )
        .unwrap();
        let commissioning = Product::article(
            "SRV-1000".into(),
            "Commissioning".into(),
            Some(hourly.clone()),
            true,
        );
        let goods = Product::article("SRV-1000".into(), "Machine".into(), Some(hourly), false);
        assert!(goods.price_for(&each("1").unwrap()).is_none());
        let machine =
            Product::revision_of("NM-1000".into(), "A".into(), "Machine".into(), "1200.00")
                .unwrap();
        let goods = Line::priced(machine, each("1").unwrap()).unwrap();
        let hours =
            Line::priced(commissioning.clone(), Quantity::parse("2.5", "H").unwrap()).unwrap();
        assert!(Line::priced(commissioning, each("2").unwrap()).is_none());
        assert_eq!(
            serde_json::to_value(&hours).unwrap()["net"],
            json!({"amount": "237.50", "currency": "EUR"})
        );
        let customer = serde_json::from_value(bson::from_document(customer()).unwrap()).unwrap();
        let offer = Offer::single(customer, goods.clone())
            .unwrap()
            .with_lines(vec![goods, hours])
            .unwrap();
        let source = QuotationSource {
            id: Uuid::from_u128(1),
            quotation_number: "SQ-00000042".into(),
            accepted_revision: 2,
        };
        let order = Draft::from_quotation(
            Uuid::from_u128(2),
            &offer,
            "2026-12-14T09:30:00Z".into(),
            source,
            None,
        )
        .confirmed("2026-12-14T10:00:00Z".into(), Uuid::from_u128(3));
        let (goods, service) = match order.offer().lines() {
            [goods, service] => (goods.clone(), service.clone()),
            _ => panic!("two lines"),
        };
        assert!(service.is_service() && !goods.is_service());
        let fact = order.fact();
        assert_eq!(fact.lines.len(), 1);
        assert_eq!(fact.lines[0].line_id, goods.id);

        let open =
            serde_json::to_value(order.clone().into_view().with_shipments(&[], &[])).unwrap();
        let fulfillment = &open["fulfillment"];
        assert_eq!(fulfillment["status"], "not_shipped");
        assert_eq!(fulfillment["lines"].as_array().unwrap().len(), 1);
        assert_eq!(
            fulfillment["services"],
            json!([{"line_id": service.id, "ordered": {"value": "2.5", "unit": "H"},
                    "status": "open"}])
        );
        let done = [ServiceDone {
            line_id: service.id,
            done_at: "2026-12-15T16:00:00Z".into(),
            done_by: Uuid::from_u128(9),
            done_by_name: Some("Sam Example".into()),
        }];
        let shipped = [super::shipment::tests::shipment(
            1,
            "DN-00000001",
            &[(goods.id, "1", "1")],
        )];
        let view = serde_json::to_value(order.into_view().with_shipments(&shipped, &done)).unwrap();
        assert_eq!(view["fulfillment"]["status"], "shipped");
        assert_eq!(view["fulfillment"]["services"][0]["status"], "done");
        assert_eq!(
            view["fulfillment"]["services"][0]["done_by"],
            Uuid::from_u128(9).to_string()
        );
        assert_eq!(
            view["fulfillment"]["services"][0]["done_by_name"],
            "Sam Example"
        );
    }

    #[test]
    fn line_net_and_total_are_exact_money() {
        let product =
            Product::revision_of("NM-1000".into(), "A".into(), "Module".into(), "0.07").unwrap();
        let line = Line::priced(product, each("3").unwrap()).unwrap();
        let view = serde_json::to_value(&line).unwrap();
        assert_eq!(view["quantity"], json!({"value": "3", "unit": "EA"}));
        assert_eq!(view["net"], json!({"amount": "0.21", "currency": "EUR"}));
    }

    #[test]
    fn an_order_keeps_the_price_basis_and_publishes_the_quantity_in_each() {
        let price: UnitPrice = serde_json::from_value(
            json!({"amount": "23.78", "currency": "EUR", "per": {"value": "100", "unit": "EA"}}),
        )
        .unwrap();
        let mut screws = Product::article(
            "PRT-3028".into(),
            "Synthetic screw".into(),
            Some(price),
            false,
        );
        screws.article_version = Some(ArticleVersion {
            article_id: Uuid::from_u128(10),
            version_id: Uuid::from_u128(11),
            label: "v1.2".into(),
        });
        let line = Line::priced(screws, each("250").unwrap()).unwrap();
        let customer = serde_json::from_value(bson::from_document(customer()).unwrap()).unwrap();
        let source = QuotationSource {
            id: Uuid::from_u128(1),
            quotation_number: "SQ-00000042".into(),
            accepted_revision: 2,
        };
        let order = Draft::from_quotation(
            Uuid::from_u128(2),
            &Offer::single(customer, line).unwrap(),
            "2026-12-14T09:30:00Z".into(),
            source,
            None,
        )
        .confirmed("2026-12-14T10:00:00Z".into(), Uuid::from_u128(3));
        let view = serde_json::to_value(order.clone().into_view()).unwrap();
        assert_eq!(
            view["lines"][0]["unit_price"]["per"],
            json!({"value": "100", "unit": "EA"})
        );
        assert_eq!(view["lines"][0]["net"]["amount"], "59.45");
        // Order events carry quantities, not prices: 250 EA, not 2.5 price units.
        let fact = order.fact();
        assert_eq!(fact.lines[0].quantity, each("250").unwrap());
        let wire = serde_json::to_value(fact).unwrap();
        assert_eq!(wire["customerId"], view["customer"]["id"]);
        assert_eq!(
            wire["lines"][0]["articleVersion"],
            json!({
                "articleId": Uuid::from_u128(10), "versionId": Uuid::from_u128(11), "label": "v1.2"
            })
        );
    }

    #[test]
    fn draft_input_uses_quantity() {
        let mut body = json!({
            "id": Uuid::new_v4(),
            "customer_id": Uuid::new_v4(),
            "sku": "NM-1000",
            "product_revision": "A",
            "quantity": {"value": "10", "unit": "EA"},
        });
        let draft: CreateDraft = serde_json::from_value(body.clone()).unwrap();
        assert!(draft.is_valid());
        assert_eq!(serde_json::to_value(draft).unwrap(), body);
        body["shipment_terms"] = "ship-complete".into();
        assert!(serde_json::from_value::<CreateDraft>(body.clone()).is_err());
        body.as_object_mut().unwrap().remove("shipment_terms");
        for quantity in [
            json!("10"),
            json!({"value": 10, "unit": "EA"}),
            json!({"value": "10.0", "unit": "EA"}),
        ] {
            body["quantity"] = quantity;
            assert!(serde_json::from_value::<CreateDraft>(body.clone()).is_err());
        }
        body["quantity"] = json!({"value": "10", "unit": "KG"});
        assert!(
            !serde_json::from_value::<CreateDraft>(body.clone())
                .unwrap()
                .is_valid()
        );
        let mut legacy = body.clone();
        legacy.as_object_mut().unwrap().remove("quantity");
        legacy["pieces"] = "10".into();
        assert!(serde_json::from_value::<CreateDraft>(legacy).is_err());
    }

    #[test]
    fn an_order_takes_the_offer_a_quotation_would_carry() {
        let body = json!({
            "id": Uuid::new_v4(),
            "offer": {
                "customer_id": Uuid::new_v4(),
                "lines": [
                    {"sku": "978-3-000001-23-4", "quantity": {"value": "2", "unit": "EA"}},
                    {"title": "Gift wrapping", "quantity": {"value": "1", "unit": "LS"},
                     "unit_price": {"amount": "2.5", "currency": "EUR",
                                    "per": {"value": "1", "unit": "LS"}}},
                ],
                "delivery_date": "2027-01-15",
            },
        });
        let input: CreateDraft = serde_json::from_value(body.clone()).unwrap();
        assert!(input.is_valid());
        // Stored as sent, so an identical retry is recognized.
        assert_eq!(serde_json::to_value(&input).unwrap(), body);
        let mut article = Product::revision_of(
            "978-3-000001-23-4".into(),
            "A".into(),
            "Synthetic book".into(),
            "22.00",
        )
        .unwrap();
        article.revision = None;
        let customer = serde_json::from_value(json!({
            "id": Uuid::new_v4(), "revision": 1, "code": "CUS-1", "name": "Synthetic",
            "profile": {
                "address": {"street": "A 1", "postal_code": "1", "city": "B", "country": "DE"},
                "delivery_address":
                    {"street": "A 1", "postal_code": "1", "city": "B", "country": "DE"},
                "payment_days": 14, "currency": "EUR", "language": "de"
            }
        }))
        .unwrap();
        let offer = Offer::new(&input.offer(), customer, &[article]).unwrap();
        let order = Draft::new(input.id(), &offer, "2026-12-22T09:00:00Z".into());
        assert_eq!(order.delivery_date(), Some("2027-01-15"));
        assert_eq!(order.offer().total_amount().minor_units(), 4650);
        assert!(order.source_quotation().is_none());

        let mut empty = body;
        empty["offer"]["lines"] = json!([]);
        assert!(
            !serde_json::from_value::<CreateDraft>(empty)
                .unwrap()
                .is_valid()
        );
    }

    #[test]
    fn matches_the_published_exact_value_example() {
        let example: serde_json::Value = serde_json::from_str(include_str!(
            "../../../contracts/examples/sales/order-exact-values-v1.json"
        ))
        .unwrap();
        let input: CreateDraft = serde_json::from_value(example["create_draft"].clone()).unwrap();
        assert!(input.is_valid());
        // The view repeats the only line as the deprecated `line`; the stored order has `lines`.
        let mut stored = example["order"].clone();
        let alias = stored.as_object_mut().unwrap().remove("line").unwrap();
        assert_eq!(alias, stored["lines"][0]);
        let order: Draft = serde_json::from_value(stored).unwrap();
        assert_eq!(
            serde_json::to_value(order.into_view()).unwrap(),
            example["order"]
        );
        let product = Product::revision_of(
            "NM-1000".into(),
            "A".into(),
            "Synthetic module".into(),
            "2490.50",
        )
        .unwrap();
        let line = serde_json::to_value(
            Line::priced(product, input.offer().lines[0].quantity.clone()).unwrap(),
        )
        .unwrap();
        for field in ["quantity", "unit_price", "net"] {
            assert_eq!(line[field], example["order"]["line"][field], "{field}");
        }
    }

    #[test]
    fn matches_the_published_fulfillment_example() {
        let example: serde_json::Value = serde_json::from_str(include_str!(
            "../../../contracts/examples/sales/order-fulfillment-v1.json"
        ))
        .unwrap();
        let mut stored = example["order"].clone();
        let fields = stored.as_object_mut().unwrap();
        fields.remove("line");
        let fulfillment = fields.remove("fulfillment").unwrap();
        let shipments: Vec<Shipment> =
            serde_json::from_value(fulfillment["shipments"].clone()).unwrap();
        let order: Draft = serde_json::from_value(stored).unwrap();
        assert_eq!(
            serde_json::to_value(order.into_view().with_shipments(&shipments, &[])).unwrap(),
            example["order"]
        );
    }

    fn customer() -> bson::Document {
        let address =
            doc! {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"};
        doc! {
            "id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "revision": 1,
            "code": "CUS-SYNTH",
            "name": "Synthetic Customer",
            "profile": {
                "contact": "Synthetic Buyer",
                "address": address.clone(),
                "delivery_address": address,
                "payment_days": 30,
                "currency": "EUR",
                "language": "de",
            },
        }
    }
}
