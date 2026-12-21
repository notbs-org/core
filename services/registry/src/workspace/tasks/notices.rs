//! Notifications for the Workspace inbox, derived like the task list: from open work in the
//! caller's areas and the owners' logs, read with the caller's token. Nothing is stored; an
//! occurrence has a stable id (a hash of what happened), so it shows once and the inbox keeps
//! the person's read/done state for it. Recipients are the people of the area that owns the
//! work (the task model, #826), never the person who did it.
use super::{Collected, Workspace, bearer, collect, may, now, sources};
use crate::workspace::owner::Owner;
use axum::http::{HeaderMap, StatusCode};
use nabs_record_file::{RecordRef, Severity, Title, task::WorkItem};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

/// Sales hears of blocked orders too (purchasing does the step).
pub(super) const SALES_ACT: &str = "sales.order.change";
const MAIL_ACT: &str = "documents.mail.process";

pub(crate) const TAKEN_OVER: &str = "task.taken-over";
pub(crate) const BACK_TO_AREA: &str = "task.back-to-area";
pub(crate) const ORDER_BLOCKED: &str = "sales-order.blocked";
pub(crate) const ORDER_AT_RISK: &str = "sales-order.at-risk";
pub(crate) const MAIL_HIGH: &str = "mail.high-priority";
pub(crate) const EXPORT_FINISHED: &str = "export.finished";
pub(crate) const PURCHASE_CONFIRMED: &str = "purchase-order.confirmed";
pub(crate) const PURCHASE_OVERDUE: &str = "purchase-order.overdue";
pub(crate) const INVOICE_OVERDUE: &str = "sales-invoice.overdue";
pub(crate) const MAIL_ASSIGNED: &str = "mail.assigned";
pub(crate) const PROPOSAL_READY: &str = "assistant.proposal-ready";

/// Every kind of derived notice; a person can switch each off.
pub(crate) const CODES: &[&str] = &[
    TAKEN_OVER,
    BACK_TO_AREA,
    ORDER_BLOCKED,
    ORDER_AT_RISK,
    PURCHASE_CONFIRMED,
    PURCHASE_OVERDUE,
    INVOICE_OVERDUE,
    MAIL_HIGH,
    MAIL_ASSIGNED,
    PROPOSAL_READY,
    EXPORT_FINISHED,
];

/// One occurrence for the inbox.
#[derive(Debug)]
pub(crate) struct Notice {
    pub(crate) id: Uuid,
    pub(crate) code: &'static str,
    pub(crate) category: &'static str,
    pub(crate) severity: &'static str,
    pub(crate) occurred_at: OffsetDateTime,
    /// Key `notification.<code>`, its parameters and the English fallback.
    pub(crate) title: Title,
    /// A second line: the task, the reason, the mail's summary.
    pub(crate) detail: Option<Title>,
    /// The record the popup opens.
    pub(crate) record: RecordRef,
}

/// The same occurrence always has the same id.
fn notice_id(code: &str, parts: &[&str]) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(code.as_bytes());
    for part in parts {
        hash.update(b"\n");
        hash.update(part.as_bytes());
    }
    let digest = hash.finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

fn at(value: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339).ok()
}

fn title(code: &str, params: &[(&str, String)], text: &str) -> Title {
    let params: BTreeMap<String, String> = params
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect();
    let mut english = text.to_owned();
    for (name, value) in &params {
        english = english.replace(&format!("{{{name}}}"), value);
    }
    Title {
        key: format!("notification.{code}"),
        params,
        text: english,
    }
}

fn param(item: &WorkItem, name: &str) -> String {
    item.title.params.get(name).cloned().unwrap_or_default()
}

