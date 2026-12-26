//! Company mail through Documents: status, connection test, the inbound poll loop and
//! idempotent sending.
//!
//! Each message, received or sent, is stored once as an `.eml` object next to the documents
//! and described by one `mail_messages` record. Mail is not a document in the directory:
//! documents are authorized through their business references, and an incoming message has
//! none yet. Reading mail needs `documents.mail.read`; mail content is data, never instructions.
use crate::{
    content::{self, EML},
    downloads::{attachment as download_disposition, verified_bytes},
    http::{
        App, Fail, Reply, conflict, db_error, fail, invalid, json, no_store, not_found, parse_json,
        unavailable,
    },
    mail::{self, Inbox, MailError, Mailbox, Mailboxes, Part, Purpose},
    mail_intake,
    mail_match::{self, Confidence, MailReference, Priority, Source},
    mail_settings::Panel,
    model::{Entity, rfc3339},
    owners::{Print, Printable},
    storage::StorageError,
    store::is_duplicate,
    uploads::{owner_result, readable},
};
use axum::{
    Extension,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::IntoResponse,
};
use futures_util::TryStreamExt;
use lettre::Address;
use mail_parser::{AddressList, MessageParser};
use mongodb::{
    Collection, Database, IndexModel,
    bson::{DateTime, Document, doc},
    options::IndexOptions,
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::{str::FromStr, sync::Arc, time::Duration};
use uuid::Uuid;

pub(crate) const INBOUND: &str = "inbound";
pub(crate) const OUTBOUND: &str = "outbound";
const RECEIVED: &str = "received";
/// Received but not taken: too large. Only its header fields are kept.
const SKIPPED: &str = "skipped";
const ACCEPTED: &str = "accepted";
const SENDING: &str = "sending";
const SENT: &str = "sent";
const FAILED: &str = "failed";
/// Messages taken per poll; the rest follow on the next poll.
const POLL_BATCH: usize = 25;
/// A send still marked `sending` after this was interrupted; a person decides about a retry.
const STALE_SEND: Duration = Duration::from_secs(300);
const MAX_RECIPIENTS: usize = 10;
const MAX_ATTACHMENTS: usize = 5;
const MAX_TEXT_CHARS: usize = 20_000;
const MAX_SHOWN_TEXT: usize = 16 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Attachment {
    pub(crate) file_name: String,
    pub(crate) media_type: String,
    pub(crate) size_bytes: i64,
    #[serde(default)]
    pub(crate) document_id: Option<String>,
    #[serde(default)]
    pub(crate) version: Option<i64>,
    /// Received mail only: `accepted` (stored, see `kind`) or `skipped` (see `reason`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) status: Option<String>,
    /// The type found in the content: pdf, e_invoice, png, jpeg, text or csv.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    /// Checksum of the stored bytes of an accepted attachment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sha256: Option<String>,
    /// The stored bytes were removed when the mail was deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) removed: Option<bool>,
}

impl Attachment {
    fn sent(file_name: String, media_type: String, size_bytes: i64) -> Self {
        Self {
            file_name,
            media_type,
            size_bytes,
            document_id: None,
            version: None,
            status: None,
            kind: None,
            reason: None,
            sha256: None,
            removed: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct MailRecord {
    #[serde(rename = "_id")]
    pub(crate) id: String,
    pub(crate) tenant_id: String,
    pub(crate) organization_id: String,
    pub(crate) direction: String,
    pub(crate) message_id: String,
    pub(crate) state: String,
    pub(crate) from: String,
    pub(crate) to: Vec<String>,
    /// Lowercase sender and recipients, for the per-partner list.
    pub(crate) addresses: Vec<String>,
    pub(crate) subject: String,
    pub(crate) attachments: Vec<Attachment>,
    pub(crate) about: Option<Entity>,
    pub(crate) about_key: Option<String>,
    pub(crate) command_id: Option<String>,
    pub(crate) declaration: Option<String>,
    pub(crate) actor_id: Option<String>,
    pub(crate) storage_key: String,
    pub(crate) size_bytes: i64,
    pub(crate) sha256: String,
    pub(crate) attempts: i32,
    pub(crate) error: Option<String>,
    /// Why a received mail was skipped.
    #[serde(default)]
    pub(crate) reason: Option<String>,
    pub(crate) created_at: DateTime,
    pub(crate) updated_at: DateTime,
    pub(crate) sent_at: Option<DateTime>,
    /// The mailbox it came in on or went out from.
    #[serde(default)]
    pub(crate) mailbox_id: Option<String>,
    /// That mailbox's purposes at the time.
    #[serde(default)]
    pub(crate) purposes: Vec<Purpose>,
    /// The Message-ID this mail answers.
    #[serde(default)]
    pub(crate) in_reply_to: Option<String>,
    /// `In-Reply-To` and `References`, the conversation before this mail.
    #[serde(default)]
    pub(crate) thread_ids: Vec<String>,
    /// The received mail a sent reply answers.
    #[serde(default)]
    pub(crate) reply_to_mail: Option<String>,
    /// Records the mail belongs to.
    #[serde(default)]
    pub(crate) references: Vec<MailReference>,
    /// Weak signals a person decides about; never attached on their own.
    #[serde(default)]
    pub(crate) candidates: Vec<MailReference>,
    /// `kind:id` and `kind#NUMBER` of references and candidates, for the lists by record.
    #[serde(default)]
    pub(crate) reference_keys: Vec<String>,
    /// Received mail: whether the sender is a known partner or someone we wrote to.
    #[serde(default)]
    pub(crate) sender_known: Option<bool>,
    /// Received mail: where it stands as work.
    #[serde(default)]
    pub(crate) work: Option<Work>,
    #[serde(default)]
    pub(crate) history: Vec<HistoryEntry>,
    /// Moving a deleted mail to the mailbox's trash folder.
    #[serde(default)]
    pub(crate) trash: Option<crate::mail_work::TrashMove>,
    /// E-invoice attachments handed to Procurement's supplier invoice check.
    #[serde(default)]
    pub(crate) handoffs: Vec<crate::mail_work::Handoff>,
    /// Unpublished and published events of this mail.
    #[serde(default)]
    pub(crate) events: Vec<crate::mail_events::OutboxEvent>,
    /// Received mail: its type, step, suggested priority and summary.
    #[serde(default)]
    pub(crate) analysis: Option<crate::mail_analysis::Analysis>,
    /// Received mail: its text and the text of its accepted attachments, for the search.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) search: Vec<crate::mail_search::Section>,
    /// The words of `search`, for the exact lookup.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) search_terms: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkState {
    New,
    Assigned,
    Done,
    Deleted,
}

/// A received mail as work: its state, priority and the purpose (and so the role) that has it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Work {
    pub(crate) state: WorkState,
    pub(crate) priority: Priority,
    pub(crate) purpose: Purpose,
}

/// Who did what with a mail, and when; the system's own steps have no actor.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct HistoryEntry {
    pub(crate) at: DateTime,
    #[serde(default)]
    pub(crate) actor_id: Option<String>,
    pub(crate) action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

impl HistoryEntry {
    pub(crate) fn system(action: &str, detail: Option<String>) -> Self {
        Self {
            at: DateTime::now(),
            actor_id: None,
            action: action.into(),
            detail,
        }
    }
}

#[derive(Serialize)]
struct WorkView {
    state: WorkState,
    priority: Priority,
    purpose: Purpose,
    /// The predefined role that works this purpose.
    role: &'static str,
}

#[derive(Serialize)]
struct HistoryView {
    at: String,
    actor_id: Option<String>,
    action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct MailView {
    id: String,
    direction: String,
    state: String,
    message_id: String,
    from: String,
    to: Vec<String>,
    subject: String,
    attachments: Vec<Attachment>,
    about: Option<Entity>,
    command_id: Option<String>,
    size_bytes: i64,
    attempts: i32,
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    created_at: String,
    sent_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    mailbox_id: Option<String>,
    purposes: Vec<Purpose>,
    in_reply_to: Option<String>,
    reply_to_mail: Option<String>,
    references: Vec<MailReference>,
    candidates: Vec<MailReference>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sender_known: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    work: Option<WorkView>,
    history: Vec<HistoryView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trash: Option<crate::mail_work::TrashView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    handoffs: Vec<crate::mail_work::HandoffView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    analysis: Option<crate::mail_analysis::AnalysisView>,
}

impl From<&MailRecord> for MailView {
    fn from(record: &MailRecord) -> Self {
        Self {
            id: record.id.clone(),
            direction: record.direction.clone(),
            state: record.state.clone(),
            message_id: record.message_id.clone(),
            from: record.from.clone(),
            to: record.to.clone(),
            subject: record.subject.clone(),
            attachments: record.attachments.clone(),
            about: record.about.clone(),
            command_id: record.command_id.clone(),
            size_bytes: record.size_bytes,
            attempts: record.attempts,
            error: record.error.clone(),
            reason: record.reason.clone(),
            created_at: rfc3339(record.created_at),
            sent_at: record.sent_at.map(rfc3339),
            text: None,
            mailbox_id: record.mailbox_id.clone(),
            purposes: record.purposes.clone(),
            in_reply_to: record.in_reply_to.clone(),
            reply_to_mail: record.reply_to_mail.clone(),
            references: record.references.clone(),
            candidates: record.candidates.clone(),
            sender_known: record.sender_known,
            work: record.work.as_ref().map(|work| WorkView {
                state: work.state,
                priority: work.priority,
                purpose: work.purpose,
                role: work.purpose.role(),
            }),
            history: record
                .history
                .iter()
                .map(|entry| HistoryView {
                    at: rfc3339(entry.at),
                    actor_id: entry.actor_id.clone(),
                    action: entry.action.clone(),
                    detail: entry.detail.clone(),
                })
                .collect(),
            trash: record.trash.as_ref().map(crate::mail_work::TrashView::from),
            handoffs: record
                .handoffs
                .iter()
                .map(crate::mail_work::HandoffView::from)
                .collect(),
            analysis: record.analysis.as_ref().map(|analysis| {
                crate::mail_analysis::AnalysisView::new(analysis, &record.references)
            }),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Mail {
    /// The operator's mail file; it wins over Administration for the same company.
    pub(crate) file: Arc<Mailboxes>,
    /// Settings from Administration; `None` without a key file.
    pub(crate) panel: Option<Panel>,
    pub(crate) messages: Collection<MailRecord>,
    status: Collection<Document>,
    /// Sender addresses tied to a partner by a person or a sent mail.
    senders: Collection<Document>,
    /// Procurement's supplier invoice intake for received e-invoices; `None` keeps them with the mail.
    pub(crate) intake: Option<Arc<crate::mail_work::Intake>>,
    /// The model that analyses received mail; `None` sorts by rules only.
    pub(crate) analyzer: Option<Arc<crate::mail_analysis::Analyzer>>,
    /// Tokens the mail analysis used per month.
    pub(crate) usage: Collection<Document>,
}

fn index(keys: Document, unique: bool, name: &str, partial: Option<Document>) -> IndexModel {
    IndexModel::builder()
        .keys(keys)
        .options(
            IndexOptions::builder()
                .unique(unique)
                .name(name.to_owned())
                .partial_filter_expression(partial)
                .build(),
        )
        .build()
}

impl Mail {
    pub(crate) async fn open(
        database: &Database,
        file: Mailboxes,
        panel: Option<Panel>,
    ) -> mongodb::error::Result<Self> {
        let messages: Collection<MailRecord> = database.collection("mail_messages");
        let scope = |extra: Document| {
            let mut keys = doc! { "tenant_id": 1, "organization_id": 1 };
            keys.extend(extra);
            keys
        };
        messages
            .create_indexes([
                index(
                    scope(doc! { "direction": 1, "message_id": 1 }),
                    true,
                    "mail_message_v1",
                    None,
                ),
                index(
                    scope(doc! { "command_id": 1 }),
                    true,
                    "mail_command_v1",
                    Some(doc! { "command_id": { "$type": "string" } }),
                ),
                index(
                    scope(doc! { "direction": 1, "created_at": -1 }),
                    false,
                    "mail_recent_v1",
                    None,
                ),
                index(
                    scope(doc! { "addresses": 1, "created_at": -1 }),
                    false,
                    "mail_address_v1",
                    None,
                ),
                index(
                    scope(doc! { "about_key": 1, "created_at": -1 }),
                    false,
                    "mail_about_v1",
                    None,
                ),
                index(
                    scope(doc! { "message_id": 1 }),
                    false,
                    "mail_message_id_v1",
                    None,
                ),
                index(
                    scope(doc! { "search_terms": 1, "created_at": -1 }),
                    false,
                    "mail_search_v1",
                    None,
                ),
                index(
                    scope(doc! { "reference_keys": 1, "created_at": -1 }),
                    false,
                    "mail_reference_v1",
                    None,
                ),
                index(
                    scope(doc! { "work.state": 1, "work.purpose": 1, "created_at": -1 }),
                    false,
                    "mail_work_v1",
                    Some(doc! { "work.state": { "$type": "string" } }),
                ),
                index(
                    doc! { "analysis.model_state": 1, "created_at": 1 },
                    false,
                    "mail_analysis_v1",
                    Some(doc! { "analysis.model_state": "pending" }),
                ),
                index(
                    scope(doc! { "analysis.customer_order_number": 1, "created_at": -1 }),
                    false,
                    "mail_customer_order_v1",
                    Some(doc! { "analysis.customer_order_number": { "$type": "string" } }),
                ),
                index(
                    doc! { "events.pending": 1, "created_at": 1 },
                    false,
                    "mail_outbox_v1",
                    Some(doc! { "events.pending": true }),
                ),
            ])
            .await?;
        let senders = database.collection::<Document>("mail_senders");
        senders
            .create_index(index(
                doc! { "tenant_id": 1, "organization_id": 1, "partner_id": 1, "address": 1 },
                false,
                "mail_sender_partner_v1",
                None,
            ))
            .await?;
        if let Some(panel) = &panel {
            panel.prepare().await?;
        }
        Ok(Self {
            file: Arc::new(file),
            panel,
            messages,
            status: database.collection("mailbox_status"),
            senders,
            intake: None,
            analyzer: None,
            usage: database.collection("mail_analysis_usage"),
        })
    }

    /// The company's mailboxes: the mail file first, then Administration. Read on every use,
    /// so saved settings apply without a restart.
    pub(crate) async fn configured(
        &self,
        tenant: Uuid,
        organization: Uuid,
    ) -> Reply<Vec<Arc<Mailbox>>> {
        if let Some(company) = self.file.get(tenant, organization) {
            return Ok(company.to_vec());
        }
        match &self.panel {
            None => Ok(Vec::new()),
            Some(panel) => panel.get(tenant, organization).await,
        }
    }

    pub(crate) async fn company(&self, scope: Scope) -> Reply<Vec<Arc<Mailbox>>> {
        let company = self.configured(scope.tenant, scope.organization).await?;
        if company.is_empty() {
            return Err(conflict("No mailbox is configured for this company"));
        }
        Ok(company)
    }

    /// Every mailbox to poll now.
    async fn all(&self) -> Vec<Arc<Mailbox>> {
        let mut all = self.file.all();
        let Some(panel) = &self.panel else {
            return all;
        };
        match panel.all().await {
            Ok(stored) => {
                for stored in &stored {
                    match panel.mailbox(stored) {
                        Some(mailbox)
                            if self
                                .file
                                .get(mailbox.tenant_id, mailbox.organization_id)
                                .is_none() =>
                        {
                            all.push(Arc::new(mailbox));
                        }
                        Some(_) => {}
                        None => tracing::warn!("A stored mailbox password cannot be read"),
                    }
                }
            }
            Err(_) => tracing::warn!("Mailbox settings could not be read"),
        }
        all
    }

    /// A changed or removed mailbox starts without the old poll result.
    pub(crate) async fn forget_status(&self, tenant: Uuid, organization: Uuid, mailbox: &str) {
        if self
            .status
            .delete_one(doc! { "_id": status_id(tenant, organization, mailbox) })
            .await
            .is_err()
        {
            tracing::warn!("Mailbox status could not be reset");
        }
    }
}

pub(crate) fn scoped(tenant: Uuid, organization: Uuid) -> Document {
    doc! { "tenant_id": tenant.to_string(), "organization_id": organization.to_string() }
}

fn status_id(tenant: Uuid, organization: Uuid, mailbox: &str) -> String {
    format!("{tenant}:{organization}:{mailbox}")
}

// --- status and connection test ------------------------------------------

#[derive(Serialize)]
struct Endpoint {
    host: String,
    port: u16,
    tls: mail::Tls,
    user: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    folder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<String>,
}

#[derive(Serialize)]
struct MailboxView {
    configured: bool,
    imap: Option<Endpoint>,
    smtp: Option<Endpoint>,
    last_poll_at: Option<String>,
    last_success_at: Option<String>,
    last_error: Option<String>,
    /// Every mailbox of the company with its own poll result; the fields above repeat the
    /// `default` (or first) one for earlier clients.
    mailboxes: Vec<MailboxStatus>,
    /// Purposes no enabled mailbox carries; their mail goes through the `general` mailbox.
    fallback_purposes: Vec<Purpose>,
}

#[derive(Serialize)]
struct MailboxStatus {
    id: String,
    name: Option<String>,
    purposes: Vec<Purpose>,
    enabled: bool,
    imap: Option<Endpoint>,
    smtp: Endpoint,
    last_poll_at: Option<String>,
    last_success_at: Option<String>,
    last_error: Option<String>,
    /// Deleted mails whose move to the trash folder has an error.
    trash_failures: i64,
}

fn endpoints(mailbox: &Mailbox) -> (Option<Endpoint>, Endpoint) {
    (
        mailbox.imap.as_ref().map(|imap| Endpoint {
            host: imap.host.clone(),
            port: imap.port,
            tls: imap.tls,
            user: imap.user.clone(),
            folder: Some(imap.folder.clone()),
            from: None,
        }),
        Endpoint {
            host: mailbox.smtp.host.clone(),
            port: mailbox.smtp.port,
            tls: mailbox.smtp.tls,
            user: mailbox.smtp.user.clone(),
            folder: None,
            from: Some(mailbox.smtp.from.clone()),
        },
    )
}

pub(crate) async fn status(State(app): State<App>, Extension(scope): Extension<Scope>) -> Reply {
    let company = app
        .mail
        .configured(scope.tenant, scope.organization)
        .await?;
    let mut mailboxes = Vec::with_capacity(company.len());
    for mailbox in &company {
        let state = app
            .mail
            .status
            .find_one(doc! { "_id": status_id(scope.tenant, scope.organization, &mailbox.id) })
            .await
            .map_err(db_error)?
            .unwrap_or_default();
        let time = |name: &str| state.get_datetime(name).ok().map(|value| rfc3339(*value));
        let (imap, smtp) = endpoints(mailbox);
        mailboxes.push(MailboxStatus {
            id: mailbox.id.clone(),
            name: mailbox.name.clone(),
            purposes: mailbox.purposes.clone(),
            enabled: mailbox.enabled,
            imap,
            smtp,
            last_poll_at: time("last_poll_at"),
            last_success_at: time("last_success_at"),
            last_error: state.get_str("last_error").ok().map(str::to_owned),
            trash_failures: crate::mail_work::trash_failures(&app, mailbox).await,
        });
    }
    let fallback_purposes = mail::fallback_purposes(&company);
    let primary = mailboxes
        .iter()
        .position(|mailbox| mailbox.id == mail::DEFAULT_ID)
        .or_else(|| mailboxes.iter().position(|mailbox| mailbox.imap.is_some()))
        .unwrap_or(0);
    let view = match mailboxes.get(primary) {
        None => MailboxView {
            configured: false,
            imap: None,
            smtp: None,
            last_poll_at: None,
            last_success_at: None,
            last_error: None,
            mailboxes: Vec::new(),
            fallback_purposes,
        },
        Some(first) => {
            let (imap, smtp) = endpoints(&company[primary]);
            MailboxView {
                // The system account alone is no mailbox to work with.
                configured: imap.is_some(),
                imap,
                smtp: Some(smtp),
                last_poll_at: first.last_poll_at.clone(),
                last_success_at: first.last_success_at.clone(),
                last_error: first.last_error.clone(),
                mailboxes,
                fallback_purposes,
            }
        }
    };
    Ok(json(StatusCode::OK, &view))
}

#[derive(Serialize)]
pub(crate) struct Check {
    ok: bool,
    pub(crate) error: Option<&'static str>,
}

impl From<Result<(), MailError>> for Check {
    fn from(result: Result<(), MailError>) -> Self {
        Self {
            ok: result.is_ok(),
            error: result.err().map(MailError::text),
        }
    }
}

#[derive(Serialize)]
struct TestView {
    /// Absent for the system account, which only sends.
    imap: Option<Check>,
    smtp: Check,
}

async fn check(mailbox: &Mailbox) -> Reply {
    let (imap, smtp) = mail::check(mailbox).await;
    Ok(json(
        StatusCode::OK,
        &TestView {
            imap: imap.map(Check::from),
            smtp: smtp.into(),
        },
    ))
}

/// Tests the `default` (or first) mailbox, as before several mailboxes.
pub(crate) async fn test(State(app): State<App>, Extension(scope): Extension<Scope>) -> Reply {
    let company = app.mail.company(scope).await?;
    let mailbox = company
        .iter()
        .find(|mailbox| mailbox.id == mail::DEFAULT_ID)
        .unwrap_or(&company[0]);
    check(mailbox).await
}

pub(crate) async fn test_one(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Reply {
    let company = app.mail.company(scope).await?;
    let mailbox = company
        .iter()
        .find(|mailbox| mailbox.id == id)
        .ok_or_else(not_found)?;
    check(mailbox).await
}

// --- inbound ---------------------------------------------------------------

/// Polls every configured inbox, re-read on each tick. Several Documents instances may poll at once: the unique
/// Message-ID index stores each message once, and `\Seen` is set only after it is stored.
/// Mail received before the search kept its text: index it once from the stored message, a
/// small batch at a time. A mail without text keeps an empty word list, so each is read once.
pub(crate) async fn backfill_search(app: App) {
    const BATCH: i64 = 50;
    let filter = doc! {
        "direction": INBOUND,
        "state": { "$ne": SKIPPED },
        "search_terms": { "$exists": false },
    };
    loop {
        let batch: Vec<MailRecord> = match app.mail.messages.find(filter.clone()).limit(BATCH).await
        {
            Ok(cursor) => cursor.try_collect().await.unwrap_or_default(),
            Err(error) => {
                tracing::warn!(%error, "Mail search backfill could not read mail");
                return;
            }
        };
        if batch.is_empty() {
            return;
        }
        for record in batch {
            let (search, terms) = match stored_bytes(&app, &record).await {
                Ok(bytes) => search_of(bytes).await,
                // Unreadable now: left without words rather than read again and again.
                Err(_) => (Vec::new(), Vec::new()),
            };
            let search = mongodb::bson::to_bson(&search).unwrap_or_default();
            if let Err(error) = app
                .mail
                .messages
                .update_one(
                    doc! { "_id": &record.id, "search_terms": { "$exists": false } },
                    doc! { "$set": { "search": search, "search_terms": terms } },
                )
                .await
            {
                tracing::warn!(%error, "Mail search backfill could not save");
                return;
            }
        }
    }
}

/// The search text of a stored message: subject, text and its accepted attachments.
async fn search_of(bytes: Vec<u8>) -> (Vec<crate::mail_search::Section>, Vec<String>) {
    let Ok((headers, items)) = tokio::task::spawn_blocking(move || read_message(&bytes)).await
    else {
        return (Vec::new(), Vec::new());
    };
    let mut sections = Vec::new();
    for item in items {
        if let Ok((kind, data)) = item.verdict
            && let Some(text) = crate::mail_search::attachment_text(kind, &data).await
        {
            sections.push(crate::mail_search::Section {
                file_name: Some(item.file_name),
                text,
            });
        }
    }
    crate::mail_search::index(&headers.subject, &headers.text, sections)
}

pub(crate) async fn poll_forever(app: App, every: Duration) {
    if app.mail.file.all().is_empty() && app.mail.panel.is_none() {
        return;
    }
    let mut ticker = tokio::time::interval(every);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        for mailbox in app.mail.all().await {
            if !mailbox.enabled {
                continue;
            }
            let outcome = poll(&app, &mailbox).await;
            let now = DateTime::now();
            let mut set = doc! { "last_poll_at": now };
            match outcome {
                Ok(()) => {
                    set.insert("last_success_at", now);
                    set.insert("last_error", mongodb::bson::Bson::Null);
                }
                Err(error) => {
                    tracing::warn!(reason = error, "Mailbox poll failed");
                    set.insert("last_error", error);
                }
            }
            let id = status_id(mailbox.tenant_id, mailbox.organization_id, &mailbox.id);
            if app
                .mail
                .status
                .update_one(doc! { "_id": id }, doc! { "$set": set })
                .upsert(true)
                .await
                .is_err()
            {
                tracing::warn!("Mailbox status could not be written");
            }
            crate::mail_work::background(&app, &mailbox).await;
        }
    }
}

async fn poll(app: &App, mailbox: &Mailbox) -> Result<(), &'static str> {
    let Some(imap) = &mailbox.imap else {
        return Ok(());
    };
    let mut inbox = Inbox::open(imap).await.map_err(MailError::text)?;
    let result = take_unseen(app, mailbox, &mut inbox).await;
    inbox.close().await;
    result
}

async fn take_unseen(app: &App, mailbox: &Mailbox, inbox: &mut Inbox) -> Result<(), &'static str> {
    for uid in inbox
        .unseen()
        .await
        .map_err(MailError::text)?
        .into_iter()
        .take(POLL_BATCH)
    {
        let size = inbox.size(uid).await.map_err(MailError::text)?;
        if size.is_none_or(|size| size as usize > app.config.max_bytes) {
            // Not taken, but listed with its reason; it stays in the mailbox for a person.
            // A too large mail to the assistant just stays unread there.
            if mailbox.has(Purpose::Assistant) {
                inbox.mark_seen(uid).await.map_err(MailError::text)?;
                continue;
            }
            let Some(header) = inbox.header(uid).await.map_err(MailError::text)? else {
                continue;
            };
            store_skipped(app, mailbox, &header, size.unwrap_or_default()).await?;
            inbox.mark_seen(uid).await.map_err(MailError::text)?;
            continue;
        }
        let Some(bytes) = inbox.message(uid).await.map_err(MailError::text)? else {
            continue;
        };
        if mailbox.has(Purpose::Assistant) {
            crate::assistant_mail::take(app, mailbox, bytes).await?;
        } else {
            store_inbound(app, mailbox, bytes).await?;
        }
        inbox.mark_seen(uid).await.map_err(MailError::text)?;
    }
    Ok(())
}

struct Headers {
    message_id: String,
    from: String,
    to: Vec<String>,
    subject: String,
    /// The Message-ID this mail answers, without angle brackets.
    in_reply_to: Option<String>,
    /// `In-Reply-To` and `References` together.
    thread_ids: Vec<String>,
    /// A mailing list or bulk mail (`List-Unsubscribe`, `Precedence: bulk`).
    bulk: bool,
    /// The start of the plain text, for record numbers; empty for header-only reads.
    text: String,
}

fn addresses(value: Option<AddressList<'_>>) -> Vec<String> {
    value
        .into_iter()
        .flat_map(|list| list.mailboxes())
        .filter_map(|mailbox| mailbox.address())
        .filter(|addr| addr.len() <= 254)
        .map(str::to_lowercase)
        .take(50)
        .collect()
}

fn clip(value: &str, max: usize) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(max)
        .collect()
}

pub(crate) fn parser() -> MessageParser {
    MessageParser::new().max_depth(6).max_parts(64)
}

fn read_headers(bytes: &[u8]) -> Headers {
    let sha = content::sha256_hex(bytes);
    let Some(message) = parser().parse_headers(bytes) else {
        return Headers {
            message_id: format!("sha256:{sha}"),
            from: String::new(),
            to: Vec::new(),
            subject: String::new(),
            in_reply_to: None,
            thread_ids: Vec::new(),
            bulk: false,
            text: String::new(),
        };
    };
    let message_id = message
        .message_id()
        .filter(|id| (1..=250).contains(&id.len()) && !id.chars().any(char::is_control))
        .map_or_else(|| format!("sha256:{sha}"), str::to_owned);
    Headers {
        message_id,
        from: addresses(message.from())
            .into_iter()
            .next()
            .unwrap_or_default(),
        to: addresses(message.to()),
        subject: clip(message.subject().unwrap_or_default(), 300),
        in_reply_to: message
            .in_reply_to()
            .and_then(|ids| mail_match::message_ids(ids.iter()).pop()),
        thread_ids: mail_match::message_ids(
            message
                .references()
                .into_iter()
                .flat_map(|ids| ids.iter())
                .chain(message.in_reply_to().into_iter().flat_map(|ids| ids.iter())),
        ),
        bulk: message.list_unsubscribe().is_some()
            || message.headers().get("Precedence").is_some_and(|header| {
                let value = String::from_utf8_lossy(header.raw_value()).to_ascii_lowercase();
                value.contains("bulk") || value.contains("list") || value.contains("junk")
            }),
        text: String::new(),
    }
}

/// The first 16 KiB of the plain text, on a character boundary.
fn text_start(text: &str) -> String {
    let mut end = text.len().min(MAX_SHOWN_TEXT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// The header fields and every attachment with the intake filter's verdict.
fn read_message(bytes: &[u8]) -> (Headers, Vec<mail_intake::Item>) {
    let parsed = parser().parse(bytes);
    let items = parsed
        .as_ref()
        .map(|message| mail_intake::items(message))
        .unwrap_or_default();
    let mut headers = read_headers(bytes);
    headers.text = parsed
        .as_ref()
        .and_then(|message| message.body_text(0))
        .map(|text| text_start(&text))
        .unwrap_or_default();
    (headers, items)
}

pub(crate) fn object_key(tenant: &str, organization: &str, sha256: &str) -> String {
    format!("{tenant}/{organization}/mail/{sha256}")
}

/// Bytes are keyed by their checksum: a retry writes the same object, and a second message
/// claiming an existing Message-ID cannot overwrite the first.
async fn put_object(
    app: &App,
    tenant: Uuid,
    organization: Uuid,
    media_type: &str,
    bytes: &[u8],
) -> Result<String, ()> {
    let key = object_key(
        &tenant.to_string(),
        &organization.to_string(),
        &content::sha256_hex(bytes),
    );
    match app.storage.put_new(&key, media_type, bytes.to_vec()).await {
        Ok(()) | Err(StorageError::Exists) => Ok(key),
        Err(_) => Err(()),
    }
}

pub(crate) const STORAGE_DOWN: &str =
    "Document storage is unavailable; the message stays unread and is retried";

async fn known(
    app: &App,
    tenant: Uuid,
    organization: Uuid,
    message_id: &str,
) -> Result<bool, &'static str> {
    let mut filter = scoped(tenant, organization);
    filter.insert("direction", INBOUND);
    filter.insert("message_id", message_id);
    app.mail
        .messages
        .find_one(filter)
        .projection(crate::mail_search::without_search())
        .await
        .map(|found| found.is_some())
        .map_err(|_| STORAGE_DOWN)
}

struct Received {
    headers: Headers,
    state: &'static str,
    attachments: Vec<Attachment>,
    storage_key: String,
    size_bytes: usize,
    sha256: String,
    reason: Option<String>,
    /// The text of the accepted attachments, by file name.
    sections: Vec<crate::mail_search::Section>,
}

/// Received mail matched to records, in the order thread, number, sender.
struct Matched {
    references: Vec<MailReference>,
    candidates: Vec<MailReference>,
    sender_known: bool,
}

impl Mail {
    /// The records of the mails a received mail answers.
    async fn thread(
        &self,
        scope: (Uuid, Uuid),
        ids: &[String],
    ) -> mongodb::error::Result<Vec<MailReference>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut filter = scoped(scope.0, scope.1);
        filter.insert("message_id", doc! { "$in": ids });
        let earlier: Vec<MailRecord> = self
            .messages
            .find(filter)
            .projection(crate::mail_search::without_search())
            .limit(20)
            .await?
            .try_collect()
            .await?;
        let mut found = Vec::new();
        for record in earlier {
            for reference in record.references {
                mail_match::add(
                    &mut found,
                    MailReference {
                        source: Source::Thread,
                        confidence: Confidence::High,
                        ..reference
                    },
                );
            }
        }
        Ok(found)
    }

    /// The record of one of our numbers, as a sent mail or a person tied it before.
    async fn record_of_number(
        &self,
        scope: (Uuid, Uuid),
        kind: &str,
        number: &str,
    ) -> mongodb::error::Result<Option<Uuid>> {
        let mut filter = scoped(scope.0, scope.1);
        filter.insert("reference_keys", mail_match::number_key(kind, number));
        filter.insert(
            "references",
            doc! { "$elemMatch": { "kind": kind, "number": number, "id": { "$type": "string" } } },
        );
        let found = self
            .messages
            .find_one(filter)
            .projection(crate::mail_search::without_search())
            .sort(doc! { "created_at": -1 })
            .await?;
        Ok(found.and_then(|record| {
            record
                .references
                .into_iter()
                .find(|reference| {
                    reference.kind == kind && reference.number.as_deref() == Some(number)
                })
                .and_then(|reference| reference.id)
        }))
    }

    /// The partner a sender's address was tied to, and whether we ever wrote to it.
    async fn sender(
        &self,
        scope: (Uuid, Uuid),
        address: &str,
    ) -> mongodb::error::Result<(Option<Uuid>, bool)> {
        if address.is_empty() {
            return Ok((None, false));
        }
        let partner = self
            .senders
            .find_one(doc! { "_id": sender_key(scope.0, scope.1, address) })
            .await?
            .and_then(|entry| {
                entry
                    .get_str("partner_id")
                    .ok()
                    .and_then(|id| Uuid::try_parse(id).ok())
            });
        if partner.is_some() {
            return Ok((partner, true));
        }
        let mut filter = scoped(scope.0, scope.1);
        filter.insert("addresses", address);
        filter.insert("direction", OUTBOUND);
        Ok((
            None,
            self.messages
                .find_one(filter)
                .projection(crate::mail_search::without_search())
                .await?
                .is_some(),
        ))
    }

    /// The one partner tied to addresses of this sender's domain, as a candidate a person
    /// confirms; none when the domain belongs to several partners or to none.
    async fn domain_partner(
        &self,
        scope: (Uuid, Uuid),
        address: &str,
    ) -> mongodb::error::Result<Option<Uuid>> {
        let address = address.to_lowercase();
        let Some((_, domain)) = address.rsplit_once('@') else {
            return Ok(None);
        };
        if domain.is_empty() || domain.len() > 253 {
            return Ok(None);
        }
        let partners: Vec<String> = self
            .senders
            .distinct(
                "partner_id",
                doc! {
                    "tenant_id": scope.0.to_string(),
                    "organization_id": scope.1.to_string(),
                    "address": { "$regex": format!("@{}$", regex_escape(domain)) },
                },
            )
            .await?
            .into_iter()
            .filter_map(|id| id.as_str().map(str::to_owned))
            .take(2)
            .collect();
        Ok(match partners.as_slice() {
            [only] => Uuid::try_parse(only).ok(),
            _ => None,
        })
    }

    /// Ties a recipient's or sender's address to a partner for later mail.
    pub(crate) async fn learn_sender(
        &self,
        scope: (Uuid, Uuid),
        address: &str,
        partner: Uuid,
        actor: Option<&str>,
    ) {
        let address = address.to_lowercase();
        if address.is_empty() || address.len() > 254 {
            return;
        }
        let result = self
            .senders
            .update_one(
                doc! { "_id": sender_key(scope.0, scope.1, &address) },
                doc! { "$set": {
                    "tenant_id": scope.0.to_string(),
                    "organization_id": scope.1.to_string(),
                    "address": &address,
                    "partner_id": partner.to_string(),
                    "updated_at": DateTime::now(),
                    "updated_by": actor,
                } },
            )
            .upsert(true)
            .await;
        if result.is_err() {
            tracing::warn!("A sender address could not be stored");
        }
    }

    /// Learned sender addresses of the scope: of the given partners, or those whose address
    /// contains the text (an address part or its domain), address order, at most `limit`.
    pub(crate) async fn learned_senders(
        &self,
        scope: (Uuid, Uuid),
        partners: &[Uuid],
        text: Option<&str>,
        limit: i64,
    ) -> mongodb::error::Result<Vec<LearnedSender>> {
        let mut filter = doc! {
            "tenant_id": scope.0.to_string(),
            "organization_id": scope.1.to_string(),
        };
        if !partners.is_empty() {
            let ids: Vec<String> = partners.iter().map(Uuid::to_string).collect();
            filter.insert("partner_id", doc! { "$in": ids });
        }
        if let Some(text) = text {
            filter.insert(
                "address",
                doc! { "$regex": regex_escape(&text.to_lowercase()) },
            );
        }
        let mut cursor = self
            .senders
            .find(filter)
            .sort(doc! { "address": 1 })
            .limit(limit)
            .await?;
        let mut found = Vec::new();
        while cursor.advance().await? {
            let row = cursor.deserialize_current()?;
            let (Ok(address), Some(partner_id)) = (
                row.get_str("address"),
                row.get_str("partner_id")
                    .ok()
                    .and_then(|id| Uuid::try_parse(id).ok()),
            ) else {
                continue;
            };
            let Some((_, domain)) = address.rsplit_once('@') else {
                continue;
            };
            found.push(LearnedSender {
                address: address.to_owned(),
                domain: domain.to_owned(),
                partner_id,
                learned_at: row
                    .get_datetime("updated_at")
                    .ok()
                    .map(|at| crate::model::rfc3339(*at)),
            });
        }
        Ok(found)
    }

    async fn match_inbound(
        &self,
        scope: (Uuid, Uuid),
        headers: &Headers,
    ) -> mongodb::error::Result<Matched> {
        let mut references = self.thread(scope, &headers.thread_ids).await?;
        let mut candidates = Vec::new();
        let searched = format!("{}\n{}", headers.subject, headers.text);
        for (kind, number) in mail_match::numbers(&searched) {
            match self.record_of_number(scope, kind, &number).await? {
                Some(id) => mail_match::add(
                    &mut references,
                    MailReference {
                        kind: kind.into(),
                        id: Some(id),
                        number: Some(number),
                        source: Source::Number,
                        confidence: Confidence::Medium,
                    },
                ),
                None if !references.iter().any(|known| {
                    known.kind == kind && known.number.as_deref() == Some(number.as_str())
                }) =>
                {
                    mail_match::add(
                        &mut candidates,
                        MailReference {
                            kind: kind.into(),
                            id: None,
                            number: Some(number),
                            source: Source::Number,
                            confidence: Confidence::Low,
                        },
                    );
                }
                None => {}
            }
        }
        for serial in mail_match::serials(&headers.text) {
            mail_match::add(
                &mut candidates,
                MailReference {
                    kind: "serial-number".into(),
                    id: None,
                    number: Some(serial),
                    source: Source::Number,
                    confidence: Confidence::Low,
                },
            );
        }
        let (partner, sender_known) = self.sender(scope, &headers.from).await?;
        if let Some(partner) = partner {
            mail_match::add(
                &mut references,
                MailReference {
                    kind: "partner".into(),
                    id: Some(partner),
                    number: None,
                    source: Source::Sender,
                    confidence: Confidence::Medium,
                },
            );
        } else if let Some(partner) = self.domain_partner(scope, &headers.from).await? {
            mail_match::add(
                &mut candidates,
                MailReference {
                    kind: "partner".into(),
                    id: Some(partner),
                    number: None,
                    source: Source::Domain,
                    confidence: Confidence::Low,
                },
            );
        }
        Ok(Matched {
            references,
            candidates,
            sender_known,
        })
    }
}

/// A literal for a regular expression: every character but letters and digits escaped.
fn regex_escape(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            let escape = !c.is_ascii_alphanumeric();
            escape.then_some('\\').into_iter().chain(std::iter::once(c))
        })
        .collect()
}

fn sender_key(tenant: Uuid, organization: Uuid, address: &str) -> String {
    format!("{tenant}:{organization}:{address}")
}

/// Index keys of references and candidates.
pub(crate) fn reference_keys(
    references: &[MailReference],
    candidates: &[MailReference],
) -> Vec<String> {
    let mut keys: Vec<String> = references
        .iter()
        .chain(candidates)
        .flat_map(MailReference::keys)
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// The purpose that has a received mail: from its records first, then an e-invoice, then the
/// type the model found, then its mailbox.
pub(crate) fn work_purpose(
    references: &[MailReference],
    e_invoice: bool,
    mailbox: &[Purpose],
    analysed: Option<crate::mail_analysis::MailType>,
) -> Purpose {
    references
        .iter()
        .filter(|reference| reference.kind != "partner")
        .find_map(|reference| mail_match::purpose_of_kind(&reference.kind))
        .or(e_invoice.then_some(Purpose::InvoicesIn))
        .or_else(|| analysed.and_then(|kind| kind.purpose(references)))
        .unwrap_or_else(|| mail_match::purpose_of_mailbox(mailbox))
}

async fn insert_inbound(app: &App, mailbox: &Mailbox, mail: Received) -> Result<(), &'static str> {
    let now = DateTime::now();
    let headers = mail.headers;
    let scope = (mailbox.tenant_id, mailbox.organization_id);
    let e_invoice = mail
        .attachments
        .iter()
        .any(|attachment| attachment.kind.as_deref() == Some("e_invoice"));
    let matched = app
        .mail
        .match_inbound(scope, &headers)
        .await
        .map_err(|_| STORAGE_DOWN)?;
    let mut all = headers.to.clone();
    all.push(headers.from.clone());
    all.retain(|address| !address.is_empty());
    all.sort();
    all.dedup();
    let work = Work {
        state: WorkState::New,
        priority: mail_match::priority(&headers.subject, headers.bulk),
        purpose: work_purpose(&matched.references, e_invoice, &mailbox.purposes, None),
    };
    let analysis = crate::mail_analysis::at_intake(
        &crate::mail_analysis::Facts {
            subject: &headers.subject,
            text: &headers.text,
            file_names: mail
                .attachments
                .iter()
                .map(|attachment| attachment.file_name.as_str())
                .collect(),
            references: &matched.references,
            e_invoice,
            bulk: headers.bulk,
            has_pdf: mail
                .attachments
                .iter()
                .any(|attachment| attachment.kind.as_deref() == Some("pdf")),
            purposes: &mailbox.purposes,
        },
        work.priority,
        mail.state == SKIPPED,
        app.mail.analyzer.is_some(),
    );
    let (search, search_terms) = if mail.state == SKIPPED {
        (Vec::new(), Vec::new())
    } else {
        crate::mail_search::index(&headers.subject, &headers.text, mail.sections)
    };
    let mut history = vec![HistoryEntry::system(
        "received",
        Some(format!("mailbox {}", mailbox.id)),
    )];
    if !matched.references.is_empty() {
        let sources: Vec<String> = matched
            .references
            .iter()
            .map(|reference| {
                format!(
                    "{} {} by {}",
                    reference.kind,
                    reference.number.clone().unwrap_or_else(|| {
                        reference.id.map(|id| id.to_string()).unwrap_or_default()
                    }),
                    serde_json::to_value(reference.source)
                        .ok()
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .unwrap_or_default()
                )
            })
            .collect();
        history.push(HistoryEntry::system("matched", Some(sources.join("; "))));
    }
    if !matched.sender_known {
        history.push(HistoryEntry::system("unknown_sender", None));
    }
    let record = MailRecord {
        id: Uuid::new_v4().to_string(),
        tenant_id: mailbox.tenant_id.to_string(),
        organization_id: mailbox.organization_id.to_string(),
        direction: INBOUND.into(),
        message_id: headers.message_id,
        state: mail.state.into(),
        from: headers.from,
        to: headers.to,
        addresses: all,
        subject: headers.subject,
        attachments: mail.attachments.clone(),
        about: None,
        about_key: None,
        command_id: None,
        declaration: None,
        actor_id: None,
        storage_key: mail.storage_key,
        size_bytes: mail.size_bytes as i64,
        sha256: mail.sha256,
        attempts: 0,
        error: None,
        reason: mail.reason,
        created_at: now,
        updated_at: now,
        sent_at: None,
        mailbox_id: Some(mailbox.id.clone()),
        purposes: mailbox.purposes.clone(),
        in_reply_to: headers.in_reply_to,
        thread_ids: headers.thread_ids,
        reply_to_mail: None,
        reference_keys: reference_keys(&matched.references, &matched.candidates),
        references: matched.references,
        candidates: matched.candidates,
        sender_known: Some(matched.sender_known),
        work: Some(work),
        history,
        trash: None,
        handoffs: crate::mail_work::handoffs_for(&mail.attachments, &mailbox.purposes),
        events: Vec::new(),
        analysis: Some(analysis),
        search,
        search_terms,
    };
    let mut record = record;
    record.events = crate::mail_work::intake_events(&record);
    match app.mail.messages.insert_one(&record).await {
        Ok(_) => Ok(()),
        Err(error) if is_duplicate(&error) => Ok(()),
        Err(_) => Err(STORAGE_DOWN),
    }
}

/// A mail over the size limit: listed with its header fields and the reason, nothing stored.
async fn store_skipped(
    app: &App,
    mailbox: &Mailbox,
    header: &[u8],
    size: u32,
) -> Result<(), &'static str> {
    let headers = read_headers(header);
    if known(
        app,
        mailbox.tenant_id,
        mailbox.organization_id,
        &headers.message_id,
    )
    .await?
    {
        return Ok(());
    }
    let limit = app.config.max_bytes.div_ceil(1024 * 1024);
    insert_inbound(
        app,
        mailbox,
        Received {
            headers,
            state: SKIPPED,
            attachments: Vec::new(),
            storage_key: String::new(),
            size_bytes: size as usize,
            sha256: String::new(),
            reason: Some(format!(
                "The mail is larger than the {limit} MB limit and was not taken; it stays in the mailbox"
            )),
            sections: Vec::new(),
        },
    )
    .await
}

async fn store_inbound(app: &App, mailbox: &Mailbox, bytes: Vec<u8>) -> Result<(), &'static str> {
    let (tenant, organization) = (mailbox.tenant_id, mailbox.organization_id);
    let (headers, items) = {
        let bytes = bytes.clone();
        tokio::task::spawn_blocking(move || read_message(&bytes))
            .await
            .map_err(|_| STORAGE_DOWN)?
    };
    if known(app, tenant, organization, &headers.message_id).await? {
        return Ok(());
    }
    let mut attachments = Vec::with_capacity(items.len());
    let mut sections = Vec::new();
    for item in items {
        attachments.push(match item.verdict {
            Ok((kind, data)) => {
                put_object(app, tenant, organization, kind.media_type(), &data)
                    .await
                    .map_err(|_| STORAGE_DOWN)?;
                if let Some(text) = crate::mail_search::attachment_text(kind, &data).await {
                    sections.push(crate::mail_search::Section {
                        file_name: Some(item.file_name.clone()),
                        text,
                    });
                }
                Attachment {
                    status: Some(ACCEPTED.into()),
                    kind: Some(kind.name().into()),
                    sha256: Some(content::sha256_hex(&data)),
                    ..Attachment::sent(item.file_name, kind.media_type().into(), data.len() as i64)
                }
            }
            Err(reason) => Attachment {
                status: Some(SKIPPED.into()),
                reason: Some(reason.into()),
                ..Attachment::sent(item.file_name, item.declared_type, item.size_bytes as i64)
            },
        });
    }
    let storage_key = put_object(app, tenant, organization, EML, &bytes)
        .await
        .map_err(|_| STORAGE_DOWN)?;
    insert_inbound(
        app,
        mailbox,
        Received {
            headers,
            state: RECEIVED,
            attachments,
            storage_key,
            size_bytes: bytes.len(),
            sha256: content::sha256_hex(&bytes),
            reason: None,
            sections,
        },
    )
    .await
}

