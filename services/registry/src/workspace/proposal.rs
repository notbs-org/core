//! Commands the assistant prepared, waiting for the person who asked to confirm them.
//!
//! A proposal holds the exact owner request (path and body with a fresh command ID) and is
//! bound to the verified tenant, organization and actor that asked. Nothing is written to an
//! owner before confirmation. Confirming sends the request with the confirming person's own
//! bearer, so the owner applies the same permission and validation checks as for any person,
//! and its answer, success or problem, is passed through. A proposal executes once: a repeated
//! confirmation returns the recorded answer, and when the outcome is unknown the same command
//! ID is sent again, so the owner's idempotency decides. Proposals expire after a working day
//! (a lunch break must not lose one) and can be cancelled; a stale one is still refused by the
//! owner, whose commands check the record's revision or idempotency. They are kept in the
//! registry's database and read back at start, so an update of the software loses none.
//! A quotation or order prepared from a received mail ties that mail to the new record once
//! the owner created it (#820), with the person's own credentials; if that fails, the record
//! stands and the mail can still be assigned by hand.
use super::{Workspace, assistant::Prepared};
use crate::scope_header;
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use mongodb::{
    Collection, Database, IndexModel,
    bson::{DateTime, Document, doc},
    options::IndexOptions,
};
use nabs_identity::{Auth, Denial, ORGANIZATION_HEADER, Scope, TENANT_HEADER};
use nabs_owner_http::problem::Problem;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

/// How long a person has to confirm.
const LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a confirmed or cancelled proposal still answers a repeated request.
const KEPT: Duration = Duration::from_secs(60 * 60);
const MAX_PROPOSALS: usize = 4096;
const MAX_PER_ACTOR: usize = 32;
const PROBLEM: &str = "https://notbs.org/problems/workspace-proposal";

#[derive(Clone)]
enum Phase {
    Pending,
    /// A confirmation is sending the command now.
    Sending,
    /// The owner answered; the answer is returned again on a repeated confirmation.
    Answered {
        status: StatusCode,
        body: Value,
    },
    Cancelled,
}

struct Entry {
    scope: Scope,
    prepared: Prepared,
    state: Phase,
    /// Until when the proposal may be confirmed.
    deadline: OffsetDateTime,
    /// When it was confirmed or cancelled.
    settled: Option<OffsetDateTime>,
}

impl Entry {
    fn expired(&self, now: OffsetDateTime) -> bool {
        now >= self.deadline
    }

    /// Whether it still answers: pending, or settled or expired less than [`KEPT`] ago.
    fn kept(&self, now: OffsetDateTime) -> bool {
        now < self.settled.unwrap_or(self.deadline) + KEPT
    }

