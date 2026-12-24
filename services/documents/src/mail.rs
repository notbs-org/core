//! Company mailboxes: each is one IMAP inbox and one SMTP account with one or more purposes.
//!
//! A company has one or more mailboxes; each carries purposes (`sales`, `purchasing`,
//! `invoices_in`, `invoices_out`, `service`, `general`). One mailbox may carry all of them, or
//! the company splits them (`einkauf@` for purchasing, `rechnung@` for invoices). Settings come
//! from an operator file named by `NABS_DOCUMENTS_MAIL_FILE` or, where the file has none for a
//! company, from Administration. Passwords are never logged or returned. Server replies can
//! echo account details, so every failure is reduced to a fixed sentence in plain words.
use async_imap::error::Error as ImapError;
use base64::{
    Engine, alphabet,
    engine::{
        GeneralPurpose,
        general_purpose::{NO_PAD, STANDARD},
    },
};
use futures_util::TryStreamExt;
use lettre::{
    Address, AsyncTransport, Tokio1Executor,
    address::Envelope,
    transport::smtp::{AsyncSmtpTransport, authentication::Credentials, extension::ClientId},
};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fmt, io, str::FromStr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore, pki_types::ServerName},
};
use uuid::Uuid;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Tls {
    /// TLS from the first byte (IMAPS 993, SMTPS 465).
    #[serde(rename = "tls")]
    Implicit,
    /// Plain connect, then STARTTLS before login (IMAP 143, submission 587).
    Starttls,
    /// No encryption; only for a server on the same host or a test server.
    None,
}

#[derive(Deserialize)]
#[serde(transparent)]
pub(crate) struct Secret(String);

impl Secret {
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Imap {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) tls: Tls,
    pub(crate) user: String,
    pub(crate) password: Secret,
    #[serde(default = "inbox")]
    pub(crate) folder: String,
    /// Where a mail deleted in Not Another Business System is moved; it stays restorable in the mail program.
    #[serde(default = "trash")]
    pub(crate) trash_folder: String,
}

impl Imap {
    fn valid(&self) -> bool {
        valid_host(&self.host)
            && self.port != 0
            && valid_text(&self.user, 256)
            && valid_text(&self.password.0, 1024)
            && valid_folder(&self.folder)
            && valid_folder(&self.trash_folder)
    }
}

pub(crate) fn trash() -> String {
    "Trash".into()
}

pub(crate) fn inbox() -> String {
    "INBOX".into()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Smtp {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) tls: Tls,
    pub(crate) user: String,
    pub(crate) password: Secret,
    pub(crate) from: String,
}

/// What a mailbox is for. Incoming mail is routed by it; outgoing mail picks its mailbox by it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Purpose {
    Sales,
    Purchasing,
    /// Supplier invoices.
    InvoicesIn,
    /// Our invoices and payment reminders.
    InvoicesOut,
    Service,
    General,
    /// The assistant's own account: mail from listed senders becomes their requests. Never
    /// used for company mail, and a mailbox with it carries no other purpose.
    Assistant,
    /// Mail from the installation itself, such as invitations. The account only sends: it has
    /// no inbox and carries no other purpose. Without one, `general` sends.
    System,
}

impl Purpose {
    pub(crate) const ALL: [Self; 6] = [
        Self::Sales,
        Self::Purchasing,
        Self::InvoicesIn,
        Self::InvoicesOut,
        Self::Service,
        Self::General,
    ];

    /// The predefined role whose people work this purpose's mail. There is no service role
    /// yet, so service and general mail goes to the administrator.
    pub(crate) fn role(self) -> &'static str {
        match self {
            Self::Sales | Self::InvoicesOut => "sales",
            Self::Purchasing | Self::InvoicesIn => "purchasing",
            Self::Service | Self::General | Self::Assistant | Self::System => "administrator",
        }
    }
}

/// The mailbox id of a company's only mailbox from the earlier single-mailbox settings.
pub(crate) const DEFAULT_ID: &str = "default";

