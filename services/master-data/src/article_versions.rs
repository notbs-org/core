//! Article versions (`v1.0 → v1.1 → v2.0`), like software releases.
//!
//! Every Article starts with a released v1.0. A person drafts the next version (reason and
//! drawings) and releases it with one question: can the new part replace the old one everywhere?
//! Yes gives the next minor of the current line (v1.1), no the next major (v2.0). The current
//! version is the highest released one; it is kept on the Article so readers such as Procurement
//! get it with the Article. A version has a compatibility line (major) and an order within it
//! (minor) plus a shown label, so later steps (stock per version, BOM requirements, software
//! labels, spare-parts-only) extend the record instead of replacing it.
use crate::{
    article_pack_rules::article_id,
    article_unit_roles::StockUnit,
    domain::{CurrentVersion, Scope},
    http::{authorize, problem, unavailable},
    store::Store,
};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{Bson, Document, doc},
    error::{Error, ErrorKind, WriteFailure},
    options::IndexOptions,
};
use nabs_identity::Auth;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::time::timeout;
use uuid::Uuid;

mod initial;
mod lifecycle;

const VERSIONS: &str = "article_versions";
const READ: &str = "master-data.article.read";
/// Drafting and releasing a version is an Article lifecycle decision.
const WRITE: &str = "master-data.article-lifecycle.write";
const CONFIRM: &str = "master-data.article-version.confirm";
const DEADLINE: Duration = Duration::from_secs(10);
const READ_LIMIT: i64 = 200;
const MAX_FILES: usize = 5;
const MAX_REASON: usize = 500;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum VersionState {
    Draft,
    #[default]
    Released,
    SparePartsOnly,
    Discontinued,
}

/// A file of a version, such as its drawing: one stored Documents version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VersionFile {
    #[serde(with = "uuid::serde::hyphenated")]
    document_id: Uuid,
    document_version: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Record {
    #[serde(rename = "_id", with = "uuid::serde::hyphenated")]
    id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    article_id: Uuid,
    /// The compatibility line (major); none while draft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    line: Option<u32>,
    /// The order within the line (minor); none while draft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    order: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    state: VersionState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    changes: Vec<lifecycle::Change>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(default)]
    files: Vec<VersionFile>,
    revision: u32,
    #[serde(with = "uuid::serde::hyphenated")]
    created_by: Uuid,
    created_at: String,
    #[serde(
        default,
        with = "uuid::serde::hyphenated::option",
        skip_serializing_if = "Option::is_none"
    )]
    released_by: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    released_by_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    released_at: Option<String>,
}

/// `v1.0`, `v1.1`, `v2.0`.
pub(crate) fn label(line: u32, order: u32) -> String {
    format!("v{line}.{order}")
}

impl Record {
    /// The released v1.0 every Article starts with.
    pub(crate) fn first(
        scope: Scope,
        article_id: Uuid,
        current: &CurrentVersion,
        at: &str,
    ) -> Self {
        Self {
            id: current.id,
            tenant_id: scope.tenant,
            organization_id: scope.organization,
            article_id,
            line: Some(current.line),
            order: Some(current.order),
            label: Some(current.label.clone()),
            state: VersionState::Released,
            changes: Vec::new(),
            reason: None,
            files: Vec::new(),
            revision: 1,
            created_by: scope.actor,
            created_at: at.to_owned(),
            released_by: Some(scope.actor),
            released_by_name: None,
            released_at: Some(at.to_owned()),
        }
    }

    fn current(&self) -> Option<CurrentVersion> {
        Some(CurrentVersion {
            id: self.id,
            state: self.state,
            line: self.line?,
            order: self.order?,
            label: self.label.clone()?,
        })
    }
}

pub(crate) fn collection(database: &Database) -> Collection<Record> {
    database.collection(VERSIONS)
}