    fn status(&self, now: OffsetDateTime) -> &'static str {
        match &self.state {
            Phase::Pending if self.expired(now) => "expired",
            Phase::Pending => "pending",
            Phase::Sending => "confirming",
            Phase::Answered { status, .. } if status.is_success() => "confirmed",
            Phase::Answered { .. } => "rejected",
            Phase::Cancelled => "cancelled",
        }
    }

    /// As it is stored. Request and answer are kept as text: they are the owners' JSON, exact
    /// to the digit. A command being sent is stored as waiting: after a restart the same
    /// command ID is sent again and the owner applies it at most once.
    fn document(&self, id: Uuid) -> Option<Document> {
        let answer = match &self.state {
            Phase::Answered { status, body } => {
                Some(doc! { "status": i32::from(status.as_u16()), "body": body.to_string() })
            }
            _ => None,
        };
        let delete_at = self.settled.unwrap_or(self.deadline) + KEPT;
        Some(doc! {
            "_id": id.to_string(),
            "tenant_id": self.scope.tenant.to_string(),
            "organization_id": self.scope.organization.to_string(),
            "actor_id": self.scope.actor.to_string(),
            "command": serde_json::to_string(&self.prepared.kind).ok()?,
            "path": &self.prepared.path,
            "body": self.prepared.body.to_string(),
            "summary": &self.prepared.summary,
            "details": self.prepared.details.to_string(),
            "cancelled": matches!(self.state, Phase::Cancelled),
            "answer": answer,
            "deadline": stored(self.deadline),
            "settled": self.settled.map(stored),
            "delete_at": stored(delete_at),
        })
    }

    fn from_document(row: &Document) -> Option<(Uuid, Self)> {
        let id = |key| Uuid::try_parse(row.get_str(key).ok()?).ok();
        let json = |key| serde_json::from_str(row.get_str(key).ok()?).ok();
        let state = if row.get_bool("cancelled").ok()? {
            Phase::Cancelled
        } else if let Ok(answer) = row.get_document("answer") {
            Phase::Answered {
                status: StatusCode::from_u16(u16::try_from(answer.get_i32("status").ok()?).ok()?)
                    .ok()?,
                body: serde_json::from_str(answer.get_str("body").ok()?).ok()?,
            }
        } else {
            Phase::Pending
        };
        let entry = Self {
            scope: Scope {
                tenant: id("tenant_id")?,
                organization: id("organization_id")?,
                actor: id("actor_id")?,
            },
            prepared: Prepared {
                kind: serde_json::from_str(row.get_str("command").ok()?).ok()?,
                path: row.get_str("path").ok()?.to_owned(),
                body: json("body")?,
                summary: row.get_str("summary").ok()?.to_owned(),
                details: json("details")?,
            },
            state,
            deadline: read(row.get_datetime("deadline").ok()?)?,
            settled: row.get_datetime("settled").ok().and_then(read),
        };
        Some((id("_id")?, entry))
    }

    fn view(&self, id: Uuid, now: OffsetDateTime) -> Value {
        let kind = self.prepared.kind;
        json!({
            "id": id,
            "command": kind,
            "status": self.status(now),
            "summary": self.prepared.summary,
            "details": self.prepared.details,
            "request": {
                "service": kind.owner().service(),
                "method": kind.method().as_str(),
                "path": self.prepared.path,
                "body": self.prepared.body,
            },
            "permission": kind.permission(),
            "expires_at": self.deadline.format(&Rfc3339).unwrap_or_default(),
            "confirm": format!("/v1/workspace/proposals/{id}/confirmation"),
        })
    }
}

fn stored(time: OffsetDateTime) -> DateTime {
    DateTime::from_millis(time.unix_timestamp() * 1000 + i64::from(time.millisecond()))
}

fn read(time: &DateTime) -> Option<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(time.timestamp_millis()) * 1_000_000).ok()
}

#[derive(Default)]
pub(super) struct Proposals {
    entries: Mutex<HashMap<Uuid, Entry>>,
    /// Where they outlive a restart; absent without a database.
    saved: Option<Collection<Document>>,
}

#[derive(Debug)]
pub(super) struct Full;

impl Proposals {
    pub(super) fn new(database: Option<&Database>) -> Self {
        Self {
            entries: Mutex::default(),
            saved: database.map(|database| database.collection("workspace_proposals_v1")),
        }
    }

    /// Read back what was waiting or just settled before a restart.
    pub(super) async fn restore(&self) -> mongodb::error::Result<()> {
        let Some(saved) = &self.saved else {
            return Ok(());
        };
        saved
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "delete_at": 1 })
                    .options(IndexOptions::builder().expire_after(Duration::ZERO).build())
                    .build(),
            )
            .await?;
        let mut cursor = saved.find(doc! {}).await?;
        while cursor.advance().await? {
            let row = cursor.deserialize_current()?;
            match Entry::from_document(&row) {
                Some((id, entry)) if entry.kept(OffsetDateTime::now_utc()) => {
                    if let Ok(mut entries) = self.entries.lock() {
                        entries.entry(id).or_insert(entry);
                    }
                }
                Some(_) => {}
                None => tracing::warn!("A saved proposal could not be read"),
            }
        }
        Ok(())
    }

    /// Writes the proposal as it is now. Losing one to a failed write is no wrong number: the
    /// person asks again.
    pub(super) fn keep(&self, id: Uuid) -> impl Future<Output = ()> + Send + 'static {
        let write = self.saved.clone().zip(
            self.entries
                .lock()
                .ok()
                .and_then(|entries| entries.get(&id).and_then(|entry| entry.document(id))),
        );
        async move {
            let Some((saved, document)) = write else {
                return;
            };
            let written = saved
                .replace_one(doc! { "_id": id.to_string() }, document)
                .upsert(true)
                .await;
            if let Err(error) = written {
                tracing::warn!(%error, "A proposal could not be saved for a restart");
            }
        }
    }

    /// Store a prepared command for the caller and return how a client shows it.
    pub(super) fn store(&self, scope: Scope, prepared: Prepared) -> Result<Value, Full> {
        let now = OffsetDateTime::now_utc();
        let mut entries = self.entries.lock().map_err(|_| Full)?;
        entries.retain(|_, entry| entry.kept(now));
        let mine: Vec<(OffsetDateTime, Uuid)> = entries
            .iter()
            .filter(|(_, entry)| same(entry.scope, scope))
            .filter(|(_, entry)| !matches!(entry.state, Phase::Sending))
            .map(|(id, entry)| (entry.deadline, *id))
            .collect();
        // The person's oldest proposal makes room: a day of questions must not lock them out.
        if mine.len() >= MAX_PER_ACTOR
            && let Some((_, oldest)) = mine.iter().min()
        {
            entries.remove(oldest);
        }
        if entries.len() >= MAX_PROPOSALS {
            return Err(Full);
        }
        let id = Uuid::new_v4();
        let entry = Entry {
            scope,
            prepared,
            state: Phase::Pending,
            deadline: now + LIFETIME,
            settled: None,
        };
        let view = entry.view(id, now);
        entries.insert(id, entry);
        Ok(view)
    }

    /// The caller's proposals still waiting for confirmation: id and summary.
    pub(super) fn pending(&self, scope: Scope) -> Vec<(Uuid, String)> {
        let now = OffsetDateTime::now_utc();
        let Ok(entries) = self.entries.lock() else {
            return Vec::new();
        };
        let mut pending: Vec<(Uuid, String)> = entries
            .iter()
            .filter(|(_, entry)| same(entry.scope, scope) && entry.status(now) == "pending")
            .map(|(id, entry)| (*id, entry.prepared.summary.clone()))
            .collect();
        pending.sort();
        pending
    }
}

