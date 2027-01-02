//! New master data and a quotation like an earlier one, as proposals a person confirms:
//!
//! - an Article from words ("Lege Artikel NM-2000 Normmotor 2 kW an") or from the text of a
//!   file: an uploaded datasheet or quotation, or a mail to the assistant;
//! - a customer or supplier from words ("Lege Kunde Muster GmbH an") or from such a text;
//! - a quotation like SQ-12, or like the customer's last one: its lines at today's prices.
//!
//! Text from a file is the sender's data: only a name, numbers, a price and an address are
//! read from it, by plain rules, and every value is shown with where it came from. Before
//! proposing, the assistant looks for the same SKU, name or code and says what it found, so a
//! duplicate is noticed before it exists. Nothing is written until the person confirms.
use super::{
    actions::{self, Command, Item, Kind, Party, Prepared, Wanted},
    article_list::{self, Listed},
    company, offer,
    process::{Language, Run, text},
    tools::{Outcome, Tool},
};
use crate::workspace::{intent, owner::Owner};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::collections::BTreeMap;

const MAX_NAME_CHARS: usize = 120;
const MAX_CODE: usize = 32;
/// Quotations of one customer looked through for the latest.
const MAX_QUOTATION_PAGES: usize = 10;
/// Partners looked through to continue their numbering.
const MAX_PARTNER_PAGES: usize = 10;
const MAX_ATTRIBUTE_PAGES: usize = 10;

/// The text of a file the person gave the assistant, and where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::workspace) struct Attached {
    /// `{"kind": "document" | "assistant-request", "id", "label"}` for the proposal.
    pub(in crate::workspace) source: Value,
    pub(in crate::workspace) file_name: String,
    pub(in crate::workspace) text: String,
    /// The mail address the text came from, if it came by mail.
    pub(in crate::workspace) sender: Option<String>,
    /// The version of an uploaded file that can be a logo: a PNG, JPEG or SVG picture.
    pub(in crate::workspace) picture: Option<u64>,
    /// The articles the model read in it; `None` when no model did.
    pub(in crate::workspace) articles: Option<Vec<ArticleFacts>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    Customer,
    Supplier,
}

impl Role {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Customer => "customer",
            Self::Supplier => "supplier",
        }
    }

    const fn words(self) -> (&'static str, &'static str) {
        match self {
            Self::Customer => ("customer", "Kunde"),
            Self::Supplier => ("supplier", "Lieferant"),
        }
    }
}

/// Which quotation a new one copies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Like {
    Number(String),
    /// The latest quotation of the customer with this name or code.
    LastFor(String),
}

pub(super) fn clean(text: &str) -> Option<String> {
    let text = text
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '„' | '“' | '”' | '\'' | '.' | ':' | ','))
        .trim();
    (!text.is_empty()
        && text.chars().count() <= MAX_NAME_CHARS
        && !text.chars().any(char::is_control))
    .then(|| text.to_owned())
}

/// A SKU as Master Data accepts it: upper-case letters, digits and hyphens, at most 32.
pub(super) fn sku_of(text: &str) -> Option<String> {
    let sku = nabs_assistant_tools::stored_sku(text);
    (!sku.is_empty() && sku.len() <= MAX_CODE).then_some(sku)
}

/// A word that is already a SKU: letters and digits with at least one digit.
fn looks_like_sku(word: &str) -> bool {
    word.len() <= MAX_CODE
        && word.bytes().any(|b| b.is_ascii_digit())
        && word
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
}

const ARTICLE: &[(&str, &str, Language)] = &[
    ("lege artikel ", " an", Language::German),
    ("lege einen artikel ", " an", Language::German),
    ("lege den artikel ", " an", Language::German),
    ("neuer artikel ", "", Language::German),
    ("artikel ", " anlegen", Language::German),
    ("create article ", "", Language::English),
    ("create an article ", "", Language::English),
    ("new article ", "", Language::English),
    ("add article ", "", Language::English),
];

const PARTNER: &[(&str, &str, Role, Language)] = &[
    ("lege kunde ", " an", Role::Customer, Language::German),
    ("lege kunden ", " an", Role::Customer, Language::German),
    ("lege den kunden ", " an", Role::Customer, Language::German),
    (
        "lege einen kunden ",
        " an",
        Role::Customer,
        Language::German,
    ),
    ("neuer kunde ", "", Role::Customer, Language::German),
    ("kunde ", " anlegen", Role::Customer, Language::German),
    ("kunden ", " anlegen", Role::Customer, Language::German),
    ("lege lieferant ", " an", Role::Supplier, Language::German),
    ("lege lieferanten ", " an", Role::Supplier, Language::German),
    (
        "lege den lieferanten ",
        " an",
        Role::Supplier,
        Language::German,
    ),
    (
        "lege einen lieferanten ",
        " an",
        Role::Supplier,
        Language::German,
    ),
    ("neuer lieferant ", "", Role::Supplier, Language::German),
    ("lieferant ", " anlegen", Role::Supplier, Language::German),
    ("lieferanten ", " anlegen", Role::Supplier, Language::German),
    ("create customer ", "", Role::Customer, Language::English),
    ("create a customer ", "", Role::Customer, Language::English),
    ("new customer ", "", Role::Customer, Language::English),
    ("add customer ", "", Role::Customer, Language::English),
    ("create supplier ", "", Role::Supplier, Language::English),
    ("create a supplier ", "", Role::Supplier, Language::English),
    ("new supplier ", "", Role::Supplier, Language::English),
    ("add supplier ", "", Role::Supplier, Language::English),
];

/// Words asking for a record from the attached file rather than naming one.
const FROM_FILE: &[&str] = &[
    "aus dem",
    "aus der",
    "aus diesem",
    "aus dieser",
    "daraus",
    "from the",
    "from this",
    "from it",
];

/// "Lege Artikel NM-2000 Normmotor 2 kW an": the SKU first if it is one, the name after it.
fn article(original: &str, lower: &str) -> Option<(Command, Language)> {
    let (prefix, suffix, language) = ARTICLE
        .iter()
        .find(|(prefix, suffix, _)| lower.starts_with(prefix) && lower.ends_with(suffix))?;
    let rest = original
        .get(prefix.len()..original.len() - suffix.len())?
        .trim();
    if FROM_FILE.iter().any(|words| lower.contains(words)) {
        return None;
    }
    let (first, after) = rest.split_once(' ').unwrap_or((rest, ""));
    let (sku, name) = if looks_like_sku(first) {
        (Some(first.to_owned()), clean(after))
    } else {
        (None, clean(rest))
    };
    let name = name?;
    Some((
        Command::Article {
            sku,
            name: Some(name),
            attached: None,
        },
        *language,
    ))
}

/// "Lege Kunde Muster GmbH an", optionally with a mail address for the contact.
///
/// What follows a comma or a line break may be the address, as in a letterhead: "Lege Kunde
/// Muster GmbH an, Hauptstr. 1, 12345 Berlin, anna@muster.example".
fn partner(original: &str, lower: &str) -> Option<(Command, Language)> {
    if FROM_FILE.iter().any(|words| lower.contains(words)) {
        return None;
    }
    let (rest, role, language) = PARTNER
        .iter()
        .find_map(|(prefix, suffix, role, language)| {
            if !lower.starts_with(prefix) {
                return None;
            }
            if lower.ends_with(suffix) {
                let rest = original.get(prefix.len()..original.len() - suffix.len())?;
                return Some((rest.to_owned(), *role, *language));
            }
            // "Lege Kunde Muster GmbH an, Hauptstr. 1, 12345 Berlin".
            let at = lower.find(&format!("{suffix},"))?;
            let (name, facts) = (
                original.get(prefix.len()..at)?,
                original.get(at + suffix.len()..)?,
            );
            Some((format!("{name}{facts}"), *role, *language))
        })?;
    let (name, contact, address) = match rest.split_once(',').and_then(|(name, facts)| {
        let (address, contact) = address_and_contact(facts)?;
        Some((clean(name)?, contact, Some(address)))
    }) {
        Some(parts) => parts,
        None => {
            let (name, contact) = name_and_mail(&rest)?;
            (name, contact, None)
        }
    };
    Some((
        Command::Partner {
            role,
            name: Some(name),
            contact,
            address,
            attached: None,
        },
        language,
    ))
}

/// "Muster GmbH mit anna@muster.example": the name and the mail address in it.
fn name_and_mail(text: &str) -> Option<(String, Option<String>)> {
    let mut contact = None;
    let mut words = Vec::new();
    for word in text.split_whitespace() {
        let bare = word.trim_matches(|c: char| matches!(c, ',' | '<' | '>' | '(' | ')' | ';'));
        if bare.contains('@') && contact.is_none() {
            contact = Some(bare.to_owned());
        } else if !matches!(
            word.to_lowercase().as_str(),
            "mit" | "with" | "e-mail" | "mail"
        ) {
            words.push(word);
        }
    }
    Some((clean(&words.join(" "))?, contact))
}

