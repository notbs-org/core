//! When goods can be delivered (#685): "When can we deliver 2x NM-1000?", "When can we
//! deliver quotation 12?" and "When can we deliver order 42?". Procurement proposes the date
//! from stock, open purchase orders and lead times; the answer names every source. For an
//! order the assistant also prepares setting the order's existing delivery date to that day,
//! which a person confirms. "Can we deliver order 42 on Friday?" compares that date with the
//! day asked and names what holds the order up: a late purchase order, or an assembly order
//! waiting for its last part. Asking reserves and orders nothing.
use super::{
    actions::{Kind, Prepared, Shape, order_entry, quotation_number, without_pieces},
    process::{Article, Language, Run, chosen, days, de_date, de_day, part, quantity, text},
    tools::{Outcome, Tool},
};
use crate::workspace::intent;
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;
use time::{Date, Month, Weekday};
use uuid::Uuid;

const MAX_QUANTITY: u32 = 1_000_000;

/// Questions about pieces of an article or a quotation: the prefix, the suffix and the language.
const QUESTION: &[Shape] = &[
    ("when can we deliver ", "", Language::English),
    ("when could we deliver ", "", Language::English),
    ("by when can we deliver ", "", Language::English),
    ("when can we ship ", "", Language::English),
    ("what delivery date can we give for ", "", Language::English),
    (
        "what delivery date can we promise for ",
        "",
        Language::English,
    ),
    ("bis wann können wir ", " liefern", Language::German),
    ("wann können wir ", " liefern", Language::German),
    ("wann könnten wir ", " liefern", Language::German),
    (
        "welchen liefertermin können wir für ",
        " nennen",
        Language::German,
    ),
];

/// The same question about a Sales order, which prepares setting its delivery date.
pub(super) const ORDER: &[Shape] = &[
    ("when can we deliver order ", "", Language::English),
    ("when could we deliver order ", "", Language::English),
    ("by when can we deliver order ", "", Language::English),
    ("when can we ship order ", "", Language::English),
    ("propose a delivery date for order ", "", Language::English),
    ("suggest a delivery date for order ", "", Language::English),
    ("bis wann können wir auftrag ", " liefern", Language::German),
    ("wann können wir auftrag ", " liefern", Language::German),
    ("wann könnten wir auftrag ", " liefern", Language::German),
    (
        "schlage einen liefertermin für auftrag ",
        " vor",
        Language::German,
    ),
    (
        "liefertermin für auftrag ",
        " vorschlagen",
        Language::German,
    ),
    // The number alone says that it is an order.
    ("when can we deliver so-", "", Language::English),
    ("when can we ship so-", "", Language::English),
    ("propose a delivery date for so-", "", Language::English),
    ("wann können wir so-", " liefern", Language::German),
    ("liefertermin für so-", " vorschlagen", Language::German),
];

pub(super) enum Asked<'a> {
    /// A count and the article as the person wrote it.
    Article(u32, &'a str),
    Quotation(String),
}

/// `2x NM-1000`, `2 × "Motor 24V"`, `2 pieces of NM-1000`, or `quotation 12`. A question about
/// an order is left to the command recognizer.
pub(super) fn question<'a>(original: &'a str, lower: &str) -> Option<(Asked<'a>, Language)> {
    if lower.len() != original.len() {
        return None;
    }
    let (start, end, language) = QUESTION.iter().find_map(|(prefix, suffix, language)| {
        let rest = lower.strip_prefix(prefix)?.strip_suffix(suffix)?;
        (!rest.trim().is_empty()).then(|| (prefix.len(), lower.len() - suffix.len(), *language))
    })?;
    let rest = original.get(start..end)?.trim();
    let lower_rest = rest.to_lowercase();
    for order in ["order ", "sales order ", "auftrag ", "kundenauftrag "] {
        if lower_rest.starts_with(order) {
            return None;
        }
    }
    for quotation in ["quotation ", "quote ", "angebot "] {
        if let Some(number) = lower_rest.strip_prefix(quotation) {
            let number = number.trim();
            let number = number.strip_prefix("nr. ").unwrap_or(number);
            return Some((Asked::Quotation(quotation_number(number)?), language));
        }
    }
    let (count, item) = rest.split_once(char::is_whitespace)?;
    let count = count.strip_suffix(['x', 'X', '×']).unwrap_or(count);
    let quantity: u32 = count.parse().ok()?;
    if !(1..=MAX_QUANTITY).contains(&quantity) || quantity.to_string() != count {
        return None;
    }
    let item = without_pieces(item.trim_start());
    (!item.is_empty()).then_some((Asked::Article(quantity, item), language))
}

