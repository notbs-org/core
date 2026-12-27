//! Bounded model orchestration for the Registry workspace gateway.
//!
//! There are two assistants over the same reads, checks and prepared commands. With a model
//! (`agent`) every question goes to the model, which chooses from the `toolbox`. Without one, a
//! fixed set of questions and commands is recognized by its wording (`process`, `lookup`,
//! `actions` and their neighbours); that set is complete and does not grow.
//!
//! Both read only through the owner services with the caller's own credentials, and return an
//! answer with the evidence it was based on, or a command prepared for the person to confirm.
//! A model never grants authorization, never writes, never sees credentials or scope, and
//! never reaches a database.
mod actions;
mod agent;
mod amount;
mod assembly;
mod calculate;
mod company;
pub(super) mod confirmation;
mod conversation;
mod correction;
mod delivery;
mod difference;
mod export;
mod external;
mod facts;
mod figures;
pub(super) mod from_mail;
mod import_rows;
mod invoices;
mod latest;
mod local;
mod lookup;
mod mail;
mod note;
mod numbered;
mod offer;
mod packages;
mod papers;
mod partner;
mod parts_list;
mod process;
mod program;
mod reading;
mod records;
mod register;
mod reliability;
mod reserved;
mod service_case;
mod stage;
mod stock;
mod tagging;
mod toolbox;
mod tools;
mod typed;
pub(super) mod users;
mod working_time;

use super::{
    intent::{Catalog, Clarification},
    model::AllowedScope,
    owner::Owners,
    usage::{Cost, Ledger, Sessions},
};
use axum::http::{HeaderValue, StatusCode};
use nabs_assistant_tools::{Column, Table};
use nabs_identity::Scope;
use nabs_model_adapter::v1::{
    CallBudget, ChatMessage, ChatRole, FallbackReason, ModelAdapter, ModelError, ModelOutcome,
    ModelOutput, ModelProvider, ModelRequest, Reply, ToolOffer,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    future::pending,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Semaphore, time::Instant};
use tools::{Citation, Context, Invocation, Outcome, SeenIds, Tool};
use uuid::Uuid;

pub(in crate::workspace) use actions::{
    Kind, Prepared, Recognized, forms as command_forms, import as import_command,
    recognize as recognize_command, stock_import as stock_import_command,
};
pub(in crate::workspace) use conversation::{
    Noted, Notes, answer_days, clean, days_asked, impossible_count, which, with_order,
};
pub(in crate::workspace) use external::{Readable, readable};
pub(in crate::workspace) use local::Local;
pub(in crate::workspace) use lookup::{
    answer as answer_lookup, examples as lookup_examples, recognize as recognize_lookup,
    recognize_list,
};
pub(in crate::workspace) use numbered::product as delivered_product;
pub(in crate::workspace) use process::{Language, answer as answer_exactly, recognize};
pub(in crate::workspace) use program::{Proposable, proposable};
pub(in crate::workspace) use register::{read_document, read_request};
pub(in crate::workspace) use typed::{Capability, Memory, Offered, capabilities, discover};

/// What a plain search in the assistant looked through.
#[derive(Clone, Copy)]
pub(in crate::workspace) enum Searched {
    Articles,
    /// Articles, then the serial numbers of delivered products.
    Numbers,
    Customers,
    Suppliers,
}