impl Proposals {
    fn withdraw(&self, id: Uuid, scope: Scope) -> Result<(), Box<Response>> {
        let Ok(mut entries) = self.entries.lock() else {
            return Err(Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response()));
        };
        let Some(entry) = entries
            .get_mut(&id)
            .filter(|entry| same(entry.scope, scope))
        else {
            return Err(Box::new(not_found()));
        };
        match entry.state {
            Phase::Pending | Phase::Cancelled => {
                entry.state = Phase::Cancelled;
                entry.settled.get_or_insert_with(OffsetDateTime::now_utc);
                Ok(())
            }
            Phase::Sending | Phase::Answered { .. } => Err(Box::new(problem(
                StatusCode::CONFLICT,
                "Proposal already confirmed",
                "The command was already sent to its owner and cannot be cancelled here.",
            ))),
        }
    }

    /// When the caller's pending proposals were prepared (RFC 3339), for the inbox.
    pub(super) fn prepared_at(&self, scope: Scope) -> Vec<(Uuid, String, String)> {
        let now = OffsetDateTime::now_utc();
        let Ok(entries) = self.entries.lock() else {
            return Vec::new();
        };
        entries
            .iter()
            .filter(|(_, entry)| same(entry.scope, scope) && entry.status(now) == "pending")
            .filter_map(|(id, entry)| {
                let at = (entry.deadline - LIFETIME).format(&Rfc3339).ok()?;
                Some((*id, entry.prepared.summary.clone(), at))
            })
            .collect()
    }
}

fn same(left: Scope, right: Scope) -> bool {
    left.tenant == right.tenant
        && left.organization == right.organization
        && left.actor == right.actor
}

fn problem(status: StatusCode, title: &str, detail: &str) -> Response {
    Problem::new(status)
        .with_type(PROBLEM, title)
        .with_detail(detail)
        .into_response()
}

fn not_found() -> Response {
    problem(
        StatusCode::NOT_FOUND,
        "Unknown proposal",
        "There is no proposal with this ID for you.",
    )
}

fn denied(denial: Denial) -> Response {
    let status = super::super::denial_status(denial);
    Problem::new(status).into_response()
}

/// The verified person and the scope they act in. No permission is checked here: the owner
/// checks its own when the command is sent, exactly as for any other request.
fn caller(auth: &Auth, headers: &HeaderMap) -> Result<(Scope, HeaderValue), Denial> {
    let actor = Some(auth.authenticate(headers)?.actor_id())
        .filter(|actor| !actor.is_nil())
        .ok_or(Denial::Forbidden)?;
    let (Some(tenant), Some(organization)) = (
        scope_header(headers, TENANT_HEADER),
        scope_header(headers, ORGANIZATION_HEADER),
    ) else {
        return Err(Denial::InvalidScope);
    };
    let mut bearer = headers
        .get(header::AUTHORIZATION)
        .cloned()
        .ok_or(Denial::Unauthenticated)?;
    bearer.set_sensitive(true);
    Ok((
        Scope {
            tenant,
            organization,
            actor,
        },
        bearer,
    ))
}

