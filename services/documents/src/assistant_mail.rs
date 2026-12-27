//! The assistant's own mailbox: a separate account with the purpose `assistant`.
//!
//! An administrator adds it like any other mailbox (credentials only there, sealed like the
//! others) and keeps a list of sender addresses, each tied to one person. A mail from a listed
//! address becomes a request of exactly that person: it waits for them, they open it signed in
//! with their own account and the assistant prepares proposals with their own rights; nothing
//! changes before they confirm. The mail itself never authorizes anything.
//!
//! A mail is only taken when the receiving server's `Authentication-Results` say SPF or DKIM
//! passed and neither failed. The answer goes to the listed address only; `Reply-To` is
//! ignored. Unknown senders are ignored, failed checks rejected; both are kept in the log
//! without a reply. Of a listed sender's mail the text is kept, and each accepted attachment
//! becomes a document in that person's inbox, so a record made from it keeps the real file.
//! Of any other mail nothing but the log line is kept.
use crate::{
    http::{App, Reply, db_error, invalid, json, not_found, parse_json, require},
    mail::{self, Mailbox},
    mail_intake,
    mail_work::{BACKGROUND_BATCH, TrashMove},
    model::rfc3339,
};
use axum::{
    Extension,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use futures_util::TryStreamExt;
use lettre::Address;
use mongodb::{
    Collection, Database, IndexModel,
    bson::{Bson, DateTime, Document, doc, to_bson},
    options::IndexOptions,
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use uuid::Uuid;

const MAX_SENDERS: usize = 50;
const MAX_TEXT: usize = 16 * 1024;
const MAX_ATTACHMENT_TEXT: usize = 64 * 1024;
const CONFIGURE: &str = "documents.mail.configure";
/// Where the answer links to: the address people open the workspace at.
const PUBLIC_URL: &str = "NABS_DOCUMENTS_PUBLIC_URL";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sender {
    /// The mail address, compared without regard to case.
    address: String,
    /// The person whose requests mails from this address are.
    user_id: Uuid,
    /// The person's name as Administration showed it, for the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct SenderList {
    #[serde(rename = "_id")]
    id: String,
    senders: Vec<Sender>,
    updated_at: DateTime,
    updated_by: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RequestState {
    /// From a listed address with a passed check: waits for its person.
    Accepted,
    /// From an address that is not on the list.
    Ignored,
    /// From a listed address, but the sender check failed or the mail was not usable.
    Rejected,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AttachmentText {
    file_name: String,
    media_type: String,
    /// Extracted text; null for a file without text (an image) or one the intake refused.
    text: Option<String>,
    /// The document in the sender's inbox that keeps the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    document_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Request {
    #[serde(rename = "_id")]
    id: String,
    tenant_id: String,
    organization_id: String,
    mailbox_id: String,
    message_id: String,
    from: String,
    subject: String,
    state: RequestState,
    reason: Option<String>,
    user_id: Option<String>,
    user_name: Option<String>,
    /// Whether the answer to the sender went out; null when none is sent.
    reply: Option<String>,
    text: String,
    attachments: Vec<AttachmentText>,
    received_at: DateTime,
    /// When its person marked it done.
    #[serde(default)]
    done_at: Option<DateTime>,
    /// Set once deleted: only the Message-ID stays, so the mail is not taken a second time.
    #[serde(default)]
    trash: Option<TrashMove>,
}

fn senders(database: &Database) -> Collection<SenderList> {
    database.collection("assistant_mail_senders")
}

fn requests(database: &Database) -> Collection<Request> {
    database.collection("assistant_mail_requests")
}

pub(crate) async fn prepare(database: &Database) -> mongodb::error::Result<()> {
    requests(database)
        .create_indexes([
            IndexModel::builder()
                .keys(doc! { "tenant_id": 1, "organization_id": 1, "message_id": 1 })
                .options(
                    IndexOptions::builder()
                        .unique(true)
                        .name("assistant_mail_message_v1".to_owned())
                        .build(),
                )
                .build(),
            IndexModel::builder()
                .keys(doc! { "tenant_id": 1, "organization_id": 1, "received_at": -1 })
                .options(
                    IndexOptions::builder()
                        .name("assistant_mail_received_v1".to_owned())
                        .build(),
                )
                .build(),
        ])
        .await
        .map(drop)
}

fn list_id(tenant: Uuid, organization: Uuid) -> String {
    format!("{tenant}:{organization}")
}

fn normalized(address: &str) -> Option<String> {
    let address = address.trim().to_ascii_lowercase();
    (address.len() <= 254 && Address::from_str(&address).is_ok()).then_some(address)
}

/// What the receiving server found about the sender. The topmost header is the one the
/// receiving server added itself; a sender's own copies sit below it.
pub(crate) fn authenticated(header: Option<&str>) -> Result<(), &'static str> {
    let Some(header) = header else {
        return Err("the receiving server recorded no sender check (Authentication-Results)");
    };
    let mut passed = false;
    for part in header.to_ascii_lowercase().split(';') {
        let part = part.trim();
        for method in ["spf=", "dkim=", "dmarc="] {
            let Some(result) = part.strip_prefix(method) else {
                continue;
            };
            let result = result.split_whitespace().next().unwrap_or_default();
            match result {
                "pass" if method != "dmarc=" => passed = true,
                "fail" | "softfail" | "permerror" => {
                    return Err("the sender check failed (SPF, DKIM or DMARC)");
                }
                _ => {}
            }
        }
    }
    if passed {
        Ok(())
    } else {
        Err("neither SPF nor DKIM passed for the sender")
    }
}

fn clip(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// The header fields, the body and the attachments' text of one mail.
struct Read {
    message_id: String,
    from: String,
    subject: String,
    results: Option<String>,
    automatic: bool,
    text: String,
    items: Vec<mail_intake::Item>,
}

fn read(bytes: &[u8]) -> Option<Read> {
    let message = crate::mail_api::parser().parse(bytes)?;
    let header = |name: &str| {
        message
            .headers()
            .iter()
            .find(|header| header.name().as_str().eq_ignore_ascii_case(name))
            .and_then(|header| header.value().as_text().map(str::to_owned))
    };
    let from = message
        .from()
        .and_then(|from| from.first())
        .and_then(|from| from.address())
        .unwrap_or_default()
        .to_owned();
    let automatic = header("Auto-Submitted")
        .is_some_and(|value| !value.trim().eq_ignore_ascii_case("no"))
        || message.list_unsubscribe().is_some();
    Some(Read {
        message_id: message
            .message_id()
            .filter(|id| (1..=250).contains(&id.len()) && !id.chars().any(char::is_control))
            .map_or_else(
                || format!("sha256:{}", crate::content::sha256_hex(bytes)),
                str::to_owned,
            ),
        from,
        subject: clip(message.subject().unwrap_or_default(), 300),
        results: header("Authentication-Results"),
        automatic,
        text: message
            .body_text(0)
            .map(|text| clip(&text, MAX_TEXT))
            .unwrap_or_default(),
        items: mail_intake::items(&message),
    })
}

async fn listed(app: &App, mailbox: &Mailbox, from: &str) -> Option<Sender> {
    let address = normalized(from)?;
    let list = senders(&app.store.database)
        .find_one(doc! { "_id": list_id(mailbox.tenant_id, mailbox.organization_id) })
        .await
        .ok()??;
    list.senders
        .into_iter()
        .find(|sender| sender.address == address)
}

/// Take one mail of the assistant mailbox. Errors are storage failures: the mail stays unseen
/// and is read again.
pub(crate) async fn take(app: &App, mailbox: &Mailbox, bytes: Vec<u8>) -> Result<(), &'static str> {
    const DOWN: &str = "The Documents store is unavailable";
    let parsed = {
        let bytes = bytes.clone();
        tokio::task::spawn_blocking(move || read(&bytes))
            .await
            .map_err(|_| DOWN)?
    };
    let Some(parsed) = parsed else {
        tracing::info!("An assistant mail could not be read and was left out");
        return Ok(());
    };
    let collection = requests(&app.store.database);
    let scope = doc! {
        "tenant_id": mailbox.tenant_id.to_string(),
        "organization_id": mailbox.organization_id.to_string(),
    };
    let mut known = scope.clone();
    known.insert("message_id", &parsed.message_id);
    if collection
        .find_one(known)
        .await
        .map_err(|_| DOWN)?
        .is_some()
    {
        return Ok(());
    }
    let sender = listed(app, mailbox, &parsed.from).await;
    let (state, reason) = match &sender {
        None => (
            RequestState::Ignored,
            Some("the sender is not on the assistant's list".to_owned()),
        ),
        Some(_) if parsed.automatic => (
            RequestState::Rejected,
            Some("automatic mail (auto reply or mailing list) is not taken".to_owned()),
        ),
        Some(_) => match authenticated(parsed.results.as_deref()) {
            Ok(()) => (RequestState::Accepted, None),
            Err(reason) => (RequestState::Rejected, Some(reason.to_owned())),
        },
    };
    let mut attachments = Vec::new();
    if let Some(sender) = sender.as_ref().filter(|_| state == RequestState::Accepted) {
        for (index, item) in parsed.items.into_iter().enumerate() {
            let (media_type, text, document_id) = match item.verdict {
                Ok((kind, data)) => {
                    let document_id = file(
                        app,
                        mailbox,
                        sender,
                        &parsed.message_id,
                        index,
                        &item.file_name,
                        kind.media_type(),
                        &data,
                    )
                    .await?;
                    (
                        kind.media_type().to_owned(),
                        crate::mail_search::attachment_text(kind, &data)
                            .await
                            .map(|text| clip(&text, MAX_ATTACHMENT_TEXT)),
                        document_id,
                    )
                }
                Err(_) => (item.declared_type, None, None),
            };
            attachments.push(AttachmentText {
                file_name: item.file_name,
                media_type,
                text,
                document_id,
            });
        }
    }
    let accepted = state == RequestState::Accepted;
    let request = Request {
        id: Uuid::new_v4().to_string(),
        tenant_id: mailbox.tenant_id.to_string(),
        organization_id: mailbox.organization_id.to_string(),
        mailbox_id: mailbox.id.clone(),
        message_id: parsed.message_id.clone(),
        from: parsed.from.to_ascii_lowercase(),
        subject: parsed.subject,
        state,
        reason,
        user_id: sender.as_ref().map(|sender| sender.user_id.to_string()),
        user_name: sender.as_ref().and_then(|sender| sender.name.clone()),
        reply: None,
        // Only a listed sender's words are kept; the rest is the subject in the log.
        text: if accepted { parsed.text } else { String::new() },
        attachments,
        received_at: DateTime::now(),
        done_at: None,
        trash: None,
    };
    match collection.insert_one(&request).await {
        Ok(_) => {}
        Err(error) if crate::store::is_duplicate(&error) => return Ok(()),
        Err(_) => return Err(DOWN),
    }
    tracing::info!(state = ?request.state, "Assistant mail logged");
    if let Some(sender) = sender.filter(|_| accepted) {
        let sent = answer(mailbox, &sender, &request, &parsed.message_id).await;
        let mut filter = scope;
        filter.insert("_id", &request.id);
        if collection
            .update_one(
                filter,
                doc! { "$set": { "reply": if sent { "sent" } else { "failed" } } },
            )
            .await
            .is_err()
        {
            tracing::warn!("The answer to an assistant mail could not be logged");
        }
    }
    Ok(())
}

/// One accepted attachment as a document in the sender's inbox, owned by the person the
/// address is tied to. Its id comes from the mail and the attachment's place in it, so a mail
/// read again after a failure finds the same document. `None` for a type Documents does not
/// keep (an e-invoice XML); its text stays with the request.
#[allow(clippy::too_many_arguments)]
async fn file(
    app: &App,
    mailbox: &Mailbox,
    sender: &Sender,
    message_id: &str,
    index: usize,
    file_name: &str,
    media_type: &str,
    bytes: &[u8],
) -> Result<Option<String>, &'static str> {
    use crate::model::{
        AuditRecord, CurrentVersion, DocumentRecord, VersionRecord, search_terms, title,
    };
    const DOWN: &str = "The Documents store is unavailable";
    if !crate::content::MEDIA_TYPES.contains(&media_type) || bytes.is_empty() {
        return Ok(None);
    }
    let name =
        crate::model::file_name(file_name).unwrap_or_else(|_| format!("attachment-{}", index + 1));
    let title = title(&name).unwrap_or_else(|_| format!("attachment-{}", index + 1));
    let seed = <sha2::Sha256 as sha2::Digest>::digest(
        format!(
            "{}:{}:{message_id}:{index}",
            mailbox.tenant_id, mailbox.organization_id
        )
        .as_bytes(),
    );
    let mut random = [0u8; 16];
    random.copy_from_slice(&seed[..16]);
    let document_id = uuid::Builder::from_random_bytes(random)
        .into_uuid()
        .to_string();
    let key = format!(
        "{}/{}/inbox/{document_id}",
        mailbox.tenant_id, mailbox.organization_id
    );
    match app.storage.put_new(&key, media_type, bytes.to_vec()).await {
        Ok(()) | Err(crate::storage::StorageError::Exists) => {}
        Err(_) => return Err(DOWN),
    }
    let scope = Scope {
        tenant: mailbox.tenant_id,
        organization: mailbox.organization_id,
        actor: sender.user_id,
    };
    let now = DateTime::now();
    let actor = sender.user_id.to_string();
    let version = VersionRecord {
        id: format!("{document_id}:1"),
        tenant_id: mailbox.tenant_id.to_string(),
        organization_id: mailbox.organization_id.to_string(),
        document_id: document_id.clone(),
        version: 1,
        file_name: name.clone(),
        media_type: media_type.to_owned(),
        size_bytes: bytes.len() as i64,
        sha256: crate::content::sha256_hex(bytes),
        storage_key: key,
        upload_id: String::new(),
        released_at: now,
        released_by: actor.clone(),
        released_by_name: sender.name.clone(),
    };
    let document = DocumentRecord {
        id: document_id.clone(),
        tenant_id: mailbox.tenant_id.to_string(),
        organization_id: mailbox.organization_id.to_string(),
        title_key: title.to_lowercase(),
        search_terms: search_terms(&title, &name),
        title,
        description: None,
        category: None,
        revision: 1,
        current_version: 1,
        current: CurrentVersion {
            file_name: name,
            media_type: media_type.to_owned(),
            size_bytes: version.size_bytes,
            released_at: Some(now),
            released_by: Some(actor.clone()),
            released_by_name: sender.name.clone(),
        },
        links: Vec::new(),
        link_keys: Vec::new(),
        created_at: now,
        created_by: actor.clone(),
        updated_at: now,
        updated_by: actor,
        received_from: Some(sender.address.clone()),
    };
    let entry = AuditRecord::new(
        scope,
        &document_id,
        Some(1),
        "version.release",
        "received",
        Some("mail to the assistant"),
    );
    app.store
        .receive(&document, &version, &entry)
        .await
        .map_err(|_| DOWN)?;
    Ok(Some(document_id))
}

fn link(id: &str) -> Option<String> {
    public_url().map(|base| format!("{base}/assistant/requests/{id}"))
}

/// The address people open the Workspace at, without a trailing slash.
pub(crate) fn public_url() -> Option<String> {
    let base = std::env::var(PUBLIC_URL).ok()?;
    let base = base.trim().trim_end_matches('/');
    (base.starts_with("https://") || base.starts_with("http://")).then(|| base.to_owned())
}

/// The answer to the listed address only, never to a `Reply-To`.
async fn answer(mailbox: &Mailbox, sender: &Sender, request: &Request, parent: &str) -> bool {
    let (Some(from), Ok(to)) = (mailbox.sender(), Address::from_str(&sender.address)) else {
        return false;
    };
    let open = link(&request.id).map_or_else(
        || "Du findest sie in deinen Aufgaben.".to_owned(),
        |link| format!("Öffne sie hier: {link}"),
    );
    let text = format!(
        "Hallo,\n\ndeine Anfrage „{}“ ist angekommen. Ich bereite sie vor, sobald du sie \
         öffnest; nichts wird geändert, bevor du es bestätigst.\n\n{open}\n\n\
         Your request has arrived. Open it signed in to review what I prepare.\n\n-- \nAssistent\n",
        request.subject
    );
    let subject = format!("Re: {}", request.subject.replace(['\r', '\n'], " "));
    let domain = from.domain().to_owned();
    let message_id = format!("<{}@{domain}>", Uuid::new_v4().simple());
    let parent = format!("<{}>", parent.trim_matches(['<', '>']));
    let to_list = [sender.address.clone()];
    let date = crate::mail_api::rfc2822(DateTime::now());
    let bytes = mail::compose(&mail::Outgoing {
        from: &mailbox.smtp.from,
        to: &to_list,
        subject: &subject,
        text: &text,
        message_id: &message_id,
        in_reply_to: Some(&parent),
        references: std::slice::from_ref(&parent),
        date: &date,
        attachments: &[],
    });
    match mail::send(&mailbox.smtp, from, vec![to], &bytes).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                reason = error.text(),
                "The answer to an assistant mail failed"
            );
            false
        }
    }
}