pub(crate) fn valid_mailbox_id(id: &str) -> bool {
    (1..=40).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Purposes as stored: known, sorted, without duplicates, at least one.
pub(crate) fn valid_purposes(purposes: &[Purpose]) -> Option<Vec<Purpose>> {
    let mut sorted = purposes.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    (!sorted.is_empty()).then_some(sorted)
}

#[derive(Debug)]
pub(crate) struct Mailbox {
    pub(crate) tenant_id: Uuid,
    pub(crate) organization_id: Uuid,
    /// Stable within the company; `default` for the mailbox set in the mail file.
    pub(crate) id: String,
    pub(crate) name: Option<String>,
    pub(crate) purposes: Vec<Purpose>,
    pub(crate) enabled: bool,
    /// Absent only for the `system` account.
    pub(crate) imap: Option<Imap>,
    pub(crate) smtp: Smtp,
}

/// One entry of the mail file: the earlier form with one mailbox, or a list of mailboxes.
#[derive(Deserialize)]
#[serde(untagged)]
enum FileEntry {
    Single(Box<SingleEntry>),
    Many(ManyEntry),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SingleEntry {
    tenant_id: Uuid,
    organization_id: Uuid,
    imap: Imap,
    smtp: Smtp,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManyEntry {
    tenant_id: Uuid,
    organization_id: Uuid,
    mailboxes: Vec<FileMailbox>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileMailbox {
    id: String,
    #[serde(default)]
    name: Option<String>,
    purposes: Vec<Purpose>,
    #[serde(default = "enabled")]
    enabled: bool,
    #[serde(default)]
    imap: Option<Imap>,
    smtp: Smtp,
}

fn enabled() -> bool {
    true
}

/// The company's mailboxes, in their configured order.
pub(crate) type Company = Arc<Vec<Arc<Mailbox>>>;

#[derive(Debug, Default)]
pub(crate) struct Mailboxes(HashMap<(Uuid, Uuid), Company>);

pub(crate) fn valid_host(host: &str) -> bool {
    (1..=253).contains(&host.len())
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

pub(crate) fn valid_text(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.len()) && !value.chars().any(char::is_control)
}

pub(crate) fn valid_folder(folder: &str) -> bool {
    valid_text(folder, 200) && !folder.contains(['"', '\\'])
}

/// The mailbox for something sent with `purpose`: the first enabled mailbox with that purpose,
/// else the first with `general`. Without either nothing is sent: a quotation must not leave from
/// purchasing, where nobody expects the customer's answer. Mail without a purpose takes any.
pub(crate) fn choose(mailboxes: &[Arc<Mailbox>], purpose: Option<Purpose>) -> Option<Arc<Mailbox>> {
    let enabled = || {
        mailboxes
            .iter()
            .filter(|mailbox| mailbox.enabled && !mailbox.apart())
    };
    purpose
        .and_then(|purpose| {
            mailboxes
                .iter()
                .find(|mailbox| mailbox.enabled && mailbox.has(purpose))
        })
        .or_else(|| enabled().find(|mailbox| mailbox.has(Purpose::General)))
        .or_else(|| enabled().next().filter(|_| purpose.is_none()))
        .cloned()
}

/// Purposes no enabled mailbox carries; their mail goes through the `general` mailbox.
pub(crate) fn fallback_purposes(mailboxes: &[Arc<Mailbox>]) -> Vec<Purpose> {
    Purpose::ALL
        .into_iter()
        .filter(|purpose| {
            !mailboxes
                .iter()
                .any(|mailbox| mailbox.enabled && mailbox.has(*purpose))
        })
        .collect()
}

impl Mailbox {
    pub(crate) fn valid(&self) -> bool {
        self.imap.as_ref().is_none_or(Imap::valid)
            && self.imap.is_none() == self.has(Purpose::System)
            && valid_host(&self.smtp.host)
            && self.smtp.port != 0
            && valid_text(&self.smtp.user, 256)
            && valid_text(&self.smtp.password.0, 1024)
            && Address::from_str(&self.smtp.from).is_ok()
            && valid_mailbox_id(&self.id)
            && self.name.as_deref().is_none_or(|name| valid_text(name, 80))
            && !self.purposes.is_empty()
            && (!self.apart() || self.purposes.len() == 1)
    }

    /// Never used for company mail: the assistant's and the system account.
    pub(crate) fn apart(&self) -> bool {
        self.has(Purpose::Assistant) || self.has(Purpose::System)
    }

    pub(crate) fn has(&self, purpose: Purpose) -> bool {
        self.purposes.contains(&purpose)
    }

    /// Checked when the file is loaded.
    pub(crate) fn sender(&self) -> Option<Address> {
        Address::from_str(&self.smtp.from).ok()
    }
}

impl Mailboxes {
    /// An empty file turns mail off. Parse errors never quote the file, which holds passwords.
    /// An entry in the earlier form (`imap` and `smtp` next to the company) is one mailbox
    /// `default` with every purpose.
    pub(crate) fn parse(text: &str) -> io::Result<Self> {
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        let list: Vec<FileEntry> = serde_json::from_str(text).map_err(|error| {
            io::Error::other(format!(
                "The Documents mail file is not a valid mailbox list (line {})",
                error.line()
            ))
        })?;
        let mut by_scope = HashMap::new();
        for entry in list {
            let (key, mailboxes) = match entry {
                FileEntry::Single(single) => (
                    (single.tenant_id, single.organization_id),
                    vec![Mailbox {
                        tenant_id: single.tenant_id,
                        organization_id: single.organization_id,
                        id: DEFAULT_ID.into(),
                        name: None,
                        purposes: Purpose::ALL.to_vec(),
                        enabled: true,
                        imap: Some(single.imap),
                        smtp: single.smtp,
                    }],
                ),
                FileEntry::Many(many) => (
                    (many.tenant_id, many.organization_id),
                    many.mailboxes
                        .into_iter()
                        .map(|mailbox| Mailbox {
                            tenant_id: many.tenant_id,
                            organization_id: many.organization_id,
                            id: mailbox.id,
                            name: mailbox.name,
                            purposes: valid_purposes(&mailbox.purposes).unwrap_or_default(),
                            enabled: mailbox.enabled,
                            imap: mailbox.imap,
                            smtp: mailbox.smtp,
                        })
                        .collect(),
                ),
            };
            if mailboxes.is_empty() || mailboxes.len() > 20 {
                return Err(io::Error::other(
                    "The Documents mail file must list 1 to 20 mailboxes per company",
                ));
            }
            if !mailboxes.iter().all(Mailbox::valid) {
                return Err(io::Error::other(
                    "The Documents mail file has an invalid mailbox id, purpose, host, port, user, password, folder or from address",
                ));
            }
            let mut ids: Vec<&str> = mailboxes
                .iter()
                .map(|mailbox| mailbox.id.as_str())
                .collect();
            ids.sort_unstable();
            ids.dedup();
            if ids.len() != mailboxes.len() {
                return Err(io::Error::other(
                    "The Documents mail file lists one mailbox id twice for a company",
                ));
            }
            let company: Company = Arc::new(mailboxes.into_iter().map(Arc::new).collect());
            if by_scope.insert(key, company).is_some() {
                return Err(io::Error::other(
                    "The Documents mail file lists one company twice",
                ));
            }
        }
        Ok(Self(by_scope))
    }

    pub(crate) fn from_env() -> io::Result<Self> {
        let Some(path) = std::env::var_os("NABS_DOCUMENTS_MAIL_FILE") else {
            return Ok(Self::default());
        };
        let text = std::fs::read_to_string(path)
            .map_err(|_| io::Error::other("Cannot read the Documents mail file"))?;
        Self::parse(&text)
    }

    /// The company's mailboxes when the file sets them; the file then wins over Administration.
    pub(crate) fn get(&self, tenant: Uuid, organization: Uuid) -> Option<Company> {
        self.0.get(&(tenant, organization)).cloned()
    }

    pub(crate) fn all(&self) -> Vec<Arc<Mailbox>> {
        self.0
            .values()
            .flat_map(|company| company.iter().cloned())
            .collect()
    }
}

/// What went wrong, in words an office user can act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MailError {
    Unreachable,
    Timeout,
    Secure,
    Login,
    Folder,
    Refused,
    Protocol,
}

impl MailError {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Unreachable => "The server could not be reached; check the host name and port",
            Self::Timeout => "The server did not answer in time",
            Self::Secure => {
                "The secure connection failed; check the TLS setting and the port, or the server certificate is not trusted"
            }
            Self::Login => "The server rejected the user name or password",
            Self::Folder => "The configured folder does not exist on the server",
            Self::Refused => "The server refused the message or a recipient",
            Self::Protocol => "The server answered in an unexpected way",
        }
    }
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send + fmt::Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + fmt::Debug> Io for T {}

fn tls_connector() -> TlsConnector {
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map(|builder| builder.with_root_certificates(roots).with_no_client_auth())
    .unwrap_or_else(|_| unreachable!("the ring provider supports the default protocol versions"));
    TlsConnector::from(Arc::new(config))
}

async fn tls<S: AsyncRead + AsyncWrite + Unpin>(
    host: &str,
    stream: S,
) -> Result<tokio_rustls::client::TlsStream<S>, MailError> {
    let name = ServerName::try_from(host.to_owned()).map_err(|_| MailError::Secure)?;
    timeout(CONNECT_TIMEOUT, tls_connector().connect(name, stream))
        .await
        .map_err(|_| MailError::Timeout)?
        .map_err(|_| MailError::Secure)
}

/// A folder name as IMAP writes it (RFC 3501, modified UTF-7): `Gelöschte Elemente` is
/// `Gel&APY-schte Elemente`. A name in ASCII stays as entered, so one already written that way
/// keeps working.
fn folder_name(name: &str) -> String {
    const UTF7: GeneralPurpose = GeneralPurpose::new(&alphabet::IMAP_MUTF7, NO_PAD);
    if name.is_ascii() {
        return name.to_owned();
    }
    let mut out = String::new();
    let mut rest = name;
    while !rest.is_empty() {
        let plain = rest.find(|c: char| !c.is_ascii()).unwrap_or(rest.len());
        out.push_str(&rest[..plain].replace('&', "&-"));
        rest = &rest[plain..];
        let coded = rest.find(|c: char| c.is_ascii()).unwrap_or(rest.len());
        if coded > 0 {
            let units: Vec<u8> = rest[..coded]
                .encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect();
            out.push_str(&format!("&{}-", UTF7.encode(units)));
        }
        rest = &rest[coded..];
    }
    out
}

fn imap_error(error: &ImapError) -> MailError {
    match error {
        ImapError::Io(error) if error.kind() == io::ErrorKind::InvalidData => MailError::Secure,
        ImapError::Io(_) | ImapError::ConnectionLost => MailError::Unreachable,
        _ => MailError::Protocol,
    }
}

/// An open, logged-in IMAP session on the configured folder.
pub(crate) struct Inbox(async_imap::Session<Box<dyn Io>>);

impl Inbox {
    pub(crate) async fn open(imap: &Imap) -> Result<Self, MailError> {
        timeout(COMMAND_TIMEOUT, Self::login(imap))
            .await
            .map_err(|_| MailError::Timeout)?
    }

    async fn login(imap: &Imap) -> Result<Self, MailError> {
        let tcp = timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect((imap.host.as_str(), imap.port)),
        )
        .await
        .map_err(|_| MailError::Timeout)?
        .map_err(|_| MailError::Unreachable)?;
        let (stream, greeted): (Box<dyn Io>, bool) = match imap.tls {
            Tls::None => (Box::new(tcp), false),
            Tls::Implicit => (Box::new(tls(&imap.host, tcp).await?), false),
            Tls::Starttls => {
                let mut client = async_imap::Client::new(tcp);
                greeting(&mut client).await?;
                client
                    .run_command_and_check_ok("STARTTLS", None)
                    .await
                    .map_err(|_| MailError::Secure)?;
                (Box::new(tls(&imap.host, client.into_inner()).await?), true)
            }
        };
        let mut client = async_imap::Client::new(stream);
        if !greeted {
            greeting(&mut client).await?;
        }
        let mut session =
            client
                .login(&imap.user, &imap.password.0)
                .await
                .map_err(|(error, _)| match error {
                    ImapError::No(_) | ImapError::Bad(_) => MailError::Login,
                    other => imap_error(&other),
                })?;
        session
            .select(folder_name(&imap.folder))
            .await
            .map_err(|error| match error {
                ImapError::No(_) | ImapError::Bad(_) => MailError::Folder,
                other => imap_error(&other),
            })?;
        Ok(Self(session))
    }

    /// UIDs of unread messages, oldest first.
    pub(crate) async fn unseen(&mut self) -> Result<Vec<u32>, MailError> {
        let session = &mut self.0;
        let found = timeout(COMMAND_TIMEOUT, session.uid_search("UNSEEN"))
            .await
            .map_err(|_| MailError::Timeout)?
            .map_err(|error| imap_error(&error))?;
        let mut uids: Vec<u32> = found.into_iter().collect();
        uids.sort_unstable();
        Ok(uids)
    }

    pub(crate) async fn size(&mut self, uid: u32) -> Result<Option<u32>, MailError> {
        let session = &mut self.0;
        let fetched = timeout(COMMAND_TIMEOUT, async {
            session
                .uid_fetch(uid.to_string(), "RFC822.SIZE")
                .await?
                .try_collect::<Vec<_>>()
                .await
        })
        .await
        .map_err(|_| MailError::Timeout)?
        .map_err(|error| imap_error(&error))?;
        Ok(fetched.iter().find_map(|fetch| fetch.size))
    }

    /// The raw message, without setting `\Seen`.
    pub(crate) async fn message(&mut self, uid: u32) -> Result<Option<Vec<u8>>, MailError> {
        let session = &mut self.0;
        let fetched = timeout(COMMAND_TIMEOUT, async {
            session
                .uid_fetch(uid.to_string(), "BODY.PEEK[]")
                .await?
                .try_collect::<Vec<_>>()
                .await
        })
        .await
        .map_err(|_| MailError::Timeout)?
        .map_err(|error| imap_error(&error))?;
        Ok(fetched
            .iter()
            .find_map(|fetch| fetch.body().map(<[u8]>::to_vec)))
    }

    /// Only the header block, without setting `\Seen`; for a message too large to take.
    pub(crate) async fn header(&mut self, uid: u32) -> Result<Option<Vec<u8>>, MailError> {
        let session = &mut self.0;
        let fetched = timeout(COMMAND_TIMEOUT, async {
            session
                .uid_fetch(uid.to_string(), "BODY.PEEK[HEADER]")
                .await?
                .try_collect::<Vec<_>>()
                .await
        })
        .await
        .map_err(|_| MailError::Timeout)?
        .map_err(|error| imap_error(&error))?;
        Ok(fetched
            .iter()
            .find_map(|fetch| fetch.header().map(<[u8]>::to_vec)))
    }

    pub(crate) async fn mark_seen(&mut self, uid: u32) -> Result<(), MailError> {
        let session = &mut self.0;
        timeout(COMMAND_TIMEOUT, async {
            session
                .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Seen)")
                .await?
                .try_collect::<Vec<_>>()
                .await
        })
        .await
        .map_err(|_| MailError::Timeout)?
        .map_err(|error| imap_error(&error))?;
        Ok(())
    }

    /// Moves the message with `message_id` to `trash`, creating that folder once if the server
    /// asks for it. `false` when the message is no longer in the folder (moved or deleted in the
    /// mail program). Without MOVE support it copies, flags `\Deleted` and expunges.
    pub(crate) async fn move_to_trash(
        &mut self,
        message_id: &str,
        trash: &str,
    ) -> Result<bool, MailError> {
        if message_id.is_empty()
            || message_id
                .chars()
                .any(|c| c.is_control() || matches!(c, '"' | '\\' | ' '))
        {
            return Ok(false);
        }
        let session = &mut self.0;
        let trash = &folder_name(trash);
        // With the angle brackets, so a longer Message-ID containing this one never matches.
        let query = format!("HEADER Message-ID \"<{message_id}>\"");
        let found = timeout(COMMAND_TIMEOUT, session.uid_search(&query))
            .await
            .map_err(|_| MailError::Timeout)?
            .map_err(|error| imap_error(&error))?;
        if found.is_empty() {
            return Ok(false);
        }
        let mut uids: Vec<u32> = found.into_iter().collect();
        uids.sort_unstable();
        let set = uids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        for attempt in 0..2 {
            let moved = timeout(COMMAND_TIMEOUT, session.uid_mv(&set, trash))
                .await
                .map_err(|_| MailError::Timeout)?;
            let error = match moved {
                Ok(()) => return Ok(true),
                Err(error) => error,
            };
            let copied = match error {
                ImapError::No(_) | ImapError::Bad(_) => {
                    timeout(COMMAND_TIMEOUT, session.uid_copy(&set, trash))
                        .await
                        .map_err(|_| MailError::Timeout)?
                }
                other => return Err(imap_error(&other)),
            };
            match copied {
                Ok(()) => {
                    timeout(COMMAND_TIMEOUT, async {
                        session
                            .uid_store(&set, "+FLAGS.SILENT (\\Deleted)")
                            .await?
                            .try_collect::<Vec<_>>()
                            .await?;
                        session.expunge().await?.try_collect::<Vec<_>>().await
                    })
                    .await
                    .map_err(|_| MailError::Timeout)?
                    .map_err(|error| imap_error(&error))?;
                    return Ok(true);
                }
                // The trash folder does not exist yet: create it once and try again.
                Err(ImapError::No(_)) if attempt == 0 => {
                    timeout(COMMAND_TIMEOUT, session.create(trash))
                        .await
                        .map_err(|_| MailError::Timeout)?
                        .map_err(|_| MailError::Folder)?;
                }
                Err(ImapError::No(_) | ImapError::Bad(_)) => return Err(MailError::Folder),
                Err(other) => return Err(imap_error(&other)),
            }
        }
        Err(MailError::Folder)
    }

    pub(crate) async fn close(mut self) {
        let _ = timeout(CONNECT_TIMEOUT, self.0.logout()).await;
    }
}

