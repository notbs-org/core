//! Revision-aware product structures: draft authoring, release, directory,
//! multi-level explosion and reverse where-used, on the existing Manufacturing owner.
//!
//! Released revisions are immutable.
mod assistant_tools;
pub(crate) mod costs;
mod directory;
mod drafts;
pub(crate) mod engine;
pub(crate) mod explosion;
mod graph;
pub(crate) mod import;
pub(crate) mod model;
pub(crate) mod plausibility;
mod reference;
pub(crate) mod store;
mod tags;
mod where_used;

use crate::{App, authorize};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Query, Request},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use engine::Recipes;
use model::{BomDoc, Key, Line};
use mongodb::bson::DateTime;
use nabs_article_catalog::{Lifecycle, NewDocumentUse};
use nabs_identity::{NamedScope, Scope};
use serde::{Serialize, de::DeserializeOwned};
use std::time::Duration;

pub(crate) const DRAFT: &str = "manufacturing.bom-revision.draft";
pub(crate) const RELEASE: &str = "manufacturing.bom-revision.release";
pub(crate) const ARTICLE_READ: &str = "master-data.article.read";
const AUTHORING_BODY: usize = 32 * 1024;
const DEADLINE: Duration = Duration::from_secs(10);

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/v1/manufacturing/boms",
            get(directory::list).post(drafts::create),
        )
        .route("/v1/manufacturing/bom-articles", get(directory::articles))
        .route(
            "/v1/manufacturing/assembly-skus",
            get(directory::assembly_skus),
        )
        .route("/v1/manufacturing/boms:tag", post(tags::tag))
        .route(
            "/v1/manufacturing/boms:import",
            post(import::import).layer(DefaultBodyLimit::max(import::BODY)),
        )
        .route(
            "/v1/manufacturing/boms/{sku}/{revision}",
            get(directory::detail)
                .patch(drafts::properties)
                .delete(drafts::discard),
        )
        .route(
            "/v1/manufacturing/boms/{sku}/{revision}/lines/{component}",
            put(drafts::set_line).delete(drafts::remove_line),
        )
        .route(
            "/v1/manufacturing/boms/{sku}/{revision}/validate",
            post(drafts::validate),
        )
        .route(
            "/v1/manufacturing/boms/{sku}/{revision}/release",
            post(drafts::release),
        )
        .route(
            "/v1/manufacturing/boms/{sku}/{revision}/reference",
            put(reference::mark).delete(reference::unmark),
        )
        .route(
            "/v1/manufacturing/boms/{sku}/{revision}/plausibility",
            post(plausibility::check),
        )
        .route("/v1/manufacturing/references", get(reference::list))
        .route(
            "/v1/manufacturing/explosions",
            get(explosion::explode_revision),
        )
        .route("/v1/manufacturing/where-used/{sku}", get(where_used::list))
        .merge(assistant_tools::routes())
        .layer(DefaultBodyLimit::max(AUTHORING_BODY))
}

#[derive(Debug, Serialize)]
pub(crate) struct Issue {
    pub(crate) severity: &'static str,
    pub(crate) code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sku: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) revision: Option<String>,
    pub(crate) detail: String,
}

impl Issue {
    pub(crate) fn error(code: &'static str, sku: Option<&str>, detail: impl Into<String>) -> Self {
        Self::new("error", code, sku, detail)
    }

    pub(crate) fn warning(
        code: &'static str,
        sku: Option<&str>,
        detail: impl Into<String>,
    ) -> Self {
        Self::new("warning", code, sku, detail)
    }

    fn new(
        severity: &'static str,
        code: &'static str,
        sku: Option<&str>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            severity,
            code,
            sku: sku.map(Into::into),
            revision: None,
            detail: detail.into(),
        }
    }
}

/// Problem details with a stable machine-readable `code`.
#[derive(Debug)]
pub(crate) struct Api {
    status: StatusCode,
    code: &'static str,
    detail: String,
    issues: Vec<Issue>,
    facts: Option<Box<serde_json::Map<String, serde_json::Value>>>,
}

