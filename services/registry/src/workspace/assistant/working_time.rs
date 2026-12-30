//! Working time in a sentence: "I am working on SO-12 now", "break", "3 hours on order 12
//! yesterday", "make it 2 hours". The person confirms with one click, and every entry can be
//! corrected the same way.
use super::{
    actions::{Command, Kind, Prepared, assembly_number, number},
    process::{Language, Run, de_date},
    tools::{InvalidArguments, order_number},
};
use crate::workspace::working_time::{
    Entry, Named, Running, Store, Subject, SubjectKind, date, resolve,
};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use time::{Date, Duration, Month, OffsetDateTime, Weekday};
use uuid::Uuid;

const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const MAX_LABEL_CHARS: usize = 60;
const MOST_MINUTES: i32 = 24 * 60;
/// How far back a correction looks for the entry that was meant.
const CORRECTED_DAYS: i64 = 31;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Start,
    Stop,
    Add,
    /// The latest or the named entry: its duration or what it was for.
    Correct,
    Remove,
    /// What runs now.
    Now,
    Today,
    Week,
    /// The hours on a record.
    Total,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum About {
    Record(SubjectKind, String),
    Else(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum When {
    DaysAgo(i64),
    Last(Weekday),
    On(Date),
    /// Day and month: the last one that has passed.
    OfMonth(u8, Month),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Said {
    pub(super) action: Action,
    /// What the time is for; when correcting, what it was really for.
    pub(super) about: Option<About>,
    /// The entry to correct, by what it is for now.
    pub(super) of: Option<About>,
    pub(super) minutes: Option<i32>,
    pub(super) day: Option<When>,
    /// Spoken of as past: the work that ended, not the one running now.
    pub(super) past: bool,
}

impl Said {
    fn new(action: Action) -> Self {
        Self {
            action,
            about: None,
            of: None,
            minutes: None,
            day: None,
            past: false,
        }
    }
}

impl When {
    fn date(self, today: Date) -> Option<Date> {
        match self {
            Self::DaysAgo(days) => today.checked_sub(Duration::days(days)),
            Self::Last(weekday) => {
                let mut day = today;
                while day.weekday() != weekday {
                    day = day.previous_day()?;
                }
                Some(day)
            }
            Self::On(day) => Some(day),
            Self::OfMonth(day, month) => [today.year(), today.year() - 1]
                .into_iter()
                .filter_map(|year| Date::from_calendar_date(year, month, day).ok())
                .find(|date| *date <= today),
        }
    }
}

const STOP: &[(&str, Language)] = &[
    ("pause", Language::German),
    ("ich mache pause", Language::German),
    ("ich mache jetzt pause", Language::German),
    ("mittagspause", Language::German),
    ("feierabend", Language::German),
    ("ich mache feierabend", Language::German),
    ("ich mache jetzt feierabend", Language::German),
    ("schluss für heute", Language::German),
    ("fertig für heute", Language::German),
    ("ich bin fertig für heute", Language::German),
    ("zeit stoppen", Language::German),
    ("stoppe die zeit", Language::German),
    ("break", Language::English),
    ("lunch break", Language::English),
    ("i take a break", Language::English),
    ("i am taking a break", Language::English),
    ("i'm taking a break", Language::English),
    ("i am done for today", Language::English),
    ("i'm done for today", Language::English),
    ("done for today", Language::English),
    ("stop the time", Language::English),
    ("stop the clock", Language::English),
];

const SHOW: &[(&str, Action, Language)] = &[
    ("woran arbeite ich", Action::Now, Language::German),
    ("woran arbeite ich gerade", Action::Now, Language::German),
    ("woran arbeite ich jetzt", Action::Now, Language::German),
    ("what am i working on", Action::Now, Language::English),
    ("what am i working on now", Action::Now, Language::English),
    ("meine stunden heute", Action::Today, Language::German),
    (
        "wie viele stunden habe ich heute",
        Action::Today,
        Language::German,
    ),
    (
        "wie viele stunden habe ich heute gearbeitet",
        Action::Today,
        Language::German,
    ),
    (
        "wie lange habe ich heute gearbeitet",
        Action::Today,
        Language::German,
    ),
    ("my hours today", Action::Today, Language::English),
    (
        "how many hours did i work today",
        Action::Today,
        Language::English,
    ),
    ("meine stunden", Action::Week, Language::German),
    ("meine stunden diese woche", Action::Week, Language::German),
    (
        "wie viele stunden habe ich diese woche",
        Action::Week,
        Language::German,
    ),
    (
        "wie viele stunden habe ich diese woche gearbeitet",
        Action::Week,
        Language::German,
    ),
    ("my hours", Action::Week, Language::English),
    ("my hours this week", Action::Week, Language::English),
    (
        "how many hours did i work this week",
        Action::Week,
        Language::English,
    ),
];

const TOTAL: &[(&str, &str, Language)] = &[
    ("wie viele stunden sind auf ", "", Language::German),
    ("wie viele stunden sind auf ", " gebucht", Language::German),
    ("wie viele stunden hat ", "", Language::German),
    ("wie viele stunden stecken in ", "", Language::German),
    ("stunden auf ", "", Language::German),
    ("how many hours are on ", "", Language::English),
    ("hours on ", "", Language::English),
];

const START: &[(&str, Language)] = &[
    ("ich arbeite jetzt an ", Language::German),
    ("ich arbeite gerade an ", Language::German),
    ("ich arbeite ab jetzt an ", Language::German),
    ("ich arbeite an ", Language::German),
    ("ich arbeite schon an ", Language::German),
    ("ich arbeite jetzt am ", Language::German),
    ("ich arbeite am ", Language::German),
    ("arbeite jetzt an ", Language::German),
    ("ab jetzt arbeite ich an ", Language::German),
    ("jetzt arbeite ich an ", Language::German),
    ("ich bin jetzt an ", Language::German),
    ("ich mache jetzt weiter mit ", Language::German),
    ("ich mache weiter mit ", Language::German),
    ("weiter mit ", Language::German),
    ("i am working on ", Language::English),
    ("i'm working on ", Language::English),
    ("i am now working on ", Language::English),
    ("i'm now working on ", Language::English),
    ("now working on ", Language::English),
    ("working on ", Language::English),
    ("i continue with ", Language::English),
];

/// Around what the time was for, once duration and day are taken out; the last field says
/// whether anything but a record is meant too.
const ADD: &[(&str, &str, Language, bool)] = &[
    ("ich habe an ", " gearbeitet", Language::German, true),
    ("habe ich an ", " gearbeitet", Language::German, true),
    ("trage auf ", " ein", Language::German, false),
    ("trage für ", " ein", Language::German, false),
    ("buche auf ", "", Language::German, false),
    ("an ", " gearbeitet", Language::German, true),
    ("an ", "", Language::German, false),
    ("auf ", "", Language::German, false),
    ("für ", "", Language::German, false),
    ("i worked on ", "", Language::English, true),
    ("book on ", "", Language::English, false),
    ("add to ", "", Language::English, false),
    ("on ", "", Language::English, false),
    ("for ", "", Language::English, false),
];

/// "Mach 2 Stunden draus" without the duration; whether it speaks of the past.
const CORRECT: &[(&str, bool, Language)] = &[
    ("mach draus", false, Language::German),
    ("mach daraus", false, Language::German),
    ("mache daraus", false, Language::German),
    ("das waren", true, Language::German),
    ("das waren nur", true, Language::German),
    ("es waren", true, Language::German),
    ("es waren nur", true, Language::German),
    ("das war nur", true, Language::German),
    ("make it", false, Language::English),
    ("make that", false, Language::English),
    ("that was", true, Language::English),
    ("that was only", true, Language::English),
    ("it was", true, Language::English),
    ("it was only", true, Language::English),
];

/// "Korrigiere SO-12 auf 2 Stunden" without the duration.
const CORRECT_ON: &[(&str, &str, Language)] = &[
    ("korrigiere ", " auf", Language::German),
    ("ändere ", " auf", Language::German),
    ("correct ", " to", Language::English),
    ("change ", " to", Language::English),
];

const WAS_FOR: &[(&str, Language)] = &[
    ("das war an ", Language::German),
    ("das war für ", Language::German),
    ("das war auf ", Language::German),
    ("das war ", Language::German),
    ("that was on ", Language::English),
    ("that was for ", Language::English),
    ("that was ", Language::English),
];

const REMOVE: &[(&str, Language)] = &[
    ("lösche den letzten zeiteintrag", Language::German),
    ("lösche meinen letzten zeiteintrag", Language::German),
    ("lösche die letzte zeit", Language::German),
    ("lösche meine letzte zeit", Language::German),
    ("letzten zeiteintrag löschen", Language::German),
    ("delete the last time entry", Language::English),
    ("delete my last time entry", Language::English),
];

const RECORDS: &[(&str, SubjectKind)] = &[
    ("kundenauftrag ", SubjectKind::SalesOrder),
    ("auftrag ", SubjectKind::SalesOrder),
    ("sales order ", SubjectKind::SalesOrder),
    ("order ", SubjectKind::SalesOrder),
    ("montageauftrag ", SubjectKind::AssemblyOrder),
    ("montage ", SubjectKind::AssemblyOrder),
    ("assembly order ", SubjectKind::AssemblyOrder),
    ("assembly ", SubjectKind::AssemblyOrder),
    ("servicefall ", SubjectKind::ServiceCase),
    ("service case ", SubjectKind::ServiceCase),
    ("so-", SubjectKind::SalesOrder),
    ("ao-", SubjectKind::AssemblyOrder),
    ("sf-", SubjectKind::ServiceCase),
];

fn record(text: &str) -> Option<About> {
    let lower = text.trim().to_lowercase();
    let lower = ["dem ", "der ", "den ", "the "]
        .iter()
        .find_map(|article| lower.strip_prefix(article))
        .unwrap_or(&lower);
    let (prefix, kind) = RECORDS
        .iter()
        .find(|(prefix, _)| lower.starts_with(prefix))?;
    let rest = lower.strip_prefix(prefix)?;
    let number = match kind {
        SubjectKind::SalesOrder => order_number(rest),
        SubjectKind::AssemblyOrder => assembly_number(rest),
        SubjectKind::ServiceCase => number(rest, "SF-"),
        SubjectKind::Assembly | SubjectKind::Other => None,
    }?;
    Some(About::Record(*kind, number))
}

fn about(text: &str) -> Option<About> {
    let text = text.trim();
    if let Some(record) = record(text) {
        return Some(record);
    }
    let lower = text.to_lowercase();
    // "Auftrag 12, was fehlt" names a record and more: not a label for working time.
    let more = RECORDS.iter().any(|(prefix, _)| {
        lower.starts_with(prefix) && lower.bytes().any(|byte| byte.is_ascii_digit())
    });
    let text = ["dem ", "der ", "den ", "the "]
        .iter()
        .find(|article| lower.starts_with(*article))
        .map_or(text, |article| &text[article.len()..]);
    let length = text.chars().count();
    (!more
        && (3..=MAX_LABEL_CHARS).contains(&length)
        && !text.contains(['?', ',', ':', ';'])
        && !text.chars().any(char::is_control))
    .then(|| About::Else(text.to_owned()))
}

/// Minutes from "2", "2,5", "1:30" and a unit.
fn minutes(value: &str, unit: &str) -> Option<i32> {
    let hours = matches!(unit, "h" | "std" | "stunde" | "stunden" | "hour" | "hours");
    if !hours && !matches!(unit, "min" | "minute" | "minuten" | "minutes") {
        return None;
    }
    let value = value.replace(',', ".");
    let count = match value.as_str() {
        "eine" | "einer" | "one" | "an" | "a" => 1.0,
        "zwei" | "two" => 2.0,
        "drei" | "three" => 3.0,
        "vier" | "four" => 4.0,
        "anderthalb" | "eineinhalb" => 1.5,
        "halbe" | "halben" | "half" => 0.5,
        _ => {
            if let Some((hour, minute)) = value.split_once(':').filter(|_| hours) {
                let (hour, minute) = (hour.parse::<i32>().ok()?, minute.parse::<i32>().ok()?);
                let total = hour.checked_mul(60)?.checked_add(minute)?;
                return (minute < 60 && (1..=MOST_MINUTES).contains(&total)).then_some(total);
            }
            value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
                .then(|| value.parse::<f64>().ok())??
        }
    };
    let total = (count * if hours { 60.0 } else { 1.0 }).round();
    (1.0..=f64::from(MOST_MINUTES))
        .contains(&total)
        .then_some(total as i32)
}

/// Takes the duration out of the words; whether "since" stood before it.
fn take_duration(words: &mut Vec<&str>) -> Option<(i32, bool)> {
    for at in 0..words.len() {
        let word = words[at].to_lowercase();
        let digits = word
            .find(|c: char| c.is_alphabetic())
            .filter(|split| *split > 0);
        let joined = digits.and_then(|split| minutes(&word[..split], &word[split..]));
        let (found, mut length) = match joined {
            Some(found) => (found, 1),
            None => {
                let Some(unit) = words.get(at + 1) else {
                    continue;
                };
                let unit = unit.to_lowercase();
                let Some(found) = minutes(&word, unit.trim_end_matches('.')) else {
                    continue;
                };
                (found, 2)
            }
        };
        let mut from = at;
        let before = |from: usize| from.checked_sub(1).map(|i| words[i].to_lowercase());
        if matches!(before(from).as_deref(), Some("einer" | "eine" | "an" | "a")) {
            (from, length) = (from - 1, length + 1);
        }
        let since = matches!(before(from).as_deref(), Some("seit" | "since" | "for"));
        if since {
            (from, length) = (from - 1, length + 1);
        }
        words.drain(from..from + length);
        return Some((found, since));
    }
    None
}

fn when(word: &str) -> Option<When> {
    let weekday = match word {
        "montag" | "monday" => Weekday::Monday,
        "dienstag" | "tuesday" => Weekday::Tuesday,
        "mittwoch" | "wednesday" => Weekday::Wednesday,
        "donnerstag" | "thursday" => Weekday::Thursday,
        "freitag" | "friday" => Weekday::Friday,
        "samstag" | "saturday" => Weekday::Saturday,
        "sonntag" | "sunday" => Weekday::Sunday,
        _ => {
            return match word {
                "heute" | "today" => Some(When::DaysAgo(0)),
                "gestern" | "yesterday" => Some(When::DaysAgo(1)),
                "vorgestern" => Some(When::DaysAgo(2)),
                _ => date(word).map(When::On).or_else(|| written(word)),
            };
        }
    };
    Some(When::Last(weekday))
}

/// `23.12.` or `23.12.2026`.
fn written(word: &str) -> Option<When> {
    let mut parts = word.split('.');
    let day = parts.next()?.parse::<u8>().ok()?;
    let month = Month::try_from(parts.next()?.parse::<u8>().ok()?).ok()?;
    match (parts.next()?, parts.next()) {
        ("", None) => {
            Date::from_calendar_date(2024, month, day).ok()?;
            Some(When::OfMonth(day, month))
        }
        (year, None) if year.len() == 4 => Some(When::On(
            Date::from_calendar_date(year.parse().ok()?, month, day).ok()?,
        )),
        _ => None,
    }
}

fn take_day(words: &mut Vec<&str>) -> Option<When> {
    let at = words
        .iter()
        .position(|word| when(&word.to_lowercase()).is_some())?;
    let found = when(&words[at].to_lowercase())?;
    let named = at
        .checked_sub(1)
        .is_some_and(|before| matches!(words[before].to_lowercase().as_str(), "am" | "on"))
        && !matches!(found, When::DaysAgo(_));
    let from = if named { at - 1 } else { at };
    words.drain(from..=at);
    Some(found)
}

/// `text` between `prefix` and `suffix` in any letter case, with its own spelling.
fn between<'a>(text: &'a str, lower: &str, prefix: &str, suffix: &str) -> Option<&'a str> {
    (lower.len() == text.len()
        && lower.len() > prefix.len() + suffix.len()
        && lower.starts_with(prefix)
        && lower.ends_with(suffix))
    .then(|| text.get(prefix.len()..text.len() - suffix.len()))?
}

/// The open page sends its record along, "Ich arbeite jetzt daran (SO-00000012)". It is what
/// "daran" means; a sentence that needs no record does not become one about it.
fn on_page(original: &str) -> Option<String> {
    let (said, code) = original.strip_suffix(')')?.rsplit_once(" (")?;
    record(code)?;
    let mut words: Vec<String> = said.split(' ').map(str::to_owned).collect();
    for at in 0..words.len() {
        let word = words[at].to_lowercase();
        if matches!(word.as_str(), "daran" | "hieran" | "dran") {
            words[at] = format!("an {code}");
        } else if matches!(word.as_str(), "this" | "it")
            && at > 0
            && words[at - 1].eq_ignore_ascii_case("on")
        {
            words[at] = code.to_owned();
        }
    }
    Some(words.join(" "))
}

pub(super) fn recognize(original: &str, lower: &str) -> Option<(Command, Language)> {
    if let Some(said) = on_page(original) {
        return recognize(&said, &said.to_lowercase());
    }
    let command = |said, language| Some((Command::WorkingTime(said), language));
    if let Some((_, language)) = STOP.iter().find(|(form, _)| *form == lower) {
        return command(Said::new(Action::Stop), *language);
    }
    if let Some((_, action, language)) = SHOW.iter().find(|(form, ..)| *form == lower) {
        return command(Said::new(*action), *language);
    }
    if let Some((_, language)) = REMOVE.iter().find(|(form, _)| *form == lower) {
        return command(Said::new(Action::Remove), *language);
    }
    for (prefix, suffix, language) in TOTAL {
        if let Some(of) = between(original, lower, prefix, suffix).and_then(record) {
            let of = Some(of);
            return command(
                Said {
                    of,
                    ..Said::new(Action::Total)
                },
                *language,
            );
        }
    }
    let mut words: Vec<&str> = original.split(' ').collect();
    let duration = take_duration(&mut words);
    let day = take_day(&mut words);
    let rest = words.join(" ");
    let low = rest.to_lowercase();
    if duration.is_none_or(|(_, since)| since) && day.is_none() {
        for (prefix, language) in START {
            if let Some(about) = between(&rest, &low, prefix, "").and_then(about) {
                return command(
                    Said {
                        about: Some(about),
                        minutes: duration.map(|(minutes, _)| minutes),
                        ..Said::new(Action::Start)
                    },
                    *language,
                );
            }
        }
    }
    let Some((minutes, false)) = duration else {
        if duration.is_none() && day.is_none() {
            for (prefix, language) in WAS_FOR {
                if let Some(about) = between(&rest, &low, prefix, "").and_then(record) {
                    return command(
                        Said {
                            about: Some(about),
                            past: true,
                            ..Said::new(Action::Correct)
                        },
                        *language,
                    );
                }
            }
        }
        return None;
    };
    let said = |action| Said {
        minutes: Some(minutes),
        day,
        ..Said::new(action)
    };
    if let Some((_, past, language)) = CORRECT.iter().find(|(form, ..)| *form == low) {
        return command(
            Said {
                past: *past,
                ..said(Action::Correct)
            },
            *language,
        );
    }
    for (prefix, suffix, language) in CORRECT_ON {
        if let Some(of) = between(&rest, &low, prefix, suffix).and_then(record) {
            return command(
                Said {
                    of: Some(of),
                    ..said(Action::Correct)
                },
                *language,
            );
        }
    }
    for (prefix, suffix, language, anything) in ADD {
        let Some(text) = between(&rest, &low, prefix, suffix) else {
            continue;
        };
        if let Some(about) = record(text).or_else(|| about(text).filter(|_| *anything)) {
            return command(
                Said {
                    about: Some(about),
                    ..said(Action::Add)
                },
                *language,
            );
        }
    }
    None
}

/// What the model understood; the person confirms it like everything else.
pub(super) fn validate(arguments: &Map<String, Value>) -> Result<Said, InvalidArguments> {
    const KEYS: [&str; 4] = ["action", "record", "minutes", "day"];
    if arguments.keys().any(|key| !KEYS.contains(&key.as_str())) {
        return Err(InvalidArguments);
    }
    let text = |key: &str| match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim()).filter(|text| !text.is_empty())),
        Some(_) => Err(InvalidArguments),
    };
    let action = match text("action")? {
        Some("start") => Action::Start,
        Some("stop") => Action::Stop,
        Some("add") => Action::Add,
        Some("correct") => Action::Correct,
        Some("remove") => Action::Remove,
        _ => return Err(InvalidArguments),
    };
    let named = text("record")?
        .map(|text| {
            // A bare number is an order's.
            order_number(text)
                .map(|number| About::Record(SubjectKind::SalesOrder, number))
                .or_else(|| about(text))
                .ok_or(InvalidArguments)
        })
        .transpose()?;
    let minutes = match arguments.get("minutes") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_i64()
                .and_then(|minutes| i32::try_from(minutes).ok())
                .filter(|minutes| (1..=MOST_MINUTES).contains(minutes))
                .ok_or(InvalidArguments)?,
        ),
    };
    let day = text("day")?
        .map(|day| date(day).map(When::On).ok_or(InvalidArguments))
        .transpose()?;
    let said = Said {
        minutes,
        day,
        past: day.is_some(),
        ..Said::new(action)
    };
    match action {
        Action::Start | Action::Add if named.is_none() => Err(InvalidArguments),
        Action::Add if minutes.is_none() => Err(InvalidArguments),
        Action::Correct if minutes.is_none() && named.is_none() => Err(InvalidArguments),
        // With a duration, the record says which entry; alone, what it was really for.
        Action::Remove => Ok(Said { of: named, ..said }),
        Action::Correct if minutes.is_some() => Ok(Said { of: named, ..said }),
        _ => Ok(Said {
            about: named,
            ..said
        }),
    }
}

