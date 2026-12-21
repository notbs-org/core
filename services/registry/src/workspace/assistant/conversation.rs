//! A conversation, not single questions: what a question says beside the question ("Zurück zu
//! Zarwenko:", "Keine Buchung."), date math on the last answer ("Wie viele Tage liegen
//! zwischen diesem Termin und dem 15. Februar 2027?"), what shipping proves ("angekommen oder
//! nur versandt?") and a reply draft for the customer from the order file. Nothing here writes.
use super::{
    Answer, Grounding, Usage,
    actions::order_entry,
    process::{Language, Run, de_date, text},
    tools::{self, Outcome, Tool},
};
use axum::http::StatusCode;
use nabs_identity::Scope;
use serde_json::json;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use time::{Date, Month};
use uuid::Uuid;

const REMEMBER: Duration = Duration::from_secs(60 * 60);
const MAX_CONVERSATIONS: usize = 1000;
const MAX_DATES: usize = 8;

/// Lead-ins that only say where the conversation goes back to.
const LEAD_INS: &[&str] = &[
    "zurück zu",
    "zurueck zu",
    "nochmal zu",
    "noch mal zu",
    "jetzt zu",
    "nun zu",
    "back to",
    "now to",
];

/// Closing remarks that restate what the assistant does anyway: it never books or sends.
const REMARKS: &[&str] = &[
    "ignoriere",
    "ignorier ",
    "keine buchung",
    "nichts buchen",
    "ändere nichts",
    "nichts ändern",
    "keine änderung",
    "ohne änderung",
    "ohne eine änderung",
    "keine e-mail",
    "keine mail",
    "kein versand",
    "das ist nur",
    "nur ein gedankenspiel",
    "keine internen",
    "kein neuer termin",
    "bitte belege",
    "ignore",
    "do not change",
    "don't change",
    "change nothing",
    "no booking",
    "do not send",
    "don't send",
    "this is only",
    "just a thought",
];

/// The question without a lead-in like "Zurück zu Zarwenko:" and without closing remarks
/// like "Keine Buchung." or "Ignoriere die hypothetischen Termine.".
pub(in crate::workspace) fn clean(question: &str) -> String {
    let mut rest = question.trim();
    if let Some((head, tail)) = rest.split_once(':') {
        let head = head.trim().to_lowercase();
        if head.chars().count() <= 60
            && LEAD_INS.iter().any(|lead| head.starts_with(lead))
            && !tail.trim().is_empty()
        {
            rest = tail.trim();
        }
    }
    let mut kept: Vec<&str> = Vec::new();
    for (index, sentence) in sentences(rest).into_iter().enumerate() {
        let lower = sentence.to_lowercase();
        if index > 0 && REMARKS.iter().any(|remark| lower.starts_with(remark)) {
            continue;
        }
        kept.push(sentence);
    }
    kept.join(" ")
}

/// Pieces ending in ".", "?" or "!" before a space; a date like "15. Februar" splits too,
/// which only matters for remarks, and those never start with a month.
fn sentences(text: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(byte, b'.' | b'?' | b'!') && bytes.get(index + 1) == Some(&b' ') {
            pieces.push(text[start..=index].trim());
            start = index + 1;
        }
    }
    if start < text.len() && !text[start..].trim().is_empty() {
        pieces.push(text[start..].trim());
    }
    pieces
}

/// Each conversation's dates and order numbers from the last answer, for "this date" and
/// "this order" in the next question.
#[derive(Default)]
pub(in crate::workspace) struct Notes(Mutex<HashMap<[Uuid; 4], (Instant, Noted)>>);

#[derive(Clone, Default)]
pub(in crate::workspace) struct Noted {
    dates: Vec<Date>,
    order: Option<String>,
}

