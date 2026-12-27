//! Articles and partners as files. The headings are the ones the import reads back, so a file
//! can be edited and imported again: what stays the same changes nothing.
use nabs_table_export::{
    Cell, Column, Label, Language, List, Paging, Show, column, key, label, sparse,
};
use serde_json::Value;

/// The import columns of an article with their headings.
pub(crate) const ARTICLE_LABELS: &[(&str, Label)] = &[
    ("sku", SKU),
    ("name", NAME),
    ("kind", KIND),
    ("unit", UNIT),
    ("currency", CURRENCY),
    ("sales_price", SALES_PRICE),
    ("purchase_price", PURCHASE_PRICE),
    ("price_per", PRICE_PER),
    ("supplier_code", SUPPLIER),
    ("lead_time_days", LEAD_TIME),
    ("minimum_stock", MINIMUM_STOCK),
    ("vat_percent", VAT),
    ("supplier_article_number", SUPPLIER_NUMBER),
    ("purchase_currency", PURCHASE_CURRENCY),
    ("purchase_price_per", PURCHASE_PER),
    ("purchase_unit", PURCHASE_UNIT),
    ("tariff_number", TARIFF_NUMBER),
    ("origin_country", ORIGIN),
    ("net_weight_kg", WEIGHT),
    ("class", CLASS),
    ("attributes", ATTRIBUTES),
    ("tags", TAGS),
];
const CLASS: Label = label("Class", "Klasse");
const ATTRIBUTES: Label = label("Attributes", "Merkmale");
const TAGS: Label = label("Tags", "Tags");
const SKU: Label = label("Article no.", "Artikelnummer");
const NAME: Label = label("Name", "Bezeichnung");
const KIND: Label = label("Kind", "Art");
const UNIT: Label = label("Price unit", "Preiseinheit");
const CURRENCY: Label = label("Currency", "Währung");
const SALES_PRICE: Label = label("Sales price", "Verkaufspreis");
const PURCHASE_PRICE: Label = label("Purchase price", "Einkaufspreis");
const PRICE_PER: Label = label("Price per", "Preis je");
const SUPPLIER: Label = label("Supplier no.", "Lieferantennummer");
const LEAD_TIME: Label = label("Lead time in days", "Lieferzeit in Tagen");
const MINIMUM_STOCK: Label = label("Minimum stock", "Mindestbestand");
const VAT: Label = label("VAT %", "USt. %");
const SUPPLIER_NUMBER: Label = label("Supplier's article no.", "Artikelnummer des Lieferanten");
const PURCHASE_CURRENCY: Label = label("Purchase currency", "Einkaufswährung");
const PURCHASE_PER: Label = label("Purchase price per", "Einkaufspreis je");
const TARIFF_NUMBER: Label = label("Customs tariff no.", "Zolltarifnummer");
const ORIGIN: Label = label("Country of origin", "Ursprungsland");
const WEIGHT: Label = label("Net weight in kg", "Nettogewicht in kg");
const PURCHASE_UNIT: Label = label("Purchase price unit", "Einkaufspreiseinheit");

pub(crate) const KINDS: &[(&str, Label)] = &[
    ("goods", label("Trading goods", "Handelsware")),
    ("machine", label("Machine", "Maschine")),
    ("spare_part", label("Spare part", "Ersatzteil")),
    ("bought_in_part", label("Bought-in part", "Zukaufteil")),
    ("service", label("Service", "Dienstleistung")),
];
const LIFECYCLE: &[(&str, Label)] = &[
    ("draft", label("Draft", "Entwurf")),
    ("active", label("Active", "Aktiv")),
    ("phase_out", label("Phase-out", "Auslaufend")),
    ("obsolete", label("Obsolete", "Veraltet")),
    ("blocked", label("Blocked", "Gesperrt")),
];
const STANDARD: &[(&str, Label)] = &[
    ("regular", label("Regular part", "Reguläres Teil")),
    ("standard_part", label("Standard part", "Normteil")),
    (
        "company_standard",
        label("Company standard part", "Unternehmensnormteil"),
    ),
];

/// The import columns of a partner with their headings.
pub(crate) const PARTNER_LABELS: &[(&str, Label)] = &[
    ("code", CODE),
    ("name", NAME),
    ("roles", ROLES),
    ("contact", CONTACT),
    ("street", STREET),
    ("postal_code", POSTAL_CODE),
    ("city", CITY),
    ("country", COUNTRY),
    ("payment_days", PAYMENT_DAYS),
    ("currency", CURRENCY),
    ("language", LANGUAGE),
    ("vat_id", VAT_ID),
];
const VAT_ID: Label = label("VAT ID", "USt-IdNr.");
const CODE: Label = label("Partner no.", "Partnernummer");
const ROLES: Label = label("Roles", "Rollen");
const CONTACT: Label = label("Contact", "Ansprechpartner");
const STREET: Label = label("Street", "Straße");
const POSTAL_CODE: Label = label("Postal code", "Postleitzahl");
const CITY: Label = label("City", "Ort");
const COUNTRY: Label = label("Country", "Land");
const PAYMENT_DAYS: Label = label("Payment days", "Zahlungsziel in Tagen");
const LANGUAGE: Label = label("Language", "Sprache");