fn long(minutes: i64, language: Language) -> String {
    let (hours, minutes) = (minutes / 60, minutes % 60);
    let (h, min) = match language {
        Language::German => ("Std.", "Min."),
        Language::English => ("h", "min"),
    };
    match (hours, minutes) {
        (0, _) => format!("{minutes} {min}"),
        (_, 0) => format!("{hours} {h}"),
        _ => format!("{hours} {h} {minutes} {min}"),
    }
}

fn called(subject: &Subject) -> String {
    let step = subject.step.as_ref().map(|step| step.title.as_str());
    let label = [step, Some(subject.label.as_str())];
    let label: Vec<&str> = (label.into_iter().flatten())
        .filter(|text| !text.is_empty())
        .collect();
    let label = label.join(", ");
    match &subject.number {
        Some(number) if label.is_empty() => number.clone(),
        Some(number) => format!("{number} ({label})"),
        None => label,
    }
}

/// The record a person named by its number, or `None` after saying that there is none.
async fn found(run: &mut Run<'_>, about: &About) -> Result<Option<(Subject, Value)>, StatusCode> {
    let (kind, number) = match about {
        About::Else(label) => {
            // An assembly built beforehand goes by its article number.
            if let Some(sku) = nabs_article_code::normalize(label)
                && let Some(found) = named(run, SubjectKind::Assembly, &sku).await?
            {
                return Ok(Some(found));
            }
            run.say(
                format!("Which order, assembly order, assembly or service case is \"{label}\" about? Tell me its number, for example SO-12."),
                format!("Zu welchem Auftrag, Montageauftrag, Servicefall oder welcher Baugruppe gehört „{label}“? Sag mir die Nummer, zum Beispiel SO-12."),
            );
            return Ok(None);
        }
        About::Record(kind, number) => (*kind, number),
    };
    let found = named(run, kind, number).await?;
    if found.is_none() {
        run.say(
            format!("There is no {number} that you may see."),
            format!("Es gibt kein {number}, das du sehen darfst."),
        );
    }
    Ok(found)
}