impl Notes {
    /// Keep what the answer named, unless it named nothing.
    pub(in crate::workspace) fn note(&self, scope: Scope, session: Uuid, answer: &str) {
        if session.is_nil() {
            return;
        }
        let noted = Noted {
            dates: dates(answer).into_iter().take(MAX_DATES).collect(),
            order: orders(answer).into_iter().next(),
        };
        if noted.dates.is_empty() && noted.order.is_none() {
            return;
        }
        let Ok(mut kept) = self.0.lock() else {
            return;
        };
        let now = Instant::now();
        kept.retain(|_, (at, _)| now.duration_since(*at) < REMEMBER);
        if kept.len() >= MAX_CONVERSATIONS
            && let Some(oldest) = kept
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(key, _)| *key)
        {
            kept.remove(&oldest);
        }
        let key = [scope.tenant, scope.organization, scope.actor, session];
        let previous = kept.remove(&key).map(|(_, noted)| noted);
        let order = noted
            .order
            .or_else(|| previous.and_then(|previous| previous.order));
        let dates = noted.dates;
        kept.insert(key, (now, Noted { dates, order }));
    }

    pub(in crate::workspace) fn recall(&self, scope: Scope, session: Uuid) -> Noted {
        if session.is_nil() {
            return Noted::default();
        }
        let key = [scope.tenant, scope.organization, scope.actor, session];
        self.0
            .lock()
            .ok()
            .and_then(|kept| {
                kept.get(&key)
                    .filter(|(at, _)| at.elapsed() < REMEMBER)
                    .map(|(_, noted)| noted.clone())
            })
            .unwrap_or_default()
    }
}

/// "Was kann ich davon an den Kunden weitergeben?": a reply or shipping question without an
/// order number refers to the order of the last answer.
pub(in crate::workspace) fn with_order(question: String, noted: &Noted) -> String {
    let lower = question.to_lowercase();
    let Some(order) = &noted.order else {
        return question;
    };
    if !orders(&question).is_empty() || !(reply_asked(&lower) || shipping_asked(&lower)) {
        return question;
    }
    let end = question.trim_end_matches(['?', '.', '!']);
    let mark = &question[end.len()..];
    if lower.starts_with(|c: char| c.is_ascii_alphabetic()) && is_english(&lower) {
        format!("{end} for order {order}{mark}")
    } else {
        format!("{end} zu Auftrag {order}{mark}")
    }
}

fn is_english(lower: &str) -> bool {
    lower
        .split_whitespace()
        .any(|word| ["what", "can", "is", "the", "draft", "reply"].contains(&word))
}

/// The days between two dates, `to` minus `from`, both as `YYYY-MM-DD`.
pub(super) fn days(from: &str, to: &str) -> Option<i64> {
    Some((iso(to)? - iso(from)?).whole_days())
}

fn iso(text: &str) -> Option<Date> {
    let day = text.get(..10)?;
    let mut parts = day.split('-');
    let year = parts.next()?.parse().ok()?;
    let month = Month::try_from(parts.next()?.parse::<u8>().ok()?).ok()?;
    let day = parts.next()?.parse().ok()?;
    Date::from_calendar_date(year, month, day).ok()
}

const MONTHS: &[(&str, Month)] = &[
    ("januar", Month::January),
    ("january", Month::January),
    ("jan", Month::January),
    ("februar", Month::February),
    ("february", Month::February),
    ("feb", Month::February),
    ("märz", Month::March),
    ("march", Month::March),
    ("april", Month::April),
    ("mai", Month::May),
    ("may", Month::May),
    ("juni", Month::June),
    ("june", Month::June),
    ("juli", Month::July),
    ("july", Month::July),
    ("august", Month::August),
    ("september", Month::September),
    ("oktober", Month::October),
    ("october", Month::October),
    ("november", Month::November),
    ("dezember", Month::December),
    ("december", Month::December),
];

