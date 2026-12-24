//! "Sind die Ventile für SO-00000015 schon reserviert?", "Ist PRT-3170 bei SO-00000015
//! reserviert und was hat der Lieferant zugesagt?": the parts of one order by their name or
//! number, also the components of its assembly orders. Per part what is needed, reserved and
//! missing comes from the same availability as "Was fehlt für …", and the date from the order's
//! purchase orders.
use super::{
    Language,
    conversation::{asked_orders, reply_asked},
    process::{
        AVAILABILITY, PURCHASE_ORDERS, Run, bare, de_date, due, minus, one_sku, order_to_deliver,
        part, quantity, text,
    },
    records,
    tools::{Outcome, Tool},
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Parts named one by one, and article numbers looked up at once.
const SHOWN: usize = 6;
const MAX_NAMED: usize = 50;

const RESERVED: &[&str] = &[
    "reserviert",
    "reservierte",
    "reservierten",
    "reserviertes",
    "reservierung",
    "reservierungen",
    "reserved",
    "reservation",
    "reservations",
];

/// What a supplier promised, only asked about a part.
const PROMISED: &[&str] = &[
    "zugesagt",
    "zugesagte",
    "zusagt",
    "zusage",
    "bestätigt",
    "bestätigte",
    "promised",
    "confirmed",
];

/// How a question starts. "Reserviere …" and "Bestelle …" are commands.
const ASKING: &[&str] = &[
    "prüfe", "prüf", "schau", "sag", "sage", "zeig", "zeige", "ist", "sind", "ob", "wie", "was",
    "wer", "wann", "welche", "welcher", "welches", "wurde", "wurden", "hat", "haben", "gibt",
    "und", "aber", "für", "zu", "bei", "die", "der", "das", "alle", "check", "tell", "show", "is",
    "are", "if", "whether", "how", "what", "when", "which", "were", "was", "do", "does", "has",
    "have", "and", "for", "the", "all",
];

/// Everything in such a question that does not name a part.
const FILLERS: &[&str] = &[
    "bereits",
    "schon",
    "noch",
    "nicht",
    "kein",
    "keine",
    "bitte",
    "mal",
    "kurz",
    "mir",
    "uns",
    "wir",
    "ich",
    "wenn",
    "dass",
    "genug",
    "jetzt",
    "aktuell",
    "auftrag",
    "auftrags",
    "kundenauftrag",
    "bestellung",
    "bestellt",
    "lieferant",
    "lieferanten",
    "vom",
    "von",
    "dem",
    "den",
    "des",
    "ein",
    "eine",
    "einen",
    "im",
    "in",
    "an",
    "auf",
    "dafür",
    "davon",
    "dazu",
    "dort",
    "dieser",
    "diesen",
    "diese",
    "nach",
    "sein",
    "worden",
    "werden",
    "viel",
    "viele",
    "wieviel",
    "wieviele",
    "stück",
    "teil",
    "teile",
    "teilen",
    "ware",
    "artikel",
    "vollständig",
    "komplett",
    "alles",
    "termin",
    "liefertermin",
    "datum",
    "eigentlich",
    "denn",
    "lager",
    "wird",
    "kommt",
    "kommen",
    "sie",
    "er",
    "es",
    "already",
    "yet",
    "still",
    "not",
    "please",
    "me",
    "us",
    "we",
    "order",
    "sales",
    "purchase",
    "ordered",
    "supplier",
    "from",
    "of",
    "by",
    "to",
    "on",
    "a",
    "an",
    "it",
    "they",
    "them",
    "that",
    "there",
    "any",
    "enough",
    "now",
    "many",
    "much",
    "part",
    "parts",
    "pieces",
    "fully",
    "completely",
    "everything",
    "date",
    "been",
    "did",
    "will",
    "arrive",
    "come",
    "stock",
];

/// The part asked about.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Part {
    Sku(String),
    /// Words of its name, as the person wrote them.
    Words(Vec<String>),
}

