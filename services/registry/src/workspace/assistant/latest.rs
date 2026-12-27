//! "Ich meine nur die letzte Rechnung: noch offen?": the invoice issued last to one customer,
//! paid or not. The answer says which selection was checked.
use super::{
    Language, amount,
    conversation::Turn,
    process::{bare, de_date},
};
use nabs_assistant_tools::Table;
use serde_json::{Map, Value};

const LAST: &[&str] = &[
    "letzte",
    "letzten",
    "letzter",
    "neueste",
    "neuesten",
    "neuste",
    "neusten",
    "jüngste",
    "jüngsten",
    "last",
    "latest",
    "newest",
];

/// `K-10001`, a customer code of Master Data.
fn code(word: &str) -> Option<String> {
    let word = bare(word).to_ascii_uppercase();
    word.strip_prefix("K-")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then_some(word)
}

fn about(lower: &str) -> bool {
    let words: Vec<&str> = lower.split_whitespace().map(bare).collect();
    let mut pairs = words.windows(2);
    pairs.any(|pair| LAST.contains(&pair[0]) && ["rechnung", "invoice"].contains(&pair[1]))
        // "Schick die letzte Rechnung noch einmal" is no question about it.
        && words.iter().all(|word| {
            LAST.contains(word)
                || code(word).is_some()
                || [
                    "ich", "meine", "meinte", "nur", "die", "der", "rechnung", "ist", "war", "noch",
                    "offen", "schon", "bereits", "bezahlt", "was", "wie", "hoch", "und", "von",
                    "an", "für", "zu", "kunde", "kunden", "davon", "mit", "status", "stand",
                    "überfällig", "welche", "steht", "zuletzt", "wurde", "sie", "i", "mean", "only",
                    "the", "invoice", "is", "it", "still", "open", "paid", "already", "yet",
                    "what", "about", "of", "for", "to", "customer", "was", "overdue", "and", "just",
                    "unpaid", "how", "much", "",
                ]
                .contains(word)
        })
}

/// The customer's code from the question.
pub(super) fn recognize(lower: &str) -> Option<(String, Language)> {
    if !about(lower) {
        return None;
    }
    let codes: Vec<String> = lower.split_whitespace().filter_map(code).collect();
    let [customer] = codes.as_slice() else {
        return None;
    };
    let language = if lower.contains("rechnung") {
        Language::German
    } else {
        Language::English
    };
    Some((customer.clone(), language))
}

/// The same question about the customer the conversation named last, unless that was several.
pub(super) fn follow_up(question: &str, turns: &[Turn]) -> Option<String> {
    let lower = question.to_lowercase();
    if !about(&lower) || lower.split_whitespace().any(|word| code(word).is_some()) {
        return None;
    }
    let customer = turns.iter().rev().find_map(|turn| {
        let codes = |text: &str| {
            let mut codes: Vec<String> = text.split_whitespace().filter_map(code).collect();
            codes.sort_unstable();
            codes.dedup();
            codes
        };
        let asked = codes(&turn.question);
        Some(if asked.is_empty() {
            codes(&turn.answer)
        } else {
            asked
        })
        .filter(|codes| !codes.is_empty())
    })?;
    let [customer] = customer.as_slice() else {
        return None;
    };
    Some(if lower.contains("rechnung") {
        format!("Ist die letzte Rechnung an {customer} noch offen?")
    } else {
        format!("Is the last invoice to {customer} still open?")
    })
}

/// `invoices` are the newest of the customer, newest first, as the invoice list shows them.
pub(super) fn text(
    customer: &str,
    invoices: &Table,
    open: Option<&Table>,
    english: bool,
) -> String {
    let language = if english {
        Language::English
    } else {
        Language::German
    };
    let cell = |row: &Map<String, Value>, key: &str| {
        let value = row.get(key).and_then(Value::as_str);
        value.unwrap_or("?").to_owned()
    };
    let cancelled = |row: &Map<String, Value>| {
        ["Storniert", "Cancelled"].contains(&cell(row, "status").as_str())
    };
    let Some(row) = invoices.rows.iter().find(|row| !cancelled(row)) else {
        return if english {
            format!("No valid invoice was issued to {customer} yet.")
        } else {
            format!("An {customer} wurde noch keine gültige Rechnung ausgestellt.")
        };
    };
    let money = |key: &str| amount::of_value(row.get(key).unwrap_or(&Value::Null), language);
    let number = cell(row, "number");
    let day = |key: &str| {
        let day = cell(row, key);
        if english { day } else { de_date(&day) }
    };
    // Exact: only an amount of nothing is paid.
    let settled = row
        .get("remaining")
        .and_then(|remaining| remaining["amount"].as_str())
        .is_some_and(|amount| amount.bytes().all(|b| matches!(b, b'0' | b'.')));
    let mut said = if english {
        format!(
            "Checked: the last invoice issued to {customer}, paid or not. {number} of {} over {}: {}.",
            day("number_3"),
            money("total_2"),
            if settled {
                "paid, nothing is open".to_owned()
            } else {
                format!("{} still open, due {}", money("remaining"), day("due"))
            }
        )
    } else {
        format!(
            "Geprüft: die zuletzt an {customer} ausgestellte Rechnung, ob bezahlt oder nicht. {number} vom {} über {}: {}.",
            day("number_3"),
            money("total_2"),
            if settled {
                "bezahlt, nichts mehr offen".to_owned()
            } else {
                format!(
                    "noch {} offen, fällig am {}",
                    money("remaining"),
                    day("due")
                )
            }
        )
    };
    let others: Vec<String> = open
        .into_iter()
        .flat_map(|open| &open.rows)
        .map(|row| cell(row, "invoice_number"))
        .filter(|other| *other != number)
        .collect();
    if !others.is_empty() {
        let shown = others
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        said.push_str(&if english {
            format!(" Older invoices still open: {shown}.")
        } else {
            format!(" Ältere Rechnungen, die noch offen sind: {shown}.")
        });
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_invoice_is_of_the_customer_just_talked_about() {
        let turns = [
            Turn {
                question: "Was ist mit Kunde K-10001 los?".into(),
                answer: "K-10001 Zarwenko Drucktechnik: 2 offene Aufträge.".into(),
                ..Turn::default()
            },
            Turn {
                question: "Danke".into(),
                answer: String::new(),
                ..Turn::default()
            },
        ];
        let asked = |text: &str| {
            let question = follow_up(text, &turns)?;
            recognize(&question.to_lowercase())
        };
        let customer = || "K-10001".to_owned();
        assert_eq!(
            asked("Ich meine nur die letzte Rechnung: noch offen?"),
            Some((customer(), Language::German))
        );
        assert_eq!(
            asked("I mean only the last invoice: still open?"),
            Some((customer(), Language::English))
        );
        assert_eq!(asked("Schicke die letzte Rechnung an den Kunden"), None);
        assert_eq!(asked("Welche Rechnungen sind offen?"), None);
        assert_eq!(follow_up("Ist die letzte Rechnung offen?", &[]), None);
        // Two customers: nobody is picked.
        let two = [Turn {
            question: "Top-Kunden".into(),
            answer: "K-10001 und K-10002".into(),
            ..Turn::default()
        }];
        assert_eq!(follow_up("Ist die letzte Rechnung offen?", &two), None);
    }
}
