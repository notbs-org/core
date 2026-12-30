//! Exact answers to the process questions people ask most: what an order still misses,
//! which purchase orders are late and how much of an article is in stock. A recognized
//! question runs the same typed read tools the model may choose, with the caller's own
//! credentials, and the answer is composed from the owner facts alone. No model is called.
use super::{
    Answer, Grounding, Step, Usage,
    actions::{Candidate, Prepared},
    cite, delivery, perform, stage, stock,
    tools::{Context, Invocation, Outcome, Tool, order_number},
};
use crate::workspace::{
    intent::{self, Catalog},
    owner::{Owner, Owners},
};
use axum::http::{HeaderValue, StatusCode};
use nabs_identity::Scope;
use nabs_values::Quantity;
use serde_json::{Value, json};
use uuid::Uuid;

const MAX_NAME_CHARS: usize = 120;
/// What a refused read leaves out, in English and German.
pub(super) const AVAILABILITY: (&str, &str) = (
    "the stock and availability of the parts",
    "Bestand und Verfügbarkeit der Teile",
);
pub(super) const PURCHASE_ORDERS: (&str, &str) = ("the purchase orders", "Die Bestellungen");
pub(super) const QUOTATIONS: (&str, &str) = ("quotations", "Angebote");
pub(super) const INVOICES: (&str, &str) = ("invoices", "Rechnungen");
pub(super) const ORDERS: (&str, &str) = ("orders", "Aufträge");
pub(super) const PURCHASE_PROPOSALS: (&str, &str) = ("purchase proposals", "Bestellvorschläge");
pub(super) const GOODS_RECEIPTS: (&str, &str) = ("goods receipts", "Wareneingänge");
pub(super) const SHIPMENTS: (&str, &str) = ("shipments", "Lieferungen");
pub(super) const STOCK: (&str, &str) = ("stock levels", "Bestände");
pub(super) const IMPORTS: (&str, &str) = ("imports", "Importe");
pub(super) const PARTNERS: (&str, &str) = ("partner details", "Partnerdaten");
pub(super) const ASSEMBLY: (&str, &str) = (
    "assembly orders and parts lists",
    "Montageaufträge und Stücklisten",
);

pub(super) const NO_CONTEXT: Context = Context {
    warehouse: None,
    keywords_only: false,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::workspace) enum Language {
    English,
    German,
}

impl Language {
    /// The language to talk to the person in: the first German or English language the
    /// client asks for, else the language of the question.
    pub(in crate::workspace) fn preferred(accept: Option<&HeaderValue>, question: &str) -> Self {
        let asked = accept
            .and_then(|value| value.to_str().ok())
            .into_iter()
            .flat_map(|value| value.split(','))
            .map(|tag| {
                let tag = tag.split(';').next().unwrap_or("").trim();
                tag.split('-').next().unwrap_or("").to_ascii_lowercase()
            })
            .find_map(|primary| match primary.as_str() {
                "de" => Some(Self::German),
                "en" => Some(Self::English),
                _ => None,
            });
        asked.unwrap_or_else(|| Self::guess(question))
    }

    /// The language of free phrasing, for the sentences the gateway writes itself.
    pub(super) fn guess(text: &str) -> Self {
        let lower = text.to_lowercase();
        let german = lower.contains(['ä', 'ö', 'ü', 'ß'])
            || lower.split(|c: char| !c.is_alphanumeric()).any(|word| {
                matches!(
                    word,
                    "für"
                        | "und"
                        | "der"
                        | "die"
                        | "das"
                        | "auftrag"
                        | "angebot"
                        | "angebote"
                        | "artikel"
                        | "zeige"
                        | "welche"
                        | "bestellung"
                        | "kunde"
                        | "kunden"
                        | "bitte"
                        | "erstelle"
                        | "bestelle"
                        | "liefere"
                        | "ich"
                        | "gestern"
                        | "heute"
                        | "stunden"
                        | "feierabend"
                )
            });
        if german { Self::German } else { Self::English }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Question {
    /// What a Sales order, by its business number, still needs before it can ship.
    OrderMissing(String),
    LatePurchaseOrders,
    /// The late purchase orders by supplier, those with the most first.
    LateBySupplier,
    ArticleStock(Article),
    /// When this many pieces of an article could be delivered.
    DeliveryDate(u32, Article),
    /// When the goods of a quotation could be delivered.
    QuotationDeliveryDate(String),
    /// Whether a Sales order, by its business number, can be delivered on a day.
    OrderOnDay(String, delivery::Day),
    /// What is below its minimum stock and what to buy.
    Reorder,
    /// When a purchase order, by its business number, arrives: confirmed or expected.
    PurchaseOrderDate(String),
    /// How a customer invoice, by its business number, stands.
    InvoiceStanding(String),
    /// What a Sales order still needs and when it can be delivered, in one answer.
    OrderStatusAndDate(String),
    /// The sales price of an article by SKU and how much of it is free, in one answer.
    /// Its price and stock; with a piece count also the total at the unit price.
    ArticlePriceAndStock(String, Option<u32>),
    /// What may be picked up now, for each Sales order named; none if the question names none.
    /// With the question itself when it asks for a table.
    Pickup(Vec<String>, Option<String>),
    /// What an assembly order, by its business number, lacks or how many can be finished.
    Assembly(super::assembly::About, String),
    /// Whether a part of a Sales order is reserved, and what the supplier promised for it.
    Reserved(super::reserved::Part, String),
    /// A reply for the customer of a Sales order, or whether it was shipped or arrived.
    Order(super::conversation::About, String),
    /// What a note says about a Sales order, checked against it.
    Note(super::note::Note),
    /// Bill a Sales order. What goes on the invoice is the person's choice, so the answer says
    /// what is left to bill and links the order where the invoice is written.
    Invoice(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Article {
    Sku(String),
    Name(String),
}

/// A question with one exact meaning, recognized without a model.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::workspace) struct Recognized {
    question: Question,
    language: Language,
}

impl Recognized {
    /// Answer in the person's language: a German session gets German sentences even when the
    /// question's wording looked English.
    pub(in crate::workspace) fn in_language(mut self, language: Language) -> Self {
        self.language = language;
        self
    }

    /// The tool that must succeed for any answer; its owner must be configured.
    fn primary(&self) -> Tool {
        match &self.question {
            Question::OrderMissing(_)
            | Question::OrderStatusAndDate(_)
            | Question::Pickup(..)
            | Question::Reserved(..)
            | Question::Order(..)
            | Question::Note(_)
            | Question::Invoice(_) => Tool::SalesOrderByNumber,
            Question::Assembly(..) => Tool::AssemblyOrders,
            Question::PurchaseOrderDate(_) => Tool::PurchaseOrderByNumber,
            Question::InvoiceStanding(_) => Tool::InvoiceByNumber,
            Question::LatePurchaseOrders | Question::LateBySupplier => Tool::LatePurchaseOrders,
            Question::ArticleStock(_) | Question::ArticlePriceAndStock(..) => Tool::ArticleStock,
            Question::DeliveryDate(..) | Question::QuotationDeliveryDate(_) => Tool::DeliveryDate,
            Question::OrderOnDay(..) => Tool::OrderDeliveryDate,
            Question::Reorder => Tool::ReorderProposal,
        }
    }

    /// Whether the operator configured the owner this question needs.
    pub(in crate::workspace) fn served(&self, owners: &Owners) -> bool {
        owners.serves(self.primary().owner())
            && (!matches!(self.question, Question::QuotationDeliveryDate(_))
                || owners.serves(Tool::QuotationByNumber.owner()))
            && (!matches!(self.question, Question::OrderOnDay(..))
                || owners.serves(Tool::SalesOrderByNumber.owner()))
    }
}

const ORDER_MISSING: &[(&str, Language)] = &[
    ("what is missing for order", Language::English),
    ("what's missing for order", Language::English),
    ("what is still missing for order", Language::English),
    ("what is missing for sales order", Language::English),
    ("what is missing on order", Language::English),
    ("what blocks order", Language::English),
    ("what is blocking order", Language::English),
    ("was fehlt für auftrag", Language::German),
    ("was fehlt noch für auftrag", Language::German),
    ("was fehlt bei auftrag", Language::German),
    ("was fehlt für kundenauftrag", Language::German),
    ("was blockiert auftrag", Language::German),
];

const LATE_PURCHASE_ORDERS: &[(&str, Language)] = &[
    ("which purchase orders are late", Language::English),
    ("which purchase orders are overdue", Language::English),
    ("are any purchase orders late", Language::English),
    ("late purchase orders", Language::English),
    ("overdue purchase orders", Language::English),
    ("show late purchase orders", Language::English),
    ("list late purchase orders", Language::English),
    ("welche bestellungen sind überfällig", Language::German),
    ("welche bestellungen sind verspätet", Language::German),
    ("überfällige bestellungen", Language::German),
    ("verspätete bestellungen", Language::German),
];

const ARTICLE_STOCK: &[(&str, Language)] = &[
    ("what do we have in stock of part", Language::English),
    ("what do we have in stock of article", Language::English),
    ("what do we have in stock of", Language::English),
    ("how much do we have in stock of part", Language::English),
    ("how much do we have in stock of", Language::English),
    ("how much stock do we have of part", Language::English),
    ("how much stock do we have of", Language::English),
    ("show stock of part", Language::English),
    ("show stock of", Language::English),
    ("stock of part", Language::English),
    ("stock of article", Language::English),
    ("stock of", Language::English),
    ("was haben wir auf lager von teil", Language::German),
    ("was haben wir auf lager von artikel", Language::German),
    ("was haben wir auf lager von", Language::German),
    ("wie viel haben wir auf lager von", Language::German),
    ("lagerbestand von teil", Language::German),
    ("lagerbestand von artikel", Language::German),
    ("lagerbestand von", Language::German),
    ("bestand von teil", Language::German),
    ("bestand von artikel", Language::German),
    ("bestand von", Language::German),
    ("wie viel bestand hat", Language::German),
    ("wieviel bestand hat", Language::German),
    ("wie viel bestand haben wir von", Language::German),
    ("wieviel bestand haben wir von", Language::German),
    ("welchen bestand hat", Language::German),
    ("wie hoch ist der bestand von", Language::German),
    ("how much stock is there of", Language::English),
];

/// The text after the longest matching prefix, in the caller's own spelling.
fn after<'a>(
    original: &'a str,
    lower: &str,
    prefixes: &[(&str, Language)],
) -> Option<(&'a str, Language)> {
    prefixes
        .iter()
        .filter(|(prefix, _)| {
            lower
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' '))
        })
        .max_by_key(|(prefix, _)| prefix.len())
        .and_then(|(prefix, language)| {
            let skip = prefix.chars().count();
            let start = original
                .char_indices()
                .nth(skip)
                .map_or(original.len(), |(index, _)| index);
            Some((original.get(start..)?.trim(), *language))
        })
}

/// `text` without `prefix` or `suffix`, compared in any ASCII letter case.
fn strip_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, rest) = text.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(rest)
}

fn strip_suffix<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let (rest, tail) = text.split_at_checked(text.len().checked_sub(suffix.len())?)?;
    tail.eq_ignore_ascii_case(suffix).then_some(rest)
}

fn name(text: &str) -> Option<String> {
    (!text.is_empty()
        && text.chars().count() <= MAX_NAME_CHARS
        && !text
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | ';' | '?' | '!')))
    .then(|| text.to_owned())
}