async fn greeting<T: AsyncRead + AsyncWrite + Unpin + Send + fmt::Debug>(
    client: &mut async_imap::Client<T>,
) -> Result<(), MailError> {
    match timeout(CONNECT_TIMEOUT, client.read_response()).await {
        Err(_) => Err(MailError::Timeout),
        Ok(Ok(Some(_))) => Ok(()),
        Ok(Ok(None)) => Err(MailError::Unreachable),
        Ok(Err(error)) if error.kind() == io::ErrorKind::InvalidData => Err(MailError::Secure),
        Ok(Err(_)) => Err(MailError::Unreachable),
    }
}

fn transport(smtp: &Smtp) -> Result<AsyncSmtpTransport<Tokio1Executor>, MailError> {
    let builder = match smtp.tls {
        Tls::Implicit => AsyncSmtpTransport::<Tokio1Executor>::relay(&smtp.host),
        Tls::Starttls => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&smtp.host),
        Tls::None => Ok(AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(
            &smtp.host,
        )),
    }
    .map_err(|_| MailError::Secure)?;
    let domain = smtp
        .from
        .rsplit_once('@')
        .map_or("localhost", |(_, domain)| domain);
    Ok(builder
        .port(smtp.port)
        .credentials(Credentials::new(smtp.user.clone(), smtp.password.0.clone()))
        .hello_name(ClientId::Domain(domain.to_owned()))
        .timeout(Some(Duration::from_secs(20)))
        .build())
}