/// The goods lines a date needs, from Sales lines: services (in hours) need no material.
fn goods(lines: &Value) -> Vec<Value> {
    lines
        .as_array()
        .into_iter()
        .flatten()
        .filter(|line| line["quantity"]["unit"] == "EA")
        .filter_map(|line| {
            Some(json!({
                "sku": text(&line["sku"])?,
                "product_revision": line["product_revision"].as_str(),
                "quantity": line["quantity"],
            }))
        })
        .collect()
}

/// Asks Procurement; `None` after explaining why there is no answer.
async fn dates(run: &mut Run<'_>, lines: Vec<Value>) -> Result<Option<Value>, StatusCode> {
    let (outcome, proposal) = run
        .read(Tool::DeliveryDate, json!({"lines": lines}))
        .await?;
    match outcome {
        Outcome::Found => Ok(Some(proposal)),
        Outcome::Forbidden => {
            run.refused(super::process::PURCHASE_ORDERS);
            Ok(None)
        }
        _ => {
            run.say(
                "Procurement could not date these lines.".to_owned(),
                "Der Einkauf konnte diese Positionen nicht terminieren.".to_owned(),
            );
            Ok(None)
        }
    }
}

/// Assembly order numbers by id, where Manufacturing named them.
type Names = HashMap<String, String>;

/// One source of a line, as `1 EA from stock` or `2 EA on PO-00000007 (confirmed 2027-01-05)`.
fn source(row: &Value, names: &Names) -> Option<(String, String)> {
    let amount = quantity(&row["quantity"])?;
    let date = text(&row["date"])?;
    let de = de_date(date);
    Some(match text(&row["source"])? {
        "reserved" => (format!("{amount} reserved"), format!("{amount} reserviert")),
        "stock" => (
            format!("{amount} from stock"),
            format!("{amount} aus dem Lager"),
        ),
        "purchase_order" => {
            let number = text(&row["purchase_order_number"]).unwrap_or("an issued purchase order");
            if let Some(due) = text(&row["was_due"]) {
                return Some((
                    format!("{amount} on {number} (was due on {due}, not here yet)"),
                    format!(
                        "{amount} aus {number} (war am {} fällig, noch nicht da)",
                        de_date(due)
                    ),
                ));
            }
            let (english, german) = if row["date_basis"] == "confirmed" {
                ("confirmed", "bestätigt")
            } else {
                ("expected", "erwartet")
            };
            (
                format!("{amount} on {number} ({english} {date})"),
                format!("{amount} aus {number} ({german} {de})"),
            )
        }
        // In an open assembly order, or one the company still has to start.
        kind @ ("assembly" | "build") => {
            let (days, tage) = days(row["lead_time_days"].as_u64()?);
            let parts = text(&row["parts_date"])?;
            let parts_de = de_date(parts);
            let latest = &row["latest_part"];
            let sku = text(&latest["sku"]).unwrap_or("?");
            let (english, german) = match text(&latest["purchase_order_number"]) {
                Some(number) if let Some(due) = text(&latest["was_due"]) => (
                    format!("on {number}, was due on {due}, not here yet"),
                    format!(
                        "auf {number}, war am {} fällig, noch nicht da",
                        de_date(due)
                    ),
                ),
                Some(number) if latest["date_basis"] == "confirmed" => (
                    format!("confirmed on {number} for {parts}"),
                    format!("auf {number} bestätigt für {parts_de}"),
                ),
                Some(number) => (
                    format!("expected on {number} on {parts}"),
                    format!("auf {number} erwartet am {parts_de}"),
                ),
                None => match latest["supply"].as_str() {
                    Some("own_build") => (
                        "built in-house, date open".to_owned(),
                        "Eigenfertigung, Termin offen".to_owned(),
                    ),
                    Some("to_order") => (
                        format!("not ordered yet, there on {parts} if ordered today"),
                        format!("noch nicht bestellt, bei Bestellung heute da am {parts_de}"),
                    ),
                    Some(_) => ("in stock".to_owned(), "auf Lager".to_owned()),
                    None => (format!("there on {parts}"), format!("da am {parts_de}")),
                },
            };
            if kind == "build" {
                return Some((
                    format!(
                        "{amount} to build ourselves by {date}; the last part it needs is {sku} ({english}), then {days} of assembly"
                    ),
                    format!(
                        "{amount} selbst bauen bis {de}; das letzte Teil dafür ist {sku} ({german}), danach {tage} Montage"
                    ),
                ));
            }
            let name = text(&row["assembly_order_id"]).and_then(|id| names.get(id));
            let order = name.map_or("an assembly order", String::as_str);
            let order_de = name.map_or("einem Montageauftrag", String::as_str);
            (
                format!(
                    "{amount} still in assembly in {order}, by calculation ready on {date}; the last part it needs is {sku} ({english}), then {days} of assembly"
                ),
                format!(
                    "{amount} noch in Montage in {order_de}, rechnerisch fertig am {de}; das letzte Teil dafür ist {sku} ({german}), danach {tage} Montage"
                ),
            )
        }
        "new_purchase" => {
            let supplier = text(&row["supplier"]["name"]).unwrap_or("?");
            let (days, tage) = days(row["lead_time_days"].as_u64()?);
            (
                format!(
                    "{amount} to buy from {supplier}, not ordered yet ({days} lead time, there on {date} if ordered today)"
                ),
                format!(
                    "{amount} zukaufen bei {supplier}, noch nicht bestellt ({tage} Lieferzeit, bei Bestellung heute da am {de})"
                ),
            )
        }
        _ => return None,
    })
}

