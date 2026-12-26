//! Supplier invoices: receive an e-invoice (upload or mail attachment), check it against the
//! purchase order and the goods receipt, and let a person approve or dispute it.
use super::{
    Api, LOOKUP_TIMEOUT, SAVE_TIMEOUT, actor_name, authorize, before, bounded, canonical_identity,
    order_purchasing_http::{bearer, id, today},
};
use crate::{
    Scope,
    documents_owner::DocumentsOwner,
    order_purchasing::store::{PurchaseOrder, Selection as OrderSelection},
    supplier_invoices::{
        self, CheckState,
        einvoice::{self, DocumentKind, Invoice, MAX_PDF_BYTES},
        store::{
            Decision, Failure, File, MAX_PAGE, Payment, Received, Record, Selection, Source,
            Status, Step, Store,
        },
    },
};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, Path, Query, State, rejection::JsonRejection, rejection::QueryRejection,
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use jiff::civil::Date;
use mongodb::bson::DateTime;
use nabs_owner_http::problem::Problem;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::time::Instant;
use uuid::Uuid;

const READ_PERMISSION: &str = "procurement.supplier-invoice.read";
const RECEIVE_PERMISSION: &str = "procurement.supplier-invoice.receive";
const DECIDE_PERMISSION: &str = "procurement.supplier-invoice.approve";
const COMMAND_LIMIT: usize = 4 * 1024;
const MAX_REASON: usize = 500;
const MAX_FILE_NAME: usize = 200;

#[derive(Clone)]
pub(super) struct Invoices {
    store: Store,
    documents: Option<Arc<DocumentsOwner>>,
}

pub(super) fn routes(
    store: Store,
    documents: Option<Arc<DocumentsOwner>>,
    intake: Option<Arc<MailIntakeKey>>,
) -> Router<Api> {
    let invoices = Invoices { store, documents };
    let internal = match intake {
        Some(key) => Router::<Api>::new()
            .route(
                MAIL_INTAKE_PATH,
                post(from_mail_intake)
                    .layer(DefaultBodyLimit::max(MAX_PDF_BYTES * 4 / 3 + COMMAND_LIMIT)),
            )
            .layer(Extension(key)),
        None => Router::<Api>::new(),
    };
    Router::new()
        .merge(internal)
        .route(
            "/v1/procurement/supplier-invoices",
            get(list)
                .post(upload)
                .layer(DefaultBodyLimit::max(MAX_PDF_BYTES)),
        )
        .route(
            "/v1/procurement/supplier-invoices/from-mail",
            post(from_mail).layer(DefaultBodyLimit::max(COMMAND_LIMIT)),
        )
        .route(
            "/v1/procurement/supplier-invoices/attention-today",
            get(attention),
        )
        .route("/v1/procurement/supplier-invoices/{id}", get(read))
        .route(
            "/v1/procurement/supplier-invoices/by-number/{number}",
            get(read_by_number),
        )
        .route(
            "/v1/procurement/supplier-invoices/{id}/original",
            get(original),
        )
        .route(
            "/v1/procurement/supplier-invoices/{id}/approval",
            post(approve).layer(DefaultBodyLimit::max(COMMAND_LIMIT)),
        )
        .route(
            "/v1/procurement/supplier-invoices/{id}/dispute",
            post(dispute).layer(DefaultBodyLimit::max(COMMAND_LIMIT)),
        )
        .route(
            "/v1/procurement/supplier-invoices/{id}/payment",
            post(pay).layer(DefaultBodyLimit::max(COMMAND_LIMIT)),
        )
        .layer(Extension(invoices))
}

impl From<Failure> for StatusCode {
    fn from(error: Failure) -> Self {
        match error {
            Failure::NotFound => Self::NOT_FOUND,
            Failure::Conflict => Self::CONFLICT,
            Failure::Unavailable => Self::SERVICE_UNAVAILABLE,
        }
    }
}

fn problem(status: StatusCode, detail: impl Into<String>) -> Response {
    Problem::new(status).with_detail(detail).into_response()
}