fn smtp_error(error: &lettre::transport::smtp::Error) -> MailError {
    if error.is_timeout() {
        MailError::Timeout
    } else if error.is_tls() {
        MailError::Secure
    } else if let Some(code) = error.status() {
        match u16::from(code) {
            530 | 534 | 535 | 454 => MailError::Login,
            _ => MailError::Refused,
        }
    } else if error.is_client() {
        MailError::Login
    } else if error.is_response() {
        MailError::Protocol
    } else {
        MailError::Unreachable
    }
}

/// Connects and authenticates without sending anything.
async fn check_smtp(smtp: &Smtp) -> Result<(), MailError> {
    let transport = transport(smtp)?;
    match timeout(COMMAND_TIMEOUT, transport.test_connection()).await {
        Err(_) => Err(MailError::Timeout),
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => Err(MailError::Protocol),
        Ok(Err(error)) => Err(smtp_error(&error)),
    }
}

async fn check_imap(imap: &Imap) -> Result<(), MailError> {
    Inbox::open(imap).await?.close().await;
    Ok(())
}

/// Logs in to the servers the mailbox has.
pub(crate) async fn check(
    mailbox: &Mailbox,
) -> (Option<Result<(), MailError>>, Result<(), MailError>) {
    let inbox = async {
        match &mailbox.imap {
            Some(imap) => Some(check_imap(imap).await),
            None => None,
        }
    };
    tokio::join!(inbox, check_smtp(&mailbox.smtp))
}

