//! Questions about any list of the business: how many there are, which ones, what they add up
//! to. The owners answer from the same lists their pages and exports show, so one tool covers
//! orders, quotations, purchase orders, invoices, customers, suppliers, articles and stock.
//! Common ways to ask are recognized here and need no model.
use super::{
    amount,
    export::{At, EXPORTABLE, Exportable, exportable, query},
    invoices::today,
    process::Language,
};
use crate::workspace::owner::Owners;
use axum::http::{HeaderValue, StatusCode};
use nabs_assistant_tools::{Column, ColumnType, Param, ParamType, Spec, Table};
use nabs_identity::Scope;
use serde_json::{Map, Value, json};
use time::{Date, Duration};

pub(super) const TOOL: &str = "list_records";

fn lists() -> impl Iterator<Item = &'static Exportable> {
    EXPORTABLE
        .iter()
        .filter(|known| matches!(known.at, At::List(..)))
}

/// The tool with the lists the caller may read; the owner checks again. `None` without any.
pub(super) fn spec(owners: &Owners, may: impl Fn(&str) -> bool) -> Option<Spec> {
    let offered: Vec<&Exportable> = lists()
        .filter(|known| owners.serves(known.owner) && may(known.permission))
        .collect();
    let tables: Vec<&str> = offered.iter().map(|known| known.table).collect();
    Some(Spec {
        name: TOOL.into(),
        description: "Rows, number (total) and sums of any list: customers (Kunden), suppliers, \
                      articles, stock, quotations (Angebote), orders (Aufträge), purchase orders \
                      (Bestellungen), invoices (Rechnungen). Use it for how many, which, the \
                      latest, the largest, how much in total, of whom. For a count use limit 1. What \
                      one customer owes: open_invoices."
            .into(),
        permission: offered.first()?.permission.into(),
        kind: TOOL.into(),
        parameters: vec![
            Param::new("list", ParamType::Choice, "What to list")
                .choices(&tables)
                .required(),
            Param::new(
                "only",
                ParamType::Choice,
                "Only open ones (quotations, orders, purchase orders, invoices) or overdue ones \
                 (purchase orders, invoices)",
            )
            .choices(&["open", "overdue"]),
            Param::new(
                "contains",
                ParamType::Text,
                "Every word occurs in the row: a customer, supplier, article, city, tag, a status \
                 word, or a project or subject in quotations; an order names its quotation",
            )
            .maximum(200),
            Param::new("from", ParamType::Text, "On or after this day, YYYY-MM-DD").maximum(10),
            Param::new(
                "until",
                ParamType::Text,
                "On or before this day, YYYY-MM-DD",
            )
            .maximum(10),
            Param::new(
                "by",
                ParamType::Choice,
                "Whether days mean the date of issue (default) or when it is due",
            )
            .choices(&["issued", "due"]),
            Param::new("first", ParamType::Choice, "Which rows come first")
                .choices(&["largest", "smallest", "newest", "oldest"]),
            Param::new("limit", ParamType::Integer, "Rows to return (default 25)").maximum(50),
            Param::new("language", ParamType::Choice, "Language of the question")
                .choices(&["de", "en"]),
        ],
        // Every list has its own; the answer names them.
        columns: vec![Column::new("number", "Number", ColumnType::Text)],
    })
}

/// The owner's rows for these arguments.
pub(super) async fn run(
    spec: &Spec,
    arguments: Map<String, Value>,
    scope: Scope,
    owners: &Owners,
    bearer: &HeaderValue,
) -> Result<Table, StatusCode> {
    const REJECTED: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;
    const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
    let given = |name: &str| arguments.get(name).and_then(Value::as_str);
    let known = given("list").and_then(exportable).ok_or(REJECTED)?;
    let At::List(path, fixed, _) = known.at else {
        return Err(REJECTED);
    };
    let state = match given("only") {
        None => "",
        Some(only) => {
            let says = known.only.iter().find(|(name, _)| *name == only);
            says.ok_or(REJECTED)?.1
        }
    };
    let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(25);
    let limit = limit.to_string();
    let mut asked = vec![
        ("format", "json"),
        ("limit", &limit),
        ("language", given("language").unwrap_or("de")),
    ];
    asked.extend(
        ["contains", "from", "until", "by", "first"]
            .into_iter()
            .filter_map(|name| Some((name, given(name)?))),
    );
    let query = [fixed, state, &query(&asked)]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("&");
    let mut answer = owners
        .list(
            known.owner,
            &format!("{path}/export?{query}"),
            scope,
            bearer,
        )
        .await?;
    let total = answer["total"].as_u64().ok_or(UNAVAILABLE)?;
    let mut part = |name: &str| answer[name].take();
    let rows = serde_json::from_value(part("rows")).map_err(|_| UNAVAILABLE)?;
    let mut table = Table::new(spec, arguments, rows, total);
    table.columns = serde_json::from_value(part("columns")).map_err(|_| UNAVAILABLE)?;
    table.sums = serde_json::from_value(part("sums")).map_err(|_| UNAVAILABLE)?;
    Ok(table)
}