// --- reading -----------------------------------------------------------------

/// A sender address tied to a partner, so a search for the address or its domain finds them.
#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct LearnedSender {
    pub(crate) address: String,
    pub(crate) domain: String,
    pub(crate) partner_id: Uuid,
    /// When the address was last tied to the partner.
    pub(crate) learned_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendersQuery {
    /// Up to 50 partner IDs separated by commas.
    partner_id: Option<String>,
    /// Part of an address or a domain, at least 2 characters.
    q: Option<String>,
    limit: Option<i64>,
}

/// The learned sender addresses of partners, or the partners a typed address or domain belongs to.
pub(crate) async fn senders(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Query(query): Query<SendersQuery>,
) -> Reply {
    let mut partners = Vec::new();
    for id in query
        .partner_id
        .as_deref()
        .into_iter()
        .flat_map(|ids| ids.split(','))
    {
        partners.push(
            Uuid::try_parse(id.trim()).map_err(|_| invalid("partner_id must name partner IDs"))?,
        );
    }
    if partners.len() > 50 {
        return Err(invalid("partner_id names at most 50 partners"));
    }
    let text = query.q.as_deref().map(str::trim);
    if text.is_some_and(|text| {
        !(2..=254).contains(&text.chars().count()) || text.chars().any(char::is_control)
    }) {
        return Err(invalid("q must be 2 to 254 characters"));
    }
    if partners.is_empty() && text.is_none() {
        return Err(invalid("Name partner_id or q"));
    }
    let limit = query.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err(invalid("limit must be 1 to 100"));
    }
    let items = app
        .mail
        .learned_senders((scope.tenant, scope.organization), &partners, text, limit)
        .await
        .map_err(db_error)?;
    Ok(json(StatusCode::OK, &serde_json::json!({ "items": items })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListQuery {
    direction: Option<String>,
    address: Option<String>,
    about: Option<String>,
    /// Mail in both directions about one record, as kind:id; up to five records separated by
    /// commas for the conversation of a record and the records it came from.
    reference: Option<String>,
    /// Mail naming one of our record numbers, e.g. PO-00000007; with `reference`, either.
    number: Option<String>,
    /// Received mail whose analysis found this customer order number.
    customer_order: Option<String>,
    /// Also mail deleted in Not Another Business System, for the administrator's full list.
    include_deleted: Option<bool>,
    before: Option<String>,
    limit: Option<i64>,
}

#[derive(Serialize)]
struct Page {
    items: Vec<MailView>,
}

/// How many records one conversation read may name: an order and the quotation it came from,
/// with room for a few more.
const MAX_REFERENCES: usize = 5;

pub(crate) async fn list(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Query(query): Query<ListQuery>,
) -> Reply {
    let mut filter = scoped(scope.tenant, scope.organization);
    match query.direction.as_deref() {
        None => {}
        Some(direction @ (INBOUND | OUTBOUND)) => {
            filter.insert("direction", direction);
        }
        Some(_) => return Err(invalid("direction must be inbound or outbound")),
    }
    if let Some(address) = query.address.as_deref() {
        if Address::from_str(address).is_err() {
            return Err(invalid("address must be a mail address"));
        }
        filter.insert("addresses", address.to_lowercase());
    }
    if let Some(about) = query.about.as_deref() {
        let (kind, id) = about
            .split_once(':')
            .ok_or_else(|| invalid("about must be kind:id"))?;
        let entity = Entity {
            kind: kind.to_owned(),
            id: Uuid::try_parse(id).map_err(|_| invalid("about must be kind:id"))?,
        };
        entity.validate().map_err(invalid)?;
        filter.insert("about_key", entity.key());
    }
    let mut keys = Vec::new();
    if let Some(references) = query.reference.as_deref() {
        let references: Vec<&str> = references.split(',').collect();
        if references.len() > MAX_REFERENCES {
            return Err(invalid("reference names at most five records"));
        }
        for reference in references {
            keys.push(entity_key(reference)?);
        }
    }
    if let Some(number) = query.number.as_deref() {
        let number = number.trim().to_ascii_uppercase();
        let found = mail_match::numbers(&number);
        let [(kind, found)] = found.as_slice() else {
            return Err(invalid(
                "number must be one of our record numbers such as PO-00000007",
            ));
        };
        if *found != number {
            return Err(invalid(
                "number must be one of our record numbers such as PO-00000007",
            ));
        }
        keys.push(mail_match::number_key(kind, found));
    }
    if !keys.is_empty() {
        filter.insert("reference_keys", doc! { "$in": keys });
    }
    if let Some(number) = query.customer_order.as_deref() {
        let number = number.trim().to_ascii_uppercase();
        if !(3..=40).contains(&number.len())
            || !number
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-/._".contains(&byte))
        {
            return Err(invalid("customer_order must be an order number"));
        }
        filter.insert("analysis.customer_order_number", number);
    }
    if let Some(before) = query.before.as_deref() {
        let before = DateTime::parse_rfc3339_str(before)
            .map_err(|_| invalid("before must be an RFC 3339 time"))?;
        filter.insert("created_at", doc! { "$lt": before });
    }
    if !query.include_deleted.unwrap_or(false) {
        filter.insert("work.state", doc! { "$ne": "deleted" });
    }
    let limit = query.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err(invalid("limit must be between 1 and 100"));
    }
    let items: Vec<MailRecord> = app
        .mail
        .messages
        .find(filter)
        .projection(crate::mail_search::without_search())
        .sort(doc! { "created_at": -1, "_id": -1 })
        .limit(limit)
        .max_time(Duration::from_secs(5))
        .await
        .map_err(db_error)?
        .try_collect()
        .await
        .map_err(db_error)?;
    Ok(json(
        StatusCode::OK,
        &Page {
            items: items.iter().map(MailView::from).collect(),
        },
    ))
}

/// A `kind:id` query value as its index key.
fn entity_key(value: &str) -> Reply<String> {
    let (kind, id) = value
        .split_once(':')
        .ok_or_else(|| invalid("reference must be kind:id"))?;
    let entity = Entity {
        kind: kind.to_owned(),
        id: Uuid::try_parse(id).map_err(|_| invalid("reference must be kind:id"))?,
    };
    entity.validate().map_err(invalid)?;
    Ok(entity.key())
}

pub(crate) async fn record(app: &App, scope: Scope, id: &str) -> Reply<MailRecord> {
    let id = Uuid::try_parse(id).map_err(|_| not_found())?.to_string();
    let mut filter = scoped(scope.tenant, scope.organization);
    filter.insert("_id", id);
    app.mail
        .messages
        .find_one(filter)
        .projection(crate::mail_search::without_search())
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)
}