fn reason(code: Option<&str>) -> (&'static str, &'static str) {
    match code {
        Some("no_lead_time") => (
            "the article has no preferred supplier with a lead time",
            "der Artikel hat keinen Vorzugslieferanten mit Lieferzeit",
        ),
        Some("supplier_unavailable") => (
            "its preferred supplier is no longer a supplier",
            "sein Vorzugslieferant ist kein Lieferant mehr",
        ),
        Some("unknown_article") => ("there is no such article", "es gibt keinen solchen Artikel"),
        Some("component_undated") => (
            "a component of its assembly has no date",
            "ein Bauteil seiner Montage hat keinen Termin",
        ),
        Some("parts_undated") => (
            "a part it is built from has no date",
            "ein Teil, aus dem ihr ihn baut, hat keinen Termin",
        ),
        _ => ("it cannot be known yet", "das ist noch nicht bekannt"),
    }
}

/// Whether the date counts on goods nobody has ordered yet.
fn unordered(proposal: &Value) -> bool {
    proposal["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|line| {
            let some = |key: &str| line[key].as_array().into_iter().flatten();
            some("sources").any(|source| source["source"] == "new_purchase")
                || some("missing_parts").next().is_some()
        })
}

/// Whether the date counts on a purchase order that should have arrived already.
fn overdue(proposal: &Value) -> bool {
    proposal["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|line| line["sources"].as_array().into_iter().flatten())
        .any(|source| {
            [&source["was_due"], &source["latest_part"]["was_due"]]
                .into_iter()
                .any(Value::is_string)
        })
}

/// The date and its sources, line by line.
fn say_lines(run: &mut Run<'_>, proposal: &Value, names: &Names) {
    let mut english = Vec::new();
    let mut german = Vec::new();
    for line in proposal["lines"].as_array().into_iter().flatten() {
        let amount = quantity(&line["quantity"]).map_or_else(String::new, |q| format!("{q} "));
        let name = match text(&line["name"]) {
            Some(name) => format!("{amount}{} {name}", part(line)),
            None => format!("{amount}{}", part(line)),
        };
        match text(&line["delivery_date"]) {
            Some(date) => {
                let (en, de): (Vec<_>, Vec<_>) = line["sources"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|row| source(row, names))
                    .unzip();
                english.push(format!("{name}: {date} ({})", en.join(", ")));
                german.push(format!("{name}: {} ({})", de_date(date), de.join(", ")));
            }
            None => {
                let (en, de) = reason(text(&line["unknown"]));
                english.push(format!("{name}: no date, {en}"));
                german.push(format!("{name}: kein Termin, {de}"));
            }
        }
        let parts: Vec<String> = line["missing_parts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| Some(format!("{} {}", quantity(&row["missing"])?, part(row))))
            .collect();
        if !parts.is_empty() {
            let parts = parts.join(", ");
            english.push(format!("not ordered yet for it: {parts}"));
            german.push(format!("dafür noch nicht bestellt: {parts}"));
        }
    }
    if !english.is_empty() {
        run.say(
            format!("{}.", english.join("; ")),
            format!("{}.", german.join("; ")),
        );
    }
    if overdue(proposal) {
        run.say(
            "Overdue goods are counted as if they came today; ask the supplier for a new date."
                .to_owned(),
            "Überfällige Ware ist so gerechnet, als käme sie heute; frage beim Lieferanten nach einem neuen Termin."
                .to_owned(),
        );
    }
}

/// The date and its sources, line by line. Returns the proposed date, if there is one.
fn say_dates(run: &mut Run<'_>, proposal: &Value) -> Option<String> {
    say_lines(run, proposal, &Names::new());
    let date = text(&proposal["delivery_date"]).map(str::to_owned);
    match &date {
        Some(date) if unordered(proposal) => run.say(
            format!("Earliest delivery date if we order today: {date}. Asking reserved and ordered nothing."),
            format!(
                "Frühester Liefertermin, wenn wir heute bestellen: {}. Die Frage hat nichts reserviert oder bestellt.",
                de_date(date)
            ),
        ),
        Some(date) => run.say(
            format!("Earliest delivery date: {date}. Asking reserved and ordered nothing."),
            format!(
                "Frühester Liefertermin: {}. Die Frage hat nichts reserviert oder bestellt.",
                de_date(date)
            ),
        ),
        None => run.say(
            "No delivery date can be given until every line has one; it is not guessed."
                .to_owned(),
            "Ein Liefertermin lässt sich erst nennen, wenn jede Position einen hat; er wird nicht geschätzt."
                .to_owned(),
        ),
    }
    date
}

/// "When can we deliver 2x NM-1000?"
pub(super) async fn for_article(
    run: &mut Run<'_>,
    count: u32,
    article: Article,
) -> Result<(), StatusCode> {
    if !run.granted.contains(&Tool::DeliveryDate.catalog()) {
        return Err(StatusCode::FORBIDDEN);
    }
    let sku = match article {
        Article::Sku(sku) => sku,
        Article::Name(wanted) => {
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
            text(&row["sku"])
                .and_then(intent::sku)
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        }
    };
    let line = json!({"sku": sku, "quantity": {"value": count.to_string(), "unit": "EA"}});
    if let Some(proposal) = dates(run, vec![line]).await? {
        say_dates(run, &proposal);
    }
    Ok(())
}

/// "When can we deliver quotation 12?" The date is for the order the quotation becomes.
pub(super) async fn for_quotation(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    if !run.granted.contains(&Tool::DeliveryDate.catalog()) {
        return Err(StatusCode::FORBIDDEN);
    }
    let (outcome, page) = run
        .read(Tool::QuotationByNumber, json!({"quotation_number": number}))
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::QUOTATIONS);
            return Ok(());
        }
        _ => {
            run.say(
                format!("There is no quotation {number} that you may see."),
                format!("Es gibt kein Angebot {number}, das du sehen darfst."),
            );
            return Ok(());
        }
    }
    let lines = goods(&page["items"][0]["offer"]["lines"]);
    if lines.is_empty() {
        run.say(
            format!("Quotation {number} has only services; they need no material."),
            format!("Angebot {number} enthält nur Dienstleistungen; sie brauchen kein Material."),
        );
        return Ok(());
    }
    if let Some(proposal) = dates(run, lines).await?
        && say_dates(run, &proposal).is_some()
    {
        run.say(
            "Use it as the delivery date when the quotation becomes an order.".to_owned(),
            "Er kann beim Umwandeln des Angebots in einen Auftrag als Liefertermin dienen."
                .to_owned(),
        );
    }
    Ok(())
}