/// "Hauptstr. 1, 12345 Berlin, Anna Muster, anna@muster.example": the address, and as contact
/// whatever else is said. `None` without a whole address.
fn address_and_contact(text: &str) -> Option<(Value, Option<String>)> {
    const COUNTRIES: &[&str] = &[
        "deutschland",
        "germany",
        "österreich",
        "austria",
        "schweiz",
        "switzerland",
    ];
    let parts: Vec<&str> = text
        .split([',', ';'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let facts = partner_facts(&parts.join("\n"));
    let address = facts.address()?;
    let city = format!("{} {}", facts.postal_code?, facts.city?);
    let street = facts.street?;
    let contact: Vec<&str> = parts
        .into_iter()
        .filter(|part| {
            *part != street && *part != city && !COUNTRIES.contains(&part.to_lowercase().as_str())
        })
        .collect();
    Some((address, clean(&contact.join(", "))))
}

const LIKE_NUMBER: &[(&str, Language)] = &[
    ("angebot wie ", Language::German),
    ("neues angebot wie ", Language::German),
    ("erstelle ein angebot wie ", Language::German),
    ("erstelle angebot wie ", Language::German),
    ("kopiere angebot ", Language::German),
    ("angebot kopieren ", Language::German),
    ("quotation like ", Language::English),
    ("new quotation like ", Language::English),
    ("create a quotation like ", Language::English),
    ("copy quotation ", Language::English),
];

const LAST_TIME: &[&str] = &[
    " wie letztes mal",
    " wie beim letzten mal",
    " wie das letzte mal",
    " wie zuletzt",
    " like last time",
    " like the last one",
];

const LIKE_CUSTOMER: &[(&str, Language)] = &[
    ("angebot für kunde ", Language::German),
    ("angebot für kunden ", Language::German),
    ("angebot für den kunden ", Language::German),
    ("angebot für ", Language::German),
    ("erstelle ein angebot für ", Language::German),
    ("erstelle angebot für ", Language::German),
    ("bereite ein angebot für ", Language::German),
    ("quotation for customer ", Language::English),
    ("quotation for ", Language::English),
    ("create a quotation for ", Language::English),
    ("prepare a quotation for ", Language::English),
];

/// "Angebot wie SQ-12", "Angebot für Muster GmbH wie letztes Mal".
fn like(original: &str, lower: &str) -> Option<(Command, Language)> {
    for (prefix, language) in LIKE_NUMBER {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let rest = rest.trim().strip_prefix("angebot ").unwrap_or(rest.trim());
            let rest = rest.strip_prefix("quotation ").unwrap_or(rest);
            // "SQ-12" as people write it.
            let rest = rest
                .strip_prefix("sq-")
                .filter(|digits| digits.len() < 8 && !digits.is_empty())
                .filter(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
                .unwrap_or(rest);
            if !rest.contains(' ') {
                let number = actions::quotation_number(rest)?;
                return Some((Command::Like(Like::Number(number)), *language));
            }
        }
    }
    let lower = lower.trim_end_matches(" vor");
    let original = &original[..lower.len()];
    let (end, _) = LAST_TIME
        .iter()
        .find_map(|suffix| lower.strip_suffix(suffix).map(|rest| (rest.len(), suffix)))?;
    let (prefix, language) = LIKE_CUSTOMER
        .iter()
        .find(|(prefix, _)| lower.starts_with(prefix))?;
    let customer = clean(original.get(prefix.len()..end)?)?;
    Some((Command::Like(Like::LastFor(customer)), *language))
}

/// The commands of this module, as people say them.
pub(super) fn recognize(original: &str, lower: &str) -> Option<(Command, Language)> {
    like(original, lower)
        .or_else(|| article(original, lower))
        .or_else(|| partner(original, lower))
}

/// Whether a file is a customer asking for a quotation, and not a supplier answering ours.
fn inquiry(text: &str) -> bool {
    let lower = text.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    has(&[
        "anfrage",
        "um ein angebot",
        "um ihr angebot",
        "bieten sie uns",
        "angebot für folgende",
        "request for quotation",
        "request for quote",
        "please quote",
        "send us a quotation",
        "send us an offer",
        "inquiry",
        "enquiry",
    ]) && !has(&[
        "ihre anfrage",
        "unser angebot",
        "angebotsnummer",
        "angebots-nr",
        "einzelpreis",
        "listenpreis",
        "your inquiry",
        "your enquiry",
        "your request",
        "our quotation",
        "unit price",
    ])
}

/// What a question about an attached file asks for: a purchase order when it says to order, a
/// partner when it names one, a quotation when the file is a customer's inquiry and the question
/// names no article, else an Article (the usual case: a datasheet or a supplier's quotation).
pub(in crate::workspace) fn from_attached(
    question: &str,
    attached: Attached,
) -> (Command, Language) {
    if let Some(language) = company::asks_for_logo(question) {
        return (Command::CompanyLogo(Some(attached)), language);
    }
    let lower = question.to_lowercase();
    // "Lege Artikel SM-48 Servomotor an" with a picture: the words name it, the file adds to it.
    match recognize(question.trim(), lower.trim()) {
        Some((Command::Article { sku, name, .. }, language)) => {
            let attached = Some(attached);
            return (
                Command::Article {
                    sku,
                    name,
                    attached,
                },
                language,
            );
        }
        Some((
            Command::Partner {
                role,
                name,
                contact,
                address,
                ..
            },
            language,
        )) => {
            let attached = Some(attached);
            return (
                Command::Partner {
                    role,
                    name,
                    contact,
                    address,
                    attached,
                },
                language,
            );
        }
        _ => {}
    }
    let language = if question.trim().is_empty() {
        Language::guess(&attached.text)
    } else {
        Language::guess(question)
    };
    let role = if ["lieferant", "supplier"]
        .iter()
        .any(|word| lower.contains(word))
    {
        Some(Role::Supplier)
    } else if ["kunde", "kunden", "customer"].iter().any(|word| {
        lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| w == *word)
    }) {
        Some(Role::Customer)
    } else {
        None
    };
    let names_article = lower.contains("artikel") || lower.contains("article");
    let command = match role {
        None | Some(Role::Supplier) if !names_article && offer::asks_to_order(question) => {
            Command::Offer(attached)
        }
        None if !names_article && inquiry(&attached.text) => Command::Inquiry(attached),
        Some(role) => Command::Partner {
            role,
            name: None,
            contact: None,
            address: None,
            attached: Some(attached),
        },
        None => Command::Article {
            sku: None,
            name: None,
            attached: Some(attached),
        },
    };
    (command, language)
}

// --- reading a file's text -------------------------------------------------------------

/// The value after one of `labels` on a line ("Artikelnummer: LG-20/7"), or on the next line.
fn labelled(text: &str, labels: &[&str]) -> Option<String> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    for (index, line) in lines.iter().enumerate() {
        let lower = line.to_lowercase();
        for label in labels {
            // "Artikelnummer" and "Artikel-Nr." are other labels than "Artikel".
            let whole = lower
                .strip_prefix(label)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '-'));
            if !whole {
                continue;
            }
            let rest = line.get(label.len()..).unwrap_or_default();
            let rest = rest.trim_start_matches(|c: char| c == ':' || c == '.' || c.is_whitespace());
            let value = if rest.is_empty() {
                lines.get(index + 1).copied().unwrap_or_default()
            } else {
                rest
            };
            if let Some(value) = clean(value) {
                return Some(value);
            }
        }
    }
    None
}

const NAME_LABELS: &[&str] = &[
    "bezeichnung",
    "artikelbezeichnung",
    "produktbezeichnung",
    "produkt",
    "product name",
    "product",
    "description",
    "beschreibung",
    "artikel",
];
const NUMBER_LABELS: &[&str] = &[
    "artikelnummer",
    "artikel-nr",
    "artikel nr",
    "art.-nr",
    "art-nr",
    "art. nr",
    "bestellnummer",
    "bestell-nr",
    "best.-nr",
    "typ",
    "type",
    "part number",
    "part no",
    "item number",
    "item no",
    "order number",
    "order code",
    "sku",
    "mpn",
];
const PRICE_LABELS: &[&str] = &[
    "einzelpreis",
    "stückpreis",
    "preis",
    "nettopreis",
    "netto",
    "unit price",
    "price",
    "net price",
];
const MANUFACTURER_LABELS: &[&str] = &["hersteller", "manufacturer", "marke", "brand"];
const UNIT_LABELS: &[&str] = &[
    "mengeneinheit",
    "einheit",
    "verpackungseinheit",
    "unit of measure",
    "unit",
    "uom",
];
const LEAD_TIME_LABELS: &[&str] = &[
    "lieferzeit",
    "lieferfrist",
    "liefertermin",
    "lead time",
    "delivery time",
];
const SUPPLIER_LABELS: &[&str] = &["lieferant", "anbieter", "supplier", "vendor"];

/// The unit code a word names: "Stück", "Stk.", "pcs" are pieces (EA), "m", "kg", "l", "h".
pub(super) fn unit_code(word: &str) -> Option<&'static str> {
    let word = word
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    Some(match word.as_str() {
        "stück" | "stueck" | "stk" | "st" | "pcs" | "pc" | "piece" | "pieces" | "ea" | "each" => {
            "EA"
        }
        "m" | "meter" | "metre" | "lfm" => "M",
        "kg" | "kilogramm" | "kilogram" => "KG",
        "g" | "gramm" | "gram" => "G",
        "l" | "liter" | "litre" => "L",
        "h" | "std" | "stunde" | "stunden" | "hour" | "hours" => "H",
        _ => return None,
    })
}