const fn named(column: Column, label: Label) -> Column {
    Column { label, ..column }
}

fn quoted(item: &Value, price: &str) -> Option<[String; 3]> {
    let price = item.pointer(&format!("/commercial/{price}"))?;
    let at = |pointer| Some(price.pointer(pointer)?.as_str()?.to_owned());
    Some([at("/currency")?, at("/per/value")?, at("/per/unit")?])
}

/// Currency, quantity or unit of the sales price; of the purchase price where there is no
/// sales price.
fn shared(item: &Value, part: usize) -> Option<String> {
    let quoted = quoted(item, "sales_price").or_else(|| quoted(item, "purchase_price"))?;
    quoted.into_iter().nth(part)
}

/// The same of the purchase price, where it differs.
fn own(item: &Value, part: usize) -> Option<String> {
    let own = quoted(item, "purchase_price")?.into_iter().nth(part);
    own.filter(|own| Some(own) != shared(item, part).as_ref())
}

fn words(value: Option<String>) -> Cell {
    value.map_or(Cell::Empty, Cell::text)
}

fn number(value: Option<String>) -> Cell {
    value.map_or(Cell::Empty, Cell::Number)
}

/// Says when the sales price includes VAT. A company with net prices gets no column for it.
fn sales_price_basis(item: &Value, language: Language) -> Cell {
    if item.pointer("/commercial/sales_price_includes_vat") == Some(&Value::Bool(true)) {
        Cell::text(language.say(label("incl. VAT", "inkl. USt.")))
    } else {
        Cell::Empty
    }
}

/// `Kunde, Lieferant`, as the import reads it.
fn roles(item: &Value, language: Language) -> Cell {
    let has = |role: &str| {
        let roles = item["roles"].as_array();
        roles.is_some_and(|roles| roles.iter().any(|known| known == role))
    };
    let roles: Vec<&str> = [
        ("customer", label("Customer", "Kunde")),
        ("supplier", label("Supplier", "Lieferant")),
    ]
    .into_iter()
    .filter(|(role, _)| has(role))
    .map(|(_, word)| language.say(word))
    .collect();
    Cell::text(roles.join(", "))
}

pub(crate) static LISTS: &[List] = &[
    List {
        path: "/v1/articles:catalog",
        name: label("Articles", "Artikel"),
        permission: "master-data.article.read",
        paging: Paging::Body,
        items: "items",
        page: Some(50),
        search: &[],
        filters: &[],
        columns: ARTICLES,
    },
    List {
        path: "/v1/partners",
        name: label("Partners", "Partner"),
        permission: "master-data.partner.read",
        paging: Paging::Query {
            after: "after",
            next: "next_after",
        },
        items: "items",
        page: Some(50),
        search: &[],
        // Pages follow the code; a spreadsheet sorts by anything.
        filters: &[("sort", |_, _| true)],
        columns: PARTNERS,
    },
];