/// The verified actor in a canonical scope, with `permission`.
fn identity(api: &Api, headers: &HeaderMap, permission: &str) -> Result<(Scope, Step), StatusCode> {
    let identity = canonical_identity(authorize(&api.auth, headers, permission)?, headers)?;
    let actor_name = actor_name(&api.auth, headers, permission)?;
    Ok((
        identity.into(),
        Step {
            at: DateTime::now(),
            actor_id: identity.actor,
            actor_name,
        },
    ))
}

// --- views -------------------------------------------------------------------

#[derive(Serialize)]
struct StepView {
    at: String,
    actor_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    actor_name: Option<String>,
}

impl From<&Step> for StepView {
    fn from(step: &Step) -> Self {
        Self {
            at: step.at.try_to_rfc3339_string().unwrap_or_default(),
            actor_id: step.actor_id,
            actor_name: step.actor_name.clone(),
        }
    }
}

#[derive(Serialize)]
struct DecisionView {
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    accepted_deviations: Vec<String>,
    #[serde(flatten)]
    step: StepView,
}

#[derive(Serialize)]
struct PaymentView {
    paid_on: String,
    #[serde(flatten)]
    step: StepView,
}

#[derive(Serialize)]
struct View {
    id: Uuid,
    revision: i32,
    status: Status,
    /// Approved, not paid, and the due date has passed.
    overdue: bool,
    source: Source,
    file: File,
    invoice: Invoice,
    check: supplier_invoices::Check,
    received: StepView,
    decision: Option<DecisionView>,
    payment: Option<PaymentView>,
}

impl View {
    fn of(record: &Record, today: Date) -> Self {
        let today = today.to_string();
        Self {
            id: record.id,
            revision: record.revision,
            status: record.status,
            // Nobody has to pay a credit note.
            overdue: record.status == Status::Approved
                && record.invoice.kind == DocumentKind::Invoice
                && record
                    .invoice
                    .due_date
                    .as_deref()
                    .is_some_and(|due| due < today.as_str()),
            source: record.source.clone(),
            file: record.file.clone(),
            invoice: record.invoice.clone(),
            check: record.check.clone(),
            received: (&record.received).into(),
            decision: record.decision.as_ref().map(|decision| DecisionView {
                status: decision.status,
                reason: decision.reason.clone(),
                accepted_deviations: decision.accepted_deviations.clone(),
                step: (&decision.step).into(),
            }),
            payment: record.payment.as_ref().map(|payment| PaymentView {
                paid_on: payment.paid_on.clone(),
                step: (&payment.step).into(),
            }),
        }
    }
}

fn view(status: StatusCode, record: &Record) -> Response {
    (status, Json(View::of(record, today()))).into_response()
}

// --- receiving -----------------------------------------------------------------

/// The issued purchase order an invoice names, if there is one with that number.
async fn named_order(
    api: &Api,
    scope: Scope,
    invoice: &Invoice,
) -> Result<Option<PurchaseOrder>, StatusCode> {
    let Some(number) = invoice
        .order_reference
        .as_deref()
        .and_then(supplier_invoices::order_number)
    else {
        return Ok(None);
    };
    let selection = OrderSelection {
        sales_order_id: None,
        supplier_id: None,
        state: None,
        overdue: false,
        unconfirmed: false,
        purchase_order_number: Some(number),
        sku: None,
        ids: None,
        after: None,
        limit: 1,
    };
    let mut orders = api
        .order_purchases
        .list(scope, &selection, today())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(orders.drain(..).next())
}

async fn checked(
    api: &Api,
    store: &Store,
    scope: Scope,
    invoice: &Invoice,
    except: Option<Uuid>,
    bearer: Option<&HeaderValue>,
) -> Result<supplier_invoices::Check, StatusCode> {
    let order = named_order(api, scope, invoice).await?;
    let elsewhere = match &order {
        Some(order) => {
            store
                .invoiced_elsewhere(scope, order.purchase_order_id, except)
                .await?
        }
        None => Default::default(),
    };
    let mut check = supplier_invoices::check(invoice, order.as_ref(), &elsewhere);
    check.addressed_to(invoice, &api.letterheads.addressees(bearer, scope).await?);
    Ok(check)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, bytes))
}