// --- Questions ----------------------------------------------------------------------------

/// The words for each list.
const NOUNS: &[(&str, &str, Language)] = &[
    ("kunden", "customers", Language::German),
    ("lieferanten", "suppliers", Language::German),
    ("geschäftspartner", "partners", Language::German),
    ("artikel", "articles", Language::German),
    ("produkte", "articles", Language::German),
    ("angebote", "quotations", Language::German),
    ("aufträge", "orders", Language::German),
    ("kundenaufträge", "orders", Language::German),
    ("bestellungen", "purchase_orders", Language::German),
    ("rechnungen", "invoices", Language::German),
    ("ausgangsrechnungen", "invoices", Language::German),
    ("kundenrechnungen", "invoices", Language::German),
    ("eingangsrechnungen", "supplier_invoices", Language::German),
    (
        "lieferantenrechnungen",
        "supplier_invoices",
        Language::German,
    ),
    ("kalkulationen", "calculations", Language::German),
    ("customers", "customers", Language::English),
    ("suppliers", "suppliers", Language::English),
    ("partners", "partners", Language::English),
    ("articles", "articles", Language::English),
    ("products", "articles", Language::English),
    ("quotations", "quotations", Language::English),
    ("quotes", "quotations", Language::English),
    ("purchase orders", "purchase_orders", Language::English),
    ("orders", "orders", Language::English),
    ("supplier invoices", "supplier_invoices", Language::English),
    ("invoices", "invoices", Language::English),
    ("calculations", "calculations", Language::English),
];

const FIRST: &[(&[&str], &str)] = &[
    (
        &[
            "letzte", "letzten", "neueste", "neuesten", "neuste", "neusten", "latest", "newest",
            "last", "recent",
        ],
        "newest",
    ),
    (&["älteste", "ältesten", "oldest"], "oldest"),
    (
        &[
            "größte",
            "größten",
            "höchste",
            "höchsten",
            "teuerste",
            "teuersten",
            "largest",
            "biggest",
            "highest",
        ],
        "largest",
    ),
    (&["kleinste", "kleinsten", "smallest"], "smallest"),
];

/// The endings of a state in German, and the word the lists show in both languages.
const STATES: &[(&str, &str)] = &[
    ("storniert", "storniert"),
    ("angenommen", "angenommen"),
    ("abgelehnt", "abgelehnt"),
    ("abgelaufen", "abgelaufen"),
    ("bestätigt", "bestätigt"),
    ("gesperrt", "gesperrt"),
    ("auslaufend", "auslaufend"),
    ("veraltet", "veraltet"),
    ("beanstandet", "beanstandet"),
    ("cancelled", "cancelled"),
    ("accepted", "accepted"),
    ("declined", "declined"),
    ("expired", "expired"),
    ("confirmed", "confirmed"),
    ("blocked", "blocked"),
    ("obsolete", "obsolete"),
    ("disputed", "disputed"),
];

const NUMBERS: &[(&[&str], u64)] = &[
    (&["zwei", "two"], 2),
    (&["drei", "three"], 3),
    (&["vier", "four"], 4),
    (&["fünf", "five"], 5),
    (&["zehn", "ten"], 10),
    (&["zwanzig", "twenty"], 20),
];