pub(crate) async fn stored_bytes(app: &App, record: &MailRecord) -> Reply<Vec<u8>> {
    let unavailable = || {
        fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Document storage is unavailable",
        )
    };
    let bytes = app
        .storage
        .get(&record.storage_key)
        .await
        .map_err(|_| unavailable())?;
    if content::sha256_hex(&bytes) != record.sha256 {
        tracing::error!("A stored mail failed its integrity check");
        return Err(unavailable());
    }
    Ok(bytes)
}

/// One message with its plain text; an HTML body is reduced to text without scripts, styles,
/// images or links being loaded. The text is the sender's data, shown as is.
pub(crate) async fn get(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Reply {
    let record = record(&app, scope, &id).await?;
    if record.state == SKIPPED {
        return Ok(json(StatusCode::OK, &MailView::from(&record)));
    }
    let bytes = stored_bytes(&app, &record).await?;
    let text = tokio::task::spawn_blocking(move || {
        parser()
            .parse(&bytes)
            .and_then(|message| message.body_text(0).map(|text| text.into_owned()))
            .map(|text| {
                let mut end = text.len().min(MAX_SHOWN_TEXT);
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text[..end].to_owned()
            })
    })
    .await
    .map_err(|_| fail(StatusCode::SERVICE_UNAVAILABLE, "Mail reading is busy"))?;
    let mut view = MailView::from(&record);
    view.text = Some(text.unwrap_or_default());
    Ok(json(StatusCode::OK, &view))
}

/// The bytes of one accepted attachment of a received mail, by its position in `attachments`.
/// Always a download: never rendered inline, never sniffed by the browser.
pub(crate) async fn attachment_file(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path((id, index)): Path<(String, usize)>,
) -> Reply {
    let record = record(&app, scope, &id).await?;
    let item = record
        .attachments
        .get(index)
        .filter(|item| {
            record.direction == INBOUND
                && item.status.as_deref() == Some(ACCEPTED)
                && item.removed != Some(true)
        })
        .ok_or_else(not_found)?;
    let sha256 = item.sha256.as_deref().ok_or_else(not_found)?;
    let key = object_key(&record.tenant_id, &record.organization_id, sha256);
    let unavailable = || {
        fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Document storage is unavailable",
        )
    };
    let bytes = app.storage.get(&key).await.map_err(|_| unavailable())?;
    if content::sha256_hex(&bytes) != sha256 {
        tracing::error!("A stored mail attachment failed its integrity check");
        return Err(unavailable());
    }
    let mut response = (StatusCode::OK, axum::body::Body::from(bytes)).into_response();
    let map = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&item.media_type) {
        map.insert(header::CONTENT_TYPE, value);
    }
    map.insert(
        header::CONTENT_DISPOSITION,
        download_disposition(&item.file_name),
    );
    map.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    map.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    if let Ok(value) = HeaderValue::from_str(sha256) {
        map.insert("X-Document-Sha256", value);
    }
    Ok(no_store(response))
}