#[derive(Serialize)]
struct Problem<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    title: &'static str,
    status: u16,
    code: &'static str,
    detail: &'a str,
    #[serde(skip_serializing_if = "<[Issue]>::is_empty")]
    issues: &'a [Issue],
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    facts: Option<&'a serde_json::Map<String, serde_json::Value>>,
}

impl Api {
    pub(crate) fn new(status: StatusCode, code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            status,
            code,
            detail: detail.into(),
            issues: Vec::new(),
            facts: None,
        }
    }

    pub(crate) fn invalid(code: &'static str, detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, code, detail)
    }

    pub(crate) fn conflict(code: &'static str, detail: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, detail)
    }

    pub(crate) fn not_found(detail: &'static str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", detail)
    }

    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }

    #[cfg(test)]
    pub(crate) fn detail(&self) -> &str {
        &self.detail
    }

    #[cfg(test)]
    pub(crate) fn issue_codes(&self) -> Vec<&'static str> {
        self.issues.iter().map(|issue| issue.code).collect()
    }

    pub(crate) fn with_issues(mut self, issues: Vec<Issue>) -> Self {
        self.issues = issues;
        self
    }

    /// One structured fact next to the detail, so a client need not parse text.
    pub(crate) fn with_fact(mut self, name: &str, fact: serde_json::Value) -> Self {
        self.facts
            .get_or_insert_default()
            .insert(name.to_owned(), fact);
        self
    }
}

impl From<StatusCode> for Api {
    fn from(status: StatusCode) -> Self {
        let (code, detail) = match status {
            StatusCode::UNAUTHORIZED => ("unauthenticated", "Not authenticated"),
            StatusCode::FORBIDDEN => (
                "forbidden",
                "Operation not permitted in the requested scope",
            ),
            StatusCode::BAD_REQUEST => ("invalid_scope", "Invalid tenant or organization scope"),
            StatusCode::UNPROCESSABLE_ENTITY => {
                ("article_missing", "An Article does not exist in this scope")
            }
            _ => ("unavailable", "A dependency is unavailable"),
        };
        Self::new(status, code, detail)
    }
}

impl From<mongodb::error::Error> for Api {
    fn from(_: mongodb::error::Error) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "storage_unavailable",
            "Manufacturing storage is unavailable",
        )
    }
}

impl IntoResponse for Api {
    fn into_response(self) -> Response {
        (
            self.status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            Json(Problem {
                kind: nabs_owner_http::problem::ABOUT_BLANK,
                title: self.status.canonical_reason().unwrap_or("Error"),
                status: self.status.as_u16(),
                code: self.code,
                detail: &self.detail,
                issues: &self.issues,
                facts: self.facts.as_deref(),
            }),
        )
            .into_response()
    }
}

pub(crate) type Reply<T> = Result<T, Api>;

/// A JSON body parsed only after the caller has been authorized.
pub(crate) async fn body<T: DeserializeOwned>(request: Request) -> Reply<T> {
    Json::<T>::from_request(request, &())
        .await
        .map(|Json(value)| value)
        .map_err(|error| Api::new(error.status(), "invalid_body", "Invalid request body"))
}

pub(crate) fn query<T: DeserializeOwned>(uri: &Uri) -> Reply<T> {
    Query::<T>::try_from_uri(uri)
        .map(|Query(value)| value)
        .map_err(|_| {
            Api::new(
                StatusCode::BAD_REQUEST,
                "invalid_query",
                "Invalid query parameters",
            )
        })
}

pub(crate) fn bearer(headers: &HeaderMap) -> Reply<HeaderValue> {
    Ok(headers
        .get(header::AUTHORIZATION)
        .cloned()
        .ok_or(StatusCode::UNAUTHORIZED)?)
}

pub(crate) fn path_key(sku: &str, revision: &str) -> Reply<Key> {
    if crate::bom::valid_sku(sku) && crate::bom::valid_revision(revision) {
        Ok((sku.to_owned(), revision.to_owned()))
    } else {
        Err(Api::new(
            StatusCode::BAD_REQUEST,
            "invalid_identifier",
            "Invalid SKU or revision",
        ))
    }
}

