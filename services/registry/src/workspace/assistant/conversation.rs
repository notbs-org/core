//! A conversation, not single questions: what a question says beside the question ("Zurück zu
//! Zarwenko:", "Keine Buchung."), date math on the last answer ("Wie viele Tage liegen
//! zwischen diesem Termin und dem 15. Februar 2027?"), what shipping proves ("angekommen oder
//! nur versandt?") and a reply draft for the customer from the order file. Nothing here writes.
use super::{
    Answer, Grounding, Usage,
    actions::order_entry,
    process::{Language, Run, de_date, part, quantity, text},
    tools::{self, Outcome, Tool},
};
use axum::http::StatusCode;
use nabs_assistant_tools::{Column, ColumnType, Spec, Table};
use nabs_identity::Scope;
use nabs_model_adapter::v1::ToolCall;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use time::{Date, Month};
use uuid::Uuid;

const REMEMBER: Duration = Duration::from_secs(60 * 60);
const MAX_CONVERSATIONS: usize = 1000;
const MAX_DATES: usize = 8;
/// The turns a model gets to read, and how much of each question and answer.
const MAX_TURNS: usize = 8;
const MAX_TURN_CHARS: usize = 1500;
/// So many of the last turns keep what was looked up for them.
const TURNS_WITH_READS: usize = 3;
const MAX_READ_BYTES: usize = 8 * 1024;
/// Orders an answer named without saying which one is meant.
const MAX_OPEN_ORDERS: usize = 5;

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

/// "Bitte nur prüfen.", "Ohne Buchung.", "nur hier im Chat": only these words, so nothing that
/// asks for something is taken for a remark.
fn only_a_remark(text: &str) -> bool {
    const LIMITS: &[&str] = &[
        "nur", "ohne", "nichts", "keine", "kein", "only", "just", "without", "no", "nothing",
        "don't",
    ];
    const WORDS: &[&str] = &[
        "bitte",
        "prüfen",
        "prüfe",
        "prüfung",
        "lesen",
        "lesend",
        "ansehen",
        "anschauen",
        "schauen",
        "auskunft",
        "info",
        "information",
        "antworten",
        "antwort",
        "buchung",
        "buchungen",
        "buchen",
        "ändern",
        "änderung",
        "änderungen",
        "anlegen",
        "auslösen",
        "speichern",
        "senden",
        "und",
        "oder",
        "eine",
        "etwas",
        "hier",
        "im",
        "in",
        "den",
        "chat",
        "erstmal",
        "danke",
        "please",
        "check",
        "checking",
        "look",
        "looking",
        "read",
        "reading",
        "answer",
        "answering",
        "booking",
        "bookings",
        "book",
        "change",
        "changes",
        "changing",
        "anything",
        "save",
        "send",
        "here",
        "the",
        "a",
        "and",
        "or",
        "thanks",
    ];
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|word| !word.is_empty())
        .collect();
    // "Nur" or "Ohne" alone says nothing yet.
    words.len() > 1
        && words.iter().any(|word| LIMITS.contains(word))
        && words
            .iter()
            .all(|word| LIMITS.contains(word) || WORDS.contains(word))
}

/// The sentence without such a remark before a colon or comma or after the last comma or dash.
fn without_remark(sentence: &str) -> &str {
    let mut rest = sentence;
    for mark in [": ", ", ", " – ", " - "] {
        if let Some((head, tail)) = rest.split_once(mark)
            && only_a_remark(head)
        {
            rest = tail.trim();
        }
        if let Some((head, tail)) = rest.rsplit_once(mark)
            && only_a_remark(tail)
        {
            rest = head.trim();
        }
    }
    // "(nur prüfen)", not "(AO-00000001)".
    if let Some((head, tail)) = rest.rsplit_once(" (")
        && only_a_remark(tail)
    {
        rest = head.trim();
    }
    rest
}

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
        if only_a_remark(sentence)
            || index > 0 && REMARKS.iter().any(|remark| lower.starts_with(remark))
        {
            continue;
        }
        kept.push(without_remark(sentence));
    }
    if kept.is_empty() {
        kept.push(rest);
    }
    let kept = kept.join(" ");
    about_record(&kept).unwrap_or(kept)
}

/// Questions the Workspace offers on a record's page, with `{}` for the record it adds behind
/// them: "Wie viel ist auf Lager? (NM-1000)".
const ON_PAGE: &[(&str, &str)] = &[
    ("wie viel ist auf lager", "Bestand von {}"),
    ("how many are in stock", "Stock of {}"),
    (
        "wer liefert diesen artikel",
        "Was kostet {} bei welchem Lieferanten",
    ),
    ("who supplies this article", "Which supplier sells {}"),
    (
        "welche offenen aufträge brauchen ihn",
        "Offene Aufträge mit {}",
    ),
    ("which open orders need it", "Open orders with {}"),
    ("welche aufträge sind offen", "Offene Aufträge von {}"),
    ("which orders are open", "Open orders of {}"),
    (
        "welche rechnungen sind überfällig",
        "Überfällige Rechnungen von {}",
    ),
    ("which invoices are overdue", "Overdue invoices of {}"),
    ("ist die rechnung bezahlt", "Rechnungen mit {}"),
    ("is this invoice paid", "Invoices with {}"),
    ("was ist mit diesem partner los", "Was ist mit {} los"),
    (
        "what is going on with this partner",
        "What is going on with {}",
    ),
];

/// Such a question as one about its record, so the page and the typed number read the same.
fn about_record(question: &str) -> Option<String> {
    let (asked, record) = question.strip_suffix(')')?.rsplit_once('(')?;
    let asked = asked.trim().trim_end_matches('?').trim().to_lowercase();
    let known = ON_PAGE.iter().find(|(page, _)| *page == asked)?;
    Some(known.1.replace("{}", record.trim()))
}

/// Pieces ending in ".", "?" or "!" before a space; a date like "15. Februar" splits too,
/// which only matters for remarks, and those never start with a month.
fn sentences(text: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        // "(AO-00000001) Bitte nur prüfen.": the record a page adds stands on its own.
        let record = *byte == b')' && text[start..].trim_start().starts_with('(');
        if (matches!(byte, b'.' | b'?' | b'!') || record) && bytes.get(index + 1) == Some(&b' ') {
            pieces.push(text[start..=index].trim());
            start = index + 1;
        }
    }
    if start < text.len() && !text[start..].trim().is_empty() {
        pieces.push(text[start..].trim());
    }
    pieces
}

/// Each conversation's last turns, and the dates and orders the last answer named, for "this
/// date" and "this order" in the next question.
#[derive(Default)]
pub(in crate::workspace) struct Notes(Mutex<HashMap<[Uuid; 4], (Instant, Noted)>>);