/// Procurement's date for an order: of its open lines once confirmed, else of its goods lines.
/// `None` after explaining why there is none.
async fn order_proposal(
    run: &mut Run<'_>,
    number: &str,
    order: &Value,
    id: Uuid,
) -> Result<Option<Value>, StatusCode> {
    if text(&order["fulfillment"]["status"]) == Some("shipped") {
        run.say(
            format!("Order {number} has already been delivered completely; no date is open."),
            format!(
                "Auftrag {number} ist schon vollständig geliefert; ein Termin ist nicht mehr offen."
            ),
        );
        return Ok(None);
    }
    let status = text(&order["status"]).unwrap_or("?");
    match status {
        "confirmed" => {
            let (outcome, proposal) = run
                .read(Tool::OrderDeliveryDate, json!({"order_id": id}))
                .await?;
            match outcome {
                Outcome::Found => Ok(Some(proposal)),
                Outcome::Forbidden => {
                    run.refused(super::process::PURCHASE_ORDERS);
                    Ok(None)
                }
                _ => {
                    run.say(
                        format!("Inventory has no open lines of order {number}."),
                        format!("Das Lager kennt keine offenen Positionen von Auftrag {number}."),
                    );
                    Ok(None)
                }
            }
        }
        "draft" => {
            let lines = match order["lines"].as_array() {
                Some(_) => goods(&order["lines"]),
                None => goods(&json!([order["line"]])),
            };
            if lines.is_empty() {
                run.say(
                    format!("Order {number} has only services; they need no material."),
                    format!(
                        "Auftrag {number} enthält nur Dienstleistungen; sie brauchen kein Material."
                    ),
                );
                return Ok(None);
            }
            dates(run, lines).await
        }
        _ => {
            run.say(
                format!("Order {number} is {status}; there is nothing to deliver."),
                format!("Auftrag {number} ist {status}; es ist nichts zu liefern."),
            );
            Ok(None)
        }
    }
}

/// A day in a question: a weekday (the next one, today included), today, tomorrow or a date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Day {
    Weekday(Weekday),
    Today,
    Tomorrow,
    Date(Date),
    /// Day and month: this year, or next year once it has passed.
    OfMonth(u8, Month),
}