pub(crate) fn require(app: &App, headers: &HeaderMap, permission: &str) -> Reply<Scope> {
    Ok(authorize(&app.auth, headers, permission)?)
}

/// Like [`require`], with the name the sign-in gives the person or program.
pub(crate) fn require_named(app: &App, headers: &HeaderMap, permission: &str) -> Reply<NamedScope> {
    app.auth
        .authorize_named(headers, permission)
        .map_err(|denial| Api::from(denial.scoped_http_status()))
}

pub(crate) fn may_draft(app: &App, headers: &HeaderMap) -> bool {
    authorize(&app.auth, headers, DRAFT).is_ok()
}

/// Purchase prices and every cost rolled up from them need their own permission of Master Data.
pub(crate) fn sees_purchase_prices(app: &App, headers: &HeaderMap) -> bool {
    authorize(&app.auth, headers, "master-data.purchase-price.read").is_ok()
}

pub(crate) fn valid_note(note: &str) -> bool {
    !note.is_empty() && note.chars().count() <= 500 && !note.chars().any(char::is_control)
}

pub(crate) fn iso(date: Option<DateTime>) -> Option<String> {
    date.and_then(|date| date.try_to_rfc3339_string().ok())
}

pub(crate) fn parse_as_of(as_of: Option<&str>) -> Reply<Option<&str>> {
    match as_of {
        Some(date) if !model::valid_date(date) => Err(Api::invalid(
            "invalid_date",
            "as_of must be a YYYY-MM-DD date",
        )),
        other => Ok(other),
    }
}

pub(crate) fn today() -> String {
    let now = DateTime::now().try_to_rfc3339_string().unwrap_or_default();
    now.get(..10).unwrap_or_default().to_owned()
}

/// The released revisions reachable downward from `roots`.
pub(crate) async fn recipes(app: &App, scope: Scope, roots: Vec<Key>) -> Reply<Recipes> {
    Ok(store::closure(&app.boms, scope, roots, false).await?)
}

/// Like [`recipes`], with draft revisions below `roots` as well: a draft may pin draft
/// subassemblies, for example from an import, and is explored with them. Release still
/// needs released subassemblies.
pub(crate) async fn working_recipes(app: &App, scope: Scope, roots: Vec<Key>) -> Reply<Recipes> {
    Ok(store::closure(&app.boms, scope, roots, true).await?)
}

pub(crate) async fn within<T>(future: impl Future<Output = Reply<T>>) -> Reply<T> {
    tokio::time::timeout(DEADLINE, future).await.map_err(|_| {
        Api::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "timeout",
            "A dependency did not answer in time",
        )
    })?
}

#[derive(Serialize)]
pub(crate) struct LineView {
    #[serde(skip_serializing_if = "Option::is_none")]
    requirement: Option<crate::bom::versions::Requirement>,
    position: u32,
    sku: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
    /// Only where the component is counted in pieces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pieces: Option<u32>,
    quantity: nabs_values::Quantity,
    unit: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    article: Option<ArticleView>,
}

#[derive(Serialize, Clone)]
pub(crate) struct ArticleView {
    matching_version_ids: Vec<uuid::Uuid>,
    lifecycle: Lifecycle,
    new_document_use: &'static str,
    replacement_count: u32,
}

impl ArticleView {
    pub(crate) fn from_facts(
        facts: &crate::bom::article::Facts,
        matching_version_ids: Vec<uuid::Uuid>,
    ) -> Self {
        Self {
            matching_version_ids: match facts.new_document_use {
                NewDocumentUse::Allowed | NewDocumentUse::Discouraged => matching_version_ids,
                _ => Vec::new(),
            },
            lifecycle: facts.lifecycle,
            new_document_use: match facts.new_document_use {
                NewDocumentUse::Allowed => "allowed",
                NewDocumentUse::Discouraged => "discouraged",
                _ => "denied",
            },
            replacement_count: facts.replacement_count,
        }
    }
}