// --- outbound ----------------------------------------------------------------

/// A stored document version, or a printable file of a record its owner renders.
#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum AttachmentRef {
    Version {
        document_id: Uuid,
        version: i64,
    },
    Printable {
        kind: String,
        id: Uuid,
        /// `pdf` (default), `xml` (a sales-invoice's EN 16931 XML), `cancellation` and
        /// `cancellation-xml` (the document that cancels a sales-invoice), `credit` and
        /// `credit-xml` (a credit note over a part of it, with `credit_id`) or `delivery-note` (of
        /// a sales-order's shipment, with `shipment_id`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        print: Option<PrintKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shipment_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credit_id: Option<Uuid>,
    },
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum PrintKind {
    Pdf,
    Xml,
    Cancellation,
    CancellationXml,
    Credit,
    CreditXml,
    DeliveryNote,
}

/// Which file of the record is printed; the XML and the delivery note exist only for one kind.
fn print_of(
    kind: &str,
    print: Option<PrintKind>,
    shipment: Option<Uuid>,
    credit: Option<Uuid>,
) -> Result<Print, &'static str> {
    if let Some(credit) = credit {
        return match print {
            _ if kind != "sales-invoice" || credit.is_nil() || shipment.is_some() => {
                Err("A credit note needs a sales-invoice and the credit_id of its credit note")
            }
            Some(PrintKind::Credit) => Ok(Print::Credit(credit)),
            Some(PrintKind::CreditXml) => Ok(Print::CreditXml(credit)),
            _ => Err("credit_id is only used with print credit or credit-xml"),
        };
    }
    match (print.unwrap_or(PrintKind::Pdf), shipment) {
        (PrintKind::Pdf, None) => Ok(Print::Pdf),
        (PrintKind::Xml, None) if kind == "sales-invoice" => Ok(Print::InvoiceXml),
        (PrintKind::Cancellation, None) if kind == "sales-invoice" => Ok(Print::Cancellation),
        (PrintKind::CancellationXml, None) if kind == "sales-invoice" => Ok(Print::CancellationXml),
        (PrintKind::Xml | PrintKind::Cancellation | PrintKind::CancellationXml, None) => {
            Err("The XML and the cancellation are printable only for a sales-invoice")
        }
        (PrintKind::DeliveryNote, Some(shipment))
            if kind == "sales-order" && !shipment.is_nil() =>
        {
            Ok(Print::DeliveryNote(shipment))
        }
        (PrintKind::DeliveryNote, _) => {
            Err("A delivery note needs a sales-order and the shipment_id of its shipment")
        }
        (PrintKind::Credit | PrintKind::CreditXml, None) => {
            Err("A credit note needs a sales-invoice and the credit_id of its credit note")
        }
        (_, Some(_)) => Err("shipment_id is only used with print delivery-note"),
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendRequest {
    #[serde(skip_serializing)]
    command_id: String,
    to: Vec<String>,
    subject: String,
    text: String,
    #[serde(default)]
    attachments: Vec<AttachmentRef>,
    #[serde(default)]
    about: Option<Entity>,
    /// The received mail this answers: it goes out from the mailbox that mail came in on, with
    /// `In-Reply-To`/`References` and a "Re:" subject, and keeps that mail's records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply_to: Option<Uuid>,
    /// Picks the from-mailbox; without it the kind of `about` decides, else `general`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    purpose: Option<Purpose>,
    /// More records the mail is about, such as the partner it goes to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    references: Vec<RecordRef>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RecordRef {
    kind: String,
    id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    number: Option<String>,
}

impl RecordRef {
    fn validate(&self) -> Result<(), &'static str> {
        Entity {
            kind: self.kind.clone(),
            id: self.id,
        }
        .validate()?;
        if self.number.as_deref().is_some_and(|number| {
            !(1..=40).contains(&number.len())
                || !number
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
        }) {
            return Err("A record number is 1-40 uppercase letters, digits and hyphens");
        }
        Ok(())
    }
}