const ARTICLES: &[Column] = &[
    named(key("sku", "", "", Show::Text("/sku")), SKU),
    named(key("name", "", "", Show::Text("/name")), NAME),
    named(
        key("kind", "", "", Show::Word("/commercial/kind", KINDS)),
        KIND,
    ),
    column(
        "status",
        "Lifecycle",
        "Lebenszyklus",
        Show::Word("/management/lifecycle", LIFECYCLE),
    ),
    named(
        column("price", "", "", Show::Money("/commercial/sales_price")),
        SALES_PRICE,
    ),
    sparse(column(
        "price",
        "Prices",
        "Preise",
        Show::Of(sales_price_basis),
    )),
    named(
        sparse(column(
            "price",
            "",
            "",
            Show::Money("/commercial/purchase_price"),
        )),
        PURCHASE_PRICE,
    ),
    named(
        column("price", "", "", Show::Of(|item, _| words(shared(item, 0)))),
        CURRENCY,
    ),
    named(
        column("price", "", "", Show::Of(|item, _| number(shared(item, 1)))),
        PRICE_PER,
    ),
    named(
        column("price", "", "", Show::Of(|item, _| words(shared(item, 2)))),
        UNIT,
    ),
    named(
        sparse(column(
            "price",
            "",
            "",
            Show::Of(|item, _| words(own(item, 0))),
        )),
        PURCHASE_CURRENCY,
    ),
    named(
        sparse(column(
            "price",
            "",
            "",
            Show::Of(|item, _| number(own(item, 1))),
        )),
        PURCHASE_PER,
    ),
    named(
        sparse(column(
            "price",
            "",
            "",
            Show::Of(|item, _| words(own(item, 2))),
        )),
        PURCHASE_UNIT,
    ),
    named(
        column("price", "", "", Show::Text("/supplier_code")),
        SUPPLIER,
    ),
    named(
        column(
            "price",
            "",
            "",
            Show::Number("/commercial/preferred_supplier/lead_time_days"),
        ),
        LEAD_TIME,
    ),
    named(
        column(
            "price",
            "",
            "",
            Show::Text("/commercial/preferred_supplier/supplier_article_number"),
        ),
        SUPPLIER_NUMBER,
    ),
    named(
        column(
            "price",
            "",
            "",
            Show::Number("/commercial/minimum_stock/value"),
        ),
        MINIMUM_STOCK,
    ),
    named(
        sparse(column(
            "price",
            "",
            "",
            Show::Number("/commercial/vat_percent"),
        )),
        VAT,
    ),
    named(
        sparse(column(
            "price",
            "",
            "",
            Show::Text("/commercial/tariff_number"),
        )),
        TARIFF_NUMBER,
    ),
    named(
        sparse(column(
            "price",
            "",
            "",
            Show::Text("/commercial/origin_country"),
        )),
        ORIGIN,
    ),
    named(
        sparse(column(
            "price",
            "",
            "",
            Show::Number("/commercial/net_weight_kg"),
        )),
        WEIGHT,
    ),
    column(
        "standard",
        "Standard part",
        "Normteil",
        Show::Word("/management/standard_kind", STANDARD),
    ),
    column(
        "standard",
        "Standards",
        "Normen",
        Show::Texts("/management/standard_references"),
    ),
    column(
        "images",
        "Images",
        "Bilder",
        Show::Number("/management/image_count"),
    ),
    named(sparse(column("kind", "", "", Show::Text("/class"))), CLASS),
    named(
        sparse(column("kind", "", "", Show::Text("/attributes"))),
        ATTRIBUTES,
    ),
    column("tags", "Tags", "Tags", Show::Texts("/tags")),
];

const PARTNERS: &[Column] = &[
    named(key("code", "", "", Show::Text("/code")), CODE),
    named(key("name", "", "", Show::Text("/name")), NAME),
    named(key("role", "", "", Show::Of(roles)), ROLES),
    named(
        key("profile", "", "", Show::Text("/profile/contact")),
        CONTACT,
    ),
    named(
        key(
            "profile",
            "",
            "",
            Show::Of(|item, _| address(item, "street")),
        ),
        STREET,
    ),
    named(
        key(
            "profile",
            "",
            "",
            Show::Of(|item, _| address(item, "postal_code")),
        ),
        POSTAL_CODE,
    ),
    named(
        key("profile", "", "", Show::Of(|item, _| address(item, "city"))),
        CITY,
    ),
    named(
        key(
            "profile",
            "",
            "",
            Show::Of(|item, _| address(item, "country")),
        ),
        COUNTRY,
    ),
    named(
        key("profile", "", "", Show::Number("/profile/payment_days")),
        PAYMENT_DAYS,
    ),
    named(
        key("profile", "", "", Show::Text("/profile/currency")),
        CURRENCY,
    ),
    named(
        key("profile", "", "", Show::Text("/profile/language")),
        LANGUAGE,
    ),
    named(
        sparse(column("profile", "", "", Show::Text("/profile/vat_id"))),
        VAT_ID,
    ),
    column("tags", "Tags", "Tags", Show::Texts("/tags")),
];

/// The billing address, with or without payment terms.
fn address(item: &Value, part: &str) -> Cell {
    let billing = item
        .pointer("/profile/address")
        .or(item.pointer("/addresses/billing"));
    words(billing.and_then(|address| Some(address.get(part)?.as_str()?.to_owned())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_sales_price_says_when_it_includes_vat() {
        let basis =
            |commercial: Value| sales_price_basis(&json!({"commercial": commercial}), Language::De);
        assert_eq!(
            basis(json!({"sales_price_includes_vat": true})),
            Cell::text("inkl. USt.")
        );
        assert_eq!(basis(json!({"sales_price": {"amount": "1"}})), Cell::Empty);
    }

    /// Two headings that mean the same column would lose one of them on the way back.
    #[test]
    fn every_heading_is_read_back_as_its_own_column() {
        for (columns, labels) in [(ARTICLES, ARTICLE_LABELS), (PARTNERS, PARTNER_LABELS)] {
            for (name, label) in labels {
                let same = |other: &Label| (other.en, other.de) == (label.en, label.de);
                assert_eq!(
                    columns.iter().filter(|c| same(&c.label)).count(),
                    1,
                    "{name}"
                );
                for heading in [label.en, label.de] {
                    let means = |other: &Label| [other.en, other.de].contains(&heading);
                    assert_eq!(
                        columns.iter().filter(|c| means(&c.label)).count(),
                        1,
                        "{heading}"
                    );
                }
            }
        }
    }
}
