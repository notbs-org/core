//! Open work derived from the owners' own lists, read with the caller's token: an owner only
//! answers with records the caller may read. Each kind names the permission that does its step;
//! once the step is done in the system the record leaves the list and the item is gone.
use super::arrange::Open;
use crate::workspace::{
    owner::{Owner, Owners},
    partner_notes::Note,
};
use axum::http::{HeaderValue, StatusCode};
use nabs_identity::Scope;
use nabs_record_file::{RecordRef, Severity, Title, task::WorkItem};
use serde_json::Value;
use std::collections::BTreeMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

/// What has to be done, which role's area does it by default, and the permission that does it.
pub(super) struct Kind {
    pub(super) id: &'static str,
    pub(super) area: &'static str,
    pub(super) act: &'static str,
    text: &'static str,
}

pub(super) const MAIL: Kind = Kind {
    id: "mail-new",
    area: "administrator",
    act: "documents.mail.process",
    text: "New mail: {subject}",
};
/// The company's mail does not arrive: customers and suppliers wait without anyone noticing.
pub(super) const MAILBOX_FAILING: Kind = Kind {
    id: "mailbox-failing",
    area: "administrator",
    act: "documents.mail.process",
    text: "Mail from {mailbox} is not arriving",
};
pub(super) const QUOTATION_ISSUE: Kind = Kind {
    id: "quotation-issue",
    area: "sales",
    act: "sales.quotation.issue",
    text: "Finish and send the quotation for {customer}",
};
/// A draft that was started before its customer was settled.
pub(super) const QUOTATION_CUSTOMER: Kind = Kind {
    id: "quotation-customer",
    area: "sales",
    act: "sales.quotation.draft.write",
    text: "Choose the customer for quotation {subject}",
};
pub(super) const QUOTATION_CONVERT: Kind = Kind {
    id: "quotation-convert",
    area: "sales",
    act: "sales.quotation.convert",
    text: "Quotation {quotation} was accepted: create the order",
};
pub(super) const ORDER_CONFIRM: Kind = Kind {
    id: "sales-order-confirm",
    area: "sales",
    act: "sales.order.confirm",
    text: "Confirm the order of {customer}",
};
pub(super) const ORDER_BLOCKED: Kind = Kind {
    id: "sales-order-blocked",
    area: "purchasing",
    act: "procurement.purchase-order.issue",
    text: "Order {order} is blocked",
};
pub(super) const ORDER_AT_RISK: Kind = Kind {
    id: "sales-order-at-risk",
    area: "sales",
    act: "sales.order.change",
    text: "Order {order} is at risk",
};
pub(super) const PURCHASE_UNCONFIRMED: Kind = Kind {
    id: "purchase-order-unconfirmed",
    area: "purchasing",
    act: "procurement.purchase-order.confirmation.write",
    text: "Purchase order {purchase_order} is not confirmed by {supplier}",
};
pub(super) const PURCHASE_OVERDUE: Kind = Kind {
    id: "purchase-order-overdue",
    area: "purchasing",
    act: "procurement.purchase-order.confirmation.write",
    text: "Purchase order {purchase_order} from {supplier} is overdue",
};
pub(super) const RECEIPT: Kind = Kind {
    id: "goods-receipt-expected",
    area: "warehouse",
    act: "inventory.purchase-receipt.post",
    text: "Goods expected for purchase order {purchase_order} from {supplier}",
};
pub(super) const SUPPLIER_INVOICE_CHECK: Kind = Kind {
    id: "supplier-invoice-check",
    area: "purchasing",
    act: "procurement.supplier-invoice.approve",
    text: "Check invoice {invoice} from {supplier}",
};
pub(super) const SUPPLIER_INVOICE_OVERDUE: Kind = Kind {
    id: "supplier-invoice-overdue",
    area: "purchasing",
    act: "procurement.supplier-invoice.approve",
    text: "Invoice {invoice} from {supplier} is due for payment",
};
pub(super) const SALES_INVOICE_OVERDUE: Kind = Kind {
    id: "sales-invoice-overdue",
    area: "sales",
    act: "sales.payment.record",
    text: "Invoice {invoice} to {customer} is overdue",
};
/// A period of a subscription, licence or maintenance contract started.
pub(super) const RECURRING_INVOICE_DUE: Kind = Kind {
    id: "recurring-invoice-due",
    area: "sales",
    act: "sales.invoice.issue",
    text: "Issue the invoice {title} for {customer}",
};
pub(super) const QUOTATION_FOLLOW_UP: Kind = Kind {
    id: "quotation-follow-up",
    area: "sales",
    act: "sales.quotation.record-decision",
    text: "Ask {customer} about quotation {quotation}",
};
pub(super) const ORDER_SHIP: Kind = Kind {
    id: "sales-order-ship",
    area: "warehouse",
    act: "inventory.shipment.write",
    text: "Ship order {order} to {customer}",
};
pub(super) const CONFIRMATION_MAIL: Kind = Kind {
    id: "supplier-confirmation-mail",
    area: "purchasing",
    act: "procurement.purchase-order.confirmation.write",
    text: "Apply the confirmation from {from}: {subject}",
};
pub(super) const REORDER: Kind = Kind {
    id: "reorder",
    area: "purchasing",
    act: "procurement.purchase-order.draft.write",
    text: "Reorder {article}: below its minimum stock",
};
pub(super) const ASSEMBLY: Kind = Kind {
    id: "assembly-order-complete",
    area: "warehouse",
    act: "manufacturing.assembly-order.complete",
    text: "Assemble {article} for order {order} ({assembly_order})",
};
pub(super) const SERVICE_CASE: Kind = Kind {
    id: "service-case",
    area: "warehouse",
    act: "inventory.instance.change",
    text: "Service case {case} for {unit}: {problem}",
};
pub(super) const MAINTENANCE: Kind = Kind {
    id: "maintenance-due",
    area: "warehouse",
    act: "inventory.instance.change",
    text: "Maintenance of {unit} ({sku}) is due",
};
pub(super) const PROPOSAL: Kind = Kind {
    id: "assistant-proposal",
    area: super::arrange::PERSONAL,
    act: "",
    text: "{summary}",
};

