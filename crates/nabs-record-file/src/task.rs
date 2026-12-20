//! Open work for people: one item per record step that needs someone. Items are derived from
//! the records' own state, so an item disappears by itself once the step is done in the system.
//! The area (a role) owns an item; a person may only take it over. Nothing here knows about
//! orders: every kind of record (customer order, purchase order, quotation, complaint, service
//! order, article) maps its open steps into this shape.
use super::{RecordRef, Severity, Title};
use serde::{Deserialize, Serialize};

/// Who took an item over and when (RFC 3339).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct TakenOver {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub at: String,
}

/// One piece of open work.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WorkItem {
    /// Stable while the step is open: `<kind>:<record id>`.
    pub id: String,
    /// What has to be done, e.g. `purchase-order-unconfirmed`.
    pub kind: String,
    pub record: RecordRef,
    /// The role whose area owns the item, e.g. `purchasing`; `personal` for the person's own.
    pub area: String,
    /// Translation key `task.<kind>` with its parameters, and the English fallback.
    pub title: Title,
    /// A second line, e.g. why an order is blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Title>,
    /// The records the detail is about, as evidence: e.g. the late purchase order with the
    /// supplier's confirmation and the assembly order it holds up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<RecordRef>,
    /// `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    pub severity: Severity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_over_by: Option<TakenOver>,
    /// Since when the work is open (RFC 3339), when the record says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// When the item was derived from the record (RFC 3339).
    pub derived_at: String,
}

impl WorkItem {
    /// The stable id of the step `kind` on `record`.
    pub fn id_of(kind: &str, record: &RecordRef) -> String {
        format!("{kind}:{}", record.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use uuid::Uuid;

    #[test]
    fn an_item_serializes_without_empty_optionals() {
        let record = RecordRef::new("sales-order", Uuid::from_u128(7), Some("SO-00000007"));
        let item = WorkItem {
            id: WorkItem::id_of("sales-order-confirm", &record),
            kind: "sales-order-confirm".into(),
            record,
            area: "sales".into(),
            title: Title {
                key: "task.sales-order-confirm".into(),
                params: BTreeMap::new(),
                text: "Confirm order".into(),
            },
            detail: None,
            refs: Vec::new(),
            due: None,
            severity: Severity::Info,
            taken_over_by: None,
            since: None,
            derived_at: "2026-01-01T00:00:00Z".into(),
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(
            json["id"],
            "sales-order-confirm:00000000-0000-0000-0000-000000000007"
        );
        assert!(json.get("taken_over_by").is_none() && json.get("due").is_none());
        assert_eq!(json["severity"], "info");
    }
}