/// An empty search, said plainly: what was searched for, where, and what to try next.
pub(in crate::workspace) fn nothing_found(
    searched: Searched,
    text: &str,
    evidence: String,
    language: Language,
) -> Answer {
    let english = language == Language::English;
    let answer = match (searched, english) {
        (Searched::Articles, false) => format!(
            "Keine Artikel zu „{text}“ gefunden. Gesucht wurde in Artikelnummern und \
             Bezeichnungen. Versuche einen kürzeren oder anderen Begriff, die Einzahl, die \
             Artikelnummer oder die Bezeichnung in der Sprache der Stammdaten."
        ),
        (Searched::Articles, true) => format!(
            "No articles found for “{text}”. Article numbers and names were searched. Try a \
             shorter or different term, the singular, the article number, or the name in the \
             language of the master data."
        ),
        (Searched::Numbers, false) => format!(
            "Zu „{text}“ gibt es keinen Artikel und kein ausgeliefertes Produkt mit dieser \
             Seriennummer. Prüfe die Schreibweise."
        ),
        (Searched::Numbers, true) => format!(
            "There is no article “{text}” and no delivered product with this serial number. \
             Check the spelling."
        ),
        (Searched::Customers, false) => format!(
            "Keine Kunden zu „{text}“ gefunden. Gesucht wurde in Kundennummern und Namen. \
             Versuche einen Namensteil oder die Kundennummer."
        ),
        (Searched::Customers, true) => format!(
            "No customers found for “{text}”. Customer codes and names were searched. Try \
             part of the name or the customer code."
        ),
        (Searched::Suppliers, false) => format!(
            "Keine Lieferanten zu „{text}“ gefunden. Gesucht wurde in Lieferantennummern und \
             Namen. Versuche einen Namensteil oder die Lieferantennummer."
        ),
        (Searched::Suppliers, true) => format!(
            "No suppliers found for “{text}”. Supplier codes and names were searched. Try \
             part of the name or the supplier code."
        ),
    };
    let tool = match searched {
        Searched::Articles | Searched::Numbers => Tool::ArticleSearch,
        Searched::Customers | Searched::Suppliers => Tool::PartnerSearch,
    };
    Answer {
        answer: Some(answer),
        grounding: Grounding::Verified,
        steps: vec![Step {
            step: 1,
            tool: tool.name().to_owned(),
            arguments: json!({"query": text}),
            evidence,
            outcome: Outcome::NoMatch,
            data: Value::Null,
            data_truncated: false,
            sources: Vec::new(),
        }],
        sources: Vec::new(),
        missing_permissions: Vec::new(),
        candidates: Vec::new(),
        proposal: None,
        prepared: None,
        result: None,
        customer_text: None,
        usage: Usage::default(),
    }
}

/// Prepare a recognized command from owner facts, without a model. Nothing is written.
pub(in crate::workspace) async fn prepare_exactly(
    recognized: actions::Recognized,
    owners: &Owners,
    granted: &[Catalog],
    denied: &[&'static str],
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Answer, StatusCode> {
    let mut run = process::Run::new(
        owners,
        granted,
        denied,
        scope,
        bearer,
        process::Language::English,
    );
    actions::prepare_recognized(recognized, &mut run).await?;
    Ok(run.finish())
}

const WINDOW: Duration = Duration::from_secs(60);
/// Chat template overhead of one call, in tokens.
const TEMPLATE_TOKENS: u32 = 64;
/// Input bytes allowed per declared input token: 5/2, below the roughly three bytes a token
/// of this JSON holds, as a safety margin.
const BYTES_PER_TOKEN_NUMERATOR: usize = 5;
const BYTES_PER_TOKEN_DENOMINATOR: usize = 2;

fn default_model_calls() -> u8 {
    8
}
fn default_tool_calls() -> u8 {
    12
}
fn default_deadline_ms() -> u64 {
    90_000
}
fn default_request_tokens() -> u32 {
    131_072
}
fn default_session_tokens() -> u64 {
    1_048_576
}
fn default_concurrent() -> u32 {
    8
}
fn default_per_minute() -> u16 {
    120
}
fn default_output_tokens() -> u32 {
    1536
}

/// Operator limits. Every value has a hard ceiling so a typo cannot lift a bound.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Limits {
    #[serde(default = "default_model_calls")]
    max_model_calls: u8,
    #[serde(default = "default_tool_calls")]
    max_tool_calls: u8,
    #[serde(default = "default_deadline_ms")]
    deadline_ms: u64,
    #[serde(default = "default_request_tokens")]
    max_request_tokens: u32,
    #[serde(default = "default_session_tokens")]
    session_token_limit: u64,
    #[serde(default = "default_concurrent")]
    max_concurrent: u32,
    #[serde(default = "default_per_minute")]
    model_calls_per_minute: u16,
    /// An optional extra cap on prompt bytes. Without it the lane's configured input
    /// tokens alone bound the prompt.
    #[serde(default)]
    max_input_bytes: Option<usize>,
    #[serde(default = "default_output_tokens")]
    max_output_tokens: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_model_calls: default_model_calls(),
            max_tool_calls: default_tool_calls(),
            deadline_ms: default_deadline_ms(),
            max_request_tokens: default_request_tokens(),
            session_token_limit: default_session_tokens(),
            max_concurrent: default_concurrent(),
            model_calls_per_minute: default_per_minute(),
            max_input_bytes: None,
            max_output_tokens: default_output_tokens(),
        }
    }
}

impl Limits {
    pub(super) fn valid(&self) -> bool {
        (1..=12).contains(&self.max_model_calls)
            && (1..=16).contains(&self.max_tool_calls)
            && (1000..=120_000).contains(&self.deadline_ms)
            && (1..=262_144).contains(&self.max_request_tokens)
            && (1..=4_194_304).contains(&self.session_token_limit)
            && (1..=16).contains(&self.max_concurrent)
            && (1..=600).contains(&self.model_calls_per_minute)
            && self
                .max_input_bytes
                .is_none_or(|bytes| (2048..=1024 * 1024).contains(&bytes))
            && (16..=4096).contains(&self.max_output_tokens)
    }
}

