//! Article rows of a spreadsheet import, matched by SKU. A new SKU is registered (active) like
//! `POST /v1/articles:register`; a different name renames it; kind, prices and preferred supplier
//! and minimum stock are changed like `set-commercial`. An empty cell or a missing column keeps the stored value,
//! so re-importing an export with gaps loses nothing; only the marker `-` in a price or
//! `supplier_code` cell clears that value. `supplier_article_number` belongs to the preferred
//! supplier: an empty cell keeps the stored number while the supplier stays the same, and
//! `lead_time_days` alone is that supplier's. Other systems write 0 where nothing is entered: a
//! minimum stock of 0 is none, a weight or tariff number of 0 is like an empty cell. Where the
//! purchase price is quoted in another way than the sales price, `purchase_currency`,
//! `purchase_price_per` and `purchase_unit` say so.
//! `stock_unit` says what a new article is counted in, pieces when it is missing; `minimum_stock`
//! is an amount of it. For an article that is already there it only has to agree.
//! `class` and `attributes` (`Nennleistung: 2 kW; Spannung: 400 V`) name what the company has
//! already defined; `tags` are added to the ones the Article has.
use super::{Report, Rights, Row, Status, decimal, repeated, whole};
use crate::{
    article_commercial::{self, Commercial, Facts, Kind, PreferredSupplier, PriceBreak},
    article_unit_roles::{self, COUNT_UNIT, RegisterUnits, StockUnit},
    classification::{self, Change, Classes, Planned},
    countries,
    domain::{Article, RegisterArticle, Scope, validate_article_name, validate_sku},
    export::KINDS,
    http::SeesPurchasePrices,
    partners::import::Named,
    store::{InsertError, Store},
};
use axum::http::StatusCode;
use mongodb::bson::doc;
use nabs_values::{Currency, Decimal, Quantity, STANDARD_UNITS, UnitPrice};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(crate) const COLUMNS: &[&str] = &[
    "sku",
    "name",
    "kind",
    "unit",
    "stock_unit",
    "currency",
    "sales_price",
    "purchase_price",
    "price_per",
    "supplier_code",
    "lead_time_days",
    "minimum_stock",
    "vat_percent",
    "supplier_article_number",
    "purchase_currency",
    "purchase_price_per",
    "purchase_unit",
    "tariff_number",
    "origin_country",
    "net_weight_kg",
    "class",
    "attributes",
    "tags",
];

const PURCHASE_PRICE_REFUSED: &str =
    "purchase_price: you may not see or change purchase prices; leave this column out";

const RENAME_REFUSED: &str =
    "name: this Article exists under another name, and you may not rename Articles";
const UNITS_REFUSED: &str =
    "stock_unit: you may not set the units of an article; leave this column out";
const CLASSES_REFUSED: &str =
    "class: you may not assign classes and attributes; leave these columns out";
const TAGS_REFUSED: &str = "tags: you may not tag articles; leave this column out";

/// The marker that clears a price or the preferred supplier.
pub(crate) const CLEAR: &str = "-";

/// A value before and after the row; `None` where there is none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Shift<T> {
    #[serde(default = "nothing", skip_serializing_if = "Option::is_none")]
    before: Option<T>,
    #[serde(default = "nothing", skip_serializing_if = "Option::is_none")]
    after: Option<T>,
}

const fn nothing<T>() -> Option<T> {
    None
}

impl<T: PartialEq> Shift<T> {
    fn between(before: Option<T>, after: Option<T>) -> Option<Self> {
        (before != after).then_some(Self { before, after })
    }
}

/// How an Article is bought, as far as a row changes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Purchase {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) price: Option<Shift<UnitPrice>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supplier: Option<Shift<Named>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lead_time_days: Option<Shift<u16>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supplier_article_number: Option<Shift<String>>,
}

impl Purchase {
    fn between(
        before: Option<&Facts>,
        after: Option<&Facts>,
        partners: &BTreeMap<Uuid, Named>,
    ) -> Option<Self> {
        let price = |facts: Option<&Facts>| facts?.purchase_price.clone();
        let supplier = |facts: Option<&Facts>| facts?.preferred_supplier.clone();
        let (old, new) = (supplier(before), supplier(after));
        let named = |supplier: &Option<PreferredSupplier>| {
            partners.get(&supplier.as_ref()?.partner_id).cloned()
        };
        let days = |supplier: &Option<PreferredSupplier>| Some(supplier.as_ref()?.lead_time_days);
        let number = |supplier: &Option<PreferredSupplier>| {
            supplier.as_ref()?.supplier_article_number.clone()
        };
        let purchase = Self {
            price: Shift::between(price(before), price(after)),
            supplier: Shift::between(named(&old), named(&new)),
            lead_time_days: Shift::between(days(&old), days(&new)),
            supplier_article_number: Shift::between(number(&old), number(&new)),
        };
        (purchase.price.is_some()
            || purchase.supplier.is_some()
            || purchase.lead_time_days.is_some()
            || purchase.supplier_article_number.is_some())
        .then_some(purchase)
    }
}

/// A tag a row adds; `new` when no Article has it and the company's list does not name it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AddedTag {
    name: String,
    new: bool,
}

/// One commercial value as a row asks for it.
#[derive(Clone, Debug, PartialEq)]
enum Cell<T> {
    /// Empty cell or no column: the stored value stays.
    Keep,
    Clear,
    Set(T),
}

impl<T: Clone> Cell<T> {
    fn over(&self, stored: Option<&T>) -> Option<T> {
        match self {
            Self::Keep => stored.cloned(),
            Self::Clear => None,
            Self::Set(value) => Some(value.clone()),
        }
    }
}

/// The commercial values a row names; everything else stays as stored.
#[derive(Clone, Debug, PartialEq)]
struct Patch {
    kind: Option<Kind>,
    sales_price: Cell<UnitPrice>,
    purchase_price: Cell<UnitPrice>,
    preferred_supplier: Cell<PreferredSupplier>,
    supplier_article_number: Cell<String>,
    minimum_stock: Cell<Quantity>,
    vat_percent: Cell<Decimal>,
    tariff_number: Cell<String>,
    origin_country: Cell<String>,
    net_weight_kg: Cell<Decimal>,
}

