//! Document directory, metadata, versions, references, categories and audit.
use crate::{
    content::sha256_hex,
    http::{
        App, INBOX_MANAGE, Reply, conflict, db_error, invalid, json, not_found, parse_json,
        parse_uuid, require, unavailable,
    },
    model::{
        AuditRecord, AuditView, CategoryRecord, CategoryView, DocumentRecord, DocumentView, Entity,
        Link, MAX_CATEGORIES, MAX_REFERENCES, VersionView, description, german_category_name,
        scoped, search_terms, title, valid_category_code, valid_kind,
    },
    owners::Verdict,
    store::{DirectoryPosition, is_duplicate, link_update},
    uploads::{attachable, audit, owner_result, readable},
};
use axum::{
    Extension,
    body::Bytes,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use mongodb::bson::{Bson, DateTime, Document, doc};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Duration};
use uuid::Uuid;

const DEFAULT_LIMIT: i64 = 25;
const MAX_LIMIT: i64 = 100;
const MAX_QUERY_WORDS: usize = 5;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DirectoryQuery {
    q: Option<String>,
    category: Option<String>,
    entity_kind: Option<String>,
    entity_id: Option<Uuid>,
    media_type: Option<String>,
    sort: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
    /// Only documents carrying this tag (any case).
    tag: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    sort: String,
    key: serde_json::Value,
    id: String,
}

fn encode(cursor: &Cursor) -> String {
    serde_json::to_vec(cursor)
        .unwrap_or_default()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn decode(value: &str) -> Option<Cursor> {
    if !value.len().is_multiple_of(2) || value.len() > 1024 || !value.is_ascii() {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..value.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&value[index..index + 2], 16).ok())
        .collect();
    serde_json::from_slice(&bytes?).ok()
}

fn bad_request(detail: &'static str) -> crate::http::Fail {
    crate::http::fail(StatusCode::BAD_REQUEST, detail)
}

#[derive(Serialize)]
struct Page<T> {
    items: Vec<T>,
    next_cursor: Option<String>,
}