fn article(text: &str) -> Option<Article> {
    if let Some(quoted) = text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        return name(quoted.trim()).map(Article::Name);
    }
    if !text.contains(char::is_whitespace)
        && text.bytes().any(|b| b.is_ascii_digit())
        && let Some(sku) = intent::sku(text)
    {
        return Some(Article::Sku(sku));
    }
    name(text).map(Article::Name)
}

/// How people ask when a purchase order comes.
const PURCHASE_ORDER_DATE: &[(&str, Language)] = &[
    ("wann kommt", Language::German),
    ("wann kommen", Language::German),
    ("wann wird", Language::German),
    ("wann liefert", Language::German),
    ("wann ist", Language::German),
    ("when does", Language::English),
    ("when will", Language::English),
    ("when is", Language::English),
];

/// A word without the punctuation around it, e.g. `PO-00000030,` → `PO-00000030`.
pub(super) fn bare(word: &str) -> &str {
    word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-')
}

/// `PO-00000030`, as Procurement numbers purchase orders.
pub(super) fn purchase_order_number(word: &str) -> Option<String> {
    // A zero for the letter is a misread print.
    let number = bare(word).to_ascii_uppercase().replace("P0-", "PO-");
    number
        .strip_prefix("PO-")
        .is_some_and(|digits| {
            (8..=19).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
        })
        .then_some(number)
}

/// "Wann kommt PO-00000030 laut Lieferantenbestätigung?": the number and whatever follows it.
fn purchase_order_date(original: &str, lower: &str) -> Option<(String, Language)> {
    let (rest, language) = after(original, lower, PURCHASE_ORDER_DATE)?;
    let mut words = rest.split_whitespace();
    let mut first = words.next()?;
    if matches!(
        first.to_lowercase().as_str(),
        "bestellung" | "die" | "purchase"
    ) {
        first = words.next()?;
        if first.eq_ignore_ascii_case("bestellung") || first.eq_ignore_ascii_case("order") {
            first = words.next()?;
        }
    }
    Some((purchase_order_number(first)?, language))
}

/// "Welcher Liefertermin ist für PO-00000030 bestätigt?": one purchase order and a date word.
fn purchase_order_date_named(lower: &str) -> Option<(String, Language)> {
    const GERMAN: &[&str] = &[
        "liefertermin",
        "termin",
        "bestätigt",
        "bestätigte",
        "datum",
        "kommt",
        "kommen",
        "ware",
        "eingegangen",
        "eingegangene",
        "eingang",
        "angekommen",
        "geliefert",
        "stand",
    ];
    const ENGLISH: &[&str] = &[
        "date",
        "confirmed",
        "due",
        "delivery",
        "arrive",
        "arrives",
        "goods",
        "received",
        "arrived",
        "status",
    ];
    // "Buche den Wareneingang zu PO-…" is a command.
    const ASKING: &[&str] = &[
        "wann", "was", "wie", "wieviel", "welcher", "welche", "ist", "sind", "hat", "wurde",
        "kommt", "kommen", "bis", "zu", "when", "what", "how", "which", "is", "are", "has", "have",
        "did", "does", "will",
    ];
    let words: Vec<&str> = lower.split_whitespace().map(bare).collect();
    let numbers: Vec<String> = words
        .iter()
        .filter_map(|word| purchase_order_number(word))
        .collect();
    let [number] = numbers.as_slice() else {
        return None;
    };
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    if !words.first().is_some_and(|word| ASKING.contains(word)) {
        return None;
    }
    if has(GERMAN) {
        Some((number.clone(), Language::German))
    } else if has(ENGLISH) {
        Some((number.clone(), Language::English))
    } else {
        None
    }
}

/// "Wann wird SO-00000028 geliefert?", "When will SO-00000028 be delivered?": the date to come,
/// not whether it was shipped. "When can we deliver …" prepares a change of the date.
pub(super) fn when_delivered(lower: &str) -> bool {
    const WHEN: &[&str] = &["wann wird ", "wann werden ", "wann kommt ", "when will "];
    const DELIVERY: &[&str] = &[
        "geliefert",
        "kommt",
        "versandt",
        "verschickt",
        "delivered",
        "arrive",
        "shipped",
    ];
    // A purchase order, an assembly order or an invoice has a date of its own.
    const OTHER: &[&str] = &[
        "purchase",
        "assembly",
        "bestellung",
        "montageauftrag",
        "fertigungsauftrag",
        "rechnung",
        "invoice",
    ];
    WHEN.iter().any(|when| lower.starts_with(when))
        && !lower.split_whitespace().map(bare).any(|word| {
            OTHER.contains(&word)
                || ["po-", "ao-", "inv-", "sq-"]
                    .iter()
                    .any(|code| word.starts_with(code))
        })
        && lower
            .split_whitespace()
            .any(|word| DELIVERY.contains(&bare(word)))
}

/// One Sales order asked about: its state or what holds it up, and whether also its date. "Wie
/// ist der Stand von SO-00000015 und wann können wir liefern?", "Was blockiert SO-00000001 und
/// was muss ich als Nächstes tun?"
fn order_state(lower: &str) -> Option<(String, Language, bool)> {
    const STATE: &[&str] = &[
        "stand",
        "status",
        "steht",
        "fehlt",
        "fehlen",
        "blockiert",
        "warum",
        "ursache",
        "grund",
        "kritisch",
        "gefährdet",
        "zusagen",
        "state",
        "missing",
        "blocks",
        "blocking",
        "blocked",
        "why",
        "cause",
        "critical",
        "promise",
        "gedeckt",
        "bestellen",
        "eingang",
        "covered",
    ];
    const DATE: &[&str] = &["wann", "termin", "liefertermin", "zusagen", "when", "date"];
    const ASKING: &[&str] = &[
        "was", "wie", "warum", "wieso", "ist", "kann", "können", "müssen", "welche", "what", "why",
        "how", "is", "can", "must", "do",
    ];
    let words: Vec<&str> = lower.split_whitespace().map(bare).collect();
    let mut numbers: Vec<String> = Vec::new();
    for (index, word) in words.iter().enumerate() {
        let named = word.starts_with("so-")
            || index > 0 && matches!(words[index - 1], "auftrag" | "kundenauftrag" | "order");
        if let Some(number) = named.then(|| order_number(word)).flatten()
            && !numbers.contains(&number)
        {
            numbers.push(number);
        }
    }
    let [number] = numbers.as_slice() else {
        return None;
    };
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    let dated = has(DATE);
    // Without a date, only a question: "Order the missing parts for order 42" is a command.
    if !has(STATE) && !when_delivered(lower)
        || !dated && !words.first().is_some_and(|word| ASKING.contains(word))
    {
        return None;
    }
    let german = has(&[
        "wann",
        "stand",
        "steht",
        "fehlt",
        "blockiert",
        "warum",
        "termin",
        "liefertermin",
        "kann",
        "was",
        "zusagen",
        "müssen",
        "gedeckt",
        "bestellen",
        "eingang",
    ]);
    Some((
        number.clone(),
        if german {
            Language::German
        } else {
            Language::English
        },
        dated,
    ))
}

/// "Was kostet MCH-1001 und wie viele sind frei verfügbar?": one SKU, its price and its stock.
/// "zwei", "2", "two": a piece count of up to a thousand.
pub(super) fn pieces(word: &str) -> Option<u32> {
    const WORDS: &[(&str, u32)] = &[
        ("zwei", 2),
        ("drei", 3),
        ("vier", 4),
        ("fünf", 5),
        ("sechs", 6),
        ("sieben", 7),
        ("acht", 8),
        ("neun", 9),
        ("zehn", 10),
        ("elf", 11),
        ("zwölf", 12),
        ("two", 2),
        ("three", 3),
        ("four", 4),
        ("five", 5),
        ("six", 6),
        ("seven", 7),
        ("eight", 8),
        ("nine", 9),
        ("ten", 10),
        ("eleven", 11),
        ("twelve", 12),
    ];
    if let Some((_, count)) = WORDS.iter().find(|(name, _)| *name == word) {
        return Some(*count);
    }
    word.parse()
        .ok()
        .filter(|count| (1..=1000).contains(count) && word.bytes().all(|b| b.is_ascii_digit()))
}

/// The one article number among the words, and where it stands.
pub(super) fn one_sku(words: &[&str]) -> Option<(usize, String)> {
    // An amount like "24,90" is no article number; an article number has a letter.
    let mut skus = words.iter().enumerate().filter(|(_, word)| {
        word.bytes().any(|b| b.is_ascii_digit())
            && word.bytes().any(|b| b.is_ascii_alphabetic())
            && !["so-", "po-", "sq-"]
                .iter()
                .any(|code| word.starts_with(code))
    });
    let (at, sku) = skus.next()?;
    let sku = intent::sku(sku)?;
    skus.next().is_none().then_some((at, sku))
}

/// "Wie viele PRT-3907 sind frei, je Lagerplatz?": the stock of one article by storage place.
fn stock_by_place(lower: &str) -> Option<(String, Language)> {
    const PLACE_DE: &[&str] = &[
        "lagerplatz",
        "lagerplätze",
        "lagerplätzen",
        "lagerort",
        "lagerorte",
        "regal",
        "regalen",
        "regalplatz",
    ];
    const PLACE_EN: &[&str] = &[
        "shelf",
        "shelves",
        "place",
        "places",
        "location",
        "locations",
    ];
    const PRICE: &[&str] = &[
        "kostet",
        "kosten",
        "preis",
        "verkaufspreis",
        "price",
        "cost",
        "costs",
    ];
    const STOCK: &[&str] = &[
        "frei",
        "freie",
        "freien",
        "verfügbar",
        "bestand",
        "stück",
        "liegt",
        "liegen",
        "free",
        "available",
        "stock",
        "pieces",
    ];
    let words: Vec<&str> = lower.split_whitespace().map(bare).collect();
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    if !(has(PLACE_DE) || has(PLACE_EN)) || !has(STOCK) || has(PRICE) {
        return None;
    }
    let (_, sku) = one_sku(&words)?;
    let language = if has(PLACE_DE) {
        Language::German
    } else {
        Language::English
    };
    Some((sku, language))
}

/// "Wo liegt PRT-3907?", "Is PRT-3907 in stock?", "Bestand PRT-3907": the stock of the article
/// with this number, not of articles that look like it.
fn stock_of_sku(lower: &str) -> Option<(String, Language)> {
    const SHORT: &[(&str, Language)] = &[
        ("bestand ", Language::German),
        ("lagerbestand ", Language::German),
        ("stock ", Language::English),
        ("where is ", Language::English),
    ];
    let (what, language) = match stock::on_hand_question(lower) {
        Some((what, language)) => (what?, language),
        None => SHORT
            .iter()
            .find_map(|(prefix, language)| Some((lower.strip_prefix(prefix)?, *language)))?,
    };
    let word = bare(what);
    // "M8" is a size many articles have in their name, not a number.
    if word.contains(' ') || word.chars().count() < 5 {
        return None;
    }
    Some((one_sku(&[word])?.1, language))
}