/// A file to receive and where it came from.
struct Incoming {
    source: Source,
    file_name: Option<String>,
    bytes: Vec<u8>,
    /// Who hands it in; none for the mail intake.
    bearer: Option<HeaderValue>,
}

async fn receive(
    api: Api,
    store: Store,
    (scope, step): (Scope, Step),
    incoming: Incoming,
    deadline: Instant,
) -> Result<Response, StatusCode> {
    let Incoming {
        source,
        file_name,
        bytes,
        bearer,
    } = incoming;
    let (bytes, parsed) = tokio::task::spawn_blocking(move || {
        let parsed = einvoice::xml_of(&bytes).and_then(|xml| einvoice::parse(&xml));
        (bytes, parsed)
    })
    .await
    .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    let invoice = match parsed {
        Ok(invoice) => invoice,
        Err(refusal) => return Ok(problem(StatusCode::UNPROCESSABLE_ENTITY, refusal.detail())),
    };
    before(deadline)?;
    let check = checked(&api, &store, scope, &invoice, None, bearer.as_ref()).await?;
    let pdf = bytes.starts_with(b"%PDF-");
    let record = Record {
        id: Uuid::new_v4(),
        tenant_id: scope.tenant_id.to_string(),
        organization_id: scope.organization_id.to_string(),
        schema_version: 1,
        revision: 1,
        status: match check.state {
            CheckState::Matched => Status::Matched,
            CheckState::Exception => Status::Exception,
        },
        source,
        file: File {
            file_name: file_name.unwrap_or_else(|| {
                format!("{}.{}", invoice.number, if pdf { "pdf" } else { "xml" })
            }),
            media_type: if pdf {
                "application/pdf"
            } else {
                "application/xml"
            }
            .into(),
            size_bytes: i64::try_from(bytes.len()).map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?,
            sha256: sha256_hex(&bytes),
        },
        duplicate_key: supplier_invoices::duplicate_key(&invoice),
        purchase_order_id: check
            .purchase_order
            .as_ref()
            .map(|order| order.purchase_order_id),
        invoice,
        check,
        received: step,
        decision: None,
        payment: None,
    };
    before(deadline)?;
    Ok(match store.receive(scope, record, bytes).await? {
        Received::Created(record) => view(StatusCode::CREATED, &record),
        Received::Again(record) => view(StatusCode::OK, &record),
        Received::Duplicate(record) => problem(
            StatusCode::CONFLICT,
            format!(
                "Invoice {} from {} was already received as supplier invoice {}",
                record.invoice.number, record.invoice.seller.name, record.id
            ),
        ),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadQuery {
    file_name: Option<String>,
}

/// The XML e-invoice or ZUGFeRD/Factur-X PDF as the request body.
async fn upload(
    State(api): State<Api>,
    Extension(invoices): Extension<Invoices>,
    headers: HeaderMap,
    query: Result<Query<UploadQuery>, QueryRejection>,
    body: Bytes,
) -> Result<Response, StatusCode> {
    let (scope, step) = identity(&api, &headers, RECEIVE_PERMISSION)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let media_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_ascii_lowercase());
    if !matches!(
        media_type.as_deref(),
        Some("application/xml" | "text/xml" | "application/pdf")
    ) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let file_name = query
        .file_name
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    if file_name.as_deref().is_some_and(|name| {
        name.chars().count() > MAX_FILE_NAME || name.chars().any(char::is_control)
    }) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if body.is_empty() {
        return Ok(problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The file is empty",
        ));
    }
    let bearer: HeaderValue = bearer(&headers)?;
    let deadline = Instant::now() + SAVE_TIMEOUT;
    let store = invoices.store.clone();
    bounded(&api.operations.clone(), deadline, async move {
        let incoming = Incoming {
            source: Source::Upload,
            file_name,
            bytes: body.to_vec(),
            bearer: Some(bearer),
        };
        receive(api, store, (scope, step), incoming, deadline).await
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FromMail {
    mail_id: Uuid,
    attachment_index: u32,
}

/// An accepted attachment of a received mail, read from Documents with the caller's
/// credentials, who therefore also needs `documents.mail.read`.
async fn from_mail(
    State(api): State<Api>,
    Extension(invoices): Extension<Invoices>,
    headers: HeaderMap,
    body: Result<Json<FromMail>, JsonRejection>,
) -> Result<Response, StatusCode> {
    let (scope, step) = identity(&api, &headers, RECEIVE_PERMISSION)?;
    let Json(command) = body.map_err(|_| StatusCode::BAD_REQUEST)?;
    if command.mail_id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let documents = invoices
        .documents
        .clone()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let bearer: HeaderValue = bearer(&headers)?;
    let deadline = Instant::now() + SAVE_TIMEOUT;
    let store = invoices.store.clone();
    bounded(&api.operations.clone(), deadline, async move {
        let (_, bytes) = documents
            .mail_attachment(
                scope,
                &bearer,
                command.mail_id,
                command.attachment_index,
                &["application/xml", "application/pdf"],
                MAX_PDF_BYTES,
            )
            .await?;
        before(deadline)?;
        let source = Source::Mail {
            mail_id: command.mail_id,
            attachment_index: command.attachment_index,
        };
        let incoming = Incoming {
            source,
            file_name: None,
            bytes,
            bearer: Some(bearer),
        };
        receive(api, store, (scope, step), incoming, deadline).await
    })
    .await
}

// --- automatic intake from Documents ---------------------------------------------

/// Documents hands an e-invoice attachment of a received mail over here when the mail arrived in
/// a mailbox for supplier invoices, without a person and so without a user token.
pub(crate) const MAIL_INTAKE_PATH: &str = "/internal/v1/procurement/supplier-invoices/from-mail";
const MAIL_INTAKE_KEY_FILE: &str = "NABS_PROCUREMENT_MAIL_INTAKE_KEY_FILE";
const MAIL_INTAKE_SIGNATURE: &str = "x-nabs-mail-intake-signature";
/// The actor of invoices received this way; it is no person and holds no permission.
pub(crate) const MAIL_INTAKE_ACTOR: Uuid =
    Uuid::from_u128(0x6d61_696c_2d69_4e74_8b61_6b65_0000_0001);

/// The key Documents and Procurement share for this one route (32 bytes, the same file on both
/// sides). Each request is signed over its company, mail, attachment and the file's checksum, so
/// a signature cannot be reused for another company or another file, and the key never travels.
pub(crate) struct MailIntakeKey(ring::hmac::Key);

impl MailIntakeKey {
    pub(crate) fn from_env() -> std::io::Result<Option<Self>> {
        let Some(path) = std::env::var_os(MAIL_INTAKE_KEY_FILE) else {
            return Ok(None);
        };
        let bytes = std::fs::read(path).map_err(|_| {
            std::io::Error::other("Cannot read the Procurement mail intake key file")
        })?;
        if bytes.len() != 32 {
            return Err(std::io::Error::other(
                "The Procurement mail intake key file must hold exactly 32 bytes",
            ));
        }
        Ok(Some(Self(ring::hmac::Key::new(
            ring::hmac::HMAC_SHA256,
            &bytes,
        ))))
    }

    #[cfg(test)]
    fn new(bytes: &[u8]) -> Self {
        Self(ring::hmac::Key::new(ring::hmac::HMAC_SHA256, bytes))
    }

    fn verify(&self, command: &MailIntake, sha256: &str, signature: &str) -> bool {
        hex::decode(signature).is_ok_and(|tag| {
            ring::hmac::verify(&self.0, intake_message(command, sha256).as_bytes(), &tag).is_ok()
        })
    }
}

/// What is signed; Documents builds the same text.
fn intake_message(command: &MailIntake, sha256: &str) -> String {
    format!(
        "nabs-mail-intake-v1\n{}\n{}\n{}\n{}\n{sha256}",
        command.tenant_id, command.organization_id, command.mail_id, command.attachment_index
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MailIntake {
    tenant_id: Uuid,
    organization_id: Uuid,
    mail_id: Uuid,
    attachment_index: u32,
    #[serde(default)]
    file_name: Option<String>,
    /// The attachment's bytes, base64.
    content: String,
}

async fn from_mail_intake(
    State(api): State<Api>,
    Extension(invoices): Extension<Invoices>,
    Extension(key): Extension<Arc<MailIntakeKey>>,
    headers: HeaderMap,
    body: Result<Json<MailIntake>, JsonRejection>,
) -> Result<Response, StatusCode> {
    use base64::Engine;
    let Json(command) = body.map_err(|_| StatusCode::BAD_REQUEST)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(command.content.as_bytes())
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let signature = headers
        .get(MAIL_INTAKE_SIGNATURE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !key.verify(&command, &sha256_hex(&bytes), signature) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if command.tenant_id.is_nil() || command.organization_id.is_nil() || command.mail_id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if bytes.is_empty() || bytes.len() > MAX_PDF_BYTES {
        return Ok(problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The file is empty or too large",
        ));
    }
    let file_name = command
        .file_name
        .as_deref()
        .map(str::trim)
        .filter(|name| {
            !name.is_empty()
                && name.chars().count() <= MAX_FILE_NAME
                && !name.chars().any(char::is_control)
        })
        .map(str::to_owned);
    let scope = Scope {
        tenant_id: command.tenant_id,
        organization_id: command.organization_id,
    };
    let step = Step {
        at: DateTime::now(),
        actor_id: MAIL_INTAKE_ACTOR,
        actor_name: Some("Mail intake".into()),
    };
    let deadline = Instant::now() + SAVE_TIMEOUT;
    let store = invoices.store.clone();
    bounded(&api.operations.clone(), deadline, async move {
        let incoming = Incoming {
            source: Source::Mail {
                mail_id: command.mail_id,
                attachment_index: command.attachment_index,
            },
            file_name,
            bytes,
            bearer: None,
        };
        receive(api, store, (scope, step), incoming, deadline).await
    })
    .await
}

// --- reading -------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    status: Option<Status>,
    purchase_order_id: Option<String>,
    supplier_id: Option<String>,
    after: Option<String>,
    limit: Option<i64>,
}

#[derive(Serialize)]
struct Page {
    items: Vec<View>,
    next_cursor: Option<String>,
}

fn cursor(record: &Record) -> String {
    format!("{}_{}", record.received.at.timestamp_millis(), record.id)
}

fn parse_cursor(value: &str) -> Result<(DateTime, Uuid), StatusCode> {
    let (millis, id_text) = value.split_once('_').ok_or(StatusCode::BAD_REQUEST)?;
    let millis: i64 = millis.parse().map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok((DateTime::from_millis(millis), id(id_text)?))
}

/// Newest first. Filters: `status`, `purchase_order_id`, `supplier_id`.
async fn list(
    State(api): State<Api>,
    Extension(invoices): Extension<Invoices>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Page>, StatusCode> {
    let (scope, _) = identity(&api, &headers, READ_PERMISSION)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let limit = query.limit.unwrap_or(20);
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let selection = Selection {
        status: query.status,
        purchase_order_id: query.purchase_order_id.as_deref().map(id).transpose()?,
        supplier_id: query.supplier_id.as_deref().map(id).transpose()?,
        before: query.after.as_deref().map(parse_cursor).transpose()?,
        limit,
    };
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let mut records = invoices.store.list(scope, &selection).await?;
            let more = records.len() > limit as usize;
            records.truncate(limit as usize);
            let next_cursor = records.last().filter(|_| more).map(cursor);
            let today = today();
            Ok(Json(Page {
                items: records
                    .iter()
                    .map(|record| View::of(record, today))
                    .collect(),
                next_cursor,
            }))
        },
    )
    .await
}

#[derive(Serialize)]
struct Attention {
    /// Received and not decided yet.
    to_check: u64,
    /// Of those, the ones with deviations.
    exceptions: u64,
    /// Approved, not paid, past their due date.
    overdue: u64,
}

/// For the Today view: what waits for a decision and what is overdue.
async fn attention(
    State(api): State<Api>,
    Extension(invoices): Extension<Invoices>,
    headers: HeaderMap,
) -> Result<Json<Attention>, StatusCode> {
    let (scope, _) = identity(&api, &headers, READ_PERMISSION)?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let (to_check, exceptions, overdue) = invoices
                .store
                .attention(scope, &today().to_string())
                .await?;
            Ok(Json(Attention {
                to_check,
                exceptions,
                overdue,
            }))
        },
    )
    .await
}

async fn read(
    State(api): State<Api>,
    Extension(invoices): Extension<Invoices>,
    headers: HeaderMap,
    Path(invoice): Path<String>,
) -> Result<Response, StatusCode> {
    let (scope, _) = identity(&api, &headers, READ_PERMISSION)?;
    let invoice = id(&invoice)?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            Ok(view(
                StatusCode::OK,
                &invoices.store.get(scope, invoice).await?,
            ))
        },
    )
    .await
}

