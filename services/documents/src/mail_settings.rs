//! Company mailboxes entered in Administration.
//!
//! A company has one or more mailboxes, each stored in `mailboxes` with its purposes. Passwords
//! are sealed with AES-256-GCM under a key read from `NABS_DOCUMENTS_MAIL_KEY_FILE`; the key
//! never reaches the database. The operator's mail file wins over these settings for the same
//! company. A save first logs in to both servers and keeps nothing that does not work.
//!
//! The earlier single mailbox per company (`mail_settings`) is taken over once at start as the
//! mailbox `default` with every purpose, so an existing install keeps working unchanged.
use crate::{
    http::{App, Fail, Reply, conflict, db_error, invalid, json, not_found, parse_json},
    mail::{
        self, DEFAULT_ID, Imap, Mailbox, Purpose, Secret, Smtp, Tls, valid_folder, valid_host,
        valid_purposes, valid_text,
    },
    mail_api::Check,
    model::rfc3339,
};
use axum::{
    Extension,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::IntoResponse,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::TryStreamExt;
use lettre::Address;
use mongodb::{
    Collection, Database, IndexModel,
    bson::{DateTime, doc},
    options::IndexOptions,
};
use nabs_identity::Scope;
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::{io, str::FromStr, sync::Arc};
use uuid::Uuid;

const NOT_AVAILABLE: &str = "Mailbox settings in Administration are not available on this installation; the operator sets the mailbox in the mail file on the server";
const SET_IN_FILE: &str = "This mailbox is set on the server in the mail file; change it there or remove it from the file";
const MAX_MAILBOXES: u64 = 20;

/// The sealing key and the settings collections; absent without a key file.
#[derive(Clone)]
pub(crate) struct Panel {
    key: Arc<LessSafeKey>,
    mailboxes: Collection<Stored>,
}

#[derive(Serialize, Deserialize)]
struct StoredImap {
    host: String,
    port: i32,
    tls: Tls,
    user: String,
    folder: String,
    #[serde(default = "mail::trash")]
    trash_folder: String,
    password: String,
}

#[derive(Serialize, Deserialize)]
struct StoredSmtp {
    host: String,
    port: i32,
    tls: Tls,
    user: String,
    from: String,
    password: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Stored {
    #[serde(rename = "_id")]
    key: String,
    id: String,
    tenant_id: String,
    organization_id: String,
    #[serde(default)]
    name: Option<String>,
    purposes: Vec<Purpose>,
    enabled: bool,
    /// Absent only for the `system` account.
    #[serde(default)]
    imap: Option<StoredImap>,
    smtp: StoredSmtp,
    created_at: DateTime,
    updated_at: DateTime,
    updated_by: String,
}

fn stored_key(tenant: Uuid, organization: Uuid, id: &str) -> String {
    format!("{tenant}:{organization}:{id}")
}

/// Binds a sealed password to its company, mailbox and side.
fn aad(tenant: Uuid, organization: Uuid, mailbox: &str, side: &str) -> String {
    format!("nabs-documents-mail-v2:{tenant}:{organization}:{mailbox}:{side}")
}

fn seal(key: &LessSafeKey, aad: &str, plain: &str) -> Option<String> {
    let mut nonce = [0u8; NONCE_LEN];
    SystemRandom::new().fill(&mut nonce).ok()?;
    let mut data = plain.as_bytes().to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(aad.as_bytes()),
        &mut data,
    )
    .ok()?;
    let mut out = nonce.to_vec();
    out.extend_from_slice(&data);
    Some(STANDARD.encode(out))
}

fn open(key: &LessSafeKey, aad: &str, sealed: &str) -> Option<Secret> {
    let raw = STANDARD.decode(sealed).ok()?;
    if raw.len() < NONCE_LEN {
        return None;
    }
    let (nonce, rest) = raw.split_at(NONCE_LEN);
    let mut data = rest.to_vec();
    let plain = key
        .open_in_place(
            Nonce::try_assume_unique_for_key(nonce).ok()?,
            Aad::from(aad.as_bytes()),
            &mut data,
        )
        .ok()?;
    String::from_utf8(plain.to_vec()).ok().map(Secret::new)
}

fn parse_key(bytes: &[u8]) -> io::Result<LessSafeKey> {
    if bytes.len() != 32 {
        return Err(io::Error::other(
            "The Documents mail key file must hold exactly 32 bytes",
        ));
    }
    UnboundKey::new(&AES_256_GCM, bytes)
        .map(LessSafeKey::new)
        .map_err(|_| io::Error::other("The Documents mail key file is not a valid key"))
}

fn scope_ids(stored: &Stored) -> Option<(Uuid, Uuid)> {
    Some((
        Uuid::try_parse(&stored.tenant_id).ok()?,
        Uuid::try_parse(&stored.organization_id).ok()?,
    ))
}

impl Panel {
    /// Without `NABS_DOCUMENTS_MAIL_KEY_FILE` the panel is off and only the mail file counts.
    pub(crate) fn from_env(database: &Database) -> io::Result<Option<Self>> {
        let Some(path) = std::env::var_os("NABS_DOCUMENTS_MAIL_KEY_FILE") else {
            return Ok(None);
        };
        let bytes = std::fs::read(path)
            .map_err(|_| io::Error::other("Cannot read the Documents mail key file"))?;
        Ok(Some(Self {
            key: Arc::new(parse_key(&bytes)?),
            mailboxes: database.collection("mailboxes"),
        }))
    }

    /// Indexes the mailboxes.
    pub(crate) async fn prepare(&self) -> mongodb::error::Result<()> {
        self.mailboxes
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "tenant_id": 1, "organization_id": 1, "created_at": 1, "_id": 1 })
                    .options(
                        IndexOptions::builder()
                            .name("mailbox_company_v1".to_owned())
                            .build(),
                    )
                    .build(),
            )
            .await?;
        Ok(())
    }

    async fn company(
        &self,
        tenant: Uuid,
        organization: Uuid,
    ) -> mongodb::error::Result<Vec<Stored>> {
        self.mailboxes
            .find(doc! { "tenant_id": tenant.to_string(), "organization_id": organization.to_string() })
            .sort(doc! { "created_at": 1, "_id": 1 })
            .await?
            .try_collect()
            .await
    }

    async fn load(
        &self,
        tenant: Uuid,
        organization: Uuid,
        id: &str,
    ) -> mongodb::error::Result<Option<Stored>> {
        self.mailboxes
            .find_one(doc! { "_id": stored_key(tenant, organization, id) })
            .await
    }

    pub(crate) async fn all(&self) -> mongodb::error::Result<Vec<Stored>> {
        self.mailboxes
            .find(doc! {})
            .sort(doc! { "tenant_id": 1, "organization_id": 1, "created_at": 1, "_id": 1 })
            .await?
            .try_collect()
            .await
    }

    /// The mailbox with both passwords opened, or `None` if the key no longer fits.
    pub(crate) fn mailbox(&self, stored: &Stored) -> Option<Mailbox> {
        let (tenant, organization) = scope_ids(stored)?;
        let side = |side: &str, sealed: &str| {
            open(
                &self.key,
                &aad(tenant, organization, &stored.id, side),
                sealed,
            )
        };
        Some(Mailbox {
            tenant_id: tenant,
            organization_id: organization,
            id: stored.id.clone(),
            name: stored.name.clone(),
            purposes: stored.purposes.clone(),
            enabled: stored.enabled,
            imap: match &stored.imap {
                None => None,
                Some(imap) => Some(Imap {
                    host: imap.host.clone(),
                    port: u16::try_from(imap.port).ok()?,
                    tls: imap.tls,
                    user: imap.user.clone(),
                    password: side("imap", &imap.password)?,
                    folder: imap.folder.clone(),
                    trash_folder: imap.trash_folder.clone(),
                }),
            },
            smtp: Smtp {
                host: stored.smtp.host.clone(),
                port: u16::try_from(stored.smtp.port).ok()?,
                tls: stored.smtp.tls,
                user: stored.smtp.user.clone(),
                password: side("smtp", &stored.smtp.password)?,
                from: stored.smtp.from.clone(),
            },
        })
    }

    /// The company's mailboxes from Administration, in their order. One whose password no
    /// longer opens is left out and logged; its status names the problem.
    pub(crate) async fn get(&self, tenant: Uuid, organization: Uuid) -> Reply<Vec<Arc<Mailbox>>> {
        let stored = self.company(tenant, organization).await.map_err(db_error)?;
        Ok(stored
            .iter()
            .filter_map(|stored| {
                let mailbox = self.mailbox(stored);
                if mailbox.is_none() {
                    tracing::warn!("A stored mailbox password cannot be read");
                }
                mailbox.map(Arc::new)
            })
            .collect())
    }
}