/// Take-overs, absences, blocked and at-risk orders, high-priority mail from the caller's task
/// sections (only their areas' items are in there).
fn from_work(collected: &Collected) -> Vec<Notice> {
    let me = collected.scope.actor;
    let sections = &collected.sections;
    let mut found = Vec::new();
    for shown in &sections.others {
        let item = &shown.item;
        let Some(taker) = &item.taken_over_by else {
            continue;
        };
        let Some(occurred_at) = at(&taker.at) else {
            continue;
        };
        let person = taker.name.clone().unwrap_or_default();
        found.push(Notice {
            id: notice_id(TAKEN_OVER, &[&item.id, &taker.id, &taker.at]),
            code: TAKEN_OVER,
            category: "task",
            severity: "info",
            occurred_at,
            title: title(
                TAKEN_OVER,
                &[("person", person)],
                "{person} took over a task of your area",
            ),
            detail: Some(item.title.clone()),
            record: item.record.clone(),
        });
    }
    let all = sections
        .mine
        .iter()
        .chain(&sections.unowned)
        .chain(&sections.others)
        .map(|shown| &shown.item);
    for item in all.clone().filter(|item| item.taken_over_by.is_none()) {
        // An absent person's take-over: the item is open in the area again.
        let Some(taker) = collected.taken.get(&item.id) else {
            continue;
        };
        let Some(absence) = taker
            .id
            .parse::<Uuid>()
            .ok()
            .filter(|person| *person != me)
            .and_then(|person| collected.absent.get(&person))
        else {
            continue;
        };
        let Some(occurred_at) = at(&absence.since).max(at(&taker.at)) else {
            continue;
        };
        found.push(Notice {
            id: notice_id(BACK_TO_AREA, &[&item.id, &taker.id, &absence.since]),
            code: BACK_TO_AREA,
            category: "task",
            severity: "info",
            occurred_at,
            title: title(
                BACK_TO_AREA,
                &[("person", taker.name.clone().unwrap_or_default())],
                "{person} is absent: the task is open in your area again",
            ),
            detail: Some(item.title.clone()),
            record: item.record.clone(),
        });
    }
    for item in all.chain(&collected.blocked_for_sales) {
        let Some(since) = item.since.as_deref() else {
            continue;
        };
        let Some(occurred_at) = at(since) else {
            continue;
        };
        let (code, category, text) = match item.kind.as_str() {
            "sales-order-blocked" => (
                ORDER_BLOCKED,
                "business-alert",
                "Order {order} of {customer} is blocked",
            ),
            "sales-order-at-risk" => (
                ORDER_AT_RISK,
                "business-alert",
                "Order {order} of {customer} is at risk",
            ),
            "mail-new" if item.severity != Severity::Info => (
                MAIL_HIGH,
                "task",
                "High-priority mail from {from}: {subject}",
            ),
            _ => continue,
        };
        let params: Vec<(&str, String)> = if code == MAIL_HIGH {
            vec![
                ("from", param(item, "from")),
                ("subject", param(item, "subject")),
            ]
        } else {
            vec![
                ("order", param(item, "order")),
                ("customer", param(item, "customer")),
            ]
        };
        found.push(Notice {
            id: notice_id(code, &[&item.record.id.to_string(), since]),
            code,
            category,
            severity: "warning",
            occurred_at,
            title: title(code, &params, text),
            detail: item.detail.clone(),
            record: item.record.clone(),
        });
    }
    // Dates that passed: a purchase order the supplier did not deliver, an invoice the
    // customer did not pay. The occurrence is the day after the due date.
    for item in sections
        .mine
        .iter()
        .chain(&sections.unowned)
        .chain(&sections.others)
        .map(|shown| &shown.item)
    {
        let (code, text, params) = match item.kind.as_str() {
            "purchase-order-overdue" => (
                PURCHASE_OVERDUE,
                "Purchase order {purchase_order} from {supplier} is overdue",
                vec![
                    ("purchase_order", param(item, "purchase_order")),
                    ("supplier", param(item, "supplier")),
                ],
            ),
            "sales-invoice-overdue" => (
                INVOICE_OVERDUE,
                "Invoice {invoice} to {customer} is overdue",
                vec![
                    ("invoice", param(item, "invoice")),
                    ("customer", param(item, "customer")),
                ],
            ),
            _ => continue,
        };
        let Some(due) = item.due.as_deref() else {
            continue;
        };
        let Some(occurred_at) =
            time::Date::parse(due, &time::format_description::well_known::Iso8601::DATE)
                .ok()
                .and_then(time::Date::next_day)
                .map(|day| day.midnight().assume_utc())
        else {
            continue;
        };
        found.push(Notice {
            id: notice_id(code, &[&item.record.id.to_string(), due]),
            code,
            category: "business-alert",
            severity: "warning",
            occurred_at,
            title: title(code, &params, text),
            detail: None,
            record: item.record.clone(),
        });
    }
    for event in &collected.events {
        let Some(occurred_at) = at(&event.at) else {
            continue;
        };
        let params = event.params.clone();
        found.push(Notice {
            id: notice_id(event.code, &[&event.record.id.to_string(), &event.at]),
            code: PURCHASE_CONFIRMED,
            category: "business-event",
            severity: if event.warning { "warning" } else { "info" },
            occurred_at,
            title: title(
                PURCHASE_CONFIRMED,
                &params,
                "{supplier} confirmed purchase order {purchase_order} for {date}",
            ),
            detail: None,
            record: event.record.clone(),
        });
    }
    found
}

