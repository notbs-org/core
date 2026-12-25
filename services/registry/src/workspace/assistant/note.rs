//! "Auf meinem Zettel steht „Zarwenko, SO-00000051, 2 Prüfzellen“. Was davon stimmt?": what a
//! note says about one Sales order, each part held against the order itself.
use super::{
    process::{Language, Run, bare, pieces, quantity, text},
    tools::{Outcome, Tool},
};
use axum::http::StatusCode;
use serde_json::{Value, json};

const MAX_PARTS: usize = 8;

/// One order number of a note and what else stands on it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Note {
    pub(super) number: String,
    parts: Vec<Part>,
}

#[derive(Debug, PartialEq, Eq)]
enum Part {
    /// "Zarwenko": the customer or an article.
    Name(String),
    /// "2 Prüfzellen".
    Counted(u32, String),
}

/// The text between the first pair of quotation marks.
fn quoted(text: &str) -> Option<&str> {
    let mark = |c: char| matches!(c, '„' | '“' | '”' | '"' | '»' | '«');
    let start = text.find(mark)?;
    let rest = &text[start..];
    let rest = &rest[rest.chars().next()?.len_utf8()..];
    Some(&rest[..rest.find(mark)?])
}

pub(super) fn recognize(original: &str) -> Option<(Note, Language)> {
    let lower = original.to_lowercase();
    let has = |list: &[&str]| list.iter().any(|word| lower.contains(word));
    let german = has(&["zettel", "notiz", "notiert"]);
    if !(german || has(&["my note", "a note", "the note"]))
        || !has(&[
            "bestätig",
            "stimmt",
            "richtig",
            "confirm",
            "correct",
            "right",
        ])
    {
        return None;
    }
    let note = quoted(original)?;
    let mut number = None;
    let mut parts = Vec::new();
    for part in note.split([',', ';', '·', '/']).map(str::trim) {
        if part.is_empty() {
            continue;
        }
        if let [(_, found)] = super::facts::named(part).as_slice() {
            if number.is_some() || !found.starts_with("SO-") || part.contains(' ') {
                return None;
            }
            number = Some(found.clone());
            continue;
        }
        let counted = part
            .split_once(' ')
            .and_then(|(count, what)| Some((pieces(bare(count))?, what)));
        parts.push(match counted {
            Some((count, what)) => {
                let what = what.trim_start_matches("x ").trim_start_matches("Stück ");
                Part::Counted(count, what.trim().to_owned())
            }
            None => Part::Name(part.to_owned()),
        });
    }
    if parts.is_empty() || parts.len() > MAX_PARTS {
        return None;
    }
    let language = if german {
        Language::German
    } else {
        Language::English
    };
    Some((
        Note {
            number: number?,
            parts,
        },
        language,
    ))
}

/// Whether a name of the records holds every word of the note; "Prüfzellen" is a "Prüfzelle".
fn names(name: &str, asked: &str) -> bool {
    let name = name.to_lowercase();
    asked.split_whitespace().map(bare).all(|word| {
        let word = word.to_lowercase();
        let letters = word.chars().count();
        let stem: String = if letters > 5 && word.chars().all(char::is_alphabetic) {
            word.chars().take(letters - 2).collect()
        } else {
            word
        };
        name.contains(&stem)
    })
}

/// Holds the parts of the note against the order; `(english, german)` for each.
fn compare(order: &Value, number: &str, parts: &[Part]) -> Vec<(String, String)> {
    let customer = text(&order["customer"]["name"]).unwrap_or_default();
    let code = text(&order["customer"]["code"]).unwrap_or_default();
    let lines = order["lines"].as_array().map_or(&[][..], Vec::as_slice);
    let of = |asked: &str| -> Vec<&Value> {
        let named = |line: &&Value| {
            ["sku", "name"]
                .iter()
                .any(|key| text(&line[*key]).is_some_and(|name| names(name, asked)))
        };
        lines.iter().filter(named).collect()
    };
    let shown = |line: &Value| {
        let count = quantity(&line["quantity"]).map_or_else(String::new, |q| format!("{q} "));
        let name = text(&line["name"]).or_else(|| text(&line["sku"]));
        format!("{count}{}", name.unwrap_or("?"))
    };
    let on_order = |found: &[&Value]| {
        let found: Vec<String> = found.iter().take(3).map(|line| shown(line)).collect();
        found.join(", ")
    };
    parts
        .iter()
        .map(|part| match part {
            Part::Name(name) if names(customer, name) || code.eq_ignore_ascii_case(name) => (
                format!("Right: the customer is {customer} ({code})."),
                format!("Stimmt: Der Kunde ist {customer} ({code})."),
            ),
            Part::Name(name) if !of(name).is_empty() => {
                let found = on_order(&of(name));
                (
                    format!("Right: {number} has {found}."),
                    format!("Stimmt: {number} enthält {found}."),
                )
            }
            Part::Name(name) if customer.is_empty() => (
                format!("Not found: \"{name}\" is not on {number}."),
                format!("Nicht gefunden: „{name}“ steht nicht in {number}."),
            ),
            Part::Name(name) => (
                format!(
                    "Not right: \"{name}\" is not on {number}; its customer is {customer} ({code})."
                ),
                format!(
                    "Stimmt nicht: „{name}“ steht nicht in {number}; Kunde ist {customer} ({code})."
                ),
            ),
            Part::Counted(count, what) => {
                let found = of(what);
                let total: Option<i64> = found
                    .iter()
                    .map(|line| line["quantity"]["value"].as_str()?.parse::<i64>().ok())
                    .sum();
                let listed = on_order(&found);
                if found.is_empty() {
                    let all: Vec<&Value> = lines.iter().collect();
                    let listed = on_order(&all);
                    (
                        format!("Not right: no {what} on {number}. It has: {listed}."),
                        format!(
                            "Stimmt nicht: {what} stehen nicht in {number}. Dort steht: {listed}."
                        ),
                    )
                } else if total == Some(i64::from(*count)) {
                    (format!("Right: {listed}."), format!("Stimmt: {listed}."))
                } else {
                    (
                        format!("Not right: {number} has {listed}, not {count}."),
                        format!("Stimmt nicht: In {number} steht {listed}, nicht {count}."),
                    )
                }
            }
        })
        .collect()
}