pub(super) const ARTICLE_DUPLICATE: Kind = Kind {
    id: "article-duplicate",
    area: "purchasing",
    act: "master-data.article.register",
    text: "Possible duplicate articles: {left} and {right}",
};
pub(super) const PARTNER_DUPLICATE: Kind = Kind {
    id: "partner-duplicate",
    area: "sales",
    act: "master-data.partner.register",
    text: "Possible duplicate partners: {left} and {right}",
};

pub(super) const ASSISTANT_REQUEST: Kind = Kind {
    id: "assistant-request",
    area: super::arrange::PERSONAL,
    act: "",
    text: "Your mail to the assistant: {subject}",
};

/// A note of one's own whose day to come back to it has come.
pub(super) const NOTE_REMINDER: Kind = Kind {
    id: "note-reminder",
    area: super::arrange::PERSONAL,
    act: "",
    text: "{partner}: {note}",
};

pub(super) const KINDS: &[&Kind] = &[
    &MAIL,
    &MAILBOX_FAILING,
    &QUOTATION_ISSUE,
    &QUOTATION_CUSTOMER,
    &QUOTATION_CONVERT,
    &ORDER_CONFIRM,
    &ORDER_BLOCKED,
    &ORDER_AT_RISK,
    &PURCHASE_UNCONFIRMED,
    &PURCHASE_OVERDUE,
    &RECEIPT,
    &SUPPLIER_INVOICE_CHECK,
    &SUPPLIER_INVOICE_OVERDUE,
    &SALES_INVOICE_OVERDUE,
    &RECURRING_INVOICE_DUE,
    &ARTICLE_DUPLICATE,
    &PARTNER_DUPLICATE,
    &ASSISTANT_REQUEST,
    &NOTE_REMINDER,
    &QUOTATION_FOLLOW_UP,
    &ORDER_SHIP,
    &CONFIRMATION_MAIL,
    &REORDER,
    &ASSEMBLY,
    &SERVICE_CASE,
    &MAINTENANCE,
    &PROPOSAL,
];

pub(super) fn kind(id: &str) -> Option<&'static Kind> {
    KINDS.iter().copied().find(|kind| kind.id == id)
}

/// One owner list family: who owns it, the read permission it needs and the kinds it yields.
pub(super) struct Source {
    pub(super) name: &'static str,
    pub(super) owner: Owner,
    pub(super) read: &'static str,
    pub(super) kinds: &'static [&'static Kind],
}

pub(super) const SOURCES: &[Source] = &[
    Source {
        name: "mail",
        owner: Owner::Documents,
        read: "documents.mail.process",
        kinds: &[&MAIL, &CONFIRMATION_MAIL],
    },
    Source {
        name: "mailboxes",
        owner: Owner::Documents,
        read: "documents.mail.read",
        kinds: &[&MAILBOX_FAILING],
    },
    Source {
        name: "quotations",
        owner: Owner::Sales,
        read: "sales.quotation.read",
        kinds: &[
            &QUOTATION_ISSUE,
            &QUOTATION_CUSTOMER,
            &QUOTATION_CONVERT,
            &QUOTATION_FOLLOW_UP,
        ],
    },
    Source {
        name: "orders",
        owner: Owner::Sales,
        read: "sales.order.read",
        kinds: &[&ORDER_CONFIRM, &ORDER_BLOCKED, &ORDER_AT_RISK, &ORDER_SHIP],
    },
    Source {
        name: "purchase-orders",
        owner: Owner::Procurement,
        read: "procurement.purchase-order.read",
        kinds: &[&PURCHASE_UNCONFIRMED, &PURCHASE_OVERDUE, &RECEIPT],
    },
    Source {
        name: "supplier-invoices",
        owner: Owner::Procurement,
        read: "procurement.supplier-invoice.read",
        kinds: &[&SUPPLIER_INVOICE_CHECK, &SUPPLIER_INVOICE_OVERDUE],
    },
    Source {
        name: "sales-invoices",
        owner: Owner::Sales,
        read: "sales.invoice.read",
        kinds: &[&SALES_INVOICE_OVERDUE],
    },
    Source {
        name: "recurring-invoices",
        owner: Owner::Sales,
        read: "sales.invoice.read",
        kinds: &[&RECURRING_INVOICE_DUE],
    },
    Source {
        name: "article-duplicates",
        owner: Owner::MasterData,
        read: "master-data.article.read",
        kinds: &[&ARTICLE_DUPLICATE],
    },
    Source {
        name: "partner-duplicates",
        owner: Owner::MasterData,
        read: "master-data.partner.read",
        kinds: &[&PARTNER_DUPLICATE],
    },
    Source {
        name: "reorder",
        owner: Owner::Procurement,
        read: "procurement.purchase-order.read",
        kinds: &[&REORDER],
    },
    Source {
        name: "assembly-orders",
        owner: Owner::Manufacturing,
        read: "manufacturing.assembly-order.read",
        kinds: &[&ASSEMBLY],
    },
    Source {
        name: "service-cases",
        owner: Owner::Inventory,
        read: "inventory.instance.read",
        kinds: &[&SERVICE_CASE],
    },
    Source {
        name: "maintenance",
        owner: Owner::Inventory,
        read: "inventory.instance.read",
        kinds: &[&MAINTENANCE],
    },
];

/// The open items of one source. `complete`: the list covers every record of its kinds in the
/// company, so a take-over of an item not in it belongs to a step that is done.
pub(super) struct Found {
    pub(super) open: Vec<Open>,
    pub(super) complete: bool,
    /// The owner could not read every fact behind its list (Sales without Procurement): items
    /// may be missing, so the source is named incomplete. A missing warning is no all-clear.
    pub(super) partial: bool,
    /// What happened recently, for the inbox (supplier confirmations).
    pub(super) events: Vec<Event>,
}

/// Something that happened to a record, from an owner's list: the inbox tells the area.
#[derive(Clone, Debug)]
pub(crate) struct Event {
    pub(crate) code: &'static str,
    pub(crate) at: String,
    pub(crate) by: Option<String>,
    pub(crate) area: &'static str,
    /// The permission of the area's step: its people hear of it.
    pub(crate) act: &'static str,
    pub(crate) record: RecordRef,
    pub(crate) params: Vec<(&'static str, String)>,
    pub(crate) warning: bool,
}

/// Why a source gave nothing.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failed {
    /// The caller may not read it; it is not part of their work.
    Denied,
    Unauthorized,
    Unavailable,
}