pub(crate) async fn ensure_indexes(database: &Database) -> mongodb::error::Result<()> {
    let records = collection(database);
    records
        .create_index(
            IndexModel::builder()
                .keys(doc! { "tenant_id": 1, "organization_id": 1, "article_id": 1, "line": -1, "order": -1 })
                .options(
                    IndexOptions::builder()
                        .name("article_versions_number_v1".to_owned())
                        .unique(true)
                        .partial_filter_expression(doc! { "line": { "$exists": true } })
                        .build(),
                )
                .build(),
        )
        .await?;
    records
        .create_index(
            IndexModel::builder()
                .keys(doc! { "tenant_id": 1, "organization_id": 1, "article_id": 1 })
                .options(
                    IndexOptions::builder()
                        .name("article_versions_one_draft_v1".to_owned())
                        .unique(true)
                        .partial_filter_expression(doc! { "state": "draft" })
                        .build(),
                )
                .build(),
        )
        .await?;
    Ok(())
}

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    let permit = |permission| middleware::from_fn_with_state((auth.clone(), permission), authorize);
    let named = auth.clone();
    Router::new()
        .route(
            "/v1/articles:initial-versions",
            get(initial::lookup).layer(permit(READ)),
        )
        .route(
            "/v1/articles/{id}/versions",
            get(list).layer(permit(READ)).merge(
                post(draft)
                    .layer(DefaultBodyLimit::max(4096))
                    .layer(permit(WRITE)),
            ),
        )
        .route(
            "/v1/articles/{id}/versions/{version_id}/files",
            post(set_files)
                .layer(DefaultBodyLimit::max(4096))
                .layer(permit(WRITE)),
        )
        .route(
            "/v1/articles/{id}/versions/{version_id}/change-lifecycle",
            post(lifecycle::change)
                .layer(DefaultBodyLimit::max(4096))
                .layer(permit(CONFIRM))
                .layer(permit(WRITE)),
        )
        .route(
            "/v1/articles/{id}/versions/{version_id}/release",
            post(
                move |store: State<Store>,
                      scope: Extension<Scope>,
                      path: Path<(String, String)>,
                      headers: HeaderMap,
                      body: Result<Json<Release>, JsonRejection>| {
                    // The display name comes from the token the route already verified.
                    let name = named
                        .authorize_named(&headers, WRITE)
                        .ok()
                        .and_then(|named| named.actor_name);
                    release(store, scope, path, name, body)
                },
            )
            .layer(DefaultBodyLimit::max(4096))
            .layer(permit(CONFIRM))
            .layer(permit(WRITE)),
        )
}

fn free_text(value: &str, max: usize) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()
        && value.chars().count() <= max
        && value.chars().all(|c| !c.is_control() || c == '\n'))
    .then(|| value.to_owned())
}

fn valid_files(files: &[VersionFile]) -> Result<(), &'static str> {
    if files.len() > MAX_FILES {
        return Err("A version can have at most 5 files");
    }
    for (index, file) in files.iter().enumerate() {
        if file.document_id.is_nil() || file.document_version == 0 {
            return Err("A file is a document ID and a document version from 1");
        }
        if files[..index]
            .iter()
            .any(|other| other.document_id == file.document_id)
        {
            return Err("A document can be linked once per version");
        }
    }
    Ok(())
}

/// The next version number when a draft is released after `current`.
fn next_number(current: Option<(u32, u32)>, replaces_previous: bool) -> Option<(u32, u32)> {
    match (current, replaces_previous) {
        (None, _) => Some((1, 0)),
        (Some((line, order)), true) => Some((line, order.checked_add(1)?)),
        (Some((line, _)), false) => Some((line.checked_add(1)?, 0)),
    }
}

fn scoped(scope: Scope, article: Uuid) -> Document {
    let mut filter = Store::scope_selector(scope);
    filter.insert("article_id", article.to_string());
    filter
}

fn duplicate(error: &Error) -> bool {
    matches!(error.kind.as_ref(), ErrorKind::Write(WriteFailure::WriteError(e)) if e.code == 11000)
        || matches!(error.kind.as_ref(), ErrorKind::Command(e) if e.code == 11000)
}

#[derive(Serialize)]
struct View {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changes: Vec<lifecycle::Change>,
    id: Uuid,
    article_id: Uuid,
    line: Option<u32>,
    order: Option<u32>,
    label: Option<String>,
    state: VersionState,
    reason: Option<String>,
    files: Vec<VersionFile>,
    revision: u32,
    created_by: Uuid,
    created_at: String,
    released_by: Option<Uuid>,
    released_by_name: Option<String>,
    released_at: Option<String>,
}

impl From<Record> for View {
    fn from(record: Record) -> Self {
        Self {
            changes: record.changes,
            id: record.id,
            article_id: record.article_id,
            line: record.line,
            order: record.order,
            label: record.label,
            state: record.state,
            reason: record.reason,
            files: record.files,
            revision: record.revision,
            created_by: record.created_by,
            created_at: record.created_at,
            released_by: record.released_by,
            released_by_name: record.released_by_name,
            released_at: record.released_at,
        }
    }
}

