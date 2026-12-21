//! Explicit, constrained replacement relationships between Articles.
//!
//! A relationship says "`replaced` may be replaced by `replacement`" for one
//! company. It never implies technical equivalence on its own and it never
//! changes a BOM, a sales order or a purchase order: those need an authorized
//! business operation in their owner service. Approved relationships form a
//! directed acyclic graph per company; a per-company guard serializes writers
//! so concurrent requests cannot create a cycle together.
use crate::{
    article_management::{Lifecycle, Management},
    article_pack_rules::article_id,
    domain::Scope,
    http::{authorize, problem, unavailable},
    store::Store,
};
use axum::{
    Extension, Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::get,
};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{Document, doc},
    error::{Error, ErrorKind, WriteFailure},
    options::IndexOptions,
};
use nabs_identity::Auth;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};
use time::OffsetDateTime;
use tokio::time::timeout;
use uuid::Uuid;

const SUBSTITUTIONS: &str = "article_substitutions";
const GUARDS: &str = "article_substitution_guards";
const READ: &str = "master-data.article-substitution.read";
const WRITE: &str = "master-data.article-substitution.write";
const DEADLINE: Duration = Duration::from_secs(10);
const MAX_REPLACEMENTS_PER_ARTICLE: u64 = 20;
const READ_LIMIT: i64 = 100;
const MAX_DEPTH: usize = 32;
const MAX_VISITED: usize = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Approved,
    Withdrawn,
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    #[serde(rename = "_id", with = "uuid::serde::hyphenated")]
    id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    replaced_article_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    replacement_article_id: Uuid,
    revision: u32,
    status: Status,
    preferred: bool,
    reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applicability: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    valid_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    valid_until: Option<String>,
    #[serde(with = "uuid::serde::hyphenated")]
    created_by: Uuid,
    created_at: String,
    #[serde(with = "uuid::serde::hyphenated")]
    updated_by: Uuid,
    updated_at: String,
}

fn collection(database: &Database) -> Collection<Record> {
    database.collection(SUBSTITUTIONS)
}

pub(crate) async fn ensure_indexes(database: &Database) -> mongodb::error::Result<()> {
    let records = collection(database);
    let named = |keys: Document, name: &str| {
        IndexModel::builder()
            .keys(keys)
            .options(
                IndexOptions::builder()
                    .name(name.to_owned())
                    .unique(true)
                    .build(),
            )
            .build()
    };
    records
        .create_index(named(
            doc! {
                "tenant_id": 1, "organization_id": 1,
                "replaced_article_id": 1, "replacement_article_id": 1,
            },
            "article_substitutions_pair_v1",
        ))
        .await?;
    records
        .create_index(
            IndexModel::builder()
                .keys(doc! { "tenant_id": 1, "organization_id": 1, "replaced_article_id": 1 })
                .options(
                    IndexOptions::builder()
                        .name("article_substitutions_preferred_v1".to_owned())
                        .unique(true)
                        .partial_filter_expression(doc! { "status": "approved", "preferred": true })
                        .build(),
                )
                .build(),
        )
        .await?;
    records
        .create_index(
            IndexModel::builder()
                .keys(doc! { "tenant_id": 1, "organization_id": 1, "replacement_article_id": 1 })
                .options(
                    IndexOptions::builder()
                        .name("article_substitutions_replacement_v1".to_owned())
                        .build(),
                )
                .build(),
        )
        .await?;
    Ok(())
}

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    let permit = |permission| middleware::from_fn_with_state((auth.clone(), permission), authorize);
    Router::new()
        .route(
            "/v1/articles/{id}/substitutions",
            get(read).layer(permit(READ)),
        )
        .route(
            "/v1/articles/{id}/substitutions/{replacement_id}",
            axum::routing::put(put)
                .layer(DefaultBodyLimit::max(4096))
                .layer(permit(WRITE)),
        )
}

/// Reachability over approved edges, used to refuse an edge that closes a cycle.
struct Walk {
    visited: HashSet<Uuid>,
    frontier: Vec<Uuid>,
    target: Uuid,
}

impl Walk {
    fn new(start: Uuid, target: Uuid) -> Self {
        Self {
            visited: HashSet::from([start]),
            frontier: vec![start],
            target,
        }
    }