/// Whether the words ask what is reserved, without asking for the free stock of an article.
pub(super) fn reserved_asked(lower: &str) -> bool {
    let words: Vec<&str> = lower.split_whitespace().map(bare).collect();
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    has(RESERVED)
        && words.first().is_some_and(|word| ASKING.contains(word))
        && !has(&[
            "frei",
            "freie",
            "freien",
            "verfügbar",
            "bestand",
            "lagerplatz",
            "free",
            "available",
            "aufträge",
            "orders",
        ])
}

/// One order, one part and whether it is reserved or what was promised for it.
pub(super) fn question(original: &str, lower: &str) -> Option<(Part, String, Language)> {
    let [number] = asked_orders(lower).try_into().ok()?;
    let words: Vec<&str> = lower.split_whitespace().map(bare).collect();
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    let first = words.iter().find(|word| !word.is_empty())?;
    if !(has(RESERVED) || has(PROMISED))
        || !(ASKING.contains(first) || first.starts_with("so-"))
        || reply_asked(lower)
    {
        return None;
    }
    let part = match one_sku(&words) {
        Some((_, sku)) => Part::Sku(sku),
        // Without its number, a promise may be the one to the customer.
        None if has(RESERVED) => {
            let named: Vec<String> = original
                .split_whitespace()
                .map(bare)
                .zip(&words)
                .filter(|(_, word)| {
                    word.chars().count() >= 3
                        && !word.contains(|c: char| c.is_ascii_digit())
                        && ![RESERVED, PROMISED, ASKING, FILLERS]
                            .iter()
                            .any(|list| list.contains(word))
                })
                .map(|(word, _)| word.to_owned())
                .collect();
            if named.is_empty() {
                return None;
            }
            Part::Words(named)
        }
        None => return None,
    };
    let german = has(&[
        "reserviert",
        "reservierte",
        "reservierten",
        "reservierung",
        "zugesagt",
        "bestätigt",
        "ist",
        "sind",
        "für",
        "bei",
    ]);
    let language = if german {
        Language::German
    } else {
        Language::English
    };
    Some((part, number, language))
}

/// The parts whose number or name fits. Each word counts in the form that finds something
/// first, so "Ventile" finds "Magnetventil"; a word no part has is passed over.
fn matching<'a>(
    asked: &Part,
    rows: &'a [Value],
    names: &BTreeMap<String, String>,
) -> Vec<&'a Value> {
    let sku = |row: &Value| text(&row["sku"]).unwrap_or_default().to_owned();
    let words = match asked {
        Part::Sku(asked) => {
            let same = |row: &&Value| sku(row).eq_ignore_ascii_case(asked);
            return rows.iter().filter(same).collect();
        }
        Part::Words(words) => words,
    };
    let labels: Vec<String> = rows
        .iter()
        .map(|row| {
            let sku = sku(row);
            let name = names.get(&sku).map_or("", String::as_str);
            format!("{sku} {name}").to_lowercase()
        })
        .collect();
    let found: Vec<Vec<usize>> = words
        .iter()
        .filter_map(|word| {
            records::forms(&word.to_lowercase())
                .iter()
                .find_map(|form| {
                    let fits = |at: &usize| labels[*at].contains(form.as_str());
                    let fits: Vec<usize> = (0..labels.len()).filter(fits).collect();
                    (!fits.is_empty()).then_some(fits)
                })
        })
        .collect();
    let every = |at: &usize| found.iter().all(|fits| fits.contains(at));
    let any = |at: &usize| found.iter().any(|fits| fits.contains(at));
    let mut chosen: Vec<usize> = (0..rows.len()).filter(any).collect();
    if chosen.iter().any(&every) {
        chosen.retain(every);
    }
    chosen.into_iter().map(|at| &rows[at]).collect()
}