impl Day {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let text = ["the ", "den ", "dem "]
            .iter()
            .find_map(|article| text.strip_prefix(article))
            .unwrap_or(text);
        let weekday = match text {
            "monday" | "montag" => Some(Weekday::Monday),
            "tuesday" | "dienstag" => Some(Weekday::Tuesday),
            "wednesday" | "mittwoch" => Some(Weekday::Wednesday),
            "thursday" | "donnerstag" => Some(Weekday::Thursday),
            "friday" | "freitag" => Some(Weekday::Friday),
            "saturday" | "samstag" | "sonnabend" => Some(Weekday::Saturday),
            "sunday" | "sonntag" => Some(Weekday::Sunday),
            _ => None,
        };
        if let Some(weekday) = weekday {
            return Some(Self::Weekday(weekday));
        }
        match text {
            "today" | "heute" => return Some(Self::Today),
            "tomorrow" | "morgen" => return Some(Self::Tomorrow),
            _ => {}
        }
        let number = |part: &str, len: std::ops::RangeInclusive<usize>| {
            (len.contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit()))
                .then(|| part.parse::<u16>().ok())
                .flatten()
        };
        let month = |value: u16| Month::try_from(u8::try_from(value).ok()?).ok();
        // 2026-12-25
        let parts: Vec<&str> = text.split('-').collect();
        if let [year, m, d] = parts[..] {
            let date = Date::from_calendar_date(
                i32::from(number(year, 4..=4)?),
                month(number(m, 2..=2)?)?,
                u8::try_from(number(d, 2..=2)?).ok()?,
            )
            .ok()?;
            return Some(Self::Date(date));
        }
        // 25.12.2026 or 25.12.
        let parts: Vec<&str> = text.split('.').collect();
        match parts[..] {
            [d, m, ""] => {
                let (d, m) = (
                    u8::try_from(number(d, 1..=2)?).ok()?,
                    month(number(m, 1..=2)?)?,
                );
                // A day that exists in some year.
                Date::from_calendar_date(2024, m, d).ok()?;
                Some(Self::OfMonth(d, m))
            }
            [d, m, year] => Date::from_calendar_date(
                i32::from(number(year, 4..=4)?),
                month(number(m, 1..=2)?)?,
                u8::try_from(number(d, 1..=2)?).ok()?,
            )
            .ok()
            .map(Self::Date),
            _ => None,
        }
    }

    /// The calendar day meant on `today`.
    fn on(self, today: Date) -> Option<Date> {
        match self {
            Self::Today => Some(today),
            Self::Tomorrow => today.next_day(),
            Self::Date(date) => Some(date),
            Self::Weekday(weekday) => {
                let mut day = today;
                while day.weekday() != weekday {
                    day = day.next_day()?;
                }
                Some(day)
            }
            Self::OfMonth(d, m) => {
                let this = Date::from_calendar_date(today.year(), m, d).ok();
                match this {
                    Some(date) if date >= today => Some(date),
                    _ => Date::from_calendar_date(today.year() + 1, m, d).ok(),
                }
            }
        }
    }
}

/// "Can we deliver order 42 on Friday?": the prefix, what may join the number and the day, the
/// suffix and the language.
const ON_DAY: &[(&str, &[&str], &str, Language)] = &[
    (
        "can we deliver order ",
        &["on ", "by "],
        "",
        Language::English,
    ),
    (
        "could we deliver order ",
        &["on ", "by "],
        "",
        Language::English,
    ),
    ("can we ship order ", &["on ", "by "], "", Language::English),
    (
        "can order ",
        &[
            "be delivered on ",
            "be delivered by ",
            "ship on ",
            "ship by ",
        ],
        "",
        Language::English,
    ),
    (
        "können wir auftrag ",
        &["am ", "bis zum ", "bis "],
        " liefern",
        Language::German,
    ),
    (
        "könnten wir auftrag ",
        &["am ", "bis zum ", "bis "],
        " liefern",
        Language::German,
    ),
    (
        "kann auftrag ",
        &["am ", "bis zum ", "bis "],
        " geliefert werden",
        Language::German,
    ),
];

/// "Can we deliver order 42 on Friday?" in lower case: the order number and the day.
pub(super) fn on_day(lower: &str) -> Option<(String, Day, Language)> {
    ON_DAY.iter().find_map(|(prefix, joins, suffix, language)| {
        let rest = lower.strip_prefix(prefix)?.strip_suffix(suffix)?;
        let rest = rest.strip_prefix("nr. ").unwrap_or(rest);
        let (number, rest) = rest.split_once(' ')?;
        let day = joins
            .iter()
            .find_map(|join| rest.strip_prefix(join))
            .and_then(Day::parse)?;
        Some((super::tools::order_number(number)?, day, *language))
    })
}

fn weekday_name(day: Date, language: Language) -> &'static str {
    let index = usize::from(day.weekday().number_days_from_monday());
    match language {
        Language::English => [
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
            "Sunday",
        ][index],
        Language::German => [
            "Montag",
            "Dienstag",
            "Mittwoch",
            "Donnerstag",
            "Freitag",
            "Samstag",
            "Sonntag",
        ][index],
    }
}