    /// Consumes the `(from, to)` edges leaving the frontier. Returns true when
    /// the target was reached.
    fn advance(&mut self, edges: &[(Uuid, Uuid)]) -> bool {
        let mut next = Vec::new();
        for (_, to) in edges {
            if *to == self.target {
                return true;
            }
            if self.visited.insert(*to) {
                next.push(*to);
            }
        }
        self.frontier = next;
        false
    }
}

fn today() -> String {
    let now = OffsetDateTime::now_utc();
    format!(
        "{:04}-{:02}-{:02}",
        now.year(),
        u8::from(now.month()),
        now.day()
    )
}

fn valid_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<u32> {
        let part = value.get(range)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    let (Some(year), Some(month), Some(day)) = (digits(0..4), digits(5..7), digits(8..10)) else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1900..=2200).contains(&year) && (1..=days).contains(&day)
}

fn free_text(value: &str, max: usize) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()
        && value.chars().count() <= max
        && value.chars().all(|c| !c.is_control() || c == '\n'))
    .then(|| value.to_owned())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Put {
    expected_revision: u32,
    status: Status,
    #[serde(default)]
    preferred: bool,
    reason: String,
    applicability: Option<String>,
    valid_from: Option<String>,
    valid_until: Option<String>,
}

struct Validated {
    reason: String,
    applicability: Option<String>,
}

impl Put {
    fn validate(&self) -> Result<Validated, &'static str> {
        let reason =
            free_text(&self.reason, 500).ok_or("A reason of 1 to 500 characters is required")?;
        let applicability = match self.applicability.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(value) => Some(
                free_text(value, 1000).ok_or("Applicability must be at most 1000 characters")?,
            ),
        };
        for date in [&self.valid_from, &self.valid_until].into_iter().flatten() {
            if !valid_date(date) {
                return Err("Validity dates must be real dates in YYYY-MM-DD form");
            }
        }
        if let (Some(from), Some(until)) = (&self.valid_from, &self.valid_until)
            && from > until
        {
            return Err("valid_from must not be after valid_until");
        }
        if self.preferred && self.status != Status::Approved {
            return Err("Only an approved substitution can be preferred");
        }
        Ok(Validated {
            reason,
            applicability,
        })
    }
}