async fn named(
    run: &Run<'_>,
    kind: SubjectKind,
    number: &str,
) -> Result<Option<(Subject, Value)>, StatusCode> {
    let named: Named =
        serde_json::from_value(json!({"kind": kind, "number": number})).map_err(|_| UNAVAILABLE)?;
    let subject = match resolve(run.owners, named, run.scope, run.bearer).await {
        Err(StatusCode::FORBIDDEN) if kind == SubjectKind::Assembly => None,
        subject => subject?,
    };
    Ok(subject.map(|subject| {
        let wanted = json!({"kind": kind, "id": subject.id});
        (subject, wanted)
    }))
}

struct Mine {
    store: Store,
    now: OffsetDateTime,
    running: Option<Running>,
}

impl Mine {
    async fn entries(&self, run: &Run<'_>, days: i64) -> Result<Vec<Entry>, StatusCode> {
        let today = nabs_company_day::day(self.now);
        let from = today - Duration::days(days);
        let to = today.next_day().ok_or(UNAVAILABLE)?;
        self.store
            .own(run.scope, &from.to_string(), &to.to_string())
            .await
    }
}

fn ended(run: &mut Run<'_>, mine: &Mine, before: i64) {
    let Some(running) = &mine.running else { return };
    let was = called(&running.subject);
    let minutes = running.minutes(mine.now) - before;
    if minutes >= 12 * 60 {
        run.say(
            format!("{was} has been running since {} and was probably forgotten: afterwards, tell me how long it really was.", running.day),
            format!("{was} läuft seit dem {} und wurde wohl vergessen: Sag mir danach, wie lange es wirklich war.", de_date(&running.day)),
        );
    } else if minutes > 0 {
        run.say(
            format!("{was} ends after {}.", long(minutes, Language::English)),
            format!("{was} endet nach {}.", long(minutes, Language::German)),
        );
    } else if before == 0 {
        run.say(format!("{was} ends."), format!("{was} endet."));
    }
}

