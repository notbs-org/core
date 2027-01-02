//! Read-only Agent Gateway pilot mounted in the existing Registry process.
mod admin;
mod assistant;
mod attention;
mod calculation;
mod events;
mod intent;
mod knowledge;
mod mcp;
mod model;
mod order_checks;
mod owner;
mod partner_file;
mod partner_notes;
mod proposal;
mod quote;
mod retrieval;
mod tasks;
mod usage;
mod working_time;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use intent::{
    Catalog, Clarification, Intent, MAX_ASSISTANT_QUESTION_BYTES, MAX_QUESTION_BYTES, Parse,
    PartnerRole,
};
use nabs_identity::{Auth, Denial, Scope};
use owner::{ArticleRanking, Missing, Observation, Owners};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use std::{env, io, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::{sync::Semaphore, time::timeout};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    master_data: SocketAddr,
    inventory: SocketAddr,
    procurement: Option<SocketAddr>,
    sales: Option<SocketAddr>,
    manufacturing: Option<SocketAddr>,
    /// Documents, for the assistant's document search.
    documents: Option<SocketAddr>,
    model: Option<model::Config>,
}

struct Workspace {
    auth: Auth,
    owners: Owners,
    model: Option<Arc<model::Configuration>>,
    article_retrieval_fixture: Option<retrieval::Fixtures>,
    /// Assistant questions and confirmations, which wait on the model and the owners.
    requests: Semaphore,
    /// Page reads (today, tasks, attention, partner file); never held by the assistant.
    reads: Semaphore,
    proposals: proposal::Proposals,
    /// Each conversation's last typed result, for follow-up questions.
    memory: assistant::Memory,
    /// Each conversation's dates and order from the last answer, for "this date".
    notes: assistant::Notes,
    local: assistant::Local,
    access: Option<Router>,
    /// Take-overs, absences and the users of an area (#826).
    tasks: tasks::Tasks,
}

impl Workspace {
    /// Store the command an answer prepared and attach it for the person to confirm.
    fn propose(&self, scope: Scope, answer: &mut assistant::Answer) -> Result<(), StatusCode> {
        if let Some(prepared) = answer.take_prepared() {
            let view = self
                .proposals
                .store(scope, prepared)
                .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
            if let Some(id) = view["id"].as_str().and_then(|id| id.parse().ok()) {
                tokio::spawn(self.proposals.keep(id));
            }
            answer.propose(view);
        }
        Ok(())
    }

    fn model(&self) -> Option<&model::Router<model::Live>> {
        self.model.as_ref()?.fast.as_ref().ok()
    }

    fn assistant(&self) -> Option<&assistant::Assistant<model::Live>> {
        self.model.as_ref()?.assistant.as_ref()?.as_ref().ok()
    }