/// The day the items are derived for and when.
#[derive(Clone)]
pub(super) struct Now {
    /// `YYYY-MM-DD`, UTC.
    pub(super) today: String,
    /// Two days ahead: goods due by then are expected.
    pub(super) soon: String,
    /// 30 days ahead: maintenance due by then wants an appointment with the customer.
    pub(super) ahead: String,
    pub(super) at: String,
}

fn text(value: &Value, pointer: &str) -> Option<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn id(value: &Value, pointer: &str) -> Option<Uuid> {
    value.pointer(pointer)?.as_str()?.parse().ok()
}

/// `YYYY-MM-DD` or the date part of an RFC 3339 timestamp.
fn date(value: Option<String>) -> Option<String> {
    let value = value?;
    let day = value.get(..10)?;
    let bytes = day.as_bytes();
    (bytes.iter().enumerate().all(|(i, b)| match i {
        4 | 7 => *b == b'-',
        _ => b.is_ascii_digit(),
    }))
    .then(|| day.to_owned())
}

struct Draft<'a> {
    kind: &'a Kind,
    record: RecordRef,
    area: Option<String>,
    params: Vec<(&'static str, String)>,
    detail: Option<Title>,
    refs: Vec<RecordRef>,
    due: Option<String>,
    severity: Severity,
    since: Option<String>,
}

impl Draft<'_> {
    fn open(self, now: &Now) -> Open {
        let params: BTreeMap<String, String> = self
            .params
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect();
        let mut text = self.kind.text.to_owned();
        for (name, value) in &params {
            text = text.replace(&format!("{{{name}}}"), value);
        }
        Open {
            item: WorkItem {
                id: WorkItem::id_of(self.kind.id, &self.record),
                kind: self.kind.id.to_owned(),
                record: self.record,
                area: self.area.unwrap_or_else(|| self.kind.area.to_owned()),
                title: Title {
                    key: format!("task.{}", self.kind.id),
                    params,
                    text,
                },
                detail: self.detail,
                refs: self.refs,
                due: self.due,
                severity: self.severity,
                taken_over_by: None,
                since: self.since,
                derived_at: now.at.clone(),
            },
            act: self.kind.act,
        }
    }
}

// --- Deriving from owner answers (pure) -------------------------------------------------------

/// New received mail, per the role Documents gives its purpose.
pub(super) fn mail(page: &Value, now: &Now) -> Option<Found> {
    let items = page.get("items")?.as_array()?;
    let mut open = Vec::new();
    for mail in items {
        let Some(mail_id) = id(mail, "/id") else {
            continue;
        };
        let subject = text(mail, "/subject").unwrap_or_default();
        let mut params = vec![
            ("subject", subject),
            ("from", text(mail, "/from").unwrap_or_default()),
        ];
        if let Some(purpose) = text(mail, "/work/purpose") {
            params.push(("purpose", purpose));
        }
        let high = mail.pointer("/work/priority").and_then(Value::as_str) == Some("high");
        let kind = if mail.pointer("/analysis/type").and_then(Value::as_str)
            == Some("supplier_confirmation")
        {
            &CONFIRMATION_MAIL
        } else {
            &MAIL
        };
        // A customer waits for the answer to a request: due the day it came in, so it ranks
        // with the day's work instead of below everything that has a date.
        let since = text(mail, "/created_at");
        let request =
            mail.pointer("/analysis/type").and_then(Value::as_str) == Some("customer_request");
        let due = since
            .as_deref()
            .filter(|_| request)
            .and_then(|since| since.get(..10))
            .map(str::to_owned);
        open.push(
            Draft {
                kind,
                record: RecordRef::new("mail", mail_id, None),
                area: text(mail, "/work/role"),
                params,
                detail: text(mail, "/analysis/summary").map(|summary| Title {
                    key: "task.mail-summary".to_owned(),
                    params: BTreeMap::new(),
                    text: summary,
                }),
                refs: Vec::new(),
                severity: if high || due.is_some() {
                    Severity::Warning
                } else {
                    Severity::Info
                },
                due,
                since,
            }
            .open(now),
        );
    }
    // Counts cover the whole company: fewer items than new mails means a cut list.
    let new: u64 = page
        .get("counts")?
        .as_array()?
        .iter()
        .filter_map(|count| count.get("new")?.as_u64())
        .sum();
    Some(Found {
        complete: new <= open.len() as u64,
        open,
        partial: false,
        events: Vec::new(),
    })
}

/// How long a mailbox may fail before someone has to look; shorter outages pass by themselves.
const MAILBOX_PATIENCE: time::Duration = time::Duration::minutes(10);

/// One item for the company while any of its enabled mailboxes cannot be read.
pub(super) fn mailboxes(status: &Value, scope: Scope, now: &Now) -> Option<Found> {
    let time = |value: &str| OffsetDateTime::parse(value, &Rfc3339).ok();
    let at = time(&now.at)?;
    let failing: Vec<&Value> = status
        .get("mailboxes")?
        .as_array()?
        .iter()
        .filter(|mailbox| {
            mailbox.get("enabled").and_then(Value::as_bool) == Some(true)
                && text(mailbox, "/last_error").is_some()
                && text(mailbox, "/last_success_at")
                    .and_then(|last| time(&last))
                    .is_none_or(|last| at - last >= MAILBOX_PATIENCE)
        })
        .collect();
    let names: Vec<String> = failing
        .iter()
        .filter_map(|mailbox| text(mailbox, "/name").or_else(|| text(mailbox, "/imap/user")))
        .collect();
    let open = (!failing.is_empty()).then(|| {
        Draft {
            kind: &MAILBOX_FAILING,
            record: RecordRef::new("mailbox", scope.organization, None),
            area: None,
            params: vec![("mailbox", names.join(", "))],
            detail: None,
            refs: Vec::new(),
            due: None,
            severity: Severity::Problem,
            // The last time everything still worked.
            since: failing
                .iter()
                .filter_map(|mailbox| text(mailbox, "/last_success_at"))
                .min(),
        }
        .open(now)
    });
    Some(Found {
        open: open.into_iter().collect(),
        complete: true,
        partial: false,
        events: Vec::new(),
    })
}