/// The names of the parts, from the order, its purchase orders and Master Data.
async fn names(
    run: &mut Run<'_>,
    order: &Value,
    purchases: Option<&Value>,
    parts: &[Value],
) -> Result<BTreeMap<String, String>, StatusCode> {
    let mut names = BTreeMap::new();
    let add = |names: &mut BTreeMap<String, String>, row: &Value| {
        if let (Some(sku), Some(name)) = (text(&row["sku"]), text(&row["name"])) {
            names.insert(sku.to_owned(), name.to_owned());
        }
    };
    let lines = |from: &Value| from["lines"].as_array().cloned().unwrap_or_default();
    lines(order).iter().for_each(|row| add(&mut names, row));
    for purchase in purchases
        .and_then(|page| page["items"].as_array())
        .into_iter()
        .flatten()
    {
        lines(purchase).iter().for_each(|row| add(&mut names, row));
    }
    // Master Data names the others, such as the components of an assembly.
    let unnamed: Vec<&str> = parts
        .iter()
        .filter_map(|row| text(&row["sku"]))
        .filter(|sku| !names.contains_key(*sku))
        .collect();
    if run.may(Tool::PartNames) {
        for skus in unnamed.chunks(MAX_NAMED) {
            let (outcome, table) = run
                .read(Tool::PartNames, json!({"skus": skus, "limit": MAX_NAMED}))
                .await?;
            if outcome != Outcome::Found {
                break;
            }
            for row in table["rows"].as_array().into_iter().flatten() {
                add(&mut names, row);
            }
        }
    }
    Ok(names)
}