const FILLERS: &[&str] = &[
    "bitte",
    "welche",
    "welchen",
    "wie",
    "viele",
    "sind",
    "noch",
    "zeige",
    "zeig",
    "gib",
    "mir",
    "alle",
    "unsere",
    "unseren",
    "die",
    "der",
    "liste",
    "auf",
    "wir",
    "haben",
    "hat",
    "aktuell",
    "gibt",
    "es",
    "derzeit",
    "momentan",
    "gerade",
    "insgesamt",
    "eigentlich",
    "denn",
    "im",
    "system",
    "was",
    "ist",
    "which",
    "what",
    "how",
    "many",
    "are",
    "is",
    "still",
    "list",
    "show",
    "me",
    "our",
    "all",
    "the",
    "please",
    "any",
    "there",
    "do",
    "we",
    "have",
    "currently",
    "in",
    "total",
    "give",
];

/// Words that say something is about its due date or its delivery.
const DUE: &[&str] = &[
    "fällig",
    "fälligen",
    "fällige",
    "due",
    "liefern",
    "ausliefern",
    "raus",
    "rausgehen",
    "müssen",
    "must",
    "deliver",
    "ship",
    "kommen",
    "arrive",
    "erwartet",
    "expected",
    "laufen",
    "ab",
    "expire",
];

/// Whole questions without the name of a list, and what they mean.
const FIXED: &[(&[&str], &str, Option<&str>, Language)] = &[
    (
        &[
            "wer schuldet uns geld",
            "wer schuldet uns noch geld",
            "wer hat noch nicht bezahlt",
            "wie viel geld schulden uns die kunden",
            "wie hoch sind unsere forderungen",
            "wie hoch sind die offenen forderungen",
            "offene forderungen",
            "welche kunden haben noch nicht bezahlt",
        ],
        "invoices",
        Some("open"),
        Language::German,
    ),
    (
        &[
            "who owes us money",
            "who has not paid yet",
            "how much do customers owe us",
        ],
        "invoices",
        Some("open"),
        Language::English,
    ),
    (
        &[
            "wem schulden wir geld",
            "wem schulden wir noch geld",
            "was müssen wir noch bezahlen",
            "was müssen wir bezahlen",
            "offene verbindlichkeiten",
            "wie hoch sind unsere verbindlichkeiten",
        ],
        "supplier_invoices",
        Some("open"),
        Language::German,
    ),
    (
        &["who do we owe money", "what do we have to pay"],
        "supplier_invoices",
        Some("open"),
        Language::English,
    ),
    (
        &[
            "wie hoch ist der auftragsbestand",
            "wie hoch ist unser auftragsbestand",
            "auftragsbestand",
            "wie viel arbeit haben wir",
            "was haben wir zu tun",
        ],
        "orders",
        Some("open"),
        Language::German,
    ),
    (
        &[
            "how large is the order backlog",
            "order backlog",
            "what is our order backlog",
        ],
        "orders",
        Some("open"),
        Language::English,
    ),
    (
        &[
            "was haben wir bestellt",
            "was ist bestellt",
            "was ist unterwegs",
            "was ist noch unterwegs",
        ],
        "purchase_orders",
        Some("open"),
        Language::German,
    ),
    (
        &[
            "what have we ordered",
            "what is on order",
            "what is on its way",
        ],
        "purchase_orders",
        Some("open"),
        Language::English,
    ),
];

