//! Commercial facts of an Article: what kind of article it is, its sales and
//! purchase price, for bought items the preferred supplier with its lead time, and an
//! optional minimum stock that Procurement proposes to reorder below. The preferred supplier
//! may carry the supplier's own article number; it is a plain text, so the same number at two
//! suppliers never collides. A serial-numbered article ships only with one serial number per
//! unit; Inventory records the numbers at shipment. The VAT rate (19, 7 or 0 percent; absent
//! means 19) is the default rate on the article's invoice lines.
//!
//! A price may carry quantity breaks (#803): from a line quantity on, another unit price applies.
//! The single price is the price from the first unit; breaks start above it, ascending, in the
//! price's currency and unit. The sales price has one list; the purchase price, which is the
//! preferred supplier's, has its own.
//!
//! The facts live inside the Article document, so one revision-checked write changes
//! them together with the Article revision. Articles without them read as before.
use crate::{
    article_pack_rules::article_id,
    article_unit_roles::COUNT_UNIT,
    domain::Scope,
    http::{ArticleView, SeesPurchasePrices, authorize, problem, unavailable},
    partners,
    store::Store,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::post,
};
use mongodb::bson::{doc, to_bson};
use nabs_identity::Auth;
use nabs_owner_http::problem::Problem;
use nabs_values::{Decimal, Quantity, UnitPrice};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::time::timeout;
use uuid::Uuid;

const WRITE: &str = "master-data.article-commercial.write";
const DEADLINE: Duration = Duration::from_secs(5);
const MAX_LEAD_TIME_DAYS: u16 = 365;
const MAX_SUPPLIER_ARTICLE_NUMBER: usize = 64;
/// At most this many quantity breaks per price.
pub(crate) const MAX_PRICE_BREAKS: usize = 10;

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    Router::new().route(
        "/v1/articles/{id}/set-commercial",
        // Quantity breaks make the body larger than the other Master Data commands.
        post(set)
            .layer(axum::extract::DefaultBodyLimit::max(8192))
            .layer(middleware::from_fn_with_state(
                (auth.clone(), WRITE),
                authorize,
            )),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    /// Trading goods of any trade, bought and sold as they are (books, pens, tools).
    Goods,
    Machine,
    SparePart,
    BoughtInPart,
    /// Work the company does itself (installation, commissioning, training): sold by the
    /// hour, never stocked, reserved, shipped or bought.
    Service,
}

/// The unit a service is sold in: hours.
pub(crate) const HOURS: &str = "H";
/// The other unit a service may have: a flat rate (UN/ECE lump sum).
pub(crate) const FLAT_RATE: &str = "LS";

/// A service is counted in hours or as a flat rate, nothing else.
pub(crate) fn service_unit(unit: &str) -> bool {
    unit == HOURS || unit == FLAT_RATE
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreferredSupplier {
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) partner_id: Uuid,
    /// Whole calendar days from ordering until the goods arrive.
    pub(crate) lead_time_days: u16,
    /// The supplier's own number for this article, printed on purchase orders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) supplier_article_number: Option<String>,
}

/// A supplier article number: 1 to 64 characters, no surrounding spaces, no control characters.
pub(crate) fn valid_supplier_article_number(number: &str) -> bool {
    !number.is_empty()
        && number.chars().count() <= MAX_SUPPLIER_ARTICLE_NUMBER
        && number.trim() == number
        && !number.chars().any(char::is_control)
}

/// From `from` on (a line quantity in the price's unit), `price` applies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PriceBreak {
    pub(crate) from: Quantity,
    pub(crate) price: UnitPrice,
}

/// The facts a person sets. Prices use the shared exact value types.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Facts {
    pub(crate) kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sales_price: Option<UnitPrice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) purchase_price: Option<UnitPrice>,
    /// Quantity breaks of the sales price, ascending.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) sales_price_breaks: Vec<PriceBreak>,
    /// Quantity breaks of the purchase price at the preferred supplier, ascending.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) purchase_price_breaks: Vec<PriceBreak>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) preferred_supplier: Option<PreferredSupplier>,
    /// Keep at least this much in stock; below it the article is proposed for reordering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) minimum_stock: Option<Quantity>,
    /// Each unit ships with its own serial number.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) serial_numbered: bool,
    /// Goods arrive in lots: which one went into a product is written down.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) lot_tracked: bool,
    /// The VAT rate invoices default to for this article; absent means the standard 19%.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) vat_percent: Option<Decimal>,
    /// The commodity code customs asks for, 6 to 11 digits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tariff_number: Option<String>,
    /// Where it was made, as an ISO 3166 country code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin_country: Option<String>,
    /// The weight of one piece without packaging.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) net_weight_kg: Option<Decimal>,
}