pub(super) async fn answer(run: &mut Run<'_>, note: &Note) -> Result<(), StatusCode> {
    let number = &note.number;
    let (outcome, directory) = run
        .primary(Tool::SalesOrderByNumber, json!({"order_number": number}))
        .await?;
    if outcome != Outcome::Found {
        run.say(
            format!("Not right: there is no order {number} that you may see."),
            format!("Stimmt nicht: Einen Auftrag {number}, den du sehen darfst, gibt es nicht."),
        );
        // What the note names besides the number may still help to find the right order.
        for part in &note.parts {
            let Part::Name(name) = part else { continue };
            let asked = json!({"role": "customer", "query": name});
            let (outcome, found) = run.read(Tool::PartnerSearch, asked).await?;
            let Some([customer]) = found["matches"].as_array().map(Vec::as_slice) else {
                continue;
            };
            if outcome == Outcome::Found
                && let (Some(name), Some(code)) = (text(&customer["name"]), text(&customer["code"]))
            {
                run.say(
                    format!("Right: {name} ({code}) is a customer. Ask \"What is going on with customer {code}?\" for the open orders."),
                    format!("Stimmt: {name} ({code}) ist Kunde. Die offenen Aufträge nennt dir „Was ist mit Kunde {code} los?“."),
                );
            }
        }
        return Ok(());
    }
    let order = &directory["items"][0]["order"];
    for (english, german) in compare(order, number, &note.parts) {
        run.say(english, german);
    }
    match text(&order["status"]) {
        Some("cancelled") => run.say(
            format!("But {number} is cancelled."),
            format!("Aber {number} ist storniert."),
        ),
        Some("draft") => run.say(
            format!("{number} is still a draft."),
            format!("{number} ist noch ein Entwurf."),
        ),
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASKED: &str = "Auf meinem Zettel steht „Zarwenko, SO-00000051, 2 Prüfzellen“. Was davon kannst du bestätigen?";

    #[test]
    fn reads_a_note_about_one_order() {
        let (note, language) = recognize(ASKED).unwrap();
        assert_eq!(language, Language::German);
        assert_eq!(note.number, "SO-00000051");
        assert_eq!(
            note.parts,
            [
                Part::Name("Zarwenko".into()),
                Part::Counted(2, "Prüfzellen".into())
            ]
        );
        for other in [
            "Auf meinem Zettel steht „Zarwenko, 2 Prüfzellen“. Stimmt das?",
            "Auf meinem Zettel steht „SO-51, SO-52“. Stimmt das?",
            "Stimmt der Termin von SO-00000051?",
        ] {
            assert_eq!(recognize(other), None, "{other}");
        }
    }

    #[test]
    fn says_of_every_part_whether_it_is_right() {
        let order = json!({
            "customer": {"code": "K-10001", "name": "Zarwenko Drucktechnik GmbH"},
            "lines": [{"sku": "MCH-1001", "name": "Prüfzelle mit Bildverarbeitung",
                "quantity": {"value": "2", "unit": "EA"}}],
        });
        let said = |parts: &[Part]| -> Vec<String> {
            compare(&order, "SO-00000051", parts)
                .into_iter()
                .map(|(_, german)| german)
                .collect()
        };
        let (note, _) = recognize(ASKED).unwrap();
        assert!(
            said(&note.parts)
                .iter()
                .all(|part| part.starts_with("Stimmt:"))
        );
        let wrong = said(&[
            Part::Name("Torlith".into()),
            Part::Counted(3, "Prüfzellen".into()),
            Part::Counted(1, "Förderband".into()),
        ]);
        assert!(wrong.iter().all(|part| part.starts_with("Stimmt nicht:")));
        assert!(wrong[1].contains("nicht 3"));
    }
}