fn valid_command_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn validate(request: &SendRequest) -> Reply<Vec<Address>> {
    if !valid_command_id(&request.command_id) {
        return Err(invalid("command_id must be 1-64 letters, digits, - or _"));
    }
    if request.to.is_empty() || request.to.len() > MAX_RECIPIENTS {
        return Err(invalid("Send to 1-10 recipients"));
    }
    let to = request
        .to
        .iter()
        .map(|address| Address::from_str(address.trim()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid("Every recipient must be a mail address"))?;
    let subject = request.subject.trim();
    if subject.is_empty() || subject.chars().count() > 200 || subject.chars().any(char::is_control)
    {
        return Err(invalid("subject must be 1-200 characters on one line"));
    }
    if request.text.trim().is_empty() || request.text.chars().count() > MAX_TEXT_CHARS {
        return Err(invalid("text must be 1-20000 characters"));
    }
    if request.attachments.len() > MAX_ATTACHMENTS {
        return Err(invalid("Attach at most 5 documents"));
    }
    if let Some(about) = &request.about {
        about.validate().map_err(invalid)?;
    }
    if request.references.len() > 10 {
        return Err(invalid("Name at most 10 records"));
    }
    for reference in &request.references {
        reference.validate().map_err(invalid)?;
    }
    Ok(to)
}

pub(crate) fn rfc2822(now: DateTime) -> String {
    let seconds = now.timestamp_millis().div_euclid(1000);
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{}, {day:02} {} {year} {:02}:{:02}:{:02} +0000",
        WEEKDAYS[days.rem_euclid(7) as usize],
        MONTHS[(month - 1) as usize],
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// The received mail a reply answers, in this company.
async fn answered(app: &App, scope: Scope, id: Uuid) -> Reply<MailRecord> {
    let parent = record(app, scope, &id.to_string()).await?;
    if parent.direction != INBOUND {
        return Err(invalid("reply_to must be a received mail"));
    }
    Ok(parent)
}

/// The mailbox a mail goes out from: a reply from the mailbox its mail came in on, any other
/// mail from the mailbox with its purpose (falling back to `general`).
fn from_mailbox(
    company: &[Arc<Mailbox>],
    parent: Option<&MailRecord>,
    purpose: Option<Purpose>,
    stored: Option<&str>,
) -> Reply<Arc<Mailbox>> {
    let wanted = stored.or(parent.and_then(|parent| parent.mailbox_id.as_deref()));
    if let Some(id) = wanted {
        return company
            .iter()
            .find(|mailbox| mailbox.id == id && mailbox.enabled)
            .cloned()
            .ok_or_else(|| {
                conflict(
                    "The mailbox this conversation belongs to is not set up or is switched off",
                )
            });
    }
    mail::choose(company, purpose).ok_or_else(|| {
        conflict(if company.iter().any(|mailbox| mailbox.enabled) {
            "No enabled mailbox has this purpose or is the general one"
        } else {
            "Every mailbox of this company is switched off"
        })
    })
}

/// The records a sent mail is about: `about` with its number from the subject, the named
/// records, and the records of the mail it answers.
fn sent_references(
    request: &SendRequest,
    subject: &str,
    parent: Option<&MailRecord>,
) -> Vec<MailReference> {
    let numbers = mail_match::numbers(subject);
    let mut references = Vec::new();
    if let Some(about) = &request.about {
        let number = numbers
            .iter()
            .find(|(kind, _)| *kind == about.kind)
            .map(|(_, number)| number.clone());
        mail_match::add(
            &mut references,
            MailReference {
                kind: about.kind.clone(),
                id: Some(about.id),
                number,
                source: Source::Sent,
                confidence: Confidence::High,
            },
        );
    }
    for reference in &request.references {
        mail_match::add(
            &mut references,
            MailReference {
                kind: reference.kind.clone(),
                id: Some(reference.id),
                number: reference.number.clone(),
                source: Source::Sent,
                confidence: Confidence::High,
            },
        );
    }
    for reference in parent
        .into_iter()
        .flat_map(|parent| parent.references.iter())
    {
        mail_match::add(
            &mut references,
            MailReference {
                source: Source::Thread,
                confidence: Confidence::High,
                ..reference.clone()
            },
        );
    }
    references
}

pub(crate) async fn send(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let request: SendRequest = parse_json(&headers, &body)?;
    let to = validate(&request)?;
    let company = app.mail.company(scope).await?;
    let declaration = content::sha256_hex(
        serde_json::to_string(&request)
            .unwrap_or_default()
            .as_bytes(),
    );
    if let Some(existing) = by_command(&app, scope, &request.command_id).await? {
        let mailbox =
            from_mailbox(&company, None, None, existing.mailbox_id.as_deref()).or_else(|_| {
                mail::choose(&company, None)
                    .ok_or_else(|| conflict("Every mailbox of this company is switched off"))
            })?;
        return resume(&app, &mailbox, existing, &declaration, to).await;
    }
    let parent = match request.reply_to {
        Some(id) => Some(answered(&app, scope, id).await?),
        None => None,
    };
    let purpose = request.purpose.or_else(|| {
        request
            .about
            .as_ref()
            .and_then(|about| mail_match::purpose_of_kind(&about.kind))
    });
    let mailbox = from_mailbox(&company, parent.as_ref(), purpose, None)?;

    let mut parts = Vec::new();
    for reference in &request.attachments {
        parts.push(attachment(&app, &headers, scope, reference).await?);
    }
    if parts.iter().map(|(_, bytes)| bytes.len()).sum::<usize>() > app.config.max_bytes {
        return Err(fail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "The attachments exceed the configured size limit",
        ));
    }
    let subject = match &parent {
        Some(_) => mail_match::reply_subject(&request.subject),
        None => request.subject.trim().to_owned(),
    };
    let from = mailbox.smtp.from.clone();
    let domain = from
        .rsplit_once('@')
        .map_or("localhost", |(_, domain)| domain);
    let message_id = format!("<{}@{domain}>", Uuid::new_v4());
    let thread_ids: Vec<String> = match &parent {
        Some(parent) => {
            let mut ids = parent.thread_ids.clone();
            ids.push(parent.message_id.clone());
            mail_match::message_ids(ids.iter().map(String::as_str))
        }
        None => Vec::new(),
    };
    let bracketed: Vec<String> = thread_ids.iter().map(|id| format!("<{id}>")).collect();
    let in_reply_to = parent
        .as_ref()
        .map(|parent| format!("<{}>", parent.message_id));
    let now = DateTime::now();
    let recipients: Vec<String> = to.iter().map(ToString::to_string).collect();
    let attachments: Vec<Part<'_>> = parts
        .iter()
        .map(|(attachment, bytes)| Part {
            file_name: &attachment.file_name,
            media_type: &attachment.media_type,
            bytes,
        })
        .collect();
    let bytes = mail::compose(&mail::Outgoing {
        from: &from,
        to: &recipients,
        subject: &subject,
        text: &request.text,
        message_id: &message_id,
        in_reply_to: in_reply_to.as_deref(),
        references: &bracketed,
        date: &rfc2822(now),
        attachments: &attachments,
    });
    let storage_key = put_object(&app, scope.tenant, scope.organization, EML, &bytes)
        .await
        .map_err(|_| {
            fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "Document storage is unavailable; retry the same request",
            )
        })?;
    let mut addresses: Vec<String> = recipients.iter().map(|a| a.to_lowercase()).collect();
    addresses.push(from.to_lowercase());
    addresses.sort();
    addresses.dedup();
    let references = sent_references(&request, &subject, parent.as_ref());
    let record = MailRecord {
        id: Uuid::new_v4().to_string(),
        tenant_id: scope.tenant.to_string(),
        organization_id: scope.organization.to_string(),
        direction: OUTBOUND.into(),
        message_id: message_id.trim_matches(['<', '>']).to_owned(),
        state: SENDING.into(),
        from,
        to: recipients.clone(),
        addresses,
        subject,
        attachments: parts
            .into_iter()
            .map(|(attachment, _)| attachment)
            .collect(),
        about_key: request.about.as_ref().map(Entity::key),
        about: request.about.clone(),
        command_id: Some(request.command_id.clone()),
        declaration: Some(declaration.clone()),
        actor_id: Some(scope.actor.to_string()),
        storage_key,
        size_bytes: bytes.len() as i64,
        sha256: content::sha256_hex(&bytes),
        attempts: 1,
        error: None,
        reason: None,
        created_at: now,
        updated_at: now,
        sent_at: None,
        mailbox_id: Some(mailbox.id.clone()),
        purposes: mailbox.purposes.clone(),
        in_reply_to: parent.as_ref().map(|parent| parent.message_id.clone()),
        thread_ids,
        reply_to_mail: parent.as_ref().map(|parent| parent.id.clone()),
        reference_keys: reference_keys(&references, &[]),
        references,
        candidates: Vec::new(),
        sender_known: None,
        work: None,
        history: vec![HistoryEntry {
            at: now,
            actor_id: Some(scope.actor.to_string()),
            action: "sent".into(),
            detail: Some(format!("mailbox {}", mailbox.id)),
        }],
        trash: None,
        handoffs: Vec::new(),
        events: Vec::new(),
        analysis: None,
        search: Vec::new(),
        search_terms: Vec::new(),
    };
    match app.mail.messages.insert_one(&record).await {
        Ok(_) => {}
        Err(error) if is_duplicate(&error) => {
            let existing = by_command(&app, scope, &request.command_id)
                .await?
                .ok_or_else(|| conflict("The mail is being sent; retry the request later"))?;
            return resume(&app, &mailbox, existing, &declaration, to).await;
        }
        Err(error) => return Err(db_error(error)),
    }
    for reference in request
        .references
        .iter()
        .filter(|reference| reference.kind == "partner")
    {
        for recipient in &recipients {
            app.mail
                .learn_sender(
                    (scope.tenant, scope.organization),
                    recipient,
                    reference.id,
                    Some(&scope.actor.to_string()),
                )
                .await;
        }
    }
    let record = deliver(&app, &mailbox, record, to, &bytes).await?;
    Ok(json(StatusCode::CREATED, &MailView::from(&record)))
}

