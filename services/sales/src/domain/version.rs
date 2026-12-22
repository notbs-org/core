//! What changed for the customer between two versions of a quotation: lines, texts and prices.
//! Why it changed (hours, cost, markup) is the calculation's business and not said here.
use super::{Line, QuotedOffer};
use nabs_values::{Money, Quantity};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChangeKind {
    Added,
    Removed,
    Changed,
}

#[derive(Debug, Serialize)]
pub(crate) struct LineSide {
    pub name: String,
    pub quantity: Quantity,
    pub net: Money,
}

#[derive(Debug, Serialize)]
pub(crate) struct LineChange {
    pub kind: ChangeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<LineSide>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<LineSide>,
    /// The text or name reads differently.
    pub text_changed: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct OfferChanges {
    pub lines: Vec<LineChange>,
    pub total_before: Money,
    pub total_after: Money,
}

fn side(line: &Line) -> LineSide {
    LineSide {
        name: line.name().to_owned(),
        quantity: line.quantity().clone(),
        net: *line.net(),
    }
}

/// The same article under the same name is the same line, also after its price or text was
/// edited. A renamed one is still found by its ID when a version was copied or written from the
/// calculation.
fn same(before: &Line, after: &Line) -> bool {
    before.article() == after.article() && before.name() == after.name()
}

/// The offer with the IDs of the lines it had before, so an edited line can still be followed.
pub(crate) fn keep_ids(before: &QuotedOffer, after: QuotedOffer) -> QuotedOffer {
    let mut left: Vec<&Line> = before.lines().iter().collect();
    let ids: Vec<_> = after
        .lines()
        .iter()
        .map(|line| {
            let known = left.iter().position(|old| same(old, line));
            known.map_or(line.id, |index| left.remove(index).id)
        })
        .collect();
    after.with_line_ids(ids)
}

pub(crate) fn changes(before: &QuotedOffer, after: &QuotedOffer) -> OfferChanges {
    let mut left: Vec<&Line> = before.lines().iter().collect();
    let mut found: Vec<Option<&Line>> = after
        .lines()
        .iter()
        .map(|line| {
            let index = left.iter().position(|old| old.id == line.id)?;
            Some(left.remove(index))
        })
        .collect();
    for (line, found) in after.lines().iter().zip(&mut found) {
        if found.is_none()
            && let Some(index) = left.iter().position(|old| same(old, line))
        {
            *found = Some(left.remove(index));
        }
    }
    let mut lines: Vec<LineChange> = after
        .lines()
        .iter()
        .zip(found)
        .filter_map(|(line, found)| {
            let Some(old) = found else {
                return Some(LineChange {
                    kind: ChangeKind::Added,
                    before: None,
                    after: Some(side(line)),
                    text_changed: false,
                });
            };
            let text_changed = old.text() != line.text() || old.name() != line.name();
            (text_changed || old.net() != line.net() || old.quantity() != line.quantity()).then(
                || LineChange {
                    kind: ChangeKind::Changed,
                    before: Some(side(old)),
                    after: Some(side(line)),
                    text_changed,
                },
            )
        })
        .collect();
    lines.extend(left.into_iter().map(|line| LineChange {
        kind: ChangeKind::Removed,
        before: Some(side(line)),
        after: None,
        text_changed: false,
    }));
    OfferChanges {
        lines,
        total_before: *before.total_amount(),
        total_after: *after.total_amount(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::OfferInput;
    use serde_json::{Value, json};
    use uuid::Uuid;

    fn offer(lines: &[(&str, &str, Option<&str>)]) -> QuotedOffer {
        let customer = serde_json::from_value(json!({
            "id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10", "revision": 1, "code": "CUS-SYNTH",
            "name": "Synthetic Customer", "profile": {
                "address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "delivery_address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "payment_days": 30, "currency": "EUR", "language": "de"},
        }))
        .unwrap();
        let lines: Vec<Value> = lines
            .iter()
            .map(|(title, amount, text)| {
                let one = json!({"value": "1", "unit": "LS"});
                json!({"title": title, "quantity": one, "text": text,
                       "unit_price": {"amount": amount, "currency": "EUR", "per": one}})
            })
            .collect();
        let input: OfferInput = serde_json::from_value(
            json!({"customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10", "lines": lines}),
        )
        .unwrap();
        assert!(input.is_valid());
        QuotedOffer::new(&input, Some(customer), &[]).unwrap()
    }

    #[test]
    fn names_what_a_later_version_changes_for_the_customer() {
        let before = offer(&[
            ("Robot", "55200", None),
            ("Gripper", "27200", None),
            ("Fence", "10500", None),
        ]);
        let after = offer(&[
            ("Robot", "55200", Some("With base")),
            ("Gripper", "29400", None),
            ("Test run", "900", None),
        ]);
        let after = keep_ids(&before, after);
        assert_eq!(after.lines()[1].id, before.lines()[1].id);
        let found = changes(&before, &after);
        let brief: Vec<_> = found
            .lines
            .iter()
            .map(|line| {
                let side = line.after.as_ref().or(line.before.as_ref()).unwrap();
                (line.kind, side.name.as_str(), line.text_changed)
            })
            .collect();
        assert_eq!(
            brief,
            [
                (ChangeKind::Changed, "Robot", true),
                (ChangeKind::Changed, "Gripper", false),
                (ChangeKind::Added, "Test run", false),
                (ChangeKind::Removed, "Fence", false),
            ]
        );
        assert_eq!(found.total_before.amount(), "92900.00");
        assert_eq!(found.total_after.amount(), "85500.00");
        // A renamed line is found by the ID it kept.
        let ids: Vec<Uuid> = before.lines().iter().map(|line| line.id).collect();
        let renamed = offer(&[
            ("Robot cell", "55200", None),
            ("Gripper", "27200", None),
            ("Fence", "10500", None),
        ]);
        let found = changes(&before, &renamed.with_line_ids(ids));
        assert_eq!(
            (found.lines.len(), found.lines[0].kind),
            (1, ChangeKind::Changed)
        );
        assert!(changes(&before, &before).lines.is_empty());
    }
}