/// A period in the words, from and until, and the rest of the question.
fn period(text: &str, today: Date) -> (Option<(Date, Date)>, String) {
    let monday = today - Duration::days(i64::from(today.weekday().number_days_from_monday()));
    let month = |day: Date| {
        let first = day.replace_day(1).unwrap_or(day);
        let last = first
            .replace_day(first.month().length(first.year()))
            .unwrap_or(first);
        (first, last)
    };
    let year = |year: i32| {
        let first = Date::from_ordinal_date(year, 1).unwrap_or(today);
        let last = Date::from_calendar_date(year, time::Month::December, 31).unwrap_or(today);
        (first, last)
    };
    let last_month = month(month(today).0 - Duration::days(1));
    let next_month = month(month(today).1 + Duration::days(1));
    let week = (monday, monday + Duration::days(6));
    let shifted = |days: i64| (week.0 + Duration::days(days), week.1 + Duration::days(days));
    let day = |days: i64| (today + Duration::days(days), today + Duration::days(days));
    let known: [(&[&str], (Date, Date)); 12] = [
        (&["übermorgen", "day after tomorrow"], day(2)),
        (&["vorgestern", "day before yesterday"], day(-2)),
        (&["heute", "today"], day(0)),
        (&["morgen", "tomorrow"], day(1)),
        (&["gestern", "yesterday"], day(-1)),
        (&["diese woche", "dieser woche", "this week"], week),
        (&["letzte woche", "letzter woche", "last week"], shifted(-7)),
        (
            &["nächste woche", "nächster woche", "next week"],
            shifted(7),
        ),
        (
            &["diesen monat", "diesem monat", "this month"],
            month(today),
        ),
        (
            &["letzten monat", "letztem monat", "last month"],
            last_month,
        ),
        (
            &["nächsten monat", "nächstem monat", "next month"],
            next_month,
        ),
        (
            &["dieses jahr", "diesem jahr", "this year"],
            year(today.year()),
        ),
    ];
    for (names, days) in known {
        for name in names {
            let padded = format!(" {text} ");
            if let Some((before, after)) = padded.split_once(&format!(" {name} ")) {
                let before = [" in", " im", " von", " vom", " aus", " from", " for"]
                    .iter()
                    .find_map(|word| before.strip_suffix(word))
                    .unwrap_or(before);
                return (Some(days), format!("{} {}", before.trim(), after.trim()));
            }
        }
    }
    (None, text.to_owned())
}

/// The arguments of the question, or `None` for anything these words do not cover fully. A
/// word not understood leaves the question to the model instead of being passed over.
pub(super) fn recognize(text: &str) -> Option<(Value, Language)> {
    recognize_on(text, today())
}

fn recognize_on(text: &str, today: Date) -> Option<(Value, Language)> {
    if let Some((_, list, only, language)) = FIXED.iter().find(|(asked, ..)| asked.contains(&text))
    {
        let mut arguments = json!({"list": list, "language": code(*language)});
        if let Some(only) = only {
            arguments["only"] = json!(only);
        }
        return Some((arguments, *language));
    }
    // "Was müssen wir heute liefern" names no list, but only orders are delivered.
    let (days, text) = period(text, today);
    let text = match text.trim() {
        "was müssen wir liefern"
        | "was müssen wir ausliefern"
        | "was muss raus"
        | "was geht raus" => "welche offenen aufträge müssen wir liefern",
        "was kommt" | "was wird geliefert" | "was bekommen wir geliefert" => {
            "welche offenen bestellungen kommen"
        }
        "what do we have to deliver" | "what do we have to ship" | "what must we ship" => {
            "which open orders must ship"
        }
        "what arrives" | "what is arriving" => "which open purchase orders arrive",
        other => other,
    }
    .to_owned();
    let padded = format!(" {text} ");
    let (noun, list, language) = NOUNS
        .iter()
        .find(|(noun, ..)| padded.contains(&format!(" {noun} ")))?;
    let (before, after) = padded.split_once(&format!(" {noun} "))?;
    let known = exportable(list)?;
    let mut arguments = json!({"list": list, "language": code(*language)});
    let mut due = false;
    let mut plain = true;
    // What follows "von", "aus" and the like is a name.
    let trading = !matches!(*list, "customers" | "suppliers" | "partners");
    let names: &[&str] = if trading {
        &[
            "von", "bei", "für", "an", "mit", "from", "for", "of", "by", "with", "to",
        ]
    } else {
        &["aus", "in", "from", "namens", "named"]
    };
    let mut words = after.split_whitespace();
    let mut rest: Vec<&str> = Vec::new();
    while let Some(word) = words.next() {
        if names.contains(&word) {
            let name: Vec<&str> = words
                .by_ref()
                .filter(|word| {
                    !matches!(
                        *word,
                        "der"
                            | "dem"
                            | "den"
                            | "die"
                            | "the"
                            | "firma"
                            | "kunde"
                            | "kunden"
                            | "lieferant"
                            | "lieferanten"
                            | "customer"
                            | "supplier"
                    )
                })
                .collect();
            if name.is_empty() || name.len() > 4 || name.iter().any(|word| unclear(word)) {
                return None;
            }
            arguments["contains"] = json!(name.join(" "));
            plain = false;
            break;
        }
        rest.push(word);
    }
    for word in before.split_whitespace().chain(rest) {
        let word = word.trim_matches(',');
        if let Some(only) = match word {
            "offen" | "offene" | "offenen" | "open" | "outstanding" | "unbezahlt"
            | "unbezahlte" | "unbezahlten" | "unpaid" => Some("open"),
            "überfällig" | "überfällige" | "überfälligen" | "verspätet" | "verspätete"
            | "verspäteten" | "overdue" | "late" => Some("overdue"),
            _ => None,
        } {
            if !known.only.iter().any(|(name, _)| *name == only) {
                return None;
            }
            arguments["only"] = json!(only);
        } else if let Some((_, first)) = FIRST.iter().find(|(names, _)| names.contains(&word)) {
            arguments["first"] = json!(first);
            arguments["limit"] = arguments.get("limit").cloned().unwrap_or(json!(10));
        } else if let Some(limit) = number(word) {
            arguments["limit"] = json!(limit);
        } else if let Some((_, state)) = STATES.iter().find(|(stem, _)| {
            word.strip_prefix(stem)
                .is_some_and(|ending| matches!(ending, "" | "e" | "en"))
        }) {
            if arguments.get("contains").is_some() {
                return None;
            }
            arguments["contains"] = json!(state);
        } else if DUE.contains(&word) {
            due = true;
        } else if !FILLERS.contains(&word) {
            return None;
        }
    }
    if let Some((from, until)) = days {
        // Customers and articles have no day.
        if !matches!(
            *list,
            "quotations" | "orders" | "purchase_orders" | "invoices" | "supplier_invoices"
        ) {
            return None;
        }
        // An order and a quotation show only the day they are due.
        if !due && matches!(*list, "quotations" | "orders") {
            return None;
        }
        arguments["from"] = json!(from.to_string());
        arguments["until"] = json!(until.to_string());
        if due {
            arguments["by"] = json!("due");
        }
        // Asked what is to come, not what is done.
        if due && arguments.get("contains").is_none() && arguments.get("only").is_none() {
            arguments["only"] = json!("open");
        }
    } else if due {
        return None;
    }
    // "Artikel" alone is the start of a search, not a question.
    (!plain || text.trim() != *noun || *list != "articles").then_some((arguments, *language))
}