#[derive(Clone, Default)]
pub(in crate::workspace) struct Noted {
    dates: Vec<Date>,
    order: Option<String>,
    /// The assembly order last named, by its number.
    assembly: Option<String>,
    /// The last answer named these and nothing settled which one is meant.
    open_orders: Vec<String>,
    /// The purchase orders named last, for "die Bestellung".
    purchases: Vec<String>,
    /// Oldest first.
    turns: Vec<Turn>,
}

/// One earlier question and what was answered; empty if there was no answer.
#[derive(Clone, Default, Serialize)]
pub(in crate::workspace) struct Turn {
    pub(super) question: String,
    pub(super) answer: String,
    /// What was looked up for the answer; only of the last turns.
    #[serde(skip)]
    pub(super) read: Arc<[Read]>,
    /// The change prepared then.
    #[serde(skip)]
    pub(super) proposal: Option<Uuid>,
    /// What the person did with it since.
    #[serde(skip)]
    pub(super) became: Option<Value>,
}

/// One call of the model and what it was told.
pub(in crate::workspace) struct Read {
    pub(super) call: ToolCall,
    pub(super) told: Value,
}

impl Read {
    /// Shortened to what a conversation keeps.
    fn short(self) -> Option<Self> {
        let fits = |told: &Value| told.to_string().len() <= MAX_READ_BYTES;
        let told = [usize::MAX, 6, 3, 1]
            .into_iter()
            .map(|items| super::tools::narrow(&self.told, items).0)
            .find(fits)?;
        Some(Self { told, ..self })
    }

    pub(super) fn keep(reads: Vec<Self>) -> Arc<[Self]> {
        reads.into_iter().filter_map(Self::short).collect()
    }
}

impl Noted {
    fn follow(&mut self, question: &str, answer: &str) {
        let short = |text: &str| text.chars().take(MAX_TURN_CHARS).collect();
        self.turns.push(Turn {
            question: short(question),
            answer: short(answer),
            ..Turn::default()
        });
        if self.turns.len() > MAX_TURNS {
            self.turns.remove(0);
        }
        let dates = dates(answer);
        if !dates.is_empty() || !answer.is_empty() {
            self.dates = dates.into_iter().take(MAX_DATES).collect();
        }
        // One a question names, or the only one of the answer.
        let assemblies = |text: &str| {
            let mut found: Vec<String> = text
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                .filter(|word| {
                    word.get(..3)
                        .is_some_and(|lead| lead.eq_ignore_ascii_case("ao-"))
                })
                .filter_map(super::actions::assembly_number)
                .collect();
            found.sort_unstable();
            found.dedup();
            found
        };
        for text in [answer, question] {
            if let [only] = &assemblies(text)[..] {
                self.assembly = Some(only.clone());
            }
        }
        let mut purchases = purchase_orders(question);
        if purchases.is_empty() {
            purchases = purchase_orders(answer);
        }
        // Another customer order brings its own purchase orders, or none.
        if !purchases.is_empty() || !orders(question).is_empty() {
            purchases.truncate(MAX_OPEN_ORDERS);
            self.purchases = purchases;
        }
        let mut answered = orders(answer);
        answered.sort_unstable();
        answered.dedup();
        if let Some(asked) = orders(question).into_iter().next() {
            self.order = Some(asked);
            self.open_orders.clear();
        } else if let [only] = &answered[..] {
            self.order = Some(only.clone());
            self.open_orders.clear();
        } else if !answered.is_empty()
            && !self
                .order
                .as_ref()
                .is_some_and(|order| answered.contains(order))
        {
            // Several orders and none of them was the subject: do not pick one.
            self.order = None;
            answered.truncate(MAX_OPEN_ORDERS);
            self.open_orders = answered;
        }
    }

    /// What became of the changes prepared in this conversation, as `report` knows it.
    pub(in crate::workspace) fn learn(&mut self, report: impl Fn(Uuid) -> Option<Value>) {
        for turn in &mut self.turns {
            turn.became = turn.proposal.and_then(&report);
        }
    }

    pub(in crate::workspace) fn turns(&self) -> &[Turn] {
        &self.turns
    }
}