/// The assembly orders a proposal names, by number, read from Manufacturing.
async fn assembly_names(
    run: &mut Run<'_>,
    proposal: &Value,
    order: Uuid,
) -> Result<Names, StatusCode> {
    let assembled = proposal["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|line| line["sources"].as_array().into_iter().flatten())
        .any(|source| source["source"] == "assembly");
    if !assembled || !run.owners.serves(Tool::AssemblyOrders.owner()) {
        return Ok(Names::new());
    }
    let (outcome, page) = run
        .read(Tool::AssemblyOrders, json!({"sales_order_id": order}))
        .await?;
    if outcome != Outcome::Found {
        return Ok(Names::new());
    }
    Ok(page["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            Some((
                text(&item["id"])?.to_owned(),
                text(&item["assembly_order_number"])?.to_owned(),
            ))
        })
        .collect())
}

/// "Can we deliver order 42 on Friday?": yes or no from Procurement's date for the order, with
/// every line's date and what it comes from, and the next step when it is no.
pub(super) async fn order_on_day(
    run: &mut Run<'_>,
    number: &str,
    day: Day,
) -> Result<(), StatusCode> {
    if !run.granted.contains(&Tool::OrderDeliveryDate.catalog()) {
        return Err(StatusCode::FORBIDDEN);
    }
    let today = nabs_company_day::today();
    let asked = day.on(today).ok_or(StatusCode::BAD_REQUEST)?;
    let Some(order) = order_entry(run, number).await? else {
        return Ok(());
    };
    let id = order["id"]
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok())
        .filter(|id| !id.is_nil())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let Some(proposal) = order_proposal(run, number, &order, id).await? else {
        return Ok(());
    };
    let names = assembly_names(run, &proposal, id).await?;
    let (en_day, de_day) = (
        format!("{} {asked}", weekday_name(asked, Language::English)),
        de_day(asked),
    );
    let earliest = text(&proposal["delivery_date"]);
    match earliest {
        Some(date) if date <= asked.to_string().as_str() && unordered(&proposal) => run.say(
            format!("Only if we order today: order {number} can then be delivered on {en_day}, everything is expected by {date}."),
            format!("Nur wenn wir heute bestellen: Dann kann Auftrag {number} am {de_day} geliefert werden, alles ist rechnerisch bis {} da.", de_date(date)),
        ),
        Some(date) if date <= asked.to_string().as_str() && overdue(&proposal) => run.say(
            format!("Only if the overdue goods come today: order {number} can then be delivered on {en_day}, everything is expected by {date}."),
            format!("Nur wenn die überfällige Ware heute kommt: Dann kann Auftrag {number} am {de_day} geliefert werden, alles ist rechnerisch bis {} da.", de_date(date)),
        ),
        Some(date) if date <= asked.to_string().as_str() => run.say(
            format!("Yes. Order {number} can be delivered on {en_day}: everything is there by {date}."),
            format!("Ja. Auftrag {number} kann am {de_day} geliefert werden: alles ist bis {} da.", de_date(date)),
        ),
        Some(date) => run.say(
            format!("No. Order {number} can be delivered on {date} at the earliest, after {en_day}."),
            format!("Nein. Auftrag {number} kann frühestens am {} geliefert werden, nach {de_day}.", de_date(date)),
        ),
        None => run.say(
            format!("Order {number} cannot be dated yet, so {en_day} cannot be promised."),
            format!("Auftrag {number} lässt sich noch nicht terminieren; {de_day} kann nicht zugesagt werden."),
        ),
    }
    say_lines(run, &proposal, &names);
    if let Some(agreed) = text(&order["delivery_date"]) {
        run.say(
            format!("The order records {agreed} as its delivery date."),
            format!("Im Auftrag eingetragen ist der {}.", de_date(agreed)),
        );
    }
    if let Some(date) = earliest.filter(|date| *date > asked.to_string().as_str()) {
        run.say(
            format!(
                "Next: propose {date} to the customer (\"Propose a delivery date for order {number}\") or ask the supplier to deliver earlier. Asking changed nothing."
            ),
            format!(
                "Nächster Schritt: dem Kunden den {} vorschlagen („Liefertermin für Auftrag {number} vorschlagen“) oder den Lieferanten um frühere Lieferung bitten. Die Frage hat nichts geändert.",
                de_date(date)
            ),
        );
    }
    Ok(())
}

