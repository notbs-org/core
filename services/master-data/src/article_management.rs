//! Company-specific article management: lifecycle, standard parts and preference.
//!
//! The data lives inside the Article document, so combined catalog filters and
//! the revision check use one owner write. Every change appends an immutable
//! history entry in the same transaction. Historical business documents keep
//! their own snapshots; nothing here rewrites them or deletes an Article.
mod model;

use crate::{
    article_pack_rules::article_id,
    domain::Scope,
    http::{authorize, problem, unavailable},
    store::Store,
};
use axum::{
    Extension, Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
pub(crate) use model::{Lifecycle, Management, StandardKind, Summary, normalize_reference};
use model::{PolicyInput, Snapshot};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{Document, doc, to_document},
    options::IndexOptions,
};
use nabs_identity::Auth;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::timeout;
use uuid::Uuid;

const HISTORY: &str = "article_management_history";
const DEADLINE: Duration = Duration::from_secs(5);
const READ: &str = "master-data.article.read";
const LIFECYCLE_WRITE: &str = "master-data.article-lifecycle.write";
const POLICY_WRITE: &str = "master-data.article-policy.write";

pub(crate) enum Outcome<T> {
    Done(T),
    Missing,
    Stale,
    Rejected(&'static str),
}

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    let permit = |permission| middleware::from_fn_with_state((auth.clone(), permission), authorize);
    Router::new()
        .route(
            "/v1/articles/{id}/management",
            get(read).layer(permit(READ)),
        )
        .route(
            "/v1/articles/{id}/management-history",
            get(history).layer(permit(READ)),
        )
        .route(
            "/v1/articles/{id}/change-lifecycle",
            post(change_lifecycle).layer(permit(LIFECYCLE_WRITE)),
        )
        .route(
            "/v1/articles/{id}/set-policy",
            post(set_policy).layer(permit(POLICY_WRITE)),
        )
}

pub(crate) fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

fn history_collection(database: &Database) -> Collection<HistoryEntry> {
    database.collection(HISTORY)
}

pub(crate) async fn ensure_indexes(database: &Database) -> mongodb::error::Result<()> {
    history_collection(database)
        .create_index(
            IndexModel::builder()
                .keys(doc! {
                    "tenant_id": 1, "organization_id": 1, "article_id": 1, "article_revision": -1,
                })
                .options(
                    IndexOptions::builder()
                        .name("article_management_history_v1".to_owned())
                        .unique(true)
                        .build(),
                )
                .build(),
        )
        .await?;
    Ok(())
}

#[derive(Serialize)]
struct ManagementResponse {
    article_id: Uuid,
    article_revision: u32,
    #[serde(flatten)]
    management: Management,
    new_document_use: model::NewDocumentUse,
}

impl ManagementResponse {
    fn new(article_id: Uuid, article_revision: u32, management: Management) -> Self {
        let new_document_use = management.lifecycle.new_document_use();
        Self {
            article_id,
            article_revision,
            management,
            new_document_use,
        }
    }
}

#[derive(Deserialize)]
struct Current {
    revision: u32,
    #[serde(default)]
    management: Option<Management>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ChangeKind {
    Lifecycle,
    Policy,
}

#[derive(Serialize, Deserialize)]
struct HistoryEntry {
    #[serde(rename = "_id", with = "uuid::serde::hyphenated")]
    id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    article_id: Uuid,
    article_revision: u32,
    kind: ChangeKind,
    before: Snapshot,
    after: Snapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(default)]
    preference_cleared: bool,
    #[serde(with = "uuid::serde::hyphenated")]
    actor: Uuid,
    at: String,
}

#[derive(Serialize)]
struct HistoryItem {
    article_revision: u32,
    kind: ChangeKind,
    before: Snapshot,
    after: Snapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    preference_cleared: bool,
    actor: Uuid,
    at: String,
}

impl From<HistoryEntry> for HistoryItem {
    fn from(entry: HistoryEntry) -> Self {
        Self {
            article_revision: entry.article_revision,
            kind: entry.kind,
            before: entry.before,
            after: entry.after,
            reason: entry.reason,
            preference_cleared: entry.preference_cleared,
            actor: entry.actor,
            at: entry.at,
        }
    }
}

enum Change {
    Lifecycle {
        next: Lifecycle,
        reason: Option<String>,
    },
    Policy {
        kind: StandardKind,
        references: Vec<String>,
        preferred: bool,
        reason: Option<String>,
    },
}