impl Patch {
    /// The facts after the row, or `None` when the row sets none and none are stored.
    fn over(&self, stored: Option<&Facts>) -> Result<Option<Facts>, String> {
        let sets = [
            matches!(self.sales_price, Cell::Set(_)),
            matches!(self.purchase_price, Cell::Set(_)),
            matches!(self.preferred_supplier, Cell::Set(_)),
            matches!(self.supplier_article_number, Cell::Set(_)),
            matches!(self.minimum_stock, Cell::Set(_)),
            matches!(self.vat_percent, Cell::Set(_)),
            matches!(self.tariff_number, Cell::Set(_)),
            matches!(self.origin_country, Cell::Set(_)),
            matches!(self.net_weight_kg, Cell::Set(_)),
        ];
        // A plain list with prices and no kind is a list of goods.
        let Some(kind) = self
            .kind
            .or(stored.map(|stored| stored.kind))
            .or(sets.contains(&true).then_some(Kind::Goods))
        else {
            return Ok(None);
        };
        let stored_supplier = stored.and_then(|stored| stored.preferred_supplier.as_ref());
        let mut preferred_supplier = self.preferred_supplier.over(stored_supplier);
        match preferred_supplier.as_mut() {
            Some(supplier) => {
                let same = stored_supplier
                    .filter(|stored| stored.partner_id == supplier.partner_id)
                    .and_then(|stored| stored.supplier_article_number.as_ref());
                supplier.supplier_article_number = self.supplier_article_number.over(same);
            }
            None if matches!(self.supplier_article_number, Cell::Set(_)) => {
                return Err("A supplier article number needs a preferred supplier".to_owned());
            }
            None => {}
        }
        let sales_price = self
            .sales_price
            .over(stored.and_then(|stored| stored.sales_price.as_ref()));
        let purchase_price = self
            .purchase_price
            .over(stored.and_then(|stored| stored.purchase_price.as_ref()));
        // Quantity breaks are not imported; stored ones stay while their price does.
        let kept = |price: &Option<UnitPrice>, breaks: fn(&Facts) -> &Vec<PriceBreak>| {
            stored
                .filter(|_| price.is_some())
                .map(breaks)
                .cloned()
                .unwrap_or_default()
        };
        let facts = Facts {
            kind,
            sales_price_breaks: kept(&sales_price, |stored| &stored.sales_price_breaks),
            purchase_price_breaks: kept(&purchase_price, |stored| &stored.purchase_price_breaks),
            sales_price,
            purchase_price,
            // Not imported; a row that names another preferred supplier takes it off this list.
            further_suppliers: stored
                .map(|stored| stored.others(preferred_supplier.as_ref()))
                .filter(|_| kind != Kind::Service)
                .unwrap_or_default(),
            preferred_supplier,
            minimum_stock: self
                .minimum_stock
                .over(stored.and_then(|stored| stored.minimum_stock.as_ref())),
            serial_numbered: stored.is_some_and(|stored| stored.serial_numbered),
            lot_tracked: stored.is_some_and(|stored| stored.lot_tracked),
            vat_percent: self
                .vat_percent
                .over(stored.and_then(|stored| stored.vat_percent.as_ref())),
            tariff_number: self
                .tariff_number
                .over(stored.and_then(|stored| stored.tariff_number.as_ref())),
            origin_country: self
                .origin_country
                .over(stored.and_then(|stored| stored.origin_country.as_ref())),
            net_weight_kg: self
                .net_weight_kg
                .over(stored.and_then(|stored| stored.net_weight_kg.as_ref())),
        };
        facts.validate().map_err(str::to_owned)?;
        Ok(Some(facts))
    }
}

#[derive(Debug)]
struct Wanted {
    sku: String,
    name: String,
    commercial: Patch,
    tags: Vec<String>,
    /// What the article is counted in.
    stock_unit: String,
}

fn key(row: &Row) -> String {
    row.get("sku").unwrap_or_default().to_uppercase()
}

/// A kind by its code or by the word an export writes.
fn kind(text: &str) -> Option<Kind> {
    let code = text.to_lowercase().replace([' ', '-'], "_");
    let code = KINDS
        .iter()
        .find(|(_, word)| {
            [word.en, word.de]
                .iter()
                .any(|word| super::name(word) == code)
        })
        .map_or(code.as_str(), |(code, _)| code);
    match code {
        "goods" | "ware" | "artikel" => Some(Kind::Goods),
        "machine" => Some(Kind::Machine),
        "spare_part" => Some(Kind::SparePart),
        "bought_in_part" => Some(Kind::BoughtInPart),
        "service" => Some(Kind::Service),
        _ => None,
    }
}

/// The code of a unit given by its code or, for a standard unit, by its name ("Stück", "Piece");
/// pieces also by what other programs write.
pub(crate) fn unit(text: &str, registered: &[String]) -> Option<String> {
    let text = text.to_lowercase();
    STANDARD_UNITS
        .iter()
        .find(|unit| {
            [unit.code, unit.name_de, unit.name_en]
                .iter()
                .any(|name| name.to_lowercase() == text)
        })
        .map(|unit| unit.code.to_owned())
        .or_else(|| {
            registered
                .iter()
                .find(|code| code.eq_ignore_ascii_case(&text))
                .cloned()
        })
        .or_else(|| {
            ["stk", "stck", "st", "pcs", "pc", "pce"]
                .contains(&text.trim_end_matches('.'))
                .then(|| "EA".to_owned())
        })
}

/// What the row's article is counted in: as stored, or for a new one as the row says.
fn stock_unit(
    row: &Row,
    stored: Option<&str>,
    units: &[String],
    rights: Rights,
) -> Result<String, String> {
    let Some(text) = row.get("stock_unit") else {
        return Ok(stored.unwrap_or(COUNT_UNIT).to_owned());
    };
    let Some(named) = unit(text, units) else {
        return Err("stock_unit: a known unit such as EA, M or KG".to_owned());
    };
    match stored {
        Some(stored) if stored != named => Err(format!(
            "stock_unit: the article is counted in {stored}; change its unit on the article"
        )),
        None if named != COUNT_UNIT && !rights.units => Err(UNITS_REFUSED.to_owned()),
        _ => Ok(named),
    }
}

/// The amount of a price cell that repeats its currency, as spreadsheets write formatted cells:
/// `1.129,90 €` or `EUR 12.50`. Another currency than the row's stays and is refused.
fn without_currency<'a>(cell: &'a str, currency: &str) -> &'a str {
    let sign = if currency == "EUR" { "€" } else { currency };
    [sign, currency]
        .into_iter()
        .find_map(|sign| cell.strip_suffix(sign).or(cell.strip_prefix(sign)))
        .unwrap_or(cell)
}