// --- handlers --------------------------------------------------------------

#[derive(Serialize)]
struct SendersView {
    items: Vec<Sender>,
    updated_at: Option<String>,
}

pub(crate) async fn get_senders(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
) -> Reply {
    let list = senders(&app.store.database)
        .find_one(doc! { "_id": list_id(scope.tenant, scope.organization) })
        .await
        .map_err(db_error)?;
    Ok(json(
        StatusCode::OK,
        &SendersView {
            updated_at: list.as_ref().map(|list| rfc3339(list.updated_at)),
            items: list.map(|list| list.senders).unwrap_or_default(),
        },
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendersInput {
    items: Vec<Sender>,
}

pub(crate) async fn put_senders(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let input: SendersInput = parse_json(&headers, &body)?;
    if input.items.len() > MAX_SENDERS {
        return Err(invalid("At most 50 sender addresses"));
    }
    let mut items = Vec::with_capacity(input.items.len());
    for sender in input.items {
        let Some(address) = normalized(&sender.address) else {
            return Err(invalid(
                "Enter each sender as a mail address such as anna@example.com",
            ));
        };
        if sender.user_id.is_nil() {
            return Err(invalid("Choose a person for each sender address"));
        }
        if sender
            .name
            .as_deref()
            .is_some_and(|name| !mail::valid_text(name, 120))
        {
            return Err(invalid("A name has at most 120 characters on one line"));
        }
        if items.iter().any(|item: &Sender| item.address == address) {
            return Err(invalid("Each sender address once"));
        }
        items.push(Sender {
            address,
            user_id: sender.user_id,
            name: sender.name,
        });
    }
    let list = SenderList {
        id: list_id(scope.tenant, scope.organization),
        senders: items,
        updated_at: DateTime::now(),
        updated_by: scope.actor.to_string(),
    };
    senders(&app.store.database)
        .replace_one(doc! { "_id": &list.id }, &list)
        .upsert(true)
        .await
        .map_err(db_error)?;
    Ok(json(
        StatusCode::OK,
        &SendersView {
            updated_at: Some(rfc3339(list.updated_at)),
            items: list.senders,
        },
    ))
}

#[derive(Serialize)]
struct Summary {
    id: String,
    received_at: String,
    from: String,
    subject: String,
    state: RequestState,
    reason: Option<String>,
    user_id: Option<String>,
    user_name: Option<String>,
    reply: Option<String>,
    attachments: Vec<String>,
    done_at: Option<String>,
}

#[derive(Serialize)]
struct Detail {
    #[serde(flatten)]
    summary: Summary,
    text: String,
    attachments_text: Vec<AttachmentText>,
}

impl From<&Request> for Summary {
    fn from(request: &Request) -> Self {
        Self {
            id: request.id.clone(),
            received_at: rfc3339(request.received_at),
            from: request.from.clone(),
            subject: request.subject.clone(),
            state: request.state,
            reason: request.reason.clone(),
            user_id: request.user_id.clone(),
            user_name: request.user_name.clone(),
            reply: request.reply.clone(),
            attachments: request
                .attachments
                .iter()
                .map(|attachment| attachment.file_name.clone())
                .collect(),
            done_at: request.done_at.map(rfc3339),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListQuery {
    limit: Option<i64>,
    /// Only requests not yet marked done.
    #[serde(default)]
    open: bool,
}

/// Administrators see every logged mail; everyone else their own accepted requests.
fn visible(app: &App, headers: &HeaderMap, scope: Scope) -> Document {
    let mut filter = doc! {
        "tenant_id": scope.tenant.to_string(),
        "organization_id": scope.organization.to_string(),
        "trash": Bson::Null,
    };
    if require(app, headers, CONFIGURE).is_err() {
        filter.insert("user_id", scope.actor.to_string());
        filter.insert("state", "accepted");
    }
    filter
}

pub(crate) async fn list(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Reply {
    let limit = query.limit.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err(invalid("Limit must be between 1 and 200"));
    }
    let mut filter = visible(&app, &headers, scope);
    if query.open {
        filter.insert("state", "accepted");
        filter.insert("done_at", Bson::Null);
    }
    let items: Vec<Request> = requests(&app.store.database)
        .find(filter)
        .sort(doc! { "received_at": -1 })
        .limit(limit)
        .await
        .map_err(db_error)?
        .try_collect()
        .await
        .map_err(db_error)?;
    let items: Vec<Summary> = items.iter().map(Summary::from).collect();
    Ok(json(StatusCode::OK, &serde_json::json!({ "items": items })))
}

pub(crate) async fn get(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Reply {
    let id = Uuid::try_parse(&id).map_err(|_| not_found())?;
    let mut filter = visible(&app, &headers, scope);
    filter.insert("_id", id.to_string());
    let request = requests(&app.store.database)
        .find_one(filter)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    Ok(json(
        StatusCode::OK,
        &Detail {
            summary: Summary::from(&request),
            text: request.text,
            attachments_text: request.attachments,
        },
    ))
}

/// `POST .../requests/{id}/done`: the person handled their request; it leaves their tasks.
pub(crate) async fn done(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Reply {
    let id = Uuid::try_parse(&id).map_err(|_| not_found())?;
    let result = requests(&app.store.database)
        .update_one(
            doc! {
                "_id": id.to_string(),
                "tenant_id": scope.tenant.to_string(),
                "organization_id": scope.organization.to_string(),
                "user_id": scope.actor.to_string(),
                "state": "accepted",
                "trash": Bson::Null,
            },
            vec![doc! { "$set": { "done_at": { "$ifNull": ["$done_at", "$$NOW"] } } }],
        )
        .await
        .map_err(db_error)?;
    if result.matched_count == 0 {
        return Err(not_found());
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `DELETE .../requests/{id}`: the mail leaves the log and moves to the trash folder of the
/// mailbox. Its attachments stay documents: a record may already refer to them.
pub(crate) async fn delete(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Reply {
    let id = Uuid::try_parse(&id).map_err(|_| not_found())?;
    let mut filter = visible(&app, &headers, scope);
    filter.insert("_id", id.to_string());
    let request = requests(&app.store.database)
        .find_one(filter.clone())
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    let trash = TrashMove::begin(true, &request.message_id);
    requests(&app.store.database)
        .update_one(
            filter,
            doc! { "$set": {
                "trash": stored(&trash).ok_or_else(|| invalid("The mail could not be deleted"))?,
                "from": "", "subject": "", "text": "", "attachments": [],
            } },
        )
        .await
        .map_err(db_error)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn stored(trash: &TrashMove) -> Option<Bson> {
    to_bson(trash).ok()
}

/// After a poll: moves the deleted mails to the trash folder, again on every poll after an error.
pub(crate) async fn move_deleted(app: &App, mailbox: &Mailbox) -> Result<(), &'static str> {
    let Some(imap) = mailbox
        .imap
        .as_ref()
        .filter(|_| mailbox.has(mail::Purpose::Assistant))
    else {
        return Ok(());
    };
    let collection = requests(&app.store.database);
    let pending: Vec<Request> = collection
        .find(doc! {
            "tenant_id": mailbox.tenant_id.to_string(),
            "organization_id": mailbox.organization_id.to_string(),
            "mailbox_id": &mailbox.id,
            "trash.state": "pending",
        })
        .limit(BACKGROUND_BATCH)
        .await
        .map_err(|_| "store")?
        .try_collect()
        .await
        .map_err(|_| "store")?;
    if pending.is_empty() {
        return Ok(());
    }
    let mut inbox = mail::Inbox::open(imap).await;
    for request in &pending {
        let outcome = match &mut inbox {
            Ok(inbox) => inbox
                .move_to_trash(&request.message_id, &imap.trash_folder)
                .await
                .map_err(mail::MailError::text),
            Err(error) => Err(error.text()),
        };
        let Some(trash) = request
            .trash
            .as_ref()
            .and_then(|trash| stored(&trash.tried(outcome)))
        else {
            continue;
        };
        collection
            .update_one(
                doc! { "_id": &request.id },
                doc! { "$set": { "trash": trash } },
            )
            .await
            .map_err(|_| "store")?;
    }
    match inbox {
        Ok(inbox) => {
            inbox.close().await;
            Ok(())
        }
        Err(error) => Err(error.text()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_taken_only_when_spf_or_dkim_passed_and_none_failed() {
        assert!(authenticated(None).is_err());
        assert!(authenticated(Some("mx.example.test; spf=pass smtp.mailfrom=a@x.test")).is_ok());
        assert!(
            authenticated(Some("mx.example.test; dkim=pass header.d=x.test; spf=none")).is_ok()
        );
        assert!(authenticated(Some("mx.example.test; dkim=pass; spf=fail")).is_err());
        assert!(authenticated(Some("mx.example.test; spf=softfail")).is_err());
        assert!(authenticated(Some("mx.example.test; dkim=pass; dmarc=fail")).is_err());
        assert!(authenticated(Some("mx.example.test; spf=none; dkim=none")).is_err());
    }

    #[test]
    fn reads_sender_and_results_but_not_reply_to() {
        let mail = b"From: Anna <Anna@Example.test>\r\nReply-To: other@evil.test\r\n\
            Authentication-Results: mx.example.test; dkim=pass\r\nSubject: Angebot\r\n\
            Message-ID: <m1@example.test>\r\n\r\nBitte wie letztes Mal.\r\n";
        let read = read(mail).unwrap();
        assert_eq!(read.from, "Anna@Example.test");
        assert_eq!(read.results.as_deref(), Some("mx.example.test; dkim=pass"));
        assert!(!read.automatic);
        assert!(read.text.contains("wie letztes Mal"));
        assert_eq!(normalized(&read.from).as_deref(), Some("anna@example.test"));
    }
}