pub(crate) async fn send(
    smtp: &Smtp,
    from: Address,
    to: Vec<Address>,
    message: &[u8],
) -> Result<(), MailError> {
    let envelope = Envelope::new(Some(from), to).map_err(|_| MailError::Refused)?;
    let transport = transport(smtp)?;
    match timeout(COMMAND_TIMEOUT, transport.send_raw(&envelope, message)).await {
        Err(_) => Err(MailError::Timeout),
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(smtp_error(&error)),
    }
}

/// One attachment of an outgoing message.
pub(crate) struct Part<'a> {
    pub(crate) file_name: &'a str,
    pub(crate) media_type: &'a str,
    pub(crate) bytes: &'a [u8],
}

pub(crate) struct Outgoing<'a> {
    pub(crate) from: &'a str,
    pub(crate) to: &'a [String],
    pub(crate) subject: &'a str,
    pub(crate) text: &'a str,
    pub(crate) message_id: &'a str,
    /// The message this one answers, with angle brackets; it keeps the conversation together.
    pub(crate) in_reply_to: Option<&'a str>,
    /// The conversation so far, oldest first, with angle brackets.
    pub(crate) references: &'a [String],
    pub(crate) date: &'a str,
    pub(crate) attachments: &'a [Part<'a>],
}

fn base64_lines(bytes: &[u8], out: &mut String) {
    let encoded = STANDARD.encode(bytes);
    for chunk in encoded.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push_str("\r\n");
    }
}

