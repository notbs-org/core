//! What changed for the customer between two versions of a quotation: lines, texts and prices.
//! Why it changed (hours, cost, markup) is the calculation's business and not said here.
use super::{Line, Offer};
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

/// A line keeps its ID when a version is copied or written from the calculation. After it was
/// edited by hand, the same article under the same name is the same line.
fn same(before: &Line, after: &Line) -> bool {
    before.article() == after.article() && before.name() == after.name()
}

pub(crate) fn changes(before: &Offer, after: &Offer) -> OfferChanges {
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