/// The invoice with this supplier invoice number, read like the read by ID. Two suppliers can
/// use the same number: then nothing is selected (409).
async fn read_by_number(
    State(api): State<Api>,
    Extension(invoices): Extension<Invoices>,
    headers: HeaderMap,
    Path(number): Path<String>,
) -> Result<Response, StatusCode> {
    let (scope, _) = identity(&api, &headers, READ_PERMISSION)?;
    if number.trim().is_empty()
        || number.chars().count() > 100
        || number.chars().any(char::is_control)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let mut found = invoices.store.by_number(scope, &number).await?;
            match found.len() {
                0 => Err(StatusCode::NOT_FOUND),
                1 => Ok(view(StatusCode::OK, &found.remove(0))),
                _ => Err(StatusCode::CONFLICT),
            }
        },
    )
    .await
}

/// The file as received, unchanged; always a download.
async fn original(
    State(api): State<Api>,
    Extension(invoices): Extension<Invoices>,
    headers: HeaderMap,
    Path(invoice): Path<String>,
) -> Result<Response, StatusCode> {
    let (scope, _) = identity(&api, &headers, READ_PERMISSION)?;
    let invoice = id(&invoice)?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let record = invoices.store.get(scope, invoice).await?;
            let bytes = invoices.store.original(scope, invoice).await?;
            if sha256_hex(&bytes) != record.file.sha256 {
                tracing::error!("A stored supplier invoice failed its integrity check");
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            let name: String = record
                .file
                .file_name
                .chars()
                .map(|ch| {
                    if ch.is_ascii_alphanumeric() || "._-".contains(ch) {
                        ch
                    } else {
                        '_'
                    }
                })
                .collect();
            let mut response = (StatusCode::OK, bytes).into_response();
            let map = response.headers_mut();
            map.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_str(&record.file.media_type)
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            );
            map.insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&format!("attachment; filename=\"{name}\""))
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            );
            map.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            map.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("default-src 'none'; sandbox"),
            );
            Ok(response)
        },
    )
    .await
}