/// Issued quotations the customer has not decided on: ask before they expire. Expired ones
/// can no longer be accepted and leave the list.
pub(super) fn follow_ups(items: &[Value], now: &Now) -> Vec<Open> {
    items
        .iter()
        .filter(|quotation| quotation.get("status").and_then(Value::as_str) == Some("issued"))
        .filter_map(|quotation| {
            let quotation_id = id(quotation, "/id")?;
            let number = text(quotation, "/quotation_number");
            let due = date(text(quotation, "/valid_through"));
            let soon = due.as_deref().is_some_and(|due| due <= now.soon.as_str());
            Some(
                Draft {
                    kind: &QUOTATION_FOLLOW_UP,
                    record: RecordRef::new("sales-quotation", quotation_id, number.as_deref()),
                    area: None,
                    params: vec![
                        ("quotation", number.clone().unwrap_or_default()),
                        (
                            "customer",
                            text(quotation, "/offer/customer/name").unwrap_or_default(),
                        ),
                    ],
                    detail: None,
                    refs: Vec::new(),
                    due,
                    severity: if soon {
                        Severity::Warning
                    } else {
                        Severity::Info
                    },
                    since: text(quotation, "/issued_at"),
                }
                .open(now),
            )
        })
        .collect()
}

/// Quotations to issue, as a first draft or as the next version, or accepted ones to convert
/// (`convert`).
pub(super) fn quotations(items: &[Value], convert: bool, now: &Now) -> Vec<Open> {
    items
        .iter()
        .filter_map(|quotation| {
            let quotation_id = id(quotation, "/id")?;
            let customer = text(quotation, "/offer/customer/name");
            let number = text(quotation, "/quotation_number");
            let status = quotation.get("status")?.as_str()?;
            let draft = if convert {
                if status != "accepted" || quotation.get("conversion").is_some() {
                    return None;
                }
                Draft {
                    kind: &QUOTATION_CONVERT,
                    record: RecordRef::new("sales-quotation", quotation_id, number.as_deref()),
                    area: None,
                    params: vec![
                        ("quotation", number.clone().unwrap_or_default()),
                        ("customer", customer.unwrap_or_default()),
                    ],
                    detail: None,
                    refs: Vec::new(),
                    due: None,
                    severity: Severity::Warning,
                    since: text(quotation, "/decision/decided_at"),
                }
            } else {
                // The next version of an issued quotation waits to be issued like a first draft.
                let next = quotation.get("draft");
                if status != "draft" && next.is_none() {
                    return None;
                }
                let (kind, named) = match customer {
                    Some(name) => (&QUOTATION_ISSUE, ("customer", name)),
                    None => {
                        let subject = text(quotation, "/offer/subject").unwrap_or_default();
                        (&QUOTATION_CUSTOMER, ("subject", subject))
                    }
                };
                Draft {
                    kind,
                    record: RecordRef::new("sales-quotation", quotation_id, number.as_deref()),
                    area: None,
                    params: vec![named],
                    detail: None,
                    refs: Vec::new(),
                    due: None,
                    severity: Severity::Info,
                    since: text(next.unwrap_or(quotation), "/created_at"),
                }
            };
            Some(draft.open(now))
        })
        .collect()
}

/// Whether the board names no owner it could not ask. Without the invoice permission it leaves
/// out what waits for money; that is no task of the caller, so nothing is missing for them.
fn every_owner_answered(board: &Value) -> bool {
    board
        .get("incomplete")
        .and_then(Value::as_array)
        .is_some_and(|owners| owners.iter().all(|owner| owner == "sales-invoice"))
}

/// Order cards of the board (record-stage-v1): drafts to confirm, blocked and at-risk orders.
/// Returns the items and whether the board covered every order and fact.
pub(super) fn orders(board: &Value, now: &Now) -> Option<(Vec<Open>, bool)> {
    let cards = board.get("items")?.as_array()?;
    let complete = board.get("truncated").and_then(Value::as_bool) == Some(false)
        && every_owner_answered(board);
    let mut open = Vec::new();
    for card in cards {
        let Some(record) = card
            .get("record")
            .and_then(|record| serde_json::from_value::<RecordRef>(record.clone()).ok())
        else {
            continue;
        };
        let stage = card
            .get("stage")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let severity = card
            .get("severity")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let due = date(text(card, "/due"));
        // Ready (or partly shipped) and due by the day after tomorrow: the warehouse ships.
        if stage == "shipment" && due.as_deref().is_some_and(|due| due <= now.soon.as_str()) {
            open.push(
                Draft {
                    kind: &ORDER_SHIP,
                    params: vec![
                        ("order", record.number.clone().unwrap_or_default()),
                        ("customer", text(card, "/title").unwrap_or_default()),
                    ],
                    record: record.clone(),
                    area: None,
                    detail: None,
                    refs: Vec::new(),
                    severity: if due.as_deref().is_some_and(|due| due < now.today.as_str()) {
                        Severity::Warning
                    } else {
                        Severity::Info
                    },
                    due: due.clone(),
                    since: None,
                }
                .open(now),
            );
        }
        let kind = match (stage, severity) {
            ("received", _) => &ORDER_CONFIRM,
            (_, "blocked") => &ORDER_BLOCKED,
            (_, "at_risk") => &ORDER_AT_RISK,
            _ => continue,
        };
        let reasons = card
            .get("reasons")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        // The most important reason first; a blocked order whose date is at risk is also
        // sales' exception, so the date risk does not hide behind the missing parts.
        let card_level = severity;
        let mut found = vec![(kind, reasons.first(), severity)];
        if kind.id == ORDER_BLOCKED.id
            && let Some(risk) = reasons
                .iter()
                .find(|reason| reason.get("severity").and_then(Value::as_str) == Some("at_risk"))
        {
            found.push((&ORDER_AT_RISK, Some(risk), "at_risk"));
        }
        for (kind, reason, severity) in found {
            let detail =
                reason.and_then(|reason| serde_json::from_value::<Title>(reason.clone()).ok());
            // The reason's record (e.g. the late purchase order) and the records it names.
            let refs: Vec<RecordRef> = reason
                .into_iter()
                .flat_map(|reason| {
                    let record = reason.get("record").into_iter();
                    let more = reason
                        .get("refs")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten();
                    record.chain(more)
                })
                .filter_map(|record| serde_json::from_value::<RecordRef>(record.clone()).ok())
                .collect();
            let number = record.number.clone().unwrap_or_default();
            open.push(
                Draft {
                    kind,
                    params: vec![
                        ("order", number),
                        ("customer", text(card, "/title").unwrap_or_default()),
                    ],
                    record: record.clone(),
                    area: None,
                    detail,
                    refs,
                    due: due.clone(),
                    severity: match severity {
                        "blocked" => Severity::Problem,
                        "at_risk" => Severity::Warning,
                        _ => Severity::Info,
                    },
                    // Since when it is blocked or at risk (Sales derives it from the facts).
                    since: (stage != "received" && severity == card_level)
                        .then(|| text(card, "/severity_since"))
                        .flatten(),
                }
                .open(now),
            );
        }
    }
    Some((open, complete))
}