fn propose(run: &mut Run<'_>, path: String, body: Value, details: Value) {
    run.prepared = Some(Prepared {
        kind: Kind::WorkingTime,
        path,
        body,
        summary: String::new(),
        details,
    });
}

const PATH: &str = "/v1/workspace/working-time";

pub(super) async fn prepare(run: &mut Run<'_>, said: Said) -> Result<(), StatusCode> {
    let store = run.owners.time().ok_or(UNAVAILABLE)?.clone();
    if !store.used(run.scope).await? {
        run.say(
            "Your company does not record working time. An administrator can switch it on under Administration, Companies.".into(),
            "Deine Firma erfasst keine Arbeitszeit. Ein Administrator kann das in der Administration unter Firmen einschalten.".into(),
        );
        return Ok(());
    }
    let mine = Mine {
        running: store.running(run.scope).await?,
        now: OffsetDateTime::now_utc(),
        store,
    };
    let today = nabs_company_day::day(mine.now);
    let day = match said.day.map(|day| day.date(today)) {
        None => None,
        Some(Some(day)) if day <= today => Some(day),
        Some(_) => {
            run.say(
                "Working time is recorded for today or a day in the past.".into(),
                "Arbeitszeit kannst du für heute oder einen vergangenen Tag erfassen.".into(),
            );
            return Ok(());
        }
    };
    match said.action {
        Action::Start => start(run, &mine, said).await,
        Action::Stop => {
            let Some(running) = &mine.running else {
                run.say(
                    "Nothing is running right now.".into(),
                    "Gerade läuft nichts.".into(),
                );
                return Ok(());
            };
            let stop = json!({"id": running.id});
            ended(run, &mine, 0);
            propose(run, format!("{PATH}:stop"), stop, json!({"action": "stop"}));
            Ok(())
        }
        Action::Add => add(run, said, day.unwrap_or(today), today).await,
        Action::Correct | Action::Remove => correct(run, &mine, said, day).await,
        Action::Now | Action::Today | Action::Week => show(run, &mine, said.action).await,
        Action::Total => total(run, &mine, said).await,
    }
}