/// "motoren" as "motor", "bearings" as "bearing": the part an article name has as well.
pub(super) fn singular(words: &str) -> &str {
    ["en", "n", "e", "s"]
        .iter()
        .find_map(|ending| words.strip_suffix(ending))
        .filter(|stem| stem.chars().count() >= 4)
        .unwrap_or(words)
}

/// The ways an article name may write the words: as they are, without a plural ending and, for
/// "bücher", with the vowel of "buch".
pub(super) fn forms(words: &str) -> Vec<String> {
    let each = |change: fn(&str) -> String| {
        let changed: Vec<String> = words.split(' ').map(change).collect();
        changed.join(" ")
    };
    let mut forms = vec![words.to_owned()];
    for form in [
        each(|word| singular(word).to_owned()),
        each(|word| {
            let plain = word.replace('ä', "a").replace('ö', "o").replace('ü', "u");
            if plain == word {
                return word.to_owned();
            }
            let stem = ["ern", "er", "en", "n", "e"]
                .iter()
                .find_map(|ending| plain.strip_suffix(ending));
            stem.filter(|stem| stem.chars().count() >= 3)
                .unwrap_or(&plain)
                .to_owned()
        }),
    ] {
        if !forms.contains(&form) {
            forms.push(form);
        }
    }
    forms
}

/// A word in the place of a name that asks for more than a name.
fn unclear(word: &str) -> bool {
    word.contains("--")
        || matches!(
            word,
            "und"
                | "oder"
                | "and"
                | "or"
                | "ohne"
                | "without"
                | "nicht"
                | "not"
                | "mehr"
                | "more"
                | "über"
                | "unter"
                | "above"
                | "below"
                | "als"
                | "than"
                | "uns"
                | "us"
                | "monat"
                | "woche"
                | "jahr"
                | "month"
                | "week"
                | "year"
                | "quartal"
                | "quarter"
                | "auftrag"
                | "order"
                | "angebot"
                | "quotation"
                | "bestellung"
                | "rechnung"
                | "invoice"
        )
        || word.starts_with("so-")
        || word.starts_with("po-")
        || word.starts_with("sq-")
}