fn price_and_stock(lower: &str) -> Option<(String, Option<u32>, Language)> {
    const PRICE: &[&str] = &[
        "kostet",
        "kosten",
        "preis",
        "verkaufspreis",
        "eur",
        "euro",
        "zusammen",
        "insgesamt",
        "cost",
        "costs",
        "price",
        "together",
        "total",
    ];
    const STOCK: &[&str] = &[
        "verfügbar",
        "bestand",
        "lager",
        "frei",
        "available",
        "stock",
        "free",
    ];
    let words: Vec<&str> = lower.split_whitespace().map(bare).collect();
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    if !has(PRICE) || !has(STOCK) {
        return None;
    }
    let (at, sku) = one_sku(&words)?;
    // "Zwei SIM-ROLLE-620", "2 x SIM-ROLLE-620", "2 Stück SIM-ROLLE-620"
    let count = words[..at]
        .iter()
        .rev()
        .skip_while(|word| matches!(**word, "x" | "×" | "stück" | "stk" | "pieces" | "pcs" | ""))
        .take(1)
        .find_map(|word| pieces(word))
        .filter(|count| *count > 1);
    let german = has(&[
        "kostet",
        "preis",
        "verfügbar",
        "bestand",
        "lager",
        "frei",
        "wie",
    ]);
    Some((
        sku,
        count,
        if german {
            Language::German
        } else {
            Language::English
        },
    ))
}

/// "Bei welchem Lieferanten kann ich mit einem Anruf zwei überfällige Bestellungen klären?":
/// which suppliers, never one the question names.
fn late_suppliers(lower: &str) -> Option<Language> {
    let words: Vec<&str> = lower.split_whitespace().map(bare).collect();
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    let german = words.windows(2).any(|pair| {
        [
            "welcher", "welchem", "welchen", "welche", "je", "pro", "nach",
        ]
        .contains(&pair[0])
            && ["lieferant", "lieferanten"].contains(&pair[1])
    });
    let english = words.windows(2).any(|pair| {
        ["which", "by", "per", "each"].contains(&pair[0])
            && ["supplier", "suppliers"].contains(&pair[1])
    });
    if !(german || english)
        || !has(&["bestellung", "bestellungen", "orders", "order"])
        || !has(&[
            "überfällig",
            "überfällige",
            "überfälligen",
            "verspätet",
            "verspätete",
            "verspäteten",
            "overdue",
            "late",
        ])
        || words
            .iter()
            .any(|word| word.contains('-') && word.bytes().any(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some(if german {
        Language::German
    } else {
        Language::English
    })
}

/// "SO-00000042", "Status Auftrag 42", "Was ist mit PO-00000030?": how the one record named
/// stands, when the question says nothing more.
fn named_record(lower: &str) -> Option<Recognized> {
    const ORDER: &[&str] = &["auftrag", "kundenauftrag", "order"];
    const AROUND: &[&str] = &[
        "auftrag",
        "kundenauftrag",
        "bestellung",
        "rechnung",
        "invoice",
        "status",
        "stand",
        "zeig",
        "zeige",
        "mir",
        "bitte",
        "was",
        "ist",
        "mit",
        "sales",
        "order",
        "show",
        "me",
        "please",
        "what",
        "about",
    ];
    let words: Vec<&str> = lower.split_whitespace().map(bare).collect();
    let (word, before) = words.split_last()?;
    if !before.iter().all(|word| AROUND.contains(word)) {
        return None;
    }
    let question = if let Some(number) = purchase_order_number(word) {
        Question::PurchaseOrderDate(number)
    } else if word.starts_with("inv-")
        || before
            .last()
            .is_some_and(|word| matches!(*word, "rechnung" | "invoice"))
    {
        Question::InvoiceStanding(super::actions::invoice_number(word)?)
    } else if word.starts_with("so-") || before.last().is_some_and(|word| ORDER.contains(word)) {
        Question::OrderMissing(order_number(word)?)
    } else {
        return None;
    };
    Some(Recognized {
        question,
        language: Language::guess(lower),
    })
}

/// "Rechnung für Auftrag 21 erstellen": the order to bill, by its business number.
fn invoice(lower: &str) -> Option<(String, Language)> {
    const VERBS: &[&str] = &["erstellen", "schreiben", "ausstellen", "stellen", "anlegen"];
    const COMMANDS: &[(&str, Language)] = &[
        ("erstelle", Language::German),
        ("schreibe", Language::German),
        ("create", Language::English),
        ("issue", Language::English),
        ("write", Language::English),
    ];
    const FILLERS: &[&str] = &[
        "bitte", "please", "die", "eine", "the", "an", "nr.", "sales", "customer",
    ];
    let mut words: Vec<&str> = lower
        .split(' ')
        .filter(|word| !FILLERS.contains(word))
        .collect();
    let language = if let Some((_, language)) = COMMANDS.iter().find(|(c, _)| *c == words[0]) {
        words.remove(0);
        *language
    } else if words.last().is_some_and(|word| VERBS.contains(word)) {
        words.pop();
        Language::German
    } else {
        return None;
    };
    let number = match words.as_slice() {
        [
            "rechnung" | "invoice",
            "für" | "zu" | "zum" | "for",
            "auftrag" | "order",
            number,
        ] => number,
        ["rechnung" | "invoice", "für" | "zu" | "for", number] if number.starts_with("so-") => {
            number
        }
        ["auftrag", number, "in", "rechnung"] => number,
        _ => return None,
    };
    Some((order_number(number)?, language))
}

/// Recognize the exact question shapes. Everything else stays with the existing routing.
pub(in crate::workspace) fn recognize(text: &str) -> Option<Recognized> {
    let trimmed = text.trim().trim_end_matches(['?', '.', '!']).trim_end();
    let original = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = original.to_lowercase();
    if lower.chars().count() != original.chars().count() {
        return None;
    }
    if let Some((_, language)) = LATE_PURCHASE_ORDERS
        .iter()
        .find(|(phrase, _)| *phrase == lower)
    {
        return Some(Recognized {
            question: Question::LatePurchaseOrders,
            language: *language,
        });
    }
    if let Some((note, language)) = super::note::recognize(&original) {
        return Some(Recognized {
            question: Question::Note(note),
            language,
        });
    }
    if let Some(language) = late_suppliers(&lower) {
        return Some(Recognized {
            question: Question::LateBySupplier,
            language,
        });
    }
    if let Some((part, number, language)) = super::reserved::question(&original, &lower) {
        return Some(Recognized {
            question: Question::Reserved(part, number),
            language,
        });
    }
    if let Some((number, language)) = invoice(&lower) {
        return Some(Recognized {
            question: Question::Invoice(number),
            language,
        });
    }
    if let Some(recognized) = named_record(&lower) {
        return Some(recognized);
    }
    if let Some((number, day, language)) = delivery::on_day(&lower) {
        return Some(Recognized {
            question: Question::OrderOnDay(number, day),
            language,
        });
    }
    if let Some((numbers, language)) = super::conversation::pickup(&lower) {
        return Some(Recognized {
            question: Question::Pickup(
                numbers,
                super::conversation::table_asked(&lower).then_some(lower),
            ),
            language,
        });
    }
    if let Some((about, number, language)) = super::conversation::order_question(&lower) {
        return Some(Recognized {
            question: Question::Order(about, number),
            language,
        });
    }
    if let Some((number, language, true)) = order_state(&lower) {
        return Some(Recognized {
            question: Question::OrderStatusAndDate(number),
            language,
        });
    }
    if let Some((sku, language)) = stock_by_place(&lower).or_else(|| stock_of_sku(&lower)) {
        return Some(Recognized {
            question: Question::ArticleStock(Article::Sku(sku)),
            language,
        });
    }
    if let Some((sku, count, language)) = price_and_stock(&lower) {
        return Some(Recognized {
            question: Question::ArticlePriceAndStock(sku, count),
            language,
        });
    }
    if let Some((number, language)) =
        purchase_order_date(&original, &lower).or_else(|| purchase_order_date_named(&lower))
    {
        return Some(Recognized {
            question: Question::PurchaseOrderDate(number),
            language,
        });
    }
    if let Some(language) = stock::reorder_question(&lower) {
        return Some(Recognized {
            question: Question::Reorder,
            language,
        });
    }
    if let Some((question, language)) = delivery::question(&original, &lower) {
        let question = match question {
            delivery::Asked::Article(quantity, rest) => {
                Question::DeliveryDate(quantity, article(rest)?)
            }
            delivery::Asked::Quotation(number) => Question::QuotationDeliveryDate(number),
        };
        return Some(Recognized { question, language });
    }
    if let Some((rest, language)) = after(&original, &lower, ORDER_MISSING) {
        let number = strip_prefix(rest, "nr. ").unwrap_or(rest);
        // More words may follow the number ("SO-00000015 laut Lager"), but no second number.
        let (number, more) = number.split_once(' ').unwrap_or((number, ""));
        return (!more.contains(|c: char| c.is_ascii_digit()))
            .then(|| order_number(bare(number)))
            .flatten()
            .map(|number| Recognized {
                question: Question::OrderMissing(number),
                language,
            });
    }
    if let Some((about, number, language)) = super::assembly::question(&lower) {
        return Some(Recognized {
            question: Question::Assembly(about, number),
            language,
        });
    }
    if let Some((number, language, false)) = order_state(&lower) {
        return Some(Recognized {
            question: Question::OrderMissing(number),
            language,
        });
    }
    // "Bestand von X auf 3 setzen" is a command.
    let (rest, language) =
        after(&original, &lower, ARTICLE_STOCK).filter(|(rest, _)| !rest.ends_with(" setzen"))?;
    let rest = strip_suffix(rest, " auf lager")
        .or_else(|| strip_suffix(rest, " in stock"))
        .unwrap_or(rest);
    article(rest).map(|article| Recognized {
        question: Question::ArticleStock(article),
        language,
    })
}

pub(super) fn quantity(value: &Value) -> Option<Quantity> {
    serde_json::from_value(value.clone()).ok()
}

pub(super) fn minus(left: &Quantity, right: &Quantity) -> Option<Quantity> {
    (left.unit == right.unit)
        .then(|| left.value.checked_sub(&right.value).ok())
        .flatten()
        .map(|value| Quantity::new(value, left.unit.clone()))
}

fn sum<'a>(values: impl IntoIterator<Item = &'a Value>) -> Option<Quantity> {
    let mut total: Option<Quantity> = None;
    for value in values {
        let value = quantity(value)?;
        total = Some(match total {
            Some(total) => total.checked_add(&value).ok()?,
            None => value,
        });
    }
    total
}

/// A date as people in Germany write it: `2026-12-31` (or a time on that day) as `31.12.2026`.
/// Anything else is kept as it is.
/// A sentence that ends in an abbreviation, such as "Fr., 25.12.", takes no second period.
pub(super) fn one_period(mut sentence: String) -> String {
    if sentence.ends_with("..") && !sentence.ends_with("...") {
        sentence.pop();
    }
    sentence
}

/// `1 day` or `5 days`, in English and German.
pub(super) fn days(count: u64) -> (String, String) {
    match count {
        1 => ("1 day".to_owned(), "1 Tag".to_owned()),
        _ => (format!("{count} days"), format!("{count} Tage")),
    }
}

pub(super) fn de_date(text: &str) -> String {
    let day = text.get(..10).unwrap_or(text);
    match day.as_bytes() {
        [y1, y2, y3, y4, b'-', m1, m2, b'-', d1, d2]
            if [y1, y2, y3, y4, m1, m2, d1, d2]
                .iter()
                .all(|b| b.is_ascii_digit())
                && (text.len() == 10 || text.as_bytes()[10] == b'T') =>
        {
            format!("{}.{}.{}", &day[8..10], &day[5..7], &day[..4])
        }
        _ => text.to_owned(),
    }
}

/// A day of this or next week as `Do., 31.12.`.
pub(super) fn de_day(day: time::Date) -> String {
    let weekday = ["Mo.", "Di.", "Mi.", "Do.", "Fr.", "Sa.", "So."]
        [usize::from(day.weekday().number_days_from_monday())];
    format!("{weekday}, {:02}.{:02}.", day.day(), u8::from(day.month()))
}

pub(super) fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|text| !text.chars().any(char::is_control))
}