/// One routed model with its call budget and price.
pub(super) struct Lane<P> {
    adapter: ModelAdapter<P>,
    budget: CallBudget,
    cost: Cost,
}

impl<P> Lane<P> {
    pub(super) fn new(
        provider: P,
        limits: &Limits,
        max_input_tokens: u32,
        cost: Cost,
    ) -> Option<Self> {
        // The prompt must fit the provider's configured context: its input tokens, less the
        // template, as an estimate of 2.5 bytes per token (a token of this JSON and text
        // holds about three). The configured tokens decide; a byte cap applies only when the
        // operator sets one.
        let bound = usize::try_from(max_input_tokens.checked_sub(TEMPLATE_TOKENS)?)
            .ok()?
            .saturating_mul(BYTES_PER_TOKEN_NUMERATOR)
            / BYTES_PER_TOKEN_DENOMINATOR;
        let max_input_bytes = limits.max_input_bytes.map_or(bound, |cap| cap.min(bound));
        (max_input_bytes >= 2048).then(|| Self {
            adapter: ModelAdapter::Enabled(provider),
            budget: CallBudget {
                max_input_bytes,
                max_output_bytes: usize::try_from(limits.max_output_tokens)
                    .unwrap_or(0)
                    .saturating_mul(8),
                max_input_tokens,
                max_output_tokens: limits.max_output_tokens,
            },
            cost,
        })
    }

    /// The most tokens one call with `input_bytes` of prompt can use. A token is at least one
    /// byte, so the prompt's bytes and the template overhead bound its input tokens; reserving
    /// the provider's whole declared context instead would let a long-context model make only
    /// one call per request.
    fn tokens(&self, input_bytes: usize) -> u64 {
        let input = u64::try_from(input_bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(u64::from(TEMPLATE_TOKENS))
            .min(u64::from(self.budget.max_input_tokens));
        input + u64::from(self.budget.max_output_tokens)
    }
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Effort {
    #[default]
    Standard,
    Deep,
}

pub(super) struct Assistant<P> {
    standard: Arc<Lane<P>>,
    deep: Option<Arc<Lane<P>>>,
    admission: Arc<Admission>,
}

/// Shared by every route selected from the same startup configuration.
pub(super) struct Admission {
    allowed: AllowedScope,
    limits: Limits,
    ledger: Arc<Ledger>,
    sessions: Sessions,
    slots: Semaphore,
    window: Mutex<Option<(Instant, u16)>>,
    last_observation: Mutex<Option<super::model::Observation>>,
    calls: Arc<super::model::Calls>,
}

/// What the caller asked, with identity and scope already verified by the gateway.
pub(super) struct Request<'a> {
    pub(super) progress: &'a super::events::Progress,
    pub(super) question: &'a str,
    /// The person's language, for sentences the gateway writes itself.
    pub(super) language: Language,
    pub(super) scope: Scope,
    pub(super) session: Uuid,
    pub(super) effort: Effort,
    pub(super) granted: &'a [Catalog],
    pub(super) denied: &'a [&'static str],
    pub(super) warehouse: Option<Uuid>,
    pub(super) bearer: &'a HeaderValue,
    /// The owners' typed tools this caller may run.
    pub(super) typed: &'a [Offered],
    /// The conversation's last result, for follow-up questions.
    pub(super) previous: Option<&'a Table>,
    /// The conversation's last questions and answers.
    pub(super) noted: &'a Noted,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Stop {
    Clarify(Clarification),
    Status(StatusCode),
}

#[derive(Default, Serialize)]
pub(super) struct Usage {
    model_calls: u8,
    tool_calls: u8,
    input_tokens: u64,
    output_tokens: u64,
    /// Calls whose provider reported no usage; their worst case stays charged.
    unreported_calls: u8,
    charged_micro_eur: u64,
    #[serde(skip)]
    request_tokens: u64,
}