/// Open purchase orders (issued or partly received): unconfirmed or overdue for purchasing,
/// goods expected by `now.soon` for the warehouse.
pub(super) fn purchase_orders(items: &[Value], now: &Now) -> Vec<Open> {
    let mut open = Vec::new();
    for order in items {
        let state = order
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !matches!(state, "issued" | "partly_received") {
            continue;
        }
        let Some(order_id) = id(order, "/purchase_order_id") else {
            continue;
        };
        let number = text(order, "/purchase_order_number");
        let record = RecordRef::new("order-purchase-order", order_id, number.as_deref());
        let confirmed = order.get("confirmation").is_some_and(|c| !c.is_null());
        let due = date(text(order, "/due_date"));
        let overdue = order.get("overdue").and_then(Value::as_bool) == Some(true);
        let params = vec![
            ("purchase_order", number.clone().unwrap_or_default()),
            (
                "supplier",
                text(order, "/supplier/name").unwrap_or_default(),
            ),
        ];
        let since = text(order, "/issued_at");
        let draft = |kind, severity| Draft {
            kind,
            record: record.clone(),
            area: None,
            params: params.clone(),
            detail: None,
            refs: Vec::new(),
            due: due.clone(),
            severity,
            since: since.clone(),
        };
        if overdue {
            open.push(draft(&PURCHASE_OVERDUE, Severity::Problem).open(now));
        } else if !confirmed {
            open.push(draft(&PURCHASE_UNCONFIRMED, Severity::Warning).open(now));
        }
        if due.as_deref().is_some_and(|due| due <= now.soon.as_str()) {
            let severity = if overdue {
                Severity::Warning
            } else {
                Severity::Info
            };
            open.push(draft(&RECEIPT, severity).open(now));
        }
    }
    open
}

/// Supplier confirmations recorded on open purchase orders, for the inbox. A confirmed date
/// after the expected one is a warning: the goods come later than planned.
pub(super) fn confirmations(items: &[Value]) -> Vec<Event> {
    items
        .iter()
        .filter_map(|order| {
            let confirmation = order.get("confirmation").filter(|c| !c.is_null())?;
            let order_id = id(order, "/purchase_order_id")?;
            let number = text(order, "/purchase_order_number");
            let confirmed = text(confirmation, "/delivery_date")?;
            let expected = text(order, "/expected_date").unwrap_or_default();
            Some(Event {
                code: "purchase-order.confirmed",
                at: text(confirmation, "/confirmed_at")?,
                by: text(confirmation, "/confirmed_by"),
                area: PURCHASE_UNCONFIRMED.area,
                act: PURCHASE_UNCONFIRMED.act,
                warning: !expected.is_empty() && confirmed > expected,
                record: RecordRef::new("order-purchase-order", order_id, number.as_deref()),
                params: vec![
                    ("purchase_order", number.unwrap_or_default()),
                    (
                        "supplier",
                        text(order, "/supplier/name").unwrap_or_default(),
                    ),
                    ("date", confirmed),
                ],
            })
        })
        .collect()
}

/// Articles below their minimum stock, from Procurement's reorder proposal.
pub(super) fn reorder(proposal: &Value, now: &Now) -> Option<Found> {
    let articles = proposal.get("articles")?.as_array()?;
    let open = articles
        .iter()
        .filter_map(|article| {
            let article_id = id(article, "/article_id")?;
            let sku = text(article, "/sku");
            let name = text(article, "/name").unwrap_or_default();
            let quantity = text(article, "/reorder/value").unwrap_or_default();
            Some(
                Draft {
                    kind: &REORDER,
                    record: RecordRef::new("article", article_id, sku.as_deref()),
                    area: None,
                    params: vec![("article", name), ("quantity", quantity)],
                    detail: None,
                    refs: Vec::new(),
                    due: None,
                    severity: Severity::Info,
                    since: None,
                }
                .open(now),
            )
        })
        .collect();
    Some(Found {
        complete: proposal.get("complete").and_then(Value::as_bool) == Some(true),
        open,
        partial: false,
        events: Vec::new(),
    })
}

/// Open assembly orders: pieces to build and report done. What still waits for all of its
/// parts is nobody's step yet.
pub(super) fn assemblies(items: &[Value], now: &Now) -> Vec<Open> {
    items
        .iter()
        .filter(|order| order.get("state").and_then(Value::as_str) == Some("open"))
        .filter(|order| order.get("buildable").and_then(Value::as_u64) != Some(0))
        .filter_map(|order| {
            let order_id = id(order, "/id")?;
            let due = date(text(order, "/delivery_date"));
            let late = due.as_ref().is_some_and(|due| *due < now.today);
            let number = text(order, "/assembly_order_number");
            let mut refs = Vec::new();
            if let Some(sales) = id(order, "/sales_order_id") {
                refs.push(RecordRef::new(
                    "sales-order",
                    sales,
                    text(order, "/sales_order_number").as_deref(),
                ));
            }
            Some(
                Draft {
                    kind: &ASSEMBLY,
                    record: RecordRef::new("assembly-order", order_id, number.as_deref()),
                    area: None,
                    params: vec![
                        ("assembly_order", number.clone().unwrap_or_default()),
                        ("article", text(order, "/article_name").unwrap_or_default()),
                        (
                            "order",
                            text(order, "/sales_order_number").unwrap_or_default(),
                        ),
                    ],
                    detail: None,
                    refs,
                    severity: if late {
                        Severity::Warning
                    } else {
                        Severity::Info
                    },
                    due,
                    since: text(order, "/created_at"),
                }
                .open(now),
            )
        })
        .collect()
}