async fn attachment(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    reference: &AttachmentRef,
) -> Reply<(Attachment, Vec<u8>)> {
    match reference {
        AttachmentRef::Version {
            document_id,
            version,
        } => {
            let document_id = document_id.to_string();
            let document = app
                .store
                .document(scope, &document_id)
                .await
                .map_err(db_error)?
                .ok_or_else(not_found)?;
            readable(app, headers, scope, &document).await?;
            let version = app
                .store
                .version(scope, &document_id, *version)
                .await
                .map_err(db_error)?
                .ok_or_else(not_found)?;
            let bytes = verified_bytes(app, &version).await?;
            Ok((
                Attachment {
                    document_id: Some(version.document_id),
                    version: Some(version.version),
                    ..Attachment::sent(version.file_name, version.media_type, version.size_bytes)
                },
                bytes,
            ))
        }
        AttachmentRef::Printable {
            kind,
            id,
            print,
            shipment_id,
            credit_id,
        } => {
            let entity = Entity {
                kind: kind.clone(),
                id: *id,
            };
            entity.validate().map_err(invalid)?;
            let print = print_of(kind, *print, *shipment_id, *credit_id).map_err(invalid)?;
            if !app.owners.knows(kind) {
                return Err(invalid("No owner is configured for this record kind"));
            }
            match app
                .owners
                .printable(headers, scope, &entity, print, app.config.max_bytes)
                .await
            {
                Printable::File { file_name, bytes } => Ok((
                    Attachment::sent(file_name, print.media_type().into(), bytes.len() as i64),
                    bytes,
                )),
                Printable::Refused(verdict) => {
                    owner_result(verdict)?;
                    Err(unavailable())
                }
            }
        }
    }
}

