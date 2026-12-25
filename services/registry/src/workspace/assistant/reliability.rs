//! "Welcher Lieferant ist am unzuverlässigsten?": suppliers by the share of their purchase
//! orders that came late or are overdue now, as Procurement counts them.
use super::Language;
use nabs_assistant_tools::Table;
use serde_json::{Map, Value};
use std::cmp::Ordering;

pub(super) const TOOL: &str = "supplier_reliability";
const SHOWN: usize = 4;

/// Whether the question asks for the most reliable suppliers, and its language. A question that
/// names a supplier or adds anything else stays with the other answers.
pub(super) fn recognize(text: &str) -> Option<(bool, Language)> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let german = words
        .iter()
        .any(|word| ["lieferant", "lieferanten"].contains(word));
    if !german && !words.iter().any(|w| ["supplier", "suppliers"].contains(w)) {
        return None;
    }
    let mut best = None;
    for word in words {
        match word {
            "unzuverlässig" | "unzuverlässigste" | "unzuverlässigster" | "unzuverlässigsten"
            | "unpünktlich" | "unpünktlichsten" | "unreliable" => best = Some(false),
            "zuverlässig" | "zuverlässigste" | "zuverlässigster" | "zuverlässigsten"
            | "pünktlichsten" | "reliable" => {
                best = Some(true);
            }
            "least" => {}
            "welcher" | "welche" | "welchem" | "ist" | "sind" | "der" | "die" | "unser"
            | "unsere" | "am" | "lieferant" | "lieferanten" | "wer" | "liefert" | "liefern"
            | "which" | "supplier" | "suppliers" | "is" | "are" | "the" | "our" | "most"
            | "who" => {}
            _ => return None,
        }
    }
    let best = best? && !text.contains("least ");
    Some((
        best,
        if german {
            Language::German
        } else {
            Language::English
        },
    ))
}

fn count(row: &Map<String, Value>, key: &str) -> u64 {
    row.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// Late orders and all counted orders.
fn late(row: &Map<String, Value>) -> (u64, u64) {
    let (delivered, overdue) = (count(row, "delivered"), count(row, "overdue"));
    let late = delivered.saturating_sub(count(row, "on_time")) + overdue;
    (late, delivered + overdue)
}

pub(super) fn text(table: &Table, best: bool, english: bool) -> String {
    let pick = |en: String, de: String| if english { en } else { de };
    let mut rows: Vec<&Map<String, Value>> = table.rows.iter().collect();
    if rows.is_empty() {
        return pick(
            "No supplier has delivered a purchase order yet, and none is overdue.".into(),
            "Noch hat kein Lieferant eine Bestellung geliefert, und keine ist überfällig.".into(),
        );
    }
    if !best {
        rows.retain(|row| late(row).0 > 0);
        if rows.is_empty() {
            return pick(
                "None: every purchase order received so far came on time, and none is overdue."
                    .into(),
                "Keiner: Alle bisher gelieferten Bestellungen kamen pünktlich, und keine ist überfällig."
                    .into(),
            );
        }
    }
    // Compares shares without dividing; with the same share more orders say more.
    let share = |a: &&Map<String, Value>, b: &&Map<String, Value>| -> Ordering {
        let ((late_a, all_a), (late_b, all_b)) = (late(a), late(b));
        (late_a * all_b).cmp(&(late_b * all_a))
    };
    rows.sort_by(|a, b| {
        let by_share = share(a, b);
        if best { by_share } else { by_share.reverse() }.then(late(b).1.cmp(&late(a).1))
    });
    let said: Vec<String> = rows
        .iter()
        .take(SHOWN)
        .map(|row| {
            let name = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("?");
            let (delivered, on_time, overdue) = (
                count(row, "delivered"),
                count(row, "on_time"),
                count(row, "overdue"),
            );
            let mut parts = Vec::new();
            if delivered > 0 {
                parts.push(pick(
                    format!("{on_time} of {delivered} received purchase orders on time"),
                    format!("{on_time} von {delivered} gelieferten Bestellungen pünktlich"),
                ));
            }
            if overdue > 0 {
                parts.push(pick(
                    format!("{overdue} open overdue"),
                    format!("{overdue} offene überfällig"),
                ));
            }
            format!(
                "{} ({}): {}.",
                name("supplier"),
                name("code"),
                parts.join(", ")
            )
        })
        .collect();
    let lead = match (best, said.len()) {
        (false, 1) => pick(
            "Only one supplier was late.".into(),
            "Nur ein Lieferant war unpünktlich.".into(),
        ),
        (false, _) => pick(
            "The least reliable first.".into(),
            "Der unzuverlässigste zuerst.".into(),
        ),
        (true, _) => pick(
            "The most reliable first.".into(),
            "Der zuverlässigste zuerst.".into(),
        ),
    };
    format!("{lead} {}", said.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn asks_for_the_suppliers_and_for_none_in_particular() {
        for (asked, best) in [
            ("welcher lieferant ist am unzuverlässigsten", false),
            ("welche lieferanten sind unzuverlässig", false),
            ("welcher ist unser zuverlässigster lieferant", true),
            ("which supplier is the least reliable", false),
            ("which supplier is the most reliable", true),
        ] {
            assert_eq!(
                recognize(asked).map(|(best, _)| best),
                Some(best),
                "{asked}"
            );
        }
        for other in [
            "wie zuverlässig liefert l-20001",
            "welcher lieferant liefert motoren",
        ] {
            assert_eq!(recognize(other), None, "{other}");
        }
    }

    #[test]
    fn late_deliveries_and_overdue_orders_count_together() {
        let row = |supplier: &str, delivered: u64, on_time: u64, overdue: u64| {
            json!({"supplier": supplier, "code": "L-1", "delivered": delivered,
                "on_time": on_time, "overdue": overdue})
            .as_object()
            .cloned()
            .unwrap()
        };
        let table = |rows: Vec<Map<String, Value>>| {
            let spec = nabs_assistant_tools::Spec {
                name: TOOL.into(),
                description: String::new(),
                permission: String::new(),
                kind: "supplier".into(),
                parameters: Vec::new(),
                columns: Vec::new(),
            };
            let total = rows.len() as u64;
            Table::new(&spec, Map::new(), rows, total)
        };
        let some = table(vec![
            row("Gut", 5, 5, 0),
            row("Halb", 2, 1, 0),
            row("Spät", 1, 0, 1),
        ]);
        let worst = text(&some, false, false);
        assert!(
            worst.find("Spät").unwrap() < worst.find("Halb").unwrap(),
            "{worst}"
        );
        assert!(!worst.contains("Gut"), "{worst}");
        assert!(text(&some, true, false).starts_with("Der zuverlässigste zuerst. Gut"));
        assert!(text(&table(vec![row("Gut", 5, 5, 0)]), false, false).starts_with("Keiner:"));
    }
}