/// The row as wanted, with the preferred supplier resolved by its partner code. `stored_unit` is
/// what an article that is already there is counted in.
fn wanted(
    row: &Row,
    current: Option<&Article>,
    stored_unit: Option<&str>,
    suppliers: &BTreeMap<String, Uuid>,
    units: &[String],
    rights: Rights,
) -> Result<Wanted, Vec<String>> {
    let mut errors = Vec::new();
    // Refused, not compared: "unchanged" would tell the stored price.
    if !rights.purchase_prices && row.get("purchase_price").is_some() {
        errors.push(PURCHASE_PRICE_REFUSED.to_owned());
    }
    let tags = match row.get("tags") {
        None => Vec::new(),
        Some(text) => {
            let tags: Option<Vec<String>> = text
                .split([',', ';', '\n'])
                .filter(|tag| !tag.trim().is_empty())
                .map(nabs_record_tags::normalize)
                .collect();
            tags.unwrap_or_else(|| {
                errors.push("tags: up to 40 characters each, separated by commas".to_owned());
                Vec::new()
            })
        }
    };
    let sku = key(row);
    if let Err(rule) = validate_sku(&sku) {
        errors.push(format!("sku: {rule}"));
    }
    // Like every other empty cell: the name stays.
    let name = row
        .get("name")
        .or(current.map(|current| current.name.as_str()))
        .unwrap_or_default()
        .to_owned();
    if name.is_empty() && validate_sku(&sku).is_ok() {
        // Mostly a price list with a number that is not in the master data.
        errors.push("name: no Article has this number; a new one needs a name".to_owned());
    } else if let Err(rule) = validate_article_name(&name) {
        errors.push(format!("name: {rule}"));
    }
    let kind = match row.get("kind") {
        None => None,
        Some(text) => {
            let kind = kind(text);
            if kind.is_none() {
                errors
                    .push("kind: goods, machine, spare_part, bought_in_part or service".to_owned());
            }
            kind
        }
    };
    let stock_unit = stock_unit(row, stored_unit, units, rights).unwrap_or_else(|error| {
        errors.push(error);
        COUNT_UNIT.to_owned()
    });
    if kind == Some(Kind::Service)
        && stock_unit != COUNT_UNIT
        && !article_commercial::service_unit(&stock_unit)
    {
        errors.push("stock_unit: a service is counted in H or LS".to_owned());
    }
    // How a price is quoted: the columns of its own, else the shared ones.
    let quoted = |own: [&str; 3]| {
        let [currency, per, unit] = own;
        let unit = row.get(unit).or(row.get("unit")).unwrap_or(&stock_unit);
        let per = row.get(per).or(row.get("price_per")).unwrap_or("1");
        let per = decimal(per)
            .and_then(|per| Quantity::parse(&per, &self::unit(unit, units)?).ok())
            .filter(|per| per.value.is_positive());
        let currency = row.get(currency).or(row.get("currency"));
        // The books are kept in EUR; another currency is said in the file.
        (currency.unwrap_or("EUR").to_uppercase(), per)
    };
    let sales = quoted(["currency", "price_per", "unit"]);
    let purchase = quoted(["purchase_currency", "purchase_price_per", "purchase_unit"]);
    let mut price = |column: &str, (currency, per): &(String, Option<Quantity>)| match row
        .get(column)
    {
        None => Cell::Keep,
        Some(CLEAR) => Cell::Clear,
        Some(amount) => {
            let Some(per) = per else {
                let rule = "price_per and unit: a positive number per known unit such as EA";
                if !errors.iter().any(|error| error == rule) {
                    errors.push(rule.to_owned());
                }
                return Cell::Keep;
            };
            let price = (|| {
                let amount = decimal(without_currency(amount, currency))?.parse().ok()?;
                let currency: Currency = currency.parse().ok()?;
                UnitPrice::new(amount, currency, per.clone())
                    .ok()
                    .filter(|price| !price.amount.is_negative())
            })();
            match price {
                Some(price) => Cell::Set(price),
                None => {
                    errors.push(format!(
                        "{column}: a number with currency (EUR), up to 6 decimals and no thousands sign, or - to clear it"
                    ));
                    Cell::Keep
                }
            }
        }
    };
    let sales_price = price("sales_price", &sales);
    let purchase_price = price("purchase_price", &purchase);
    let stored_supplier = current
        .and_then(|current| current.commercial.as_ref())
        .and_then(|commercial| commercial.facts.preferred_supplier.as_ref());
    let preferred_supplier = match (row.get("supplier_code"), row.get("lead_time_days")) {
        (None, None) => Cell::Keep,
        (Some(CLEAR), None | Some(CLEAR)) => Cell::Clear,
        (None, Some(days)) if stored_supplier.is_none() && zero(days) => Cell::Keep,
        // The supplier stays and only delivers faster or slower.
        (None, Some(days)) if stored_supplier.is_some() && days != CLEAR => {
            match (stored_supplier, whole(days, 0..=365)) {
                (Some(stored), Some(lead_time_days)) => Cell::Set(PreferredSupplier {
                    lead_time_days,
                    ..stored.clone()
                }),
                _ => {
                    errors.push("lead_time_days: whole days 0-365".to_owned());
                    Cell::Keep
                }
            }
        }
        // The supplier it has: the lead time stays as well.
        (Some(code), None)
            if stored_supplier.is_some_and(|stored| {
                suppliers.get(&code.to_uppercase()) == Some(&stored.partner_id)
            }) =>
        {
            Cell::Keep
        }
        (Some(code), Some(days)) if code != CLEAR => {
            let partner_id = suppliers.get(&code.to_uppercase()).copied();
            if partner_id.is_none() {
                errors.push(format!(
                    "supplier_code: {} is not a supplier of this company",
                    code.to_uppercase()
                ));
            }
            let lead_time_days = whole(days, 0..=365);
            if lead_time_days.is_none() {
                errors.push("lead_time_days: whole days 0-365".to_owned());
            }
            match partner_id.zip(lead_time_days) {
                Some((partner_id, lead_time_days)) => Cell::Set(PreferredSupplier {
                    partner_id,
                    lead_time_days,
                    supplier_article_number: None,
                }),
                None => Cell::Keep,
            }
        }
        _ => {
            errors.push(
                "Give supplier_code and lead_time_days together, or - as supplier_code to clear it"
                    .to_owned(),
            );
            Cell::Keep
        }
    };
    let supplier_article_number = match row.get("supplier_article_number") {
        None => Cell::Keep,
        Some(CLEAR) => Cell::Clear,
        Some(number) if article_commercial::valid_supplier_article_number(number) => {
            Cell::Set(number.to_owned())
        }
        Some(_) => {
            errors
                .push("supplier_article_number: up to 64 characters, or - to clear it".to_owned());
            Cell::Keep
        }
    };
    let minimum_stock = match row.get("minimum_stock") {
        None => Cell::Keep,
        Some(text) if text == CLEAR || zero(text) => Cell::Clear,
        Some(text) => match decimal(text)
            .and_then(|value| Quantity::parse(&value, &stock_unit).ok())
            .filter(article_commercial::valid_minimum_stock)
        {
            Some(minimum) => Cell::Set(minimum),
            None => {
                errors.push(if stock_unit == COUNT_UNIT {
                    "minimum_stock: whole pieces from 1 to 1000000, or - to clear it".to_owned()
                } else {
                    format!(
                        "minimum_stock: up to 1000000 {stock_unit} with at most three decimals, or - to clear it"
                    )
                });
                Cell::Keep
            }
        },
    };
    let vat_percent = match row.get("vat_percent") {
        None => Cell::Keep,
        Some(CLEAR) => Cell::Clear,
        Some(text) => match decimal(text.trim_end_matches('%'))
            .and_then(|percent| percent.parse::<Decimal>().ok())
            .filter(article_commercial::valid_vat_percent)
        {
            Some(percent) => Cell::Set(percent),
            None => {
                errors.push("vat_percent: 19, 7 or 0, or - for the standard rate".to_owned());
                Cell::Keep
            }
        },
    };
    let mut customs =
        |column: &str, rule: &str, read: fn(&str) -> Option<String>| match row.get(column) {
            None => Cell::Keep,
            Some(CLEAR) => Cell::Clear,
            Some(text) if zero(text) => Cell::Keep,
            Some(text) => read(text).map_or_else(
                || {
                    errors.push(format!("{column}: {rule}, or - to clear it"));
                    Cell::Keep
                },
                Cell::Set,
            ),
        };
    let tariff_number = customs("tariff_number", "6 to 11 digits", |text| {
        let digits = text.replace([' ', '.'], "");
        article_commercial::valid_tariff_number(&digits).then_some(digits)
    });
    let origin_country = customs("origin_country", "two letters such as DE", |text| {
        let country = countries::code(text);
        article_commercial::valid_country(&country).then_some(country)
    });
    let net_weight_kg = customs(
        "net_weight_kg",
        "more than 0 and up to 1000000, to the gram",
        |text| {
            let weight = decimal(text)?.parse::<Decimal>().ok()?;
            article_commercial::valid_weight(&weight).then(|| weight.to_string())
        },
    );
    let net_weight_kg = match net_weight_kg {
        Cell::Set(weight) => weight.parse().map_or(Cell::Keep, Cell::Set),
        Cell::Clear => Cell::Clear,
        Cell::Keep => Cell::Keep,
    };
    let commercial = Patch {
        kind,
        sales_price,
        purchase_price,
        preferred_supplier,
        supplier_article_number,
        minimum_stock,
        vat_percent,
        tariff_number,
        origin_country,
        net_weight_kg,
    };
    if errors.is_empty() {
        Ok(Wanted {
            sku,
            name,
            commercial,
            tags,
            stock_unit,
        })
    } else {
        Err(errors)
    }
}