    fn model_health(&self) -> model::Health {
        match self.model.as_ref().map(|config| &config.fast) {
            Some(Ok(model)) => model.health(),
            None => model::Health::Disabled,
            Some(Err(_)) => model::Health::Misconfigured,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Goal {
    text: String,
    mode: Option<GoalMode>,
    warehouse_id: Option<String>,
    #[serde(default)]
    allow_model: bool,
    quote_selection: Option<quote::Selection>,
    /// Assistant only: a client-chosen conversation key for per-session token limits.
    session_id: Option<String>,
    /// Assistant only: `deep` selects the operator's reasoning route.
    effort: Option<assistant::Effort>,
    /// Assistant only: the uploaded spreadsheet import (Master Data) the person wants applied.
    import_id: Option<String>,
    /// Assistant only: the uploaded stock spreadsheet (Inventory) the person wants booked.
    stock_import_id: Option<String>,
    /// Assistant only: an uploaded document (datasheet, quotation) to make a record from.
    document_id: Option<String>,
    /// Assistant only: a request the person mailed to the assistant mailbox.
    request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum GoalMode {
    ArticleSearchV1,
    ArticleEvidenceV1,
    AssistantV1,
}

fn canonical_id(value: &str) -> Result<Uuid, StatusCode> {
    Uuid::try_parse(value)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == value)
        .ok_or(StatusCode::BAD_REQUEST)
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    Deterministic,
    Model,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ResultBody {
    Answer {
        source: Source,
        evidence: String,
        data: Value,
    },
    NoMatch {
        source: Source,
        evidence: String,
    },
    ArticleEvidence {
        classical: Box<ResultBody>,
        retrieval: retrieval::EvidenceResult,
    },
    NoStockEvidence {
        source: Source,
        evidence: String,
    },
    Clarification {
        reason: Clarification,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<&'static str>,
        /// Assistant only: the owners' tools this person may use, and questions to ask them.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        capabilities: Vec<assistant::Capability>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        examples: Vec<&'static str>,
    },
    AssistantAnswer {
        source: Source,
        #[serde(flatten)]
        answer: Box<assistant::Answer>,
    },
    SupplierQuoteReview {
        source: Source,
        #[serde(flatten)]
        handoff: Box<quote::Handoff>,
    },
}

impl ResultBody {
    /// The simple assistant's result while the model cannot answer: said with the answer, or
    /// why the model is away when there is none.
    fn instead_of_the_model(mut self, why: Clarification, language: assistant::Language) -> Self {
        match &mut self {
            Self::AssistantAnswer { answer, .. } => answer.without_the_model(why, language),
            // The model would have understood the question: why it did not answer is what helps.
            Self::Clarification { reason, .. } => *reason = why,
            _ => {}
        }
        self
    }
}

fn clarify(reason: Clarification) -> Json<ResultBody> {
    Json(ResultBody::Clarification {
        reason,
        message: None,
        capabilities: Vec::new(),
        examples: Vec::new(),
    })
}

/// An assistant clarification that names what the person can ask instead: related exact
/// questions in their language, or none.
fn clarify_assistant(
    reason: Clarification,
    typed: &[assistant::Offered],
    question: &str,
    language: assistant::Language,
) -> Json<ResultBody> {
    Json(ResultBody::Clarification {
        reason,
        message: None,
        capabilities: assistant::capabilities(typed),
        examples: assistant::lookup_examples(typed, question, language),
    })
}

/// No model understands free phrasing here: name the fixed command sentences this person
/// may use, then related exact questions.
fn without_model(
    workspace: &Workspace,
    grants: &Grants,
    typed: &[assistant::Offered],
    question: &str,
    language: assistant::Language,
) -> Json<ResultBody> {
    let mut examples = assistant::command_forms(&grants.catalog, &workspace.owners, language);
    examples.extend(assistant::lookup_examples(typed, question, language));
    Json(ResultBody::Clarification {
        reason: Clarification::ModelDisabled,
        message: None,
        capabilities: assistant::capabilities(typed),
        examples,
    })
}

/// An assistant answer with its tables as the person sees them (see `Answer::present`).
fn answered(
    source: Source,
    answer: assistant::Answer,
    language: assistant::Language,
) -> Json<ResultBody> {
    Json(ResultBody::AssistantAnswer {
        source,
        answer: Box::new(answer.present(language)),
    })
}

/// An empty plain search in the assistant, as a sentence that says what was searched.
fn nothing_found(
    searched: assistant::Searched,
    text: &str,
    evidence: String,
    language: assistant::Language,
) -> Json<ResultBody> {
    answered(
        Source::Deterministic,
        assistant::nothing_found(searched, text, evidence, language),
        language,
    )
}

/// No article goes by this: a delivered product with this serial number, or that there is
/// neither.
async fn no_article(
    workspace: &Workspace,
    grants: &Grants,
    bearer: &HeaderValue,
    text: &str,
    evidence: String,
    language: assistant::Language,
) -> Json<ResultBody> {
    let product =
        assistant::delivered_product(text, &workspace.owners, grants.scope, bearer, language);
    let searched = match product.await {
        Ok(Some(answer)) => return answered(Source::Deterministic, answer, language),
        Ok(None) => assistant::Searched::Numbers,
        Err(()) => assistant::Searched::Articles,
    };
    nothing_found(searched, text, evidence, language)
}

impl Goal {
    /// The conversation key; nil without one, so nothing is remembered.
    fn session(&self) -> Result<Uuid, StatusCode> {
        Ok(self
            .session_id
            .as_deref()
            .map(canonical_id)
            .transpose()?
            .unwrap_or_default())
    }
}

fn ranked_result((evidence, data, empty): (String, Value, bool)) -> ResultBody {
    let source = Source::Deterministic;
    if empty {
        ResultBody::NoMatch { source, evidence }
    } else {
        ResultBody::Answer {
            source,
            evidence,
            data,
        }
    }
}

impl Goal {
    async fn extract(request: Request) -> Result<Self, StatusCode> {
        let Json(raw) = timeout(
            Duration::from_secs(5),
            Json::<Box<RawValue>>::from_request(request, &()),
        )
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|error| match error.status() {
            StatusCode::PAYLOAD_TOO_LARGE | StatusCode::UNSUPPORTED_MEDIA_TYPE => error.status(),
            _ => StatusCode::BAD_REQUEST,
        })?;
        if !raw.get().starts_with('{') {
            return Err(StatusCode::BAD_REQUEST);
        }
        serde_json::from_str(raw.get()).map_err(|_| StatusCode::BAD_REQUEST)
    }

    fn warehouse(&self) -> Result<Option<Uuid>, StatusCode> {
        self.warehouse_id.as_deref().map(canonical_id).transpose()
    }

    /// Whether a model answers this: a question the person typed. A file or a mail to work on
    /// and the fixed sentences pages send for one record have a way of their own.
    fn for_the_model(&self) -> bool {
        let question = self.text.trim();
        // A number alone has one meaning: that record.
        let number_alone = !question.contains(char::is_whitespace)
            && question.contains(|c: char| c.is_ascii_digit());
        self.allow_model
            && !number_alone
            && matches!(self.mode, Some(GoalMode::AssistantV1))
            && self.import_id.is_none()
            && self.stock_import_id.is_none()
            && self.document_id.is_none()
            && self.request_id.is_none()
            && quote::quote_text(question).is_none()
            && assistant::users::recognize(question).is_none()
            && assistant::confirmation::recognize(question).is_none()
            && assistant::from_mail::recognize(question).is_none()
    }

    fn assistant_fields(&self) -> bool {
        self.session_id.is_some()
            || self.effort.is_some()
            || self.import_id.is_some()
            || self.stock_import_id.is_some()
            || self.document_id.is_some()
            || self.request_id.is_some()
    }
}

#[derive(Clone)]
struct Grants {
    scope: Scope,
    catalog: Vec<Catalog>,
    /// Permissions of the catalog the caller does not hold, to name what is missing.
    denied: Vec<&'static str>,
    /// Registry's own typed tools the caller may run.
    local: Vec<assistant::Offered>,
}

impl Grants {
    fn resolve(auth: &Auth, headers: &HeaderMap, quote_enabled: bool) -> Result<Self, StatusCode> {
        let mut catalog = Vec::with_capacity(16);
        let mut denied = Vec::new();
        let mut scope = None;
        // Missing a grant for one operation need not prevent another authorized observation.
        for operation in [
            Catalog::Article,
            Catalog::Partner,
            Catalog::Stock,
            Catalog::Quote,
            Catalog::SalesOrder,
            Catalog::Quotations,
            Catalog::OrderAvailability,
            Catalog::PurchaseOrders,
            Catalog::ArticleStock,
            Catalog::BinUsage,
            Catalog::QuotationDraft,
            Catalog::OrderDraft,
            Catalog::QuotationConversion,
            Catalog::PurchaseDrafts,
            Catalog::GoodsReceipt,
            Catalog::Shipment,
            Catalog::Documents,
            Catalog::MasterDataImport,
            Catalog::StockCorrection,
            Catalog::StockImport,
            Catalog::OrderRemainderCancellation,
            Catalog::DeliveryDate,
            Catalog::OrderDeliveryDate,
            Catalog::Reorder,
            Catalog::StockPurchase,
            Catalog::QuotationMail,
            Catalog::OrderMail,
            Catalog::InvoiceMail,
            Catalog::PurchaseOrderMail,
            Catalog::AssemblyOrder,
            Catalog::AssemblyCompletion,
            Catalog::ManageUsers,
            Catalog::ArticleRegistration,
            Catalog::PartnerRegistration,
            Catalog::RecordTagging,
            Catalog::CompanyProfile,
            Catalog::ServiceCase,
            Catalog::WorkingTime,
            Catalog::ConfirmationReview,
            Catalog::SupplierConfirmation,
            Catalog::AmendPurchase,
            Catalog::QuotationIssue,
            Catalog::QuotationDecision,
            Catalog::PurchaseOrderIssue,
            Catalog::BillOfMaterials,
            Catalog::ArticleClasses,
        ] {
            if operation == Catalog::Quote && !quote_enabled {
                continue;
            }
            let mut granted = true;
            for permission in operation.permissions() {
                match auth.authorize(headers, permission) {
                    Ok(verified) => scope = Some(verified),
                    Err(Denial::Forbidden) => {
                        granted = false;
                        if !denied.contains(permission) {
                            denied.push(*permission);
                        }
                    }
                    Err(denial) => return Err(super::denial_status(denial)),
                }
            }
            if granted {
                catalog.push(operation);
            }
        }
        let scope = scope
            .filter(|_| !catalog.is_empty())
            .ok_or(StatusCode::FORBIDDEN)?;
        if auth
            .authorize(headers, intent::PURCHASE_PRICE_READ)
            .is_err()
        {
            denied.push(intent::PURCHASE_PRICE_READ);
        }
        Ok(Self {
            scope,
            catalog,
            denied,
            local: Vec::new(),
        })
    }
}

async fn evaluate(State(workspace): State<Arc<Workspace>>, request: Request) -> Response {
    if events::requested(request.headers()) {
        return events::stream(workspace, request);
    }
    evaluate_goal(workspace, request, events::Progress::default())
        .await
        .into_response()
}

async fn evaluate_goal(
    workspace: Arc<Workspace>,
    request: Request,
    progress: events::Progress,
) -> Result<Json<ResultBody>, StatusCode> {
    let mut conversation = None;
    let result = answer_goal(workspace.clone(), request, progress, &mut conversation).await;
    if let (Some((scope, session, question)), Ok(Json(body))) = (conversation, &result) {
        let (text, kept) = match body {
            ResultBody::AssistantAnswer { answer, .. } => (answer.memorable(), answer.kept()),
            _ => ("", Default::default()),
        };
        let notes = &workspace.notes;
        notes.note(scope, session, &question, text, kept);
    }
    result
}

/// One goal; `conversation` is set to the assistant conversation it belongs to.
async fn answer_goal(
    workspace: Arc<Workspace>,
    request: Request,
    progress: events::Progress,
    conversation: &mut Option<(Scope, Uuid, String)>,
) -> Result<Json<ResultBody>, StatusCode> {
    let _slot = workspace
        .requests
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let quote_enabled = workspace.owners.quote_enabled();
    let mut grants = Grants::resolve(&workspace.auth, request.headers(), quote_enabled)?;
    grants.local = workspace.local.offer(request.headers(), &workspace.owners);
    let mut bearer = request
        .headers()
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?
        .clone();
    bearer.set_sensitive(true);
    let headers = request.headers().clone();
    let accept_language = headers.get(header::ACCEPT_LANGUAGE).cloned();
    let goal = Goal::extract(request).await?;
    if matches!(
        goal.mode,
        Some(GoalMode::ArticleSearchV1 | GoalMode::ArticleEvidenceV1)
    ) {
        if !grants.catalog.contains(&Catalog::Article) {
            return Err(StatusCode::FORBIDDEN);
        }
        if goal.warehouse_id.is_some() || goal.quote_selection.is_some() || goal.assistant_fields()
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        let evidence_mode = matches!(goal.mode, Some(GoalMode::ArticleEvidenceV1));
        if evidence_mode && !retrieval::valid_query(&goal.text) {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let result = workspace
            .owners
            .search_articles(&goal.text, ArticleRanking::Literal, grants.scope, &bearer)
            .await?;
        let classical = ranked_result(result);
        if !evidence_mode {
            return Ok(Json(classical));
        }
        let retrieval = retrieval::observe(
            workspace.article_retrieval_fixture.as_ref(),
            &workspace.owners,
            grants.scope,
            &bearer,
            &goal.text,
        )
        .await;
        return Ok(Json(ResultBody::ArticleEvidence {
            classical: Box::new(classical),
            retrieval,
        }));
    }
    let assistant_mode = matches!(goal.mode, Some(GoalMode::AssistantV1));
    let question = goal.text.trim();
    let language = assistant::Language::preferred(accept_language.as_ref(), question);
    let longest = if assistant_mode {
        MAX_ASSISTANT_QUESTION_BYTES
    } else {
        MAX_QUESTION_BYTES
    };
    if question.is_empty() || goal.text.len() > longest || goal.text.chars().any(char::is_control) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if goal.assistant_fields() && !assistant_mode
        || assistant_mode && goal.quote_selection.is_some()
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let warehouse = goal.warehouse()?;
    if assistant_mode {
        *conversation = Some((grants.scope, goal.session()?, question.to_owned()));
    }
    // With a model every question is the model's. The simple assistant below answers when there
    // is none, and steps in while the model cannot be reached.
    let mut away = None;
    if goal.for_the_model() {
        match assistant_goal(
            &workspace, &grants, &goal, language, warehouse, &bearer, &progress,
        )
        .await?
        {
            Modelled::Answered(body) => return Ok(body),
            Modelled::Failed(reason) => away = Some(reason),
            Modelled::Off => {}
        }
    }
    let Json(body) = simple_goal(
        &workspace,
        &grants,
        &headers,
        &goal,
        language,
        warehouse,
        &bearer,
        quote_enabled,
    )
    .await?;
    Ok(Json(match away {
        Some(reason) => body.instead_of_the_model(reason, language),
        None => body,
    }))
}

/// A goal without a model: exact questions, commands and searches in fixed wording, and what a
/// page sends about one record.
#[allow(clippy::too_many_arguments)]
async fn simple_goal(
    workspace: &Workspace,
    grants: &Grants,
    headers: &HeaderMap,
    goal: &Goal,
    language: assistant::Language,
    warehouse: Option<Uuid>,
    bearer: &HeaderValue,
    quote_enabled: bool,
) -> Result<Json<ResultBody>, StatusCode> {
    let assistant_mode = matches!(goal.mode, Some(GoalMode::AssistantV1));
    let question = goal.text.trim();
    // "Zurück zu Zarwenko:" and "Keine Buchung." say nothing the answer needs; "this order"
    // is the order of the last answer.
    let cleaned;
    let question = if assistant_mode {
        let session = goal.session()?;
        let noted = workspace.notes.recall(grants.scope, session);
        cleaned = assistant::with_order(assistant::clean(question), &noted);
        // Answers follow the person's language, not the words of one question.
        if let Some((dates, _)) = assistant::days_asked(&cleaned)
            .filter(|_| goal.document_id.is_none() && goal.request_id.is_none())
        {
            if warehouse.is_some() {
                return Err(StatusCode::BAD_REQUEST);
            }
            let answer = assistant::answer_days(&cleaned, &dates, &noted, language);
            return Ok(answered(Source::Deterministic, answer, language));
        }
        if goal.document_id.is_none()
            && goal.request_id.is_none()
            && let Some(answer) = assistant::which(&cleaned, &noted, language)
                .or_else(|| assistant::impossible_count(&cleaned, &noted, language))
        {
            return Ok(answered(Source::Deterministic, answer, language));
        }
        cleaned.as_str()
    } else {
        question
    };
    // A file the person uploaded is checked by Master Data; the assistant prepares applying
    // it, without a model, and nothing is written until the person confirms.
    let selected_import = match (goal.import_id.as_deref(), goal.stock_import_id.as_deref()) {
        (Some(_), Some(_)) => return Err(StatusCode::BAD_REQUEST),
        (Some(import), None) => Some(assistant::import_command(canonical_id(import)?, question)),
        (None, Some(import)) => Some(assistant::stock_import_command(
            canonical_id(import)?,
            question,
        )),
        (None, None) => None,
    };
    if let Some(command) = selected_import {
        if warehouse.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        if !command.served(&workspace.owners) {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let mut answer = assistant::prepare_exactly(
            command.in_language(language),
            &workspace.owners,
            &grants.catalog,
            &grants.denied,
            grants.scope,
            bearer,
        )
        .await?;
        workspace.propose(grants.scope, &mut answer)?;
        return Ok(answered(Source::Deterministic, answer, language));
    }
    // A file or a mailed request the person gave the assistant: a proposal from its text,
    // prepared with the person's own rights, nothing written before they confirm.
    if goal.document_id.is_some() || goal.request_id.is_some() {
        if warehouse.is_some() || !assistant_mode {
            return Err(StatusCode::BAD_REQUEST);
        }
        if !workspace.owners.serves(owner::Owner::Documents) {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let mut words = question.to_owned();
        let recognized = match (goal.document_id.as_deref(), goal.request_id.as_deref()) {
            (Some(id), None) => {
                let attached = assistant::read_document(
                    &workspace.owners,
                    canonical_id(id)?,
                    grants.scope,
                    bearer,
                )
                .await?
                .ok_or(StatusCode::NOT_FOUND)?;
                assistant::Recognized::attached(question, attached)
            }
            (None, Some(id)) => {
                let request = assistant::read_request(
                    &workspace.owners,
                    canonical_id(id)?,
                    grants.scope,
                    bearer,
                )
                .await?
                .ok_or(StatusCode::NOT_FOUND)?;
                words = request.own_words().to_owned();
                let asked = request.lines.iter().find_map(|line| {
                    assistant::recognize_command(line)
                        .filter(|command| command.served(&workspace.owners))
                        .map(|command| (line, command))
                });
                match (asked, request.attached) {
                    // "Lege Artikel SM-48 Servomotor an" with a data sheet: both together.
                    (Some((line, command)), Some(attached)) if command.registers() => {
                        assistant::Recognized::attached(line, attached)
                    }
                    (Some((_, command)), _) => command,
                    (None, Some(attached)) => {
                        assistant::Recognized::attached(&request.body, attached)
                    }
                    (None, None) => {
                        return Ok(clarify_assistant(
                            Clarification::Unsupported,
                            &typed_tools(workspace, grants, bearer).await,
                            question,
                            language,
                        ));
                    }
                }
            }
            _ => return Err(StatusCode::BAD_REQUEST),
        };
        // Rules read a data sheet; the model also reads the lines of an invoice.
        let (recognized, source, away) =
            read_file(workspace, grants.scope, goal, bearer, &words, recognized).await;
        let mut answer = assistant::prepare_exactly(
            recognized.in_language(language),
            &workspace.owners,
            &grants.catalog,
            &grants.denied,
            grants.scope,
            bearer,
        )
        .await?;
        workspace.propose(grants.scope, &mut answer)?;
        let Json(body) = answered(source, answer, language);
        return Ok(Json(match away {
            Some(reason) => body.instead_of_the_model(reason, language),
            None => body,
        }));
    }
    if assistant_mode && let Some(change) = assistant::users::recognize(question) {
        if !grants.catalog.contains(&Catalog::ManageUsers) {
            return Err(StatusCode::FORBIDDEN);
        }
        if warehouse.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut answer = assistant::users::prepare(change, workspace, grants, bearer).await?;
        workspace.propose(grants.scope, &mut answer)?;
        return Ok(answered(Source::Deterministic, answer, language));
    }
    if assistant_mode && let Some(review) = assistant::confirmation::recognize(question) {
        if !grants.catalog.contains(&Catalog::ConfirmationReview) {
            return Err(StatusCode::FORBIDDEN);
        }
        if warehouse.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut answer =
            assistant::confirmation::review(review, &workspace.owners, grants, bearer).await?;
        workspace.propose(grants.scope, &mut answer)?;
        return Ok(answered(Source::Deterministic, answer, language));
    }
    if assistant_mode && let Some(from) = assistant::from_mail::recognize(question) {
        if warehouse.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        if !workspace.owners.serves(owner::Owner::Documents) {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let mut answer =
            assistant::from_mail::prepare(from, &workspace.owners, grants, bearer).await?;
        workspace.propose(grants.scope, &mut answer)?;
        return Ok(answered(Source::Deterministic, answer, language));
    }
    // Questions an owner's typed tool answers exactly, and follow-ups on the last result,
    // need no model.
    let lookup = assistant::recognize_lookup(question).or_else(|| {
        assistant::recognize_list(question).filter(|_| {
            assistant::recognize(question).is_none()
                && assistant::recognize_command(question).is_none()
        })
    });
    if assistant_mode && let Some(lookup) = lookup {
        let session = goal.session()?;
        if lookup.attention_today() {
            let german = language == assistant::Language::German;
            let (text, records) = tasks::today::told(workspace, headers, german).await?;
            let answer = assistant::for_today(text, &records);
            return Ok(answered(Source::Deterministic, answer, language));
        }
        let typed = typed_tools(workspace, grants, bearer).await;
        let previous = workspace.memory.recall(grants.scope, session);
        if lookup.follows_up() && previous.is_none() {
            return Ok(clarify_assistant(
                Clarification::FollowUp,
                &typed,
                question,
                language,
            ));
        }
        let kept = lookup.kept();
        return match assistant::answer_lookup(
            lookup,
            previous.as_ref(),
            &typed,
            &workspace.owners,
            grants.scope,
            bearer,
        )
        .await?
        {
            Ok(answer) => {
                if let Some(result) = answer.result().filter(|_| kept) {
                    workspace
                        .memory
                        .remember(grants.scope, session, result.clone());
                }
                Ok(answered(Source::Deterministic, answer, language))
            }
            Err(reason) => Ok(clarify_assistant(reason, &typed, question, language)),
        };
    }
    // Clear process questions are answered from owner facts without a model.
    if let Some(recognized) =
        assistant::recognize(question).filter(|recognized| recognized.served(&workspace.owners))
    {
        if goal.quote_selection.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let answer = assistant::answer_exactly(
            recognized.in_language(language),
            &workspace.owners,
            &grants.catalog,
            grants.scope,
            bearer,
        )
        .await?;
        return Ok(answered(Source::Deterministic, answer, language));
    }
    // Clear commands are prepared from owner facts without a model; nothing is written
    // until the person confirms the stored proposal.
    if assistant_mode
        && let Some(command) = assistant::recognize_command(question)
            .filter(|command| command.served(&workspace.owners))
    {
        if warehouse.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut answer = assistant::prepare_exactly(
            command.in_language(language),
            &workspace.owners,
            &grants.catalog,
            &grants.denied,
            grants.scope,
            bearer,
        )
        .await?;
        workspace.propose(grants.scope, &mut answer)?;
        return Ok(answered(Source::Deterministic, answer, language));
    }
    let mut parsed = intent::parse(question);
    if assistant_mode {
        // Exact identifiers and recognized functions are answered; for the rest the person
        // sees what can be asked here.
        parsed = match parsed {
            Parse::Clarify(
                Clarification::Unsupported
                | Clarification::Reorder
                | Clarification::Threshold
                | Clarification::Warehouse,
            )
            | Parse::Paraphrase(Catalog::Article | Catalog::Stock) => {
                if let Some(reason) = intent::requested_action(question) {
                    Parse::Clarify(reason)
                } else {
                    let typed = typed_tools(workspace, grants, bearer).await;
                    return Ok(without_model(workspace, grants, &typed, question, language));
                }
            }
            other => other,
        };
    }
    if let Some(selection) = &goal.quote_selection
        && (!selection.valid() || quote::quote_text(question).is_none())
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let (intent, source) = match parsed {
        Parse::Read(intent) => (intent, Source::Deterministic),
        Parse::Clarify(reason) => return Ok(clarify(reason)),
        Parse::Paraphrase(candidate) => {
            if candidate == Catalog::Quote && !quote_enabled {
                return Ok(clarify(Clarification::QuoteUnavailable));
            }
            if !grants.catalog.contains(&candidate) {
                return Err(StatusCode::FORBIDDEN);
            }
            if candidate == Catalog::Stock && warehouse.is_none() {
                return Ok(clarify(Clarification::Warehouse));
            }
            let Some(model) = workspace.model().filter(|_| goal.allow_model) else {
                if assistant_mode {
                    let typed = typed_tools(workspace, grants, bearer).await;
                    return Ok(without_model(workspace, grants, &typed, question, language));
                }
                return Ok(clarify(Clarification::ModelDisabled));
            };
            match model.classify(grants.scope, question, candidate).await {
                Ok(intent) => (intent, Source::Model),
                Err(reason) => return Ok(clarify(reason)),
            }
        }
    };
    if !grants.catalog.contains(&intent.catalog()) {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Intent::ArticleSearch(text) = &intent {
        if warehouse.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let result = workspace
            .owners
            .search_articles(text, ArticleRanking::ExactSkuFirst, grants.scope, bearer)
            .await?;
        if assistant_mode && result.2 {
            return Ok(no_article(workspace, grants, bearer, text, result.0, language).await);
        }
        return Ok(Json(ranked_result(result)));
    }
    if let Intent::Partner(role, text) = &intent {
        if warehouse.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let result = workspace
            .owners
            .search_partners(*role, text, grants.scope, bearer)
            .await?;
        if assistant_mode && result.2 {
            let searched = match role {
                PartnerRole::Customer => assistant::Searched::Customers,
                PartnerRole::Supplier => assistant::Searched::Suppliers,
            };
            return Ok(nothing_found(searched, text, result.0, language));
        }
        return Ok(Json(ranked_result(result)));
    }
    if let Intent::Quote(commercial) = intent {
        let mut handoff =
            quote::Handoff::new(commercial, goal.quote_selection.clone().unwrap_or_default());
        workspace
            .owners
            .preview_quote(&mut handoff, grants.scope, bearer)
            .await?;
        return Ok(Json(ResultBody::SupplierQuoteReview {
            source,
            handoff: Box::new(handoff),
        }));
    }
    let sku = match &intent {
        Intent::Sku(sku) if assistant_mode => Some(sku.clone()),
        _ => None,
    };
    let Some(read) = workspace.owners.read(intent, warehouse) else {
        return Ok(clarify(Clarification::Warehouse));
    };
    let observation = read.observe(grants.scope, bearer).await?;
    let evidence = read.evidence;
    if let (Observation::Missing(Missing::Article), Some(sku)) = (&observation, sku) {
        return Ok(no_article(workspace, grants, bearer, &sku, evidence, language).await);
    }
    Ok(Json(match observation {
        Observation::Answer(data) => ResultBody::Answer {
            source,
            evidence,
            data,
        },
        Observation::Missing(Missing::Article) => ResultBody::NoMatch { source, evidence },
        Observation::Missing(Missing::StockEvidence) => {
            ResultBody::NoStockEvidence { source, evidence }
        }
    }))
}

/// The owners' typed tools for this caller, then Registry's own.
async fn typed_tools(
    workspace: &Workspace,
    grants: &Grants,
    bearer: &HeaderValue,
) -> Vec<assistant::Offered> {
    let mut typed = assistant::discover(&workspace.owners, grants.scope, bearer).await;
    typed.retain(|tool| !grants.denied.contains(&tool.spec.permission.as_str()));
    typed.extend(grants.local.iter().cloned());
    typed
}

/// What became of a question for the model.
enum Modelled {
    Answered(Json<ResultBody>),
    /// The model could not answer: it is away, too slow, or its budget is used up.
    Failed(Clarification),
    /// This company has none, or the operator switched it off.
    Off,
}

/// The model this company uses: the one its administrator chose, kept in `managed`, or the
/// installation's. `None` when it has none.
async fn selected<'a>(
    workspace: &'a Workspace,
    scope: Scope,
    managed: &'a mut Option<assistant::Assistant<model::Live>>,
) -> Result<Option<&'a assistant::Assistant<model::Live>>, Clarification> {
    let policy = workspace
        .model
        .as_ref()
        .and_then(|model| model.policy.as_ref());
    let Some(policy) = policy else {
        return Ok(workspace.assistant());
    };
    *managed = match policy.read(scope).await {
        Ok(snapshot) => policy.assistant(&snapshot),
        Err(model::policy::Failure::Forbidden) => None,
        Err(_) => return Err(Clarification::ModelUnavailable),
    };
    Ok(managed.as_ref())
}

/// Lets the model read the articles in a file. Without it the rules read the file, and the
/// reason is told.
async fn read_file(
    workspace: &Workspace,
    scope: Scope,
    goal: &Goal,
    bearer: &HeaderValue,
    words: &str,
    recognized: assistant::Recognized,
) -> (assistant::Recognized, Source, Option<Clarification>) {
    let Some(file) = recognized.names_articles().filter(|_| goal.allow_model) else {
        return (recognized, Source::Deterministic, None);
    };
    let mut managed = None;
    let found = match selected(workspace, scope, &mut managed).await {
        Ok(Some(assistant)) => assistant.read_articles(scope, bearer, words, file).await,
        Ok(None) => Err(Clarification::ModelDisabled),
        Err(reason) => Err(reason),
    };
    match found {
        Ok(found) => (recognized.with_articles(found), Source::Model, None),
        Err(Clarification::ModelDisabled) => (recognized, Source::Deterministic, None),
        Err(reason) => (recognized, Source::Deterministic, Some(reason)),
    }
}

async fn assistant_goal(
    workspace: &Workspace,
    grants: &Grants,
    goal: &Goal,
    language: assistant::Language,
    warehouse: Option<Uuid>,
    bearer: &HeaderValue,
    progress: &events::Progress,
) -> Result<Modelled, StatusCode> {
    let session = goal.session()?;
    let mut managed = None;
    let assistant = match selected(workspace, grants.scope, &mut managed).await {
        Ok(Some(assistant)) => assistant,
        Ok(None) => return Ok(Modelled::Off),
        Err(reason) => return Ok(Modelled::Failed(reason)),
    };
    let typed = typed_tools(workspace, grants, bearer).await;
    let previous = workspace.memory.recall(grants.scope, session);
    let mut noted = workspace.notes.recall(grants.scope, session);
    noted.learn(|id| workspace.proposals.report(id, grants.scope));
    let request = assistant::Request {
        progress,
        question: goal.text.trim(),
        language,
        scope: grants.scope,
        session,
        effort: goal.effort.unwrap_or_default(),
        granted: &grants.catalog,
        denied: &grants.denied,
        warehouse,
        bearer,
        typed: &typed,
        previous: previous.as_ref(),
        noted: &noted,
    };
    match assistant.run(&workspace.owners, request).await {
        Ok(mut answer) => {
            workspace.propose(grants.scope, &mut answer)?;
            if let Some(result) = answer.result() {
                workspace
                    .memory
                    .remember(grants.scope, session, result.clone());
            }
            let body = answered(Source::Model, answer, language);
            Ok(Modelled::Answered(body))
        }
        Err(assistant::Stop::Clarify(Clarification::ModelDisabled)) => Ok(Modelled::Off),
        Err(assistant::Stop::Clarify(reason)) => Ok(Modelled::Failed(reason)),
        Err(assistant::Stop::Status(status)) => Err(status),
    }
}

async fn health(State(workspace): State<Arc<Workspace>>, headers: HeaderMap) -> Response {
    match workspace
        .auth
        .authorize_platform(&headers, "platform.health.read")
    {
        Ok(()) => {
            let config = workspace.model.as_deref();
            let chat = config.map_or_else(
                model::CapabilityStatus::disabled,
                model::Configuration::chat_status,
            );
            let mut capabilities = serde_json::json!({ "chat": chat });
            let mut body = serde_json::json!({
                "fast": workspace.model_health(),
                "last_observation": workspace.model().and_then(model::Router::last_observation),
                "configuration_error": config.and_then(|config| config.fast.as_ref().err()),
                "capabilities": capabilities,
            });
            // The legacy shape is unchanged unless the operator opts in to the assistant.
            if let Some(config) = config.filter(|config| config.assistant.is_some()) {
                body["assistant"] =
                    serde_json::json!(workspace.assistant().map(assistant::Assistant::health));
                capabilities["assistant"] = serde_json::json!(config.assistant_status());
                body["capabilities"] = capabilities;
            }
            Json(body).into_response()
        }
        Err(denial) => super::denial_status(denial).into_response(),
    }
}

fn config_path() -> Option<PathBuf> {
    env::var_os("NABS_WORKSPACE_INTENT_CONFIG").map(PathBuf::from)
}

pub(super) fn load(
    auth: Auth,
    database: &mongodb::Database,
    access: Option<Arc<crate::access::Access>>,
) -> io::Result<(Router, Option<Notices>)> {
    match config_path() {
        Some(path) => {
            let (config, file) = admin::ConfigFile::load(path)?;
            let fixture = retrieval::load().unwrap_or_else(|_| {
                tracing::warn!("Synthetic Article retrieval disabled: invalid fixture file");
                None
            });
            router(auth, config, Some((file, database)), fixture, access)
        }
        None => Ok((admin::router(auth, None, None), None)),
    }
}

pub(crate) use tasks::notices::Notice;

/// Every kind of derived notice, for the person's notification settings.
pub(crate) fn notice_codes() -> &'static [&'static str] {
    tasks::notices::CODES
}

/// What the Workspace tells a person about their areas' work, for the inbox.
#[derive(Clone)]
pub(crate) struct Notices(Arc<Workspace>);

impl Notices {
    /// Reads back the proposals that waited for a person before a restart.
    pub(crate) async fn restore_proposals(&self) -> mongodb::error::Result<()> {
        self.0.proposals.restore().await
    }

    pub(crate) async fn index(&self) -> mongodb::error::Result<()> {
        if let Some(time) = self.0.owners.time() {
            time.indexes().await?;
        }
        if let Some(notes) = self.0.owners.notes() {
            notes.indexes().await?;
        }
        Ok(())
    }

    pub(crate) async fn derive(
        &self,
        headers: &axum::http::HeaderMap,
        retention: time::Duration,
    ) -> Result<Vec<Notice>, StatusCode> {
        tasks::notices::derive(&self.0, headers, retention).await
    }
}

/// `registry provision-model-ledger`: explicitly create the budget ledger named by the
/// configuration, once, with zero spend. It never overwrites an existing ledger.
pub(super) fn provision_ledger() -> io::Result<std::path::PathBuf> {
    let invalid = |message| io::Error::other(message);
    let path = config_path()
        .map(admin::ConfigFile::load)
        .transpose()?
        .and_then(|(config, _)| config.model)
        .and_then(|model| model.ledger_file().map(std::path::Path::to_path_buf))
        .filter(|path| path.is_absolute())
        .ok_or_else(|| invalid("The configuration needs an absolute model.budget.ledger_file"))?;
    usage::Ledger::provision(&path)?;
    Ok(path)
}

fn router(
    auth: Auth,
    config: Config,
    runtime: Option<(admin::ConfigFile, &mongodb::Database)>,
    article_retrieval_fixture: Option<retrieval::Fixtures>,
    access: Option<Arc<crate::access::Access>>,
) -> io::Result<(Router, Option<Notices>)> {
    let owners = Owners::new(
        config.master_data,
        config.inventory,
        config.procurement,
        config.sales,
        config.manufacturing,
        config.documents,
    )
    .ok_or_else(|| io::Error::other("Workspace owner sockets must be literal loopback"))?
    .with_time(
        runtime
            .as_ref()
            .map(|(_, database)| working_time::Store::new(database)),
    )
    .with_notes(
        runtime
            .as_ref()
            .map(|(_, database)| partner_notes::Store::new(database)),
    );
    let model = config
        .model
        .map(|config| match &runtime {
            Some((file, database)) => config.build_managed(database, file.digest()),
            None => Ok(config.build()),
        })
        .transpose()?
        .map(Arc::new);
    let tasks = tasks::Tasks {
        store: runtime
            .as_ref()
            .map(|(_, database)| tasks::Store::new(database)),
        access: access.clone(),
    };
    let database = runtime.as_ref().map(|(_, database)| *database);
    let admin = admin::router(auth.clone(), model.clone(), runtime.map(|(file, _)| file));
    let state = Workspace {
        tasks,
        access: access
            .as_ref()
            .map(|a| crate::access::routes(Some(a.clone()))),
        local: assistant::Local::new(auth.clone(), access.clone(), model.clone()),
        auth,
        owners,
        model,
        article_retrieval_fixture,
        requests: Semaphore::new(4),
        reads: Semaphore::new(crate::READ_SLOTS),
        proposals: proposal::Proposals::new(database),
        memory: assistant::Memory::default(),
        notes: assistant::Notes::default(),
    };
    let state = Arc::new(state);
    let mcp = database.map_or_else(Router::new, |database| {
        mcp::routes(state.clone(), access, database)
    });
    Ok((
        goal_routes(state.clone()).merge(admin).merge(mcp),
        Some(Notices(state)),
    ))
}

fn goal_routes(state: Arc<Workspace>) -> Router {
    Router::new()
        .route("/v1/workspace/goals", post(evaluate))
        .route("/v1/workspace/attention-today", get(attention::today))
        .route("/v1/workspace/partners/{id}/file", get(partner_file::file))
        .route("/v1/workspace/tasks", get(tasks::list))
        .route("/v1/workspace/today", get(tasks::today::today))
        .route("/v1/workspace/tasks/taken-over", get(tasks::taken_over))
        .route(
            "/v1/workspace/tasks/{id}/take-over",
            post(tasks::take_over).delete(tasks::release),
        )
        .route(
            "/v1/workspace/absence",
            get(tasks::my_absence).put(tasks::put_my_absence),
        )
        .route("/v1/workspace/absences", get(tasks::absences))
        .route(
            "/v1/admin/users/{userId}/absence",
            axum::routing::put(tasks::put_user_absence),
        )
        .route(
            "/v1/workspace/proposals/{id}",
            get(proposal::show).delete(proposal::cancel),
        )
        .route(
            "/v1/workspace/proposals/{id}/confirmation",
            post(proposal::confirm),
        )
        .route("/v1/admin/workspace-model-health", get(health))
        .merge(working_time::routes())
        .merge(order_checks::routes())
        .layer(DefaultBodyLimit::max(2048))
        .merge(partner_notes::routes())
        .merge(
            Router::new()
                .route(
                    "/v1/workspace/calculation-suggestions",
                    post(calculation::suggest),
                )
                .layer(DefaultBodyLimit::max(calculation::BODY_LIMIT)),
        )
        .with_state(state)
}