async fn by_command(app: &App, scope: Scope, command_id: &str) -> Reply<Option<MailRecord>> {
    let mut filter = scoped(scope.tenant, scope.organization);
    filter.insert("command_id", command_id);
    app.mail
        .messages
        .find_one(filter)
        .projection(crate::mail_search::without_search())
        .await
        .map_err(db_error)
}

/// The same command again: a sent mail is returned as it is; only a failed one is sent again.
async fn resume(
    app: &App,
    mailbox: &Mailbox,
    existing: MailRecord,
    declaration: &str,
    to: Vec<Address>,
) -> Reply {
    if existing.declaration.as_deref() != Some(declaration) {
        return Err(conflict("The command_id was used with a different mail"));
    }
    let mut filter = doc! { "_id": &existing.id, "attempts": existing.attempts };
    match existing.state.as_str() {
        SENT => return Ok(json(StatusCode::OK, &MailView::from(&existing))),
        SENDING => {
            let age = DateTime::now().timestamp_millis() - existing.updated_at.timestamp_millis();
            if age < STALE_SEND.as_millis() as i64 {
                return Err(conflict("The mail is being sent; retry the request later"));
            }
            // We cannot know whether the server took it; a person decides about a retry.
            filter.insert("state", SENDING);
            let failed = app
                .mail
                .messages
                .find_one_and_update(
                    filter,
                    doc! { "$set": {
                        "state": FAILED,
                        "error": "The send was interrupted; the mail may have been delivered. Retry to send it again.",
                        "updated_at": DateTime::now(),
                    } },
                )
                .return_document(mongodb::options::ReturnDocument::After)
                .await
                .map_err(db_error)?
                .ok_or_else(|| conflict("The mail is being sent; retry the request later"))?;
            return Ok(json(StatusCode::OK, &MailView::from(&failed)));
        }
        _ => {}
    }
    filter.insert("state", FAILED);
    let claimed = app
        .mail
        .messages
        .find_one_and_update(
            filter,
            doc! {
                "$set": { "state": SENDING, "error": mongodb::bson::Bson::Null, "updated_at": DateTime::now() },
                "$inc": { "attempts": 1 },
            },
        )
        .return_document(mongodb::options::ReturnDocument::After)
        .await
        .map_err(db_error)?
        .ok_or_else(|| conflict("The mail is being sent; retry the request later"))?;
    let bytes = stored_bytes(app, &claimed).await?;
    let record = deliver(app, mailbox, claimed, to, &bytes).await?;
    Ok(json(StatusCode::OK, &MailView::from(&record)))
}