impl Notes {
    /// Keep the turn and what it named. The answer may be missing: a question about an order
    /// stays about it.
    pub(in crate::workspace) fn note(
        &self,
        scope: Scope,
        session: Uuid,
        question: &str,
        answer: &str,
        (read, proposal): (Arc<[Read]>, Option<Uuid>),
    ) {
        if session.is_nil() {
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
        let mut noted = kept
            .remove(&key)
            .map(|(_, noted)| noted)
            .unwrap_or_default();
        noted.follow(question, answer);
        if let Some(turn) = noted
            .turns
            .last_mut()
            .filter(|turn| !turn.answer.is_empty())
        {
            turn.read = read;
            turn.proposal = proposal;
        }
        let old = noted.turns.len().saturating_sub(TURNS_WITH_READS);
        for turn in &mut noted.turns[..old] {
            turn.read = Arc::default();
        }
        kept.insert(key, (now, noted));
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

/// The question with what it leaves to the conversation: the packages, customer or supplier
/// invoice asked about before, and the order or assembly order of the last answer.
/// "Was kann ich davon an den Kunden weitergeben?": a reply or shipping question without an
/// order number refers to the order of the last answer.
pub(in crate::workspace) fn with_order(question: String, noted: &Noted) -> String {
    if let Some(complete) = super::packages::corrected(&question, &noted.turns)
        .or_else(|| super::latest::follow_up(&question, &noted.turns))
        .or_else(|| super::difference::follow_up(&question, &noted.turns))
    {
        return complete;
    }
    let lower = question.to_lowercase();
    if let Some(assembly) = noted.assembly.as_ref().filter(|_| needs_assembly(&lower)) {
        return format!("{question} ({assembly})");
    }
    if let ([number], Some(end)) = (&noted.purchases[..], the_purchase_order(&lower))
        && let Some((asked, rest)) = question.split_at_checked(end)
    {
        return format!("{asked} {number}{rest}");
    }
    let Some(order) = noted.order.as_ref().filter(|_| needs_order(&lower)) else {
        return question;
    };
    let end = question.trim_end_matches(['?', '.', '!']);
    let mark = &question[end.len()..];
    if lower.starts_with(|c: char| c.is_ascii_alphabetic()) && is_english(&lower) {
        format!("{end} for order {order}{mark}")
    } else {
        format!("{end} zu Auftrag {order}{mark}")
    }
}

fn purchase_orders(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        if let Some(number) = super::process::purchase_order_number(word)
            && !found.contains(&number)
        {
            found.push(number);
        }
    }
    found
}

/// Where "die Bestellung" ends in a question that does not say which one.
fn the_purchase_order(lower: &str) -> Option<usize> {
    const NAMED: &[&str] = &[
        "die bestellung",
        "der bestellung",
        "diese bestellung",
        "dieser bestellung",
        "the purchase order",
        "this purchase order",
        "that purchase order",
    ];
    // "die Bestellung bei Quirtarn" says it itself.
    const SAID: &[&str] = &[
        "bei", "beim", "von", "vom", "für", "zu", "zum", "mit", "des", "nr", "nummer", "for",
        "from", "to", "with", "number", "of",
    ];
    if needs_order(lower)
        || ["so-", "po-", "ao-"]
            .iter()
            .any(|start| lower.contains(start))
    {
        return None;
    }
    NAMED.iter().find_map(|name| {
        let end = lower.find(name)? + name.len();
        let rest = &lower[end..];
        let next = words(rest).first().copied().unwrap_or_default();
        (!rest.starts_with(char::is_alphanumeric) && !SAID.contains(&next)).then_some(end)
    })
}

/// Whether the question is about one order without naming it.
fn needs_order(lower: &str) -> bool {
    asked_orders(lower).is_empty()
        && !lower.contains("po-")
        && !lower.contains("ao-")
        && (reply_asked(lower)
            || ready_asked(lower)
            || shipping_asked(lower)
            || points_back(lower)
            || super::reserved::reserved_asked(lower))
}

/// "Kann ich davon schon ein Stück fertigmelden?" after an answer about an assembly order.
fn needs_assembly(lower: &str) -> bool {
    let words = words(lower);
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    asked_orders(lower).is_empty()
        && !words
            .iter()
            .any(|word| word.contains(|c: char| c.is_ascii_digit()) && word.contains('-'))
        && has(&[
            "fertigmelden",
            "fertiggemeldet",
            "fertigstellen",
            "fertigbauen",
            "finish",
            "finished",
            "complete",
        ])
        && has(&[
            "davon", "dafür", "schon", "bereits", "jetzt", "noch", "it", "them", "already", "now",
            "yet",
        ])
        && words.first().is_some_and(|word| {
            [
                "kann", "können", "wie", "wieviel", "wieviele", "und", "was", "ist", "sind", "can",
                "could", "how", "and", "what", "is", "are",
            ]
            .contains(word)
        })
}

/// "Ist davon noch etwas abzuholen?" after an answer that named several orders: ask which one,
/// never pick one.
pub(in crate::workspace) fn which(
    question: &str,
    noted: &Noted,
    language: Language,
) -> Option<Answer> {
    let lower = question.to_lowercase();
    let choice = |numbers: &[String], or: &str| {
        let (last, first) = numbers.split_last()?;
        Some(format!("{} {or} {last}", first.join(", ")))
    };
    if noted.purchases.len() > 1 && the_purchase_order(&lower).is_some() {
        return Some(said(
            language,
            format!(
                "Which purchase order do you mean: {}?",
                choice(&noted.purchases, "or")?
            ),
            format!(
                "Welche Bestellung meinst du: {}?",
                choice(&noted.purchases, "oder")?
            ),
        ));
    }
    if noted.open_orders.is_empty() || !needs_order(&lower) {
        return None;
    }
    let list = |or: &str| choice(&noted.open_orders, or);
    Some(said(
        language,
        format!("Which order do you mean: {}?", list("or")?),
        format!("Welchen Auftrag meinst du: {}?", list("oder")?),
    ))
}

/// "Ich habe mich verzählt: minus eins.": no count is negative or has half pieces. Ask back
/// instead of checking another number than the one given.
pub(in crate::workspace) fn impossible_count(
    question: &str,
    noted: &Noted,
    language: Language,
) -> Option<Answer> {
    const DIFFERENCE: &[&str] = &[
        "fehlt",
        "fehlen",
        "weniger",
        "differenz",
        "abweichung",
        "missing",
        "less",
        "fewer",
        "difference",
    ];
    let counting = |text: &str| {
        words(&text.to_lowercase()).iter().any(|word| {
            [
                "gezähl",
                "nachgezähl",
                "verzähl",
                "zähl",
                "inventur",
                "stocktak",
            ]
            .iter()
            .any(|start| word.starts_with(start))
                || ["count", "counted", "recounted", "miscounted"].contains(word)
        })
    };
    if !counting(question)
        && !noted
            .turns
            .last()
            .is_some_and(|turn| counting(&turn.question))
    {
        return None;
    }
    let lower = question.to_lowercase().replace('\u{2212}', "-");
    let words = words(&lower);
    if words.iter().any(|word| DIFFERENCE.contains(word)) {
        return None;
    }
    let digits = |word: &str| word.starts_with(|c: char| c.is_ascii_digit());
    let negative = words.iter().enumerate().any(|(at, word)| {
        word.strip_prefix('-').is_some_and(digits)
            || *word == "minus"
                && words.get(at + 1).is_some_and(|next| {
                    digits(next)
                        || ["ein", "eins", "eine", "einen", "one"].contains(next)
                        || super::process::pieces(next).is_some()
                })
    });
    // "1,5 Stück", not "1,5 m" and not a date.
    let broken = words.windows(2).any(|pair| {
        ["stück", "stücke", "pieces", "pcs"].contains(&pair[1])
            && (["anderthalb", "eineinhalb"].contains(&pair[0])
                || pair[0].split_once([',', '.']).is_some_and(|(whole, part)| {
                    whole
                        .bytes()
                        .chain(part.bytes())
                        .all(|b| b.is_ascii_digit())
                        && (1..=2).contains(&part.len())
                        && part.bytes().any(|b| b != b'0')
                }))
    });
    if negative {
        Some(said(
            language,
            "A count cannot be negative. Did you count zero, or is something missing compared with the stock in NABS? Then tell me how many are really there.".into(),
            "Eine Zählung kann nicht negativ sein. Hast du null Stück gezählt, oder fehlt etwas gegenüber dem Bestand in NABS? Dann nenne mir die Menge, die wirklich da ist.".into(),
        ))
    } else {
        broken.then(|| {
            said(
                language,
                "Pieces are counted in whole numbers. How many whole pieces are there?".into(),
                "Stück werden in ganzen Zahlen gezählt. Wie viele ganze Stück sind da?".into(),
            )
        })
    }
}

/// "Was fehlt denn dafür noch und wann kommt es?" is about the order just talked about.
fn points_back(lower: &str) -> bool {
    let words = words(lower);
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    has(&["dafür", "dazu", "dabei"])
        && has(&["fehlt", "fehlen", "wann", "stand", "status", "blockiert"])
        || lower.contains("missing for it")
        || lower.contains("missing for that")
}

fn is_english(lower: &str) -> bool {
    lower
        .split_whitespace()
        .any(|word| ["what", "can", "is", "are", "the", "draft", "reply"].contains(&word))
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
        let before = found.len();
        let at = index;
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
        if found.len() > before
            && let Some(first) = shared(&words[..at], found[before])
        {
            found.insert(before, first);
        }
        index += 1;
    }
    found
}

/// The first date of "15. und 20. Februar 2027", "vom 15.02. bis zum 20.02.2027" or
/// "28 January and 3 February 2027", which leaves out what it shares with the `second`.
fn shared(before: &[String], second: Date) -> Option<Date> {
    const JOINED: &[&str] = &["und", "bis", "and", "to", "until"];
    const PASSED: &[&str] = &["", "dem", "den", "der", "zum", "the"];
    let mut words = before.iter().map(String::as_str).rev();
    let mut word = words.by_ref().find(|word| !PASSED.contains(word))?;
    if !JOINED.contains(&word) {
        return None;
    }
    word = words.next()?;
    let mut month = second.month();
    if let Some((_, named)) = MONTHS.iter().find(|(name, _)| *name == word) {
        month = *named;
        word = words.next()?;
    } else if let Some((day, number)) = word.split_once('.') {
        month = Month::try_from(number.parse::<u8>().ok()?).ok()?;
        word = day;
    }
    Date::from_calendar_date(second.year(), month, word.parse().ok()?).ok()
}

/// "zwischen dem 15. und dem 20.02.": a day is named that is no whole date.
fn half_named(question: &str, dates: &[Date]) -> bool {
    let days = question
        .split(|c: char| !c.is_ascii_digit() && c != '.' && c != '-')
        .filter(|part| part.starts_with(|c: char| c.is_ascii_digit()))
        .filter(|part| {
            let day = part.split(['.', '-']).next().unwrap_or_default();
            day.len() <= 2
        })
        .count();
    days > dates.len()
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
    order_words(text, |word, _, _| {
        word.len() > 3
            && word
                .get(..3)
                .is_some_and(|lead| lead.eq_ignore_ascii_case("so-"))
    })
}

/// The same in a question, where "Auftrag 42" and "order 42" name one too.
pub(super) fn asked_orders(lower: &str) -> Vec<String> {
    order_words(lower, |word, before, earlier| {
        word.starts_with("so-")
            || ["auftrag", "kundenauftrag", "order"].contains(&before) && earlier != "purchase"
    })
}

fn order_words(text: &str, names: impl Fn(&str, &str, &str) -> bool) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let (mut earlier, mut before) = ("", "");
    for word in text.split_whitespace() {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
        if names(word, before, earlier)
            && let Some(number) = tools::order_number(word)
            && !found.contains(&number)
        {
            found.push(number);
        }
        (earlier, before) = (before, word);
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

/// The calendar days between the dates asked, taking "this date" from the last answer. A date
/// the question names only in part is asked for, never taken from another record.
pub(in crate::workspace) fn answer_days(
    question: &str,
    asked: &[Date],
    noted: &Noted,
    language: Language,
) -> Answer {
    let remembered: &[Date] = if half_named(question, asked) {
        &[]
    } else {
        &noted.dates
    };
    let (from, to, recalled) = match (asked, remembered) {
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
    plain(match language {
        Language::English => english,
        Language::German => german,
    })
}

/// A sentence that rests on no record: a date sum or a question back to the person.
pub(super) fn plain(text: String) -> Answer {
    Answer {
        answer: Some(text),
        grounding: Grounding::Verified,
        steps: Vec::new(),
        sources: Vec::new(),
        missing_permissions: Vec::new(),
        candidates: Vec::new(),
        proposal: None,
        prepared: None,
        next: None,
        read: Arc::default(),
        result: None,
        customer_text: None,
        usage: Usage::default(),
    }
}

const SHIPPING: &[&str] = &[
    "angekommen",
    "zugestellt",
    "versandt",
    "verschickt",
    "verschickte",
    "versandte",
    "unterwegs",
    "arrived",
    "delivered",
    "shipped",
];

/// Pickup and ready-to-ship: only what Inventory holds ready may be announced.
const READY: &[&str] = &[
    "abholung",
    "abholen",
    "abholbereit",
    "abholbar",
    "versandbereit",
    "versandfertig",
    "lieferbereit",
    "lkw",
    "pickup",
    "pick-up",
    "collect",
    "collection",
    "truck",
];

/// Someone takes the goods along: what a driver at the gate asks.
const PICKUP: &[&str] = &[
    "abholen",
    "abholt",
    "abgeholt",
    "abzuholen",
    "abholer",
    "selbstabholer",
    "mitnehmen",
    "mitnimmt",
    "mitzunehmen",
    "mitgenommen",
    "mitgeben",
    "aufladen",
    "auflädt",
    "aufgeladen",
    "verladen",
    "verlädt",
    "beladen",
    "fahrer",
    "fahrerin",
    "spediteur",
    "spedition",
];

/// The same in several words.
const PICKUP_PHRASES: &[&str] = &[
    "am tor",
    "at the gate",
    "take it along",
    "take them along",
    "take it with",
    "take them with",
    "take both",
    "take them away",
    "pick up",
    "pick it up",
    "pick them up",
    "picks up",
    "picked up",
    "load it",
    "load them",
    "load up",
    "load the truck",
];

/// German verbs that split: "Nimmt er beide mit?".
const PICKUP_SPLIT: &[(&str, &str)] = &[
    ("nimmt", "mit"),
    ("nehmen", "mit"),
    ("holt", "ab"),
    ("holen", "ab"),
    ("lädt", "auf"),
    ("laden", "auf"),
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

fn ready_asked(lower: &str) -> bool {
    words(lower).iter().any(|word| READY.contains(word))
        || lower.contains("ready to ship")
        || pickup_asked(lower)
}

fn pickup_asked(lower: &str) -> bool {
    let words = words(lower);
    words.iter().any(|word| PICKUP.contains(word))
        || PICKUP_PHRASES.iter().any(|phrase| lower.contains(phrase))
        || words.contains(&"driver")
            && [
                "take", "load", "waiting", "waits", "leave", "here", "collects",
            ]
            .iter()
            .any(|word| words.contains(word))
        || PICKUP_SPLIT.iter().any(|(verb, end)| {
            let at = words.iter().position(|word| word == verb);
            at.is_some_and(|at| words[at..].contains(end))
        })
}

/// Which Sales orders someone wants to pick up, take along or load; none if the question names
/// none. Only Inventory's ready quantity answers that, so it never goes to a model. A list
/// ("welche Aufträge …") and goods coming in on a purchase order are other questions.
pub(super) fn pickup(lower: &str) -> Option<(Vec<String>, Language)> {
    let orders = asked_orders(lower);
    let asked = if orders.is_empty() {
        pickup_asked(lower)
            && !["po-", "aufträge", "bestellung", "orders", "purchase"]
                .iter()
                .any(|other| lower.contains(other))
    } else {
        ready_asked(lower)
    };
    (asked && !reply_asked(lower)).then(|| (orders, language_of(lower)))
}

/// Without an order nothing can be said about a pickup.
pub(super) fn which_order(run: &mut Run<'_>) {
    run.say(
        "Which order is it? Give me its number, for example “What is ready for pickup for SO-00000042?”. Hand over nothing until the ready quantity is known.".into(),
        "Um welchen Auftrag geht es? Nenne mir die Nummer, zum Beispiel „Was ist für SO-00000042 versandbereit?“. Gib nichts mit, bevor die versandbereite Menge feststeht.".into(),
    );
}

pub(super) fn reply_asked(lower: &str) -> bool {
    let words = words(lower);
    words.iter().any(|word| REPLY.contains(word))
        || words
            .iter()
            .any(|word| ["antwort", "antworte", "antworten", "reply"].contains(word))
            && words
                .iter()
                .any(|word| ["kunde", "kunden", "kundin", "customer"].contains(word))
        || [
            "ich dem kunden",
            "ich der kundin",
            "wir dem kunden",
            "tell the customer",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase))
            && words.iter().any(|word| {
                [
                    "sag",
                    "sage",
                    "sagen",
                    "schreib",
                    "schreibe",
                    "schreiben",
                    "tell",
                ]
                .contains(word)
            })
}

/// What is asked about one Sales order: a reply for the customer, or whether it arrived.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum About {
    Reply,
    Shipped,
}

pub(super) fn order_question(lower: &str) -> Option<(About, String, Language)> {
    let [number] = orders(lower).try_into().ok()?;
    let language = language_of(lower);
    if reply_asked(lower) {
        Some((About::Reply, number, language))
    } else if shipping_asked(lower) && !super::process::when_delivered(lower) {
        Some((About::Shipped, number, language))
    } else {
        None
    }
}

fn language_of(lower: &str) -> Language {
    let german = words(lower).iter().any(|word| {
        [
            "ist", "schon", "oder", "nur", "beim", "kunden", "kunde", "eine", "für", "zu", "an",
            "was", "der", "darf", "kann", "er", "wir",
        ]
        .contains(word)
    });
    if german {
        Language::German
    } else {
        Language::English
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
    // Services are done, not shipped: "8 h SRV-5002" are hours of work, not eight pieces.
    let done: Vec<String> = order["fulfillment"]["services"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|service| service["status"] == "done")
        .filter_map(|service| {
            let line = order["lines"]
                .as_array()?
                .iter()
                .find(|line| line["id"] == service["line_id"])?;
            let ordered = quantity(&service["ordered"])?;
            let unit = match ordered.unit.as_str() {
                "H" => "h",
                unit => unit,
            };
            Some(format!("{} {unit} {}", ordered.value, part(line)))
        })
        .collect();
    if !done.is_empty() {
        let done = done.join(", ");
        run.say(
            format!("Services are not shipped but done: {done}; they are no shipped pieces."),
            format!("Leistungen werden nicht versandt, sondern erbracht: {done} erledigt; das sind keine versandten Stück."),
        );
    }
    run.say(
        "I have no proof of delivery; the delivery note in the order file shows what left.".into(),
        "Für die Zustellung liegt mir kein Nachweis vor; der Lieferschein in der Auftragsakte zeigt, was rausging.".into(),
    );
    Ok(())
}

/// What may be picked up now: only the quantity Inventory holds ready for the order, apart
/// from what is still in assembly or waiting for goods. Without that figure nothing is
/// announced.
pub(super) async fn ready(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    let Some(order) = order_entry(run, number).await? else {
        return Ok(());
    };
    let Some(order_id) = text(&order["id"]) else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let (outcome, shipments) = if run.owners.serves(Tool::OrderShipments.owner()) {
        run.read(Tool::OrderShipments, json!({"order_id": order_id}))
            .await?
    } else {
        (Outcome::Forbidden, serde_json::Value::Null)
    };
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::SHIPMENTS);
            run.say(
                "Announce no pickup before the warehouse has confirmed the ready quantity.".into(),
                "Kündige keine Abholung an, bevor das Lager die versandbereite Menge bestätigt hat.".into(),
            );
            return Ok(());
        }
        _ => {
            run.say(
                format!("Inventory knows no open lines of {number}; ask the warehouse before you announce a pickup."),
                format!("Das Lager kennt keine offenen Positionen von {number}; frag dort nach, bevor du eine Abholung ankündigst."),
            );
            return Ok(());
        }
    }
    // What is in assembly, only to tell it apart from ready; skipped where it cannot be read.
    let assemblies = if run.owners.serves(Tool::AssemblyOrders.owner())
        && run.granted.contains(&Tool::AssemblyOrders.catalog())
    {
        let (outcome, assemblies) = run
            .read(Tool::AssemblyOrders, json!({"sales_order_id": order_id}))
            .await?;
        (outcome == Outcome::Found).then_some(assemblies)
    } else {
        None
    };
    let mut ready = Vec::new();
    let mut lines = (Vec::new(), Vec::new());
    for line in shipments["lines"].as_array().into_iter().flatten() {
        let (Some(now), Some(later)) = (quantity(&line["ready"]), quantity(&line["outstanding"]))
        else {
            continue;
        };
        let article = part(line);
        let building = assemblies
            .as_ref()
            .zip(text(&line["line_id"]))
            .map_or(0, |(orders, id)| super::assembly::in_assembly(orders, id));
        if now.value.is_positive() {
            ready.push(format!("{now} {article}"));
        }
        if !later.value.is_positive() {
            continue;
        }
        let (english, german) = if building > 0 {
            (
                format!(", {building} of them in assembly"),
                format!(", davon {building} in Montage"),
            )
        } else {
            (String::new(), String::new())
        };
        lines
            .0
            .push(format!("{article}: {later} not ready yet{english}"));
        lines
            .1
            .push(format!("{article}: {later} noch nicht fertig{german}"));
    }
    if lines.0.is_empty() && ready.is_empty() {
        run.say(
            format!("Nothing of {number} is open for shipping."),
            format!("Von {number} ist nichts mehr zum Versand offen."),
        );
        return Ok(());
    }
    // The decision first, then the lines behind it.
    if ready.is_empty() {
        run.say(
            format!("No, nothing of {number} can be picked up today."),
            format!("Nein, von {number} kann heute nichts abgeholt werden."),
        );
    } else {
        let ready = ready.join(", ");
        run.say(
            format!("Of {number} only what is ready can be picked up: {ready}."),
            format!("Von {number} kann nur mitgenommen werden, was versandbereit ist: {ready}."),
        );
    }
    if !lines.0.is_empty() {
        run.say(
            format!("{}.", lines.0.join("; ")),
            format!("{}.", lines.1.join("; ")),
        );
    }
    Ok(())
}