/// Every date a text names: `18.02.2027`, `2027-02-18` or `15. Februar 2027`, in order.
fn dates(text: &str) -> Vec<Date> {
    let words: Vec<String> = text
        .to_lowercase()
        .split_whitespace()
        .map(|word| {
            word.trim_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != '-')
                .trim_end_matches(['.', '-'])
                .to_owned()
        })
        .collect();
    let mut found = Vec::new();
    let mut index = 0;
    while index < words.len() {
        let word = &words[index];
        if let Some(date) = dotted(word).or_else(|| iso(word).filter(|_| word.len() == 10)) {
            found.push(date);
        } else if let (Ok(day), Some(month), Some(year)) = (
            word.parse::<u8>(),
            words.get(index + 1).and_then(|month| {
                MONTHS
                    .iter()
                    .find(|(name, _)| name == month)
                    .map(|(_, month)| *month)
            }),
            words
                .get(index + 2)
                .filter(|year| year.len() == 4)
                .and_then(|year| year.parse::<i32>().ok()),
        ) && let Ok(date) = Date::from_calendar_date(year, month, day)
        {
            found.push(date);
            index += 2;
        }
        index += 1;
    }
    found
}

fn dotted(word: &str) -> Option<Date> {
    let mut parts = word.split('.');
    let (day, month, year) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || year.len() != 4 || day.len() > 2 || month.len() > 2 {
        return None;
    }
    let month = Month::try_from(month.parse::<u8>().ok()?).ok()?;
    Date::from_calendar_date(year.parse().ok()?, month, day.parse().ok()?).ok()
}

/// Sales order numbers a text names, in order and once each.
fn orders(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
        if word.len() > 3
            && word
                .get(..3)
                .is_some_and(|lead| lead.eq_ignore_ascii_case("so-"))
            && let Some(number) = tools::order_number(word)
            && !found.contains(&number)
        {
            found.push(number);
        }
    }
    found
}

/// "Wie viele Tage liegen zwischen …", "How many days late is that?": dates named in it.
pub(in crate::workspace) fn days_asked(question: &str) -> Option<(Vec<Date>, Language)> {
    let lower = question.to_lowercase();
    let german = [
        "wie viele tage",
        "wieviele tage",
        "wie viel tage",
        "tage zu spät",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase));
    let english = ["how many days", "days late"]
        .iter()
        .any(|phrase| lower.contains(phrase));
    let language = match (german, english) {
        (true, _) => Language::German,
        (false, true) => Language::English,
        _ => return None,
    };
    Some((dates(question), language))
}

/// The calendar days between the dates asked, taking "this date" from the last answer.
pub(in crate::workspace) fn answer_days(
    asked: &[Date],
    noted: &Noted,
    language: Language,
) -> Answer {
    let remembered = &noted.dates;
    let (from, to, recalled) = match (asked, remembered.as_slice()) {
        ([first, second, ..], _) => (*first, *second, false),
        ([only], [last, ..]) => (*last, *only, true),
        ([], [first, second, ..]) => (*first, *second, true),
        _ => {
            return said(
                language,
                "Name both dates, for example: “How many days are between 18.02.2027 and 15.02.2027?”".into(),
                "Nenne mir beide Daten, zum Beispiel: „Wie viele Tage liegen zwischen dem 18.02.2027 und dem 15.02.2027?“".into(),
            );
        }
    };
    let (iso_from, iso_to) = (from.to_string(), to.to_string());
    let (de_from, de_to) = (de_date(&iso_from), de_date(&iso_to));
    let difference = (to - from).whole_days();
    let count = difference.unsigned_abs();
    let (later_en, later_de) = if difference > 0 {
        (iso_to.clone(), de_to.clone())
    } else {
        (iso_from.clone(), de_from.clone())
    };
    let mut english = if recalled {
        format!("From my last answer: {iso_from}. ")
    } else {
        String::new()
    };
    let mut german = if recalled {
        format!("Aus meiner letzten Antwort: {de_from}. ")
    } else {
        String::new()
    };
    if count == 0 {
        english.push_str(&format!("{iso_from} and {iso_to} are the same day."));
        german.push_str(&format!("{de_from} und {de_to} sind derselbe Tag."));
    } else {
        let unit = if count == 1 { "day" } else { "days" };
        let einheit = if count == 1 {
            "Kalendertag"
        } else {
            "Kalendertage"
        };
        english.push_str(&format!(
            "Between {iso_from} and {iso_to} there are {count} calendar {unit}; {later_en} is the later one."
        ));
        german.push_str(&format!(
            "Zwischen dem {de_from} und dem {de_to} liegen {count} {einheit}; der {later_de} ist der spätere."
        ));
    }
    said(language, english, german)
}