#[derive(Serialize)]
pub(super) struct Step {
    step: u8,
    tool: String,
    arguments: Value,
    evidence: String,
    outcome: Outcome,
    data: Value,
    data_truncated: bool,
    /// The owner records this step read.
    sources: Vec<Citation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Grounding {
    /// Identifiers and numbers in the answer appear in the evidence or the question.
    Verified,
    /// The answer contained a figure absent from the evidence; only the evidence is returned.
    Withheld,
}

#[derive(Serialize)]
pub(super) struct Answer {
    answer: Option<String>,
    grounding: Grounding,
    steps: Vec<Step>,
    /// Every owner record the answer relies on, with its API path and Workspace page.
    sources: Vec<Citation>,
    /// Reads the answer could not include because the caller lacks these permissions.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing_permissions: Vec<&'static str>,
    /// Records a name matched when it named more than one; the person picks one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    candidates: Vec<actions::Candidate>,
    /// The stored command waiting for the person's confirmation.
    #[serde(skip_serializing_if = "Option::is_none")]
    proposal: Option<Value>,
    #[serde(skip)]
    prepared: Option<Prepared>,
    /// The typed table the answer is about, from the owner tool that produced it.
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Table>,
    /// A text to send to the customer, apart from what is said to the person asking.
    #[serde(skip_serializing_if = "Option::is_none")]
    customer_text: Option<String>,
    usage: Usage,
}

/// Starts the remark on an answer the model did not give.
const SIMPLE_ANSWER: &str = "\n(";

impl Answer {
    /// The answer's text, if it has one.
    pub(in crate::workspace) fn text(&self) -> Option<&str> {
        self.answer.as_deref()
    }

    /// What later turns may read of it. Document text is not read again by a model that may
    /// propose commands, and what was withheld is no example to follow.
    pub(in crate::workspace) fn memorable(&self) -> &str {
        if self.grounding == Grounding::Withheld || self.steps.iter().any(quoted) {
            return "";
        }
        let text = self.answer.as_deref().unwrap_or_default();
        text.split(SIMPLE_ANSWER).next().unwrap_or(text)
    }

    /// Says that this is the simple assistant's answer, and why the model gave none.
    pub(in crate::workspace) fn without_the_model(&mut self, why: Clarification, own: Language) {
        if let Some(answer) = self.answer.as_mut().filter(|_| self.prepared.is_none()) {
            answer.push_str(SIMPLE_ANSWER);
            answer.push_str(match (own, why) {
                (Language::German, Clarification::ModelBusy) => {
                    "Gerade kommen mehr Fragen, als das Sprachmodell pro Minute beantworten darf. Das ist die einfache Antwort ohne Modell.)"
                }
                (Language::English, Clarification::ModelBusy) => {
                    "There are more questions than the language model may answer per minute right now. This is the simple answer without it.)"
                }
                (Language::German, Clarification::ModelInvalid) => {
                    "Das Sprachmodell konnte seine Antwort nicht belegen. Das ist die einfache Antwort ohne Modell.)"
                }
                (Language::English, Clarification::ModelInvalid) => {
                    "The language model could not prove its answer. This is the simple answer without it.)"
                }
                (Language::German, _) => {
                    "Das Sprachmodell antwortet gerade nicht. Das ist die einfache Antwort ohne Modell.)"
                }
                (Language::English, _) => {
                    "The language model does not answer right now. This is the simple answer without it.)"
                }
            });
        }
    }

    fn with_steps(mut self, steps: Vec<Step>) -> Self {
        self.steps = steps;
        self
    }

    /// The command prepared for confirmation, to be stored by the gateway.
    pub(in crate::workspace) fn take_prepared(&mut self) -> Option<Prepared> {
        self.prepared.take()
    }

    /// Name the program that prepared the command, for the person who confirms it.
    pub(in crate::workspace) fn prepared_by(&mut self, program: &str) {
        if let Some(prepared) = &mut self.prepared {
            prepared.details["program"] = program.into();
        }
    }

    /// The stored proposal's ID and expiry.
    pub(in crate::workspace) fn proposed(&self) -> Option<(&str, &str)> {
        let proposal = self.proposal.as_ref()?;
        Some((proposal["id"].as_str()?, proposal["expires_at"].as_str()?))
    }

    pub(in crate::workspace) fn candidates(&self) -> &[actions::Candidate] {
        &self.candidates
    }

    pub(in crate::workspace) fn propose(&mut self, proposal: Value) {
        self.proposal = Some(proposal);
    }

    /// The typed result to keep for the conversation's follow-up questions.
    pub(in crate::workspace) fn result(&self) -> Option<&Table> {
        self.result.as_ref()
    }