/// "Als Tabelle, Spalten bestellt, versandt, offen": the person wants rows, not sentences.
pub(super) fn table_asked(lower: &str) -> bool {
    words(lower).iter().any(|word| {
        [
            "tabelle",
            "tabellarisch",
            "spalte",
            "spalten",
            "table",
            "column",
            "columns",
        ]
        .contains(word)
    })
}

/// What was ordered, is shipped, open and ready of each order, one row per article. When the
/// question names articles in words ("nur Prüfzellen"), only their lines.
pub(super) async fn ready_table(
    run: &mut Run<'_>,
    numbers: &[String],
    question: &str,
) -> Result<(), StatusCode> {
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    let mut found: Vec<&String> = Vec::new();
    for number in numbers.iter().take(MAX_OPEN_ORDERS) {
        let Some(order) = order_entry(run, number).await? else {
            continue;
        };
        found.push(number);
        let mut shipments = Value::Null;
        if run.owners.serves(Tool::OrderShipments.owner()) {
            let (outcome, page) = run
                .read(Tool::OrderShipments, json!({"order_id": order["id"]}))
                .await?;
            if outcome == Outcome::Forbidden {
                run.refused(super::process::SHIPMENTS);
            }
            shipments = page;
        }
        let line_of = |lines: &Value, key: &str, id: &Value| {
            let lines = lines.as_array()?;
            lines.iter().find(|line| line[key] == *id).cloned()
        };
        // Services are not shipped and have no line here.
        for line in order["fulfillment"]["lines"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let id = &line["line_id"];
            let article = line_of(&order["lines"], "id", id).unwrap_or_default();
            let stock = line_of(&shipments["lines"], "line_id", id).unwrap_or_default();
            rows.push(
                [
                    ("order_number", json!(number)),
                    ("sku", article["sku"].clone()),
                    ("name", article["name"].clone()),
                    ("ordered", line["ordered"].clone()),
                    ("shipped", line["shipped"].clone()),
                    ("open", line["open"].clone()),
                    ("ready", stock["ready"].clone()),
                ]
                .into_iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
            );
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    let asked: Vec<String> = words(question)
        .into_iter()
        .filter(|word| word.chars().count() > 4 && word.chars().all(char::is_alphabetic))
        .flat_map(super::records::forms)
        .collect();
    let named = |row: &Map<String, Value>| {
        row.get("name").and_then(Value::as_str).is_some_and(|name| {
            let name = name.to_lowercase();
            asked.iter().any(|word| name.contains(word.as_str()))
        })
    };
    if rows.iter().any(named) {
        rows.retain(named);
    }
    run.say(
        "The table shows what was ordered, is shipped, open and ready for pickup.".into(),
        "Die Tabelle zeigt, was bestellt, versandt, offen und abholbereit ist.".into(),
    );
    for number in found {
        if !rows.iter().any(|row| row["order_number"] == **number) {
            run.say(
                format!("{number} has no line for it."),
                format!("{number} hat dazu keine Position."),
            );
        }
    }
    let spec = Spec {
        name: Tool::OrderShipments.name().into(),
        description: String::new(),
        permission: "sales.order.read".into(),
        kind: "order".into(),
        parameters: Vec::new(),
        columns: vec![
            Column::new("order_number", "Order", ColumnType::Text),
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("name", "Name", ColumnType::Text),
            Column::new("ordered", "Ordered", ColumnType::Quantity),
            Column::new("shipped", "Shipped", ColumnType::Quantity),
            Column::new("open", "Open", ColumnType::Quantity),
            Column::new("ready", "Ready for pickup", ColumnType::Quantity),
        ],
    };
    let mut arguments = Map::new();
    arguments.insert("order_numbers".into(), json!(numbers));
    let total = rows.len() as u64;
    run.table = Some(Table::new(&spec, arguments, rows, total));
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
        .then(|| super::stage::severity(&stage["item"]))
        .flatten();
    let entered = text(&order["delivery_date"]);
    let fulfillment = text(&order["fulfillment"]["status"]).unwrap_or("not_shipped");
    let customer = text(&order["customer"]["name"]);
    let (mut english, mut german) = draft(fulfillment, severity, entered);
    // Someone who wants to collect the goods has to know that there is nothing to collect.
    if matches!(severity, Some("blocked" | "at_risk"))
        && run.owners.serves(Tool::OrderShipments.owner())
        && run.granted.contains(&Tool::OrderShipments.catalog())
    {
        let (outcome, page) = run
            .read(Tool::OrderShipments, json!({"order_id": order_id}))
            .await?;
        let nothing_ready = page["lines"].as_array().is_some_and(|lines| {
            let mut ready = lines.iter().map(|line| quantity(&line["ready"]));
            ready.all(|ready| ready.is_some_and(|ready| !ready.value.is_positive()))
        });
        if outcome == Outcome::Found && nothing_ready {
            english.push_str(" The goods cannot be collected yet.");
            german.push_str(" Eine Abholung ist noch nicht möglich.");
        }
    }
    let to = customer.map(|name| format!(" {name}")).unwrap_or_default();
    run.say(
        format!("Draft for the customer{to} about {number}, without internal numbers and without a new date."),
        format!("Entwurf für den Kunden{to} zu {number}, ohne interne Nummern und ohne neuen Termin."),
    );
    run.customer_text = Some(match run.language {
        Language::English => english,
        Language::German => german,
    });
    let basis = match severity {
        Some("blocked") => ("blocked", "blockiert"),
        Some("at_risk") => ("at risk", "gefährdet"),
        Some("ok") => ("on track", "im Plan"),
        Some(super::stage::UNCHECKED) => (
            "without a known problem, but whether its date holds could not be checked",
            "ohne bekanntes Problem, aber ob der Termin hält, war nicht prüfbar",
        ),
        _ => {
            run.say(
                format!("Basis: I could not read the stage of {number} from its order file, so the draft names no date. Check the order file before you promise one. Nothing is sent."),
                format!("Grundlage: Den Stand von {number} konnte ich aus der Auftragsakte nicht lesen, deshalb nennt der Entwurf keinen Termin. Prüfe die Auftragsakte, bevor du einen Termin zusagst. Es wird nichts versendet."),
            );
            return Ok(());
        }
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
        // Only an order the file shows on track keeps its date; without a stage nothing is
        // promised.
        (Some("ok"), Some(day)) => {
            let (en, de) = (long_english(day), long_german(day));
            english.push_str(&format!(
                "As things stand today we will deliver as planned on {en}."
            ));
            german.push_str(&format!(
                "Nach heutigem Stand liefern wir wie geplant zum {de}."
            ));
        }
        (_, Some(_)) => {
            english.push_str("We are checking the current status of your order and will get back to you with a reliable date.");
            german.push_str("Wir prüfen gerade den aktuellen Stand Ihres Auftrags und melden uns mit einem belastbaren Termin.");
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
    fn a_remark_that_nothing_shall_be_booked_is_no_part_of_the_question() {
        for (asked, question) in [
            (
                "Kann ich ein Stück fertigmelden? (AO-00000001) Bitte nur prüfen.",
                "Kann ich ein Stück fertigmelden? (AO-00000001)",
            ),
            (
                "Kann ich ein Stück fertigmelden? Bitte nur prüfen. (AO-00000001)",
                "Kann ich ein Stück fertigmelden? (AO-00000001)",
            ),
            (
                "Bitte nur prüfen: Was fehlt für SO-00000015?",
                "Was fehlt für SO-00000015?",
            ),
            (
                "Ohne Buchung. Was fehlt für SO-00000015? Nur hier im Chat.",
                "Was fehlt für SO-00000015?",
            ),
            (
                "Was fehlt für SO-00000015, bitte nur prüfen",
                "Was fehlt für SO-00000015",
            ),
            (
                "Just checking, no booking. What is missing for order 15?",
                "What is missing for order 15?",
            ),
            (
                "What is missing for order 15? Only here in the chat, please.",
                "What is missing for order 15?",
            ),
        ] {
            assert_eq!(clean(asked), question, "{asked}");
        }
        assert_eq!(
            clean("Bitte nur prüfen, ob die Ventile für SO-00000015 reserviert sind."),
            "ob die Ventile für SO-00000015 reserviert sind."
        );
        // A sentence that asks something stays, and so does a remark on its own.
        for asked in ["Nur zwei Pakete.", "Bitte nur prüfen."] {
            assert_eq!(clean(asked), asked);
        }
    }

    #[test]
    fn finishing_a_piece_of_it_means_the_assembly_order_just_talked_about() {
        let mut noted = Noted::default();
        noted.follow(
            "Was fehlt für die Montage? (AO-00000001)",
            "Montageauftrag AO-00000001 für Auftrag SO-00000015: 0 von 2 fertig.",
        );
        for (asked, english) in [
            ("Kann ich davon schon ein Stück fertigmelden?", false),
            ("Can I finish one of them already?", true),
        ] {
            let question = with_order(asked.into(), &noted);
            assert_eq!(question, format!("{asked} (AO-00000001)"));
            let (_, number, language) =
                super::super::assembly::question(&question.to_lowercase()).unwrap();
            assert_eq!(number, "AO-00000001");
            assert_eq!(language == Language::English, english);
        }
        for other in ["Wie viele Kunden haben wir noch?", "Melde es fertig"] {
            assert_eq!(with_order(other.into(), &noted), other);
        }
        // Two assembly orders in the answer: the one asked about stays.
        noted.follow("Und sonst?", "AO-00000002 und AO-00000003 sind offen.");
        assert_eq!(noted.assembly.as_deref(), Some("AO-00000001"));
    }

    #[test]
    fn the_purchase_order_is_the_one_named_last() {
        let asked = "Wann soll die Bestellung kommen und wer ist der Lieferant?";
        let mut noted = Noted::default();
        noted.follow(
            "Was fehlt für SO-00000015?",
            "PO-00000009 kommt am 03.01.2027.",
        );
        noted.follow(
            "Was fehlt für SO-00000003?",
            "SO-00000003: 1 Stück aus PO-00000022 (bestätigt 07.01.2027). PO-00000022 ist spät.",
        );
        let question = with_order(asked.into(), &noted);
        assert_eq!(
            question,
            "Wann soll die Bestellung PO-00000022 kommen und wer ist der Lieferant?"
        );
        assert_eq!(
            with_order("When does the purchase order arrive?".into(), &noted),
            "When does the purchase order PO-00000022 arrive?"
        );
        for other in [
            "Wann kommt die Bestellung bei Quirtarn?",
            "Wann kommt die Bestellung PO-00000009?",
            "Welche Bestellungen sind offen?",
        ] {
            assert_eq!(with_order(other.into(), &noted), other);
        }
        // Several: ask. Another order without any: no guess.
        noted.follow("Und sonst?", "Offen sind PO-00000022 und PO-00000023.");
        assert_eq!(with_order(asked.into(), &noted), asked);
        let answer = which(asked, &noted, Language::German).unwrap();
        assert_eq!(
            answer.text(),
            Some("Welche Bestellung meinst du: PO-00000022 oder PO-00000023?")
        );
        noted.follow("Stand von SO-00000004?", "SO-00000004 ist versandt.");
        assert!(which(asked, &noted, Language::German).is_none());
        assert_eq!(with_order(asked.into(), &noted), asked);
    }

    #[test]
    fn a_reservation_without_a_number_is_about_the_order_just_talked_about() {
        let noted = Noted {
            order: Some("SO-00000015".into()),
            ..Noted::default()
        };
        assert_eq!(
            with_order("ob die Ventile reserviert sind".into(), &noted),
            "ob die Ventile reserviert sind zu Auftrag SO-00000015"
        );
        assert_eq!(
            with_order("Are the valves reserved?".into(), &noted),
            "Are the valves reserved for order SO-00000015?"
        );
        let free = "Wie viele PRT-3907 sind frei und wie viele reserviert?";
        assert_eq!(with_order(free.into(), &noted), free);
    }

    #[test]
    fn a_count_is_never_negative() {
        let asked = |question: &str, before: &str| {
            let noted = Noted {
                turns: vec![Turn {
                    question: before.into(),
                    answer: String::new(),
                    ..Turn::default()
                }],
                ..Noted::default()
            };
            impossible_count(question, &noted, Language::German).is_some()
        };
        let count = "Was passiert, wenn ich bei MCH-1009 null gezählt habe?";
        assert!(asked("Ich habe mich verzählt: minus eins.", ""));
        assert!(asked("Doch minus zwei.", count));
        assert!(asked("Und bei -1?", count));
        assert!(asked(
            "MCH-1009 gezählt: \u{2212}1 Stück. Ist das erlaubt?",
            ""
        ));
        assert!(asked("Ich habe 1,5 Stück gezählt", ""));
        assert!(!asked("Bei MCH-1009 habe ich 1 Stück gezählt", ""));
        assert!(!asked("Gezählt am 18.12. waren 12 Stück", ""));
        assert!(!asked("Es fehlt ein Stück, also minus eins", count));
        assert!(!asked("Was kostet MCH-1009 minus 3 Prozent?", ""));
    }

    #[test]
    fn a_question_on_a_page_names_its_record() {
        assert_eq!(
            clean("Welche Aufträge sind offen? (K-10001)"),
            "Offene Aufträge von K-10001"
        );
        assert_eq!(
            clean("Wann kommt die Ware? (PO-00000030)"),
            "Wann kommt die Ware? (PO-00000030)"
        );
        let noted = Noted {
            order: Some("SO-00000015".into()),
            ..Noted::default()
        };
        assert_eq!(
            with_order(
                "Was fehlt denn dafür noch und wann kommt es?".into(),
                &noted
            ),
            "Was fehlt denn dafür noch und wann kommt es zu Auftrag SO-00000015?"
        );
    }

    #[test]
    fn asks_which_order_when_the_answer_named_several() {
        let mut noted = Noted::default();
        noted.follow(
            "Welcher Auftrag von Lea passt am besten?",
            "Am besten passt SO-00000003 mit zwei Büchern, sonst SO-00000004.",
        );
        let asked = "Ist davon noch etwas abzuholen?";
        assert_eq!(with_order(asked.into(), &noted), asked);
        assert_eq!(
            which(asked, &noted, Language::German)
                .unwrap()
                .answer
                .as_deref(),
            Some("Welchen Auftrag meinst du: SO-00000003 oder SO-00000004?")
        );
        assert!(which("Wie viele Kunden haben wir?", &noted, Language::German).is_none());
        // Named once, it stays the subject, also when an answer mentions another one.
        noted.follow("SO-00000003", "Zwei Bücher, versandt.");
        noted.follow(
            "Und wer blockiert?",
            "SO-00000003 und SO-00000004 sind fertig.",
        );
        assert!(which(asked, &noted, Language::German).is_none());
        assert!(with_order(asked.into(), &noted).contains("SO-00000003"));
        for _ in 0..9 {
            noted.follow("Weiter", "Ja");
        }
        assert_eq!(noted.turns().len(), MAX_TURNS);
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
    fn a_date_named_in_part_shares_month_and_year_and_never_comes_from_another_record() {
        let noted = Noted {
            dates: dates("SO-00000011 kommt am 19.01.2027."),
            ..Noted::default()
        };
        for (question, says) in [
            (
                "Wie viele Tage liegen zwischen dem 15. und 20. Februar 2027?",
                "5 Kalendertage",
            ),
            (
                "Wie viele Tage liegen zwischen dem 15.02. und dem 20.02.2027?",
                "5 Kalendertage",
            ),
            (
                "Wie viele Tage sind es vom 28. Januar bis zum 3. Februar 2027?",
                "6 Kalendertage",
            ),
            (
                "Wie viele Tage liegen zwischen dem 15. und dem 20.2.?",
                "Nenne mir beide Daten",
            ),
            (
                "Wie viele Tage liegen zwischen dem 15. Februar und Ostern?",
                "Nenne mir beide Daten",
            ),
        ] {
            let (asked, language) = days_asked(question).unwrap();
            let answer = answer_days(question, &asked, &noted, language)
                .answer
                .unwrap();
            assert!(answer.contains(says), "{question}: {answer}");
        }
    }

    #[test]
    fn counts_days_from_the_last_answer() {
        let question = "Wie viele Tage liegen zwischen diesem Termin und dem 15. Februar 2027?";
        let (asked, language) = days_asked(question).unwrap();
        let noted = Noted {
            dates: dates(
                "PO-00000030 von Kalquarn kommt laut Lieferantenbestätigung am 18.02.2027; bestellt war der 30.12.2026.",
            ),
            ..Noted::default()
        };
        let answer = answer_days(question, &asked, &noted, language);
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
            order: Some("SO-00000015".into()),
            ..Noted::default()
        };
        assert_eq!(
            with_order(
                "Was kann ich davon an den Kunden weitergeben?".into(),
                &noted
            ),
            "Was kann ich davon an den Kunden weitergeben zu Auftrag SO-00000015?"
        );
        // A driver at the gate: the ready quantity of the order, never a model.
        for text in [
            "Der Fahrer steht schon am Tor für SO-00000015. Es sind noch zwei offen, dann kann er doch gleich beide mitnehmen, oder?",
            "Können wir Auftrag 15 heute aufladen?",
            "Holt der Kunde SO-00000015 morgen ab?",
            "The driver is at the gate for order 15, can he take both?",
            "Can they pick up SO-00000015 today?",
        ] {
            let (orders, _) = pickup(&text.to_lowercase()).expect(text);
            assert_eq!(orders, ["SO-00000015"], "{text}");
        }
        let follow_up = with_order("Und darf er beide mitnehmen?".into(), &noted);
        assert_eq!(
            pickup(&follow_up.to_lowercase()).unwrap().0,
            ["SO-00000015"]
        );
        assert_eq!(
            pickup("kann der fahrer die motoren mitnehmen?"),
            Some((Vec::new(), Language::German))
        );
        for text in [
            "welche aufträge können wir heute verladen?",
            "wann holt die spedition po-00000007 ab?",
            "wie viele schraubendreher sind frei?",
            "screwdriver in stock",
        ] {
            assert_eq!(pickup(text), None, "{text}");
        }
        let (_, german) = draft("not_shipped", Some("blocked"), Some("2027-02-15"));
        assert!(german.starts_with("Den 15. Februar können wir nach heutigem Stand nicht halten."));
        // Without a stage the draft promises no date.
        let (english, german) = draft("not_shipped", None, Some("2027-02-15"));
        assert!(
            !german.contains("Februar") && !german.contains("wie geplant"),
            "{german}"
        );
        assert!(!english.contains("as planned"), "{english}");
        let (_, german) = draft("not_shipped", Some("ok"), Some("2027-02-15"));
        assert_eq!(
            german,
            "Nach heutigem Stand liefern wir wie geplant zum 15. Februar."
        );
    }
}