pub(crate) fn valid_tariff_number(number: &str) -> bool {
    (6..=11).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn valid_country(country: &str) -> bool {
    country.len() == 2 && country.bytes().all(|b| b.is_ascii_uppercase())
}

/// More than 0 and up to 1,000,000 kg, to the gram.
pub(crate) fn valid_weight(weight: &Decimal) -> bool {
    weight.is_positive()
        && weight.scale() <= 3
        && weight.units() <= 1_000_000 * 10i128.pow(u32::from(weight.scale()))
}

/// German VAT: the standard (19), reduced (7) or zero rate, in whole percent.
pub(crate) fn valid_vat_percent(percent: &Decimal) -> bool {
    percent.scale() == 0 && matches!(percent.units(), 0 | 7 | 19)
}

/// A minimum stock is an amount the warehouse can hold: whole pieces, or a measure with at most
/// three decimals, up to 1,000,000 of the unit.
pub(crate) fn valid_minimum_stock(quantity: &Quantity) -> bool {
    nabs_stock_steps::from_quantity(quantity, COUNT_UNIT).is_some_and(|steps| steps > 0)
}

/// Stored and returned commercial facts, with who changed them last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Commercial {
    #[serde(flatten)]
    pub(crate) facts: Facts,
    pub(crate) updated_at: String,
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) updated_by: Uuid,
}

fn validate_price(price: Option<&UnitPrice>) -> Result<(), &'static str> {
    let Some(price) = price else {
        return Ok(());
    };
    if price.amount.is_negative() {
        return Err("A price cannot be negative");
    }
    if price.currency.minor_digits().is_none() {
        return Err("Unsupported price currency");
    }
    Ok(())
}

/// The price for `quantity` units: that of the highest break it reaches, else the single price.
pub(crate) fn price_at<'a>(
    base: &'a UnitPrice,
    breaks: &'a [PriceBreak],
    quantity: &Decimal,
) -> &'a UnitPrice {
    breaks
        .iter()
        .rev()
        .find(|step| step.from.value.cmp(quantity).is_le())
        .map_or(base, |step| &step.price)
}

/// Breaks need the single price they refine; each starts above one unit and above the one
/// before, in the single price's unit and currency.
fn validate_breaks(base: Option<&UnitPrice>, breaks: &[PriceBreak]) -> Result<(), &'static str> {
    if breaks.is_empty() {
        return Ok(());
    }
    let Some(base) = base else {
        return Err("Price breaks need a price from the first unit");
    };
    if breaks.len() > MAX_PRICE_BREAKS {
        return Err("At most 10 price breaks per price");
    }
    let one = Decimal::new(1, 0).map_err(|_| "Invalid price break")?;
    let mut previous = one;
    for step in breaks {
        validate_price(Some(&step.price))?;
        if step.price.currency != base.currency
            || step.price.per.unit != base.per.unit
            || step.from.unit != base.per.unit
        {
            return Err("A price break uses the currency and unit of its price");
        }
        if step.from.value.cmp(&previous).is_le() {
            return Err("Price breaks start above one unit and ascend");
        }
        previous = step.from.value;
    }
    Ok(())
}