// --- handlers --------------------------------------------------------------

#[derive(Serialize)]
struct EndpointView {
    host: String,
    port: u16,
    tls: Tls,
    user: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    folder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trash_folder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    password_set: bool,
}

/// One mailbox as Administration shows it.
#[derive(Serialize)]
struct MailboxView {
    id: String,
    name: Option<String>,
    purposes: Vec<Purpose>,
    enabled: bool,
    imap: Option<EndpointView>,
    smtp: EndpointView,
    updated_at: Option<String>,
}

impl MailboxView {
    fn from_file(mailbox: &Mailbox) -> Self {
        Self {
            id: mailbox.id.clone(),
            name: mailbox.name.clone(),
            purposes: mailbox.purposes.clone(),
            enabled: mailbox.enabled,
            imap: mailbox.imap.as_ref().map(|imap| EndpointView {
                host: imap.host.clone(),
                port: imap.port,
                tls: imap.tls,
                user: imap.user.clone(),
                folder: Some(imap.folder.clone()),
                trash_folder: Some(imap.trash_folder.clone()),
                from: None,
                password_set: true,
            }),
            smtp: EndpointView {
                host: mailbox.smtp.host.clone(),
                port: mailbox.smtp.port,
                tls: mailbox.smtp.tls,
                user: mailbox.smtp.user.clone(),
                folder: None,
                trash_folder: None,
                from: Some(mailbox.smtp.from.clone()),
                password_set: true,
            },
            updated_at: None,
        }
    }