    /// The tables of the answer as the person sees them: column labels in their language and
    /// no ID column a business number already names, in the result and in each step's table.
    pub(in crate::workspace) fn present(mut self, language: Language) -> Self {
        let german = language == Language::German;
        if let Some(table) = &mut self.result {
            if table.query.tool == stage::AT_RISK {
                stage::present(&mut table.rows, german);
            }
            table.present(german);
        }
        for step in &mut self.steps {
            let Some(data) = step
                .data
                .as_object_mut()
                .filter(|data| data.contains_key("query"))
            else {
                continue;
            };
            let Some(mut columns) = data
                .get("columns")
                .and_then(|columns| Vec::<Column>::deserialize(columns).ok())
            else {
                continue;
            };
            nabs_assistant_tools::present(&mut columns, german);
            if let Ok(columns) = serde_json::to_value(columns) {
                data.insert("columns".into(), columns);
            }
        }
        self
    }
}

/// The read tools a model gets for this caller: the owners' typed ones and Registry's own.
fn select(
    typed: &[Offered],
    granted: &[Catalog],
    context: &Context,
    owners: &Owners,
) -> (Vec<Offered>, Vec<Tool>) {
    // Prefer the owner's article schema for both model and exact reads. The ranked
    // search remains a fallback for older owners and internal command preparation.
    let typed: Vec<Offered> = typed
        .iter()
        .filter(|offered| match Tool::from_name(&offered.spec.name) {
            Some(Tool::ArticleSearch) => granted.contains(&Catalog::Article),
            Some(_) => false,
            None => true,
        })
        .cloned()
        .collect();
    let offered: Vec<Tool> = Tool::ALL
        .into_iter()
        .filter(|tool| {
            tool.for_model()
                && typed::find(&typed, tool.name()).is_none()
                && granted.contains(&tool.catalog())
                && tool.available(context, owners)
        })
        .collect();
    (typed, offered)
}

/// The sources of the given steps, each record once, in the order they were read.
fn cite<'a>(steps: impl IntoIterator<Item = &'a Step>) -> Vec<Citation> {
    let mut sources: Vec<Citation> = Vec::new();
    for source in steps.into_iter().flat_map(|step| &step.sources) {
        if !sources.contains(source) {
            sources.push(source.clone());
        }
    }
    sources
}

/// What the person is told instead of an answer the records do not prove: that, and what was
/// read. The figures of the withheld answer are not repeated.
fn unproven(steps: &[Step], language: Language) -> String {
    let mut read: Vec<&str> = Vec::new();
    for step in steps {
        let what = match (step.tool.as_str(), language) {
            ("article_search" | "article_by_sku" | "article_get", Language::German) => "Artikel",
            ("article_search" | "article_by_sku" | "article_get", _) => "articles",
            ("partner_search" | "partner_get" | "partner_file", Language::German) => "Partnerdaten",
            ("partner_search" | "partner_get" | "partner_file", _) => "partner details",
            ("search_documents", Language::German) => "Dokumente",
            ("search_documents", _) => "documents",
            ("list_records", _) => match (step.arguments["list"].as_str(), language) {
                (Some("invoices"), Language::German) => "Rechnungen",
                (Some("invoices"), _) => "invoices",
                (Some("supplier_invoices"), Language::German) => "Lieferantenrechnungen",
                (Some("supplier_invoices"), _) => "supplier invoices",
                (Some("orders"), Language::German) => "Aufträge",
                (Some("orders"), _) => "orders",
                (Some("purchase_orders"), Language::German) => "Bestellungen",
                (Some("purchase_orders"), _) => "purchase orders",
                (Some("quotations"), Language::German) => "Angebote",
                (Some("quotations"), _) => "quotations",
                (_, Language::German) => "Listen",
                _ => "lists",
            },
            (tool, language) if tool.contains("purchase_order") || tool == "open_po_lines" => {
                match language {
                    Language::German => "Bestellungen",
                    Language::English => "purchase orders",
                }
            }
            (tool, language) if tool.contains("invoice") => match language {
                Language::German => "Rechnungen",
                Language::English => "invoices",
            },
            (tool, language) if tool.contains("quotation") || tool.contains("calculation") => {
                match language {
                    Language::German => "Angebote",
                    Language::English => "quotations",
                }
            }
            (tool, language) if tool.contains("stock") || tool.contains("availability") => {
                match language {
                    Language::German => "Bestände",
                    Language::English => "stock levels",
                }
            }
            (tool, language) if tool.contains("order") => match language {
                Language::German => "Aufträge",
                Language::English => "orders",
            },
            (_, Language::German) => "weitere Daten",
            _ => "other records",
        };
        if !read.contains(&what) {
            read.push(what);
        }
    }
    let mut records: Vec<&str> = Vec::new();
    for source in steps.iter().flat_map(|step| &step.sources) {
        if let Some(label) = source
            .label
            .as_deref()
            .filter(|label| !records.contains(label))
        {
            records.push(label);
        }
    }
    records.truncate(5);
    let mut what = read.join(", ");
    if !records.is_empty() {
        what.push_str(&format!(" ({})", records.join(", ")));
    }
    // What the records themselves say needs no model and often answers the question.
    let mut facts = facts::read(steps, language);
    if !facts.is_empty() {
        facts.push(' ');
    }
    match language {
        Language::German => format!(
            "Das kann ich mit den gelesenen Daten nicht belegen, deshalb nenne ich keine Antwort. Gelesen habe ich: {what}. {facts}Frag bitte enger, zum Beispiel nach einer Nummer oder einem Zeitraum."
        ),
        Language::English => format!(
            "I cannot prove this from the records I read, so I give no answer. I read: {what}. {facts}Please ask more narrowly, for example about one number or period."
        ),
    }
}