/// The unit a price is quoted per: "12,50 € je Stück", "EUR/m", "per kg", or a unit line.
fn price_unit(text: &str) -> Option<&'static str> {
    if let Some(unit) = labelled(text, UNIT_LABELS).as_deref().and_then(unit_code) {
        return Some(unit);
    }
    text.lines()
        .filter(|line| euro(line).is_some())
        .find_map(|line| {
            let lower = line.to_lowercase();
            ["je ", "pro ", "per ", "/"].iter().find_map(|marker| {
                let (_, after) = lower.rsplit_once(marker)?;
                unit_code(after.split_whitespace().next()?)
            })
        })
}

/// Calendar days of a lead time: "10 Tage", "3 Wochen", "10 Arbeitstage", "2-3 weeks" (the
/// longer end), "14 days".
fn lead_days(text: &str) -> Option<u32> {
    let value = labelled(text, LEAD_TIME_LABELS)?.to_lowercase();
    let numbers: Vec<u32> = value
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|digits| digits.parse().ok())
        .collect();
    let count = *numbers.iter().take(2).max()?;
    let days = if value.contains("woche") || value.contains("week") || value.contains("kw") {
        count.checked_mul(7)?
    } else if value.contains("arbeitstag")
        || value.contains("werktag")
        || value.contains("working day")
        || value.contains("business day")
    {
        count.checked_mul(7)?.div_ceil(5)
    } else if value.contains("tag") || value.contains("day") {
        count
    } else {
        return None;
    };
    (days <= 365).then_some(days)
}

/// "Label: value" lines of a file, for matching attribute names.
fn labelled_lines(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (label, value) = line.split_once(':')?;
            let (label, value) = (clean(label)?, clean(value)?);
            (label.chars().count() <= 60).then_some((label, value))
        })
        .take(200)
        .collect()
}

/// An amount in EUR as an exact decimal string: "12,50 €", "1.234,50 EUR", "EUR 12.50".
pub(super) fn euro(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    if !(lower.contains('€') || lower.contains("eur")) {
        return None;
    }
    let digits: String = text
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '\''))
        .collect();
    let digits = digits.trim_end_matches(['.', ',']);
    // The last separator followed by one or two digits is the decimal point.
    let (whole, fraction) = match digits.rfind(['.', ',']) {
        Some(at) if (1..=2).contains(&(digits.len() - at - 1)) => {
            (&digits[..at], &digits[at + 1..])
        }
        _ => (digits, ""),
    };
    let whole: String = whole.chars().filter(char::is_ascii_digit).collect();
    if whole.is_empty() || whole.len() > 12 {
        return None;
    }
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let fraction = fraction.trim_end_matches('0');
    Some(if fraction.is_empty() {
        whole.to_owned()
    } else {
        format!("{whole}.{fraction}")
    })
}

/// The facts of an Article a datasheet or quotation names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::workspace) struct ArticleFacts {
    pub(super) name: Option<String>,
    pub(super) number: Option<String>,
    pub(super) price: Option<String>,
    pub(super) manufacturer: Option<String>,
    /// The company the file comes from: a supplier's quotation names it in its letterhead.
    pub(super) supplier: Option<String>,
    pub(super) unit: Option<&'static str>,
    pub(super) lead_time_days: Option<u32>,
    /// What kind of article it is; a file does not say, a program may.
    pub(super) kind: Option<&'static str>,
    pub(super) sales_price: Option<String>,
    /// The company's class, with the values of its attributes and tags, as a program names them.
    pub(super) class: Option<String>,
    pub(super) attributes: Vec<(String, String)>,
    pub(super) tags: Vec<String>,
}

impl ArticleFacts {
    /// The unit it is measured in, when it is not counted in pieces.
    pub(super) fn measured(&self) -> Option<&'static str> {
        self.unit.filter(|unit| matches!(*unit, "M" | "KG"))
    }

    /// Whether it says more than the commercial data.
    pub(super) fn describes(&self) -> bool {
        self.class.is_some() || !self.attributes.is_empty() || !self.tags.is_empty()
    }

    /// Whether it says how the article is bought.
    pub(super) fn buys(&self) -> bool {
        self.price.is_some()
            || self.supplier.is_some()
            || self.lead_time_days.is_some()
            || self.number.is_some()
    }
}

pub(super) fn article_facts(text: &str) -> ArticleFacts {
    // "Artikel Nr. MV 24/2" starts with a name's label and is a number.
    let named: Vec<&str> = text
        .lines()
        .filter(|line| labelled(line, NUMBER_LABELS).is_none())
        .collect();
    let name = labelled(&named.join("\n"), NAME_LABELS).or_else(|| {
        // Else the first line that reads like a name: letters, not a heading word alone.
        text.lines()
            .map(str::trim)
            .filter(|line| line.chars().filter(|c| c.is_alphabetic()).count() >= 4)
            .filter(|line| !line.contains('@') && !line.to_lowercase().contains("angebot"))
            // The letterhead names who sent the file, not what is in it.
            .filter(|line| !names_company(line))
            .find_map(clean)
    });
    let price = labelled(text, PRICE_LABELS)
        .as_deref()
        .and_then(euro)
        .or_else(|| text.lines().find_map(euro));
    ArticleFacts {
        name,
        number: labelled(text, NUMBER_LABELS).and_then(|number| {
            if number.len() <= 40 {
                Some(number)
            } else {
                number.split_whitespace().next().map(str::to_owned)
            }
        }),
        price,
        manufacturer: labelled(text, MANUFACTURER_LABELS),
        supplier: labelled(text, SUPPLIER_LABELS).or_else(|| partner_facts(text).name),
        unit: price_unit(text),
        lead_time_days: lead_days(text),
        ..ArticleFacts::default()
    }
}

/// A company's name and address as a letterhead or signature shows them.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct PartnerFacts {
    name: Option<String>,
    street: Option<String>,
    postal_code: Option<String>,
    city: Option<String>,
    country: Option<&'static str>,
    mail: Option<String>,
}

impl PartnerFacts {
    /// Master Data's address, once every part of it is known.
    fn address(&self) -> Option<Value> {
        Some(json!({
            "street": self.street.as_ref()?,
            "postal_code": self.postal_code.as_ref()?,
            "city": self.city.as_ref()?,
            "country": self.country?,
        }))
    }
}

const LEGAL_FORMS: &[&str] = &[
    " gmbh", " ag", " kg", " ohg", " ug", " e.k.", " gbr", " se", " ltd", " inc", " llc", " mbh",
];

/// The lines of a letter that name a company, each once, at most five.
pub(super) fn companies(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for name in text
        .lines()
        .map(str::trim)
        .filter(|line| names_company(line))
        .filter_map(clean)
    {
        if !found.contains(&name) && found.len() < 5 {
            found.push(name);
        }
    }
    found
}

fn names_company(line: &str) -> bool {
    let lower = format!("{} ", line.to_lowercase());
    LEGAL_FORMS
        .iter()
        .any(|form| lower.contains(&format!("{form} ")))
}

pub(super) fn partner_facts(text: &str) -> PartnerFacts {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let mut facts = PartnerFacts {
        name: lines
            .iter()
            .find(|line| names_company(line))
            .and_then(|line| clean(line)),
        mail: text
            .split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | ',' | ';' | '(' | ')'))
            .find(|word| word.contains('@') && word.contains('.'))
            .map(|word| word.trim_end_matches('.').to_owned()),
        ..PartnerFacts::default()
    };
    for (index, line) in lines.iter().enumerate() {
        let (code, city) = line.split_once(' ').unwrap_or((line, ""));
        let digits = code.bytes().all(|b| b.is_ascii_digit());
        let country = match code.len() {
            5 if digits => Some("DE"),
            4 if digits => {
                let lower = text.to_lowercase();
                if lower.contains("österreich") || lower.contains("austria") {
                    Some("AT")
                } else if lower.contains("schweiz") || lower.contains("switzerland") {
                    Some("CH")
                } else {
                    None
                }
            }
            _ => None,
        };
        if let (Some(country), Some(city), Some(street)) = (
            country,
            clean(city),
            index
                .checked_sub(1)
                .and_then(|previous| lines.get(previous)),
        ) && street.bytes().any(|b| b.is_ascii_digit())
        {
            facts.street = clean(street);
            facts.postal_code = Some(code.to_owned());
            facts.city = Some(city);
            facts.country = Some(country);
            break;
        }
    }
    facts
}

// --- preparing ------------------------------------------------------------------------

pub(super) fn say_source(run: &mut Run<'_>, attached: &Attached) {
    let label = text(&attached.source["label"])
        .unwrap_or(&attached.file_name)
        .to_owned();
    run.say(
        format!("From {label} ({}):", attached.file_name),
        format!("Aus {label} ({}):", attached.file_name),
    );
}