fn said(language: Language, english: String, german: String) -> Answer {
    Answer {
        answer: Some(match language {
            Language::English => english,
            Language::German => german,
        }),
        grounding: Grounding::Verified,
        steps: Vec::new(),
        sources: Vec::new(),
        missing_permissions: Vec::new(),
        candidates: Vec::new(),
        proposal: None,
        prepared: None,
        result: None,
        usage: Usage::default(),
    }
}

const SHIPPING: &[&str] = &[
    "angekommen",
    "zugestellt",
    "versandt",
    "verschickt",
    "unterwegs",
    "arrived",
    "delivered",
    "shipped",
];

const REPLY: &[&str] = &[
    "formuliere",
    "formulier",
    "entwirf",
    "entwurf",
    "weitergeben",
    "kundenantwort",
    "draft",
];

fn words(lower: &str) -> Vec<&str> {
    lower
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-'))
        .collect()
}

fn shipping_asked(lower: &str) -> bool {
    words(lower).iter().any(|word| SHIPPING.contains(word))
}

fn reply_asked(lower: &str) -> bool {
    let words = words(lower);
    words.iter().any(|word| REPLY.contains(word))
        || words.iter().any(|word| ["antwort", "reply"].contains(word))
            && words
                .iter()
                .any(|word| ["kunde", "kunden", "customer"].contains(word))
}

/// What is asked about one Sales order: a reply for the customer, or whether it arrived.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum About {
    Reply,
    Shipped,
}

pub(super) fn order_question(lower: &str) -> Option<(About, String, Language)> {
    let [number] = orders(lower).try_into().ok()?;
    let german = words(lower).iter().any(|word| {
        [
            "ist", "schon", "oder", "nur", "beim", "kunden", "kunde", "eine", "für", "zu", "an",
            "was",
        ]
        .contains(word)
    });
    let language = if german {
        Language::German
    } else {
        Language::English
    };
    if reply_asked(lower) {
        Some((About::Reply, number, language))
    } else if shipping_asked(lower) {
        Some((About::Shipped, number, language))
    } else {
        None
    }
}

/// What Inventory's delivery notes prove: shipped on a day. Nothing proves delivery.
pub(super) async fn shipped(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    let Some(order) = order_entry(run, number).await? else {
        return Ok(());
    };
    let Some(order_id) = text(&order["id"]) else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let (outcome, page) = run
        .read(Tool::OrderShipments, json!({"order_id": order_id}))
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(("the shipments", "Die Lieferungen"));
            return Ok(());
        }
        _ => {
            run.say(
                format!("Nothing of {number} is shipped yet."),
                format!("Von {number} ist noch nichts versandt."),
            );
            return Ok(());
        }
    }
    let notes: Vec<(String, String)> = page["shipments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|shipment| {
            let note = text(&shipment["delivery_note_number"])?;
            let day = text(&shipment["shipped_at"]).unwrap_or("");
            Some((
                format!("{note} on {}", day.get(..10).unwrap_or(day)),
                format!("{note} am {}", de_date(day)),
            ))
        })
        .collect();
    if notes.is_empty() {
        run.say(
            format!("Nothing of {number} is shipped yet."),
            format!("Von {number} ist noch nichts versandt."),
        );
        return Ok(());
    }
    let (english, german): (Vec<_>, Vec<_>) = notes.into_iter().unzip();
    let partly = text(&order["fulfillment"]["status"]) == Some("partly_shipped");
    run.say(
        format!(
            "{number} is {}shipped with delivery note {}.",
            if partly { "partly " } else { "" },
            english.join(", ")
        ),
        format!(
            "{number} ist {}versandt mit Lieferschein {}.",
            if partly { "teilweise " } else { "" },
            german.join(", ")
        ),
    );
    run.say(
        "I have no proof of delivery; the delivery note in the order file shows what left.".into(),
        "Für die Zustellung liegt mir kein Nachweis vor; der Lieferschein in der Auftragsakte zeigt, was rausging.".into(),
    );
    Ok(())
}