fn zero(text: &str) -> bool {
    decimal(text).as_deref() == Some("0")
}

/// The changed fields; a value the row clears is named `field: cleared`.
fn changes(
    current: Option<&Facts>,
    name: Option<&str>,
    wanted: &Wanted,
    facts: Option<&Facts>,
) -> Vec<String> {
    let mut changes = Vec::new();
    if name.is_some_and(|name| name != wanted.name) {
        changes.push("name".to_owned());
    }
    let Some(facts) = facts else {
        return changes;
    };
    if current.map(|current| current.kind) != Some(facts.kind) {
        changes.push("kind".to_owned());
    }
    let mut field = |name: &str, changed: bool, cleared: bool| {
        if changed {
            changes.push(if cleared {
                format!("{name}: cleared")
            } else {
                name.to_owned()
            });
        }
    };
    let sales = current.and_then(|current| current.sales_price.as_ref());
    field(
        "sales_price",
        sales != facts.sales_price.as_ref(),
        facts.sales_price.is_none(),
    );
    let purchase = current.and_then(|current| current.purchase_price.as_ref());
    field(
        "purchase_price",
        purchase != facts.purchase_price.as_ref(),
        facts.purchase_price.is_none(),
    );
    let supplier = current.and_then(|current| current.preferred_supplier.as_ref());
    let number = |supplier: Option<&PreferredSupplier>| {
        supplier.and_then(|supplier| supplier.supplier_article_number.clone())
    };
    let (old, new) = (number(supplier), number(facts.preferred_supplier.as_ref()));
    // A new number at the same supplier is only that.
    let same_supplier = supplier.map(|supplier| PreferredSupplier {
        supplier_article_number: new.clone(),
        ..supplier.clone()
    });
    field(
        "preferred_supplier",
        same_supplier != facts.preferred_supplier,
        facts.preferred_supplier.is_none(),
    );
    field(
        "supplier_article_number",
        old != new && facts.preferred_supplier.is_some(),
        new.is_none(),
    );
    let minimum = current.and_then(|current| current.minimum_stock.as_ref());
    field(
        "minimum_stock",
        minimum != facts.minimum_stock.as_ref(),
        facts.minimum_stock.is_none(),
    );
    field(
        "vat_percent",
        current.and_then(|current| current.vat_percent.as_ref()) != facts.vat_percent.as_ref(),
        facts.vat_percent.is_none(),
    );
    field(
        "tariff_number",
        current.and_then(|current| current.tariff_number.as_ref()) != facts.tariff_number.as_ref(),
        facts.tariff_number.is_none(),
    );
    field(
        "origin_country",
        current.and_then(|current| current.origin_country.as_ref())
            != facts.origin_country.as_ref(),
        facts.origin_country.is_none(),
    );
    field(
        "net_weight_kg",
        current.and_then(|current| current.net_weight_kg.as_ref()) != facts.net_weight_kg.as_ref(),
        facts.net_weight_kg.is_none(),
    );
    changes
}

const MEANWHILE: &str = "The Article changed meanwhile; import the file again";
const UNAVAILABLE: &str = "Master Data could not save this row";

async fn set_commercial(
    store: &Store,
    scope: Scope,
    id: Uuid,
    revision: u32,
    facts: Facts,
) -> Result<(), String> {
    // The answer is only read for its status.
    let sees = SeesPurchasePrices(false);
    let commercial = Commercial {
        facts,
        updated_at: crate::article_management::now(),
        updated_by: scope.actor,
    };
    match article_commercial::apply(store, scope, id, revision, commercial, sees)
        .await
        .status()
    {
        StatusCode::OK => Ok(()),
        StatusCode::CONFLICT => Err(MEANWHILE.to_owned()),
        StatusCode::UNPROCESSABLE_ENTITY => {
            Err("The preferred supplier is no longer a supplier".to_owned())
        }
        _ => Err(UNAVAILABLE.to_owned()),
    }
}

async fn register(
    store: &Store,
    scope: Scope,
    wanted: Wanted,
    facts: Option<Facts>,
) -> Result<Uuid, String> {
    let stock_unit = wanted.stock_unit;
    let article = Article::register(
        scope,
        RegisterArticle {
            sku: wanted.sku,
            name: wanted.name,
        },
    )
    .map_err(str::to_owned)?;
    let span_id = Uuid::new_v4().simple().to_string();
    let traceparent = format!("00-{}-{}-00", Uuid::new_v4().simple(), &span_id[..16]);
    let units = if stock_unit == COUNT_UNIT {
        None
    } else {
        let units = RegisterUnits::counted_in(StockUnit::new(&stock_unit));
        Some(units.resolve(scope, article.id).map_err(str::to_owned)?)
    };
    match store.insert(&article, &traceparent, units.as_ref()).await {
        Ok(()) => {}
        Err(InsertError::Conflict) => {
            return Err("The SKU was registered meanwhile; import the file again".to_owned());
        }
        Err(InsertError::Database(_)) => return Err(UNAVAILABLE.to_owned()),
    }
    if let Some(facts) = facts {
        set_commercial(store, scope, article.id, article.revision, facts).await?;
    }
    Ok(article.id)
}

async fn update(
    store: &Store,
    scope: Scope,
    current: &Article,
    wanted: Wanted,
    facts: Option<Facts>,
    changes: &[String],
) -> Result<(), String> {
    let mut revision = current.revision;
    if changes.iter().any(|change| change == "name") {
        match store
            .rename(scope, current.id, revision, &wanted.name)
            .await
        {
            Ok(Some(_)) => revision += 1,
            Ok(None) => return Err(MEANWHILE.to_owned()),
            Err(_) => return Err(UNAVAILABLE.to_owned()),
        }
    }
    match facts {
        Some(facts) if changes.iter().any(|change| change != "name") => {
            set_commercial(store, scope, current.id, revision, facts).await
        }
        _ => Ok(()),
    }
}

