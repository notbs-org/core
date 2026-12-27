//! "Wie hoch ist die Nettodifferenz zu Rechnung 4712?": what a supplier invoice asks for beyond
//! the order's prices, as an amount with its calculation. Procurement computes both.
use super::{Language, amount, conversation::Turn, process::bare};
use nabs_assistant_tools::Table;
use serde_json::{Map, Value};

const DIFFERENCE: &[&str] = &[
    "nettodifferenz",
    "differenz",
    "preisdifferenz",
    "preisabweichung",
    "mehrbetrag",
    "mehrpreis",
    "difference",
];
const INVOICE: &[&str] = &[
    "rechnung",
    "lieferantenrechnung",
    "eingangsrechnung",
    "rechnungsnummer",
    "invoice",
];

/// The number a supplier gave an invoice: any word with a digit but our own records, amounts
/// and percentages.
fn number(word: &str) -> Option<&str> {
    let number = bare(word);
    let lower = number.to_lowercase();
    let own = ["po-", "so-", "ao-", "sq-", "inv-", "prt-"];
    (number.bytes().any(|b| b.is_ascii_digit())
        && number.len() <= 100
        && !number.contains(',')
        && !word.contains('%')
        && !own.iter().any(|prefix| lower.starts_with(prefix)))
    .then_some(number)
}

fn asked(text: &str) -> Option<Language> {
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().map(bare).collect();
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    let net = has(&["nettodifferenz"]) || lower.contains("net difference");
    if !has(DIFFERENCE) || !(net || has(INVOICE)) {
        return None;
    }
    Some(if has(&["difference"]) {
        Language::English
    } else {
        Language::German
    })
}

pub(super) fn recognize(text: &str) -> Option<(String, Language)> {
    let language = asked(text)?;
    let numbers: Vec<&str> = text.split_whitespace().filter_map(number).collect();
    let [number] = numbers.as_slice() else {
        return None;
    };
    Some(((*number).to_owned(), language))
}

/// The same question about the supplier invoice an earlier question named.
pub(super) fn follow_up(question: &str, turns: &[Turn]) -> Option<String> {
    let lower = question.to_lowercase();
    let mut words = lower.split_whitespace().map(bare);
    if !words.any(|word| DIFFERENCE.contains(&word))
        || question.contains(|c: char| c.is_ascii_digit())
    {
        return None;
    }
    let named = turns.iter().rev().find_map(|turn| {
        let words: Vec<&str> = turn.question.split_whitespace().collect();
        words.windows(2).find_map(|pair| {
            let invoice = INVOICE.contains(&bare(pair[0]).to_lowercase().as_str());
            number(pair[1]).filter(|_| invoice)
        })
    })?;
    Some(if lower.contains("difference") {
        format!("What is the net difference of invoice {named}?")
    } else {
        format!("Wie hoch ist die Nettodifferenz zu Rechnung {named}?")
    })
}

/// "PRT-3170: 25 × 3.59 = 89.75" with the figures as the language writes them.
fn calculation(text: &str, language: Language) -> String {
    text.split(' ')
        .map(|word| {
            let (figure, end) = match word.strip_suffix(';') {
                Some(figure) => (figure, ";"),
                None => (word, ""),
            };
            let digits = figure.trim_start_matches('-');
            let plain =
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit() || b == b'.');
            if plain {
                format!("{}{end}", amount::money(figure, "", language))
            } else {
                word.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn text(table: &Table, number: &str, english: bool) -> String {
    let language = if english {
        Language::English
    } else {
        Language::German
    };
    if table.rows.is_empty() {
        return if english {
            format!("There is no supplier invoice {number} that you may see.")
        } else {
            format!("Es gibt keine Lieferantenrechnung {number}, die du sehen darfst.")
        };
    }
    let one = |row: &Map<String, Value>| {
        let cell = |key: &str| row.get(key).and_then(Value::as_str);
        let supplier = cell("supplier").unwrap_or("?");
        let number = cell("invoice_number").unwrap_or(number);
        let (to, zur) = cell("purchase_order_number").map_or_else(
            || (" to the order".to_owned(), "zur Bestellung".to_owned()),
            |order| (format!(" to {order}"), format!("zu {order}")),
        );
        let Some(difference) = row.get("net_difference") else {
            return match (cell("deviations").is_some(), english) {
                (true, true) => format!(
                    "Supplier invoice {number} from {supplier} differs from the order, but not every line fits an order line, so there is no net difference to state."
                ),
                (true, false) => format!(
                    "Lieferantenrechnung {number} von {supplier} weicht von der Bestellung ab, aber nicht jede Zeile passt zu einer Bestellposition; eine Nettodifferenz lässt sich deshalb nicht nennen."
                ),
                (false, true) => format!(
                    "Supplier invoice {number} from {supplier} does not differ from the order."
                ),
                (false, false) => format!(
                    "Lieferantenrechnung {number} von {supplier} weicht nicht von der Bestellung ab."
                ),
            };
        };
        let difference = amount::of_value(difference, language);
        let lines = cell("price_differences").map_or_else(String::new, |lines| {
            format!(" ({})", calculation(lines, language))
        });
        if english {
            format!(
                "Supplier invoice {number} from {supplier}: net difference{to} {difference}{lines}."
            )
        } else {
            format!(
                "Lieferantenrechnung {number} von {supplier}: Nettodifferenz {zur} {difference}{lines}."
            )
        }
    };
    table
        .rows
        .iter()
        .take(5)
        .map(one)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_difference_of_one_supplier_invoice_is_asked_by_its_number() {
        for (text, language) in [
            ("Wie hoch ist die Nettodifferenz zu 4712?", Language::German),
            (
                "Welche Differenz in EUR hat die Lieferantenrechnung 4712?",
                Language::German,
            ),
            (
                "What is the net difference of invoice 4712?",
                Language::English,
            ),
        ] {
            assert_eq!(recognize(text), Some(("4712".into(), language)), "{text}");
        }
        for text in [
            "Welche Differenz ist zwischen 12 und 15 Stück?",
            "Wie hoch ist die Zählungsdifferenz bei PRT-3170?",
            "Was steht auf Rechnung 4712?",
        ] {
            assert_eq!(recognize(text), None, "{text}");
        }
        let turns = [Turn {
            question: "Warum ist Rechnung SI-2026-4712 beanstandet?".into(),
            answer: String::new(),
            ..Turn::default()
        }];
        let question = follow_up("Und wie hoch ist die Differenz netto?", &turns).unwrap();
        assert_eq!(recognize(&question).unwrap().0, "SI-2026-4712");
    }

    #[test]
    fn a_calculation_reads_in_the_language_of_the_answer() {
        let lines = "PRT-3.1: 25 × 3.59 = 89.75; B: 1 × -1.00 = -1.00";
        assert_eq!(
            calculation(lines, Language::German),
            "PRT-3.1: 25 × 3,59 = 89,75; B: 1 × -1,00 = -1,00"
        );
        assert_eq!(calculation(lines, Language::English), lines);
    }
}