fn id(value: &str) -> Option<Uuid> {
    Uuid::try_parse(value)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == value)
}

pub(super) async fn show(
    State(workspace): State<Arc<Workspace>>,
    Path(proposal): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (scope, _) = match caller(&workspace.auth, &headers) {
        Ok(caller) => caller,
        Err(denial) => return denied(denial),
    };
    let Some(proposal) = id(&proposal) else {
        return not_found();
    };
    let Ok(entries) = workspace.proposals.entries.lock() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match entries.get(&proposal) {
        Some(entry) if same(entry.scope, scope) => {
            Json(entry.view(proposal, OffsetDateTime::now_utc())).into_response()
        }
        _ => not_found(),
    }
}

pub(super) async fn cancel(
    State(workspace): State<Arc<Workspace>>,
    Path(proposal): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (scope, _) = match caller(&workspace.auth, &headers) {
        Ok(caller) => caller,
        Err(denial) => return denied(denial),
    };
    let Some(proposal) = id(&proposal) else {
        return not_found();
    };
    if let Err(response) = workspace.proposals.withdraw(proposal, scope) {
        return *response;
    }
    workspace.proposals.keep(proposal).await;
    StatusCode::NO_CONTENT.into_response()
}

/// What a confirmation does with a proposal it found.
enum Step {
    Send(Prepared, Scope),
    Answer(Response),
}

fn answered(
    id: Uuid,
    entry: &Entry,
    status: StatusCode,
    body: &Value,
    replayed: bool,
    incomplete: &[&str],
) -> Response {
    if status.is_success() {
        let mut view = entry.view(id, OffsetDateTime::now_utc());
        view["status"] = json!("confirmed");
        let mut result = json!({
            "proposal": view,
            "replayed": replayed,
            "result": {
                "service": entry.prepared.kind.owner().service(),
                "status": status.as_u16(),
                "body": body,
            },
        });
        if !incomplete.is_empty() {
            result["incomplete"] = json!(incomplete);
        }
        let status = if replayed { StatusCode::OK } else { status };
        return (status, [(header::CACHE_CONTROL, "no-store")], Json(result)).into_response();
    }
    // The owner's problem, as it sent it; a body without one gets the status's problem.
    let problem = if body.get("status").is_some() && body.get("title").is_some() {
        body.clone()
    } else {
        serde_json::to_value(Problem::new(status)).unwrap_or(Value::Null)
    };
    let mut response = (status, Json(problem)).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(nabs_owner_http::problem::CONTENT_TYPE),
    );
    response
}

fn claim(entries: &mut HashMap<Uuid, Entry>, id: Uuid, scope: Scope) -> Step {
    let now = OffsetDateTime::now_utc();
    let Some(entry) = entries
        .get_mut(&id)
        .filter(|entry| same(entry.scope, scope))
    else {
        return Step::Answer(not_found());
    };
    match &entry.state {
        Phase::Answered { status, body } => {
            let (status, body) = (*status, body.clone());
            Step::Answer(answered(id, entry, status, &body, true, &[]))
        }
        Phase::Cancelled => Step::Answer(problem(
            StatusCode::CONFLICT,
            "Proposal cancelled",
            "This proposal was cancelled; ask the assistant again.",
        )),
        Phase::Sending => Step::Answer(problem(
            StatusCode::CONFLICT,
            "Proposal being confirmed",
            "Another confirmation of this proposal is in progress.",
        )),
        Phase::Pending if entry.expired(now) => Step::Answer(problem(
            StatusCode::GONE,
            "Proposal expired",
            "This proposal expired before it was confirmed; ask the assistant again.",
        )),
        Phase::Pending => {
            entry.state = Phase::Sending;
            Step::Send(
                Prepared {
                    kind: entry.prepared.kind,
                    path: entry.prepared.path.clone(),
                    body: entry.prepared.body.clone(),
                    summary: String::new(),
                    details: entry.prepared.details.clone(),
                },
                entry.scope,
            )
        }
    }
}