// --- decisions -----------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approve {
    expected_revision: i32,
    /// Required when the check finds deviations: the approver accepts them as they are.
    #[serde(default)]
    accept_deviations: bool,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dispute {
    expected_revision: i32,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pay {
    expected_revision: i32,
    paid_on: String,
}

fn reason(value: Option<String>, required: bool) -> Result<Option<String>, StatusCode> {
    let value = value
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    match &value {
        None if required => Err(StatusCode::BAD_REQUEST),
        Some(text)
            if text.chars().count() > MAX_REASON
                || text.chars().any(|ch| ch.is_control() && ch != '\n') =>
        {
            Err(StatusCode::BAD_REQUEST)
        }
        _ => Ok(value),
    }
}

/// Loads the invoice for a decision at `expected_revision`, or answers a replay.
async fn current(
    store: &Store,
    scope: Scope,
    invoice: Uuid,
    expected_revision: i32,
) -> Result<Record, StatusCode> {
    let record = store.get(scope, invoice).await?;
    if record.revision != expected_revision {
        return Err(StatusCode::CONFLICT);
    }
    Ok(record)
}

async fn approve(
    State(api): State<Api>,
    Extension(invoices): Extension<Invoices>,
    headers: HeaderMap,
    Path(invoice): Path<String>,
    body: Result<Json<Approve>, JsonRejection>,
) -> Result<Response, StatusCode> {
    let (scope, step) = identity(&api, &headers, DECIDE_PERMISSION)?;
    let invoice = id(&invoice)?;
    let Json(command) = body.map_err(|_| StatusCode::BAD_REQUEST)?;
    let note = reason(command.reason, false)?;
    let bearer: HeaderValue = bearer(&headers)?;
    let deadline = Instant::now() + SAVE_TIMEOUT;
    bounded(&api.operations.clone(), deadline, async move {
        let store = invoices.store.clone();
        let record = store.get(scope, invoice).await?;
        if record.status == Status::Approved && record.revision == command.expected_revision + 1 {
            return Ok(view(StatusCode::OK, &record)); // a retry
        }
        let mut record = current(&store, scope, invoice, command.expected_revision).await?;
        if !(record.status.waiting() || record.status == Status::Disputed) {
            return Ok(problem(
                StatusCode::CONFLICT,
                "Only a checked or disputed invoice can be approved",
            ));
        }
        // Check again: the receipt or other invoices may have changed since.
        let check = checked(
            &api,
            &store,
            scope,
            &record.invoice,
            Some(invoice),
            Some(&bearer),
        )
        .await?;
        let deviations: Vec<String> = check
            .deviations
            .iter()
            .map(|deviation| deviation.message.clone())
            .collect();
        if !deviations.is_empty() && !command.accept_deviations {
            return Ok(problem(
                StatusCode::CONFLICT,
                format!(
                    "The invoice has deviations; approve with accept_deviations to accept them: {}",
                    deviations.join("; ")
                ),
            ));
        }
        before(deadline)?;
        record.check = check;
        record.revision += 1;
        record.status = Status::Approved;
        record.decision = Some(Decision {
            step,
            status: Status::Approved,
            reason: note,
            accepted_deviations: deviations,
        });
        store.update(scope, &record).await?;
        Ok(view(StatusCode::OK, &record))
    })
    .await
}

async fn dispute(
    State(api): State<Api>,
    Extension(invoices): Extension<Invoices>,
    headers: HeaderMap,
    Path(invoice): Path<String>,
    body: Result<Json<Dispute>, JsonRejection>,
) -> Result<Response, StatusCode> {
    let (scope, step) = identity(&api, &headers, DECIDE_PERMISSION)?;
    let invoice = id(&invoice)?;
    let Json(command) = body.map_err(|_| StatusCode::BAD_REQUEST)?;
    let note = reason(Some(command.reason), true)?;
    bounded(
        &api.operations.clone(),
        Instant::now() + SAVE_TIMEOUT,
        async move {
            let store = invoices.store.clone();
            let record = store.get(scope, invoice).await?;
            if record.status == Status::Disputed && record.revision == command.expected_revision + 1
            {
                return Ok(view(StatusCode::OK, &record));
            }
            let mut record = current(&store, scope, invoice, command.expected_revision).await?;
            if !(record.status.waiting() || record.status == Status::Approved) {
                return Ok(problem(
                    StatusCode::CONFLICT,
                    "Only a checked or an approved, unpaid invoice can be disputed",
                ));
            }
            record.revision += 1;
            record.status = Status::Disputed;
            record.decision = Some(Decision {
                step,
                status: Status::Disputed,
                reason: note,
                accepted_deviations: Vec::new(),
            });
            store.update(scope, &record).await?;
            Ok(view(StatusCode::OK, &record))
        },
    )
    .await
}

/// Marks an approved invoice paid. A status only: no posting, no bank matching.
async fn pay(
    State(api): State<Api>,
    Extension(invoices): Extension<Invoices>,
    headers: HeaderMap,
    Path(invoice): Path<String>,
    body: Result<Json<Pay>, JsonRejection>,
) -> Result<Response, StatusCode> {
    let (scope, step) = identity(&api, &headers, DECIDE_PERMISSION)?;
    let invoice = id(&invoice)?;
    let Json(command) = body.map_err(|_| StatusCode::BAD_REQUEST)?;
    let paid_on: Date = command
        .paid_on
        .parse()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if paid_on > today() {
        return Ok(problem(
            StatusCode::BAD_REQUEST,
            "The payment date is in the future",
        ));
    }
    bounded(
        &api.operations.clone(),
        Instant::now() + SAVE_TIMEOUT,
        async move {
            let store = invoices.store.clone();
            let record = store.get(scope, invoice).await?;
            if record.status == Status::Paid && record.revision == command.expected_revision + 1 {
                return Ok(view(StatusCode::OK, &record));
            }
            let mut record = current(&store, scope, invoice, command.expected_revision).await?;
            if record.status != Status::Approved {
                return Ok(problem(
                    StatusCode::CONFLICT,
                    "Only an approved invoice can be marked paid",
                ));
            }
            record.revision += 1;
            record.status = Status::Paid;
            record.payment = Some(Payment {
                step,
                paid_on: paid_on.to_string(),
            });
            store.update(scope, &record).await?;
            Ok(view(StatusCode::OK, &record))
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unpaid_invoice_gets_overdue_and_a_credit_note_never() {
        let overdue = |kind: &str, today: Date| {
            let record: Record = serde_json::from_value(serde_json::json!({
                "_id": Uuid::from_u128(1), "tenant_id": "", "organization_id": "",
                "schema_version": 1, "revision": 2, "status": "approved",
                "source": {"kind": "upload"}, "duplicate_key": "",
                "file": {"file_name": "a.xml", "media_type": "application/xml",
                         "size_bytes": 1, "sha256": ""},
                "invoice": {"syntax": "ubl", "kind": kind, "number": "L-1", "type_code": "380",
                            "issue_date": "2026-11-01", "due_date": "2026-11-15", "currency": "EUR",
                            "seller": {"name": "Synthetic Supplies"}, "lines": [], "vat": [],
                            "totals": {"lines": "10", "net": "10", "vat": "0", "gross": "10", "due": "10"}},
                "check": {"state": "matched", "lines": [], "deviations": []},
                "received": {"at": mongodb::bson::DateTime::from_millis(0), "actor_id": Uuid::from_u128(2)},
            }))
            .unwrap();
            View::of(&record, today).overdue
        };
        let (due, late) = (Date::constant(2026, 11, 15), Date::constant(2026, 11, 16));
        assert_eq!(
            (overdue("invoice", due), overdue("invoice", late)),
            (false, true)
        );
        assert!(!overdue("credit_note", late));
    }

    #[test]
    fn mail_intake_signature_binds_company_mail_and_file() {
        let key = MailIntakeKey::new(&[7; 32]);
        let command = MailIntake {
            tenant_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
            mail_id: Uuid::from_u128(3),
            attachment_index: 0,
            file_name: None,
            content: String::new(),
        };
        let sha = "ab".repeat(32);
        // The same vector as Documents' signing test.
        let signature = "30fae338151982328b46ea2601b0580749c1c09598d3f94d509ef43e46b7c352";
        assert!(key.verify(&command, &sha, signature));
        assert!(!key.verify(&command, &"cd".repeat(32), signature));
        let other = MailIntake {
            organization_id: Uuid::from_u128(9),
            ..command
        };
        assert!(!key.verify(&other, &sha, signature));
        assert!(!MailIntakeKey::new(&[8; 32]).verify(&other, &sha, signature));
        assert!(!key.verify(&other, &sha, "not hex"));
        assert_eq!(
            intake_message(
                &MailIntake {
                    organization_id: Uuid::from_u128(2),
                    ..other
                },
                &sha
            ),
            format!(
                "nabs-mail-intake-v1\n{}\n{}\n{}\n0\n{sha}",
                Uuid::from_u128(1),
                Uuid::from_u128(2),
                Uuid::from_u128(3)
            )
        );
    }
}