/// Run one validated read with the caller's own credentials. Returns the bounded step for
/// the response and the owner's complete result.
async fn perform(
    number: u8,
    invocation: Invocation,
    context: &Context,
    owners: &Owners,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<(Step, Value), StatusCode> {
    let executed = tools::execute(&invocation, context, owners, scope, bearer).await?;
    let sources = tools::sources(&invocation, &executed);
    let (data, data_truncated) = tools::compact(&executed.data);
    let step = Step {
        step: number,
        tool: invocation.tool.name().to_owned(),
        arguments: invocation.arguments,
        evidence: executed.evidence,
        outcome: executed.outcome,
        data,
        data_truncated,
        sources,
    };
    Ok((step, executed.data))
}

#[derive(Serialize)]
pub(super) struct Health {
    standard: bool,
    deep: bool,
    monthly_limit_micro_eur: u64,
    reserved_micro_eur: u64,
    persistent_ledger: bool,
    last_observation: Option<super::model::Observation>,
}

/// When the assistant runs out of model calls, tool calls, input room or time, the last owner
/// table and the orders it read are still a correct answer to part of the question: return
/// them, saying how much there is, instead of failing. With neither the person gets `reason`.
fn partial(
    tables: Vec<(u8, Table)>,
    steps: Vec<Step>,
    usage: Usage,
    language: Language,
    reason: Clarification,
) -> Result<Answer, Stop> {
    let facts = facts::read(&steps, language);
    let table = tables.into_iter().last().map(|(_, table)| table);
    let Some((total, shown)) = table.as_ref().map(|table| (table.total, table.rows.len())) else {
        if facts.is_empty() {
            return Err(Stop::Clarify(reason));
        }
        let unfinished = match language {
            Language::German => "Die Frage ließ sich nicht vollständig auswerten.",
            Language::English => "I could not finish answering the question.",
        };
        let mut answer = conversation::plain(format!("{unfinished} {facts}"));
        answer.sources = cite(&steps);
        answer.steps = steps;
        answer.usage = usage;
        return Ok(answer);
    };
    let mut answer = match (language, u64::try_from(shown).ok() == Some(total)) {
        (Language::German, true) => format!(
            "Die Frage ließ sich nicht vollständig auswerten. Das zuletzt gelesene Ergebnis hat \
             {}; sie stehen in der Tabelle.",
            if total == 1 {
                "einen Eintrag".to_owned()
            } else {
                format!("{total} Einträge")
            }
        ),
        (Language::German, false) => format!(
            "Die Frage ließ sich nicht vollständig auswerten. Das zuletzt gelesene Ergebnis hat \
             {total} Einträge; die ersten {shown} stehen in der Tabelle."
        ),
        (Language::English, true) => format!(
            "I could not finish answering the question. The last result I read has {total} \
             entries; they are in the table."
        ),
        (Language::English, false) => format!(
            "I could not finish answering the question. The last result I read has {total} \
             entries; the first {shown} are in the table."
        ),
    };
    if !facts.is_empty() {
        answer.push(' ');
        answer.push_str(&facts);
    }
    Ok(Answer {
        answer: Some(answer),
        grounding: Grounding::Verified,
        sources: cite(&steps),
        steps,
        missing_permissions: Vec::new(),
        candidates: Vec::new(),
        proposal: None,
        prepared: None,
        result: table,
        customer_text: None,
        usage,
    })
}

/// What is to do today, from the person's own start page.
pub(in crate::workspace) fn for_today(
    text: String,
    records: &[nabs_record_file::RecordRef],
) -> Answer {
    let mut answer = conversation::plain(text);
    answer.sources = records.iter().filter_map(tools::of_record).collect();
    answer
}

/// Whether a step holds document text: untrusted quotes, never instructions or ids to act on.
fn quoted(step: &Step) -> bool {
    step.tool == Tool::SearchDocuments.name()
}

const SEPARATORS: &str = "()[]{}\"'“”„:;!?,";

fn tokens(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| c.is_whitespace() || SEPARATORS.contains(c))
        .map(|token| token.trim_end_matches('.').to_lowercase())
        .filter(|token| !token.is_empty())
}