pub(super) async fn answer(
    run: &mut Run<'_>,
    asked: &Part,
    number: &str,
) -> Result<(), StatusCode> {
    let Some((order_id, order)) = order_to_deliver(run, number).await? else {
        return Ok(());
    };
    let id = json!({"order_id": order_id});
    if !run.may(Tool::OrderAvailability) {
        run.refused(AVAILABILITY);
        return Ok(());
    }
    let (outcome, needs) = run.read(Tool::OrderAvailability, id.clone()).await?;
    let parts = match outcome {
        Outcome::Found => needs["parts"].as_array().cloned().unwrap_or_default(),
        Outcome::Forbidden => {
            run.refused(AVAILABILITY);
            return Ok(());
        }
        _ => Vec::new(),
    };
    if parts.is_empty() {
        run.say(
            format!("Inventory has no open lines of order {number}; nothing is reserved."),
            format!("Das Lager kennt keine offenen Positionen von Auftrag {number}; es ist nichts reserviert."),
        );
        return Ok(());
    }
    let purchases = if run.may(Tool::OrderPurchaseOrders) {
        Some(run.read(Tool::OrderPurchaseOrders, id).await?)
    } else {
        None
    };
    let page = match &purchases {
        Some((Outcome::Found, page)) => Some(page),
        _ => None,
    };
    let names = names(run, &order, page, &parts).await?;
    let label = |row: &Value| {
        let name = text(&row["sku"]).and_then(|sku| names.get(sku));
        name.map_or_else(|| part(row), |name| format!("{} {name}", part(row)))
    };
    let chosen = matching(asked, &parts, &names);
    if chosen.is_empty() {
        let asked = match asked {
            Part::Sku(sku) => sku.clone(),
            Part::Words(words) => words.join(" "),
        };
        let mut known: Vec<String> = parts.iter().take(SHOWN).map(label).collect();
        let more = parts.len().saturating_sub(SHOWN);
        if more > 0 {
            known.push(format!("+{more}"));
        }
        let known = known.join(", ");
        run.say(
            format!("No open part of order {number} matches “{asked}”. Its parts: {known}."),
            format!(
                "Kein offenes Teil von Auftrag {number} passt zu „{asked}“. Seine Teile: {known}."
            ),
        );
        return Ok(());
    }
    let mut lines = (Vec::new(), Vec::new());
    let (mut some, mut open) = (false, false);
    for row in &chosen {
        let (Some(needed), Some(reserved)) = (quantity(&row["needed"]), quantity(&row["reserved"]))
        else {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        };
        let missing = minus(&needed, &reserved).filter(|missing| missing.value.is_positive());
        some |= reserved.value.is_positive();
        open |= missing.is_some();
        let label = label(row);
        let short = missing.as_ref().map(|missing| missing.value.to_string());
        let short = short.as_deref().unwrap_or("0");
        let mut english = format!(
            "{label}: {needed} needed, {} reserved, {short} missing",
            reserved.value
        );
        let mut german = format!(
            "{label}: {needed} benötigt, {} reserviert, {short} fehlen",
            reserved.value
        );
        if missing.is_some() {
            for (field, said, gesagt) in [
                ("in_assembly", "in assembly", "in Montage"),
                ("drafted", "in draft purchase orders", "in Bestellentwürfen"),
                ("missing", "not ordered yet", "noch nicht bestellt"),
            ] {
                if let Some(count) = quantity(&row[field]).filter(|q| q.value.is_positive()) {
                    english.push_str(&format!(", {} {said}", count.value));
                    german.push_str(&format!(", {} {gesagt}", count.value));
                }
            }
        }
        for (said, gesagt) in page.map(|page| ordered(page, row)).unwrap_or_default() {
            english.push_str(&format!("; {said}"));
            german.push_str(&format!("; {gesagt}"));
        }
        lines.0.push(english);
        lines.1.push(german);
    }
    match (some, open) {
        (false, _) => run.say(
            format!("No, nothing of this is reserved for order {number} yet."),
            format!("Nein, davon ist für Auftrag {number} noch nichts reserviert."),
        ),
        (true, true) => run.say(
            format!("Only partly: not everything of this is reserved for order {number} yet."),
            format!("Nur teilweise: Für Auftrag {number} ist davon noch nicht alles reserviert."),
        ),
        (true, false) => run.say(
            format!("Yes, all of this is reserved for order {number}."),
            format!("Ja, das ist für Auftrag {number} vollständig reserviert."),
        ),
    }
    let more = lines.0.len().saturating_sub(SHOWN);
    lines.0.truncate(SHOWN);
    lines.1.truncate(SHOWN);
    for (english, german) in lines.0.into_iter().zip(lines.1) {
        run.say(format!("{english}."), format!("{german}."));
    }
    if more > 0 {
        run.say(
            format!("{more} more parts match; “What is missing for {number}?” lists what is open."),
            format!("{more} weitere Teile passen; „Was fehlt für {number}?“ zeigt alles Offene."),
        );
    }
    if matches!(purchases, Some((Outcome::Forbidden, _))) {
        run.refused(PURCHASE_ORDERS);
    }
    Ok(())
}