async fn start(run: &mut Run<'_>, mine: &Mine, said: Said) -> Result<(), StatusCode> {
    let Some(about) = &said.about else {
        return Err(UNAVAILABLE);
    };
    let Some((subject, wanted)) = found(run, about).await? else {
        return Ok(());
    };
    let name = called(&subject);
    if said.minutes.is_none()
        && let Some(running) = mine
            .running
            .as_ref()
            .filter(|running| running.subject == subject)
    {
        let minutes = running.minutes(mine.now);
        run.say(
            format!(
                "You are already working on {name}, for {}.",
                long(minutes, Language::English)
            ),
            format!(
                "Du arbeitest schon an {name}, seit {}.",
                long(minutes, Language::German)
            ),
        );
        return Ok(());
    }
    let mut body = json!({"id": Uuid::new_v4(), "subject": wanted});
    match said.minutes {
        Some(minutes) => {
            body["minutes"] = json!(minutes);
            run.say(
                format!(
                    "You have been working on {name} for {}.",
                    long(minutes.into(), Language::English)
                ),
                format!(
                    "Du arbeitest seit {} an {name}.",
                    long(minutes.into(), Language::German)
                ),
            );
        }
        None => run.say(
            format!("From now on you work on {name}."),
            format!("Ab jetzt arbeitest du an {name}."),
        ),
    }
    let since = said.minutes.unwrap_or(0).into();
    match mine.running.as_ref() {
        Some(running) if since > 0 && running.subject != subject => {
            let so_far = running.minutes(mine.now);
            if so_far > 0 && so_far <= since {
                let was = called(&running.subject);
                run.say(
                    format!(
                        "The {} on {was} are not recorded, because this began earlier.",
                        long(so_far, Language::English)
                    ),
                    format!(
                        "Die {} an {was} werden nicht erfasst, weil das hier früher begann.",
                        long(so_far, Language::German)
                    ),
                );
            } else {
                ended(run, mine, since);
            }
        }
        _ => ended(run, mine, since),
    }
    propose(
        run,
        format!("{PATH}:start"),
        body,
        json!({"action": "start", "subject": subject, "minutes": said.minutes}),
    );
    Ok(())
}