/// Mail a colleague assigned to records, for the people of the mail's role.
fn from_assigned_mail(page: &Value, me: Uuid, hears: impl Fn(&str) -> bool) -> Vec<Notice> {
    let Some(items) = page.get("items").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for mail in items {
        let (Some(id), Some(history)) = (
            mail.get("id")
                .and_then(Value::as_str)
                .and_then(|id| id.parse::<Uuid>().ok()),
            mail.get("history").and_then(Value::as_array),
        ) else {
            continue;
        };
        let role = mail
            .pointer("/work/role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !hears(role) {
            continue;
        }
        let text = |pointer: &str| {
            mail.pointer(pointer)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let Some(entry) = history
            .iter()
            .rev()
            .find(|entry| entry.get("action").and_then(Value::as_str) == Some("assigned"))
        else {
            continue;
        };
        let by = entry.get("actor_id").and_then(Value::as_str);
        let Some(when) = entry.get("at").and_then(Value::as_str) else {
            continue;
        };
        if by == Some(me.to_string().as_str()) {
            continue;
        }
        let Some(occurred_at) = at(when) else {
            continue;
        };
        found.push(Notice {
            id: notice_id(MAIL_ASSIGNED, &[&id.to_string(), when]),
            code: MAIL_ASSIGNED,
            category: "task",
            severity: "info",
            occurred_at,
            title: title(
                MAIL_ASSIGNED,
                &[("from", text("/from")), ("subject", text("/subject"))],
                "Mail from {from} was assigned: {subject}",
            ),
            detail: None,
            record: RecordRef::new("mail", id, None),
        });
    }
    found
}

/// The caller's own assistant proposals waiting for their confirmation.
fn from_proposals(pending: Vec<(Uuid, String, String)>) -> Vec<Notice> {
    pending
        .into_iter()
        .filter_map(|(id, summary, prepared)| {
            Some(Notice {
                id: notice_id(PROPOSAL_READY, &[&id.to_string()]),
                code: PROPOSAL_READY,
                category: "task",
                severity: "info",
                occurred_at: at(&prepared)?,
                title: title(
                    PROPOSAL_READY,
                    &[("summary", summary)],
                    "The assistant prepared: {summary}",
                ),
                detail: None,
                record: RecordRef::new("workspace-proposal", id, None),
            })
        })
        .collect()
}

/// The caller's own tax-advisor export runs from an export log (newest first).
fn from_exports(page: &Value, record_kind: &str, me: Uuid) -> Vec<Notice> {
    let Some(items) = page.get("items").and_then(Value::as_array) else {
        return Vec::new();
    };
    let text = |run: &Value, name: &str| {
        run.get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    items
        .iter()
        .filter(|run| text(run, "created_by") == me.to_string())
        .filter_map(|run| {
            let id: Uuid = text(run, "id").parse().ok()?;
            let created_at = text(run, "created_at");
            let invoices = run.get("invoice_count").and_then(Value::as_u64)?;
            Some(Notice {
                id: notice_id(EXPORT_FINISHED, &[record_kind, &id.to_string()]),
                code: EXPORT_FINISHED,
                category: "business-event",
                severity: "info",
                occurred_at: at(&created_at)?,
                title: title(
                    EXPORT_FINISHED,
                    &[
                        ("from", text(run, "from")),
                        ("to", text(run, "to")),
                        ("invoices", invoices.to_string()),
                    ],
                    "The export of {invoices} invoices from {from} to {to} is ready",
                ),
                detail: None,
                record: RecordRef::new(record_kind, id, None),
            })
        })
        .collect()
}

/// Newest first, each occurrence once, within `retention` and not in the future.
fn settle(mut found: Vec<Notice>, now: OffsetDateTime, retention: time::Duration) -> Vec<Notice> {
    let mut seen = BTreeSet::new();
    found.retain(|notice| {
        notice.occurred_at > now - retention
            && notice.occurred_at <= now + time::Duration::minutes(5)
            && seen.insert(notice.id)
    });
    found.sort_by_key(|notice| std::cmp::Reverse((notice.occurred_at, notice.id)));
    found
}

/// Everything the caller is to be told about now.
pub(crate) async fn derive(
    workspace: &Workspace,
    headers: &HeaderMap,
    retention: time::Duration,
) -> Result<Vec<Notice>, StatusCode> {
    let _slot = super::slot(workspace).await?;
    let collected = collect(workspace, headers, true).await?;
    let scope = collected.scope;
    let bearer = bearer(headers)?;
    let exports = [
        (
            Owner::Sales,
            "/v1/sales/invoice-exports?limit=20",
            "sales.invoice.export",
            "sales-invoice-export",
        ),
        (
            Owner::Procurement,
            "/v1/procurement/supplier-invoice-exports?limit=20",
            "procurement.supplier-invoice.export",
            "supplier-invoice-export",
        ),
    ];
    let reads =
        futures_util::future::join_all(exports.iter().map(|(owner, path, permission, _)| async {
            if !may(workspace, headers, permission) {
                return Err(sources::Failed::Denied);
            }
            sources::read(&workspace.owners, *owner, path, scope, &bearer).await
        }))
        .await;
    let mail = async {
        if !may(workspace, headers, MAIL_ACT) {
            return Err(sources::Failed::Denied);
        }
        sources::read(
            &workspace.owners,
            Owner::Documents,
            "/v1/documents/mail/work?state=assigned&limit=100",
            scope,
            &bearer,
        )
        .await
    }
    .await;
    let mut found = from_work(&collected);
    found.extend(from_proposals(workspace.proposals.prepared_at(scope)));
    match mail {
        Ok(page) => {
            let away: BTreeSet<Uuid> = collected.absent.keys().copied().collect();
            let company = collected.company.as_ref();
            found.extend(from_assigned_mail(&page, scope.actor, |role| {
                company.is_none_or(|company| {
                    super::arrange::in_area(company, role, MAIL_ACT, scope.actor, &away)
                })
            }));
        }
        Err(sources::Failed::Unauthorized) => return Err(StatusCode::UNAUTHORIZED),
        Err(_) => {}
    }
    for ((_, _, _, kind), read) in exports.iter().zip(reads) {
        match read {
            Ok(page) => found.extend(from_exports(&page, kind, scope.actor)),
            Err(sources::Failed::Unauthorized) => return Err(StatusCode::UNAUTHORIZED),
            Err(_) => {}
        }
    }
    let now = at(&now()?.at).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(settle(found, now, retention))
}

#[cfg(test)]
mod tests;