#[derive(Serialize)]
struct Versions {
    article_id: Uuid,
    /// The highest released version; none only for an Article not yet migrated.
    current_version_id: Option<Uuid>,
    /// What the Article is counted in: bills of materials and stock name amounts of this unit.
    stock: StockUnit,
    /// The draft first, then released versions from the newest.
    items: Vec<View>,
}

async fn list(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Response {
    let Some(article) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    let run = async {
        if !store.article_exists_in(scope, article).await? {
            return Ok(None);
        }
        // Keep the draft and the newest numbers even when older releases change state.
        let mut cursor = collection(store.database())
            .aggregate([
                doc! {"$match": scoped(scope, article)},
                doc! {"$set": {"isDraft": {"$eq": ["$state", "draft"]}}},
                doc! {"$sort": {"isDraft": -1, "line": -1, "order": -1}},
                doc! {"$limit": READ_LIMIT},
                doc! {"$unset": "isDraft"},
            ])
            .with_type::<Record>()
            .await?;
        let mut items = Vec::new();
        while cursor.advance().await? {
            items.push(cursor.deserialize_current()?);
        }
        let stock = crate::article_unit_roles::stock(&store, scope, article).await?;
        Ok::<_, Error>(Some((items, stock)))
    };
    let (items, stock) = match timeout(DEADLINE, run).await {
        Ok(Ok(Some(read))) => read,
        Ok(Ok(None)) => return problem(StatusCode::NOT_FOUND, "Article not found"),
        Ok(Err(error)) => return unavailable("list_article_versions", error),
        Err(error) => return unavailable("list_article_versions", Error::custom(error)),
    };
    let current_version_id = items
        .iter()
        .find(|record| record.line.is_some())
        .map(|record| record.id);
    Json(Versions {
        article_id: article,
        current_version_id,
        stock,
        items: items.into_iter().map(View::from).collect(),
    })
    .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    reason: String,
    #[serde(default)]
    files: Vec<VersionFile>,
}

async fn draft(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    body: Result<Json<Draft>, JsonRejection>,
) -> Response {
    let Some(article) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    let Json(command) = match body {
        Ok(command) => command,
        Err(error) => return problem(error.status(), "Invalid JSON request"),
    };
    let Some(reason) = free_text(&command.reason, MAX_REASON) else {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "A reason of 1 to 500 characters is required",
        );
    };
    if let Err(detail) = valid_files(&command.files) {
        return problem(StatusCode::UNPROCESSABLE_ENTITY, detail);
    }
    let at = crate::article_management::now();
    let record = Record {
        id: Uuid::new_v4(),
        tenant_id: scope.tenant,
        organization_id: scope.organization,
        article_id: article,
        line: None,
        order: None,
        label: None,
        state: VersionState::Draft,
        changes: Vec::new(),
        reason: Some(reason),
        files: command.files,
        revision: 1,
        created_by: scope.actor,
        created_at: at,
        released_by: None,
        released_by_name: None,
        released_at: None,
    };
    let run = async {
        if !store.article_exists_in(scope, article).await? {
            return Ok(false);
        }
        collection(store.database()).insert_one(&record).await?;
        Ok::<_, Error>(true)
    };
    match timeout(DEADLINE, run).await {
        Ok(Ok(true)) => (StatusCode::CREATED, Json(View::from(record))).into_response(),
        Ok(Ok(false)) => problem(StatusCode::NOT_FOUND, "Article not found"),
        Ok(Err(error)) if duplicate(&error) => problem(
            StatusCode::CONFLICT,
            "This Article already has a draft version; release or change that one",
        ),
        Ok(Err(error)) => unavailable("draft_article_version", error),
        Err(error) => unavailable("draft_article_version", Error::custom(error)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetFiles {
    expected_revision: u32,
    files: Vec<VersionFile>,
}

async fn set_files(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path((id, version)): Path<(String, String)>,
    body: Result<Json<SetFiles>, JsonRejection>,
) -> Response {
    let (Some(article), Some(version)) = (article_id(&id), article_id(&version)) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid ID");
    };
    let Json(command) = match body {
        Ok(command) => command,
        Err(error) => return problem(error.status(), "Invalid JSON request"),
    };
    if let Err(detail) = valid_files(&command.files) {
        return problem(StatusCode::UNPROCESSABLE_ENTITY, detail);
    }
    let files = match mongodb::bson::to_bson(&command.files) {
        Ok(files) => files,
        Err(error) => return unavailable("set_article_version_files", Error::custom(error)),
    };
    let mut filter = scoped(scope, article);
    filter.insert("_id", version.to_string());
    let records = collection(store.database());
    let run = async {
        let mut expected = filter.clone();
        expected.insert("revision", i64::from(command.expected_revision));
        let updated = records
            .find_one_and_update(
                expected,
                doc! { "$set": { "files": files }, "$inc": { "revision": 1 } },
            )
            .return_document(mongodb::options::ReturnDocument::After)
            .await?;
        match updated {
            Some(record) => Ok(Ok(record)),
            None => Ok(Err(records.find_one(filter).await?.is_some())),
        }
    };
    match timeout(DEADLINE, run).await {
        Ok(Ok(Ok(record))) => Json(View::from(record)).into_response(),
        Ok(Ok(Err(true))) => problem(StatusCode::CONFLICT, "Version revision no longer matches"),
        Ok(Ok(Err(false))) => problem(StatusCode::NOT_FOUND, "Version not found"),
        Ok(Err(error)) => unavailable("set_article_version_files", error),
        Err(error) => unavailable("set_article_version_files", Error::custom(error)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    expected_revision: u32,
    /// The one question: can the new part replace the old one everywhere? Yes gives the next
    /// minor (v1.1), no the next major (v2.0).
    replaces_previous: bool,
}

enum Outcome {
    Released(Box<Record>),
    Missing,
    Stale,
    NotDraft,
}

async fn attempt(
    store: &Store,
    scope: Scope,
    (article, version): (Uuid, Uuid),
    command: &Release,
    name: Option<&str>,
    session: &mut ClientSession,
) -> mongodb::error::Result<Outcome> {
    let records = collection(store.database());
    let mut filter = scoped(scope, article);
    filter.insert("_id", version.to_string());
    let Some(mut record) = records
        .find_one(filter.clone())
        .session(&mut *session)
        .await?
    else {
        return Ok(Outcome::Missing);
    };
    if record.state != VersionState::Draft {
        return Ok(Outcome::NotDraft);
    }
    if record.revision != command.expected_revision {
        return Ok(Outcome::Stale);
    }
    let mut released = scoped(scope, article);
    released.insert("line", doc! { "$exists": true });
    let current = records
        .find_one(released)
        .sort(doc! { "line": -1, "order": -1 })
        .session(&mut *session)
        .await?
        .and_then(|record| Some((record.line?, record.order?)));
    let Some((line, order)) = next_number(current, command.replaces_previous) else {
        return Ok(Outcome::NotDraft);
    };
    let at = crate::article_management::now();
    record.line = Some(line);
    record.order = Some(order);
    record.label = Some(label(line, order));
    record.state = VersionState::Released;
    record.revision += 1;
    record.released_by = Some(scope.actor);
    record.released_by_name = name.map(str::to_owned);
    record.released_at = Some(at.clone());
    filter.insert("revision", i64::from(command.expected_revision));
    if records
        .replace_one(filter, &record)
        .session(&mut *session)
        .await?
        .matched_count
        == 0
    {
        return Ok(Outcome::Stale);
    }
    let Some(current) = record.current() else {
        return Ok(Outcome::Stale);
    };
    let current_doc = mongodb::bson::to_bson(&current).map_err(Error::custom)?;
    store
        .articles()
        .clone_with_type::<Document>()
        .update_one(
            Store::scoped_id(scope, article),
            doc! { "$set": { "current_version": current_doc } },
        )
        .session(&mut *session)
        .await?;
    store
        .outbox()
        .insert_one(released_event(scope, &record, &at)?)
        .session(&mut *session)
        .await?;
    Ok(Outcome::Released(Box::new(record)))
}

fn released_event(scope: Scope, record: &Record, at: &str) -> mongodb::error::Result<Document> {
    use nabs_messaging::{Kind, Layer, Route, Scope as Tenant};
    let message_id = Uuid::new_v4().to_string();
    let subject = Route {
        layer: Layer::Business,
        domain: "master-data",
        kind: Kind::Event,
        resource: "article-version",
        action: "released",
    }
    .subject(1, Tenant::Tenant(scope.tenant), 1)
    .map_err(Error::custom)?;
    let span = Uuid::new_v4().simple().to_string();
    Ok(doc! {
        "messageId": &message_id,
        "messageType": subject,
        "protocolVersion": "1.0.0",
        "schemaVersion": "1.0.0",
        "serviceVersion": env!("CARGO_PKG_VERSION"),
        "timestamp": at,
        "tenantId": scope.tenant.to_string(),
        "organizationId": scope.organization.to_string(),
        "actor": { "kind": "user", "id": scope.actor.to_string() },
        "correlationId": &message_id,
        "traceparent": format!("00-{}-{}-00", Uuid::new_v4().simple(), &span[..16]),
        "sourceService": "nabs.master-data",
        "payload": {
            "articleId": record.article_id.to_string(),
            "versionId": record.id.to_string(),
            "line": record.line.map_or(Bson::Null, |line| Bson::Int64(line.into())),
            "order": record.order.map_or(Bson::Null, |order| Bson::Int64(order.into())),
            "label": record.label.clone().unwrap_or_default(),
        },
    })
}

async fn release(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path((id, version)): Path<(String, String)>,
    name: Option<String>,
    body: Result<Json<Release>, JsonRejection>,
) -> Response {
    if scope.actor.is_nil() {
        return problem(StatusCode::FORBIDDEN, "A person must confirm this release");
    }
    let (Some(article), Some(version)) = (article_id(&id), article_id(&version)) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid ID");
    };
    let Json(command) = match body {
        Ok(command) => command,
        Err(error) => return problem(error.status(), "Invalid JSON request"),
    };
    let name = name.as_deref();
    let run = async {
        let mut session = store.database().client().start_session().await?;
        session
            .start_transaction()
            .and_run((&store, &command), move |session, context| {
                let (store, command) = *context;
                Box::pin(attempt(
                    store,
                    scope,
                    (article, version),
                    command,
                    name,
                    session,
                ))
            })
            .await
    };
    match timeout(DEADLINE, run).await {
        Ok(Ok(Outcome::Released(record))) => Json(View::from(*record)).into_response(),
        Ok(Ok(Outcome::Missing)) => problem(StatusCode::NOT_FOUND, "Version not found"),
        Ok(Ok(Outcome::Stale)) => {
            problem(StatusCode::CONFLICT, "Version revision no longer matches")
        }
        Ok(Ok(Outcome::NotDraft)) => {
            problem(StatusCode::CONFLICT, "Only a draft version can be released")
        }
        Ok(Err(error)) if duplicate(&error) => problem(
            StatusCode::CONFLICT,
            "Another version was released at the same time; retry",
        ),
        Ok(Err(error)) => unavailable("release_article_version", error),
        Err(error) => unavailable("release_article_version", Error::custom(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_one_question_picks_minor_or_major() {
        assert_eq!(next_number(None, true), Some((1, 0)));
        assert_eq!(next_number(Some((1, 0)), true), Some((1, 1)));
        assert_eq!(next_number(Some((1, 1)), false), Some((2, 0)));
        assert_eq!(next_number(Some((2, 0)), true), Some((2, 1)));
        assert_eq!(next_number(Some((1, u32::MAX)), true), None);
        assert_eq!(label(2, 1), "v2.1");
    }

    #[test]
    fn files_are_bounded_unique_document_versions() {
        let file = |n: u128, version| VersionFile {
            document_id: Uuid::from_u128(n),
            document_version: version,
        };
        assert!(valid_files(&[file(1, 1), file(2, 3)]).is_ok());
        assert!(valid_files(&[file(1, 1), file(1, 2)]).is_err());
        assert!(valid_files(&[file(1, 0)]).is_err());
        assert!(valid_files(&[file(0, 1)]).is_err());
        assert!(valid_files(&(1..=6).map(|n| file(n, 1)).collect::<Vec<_>>()).is_err());
        assert!(free_text("  ", 10).is_none());
        assert_eq!(
            free_text(" Thicker plate ", 20).as_deref(),
            Some("Thicker plate")
        );
    }

    #[test]
    fn a_new_article_starts_released_at_v1_0() {
        let scope = Scope {
            tenant: Uuid::from_u128(1),
            organization: Uuid::from_u128(2),
            actor: Uuid::from_u128(3),
        };
        let first = CurrentVersion::first();
        let record = Record::first(scope, Uuid::from_u128(4), &first, "2026-12-16T10:00:00Z");
        assert_eq!(record.state, VersionState::Released);
        assert_eq!(record.label.as_deref(), Some("v1.0"));
        assert_eq!(record.current(), Some(first));
    }
}