async fn deliver(
    app: &App,
    mailbox: &Mailbox,
    record: MailRecord,
    to: Vec<Address>,
    bytes: &[u8],
) -> Reply<MailRecord> {
    let outcome = match mailbox.sender() {
        Some(from) => mail::send(&mailbox.smtp, from, to, bytes).await,
        None => Err(MailError::Refused),
    };
    let now = DateTime::now();
    let update = match outcome {
        Ok(()) => doc! { "$set": { "state": SENT, "sent_at": now, "updated_at": now } },
        Err(error) => {
            tracing::warn!(reason = error.text(), "Sending a mail failed");
            doc! { "$set": { "state": FAILED, "error": error.text(), "updated_at": now } }
        }
    };
    app.mail
        .messages
        .find_one_and_update(
            doc! { "_id": &record.id, "state": SENDING, "attempts": record.attempts },
            update,
        )
        .return_document(mongodb::options::ReturnDocument::After)
        .await
        .map_err(db_error)?
        .ok_or_else(|| -> Fail { conflict("The mail changed while it was sent") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_domain_is_matched_literally() {
        assert_eq!(regex_escape("example.com"), "example\\.com");
        assert_eq!(regex_escape("a-b.de"), "a\\-b\\.de");
    }

    #[tokio::test]
    async fn an_older_stored_mail_gets_its_search_words_from_the_message() {
        let eml = b"From: buyer@customer.example\r\nTo: sales@company.example\r\n\
Subject: Anfrage SIM-663AD5F5\r\nMessage-ID: <a@customer.example>\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n2 St\xc3\xbcck | SPR-2003 | Zahnriemen\r\n";
        let (sections, terms) = search_of(eml.to_vec()).await;
        assert_eq!(sections.len(), 1);
        assert!(terms.contains(&"sim-663ad5f5".to_owned()), "{terms:?}");
        assert!(terms.contains(&"spr-2003".to_owned()), "{terms:?}");
    }

    #[test]
    fn prints_the_invoice_xml_and_a_delivery_note_only_for_their_kinds() {
        let parse = |value: serde_json::Value| serde_json::from_value::<AttachmentRef>(value);
        let shipment = Uuid::new_v4();
        let id = Uuid::new_v4();
        let print = |value| match parse(value).expect("reference") {
            AttachmentRef::Printable {
                kind,
                print,
                shipment_id,
                credit_id,
                ..
            } => print_of(&kind, print, shipment_id, credit_id),
            AttachmentRef::Version { .. } => Err("version"),
        };
        assert_eq!(
            print(serde_json::json!({"kind": "sales-invoice", "id": id})),
            Ok(Print::Pdf)
        );
        assert_eq!(
            print(serde_json::json!({"kind": "sales-invoice", "id": id, "print": "xml"})),
            Ok(Print::InvoiceXml)
        );
        assert_eq!(
            print(serde_json::json!({"kind": "sales-invoice", "id": id, "print": "cancellation"})),
            Ok(Print::Cancellation)
        );
        let credit = |kind: &str, what: &str| {
            print(serde_json::json!({"kind": kind, "id": id, "print": what,
                "credit_id": shipment}))
        };
        assert_eq!(
            credit("sales-invoice", "credit"),
            Ok(Print::Credit(shipment))
        );
        assert_eq!(
            credit("sales-invoice", "credit-xml"),
            Ok(Print::CreditXml(shipment))
        );
        assert!(credit("sales-order", "credit").is_err());
        assert!(credit("sales-invoice", "pdf").is_err());
        assert!(
            print(serde_json::json!({"kind": "sales-invoice", "id": id, "print": "credit"}))
                .is_err()
        );
        assert!(
            print(serde_json::json!({"kind": "sales-order", "id": id, "print": "cancellation"}))
                .is_err()
        );
        assert_eq!(
            print(serde_json::json!({"kind": "sales-order", "id": id,
                "print": "delivery-note", "shipment_id": shipment})),
            Ok(Print::DeliveryNote(shipment))
        );
        assert!(
            print(serde_json::json!({"kind": "sales-order", "id": id, "print": "xml"})).is_err()
        );
        assert!(
            print(serde_json::json!({"kind": "sales-order", "id": id, "print": "delivery-note"}))
                .is_err()
        );
        assert!(
            print(serde_json::json!({"kind": "sales-order", "id": id, "shipment_id": shipment}))
                .is_err()
        );
        assert!(
            parse(serde_json::json!({"kind": "sales-invoice", "id": id, "print": "html"})).is_err()
        );
        assert!(parse(serde_json::json!({"kind": "sales-invoice", "id": id, "extra": 1})).is_err());
    }

    #[test]
    fn formats_the_date_header() {
        let date = DateTime::parse_rfc3339_str("2026-12-15T09:05:07Z").expect("time");
        assert_eq!(rfc2822(date), "Tue, 15 Dec 2026 09:05:07 +0000");
        let leap = DateTime::parse_rfc3339_str("2024-02-29T23:59:59Z").expect("time");
        assert_eq!(rfc2822(leap), "Thu, 29 Feb 2024 23:59:59 +0000");
    }

    #[test]
    fn reads_headers_and_falls_back_to_a_checksum_id() {
        let mail = b"From: Lieferant <Info@Supplier.example>\r\nTo: buyer@example.test\r\n\
            Subject: Auftragsbest\xc3\xa4tigung 4711\r\nMessage-ID: <c-4711@supplier.example>\r\n\r\nDanke.\r\n";
        let headers = read_headers(mail);
        assert_eq!(headers.message_id, "c-4711@supplier.example");
        assert_eq!(headers.from, "info@supplier.example");
        assert_eq!(headers.to, ["buyer@example.test"]);
        assert_eq!(headers.subject, "Auftragsbestätigung 4711");
        let bare = read_headers(b"Subject: x\r\n\r\nno id\r\n");
        assert!(bare.message_id.starts_with("sha256:"));
    }
}
