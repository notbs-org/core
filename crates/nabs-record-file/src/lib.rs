//! The generic shapes of a record file: the timeline of a record (`Timeline`) and, for boards
//! and the process bar, the stage it is in (`stage`). Nothing here knows about orders; every
//! service maps its own records into these shapes and serves them.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

pub mod stage;
pub mod task;

/// A record somewhere in the system, e.g. `sales-order` / id / `SO-00000012`. Kinds use the names
/// Documents already uses for links (`sales-order`, `sales-quotation`, `sales-invoice`,
/// `purchase-order`, ...).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct RecordRef {
    pub kind: String,
    pub id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<String>,
}

impl RecordRef {
    pub fn new(kind: &str, id: Uuid, number: Option<&str>) -> Self {
        Self {
            kind: kind.to_owned(),
            id,
            number: number.map(str::to_owned),
        }
    }
}

/// Where an entry's information came from.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A person in a screen.
    User,
    /// Prepared by the assistant and confirmed by a person.
    Assistant,
    Mail,
    Document,
    Bom,
    SupplierConfirmation,
    EInvoice,
    Import,
    /// A configured rule, e.g. a reorder point.
    Rule,
    /// A scheduled job or another service's event.
    System,
    /// Older data that did not record its source; never a guess. Also what a reader makes of a
    /// source it does not know yet.
    #[serde(other)]
    Unrecorded,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    #[default]
    Info,
    /// A deviation worth a look, e.g. a supplier date later than ordered.
    Warning,
    /// A problem: a cancellation, a dispute, a delay past the due date.
    Problem,
}

/// Who did it: the actor id from the token and the display name it had at the time.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Actor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// What happened, as a key the UI translates with its parameters, plus a plain English text
/// for readers without the key (the assistant, logs).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Title {
    pub key: String,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    pub text: String,
}

/// A file that belongs to an entry. `href` is the API path that serves it with the reader's
/// own token; `document_id` names a Documents document when there is one.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Attachment {
    pub name: String,
    pub media_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_id: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Entry {
    /// Stable within the record: the same fact always has the same id.
    pub id: String,
    /// RFC 3339.
    pub at: String,
    /// The record the entry belongs to.
    pub record: RecordRef,
    pub source: Source,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<Actor>,
    pub title: Title,
    /// Other records the entry points to.
    #[serde(default)]
    pub refs: Vec<RecordRef>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub severity: Severity,
}

impl Entry {
    /// An entry `fact` of `record`, e.g. `confirmed` or `shipment:<id>`.
    pub fn new(
        record: &RecordRef,
        fact: &str,
        at: &str,
        source: Source,
        key: &str,
        text: impl Into<String>,
    ) -> Self {
        Self {
            id: format!("{}:{}:{fact}", record.kind, record.id),
            at: at.to_owned(),
            record: record.clone(),
            source,
            actor: None,
            title: Title {
                key: key.to_owned(),
                params: BTreeMap::new(),
                text: text.into(),
            },
            refs: Vec::new(),
            attachments: Vec::new(),
            severity: Severity::Info,
        }
    }

    /// Who did it; nothing when neither is known.
    #[must_use]
    pub fn by(mut self, id: Option<&str>, name: Option<&str>) -> Self {
        if id.is_some() || name.is_some() {
            self.actor = Some(Actor {
                id: id.map(str::to_owned),
                name: name.map(str::to_owned),
            });
        }
        self
    }

    #[must_use]
    pub fn param(mut self, name: &str, value: impl Into<String>) -> Self {
        self.title.params.insert(name.to_owned(), value.into());
        self
    }

    #[must_use]
    pub fn refer(mut self, record: RecordRef) -> Self {
        self.refs.push(record);
        self
    }

    #[must_use]
    pub fn attach(mut self, attachment: Attachment) -> Self {
        self.attachments.push(attachment);
        self
    }

    #[must_use]
    pub fn severity(mut self, severity: Severity) -> Self {
        self.severity = severity;
        self
    }
}

/// A record related to the one the timeline is about, with its state and where its own
/// timeline is, so a reader moves between files in both directions.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Link {
    pub record: RecordRef,
    /// The owner's own state word, e.g. `confirmed`, `issued`, `paid`, when the linking
    /// service knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// The API path of the linked record's own timeline.
    pub timeline: String,
}

/// The timeline of one record, newest first.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Timeline {
    pub record: RecordRef,
    pub entries: Vec<Entry>,
    #[serde(default)]
    pub links: Vec<Link>,
    /// Owners whose part could not be read (not reachable, or the reader may not read it).
    /// Their entries are missing, never guessed.
    #[serde(default)]
    pub incomplete: Vec<String>,
}

fn instant(at: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(at, &Rfc3339).ok()
}

impl Timeline {
    pub fn new(record: RecordRef) -> Self {
        Self {
            record,
            entries: Vec::new(),
            links: Vec::new(),
            incomplete: Vec::new(),
        }
    }

    pub fn missing(&mut self, owner: &str) {
        if !self.incomplete.iter().any(|known| known == owner) {
            self.incomplete.push(owner.to_owned());
        }
    }

    /// Adds another owner's part: its entries and links, once each.
    pub fn merge(&mut self, other: Self) {
        self.entries.extend(other.entries);
        self.links.extend(other.links);
        for owner in other.incomplete {
            self.missing(&owner);
        }
    }

    /// Newest first; the same entry or link once. Entries at the same instant keep a stable
    /// order by id.
    #[must_use]
    pub fn finish(mut self) -> Self {
        let mut seen = HashSet::new();
        self.entries
            .retain(|entry| seen.insert((entry.record.kind.clone(), entry.id.clone())));
        self.entries.sort_by(|a, b| {
            instant(&b.at)
                .cmp(&instant(&a.at))
                .then_with(|| a.id.cmp(&b.id))
        });
        let mut seen = HashSet::new();
        let own = (self.record.kind.clone(), self.record.id);
        self.links.retain(|link| {
            let key = (link.record.kind.clone(), link.record.id);
            key != own && seen.insert(key)
        });
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order() -> RecordRef {
        RecordRef::new("sales-order", Uuid::from_u128(1), Some("SO-00000001"))
    }

    #[test]
    fn entries_are_newest_first_once_each_and_offsets_compare_as_instants() {
        let order = order();
        let early = Entry::new(
            &order,
            "a",
            "2026-12-01T10:00:00+02:00",
            Source::User,
            "k",
            "",
        );
        let late = Entry::new(&order, "b", "2026-12-01T09:00:00Z", Source::Mail, "k", "");
        let mut timeline = Timeline::new(order.clone());
        timeline.entries = vec![early.clone(), late.clone(), early.clone()];
        let mut other = Timeline::new(order.clone());
        other.missing("procurement");
        other.links.push(Link {
            record: order.clone(),
            state: None,
            timeline: String::new(),
        });
        timeline.merge(other);
        let timeline = timeline.finish();
        assert_eq!(timeline.entries, vec![late, early]);
        assert_eq!(timeline.incomplete, vec!["procurement"]);
        assert!(
            timeline.links.is_empty(),
            "the record does not link to itself"
        );
    }

    #[test]
    fn an_unknown_source_reads_as_unrecorded() {
        let entry: Entry = serde_json::from_value(serde_json::json!({
            "id": "x", "at": "2026-12-01T09:00:00Z", "source": "telepathy",
            "record": {"kind": "sales-order", "id": Uuid::from_u128(1)},
            "title": {"key": "k", "text": "t"}
        }))
        .unwrap();
        assert_eq!(entry.source, Source::Unrecorded);
        assert_eq!(entry.severity, Severity::Info);
    }
}