/// The order's purchase orders for this part, each with the date and who stated it.
fn ordered(page: &Value, row: &Value) -> Vec<(String, String)> {
    let mut said = Vec::new();
    for order in page["items"].as_array().into_iter().flatten() {
        let state = text(&order["state"]);
        if !matches!(state, Some("issued" | "partly_received")) {
            continue;
        }
        let number = text(&order["purchase_order_number"]).unwrap_or("?");
        let supplier = text(&order["supplier"]["name"]).unwrap_or("?");
        for line in order["lines"].as_array().into_iter().flatten() {
            let (Some(quantity), Some(received)) =
                (quantity(&line["quantity"]), quantity(&line["received"]))
            else {
                continue;
            };
            let still = minus(&quantity, &received).filter(|open| open.value.is_positive());
            let (true, Some(still)) = (line["sku"] == row["sku"], still) else {
                continue;
            };
            let day = text(&line["due_date"])
                .or_else(|| due(order))
                .unwrap_or("?");
            let (confirmed, zugesagt) = if order["due_date_source"] == "confirmed" {
                (
                    format!("the supplier confirmed {day}"),
                    format!("vom Lieferanten bestätigt für den {}", de_date(day)),
                )
            } else {
                (
                    format!("expected on {day}, not confirmed by the supplier"),
                    format!(
                        "erwartet am {}, vom Lieferanten noch nicht bestätigt",
                        de_date(day)
                    ),
                )
            };
            let late = order["overdue"] == Value::Bool(true);
            said.push((
                format!(
                    "{} on order with {number} from {supplier}, {confirmed}{}",
                    still.value,
                    if late { ", overdue" } else { "" }
                ),
                format!(
                    "{} bestellt mit {number} bei {supplier}, {zugesagt}{}",
                    still.value,
                    if late { ", überfällig" } else { "" }
                ),
            ));
        }
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(text: &str) -> Option<(Part, String)> {
        let text = text.trim_end_matches(['?', '.']);
        question(text, &text.to_lowercase()).map(|(part, number, _)| (part, number))
    }

    #[test]
    fn a_question_names_its_part_and_order() {
        let valves =
            |word: &str| Some((Part::Words(vec![word.to_owned()]), "SO-00000015".to_owned()));
        for text in [
            "Prüfe für SO-00000015, ob die Ventile bereits reserviert sind.",
            "Sind die Ventile für SO-15 reserviert?",
            "ob die Ventile reserviert sind zu Auftrag SO-00000015",
            "Wie viele Ventile sind für Auftrag 15 schon reserviert?",
        ] {
            assert_eq!(asked(text), valves("Ventile"), "{text}");
        }
        for text in [
            "Are the valves for SO-00000015 reserved already?",
            "Check whether the valves are reserved for order 15",
        ] {
            assert_eq!(asked(text), valves("valves"), "{text}");
        }
        assert_eq!(
            asked("Ist PRT-3170 bei SO-00000015 reserviert und was hat der Lieferant zugesagt?"),
            Some((Part::Sku("PRT-3170".into()), "SO-00000015".into()))
        );
        assert_eq!(
            asked("What has the supplier promised for PRT-3170 on SO-00000015?"),
            Some((Part::Sku("PRT-3170".into()), "SO-00000015".into()))
        );
    }

    #[test]
    fn commands_and_other_questions_are_left_alone() {
        for text in [
            "Reserviere die Ventile für SO-00000015",
            "Ist für SO-00000015 alles reserviert?",
            "Welchen Termin haben wir dem Kunden für SO-00000015 zugesagt?",
            "Was fehlt für SO-00000015?",
            "Sind die Ventile reserviert?",
            "Formuliere dem Kunden, dass die Ventile für SO-00000015 reserviert sind",
        ] {
            assert_eq!(asked(text), None, "{text}");
        }
    }

    #[test]
    fn words_find_the_names_of_the_parts_in_singular_and_plural() {
        let rows = [
            json!({"sku": "PRT-3170"}),
            json!({"sku": "PRT-3007"}),
            json!({"sku": "BK-1"}),
        ];
        let names = BTreeMap::from([
            ("PRT-3170".to_owned(), "Magnetventil 24 V".to_owned()),
            ("PRT-3007".to_owned(), "Ventilhalter".to_owned()),
            ("BK-1".to_owned(), "Das kleine Buch".to_owned()),
        ]);
        let found = |words: &[&str]| -> Vec<String> {
            let asked = Part::Words(words.iter().map(|word| (*word).to_owned()).collect());
            let rows = matching(&asked, &rows, &names);
            rows.into_iter().map(part).collect()
        };
        assert_eq!(found(&["Magnetventile"]), ["PRT-3170"]);
        assert_eq!(found(&["Ventile"]), ["PRT-3170", "PRT-3007"]);
        assert_eq!(found(&["Bücher"]), ["BK-1"]);
        assert_eq!(found(&["Gerade", "Magnetventil"]), ["PRT-3170"]);
        assert!(found(&["Motoren"]).is_empty());
    }
}