/// Of the document passages an answer relies on, cite those that state a figure of the
/// answer the question did not already name. Without such a figure all are kept.
fn focus(sources: Vec<Citation>, answer: &str, question: &str) -> Vec<Citation> {
    let asked: std::collections::HashSet<String> = tokens(question).collect();
    let figures: Vec<String> = tokens(answer)
        .filter(|token| token.chars().any(|c| c.is_ascii_digit()) && !asked.contains(token))
        .collect();
    let supports = |source: &Citation| {
        source
            .support
            .as_deref()
            .map(|text| tokens(text).any(|token| figures.contains(&token)))
    };
    if !sources.iter().any(|source| supports(source) == Some(true)) {
        return sources;
    }
    sources
        .into_iter()
        .filter(|source| supports(source) != Some(false))
        .collect()
}

impl Admission {
    pub(super) fn new(
        allowed: AllowedScope,
        limits: Limits,
        ledger: Arc<Ledger>,
        calls: Arc<super::model::Calls>,
    ) -> Self {
        Self {
            allowed,
            slots: Semaphore::new(limits.max_concurrent as usize),
            sessions: Sessions::new(limits.session_token_limit),
            limits,
            ledger,
            window: Mutex::new(None),
            last_observation: Mutex::new(None),
            calls,
        }
    }
}

impl<P: ModelProvider> Assistant<P> {
    pub(super) fn new(
        allowed: AllowedScope,
        limits: Limits,
        standard: Lane<P>,
        deep: Option<Lane<P>>,
        ledger: Arc<Ledger>,
        calls: Arc<super::model::Calls>,
    ) -> Self {
        Self::with_routes(
            Arc::new(Admission::new(allowed, limits, ledger, calls)),
            Arc::new(standard),
            deep.map(Arc::new),
        )
    }

    pub(super) fn with_routes(
        admission: Arc<Admission>,
        standard: Arc<Lane<P>>,
        deep: Option<Arc<Lane<P>>>,
    ) -> Self {
        Self {
            standard,
            deep,
            admission,
        }
    }

    pub(super) fn health(&self) -> Health {
        let admission = &self.admission;
        Health {
            standard: true,
            deep: self.deep.is_some(),
            monthly_limit_micro_eur: admission.ledger.limit(),
            reserved_micro_eur: admission.ledger.reserved(),
            persistent_ledger: admission.ledger.is_persistent(),
            last_observation: admission
                .last_observation
                .lock()
                .ok()
                .and_then(|last| *last),
        }
    }

    /// One answer to a fixed instruction, for a suggestion outside a conversation. It is
    /// admitted, limited and charged like every other call.
    pub(super) async fn word(
        &self,
        scope: Scope,
        bearer: &HeaderValue,
        system: &str,
        user: &str,
    ) -> Result<String, Clarification> {
        if !self.admission.allowed.includes(scope) {
            return Err(Clarification::ModelDisabled);
        }
        let _slot = self
            .admission
            .slots
            .try_acquire()
            .map_err(|_| Clarification::ModelBusy)?;
        let progress = super::events::Progress::default();
        let request = Request {
            progress: &progress,
            question: user,
            language: Language::German,
            scope,
            session: uuid::Uuid::nil(),
            effort: Effort::Standard,
            granted: &[],
            denied: &[],
            warehouse: None,
            bearer,
            typed: &[],
            previous: None,
            noted: &Noted::default(),
        };
        let deadline = Instant::now() + Duration::from_millis(self.admission.limits.deadline_ms);
        let messages = [(ChatRole::System, system), (ChatRole::User, user)]
            .map(|(role, content)| ChatMessage::new(role, content));
        self.call(
            &self.standard,
            &messages,
            &[],
            &request,
            deadline,
            &mut Usage::default(),
        )
        .await
        .map(|reply| reply.text)
        .and_then(|text| {
            (!text.is_empty())
                .then_some(text)
                .ok_or(Clarification::ModelInvalid)
        })
    }