impl Facts {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        validate_price(self.sales_price.as_ref())?;
        validate_price(self.purchase_price.as_ref())?;
        validate_breaks(self.sales_price.as_ref(), &self.sales_price_breaks)?;
        validate_breaks(self.purchase_price.as_ref(), &self.purchase_price_breaks)?;
        if self.kind == Kind::Service {
            let service = |price: &Option<UnitPrice>| {
                price
                    .as_ref()
                    .is_none_or(|price| service_unit(price.per.unit.as_str()))
            };
            if !service(&self.sales_price) || !service(&self.purchase_price) {
                return Err("A service is priced per hour (unit H) or as a flat rate (unit LS)");
            }
            if self.preferred_supplier.is_some() {
                return Err("A service is not bought: it has no preferred supplier");
            }
            if self.minimum_stock.is_some() {
                return Err("A service is not stocked: it has no minimum stock");
            }
            if self.serial_numbered {
                return Err("A service is not shipped: it has no serial numbers");
            }
            if self.lot_tracked {
                return Err("A service is not shipped: it has no lots");
            }
            if self.tariff_number.is_some()
                || self.origin_country.is_some()
                || self.net_weight_kg.is_some()
            {
                return Err("A service is not shipped: it has no customs facts");
            }
        }
        if self
            .vat_percent
            .as_ref()
            .is_some_and(|percent| !valid_vat_percent(percent))
        {
            return Err("VAT rate must be 19, 7 or 0 percent");
        }
        if !self
            .tariff_number
            .as_deref()
            .is_none_or(valid_tariff_number)
        {
            return Err("Customs tariff number must be 6 to 11 digits");
        }
        if !self.origin_country.as_deref().is_none_or(valid_country) {
            return Err("Country of origin must be a two-letter code such as DE");
        }
        if !self.net_weight_kg.as_ref().is_none_or(valid_weight) {
            return Err("Net weight must be more than 0 and up to 1000000 kg, to the gram");
        }
        if self
            .minimum_stock
            .as_ref()
            .is_some_and(|minimum| !valid_minimum_stock(minimum))
        {
            return Err(
                "Minimum stock must be more than 0 and up to 1000000: whole pieces (EA), other units with at most three decimals",
            );
        }
        if let Some(supplier) = &self.preferred_supplier {
            if supplier.partner_id.is_nil() {
                return Err("Invalid preferred supplier");
            }
            if supplier.lead_time_days > MAX_LEAD_TIME_DAYS {
                return Err("Lead time must be between 0 and 365 days");
            }
            if supplier
                .supplier_article_number
                .as_deref()
                .is_some_and(|number| !valid_supplier_article_number(number))
            {
                return Err(
                    "Supplier article number must be 1 to 64 characters without surrounding spaces",
                );
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetCommercial {
    expected_revision: u32,
    kind: Kind,
    sales_price: Option<UnitPrice>,
    /// Absent or `null` clears it; from someone who may not see purchase prices it keeps it.
    purchase_price: Option<UnitPrice>,
    preferred_supplier: Option<PreferredSupplier>,
    /// Absent keeps the stored breaks while their price stays; `[]` or `null` clears them.
    #[serde(default, deserialize_with = "present")]
    sales_price_breaks: Option<Option<Vec<PriceBreak>>>,
    /// Like `sales_price_breaks`, for the purchase price.
    #[serde(default, deserialize_with = "present")]
    purchase_price_breaks: Option<Option<Vec<PriceBreak>>>,
    /// Absent keeps the stored minimum stock, so a client that does not know the field
    /// cannot clear it; `null` clears it.
    #[serde(default, deserialize_with = "present")]
    minimum_stock: Option<Option<Quantity>>,
    /// Absent keeps the stored flag, like `minimum_stock`.
    #[serde(default)]
    serial_numbered: Option<bool>,
    #[serde(default)]
    lot_tracked: Option<bool>,
    /// Absent keeps the stored rate; `null` resets it to the standard rate.
    #[serde(default, deserialize_with = "present")]
    vat_percent: Option<Option<Decimal>>,
    /// Absent keeps what is stored, `null` clears it; the next two likewise.
    #[serde(default, deserialize_with = "present")]
    tariff_number: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    origin_country: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    net_weight_kg: Option<Option<Decimal>>,
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(input).map(Some)
}

/// Whether the command sets a purchase price or its breaks.
fn names_purchase_price(command: &SetCommercial) -> bool {
    command.purchase_price.is_some()
        || command
            .purchase_price_breaks
            .iter()
            .flatten()
            .any(|breaks| !breaks.is_empty())
}

async fn set(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Extension(sees): Extension<SeesPurchasePrices>,
    Path(id): Path<String>,
    body: Result<Json<SetCommercial>, JsonRejection>,
) -> Response {
    let Some(id) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    let Json(mut command) = match body {
        Ok(body) => body,
        Err(rejection) => return problem(rejection.status(), "Invalid JSON request"),
    };
    let hidden = !sees.0;
    if hidden && names_purchase_price(&command) {
        return problem(
            StatusCode::FORBIDDEN,
            "Setting a purchase price needs the permission master-data.purchase-price.read",
        );
    }
    if command.expected_revision == 0 || command.expected_revision == u32::MAX {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid expected revision",
        );
    }
    let stored = if hidden
        || command.minimum_stock.is_none()
        || command.serial_numbered.is_none()
        || command.lot_tracked.is_none()
        || command.vat_percent.is_none()
        || command.tariff_number.is_none()
        || command.origin_country.is_none()
        || command.net_weight_kg.is_none()
        || command.sales_price_breaks.is_none()
        || command.purchase_price_breaks.is_none()
    {
        match store.get(scope, id).await {
            Ok(Some(article)) => article.commercial.map(|commercial| commercial.facts),
            Ok(None) => return problem(StatusCode::NOT_FOUND, "Article not found"),
            Err(error) => return unavailable("set_article_commercial", error),
        }
    } else {
        None
    };
    // Whoever may not see the purchase price cannot clear it either: it stays with its breaks.
    if hidden {
        command.purchase_price = stored.as_ref().and_then(|f| f.purchase_price.clone());
        command.purchase_price_breaks = None;
    }
    if let Some(Some(minimum)) = &command.minimum_stock {
        match crate::article_unit_roles::stock(&store, scope, id).await {
            Ok(stock) if stock.unit == minimum.unit.as_str() => {}
            Ok(stock) => {
                return Problem::new(StatusCode::UNPROCESSABLE_ENTITY)
                    .with_detail(format!(
                        "The article is counted in {0}. Give its minimum stock in {0}.",
                        stock.unit
                    ))
                    .into_response();
            }
            Err(error) => return unavailable("set_article_commercial_units", error),
        }
    }
    // Kept breaks go with a price that is still set; a cleared price clears them.
    let breaks = |sent: Option<Option<Vec<PriceBreak>>>,
                  price: &Option<UnitPrice>,
                  kept: fn(&Facts) -> &Vec<PriceBreak>| match sent {
        Some(sent) => sent.unwrap_or_default(),
        None if price.is_some() => stored.as_ref().map(kept).cloned().unwrap_or_default(),
        None => Vec::new(),
    };
    // An article that becomes a service is not shipped any more.
    let shipped = (command.kind != Kind::Service).then_some(());
    let facts = Facts {
        kind: command.kind,
        sales_price_breaks: breaks(command.sales_price_breaks, &command.sales_price, |f| {
            &f.sales_price_breaks
        }),
        purchase_price_breaks: breaks(
            command.purchase_price_breaks,
            &command.purchase_price,
            |f| &f.purchase_price_breaks,
        ),
        sales_price: command.sales_price,
        purchase_price: command.purchase_price,
        preferred_supplier: command.preferred_supplier,
        minimum_stock: command.minimum_stock.unwrap_or_else(|| {
            stored
                .as_ref()
                .and_then(|stored| stored.minimum_stock.clone())
        }),
        serial_numbered: command
            .serial_numbered
            .unwrap_or_else(|| stored.as_ref().is_some_and(|stored| stored.serial_numbered)),
        lot_tracked: command
            .lot_tracked
            .unwrap_or_else(|| stored.as_ref().is_some_and(|stored| stored.lot_tracked)),
        vat_percent: command
            .vat_percent
            .unwrap_or_else(|| stored.as_ref().and_then(|stored| stored.vat_percent)),
        tariff_number: command.tariff_number.unwrap_or_else(|| {
            let stored = shipped.and(stored.as_ref());
            stored.and_then(|stored| stored.tariff_number.clone())
        }),
        origin_country: command.origin_country.unwrap_or_else(|| {
            let stored = shipped.and(stored.as_ref());
            stored.and_then(|stored| stored.origin_country.clone())
        }),
        net_weight_kg: command.net_weight_kg.unwrap_or_else(|| {
            let stored = shipped.and(stored.as_ref());
            stored.and_then(|stored| stored.net_weight_kg)
        }),
    };
    if let Err(detail) = facts.validate() {
        let without = Facts {
            purchase_price: None,
            purchase_price_breaks: Vec::new(),
            ..facts
        };
        // The person cannot see what stands in the way, so the answer names it.
        let detail = if hidden && without.validate().is_ok() {
            "The article has a purchase price that does not fit this change; ask someone who may see purchase prices"
        } else {
            detail
        };
        return problem(StatusCode::UNPROCESSABLE_ENTITY, detail);
    }
    // A service with configured units is counted and priced in its stock unit (H or LS).
    if facts.kind == Kind::Service {
        match crate::article_unit_roles::stock_unit(&store, scope, id).await {
            Ok(Some(unit))
                if !service_unit(&unit)
                    || [&facts.sales_price, &facts.purchase_price]
                        .into_iter()
                        .flatten()
                        .any(|price| price.per.unit.as_str() != unit) =>
            {
                return problem(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "A service is priced in its unit: hours (H) or a flat rate (LS)",
                );
            }
            Ok(_) => {}
            Err(error) => return unavailable("set_article_commercial_units", error),
        }
    }
    let commercial = Commercial {
        facts,
        updated_at: crate::article_management::now(),
        updated_by: scope.actor,
    };
    timeout(
        DEADLINE,
        apply(
            &store,
            scope,
            id,
            command.expected_revision,
            commercial,
            sees,
        ),
    )
    .await
    .unwrap_or_else(|error| {
        unavailable(
            "set_article_commercial",
            mongodb::error::Error::custom(error),
        )
    })
}

pub(crate) async fn apply(
    store: &Store,
    scope: Scope,
    id: Uuid,
    expected_revision: u32,
    commercial: Commercial,
    sees: SeesPurchasePrices,
) -> Response {
    const OPERATION: &str = "set_article_commercial";
    if let Some(supplier) = &commercial.facts.preferred_supplier {
        // Partners are never deleted and roles are only added, so the check stays true.
        match partners::is_supplier(store, scope, supplier.partner_id).await {
            Ok(true) => {}
            // An absent or foreign Article answers 404 whatever the supplier.
            Ok(false) => {
                return match store.get(scope, id).await {
                    Ok(Some(_)) => problem(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "Preferred supplier must be a supplier of this company",
                    ),
                    Ok(None) => problem(StatusCode::NOT_FOUND, "Article not found"),
                    Err(error) => unavailable(OPERATION, error),
                };
            }
            Err(error) => return unavailable(OPERATION, error),
        }
    }
    let encoded = match to_bson(&commercial) {
        Ok(encoded) => encoded,
        Err(_) => {
            return problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Cannot encode Article commercial facts",
            );
        }
    };
    let mut filter = Store::scoped_id(scope, id);
    filter.insert("revision", i64::from(expected_revision));
    let updated = store
        .articles()
        .find_one_and_update(
            filter,
            doc! { "$set": { "commercial": encoded }, "$inc": { "revision": 1 } },
        )
        .return_document(mongodb::options::ReturnDocument::After)
        .await;
    match updated {
        Ok(Some(article)) => match ArticleView::read(store, article, sees).await {
            Ok(view) => Json(view).into_response(),
            Err(error) => unavailable(OPERATION, error),
        },
        Ok(None) => match store.get(scope, id).await {
            Ok(Some(_)) => problem(StatusCode::CONFLICT, "Article revision no longer matches"),
            Ok(None) => problem(StatusCode::NOT_FOUND, "Article not found"),
            Err(error) => unavailable(OPERATION, error),
        },
        Err(error) => unavailable(OPERATION, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn facts(value: serde_json::Value) -> Facts {
        serde_json::from_value(value).unwrap()
    }

    fn price(amount: &str, currency: &str) -> serde_json::Value {
        json!({"amount": amount, "currency": currency, "per": {"value": "1", "unit": "EA"}})
    }

    #[test]
    fn accepts_a_bought_in_part_with_prices_supplier_and_lead_time() {
        let part = facts(json!({
            "kind": "bought_in_part",
            "sales_price": price("12.5", "EUR"),
            "purchase_price": {"amount": "0.4525", "currency": "EUR", "per": {"value": "100", "unit": "EA"}},
            "preferred_supplier": {"partner_id": Uuid::from_u128(7).to_string(), "lead_time_days": 14},
        }));
        assert_eq!(part.validate(), Ok(()));
        let machine = facts(json!({"kind": "machine"}));
        assert_eq!(machine.validate(), Ok(()));
    }

    #[test]
    fn a_service_is_priced_per_hour_and_never_bought() {
        let hourly = json!({"amount": "95", "currency": "EUR", "per": {"value": "1", "unit": "H"}});
        let service =
            facts(json!({"kind": "service", "sales_price": hourly, "purchase_price": hourly}));
        assert_eq!(service.validate(), Ok(()));
        let flat = json!({"amount": "450", "currency": "EUR", "per": {"value": "1", "unit": "LS"}});
        assert_eq!(
            facts(json!({"kind": "service", "sales_price": flat})).validate(),
            Ok(())
        );
        assert_eq!(facts(json!({"kind": "service"})).validate(), Ok(()));
        for invalid in [
            json!({"kind": "service", "sales_price": price("95", "EUR")}),
            json!({"kind": "service", "purchase_price": price("95", "EUR")}),
            json!({"kind": "service", "preferred_supplier": {
                "partner_id": Uuid::from_u128(7).to_string(), "lead_time_days": 1}}),
        ] {
            assert!(facts(invalid.clone()).validate().is_err(), "{invalid}");
        }
    }

    #[test]
    fn price_breaks_ascend_above_one_unit_in_the_price_currency_and_unit() {
        let step = |from: &str, amount: &str| json!({"from": {"value": from, "unit": "EA"}, "price": price(amount, "EUR")});
        let with = |breaks: serde_json::Value| {
            facts(
                json!({"kind": "bought_in_part", "sales_price": price("11.2", "EUR"),
                "purchase_price": price("8", "EUR"),
                "sales_price_breaks": breaks.clone(), "purchase_price_breaks": breaks}),
            )
            .validate()
        };
        assert_eq!(with(json!([step("10", "10.5"), step("50", "9.8")])), Ok(()));
        let mut dollars = step("10", "10.5");
        dollars["price"]["currency"] = "USD".into();
        let mut kilos = step("10", "10.5");
        kilos["from"]["unit"] = "KG".into();
        for wrong in [
            json!([step("1", "10.5")]),
            json!([step("50", "9.8"), step("10", "10.5")]),
            json!([step("10", "9.8"), step("10", "9.5")]),
            json!([step("10", "-1")]),
            json!([dollars]),
            json!([kilos]),
            json!(
                (2..13)
                    .map(|n| step(&n.to_string(), "1"))
                    .collect::<Vec<_>>()
            ),
        ] {
            assert!(with(wrong.clone()).is_err(), "{wrong}");
        }
        let unpriced = facts(json!({"kind": "spare_part",
            "sales_price_breaks": [step("10", "1")]}));
        assert!(unpriced.validate().is_err());
        let plain = facts(json!({"kind": "machine"}));
        assert!(
            serde_json::to_value(&plain)
                .unwrap()
                .get("sales_price_breaks")
                .is_none()
        );
    }

    #[test]
    fn a_vat_rate_is_19_7_or_0_percent() {
        let rate =
            |percent: &str| facts(json!({"kind": "spare_part", "vat_percent": percent})).validate();
        for valid in ["19", "7", "0"] {
            assert_eq!(rate(valid), Ok(()), "{valid}");
        }
        for wrong in ["16", "7.5", "100"] {
            assert!(rate(wrong).is_err(), "{wrong}");
        }
        let standard = facts(json!({"kind": "machine"}));
        assert_eq!(standard.vat_percent, None);
        assert!(
            serde_json::to_value(&standard)
                .unwrap()
                .get("vat_percent")
                .is_none()
        );
    }

    #[test]
    fn a_minimum_stock_is_an_amount_of_stock_and_never_on_a_service() {
        let spare = |minimum: serde_json::Value| {
            facts(json!({"kind": "spare_part", "minimum_stock": minimum})).validate()
        };
        assert_eq!(spare(json!({"value": "20", "unit": "EA"})), Ok(()));
        assert_eq!(spare(json!({"value": "2.35", "unit": "M"})), Ok(()));
        for wrong in [
            json!({"value": "0", "unit": "EA"}),
            json!({"value": "2.5", "unit": "EA"}),
            json!({"value": "0.0005", "unit": "KG"}),
            json!({"value": "1000001", "unit": "EA"}),
        ] {
            assert!(spare(wrong.clone()).is_err(), "{wrong}");
        }
        let service = facts(json!({"kind": "service",
            "minimum_stock": {"value": "1", "unit": "EA"}}));
        assert_eq!(
            service.validate(),
            Err("A service is not stocked: it has no minimum stock")
        );
    }

    #[test]
    fn a_serial_numbered_article_is_goods_and_stored_only_when_set() {
        let machine = facts(json!({"kind": "machine", "serial_numbered": true}));
        assert_eq!(machine.validate(), Ok(()));
        assert_eq!(
            mongodb::bson::to_document(&machine)
                .unwrap()
                .get_bool("serial_numbered"),
            Ok(true)
        );
        let plain = facts(json!({"kind": "machine"}));
        assert!(!plain.serial_numbered);
        assert!(
            !mongodb::bson::to_document(&plain)
                .unwrap()
                .contains_key("serial_numbered")
        );
        assert!(
            facts(json!({"kind": "service", "serial_numbered": true}))
                .validate()
                .is_err()
        );
    }

    #[test]
    fn rejects_negative_or_unknown_currency_prices_and_long_lead_times() {
        for invalid in [
            json!({"kind": "spare_part", "sales_price": price("-1", "EUR")}),
            json!({"kind": "spare_part", "purchase_price": price("1", "XYZ")}),
            json!({"kind": "bought_in_part", "preferred_supplier": {
                "partner_id": Uuid::from_u128(7).to_string(), "lead_time_days": 366}}),
            json!({"kind": "bought_in_part", "preferred_supplier": {
                "partner_id": Uuid::nil().to_string(), "lead_time_days": 1}}),
        ] {
            assert!(facts(invalid).validate().is_err());
        }
    }

    #[test]
    fn a_supplier_article_number_is_optional_plain_text() {
        let with = |number: &str| {
            facts(json!({"kind": "bought_in_part", "preferred_supplier": {
                "partner_id": Uuid::from_u128(7).to_string(), "lead_time_days": 3,
                "supplier_article_number": number}}))
        };
        for valid in ["4711-B", "Ä 12/3", &"x".repeat(64)] {
            assert_eq!(with(valid).validate(), Ok(()), "{valid}");
        }
        for invalid in ["", " 4711", "4711 ", "47\n11", &"x".repeat(65)] {
            assert!(with(invalid).validate().is_err(), "{invalid:?}");
        }
        let plain = facts(json!({"kind": "bought_in_part", "preferred_supplier": {
            "partner_id": Uuid::from_u128(7).to_string(), "lead_time_days": 3}}));
        let stored = mongodb::bson::to_document(&plain).unwrap();
        assert!(
            !stored
                .get_document("preferred_supplier")
                .unwrap()
                .contains_key("supplier_article_number")
        );
    }

    #[test]
    fn rejects_json_numbers_zero_bases_and_unknown_shapes() {
        for invalid in [
            json!({"kind": "tool"}),
            json!({"kind": "machine", "sales_price": {"amount": 12.5, "currency": "EUR", "per": {"value": "1", "unit": "EA"}}}),
            json!({"kind": "machine", "sales_price": {"amount": "12.5", "currency": "EUR", "per": {"value": "0", "unit": "EA"}}}),
            json!({"kind": "machine", "sales_price": {"amount": "12.5", "currency": "EUR", "per": {"value": "1", "unit": "ea"}}}),
            json!({"kind": "bought_in_part", "preferred_supplier": {
                "partner_id": Uuid::from_u128(7).to_string(), "lead_time_days": -1}}),
            json!({"kind": "bought_in_part", "preferred_supplier": {
                "partner_id": Uuid::from_u128(7).to_string(), "lead_time_days": 1, "tenant_id": "x"}}),
        ] {
            assert!(serde_json::from_value::<Facts>(invalid).is_err());
        }
    }

    #[test]
    fn stored_facts_round_trip_through_bson_with_canonical_text() {
        let commercial = Commercial {
            facts: facts(json!({
                "kind": "spare_part",
                "sales_price": price("12.5", "EUR"),
                "preferred_supplier": {"partner_id": Uuid::from_u128(9).to_string(), "lead_time_days": 0},
            })),
            updated_at: "2026-12-14T00:00:00Z".into(),
            updated_by: Uuid::from_u128(1),
        };
        let stored = mongodb::bson::to_document(&commercial).unwrap();
        assert_eq!(
            stored
                .get_document("sales_price")
                .unwrap()
                .get_str("amount"),
            Ok("12.5")
        );
        assert_eq!(
            stored
                .get_document("preferred_supplier")
                .unwrap()
                .get_str("partner_id"),
            Ok(Uuid::from_u128(9).to_string().as_str())
        );
        let read: Commercial = mongodb::bson::from_document(stored).unwrap();
        assert_eq!(read, commercial);
        assert_eq!(
            serde_json::to_value(&read).unwrap()["sales_price"],
            price("12.5", "EUR")
        );
    }
}