/// The date part of "Wie ist der Stand von Auftrag 42 und wann können wir liefern?": the earliest date with its sources and the order's one. Prepares nothing.
pub(super) async fn order_date(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    if !run.granted.contains(&Tool::OrderDeliveryDate.catalog()) {
        return Ok(());
    }
    let Some(order) = order_entry(run, number).await? else {
        return Ok(());
    };
    let id = order["id"]
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok())
        .filter(|id| !id.is_nil())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let Some(proposal) = order_proposal(run, number, &order, id).await? else {
        return Ok(());
    };
    let names = assembly_names(run, &proposal, id).await?;
    let earliest = text(&proposal["delivery_date"]);
    let agreed = text(&order["delivery_date"]);
    let (if_ordered, wenn_bestellt) = if unordered(&proposal) {
        (" if we order today", ", wenn wir heute bestellen")
    } else {
        ("", "")
    };
    // The decision first: whether the order's date holds. It is what the customer asked for or
    // what was agreed; the order does not say which, so it is never called promised.
    match (earliest, agreed) {
        (Some(date), Some(agreed)) if date > agreed => {
            let late = super::conversation::days(agreed, date).unwrap_or(1);
            let (days, tage) = days(late.unsigned_abs());
            run.say(
                format!("The delivery date {agreed} of {number} cannot be kept: {date} is the earliest{if_ordered}, {days} later."),
                format!(
                    "Der Liefertermin {} von {number} ist nicht zu halten: frühestens {}{wenn_bestellt}, {tage} später.",
                    de_date(agreed),
                    de_date(date)
                ),
            );
        }
        (Some(date), Some(agreed)) => run.say(
            format!("The delivery date {agreed} of {number} can be kept: by calculation everything is ready to ship on {date}{if_ordered}."),
            format!(
                "Der Liefertermin {} von {number} ist zu halten: Rechnerisch ist alles am {} versandbereit{wenn_bestellt}.",
                de_date(agreed),
                de_date(date)
            ),
        ),
        (Some(date), None) => run.say(
            format!("{number} can be delivered on {date} at the earliest{if_ordered}."),
            format!(
                "{number} ist frühestens am {} lieferbar{wenn_bestellt}.",
                de_date(date)
            ),
        ),
        (None, _) => run.say(
            format!("{number} cannot be dated yet; no date is guessed."),
            format!("{number} lässt sich noch nicht terminieren; es wird kein Termin geschätzt."),
        ),
    }
    // Then what decides it: the latest line, or the ones without a date.
    let mut deciding = proposal.clone();
    if let Some(lines) = deciding["lines"].as_array_mut() {
        lines.retain(|line| text(&line["delivery_date"]) == earliest);
        lines.truncate(2);
        for line in lines {
            if let Some(sources) = line["sources"].as_array_mut() {
                sources.retain(|source| text(&source["date"]) == earliest);
                sources.truncate(1);
            }
            if let Some(line) = line.as_object_mut() {
                line.remove("missing_parts");
            }
        }
    }
    say_lines(run, &deciding, &names);
    Ok(())
}