enum Outcome {
    Done(Box<Record>, bool),
    MissingArticle,
    MissingReplacement,
    MissingSubstitution,
    Stale,
    Conflict(&'static str),
    Rejected(&'static str),
}

#[derive(Deserialize)]
struct Linked {
    #[serde(default)]
    management: Option<Management>,
}

fn duplicate(error: &Error) -> bool {
    matches!(error.kind.as_ref(), ErrorKind::Write(WriteFailure::WriteError(e)) if e.code == 11000)
}

async fn attempt(
    store: &Store,
    scope: Scope,
    replaced: Uuid,
    replacement: Uuid,
    command: &Put,
    checked: &Validated,
    session: &mut ClientSession,
) -> mongodb::error::Result<Outcome> {
    // Every writer of this company's graph conflicts here, so two requests
    // cannot each pass the cycle check against a graph that lacks the other.
    store
        .database()
        .collection::<Document>(GUARDS)
        .update_one(
            doc! { "_id": format!("{}:{}", scope.tenant, scope.organization) },
            doc! { "$inc": { "writes": 1 } },
        )
        .upsert(true)
        .session(&mut *session)
        .await?;
    if !store.article_exists(scope, replaced, session).await? {
        return Ok(Outcome::MissingArticle);
    }
    let Some(target) = store
        .articles()
        .clone_with_type::<Linked>()
        .find_one(Store::scoped_id(scope, replacement))
        .projection(doc! { "management": 1 })
        .session(&mut *session)
        .await?
    else {
        return Ok(Outcome::MissingReplacement);
    };
    let records = collection(store.database());
    let mut pair = Store::scope_selector(scope);
    pair.insert("replaced_article_id", replaced.to_string());
    pair.insert("replacement_article_id", replacement.to_string());
    let existing = records
        .find_one(pair.clone())
        .session(&mut *session)
        .await?;
    match (&existing, command.expected_revision) {
        (None, 0) => {}
        (None, _) => return Ok(Outcome::MissingSubstitution),
        (Some(_), 0) => return Ok(Outcome::Stale),
        (Some(record), expected) if record.revision != expected => return Ok(Outcome::Stale),
        _ => {}
    }
    if command.status == Status::Approved {
        let lifecycle = target.management.unwrap_or_default().lifecycle;
        if !lifecycle.can_be_replacement() {
            return Ok(Outcome::Rejected(
                "An obsolete or blocked Article cannot be approved as a replacement",
            ));
        }
        let mut walk = Walk::new(replacement, replaced);
        for _ in 0..MAX_DEPTH {
            if walk.frontier.is_empty() {
                break;
            }
            let mut selector = Store::scope_selector(scope);
            selector.insert("status", "approved");
            selector.insert(
                "replaced_article_id",
                doc! { "$in": walk.frontier.iter().map(Uuid::to_string).collect::<Vec<_>>() },
            );
            let mut cursor = records
                .clone_with_type::<Document>()
                .find(selector)
                .projection(doc! { "replaced_article_id": 1, "replacement_article_id": 1 })
                .session(&mut *session)
                .await?;
            let mut edges = Vec::new();
            while cursor.advance(&mut *session).await? {
                let raw = cursor.deserialize_current()?;
                let parse = |key| {
                    raw.get_str(key)
                        .ok()
                        .and_then(|value| Uuid::try_parse(value).ok())
                };
                if let (Some(from), Some(to)) = (
                    parse("replaced_article_id"),
                    parse("replacement_article_id"),
                ) {
                    edges.push((from, to));
                }
            }
            if walk.advance(&edges) {
                return Ok(Outcome::Rejected(
                    "This replacement would create a cycle of replacements",
                ));
            }
            if walk.visited.len() > MAX_VISITED {
                return Ok(Outcome::Rejected(
                    "The replacement chain is too long to verify",
                ));
            }
        }
        if !walk.frontier.is_empty() {
            return Ok(Outcome::Rejected(
                "The replacement chain is too long to verify",
            ));
        }
        if command.preferred {
            let mut other = Store::scope_selector(scope);
            other.insert("replaced_article_id", replaced.to_string());
            other.insert("status", "approved");
            other.insert("preferred", true);
            other.insert(
                "replacement_article_id",
                doc! { "$ne": replacement.to_string() },
            );
            if records
                .find_one(other)
                .session(&mut *session)
                .await?
                .is_some()
            {
                return Ok(Outcome::Conflict(
                    "Another approved replacement is already preferred; clear it first",
                ));
            }
        }
        let still_approved = existing
            .as_ref()
            .is_some_and(|record| record.status == Status::Approved);
        if !still_approved {
            let mut outgoing = Store::scope_selector(scope);
            outgoing.insert("replaced_article_id", replaced.to_string());
            outgoing.insert("status", "approved");
            let count = records
                .count_documents(outgoing)
                .session(&mut *session)
                .await?;
            if count >= MAX_REPLACEMENTS_PER_ARTICLE {
                return Ok(Outcome::Rejected(
                    "An Article can have at most 20 approved replacements",
                ));
            }
        }
    }
    let at = crate::article_management::now();
    let created = existing.is_none();
    let record = Record {
        id: existing
            .as_ref()
            .map_or_else(Uuid::new_v4, |record| record.id),
        tenant_id: scope.tenant,
        organization_id: scope.organization,
        replaced_article_id: replaced,
        replacement_article_id: replacement,
        revision: existing.as_ref().map_or(1, |record| record.revision + 1),
        status: command.status,
        preferred: command.preferred,
        reason: checked.reason.clone(),
        applicability: checked.applicability.clone(),
        valid_from: command.valid_from.clone(),
        valid_until: command.valid_until.clone(),
        created_by: existing
            .as_ref()
            .map_or(scope.actor, |record| record.created_by),
        created_at: existing
            .as_ref()
            .map_or_else(|| at.clone(), |record| record.created_at.clone()),
        updated_by: scope.actor,
        updated_at: at,
    };
    if created {
        records.insert_one(&record).session(&mut *session).await?;
    } else {
        let mut filter = pair;
        filter.insert("revision", i64::from(command.expected_revision));
        let replaced_count = records
            .replace_one(filter, &record)
            .session(&mut *session)
            .await?;
        if replaced_count.matched_count == 0 {
            return Ok(Outcome::Stale);
        }
    }
    let mut outgoing = Store::scope_selector(scope);
    outgoing.insert("replaced_article_id", replaced.to_string());
    outgoing.insert("status", "approved");
    let approved = records
        .count_documents(outgoing)
        .session(&mut *session)
        .await?;
    store
        .articles()
        .clone_with_type::<Document>()
        .update_one(
            Store::scoped_id(scope, replaced),
            doc! { "$set": { "management.replacement_count": i64::try_from(approved).unwrap_or(i64::MAX) } },
        )
        .session(&mut *session)
        .await?;
    Ok(Outcome::Done(Box::new(record), created))
}

/// Approve `replacement` as the preferred replacement of `replaced` inside the caller's
/// transaction (merging duplicates); not preferred when another one already is.
pub(crate) async fn approve_in(
    store: &Store,
    scope: Scope,
    replaced: Uuid,
    replacement: Uuid,
    reason: String,
    session: &mut ClientSession,
) -> mongodb::error::Result<Result<(), &'static str>> {
    let mut pair = Store::scope_selector(scope);
    pair.insert("replaced_article_id", replaced.to_string());
    pair.insert("replacement_article_id", replacement.to_string());
    let existing = collection(store.database())
        .find_one(pair)
        .session(&mut *session)
        .await?;
    let mut command = Put {
        expected_revision: existing.map_or(0, |record| record.revision),
        status: Status::Approved,
        preferred: true,
        reason,
        applicability: None,
        valid_from: None,
        valid_until: None,
    };
    let checked = match command.validate() {
        Ok(checked) => checked,
        Err(detail) => return Ok(Err(detail)),
    };
    for _ in 0..2 {
        match attempt(
            store,
            scope,
            replaced,
            replacement,
            &command,
            &checked,
            session,
        )
        .await?
        {
            Outcome::Done(..) => return Ok(Ok(())),
            Outcome::Conflict(_) if command.preferred => command.preferred = false,
            Outcome::Conflict(detail) | Outcome::Rejected(detail) => return Ok(Err(detail)),
            Outcome::MissingArticle | Outcome::MissingReplacement => {
                return Ok(Err("Article not found"));
            }
            Outcome::MissingSubstitution | Outcome::Stale => {
                return Ok(Err("The replacement changed meanwhile; try again"));
            }
        }
    }
    Ok(Err("Another approved replacement is already preferred"))
}

async fn put(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path((id, replacement)): Path<(String, String)>,
    body: Result<Json<Put>, JsonRejection>,
) -> Response {
    let (Some(replaced), Some(replacement)) = (article_id(&id), article_id(&replacement)) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    let Json(command) = match body {
        Ok(command) => command,
        Err(error) => return problem(error.status(), "Invalid JSON request"),
    };
    if replaced == replacement {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "An Article cannot replace itself",
        );
    }
    let checked = match command.validate() {
        Ok(checked) => checked,
        Err(detail) => return problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
    };
    let run = async {
        let mut session = store.database().client().start_session().await?;
        session
            .start_transaction()
            .and_run((&store, &command, &checked), move |session, context| {
                let (store, command, checked) = *context;
                Box::pin(attempt(
                    store,
                    scope,
                    replaced,
                    replacement,
                    command,
                    checked,
                    session,
                ))
            })
            .await
    };
    let outcome = match timeout(DEADLINE, run).await {
        Ok(Err(error)) if duplicate(&error) => {
            return problem(
                StatusCode::CONFLICT,
                "A conflicting substitution was saved concurrently",
            );
        }
        Ok(outcome) => outcome,
        Err(error) => Err(Error::custom(error)),
    };
    match outcome {
        Ok(Outcome::Done(record, created)) => (
            if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            },
            Json(SubstitutionView::from(*record)),
        )
            .into_response(),
        Ok(Outcome::MissingArticle) => problem(StatusCode::NOT_FOUND, "Article not found"),
        Ok(Outcome::MissingReplacement) => problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Replacement Article not found",
        ),
        Ok(Outcome::MissingSubstitution) => {
            problem(StatusCode::NOT_FOUND, "Substitution not found")
        }
        Ok(Outcome::Stale) => problem(
            StatusCode::CONFLICT,
            "Substitution revision no longer matches",
        ),
        Ok(Outcome::Conflict(detail)) => problem(StatusCode::CONFLICT, detail),
        Ok(Outcome::Rejected(detail)) => problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
        Err(error) => unavailable("put_article_substitution", error),
    }
}