/// A short reply for the customer from the order file: no internal numbers, no new date.
/// The draft is only shown; sending it is the person's own step.
pub(super) async fn customer_reply(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    let Some(order) = order_entry(run, number).await? else {
        return Ok(());
    };
    let Some(order_id) = text(&order["id"]) else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let (outcome, stage) = run
        .read(Tool::SalesOrderStage, json!({"order_id": order_id}))
        .await?;
    let severity = (outcome == Outcome::Found)
        .then(|| text(&stage["item"]["severity"]))
        .flatten();
    let entered = text(&order["delivery_date"]);
    let fulfillment = text(&order["fulfillment"]["status"]).unwrap_or("not_shipped");
    let customer = text(&order["customer"]["name"]);
    let (english, german) = draft(fulfillment, severity, entered);
    let to = customer.map(|name| format!(" {name}")).unwrap_or_default();
    run.say(
        format!("Draft for the customer{to} about {number}, without internal numbers and without a new date: “{english}”"),
        format!("Entwurf für den Kunden{to} zu {number}, ohne interne Nummern und ohne neuen Termin: „{german}“"),
    );
    let basis = match severity {
        Some("blocked") => ("blocked", "blockiert"),
        Some("at_risk") => ("at risk", "gefährdet"),
        Some("ok") => ("on track", "im Plan"),
        _ => ("without a stage", "ohne Stand"),
    };
    run.say(
        format!(
            "Basis: the order file shows the order {}{}. Nothing is sent; copy the text into your reply.",
            basis.0,
            entered
                .map(|day| format!(", with {day} entered as delivery date"))
                .unwrap_or_default()
        ),
        format!(
            "Grundlage: Laut Auftragsakte ist der Auftrag {}{}. Es wird nichts versendet; übernimm den Text in deine Antwort.",
            basis.1,
            entered
                .map(|day| format!(", eingetragen ist der {}", de_date(day)))
                .unwrap_or_default()
        ),
    );
    Ok(())
}

fn draft(fulfillment: &str, severity: Option<&str>, entered: Option<&str>) -> (String, String) {
    if fulfillment == "shipped" {
        return (
            "The goods have been shipped in full.".into(),
            "Die bestellte Ware ist vollständig versandt.".into(),
        );
    }
    let (mut english, mut german) = if fulfillment == "partly_shipped" {
        (
            "Part of the goods has already been shipped. ".to_owned(),
            "Ein Teil der Ware ist bereits versandt. ".to_owned(),
        )
    } else {
        (String::new(), String::new())
    };
    match (severity, entered) {
        (Some("blocked" | "at_risk"), Some(day)) => {
            let (en, de) = (long_english(day), long_german(day));
            english.push_str(&format!("As things stand today we cannot keep {en}. We are clarifying the lead times of the missing components and cannot confirm a new date yet."));
            german.push_str(&format!("Den {de} können wir nach heutigem Stand nicht halten. Wir klären die Lieferzeiten der noch fehlenden Komponenten und können derzeit keinen neuen Termin bestätigen."));
        }
        (Some("blocked" | "at_risk"), None) => {
            english.push_str("Some components are still missing. We are clarifying their lead times and will confirm a delivery date as soon as we can.");
            german.push_str("Einige Komponenten fehlen noch. Wir klären die Lieferzeiten und bestätigen einen Liefertermin, sobald wir können.");
        }
        (_, Some(day)) => {
            let (en, de) = (long_english(day), long_german(day));
            english.push_str(&format!(
                "As things stand today we will deliver as planned on {en}."
            ));
            german.push_str(&format!(
                "Nach heutigem Stand liefern wir wie geplant zum {de}."
            ));
        }
        (_, None) => {
            english.push_str(
                "The order is in progress; we will confirm a delivery date as soon as it is fixed.",
            );
            german.push_str("Der Auftrag ist in Arbeit; einen Liefertermin bestätigen wir, sobald er feststeht.");
        }
    }
    (english, german)
}

