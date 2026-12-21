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
    process::{Language, Run, text},
    tools::{Outcome, Tool},
};
use crate::workspace::{intent, owner::Owner};
use axum::http::StatusCode;
use serde_json::{Value, json};

const MAX_NAME_CHARS: usize = 120;
const MAX_CODE: usize = 32;
/// Quotations of one customer looked through for the latest.
const MAX_QUOTATION_PAGES: usize = 10;
/// Partners looked through to continue their numbering.
const MAX_PARTNER_PAGES: usize = 10;

/// The text of a file the person gave the assistant, and where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::workspace) struct Attached {
    /// `{"kind": "document" | "assistant-request", "id", "label"}` for the proposal.
    pub(in crate::workspace) source: Value,
    pub(in crate::workspace) file_name: String,
    pub(in crate::workspace) text: String,
    /// The mail address the text came from, if it came by mail.
    pub(in crate::workspace) sender: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    Customer,
    Supplier,
}

impl Role {
    const fn as_str(self) -> &'static str {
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

fn clean(text: &str) -> Option<String> {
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
fn sku_of(text: &str) -> Option<String> {
    let mut sku = String::new();
    for c in text.trim().chars() {
        let c = c.to_ascii_uppercase();
        if c.is_ascii_alphanumeric() {
            sku.push(c);
        } else if !sku.ends_with('-') && !sku.is_empty() {
            sku.push('-');
        }
    }
    let sku = sku.trim_end_matches('-').to_owned();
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
fn partner(original: &str, lower: &str) -> Option<(Command, Language)> {
    let (prefix, suffix, role, language) = PARTNER
        .iter()
        .find(|(prefix, suffix, _, _)| lower.starts_with(prefix) && lower.ends_with(suffix))?;
    if FROM_FILE.iter().any(|words| lower.contains(words)) {
        return None;
    }
    let rest = original
        .get(prefix.len()..original.len() - suffix.len())?
        .trim();
    let mut contact = None;
    let mut words = Vec::new();
    for word in rest.split_whitespace() {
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
    let name = clean(&words.join(" "))?;
    Some((
        Command::Partner {
            role: *role,
            name: Some(name),
            contact,
            attached: None,
        },
        *language,
    ))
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

/// What a question about an attached file asks for: a partner when it names one, else an
/// Article (the usual case: a datasheet or a supplier's quotation).
pub(in crate::workspace) fn from_attached(
    question: &str,
    attached: Attached,
) -> (Command, Language) {
    let lower = question.to_lowercase();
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
    let command = match role {
        Some(role) => Command::Partner {
            role,
            name: None,
            contact: None,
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
            let Some(at) = lower.find(label) else {
                continue;
            };
            if at != 0 {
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

/// An amount in EUR as an exact decimal string: "12,50 €", "1.234,50 EUR", "EUR 12.50".
fn euro(text: &str) -> Option<String> {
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
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ArticleFacts {
    name: Option<String>,
    number: Option<String>,
    price: Option<String>,
    manufacturer: Option<String>,
}

pub(super) fn article_facts(text: &str) -> ArticleFacts {
    let name = labelled(text, NAME_LABELS).or_else(|| {
        // Else the first line that reads like a name: letters, not a heading word alone.
        text.lines()
            .map(str::trim)
            .filter(|line| line.chars().filter(|c| c.is_alphabetic()).count() >= 4)
            .filter(|line| !line.contains('@') && !line.to_lowercase().contains("angebot"))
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

const LEGAL_FORMS: &[&str] = &[
    " gmbh", " ag", " kg", " ohg", " ug", " e.k.", " gbr", " se", " ltd", " inc", " llc", " mbh",
];

pub(super) fn partner_facts(text: &str) -> PartnerFacts {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let mut facts = PartnerFacts {
        name: lines
            .iter()
            .find(|line| {
                let lower = format!("{} ", line.to_lowercase());
                LEGAL_FORMS
                    .iter()
                    .any(|form| lower.contains(&format!("{form} ")))
            })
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

fn say_source(run: &mut Run<'_>, attached: &Attached) {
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
    let alike = similar(run, Tool::ArticleSearch, json!({"query": name}), "sku").await?;
    let mut facts_shown = Vec::new();
    if let Some(number) = &facts.number {
        facts_shown.push(json!({"key": "supplier_article_number", "value": number}));
    }
    if let Some(price) = &facts.price {
        facts_shown.push(json!({"key": "price", "value": {"amount": price, "currency": "EUR"}}));
    }
    if let Some(manufacturer) = &facts.manufacturer {
        facts_shown.push(json!({"key": "manufacturer", "value": manufacturer}));
    }
    run.say(
        format!("Register article {sku} \"{name}\" as a draft."),
        format!("Artikel {sku} „{name}“ als Entwurf anlegen."),
    );
    if let Some(price) = &facts.price {
        run.say(
            format!(
                "The file names a price of {}; set prices and the supplier on the article after confirming.",
                super::amount::money(price, "EUR", Language::English)
            ),
            format!(
                "Die Datei nennt einen Preis von {}; Preise und Lieferant trägst du nach dem Bestätigen am Artikel ein.",
                super::amount::money(price, "EUR", Language::German)
            ),
        );
    }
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
    run.prepared = Some(Prepared {
        kind: Kind::ArticleRegistration,
        path: "/v1/articles:register".to_owned(),
        body: json!({"sku": sku, "name": name, "lifecycle": "draft"}),
        summary: String::new(),
        details: json!({
            "article": {"sku": sku, "name": name, "lifecycle": "draft"},
            "facts": facts_shown,
            "similar": alike,
            "source": attached.as_ref().map(|attached| attached.source.clone()),
        }),
    });
    Ok(())
}

/// The next code in the company's numbering for this role (`K-10007` after `K-10006`), or one
/// from the name when there is no numbering yet.
async fn next_code(run: &mut Run<'_>, role: Role, name: &str) -> Result<String, StatusCode> {
    let mut best: Option<(String, u64, usize)> = None;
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
            if best
                .as_ref()
                .is_none_or(|(_, highest, _)| number > *highest)
            {
                best = Some((prefix.to_owned(), number, digits.len()));
            }
        }
        match text(&page["next_after"]) {
            Some(next) => after = Some(next.to_owned()),
            None => break,
        }
    }
    if let Some((prefix, number, width)) = best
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
    let address = match (
        &facts.street,
        &facts.postal_code,
        &facts.city,
        facts.country,
    ) {
        (Some(street), Some(postal_code), Some(city), Some(country)) => Some(json!({
            "street": street, "postal_code": postal_code, "city": city, "country": country,
        })),
        _ => None,
    };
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
    if address.is_none() {
        run.say(
            "Add the address on the partner after confirming; Sales needs it for documents."
                .to_owned(),
            "Die Adresse trägst du nach dem Bestätigen am Partner nach; Belege brauchen sie."
                .to_owned(),
        );
    } else if let Some(contact) = &contact {
        run.say(
            format!("Contact: {contact}."),
            format!("Kontakt: {contact}."),
        );
    }
    if !alike.is_empty() {
        let list = alike.join(", ");
        run.say(
            format!(
                "Similar {english}s already exist: {list}. Check first that it is not one of them."
            ),
            format!("Ähnliche gibt es schon: {list}. Prüf zuerst, ob es nicht einer davon ist."),
        );
    }
    run.prepared = Some(Prepared {
        kind: Kind::PartnerRegistration,
        path: "/v1/partners:register".to_owned(),
        body: body.clone(),
        summary: String::new(),
        details: json!({
            "partner": body,
            "similar": alike,
            "source": attached.as_ref().map(|attached| attached.source.clone()),
        }),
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
    }))
}

/// A mail to the assistant: what its sender asked, line by line, and its first attachment
/// with text. Documents only answers the person the sender address is tied to.
pub(in crate::workspace) struct MailRequest {
    pub(in crate::workspace) lines: Vec<String>,
    pub(in crate::workspace) attached: Option<Attached>,
    pub(in crate::workspace) body: String,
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
    let attached = found["attachments_text"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|attachment| {
            let content = attachment["text"]
                .as_str()
                .filter(|content| !content.trim().is_empty())?;
            Some(Attached {
                source: json!({"kind": "assistant-request", "id": id, "label": subject}),
                file_name: text(&attachment["file_name"])
                    .unwrap_or_default()
                    .to_owned(),
                text: content.to_owned(),
                sender: sender.clone(),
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
                attached: None
            })
        );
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
