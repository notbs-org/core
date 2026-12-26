//! Where a record stands in its process, for boards and the process bar of a record file.
//! Each owner derives the stage of its own records; the stage list of a kind comes from the
//! owner (and the company's process), never from the reader.
use super::{Actor, RecordRef, Title};
use serde::{Deserialize, Serialize};

/// How the record is doing in its stage.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    #[default]
    Ok,
    /// It will probably miss its due date, e.g. a supplier date after it.
    AtRisk,
    /// It cannot go on without someone acting, e.g. a part nobody ordered.
    Blocked,
}

/// One stage of a kind's process: a board column, a step of the process bar.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Stage {
    pub id: String,
    /// Translation key, e.g. `sales-order.stage.procurement`, and the English fallback.
    pub key: String,
    pub text: String,
}

impl Stage {
    pub fn new(kind: &str, id: &str, text: &str) -> Self {
        Self {
            id: id.to_owned(),
            key: format!("{kind}.stage.{id}"),
            text: text.to_owned(),
        }
    }
}

/// `done` of `total`, e.g. 8 of 12 parts there.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub done: u32,
    pub total: u32,
}

/// One record on a board: its card.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct RecordStage {
    pub record: RecordRef,
    /// The card's title and subtitle, e.g. the customer and the order value.
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    /// The id of one of the board's stages.
    pub stage: String,
    pub severity: Health,
    /// Since when (RFC 3339) the record has had this severity, where the owner keeps track;
    /// absent when ok or unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity_since: Option<String>,
    /// Why it is at risk or blocked, most severe first; empty when ok.
    #[serde(default)]
    pub reasons: Vec<Reason>,
    /// `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    /// Nobody could look whether the due date holds: no warning is no all-clear here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub due_unchecked: bool,
    /// Who took the current step over, once work items exist; absent means the area owns it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<Actor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    /// API path of the record's file (or timeline).
    pub file: String,
    /// What to do next, derived from the record's facts and reasons; absent when nothing is
    /// to do or the owner cannot tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<NextStep>,
}

/// A short, data-grounded hint: the step, its parameters (numbers, dates, names) and the
/// record it is about (e.g. the purchase order to chase). A hint only; nothing is done.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct NextStep {
    #[serde(flatten)]
    pub title: Title,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<RecordRef>,
}

/// A reason with its own health and an optional record it points to (e.g. the late purchase
/// order).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Reason {
    pub severity: Health,
    #[serde(flatten)]
    pub title: Title,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<RecordRef>,
    /// Further records the reason names, e.g. the assembly order a late part holds up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<RecordRef>,
}

impl RecordStage {
    /// Adds a reason; the record's severity is the worst of its reasons.
    pub fn reason(&mut self, reason: Reason) {
        self.severity = self.severity.max(reason.severity);
        self.reasons.push(reason);
        self.reasons
            .sort_by_key(|reason| std::cmp::Reverse(reason.severity));
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub ok: u32,
    pub at_risk: u32,
    pub blocked: u32,
    /// How many of all, whatever their health, have a due date nobody could check.
    #[serde(default)]
    pub unchecked: u32,
}

/// A stage with how many of the board's records are in it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Column {
    #[serde(flatten)]
    pub stage: Stage,
    pub count: u32,
}

/// The board of one kind: its columns with counts, the health summary and the cards.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Board {
    pub kind: String,
    pub columns: Vec<Column>,
    pub summary: Summary,
    pub items: Vec<RecordStage>,
    /// More records matched than the board shows.
    #[serde(default)]
    pub truncated: bool,
    /// Owners whose facts could not be read; stages and health use what was readable.
    #[serde(default)]
    pub incomplete: Vec<String>,
}

impl Board {
    /// Columns and summary over `all` (the records matching the non-stage filters); the cards
    /// are those `keep` selects (stage and health filters).
    pub fn new(
        kind: &str,
        stages: Vec<Stage>,
        all: Vec<RecordStage>,
        keep: impl Fn(&RecordStage) -> bool,
    ) -> Self {
        let mut summary = Summary::default();
        for item in &all {
            summary.unchecked += u32::from(item.due_unchecked);
            match item.severity {
                Health::Ok => summary.ok += 1,
                Health::AtRisk => summary.at_risk += 1,
                Health::Blocked => summary.blocked += 1,
            }
        }
        let columns = stages
            .into_iter()
            .map(|stage| Column {
                count: all.iter().filter(|item| item.stage == stage.id).count() as u32,
                stage,
            })
            .collect();
        Self {
            kind: kind.to_owned(),
            columns,
            summary,
            items: all.into_iter().filter(|item| keep(item)).collect(),
            truncated: false,
            incomplete: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use uuid::Uuid;

    fn card(stage: &str, health: Health) -> RecordStage {
        let mut card = RecordStage {
            record: RecordRef::new("sales-order", Uuid::from_u128(1), None),
            title: "Synthetic".into(),
            subtitle: None,
            stage: stage.into(),
            severity: Health::Ok,
            severity_since: None,
            reasons: Vec::new(),
            due: None,
            due_unchecked: false,
            assignee: None,
            progress: None,
            file: String::new(),
            next_step: None,
        };
        if health != Health::Ok {
            card.reason(Reason {
                severity: health,
                title: Title {
                    key: "k".into(),
                    params: BTreeMap::new(),
                    text: String::new(),
                },
                record: None,
                refs: Vec::new(),
            });
        }
        card
    }

    #[test]
    fn columns_count_every_matching_record_and_cards_follow_the_filter() {
        let stages = vec![
            Stage::new("sales-order", "procurement", "Procurement"),
            Stage::new("sales-order", "shipment", "Shipment"),
        ];
        let all = vec![
            card("procurement", Health::Blocked),
            card("procurement", Health::Ok),
            RecordStage {
                due_unchecked: true,
                ..card("shipment", Health::AtRisk)
            },
        ];
        let board = Board::new("sales-order", stages, all, |item| item.stage == "shipment");
        let counts: Vec<u32> = board.columns.iter().map(|column| column.count).collect();
        assert_eq!(counts, [2, 1]);
        assert_eq!(board.columns[0].stage.key, "sales-order.stage.procurement");
        assert_eq!(
            board.summary,
            Summary {
                ok: 1,
                at_risk: 1,
                blocked: 1,
                unchecked: 1,
            }
        );
        assert_eq!(board.items.len(), 1);
        assert_eq!(board.items[0].severity, Health::AtRisk);
    }
}