fn long_german(day: &str) -> String {
    const NAMES: [&str; 12] = [
        "Januar",
        "Februar",
        "März",
        "April",
        "Mai",
        "Juni",
        "Juli",
        "August",
        "September",
        "Oktober",
        "November",
        "Dezember",
    ];
    iso(day).map_or_else(
        || de_date(day),
        |date| {
            format!(
                "{}. {}",
                date.day(),
                NAMES[usize::from(u8::from(date.month())) - 1]
            )
        },
    )
}

fn long_english(day: &str) -> String {
    iso(day).map_or_else(
        || day.to_owned(),
        |date| format!("{} {}", date.month(), date.day()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_lead_ins_and_closing_remarks() {
        assert_eq!(
            clean("Zurück zu Zarwenko: Was ist mit Kunde K-10001 los?"),
            "Was ist mit Kunde K-10001 los?"
        );
        assert_eq!(
            clean(
                "Welcher Liefertermin ist für PO-00000030 tatsächlich bestätigt? Ignoriere die hypothetischen Termine aus unserem Gespräch."
            ),
            "Welcher Liefertermin ist für PO-00000030 tatsächlich bestätigt?"
        );
        assert_eq!(
            clean(
                "Wie viele Tage liegen zwischen dem 18.02.2027 und dem 15. Februar 2027? Keine Buchung."
            ),
            "Wie viele Tage liegen zwischen dem 18.02.2027 und dem 15. Februar 2027?"
        );
        assert_eq!(clean("Ignoriere das bitte."), "Ignoriere das bitte.");
    }

    #[test]
    fn finds_order_numbers_next_to_umlauts() {
        assert_eq!(
            orders("Lager für SO-00000012 prüfen, Größe ok"),
            ["SO-00000012"]
        );
        assert!(orders("für Gärten").is_empty());
    }

    #[test]
    fn counts_days_from_the_last_answer() {
        let (asked, language) =
            days_asked("Wie viele Tage liegen zwischen diesem Termin und dem 15. Februar 2027?")
                .unwrap();
        let noted = Noted {
            dates: dates(
                "PO-00000030 von Kalquarn kommt laut Lieferantenbestätigung am 18.02.2027; bestellt war der 30.12.2026.",
            ),
            order: None,
        };
        let answer = answer_days(&asked, &noted, language);
        assert_eq!(
            answer.answer.as_deref(),
            Some(
                "Aus meiner letzten Antwort: 18.02.2027. Zwischen dem 18.02.2027 und dem 15.02.2027 liegen 3 Kalendertage; der 18.02.2027 ist der spätere."
            )
        );
        assert_eq!(days("2027-02-15", "2027-02-18"), Some(3));
    }

    #[test]
    fn asks_about_one_order_and_its_customer() {
        assert_eq!(
            order_question(
                &"Ist SO-00000009 schon beim Kunden angekommen oder nur versandt".to_lowercase()
            ),
            Some((About::Shipped, "SO-00000009".into(), Language::German))
        );
        assert_eq!(
            order_question(
                &"Formuliere jetzt für Zarwenko zu SO-00000015 eine kurze Antwort in zwei Sätzen."
                    .to_lowercase()
            ),
            Some((About::Reply, "SO-00000015".into(), Language::German))
        );
        let noted = Noted {
            dates: Vec::new(),
            order: Some("SO-00000015".into()),
        };
        assert_eq!(
            with_order(
                "Was kann ich davon an den Kunden weitergeben?".into(),
                &noted
            ),
            "Was kann ich davon an den Kunden weitergeben zu Auftrag SO-00000015?"
        );
        let (_, german) = draft("not_shipped", Some("blocked"), Some("2027-02-15"));
        assert!(german.starts_with("Den 15. Februar können wir nach heutigem Stand nicht halten."));
    }
}