fn on_day(day: &str, today: Date, language: Language) -> String {
    let shown = match language {
        Language::German => de_date(day),
        Language::English => day.to_owned(),
    };
    match (language, date(day).map(|day| (today - day).whole_days())) {
        (Language::German, Some(0)) => "heute".into(),
        (Language::German, Some(1)) => "gestern".into(),
        (Language::German, _) => format!("am {shown}"),
        (Language::English, Some(0)) => "today".into(),
        (Language::English, Some(1)) => "yesterday".into(),
        (Language::English, _) => format!("on {shown}"),
    }
}

async fn add(run: &mut Run<'_>, said: Said, day: Date, today: Date) -> Result<(), StatusCode> {
    let (Some(about), Some(minutes)) = (&said.about, said.minutes) else {
        return Err(UNAVAILABLE);
    };
    let Some((subject, wanted)) = found(run, about).await? else {
        return Ok(());
    };
    let (name, day) = (called(&subject), day.to_string());
    run.say(
        format!(
            "Record {} on {name}, {}.",
            long(minutes.into(), Language::English),
            on_day(&day, today, Language::English)
        ),
        format!(
            "{} an {name} eintragen, {}.",
            long(minutes.into(), Language::German),
            on_day(&day, today, Language::German)
        ),
    );
    propose(
        run,
        PATH.to_owned(),
        json!({"id": Uuid::new_v4(), "subject": wanted, "minutes": minutes, "day": day}),
        json!({"action": "add", "subject": subject, "minutes": minutes, "day": day}),
    );
    Ok(())
}

/// Whether an entry is the one a person speaks of.
fn meant(subject: &Subject, day: &str, of: Option<&About>, on: Option<Date>) -> bool {
    on.is_none_or(|on| on.to_string() == day)
        && of.is_none_or(|of| match of {
            About::Record(kind, number) => {
                subject.kind == *kind && subject.number.as_deref() == Some(number)
            }
            About::Else(label) => {
                let label = label.to_lowercase();
                subject.label.to_lowercase() == label
                    || (subject.kind == SubjectKind::Assembly
                        && subject.number.as_ref().map(|sku| sku.to_lowercase()) == Some(label))
            }
        })
}