    /// Admit and run one model call. Session and rate limits are reserved at their worst
    /// case first; the cost ledger is applied by the metered provider. A dropped or
    /// failed call is never refunded.
    async fn call(
        &self,
        lane: &Lane<P>,
        messages: &[ChatMessage<'_>],
        tools: &[ToolOffer],
        request: &Request<'_>,
        deadline: Instant,
        usage: &mut Usage,
    ) -> Result<Reply, Clarification> {
        use Clarification::{ModelBudget, ModelDisabled, ModelInvalid, ModelTimedOut};
        let asked = ModelRequest::Converse { messages, tools };
        let input = asked.size();
        // A prompt the adapter would reject locally must not consume any budget.
        if input > lane.budget.max_input_bytes {
            return Err(Clarification::AssistantLimit);
        }
        let tokens = lane.tokens(input);
        if usage.request_tokens + tokens > u64::from(self.admission.limits.max_request_tokens) {
            return Err(ModelBudget);
        }
        self.admit_rate(usage.model_calls > 0)?;
        self.admission
            .sessions
            .reserve(request.scope, request.session, tokens)
            .map_err(|_| ModelBudget)?;
        // The ledger reservation happens inside the metered provider, for this and every
        // other route, after the adapter's local checks and before the provider is contacted.
        let worst = lane
            .cost
            .charge(
                u32::try_from(tokens - u64::from(lane.budget.max_output_tokens))
                    .unwrap_or(u32::MAX),
                lane.budget.max_output_tokens,
            )
            .unwrap_or(u64::MAX);
        usage.request_tokens += tokens;
        usage.model_calls += 1;
        let mut billed = worst;
        // The request owns this future; dropping the handler cancels the exchange.
        let outcome = lane
            .adapter
            .execute(asked, lane.budget, deadline, pending())
            .await;
        let observation = match &outcome {
            Ok(ModelOutcome::Model(_)) => super::model::Observation::Responded,
            Ok(ModelOutcome::DeterministicFallback(FallbackReason::TimedOut)) => {
                super::model::Observation::TimedOut
            }
            Ok(ModelOutcome::DeterministicFallback(_)) => super::model::Observation::Unavailable,
            Err(_) => super::model::Observation::Rejected,
        };
        let role = match request.effort {
            Effort::Standard => super::model::Role::Assistant,
            Effort::Deep => super::model::Role::Reasoning,
        };
        self.admission.calls.record(role, observation);
        if let Ok(mut last) = self.admission.last_observation.lock() {
            *last = Some(observation);
        }
        let result = match outcome {
            Ok(ModelOutcome::Model(response)) => {
                let known = response.usage.and_then(|used| {
                    lane.cost
                        .charge(used.input_tokens, used.output_tokens)
                        .map(|cost| (used, cost))
                });
                match (response.usage, known) {
                    (Some(used), Some((_, cost))) => {
                        usage.input_tokens += u64::from(used.input_tokens);
                        usage.output_tokens += u64::from(used.output_tokens);
                        billed = cost.min(billed);
                        let spent = u64::from(used.input_tokens) + u64::from(used.output_tokens);
                        // The request limit counts what was used once it is known.
                        usage.request_tokens = usage.request_tokens - tokens + spent;
                        self.admission.sessions.refund(
                            request.scope,
                            request.session,
                            tokens.saturating_sub(spent),
                        );
                    }
                    _ => usage.unreported_calls += 1,
                }
                match response.output {
                    ModelOutput::Reply(reply) => Ok(reply),
                    _ => Err(ModelInvalid),
                }
            }
            Ok(ModelOutcome::DeterministicFallback(FallbackReason::TimedOut)) => Err(ModelTimedOut),
            Ok(ModelOutcome::DeterministicFallback(FallbackReason::Unavailable)) => {
                tracing::warn!(
                    "the model's endpoint refused or did not answer; see the gateway's log"
                );
                Err(Clarification::ModelUnavailable)
            }
            Ok(ModelOutcome::DeterministicFallback(FallbackReason::Disabled)) => Err(ModelDisabled),
            Err(ModelError::BudgetExceeded) => Err(ModelBudget),
            Err(error) => {
                tracing::warn!(?error, "the model's answer could not be used");
                Err(ModelInvalid)
            }
        };
        usage.charged_micro_eur = usage.charged_micro_eur.saturating_add(billed);
        result
    }

    /// Counts a model call. Past the limit no new question starts; one that has begun is
    /// answered.
    fn admit_rate(&self, begun: bool) -> Result<(), Clarification> {
        let mut window = self
            .admission
            .window
            .lock()
            .map_err(|_| Clarification::ModelBudget)?;
        let now = Instant::now();
        let (start, calls) = window.get_or_insert((now, 0));
        if now.duration_since(*start) >= WINDOW {
            (*start, *calls) = (now, 0);
        }
        if !begun && *calls >= self.admission.limits.model_calls_per_minute {
            return Err(Clarification::ModelBusy);
        }
        *calls = calls.saturating_add(1);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