/// Service cases that are not done: due today or late ones are pressing.
pub(super) fn service_cases(items: &[Value], now: &Now) -> Vec<Open> {
    items
        .iter()
        .filter_map(|case| {
            let due = date(text(case, "/due_on"));
            let late = due.as_ref().is_some_and(|due| *due <= now.today);
            let unit = id(case, "/instance_id")?;
            let serial = text(case, "/serial_number");
            Some(
                Draft {
                    kind: &SERVICE_CASE,
                    record: RecordRef::new(
                        "service-case",
                        id(case, "/id")?,
                        text(case, "/number").as_deref(),
                    ),
                    area: None,
                    params: vec![
                        ("case", text(case, "/number").unwrap_or_default()),
                        ("unit", serial.clone().unwrap_or_default()),
                        ("problem", text(case, "/problem").unwrap_or_default()),
                        ("assignee", text(case, "/assignee").unwrap_or_default()),
                    ],
                    detail: None,
                    refs: vec![RecordRef::new("delivered-unit", unit, serial.as_deref())],
                    due,
                    severity: if late {
                        Severity::Warning
                    } else {
                        Severity::Info
                    },
                    since: text(case, "/created_at"),
                }
                .open(now),
            )
        })
        .collect()
}

/// Delivered units whose maintenance comes up; recording it on the unit moves its date.
pub(super) fn maintenance(items: &[Value], now: &Now) -> Vec<Open> {
    items
        .iter()
        .filter_map(|unit| {
            let due = date(text(unit, "/due_on"));
            let late = due.as_ref().is_some_and(|due| *due <= now.today);
            let serial = text(unit, "/serial_number");
            Some(
                Draft {
                    kind: &MAINTENANCE,
                    record: RecordRef::new(
                        "delivered-unit",
                        id(unit, "/instance_id")?,
                        serial.as_deref(),
                    ),
                    area: None,
                    params: vec![
                        ("unit", serial.clone().unwrap_or_default()),
                        ("sku", text(unit, "/sku").unwrap_or_default()),
                    ],
                    detail: None,
                    refs: Vec::new(),
                    due,
                    severity: if late {
                        Severity::Warning
                    } else {
                        Severity::Info
                    },
                    since: None,
                }
                .open(now),
            )
        })
        .collect()
}

/// Supplier invoices waiting for a decision (matched, exception) or approved and overdue.
pub(super) fn supplier_invoices(items: &[Value], now: &Now) -> Vec<Open> {
    items
        .iter()
        .filter_map(|invoice| {
            let invoice_id = id(invoice, "/id")?;
            let status = invoice.get("status")?.as_str()?;
            let overdue = invoice.get("overdue").and_then(Value::as_bool) == Some(true);
            let (kind, severity) = match status {
                "matched" => (&SUPPLIER_INVOICE_CHECK, Severity::Info),
                "exception" => (&SUPPLIER_INVOICE_CHECK, Severity::Warning),
                "approved" if overdue => (&SUPPLIER_INVOICE_OVERDUE, Severity::Problem),
                _ => return None,
            };
            let number = text(invoice, "/invoice/number");
            Some(
                Draft {
                    kind,
                    record: RecordRef::new("supplier-invoice", invoice_id, number.as_deref()),
                    area: None,
                    params: vec![
                        ("invoice", number.clone().unwrap_or_default()),
                        (
                            "supplier",
                            text(invoice, "/invoice/seller/name").unwrap_or_default(),
                        ),
                    ],
                    detail: None,
                    refs: Vec::new(),
                    due: date(text(invoice, "/invoice/due_date")),
                    severity,
                    since: None,
                }
                .open(now),
            )
        })
        .collect()
}

/// Overdue customer invoices.
pub(super) fn sales_invoices(items: &[Value], now: &Now) -> Vec<Open> {
    items
        .iter()
        .filter(|invoice| invoice.get("status").and_then(Value::as_str) == Some("overdue"))
        .filter_map(|invoice| {
            let invoice_id = id(invoice, "/invoice_id")?;
            let number = text(invoice, "/invoice_number");
            Some(
                Draft {
                    kind: &SALES_INVOICE_OVERDUE,
                    record: RecordRef::new("sales-invoice", invoice_id, number.as_deref()),
                    area: None,
                    params: vec![
                        ("invoice", number.clone().unwrap_or_default()),
                        ("customer", text(invoice, "/customer").unwrap_or_default()),
                    ],
                    detail: None,
                    refs: Vec::new(),
                    due: date(text(invoice, "/due_date")),
                    severity: Severity::Problem,
                    since: text(invoice, "/issued_at"),
                }
                .open(now),
            )
        })
        .collect()
}

/// Recurring invoices whose next period has started.
pub(super) fn recurring_invoices(items: &[Value], now: &Now) -> Vec<Open> {
    items
        .iter()
        .filter_map(|own| {
            let due = date(text(own, "/next_period/from"));
            Some(
                Draft {
                    kind: &RECURRING_INVOICE_DUE,
                    record: RecordRef::new("recurring-invoice", id(own, "/id")?, None),
                    area: None,
                    params: vec![
                        ("title", text(own, "/title").unwrap_or_default()),
                        ("customer", text(own, "/customer/name").unwrap_or_default()),
                    ],
                    detail: None,
                    refs: Vec::new(),
                    due: due.clone(),
                    severity: Severity::Info,
                    since: due,
                }
                .open(now),
            )
        })
        .collect()
}