/// "When can we deliver order 42?": the date, and with `propose` a prepared change of the
/// order's delivery date to it.
pub(super) async fn prepare_order(
    run: &mut Run<'_>,
    number: &str,
    propose: bool,
) -> Result<(), StatusCode> {
    let Some(order) = order_entry(run, number).await? else {
        return Ok(());
    };
    let id = order["id"]
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok())
        .filter(|id| !id.is_nil())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let revision = order["revision"]
        .as_u64()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let Some(proposal) = order_proposal(run, number, &order, id).await? else {
        return Ok(());
    };
    let Some(date) = say_dates(run, &proposal) else {
        return Ok(());
    };
    let current = text(&order["delivery_date"]);
    if current == Some(date.as_str()) {
        run.say(
            format!("Order {number} already has this delivery date."),
            format!("Auftrag {number} hat diesen Liefertermin bereits."),
        );
        return Ok(());
    }
    if text(&order["fulfillment"]["status"]).is_some_and(|status| status != "not_shipped") {
        run.say(
            format!("Something of order {number} has shipped; Sales keeps its delivery date."),
            format!(
                "Von Auftrag {number} ist schon etwas geliefert; Sales behält den Liefertermin."
            ),
        );
        return Ok(());
    }
    if !propose {
        let list = Kind::OrderDeliveryDate
            .catalog()
            .permissions()
            .iter()
            .copied()
            .filter(|permission| run.denied.contains(permission))
            .collect::<Vec<_>>();
        run.say(
            format!(
                "You may not change the delivery date of orders; you are missing {}.",
                list.join(", ")
            ),
            format!(
                "Du darfst keine Liefertermine von Aufträgen ändern; es fehlt {}.",
                list.join(", ")
            ),
        );
        run.missing_permissions = list;
        return Ok(());
    }
    let was = current.unwrap_or("none");
    let was_de = current.map_or_else(|| "keiner".to_owned(), de_date);
    let date_de = de_date(&date);
    run.say(
        format!(
            "Set the delivery date of order {number} to {date} (now: {was}). Sales applies it only if the order is still at revision {revision} when you confirm."
        ),
        format!(
            "Liefertermin von Auftrag {number} auf {date_de} setzen (bisher: {was_de}). Sales übernimmt das nur, wenn der Auftrag beim Bestätigen noch auf Revision {revision} steht."
        ),
    );
    run.prepared = Some(Prepared {
        kind: Kind::OrderDeliveryDate,
        path: format!("/v1/sales/orders/{id}/change"),
        body: json!({
            "command_id": Uuid::new_v4(), "expected_revision": revision, "delivery_date": date,
        }),
        summary: String::new(),
        details: json!({
            "sales_order": {"id": id, "order_number": number, "revision": revision},
            "delivery_date": date,
            "previous_delivery_date": current,
            "lines": proposal["lines"],
        }),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(text: &str) -> Option<(String, Language)> {
        let lower = text.to_lowercase();
        question(text, &lower).map(|(asked, language)| {
            let asked = match asked {
                Asked::Article(count, item) => format!("{count} {item}"),
                Asked::Quotation(number) => number,
            };
            (asked, language)
        })
    }

    #[test]
    fn questions_name_a_count_and_an_article_or_a_quotation() {
        let english = Language::English;
        let german = Language::German;
        assert_eq!(
            asked("When can we deliver 2x NM-1000"),
            Some(("2 NM-1000".into(), english))
        );
        assert_eq!(
            asked("When can we deliver 2 × machine M"),
            Some(("2 machine M".into(), english))
        );
        assert_eq!(
            asked("when can we deliver 3 pieces of NM-2000"),
            Some(("3 NM-2000".into(), english))
        );
        assert_eq!(
            asked("Wann können wir 2 Stück NM-1000 liefern"),
            Some(("2 NM-1000".into(), german))
        );
        assert_eq!(
            asked("When can we deliver quotation 12"),
            Some(("SQ-00000012".into(), english))
        );
        assert_eq!(
            asked("Wann können wir Angebot SQ-00000012 liefern"),
            Some(("SQ-00000012".into(), german))
        );
        // Orders are commands; no count, a zero or too many pieces are not this question.
        for other in [
            "When can we deliver order 42",
            "Wann können wir Auftrag 42 liefern",
            "When can we deliver NM-1000",
            "When can we deliver 0 NM-1000",
            "When can we deliver 1000001 NM-1000",
            "When can we deliver quotation x",
        ] {
            assert_eq!(asked(other), None, "{other}");
        }
    }

    #[test]
    fn only_goods_lines_need_a_date() {
        let lines = json!([
            {"sku": "NM-1000", "product_revision": "A", "quantity": {"value": "2", "unit": "EA"}},
            {"sku": "SRV-5002", "product_revision": null, "quantity": {"value": "2.5", "unit": "H"}},
        ]);
        assert_eq!(
            goods(&lines),
            [json!({"sku": "NM-1000", "product_revision": "A",
                    "quantity": {"value": "2", "unit": "EA"}})]
        );
    }

    #[test]
    fn a_day_in_a_question_is_a_weekday_today_tomorrow_or_a_date() {
        let monday = Date::from_calendar_date(2026, Month::December, 21).unwrap();
        let friday = Date::from_calendar_date(2026, Month::December, 25).unwrap();
        let (number, day, language) = on_day("können wir auftrag 42 am freitag liefern").unwrap();
        assert_eq!(
            (number.as_str(), language),
            ("SO-00000042", Language::German)
        );
        assert_eq!(day.on(monday), Some(friday));
        assert_eq!(day.on(friday), Some(friday));
        for (question, expected) in [
            ("can we deliver order 42 on friday", friday),
            ("can we deliver order so-00000042 by 2026-12-25", friday),
            (
                "can order 42 be delivered on tomorrow",
                monday.next_day().unwrap(),
            ),
            ("kann auftrag 42 bis zum 25.12. geliefert werden", friday),
            ("können wir auftrag 42 bis 25.12.2026 liefern", friday),
            ("können wir auftrag nr. 42 heute liefern", monday),
        ] {
            let found = on_day(question).map(|(_, day, _)| day.on(monday));
            if question.ends_with("heute liefern") {
                // Without "am" or "bis" it is not this question.
                assert_eq!(found, None, "{question}");
            } else {
                assert_eq!(found, Some(Some(expected)), "{question}");
            }
        }
        // A passed day and month is next year's.
        let (_, day, _) = on_day("kann auftrag 42 am 01.01. geliefert werden").unwrap();
        assert_eq!(
            day.on(monday),
            Date::from_calendar_date(2027, Month::January, 1).ok()
        );
        for other in [
            "can we deliver order 42",
            "can we deliver order 42 on someday",
            "können wir auftrag 42 am 31.02. liefern",
            "can we deliver order x on friday",
        ] {
            assert_eq!(on_day(other), None, "{other}");
        }
    }
}