pub(super) fn part(row: &Value) -> String {
    let sku = text(&row["sku"]).unwrap_or("?");
    match text(&row["product_revision"]) {
        Some(revision) => format!("{sku} {revision}"),
        None => sku.to_owned(),
    }
}

/// Collects the steps of one exact answer or prepared command.
pub(super) struct Run<'a> {
    pub(super) owners: &'a Owners,
    pub(super) granted: &'a [Catalog],
    /// Permissions the caller does not hold, to name what is missing.
    pub(super) denied: &'a [&'static str],
    pub(super) scope: Scope,
    pub(super) bearer: &'a HeaderValue,
    pub(super) language: Language,
    pub(super) steps: Vec<Step>,
    pub(super) missing_permissions: Vec<&'static str>,
    pub(super) sentences: Vec<String>,
    pub(super) candidates: Vec<Candidate>,
    pub(super) prepared: Option<Prepared>,
    /// A text to send to the customer, apart from what is said to the person asking.
    pub(super) customer_text: Option<String>,
    /// The rows behind the answer when a table was asked for.
    pub(super) table: Option<nabs_assistant_tools::Table>,
}

impl<'a> Run<'a> {
    pub(super) fn new(
        owners: &'a Owners,
        granted: &'a [Catalog],
        denied: &'a [&'static str],
        scope: Scope,
        bearer: &'a HeaderValue,
        language: Language,
    ) -> Self {
        Self {
            owners,
            granted,
            denied,
            scope,
            bearer,
            language,
            steps: Vec::new(),
            missing_permissions: Vec::new(),
            sentences: Vec::new(),
            candidates: Vec::new(),
            prepared: None,
            customer_text: None,
            table: None,
        }
    }
}

impl Run<'_> {
    pub(super) fn say(&mut self, english: String, german: String) {
        self.sentences.push(pieces_said(
            one_period(match self.language {
                Language::English => english,
                Language::German => german,
            }),
            self.language,
        ));
    }

    /// Whether the caller may use the tool; a missing grant is reported in the answer.
    pub(super) fn may(&mut self, tool: Tool) -> bool {
        if !self.owners.serves(tool.owner()) {
            return false;
        }
        let catalog = tool.catalog();
        if self.granted.contains(&catalog) {
            return true;
        }
        for permission in catalog.permissions() {
            // What another tool already works with is not missing.
            let held = self
                .granted
                .iter()
                .any(|has| has.permissions().contains(permission));
            if !held && !self.missing_permissions.contains(permission) {
                self.missing_permissions.push(permission);
            }
        }
        false
    }

    pub(super) async fn read(
        &mut self,
        tool: Tool,
        arguments: Value,
    ) -> Result<(Outcome, Value), StatusCode> {
        let number = u8::try_from(self.steps.len() + 1).map_err(|_| StatusCode::BAD_REQUEST)?;
        let (step, data) = perform(
            number,
            Invocation::exact(tool, arguments),
            &NO_CONTEXT,
            self.owners,
            self.scope,
            self.bearer,
        )
        .await?;
        let outcome = step.outcome;
        self.steps.push(step);
        Ok((outcome, data))
    }

    /// The first read of an answer: without it there is nothing to say.
    pub(super) async fn primary(
        &mut self,
        tool: Tool,
        arguments: Value,
    ) -> Result<(Outcome, Value), StatusCode> {
        if !self.granted.contains(&tool.catalog()) {
            return Err(StatusCode::FORBIDDEN);
        }
        let read = self.read(tool, arguments).await?;
        if read.0 == Outcome::Forbidden {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(read)
    }

    /// Part of the answer the caller may not read, named in plain words: `what` in English and
    /// German, e.g. `("the purchase orders", "Die Bestellungen")`.
    pub(super) fn refused(&mut self, (what, was): (&str, &str)) {
        let (english, german) = (
            format!("You may not read {what}, so they are not part of this answer."),
            format!("{was} darfst du nicht lesen, deshalb fehlen sie in dieser Antwort."),
        );
        if !self.sentences.contains(&english) && !self.sentences.contains(&german) {
            self.say(english, german);
        }
    }

    pub(super) fn finish(mut self) -> Answer {
        let answer = self.sentences.join(" ");
        if let Some(prepared) = &mut self.prepared {
            prepared.summary.clone_from(&answer);
        }
        Answer {
            answer: Some(answer),
            grounding: Grounding::Verified,
            sources: cite(&self.steps),
            steps: self.steps,
            missing_permissions: self.missing_permissions,
            candidates: self.candidates,
            proposal: None,
            prepared: self.prepared,
            next: None,
            read: Default::default(),
            result: self.table,
            customer_text: self.customer_text,
            usage: Usage::default(),
        }
    }
}

/// Nobody says "4 EA": the unit of pieces as a word.
pub(super) fn pieces_said(sentence: String, language: Language) -> String {
    let word = match language {
        Language::English => "pcs",
        Language::German => "Stück",
    };
    let mut said = String::with_capacity(sentence.len());
    let mut rest = sentence.as_str();
    while let Some(at) = rest.find(" EA") {
        let (before, after) = rest.split_at(at);
        let after = &after[" EA".len()..];
        said.push_str(before);
        if before.ends_with(|c: char| c.is_ascii_digit())
            && !after.starts_with(|c: char| c.is_alphanumeric() || c == '-')
        {
            said.push(' ');
            said.push_str(word);
        } else {
            said.push_str(" EA");
        }
        rest = after;
    }
    said.push_str(rest);
    said
}

/// Answer a recognized question from owner facts read with the caller's credentials.
pub(in crate::workspace) async fn answer(
    recognized: Recognized,
    owners: &Owners,
    granted: &[Catalog],
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Answer, StatusCode> {
    work_out(
        recognized.question,
        owners,
        granted,
        scope,
        bearer,
        recognized.language,
    )
    .await
}

/// The answer to one exact question, however it was asked.
pub(super) async fn work_out(
    question: Question,
    owners: &Owners,
    granted: &[Catalog],
    scope: Scope,
    bearer: &HeaderValue,
    language: Language,
) -> Result<Answer, StatusCode> {
    let mut run = Run::new(owners, granted, &[], scope, bearer, language);
    match question {
        Question::OrderMissing(number) => {
            order_missing(&mut run, &number, false).await?;
        }
        Question::Reserved(part, number) => {
            super::reserved::answer(&mut run, &part, &number).await?;
        }
        Question::Note(note) => super::note::answer(&mut run, &note).await?,
        Question::LatePurchaseOrders => late_purchase_orders(&mut run).await?,
        Question::LateBySupplier => late_by_supplier(&mut run).await?,
        Question::ArticleStock(article) => article_stock(&mut run, article, None).await?,
        Question::ArticlePriceAndStock(sku, count) => {
            article_stock(&mut run, Article::Sku(sku), Some(count)).await?;
        }
        Question::DeliveryDate(quantity, article) => {
            delivery::for_article(&mut run, quantity, article).await?;
        }
        Question::QuotationDeliveryDate(number) => {
            delivery::for_quotation(&mut run, &number).await?;
        }
        Question::Reorder => stock::answer_reorder(&mut run).await?,
        Question::OrderOnDay(number, day) => {
            delivery::order_on_day(&mut run, &number, day).await?;
        }
        Question::PurchaseOrderDate(number) => purchase_order_arrival(&mut run, &number).await?,
        Question::InvoiceStanding(number) => super::numbered::invoice(&mut run, &number).await?,
        Question::Invoice(number) => left_to_bill(&mut run, &number).await?,
        Question::Order(super::conversation::About::Reply, number) => {
            super::conversation::customer_reply(&mut run, &number).await?;
        }
        Question::Assembly(about, number) => {
            super::assembly::answer(&mut run, about, &number).await?;
        }
        Question::Pickup(numbers, Some(question)) if !numbers.is_empty() => {
            super::conversation::ready_table(&mut run, &numbers, &question).await?;
        }
        Question::Pickup(numbers, _) => {
            if numbers.is_empty() {
                super::conversation::which_order(&mut run);
            }
            for number in numbers.iter().take(5) {
                super::conversation::ready(&mut run, number).await?;
            }
        }
        Question::Order(super::conversation::About::Shipped, number) => {
            super::conversation::shipped(&mut run, &number).await?;
        }
        Question::OrderStatusAndDate(number) => {
            order_missing(&mut run, &number, true).await?;
        }
    }
    Ok(run.finish())
}

/// When purchase order `number` arrives: the supplier's confirmed date, else the date ordered.
async fn purchase_order_arrival(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    if !run.granted.contains(&Catalog::PurchaseOrders) {
        return Err(StatusCode::FORBIDDEN);
    }
    let (outcome, page) = run
        .read(
            Tool::PurchaseOrderByNumber,
            json!({"purchase_order_number": number}),
        )
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => return Err(StatusCode::FORBIDDEN),
        _ => {
            run.say(
                format!("There is no purchase order {number} that you may see."),
                format!("Es gibt keine Bestellung {number}, die du sehen darfst."),
            );
            return Ok(());
        }
    }
    let order = &page["items"][0];
    let supplier = text(&order["supplier"]["name"]).unwrap_or("?");
    let ordered = text(&order["expected_date"]);
    let confirmed = (order["due_date_source"] == "confirmed")
        .then(|| text(&order["due_date"]))
        .flatten();
    match text(&order["state"]) {
        Some("received") => run.say(
            format!("{number} from {supplier} is received completely."),
            format!("{number} von {supplier} ist vollständig eingegangen."),
        ),
        Some("cancelled") => run.say(
            format!("{number} from {supplier} is cancelled; nothing arrives."),
            format!("{number} von {supplier} ist storniert; es kommt nichts."),
        ),
        _ => match (confirmed, ordered) {
            (Some(confirmed), Some(ordered)) if confirmed != ordered => run.say(
                format!("{number} from {supplier} arrives on {confirmed} as the supplier confirmed; it was ordered for {ordered}."),
                format!("{number} von {supplier} kommt laut Lieferantenbestätigung am {}; bestellt war der {}.", de_date(confirmed), de_date(ordered)),
            ),
            (Some(confirmed), _) => run.say(
                format!("{number} from {supplier} arrives on {confirmed} as the supplier confirmed."),
                format!("{number} von {supplier} kommt laut Lieferantenbestätigung am {}.", de_date(confirmed)),
            ),
            (None, Some(ordered)) => run.say(
                format!("{number} from {supplier} is expected on {ordered}; the supplier has not confirmed a date yet."),
                format!("{number} von {supplier} wird am {} erwartet; der Lieferant hat noch keinen Termin bestätigt.", de_date(ordered)),
            ),
            (None, None) => run.say(
                format!("{number} from {supplier} has no delivery date yet."),
                format!("{number} von {supplier} hat noch keinen Liefertermin."),
            ),
        },
    }
    let lines: Vec<(String, String)> = order["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|line| {
            let ordered = quantity(&line["ordered"])?;
            let received = quantity(&line["received"])?;
            let open = quantity(&line["open"])?;
            let part = part(line);
            Some((
                format!(
                    "{part}: {ordered} ordered, {} received, {} open",
                    received.value, open.value
                ),
                format!(
                    "{part}: {ordered} bestellt, {} eingegangen, {} offen",
                    received.value, open.value
                ),
            ))
        })
        .take(10)
        .collect();
    if !lines.is_empty() && matches!(text(&order["state"]), Some("issued" | "partly_received")) {
        let (english, german): (Vec<_>, Vec<_>) = lines.into_iter().unzip();
        run.say(
            format!("{}.", english.join("; ")),
            format!("{}.", german.join("; ")),
        );
    }
    if order["overdue"] == Value::Bool(true)
        && matches!(text(&order["state"]), Some("issued" | "partly_received"))
    {
        run.say(
            "The date has passed; the goods are overdue.".to_owned(),
            "Der Termin ist verstrichen; die Ware ist überfällig.".to_owned(),
        );
    }
    Ok(())
}