impl LineView {
    pub(crate) fn new(line: &Line, article: Option<ArticleView>) -> Self {
        Self {
            requirement: line.requirement,
            position: line.position,
            sku: line.sku.clone(),
            name: line.name.clone(),
            revision: line.revision.clone(),
            pieces: model::pieces(&line.quantity),
            quantity: line.quantity.clone(),
            unit: line.quantity.unit.to_string(),
            kind: if line.revision.is_some() {
                "assembly"
            } else {
                "component"
            },
            article,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Summary {
    sku: String,
    revision: String,
    identifier: String,
    name: String,
    status: &'static str,
    source: model::Source,
    version: i64,
    line_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effective: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    released_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reference: Option<ReferenceView>,
}

/// The family a reference revision stands for; other revisions of it are checked against it.
#[derive(Serialize)]
pub(crate) struct ReferenceView {
    family: String,
}

impl Summary {
    pub(crate) fn new(document: &BomDoc, as_of: Option<&str>) -> Self {
        Self {
            sku: document.sku.clone(),
            revision: document.revision.clone(),
            identifier: engine::label(&document.key()),
            name: document.name.clone(),
            status: document.status.name(),
            source: document.source,
            version: document.version,
            line_count: document.line_count,
            valid_from: document.valid_from.clone(),
            valid_to: document.valid_to.clone(),
            effective: as_of.map(|date| document.applicable(Some(date))),
            released_at: iso(document.released_at),
            reference: document.reference.as_ref().map(|reference| ReferenceView {
                family: reference.family.clone(),
            }),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Detail {
    #[serde(flatten)]
    summary: Summary,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    based_on_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
    lines: Vec<LineView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revisions: Option<Vec<Summary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    article_status: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<Issue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<OriginView>,
    /// The product's tags, on reads.
    #[serde(skip_serializing_if = "nabs_record_tags::untagged")]
    tags: Option<Vec<String>>,
}

/// Where an imported draft comes from, with the import's report on the detail.
#[derive(Serialize)]
pub(crate) struct OriginView {
    kind: &'static str,
    import_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    actor_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cad_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    drawing_number: Option<String>,
    imported_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<serde_json::Value>,
}

impl Detail {
    pub(crate) fn new(
        document: &BomDoc,
        usage: Option<&'static str>,
        lines: Vec<LineView>,
        revisions: Option<Vec<Summary>>,
    ) -> Self {
        Self {
            summary: Summary::new(document, None),
            usage,
            note: document.note.clone(),
            based_on_revision: document.based_on_revision.clone(),
            created_at: iso(document.created_at),
            updated_at: iso(document.updated_at),
            lines,
            revisions,
            article_status: None,
            warnings: Vec::new(),
            origin: document.origin.as_ref().map(|origin| OriginView {
                kind: "import",
                import_id: origin.import_id.clone(),
                actor_name: origin.actor_name.clone(),
                cad_revision: origin.cad_revision.clone(),
                drawing_number: origin.drawing_number.clone(),
                imported_at: iso(Some(origin.imported_at)),
                report: None,
            }),
            tags: None,
        }
    }

    pub(crate) fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags = Some(tags);
        self
    }

    /// Adds the report of the import that created this draft.
    pub(crate) fn with_report(mut self, report: Option<serde_json::Value>) -> Self {
        if let Some(origin) = &mut self.origin {
            origin.report = report;
        }
        self
    }

    pub(crate) fn plain(document: &BomDoc) -> Self {
        let lines = document
            .lines
            .iter()
            .map(|line| LineView::new(line, None))
            .collect();
        Self::new(document, None, lines, None)
    }

    pub(crate) fn set_warnings(&mut self, warnings: Vec<Issue>) {
        self.warnings = warnings;
    }

    pub(crate) fn article_status(mut self, status: &'static str) -> Self {
        self.article_status = Some(status);
        self
    }
}