    fn from_stored(stored: &Stored) -> Self {
        Self {
            id: stored.id.clone(),
            name: stored.name.clone(),
            purposes: stored.purposes.clone(),
            enabled: stored.enabled,
            imap: stored.imap.as_ref().map(|imap| EndpointView {
                host: imap.host.clone(),
                port: u16::try_from(imap.port).unwrap_or_default(),
                tls: imap.tls,
                user: imap.user.clone(),
                folder: Some(imap.folder.clone()),
                trash_folder: Some(imap.trash_folder.clone()),
                from: None,
                password_set: !imap.password.is_empty(),
            }),
            smtp: EndpointView {
                host: stored.smtp.host.clone(),
                port: u16::try_from(stored.smtp.port).unwrap_or_default(),
                tls: stored.smtp.tls,
                user: stored.smtp.user.clone(),
                folder: None,
                trash_folder: None,
                from: Some(stored.smtp.from.clone()),
                password_set: !stored.smtp.password.is_empty(),
            },
            updated_at: Some(rfc3339(stored.updated_at)),
        }
    }
}

/// The earlier single-mailbox view, kept for existing clients: the `default` mailbox (or the
/// first one) of the company.
#[derive(Serialize)]
struct SettingsView {
    source: &'static str,
    editable: bool,
    imap: Option<EndpointView>,
    smtp: Option<EndpointView>,
    updated_at: Option<String>,
}

impl SettingsView {
    fn empty(editable: bool) -> Self {
        Self {
            source: "none",
            editable,
            imap: None,
            smtp: None,
            updated_at: None,
        }
    }

    fn of(source: &'static str, editable: bool, view: MailboxView) -> Self {
        let strip = |mut endpoint: EndpointView| {
            endpoint.trash_folder = None;
            endpoint
        };
        Self {
            source,
            editable,
            imap: view.imap.map(strip),
            smtp: Some(view.smtp),
            updated_at: view.updated_at,
        }
    }
}

/// The whole company: where its mailboxes come from, each mailbox, and the purposes that no
/// enabled mailbox carries and therefore fall back to `general`.
#[derive(Serialize)]
struct ListView {
    source: &'static str,
    editable: bool,
    items: Vec<MailboxView>,
    fallback_purposes: Vec<Purpose>,
}

fn primary<T>(items: Vec<T>, id: impl Fn(&T) -> &str) -> Option<T> {
    let position = items
        .iter()
        .position(|item| id(item) == DEFAULT_ID)
        .unwrap_or(0);
    items.into_iter().nth(position)
}