/// The confirmed order `number` with goods still to deliver, and its id. `None` when there is
/// none, which is then said.
pub(super) async fn order_to_deliver(
    run: &mut Run<'_>,
    number: &str,
) -> Result<Option<(Uuid, Value)>, StatusCode> {
    let (outcome, mut directory) = run
        .primary(Tool::SalesOrderByNumber, json!({"order_number": number}))
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Rejected => {
            run.say(
                format!(
                    "More than one order has the number {number}; open it from the order list."
                ),
                format!(
                    "Mehrere Aufträge haben die Nummer {number}; bitte in der Auftragsliste öffnen."
                ),
            );
            return Ok(None);
        }
        _ => {
            run.say(
                format!("There is no order {number} that you may see."),
                format!("Es gibt keinen Auftrag {number}, den du sehen darfst."),
            );
            return Ok(None);
        }
    }
    let order = directory["items"][0]["order"].take();
    let order_id = order["id"]
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok())
        .filter(|id| !id.is_nil())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let fulfillment = text(&order["fulfillment"]["status"]).unwrap_or("not_shipped");
    match text(&order["status"]) {
        Some("cancelled") => {
            run.say(
                format!("Order {number} is cancelled; nothing is needed for it."),
                format!("Auftrag {number} ist storniert; dafür wird nichts mehr benötigt."),
            );
            return Ok(None);
        }
        Some("draft") => {
            run.say(
                format!("Order {number} is not confirmed yet; nothing is reserved or bought for it."),
                format!("Auftrag {number} ist noch nicht bestätigt; dafür ist nichts reserviert oder bestellt."),
            );
            return Ok(None);
        }
        _ if fulfillment == "shipped" => {
            run.say(
                format!("Order {number} is shipped completely; nothing is missing."),
                format!("Auftrag {number} ist vollständig geliefert; es fehlt nichts."),
            );
            return Ok(None);
        }
        _ => {}
    }
    Ok(Some((order_id, order)))
}

/// What of order `number` can be billed now, and where the invoice is written.
async fn left_to_bill(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    let (outcome, directory) = run
        .primary(Tool::SalesOrderByNumber, json!({"order_number": number}))
        .await?;
    if outcome != Outcome::Found {
        run.say(
            format!("There is no order {number} that you may see."),
            format!("Es gibt keinen Auftrag {number}, den du sehen darfst."),
        );
        return Ok(());
    }
    let order = &directory["items"][0]["order"];
    let open = |done: &Value, id: &str, billed: &Value| {
        let billed = billed.as_array().map(Vec::as_slice).unwrap_or_default();
        done.as_array()
            .into_iter()
            .flatten()
            .filter(|one| one["status"] != "open" && !billed.contains(&one[id]))
            .count()
    };
    let delivered = &order["fulfillment"];
    let shipments = open(
        &delivered["shipments"],
        "shipment_id",
        &order["billed_shipment_ids"],
    );
    let services = open(
        &delivered["services"],
        "line_id",
        &order["billed_service_ids"],
    );
    let billed = [&order["billed_shipment_ids"], &order["billed_service_ids"]]
        .into_iter()
        .any(|ids| ids.as_array().is_some_and(|ids| !ids.is_empty()));
    let (english, german) = match text(&order["status"]) {
        _ if order["internal"] == true => (
            format!(
                "Order {number} is an internal order, a project of the company itself. It collects \
                 hours and purchases and is never billed to a customer."
            ),
            format!(
                "Auftrag {number} ist ein interner Auftrag, ein eigenes Projekt der Firma. Er \
                 sammelt Stunden und Einkäufe und wird nie einem Kunden berechnet."
            ),
        ),
        Some("cancelled") => (
            format!("Order {number} is cancelled; there is nothing to bill."),
            format!("Auftrag {number} ist storniert; es gibt nichts zu berechnen."),
        ),
        Some("draft") => (
            format!("Order {number} is not confirmed yet. An invoice follows the delivery."),
            format!(
                "Auftrag {number} ist noch nicht bestätigt. Die Rechnung folgt nach der Lieferung."
            ),
        ),
        _ if shipments + services > 0 => {
            let mut english = Vec::new();
            let mut german = Vec::new();
            if shipments > 0 {
                let (notes, scheine) = if shipments == 1 {
                    ("delivery note", "Lieferschein")
                } else {
                    ("delivery notes", "Lieferscheine")
                };
                english.push(format!("{shipments} {notes}"));
                german.push(format!("{shipments} {scheine}"));
            }
            if services > 0 {
                let (done, erledigt) = if services == 1 {
                    ("finished service", "erledigte Dienstleistung")
                } else {
                    ("finished services", "erledigte Dienstleistungen")
                };
                english.push(format!("{services} {done}"));
                german.push(format!("{services} {erledigt}"));
            }
            (
                format!(
                    "Order {number}: {} can be billed. Open the order and create the invoice in the \
                     “Invoice” section.",
                    english.join(" and ")
                ),
                format!(
                    "Auftrag {number}: {} noch nicht berechnet. Öffne den Auftrag und erstelle die \
                     Rechnung dort im Abschnitt „Rechnung“.",
                    german.join(" und ")
                ),
            )
        }
        _ if billed => (
            format!("Everything delivered for order {number} is already billed."),
            format!("Für Auftrag {number} ist alles Gelieferte schon berechnet."),
        ),
        _ => (
            format!(
                "Nothing is delivered or done for order {number} yet. An invoice follows that."
            ),
            format!(
                "Für Auftrag {number} ist noch nichts geliefert oder erledigt. Danach folgt die Rechnung."
            ),
        ),
    };
    run.say(english, german);
    if order["internal"] == true {
        return Ok(());
    }
    if shipments + services > 0 {
        next_invoice(run, order).await;
    }
    if text(&order["status"]) == Some("confirmed") {
        open_lines(run, order);
    }
    if billed {
        invoices_so_far(run, number, order).await;
    }
    Ok(())
}

/// The amounts of the invoice that would bill everything open, as Sales works them out. Without
/// the right to issue one, or when it cannot be issued yet, nothing is said.
async fn next_invoice(run: &mut Run<'_>, order: &Value) {
    let Some(id) = text(&order["id"]) else {
        return;
    };
    let body = json!({"command_id": Uuid::new_v4(), "expected_revision": order["revision"]});
    let path = format!("/v1/sales/orders/{id}/invoices:preview");
    let asked = run
        .owners
        .ask(Owner::Sales, &path, &body, run.scope, run.bearer);
    let Ok(Some(invoice)) = asked.await else {
        return;
    };
    let amount = |key: &str, language| super::amount::of_value(&invoice[key], language);
    let (en, de) = (Language::English, Language::German);
    run.say(
        format!(
            "That invoice would be {} net plus {} VAT, {} in total.",
            amount("net", en),
            amount("vat", en),
            amount("total", en)
        ),
        format!(
            "Diese Rechnung wäre {} netto plus {} USt., zusammen {} brutto.",
            amount("net", de),
            amount("vat", de),
            amount("total", de)
        ),
    );
}

/// The invoices of an order with what is paid, from the customer's newest ones.
async fn invoices_so_far(run: &mut Run<'_>, number: &str, order: &Value) {
    let Some(customer) = text(&order["customer"]["id"]) else {
        return;
    };
    let path = format!("/v1/sales/invoices?customer_id={customer}&limit=50");
    let read = run.owners.get(Owner::Sales, &path, run.scope, run.bearer);
    let Ok(Some(found)) = read.await else {
        return;
    };
    let items = found["items"].as_array().map_or(&[][..], Vec::as_slice);
    for item in items.iter().filter(|item| item["order_number"] == number) {
        let Some(invoice) = text(&item["invoice_number"]) else {
            continue;
        };
        let amount = |key: &str, language| super::amount::of_value(&item[key], language);
        let (en, de) = (Language::English, Language::German);
        let (state, zustand) = match text(&item["status"]) {
            Some("cancelled") => ("cancelled".to_owned(), "storniert".to_owned()),
            Some("paid") => ("paid".to_owned(), "bezahlt".to_owned()),
            _ => (
                format!("{} still to pay", amount("remaining", en)),
                format!("noch {} offen", amount("remaining", de)),
            ),
        };
        let (kind, art) = if item["final_invoice"] == true {
            ("final invoice, ", "Schlussrechnung, ")
        } else if item["progress"] == true {
            ("progress invoice, ", "Abschlagsrechnung, ")
        } else {
            ("", "")
        };
        run.say(
            format!(
                "Billed so far: {invoice} over {} ({kind}{state}).",
                amount("total", en)
            ),
            format!(
                "Bisher berechnet: {invoice} über {} ({art}{zustand}).",
                amount("total", de)
            ),
        );
    }
}