/// The mail a proposal was prepared from and the record the owner created, as a reference.
fn mail_record(command: &Prepared, created: &Value) -> Option<(Uuid, Value)> {
    use super::assistant::Kind;
    let mail = command.details["mail"]["id"]
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok())?;
    let (kind, number) = match command.kind {
        // The mail belongs to the product, so it shows in its life story.
        Kind::ServiceCase => {
            let unit = created["instance_id"]
                .as_str()
                .and_then(|id| Uuid::try_parse(id).ok())?;
            return Some((mail, json!({ "kind": "delivered-unit", "id": unit })));
        }
        Kind::SalesQuotation => ("sales-quotation", "quotation_number"),
        Kind::SalesOrderFromQuotation => ("sales-order", "order_number"),
        _ => return None,
    };
    let id = created["id"]
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok())?;
    let mut reference = json!({ "kind": kind, "id": id });
    if let Some(number) = created[number].as_str() {
        reference["number"] = json!(number);
    }
    Some((mail, reference))
}

/// The new record's id, as its owner names it.
fn created_id(created: &Value) -> Option<Uuid> {
    created["id"]
        .as_str()
        .or_else(|| created["purchase_order_id"].as_str())
        .and_then(|id| Uuid::try_parse(id).ok())
}

/// The uploaded document a new Article, partner, quotation or purchase order was made from, or the company's new
/// logo, and that record as a reference: filing a file from the inbox there.
fn document_record(command: &Prepared, created: &Value) -> Option<(Uuid, Value)> {
    use super::assistant::Kind;
    let kind = match command.kind {
        Kind::ArticleRegistration => "article",
        Kind::PartnerRegistration => "partner",
        Kind::SalesQuotation => "sales-quotation",
        Kind::StockPurchaseOrder => "order-purchase-order",
        Kind::CompanyProfile => "company-profile",
        _ => return None,
    };
    if command.details["source"]["kind"].as_str() != Some("document") {
        return None;
    }
    let document = command.details["source"]["id"]
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok())?;
    Some((
        document,
        json!({ "kind": kind, "id": created_id(created)? }),
    ))
}

/// Keep the datasheet at the new Article, with the person's own credentials.
async fn link_document(
    workspace: &Workspace,
    document: Uuid,
    reference: Value,
    scope: Scope,
    bearer: &HeaderValue,
) -> bool {
    use super::owner::Owner;
    let path = format!("/v1/documents/{document}");
    let revision = match workspace
        .owners
        .get(Owner::Documents, &path, scope, bearer)
        .await
    {
        Ok(Some(found)) => found["revision"].as_u64(),
        _ => None,
    };
    match revision {
        Some(revision) => workspace
            .owners
            .send(
                Owner::Documents,
                Method::POST,
                &format!("{path}/links"),
                &json!({ "expected_revision": revision, "reference": reference }),
                scope,
                bearer,
            )
            .await
            .is_ok_and(|linked| linked.status.is_success()),
        None => false,
    }
}

async fn sent(
    workspace: &Workspace,
    path: &str,
    body: &Value,
    scope: Scope,
    bearer: &HeaderValue,
) -> bool {
    workspace
        .owners
        .send(
            super::owner::Owner::MasterData,
            Method::POST,
            path,
            body,
            scope,
            bearer,
        )
        .await
        .is_ok_and(|done| done.status.is_success())
}

/// What a new Article or partner takes over once the owner created it, each as the owner's
/// own command with the person's credentials: the purchase price and supplier, the confirmed
/// tags and the file it was made from. If one fails, the record stands; the names of what
/// failed are returned so the person can add it on the record.
async fn follow_up(
    workspace: &Workspace,
    command: &Prepared,
    created: &Value,
    scope: Scope,
    bearer: &HeaderValue,
) -> Vec<&'static str> {
    use super::assistant::Kind;
    let mut incomplete = Vec::new();
    let Some(id) = created_id(created) else {
        return incomplete;
    };
    let details = &command.details;
    if command.kind == Kind::ArticleRegistration && details["commercial"].is_object() {
        let mut body = details["commercial"].clone();
        body["expected_revision"] = created["revision"].clone();
        let path = format!("/v1/articles/{id}/set-commercial");
        if !sent(workspace, &path, &body, scope, bearer).await {
            incomplete.push("commercial");
        }
    }
    if let Some(tags) = details["tags"].as_array().filter(|tags| !tags.is_empty()) {
        let path = match command.kind {
            Kind::PartnerRegistration => "/v1/partners:tag",
            _ => "/v1/articles:tag",
        };
        let body = json!({ "ids": [id], "add": tags });
        if !sent(workspace, path, &body, scope, bearer).await {
            incomplete.push("tags");
        }
    }
    if let Some((document, reference)) = document_record(command, created)
        && !link_document(workspace, document, reference, scope, bearer).await
    {
        incomplete.push("document");
    }
    if !incomplete.is_empty() {
        tracing::warn!(
            ?incomplete,
            "A confirmed record did not take over everything"
        );
    }
    incomplete
}