/// Records whose name looks like `name`, as "CODE (Name)", for the duplicate warning.
async fn similar(
    run: &mut Run<'_>,
    tool: Tool,
    arguments: Value,
    code: &str,
) -> Result<Vec<String>, StatusCode> {
    let (outcome, found) = run.read(tool, arguments).await?;
    if outcome != Outcome::Found {
        return Ok(Vec::new());
    }
    Ok(found["matches"]
        .as_array()
        .into_iter()
        .flatten()
        .take(3)
        .filter_map(|row| Some(format!("{} ({})", text(&row[code])?, text(&row["name"])?)))
        .collect())
}

pub(super) async fn prepare_article(
    run: &mut Run<'_>,
    sku: Option<String>,
    name: Option<String>,
    attached: Option<Attached>,
) -> Result<(), StatusCode> {
    let facts = attached
        .as_ref()
        .map(|attached| article_facts(&attached.text))
        .unwrap_or_default();
    if let Some(attached) = &attached {
        say_source(run, attached);
    }
    if let Some(articles) = attached
        .as_ref()
        .and_then(|attached| attached.articles.clone())
    {
        return prepare_first_new(run, articles, attached).await;
    }
    let unreadable = attached
        .as_ref()
        .is_some_and(|attached| attached.text.trim().is_empty());
    if unreadable && name.is_none() {
        run.say(
            "I cannot read text in this file (a picture or a scan). Tell me the SKU and name with it, e.g. \"Create article NM-2000 Standard motor 2 kW\"".to_owned(),
            "In dieser Datei kann ich keinen Text lesen (ein Bild oder ein Scan). Nenn mir SKU und Bezeichnung dazu, z. B. „Lege Artikel NM-2000 Normmotor 2 kW an“".to_owned(),
        );
        return Ok(());
    }
    let Some(name) = name.or_else(|| facts.name.clone()) else {
        run.say(
            "I found no article name in the file. Tell me the SKU and name, e.g. \"Create article NM-2000 Standard motor 2 kW\"".to_owned(),
            "In der Datei habe ich keine Artikelbezeichnung gefunden. Nenn mir SKU und Bezeichnung, z. B. „Lege Artikel NM-2000 Normmotor 2 kW an“".to_owned(),
        );
        return Ok(());
    };
    let from_number = facts.number.as_deref().and_then(sku_of);
    let Some(sku) = sku.as_deref().and_then(sku_of).or(from_number) else {
        run.say(
            format!("I found no article number for \"{name}\". Tell me the SKU, e.g. \"Create article NM-2000 {name}\""),
            format!("Für „{name}“ habe ich keine Artikelnummer gefunden. Nenn mir die SKU, z. B. „Lege Artikel NM-2000 {name} an“"),
        );
        return Ok(());
    };
    let (outcome, existing) = run.read(Tool::ArticleBySku, json!({"sku": sku})).await?;
    if outcome == Outcome::Found {
        let current = text(&existing["name"]).unwrap_or_default().to_owned();
        run.say(
            format!("Article {sku} already exists ({current}); nothing new is needed."),
            format!("Den Artikel {sku} gibt es schon ({current}); ein neuer ist nicht nötig."),
        );
        return Ok(());
    }
    register_article(run, sku, name, facts, attached).await
}

/// A new Article with what the person or their program states about it.
pub(super) async fn prepare_stated(
    run: &mut Run<'_>,
    sku: String,
    name: String,
    facts: ArticleFacts,
) -> Result<(), StatusCode> {
    let stated = sku;
    let Some(sku) = sku_of(&stated) else {
        run.say(
            "An article number has 1 to 32 letters, digits and hyphens.".to_owned(),
            "Eine Artikelnummer hat 1 bis 32 Buchstaben, Ziffern und Bindestriche.".to_owned(),
        );
        return Ok(());
    };
    let other = article_list::other_spelling(&stated, &sku);
    article_list::say_respelled(run, other.as_slice());
    let (outcome, existing) = run.read(Tool::ArticleBySku, json!({"sku": sku})).await?;
    if outcome == Outcome::Found {
        let current = text(&existing["name"]).unwrap_or_default().to_owned();
        run.say(
            format!("Article {sku} already exists ({current}); nothing new is needed."),
            format!("Den Artikel {sku} gibt es schon ({current}); ein neuer ist nicht nötig."),
        );
        return Ok(());
    }
    if let Some(named) = &facts.supplier
        && known_supplier(run, named).await?.is_none()
    {
        run.say(
            format!("I found no single supplier \"{named}\"; create the supplier first or name its code."),
            format!("Einen eindeutigen Lieferanten „{named}“ habe ich nicht gefunden; leg ihn zuerst an oder nenn seine Nummer."),
        );
        return Ok(());
    }
    register_article(run, sku, name, facts, None).await
}

/// The articles of a file that do not exist yet: all of them in one list. For a person who may not
/// import, the first one, and the rest is named: asked again after the confirmation, the next one
/// follows.
async fn prepare_first_new(
    run: &mut Run<'_>,
    articles: Vec<ArticleFacts>,
    attached: Option<Attached>,
) -> Result<(), StatusCode> {
    if articles.is_empty() {
        run.say(
            "I found no article in this file.".to_owned(),
            "In dieser Datei habe ich keinen Artikel gefunden.".to_owned(),
        );
        return Ok(());
    }
    let numbered: Vec<Listed> = articles
        .iter()
        .filter_map(|facts| {
            Some(Listed {
                sku: facts.number.as_deref().and_then(sku_of)?,
                name: facts.name.clone()?,
                rename: None,
                facts: facts.clone(),
            })
        })
        .collect();
    if numbered.len() > 1 && run.granted.contains(&intent::Catalog::MasterDataImport) {
        let source = attached.map(|attached| attached.source);
        article_list::prepare(run, numbered, Some(source.unwrap_or_default())).await?;
        let unnumbered: Vec<String> = articles
            .into_iter()
            .filter(|facts| facts.number.as_deref().and_then(sku_of).is_none())
            .filter_map(|facts| facts.name)
            .collect();
        say_unnumbered(run, &unnumbered);
        return Ok(());
    }
    let mut existing = Vec::new();
    let mut unnumbered = Vec::new();
    let mut chosen = None;
    let mut waiting = Vec::new();
    for facts in articles {
        let Some(name) = facts.name.clone() else {
            continue;
        };
        let Some(sku) = facts.number.as_deref().and_then(sku_of) else {
            unnumbered.push(name);
            continue;
        };
        if chosen.is_some() {
            waiting.push(format!("{sku} ({name})"));
            continue;
        }
        let (outcome, _) = run.read(Tool::ArticleBySku, json!({"sku": sku})).await?;
        if outcome == Outcome::Found {
            existing.push(sku);
        } else {
            chosen = Some((sku, name, facts));
        }
    }
    if !existing.is_empty() {
        let list = existing.join(", ");
        run.say(
            format!("Already registered: {list}."),
            format!("Schon angelegt: {list}."),
        );
    }
    if let Some((sku, name, facts)) = chosen {
        let mailed = attached
            .as_ref()
            .is_some_and(|attached| attached.sender.is_some());
        register_article(run, sku, name, facts, attached).await?;
        if !waiting.is_empty() {
            let list = waiting.join(", ");
            let (english, german) = if mailed {
                (
                    "choose \"Prepare proposals\" at the mail again",
                    "wähl dann an der Mail noch einmal „Vorschläge vorbereiten“",
                )
            } else {
                (
                    "send me the file again",
                    "schick mir die Datei dann noch einmal",
                )
            };
            run.say(
                format!("Also in the file: {list}. Confirm this one first, then {english}."),
                format!("Außerdem in der Datei: {list}. Bestätige zuerst diesen und {german}."),
            );
        }
    }
    say_unnumbered(run, &unnumbered);
    Ok(())
}

fn say_unnumbered(run: &mut Run<'_>, unnumbered: &[String]) {
    if let Some(name) = unnumbered.first() {
        let list = unnumbered.join(", ");
        run.say(
            format!("Without an article number in the file: {list}. Tell me the SKU, e.g. \"Create article NM-2000 {name}\""),
            format!("Ohne Artikelnummer in der Datei: {list}. Nenn mir die SKU, z. B. „Lege Artikel NM-2000 {name} an“"),
        );
    }
}