/// What order `number` still needs. With `dated` the answer starts with what is not ordered yet
/// and the date it can be delivered.
pub(super) async fn order_missing(
    run: &mut Run<'_>,
    number: &str,
    dated: bool,
) -> Result<(), StatusCode> {
    let Some((order_id, order)) = order_to_deliver(run, number).await? else {
        return Ok(());
    };
    let fulfillment = text(&order["fulfillment"]["status"]).unwrap_or("not_shipped");
    let id = json!({"order_id": order_id});
    let (stage_read, stage) = run.read(Tool::SalesOrderStage, id.clone()).await?;
    let availability = if run.may(Tool::OrderAvailability) {
        Some(run.read(Tool::OrderAvailability, id.clone()).await?)
    } else {
        None
    };
    let assembly_page = if run.may(Tool::AssemblyOrders) {
        let (outcome, page) = run
            .read(Tool::AssemblyOrders, json!({"sales_order_id": order_id}))
            .await?;
        (outcome == Outcome::Found).then_some(page)
    } else {
        None
    };
    let purchases = if run.may(Tool::OrderPurchaseOrders) {
        Some(run.read(Tool::OrderPurchaseOrders, id).await?)
    } else {
        None
    };
    if dated {
        if let (Some((Outcome::Found, needs)), Some((Outcome::Found, page))) =
            (&availability, &purchases)
        {
            nothing_ordered(run, number, needs, page);
        }
        delivery::order_date(run, number).await?;
        if stage_read == Outcome::Found {
            stage::say(run, number, &stage["item"]);
        }
        // The parts one by one are another question, and the order file is linked below.
        run.say(
            format!("For every part ask “What is missing for {number}?”."),
            format!("Alle Teile einzeln: „Was fehlt für {number}?“"),
        );
        return Ok(());
    }
    let (english, german) = match fulfillment {
        "partly_shipped" => (
            "confirmed and partly shipped",
            "bestätigt und teilweise geliefert",
        ),
        _ => (
            "confirmed and not shipped yet",
            "bestätigt und noch nicht geliefert",
        ),
    };
    run.say(
        format!("Order {number} is {english}."),
        format!("Auftrag {number} ist {german}."),
    );
    // Blocked or at risk exactly as the order board and the order file say.
    let next = stage_read == Outcome::Found && stage::say(run, number, &stage["item"]);
    match &availability {
        None => open_lines(run, &order),
        Some((Outcome::Found, needs)) => {
            // An uncovered need always ends in what to do; the order file
            // (cited below the answer) holds the action.
            if parts(run, needs) && !next {
                // Known from Inventory, also to someone who may not read assembly orders.
                let building = needs["parts"].as_array().is_some_and(|parts| {
                    let mut pieces = parts.iter().map(|part| quantity(&part["in_assembly"]));
                    pieces.any(|q| q.is_some_and(|q| q.value.is_positive()))
                });
                let (assembly, montage) = if building {
                    ("", "")
                } else {
                    (", create the assembly", ", die Montage anlegen")
                };
                run.say(
                    format!(
                        "Next step: in order {number} under “What is missing”, order the missing \
                         parts{assembly} or set the article's supplier."
                    ),
                    format!(
                        "Nächster Schritt: In Auftrag {number} unter „Was fehlt“ die fehlenden Teile \
                         bestellen{montage} oder den Lieferanten am Artikel festlegen."
                    ),
                );
            }
        }
        Some((Outcome::Forbidden, _)) => run.refused(AVAILABILITY),
        Some(_) => run.say(
            "Inventory has no open lines of this order yet.".to_owned(),
            "Das Lager kennt noch keine offenen Positionen dieses Auftrags.".to_owned(),
        ),
    }
    if let Some(page) = &assembly_page {
        assemblies(run, page);
    }
    match &purchases {
        Some((Outcome::Found, page)) => order_purchases(run, page),
        Some((Outcome::Forbidden, _)) => run.refused(PURCHASE_ORDERS),
        _ => {}
    }
    Ok(())
}

/// Says that nobody has ordered anything for the order yet, if something still has to be bought
/// or built for it. A draft is not an order.
fn nothing_ordered(run: &mut Run<'_>, number: &str, needs: &Value, page: &Value) {
    let positive = |value: &Value| quantity(value).is_some_and(|q| q.value.is_positive());
    let open = needs["parts"].as_array().is_some_and(|parts| {
        let mut parts = parts.iter();
        parts.any(|part| positive(&part["missing"]) || positive(&part["drafted"]))
    });
    let items = page["items"].as_array().map_or(&[][..], Vec::as_slice);
    let state = |wanted: &str| items.iter().filter(|item| item["state"] == wanted).count();
    if !open
        || ["issued", "partly_received", "received"]
            .iter()
            .any(|s| state(s) > 0)
    {
        return;
    }
    let (english, german) = match state("draft") {
        0 => (String::new(), String::new()),
        1 => (
            "; 1 purchase order is only a draft".to_owned(),
            "; 1 Bestellung ist erst im Entwurf".to_owned(),
        ),
        n => (
            format!("; {n} purchase orders are only drafts"),
            format!("; {n} Bestellungen sind erst im Entwurf"),
        ),
    };
    run.say(
        format!("No purchase order has been issued for order {number} yet{english}."),
        format!("Für Auftrag {number} ist noch keine Bestellung ausgelöst{german}."),
    );
}

/// The order's assembly orders by number, with what is still open in each.
fn assemblies(run: &mut Run<'_>, page: &Value) {
    let (english, german): (Vec<String>, Vec<String>) = page["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let number = text(&item["assembly_order_number"])?;
            let sku = text(&item["sku"]).unwrap_or("?");
            Some(match text(&item["state"])? {
                "open" => {
                    let open = quantity(&item["open"])?;
                    (
                        format!("{number} ({} × {sku} open)", open.value),
                        format!("{number} ({} × {sku} offen)", open.value),
                    )
                }
                "completed" => (
                    format!("{number} ({sku} finished)"),
                    format!("{number} ({sku} fertig)"),
                ),
                _ => return None,
            })
        })
        .unzip();
    if !english.is_empty() {
        run.say(
            format!("Assembly orders: {}.", english.join(", ")),
            format!("Montageaufträge: {}.", german.join(", ")),
        );
    }
}

/// Parts named one by one; the order file has them all.
const SHOWN_PARTS: usize = 6;

/// Per part: what is reserved and what still waits, and how much is not bought yet.
/// True when a part is neither reserved nor ordered.
fn parts(run: &mut Run<'_>, availability: &Value) -> bool {
    if availability["blocked"] == Value::Bool(true) {
        run.say(
            "A later change of the order still waits in Inventory.".to_owned(),
            "Eine spätere Auftragsänderung wartet noch im Lager.".to_owned(),
        );
    }
    let mut waiting = Vec::new();
    let mut to_buy = Vec::new();
    let (mut any_drafted, mut any_building) = (false, false);
    for row in availability["parts"].as_array().into_iter().flatten() {
        let (Some(needed), Some(reserved), Some(ordered), Some(missing)) = (
            quantity(&row["needed"]),
            quantity(&row["reserved"]),
            quantity(&row["ordered"]),
            quantity(&row["missing"]),
        ) else {
            continue;
        };
        let Some(open) = minus(&needed, &reserved).filter(|open| open.value.is_positive()) else {
            continue;
        };
        let drafted = quantity(&row["drafted"]).filter(|drafted| drafted.value.is_positive());
        let mut english = format!("{}: {open} of {} waiting", part(row), needed.value);
        let mut german = format!("{}: {open} von {} offen", part(row), needed.value);
        if ordered.value.is_positive() {
            english.push_str(&format!(", {ordered} on order"));
            german.push_str(&format!(", {ordered} bestellt"));
        }
        if let Some(drafted) = drafted {
            english.push_str(&format!(", {drafted} in draft purchase orders"));
            german.push_str(&format!(", {drafted} in Bestellentwürfen"));
            any_drafted = true;
        }
        if let Some(building) = quantity(&row["in_assembly"]).filter(|q| q.value.is_positive()) {
            english.push_str(&format!(", {building} in assembly"));
            german.push_str(&format!(", {building} in Montage"));
            any_building = true;
        }
        waiting.push((english, german));
        if missing.value.is_positive() {
            to_buy.push(format!("{} {missing}", part(row)));
        }
    }
    if waiting.is_empty() {
        run.say(
            "Everything still open is reserved; the order can ship.".to_owned(),
            "Alles Offene ist reserviert; der Auftrag kann geliefert werden.".to_owned(),
        );
        return false;
    }
    let more = waiting.len().saturating_sub(SHOWN_PARTS);
    let (mut english, mut german): (Vec<_>, Vec<_>) = waiting.into_iter().take(SHOWN_PARTS).unzip();
    if more > 0 {
        english.push(format!("and {more} more"));
        german.push(format!("und {more} weitere"));
    }
    run.say(
        format!("Still waiting for stock: {}.", english.join("; ")),
        format!("Wartet noch auf Ware: {}.", german.join("; ")),
    );
    if to_buy.is_empty() {
        let (english, german) = match (any_drafted, any_building) {
            (true, _) => (
                "Nothing else is missing, but the draft purchase orders are not sent yet.",
                "Sonst fehlt nichts, aber die Bestellentwürfe sind noch nicht versendet.",
            ),
            (false, true) => (
                "Everything missing is on order or in assembly.",
                "Alles Fehlende ist bestellt oder in Montage.",
            ),
            (false, false) => (
                "Everything missing is already on purchase orders.",
                "Alles Fehlende ist bereits bestellt.",
            ),
        };
        run.say(english.to_owned(), german.to_owned());
        return false;
    }
    let more = to_buy.len().saturating_sub(SHOWN_PARTS);
    to_buy.truncate(SHOWN_PARTS);
    let list = to_buy.join(", ");
    let (and_more, und_weitere) = if more > 0 {
        (format!(" and {more} more"), format!(" und {more} weitere"))
    } else {
        (String::new(), String::new())
    };
    run.say(
        format!("Neither reserved, ordered nor in assembly: {list}{and_more}."),
        format!("Weder reserviert noch bestellt noch in Montage: {list}{und_weitere}."),
    );
    true
}

/// Without the availability grant: the open quantities Sales knows from shipments.
fn open_lines(run: &mut Run<'_>, order: &Value) {
    let lines: Vec<&Value> = match order["lines"].as_array() {
        Some(lines) => lines.iter().collect(),
        None => order.get("line").into_iter().collect(),
    };
    let open: Vec<String> = order["fulfillment"]["lines"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let open = quantity(&row["open"]).filter(|open| open.value.is_positive())?;
                    let line = lines.iter().find(|line| line["id"] == row["line_id"])?;
                    Some(format!("{} {open}", part(line)))
                })
                .collect()
        })
        .unwrap_or_else(|| {
            lines
                .iter()
                .filter_map(|line| Some(format!("{} {}", part(line), quantity(&line["quantity"])?)))
                .collect()
        });
    if !open.is_empty() {
        let list = open.join(", ");
        run.say(
            format!("Still to deliver: {list}."),
            format!("Noch zu liefern: {list}."),
        );
    }
}

/// The one due date Procurement states: the supplier's latest confirmed date, else expected.
pub(super) fn due(order: &Value) -> Option<&str> {
    text(&order["due_date"])
}

fn order_purchases(run: &mut Run<'_>, page: &Value) {
    let rows: Vec<(String, String)> = page["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|order| {
            matches!(
                text(&order["state"]),
                Some("draft" | "issued" | "partly_received")
            )
        })
        .map(|order| {
            let number = text(&order["purchase_order_number"]);
            let (number, nummer) = (number.unwrap_or("draft"), number.unwrap_or("Entwurf"));
            let (state, zustand) = match text(&order["state"]) {
                Some("draft") => ("not sent yet", "noch nicht versendet"),
                Some("partly_received") => ("partly received", "teilweise eingegangen"),
                _ => ("issued", "bestellt"),
            };
            let supplier = text(&order["supplier"]["name"])
                .map(|name| (format!(" from {name}"), format!(" von {name}")))
                .unwrap_or_default();
            let due = due(order).unwrap_or("?");
            // Where the date comes from: the supplier's confirmation or the order itself.
            let (origin, herkunft) = if order["due_date_source"] == "confirmed" {
                ("confirmed", "bestätigt")
            } else {
                ("expected", "erwartet")
            };
            let late = order["overdue"] == Value::Bool(true);
            (
                format!(
                    "{number}{} ({state}, {origin} {due}{})",
                    supplier.0,
                    if late { ", late" } else { "" }
                ),
                format!(
                    "{nummer}{} ({zustand}, {herkunft} {}{})",
                    supplier.1,
                    de_date(due),
                    if late { ", überfällig" } else { "" }
                ),
            )
        })
        .collect();
    if rows.is_empty() {
        return;
    }
    let (english, german): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
    run.say(
        format!("Open purchase orders: {}.", english.join(", ")),
        format!("Offene Bestellungen: {}.", german.join(", ")),
    );
}