async fn correct(
    run: &mut Run<'_>,
    mine: &Mine,
    said: Said,
    day: Option<Date>,
) -> Result<(), StatusCode> {
    let of = said.of.as_ref();
    let entries = mine.entries(run, CORRECTED_DAYS).await?;
    let ended = entries
        .iter()
        .filter(|entry| meant(&entry.subject, &entry.day, of, day))
        // What was forgotten is asked for first.
        .min_by_key(|entry| entry.minutes.is_some())
        .map(|entry| {
            (
                &entry.id,
                &entry.subject,
                &entry.day,
                entry.minutes.map(i64::from),
                false,
                entry.revision,
            )
        });
    let running = mine
        .running
        .as_ref()
        .filter(|running| meant(&running.subject, &running.day, of, day))
        .map(|running| {
            (
                &running.id,
                &running.subject,
                &running.day,
                Some(running.minutes(mine.now)),
                true,
                running.revision,
            )
        });
    let forgotten = ended
        .as_ref()
        .is_some_and(|(.., minutes, _, _)| minutes.is_none());
    let chosen = if said.past || forgotten {
        ended.or(running)
    } else {
        running.or(ended)
    };
    let Some((id, subject, on, before, runs, revision)) = chosen else {
        run.say(
            "I find no entry of yours that this could mean.".into(),
            "Ich finde keinen Eintrag von dir, der gemeint sein könnte.".into(),
        );
        return Ok(());
    };
    let today = nabs_company_day::day(mine.now);
    let name = called(subject);
    let was = |language| {
        let when = on_day(on, today, language);
        match (before, language) {
            (Some(minutes), _) => format!("{when}, {}", long(minutes, language)),
            (None, Language::German) => format!("{when}, Dauer offen"),
            (None, Language::English) => format!("{when}, duration open"),
        }
    };
    let (was_en, was_de) = (was(Language::English), was(Language::German));
    let mut body = json!({"expected_revision": revision});
    let mut details = json!({
        "entry": {"id": id, "subject": subject, "day": on, "minutes": before, "running": runs},
    });
    if said.action == Action::Remove {
        body["minutes"] = json!(0);
        details["action"] = json!("remove");
        run.say(
            format!("Remove your time on {name} ({was_en})."),
            format!("Deine Zeit an {name} löschen ({was_de})."),
        );
    } else {
        details["action"] = json!("correct");
        if let Some(minutes) = said.minutes {
            body["minutes"] = json!(minutes);
            details["minutes"] = json!(minutes);
            let (en, de) = (
                long(minutes.into(), Language::English),
                long(minutes.into(), Language::German),
            );
            if runs {
                run.say(
                    format!("{name}: {en} so far instead of {was_en}; it keeps running."),
                    format!("{name}: bisher {de} statt {was_de}; es läuft weiter."),
                );
            } else {
                run.say(
                    format!("{name} ({was_en}): change to {en}."),
                    format!("{name} ({was_de}): auf {de} ändern."),
                );
            }
        }
        if let Some(about) = &said.about {
            let Some((other, wanted)) = found(run, about).await? else {
                return Ok(());
            };
            run.say(
                format!("Move {name} ({was_en}) to {}.", called(&other)),
                format!("{name} ({was_de}) auf {} umbuchen.", called(&other)),
            );
            body["subject"] = wanted;
            details["subject"] = json!(other);
        }
    }
    propose(run, format!("{PATH}/{id}/correct"), body, details);
    Ok(())
}

async fn show(run: &mut Run<'_>, mine: &Mine, action: Action) -> Result<(), StatusCode> {
    match &mine.running {
        Some(running) => {
            let (name, minutes) = (called(&running.subject), running.minutes(mine.now));
            run.say(
                format!(
                    "You are working on {name}, for {}.",
                    long(minutes, Language::English)
                ),
                format!(
                    "Du arbeitest an {name}, seit {}.",
                    long(minutes, Language::German)
                ),
            );
        }
        None if action == Action::Now => run.say(
            "Nothing is running right now.".into(),
            "Gerade läuft nichts.".into(),
        ),
        None => {}
    }
    let today = nabs_company_day::day(mine.now);
    let (days, english, german) = if action == Action::Week {
        let days = i64::from(today.weekday().number_days_from_monday());
        (days, "This week", "Diese Woche")
    } else {
        (0, "Today", "Heute")
    };
    let mut entries = mine.entries(run, days).await?;
    // Recorded by somebody east of us, or typed wrongly: not of today.
    entries.retain(|entry| entry.day <= today.to_string());
    let mut sums: Vec<(String, i64)> = Vec::new();
    for entry in &entries {
        let (name, minutes) = (called(&entry.subject), entry.minutes.unwrap_or(0).into());
        match sums.iter_mut().find(|(known, _)| *known == name) {
            Some((_, sum)) => *sum += minutes,
            None => sums.push((name, minutes)),
        }
    }
    if sums.is_empty() {
        run.say(
            format!("{english}, nothing is finished yet."),
            format!("{german} ist noch nichts abgeschlossen."),
        );
    } else {
        let all = sums.iter().map(|(_, minutes)| minutes).sum();
        let list = |language| {
            let list: Vec<_> = sums
                .iter()
                .map(|(name, minutes)| format!("{name} {}", long(*minutes, language)))
                .collect();
            list.join(", ")
        };
        run.say(
            format!(
                "{english} {} finished: {}.",
                long(all, Language::English),
                list(Language::English)
            ),
            format!(
                "{german} {} abgeschlossen: {}.",
                long(all, Language::German),
                list(Language::German)
            ),
        );
    }
    let open = entries
        .iter()
        .filter(|entry| entry.minutes.is_none())
        .count();
    if open > 0 {
        run.say(
            format!("{open} without a duration: tell me how long it was."),
            format!("{open} ohne Dauer: Sag mir, wie lange es war."),
        );
    }
    Ok(())
}