async fn attempt(
    store: &Store,
    scope: Scope,
    id: Uuid,
    expected_revision: u32,
    change: &Change,
    session: &mut ClientSession,
) -> mongodb::error::Result<Outcome<ManagementResponse>> {
    let filter = Store::scoped_id(scope, id);
    let Some(current) = store
        .articles()
        .clone_with_type::<Current>()
        .find_one(filter.clone())
        .projection(doc! { "revision": 1, "management": 1 })
        .session(&mut *session)
        .await?
    else {
        return Ok(Outcome::Missing);
    };
    if current.revision != expected_revision {
        return Ok(Outcome::Stale);
    }
    let before = current.management.unwrap_or_default();
    let at = now();
    let actor = scope.actor.to_string();
    let (after, kind, reason, preference_cleared) = match change {
        Change::Lifecycle { next, reason } => {
            match model::change_lifecycle(&before, *next, reason.as_deref(), &at, &actor) {
                Ok(change) => (
                    change.management,
                    ChangeKind::Lifecycle,
                    reason.clone(),
                    change.cleared_preference,
                ),
                Err(detail) => return Ok(Outcome::Rejected(detail)),
            }
        }
        Change::Policy {
            kind,
            references,
            preferred,
            reason,
        } => {
            let input = PolicyInput {
                kind: *kind,
                references,
                preferred: *preferred,
            };
            match model::change_policy(&before, &input, &at, &actor) {
                Ok(management) => (management, ChangeKind::Policy, reason.clone(), false),
                Err(detail) => return Ok(Outcome::Rejected(detail)),
            }
        }
    };
    let mut filter = filter;
    filter.insert("revision", i64::from(expected_revision));
    let updated = store
        .articles()
        .clone_with_type::<Document>()
        .update_one(
            filter,
            doc! {
                "$set": { "management": to_document(&after).map_err(mongodb::error::Error::custom)? },
                "$inc": { "revision": 1 },
            },
        )
        .session(&mut *session)
        .await?;
    if updated.matched_count == 0 {
        return Ok(Outcome::Stale);
    }
    let article_revision = expected_revision + 1;
    history_collection(store.database())
        .insert_one(HistoryEntry {
            id: Uuid::new_v4(),
            tenant_id: scope.tenant,
            organization_id: scope.organization,
            article_id: id,
            article_revision,
            kind,
            before: before.snapshot(),
            after: after.snapshot(),
            reason,
            preference_cleared,
            actor: scope.actor,
            at,
        })
        .session(&mut *session)
        .await?;
    Ok(Outcome::Done(ManagementResponse::new(
        id,
        article_revision,
        after,
    )))
}

/// Make an Article obsolete inside the caller's transaction, at its current revision; a
/// merged duplicate leaves this way. Returns the Article's new revision.
pub(crate) async fn retire_in(
    store: &Store,
    scope: Scope,
    id: Uuid,
    reason: String,
    session: &mut ClientSession,
) -> mongodb::error::Result<Outcome<u32>> {
    let Some(current) = store
        .articles()
        .clone_with_type::<Current>()
        .find_one(Store::scoped_id(scope, id))
        .projection(doc! { "revision": 1 })
        .session(&mut *session)
        .await?
    else {
        return Ok(Outcome::Missing);
    };
    let change = Change::Lifecycle {
        next: Lifecycle::Obsolete,
        reason: Some(reason),
    };
    Ok(
        match attempt(store, scope, id, current.revision, &change, session).await? {
            Outcome::Done(view) => Outcome::Done(view.article_revision),
            Outcome::Missing => Outcome::Missing,
            Outcome::Stale => Outcome::Stale,
            Outcome::Rejected(detail) => Outcome::Rejected(detail),
        },
    )
}

async fn apply(
    store: &Store,
    scope: Scope,
    id: Uuid,
    expected_revision: u32,
    change: Change,
) -> mongodb::error::Result<Outcome<ManagementResponse>> {
    let mut session = store.database().client().start_session().await?;
    session
        .start_transaction()
        .and_run((store, &change), move |session, context| {
            let (store, change) = *context;
            Box::pin(attempt(
                store,
                scope,
                id,
                expected_revision,
                change,
                session,
            ))
        })
        .await
}

fn outcome_response(
    outcome: mongodb::error::Result<Outcome<ManagementResponse>>,
    operation: &str,
) -> Response {
    match outcome {
        Ok(Outcome::Done(view)) => Json(view).into_response(),
        Ok(Outcome::Missing) => problem(StatusCode::NOT_FOUND, "Article not found"),
        Ok(Outcome::Stale) => problem(StatusCode::CONFLICT, "Article revision no longer matches"),
        Ok(Outcome::Rejected(detail)) => problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
        Err(error) => unavailable(operation, error),
    }
}