pub(crate) async fn get(State(app): State<App>, Extension(scope): Extension<Scope>) -> Reply {
    if let Some(company) = app.mail.file.get(scope.tenant, scope.organization) {
        let view = primary(company.to_vec(), |mailbox| mailbox.id.as_str())
            .map(|mailbox| SettingsView::of("file", false, MailboxView::from_file(&mailbox)))
            .unwrap_or_else(|| SettingsView::empty(false));
        return Ok(json(StatusCode::OK, &view));
    }
    let Some(panel) = &app.mail.panel else {
        return Ok(json(StatusCode::OK, &SettingsView::empty(false)));
    };
    let stored = panel
        .company(scope.tenant, scope.organization)
        .await
        .map_err(db_error)?;
    let view = match primary(stored, |stored| stored.id.as_str()) {
        Some(stored) => SettingsView::of("panel", true, MailboxView::from_stored(&stored)),
        None => SettingsView::empty(true),
    };
    Ok(json(StatusCode::OK, &view))
}

pub(crate) async fn list(State(app): State<App>, Extension(scope): Extension<Scope>) -> Reply {
    let view = if let Some(company) = app.mail.file.get(scope.tenant, scope.organization) {
        ListView {
            source: "file",
            editable: false,
            items: company.iter().map(|m| MailboxView::from_file(m)).collect(),
            fallback_purposes: mail::fallback_purposes(&company),
        }
    } else if let Some(panel) = &app.mail.panel {
        let stored = panel
            .company(scope.tenant, scope.organization)
            .await
            .map_err(db_error)?;
        let mut fallback: Vec<Purpose> = Purpose::ALL.to_vec();
        fallback.retain(|purpose| {
            !stored
                .iter()
                .any(|stored| stored.enabled && stored.purposes.contains(purpose))
        });
        ListView {
            source: if stored.is_empty() { "none" } else { "panel" },
            editable: true,
            items: stored.iter().map(MailboxView::from_stored).collect(),
            fallback_purposes: fallback,
        }
    } else {
        ListView {
            source: "none",
            editable: false,
            items: Vec::new(),
            fallback_purposes: Purpose::ALL.to_vec(),
        }
    };
    Ok(json(StatusCode::OK, &view))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImapInput {
    host: String,
    port: u16,
    tls: Tls,
    user: String,
    #[serde(default)]
    password: Option<Secret>,
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    trash_folder: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SmtpInput {
    host: String,
    port: u16,
    tls: Tls,
    user: String,
    #[serde(default)]
    password: Option<Secret>,
    from: String,
}

/// The earlier single-mailbox body.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsInput {
    imap: ImapInput,
    smtp: SmtpInput,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MailboxInput {
    #[serde(default)]
    name: Option<String>,
    purposes: Vec<Purpose>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    imap: Option<ImapInput>,
    smtp: SmtpInput,
}

/// The first field that cannot work, in words for the form.
fn check_fields(mailbox: &Mailbox) -> Result<(), &'static str> {
    let smtp = &mailbox.smtp;
    if mailbox.apart() && mailbox.purposes.len() > 1 {
        return Err(
            "The assistant and the system account are separate: choose no other purpose with them",
        );
    }
    if mailbox.imap.is_none() != mailbox.has(Purpose::System) {
        return Err("A mailbox needs an IMAP server; only the system account has none");
    }
    if let Some(imap) = &mailbox.imap {
        if !valid_host(imap.host.trim()) {
            return Err("Enter the IMAP server as a host name such as imap.example.com");
        }
        if imap.port == 0 {
            return Err("Enter a port between 1 and 65535");
        }
        if !valid_text(&imap.user, 256) {
            return Err("Enter the user name for both servers");
        }
        if !valid_text(imap.password.expose(), 1024) {
            return Err("Enter a password of at most 1024 characters without line breaks");
        }
        if !valid_folder(&imap.folder) {
            return Err("Enter the folder name, for example INBOX");
        }
        if !valid_folder(&imap.trash_folder) || imap.trash_folder == imap.folder {
            return Err("Enter a trash folder other than the inbox folder, for example Trash");
        }
    }
    if !valid_host(smtp.host.trim()) {
        return Err("Enter the SMTP server as a host name such as smtp.example.com");
    }
    if smtp.port == 0 {
        return Err("Enter a port between 1 and 65535");
    }
    if !valid_text(&smtp.user, 256) {
        return Err("Enter the user name for both servers");
    }
    if !valid_text(smtp.password.expose(), 1024) {
        return Err("Enter a password of at most 1024 characters without line breaks");
    }
    if Address::from_str(&smtp.from).is_err() {
        return Err("Enter the sender as an email address such as office@example.com");
    }
    if mailbox
        .name
        .as_deref()
        .is_some_and(|name| !valid_text(name, 80))
    {
        return Err("Enter a name of at most 80 characters on one line");
    }
    if mailbox.purposes.is_empty() {
        return Err("Choose at least one purpose for the mailbox");
    }
    Ok(())
}

/// RFC 9457 problem with one check per side, so the form can show each result inline.
fn not_saved(imap: Option<Check>, smtp: Check) -> Fail {
    let side = |name: &str, check: &Check| check.error.map(|error| format!("{name}: {error}."));
    let detail = [
        imap.as_ref().and_then(|imap| side("IMAP", imap)),
        side("SMTP", &smtp),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");
    let body = serde_json::json!({
        "type": "about:blank",
        "title": "Unprocessable Entity",
        "status": 422,
        "detail": format!("The settings were not saved. {detail}"),
        "imap": imap,
        "smtp": smtp,
    });
    let mut response = (
        StatusCode::UNPROCESSABLE_ENTITY,
        serde_json::to_vec(&body).unwrap_or_default(),
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/problem+json"),
    );
    Fail::from(response)
}

fn editable_panel(app: &App, scope: Scope) -> Reply<&Panel> {
    let panel = app
        .mail
        .panel
        .as_ref()
        .ok_or_else(|| conflict(NOT_AVAILABLE))?;
    if app
        .mail
        .file
        .get(scope.tenant, scope.organization)
        .is_some()
    {
        return Err(conflict(SET_IN_FILE));
    }
    Ok(panel)
}

/// What a save keeps from before: the mailbox's passwords, purposes, state and creation time.
struct Kept {
    previous: Option<Stored>,
}

/// Checks the fields, logs in to both servers and stores the mailbox with sealed passwords.
async fn save(
    app: &App,
    panel: &Panel,
    scope: Scope,
    id: &str,
    input: MailboxInput,
    kept: Kept,
) -> Reply<Stored> {
    let (tenant, organization) = (scope.tenant, scope.organization);
    let previous = kept.previous.as_ref();
    let opened = |side: &str, sealed: Option<&String>| {
        sealed.and_then(|sealed| open(&panel.key, &aad(tenant, organization, id, side), sealed))
    };
    let smtp_password = match input.smtp.password {
        Some(password) => password,
        None => opened("smtp", previous.map(|stored| &stored.smtp.password))
            .ok_or_else(|| invalid("Enter the SMTP password"))?,
    };
    let trimmed = |value: Option<String>| {
        value
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let kept = previous.and_then(|stored| stored.imap.as_ref());
    let imap = match input.imap {
        None => None,
        Some(imap) => Some(Imap {
            password: match imap.password {
                Some(password) => password,
                None => opened("imap", kept.map(|kept| &kept.password))
                    .ok_or_else(|| invalid("Enter the IMAP password"))?,
            },
            host: imap.host.trim().to_owned(),
            port: imap.port,
            tls: imap.tls,
            user: imap.user.trim().to_owned(),
            folder: trimmed(imap.folder).unwrap_or_else(mail::inbox),
            trash_folder: trimmed(imap.trash_folder)
                .or_else(|| kept.map(|kept| kept.trash_folder.clone()))
                .unwrap_or_else(mail::trash),
        }),
    };
    let mailbox = Mailbox {
        tenant_id: tenant,
        organization_id: organization,
        id: id.to_owned(),
        name: trimmed(input.name),
        purposes: valid_purposes(&input.purposes).unwrap_or_default(),
        enabled: input
            .enabled
            .or(previous.map(|stored| stored.enabled))
            .unwrap_or(true),
        imap,
        smtp: Smtp {
            host: input.smtp.host.trim().to_owned(),
            port: input.smtp.port,
            tls: input.smtp.tls,
            user: input.smtp.user.trim().to_owned(),
            password: smtp_password,
            from: input.smtp.from.trim().to_owned(),
        },
    };
    check_fields(&mailbox).map_err(invalid)?;

    // Each purpose has one mailbox: the one saved last takes it over.
    let mut others = panel
        .company(tenant, organization)
        .await
        .map_err(db_error)?;
    others.retain(|other| {
        other.id != id && other.purposes.iter().any(|purpose| mailbox.has(*purpose))
    });
    if others
        .iter()
        .any(|other| other.purposes.iter().all(|purpose| mailbox.has(*purpose)))
    {
        return Err(conflict(
            "Another mailbox would be left without a purpose; give it another one or delete it first",
        ));
    }

    let (imap, smtp) = mail::check(&mailbox).await;
    if imap.as_ref().is_some_and(Result::is_err) || smtp.is_err() {
        return Err(not_saved(imap.map(Check::from), smtp.into()));
    }

    let sealed = |side: &str, secret: &Secret| {
        seal(
            &panel.key,
            &aad(tenant, organization, id, side),
            secret.expose(),
        )
        .ok_or_else(|| {
            Fail::from(crate::http::problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The password could not be stored",
            ))
        })
    };
    let now = DateTime::now();
    let stored = Stored {
        key: stored_key(tenant, organization, id),
        id: id.to_owned(),
        tenant_id: tenant.to_string(),
        organization_id: organization.to_string(),
        name: mailbox.name.clone(),
        purposes: mailbox.purposes.clone(),
        enabled: mailbox.enabled,
        imap: match &mailbox.imap {
            None => None,
            Some(imap) => Some(StoredImap {
                host: imap.host.clone(),
                port: i32::from(imap.port),
                tls: imap.tls,
                user: imap.user.clone(),
                folder: imap.folder.clone(),
                trash_folder: imap.trash_folder.clone(),
                password: sealed("imap", &imap.password)?,
            }),
        },
        smtp: StoredSmtp {
            host: mailbox.smtp.host.clone(),
            port: i32::from(mailbox.smtp.port),
            tls: mailbox.smtp.tls,
            user: mailbox.smtp.user.clone(),
            from: mailbox.smtp.from.clone(),
            password: sealed("smtp", &mailbox.smtp.password)?,
        },
        created_at: previous.map_or(now, |stored| stored.created_at),
        updated_at: now,
        updated_by: scope.actor.to_string(),
    };
    panel
        .mailboxes
        .replace_one(doc! { "_id": &stored.key }, &stored)
        .upsert(true)
        .await
        .map_err(db_error)?;
    let taken: Vec<_> = mailbox
        .purposes
        .iter()
        .filter_map(|purpose| mongodb::bson::to_bson(purpose).ok())
        .collect();
    for other in others {
        panel
            .mailboxes
            .update_one(
                doc! { "_id": &other.key },
                doc! { "$pull": { "purposes": { "$in": &taken } } },
            )
            .await
            .map_err(db_error)?;
    }
    app.mail.forget_status(tenant, organization, id).await;
    tracing::info!("Mailbox settings saved");
    Ok(stored)
}

/// The earlier single-mailbox save: the `default` mailbox, with every purpose when new.
pub(crate) async fn put(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let panel = editable_panel(&app, scope)?;
    let input: SettingsInput = parse_json(&headers, &body)?;
    let previous = panel
        .load(scope.tenant, scope.organization, DEFAULT_ID)
        .await
        .map_err(db_error)?;
    let input = MailboxInput {
        name: previous.as_ref().and_then(|stored| stored.name.clone()),
        purposes: previous
            .as_ref()
            .map_or_else(|| Purpose::ALL.to_vec(), |stored| stored.purposes.clone()),
        enabled: None,
        imap: Some(input.imap),
        smtp: input.smtp,
    };
    let stored = save(&app, panel, scope, DEFAULT_ID, input, Kept { previous }).await?;
    Ok(json(
        StatusCode::OK,
        &SettingsView::of("panel", true, MailboxView::from_stored(&stored)),
    ))
}

/// The earlier single-mailbox removal: the `default` mailbox.
pub(crate) async fn delete(State(app): State<App>, Extension(scope): Extension<Scope>) -> Reply {
    remove_one(&app, scope, DEFAULT_ID).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub(crate) async fn create(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let panel = editable_panel(&app, scope)?;
    let input: MailboxInput = parse_json(&headers, &body)?;
    let count = panel
        .mailboxes
        .count_documents(
            doc! { "tenant_id": scope.tenant.to_string(), "organization_id": scope.organization.to_string() },
        )
        .await
        .map_err(db_error)?;
    if count >= MAX_MAILBOXES {
        return Err(conflict("A company can have at most 20 mailboxes"));
    }
    let id = Uuid::new_v4().to_string();
    let stored = save(&app, panel, scope, &id, input, Kept { previous: None }).await?;
    Ok(json(
        StatusCode::CREATED,
        &MailboxView::from_stored(&stored),
    ))
}

fn mailbox_id(id: &str) -> Reply<&str> {
    mail::valid_mailbox_id(id)
        .then_some(id)
        .ok_or_else(not_found)
}

pub(crate) async fn update(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let panel = editable_panel(&app, scope)?;
    let id = mailbox_id(&id)?;
    let input: MailboxInput = parse_json(&headers, &body)?;
    let previous = panel
        .load(scope.tenant, scope.organization, id)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    let stored = save(
        &app,
        panel,
        scope,
        id,
        input,
        Kept {
            previous: Some(previous),
        },
    )
    .await?;
    Ok(json(StatusCode::OK, &MailboxView::from_stored(&stored)))
}

async fn remove_one(app: &App, scope: Scope, id: &str) -> Reply<()> {
    let panel = editable_panel(app, scope)?;
    panel
        .mailboxes
        .delete_one(doc! { "_id": stored_key(scope.tenant, scope.organization, id) })
        .await
        .map_err(db_error)?;
    app.mail
        .forget_status(scope.tenant, scope.organization, id)
        .await;
    tracing::info!("Mailbox settings removed");
    Ok(())
}

/// Removes one mailbox; mail received through it stays.
pub(crate) async fn remove(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Reply {
    let id = mailbox_id(&id)?;
    remove_one(&app, scope, id).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn switch(app: &App, scope: Scope, id: &str, enabled: bool) -> Reply {
    let panel = editable_panel(app, scope)?;
    let id = mailbox_id(id)?;
    let stored = panel
        .mailboxes
        .find_one_and_update(
            doc! { "_id": stored_key(scope.tenant, scope.organization, id) },
            doc! { "$set": {
                "enabled": enabled,
                "updated_at": DateTime::now(),
                "updated_by": scope.actor.to_string(),
            } },
        )
        .return_document(mongodb::options::ReturnDocument::After)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    app.mail
        .forget_status(scope.tenant, scope.organization, id)
        .await;
    Ok(json(StatusCode::OK, &MailboxView::from_stored(&stored)))
}

/// A disabled mailbox is neither polled nor used for sending; its settings stay.
pub(crate) async fn enable(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Reply {
    switch(&app, scope, &id, true).await
}

pub(crate) async fn disable(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Reply {
    switch(&app, scope, &id, false).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> LessSafeKey {
        parse_key(&[byte; 32]).expect("key")
    }

    #[test]
    fn seals_passwords_per_company_mailbox_and_side() {
        let (tenant, organization) = (Uuid::new_v4(), Uuid::new_v4());
        let imap = aad(tenant, organization, "default", "imap");
        let sealed = seal(&key(7), &imap, "synthetic-secret").expect("sealed");
        assert!(!sealed.contains("synthetic-secret"));
        assert_ne!(
            sealed,
            seal(&key(7), &imap, "synthetic-secret").expect("sealed")
        );
        let opened = open(&key(7), &imap, &sealed).expect("opens");
        assert_eq!(opened.expose(), "synthetic-secret");
        assert!(open(&key(8), &imap, &sealed).is_none(), "another key");
        assert!(
            open(
                &key(7),
                &aad(tenant, organization, "default", "smtp"),
                &sealed
            )
            .is_none()
        );
        assert!(
            open(
                &key(7),
                &aad(tenant, organization, "other", "imap"),
                &sealed
            )
            .is_none()
        );
        assert!(
            open(
                &key(7),
                &aad(Uuid::new_v4(), organization, "default", "imap"),
                &sealed
            )
            .is_none()
        );
        assert!(open(&key(7), &imap, "AAAA").is_none());
    }

    #[test]
    fn needs_a_key_of_32_bytes() {
        assert!(parse_key(&[1; 31]).is_err());
        assert!(parse_key(&[1; 33]).is_err());
    }

    #[test]
    fn names_the_failing_side_without_the_password() {
        let fail = not_saved(Some(Ok(()).into()), Err(mail::MailError::Login).into());
        let response = fail.into_response();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
    }
}