/// Who to call about what: the late purchase orders of each supplier, the most first.
async fn late_by_supplier(run: &mut Run<'_>) -> Result<(), StatusCode> {
    const SHOWN: usize = 5;
    let (_, page) = run.primary(Tool::LatePurchaseOrders, json!({})).await?;
    let orders = page["items"].as_array().cloned().unwrap_or_default();
    if orders.is_empty() {
        run.say(
            "No purchase order is late; there is nobody to call.".to_owned(),
            "Keine Bestellung ist überfällig; es gibt niemanden anzurufen.".to_owned(),
        );
        return Ok(());
    }
    let mut suppliers: Vec<(&Value, Vec<&Value>)> = Vec::new();
    for order in &orders {
        let supplier = &order["supplier"];
        match suppliers
            .iter_mut()
            .find(|(known, _)| known["id"] == supplier["id"])
        {
            Some((_, late)) => late.push(order),
            None => suppliers.push((supplier, vec![order])),
        }
    }
    // The sort is stable: the owner lists the longest overdue first.
    suppliers.sort_by_key(|(_, late)| std::cmp::Reverse(late.len()));
    let several = suppliers.iter().filter(|(_, late)| late.len() > 1).count();
    match several {
        0 => run.say(
            "No supplier has more than one late purchase order.".to_owned(),
            "Kein Lieferant hat mehr als eine überfällige Bestellung.".to_owned(),
        ),
        1 => run.say(
            "One call settles several late purchase orders at one supplier.".to_owned(),
            "Bei einem Lieferanten klärst du mit einem Anruf mehrere überfällige Bestellungen."
                .to_owned(),
        ),
        n => run.say(
            format!("At {n} suppliers one call settles several late purchase orders."),
            format!(
                "Bei {n} Lieferanten klärst du mit einem Anruf mehrere überfällige Bestellungen."
            ),
        ),
    }
    let rest = suppliers.len().saturating_sub(SHOWN);
    for (supplier, late) in suppliers.into_iter().take(SHOWN) {
        let name = text(&supplier["name"]).unwrap_or("?");
        let (english, german): (Vec<_>, Vec<_>) =
            late.iter().map(|order| late_order(order, false)).unzip();
        run.say(
            format!("{name} ({}): {}.", late.len(), english.join("; ")),
            format!("{name} ({}): {}.", late.len(), german.join("; ")),
        );
    }
    if rest > 0 {
        run.say(
            format!("{rest} more suppliers have late purchase orders."),
            format!("{rest} weitere Lieferanten haben überfällige Bestellungen."),
        );
    }
    if !page["next_cursor"].is_null() {
        let count = orders.len();
        run.say(
            format!("Only the first {count} late purchase orders are counted."),
            format!("Gezählt sind nur die ersten {count} überfälligen Bestellungen."),
        );
    }
    Ok(())
}

/// "PO-00000007 from Synthetic Works, due 2026-12-01, open 1 EA NM-1000 A".
fn late_order(order: &Value, named: bool) -> (String, String) {
    let supplier = text(&order["supplier"]["name"]).unwrap_or("?");
    let (from, von) = if named {
        (format!(" from {supplier}"), format!(" von {supplier}"))
    } else {
        Default::default()
    };
    let number = text(&order["purchase_order_number"]).unwrap_or("?");
    let due = due(order).unwrap_or("?");
    let open: Vec<String> = order["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|line| {
            let open = minus(&quantity(&line["quantity"])?, &quantity(&line["received"])?)?;
            open.value
                .is_positive()
                .then(|| format!("{open} {}", part(line)))
        })
        .collect();
    let open = open.join(", ");
    (
        format!("{number}{from}, due {due}, open {open}"),
        format!("{number}{von}, fällig {}, offen {open}", de_date(due)),
    )
}

async fn late_purchase_orders(run: &mut Run<'_>) -> Result<(), StatusCode> {
    let (_, page) = run.primary(Tool::LatePurchaseOrders, json!({})).await?;
    let orders = page["items"].as_array().cloned().unwrap_or_default();
    if orders.is_empty() {
        run.say(
            "No purchase order is late.".to_owned(),
            "Keine Bestellung ist überfällig.".to_owned(),
        );
        return Ok(());
    }
    let (english, german): (Vec<_>, Vec<_>) =
        orders.iter().map(|order| late_order(order, true)).unzip();
    let count = orders.len();
    run.say(
        match count {
            1 => format!("1 purchase order is late: {}.", english.join("")),
            _ => format!("{count} purchase orders are late: {}.", english.join("; ")),
        },
        match count {
            1 => format!("1 Bestellung ist überfällig: {}.", german.join("")),
            _ => format!(
                "{count} Bestellungen sind überfällig: {}.",
                german.join("; ")
            ),
        },
    );
    if !page["next_cursor"].is_null() {
        run.say(
            format!("Only the first {count} are listed."),
            format!("Nur die ersten {count} sind aufgeführt."),
        );
    }
    Ok(())
}

/// The one Article a name means: an exact name or SKU, or the only match.
pub(super) fn chosen<'a>(matches: &'a [Value], wanted: &str) -> Option<&'a Value> {
    let exact = |key: &str| {
        let mut found = matches.iter().filter(|row| {
            text(&row[key]).is_some_and(|value| value.to_lowercase() == wanted.to_lowercase())
        });
        let first = found.next()?;
        found.next().is_none().then_some(first)
    };
    exact("sku")
        .or_else(|| exact("name"))
        .or_else(|| (matches.len() == 1).then(|| &matches[0]))
}

/// "36.089,55 EUR je Stück", from an article's `sales_price`.
fn price(value: &Value, language: Language) -> Option<String> {
    let amount = super::amount::of_value(value, language);
    let per = value["per"]["value"].as_str()?;
    let unit = value["per"]["unit"].as_str()?;
    Some(match (language, per, unit) {
        (Language::German, "1", "EA") => format!("{amount} je Stück"),
        (Language::English, "1", "EA") => format!("{amount} per piece"),
        (Language::German, ..) => format!("{amount} je {per} {unit}"),
        (Language::English, ..) => format!("{amount} per {per} {unit}"),
    })
}

/// `count` pieces at the price per piece, when the price is per one piece.
fn total(value: &Value, count: u32, language: Language) -> Option<String> {
    if value["per"]["value"].as_str()? != "1" || value["per"]["unit"].as_str()? != "EA" {
        return None;
    }
    // The amount keeps its decimal places ("24.90"): multiply its digits, keep the scale.
    let amount = value["amount"].as_str()?;
    let (whole, fraction) = amount.split_once('.').unwrap_or((amount, ""));
    if whole.is_empty()
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let digits = format!("{whole}{fraction}")
        .parse::<u128>()
        .ok()?
        .checked_mul(u128::from(count))?
        .to_string();
    let digits = format!("{digits:0>width$}", width = fraction.len() + 1);
    let (whole, fraction) = digits.split_at(digits.len() - fraction.len());
    let sum = if fraction.is_empty() {
        whole.to_owned()
    } else {
        format!("{whole}.{fraction}")
    };
    Some(super::amount::money(
        &sum,
        value["currency"].as_str().unwrap_or_default(),
        language,
    ))
}