/// RFC 2047 encoded words of at most 45 input bytes, split on character boundaries.
fn header_text(value: &str) -> String {
    if value.is_ascii() {
        return value.to_owned();
    }
    let mut words = Vec::new();
    let mut start = 0;
    let mut end = 0;
    for (index, ch) in value.char_indices() {
        if index + ch.len_utf8() - start > 45 {
            words.push(&value[start..end]);
            start = end;
        }
        end = index + ch.len_utf8();
    }
    words.push(&value[start..end]);
    words
        .iter()
        .map(|word| format!("=?UTF-8?B?{}?=", STANDARD.encode(word)))
        .collect::<Vec<_>>()
        .join("\r\n ")
}

/// RFC 2231 file name, percent-encoded so any name survives transport.
fn file_name_param(name: &str) -> String {
    let mut out = String::from("UTF-8''");
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b".-_".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A plain-text message with attachments as `multipart/mixed`; inputs are already validated
/// to hold no line breaks in header fields.
pub(crate) fn compose(mail: &Outgoing<'_>) -> Vec<u8> {
    let boundary = format!("nabs-{}", Uuid::new_v4().simple());
    let mut out = format!(
        "From: {}\r\nTo: {}\r\nSubject: {}\r\nDate: {}\r\nMessage-ID: {}\r\n",
        mail.from,
        mail.to.join(", "),
        header_text(mail.subject),
        mail.date,
        mail.message_id,
    );
    if let Some(parent) = mail.in_reply_to {
        out.push_str(&format!("In-Reply-To: {parent}\r\n"));
    }
    if !mail.references.is_empty() {
        out.push_str(&format!(
            "References: {}\r\n",
            mail.references.join("\r\n ")
        ));
    }
    out.push_str(&format!(
        "MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n\
         --{boundary}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n"
    ));
    base64_lines(
        mail.text
            .replace("\r\n", "\n")
            .replace('\n', "\r\n")
            .as_bytes(),
        &mut out,
    );
    for part in mail.attachments {
        out.push_str(&format!(
            "--{boundary}\r\nContent-Type: {}\r\nContent-Disposition: attachment; filename*={}\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n",
            part.media_type,
            file_name_param(part.file_name),
        ));
        base64_lines(part.bytes, &mut out);
    }
    out.push_str(&format!("--{boundary}--\r\n"));
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAILBOX: &str = r#"[{"tenant_id":"00000000-0000-4000-8000-000000000001",
        "organization_id":"00000000-0000-4000-8000-000000000002",
        "imap":{"host":"imap.example.test","port":993,"tls":"tls","user":"buyer","password":"synthetic-secret"},
        "smtp":{"host":"smtp.example.test","port":465,"tls":"tls","user":"buyer","password":"synthetic-secret","from":"buyer@example.test"}}]"#;

    #[test]
    fn loads_mailboxes_and_never_prints_the_password() {
        let boxes = Mailboxes::parse(MAILBOX).expect("valid");
        let all = boxes.all();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].imap.as_ref().expect("inbox").folder, "INBOX");
        let printed = format!("{:?}", all[0]);
        assert!(!printed.contains("synthetic-secret") && printed.contains("<redacted>"));
        assert!(Mailboxes::parse("  \n").expect("empty").all().is_empty());
    }

    #[test]
    fn writes_folder_names_as_the_mail_server_expects_them() {
        for (name, written) in [
            ("INBOX", "INBOX"),
            ("Gelöschte Elemente", "Gel&APY-schte Elemente"),
            ("Gel&APY-schte Elemente", "Gel&APY-schte Elemente"),
            ("Aufträge & Übriges", "Auftr&AOQ-ge &- &ANw-briges"),
            ("mail/台北/日本語", "mail/&U,BTFw-/&ZeVnLIqe-"),
        ] {
            assert_eq!(folder_name(name), written);
        }
    }

    #[test]
    fn reads_several_mailboxes_with_purposes_and_the_earlier_form() {
        let boxes = Mailboxes::parse(MAILBOX).expect("earlier form");
        let only = &boxes.all()[0];
        assert_eq!(only.id, DEFAULT_ID);
        assert_eq!(only.purposes, Purpose::ALL);
        assert_eq!(only.imap.as_ref().expect("inbox").trash_folder, "Trash");
        let endpoint = |user: &str| {
            format!(
                r#""imap":{{"host":"imap.example.test","port":993,"tls":"tls","user":"{user}","password":"synthetic-secret","trash_folder":"Papierkorb"}},
                "smtp":{{"host":"smtp.example.test","port":465,"tls":"tls","user":"{user}","password":"synthetic-secret","from":"{user}@example.test"}}"#
            )
        };
        let file = format!(
            r#"[{{"tenant_id":"00000000-0000-4000-8000-000000000001",
            "organization_id":"00000000-0000-4000-8000-000000000002","mailboxes":[
            {{"id":"einkauf","purposes":["purchasing","invoices_in"],{}}},
            {{"id":"info","name":"Info","purposes":["general"],"enabled":false,{}}}]}}]"#,
            endpoint("einkauf"),
            endpoint("info")
        );
        let boxes = Mailboxes::parse(&file).expect("new form");
        let company = boxes
            .get(
                Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0001),
                Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0002),
            )
            .expect("company");
        assert_eq!(company.len(), 2);
        assert_eq!(
            company[0].purposes,
            [Purpose::Purchasing, Purpose::InvoicesIn]
        );
        assert_eq!(
            company[0].imap.as_ref().expect("inbox").trash_folder,
            "Papierkorb"
        );
        assert!(!company[1].enabled);
        let chosen = |purpose| choose(&company, purpose).map(|mailbox| mailbox.id.clone());
        assert_eq!(
            chosen(Some(Purpose::Purchasing)).as_deref(),
            Some("einkauf")
        );
        // No enabled sales or general mailbox: purchasing does not send for sales.
        assert_eq!(chosen(Some(Purpose::Sales)), None);
        assert_eq!(chosen(None).as_deref(), Some("einkauf"));
        assert_eq!(
            fallback_purposes(&company),
            [
                Purpose::Sales,
                Purpose::InvoicesOut,
                Purpose::Service,
                Purpose::General
            ]
        );
        // Without a system account the general mailbox sends, and here it is switched off.
        assert_eq!(chosen(Some(Purpose::System)), None);
        let smtp = r#""smtp":{"host":"smtp.example.test","port":465,"tls":"tls","user":"noreply","password":"synthetic-secret","from":"noreply@example.test"}"#;
        let system = file.replace(
            r#""mailboxes":["#,
            &format!(r#""mailboxes":[{{"id":"system","purposes":["system"],{smtp}}},"#),
        );
        let boxes = Mailboxes::parse(&system).expect("system account without an inbox");
        let with_system = boxes.0.values().next().expect("company");
        let chosen = |purpose| choose(with_system, purpose).map(|mailbox| mailbox.id.clone());
        assert_eq!(chosen(Some(Purpose::System)).as_deref(), Some("system"));
        assert_eq!(chosen(Some(Purpose::Sales)), None);
        assert_eq!(chosen(None).as_deref(), Some("einkauf"));

        for bad in [
            // Only the system account goes without an inbox, and it carries nothing else.
            system.replace(r#"["system"]"#, r#"["sales"]"#),
            system.replace(r#"["system"]"#, r#"["system","sales"]"#),
            file.replace(r#""id":"info""#, r#""id":"einkauf""#),
            file.replace(r#"["general"]"#, "[]"),
            file.replace(r#""id":"info""#, r#""id":"Info Box""#),
            file.replace(r#""purposes":["general"]"#, r#""purposes":["marketing"]"#),
        ] {
            assert!(Mailboxes::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_bad_files_without_quoting_them() {
        let twice = format!("[{0},{0}]", &MAILBOX[1..MAILBOX.len() - 1]);
        for bad in [
            MAILBOX.replace(
                "\"tls\":\"tls\",\"user\":\"buyer\",\"password\":\"synthetic-secret\"}",
                "\"tls\":\"tls\",\"user\":\"buyer\",\"password\":\"\"}",
            ),
            MAILBOX.replace("buyer@example.test", "not an address"),
            MAILBOX.replace("imap.example.test", "imap example"),
            MAILBOX.replace("\"port\":993", "\"port\":0"),
            MAILBOX.replace("\"tls\":\"tls\"", "\"tls\":\"maybe\""),
            MAILBOX.replace("\"user\":\"buyer\",", "\"user\":\"buyer\",\"extra\":1,"),
            twice,
            "{\"password\":\"synthetic-secret\"".to_owned(),
        ] {
            let error = Mailboxes::parse(&bad).expect_err(&bad).to_string();
            assert!(!error.contains("synthetic-secret"), "{error}");
        }
    }

    #[test]
    fn composes_a_mime_message_with_encoded_subject_and_attachment() {
        let to = ["kunde@example.test".to_owned()];
        let bytes = compose(&Outgoing {
            from: "buyer@example.test",
            to: &to,
            subject: "Angebot SQ-1001 für Müller",
            text: "Guten Tag,\nanbei das Angebot.",
            message_id: "<synthetic@example.test>",
            in_reply_to: Some("<parent@supplier.example>"),
            references: &[
                "<root@example.test>".to_owned(),
                "<parent@supplier.example>".to_owned(),
            ],
            date: "Tue, 15 Dec 2026 10:00:00 +0000",
            attachments: &[Part {
                file_name: "Angebot SQ-1001.pdf",
                media_type: "application/pdf",
                bytes: b"%PDF-1.4 synthetic",
            }],
        });
        let message = mail_parser::MessageParser::new()
            .parse(&bytes)
            .expect("parses");
        assert_eq!(message.subject(), Some("Angebot SQ-1001 für Müller"));
        assert_eq!(message.message_id(), Some("synthetic@example.test"));
        assert_eq!(
            message.in_reply_to().and_then(|ids| ids.first()),
            Some("parent@supplier.example")
        );
        assert_eq!(
            message
                .references()
                .map(|ids| ids.iter().collect::<Vec<_>>()),
            Some(vec!["root@example.test", "parent@supplier.example"])
        );
        assert_eq!(
            message.body_text(0).as_deref(),
            Some("Guten Tag,\r\nanbei das Angebot.")
        );
        let attachment = message.attachments().next().expect("attachment");
        assert_eq!(attachment.attachment_name(), Some("Angebot SQ-1001.pdf"));
        assert_eq!(&*attachment.decoded(), b"%PDF-1.4 synthetic");
        let long = "ä".repeat(100);
        assert!(
            header_text(&long)
                .split("\r\n ")
                .all(|word| word.len() <= 75)
        );
    }
}