/// Likely duplicates Master Data found; a person compares them and decides.
pub(super) fn duplicates(page: &Value, kind: &'static Kind, now: &Now) -> Option<Found> {
    let record = if kind.id == ARTICLE_DUPLICATE.id {
        "article"
    } else {
        "partner"
    };
    let mut open = Vec::new();
    for candidate in page.get("items")?.as_array()? {
        let (Some(pair), Some(records)) = (
            id(candidate, "/id"),
            candidate.get("records").and_then(Value::as_array),
        ) else {
            continue;
        };
        let refs: Vec<RecordRef> = records
            .iter()
            .filter_map(|side| {
                Some(RecordRef::new(
                    record,
                    id(side, "/id")?,
                    side.get("code").and_then(Value::as_str),
                ))
            })
            .collect();
        let name = |index: usize| {
            records
                .get(index)
                .and_then(|side| {
                    let code = side.get("code")?.as_str()?;
                    let name = side.get("name")?.as_str()?;
                    Some(format!("{name} ({code})"))
                })
                .unwrap_or_default()
        };
        open.push(
            Draft {
                kind,
                record: RecordRef::new(kind.id, pair, None),
                area: None,
                params: vec![("left", name(0)), ("right", name(1))],
                detail: None,
                refs,
                due: None,
                severity: Severity::Info,
                since: None,
            }
            .open(now),
        );
    }
    Some(Found {
        complete: page.get("complete").and_then(Value::as_bool) == Some(true),
        partial: false,
        open,
        events: Vec::new(),
    })
}

/// The caller's own mails to the assistant mailbox, waiting until they open them.
pub(super) fn assistant_requests(page: &Value, now: &Now) -> Vec<Open> {
    page.get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|request| {
            let request_id = id(request, "/id")?;
            Some(
                Draft {
                    kind: &ASSISTANT_REQUEST,
                    record: RecordRef::new("assistant-request", request_id, None),
                    area: None,
                    params: vec![("subject", text(request, "/subject").unwrap_or_default())],
                    detail: None,
                    refs: Vec::new(),
                    due: None,
                    severity: Severity::Info,
                    since: text(request, "/received_at"),
                }
                .open(now),
            )
        })
        .collect()
}

/// What the caller wanted to be reminded of by today.
pub(super) fn reminders(notes: Vec<Note>, now: &Now) -> Vec<Open> {
    notes
        .into_iter()
        .filter_map(|note| {
            let partner = note.partner.parse().ok()?;
            // Enough to know what it is about.
            let short = note.short(120);
            Some(
                Draft {
                    kind: &NOTE_REMINDER,
                    record: RecordRef::new("partner-note", note.id.parse().ok()?, None),
                    area: None,
                    params: vec![("partner", note.partner_name), ("note", short)],
                    detail: None,
                    refs: vec![RecordRef::new("partner", partner, None)],
                    due: note.remind_on,
                    severity: Severity::Info,
                    since: Some(note.at),
                }
                .open(now),
            )
        })
        .collect()
}

/// The caller's own assistant proposals waiting for confirmation.
pub(super) fn proposal(id: Uuid, summary: &str, now: &Now) -> Open {
    Draft {
        kind: &PROPOSAL,
        record: RecordRef::new("workspace-proposal", id, None),
        area: None,
        params: vec![("summary", summary.to_owned())],
        detail: None,
        refs: Vec::new(),
        due: None,
        severity: Severity::Info,
        since: None,
    }
    .open(now)
}

// --- Reading the owners -------------------------------------------------------------------

/// Pages of one owner list: `path` with its filters, the cursor field of the answer and the
/// parameter that continues it. `complete` is false when more pages remain.
struct List<'a> {
    owner: Owner,
    path: &'a str,
    next: &'static str,
    limit: u8,
    max_pages: u8,
}

async fn pages(
    owners: &Owners,
    list: List<'_>,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<(Vec<Value>, bool), Failed> {
    let List {
        owner,
        path,
        next,
        limit,
        max_pages,
    } = list;
    let mut items = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..max_pages {
        let separator = if path.contains('?') { '&' } else { '?' };
        let mut target = format!("{path}{separator}limit={limit}");
        if let Some(after) = &after {
            target.push_str("&after=");
            target.push_str(&form_urlencoded::byte_serialize(after.as_bytes()).collect::<String>());
        }
        let page = read(owners, owner, &target, scope, bearer).await?;
        items.extend(
            page.get("items")
                .and_then(Value::as_array)
                .ok_or(Failed::Unavailable)?
                .iter()
                .cloned(),
        );
        match page.get(next).and_then(Value::as_str) {
            Some(cursor) => after = Some(cursor.to_owned()),
            None => return Ok((items, true)),
        }
    }
    Ok((items, false))
}