/// The stock of an article and, when asked (`Some`), its sales price first, with the total
/// for a piece count.
async fn article_stock(
    run: &mut Run<'_>,
    article: Article,
    price_for: Option<Option<u32>>,
) -> Result<(), StatusCode> {
    let with_price = price_for.is_some();
    if !run.granted.contains(&Tool::ArticleStock.catalog()) {
        return Err(StatusCode::FORBIDDEN);
    }
    let (sku, label) = match article {
        Article::Sku(sku) => {
            let mut label = None;
            if run.granted.contains(&Catalog::Article) {
                let (outcome, found) = run.read(Tool::ArticleBySku, json!({"sku": sku})).await?;
                if outcome == Outcome::Found {
                    label = text(&found["name"]).map(str::to_owned);
                    if with_price {
                        let sales = &found["commercial"]["sales_price"];
                        let gross = found["commercial"]["sales_price_includes_vat"] == true;
                        let (vat, ust) = (
                            super::amount::vat_note(gross, Language::English),
                            super::amount::vat_note(gross, Language::German),
                        );
                        match (
                            price(sales, Language::English),
                            price(sales, Language::German),
                        ) {
                            (Some(english), Some(german)) => {
                                run.say(
                                    format!("{sku} sells for {english}{vat}."),
                                    format!("{sku} kostet im Verkauf {german}{ust}."),
                                );
                                if let Some(count) = price_for.flatten()
                                    && let (Some(en), Some(de)) = (
                                        total(sales, count, Language::English),
                                        total(sales, count, Language::German),
                                    )
                                {
                                    run.say(
                                        format!("{count} pieces cost {en}{vat} together."),
                                        format!("{count} Stück kosten zusammen {de}{ust}."),
                                    );
                                }
                            }
                            _ => run.say(
                                format!("{sku} has no sales price."),
                                format!("Für {sku} ist kein Verkaufspreis hinterlegt."),
                            ),
                        }
                    }
                } else if with_price {
                    run.say(
                        format!("There is no article with SKU {sku}."),
                        format!("Es gibt keinen Artikel mit der SKU {sku}."),
                    );
                    return Ok(());
                }
            }
            (sku, label)
        }
        Article::Name(wanted) => {
            if !run.granted.contains(&Catalog::Article) {
                return Err(StatusCode::FORBIDDEN);
            }
            let (_, found) = run
                .read(Tool::ArticleSearch, json!({"query": wanted}))
                .await?;
            let matches = found["matches"].as_array().cloned().unwrap_or_default();
            let Some(row) = chosen(&matches, &wanted) else {
                if matches.is_empty() {
                    run.say(
                        format!("No article matches \"{wanted}\"."),
                        format!("Kein Artikel passt zu \"{wanted}\"."),
                    );
                } else {
                    let list = matches
                        .iter()
                        .filter_map(|row| {
                            Some(format!("{} ({})", text(&row["sku"])?, text(&row["name"])?))
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    run.say(
                        format!("Several articles match \"{wanted}\": {list}. Ask again with the SKU."),
                        format!("Mehrere Artikel passen zu \"{wanted}\": {list}. Bitte mit der SKU fragen."),
                    );
                }
                return Ok(());
            };
            let sku = text(&row["sku"])
                .and_then(intent::sku)
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            (sku, text(&row["name"]).map(str::to_owned))
        }
    };
    let (outcome, stock) = run.primary(Tool::ArticleStock, json!({"sku": sku})).await?;
    let named = match &label {
        Some(label) => format!("{sku} ({label})"),
        None => sku.clone(),
    };
    if outcome != Outcome::Found {
        run.say(
            format!("Inventory keeps no stock of {named}."),
            format!("Das Lager führt keinen Bestand von {named}."),
        );
        return Ok(());
    }
    for revision in stock["revisions"].as_array().into_iter().flatten() {
        let warehouses = revision["warehouses"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let total = |key: &str| sum(warehouses.iter().map(|row| &row[key]));
        let (Some(available), Some(reserved), Some(outstanding), Some(on_order)) = (
            total("available"),
            total("reserved"),
            total("outstanding"),
            total("on_order"),
        ) else {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        };
        let in_stock = warehouses
            .iter()
            .all(|row| !row["in_stock"].is_null())
            .then(|| total("in_stock"))
            .flatten();
        let lines: usize = warehouses
            .iter()
            .map(|row| row["orders"].as_array().map_or(0, Vec::len))
            .sum();
        let (subject, subject_de) = match text(&revision["product_revision"]) {
            Some(product_revision) => (
                format!("{named} revision {product_revision}"),
                format!("{named} Revision {product_revision}"),
            ),
            None => (named.clone(), named.clone()),
        };
        let (physical_en, physical_de) = match &in_stock {
            Some(in_stock) => (
                format!("{in_stock} in stock, "),
                format!("{in_stock} am Lager, "),
            ),
            None => (String::new(), String::new()),
        };
        run.say(
            format!(
                "{subject}: {physical_en}{available} free, {reserved} reserved for {lines} open order lines, {outstanding} still needed by them, {on_order} on order."
            ),
            format!(
                "{subject_de}: {physical_de}{available} frei, {reserved} reserviert für {lines} offene Auftragspositionen, {outstanding} dafür noch benötigt, {on_order} bestellt."
            ),
        );
        places(run, &warehouses, reserved.value.is_positive());
    }
    Ok(())
}

/// Where the pieces lie. Reservations hold pieces of the article, not of a place.
fn places(run: &mut Run<'_>, warehouses: &[Value], reserved: bool) {
    let shelves: Vec<String> = warehouses
        .iter()
        .flat_map(|row| row["shelves"].as_array().into_iter().flatten())
        .filter_map(|shelf| {
            Some(format!(
                "{} {}",
                text(&shelf["code"])?,
                quantity(&shelf["quantity"])?
            ))
        })
        .collect();
    if shelves.is_empty() {
        return;
    }
    let loose = sum(warehouses.iter().map(|row| &row["unshelved"]))
        .filter(|loose| loose.value.is_positive());
    let (loose_en, loose_de) = loose.map_or_else(Default::default, |loose| {
        (
            format!(", {loose} without a storage place"),
            format!(", {loose} ohne Lagerplatz"),
        )
    });
    let (held_en, held_de) = if reserved {
        (
            "; reserved pieces are not tied to a place",
            "; reservierte Stücke sind keinem Platz zugeordnet",
        )
    } else {
        ("", "")
    };
    let shelves = shelves.join(", ");
    run.say(
        format!("Storage places: {shelves}{loose_en}{held_en}."),
        format!("Lagerplätze: {shelves}{loose_de}{held_de}."),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(text: &str) -> Option<Question> {
        recognize(text).map(|recognized| recognized.question)
    }

    #[test]
    fn when_an_order_comes_asks_for_its_date() {
        for (text, language) in [
            ("Wann wird SO-00000028 geliefert?", Language::German),
            ("Wann kommt Auftrag 28?", Language::German),
            ("When will SO-00000028 be delivered?", Language::English),
            ("When will order 28 arrive?", Language::English),
        ] {
            let found = recognize(text).expect(text);
            assert_eq!(
                found.question,
                Question::OrderStatusAndDate("SO-00000028".into()),
                "{text}"
            );
            assert_eq!(found.language, language, "{text}");
        }
        // Another record named beside the order is what is asked about.
        for text in [
            "Wann kommt PO-28 für Auftrag 28?",
            "Wann kommt die Bestellung für Auftrag 28?",
            "When will the invoice for order 28 arrive?",
        ] {
            assert_ne!(
                question(text),
                Some(Question::OrderStatusAndDate("SO-00000028".into())),
                "{text}"
            );
        }
        // What was shipped stays a question to the delivery notes.
        for text in [
            "Was SO-00000028 delivered?",
            "Wann wurde SO-00000028 versandt?",
        ] {
            assert_eq!(
                recognize(text).expect(text).question,
                Question::Order(
                    crate::workspace::assistant::conversation::About::Shipped,
                    "SO-00000028".into()
                ),
                "{text}"
            );
        }
    }

    #[test]
    fn dates_read_as_german_dates() {
        assert_eq!(de_date("2026-12-31"), "31.12.2026");
        assert_eq!(de_date("2026-12-31T09:00:00Z"), "31.12.2026");
        assert_eq!(de_date("?"), "?");
        assert_eq!(de_date("2026-12-31 or later"), "2026-12-31 or later");
        let day = time::Date::from_calendar_date(2026, time::Month::December, 31).unwrap();
        assert_eq!(de_day(day), "Do., 31.12.");
        assert_eq!(
            one_period(format!("nach {}.", de_day(day))),
            "nach Do., 31.12."
        );
        assert_eq!(one_period("Warte...".into()), "Warte...");
    }

    #[test]
    fn clear_question_shapes_are_recognized_exactly() {
        for text in [
            "What is missing for order 42?",
            "what's missing for order #42",
            "What blocks order SO-00000042?",
            "Was fehlt für Auftrag 42?",
            "Was fehlt für Auftrag Nr. 42",
        ] {
            assert_eq!(
                question(text),
                Some(Question::OrderMissing("SO-00000042".into())),
                "{text}"
            );
        }
        assert_eq!(
            question("What is missing for order 123456789"),
            Some(Question::OrderMissing("SO-123456789".into()))
        );
        for text in [
            "Which purchase orders are late?",
            "overdue purchase orders",
            "Welche Bestellungen sind überfällig?",
            "Überfällige Bestellungen",
        ] {
            assert_eq!(question(text), Some(Question::LatePurchaseOrders), "{text}");
        }
        for (text, article) in [
            (
                "What do we have in stock of part NM-1000?",
                Article::Sku("NM-1000".into()),
            ),
            ("stock of nm-1000", Article::Sku("NM-1000".into())),
            (
                "What do we have in stock of Motor 24V?",
                Article::Name("Motor 24V".into()),
            ),
            (
                "Was haben wir auf Lager von Teil \"Großer Motor\"?",
                Article::Name("Großer Motor".into()),
            ),
            (
                "Lagerbestand von Artikel A610-DE",
                Article::Sku("A610-DE".into()),
            ),
            (
                "Wie viel Bestand hat NM-1000?",
                Article::Sku("NM-1000".into()),
            ),
        ] {
            assert_eq!(
                question(text),
                Some(Question::ArticleStock(article)),
                "{text}"
            );
        }
        assert_eq!(
            recognize("Welche Bestellungen sind überfällig").map(|r| r.language),
            Some(Language::German)
        );
    }

    #[test]
    fn a_record_number_alone_asks_how_it_stands() {
        for text in [
            "SO-00000042",
            "Status Auftrag 42",
            "Zeig mir Auftrag SO-00000042",
            "Was ist mit SO-00000042?",
            "order 42",
        ] {
            assert_eq!(
                question(text),
                Some(Question::OrderMissing("SO-00000042".into())),
                "{text}"
            );
        }
        assert_eq!(
            question("PO-00000030"),
            Some(Question::PurchaseOrderDate("PO-00000030".into()))
        );
        for text in ["INV-00000004", "Status Rechnung 4", "Was ist mit INV-4?"] {
            assert_eq!(
                question(text),
                Some(Question::InvoiceStanding("INV-00000004".into())),
                "{text}"
            );
        }
        for text in ["42", "purchase order 42", "Bestellung 42"] {
            assert_eq!(question(text), None, "{text}");
        }
    }

    #[test]
    fn a_question_about_one_article_number_is_about_that_article() {
        for text in [
            "Wo liegt PRT-3017?",
            "Haben wir PRT-3017 auf Lager?",
            "Bestand PRT-3017",
            "Where is prt-3017?",
            "Is PRT-3017 in stock?",
            "How many PRT-3017 do we have in stock?",
        ] {
            assert_eq!(
                question(text),
                Some(Question::ArticleStock(Article::Sku("PRT-3017".into()))),
                "{text}"
            );
        }
        for text in [
            "Wo liegen Motoren?",
            "Wo liegt M8?",
            "Where is SO-00000042?",
            "Bestand",
        ] {
            assert_eq!(question(text), None, "{text}");
        }
    }

    #[test]
    fn numbers_followed_by_words_and_combined_questions_are_recognized() {
        for text in [
            "Wann kommt PO-00000030 laut Lieferantenbestätigung?",
            "When does PO-00000030 arrive?",
            "wann kommt die Bestellung po-00000030",
        ] {
            assert_eq!(
                question(text),
                Some(Question::PurchaseOrderDate("PO-00000030".into())),
                "{text}"
            );
        }
        assert_eq!(
            question("Was fehlt für Auftrag SO-00000015 laut Lager?"),
            Some(Question::OrderMissing("SO-00000015".into()))
        );
        for text in [
            "Wie ist der Stand von SO-00000015 und wann können wir liefern?",
            "Was blockiert Auftrag 15, und wann kommt er?",
            "Why is order SO-00000015 blocked and when can it ship?",
        ] {
            assert_eq!(
                question(text),
                Some(Question::OrderStatusAndDate("SO-00000015".into())),
                "{text}"
            );
        }
        assert_eq!(
            recognize("Wie ist der Stand von SO-00000015 und wann können wir liefern?")
                .map(|r| r.language),
            Some(Language::German)
        );
        assert_eq!(
            question("Stand von SO-00000015 und SO-00000016, wann liefern?"),
            None
        );
        assert_eq!(
            question("Was blockiert SO-00000001 und was muss ich als Nächstes tun?"),
            Some(Question::OrderMissing("SO-00000001".into()))
        );
        assert_eq!(
            question(
                "Kann ich für SO-00000003 den Liefertermin zusagen? Welche Bestellung ist kritisch?"
            ),
            Some(Question::OrderStatusAndDate("SO-00000003".into()))
        );
        let asked = recognize("Was kostet MCH-1001 und wie viele sind frei verfügbar?").unwrap();
        assert_eq!(
            asked.question,
            Question::ArticlePriceAndStock("MCH-1001".into(), None)
        );
        assert_eq!(asked.language, Language::German);
        // A piece count and a claimed total: the amount is no article number.
        let asked = recognize("Zwei SIM-ROLLE-620 für zusammen 24,90 EUR ab Lager?").unwrap();
        assert_eq!(
            asked.question,
            Question::ArticlePriceAndStock("SIM-ROLLE-620".into(), Some(2))
        );
        assert_eq!(
            total(
                &json!({"amount": "24.90", "currency": "EUR", "per": {"value": "1", "unit": "EA"}}),
                2,
                Language::German
            )
            .as_deref(),
            Some("49,80 €")
        );
    }

    #[test]
    fn anything_else_keeps_its_existing_routing() {
        for text in [
            "What is missing for order 0",
            "What is missing for order SO-00000000",
            "What is missing for order 42 and 43",
            "What is missing for order abc",
            "Which purchase orders are late and cost more than 100 EUR?",
            "Which items have fewer than 10 pieces in stock?",
            "What do we have in stock of",
            "stock of part \"\"",
            "stock of motor; delete it",
            "Find article with SKU NM-1000",
            "Order the missing parts for order 42",
        ] {
            assert_eq!(question(text), None, "{text}");
        }
    }

    #[test]
    fn exact_quantities_are_combined_only_in_the_same_unit() {
        let three = json!({"value": "3", "unit": "EA"});
        let half = json!({"value": "0.5", "unit": "EA"});
        assert_eq!(
            sum([&three, &half]).map(|total| total.to_string()),
            Some("3.5 EA".to_owned())
        );
        let kilo = json!({"value": "1", "unit": "KG"});
        assert_eq!(sum([&three, &kilo]), None);
        assert_eq!(sum([&json!(3)]), None);
        let (three, half) = (quantity(&three).unwrap(), quantity(&half).unwrap());
        assert_eq!(minus(&three, &half).unwrap().to_string(), "2.5 EA");
    }

    #[test]
    fn one_day_is_not_one_days() {
        assert_eq!(days(1), ("1 day".to_owned(), "1 Tag".to_owned()));
        assert_eq!(days(0), ("0 days".to_owned(), "0 Tage".to_owned()));
    }
}
