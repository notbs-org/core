//! Received mail as work in the process steps.
//!
//! A received mail is `new` until a person assigns it (to records or a purpose), marks it
//! `done` or deletes it; its priority can be changed. Lists: the step's "new" block per purpose
//! or role, sorted by priority and age, with counts for Today; the conversation of a record is
//! `GET /v1/documents/mail?reference=kind:id`. Every action is recorded in the mail's history
//! with the actor and emits an event in the same write.
//!
//! Delete hides the mail in Not Another Business System, moves it to the mailbox's trash folder over IMAP (retried
//! on every poll; the error stays visible) and removes its stored attachments unless another
//! mail holds the same file. A mail that created a record (a supplier invoice from its
//! e-invoice) can only be marked done.
//!
//! E-invoice attachments of mail that arrived in an `invoices_in` or `general` mailbox are
//! handed to Procurement's supplier invoice check automatically, over a route that only
//! Documents can call: each request is signed with a key both services share and binds the
//! company, the mail, the attachment and the file's checksum. Procurement checks the file
//! exactly as an upload; the actor is the mail intake, never a person.
use crate::{
    http::{App, Reply, conflict, db_error, invalid, json, not_found, parse_json},
    mail::{Mailbox, Purpose},
    mail_api::{
        Attachment, HistoryEntry, INBOUND, MailRecord, MailView, WorkState, object_key, record,
        reference_keys, scoped,
    },
    mail_events::{self, Action, EventWork, MailFact, OutboxEvent, Provenance},
    mail_match::{self, Confidence, MailReference, Priority, Source},
    model::{Entity, rfc3339},
};
use axum::{
    Extension,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::TryStreamExt;
use http_body_util::{BodyExt, Full, Limited};
use hyper::Request;
use hyper_util::rt::TokioIo;
use mongodb::bson::{self, Bson, DateTime, Document, doc};
use nabs_identity::Scope;
use ring::hmac;
use serde::{Deserialize, Serialize};
use std::{io, time::Duration};
use tokio::{net::TcpStream, task::JoinSet, time::timeout};
use uuid::Uuid;

const MAX_TRASH_ATTEMPTS: i32 = 10;
const MAX_HANDOFF_ATTEMPTS: i32 = 5;
pub(crate) const BACKGROUND_BATCH: i64 = 10;
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(30);
const INTAKE_PATH: &str = "/internal/v1/procurement/supplier-invoices/from-mail";

// --- stored state ----------------------------------------------------------

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TrashState {
    /// Waiting for the next poll, or retried after an error.
    Pending,
    Moved,
    /// The message was no longer in the folder.
    NotFound,
    /// Not possible: no mailbox, a mail without Message-ID, or the attempts ran out.
    Failed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct TrashMove {
    state: TrashState,
    attempts: i32,
    #[serde(default)]
    error: Option<String>,
    updated_at: DateTime,
}

impl TrashMove {
    /// A mail to move on the next poll, unless it cannot be found in the mailbox again.
    pub(crate) fn begin(in_a_mailbox: bool, message_id: &str) -> Self {
        let movable = in_a_mailbox && !message_id.starts_with("sha256:");
        Self {
            state: if movable {
                TrashState::Pending
            } else {
                TrashState::Failed
            },
            attempts: 0,
            error: (!movable).then(|| {
                "This mail cannot be found in the mailbox again; delete it in the mail program"
                    .to_owned()
            }),
            updated_at: DateTime::now(),
        }
    }

    /// The state after one more attempt: tried again after an error until the attempts ran out.
    pub(crate) fn tried(&self, outcome: Result<bool, &'static str>) -> Self {
        let attempts = self.attempts + 1;
        let (state, error) = match outcome {
            Ok(true) => (TrashState::Moved, None),
            Ok(false) => (TrashState::NotFound, None),
            Err(error) if attempts >= MAX_TRASH_ATTEMPTS => (TrashState::Failed, Some(error)),
            Err(error) => (TrashState::Pending, Some(error)),
        };
        Self {
            state,
            attempts,
            error: error.map(str::to_owned),
            updated_at: DateTime::now(),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct TrashView {
    state: TrashState,
    attempts: i32,
    error: Option<String>,
    updated_at: String,
}

impl From<&TrashMove> for TrashView {
    fn from(trash: &TrashMove) -> Self {
        Self {
            state: trash.state,
            attempts: trash.attempts,
            error: trash.error.clone(),
            updated_at: rfc3339(trash.updated_at),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HandoffState {
    Pending,
    /// Procurement received it; see `supplier_invoice_id`.
    Done,
    /// Procurement refused the file (not readable, or another invoice with that number).
    Refused,
    /// Procurement could not be reached in five attempts.
    Failed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Handoff {
    attachment_index: u32,
    state: HandoffState,
    #[serde(default)]
    supplier_invoice_id: Option<Uuid>,
    #[serde(default)]
    detail: Option<String>,
    attempts: i32,
}

#[derive(Serialize)]
pub(crate) struct HandoffView {
    attachment_index: u32,
    state: HandoffState,
    supplier_invoice_id: Option<Uuid>,
    detail: Option<String>,
    attempts: i32,
}

impl From<&Handoff> for HandoffView {
    fn from(handoff: &Handoff) -> Self {
        Self {
            attachment_index: handoff.attachment_index,
            state: handoff.state,
            supplier_invoice_id: handoff.supplier_invoice_id,
            detail: handoff.detail.clone(),
            attempts: handoff.attempts,
        }
    }
}

/// One pending hand-off per e-invoice attachment of mail that arrived for supplier invoices.
pub(crate) fn handoffs_for(attachments: &[Attachment], purposes: &[Purpose]) -> Vec<Handoff> {
    if !purposes
        .iter()
        .any(|purpose| matches!(purpose, Purpose::InvoicesIn | Purpose::General))
    {
        return Vec::new();
    }
    attachments
        .iter()
        .enumerate()
        .filter(|(_, attachment)| {
            attachment.kind.as_deref() == Some("e_invoice") && attachment.sha256.is_some()
        })
        .map(|(index, _)| Handoff {
            attachment_index: index as u32,
            state: HandoffState::Pending,
            supplier_invoice_id: None,
            detail: None,
            attempts: 0,
        })
        .collect()
}

// --- events --------------------------------------------------------------------

fn name<T: Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn fact(record: &MailRecord) -> Option<MailFact> {
    let mail_id = Uuid::try_parse(&record.id).ok()?;
    let strongest = record
        .references
        .iter()
        .filter(|reference| reference.kind != "partner")
        .max_by_key(|reference| reference.confidence)
        .or(record.references.first());
    Some(MailFact {
        mail_id,
        direction: record.direction.clone(),
        mailbox_id: record.mailbox_id.clone(),
        message_id: record.message_id.clone(),
        references: mail_events::event_references(&record.references),
        work: record.work.as_ref().map(|work| EventWork {
            state: name(work.state),
            priority: name(work.priority),
            purpose: work.purpose,
        }),
        provenance: Provenance {
            source_kind: "mail".into(),
            mail_id,
            match_source: strongest.map(|reference| name(reference.source)),
        },
    })
}

fn event(record: &MailRecord, action: Action, actor: Option<Uuid>) -> Option<OutboxEvent> {
    let tenant = Uuid::try_parse(&record.tenant_id).ok()?;
    let organization = Uuid::try_parse(&record.organization_id).ok()?;
    mail_events::outbox(action, fact(record)?, tenant, organization, actor)
}

/// `received`, and `matched` when the intake found records.
pub(crate) fn intake_events(record: &MailRecord) -> Vec<OutboxEvent> {
    let mut events: Vec<OutboxEvent> = event(record, Action::Received, None).into_iter().collect();
    if !record.references.is_empty() {
        events.extend(event(record, Action::Matched, None));
    }
    events
}

// --- the work list ---------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkQuery {
    state: Option<WorkState>,
    purpose: Option<Purpose>,
    /// Every purpose this predefined role works: sales, purchasing or administrator.
    role: Option<String>,
    limit: Option<usize>,
}

#[derive(Serialize)]
struct Count {
    purpose: Purpose,
    role: &'static str,
    new: i64,
    high: i64,
}

#[derive(Serialize)]
struct WorkPage {
    items: Vec<MailView>,
    /// New mail per purpose over the whole company, for Today.
    counts: Vec<Count>,
}

/// Received mail as work. New mail: highest priority first, then oldest first. Assigned and done
/// mail: last changed first.
pub(crate) async fn list(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Query(query): Query<WorkQuery>,
) -> Reply {
    let state = query.state.unwrap_or(WorkState::New);
    if state == WorkState::Deleted {
        return Err(invalid(
            "Deleted mail is not work; list it with include_deleted",
        ));
    }
    let limit = query.limit.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err(invalid("limit must be between 1 and 200"));
    }
    let mut purposes: Vec<Purpose> = Purpose::ALL.to_vec();
    if let Some(role) = query.role.as_deref() {
        purposes.retain(|purpose| purpose.role() == role);
        if purposes.is_empty() {
            return Err(invalid("role must be sales, purchasing or administrator"));
        }
    }
    if let Some(purpose) = query.purpose {
        purposes.retain(|known| *known == purpose);
    }
    let mut filter = scoped(scope.tenant, scope.organization);
    filter.insert("direction", INBOUND);
    filter.insert("work.state", name(state));
    filter.insert(
        "work.purpose",
        doc! { "$in": purposes.iter().map(|purpose| name(*purpose)).collect::<Vec<_>>() },
    );
    let (turns, sort): (&[Option<Priority>], _) = if state == WorkState::New {
        (
            &[
                Some(Priority::High),
                Some(Priority::Normal),
                Some(Priority::Low),
            ],
            doc! { "created_at": 1 },
        )
    } else {
        (&[None], doc! { "updated_at": -1 })
    };
    let mut items: Vec<MailRecord> = Vec::new();
    for priority in turns {
        // A limit of 0 would read everything.
        if items.len() == limit {
            break;
        }
        if let Some(priority) = priority {
            filter.insert("work.priority", name(priority));
        }
        let found: Vec<MailRecord> = app
            .mail
            .messages
            .find(filter.clone())
            .projection(crate::mail_search::without_search())
            .sort(sort.clone())
            .limit((limit - items.len()) as i64)
            .max_time(Duration::from_secs(5))
            .await
            .map_err(db_error)?
            .try_collect()
            .await
            .map_err(db_error)?;
        items.extend(found);
    }

    let mut new = scoped(scope.tenant, scope.organization);
    new.insert("direction", INBOUND);
    new.insert("work.state", "new");
    let grouped: Vec<Document> = app
        .mail
        .messages
        .clone_with_type::<Document>()
        .aggregate([
            doc! { "$match": new },
            doc! { "$group": {
                "_id": "$work.purpose",
                "new": { "$sum": 1 },
                "high": { "$sum": { "$cond": [{ "$eq": ["$work.priority", "high"] }, 1, 0] } },
            } },
        ])
        .await
        .map_err(db_error)?
        .try_collect()
        .await
        .map_err(db_error)?;
    let number = |document: &Document, key: &str| match document.get(key) {
        Some(Bson::Int32(value)) => i64::from(*value),
        Some(Bson::Int64(value)) => *value,
        _ => 0,
    };
    let counts = Purpose::ALL
        .into_iter()
        .filter_map(|purpose| {
            let found = grouped
                .iter()
                .find(|group| group.get_str("_id").ok() == Some(name(purpose).as_str()))?;
            Some(Count {
                purpose,
                role: purpose.role(),
                new: number(found, "new"),
                high: number(found, "high"),
            })
        })
        .collect();
    Ok(json(
        StatusCode::OK,
        &WorkPage {
            items: items.iter().map(MailView::from).collect(),
            counts,
        },
    ))
}

// --- actions -----------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordInput {
    kind: String,
    id: Uuid,
    #[serde(default)]
    number: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssignInput {
    /// Records the mail belongs to, as a person decided.
    #[serde(default)]
    references: Vec<RecordInput>,
    /// The purpose (and so the role) that works the mail.
    #[serde(default)]
    purpose: Option<Purpose>,
    /// The partner who sent it; later mail from this address is tied to the partner.
    #[serde(default)]
    partner: Option<Uuid>,
    /// With `partner`: false links only this mail and leaves the sender untied.
    #[serde(default = "remember")]
    remember_sender: bool,
}

const fn remember() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PriorityInput {
    priority: Priority,
}

/// A received mail that is still work, in this company.
async fn work_mail(app: &App, scope: Scope, id: &str) -> Reply<MailRecord> {
    let mail = record(app, scope, id).await?;
    if mail.direction != INBOUND || mail.work.is_none() {
        return Err(invalid("Only received mail is work"));
    }
    Ok(mail)
}

fn entry(scope: Scope, action: &str, detail: Option<String>) -> HistoryEntry {
    HistoryEntry {
        at: DateTime::now(),
        actor_id: Some(scope.actor.to_string()),
        action: action.into(),
        detail,
    }
}

/// Writes the changed mail if it did not change meanwhile, with its history entry and event.
async fn save(
    app: &App,
    before: &MailRecord,
    mut after: MailRecord,
    history: HistoryEntry,
    action: Action,
    actor: Option<Uuid>,
) -> Reply<MailRecord> {
    after.updated_at = DateTime::now();
    after.history.push(history.clone());
    let mut set = doc! {
        "work": stored(&after.work).ok_or_else(|| conflict("The mail could not be changed"))?,
        "references": stored(&after.references).ok_or_else(|| conflict("The mail could not be changed"))?,
        "candidates": stored(&after.candidates).ok_or_else(|| conflict("The mail could not be changed"))?,
        "reference_keys": &after.reference_keys,
        "attachments": stored(&after.attachments).ok_or_else(|| conflict("The mail could not be changed"))?,
        "updated_at": after.updated_at,
    };
    if let Some(trash) = &after.trash {
        set.insert(
            "trash",
            stored(trash).ok_or_else(|| conflict("The mail could not be changed"))?,
        );
    }
    let mut push = doc! {
        "history": stored(&history).ok_or_else(|| conflict("The mail could not be changed"))?,
    };
    if let Some(event) = event(&after, action, actor)
        .as_ref()
        .and_then(mail_events::to_bson)
    {
        push.insert("events", event);
    }
    let updated = app
        .mail
        .messages
        .update_one(
            doc! { "_id": &before.id, "tenant_id": &before.tenant_id, "updated_at": before.updated_at },
            doc! { "$set": set, "$push": push },
        )
        .await
        .map_err(db_error)?;
    if updated.matched_count == 0 {
        return Err(conflict("The mail changed meanwhile; load it again"));
    }
    Ok(after)
}

/// A value in the form the driver stores a whole record in, so a later read gets it back.
fn stored<T: Serialize>(value: &T) -> Option<Bson> {
    #[derive(Serialize)]
    struct Wrapped<'a, T> {
        v: &'a T,
    }
    let raw = bson::to_raw_document_buf(&Wrapped { v: value }).ok()?;
    let document = Document::try_from(raw.as_ref()).ok()?;
    document.get("v").cloned()
}

fn work_of(mail: &MailRecord) -> Reply<crate::mail_api::Work> {
    let work = mail.work.clone().ok_or_else(not_found)?;
    if work.state == WorkState::Deleted {
        return Err(conflict("The mail was deleted"));
    }
    Ok(work)
}

/// Ties the mail to records and/or a purpose; it then counts as assigned.
pub(crate) async fn assign(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let input: AssignInput = parse_json(&headers, &body)?;
    if input.references.is_empty() && input.purpose.is_none() && input.partner.is_none() {
        return Err(invalid("Name records, a purpose or the partner"));
    }
    if input.references.len() > 10 {
        return Err(invalid("Name at most 10 records"));
    }
    let before = work_mail(&app, scope, &id).await?;
    let mut work = work_of(&before)?;
    let mut after = before.clone();
    let mut added = Vec::new();
    for reference in input.references {
        Entity {
            kind: reference.kind.clone(),
            id: reference.id,
        }
        .validate()
        .map_err(invalid)?;
        let number = reference
            .number
            .map(|number| number.trim().to_ascii_uppercase());
        if number.as_deref().is_some_and(|number| {
            !(1..=40).contains(&number.len())
                || !number
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
        }) {
            return Err(invalid(
                "A record number is 1-40 letters, digits and hyphens",
            ));
        }
        let reference = MailReference {
            kind: reference.kind,
            id: Some(reference.id),
            number,
            source: Source::Person,
            confidence: Confidence::High,
        };
        after
            .candidates
            .retain(|candidate| !candidate.same_record(&reference));
        added.push(format!(
            "{} {}",
            reference.kind,
            reference
                .number
                .clone()
                .unwrap_or_else(|| reference.id.map(|id| id.to_string()).unwrap_or_default())
        ));
        mail_match::add(&mut after.references, reference);
    }
    if let Some(partner) = input.partner {
        added.push(format!("partner {partner}"));
        mail_match::add(
            &mut after.references,
            MailReference {
                kind: "partner".into(),
                id: Some(partner),
                number: None,
                source: Source::Person,
                confidence: Confidence::High,
            },
        );
        after
            .candidates
            .retain(|candidate| candidate.kind != "partner" || candidate.id != Some(partner));
        if input.remember_sender {
            app.mail
                .learn_sender(
                    (scope.tenant, scope.organization),
                    &before.from,
                    partner,
                    Some(&scope.actor.to_string()),
                )
                .await;
        }
    }
    work.purpose = input.purpose.unwrap_or_else(|| {
        after
            .references
            .iter()
            .filter(|reference| reference.kind != "partner")
            .find_map(|reference| mail_match::purpose_of_kind(&reference.kind))
            .unwrap_or(work.purpose)
    });
    if work.state == WorkState::New {
        work.state = WorkState::Assigned;
    }
    after.work = Some(work);
    after.reference_keys = reference_keys(&after.references, &after.candidates);
    let detail = format!(
        "{}purpose {}",
        added
            .iter()
            .map(|item| format!("{item}; "))
            .collect::<String>(),
        name(after.work.as_ref().map(|work| work.purpose))
    );
    let saved = save(
        &app,
        &before,
        after,
        entry(scope, "assigned", Some(detail)),
        Action::Assigned,
        Some(scope.actor),
    )
    .await?;
    Ok(json(StatusCode::OK, &MailView::from(&saved)))
}

pub(crate) async fn priority(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let input: PriorityInput = parse_json(&headers, &body)?;
    let before = work_mail(&app, scope, &id).await?;
    let mut work = work_of(&before)?;
    work.priority = input.priority;
    let mut after = before.clone();
    after.work = Some(work);
    let saved = save(
        &app,
        &before,
        after,
        entry(scope, "priority", Some(name(input.priority))),
        Action::Assigned,
        Some(scope.actor),
    )
    .await?;
    Ok(json(StatusCode::OK, &MailView::from(&saved)))
}

pub(crate) async fn done(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Reply {
    let before = work_mail(&app, scope, &id).await?;
    let mut work = work_of(&before)?;
    if work.state == WorkState::Done {
        return Ok(json(StatusCode::OK, &MailView::from(&before)));
    }
    work.state = WorkState::Done;
    let mut after = before.clone();
    after.work = Some(work);
    let saved = save(
        &app,
        &before,
        after,
        entry(scope, "done", None),
        Action::Done,
        Some(scope.actor),
    )
    .await?;
    Ok(json(StatusCode::OK, &MailView::from(&saved)))
}

/// Whether a record was created from the mail, so a record refers to it.
fn created_a_record(mail: &MailRecord) -> bool {
    mail.references
        .iter()
        .any(|reference| reference.source == Source::EInvoice)
        || mail
            .handoffs
            .iter()
            .any(|handoff| handoff.state == HandoffState::Done)
}

pub(crate) async fn delete(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Reply {
    let before = work_mail(&app, scope, &id).await?;
    let mut work = before.work.clone().ok_or_else(not_found)?;
    if work.state == WorkState::Deleted {
        return Ok(json(StatusCode::OK, &MailView::from(&before)));
    }
    if created_a_record(&before) {
        return Err(conflict(
            "A record was created from this mail; mark it done instead",
        ));
    }
    if before
        .handoffs
        .iter()
        .any(|handoff| handoff.state == HandoffState::Pending)
    {
        return Err(conflict(
            "Its e-invoice is still being handed to the supplier invoice check; try again shortly",
        ));
    }
    work.state = WorkState::Deleted;
    let mut after = before.clone();
    after.work = Some(work);
    after.trash = Some(TrashMove::begin(
        before.mailbox_id.is_some(),
        &before.message_id,
    ));
    let removed = remove_attachments(&app, &before, &mut after.attachments).await?;
    let saved = save(
        &app,
        &before,
        after,
        entry(
            scope,
            "deleted",
            Some(format!("{removed} stored attachment(s) removed")),
        ),
        Action::Deleted,
        Some(scope.actor),
    )
    .await?;
    Ok(json(StatusCode::OK, &MailView::from(&saved)))
}

/// Removes the stored bytes of each accepted attachment no other kept mail holds.
async fn remove_attachments(
    app: &App,
    mail: &MailRecord,
    attachments: &mut [Attachment],
) -> Reply<usize> {
    let mut removed = 0;
    for attachment in attachments.iter_mut() {
        let Some(sha256) = attachment.sha256.clone() else {
            continue;
        };
        if attachment.removed == Some(true) {
            continue;
        }
        let mut others = scoped_strings(mail);
        others.insert("_id", doc! { "$ne": &mail.id });
        others.insert("attachments.sha256", &sha256);
        others.insert("work.state", doc! { "$ne": "deleted" });
        if app
            .mail
            .messages
            .find_one(others)
            .projection(crate::mail_search::without_search())
            .await
            .map_err(db_error)?
            .is_none()
        {
            let key = object_key(&mail.tenant_id, &mail.organization_id, &sha256);
            if app.storage.delete(&key).await.is_err() {
                return Err(crate::http::fail(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Document storage is unavailable; retry the delete",
                ));
            }
        }
        attachment.removed = Some(true);
        removed += 1;
    }
    Ok(removed)
}

fn scoped_strings(mail: &MailRecord) -> Document {
    doc! { "tenant_id": &mail.tenant_id, "organization_id": &mail.organization_id }
}

// --- background: trash moves and e-invoice hand-offs ---------------------------------

/// Procurement's internal supplier invoice intake.
pub(crate) struct Intake {
    host: String,
    port: u16,
    key: hmac::Key,
}

impl Intake {
    /// `NABS_DOCUMENTS_PROCUREMENT_INTAKE` (host:port) and
    /// `NABS_DOCUMENTS_PROCUREMENT_INTAKE_KEY_FILE` (32 bytes, the same file Procurement reads).
    /// Without them e-invoices stay with the mail for a person to take over.
    pub(crate) fn from_env() -> io::Result<Option<Self>> {
        let (Some(authority), Some(path)) = (
            std::env::var_os("NABS_DOCUMENTS_PROCUREMENT_INTAKE"),
            std::env::var_os("NABS_DOCUMENTS_PROCUREMENT_INTAKE_KEY_FILE"),
        ) else {
            return Ok(None);
        };
        let invalid = || io::Error::other("NABS_DOCUMENTS_PROCUREMENT_INTAKE must be host:port");
        let authority = authority.into_string().map_err(|_| invalid())?;
        let (host, port) = authority.rsplit_once(':').ok_or_else(invalid)?;
        let port: u16 = port.parse().map_err(|_| invalid())?;
        if !crate::owners::valid_host(host) || port == 0 {
            return Err(invalid());
        }
        let bytes = std::fs::read(path)
            .map_err(|_| io::Error::other("Cannot read the Procurement intake key file"))?;
        if bytes.len() != 32 {
            return Err(io::Error::other(
                "The Procurement intake key file must hold exactly 32 bytes",
            ));
        }
        Ok(Some(Self {
            host: host.to_owned(),
            port,
            key: hmac::Key::new(hmac::HMAC_SHA256, &bytes),
        }))
    }
}

/// What both sides sign; Procurement builds the same text.
fn intake_message(
    tenant: &str,
    organization: &str,
    mail: &str,
    index: u32,
    sha256: &str,
) -> String {
    format!("nabs-mail-intake-v1\n{tenant}\n{organization}\n{mail}\n{index}\n{sha256}")
}

enum Delivered {
    Created(Uuid),
    Refused(String),
    Unreachable,
}

async fn hand_over(
    intake: &Intake,
    mail: &MailRecord,
    index: u32,
    attachment: &Attachment,
    bytes: &[u8],
) -> Delivered {
    let Some(sha256) = attachment.sha256.as_deref() else {
        return Delivered::Refused("The attachment has no stored file".into());
    };
    let signature = hex_encode(
        hmac::sign(
            &intake.key,
            intake_message(
                &mail.tenant_id,
                &mail.organization_id,
                &mail.id,
                index,
                sha256,
            )
            .as_bytes(),
        )
        .as_ref(),
    );
    let body = serde_json::json!({
        "tenant_id": mail.tenant_id,
        "organization_id": mail.organization_id,
        "mail_id": mail.id,
        "attachment_index": index,
        "file_name": attachment.file_name,
        "content": STANDARD.encode(bytes),
    });
    let Ok(request) = Request::post(INTAKE_PATH)
        .header(header::HOST, &intake.host)
        .header(header::CONNECTION, "close")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-nabs-mail-intake-signature", signature)
        .body(Full::new(hyper::body::Bytes::from(body.to_string())))
    else {
        return Delivered::Unreachable;
    };
    let (host, port) = (intake.host.clone(), intake.port);
    let answered = timeout(HANDOFF_TIMEOUT, async move {
        let socket = TcpStream::connect((host.as_str(), port)).await.ok()?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
            .await
            .ok()?;
        let mut task = JoinSet::new();
        task.spawn(connection);
        let response = sender.send_request(request).await.ok()?;
        let status = response.status();
        let body = Limited::new(response.into_body(), 256 * 1024)
            .collect()
            .await
            .ok()?
            .to_bytes();
        Some((
            status,
            serde_json::from_slice::<serde_json::Value>(&body).ok(),
        ))
    })
    .await
    .ok()
    .flatten();
    match answered {
        Some((StatusCode::OK | StatusCode::CREATED, Some(body))) => body["id"]
            .as_str()
            .and_then(|id| Uuid::try_parse(id).ok())
            .map_or(Delivered::Unreachable, Delivered::Created),
        Some((StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY, body)) => {
            Delivered::Refused(
                body.and_then(|body| {
                    body["detail"]
                        .as_str()
                        .map(|detail| detail.chars().take(300).collect())
                })
                .unwrap_or_else(|| "The supplier invoice check refused the file".into()),
            )
        }
        _ => Delivered::Unreachable,
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// After a mailbox's poll: moves deleted mail to its trash folder and hands e-invoices over.
pub(crate) async fn background(app: &App, mailbox: &Mailbox) {
    if let Err(error) = move_deleted(app, mailbox).await {
        tracing::warn!(
            reason = error,
            "Moving deleted mail to the trash folder is pending"
        );
    }
    if let Err(error) = crate::assistant_mail::move_deleted(app, mailbox).await {
        tracing::warn!(
            reason = error,
            "Moving deleted assistant mail to the trash folder is pending"
        );
    }
    if let Some(intake) = &app.mail.intake {
        hand_over_invoices(app, mailbox, intake).await;
    }
    crate::mail_analysis::run(app, mailbox).await;
}

async fn move_deleted(app: &App, mailbox: &Mailbox) -> Result<(), &'static str> {
    let Some(imap) = &mailbox.imap else {
        return Ok(());
    };
    let mut filter = scoped(mailbox.tenant_id, mailbox.organization_id);
    filter.insert("mailbox_id", &mailbox.id);
    filter.insert("trash.state", "pending");
    let pending: Vec<MailRecord> = app
        .mail
        .messages
        .find(filter)
        .projection(crate::mail_search::without_search())
        .limit(BACKGROUND_BATCH)
        .await
        .map_err(|_| "store")?
        .try_collect()
        .await
        .map_err(|_| "store")?;
    if pending.is_empty() {
        return Ok(());
    }
    let opened = crate::mail::Inbox::open(imap).await;
    let mut inbox = match opened {
        Ok(inbox) => inbox,
        Err(error) => {
            for mail in &pending {
                record_trash(app, mail, Err(error.text())).await;
            }
            return Err(error.text());
        }
    };
    for mail in &pending {
        let outcome = inbox
            .move_to_trash(&mail.message_id, &imap.trash_folder)
            .await
            .map_err(crate::mail::MailError::text);
        record_trash(app, mail, outcome).await;
    }
    inbox.close().await;
    Ok(())
}

async fn record_trash(app: &App, mail: &MailRecord, outcome: Result<bool, &'static str>) {
    let Some(before) = &mail.trash else {
        return;
    };
    let trash = before.tried(outcome);
    let action = match trash.state {
        TrashState::Moved => "moved_to_trash",
        TrashState::NotFound => "not_in_mailbox",
        TrashState::Failed => "trash_failed",
        TrashState::Pending => "trash_retry",
    };
    let mut update = doc! { "$set": { "trash": stored(&trash).unwrap_or(Bson::Null) } };
    if trash.state != TrashState::Pending || trash.attempts == 1 {
        update.insert(
            "$push",
            doc! { "history": stored(&HistoryEntry::system(action, trash.error.clone())).unwrap_or(Bson::Null) },
        );
    }
    if app
        .mail
        .messages
        .update_one(doc! { "_id": &mail.id, "trash.state": "pending" }, update)
        .await
        .is_err()
    {
        tracing::warn!("The trash state of a mail could not be written");
    }
}

async fn hand_over_invoices(app: &App, mailbox: &Mailbox, intake: &Intake) {
    let mut filter = scoped(mailbox.tenant_id, mailbox.organization_id);
    filter.insert("mailbox_id", &mailbox.id);
    filter.insert("handoffs.state", "pending");
    let Ok(cursor) = app
        .mail
        .messages
        .find(filter)
        .projection(crate::mail_search::without_search())
        .limit(BACKGROUND_BATCH)
        .await
    else {
        return;
    };
    let Ok(pending) = cursor.try_collect::<Vec<MailRecord>>().await else {
        return;
    };
    for mail in pending {
        for handoff in mail
            .handoffs
            .iter()
            .filter(|handoff| handoff.state == HandoffState::Pending)
        {
            let Some(attachment) = mail.attachments.get(handoff.attachment_index as usize) else {
                continue;
            };
            let Some(sha256) = attachment.sha256.as_deref() else {
                continue;
            };
            let key = object_key(&mail.tenant_id, &mail.organization_id, sha256);
            let delivered = match app.storage.get(&key).await {
                Ok(bytes) if crate::content::sha256_hex(&bytes) == sha256 => {
                    hand_over(intake, &mail, handoff.attachment_index, attachment, &bytes).await
                }
                _ => Delivered::Unreachable,
            };
            record_handoff(app, &mail.id, handoff, delivered).await;
        }
    }
}

/// Writes what came of a hand-over on the mail as it is now: the hand-over takes a while, and a
/// person or another attachment may have changed the mail meanwhile. A change in this very moment
/// wins; the hand-over stays pending and the next poll gets the same answer again.
async fn record_handoff(app: &App, id: &str, handoff: &Handoff, delivered: Delivered) {
    let read = app
        .mail
        .messages
        .find_one(doc! { "_id": id })
        .projection(crate::mail_search::without_search())
        .await;
    let Ok(Some(mail)) = read else {
        tracing::warn!("The hand-off state of a mail could not be written");
        return;
    };
    let attempts = handoff.attempts + 1;
    let index = handoff.attachment_index;
    let (state, invoice, detail) = match delivered {
        Delivered::Created(id) => (HandoffState::Done, Some(id), None),
        Delivered::Refused(detail) => (HandoffState::Refused, None, Some(detail)),
        Delivered::Unreachable if attempts >= MAX_HANDOFF_ATTEMPTS => (
            HandoffState::Failed,
            None,
            Some(
                "The supplier invoice check could not be reached; take the e-invoice over by hand"
                    .to_owned(),
            ),
        ),
        Delivered::Unreachable => (HandoffState::Pending, None, None),
    };
    let mut after = mail.clone();
    if let Some(entry) = after
        .handoffs
        .iter_mut()
        .find(|entry| entry.attachment_index == index)
    {
        entry.state = state;
        entry.attempts = attempts;
        entry.supplier_invoice_id = invoice;
        entry.detail = detail.clone();
    }
    let mut set = doc! {
        "handoffs": stored(&after.handoffs).unwrap_or(Bson::Null),
        "updated_at": DateTime::now(),
    };
    let mut push = Document::new();
    if let Some(invoice) = invoice {
        mail_match::add(
            &mut after.references,
            MailReference {
                kind: "supplier-invoice".into(),
                id: Some(invoice),
                number: None,
                source: Source::EInvoice,
                confidence: Confidence::High,
            },
        );
        if let Some(work) = after.work.as_mut()
            && work.state == WorkState::New
        {
            work.purpose = Purpose::InvoicesIn;
        }
        after.reference_keys = reference_keys(&after.references, &after.candidates);
        set.insert(
            "references",
            stored(&after.references).unwrap_or(Bson::Null),
        );
        set.insert("reference_keys", &after.reference_keys);
        set.insert("work", stored(&after.work).unwrap_or(Bson::Null));
        if let Some(event) = event(&after, Action::Matched, None)
            .as_ref()
            .and_then(mail_events::to_bson)
        {
            push.insert("events", event);
        }
    }
    if state != HandoffState::Pending {
        let action = match state {
            HandoffState::Done => "supplier_invoice_created",
            HandoffState::Refused => "supplier_invoice_refused",
            _ => "supplier_invoice_failed",
        };
        let detail = invoice
            .map(|id| format!("supplier-invoice {id}"))
            .or(detail);
        push.insert(
            "history",
            stored(&HistoryEntry::system(action, detail)).unwrap_or(Bson::Null),
        );
    }
    let mut update = doc! { "$set": set };
    if !push.is_empty() {
        update.insert("$push", push);
    }
    if app
        .mail
        .messages
        .update_one(doc! { "_id": id, "updated_at": mail.updated_at }, update)
        .await
        .is_err()
    {
        tracing::warn!("The hand-off state of a mail could not be written");
    }
}

/// Mails of a mailbox whose move to the trash folder has an error, for the mailbox status.
pub(crate) async fn trash_failures(app: &App, mailbox: &Mailbox) -> i64 {
    let mut filter = scoped(mailbox.tenant_id, mailbox.organization_id);
    filter.insert("mailbox_id", &mailbox.id);
    filter.insert("trash.error", doc! { "$type": "string" });
    app.mail
        .messages
        .count_documents(filter)
        .await
        .map_or(0, |count| count as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_the_same_text_as_procurement() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &[7; 32]);
        let (tenant, organization, mail) = (
            Uuid::from_u128(1).to_string(),
            Uuid::from_u128(2).to_string(),
            Uuid::from_u128(3).to_string(),
        );
        let sha = "ab".repeat(32);
        let message = intake_message(&tenant, &organization, &mail, 0, &sha);
        assert_eq!(
            message,
            format!("nabs-mail-intake-v1\n{tenant}\n{organization}\n{mail}\n0\n{sha}")
        );
        // The same vector as Procurement's verification test.
        assert_eq!(
            hex_encode(hmac::sign(&key, message.as_bytes()).as_ref()),
            "30fae338151982328b46ea2601b0580749c1c09598d3f94d509ef43e46b7c352"
        );
    }

    #[test]
    fn hands_over_e_invoices_only_from_invoice_or_general_mailboxes() {
        let attachment = |kind: &str| Attachment {
            kind: Some(kind.into()),
            sha256: Some("ab".repeat(32)),
            ..serde_json::from_value(serde_json::json!({
                "file_name": "x", "media_type": "application/xml", "size_bytes": 1
            }))
            .expect("attachment")
        };
        let attachments = [attachment("pdf"), attachment("e_invoice")];
        let found = handoffs_for(&attachments, &[Purpose::InvoicesIn]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].attachment_index, 1);
        assert_eq!(handoffs_for(&attachments, &Purpose::ALL).len(), 1);
        assert!(handoffs_for(&attachments, &[Purpose::Sales, Purpose::Purchasing]).is_empty());
    }
}