async fn total(run: &mut Run<'_>, mine: &Mine, said: Said) -> Result<(), StatusCode> {
    let Some(about) = &said.of else {
        return Err(UNAVAILABLE);
    };
    let Some((subject, _)) = found(run, about).await? else {
        return Ok(());
    };
    let id = subject.id.clone().ok_or(UNAVAILABLE)?;
    let entries = mine.store.on_record(run.scope, &id).await?;
    let minutes: i64 = entries
        .iter()
        .filter_map(|entry| entry.minutes)
        .map(i64::from)
        .sum();
    let name = called(&subject);
    run.say(
        format!(
            "{} of working time are recorded on {name}.",
            long(minutes, Language::English)
        ),
        format!(
            "Auf {name} sind {} Arbeitszeit erfasst.",
            long(minutes, Language::German)
        ),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(text: &str) -> Option<Said> {
        match recognize(text, &text.to_lowercase())?.0 {
            Command::WorkingTime(said) => Some(said),
            _ => None,
        }
    }

    fn so(number: u32) -> Option<About> {
        Some(About::Record(
            SubjectKind::SalesOrder,
            format!("SO-{number:0>8}"),
        ))
    }

    #[test]
    fn work_starts_until_something_else_is_said() {
        for text in [
            "Ich arbeite jetzt an SO-12",
            "ich arbeite an Auftrag 12",
            "Weiter mit Auftrag 12",
            "I'm working on order 12",
        ] {
            let said = of(text).unwrap();
            assert_eq!((said.action, said.about), (Action::Start, so(12)), "{text}");
        }
        let said = of("Ich arbeite seit 2 Stunden an Montage 7").unwrap();
        assert_eq!(said.minutes, Some(120));
        assert!(matches!(
            said.about,
            Some(About::Record(SubjectKind::AssemblyOrder, _))
        ));
        assert_eq!(
            of("Ich arbeite jetzt an der Werkstatt").unwrap().about,
            Some(About::Else("Werkstatt".into()))
        );
        for text in [
            "Ich arbeite jetzt daran (SO-00000012)",
            "I'm working on this (SO-00000012)",
        ] {
            let said = of(text).unwrap();
            assert_eq!((said.action, said.about), (Action::Start, so(12)), "{text}");
        }
        let said = of("Ich habe 2 Stunden daran gearbeitet (SO-00000012)").unwrap();
        assert_eq!((said.about, said.minutes), (so(12), Some(120)));
        // The open page does not matter here.
        let said = of("Ich arbeite jetzt an der Werkstatt (SO-00000012)").unwrap();
        assert_eq!(said.about, Some(About::Else("Werkstatt".into())));
        let said = of("Das waren nur 50 Minuten (SO-00000012)").unwrap();
        assert_eq!((said.action, said.of), (Action::Correct, None));
        assert_eq!(of("Pause").unwrap().action, Action::Stop);
        assert_eq!(of("Feierabend (SO-00000012)").unwrap().action, Action::Stop);
        assert_eq!(of("Ich arbeite an Auftrag 12 was fehlt mir noch"), None);
    }

    #[test]
    fn time_already_spent_has_a_duration_and_a_day() {
        let said = of("gestern 3 Stunden an SO-12").unwrap();
        assert_eq!(
            (said.action, said.about, said.minutes, said.day),
            (Action::Add, so(12), Some(180), Some(When::DaysAgo(1)))
        );
        for (text, minutes) in [
            ("Ich habe heute 2,5 h an SO-12 gearbeitet", 150),
            ("1:30 Stunden auf Auftrag 12", 90),
            ("45 min on order 12", 45),
            ("Buche eine halbe Stunde auf Auftrag 12", 30),
            ("anderthalb Stunden für Auftrag 12", 90),
            ("Trage 2h auf Auftrag 12 ein", 120),
        ] {
            let said = of(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!(
                (said.action, said.about, said.minutes),
                (Action::Add, so(12), Some(minutes)),
                "{text}"
            );
        }
        // Not working time.
        assert_eq!(of("Lieferzeit 3 Stunden für Schrauben"), None);
        assert_eq!(of("bestand von NM-1000"), None);
    }

    #[test]
    fn corrections_are_one_sentence() {
        let said = of("Mach 2 Stunden draus").unwrap();
        assert_eq!(
            (said.action, said.minutes, said.past),
            (Action::Correct, Some(120), false)
        );
        assert!(of("Das waren nur 45 Minuten").unwrap().past);
        assert_eq!(of("Das war SO-13").unwrap().about, so(13));
        let said = of("Korrigiere Auftrag 12 auf 2 Stunden").unwrap();
        assert_eq!((said.of, said.minutes), (so(12), Some(120)));
        assert_eq!(
            of("Lösche den letzten Zeiteintrag").unwrap().action,
            Action::Remove
        );
    }

    #[test]
    fn days_lie_in_the_past() {
        let today = date("2026-12-24").unwrap();
        let on = |day: &str| when(day).unwrap().date(today).unwrap().to_string();
        assert_eq!(on("montag"), "2026-12-21");
        assert_eq!(on("23.12."), "2026-12-23");
        assert_eq!(on("30.12."), "2025-12-30");
        assert_eq!(on("vorgestern"), "2026-12-22");
    }

    #[test]
    fn the_model_names_the_step_and_what_it_needs() {
        let of = |value: Value| validate(value.as_object().unwrap());
        let said = of(json!({"action": "start", "record": "SO-12"})).unwrap();
        assert_eq!(said.about, so(12));
        let said = of(json!({"action": "correct", "record": "12", "minutes": 90})).unwrap();
        assert_eq!((said.of, said.about), (so(12), None));
        for bad in [
            json!({"action": "start"}),
            json!({"action": "add", "record": "SO-12"}),
            json!({"action": "correct"}),
            json!({"action": "add", "record": "SO-12", "minutes": 5000}),
            json!({"action": "add", "record": "SO-12", "minutes": 5, "person": "x"}),
        ] {
            assert!(of(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn durations_are_said_as_people_read_them() {
        assert_eq!(long(84, Language::German), "1 Std. 24 Min.");
        assert_eq!(long(45, Language::English), "45 min");
        assert_eq!(long(120, Language::German), "2 Std.");
    }
}