pub(crate) async fn directory(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    query: Result<Query<DirectoryQuery>, QueryRejection>,
) -> Reply {
    let Query(query) = query.map_err(|_| bad_request("Invalid query parameters"))?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(bad_request("limit must be between 1 and 100"));
    }
    let sort = query.sort.as_deref().unwrap_or("updated_desc");
    let (field, direction) = match sort {
        "updated_desc" => ("updated_at", -1),
        "created_desc" => ("created_at", -1),
        "title_asc" => ("title_key", 1),
        "title_desc" => ("title_key", -1),
        _ => return Err(bad_request("Unsupported sort")),
    };
    let mut filter = scoped(scope);
    let mut all: Vec<Document> = Vec::new();
    let mut authorized = HashMap::new();

    match (&query.entity_kind, query.entity_id) {
        (Some(kind), Some(id)) => {
            if !valid_kind(kind) {
                return Err(bad_request("Invalid entity kind"));
            }
            let entity = Entity {
                kind: kind.clone(),
                id,
            };
            owner_result(app.owners.authorize(&headers, scope, &entity).await)?;
            let key = entity.key();
            all.push(doc! { "link_keys": &key });
            authorized.insert(key, Verdict::Allowed);
        }
        (None, None) => {
            // Without an owner-authorized entity the whole scope is listed, which
            // needs its own explicit grant. Documents in the inbox are listed there.
            require(&app, &headers, "documents.directory.read")?;
            all.push(doc! { "link_keys.0": { "$exists": true } });
        }
        _ => {
            return Err(bad_request(
                "entity_kind and entity_id must be used together",
            ));
        }
    }
    if let Some(text) = &query.q {
        let words: Vec<String> = text
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .take(MAX_QUERY_WORDS)
            .map(|word| word.chars().take(40).collect())
            .collect();
        if words.is_empty() {
            return Err(bad_request("q needs at least one letter or digit"));
        }
        for word in words {
            all.push(doc! { "search_terms": { "$regex": format!("^{word}") } });
        }
    }
    if let Some(category) = &query.category {
        if !valid_category_code(category) {
            return Err(bad_request("Invalid category code"));
        }
        filter.insert("category", category);
    }
    if let Some(media_type) = &query.media_type {
        filter.insert("current.media_type", media_type);
    }
    if let Some(tag) = &query.tag {
        let ids = app
            .store
            .tags
            .tagged(scope.tenant, scope.organization, tag)
            .await
            .map_err(db_error)?;
        filter.insert("_id", doc! { "$in": ids });
    }
    if !all.is_empty() {
        filter.insert("$and", all);
    }
    let query_key = sha256_hex(format!("{sort}:{filter}").as_bytes());
    if let Some(cursor) = &query.cursor {
        let id = Uuid::try_parse(cursor).map_err(|_| bad_request("Invalid cursor"))?;
        let position = app
            .store
            .directory_position(scope, &id.to_string(), &query_key)
            .await
            .map_err(db_error)?
            .ok_or_else(|| bad_request("Invalid or expired cursor"))?;
        let op = if direction == 1 { "$gt" } else { "$lt" };
        filter.insert(
            "$or",
            vec![
                doc! { field: { op: position.key.clone() } },
                doc! { field: position.key, "_id": { op: position.id } },
            ],
        );
    }
    let mut items = app
        .store
        .list_documents(
            filter,
            doc! { field: direction, "_id": direction },
            limit + 1,
        )
        .await
        .map_err(db_error)?;
    let more = items.len() as i64 > limit;
    if more {
        items.truncate(limit as usize);
    }
    let position = if more {
        items.last().map(|last| {
            let key = match field {
                "title_key" => Bson::String(last.title_key.clone()),
                "created_at" => Bson::DateTime(last.created_at),
                _ => Bson::DateTime(last.updated_at),
            };
            DirectoryPosition {
                key,
                id: last.id.clone(),
            }
        })
    } else {
        None
    };
    let visible = tokio::time::timeout(Duration::from_secs(3), async {
        let mut visible = Vec::new();
        'documents: for record in &items {
            let Some(references) = record.references().filter(|refs| !refs.is_empty()) else {
                continue;
            };
            for entity in references {
                let key = entity.key();
                let verdict = match authorized.get(&key) {
                    Some(verdict) => *verdict,
                    None => {
                        let verdict = app.owners.authorize(&headers, scope, &entity).await;
                        authorized.insert(key, verdict);
                        verdict
                    }
                };
                match verdict {
                    Verdict::Allowed => {}
                    Verdict::Hidden => continue 'documents,
                    Verdict::Unavailable => return Err(unavailable()),
                }
            }
            visible.push(DocumentView::from(record));
        }
        Ok(visible)
    })
    .await
    .map_err(|_| unavailable())??;
    let mut visible = visible;
    let mut tags = app
        .store
        .tags
        .of(
            scope.tenant,
            scope.organization,
            visible.iter().map(|view| view.document_id.clone()),
        )
        .await
        .map_err(db_error)?;
    for view in &mut visible {
        view.tags = Some(tags.remove(&view.document_id).unwrap_or_default());
    }
    let next_cursor = match position {
        Some(position) => Some(
            app.store
                .save_directory_position(scope, &query_key, position)
                .await
                .map_err(db_error)?,
        ),
        None => None,
    };
    Ok(json(
        StatusCode::OK,
        &Page {
            items: visible,
            next_cursor,
        },
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InboxQuery {
    limit: Option<i64>,
}

/// `GET /v1/documents/inbox`: documents not yet filed to a record, newest first: the
/// caller's own, or everyone's with `documents.inbox.manage`.
pub(crate) async fn inbox(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    query: Result<Query<InboxQuery>, QueryRejection>,
) -> Reply {
    let Query(query) = query.map_err(|_| bad_request("Invalid query parameters"))?;
    let limit = query.limit.unwrap_or(50);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(bad_request("limit must be between 1 and 100"));
    }
    let mut filter = scoped(scope);
    filter.insert("link_keys", doc! { "$size": 0 });
    if require(&app, &headers, INBOX_MANAGE).is_err() {
        filter.insert("created_by", scope.actor.to_string());
    }
    let items = app
        .store
        .list_documents(filter, doc! { "created_at": -1, "_id": -1 }, limit)
        .await
        .map_err(db_error)?;
    let items: Vec<DocumentView> = items.iter().map(DocumentView::from).collect();
    Ok(json(
        StatusCode::OK,
        &Page {
            items,
            next_cursor: None,
        },
    ))
}

/// `DELETE /v1/documents/{id}`: removes a document from the inbox with its versions,
/// text and file. A document filed to a record stays; it is kept with the record.
pub(crate) async fn delete_document(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Reply {
    let expected_revision: i64 = query
        .get("expected_revision")
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| bad_request("expected_revision is required"))?;
    let record = load(&app, &headers, scope, &id).await?;
    if !record.in_inbox() {
        return Err(conflict(
            "Only a document in the inbox can be deleted; this one is filed to a record",
        ));
    }
    if record.revision != expected_revision {
        return Err(conflict("The document revision is stale"));
    }
    let entry = AuditRecord::new(scope, &record.id, None, "document.delete", "deleted", None);
    let Some(keys) = app
        .store
        .delete_inbox_document(scope, &record.id, expected_revision, &entry)
        .await
        .map_err(db_error)?
    else {
        return Err(conflict(
            "The document revision is stale or the document was filed meanwhile",
        ));
    };
    for key in keys {
        if app.storage.delete(&key).await.is_err() {
            tracing::warn!("The file of a deleted document could not be removed");
        }
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn load(app: &App, headers: &HeaderMap, scope: Scope, id: &str) -> Reply<DocumentRecord> {
    let id = parse_uuid(id)?.to_string();
    let record = app
        .store
        .document(scope, &id)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    readable(app, headers, scope, &record).await?;
    Ok(record)
}

pub(crate) async fn get_document(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Reply {
    let record = load(&app, &headers, scope, &id).await?;
    let mut view = DocumentView::from(&record);
    view.tags = Some(
        app.store
            .tags
            .one(scope.tenant, scope.organization, &record.id)
            .await
            .map_err(db_error)?,
    );
    Ok(json(StatusCode::OK, &view))
}

/// Adds and removes tags on documents the caller may read.
pub(crate) async fn tag(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    body: Result<axum::Json<nabs_record_tags::TagChange>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    nabs_record_tags::tag(
        &app.store.tags,
        scope.tenant,
        scope.organization,
        body,
        |ids| async {
            let mut found = Vec::new();
            for id in ids {
                if let Ok(record) = load(&app, &headers, scope, &id).await {
                    found.push(record.id);
                }
            }
            Ok(found)
        },
    )
    .await
}

/// The most text a reader gets of one version.
const MAX_TEXT: usize = 64 * 1024;

#[derive(Serialize)]
struct TextView {
    document_id: String,
    version: i64,
    title: String,
    file_name: String,
    media_type: String,
    /// Null for a file without text (a scan, an image).
    text: Option<String>,
    truncated: bool,
}

/// `GET /v1/documents/{id}/text`: the text of the current version, read from the file now.
pub(crate) async fn get_text(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Reply {
    require(&app, &headers, "documents.version.read")?;
    let record = load(&app, &headers, scope, &id).await?;
    let version = app
        .store
        .version(scope, &record.id, record.current_version)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    let text = crate::search::version_text(&app, &version)
        .await
        .map_err(|()| unavailable())?;
    let truncated = text.as_ref().is_some_and(|text| text.len() > MAX_TEXT);
    let text = text.map(|text| {
        let mut end = text.len().min(MAX_TEXT);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text[..end].to_owned()
    });
    Ok(json(
        StatusCode::OK,
        &TextView {
            document_id: record.id.clone(),
            version: version.version,
            title: record.title.clone(),
            file_name: version.file_name,
            media_type: version.media_type,
            text,
            truncated,
        },
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchRequest {
    expected_revision: i64,
    title: Option<String>,
    description: Option<String>,
    category: Option<String>,
}

pub(crate) async fn patch_document(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let request: PatchRequest = parse_json(&headers, &body)?;
    if request.title.is_none() && request.description.is_none() && request.category.is_none() {
        return Err(invalid("Provide title, description or category"));
    }
    let record = load(&app, &headers, scope, &id).await?;
    if record.revision != request.expected_revision {
        return Err(conflict("The document revision is stale"));
    }
    let mut set = doc! { "updated_at": DateTime::now(), "updated_by": scope.actor.to_string() };
    let mut unset = Document::new();
    if let Some(value) = &request.title {
        let value = title(value).map_err(invalid)?;
        set.insert("title_key", value.to_lowercase());
        set.insert(
            "search_terms",
            search_terms(&value, &record.current.file_name),
        );
        set.insert("title", value);
    }
    // An empty string clears an optional field.
    match request.description.as_deref().map(str::trim) {
        Some("") => {
            unset.insert("description", "");
        }
        Some(value) => {
            set.insert("description", description(value).map_err(invalid)?);
        }
        None => {}
    }
    match request.category.as_deref().map(str::trim) {
        Some("") => {
            unset.insert("category", "");
        }
        Some(code) => {
            if !valid_category_code(code) {
                return Err(invalid("Invalid category code"));
            }
            app.store
                .category(scope, code)
                .await
                .map_err(db_error)?
                .ok_or_else(|| invalid("Unknown category"))?;
            set.insert("category", code);
        }
        None => {}
    }
    let mut update = doc! { "$set": set };
    if !unset.is_empty() {
        update.insert("$unset", unset);
    }
    let entry = AuditRecord::new(scope, &record.id, None, "document.update", "updated", None);
    match app
        .store
        .update_document(
            scope,
            &record.id,
            request.expected_revision,
            Document::new(),
            update,
            &entry,
        )
        .await
        .map_err(db_error)?
    {
        Some(updated) => Ok(json(StatusCode::OK, &DocumentView::from(&updated))),
        None => Err(conflict("The document revision is stale")),
    }
}

pub(crate) async fn versions(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Reply {
    let record = load(&app, &headers, scope, &id).await?;
    let versions = app
        .store
        .versions(scope, &record.id)
        .await
        .map_err(db_error)?;
    Ok(json(
        StatusCode::OK,
        &versions.iter().map(VersionView::from).collect::<Vec<_>>(),
    ))
}

pub(crate) async fn get_version(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path((id, number)): Path<(String, i64)>,
    headers: HeaderMap,
) -> Reply {
    let record = load(&app, &headers, scope, &id).await?;
    let version = app
        .store
        .version(scope, &record.id, number)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    Ok(json(StatusCode::OK, &VersionView::from(&version)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LinkRequest {
    expected_revision: i64,
    reference: Entity,
}

pub(crate) async fn add_link(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let request: LinkRequest = parse_json(&headers, &body)?;
    request.reference.validate().map_err(invalid)?;
    if !app.owners.knows(&request.reference.kind) {
        return Err(invalid("No owner is configured for this reference kind"));
    }
    let record = load(&app, &headers, scope, &id).await?;
    if record.revision != request.expected_revision {
        return Err(conflict("The document revision is stale"));
    }
    attachable(&app, &headers, scope, &record).await?;
    owner_result(
        app.owners
            .can_attach(&headers, scope, &request.reference)
            .await,
    )?;
    let key = request.reference.key();
    if record.link_keys.contains(&key) {
        return Ok(json(StatusCode::OK, &DocumentView::from(&record)));
    }
    if record.link_keys.len() >= MAX_REFERENCES {
        return Err(invalid("A document can have at most 10 references"));
    }
    let link = Link {
        kind: request.reference.kind.clone(),
        id: request.reference.id.to_string(),
        linked_at: DateTime::now(),
        linked_by: scope.actor.to_string(),
    };
    let mut update = link_update(&link);
    update.insert(
        "$set",
        doc! { "updated_at": DateTime::now(), "updated_by": scope.actor.to_string() },
    );
    let entry = AuditRecord::new(scope, &record.id, None, "link.add", "added", None);
    let extra = doc! { "link_keys": { "$ne": &key }, "link_keys.9": { "$exists": false } };
    mutate_links(
        &app,
        scope,
        &record,
        request.expected_revision,
        extra,
        update,
        &entry,
    )
    .await
}

pub(crate) async fn remove_link(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path((id, kind, entity)): Path<(String, String, String)>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> Reply {
    let expected_revision: i64 = query
        .get("expected_revision")
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| bad_request("expected_revision is required"))?;
    let entity = Entity {
        kind,
        id: parse_uuid(&entity)?,
    };
    entity.validate().map_err(|_| not_found())?;
    let record = load(&app, &headers, scope, &id).await?;
    if record.revision != expected_revision {
        return Err(conflict("The document revision is stale"));
    }
    attachable(&app, &headers, scope, &record).await?;
    let key = entity.key();
    if !record.link_keys.contains(&key) {
        return Err(not_found());
    }
    if record.link_keys.len() < 2 {
        return Err(conflict("A document must keep at least one reference"));
    }
    let update = doc! {
        "$pull": {
            "links": { "kind": &entity.kind, "id": entity.id.to_string() },
            "link_keys": &key,
        },
        "$set": { "updated_at": DateTime::now(), "updated_by": scope.actor.to_string() },
    };
    let entry = AuditRecord::new(scope, &record.id, None, "link.remove", "removed", None);
    let extra = doc! { "link_keys": &key, "link_keys.1": { "$exists": true } };
    mutate_links(
        &app,
        scope,
        &record,
        expected_revision,
        extra,
        update,
        &entry,
    )
    .await
}

async fn mutate_links(
    app: &App,
    scope: Scope,
    record: &DocumentRecord,
    expected_revision: i64,
    extra: Document,
    update: Document,
    entry: &AuditRecord,
) -> Reply {
    match app
        .store
        .update_document(scope, &record.id, expected_revision, extra, update, entry)
        .await
        .map_err(db_error)?
    {
        Some(updated) => Ok(json(StatusCode::OK, &DocumentView::from(&updated))),
        None => Err(conflict(
            "The document revision is stale or the change no longer applies",
        )),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CategoryRequest {
    code: String,
    name: String,
    description: Option<String>,
}

pub(crate) async fn create_category(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let request: CategoryRequest = parse_json(&headers, &body)?;
    if !valid_category_code(&request.code) {
        return Err(invalid(
            "Category code must be lowercase letters, digits and hyphens",
        ));
    }
    let name = crate::model::text(
        &request.name,
        80,
        false,
        "Name must be 1-80 printable characters",
    )
    .map_err(invalid)?;
    let description = match request.description.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(value) => Some(description(value).map_err(invalid)?),
    };
    if app.store.count_categories(scope).await.map_err(db_error)? >= MAX_CATEGORIES as u64 {
        return Err(invalid("The category limit is reached"));
    }
    let record = CategoryRecord {
        id: Uuid::new_v4().to_string(),
        tenant_id: scope.tenant.to_string(),
        organization_id: scope.organization.to_string(),
        code: request.code,
        name,
        description,
        created_at: DateTime::now(),
        created_by: scope.actor.to_string(),
    };
    match app.store.insert_category(&record).await {
        Ok(()) => {
            audit(
                &app,
                scope,
                &format!("category:{}", record.code),
                None,
                "category.create",
                "created",
                None,
            )
            .await;
            Ok(json(StatusCode::CREATED, &CategoryView::from(&record)))
        }
        Err(error) if is_duplicate(&error) => Err(conflict("The category already exists")),
        Err(error) => Err(db_error(error)),
    }
}

/// The categories; built-in names follow Accept-Language, configured ones stay as named.
pub(crate) async fn categories(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
) -> Reply {
    let german = german(&headers);
    let mut records = app.store.categories(scope).await.map_err(db_error)?;
    for record in &mut records {
        if let Some(name) = german_category_name(record).filter(|_| german) {
            record.name = name.to_owned();
        }
    }
    Ok(json(
        StatusCode::OK,
        &records.iter().map(CategoryView::from).collect::<Vec<_>>(),
    ))
}

/// Whether the request prefers German: the first `de` or `en` language of `Accept-Language`.
fn german(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
        .into_iter()
        .flat_map(|value| value.split(','))
        .map(|tag| {
            let tag = tag.split(';').next().unwrap_or("").trim();
            tag.split('-').next().unwrap_or("").to_ascii_lowercase()
        })
        .find(|primary| primary == "de" || primary == "en")
        .is_some_and(|primary| primary == "de")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuditQuery {
    limit: Option<i64>,
    cursor: Option<String>,
}

pub(crate) async fn audit_history(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    headers: HeaderMap,
    query: Result<Query<AuditQuery>, QueryRejection>,
) -> Reply {
    let Query(query) = query.map_err(|_| bad_request("Invalid query parameters"))?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(bad_request("limit must be between 1 and 100"));
    }
    let record = load(&app, &headers, scope, &id).await?;
    let mut filter = scoped(scope);
    filter.insert("document_id", &record.id);
    if let Some(cursor) = &query.cursor {
        let cursor = decode(cursor)
            .filter(|cursor| cursor.sort == "audit")
            .and_then(|cursor| Some((cursor.key.as_i64()?, cursor.id)))
            .ok_or_else(|| bad_request("Invalid cursor"))?;
        let at = DateTime::from_millis(cursor.0);
        filter.insert(
            "$or",
            vec![
                doc! { "at": { "$lt": at } },
                doc! { "at": at, "_id": { "$lt": cursor.1 } },
            ],
        );
    }
    let mut items = app
        .store
        .audit_page(filter, limit + 1)
        .await
        .map_err(db_error)?;
    let next_cursor = if items.len() as i64 > limit {
        items.truncate(limit as usize);
        items.last().map(|last| {
            encode(&Cursor {
                sort: "audit".into(),
                key: last.at.timestamp_millis().into(),
                id: last.id.clone(),
            })
        })
    } else {
        None
    };
    Ok(json(
        StatusCode::OK,
        &Page {
            items: items.iter().map(AuditView::from).collect(),
            next_cursor,
        },
    ))
}