#[derive(Serialize)]
struct SubstitutionView {
    id: Uuid,
    replaced_article_id: Uuid,
    replacement_article_id: Uuid,
    revision: u32,
    status: Status,
    preferred: bool,
    reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    applicability: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_until: Option<String>,
    updated_by: Uuid,
    updated_at: String,
}

impl From<Record> for SubstitutionView {
    fn from(record: Record) -> Self {
        Self {
            id: record.id,
            replaced_article_id: record.replaced_article_id,
            replacement_article_id: record.replacement_article_id,
            revision: record.revision,
            status: record.status,
            preferred: record.preferred,
            reason: record.reason,
            applicability: record.applicability,
            valid_from: record.valid_from,
            valid_until: record.valid_until,
            updated_by: record.updated_by,
            updated_at: record.updated_at,
        }
    }
}

#[derive(Serialize)]
struct Counterpart {
    id: Uuid,
    sku: String,
    name: String,
    lifecycle: Lifecycle,
}

#[derive(Serialize)]
struct Relation {
    substitution: SubstitutionView,
    article: Counterpart,
    /// Approved, within its validity dates, and the replacement can still be
    /// used for new documents.
    usable_now: bool,
}

#[derive(Serialize)]
struct Recommendation {
    article_id: Uuid,
    sku: String,
    name: String,
    basis: &'static str,
}