/// The class, attributes and tags of a row, after the Article itself is there.
async fn describe(
    store: &Store,
    scope: Scope,
    article: Uuid,
    planned: Option<Planned>,
    add: Vec<String>,
) -> Result<(), String> {
    if let Some(planned) = planned {
        match classification::save_planned(store, scope, article, planned).await {
            Ok(()) => {}
            Err(InsertError::Conflict) => return Err(MEANWHILE.to_owned()),
            Err(InsertError::Database(_)) => return Err(UNAVAILABLE.to_owned()),
        }
    }
    if add.is_empty() {
        return Ok(());
    }
    let change = nabs_record_tags::TagChange {
        ids: vec![article.to_string()],
        add,
        remove: Vec::new(),
    };
    let tags = store.article_tags();
    match tags.apply(scope.tenant, scope.organization, &change).await {
        Ok(_) => Ok(()),
        Err(nabs_record_tags::Refusal::Invalid(rule)) => Err(format!("tags: {rule}")),
        Err(_) => Err(UNAVAILABLE.to_owned()),
    }
}

/// Check (and with `write`, apply) every row against the Articles of the scope.
pub(crate) async fn run(
    store: &Store,
    scope: Scope,
    rights: Rights,
    rows: &[Row],
    write: bool,
) -> mongodb::error::Result<Vec<Report>> {
    let keys: Vec<(u32, String)> = rows.iter().map(|row| (row.row, key(row))).collect();
    let repeats = repeated(&keys);
    let skus: Vec<&String> = keys.iter().map(|(_, sku)| sku).collect();
    let mut filter = Store::scope_selector(scope);
    filter.insert("sku", doc! {"$in": skus});
    let mut existing = BTreeMap::new();
    let mut cursor = store.articles().find(filter).await?;
    while cursor.advance().await? {
        let article = cursor.deserialize_current()?;
        existing.insert(article.sku.clone(), article);
    }
    let codes: Vec<String> = rows
        .iter()
        .filter_map(|row| row.get("supplier_code"))
        .map(str::to_uppercase)
        .collect();
    let suppliers = crate::partners::import::suppliers(store, scope, &codes).await?;
    // Who supplies the Articles and who is to: the check names both.
    let stored = existing.values().filter_map(|article: &Article| {
        let supplier = article
            .commercial
            .as_ref()?
            .facts
            .preferred_supplier
            .as_ref();
        Some(supplier?.partner_id)
    });
    let partners: BTreeSet<Uuid> = stored.chain(suppliers.values().copied()).collect();
    let partners = crate::partners::import::named(store, scope, &partners).await?;
    let units = store.registered_unit_codes(scope, 500).await?;
    let says = |columns: &[&str]| {
        rows.iter()
            .any(|row| columns.iter().any(|column| row.get(column).is_some()))
    };
    let ids = || existing.values().map(|article: &Article| article.id);
    let stock_units = article_unit_roles::stock_units(store, scope, ids()).await?;
    let classes: Option<Classes> = if says(&["class", "attributes"]) {
        Some(classification::load_classes(store, scope, ids(), &units).await?)
    } else {
        None
    };
    let tagged = if says(&["tags"]) {
        let ids = ids().map(|id| id.to_string());
        let tags = store.article_tags();
        tags.of(scope.tenant, scope.organization, ids).await?
    } else {
        BTreeMap::new()
    };
    let mut first: BTreeMap<String, &Row> = BTreeMap::new();
    // Per tag, whether nobody has used it so far.
    let mut unheard: BTreeMap<String, bool> = BTreeMap::new();
    let mut reports = Vec::with_capacity(rows.len());
    for (row, (number, sku)) in rows.iter().zip(keys) {
        // The same Article again, only its quantity or shelf differ: that is for Inventory.
        let same = first.entry(sku.clone()).or_insert(row).cells == row.cells;
        if let Some(repeat) = repeats.get(&number) {
            if same {
                reports.push(Report {
                    row: number,
                    key: sku,
                    status: Status::Unchanged,
                    changes: Vec::new(),
                    class: None,
                    attributes: Vec::new(),
                    sales_price: None,
                    purchase: None,
                    tags: Vec::new(),
                    errors: Vec::new(),
                });
                continue;
            }
            reports.push(Report::error(number, &sku, vec![repeat.clone()]));
            continue;
        }
        let current = existing.get(&sku);
        let counted = current.map(|current| {
            let unit = stock_units.get(&current.id);
            unit.map_or(COUNT_UNIT, String::as_str)
        });
        let mut wanted = match wanted(row, current, counted, &suppliers, &units, rights) {
            Ok(wanted) => wanted,
            Err(errors) => {
                reports.push(Report::error(number, &sku, errors));
                continue;
            }
        };
        let planned = classes.as_ref().map_or(Ok(None), |classes| {
            let id = current.map(|current| current.id);
            classes.plan(id, row.get("class"), row.get("attributes"))
        });
        let planned = match planned {
            Ok(planned) if planned.is_none() || rights.classify => planned,
            // An export imported again changes nothing; everything else needs the right.
            _ if !rights.classify => {
                reports.push(Report::error(
                    number,
                    &sku,
                    vec![CLASSES_REFUSED.to_owned()],
                ));
                continue;
            }
            Ok(_) => None,
            Err(errors) => {
                reports.push(Report::error(number, &sku, errors));
                continue;
            }
        };
        let carried = current.and_then(|current| tagged.get(&current.id.to_string()));
        let carried = carried.map_or(&[][..], Vec::as_slice);
        let added = std::mem::take(&mut wanted.tags);
        let carries = nabs_record_tags::changed(carried, &added, &[]);
        let new_tags = carries.len();
        if new_tags > carried.len() && !rights.tag {
            reports.push(Report::error(number, &sku, vec![TAGS_REFUSED.to_owned()]));
            continue;
        }
        if new_tags > nabs_record_tags::MAX_TAGS {
            let rule = "tags: a record carries at most 20 tags".to_owned();
            reports.push(Report::error(number, &sku, vec![rule]));
            continue;
        }
        let mut tags = Vec::new();
        for tag in carries.into_iter().skip(carried.len()) {
            let key = nabs_record_tags::key(&tag);
            let new = match unheard.get(&key) {
                Some(new) => *new,
                None => {
                    let new = !crate::tags::known(store, scope, &tag).await?;
                    unheard.insert(key, new);
                    new
                }
            };
            tags.push(AddedTag { name: tag, new });
        }
        let described = [
            ("class", planned.as_ref().is_some_and(|p| p.classed)),
            (
                "attributes",
                planned.as_ref().is_some_and(|p| !p.attributes.is_empty()),
            ),
            ("tags", new_tags > carried.len()),
        ];
        let described: Vec<String> = described
            .iter()
            .filter(|(_, changed)| *changed)
            .map(|(name, _)| (*name).to_owned())
            .collect();
        let class = planned.as_ref().map(|planned| planned.class.clone());
        let attributes: Vec<Change> = planned
            .as_ref()
            .map(|planned| planned.attributes.clone())
            .unwrap_or_default();
        let stored = current
            .and_then(|current| current.commercial.as_ref())
            .map(|commercial| &commercial.facts);
        let facts = match wanted.commercial.over(stored) {
            Ok(facts) => facts,
            Err(error) => {
                reports.push(Report::error(number, &sku, vec![error]));
                continue;
            }
        };
        if !rights.rename && current.is_some_and(|current| current.name != wanted.name) {
            reports.push(Report::error(number, &sku, vec![RENAME_REFUSED.to_owned()]));
            continue;
        }
        let price = |facts: Option<&Facts>| facts?.sales_price.clone();
        let sales_price =
            current.and_then(|_| Shift::between(price(stored), price(facts.as_ref())));
        let purchase = current.and_then(|_| Purchase::between(stored, facts.as_ref(), &partners));
        let (status, changes, outcome) = match current {
            None if write => (
                Status::Created,
                Vec::new(),
                match register(store, scope, wanted, facts).await {
                    Ok(id) => describe(store, scope, id, planned, added).await,
                    Err(error) => Err(error),
                },
            ),
            None => (Status::New, Vec::new(), Ok(())),
            Some(current) => {
                let changes = changes(stored, Some(&current.name), &wanted, facts.as_ref());
                let all = [changes.as_slice(), described.as_slice()].concat();
                if all.is_empty() {
                    (Status::Unchanged, all, Ok(()))
                } else if write {
                    let outcome = match update(store, scope, current, wanted, facts, &changes).await
                    {
                        Ok(()) if !described.is_empty() => {
                            describe(store, scope, current.id, planned, added).await
                        }
                        outcome => outcome,
                    };
                    (Status::Updated, all, outcome)
                } else {
                    (Status::Changed, all, Ok(()))
                }
            }
        };
        reports.push(match outcome {
            Ok(()) => Report {
                row: number,
                key: sku,
                status,
                changes,
                class,
                attributes,
                sales_price,
                purchase,
                tags,
                errors: Vec::new(),
            },
            Err(error) => Report::error(number, &sku, vec![error]),
        });
    }
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cells: &[(&str, &str)]) -> Row {
        Row {
            row: 7,
            cells: cells
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        }
    }

    fn suppliers() -> BTreeMap<String, Uuid> {
        BTreeMap::from([("L-20001".to_owned(), Uuid::from_u128(9))])
    }

    fn wanted_of(cells: &[(&str, &str)]) -> Result<Wanted, Vec<String>> {
        let units = ["BAG-9".to_owned()];
        let rights = Rights {
            purchase_prices: true,
            classify: true,
            tag: true,
            units: true,
            rename: true,
        };
        wanted(&row(cells), None, None, &suppliers(), &units, rights)
    }

    fn facts_of(cells: &[(&str, &str)], stored: Option<&Facts>) -> Result<Option<Facts>, String> {
        wanted_of(cells).unwrap().commercial.over(stored)
    }

    #[test]
    fn a_bought_in_part_row_becomes_exact_prices_and_a_supplier() {
        let wanted = wanted_of(&[
            ("sku", "prt-3001"),
            ("name", "Linear guide 20 mm"),
            ("kind", "Bought-in part"),
            ("currency", "eur"),
            ("sales_price", "18,90"),
            ("purchase_price", "725"),
            ("price_per", "100"),
            ("supplier_code", "l-20001"),
            ("lead_time_days", "14.0"),
        ])
        .unwrap();
        assert_eq!(wanted.sku, "PRT-3001");
        let facts = wanted.commercial.over(None).unwrap().unwrap();
        assert_eq!(facts.kind, Kind::BoughtInPart);
        let sales = serde_json::to_value(facts.sales_price.unwrap()).unwrap();
        assert_eq!(
            sales,
            serde_json::json!({"amount": "18.9", "currency": "EUR", "per": {"value": "100", "unit": "EA"}})
        );
        let supplier = facts.preferred_supplier.unwrap();
        assert_eq!(
            (supplier.partner_id, supplier.lead_time_days),
            (Uuid::from_u128(9), 14)
        );
        assert_eq!(
            facts_of(&[("sku", "MCH-1"), ("name", "Press")], None),
            Ok(None)
        );
    }

    #[test]
    fn a_vat_column_sets_keeps_or_clears_the_rate() {
        let book = |vat| {
            [
                ("sku", "B-1"),
                ("name", "Buch"),
                ("kind", "goods"),
                ("vat_percent", vat),
            ]
        };
        let stored = facts_of(&book("7%"), None).unwrap().unwrap();
        assert_eq!(stored.vat_percent, "7".parse().ok());
        let kept = facts_of(&[("sku", "B-1"), ("name", "Buch")], Some(&stored));
        assert_eq!(kept.unwrap().unwrap().vat_percent, stored.vat_percent);
        let cleared = facts_of(&book("-"), Some(&stored));
        assert_eq!(cleared.unwrap().unwrap().vat_percent, None);
        for wrong in ["16", "7.5", "voll"] {
            let errors = wanted_of(&book(wrong)).unwrap_err();
            assert!(errors[0].starts_with("vat_percent:"), "{errors:?}");
        }
    }

    #[test]
    fn a_minimum_stock_column_sets_keeps_or_clears_it() {
        let stored = facts_of(
            &[
                ("sku", "SP-1"),
                ("name", "Seal"),
                ("kind", "spare_part"),
                ("minimum_stock", "20"),
            ],
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            serde_json::to_value(stored.minimum_stock.as_ref().unwrap()).unwrap(),
            serde_json::json!({"value": "20", "unit": "EA"})
        );
        let kept = facts_of(&[("sku", "SP-1"), ("name", "Seal")], Some(&stored));
        assert_eq!(kept.unwrap().unwrap().minimum_stock, stored.minimum_stock);
        let cleared = facts_of(
            &[("sku", "SP-1"), ("name", "Seal"), ("minimum_stock", "-")],
            Some(&stored),
        );
        assert_eq!(cleared.unwrap().unwrap().minimum_stock, None);
        for wrong in ["2.5", "x"] {
            let errors = wanted_of(&[("sku", "SP-1"), ("name", "Seal"), ("minimum_stock", wrong)])
                .unwrap_err();
            assert!(
                errors[0].starts_with("minimum_stock:"),
                "{wrong}: {errors:?}"
            );
        }
    }

    #[test]
    fn a_zero_of_another_system_is_nothing_entered() {
        let zeros = [
            ("sku", "SP-1"),
            ("name", "Seal"),
            ("kind", "spare_part"),
            ("minimum_stock", "0,00"),
            ("net_weight_kg", "0,000"),
            ("tariff_number", "0"),
            ("lead_time_days", "0"),
        ];
        let facts = facts_of(&zeros, None).unwrap().unwrap();
        assert_eq!(facts.minimum_stock, None);
        assert_eq!(facts.net_weight_kg, None);
        assert_eq!(facts.tariff_number, None);
        assert_eq!(facts.preferred_supplier, None);

        // The file says there is no minimum; what it does not know stays.
        let stored = facts_of(
            &[
                ("sku", "SP-1"),
                ("name", "Seal"),
                ("kind", "spare_part"),
                ("minimum_stock", "20"),
                ("net_weight_kg", "2,5"),
                ("tariff_number", "85015100"),
            ],
            None,
        )
        .unwrap()
        .unwrap();
        let updated = facts_of(&zeros, Some(&stored)).unwrap().unwrap();
        assert_eq!(updated.minimum_stock, None);
        assert_eq!(updated.net_weight_kg, stored.net_weight_kg);
        assert_eq!(updated.tariff_number, stored.tariff_number);
    }

    #[test]
    fn a_stock_unit_makes_a_new_article_a_measured_one() {
        let cable = [
            ("sku", "PRT-1"),
            ("name", "Cable"),
            ("stock_unit", "m"),
            ("purchase_price", "1,20"),
            ("minimum_stock", "12,5"),
        ];
        let read = wanted_of(&cable).unwrap();
        assert_eq!(read.stock_unit, "M");
        let facts = serde_json::to_value(read.commercial.over(None).unwrap().unwrap()).unwrap();
        // Without a price unit the price is per stock unit.
        assert_eq!(
            facts["purchase_price"]["per"],
            serde_json::json!({"value": "1", "unit": "M"})
        );
        assert_eq!(
            facts["minimum_stock"],
            serde_json::json!({"value": "12.5", "unit": "M"})
        );
        assert_eq!(wanted_of(&cable[..2]).unwrap().stock_unit, "EA");
        let units = |stored, rights| stock_unit(&row(&cable), stored, &[], rights);
        let mut rights = Rights {
            purchase_prices: true,
            classify: true,
            tag: true,
            units: false,
            rename: true,
        };
        assert_eq!(units(None, rights), Err(UNITS_REFUSED.to_owned()));
        assert_eq!(units(Some("M"), rights), Ok("M".to_owned()));
        rights.units = true;
        assert!(
            units(Some("KG"), rights)
                .unwrap_err()
                .contains("counted in KG")
        );
    }

    #[test]
    fn a_price_list_names_an_unknown_article() {
        let errors = wanted_of(&[("sku", "P-9"), ("sales_price", "12")]).unwrap_err();
        assert_eq!(
            errors,
            ["name: no Article has this number; a new one needs a name"]
        );
        let errors = wanted_of(&[("sku", ""), ("sales_price", "12")]).unwrap_err();
        assert!(errors.iter().any(|error| error.starts_with("sku: ")));
        assert!(!errors.iter().any(|error| error.contains("no Article")));
    }

    #[test]
    fn a_supplier_keeps_what_a_row_does_not_say() {
        let scope = Scope {
            tenant: Uuid::from_u128(1),
            organization: Uuid::from_u128(2),
            actor: Uuid::from_u128(3),
        };
        let command = RegisterArticle {
            sku: "PRT-1".to_owned(),
            name: "Guide".to_owned(),
        };
        let mut article = Article::register(scope, command).unwrap();
        let bought = [
            ("sku", "PRT-1"),
            ("name", "Guide"),
            ("kind", "bought_in_part"),
            ("purchase_price", "7.50"),
            ("supplier_code", "L-20001"),
            ("lead_time_days", "5"),
        ];
        let stored = facts_of(&bought, None).unwrap().unwrap();
        article.commercial = Some(Commercial {
            facts: stored.clone(),
            updated_at: String::new(),
            updated_by: scope.actor,
        });
        let after = |cells: &[(&str, &str)]| {
            let rights = Rights {
                purchase_prices: true,
                classify: true,
                tag: true,
                units: true,
                rename: true,
            };
            let row = row(&[&[("sku", "PRT-1")][..], cells].concat());
            wanted(&row, Some(&article), Some("EA"), &suppliers(), &[], rights)
                .map(|wanted| wanted.commercial.over(Some(&stored)).unwrap().unwrap())
        };
        let partners = BTreeMap::from([(
            Uuid::from_u128(9),
            Named {
                code: "L-20001".to_owned(),
                name: "Example Drives".to_owned(),
            },
        )]);
        let shown = |cells: &[(&str, &str)]| {
            let facts = after(cells).unwrap();
            serde_json::to_value(Purchase::between(Some(&stored), Some(&facts), &partners)).unwrap()
        };
        // The lead time alone is that supplier's, the supplier alone changes nothing.
        assert_eq!(
            shown(&[("lead_time_days", "9")]),
            serde_json::json!({"lead_time_days": {"before": 5, "after": 9}})
        );
        assert!(shown(&[("supplier_code", "l-20001")]).is_null());
        let price = shown(&[("purchase_price", "8,20")]);
        assert_eq!(price["price"]["before"]["amount"], "7.5");
        assert_eq!(price["price"]["after"]["amount"], "8.2");
        let cleared = shown(&[("supplier_code", "-")]);
        assert_eq!(cleared["supplier"]["before"]["name"], "Example Drives");
        assert!(cleared["supplier"].get("after").is_none());
        assert!(after(&[("lead_time_days", "soon")]).is_err());
        assert!(after(&[("supplier_code", "L-9")]).is_err());
    }

    #[test]
    fn a_supplier_article_number_follows_its_supplier() {
        let supplier = [
            ("sku", "PRT-1"),
            ("name", "Guide"),
            ("kind", "bought_in_part"),
            ("supplier_code", "L-20001"),
            ("lead_time_days", "5"),
        ];
        let stored = facts_of(
            &[&supplier[..], &[("supplier_article_number", "LG-20/7")]].concat(),
            None,
        )
        .unwrap()
        .unwrap();
        let number = |facts: Facts| facts.preferred_supplier.unwrap().supplier_article_number;
        assert_eq!(number(stored.clone()), Some("LG-20/7".to_owned()));
        // An empty cell keeps it, also when the same supplier is imported again.
        let kept = facts_of(&[("sku", "PRT-1"), ("name", "Guide")], Some(&stored));
        assert_eq!(number(kept.unwrap().unwrap()), Some("LG-20/7".to_owned()));
        let again = facts_of(&supplier, Some(&stored));
        assert_eq!(number(again.unwrap().unwrap()), Some("LG-20/7".to_owned()));
        let cleared = facts_of(
            &[
                ("sku", "PRT-1"),
                ("name", "Guide"),
                ("supplier_article_number", "-"),
            ],
            Some(&stored),
        );
        let cleared = cleared.unwrap().unwrap();
        // The dry run names the number, not the supplier that stays.
        let row = wanted_of(&supplier).unwrap();
        assert_eq!(
            changes(Some(&stored), None, &row, Some(&cleared)),
            ["supplier_article_number: cleared"]
        );
        assert_eq!(
            changes(Some(&cleared), None, &row, Some(&stored)),
            ["supplier_article_number"]
        );
        assert_eq!(number(cleared), None);
        // Without a preferred supplier there is nothing to number.
        let alone = [
            ("sku", "PRT-2"),
            ("name", "Rail"),
            ("kind", "bought_in_part"),
            ("supplier_article_number", "R-1"),
        ];
        assert!(facts_of(&alone, None).is_err());
        let long = "R".repeat(65);
        let errors = wanted_of(&[
            ("sku", "PRT-1"),
            ("name", "Guide"),
            ("supplier_article_number", &long),
        ])
        .unwrap_err();
        assert!(
            errors[0].starts_with("supplier_article_number:"),
            "{errors:?}"
        );
    }

    #[test]
    fn a_service_row_is_priced_per_hour() {
        let hourly = [
            ("sku", "SRV-INST"),
            ("name", "Installation"),
            ("kind", "Service"),
            ("currency", "EUR"),
            ("sales_price", "95"),
            ("unit", "h"),
        ];
        let facts = facts_of(&hourly, None).unwrap().unwrap();
        assert_eq!(facts.kind, Kind::Service);
        assert_eq!(
            serde_json::to_value(facts.sales_price.unwrap()).unwrap(),
            serde_json::json!({"amount": "95", "currency": "EUR", "per": {"value": "1", "unit": "H"}})
        );
        assert_eq!(
            facts_of(&hourly[..5], None),
            Err("A service is priced per hour (unit H) or as a flat rate (unit LS)".to_owned())
        );
    }

    #[test]
    fn a_price_may_repeat_its_currency() {
        let price = |cell, currency| {
            let row = [
                ("sku", "P-1"),
                ("name", "Gear"),
                ("sales_price", cell),
                ("currency", currency),
            ];
            let facts = wanted_of(&row).ok()?.commercial.over(None).ok()??;
            let price = serde_json::to_value(facts.sales_price?).unwrap();
            Some(price["amount"].as_str()?.to_owned())
        };
        for cell in ["1.129,90 €", "1.129,90\u{a0}€", "€ 1,129.90", "EUR 1129.90"] {
            assert_eq!(price(cell, "EUR").as_deref(), Some("1129.9"), "{cell}");
        }
        assert_eq!(price("12 CHF", "CHF").as_deref(), Some("12"));
        for (cell, currency) in [
            ("12 $", "EUR"),
            ("12 €", "CHF"),
            ("1.250 €", "EUR"),
            ("€", "EUR"),
        ] {
            assert_eq!(price(cell, currency), None, "{cell}");
        }
    }

    #[test]
    fn a_unit_is_read_by_its_code_or_its_name() {
        let read = |unit| {
            wanted_of(&[
                ("sku", "FED-100"),
                ("name", "Druckfeder"),
                ("kind", "goods"),
                ("sales_price", "0,085"),
                ("purchase_price", "0,05"),
                ("currency", "EUR"),
                ("unit", unit),
            ])
        };
        for (unit, code) in [
            ("m", "M"),
            ("Stück", "EA"),
            ("piece", "EA"),
            ("Stk.", "EA"),
            ("pcs", "EA"),
            ("bag-9", "BAG-9"),
        ] {
            let Cell::Set(price) = read(unit).unwrap().commercial.sales_price else {
                panic!("{unit}")
            };
            assert_eq!(price.per.unit.as_str(), code);
        }
        // Two prices share the unit: it is wrong once, and the prices are not.
        assert_eq!(
            read("Handvoll").unwrap_err(),
            ["price_per and unit: a positive number per known unit such as EA"]
        );
    }

    #[test]
    fn bad_cells_are_all_named() {
        let errors = wanted_of(&[
            ("sku", "bad sku"),
            ("name", "Gear"),
            ("kind", "tool"),
            ("sales_price", "12"),
            ("supplier_code", "L-99999"),
            ("lead_time_days", "400"),
        ])
        .unwrap_err();
        // SKU, kind, unknown supplier, lead time; a price without a currency is in EUR.
        assert_eq!(errors.len(), 4, "{errors:?}");
        // A list with prices and no kind is a list of goods.
        let plain = [("sku", "P-1"), ("name", "Gear"), ("sales_price", "1")];
        let facts = facts_of(&plain, None).unwrap().unwrap();
        assert_eq!(facts.kind, Kind::Goods);
        let errors = wanted_of(&[
            ("sku", "P-1"),
            ("name", "Gear"),
            ("kind", "machine"),
            ("currency", "EUR"),
            ("sales_price", "-1"),
        ])
        .unwrap_err();
        assert_eq!(errors.len(), 1);
        let errors =
            wanted_of(&[("sku", "P-1"), ("name", "Gear"), ("lead_time_days", "5")]).unwrap_err();
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn empty_cells_keep_stored_values_and_only_the_marker_clears() {
        let stored = facts_of(
            &[
                ("sku", "SPR-2001"),
                ("name", "Belt"),
                ("kind", "spare_part"),
                ("currency", "EUR"),
                ("sales_price", "12.5"),
                ("purchase_price", "7"),
                ("supplier_code", "L-20001"),
                ("lead_time_days", "10"),
            ],
            None,
        )
        .unwrap()
        .unwrap();
        // An export with gaps: no kind, no prices, no supplier.
        let gaps = [("sku", "SPR-2001"), ("name", "Belt")];
        assert_eq!(facts_of(&gaps, Some(&stored)), Ok(Some(stored.clone())));
        let wanted = wanted_of(&gaps).unwrap();
        assert!(changes(Some(&stored), Some("Belt"), &wanted, Some(&stored)).is_empty());
        // One new price, the rest kept.
        let cells = [
            ("sku", "SPR-2001"),
            ("name", "Belt"),
            ("currency", "EUR"),
            ("sales_price", "13"),
        ];
        let facts = facts_of(&cells, Some(&stored)).unwrap().unwrap();
        assert_eq!(
            (facts.kind, &facts.purchase_price),
            (Kind::SparePart, &stored.purchase_price)
        );
        assert_eq!(
            changes(
                Some(&stored),
                Some("Belt"),
                &wanted_of(&cells).unwrap(),
                Some(&facts)
            ),
            ["sales_price"]
        );
        // The marker clears the purchase price and the supplier; the dry run says so.
        let cells = [
            ("sku", "SPR-2001"),
            ("name", "Belt"),
            ("purchase_price", "-"),
            ("supplier_code", "-"),
        ];
        let facts = facts_of(&cells, Some(&stored)).unwrap().unwrap();
        assert_eq!(
            (&facts.sales_price, &facts.purchase_price),
            (&stored.sales_price, &None)
        );
        assert_eq!(facts.preferred_supplier, None);
        assert_eq!(
            changes(
                Some(&stored),
                Some("Belt"),
                &wanted_of(&cells).unwrap(),
                Some(&facts)
            ),
            ["purchase_price: cleared", "preferred_supplier: cleared"]
        );
        // A new name and a new kind.
        let cells = [("sku", "SPR-2001"), ("name", "Belt 2"), ("kind", "machine")];
        let facts = facts_of(&cells, Some(&stored)).unwrap().unwrap();
        assert_eq!(
            changes(
                Some(&stored),
                Some("Belt"),
                &wanted_of(&cells).unwrap(),
                Some(&facts)
            ),
            ["name", "kind"]
        );
    }
}