fn number(word: &str) -> Option<u64> {
    NUMBERS
        .iter()
        .find(|(names, _)| names.contains(&word))
        .map(|(_, number)| *number)
        .or_else(|| word.parse().ok())
        .filter(|number| (1..=50).contains(number))
}

fn code(language: Language) -> &'static str {
    match language {
        Language::German => "de",
        Language::English => "en",
    }
}

/// The number, the sum and, when not everything is shown, how much is.
pub(super) fn text(table: &Table, english: bool) -> String {
    let arguments = &table.query.arguments;
    let given = |name: &str| arguments.get(name).and_then(Value::as_str);
    let name = given("list").and_then(exportable).map_or("", |known| {
        if english { known.english } else { known.german }
    });
    let state = match (given("only"), english) {
        (Some("overdue"), true) => "overdue ",
        (Some("overdue"), false) => "überfällige ",
        (Some(_), true) => "open ",
        (Some(_), false) => "offene ",
        _ => "",
    };
    let of = given("contains").map_or(String::new(), |words| {
        if english {
            format!(" with “{words}”")
        } else {
            format!(" zu „{words}“")
        }
    });
    let days = match (given("from"), given("until")) {
        (Some(from), Some(until)) => {
            let day = |day: &str| {
                if english {
                    day.to_owned()
                } else {
                    super::process::de_date(day)
                }
            };
            let days = if from == until {
                day(from)
            } else {
                format!("{} – {}", day(from), day(until))
            };
            format!(" ({days})")
        }
        _ => String::new(),
    };
    if table.total == 0 {
        return if english {
            format!("No {state}{}{of} found{days}.", name.to_lowercase())
        } else {
            format!("Keine {}{name}{of} gefunden{days}.", state)
        };
    }
    let mut start = state.chars();
    let state: String = start
        .next()
        .into_iter()
        .flat_map(char::to_uppercase)
        .chain(start)
        .collect();
    let mut text = format!("{state}{name}{of}{days}: {}.", table.total);
    // What is still to pay of open ones, else the first sum.
    let sum = if given("only").is_some() {
        table.sums.last()
    } else {
        table.sums.first()
    };
    // Unit prices add up to nothing.
    if let Some(sum) = sum.filter(|_| given("list") != Some("articles") && table.total > 1) {
        let language = if english {
            Language::English
        } else {
            Language::German
        };
        text.push_str(&format!(
            " {}: {}.",
            sum.label,
            amount::of_value(&sum.sum, language)
        ));
    }
    let shown = table.rows.len();
    if (shown as u64) < table.total {
        let first = match (given("first"), english) {
            (Some("largest"), true) => "largest",
            (Some("largest"), false) => "größten",
            (Some("smallest"), true) => "smallest",
            (Some("smallest"), false) => "kleinsten",
            (Some("newest"), true) => "newest",
            (Some("newest"), false) => "neuesten",
            (Some("oldest"), true) => "oldest",
            (Some("oldest"), false) => "ältesten",
            (_, true) => "first",
            (_, false) => "ersten",
        };
        text.push_str(&if english {
            format!(" The {shown} {first} are in the table.")
        } else {
            format!(" Die {shown} {first} stehen in der Tabelle.")
        });
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(question: &str) -> Option<Value> {
        let day = Date::from_calendar_date(2026, time::Month::December, 22).unwrap();
        let text = question.to_lowercase();
        recognize_on(text.trim_end_matches(['?', '!', '.']), day).map(|(mut arguments, _)| {
            arguments.as_object_mut().unwrap().remove("language");
            arguments
        })
    }

    #[test]
    fn everyday_questions_name_their_list() {
        for (question, arguments) in [
            ("Wie viele Kunden?", json!({"list": "customers"})),
            (
                "Wie viele Lieferanten haben wir?",
                json!({"list": "suppliers"}),
            ),
            (
                "Welche Kunden haben wir in Stuttgart?",
                json!({"list": "customers", "contains": "stuttgart"}),
            ),
            (
                "Kunden aus Stuttgart",
                json!({"list": "customers", "contains": "stuttgart"}),
            ),
            (
                "Wie viele Artikel haben wir im System?",
                json!({"list": "articles"}),
            ),
            (
                "Welche Artikel sind gesperrt?",
                json!({"list": "articles", "contains": "gesperrt"}),
            ),
            (
                "Welche Aufträge sind offen?",
                json!({"list": "orders", "only": "open"}),
            ),
            (
                "Aufträge von Müller GmbH",
                json!({"list": "orders", "contains": "müller gmbh"}),
            ),
            ("offene Aufträge vom Kunden Müller", json!(null)),
            (
                "Offene Bestellungen bei Nordstahl",
                json!({"list": "purchase_orders", "only": "open", "contains": "nordstahl"}),
            ),
            (
                "Die letzten 5 Aufträge",
                json!({"list": "orders", "first": "newest", "limit": 5}),
            ),
            (
                "Zeig mir die drei größten Angebote",
                json!({"list": "quotations", "first": "largest", "limit": 3}),
            ),
            ("Welche Angebote wurden abgelehnt?", json!(null)),
            (
                "Abgelehnte Angebote",
                json!({"list": "quotations", "contains": "abgelehnt"}),
            ),
            (
                "Rechnungen letzten Monat",
                json!({"list": "invoices", "from": "2026-11-01", "until": "2026-11-30"}),
            ),
            (
                "Welche Rechnungen sind diese Woche fällig?",
                json!({"list": "invoices", "only": "open", "by": "due", "from": "2026-12-21", "until": "2026-12-27"}),
            ),
            (
                "Was müssen wir heute liefern?",
                json!({"list": "orders", "only": "open", "by": "due", "from": "2026-12-22", "until": "2026-12-22"}),
            ),
            (
                "Was kommt morgen?",
                json!({"list": "purchase_orders", "only": "open", "by": "due", "from": "2026-12-23", "until": "2026-12-23"}),
            ),
            (
                "Welche Angebote laufen nächste Woche ab?",
                json!({"list": "quotations", "only": "open", "by": "due", "from": "2026-12-28", "until": "2027-01-03"}),
            ),
            (
                "Wer schuldet uns noch Geld?",
                json!({"list": "invoices", "only": "open"}),
            ),
            (
                "Was müssen wir noch bezahlen?",
                json!({"list": "supplier_invoices", "only": "open"}),
            ),
            (
                "Wie hoch ist unser Auftragsbestand?",
                json!({"list": "orders", "only": "open"}),
            ),
            (
                "How many customers do we have?",
                json!({"list": "customers"}),
            ),
            (
                "Show me the latest 3 invoices",
                json!({"list": "invoices", "first": "newest", "limit": 3}),
            ),
            (
                "Open purchase orders from Nordstahl",
                json!({"list": "purchase_orders", "only": "open", "contains": "nordstahl"}),
            ),
            // What these words do not cover stays with the model.
            ("Aufträge über 10000 Euro", json!(null)),
            ("Rechnungen zu Auftrag SO-00000001", json!(null)),
            ("Aufträge von diesem Quartal", json!(null)),
            ("Storniere alle Aufträge", json!(null)),
            ("Überfällige Aufträge", json!(null)),
            ("Artikel", json!(null)),
            ("Kunden mit überfälligen Rechnungen", json!(null)),
        ] {
            let found = asked(question).unwrap_or(Value::Null);
            assert_eq!(found, arguments, "{question}");
        }
    }

    #[test]
    fn the_answer_says_how_many_and_how_much() {
        let table = |arguments: Value, total: u64, rows: usize| {
            Table {
            kind: "list_records".into(),
            columns: Vec::new(),
            rows: vec![Map::new(); rows],
            total,
            note: None,
            sums: serde_json::from_value(json!([
                {"key": "total", "label": "Rechnungsbetrag", "sum": {"amount": "20.00", "currency": "EUR"}},
                {"key": "remaining", "label": "Offener Betrag", "sum": {"amount": "1234.50", "currency": "EUR"}}
            ]))
            .unwrap(),
            query: nabs_assistant_tools::Query {
                service: None,
                tool: TOOL.into(),
                arguments: arguments.as_object().cloned().unwrap(),
            },
        }
        };
        assert_eq!(
            text(
                &table(json!({"list": "invoices", "only": "open"}), 30, 25),
                false
            ),
            "Offene Rechnungen: 30. Offener Betrag: 1.234,50 €. Die 25 ersten stehen in der Tabelle."
        );
        assert_eq!(
            text(
                &table(json!({"list": "orders", "contains": "nord"}), 0, 0),
                false
            ),
            "Keine Aufträge zu „nord“ gefunden."
        );
    }
}