async fn read(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Response {
    let Some(id) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    let found = store
        .articles()
        .clone_with_type::<Current>()
        .find_one(Store::scoped_id(scope, id))
        .projection(doc! { "revision": 1, "management": 1 })
        .max_time(Duration::from_secs(2))
        .await;
    match found {
        Ok(Some(current)) => Json(ManagementResponse::new(
            id,
            current.revision,
            current.management.unwrap_or_default(),
        ))
        .into_response(),
        Ok(None) => problem(StatusCode::NOT_FOUND, "Article not found"),
        Err(error) => unavailable("read_article_management", error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeLifecycle {
    expected_revision: u32,
    lifecycle: Lifecycle,
    reason: Option<String>,
}

async fn change_lifecycle(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    body: Result<Json<ChangeLifecycle>, JsonRejection>,
) -> Response {
    let (id, command) = match command(&id, body) {
        Ok(parts) => parts,
        Err(response) => return *response,
    };
    let change = Change::Lifecycle {
        next: command.lifecycle,
        reason: command.reason,
    };
    let outcome = timeout(
        DEADLINE,
        apply(&store, scope, id, command.expected_revision, change),
    )
    .await
    .unwrap_or_else(|error| Err(mongodb::error::Error::custom(error)));
    outcome_response(outcome, "change_article_lifecycle")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetPolicy {
    expected_revision: u32,
    standard_kind: StandardKind,
    #[serde(default)]
    standard_references: Vec<String>,
    #[serde(default)]
    preferred: bool,
    reason: Option<String>,
}

async fn set_policy(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    body: Result<Json<SetPolicy>, JsonRejection>,
) -> Response {
    let (id, command) = match command(&id, body) {
        Ok(parts) => parts,
        Err(response) => return *response,
    };
    if command.standard_references.len() > 16 {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "At most 5 standard references are allowed",
        );
    }
    let reason = match command.reason.as_deref().map(model::validate_reason) {
        Some(Ok(reason)) => Some(reason),
        Some(Err(detail)) => return problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
        None => None,
    };
    let change = Change::Policy {
        kind: command.standard_kind,
        references: command.standard_references,
        preferred: command.preferred,
        reason,
    };
    let outcome = timeout(
        DEADLINE,
        apply(&store, scope, id, command.expected_revision, change),
    )
    .await
    .unwrap_or_else(|error| Err(mongodb::error::Error::custom(error)));
    outcome_response(outcome, "set_article_policy")
}

trait Command {
    fn expected_revision(&self) -> u32;
}

impl Command for ChangeLifecycle {
    fn expected_revision(&self) -> u32 {
        self.expected_revision
    }
}

impl Command for SetPolicy {
    fn expected_revision(&self) -> u32 {
        self.expected_revision
    }
}

fn command<T: Command>(
    id: &str,
    body: Result<Json<T>, JsonRejection>,
) -> Result<(Uuid, T), Box<Response>> {
    let Some(id) = article_id(id) else {
        return Err(Box::new(problem(
            StatusCode::BAD_REQUEST,
            "Invalid Article ID",
        )));
    };
    let Json(command) =
        body.map_err(|error| Box::new(problem(error.status(), "Invalid JSON request")))?;
    if command.expected_revision() == 0 || command.expected_revision() == u32::MAX {
        return Err(Box::new(problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid expected revision",
        )));
    }
    Ok((id, command))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryQuery {
    limit: Option<u8>,
    before_revision: Option<u32>,
}

#[derive(Serialize)]
struct HistoryPage {
    items: Vec<HistoryItem>,
    next_before_revision: Option<u32>,
}

async fn history(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    query: Result<Query<HistoryQuery>, QueryRejection>,
) -> Response {
    let Some(id) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    let Ok(Query(query)) = query else {
        return problem(StatusCode::BAD_REQUEST, "Invalid history parameters");
    };
    let limit = query.limit.unwrap_or(20);
    if !(1..=50).contains(&limit) {
        return problem(StatusCode::BAD_REQUEST, "Limit must be between 1 and 50");
    }
    let result = timeout(DEADLINE, async {
        if !store.article_exists_in(scope, id).await? {
            return Ok(None);
        }
        let mut selector = Store::scope_selector(scope);
        selector.insert("article_id", id.to_string());
        if let Some(before) = query.before_revision {
            selector.insert("article_revision", doc! { "$lt": i64::from(before) });
        }
        let mut cursor = history_collection(store.database())
            .find(selector)
            .sort(doc! { "article_revision": -1 })
            .limit(i64::from(limit) + 1)
            .max_time(Duration::from_secs(2))
            .await?;
        let mut items = Vec::new();
        while cursor.advance().await? {
            items.push(cursor.deserialize_current()?);
        }
        Ok(Some(items))
    })
    .await
    .unwrap_or_else(|error| Err(mongodb::error::Error::custom(error)));
    match result {
        Ok(Some(mut items)) => {
            let more = items.len() > usize::from(limit);
            items.truncate(usize::from(limit));
            let next_before_revision = more
                .then(|| items.last().map(|item| item.article_revision))
                .flatten();
            Json(HistoryPage {
                items: items.into_iter().map(HistoryItem::from).collect(),
                next_before_revision,
            })
            .into_response()
        }
        Ok(None) => problem(StatusCode::NOT_FOUND, "Article not found"),
        Err(error) => unavailable("read_article_management_history", error),
    }
}