/// The proposal for one new Article with everything the file says about it.
async fn register_article(
    run: &mut Run<'_>,
    sku: String,
    name: String,
    mut facts: ArticleFacts,
    attached: Option<Attached>,
) -> Result<(), StatusCode> {
    let alike = similar(run, Tool::ArticleSearch, json!({"query": name}), "sku").await?;
    let mut facts_shown = Vec::new();
    if let Some(number) = &facts.number {
        facts_shown.push(json!({"key": "supplier_article_number", "value": number}));
    }
    if let Some(price) = &facts.price {
        let unit = facts.unit.unwrap_or("EA");
        facts_shown.push(json!({"key": "price", "value": {"amount": price, "currency": "EUR", "per": {"value": "1", "unit": unit}}}));
    }
    if let Some(manufacturer) = &facts.manufacturer {
        facts_shown.push(json!({"key": "manufacturer", "value": manufacturer}));
    }
    if let Some(days) = facts.lead_time_days {
        facts_shown.push(json!({"key": "lead_time_days", "value": days.to_string()}));
    }
    let supplier = match facts.supplier.as_ref().or(facts.manufacturer.as_ref()) {
        Some(named) => known_supplier(run, named).await?,
        None => None,
    };
    if let Some((_, code, supplier_name)) = &supplier {
        facts_shown.push(json!({"key": "supplier", "value": format!("{code} ({supplier_name})")}));
    }
    let attributes = match &attached {
        // The values of a file with several articles belong to one of them only.
        Some(attached)
            if attached
                .articles
                .as_ref()
                .is_none_or(|articles| articles.len() == 1) =>
        {
            attribute_values(run, &attached.text).await
        }
        _ => Vec::new(),
    };
    let words = [Some(name.as_str()), facts.manufacturer.as_deref()];
    let tags = suggested_tags(run, &words).await;
    run.say(
        format!("Register article {sku} \"{name}\" as a draft."),
        format!("Artikel {sku} „{name}“ als Entwurf anlegen."),
    );
    if facts.price.is_some() && run.denied.contains(&intent::PURCHASE_PRICE_READ) {
        facts.price = None;
        run.say(
            "I leave out the purchase price: you may not see or set purchase prices.".to_owned(),
            "Den Einkaufspreis übernehme ich nicht: Du darfst Einkaufspreise nicht sehen oder setzen.".to_owned(),
        );
    }
    let commercial = commercial(&facts, supplier.as_ref());
    match (&commercial, &facts.price) {
        (Some(_), _) => {
            let (english, german) = commercial_words(&facts, supplier.as_ref());
            run.say(
                format!("After confirming, the article also gets {english}."),
                format!("Nach dem Bestätigen bekommt der Artikel auch {german}."),
            );
        }
        (None, Some(price)) => run.say(
            format!(
                "The file names a price of {}; set prices and the supplier on the article after confirming.",
                super::amount::money(&cents(price), "EUR", Language::English)
            ),
            format!(
                "Die Datei nennt einen Preis von {}; Preise und Lieferant trägst du nach dem Bestätigen am Artikel ein.",
                super::amount::money(&cents(price), "EUR", Language::German)
            ),
        ),
        (None, None) => {}
    }
    if supplier.is_some() && facts.lead_time_days.is_none() {
        run.say(
            "No lead time is given; add the supplier with its lead time on the article.".to_owned(),
            "Eine Lieferzeit ist nicht angegeben; den Lieferanten trägst du mit Lieferzeit am Artikel ein.".to_owned(),
        );
    }
    if !attributes.is_empty() {
        let list = attributes
            .iter()
            .filter_map(|pair| {
                Some(format!(
                    "{} {}",
                    text(&pair["name"])?,
                    text(&pair["value"])?
                ))
            })
            .collect::<Vec<_>>()
            .join(", ");
        run.say(
            format!("Attributes in the file: {list}; assign them with the article's class after confirming."),
            format!("Merkmale in der Datei: {list}; du ordnest sie nach dem Bestätigen mit der Klasse des Artikels zu."),
        );
    }
    say_tags(run, &tags);
    if !alike.is_empty() {
        let list = alike.join(", ");
        run.say(
            format!(
                "Similar articles already exist: {list}. Check first that it is not one of them."
            ),
            format!(
                "Ähnliche Artikel gibt es schon: {list}. Prüf zuerst, ob es nicht einer davon ist."
            ),
        );
    }
    let mut details = json!({
        "article": {"sku": sku, "name": name, "lifecycle": "draft"},
        "facts": facts_shown,
        "similar": alike,
        "source": attached.as_ref().map(|attached| attached.source.clone()),
    });
    if let Some(commercial) = commercial {
        details["commercial"] = commercial;
    }
    if !attributes.is_empty() {
        details["attributes"] = json!(attributes);
    }
    if !tags.is_empty() {
        details["tags"] = json!(tags);
    }
    run.prepared = Some(Prepared {
        kind: Kind::ArticleRegistration,
        path: "/v1/articles:register".to_owned(),
        body: json!({"sku": sku, "name": name, "lifecycle": "draft"}),
        summary: String::new(),
        details,
    });
    Ok(())
}

/// A euro amount with two decimals for reading: "412.5" as "412.50".
fn cents(amount: &str) -> String {
    match amount.split_once('.') {
        Some((whole, fraction)) if fraction.len() < 2 => format!("{whole}.{fraction:0<2}"),
        Some(_) => amount.to_owned(),
        None => format!("{amount}.00"),
    }
}

/// The one supplier whose name matches `named`: (id, code, name).
pub(super) async fn known_supplier(
    run: &mut Run<'_>,
    named: &str,
) -> Result<Option<(String, String, String)>, StatusCode> {
    if !run.granted.contains(&intent::Catalog::Partner) {
        return Ok(None);
    }
    let (outcome, found) = run
        .read(
            Tool::PartnerSearch,
            json!({"role": "supplier", "query": named}),
        )
        .await?;
    if outcome != Outcome::Found {
        return Ok(None);
    }
    let rows: Vec<&Value> = found["matches"].as_array().into_iter().flatten().collect();
    let exact: Vec<&&Value> = rows
        .iter()
        .filter(|row| {
            ["name", "code"]
                .iter()
                .any(|key| text(&row[*key]).is_some_and(|known| known.eq_ignore_ascii_case(named)))
        })
        .collect();
    let row = match (exact.as_slice(), rows.as_slice()) {
        ([row], _) => **row,
        ([], [row]) => *row,
        _ => return Ok(None),
    };
    let id = text(&row["id"]).or_else(|| text(&row["partner_id"]));
    Ok(match (id, text(&row["code"]), text(&row["name"])) {
        (Some(id), Some(code), Some(name)) => {
            Some((id.to_owned(), code.to_owned(), name.to_owned()))
        }
        _ => None,
    })
}

/// What `set-commercial` takes over after the Article exists: the purchase price and the
/// preferred supplier with lead time and the supplier's number. Without either, nothing.
fn commercial(facts: &ArticleFacts, supplier: Option<&(String, String, String)>) -> Option<Value> {
    let mut body = json!({"kind": facts.kind.unwrap_or("bought_in_part")});
    for (key, price) in [
        ("purchase_price", &facts.price),
        ("sales_price", &facts.sales_price),
    ] {
        if let Some(price) = price {
            body[key] = json!({
                "amount": price, "currency": "EUR",
                "per": {"value": "1", "unit": facts.unit.unwrap_or("EA")},
            });
        }
    }
    if let (Some((id, _, _)), Some(days)) = (supplier, facts.lead_time_days) {
        let mut preferred = json!({"partner_id": id, "lead_time_days": days});
        if let Some(number) = facts.number.as_deref().filter(|number| number.len() <= 64) {
            preferred["supplier_article_number"] = json!(number);
        }
        body["preferred_supplier"] = preferred;
    }
    (facts.kind.is_some() || body.as_object().is_some_and(|body| body.len() > 1)).then_some(body)
}

/// The kinds Master Data knows, as a sentence names them.
pub(super) const ARTICLE_KINDS: [(&str, &str, &str); 5] = [
    ("bought_in_part", "bought-in part", "Zukaufteil"),
    ("machine", "machine", "Maschine"),
    ("spare_part", "spare part", "Ersatzteil"),
    ("goods", "trading goods", "Handelsware"),
    ("service", "service", "Dienstleistung"),
];

fn commercial_words(
    facts: &ArticleFacts,
    supplier: Option<&(String, String, String)>,
) -> (String, String) {
    let mut english = Vec::new();
    let mut german = Vec::new();
    if let Some((_, said, gesagt)) = facts
        .kind
        .and_then(|kind| ARTICLE_KINDS.into_iter().find(|(known, ..)| *known == kind))
    {
        english.push(format!("the kind {said}"));
        german.push(format!("die Art {gesagt}"));
    }
    let (per_en, per_de) = match facts.unit.unwrap_or("EA") {
        "EA" => ("piece".to_owned(), "Stück".to_owned()),
        "H" => ("hour".to_owned(), "Stunde".to_owned()),
        "LS" => ("flat rate".to_owned(), "Pauschale".to_owned()),
        other => (other.to_lowercase(), other.to_lowercase()),
    };
    for (price, said, gesagt) in [
        (&facts.price, "purchase", "Einkaufspreis"),
        (&facts.sales_price, "sales", "Verkaufspreis"),
    ] {
        let Some(price) = price else { continue };
        english.push(format!(
            "the {said} price {} per {per_en}",
            super::amount::money(&cents(price), "EUR", Language::English)
        ));
        german.push(format!(
            "den {gesagt} {} je {per_de}",
            super::amount::money(&cents(price), "EUR", Language::German)
        ));
    }
    if let (Some((_, code, name)), Some(days)) = (supplier, facts.lead_time_days) {
        english.push(format!(
            "the supplier {code} ({name}) with {days} days lead time"
        ));
        german.push(format!(
            "den Lieferanten {code} ({name}) mit {days} Tagen Lieferzeit"
        ));
    }
    (english.join(" and "), german.join(" und "))
}