#[derive(Serialize)]
struct Substitutions {
    article_id: Uuid,
    lifecycle: Lifecycle,
    needs_replacement: bool,
    replaced_by: Vec<Relation>,
    replaces: Vec<Relation>,
    replaces_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    recommendation: Option<Recommendation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadQuery {
    #[serde(default)]
    include_withdrawn: bool,
}

#[derive(Deserialize)]
struct Described {
    #[serde(rename = "_id")]
    id: String,
    sku: String,
    name: String,
    #[serde(default)]
    management: Option<Management>,
}

fn within_validity(record: &Record, today: &str) -> bool {
    record
        .valid_from
        .as_deref()
        .is_none_or(|from| from <= today)
        && record
            .valid_until
            .as_deref()
            .is_none_or(|until| until >= today)
}

fn recommend(relations: &[Relation]) -> Option<Recommendation> {
    relations
        .iter()
        .filter(|relation| relation.usable_now)
        .min_by_key(|relation| {
            (
                !relation.substitution.preferred,
                relation.article.sku.clone(),
            )
        })
        .map(|relation| Recommendation {
            article_id: relation.article.id,
            sku: relation.article.sku.clone(),
            name: relation.article.name.clone(),
            basis: if relation.substitution.preferred {
                "preferred"
            } else {
                "first_usable"
            },
        })
}

async fn read(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    query: Result<Query<ReadQuery>, QueryRejection>,
) -> Response {
    let Some(article) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    let Ok(Query(query)) = query else {
        return problem(StatusCode::BAD_REQUEST, "Invalid substitution parameters");
    };
    let result = timeout(DEADLINE, async {
        let mut session = store
            .database()
            .client()
            .start_session()
            .snapshot(true)
            .await?;
        let Some(source) = store
            .articles()
            .clone_with_type::<Linked>()
            .find_one(Store::scoped_id(scope, article))
            .projection(doc! { "management": 1 })
            .session(&mut session)
            .await?
        else {
            return Ok(None);
        };
        let lifecycle = source.management.unwrap_or_default().lifecycle;
        let records = collection(store.database());
        let mut out = Vec::new();
        let mut incoming = Vec::new();
        let mut truncated = false;
        for (key, sink) in [
            ("replaced_article_id", &mut out),
            ("replacement_article_id", &mut incoming),
        ] {
            let mut selector = Store::scope_selector(scope);
            selector.insert(key, article.to_string());
            if !query.include_withdrawn {
                selector.insert("status", "approved");
            }
            let mut cursor = records
                .find(selector)
                .limit(READ_LIMIT + 1)
                .session(&mut session)
                .await?;
            while cursor.advance(&mut session).await? {
                sink.push(cursor.deserialize_current()?);
            }
            if sink.len() as i64 > READ_LIMIT {
                sink.truncate(READ_LIMIT as usize);
                truncated |= key == "replacement_article_id";
            }
        }
        let wanted: Vec<String> = out
            .iter()
            .map(|record| record.replacement_article_id)
            .chain(incoming.iter().map(|record| record.replaced_article_id))
            .map(|id| id.to_string())
            .collect();
        let mut selector = Store::scope_selector(scope);
        selector.insert("_id", doc! { "$in": wanted });
        let mut cursor = store
            .articles()
            .clone_with_type::<Described>()
            .find(selector)
            .projection(doc! { "sku": 1, "name": 1, "management": 1 })
            .session(&mut session)
            .await?;
        let mut described = BTreeMap::new();
        while cursor.advance(&mut session).await? {
            let item = cursor.deserialize_current()?;
            described.insert(item.id.clone(), item);
        }
        Ok(Some((lifecycle, out, incoming, described, truncated)))
    })
    .await
    .unwrap_or_else(|error| Err(Error::custom(error)));
    let (lifecycle, out, incoming, described, truncated) = match result {
        Ok(Some(found)) => found,
        Ok(None) => return problem(StatusCode::NOT_FOUND, "Article not found"),
        Err(error) => return unavailable("read_article_substitutions", error),
    };
    let today = today();
    let relate = |record: Record, other: Uuid| -> Option<Relation> {
        let item = described.get(&other.to_string())?;
        let linked = item.management.clone().unwrap_or_default().lifecycle;
        let usable_now = record.status == Status::Approved
            && within_validity(&record, &today)
            && linked.can_be_replacement();
        Some(Relation {
            article: Counterpart {
                id: other,
                sku: item.sku.clone(),
                name: item.name.clone(),
                lifecycle: linked,
            },
            substitution: SubstitutionView::from(record),
            usable_now,
        })
    };
    let mut replaced_by: Vec<Relation> = out
        .into_iter()
        .filter_map(|record| {
            let other = record.replacement_article_id;
            relate(record, other)
        })
        .collect();
    let mut replaces: Vec<Relation> = incoming
        .into_iter()
        .filter_map(|record| {
            let other = record.replaced_article_id;
            relate(record, other)
        })
        .collect();
    let order = |relation: &Relation| {
        (
            !relation.substitution.preferred,
            relation.article.sku.clone(),
        )
    };
    replaced_by.sort_by_key(order);
    replaces.sort_by_key(order);
    Json(Substitutions {
        article_id: article,
        lifecycle,
        needs_replacement: matches!(
            lifecycle,
            Lifecycle::PhaseOut | Lifecycle::Obsolete | Lifecycle::Blocked
        ),
        recommendation: recommend(&replaced_by),
        replaced_by,
        replaces,
        replaces_truncated: truncated,
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(value: u128) -> Uuid {
        Uuid::from_u128(value)
    }

    #[test]
    fn a_walk_finds_direct_and_indirect_cycles() {
        // Proposed edge 1 -> 2 is checked by walking from 2 looking for 1.
        let mut direct = Walk::new(id(2), id(1));
        assert!(direct.advance(&[(id(2), id(1))]));

        let mut indirect = Walk::new(id(2), id(1));
        assert!(!indirect.advance(&[(id(2), id(3))]));
        assert_eq!(indirect.frontier, [id(3)]);
        assert!(indirect.advance(&[(id(3), id(1))]));
    }

    #[test]
    fn a_walk_ends_on_acyclic_and_looping_graphs() {
        let mut acyclic = Walk::new(id(2), id(1));
        assert!(!acyclic.advance(&[(id(2), id(3)), (id(2), id(4))]));
        assert!(!acyclic.advance(&[]));
        assert!(acyclic.frontier.is_empty());

        // 2 -> 3 -> 2 loops without ever reaching 1.
        let mut looping = Walk::new(id(2), id(1));
        assert!(!looping.advance(&[(id(2), id(3))]));
        assert!(!looping.advance(&[(id(3), id(2))]));
        assert!(looping.frontier.is_empty());
    }

    #[test]
    fn validates_dates_and_commands() {
        assert!(valid_date("2028-02-29"));
        assert!(!valid_date("2027-02-29"));
        assert!(!valid_date("2027-13-01"));
        assert!(!valid_date("27-01-01"));
        assert!(!valid_date("2027/01/01"));
        let command = |status, preferred, from: Option<&str>, until: Option<&str>| Put {
            expected_revision: 0,
            status,
            preferred,
            reason: "Technically approved".into(),
            applicability: None,
            valid_from: from.map(str::to_owned),
            valid_until: until.map(str::to_owned),
        };
        assert!(
            command(Status::Approved, true, None, None)
                .validate()
                .is_ok()
        );
        assert!(
            command(Status::Withdrawn, true, None, None)
                .validate()
                .is_err()
        );
        assert!(
            command(
                Status::Approved,
                false,
                Some("2027-05-01"),
                Some("2027-01-01")
            )
            .validate()
            .is_err()
        );
        let mut blank = command(Status::Approved, false, None, None);
        blank.reason = "  ".into();
        assert!(blank.validate().is_err());
    }
}