pub(super) async fn confirm(
    State(workspace): State<Arc<Workspace>>,
    Path(proposal): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Ok(_slot) = workspace.requests.try_acquire() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let (scope, bearer) = match caller(&workspace.auth, &headers) {
        Ok(caller) => caller,
        Err(denial) => return denied(denial),
    };
    let Some(proposal) = id(&proposal) else {
        return not_found();
    };
    let step = match workspace.proposals.entries.lock() {
        Ok(mut entries) => claim(&mut entries, proposal, scope),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let (command, scope) = match step {
        Step::Answer(response) => return response,
        Step::Send(command, scope) => (command, scope),
    };
    let registry = matches!(command.kind.owner(), super::owner::Owner::Registry);
    let sent = if command.kind == super::assistant::Kind::WorkingTime {
        let router = super::working_time::routes().with_state(workspace.clone());
        super::assistant::users::ask(router, scope, &bearer, &command.path, Some(&command)).await
    } else if registry {
        super::assistant::users::request(&workspace, scope, &bearer, &command.path, Some(&command))
            .await
    } else {
        workspace
            .owners
            .send(
                command.kind.owner(),
                command.kind.method(),
                &command.path,
                &command.body,
                scope,
                &bearer,
            )
            .await
    };
    if let Ok(delivered) = &sent
        && delivered.status.is_success()
        && let Some((mail, reference)) = mail_record(&command, &delivered.body)
    {
        let path = format!("/v1/documents/mail/{mail}/assign");
        let assigned = workspace
            .owners
            .send(
                super::owner::Owner::Documents,
                Method::POST,
                &path,
                &json!({ "references": [reference] }),
                scope,
                &bearer,
            )
            .await;
        if !assigned.is_ok_and(|assigned| assigned.status.is_success()) {
            tracing::warn!("The mail of a confirmed proposal could not be tied to its record");
        }
    }
    let mut incomplete = Vec::new();
    if let Ok(delivered) = &sent
        && delivered.status.is_success()
        && matches!(
            command.kind,
            super::assistant::Kind::ArticleRegistration
                | super::assistant::Kind::PartnerRegistration
                | super::assistant::Kind::SalesQuotation
                | super::assistant::Kind::StockPurchaseOrder
                | super::assistant::Kind::CompanyProfile
        )
    {
        incomplete = follow_up(&workspace, &command, &delivered.body, scope, &bearer).await;
    }
    let response = workspace
        .proposals
        .settle(proposal, sent, registry, &incomplete);
    workspace.proposals.keep(proposal).await;
    response
}

impl Proposals {
    /// Records what the owner answered and returns it to the person.
    fn settle(
        &self,
        proposal: Uuid,
        sent: Result<super::owner::Delivered, StatusCode>,
        registry: bool,
        incomplete: &[&str],
    ) -> Response {
        let Ok(mut entries) = self.entries.lock() else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        let Some(entry) = entries.get_mut(&proposal) else {
            return not_found();
        };
        match sent {
            Ok(mut delivered) => {
                let response = answered(
                    proposal,
                    entry,
                    delivered.status,
                    &delivered.body,
                    false,
                    incomplete,
                );
                if registry && let Some(data) = delivered.body.as_object_mut() {
                    data.remove("invitation");
                }
                entry.settled = Some(OffsetDateTime::now_utc());
                entry.state = Phase::Answered {
                    status: delivered.status,
                    body: delivered.body,
                };
                response
            }
            Err(status) if registry => {
                entry.settled = Some(OffsetDateTime::now_utc());
                entry.state = Phase::Answered {
                    status,
                    body: Value::Null,
                };
                Problem::new(status).into_response()
            }
            Err(_) => {
                // The owner may or may not have written; the same command ID is sent again.
                entry.state = Phase::Pending;
                problem(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Outcome unknown",
                    "The owner did not answer. Confirm again: the same command is sent, and the owner applies it at most once.",
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::assistant::Kind;

    fn prepared() -> Prepared {
        Prepared {
            kind: Kind::Shipment,
            path: "/v1/inventory/sales-orders/x/shipments".into(),
            body: json!({"command_id": Uuid::from_u128(9)}),
            summary: "Ship".into(),
            details: Value::Null,
        }
    }

    fn scope(actor: u128) -> Scope {
        Scope {
            tenant: Uuid::from_u128(1),
            organization: Uuid::from_u128(2),
            actor: Uuid::from_u128(actor),
        }
    }

    #[test]
    fn a_proposal_is_bound_to_its_actor_and_claimed_once() {
        let proposals = Proposals::default();
        let view = proposals.store(scope(3), prepared()).unwrap();
        let id: Uuid = view["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(view["status"], "pending");
        assert_eq!(view["request"]["service"], "inventory");
        assert_eq!(view["permission"], "inventory.shipment.write");
        let mut entries = proposals.entries.lock().unwrap();
        assert!(matches!(
            claim(&mut entries, id, scope(4)),
            Step::Answer(response) if response.status() == StatusCode::NOT_FOUND
        ));
        assert!(matches!(claim(&mut entries, id, scope(3)), Step::Send(..)));
        assert!(matches!(
            claim(&mut entries, id, scope(3)),
            Step::Answer(response) if response.status() == StatusCode::CONFLICT
        ));
        entries.get_mut(&id).unwrap().state = Phase::Answered {
            status: StatusCode::CREATED,
            body: json!({"shipment_id": "x"}),
        };
        assert!(matches!(
            claim(&mut entries, id, scope(3)),
            Step::Answer(response) if response.status() == StatusCode::OK
        ));
    }

    #[test]
    fn a_proposal_lasts_a_working_day() {
        let proposals = Proposals::default();
        let view = proposals.store(scope(3), prepared()).unwrap();
        let expires =
            OffsetDateTime::parse(view["expires_at"].as_str().unwrap(), &Rfc3339).unwrap();
        let left = expires - OffsetDateTime::now_utc();
        assert!(left > time::Duration::hours(23), "{left}");
    }

    #[test]
    fn a_stored_proposal_reads_back_as_it_was_and_one_being_sent_waits_again() {
        let proposals = Proposals::default();
        let view = proposals.store(scope(3), prepared()).unwrap();
        let id: Uuid = view["id"].as_str().unwrap().parse().unwrap();
        let mut entries = proposals.entries.lock().unwrap();
        let entry = entries.get_mut(&id).unwrap();
        for (state, status) in [
            (Phase::Pending, "pending"),
            (Phase::Sending, "pending"),
            (Phase::Cancelled, "cancelled"),
            (
                Phase::Answered {
                    status: StatusCode::CREATED,
                    body: json!({"net": "0.10"}),
                },
                "confirmed",
            ),
        ] {
            entry.state = state;
            let (same_id, read) = Entry::from_document(&entry.document(id).unwrap()).unwrap();
            let now = OffsetDateTime::now_utc();
            assert_eq!((same_id, read.status(now)), (id, status));
            assert!(same(read.scope, entry.scope));
            assert_eq!(read.prepared.body, entry.prepared.body);
            assert!(entry.deadline - read.deadline < time::Duration::milliseconds(1));
        }
    }

    #[test]
    fn an_expired_proposal_is_not_sent_and_each_actor_has_a_bound() {
        let proposals = Proposals::default();
        let view = proposals.store(scope(3), prepared()).unwrap();
        let id: Uuid = view["id"].as_str().unwrap().parse().unwrap();
        {
            let mut entries = proposals.entries.lock().unwrap();
            let entry = entries.get_mut(&id).unwrap();
            entry.deadline = OffsetDateTime::now_utc();
            assert!(matches!(
                claim(&mut entries, id, scope(3)),
                Step::Answer(response) if response.status() == StatusCode::GONE
            ));
        }
        for _ in 1..MAX_PER_ACTOR {
            proposals.store(scope(3), prepared()).unwrap();
        }
        // The next one makes room by dropping the oldest, here the expired one.
        assert!(proposals.store(scope(3), prepared()).is_ok());
        let entries = proposals.entries.lock().unwrap();
        assert!(!entries.contains_key(&id));
        let mine = entries.values().filter(|entry| same(entry.scope, scope(3)));
        assert_eq!(mine.count(), MAX_PER_ACTOR);
    }
}