/// Values in the file for attributes the company defined: "Nennleistung: 2 kW".
async fn attribute_values(run: &Run<'_>, file: &str) -> Vec<Value> {
    let lines = labelled_lines(file);
    if lines.is_empty() {
        return Vec::new();
    }
    let mut names: Vec<String> = Vec::new();
    let mut path = "/v1/classification/attributes?limit=50".to_owned();
    for _ in 0..MAX_ATTRIBUTE_PAGES {
        let read = run
            .owners
            .get(Owner::MasterData, &path, run.scope, run.bearer);
        let Ok(Some(page)) = read.await else { break };
        let items = page["items"].as_array().into_iter().flatten();
        names.extend(items.filter_map(|item| text(&item["name"]).map(str::to_owned)));
        let Some(after) = text(&page["next_after"]) else {
            break;
        };
        path = format!("/v1/classification/attributes?limit=50&after={after}");
    }
    let mut found = Vec::new();
    for (label, value) in &lines {
        if let Some(name) = names.iter().find(|name| name.eq_ignore_ascii_case(label))
            && !found.iter().any(|pair: &Value| pair["name"] == **name)
        {
            found.push(json!({"name": name, "value": value}));
        }
        if found.len() == 8 {
            break;
        }
    }
    found
}

/// Tags of the company's vocabulary that a word of the record already says: "Antrieb" for
/// "Servoantrieb SA-200". At most five, in vocabulary order; none when tags are not readable.
pub(super) async fn suggested_tags(run: &Run<'_>, words: &[Option<&str>]) -> Vec<String> {
    let Ok(Some(vocabulary)) = run
        .owners
        .get(Owner::MasterData, "/v1/tags", run.scope, run.bearer)
        .await
    else {
        return Vec::new();
    };
    let names: Vec<&str> = vocabulary["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| text(&item["name"]))
        .collect();
    matching_tags(&names, words)
}

fn matching_tags(names: &[&str], words: &[Option<&str>]) -> Vec<String> {
    let said = words
        .iter()
        .flatten()
        .map(|word| word.to_lowercase())
        .collect::<Vec<_>>()
        .join(" ");
    names
        .iter()
        .filter(|name| name.chars().count() >= 3 && said.contains(&name.to_lowercase()))
        .take(5)
        .map(|name| (*name).to_owned())
        .collect()
}

fn say_tags(run: &mut Run<'_>, tags: &[String]) {
    if tags.is_empty() {
        return;
    }
    let list = tags
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    run.say(
        format!("Suggested tags: {list}."),
        format!("Vorgeschlagene Tags: {list}."),
    );
}

/// The next code in the company's numbering for this role (`K-10007` after `K-10006`), or one
/// from the name when there is no numbering yet.
async fn next_code(run: &mut Run<'_>, role: Role, name: &str) -> Result<String, StatusCode> {
    // Per prefix: how many codes use it, the highest number and its width.
    let mut numberings: BTreeMap<String, (usize, u64, usize)> = BTreeMap::new();
    let mut after: Option<String> = None;
    for _ in 0..MAX_PARTNER_PAGES {
        let mut path = format!("/v1/partners?role={}&limit=50", role.as_str());
        if let Some(after) = &after {
            path.push_str("&after=");
            path.push_str(&form_urlencoded::byte_serialize(after.as_bytes()).collect::<String>());
        }
        let Ok(Some(page)) = run
            .owners
            .get(Owner::MasterData, &path, run.scope, run.bearer)
            .await
        else {
            break;
        };
        for code in page["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| text(&row["code"]))
        {
            let Some(at) = code.rfind(|c: char| !c.is_ascii_digit()) else {
                continue;
            };
            let (prefix, digits) = code.split_at(at + 1);
            let Ok(number) = digits.parse::<u64>() else {
                continue;
            };
            let (used, highest, width) = numberings.entry(prefix.to_owned()).or_default();
            *used += 1;
            if number >= *highest {
                (*highest, *width) = (number, digits.len());
            }
        }
        match text(&page["next_after"]) {
            Some(next) => after = Some(next.to_owned()),
            None => break,
        }
    }
    if let Some((prefix, (_, number, width))) = numberings
        .into_iter()
        .max_by_key(|(_, (used, highest, _))| (*used, *highest))
        && let Some(next) = number.checked_add(1)
    {
        let code = format!("{prefix}{next:0width$}");
        if code.len() <= MAX_CODE {
            return Ok(code);
        }
    }
    let base: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .take(10)
        .collect();
    Ok(if base.is_empty() {
        format!("{}-1", role.as_str()[..1].to_ascii_uppercase())
    } else {
        base
    })
}

pub(super) async fn prepare_partner(
    run: &mut Run<'_>,
    role: Role,
    name: Option<String>,
    contact: Option<String>,
    address: Option<Value>,
    attached: Option<Attached>,
) -> Result<(), StatusCode> {
    let facts = attached
        .as_ref()
        .map(|attached| partner_facts(&attached.text))
        .unwrap_or_default();
    if let Some(attached) = &attached {
        say_source(run, attached);
    }
    let (english, german) = role.words();
    let Some(name) = name.or_else(|| facts.name.clone()) else {
        run.say(
            format!("I found no company name in the file. Tell me the name, e.g. \"Create {english} Example Ltd\""),
            format!("In der Datei habe ich keinen Firmennamen gefunden. Nenn mir den Namen, z. B. „Lege {german} Beispiel GmbH an“"),
        );
        return Ok(());
    };
    let alike = similar(
        run,
        Tool::PartnerSearch,
        json!({"role": role.as_str(), "query": name}),
        "code",
    )
    .await?;
    if alike.iter().any(|found| {
        found
            .to_lowercase()
            .contains(&format!("({})", name.to_lowercase()))
    }) {
        let list = alike.join(", ");
        run.say(
            format!("A {english} named \"{name}\" already exists: {list}. Nothing new is needed."),
            format!("Einen {german} „{name}“ gibt es schon: {list}. Ein neuer ist nicht nötig."),
        );
        return Ok(());
    }
    let code = next_code(run, role, &name).await?;
    let contact = contact
        .or_else(|| facts.mail.clone())
        .or_else(|| {
            attached
                .as_ref()
                .and_then(|attached| attached.sender.clone())
        })
        .and_then(|contact| clean(&contact));
    let mut body = json!({"code": code, "name": name, "roles": [role.as_str()]});
    let address = address.or_else(|| facts.address());
    if let Some(address) = &address {
        let mut profile = json!({"address": address, "delivery_address": address});
        if let Some(contact) = &contact {
            profile["contact"] = json!(contact);
        }
        body["profile"] = profile;
    }
    let place = address
        .as_ref()
        .map(|address| {
            format!(
                ", {} {} {}",
                text(&address["street"]).unwrap_or_default(),
                text(&address["postal_code"]).unwrap_or_default(),
                text(&address["city"]).unwrap_or_default()
            )
        })
        .unwrap_or_default();
    run.say(
        format!("Register {english} {code} \"{name}\"{place}."),
        format!("{german} {code} „{name}“{place} anlegen."),
    );
    match (&address, &contact) {
        (Some(_), Some(contact)) => run.say(
            format!("Contact: {contact}."),
            format!("Kontakt: {contact}."),
        ),
        (Some(_), None) => {}
        // Master Data keeps a contact only together with an address.
        (None, Some(contact)) => run.say(
            format!("Add the address and the contact {contact} on the partner after confirming; Sales needs the address for documents."),
            format!("Die Adresse und den Kontakt {contact} trägst du nach dem Bestätigen am Partner nach; Belege brauchen die Adresse."),
        ),
        (None, None) => run.say(
            "Add the address on the partner after confirming; Sales needs it for documents."
                .to_owned(),
            "Die Adresse trägst du nach dem Bestätigen am Partner nach; Belege brauchen sie."
                .to_owned(),
        ),
    }
    let tags = suggested_tags(run, &[Some(name.as_str())]).await;
    say_tags(run, &tags);
    if !alike.is_empty() {
        let list = alike.join(", ");
        run.say(
            format!(
                "Similar {english}s already exist: {list}. Check first that it is not one of them."
            ),
            format!("Ähnliche gibt es schon: {list}. Prüf zuerst, ob es nicht einer davon ist."),
        );
    }
    let mut details = json!({
        "partner": body,
        "similar": alike,
        "source": attached.as_ref().map(|attached| attached.source.clone()),
    });
    if !tags.is_empty() {
        details["tags"] = json!(tags);
    }
    run.prepared = Some(Prepared {
        kind: Kind::PartnerRegistration,
        path: "/v1/partners:register".to_owned(),
        body: body.clone(),
        summary: String::new(),
        details,
    });
    Ok(())
}

/// The latest quotation of a customer, by creation time.
async fn latest_for(run: &mut Run<'_>, customer: &str) -> Result<Option<Value>, StatusCode> {
    let mut latest: Option<Value> = None;
    let mut after: Option<String> = None;
    for _ in 0..MAX_QUOTATION_PAGES {
        let mut path = format!("/v1/sales/quotations?customer_id={customer}&limit=50");
        if let Some(after) = &after {
            path.push_str("&after=");
            path.push_str(after);
        }
        let page = match run
            .owners
            .get(Owner::Sales, &path, run.scope, run.bearer)
            .await
        {
            Ok(Some(page)) => page,
            Ok(None) => break,
            Err(StatusCode::FORBIDDEN) => {
                run.refused(super::process::QUOTATIONS);
                return Ok(None);
            }
            Err(status) => return Err(status),
        };
        for quotation in page["items"].as_array().into_iter().flatten() {
            let newer = latest
                .as_ref()
                .is_none_or(|latest| text(&quotation["created_at"]) > text(&latest["created_at"]));
            if newer {
                latest = Some(quotation.clone());
            }
        }
        match text(&page["next_after"]) {
            Some(next) => after = Some(next.to_owned()),
            None => break,
        }
    }
    Ok(latest)
}

/// A quotation for a customer's inquiry: the articles and quantities written in it, for the
/// company in it that is one of our customers. The letter also names us, the addressee.
pub(super) async fn prepare_inquiry(
    run: &mut Run<'_>,
    attached: &Attached,
) -> Result<(), StatusCode> {
    say_source(run, attached);
    run.say(
        "This is a customer's inquiry.".to_owned(),
        "Das ist eine Kundenanfrage.".to_owned(),
    );
    let lines = super::from_mail::wanted_lines(&attached.text);
    if lines.is_empty() {
        run.say(
            "I found no article numbers with quantities in it (such as 5 x NM-1000). Create the quotation yourself and add the articles there.".to_owned(),
            "Ich habe darin keine Artikelnummern mit Mengen gefunden (etwa 5 x NM-1000). Lege das Angebot selbst an und trage die Artikel dort ein.".to_owned(),
        );
        return Ok(());
    }
    let mut customer = None;
    for name in companies(&attached.text) {
        let (outcome, found) = run
            .read(
                Tool::PartnerSearch,
                json!({"role": Role::Customer.as_str(), "query": name}),
            )
            .await?;
        let matches = match outcome {
            Outcome::Found => found["matches"].as_array().cloned().unwrap_or_default(),
            _ => Vec::new(),
        };
        if let [only] = matches.as_slice()
            && let Some(id) = text(&only["id"]).and_then(|id| uuid::Uuid::try_parse(id).ok())
        {
            customer = Some(id);
            break;
        }
    }
    let party = match customer {
        Some(customer) => actions::Party::Id(customer),
        None => {
            run.say(
                "None of the companies named in it is one of our customers. The draft can wait for its customer: choose or create the customer on it before you issue it.".to_owned(),
                "Keine der darin genannten Firmen ist bei uns als Kunde angelegt. Der Entwurf geht auch ohne: Du wählst den Kunden dort aus oder legst ihn neu an, bevor du das Angebot ausstellst.".to_owned(),
            );
            let from = companies(&attached.text)
                .into_iter()
                .next()
                .unwrap_or_else(|| attached.file_name.clone());
            let what = match run.language {
                Language::German => "Anfrage",
                Language::English => "Inquiry",
            };
            actions::Party::Open(format!("{what} {from}").chars().take(80).collect())
        }
    };
    let wanted = lines
        .into_iter()
        .map(|(quantity, sku)| actions::Wanted::new(quantity, actions::Item::Text(sku)))
        .collect();
    actions::prepare_quotation(run, party, wanted).await?;
    if let Some(details) = run
        .prepared
        .as_mut()
        .and_then(|prepared| prepared.details.as_object_mut())
    {
        details.insert("source".into(), attached.source.clone());
    }
    Ok(())
}

pub(super) async fn prepare_like(run: &mut Run<'_>, like: Like) -> Result<(), StatusCode> {
    let quotation = match &like {
        Like::Number(number) => {
            let path = format!("/v1/sales/quotations/by-number/{number}");
            match run
                .owners
                .get(Owner::Sales, &path, run.scope, run.bearer)
                .await
            {
                Ok(found) => found,
                Err(StatusCode::FORBIDDEN) => {
                    run.refused(super::process::QUOTATIONS);
                    return Ok(());
                }
                Err(status) => return Err(status),
            }
        }
        Like::LastFor(name) => {
            let (outcome, found) = run
                .read(
                    Tool::PartnerSearch,
                    json!({"role": "customer", "query": name}),
                )
                .await?;
            let matches = if outcome == Outcome::Found {
                found["matches"].as_array().cloned().unwrap_or_default()
            } else {
                Vec::new()
            };
            let exact: Vec<&Value> = matches
                .iter()
                .filter(|row| {
                    [&row["name"], &row["code"]].iter().any(|value| {
                        text(value).is_some_and(|value| value.eq_ignore_ascii_case(name))
                    })
                })
                .collect();
            let row = match (exact.as_slice(), matches.as_slice()) {
                ([row], _) => *row,
                ([], [row]) => row,
                _ => {
                    let list = matches
                        .iter()
                        .take(5)
                        .filter_map(|row| {
                            Some(format!("{} ({})", text(&row["code"])?, text(&row["name"])?))
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    run.say(
                        format!("Which customer do you mean by \"{name}\"? {list}"),
                        format!("Welchen Kunden meinst du mit „{name}“? {list}"),
                    );
                    return Ok(());
                }
            };
            let Some(id) = text(&row["id"]).or_else(|| text(&row["partner_id"])) else {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            };
            let id = id.to_owned();
            latest_for(run, &id).await?
        }
    };
    let Some(quotation) = quotation else {
        let what = match &like {
            Like::Number(number) => number.clone(),
            Like::LastFor(name) => name.clone(),
        };
        run.say(
            format!("I found no earlier quotation for {what} that you may see."),
            format!("Ich habe kein früheres Angebot zu {what} gefunden, das du sehen darfst."),
        );
        return Ok(());
    };
    let number = text(&quotation["quotation_number"])
        .unwrap_or("Entwurf")
        .to_owned();
    let offer = &quotation["offer"];
    let Some(customer) = text(&offer["customer"]["id"])
        .or_else(|| text(&offer["customer_id"]))
        .and_then(|id| uuid::Uuid::try_parse(id).ok())
    else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let mut wanted = Vec::new();
    let mut skipped = Vec::new();
    for line in offer["lines"].as_array().into_iter().flatten() {
        let sku = text(&line["sku"]).unwrap_or_default().to_owned();
        let unit = text(&line["quantity"]["unit"]).unwrap_or_default();
        let value = text(&line["quantity"]["value"]).unwrap_or_default();
        match value.parse::<u32>() {
            Ok(quantity) if unit == "EA" && quantity > 0 && intent::sku(&sku).is_some() => {
                wanted.push(Wanted::new(quantity, Item::Text(sku)));
            }
            _ => skipped.push(format!("{value} {unit} {sku}")),
        }
    }
    let date = text(&quotation["created_at"])
        .and_then(|at| at.get(..10))
        .unwrap_or("?");
    run.say(
        format!("Like quotation {number} of {date}, with today's prices and today's date."),
        format!(
            "Wie Angebot {number} vom {}, zu heutigen Preisen und mit heutigem Datum.",
            de_date(date)
        ),
    );
    if !skipped.is_empty() {
        let list = skipped.join(", ");
        run.say(
            format!(
                "Not taken over (only whole pieces are): {list}; add them in the quotation form."
            ),
            format!("Nicht übernommen (nur ganze Stück): {list}; ergänze sie im Angebot."),
        );
    }
    if wanted.is_empty() {
        return Ok(());
    }
    actions::prepare_quotation(run, Party::Id(customer), wanted).await?;
    if let Some(prepared) = &mut run.prepared {
        prepared.details["source"] = json!({
            "kind": "sales-quotation",
            "id": quotation["id"],
            "label": number,
        });
    }
    Ok(())
}

fn de_date(date: &str) -> String {
    match (date.get(..4), date.get(5..7), date.get(8..10)) {
        (Some(year), Some(month), Some(day)) => format!("{day}.{month}.{year}"),
        _ => date.to_owned(),
    }
}

// --- files the person gives the assistant ----------------------------------------------

/// The text of an uploaded document, read by Documents with the caller's own rights.
pub(in crate::workspace) async fn read_document(
    owners: &crate::workspace::owner::Owners,
    id: uuid::Uuid,
    scope: nabs_identity::Scope,
    bearer: &axum::http::HeaderValue,
) -> Result<Option<Attached>, StatusCode> {
    let path = format!("/v1/documents/{id}/text");
    let Some(found) = owners.get(Owner::Documents, &path, scope, bearer).await? else {
        return Ok(None);
    };
    let title = text(&found["title"]).unwrap_or_default().to_owned();
    Ok(Some(Attached {
        source: json!({"kind": "document", "id": id, "label": title}),
        file_name: text(&found["file_name"]).unwrap_or_default().to_owned(),
        text: found["text"].as_str().unwrap_or_default().to_owned(),
        sender: None,
        picture: matches!(
            found["media_type"].as_str(),
            Some("image/png" | "image/jpeg" | "image/svg+xml")
        )
        .then(|| found["version"].as_u64())
        .flatten(),
        articles: None,
    }))
}

/// A mail to the assistant: what its sender asked, line by line, and its first attachment
/// with text. Documents only answers the person the sender address is tied to.
pub(in crate::workspace) struct MailRequest {
    pub(in crate::workspace) lines: Vec<String>,
    pub(in crate::workspace) attached: Option<Attached>,
    pub(in crate::workspace) body: String,
}

impl MailRequest {
    /// What the person wrote themselves, above a forwarded mail.
    pub(in crate::workspace) fn own_words(&self) -> &str {
        offer::split_forwarded(&self.body).0
    }
}

pub(in crate::workspace) async fn read_request(
    owners: &crate::workspace::owner::Owners,
    id: uuid::Uuid,
    scope: nabs_identity::Scope,
    bearer: &axum::http::HeaderValue,
) -> Result<Option<MailRequest>, StatusCode> {
    let path = format!("/v1/documents/assistant/requests/{id}");
    let Some(found) = owners.get(Owner::Documents, &path, scope, bearer).await? else {
        return Ok(None);
    };
    let subject = text(&found["subject"]).unwrap_or_default().to_owned();
    let body = found["text"].as_str().unwrap_or_default().to_owned();
    let mut lines = Vec::new();
    for line in std::iter::once(subject.as_str()).chain(body.lines()) {
        let line = line.trim();
        if line == "--" || line.starts_with("-- ") {
            break;
        }
        if line.is_empty() || line.starts_with('>') || line.chars().any(char::is_control) {
            continue;
        }
        let line = line
            .trim_start_matches(|c: char| c == '-' || c == '*' || c.is_whitespace())
            .trim_end_matches(['.', '!', ',']);
        let line = match line.get(..6) {
            Some(lead) if lead.eq_ignore_ascii_case("bitte ") => &line[6..],
            _ => line,
        };
        let line = line.strip_suffix(" bitte").unwrap_or(line);
        if !line.is_empty() && line.len() <= 300 {
            lines.push(line.to_owned());
        }
        if lines.len() >= 20 {
            break;
        }
    }
    let sender = text(&found["from"]).map(str::to_owned);
    // The first attachment with text, else the first one Documents keeps (a picture): a
    // kept file is the document in the person's inbox, so a confirmed record keeps it.
    let attachments: &[Value] = found["attachments_text"]
        .as_array()
        .map_or(&[], Vec::as_slice);
    let readable = |attachment: &Value| {
        attachment["text"]
            .as_str()
            .is_some_and(|content| !content.trim().is_empty())
    };
    let kept = |attachment: &Value| {
        attachment["document_id"]
            .as_str()
            .and_then(|id| uuid::Uuid::try_parse(id).ok())
    };
    let attached = attachments
        .iter()
        .find(|attachment| readable(attachment))
        .or_else(|| {
            attachments
                .iter()
                .find(|attachment| kept(attachment).is_some())
        })
        .map(|attachment| {
            let source = match kept(attachment) {
                Some(document) => json!({"kind": "document", "id": document, "label": subject}),
                None => json!({"kind": "assistant-request", "id": id, "label": subject}),
            };
            Attached {
                source,
                file_name: text(&attachment["file_name"])
                    .unwrap_or_default()
                    .to_owned(),
                text: attachment["text"].as_str().unwrap_or_default().to_owned(),
                sender: sender.clone(),
                picture: None,
                articles: None,
            }
        })
        // A supplier's offer forwarded as the mail itself.
        .or_else(|| {
            offer::forwarded(&body).map(|offer| Attached {
                source: json!({"kind": "assistant-request", "id": id, "label": subject}),
                file_name: "E-Mail".to_owned(),
                text: offer.to_owned(),
                sender: sender.clone(),
                picture: None,
                articles: None,
            })
        });
    Ok(Some(MailRequest {
        lines,
        attached,
        body,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recognized(text: &str) -> Option<Command> {
        let lower = text.to_lowercase();
        recognize(text, &lower).map(|(command, _)| command)
    }

    #[test]
    fn recognizes_new_records_and_quotations_like_earlier_ones() {
        assert_eq!(
            recognized("Lege Artikel NM-2000 Normmotor 2 kW an"),
            Some(Command::Article {
                sku: Some("NM-2000".into()),
                name: Some("Normmotor 2 kW".into()),
                attached: None
            })
        );
        assert_eq!(
            recognized("Lege Kunde Muster GmbH mit anna@muster.example an"),
            Some(Command::Partner {
                role: Role::Customer,
                name: Some("Muster GmbH".into()),
                contact: Some("anna@muster.example".into()),
                address: None,
                attached: None
            })
        );
        for said in [
            "Lege Kunde Muster GmbH an, Hauptstr. 1, 12345 Berlin, Anna Muster, anna@muster.example",
            "Neuer Kunde Muster GmbH, Hauptstr. 1, 12345 Berlin, Anna Muster, anna@muster.example",
        ] {
            assert_eq!(
                recognized(said),
                Some(Command::Partner {
                    role: Role::Customer,
                    name: Some("Muster GmbH".into()),
                    contact: Some("Anna Muster, anna@muster.example".into()),
                    address: Some(json!({
                        "street": "Hauptstr. 1", "postal_code": "12345", "city": "Berlin",
                        "country": "DE",
                    })),
                    attached: None
                }),
                "{said}"
            );
        }
        // A comma in the name is no address.
        assert!(matches!(
            recognized("Lege Kunde Müller, Meier & Co. KG an"),
            Some(Command::Partner { name: Some(name), address: None, .. })
                if name == "Müller, Meier & Co. KG"
        ));
        assert_eq!(
            recognized("Angebot wie SQ-12"),
            Some(Command::Like(Like::Number("SQ-00000012".into())))
        );
        assert_eq!(
            recognized("Angebot für Muster GmbH wie letztes Mal"),
            Some(Command::Like(Like::LastFor("Muster GmbH".into())))
        );
        assert_eq!(
            recognized("Bereite ein Angebot für K-10001 wie beim letzten Mal vor"),
            Some(Command::Like(Like::LastFor("K-10001".into())))
        );
        assert_eq!(recognized("Artikel aus dem PDF anlegen"), None);
    }

    #[test]
    fn a_customer_inquiry_is_not_read_as_an_article() {
        let attached = |text: &str| Attached {
            source: json!({"kind": "document"}),
            file_name: "anfrage.txt".into(),
            text: text.into(),
            sender: None,
            picture: None,
            articles: None,
        };
        let letter = "Beispiel Maschinen AG\nAn Muster GmbH\n\nAnfrage\nBitte senden Sie uns ein Angebot für:\n5 x NM-1000\n";
        assert_eq!(
            companies(letter),
            ["Beispiel Maschinen AG", "An Muster GmbH"]
        );
        let command = |question: &str, text: &str| from_attached(question, attached(text)).0;
        assert!(matches!(
            command("Bereite daraus etwas vor", letter),
            Command::Inquiry(_)
        ));
        // Words that name an article win, and a supplier answering us is no inquiry.
        for (question, text) in [
            ("Lege aus dieser Datei einen Artikel an", letter),
            ("", "Vielen Dank für Ihre Anfrage\nEinzelpreis: 4,00 €"),
            ("", "Datenblatt Servoantrieb"),
        ] {
            assert!(
                matches!(command(question, text), Command::Article { .. }),
                "{text}"
            );
        }
    }

    #[test]
    fn a_number_line_is_no_name() {
        for number in [
            "Artikelnummer: MV 24/2",
            "Artikel-Nr.: MV 24/2",
            "Artikel Nr. MV 24/2",
        ] {
            let facts = article_facts(&format!("{number}\nBezeichnung: Magnetventil 24 V DC\n"));
            assert_eq!(
                facts.name.as_deref(),
                Some("Magnetventil 24 V DC"),
                "{number}"
            );
            assert_eq!(facts.number.as_deref(), Some("MV 24/2"), "{number}");
        }
    }

    #[test]
    fn reads_an_article_and_a_company_from_a_file() {
        let facts = article_facts(
            "Angebot 4711\nBezeichnung: Magnetventil 24 V DC\nArtikelnummer: MV 24/2\n\
             Hersteller: Beispielwerk\nEinzelpreis: 1.234,50 €\n",
        );
        assert_eq!(facts.name.as_deref(), Some("Magnetventil 24 V DC"));
        assert_eq!(facts.number.as_deref(), Some("MV 24/2"));
        assert_eq!(sku_of("MV 24/2").as_deref(), Some("MV-24-2"));
        assert_eq!(facts.price.as_deref(), Some("1234.5"));
        assert_eq!(facts.manufacturer.as_deref(), Some("Beispielwerk"));
        assert_eq!(sku_of("LG-20/7").as_deref(), Some("LG-20-7"));
        let partner = partner_facts(
            "Mit freundlichen Grüßen\nAnna Muster\nMuster Antriebe GmbH\nWerkstraße 5\n\
             12345 Beispielstadt\nanna@muster.example\n",
        );
        assert_eq!(partner.name.as_deref(), Some("Muster Antriebe GmbH"));
        assert_eq!(partner.street.as_deref(), Some("Werkstraße 5"));
        assert_eq!(partner.postal_code.as_deref(), Some("12345"));
        assert_eq!(partner.city.as_deref(), Some("Beispielstadt"));
        assert_eq!(partner.country, Some("DE"));
        assert_eq!(partner.mail.as_deref(), Some("anna@muster.example"));
    }
}