pub(super) async fn read(
    owners: &Owners,
    owner: Owner,
    path: &str,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Value, Failed> {
    if !owners.serves(owner) {
        return Err(Failed::Unavailable);
    }
    match owners.get(owner, path, scope, bearer).await {
        Ok(Some(value)) => Ok(value),
        Err(StatusCode::UNAUTHORIZED) => Err(Failed::Unauthorized),
        Err(StatusCode::FORBIDDEN) => Err(Failed::Denied),
        _ => Err(Failed::Unavailable),
    }
}

/// Reads one source with the caller's token.
pub(super) async fn read_source(
    source: &Source,
    owners: &Owners,
    scope: Scope,
    bearer: &HeaderValue,
    now: &Now,
) -> Result<Found, Failed> {
    let (o, s, b) = (owners, scope, bearer);
    match source.name {
        "mail" => {
            let page = read(
                o,
                source.owner,
                "/v1/documents/mail/work?state=new&limit=40",
                s,
                b,
            )
            .await?;
            mail(&page, now).ok_or(Failed::Unavailable)
        }
        "mailboxes" => {
            let status = read(o, source.owner, "/v1/documents/mailbox", s, b).await?;
            mailboxes(&status, s, now).ok_or(Failed::Unavailable)
        }
        "quotations" => {
            let (issue, convert, answer) = tokio::join!(
                pages(
                    o,
                    List {
                        owner: source.owner,
                        path: "/v1/sales/quotations?pending=issue",
                        next: "next_after",
                        limit: 20,
                        max_pages: 5
                    },
                    s,
                    b
                ),
                pages(
                    o,
                    List {
                        owner: source.owner,
                        path: "/v1/sales/quotations?pending=convert",
                        next: "next_after",
                        limit: 20,
                        max_pages: 5
                    },
                    s,
                    b
                ),
                pages(
                    o,
                    List {
                        owner: source.owner,
                        path: "/v1/sales/quotations?pending=answer",
                        next: "next_after",
                        limit: 20,
                        max_pages: 5
                    },
                    s,
                    b
                ),
            );
            let ((issue, a), (convert, c), (answer, d)) = (issue?, convert?, answer?);
            let mut open = quotations(&issue, false, now);
            open.extend(quotations(&convert, true, now));
            open.extend(follow_ups(&answer, now));
            Ok(Found {
                open,
                complete: a && c && d,
                partial: false,
                events: Vec::new(),
            })
        }
        "orders" => {
            // One read of the board: Sales asks Procurement about each order once per read,
            // so three filtered reads tripled that load (and the chance of a failed lookup).
            let board = read(
                o,
                source.owner,
                "/v1/sales/board/sales-order?open_step=true",
                s,
                b,
            )
            .await?;
            let (open, complete) = orders(&board, now).ok_or(Failed::Unavailable)?;
            let partial = !every_owner_answered(&board);
            Ok(Found {
                open,
                complete,
                partial,
                events: Vec::new(),
            })
        }
        "purchase-orders" => {
            let (issued, partly) = tokio::join!(
                pages(
                    o,
                    List {
                        owner: source.owner,
                        path: "/v1/procurement/order-purchase-orders?state=issued",
                        next: "next_cursor",
                        limit: 20,
                        max_pages: 10
                    },
                    s,
                    b
                ),
                pages(
                    o,
                    List {
                        owner: source.owner,
                        path: "/v1/procurement/order-purchase-orders?state=partly_received",
                        next: "next_cursor",
                        limit: 20,
                        max_pages: 10
                    },
                    s,
                    b
                ),
            );
            let ((mut items, a), (partly, c)) = (issued?, partly?);
            items.extend(partly);
            Ok(Found {
                open: purchase_orders(&items, now),
                complete: a && c,
                partial: false,
                events: confirmations(&items),
            })
        }
        "supplier-invoices" => {
            let (matched, exception, approved) = tokio::join!(
                pages(
                    o,
                    List {
                        owner: source.owner,
                        path: "/v1/procurement/supplier-invoices?status=matched",
                        next: "next_cursor",
                        limit: 10,
                        max_pages: 5
                    },
                    s,
                    b
                ),
                pages(
                    o,
                    List {
                        owner: source.owner,
                        path: "/v1/procurement/supplier-invoices?status=exception",
                        next: "next_cursor",
                        limit: 10,
                        max_pages: 5
                    },
                    s,
                    b
                ),
                pages(
                    o,
                    List {
                        owner: source.owner,
                        path: "/v1/procurement/supplier-invoices?status=approved",
                        next: "next_cursor",
                        limit: 10,
                        max_pages: 5
                    },
                    s,
                    b
                ),
            );
            let ((mut items, a), (exception, c), (approved, d)) = (matched?, exception?, approved?);
            items.extend(exception);
            items.extend(approved);
            Ok(Found {
                open: supplier_invoices(&items, now),
                complete: a && c && d,
                partial: false,
                events: Vec::new(),
            })
        }
        "sales-invoices" => {
            let (items, complete) = pages(
                o,
                List {
                    owner: source.owner,
                    path: "/v1/sales/invoices?overdue=true",
                    next: "next_after",
                    limit: 50,
                    max_pages: 4,
                },
                s,
                b,
            )
            .await?;
            Ok(Found {
                open: sales_invoices(&items, now),
                complete,
                partial: false,
                events: Vec::new(),
            })
        }
        "recurring-invoices" => {
            let (items, complete) = pages(
                o,
                List {
                    owner: source.owner,
                    path: "/v1/sales/recurring-invoices?due=true",
                    next: "next_after",
                    limit: 50,
                    max_pages: 4,
                },
                s,
                b,
            )
            .await?;
            Ok(Found {
                open: recurring_invoices(&items, now),
                complete,
                partial: false,
                events: Vec::new(),
            })
        }
        "reorder" => {
            let proposal = read(o, source.owner, "/v1/procurement/reorder-proposal", s, b).await?;
            reorder(&proposal, now).ok_or(Failed::Unavailable)
        }
        "assembly-orders" => {
            // By delivery date Manufacturing lists all open orders at once.
            let page = read(
                o,
                source.owner,
                "/v1/manufacturing/assembly-orders?state=open&sort=delivery_date",
                s,
                b,
            )
            .await?;
            let items = page
                .get("items")
                .and_then(Value::as_array)
                .ok_or(Failed::Unavailable)?;
            let complete = page.get("truncated").and_then(Value::as_bool) == Some(false);
            Ok(Found {
                open: assemblies(items, now),
                complete,
                partial: false,
                events: Vec::new(),
            })
        }
        "service-cases" => {
            let page = read(
                o,
                source.owner,
                "/v1/inventory/service-cases?state=open",
                s,
                b,
            )
            .await?;
            let items = page
                .get("items")
                .and_then(Value::as_array)
                .ok_or(Failed::Unavailable)?;
            Ok(Found {
                open: service_cases(items, now),
                complete: page.get("next_after").is_none_or(Value::is_null),
                partial: false,
                events: Vec::new(),
            })
        }
        "maintenance" => {
            let path = format!("/v1/inventory/maintenance?due_by={}", now.ahead);
            let page = read(o, source.owner, &path, s, b).await?;
            let items = page
                .get("items")
                .and_then(Value::as_array)
                .ok_or(Failed::Unavailable)?;
            Ok(Found {
                open: maintenance(items, now),
                complete: page.get("total").and_then(Value::as_u64) == Some(items.len() as u64),
                partial: false,
                events: Vec::new(),
            })
        }
        "article-duplicates" => {
            let page = read(o, source.owner, "/v1/articles:duplicates", s, b).await?;
            duplicates(&page, &ARTICLE_DUPLICATE, now).ok_or(Failed::Unavailable)
        }
        "partner-duplicates" => {
            let page = read(o, source.owner, "/v1/partners:duplicates", s, b).await?;
            duplicates(&page, &PARTNER_DUPLICATE, now).ok_or(Failed::Unavailable)
        }
        _ => Err(Failed::Unavailable),
    }
}
