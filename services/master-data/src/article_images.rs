//! Article images: ordered, described images on private object storage.
//!
//! Image bytes live only in the configured private S3-compatible bucket. The
//! database holds metadata, ordering and the primary image. The first image is
//! the primary image. Each image has a validated, decodable original and a
//! small thumbnail, both stored as private objects. Every change checks `expected_images_revision`, updates
//! the Article's image counters in one transaction and never changes the
//! Article revision, so image work cannot invalidate a concurrent rename.
mod cleanup;

pub(crate) use cleanup::sweep_forever;

use crate::{
    article_pack_rules::article_id,
    domain::Scope,
    http::{authorize, problem, unavailable},
    image_format::{self, Format, Invalid},
    object_storage::{ObjectStorage, StorageError, sha256_hex},
    store::Store,
};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{BytesRejection, JsonRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{Document, doc},
    options::IndexOptions,
};
use nabs_identity::Auth;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Duration};
use tokio::time::timeout;
use uuid::Uuid;

const IMAGES: &str = "article_images";
const READ: &str = "master-data.article-image.read";
const WRITE: &str = "master-data.article-image.write";
const MAX_IMAGES_PER_ARTICLE: usize = 12;
const MAX_ALT_CHARS: usize = 250;
const MAX_DESCRIPTION_CHARS: usize = 1000;
const DEADLINE: Duration = Duration::from_secs(10);
const STORAGE_DOWN: &str = "Image storage is not configured";

#[derive(Clone, Serialize, Deserialize)]
struct ImageRecord {
    #[serde(rename = "_id", with = "uuid::serde::hyphenated")]
    id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    article_id: Uuid,
    position: u32,
    alt_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    content_type: String,
    size_bytes: i64,
    sha256: String,
    width: u32,
    height: u32,
    object_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thumbnail: Option<ThumbnailRecord>,
    #[serde(with = "uuid::serde::hyphenated")]
    uploaded_by: Uuid,
    uploaded_at: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct ThumbnailRecord {
    object_key: String,
    content_type: String,
    size_bytes: i64,
    sha256: String,
    width: u32,
    height: u32,
}

impl ImageRecord {
    fn object_keys(&self) -> Vec<String> {
        let mut keys = vec![self.object_key.clone()];
        keys.extend(self.thumbnail.iter().map(|thumb| thumb.object_key.clone()));
        keys
    }
}

fn collection(database: &Database) -> Collection<ImageRecord> {
    database.collection(IMAGES)
}

pub(crate) async fn ensure_indexes(database: &Database) -> mongodb::error::Result<()> {
    collection(database)
        .create_index(
            IndexModel::builder()
                .keys(doc! {
                    "tenant_id": 1, "organization_id": 1, "article_id": 1, "position": 1,
                })
                .options(
                    IndexOptions::builder()
                        .name("article_images_scope_article_position_v1".to_owned())
                        .build(),
                )
                .build(),
        )
        .await?;
    cleanup::ensure_indexes(database).await
}

pub(crate) fn routes(auth: &Auth, max_image_bytes: usize) -> Router<Store> {
    let permit = |permission| middleware::from_fn_with_state((auth.clone(), permission), authorize);
    Router::new()
        .route(
            "/v1/articles/{id}/images",
            get(list).layer(permit(READ)).merge(
                post(upload)
                    .layer(DefaultBodyLimit::max(max_image_bytes))
                    .layer(permit(WRITE)),
            ),
        )
        .route(
            "/v1/articles/{id}/images/{image_id}/content",
            get(content).layer(permit(READ)),
        )
        .route(
            "/v1/articles/{id}/images/{image_id}/thumbnail",
            get(thumbnail).layer(permit(READ)),
        )
        .route(
            "/v1/articles/{id}/images/{image_id}",
            axum::routing::put(update)
                .delete(remove)
                .layer(DefaultBodyLimit::max(4096))
                .layer(permit(WRITE)),
        )
        .route(
            "/v1/articles/{id}/images:reorder",
            post(reorder)
                .layer(DefaultBodyLimit::max(4096))
                .layer(permit(WRITE)),
        )
        .route(
            "/v1/articles/{id}/images/{image_id}/make-primary",
            post(make_primary)
                .layer(DefaultBodyLimit::max(4096))
                .layer(permit(WRITE)),
        )
}

#[derive(Serialize)]
struct ImageView {
    id: Uuid,
    position: u32,
    is_primary: bool,
    alt_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    content_type: String,
    size_bytes: i64,
    sha256: String,
    width: u32,
    height: u32,
    uploaded_by: Uuid,
    uploaded_at: String,
    content_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    thumbnail: Option<ThumbnailView>,
}

#[derive(Serialize)]
struct ThumbnailView {
    url: String,
    content_type: String,
    width: u32,
    height: u32,
}

#[derive(Serialize)]
struct Storage {
    configured: bool,
    max_image_bytes: usize,
    max_images_per_article: usize,
    accepted_content_types: [&'static str; 3],
}

#[derive(Serialize)]
struct ImageList {
    article_id: Uuid,
    images_revision: u32,
    primary_image_id: Option<Uuid>,
    items: Vec<ImageView>,
    storage: Storage,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_image_id: Option<Uuid>,
}

fn view(record: ImageRecord) -> ImageView {
    let thumbnail = record.thumbnail.as_ref().map(|thumb| ThumbnailView {
        url: format!(
            "/v1/articles/{}/images/{}/thumbnail",
            record.article_id, record.id
        ),
        content_type: thumb.content_type.clone(),
        width: thumb.width,
        height: thumb.height,
    });
    ImageView {
        thumbnail,
        content_url: format!(
            "/v1/articles/{}/images/{}/content",
            record.article_id, record.id
        ),
        is_primary: record.position == 0,
        id: record.id,
        position: record.position,
        alt_text: record.alt_text,
        description: record.description,
        content_type: record.content_type,
        size_bytes: record.size_bytes,
        sha256: record.sha256,
        width: record.width,
        height: record.height,
        uploaded_by: record.uploaded_by,
        uploaded_at: record.uploaded_at,
    }
}

fn list_view(
    store: &Store,
    article: Uuid,
    revision: u32,
    records: Vec<ImageRecord>,
    created: Option<Uuid>,
) -> ImageList {
    ImageList {
        article_id: article,
        images_revision: revision,
        primary_image_id: records.first().map(|record| record.id),
        items: records.into_iter().map(view).collect(),
        storage: Storage {
            configured: store.image_storage().is_some(),
            max_image_bytes: store.max_image_bytes(),
            max_images_per_article: MAX_IMAGES_PER_ARTICLE,
            accepted_content_types: ["image/png", "image/jpeg", "image/webp"],
        },
        created_image_id: created,
    }
}

fn text(value: &str, max: usize, allow_newline: bool) -> Option<String> {
    let value = value.trim();
    let valid = !value.is_empty()
        && value.chars().count() <= max
        && value
            .chars()
            .all(|c| !c.is_control() || (allow_newline && c == '\n'));
    valid.then(|| value.to_owned())
}

/// `None` when omitted: the image is then described by the Article name.
fn alt_text(value: Option<&str>) -> Result<Option<String>, &'static str> {
    value
        .map(|value| {
            text(value, MAX_ALT_CHARS, false)
                .ok_or("Alternative text must be 1 to 250 characters without control characters")
        })
        .transpose()
}

/// The Article name as alternative text, cut to the longest one allowed.
fn named(name: Option<String>) -> String {
    name.unwrap_or_default()
        .chars()
        .take(MAX_ALT_CHARS)
        .collect()
}

fn description(value: Option<&str>) -> Result<Option<String>, &'static str> {
    match value.map(str::trim) {
        None | Some("") => Ok(None),
        Some(value) => text(value, MAX_DESCRIPTION_CHARS, true)
            .map(Some)
            .ok_or("Description must be at most 1000 characters without control characters"),
    }
}

/// What a list needs to show a picture without a request per Article.
#[derive(Serialize)]
pub(crate) struct PrimaryImage {
    id: Uuid,
    alt_text: String,
    width: u32,
    height: u32,
    content_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    thumbnail: Option<ThumbnailView>,
}

#[derive(Deserialize)]
struct Preview {
    #[serde(rename = "_id", with = "uuid::serde::hyphenated")]
    id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    article_id: Uuid,
    alt_text: String,
    width: u32,
    height: u32,
    #[serde(default)]
    thumbnail: Option<PreviewThumbnail>,
}

#[derive(Deserialize)]
struct PreviewThumbnail {
    content_type: String,
    width: u32,
    height: u32,
}

/// Loads the primary images of several Articles of one company in one query,
/// keyed by Article ID.
pub(crate) async fn primary_images(
    store: &Store,
    scope: Scope,
    image_ids: &[String],
) -> mongodb::error::Result<HashMap<Uuid, PrimaryImage>> {
    if image_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut selector = Store::scope_selector(scope);
    selector.insert("_id", doc! { "$in": image_ids });
    let mut cursor = collection(store.database())
        .clone_with_type::<Preview>()
        .find(selector)
        .projection(doc! {
            "alt_text": 1, "article_id": 1, "width": 1, "height": 1,
            "thumbnail.content_type": 1, "thumbnail.width": 1, "thumbnail.height": 1,
        })
        .max_time(Duration::from_secs(2))
        .await?;
    let mut found = HashMap::new();
    while cursor.advance().await? {
        let preview = cursor.deserialize_current()?;
        let url = format!("/v1/articles/{}/images/{}", preview.article_id, preview.id);
        found.insert(
            preview.article_id,
            PrimaryImage {
                id: preview.id,
                alt_text: preview.alt_text,
                width: preview.width,
                height: preview.height,
                content_url: format!("{url}/content"),
                thumbnail: preview.thumbnail.map(|thumb| ThumbnailView {
                    url: format!("{url}/thumbnail"),
                    content_type: thumb.content_type,
                    width: thumb.width,
                    height: thumb.height,
                }),
            },
        );
    }
    Ok(found)
}

enum Outcome {
    Done(Vec<ImageRecord>, u32, Option<Uuid>, Vec<String>),
    MissingArticle,
    MissingImage,
    Stale,
    Rejected(&'static str),
}

enum Operation {
    Add {
        record: Box<ImageRecord>,
        primary: bool,
    },
    Describe {
        image: Uuid,
        alt_text: Option<String>,
        description: Option<String>,
    },
    MakePrimary(Uuid),
    Reorder(Vec<Uuid>),
    Remove(Uuid),
}

/// The ordered result of one image operation.
struct Plan {
    order: Vec<Uuid>,
    insert: Option<ImageRecord>,
    delete: Option<Uuid>,
    describe: Option<(Uuid, Option<String>, Option<String>)>,
}

enum PlanError {
    MissingImage,
    Invalid(&'static str),
}

fn plan(current: &[Uuid], operation: &Operation) -> Result<Plan, PlanError> {
    let mut order = current.to_vec();
    let position = |id: &Uuid| current.iter().position(|item| item == id);
    let mut plan = Plan {
        order: Vec::new(),
        insert: None,
        delete: None,
        describe: None,
    };
    match operation {
        Operation::Add { record, primary } => {
            if current.len() >= MAX_IMAGES_PER_ARTICLE {
                return Err(PlanError::Invalid("An Article can have at most 12 images"));
            }
            if *primary {
                order.insert(0, record.id);
            } else {
                order.push(record.id);
            }
            plan.insert = Some((**record).clone());
        }
        Operation::Describe {
            image,
            alt_text,
            description,
        } => {
            position(image).ok_or(PlanError::MissingImage)?;
            plan.describe = Some((*image, alt_text.clone(), description.clone()));
        }
        Operation::MakePrimary(image) => {
            let index = position(image).ok_or(PlanError::MissingImage)?;
            let moved = order.remove(index);
            order.insert(0, moved);
        }
        Operation::Reorder(ids) => {
            let mut sorted = ids.clone();
            sorted.sort();
            sorted.dedup();
            let mut existing = current.to_vec();
            existing.sort();
            if sorted.len() != ids.len() || sorted != existing {
                return Err(PlanError::Invalid(
                    "Reorder must list every current image exactly once",
                ));
            }
            order = ids.clone();
        }
        Operation::Remove(image) => {
            let index = position(image).ok_or(PlanError::MissingImage)?;
            order.remove(index);
            plan.delete = Some(*image);
        }
    }
    plan.order = order;
    Ok(plan)
}

async fn load(
    database: &Database,
    scope: Scope,
    article: Uuid,
    session: &mut ClientSession,
) -> mongodb::error::Result<Vec<ImageRecord>> {
    let mut selector = Store::scope_selector(scope);
    selector.insert("article_id", article.to_string());
    let mut cursor = collection(database)
        .find(selector)
        .sort(doc! { "position": 1, "_id": 1 })
        .session(&mut *session)
        .await?;
    let mut records = Vec::new();
    while cursor.advance(&mut *session).await? {
        records.push(cursor.deserialize_current()?);
    }
    Ok(records)
}

#[derive(Deserialize)]
struct Counters {
    #[serde(default)]
    management: Option<crate::article_management::Management>,
    #[serde(default)]
    name: Option<String>,
}

async fn attempt(
    store: &Store,
    scope: Scope,
    article: Uuid,
    expected: u32,
    operation: &Operation,
    session: &mut ClientSession,
) -> mongodb::error::Result<Outcome> {
    let selector = Store::scoped_id(scope, article);
    let Some(found) = store
        .articles()
        .clone_with_type::<Counters>()
        .find_one(selector.clone())
        .projection(doc! { "management": 1, "name": 1 })
        .session(&mut *session)
        .await?
    else {
        return Ok(Outcome::MissingArticle);
    };
    let revision = found.management.unwrap_or_default().images_revision;
    if revision != expected {
        return Ok(Outcome::Stale);
    }
    let mut records = load(store.database(), scope, article, session).await?;
    let ids: Vec<Uuid> = records.iter().map(|record| record.id).collect();
    let plan = match plan(&ids, operation) {
        Ok(plan) => plan,
        Err(PlanError::MissingImage) => return Ok(Outcome::MissingImage),
        Err(PlanError::Invalid(detail)) => return Ok(Outcome::Rejected(detail)),
    };
    let images = collection(store.database());
    let mut released = Vec::new();
    if let Some(record) = &plan.insert {
        images.insert_one(record).session(&mut *session).await?;
        cleanup::claim(store.database(), &record.object_keys(), session).await?;
        records.push(record.clone());
    }
    if let Some(removed) = plan.delete {
        images
            .delete_one(doc! { "_id": removed.to_string() })
            .session(&mut *session)
            .await?;
        if let Some(record) = records.iter().find(|record| record.id == removed) {
            released = record.object_keys();
            cleanup::schedule_now(store.database(), &released, session).await?;
        }
        records.retain(|record| record.id != removed);
    }
    if let Some((image, alt, text)) = &plan.describe {
        let alt = &alt.clone().unwrap_or_else(|| named(found.name.clone()));
        let mut set = doc! { "alt_text": alt };
        let mut update = Document::new();
        match text {
            Some(text) => {
                set.insert("description", text);
            }
            None => {
                update.insert("$unset", doc! { "description": "" });
            }
        }
        update.insert("$set", set);
        images
            .update_one(doc! { "_id": image.to_string() }, update)
            .session(&mut *session)
            .await?;
        for record in &mut records {
            if record.id == *image {
                record.alt_text.clone_from(alt);
                record.description.clone_from(text);
            }
        }
    }
    let mut ordered = Vec::with_capacity(plan.order.len());
    for (index, id) in plan.order.iter().enumerate() {
        let Some(mut record) = records.iter().find(|record| record.id == *id).cloned() else {
            continue;
        };
        let position = u32::try_from(index).unwrap_or(u32::MAX);
        if record.position != position {
            images
                .update_one(
                    doc! { "_id": id.to_string() },
                    doc! { "$set": { "position": i64::from(position) } },
                )
                .session(&mut *session)
                .await?;
        }
        record.position = position;
        ordered.push(record);
    }
    let next = revision.saturating_add(1);
    let mut set = doc! {
        "management.image_count": i64::try_from(ordered.len()).unwrap_or(i64::MAX),
        "management.images_revision": i64::from(next),
    };
    let mut update = Document::new();
    match ordered.first() {
        Some(primary) => {
            set.insert("management.primary_image_id", primary.id.to_string());
        }
        None => {
            update.insert("$unset", doc! { "management.primary_image_id": "" });
        }
    }
    update.insert("$set", set);
    store
        .articles()
        .clone_with_type::<Document>()
        .update_one(selector, update)
        .session(&mut *session)
        .await?;
    let created = match operation {
        Operation::Add { record, .. } => Some(record.id),
        _ => None,
    };
    Ok(Outcome::Done(ordered, next, created, released))
}

/// Move the pictures of `from` behind those of `to`, as many as `to` still holds, inside the
/// caller's transaction (merging duplicates). The files stay where they are. Returns how many
/// moved.
pub(crate) async fn move_in(
    store: &Store,
    scope: Scope,
    from: Uuid,
    to: Uuid,
    session: &mut ClientSession,
) -> mongodb::error::Result<usize> {
    let moving = load(store.database(), scope, from, session).await?;
    if moving.is_empty() {
        return Ok(0);
    }
    let kept = load(store.database(), scope, to, session).await?;
    let room = MAX_IMAGES_PER_ARTICLE.saturating_sub(kept.len());
    let images = collection(store.database());
    let mut moved = Vec::new();
    for (offset, record) in moving.iter().take(room).enumerate() {
        let position = u32::try_from(kept.len() + offset).unwrap_or(u32::MAX);
        images
            .update_one(
                doc! { "_id": record.id.to_string() },
                doc! { "$set": { "article_id": to.to_string(), "position": i64::from(position) } },
            )
            .session(&mut *session)
            .await?;
        moved.push(record.id);
    }
    let left: Vec<&ImageRecord> = moving
        .iter()
        .filter(|record| !moved.contains(&record.id))
        .collect();
    for (position, record) in left.iter().enumerate() {
        images
            .update_one(
                doc! { "_id": record.id.to_string() },
                doc! { "$set": { "position": i64::try_from(position).unwrap_or(i64::MAX) } },
            )
            .session(&mut *session)
            .await?;
    }
    let primary = |first: Option<Uuid>| match first {
        Some(id) => doc! { "$set": { "management.primary_image_id": id.to_string() } },
        None => doc! { "$unset": { "management.primary_image_id": "" } },
    };
    let counted = [
        (
            to,
            kept.len() + moved.len(),
            kept.first()
                .map(|record| record.id)
                .or(moved.first().copied()),
        ),
        (from, left.len(), left.first().map(|record| record.id)),
    ];
    for (article, count, first) in counted {
        let articles = store.articles().clone_with_type::<Document>();
        articles
            .update_one(
                Store::scoped_id(scope, article),
                doc! {
                    "$set": { "management.image_count": i64::try_from(count).unwrap_or(i64::MAX) },
                    "$inc": { "management.images_revision": 1 },
                },
            )
            .session(&mut *session)
            .await?;
        articles
            .update_one(Store::scoped_id(scope, article), primary(first))
            .session(&mut *session)
            .await?;
    }
    Ok(moved.len())
}

async fn apply(
    store: &Store,
    scope: Scope,
    article: Uuid,
    expected: u32,
    operation: Operation,
) -> mongodb::error::Result<Outcome> {
    let mut session = store.database().client().start_session().await?;
    let run = session
        .start_transaction()
        .and_run((store, &operation), move |session, context| {
            let (store, operation) = *context;
            Box::pin(attempt(store, scope, article, expected, operation, session))
        });
    match timeout(DEADLINE, run).await {
        Ok(result) => result,
        Err(error) => Err(mongodb::error::Error::custom(error)),
    }
}

fn respond(
    store: &Store,
    article: Uuid,
    outcome: mongodb::error::Result<Outcome>,
    success: StatusCode,
    operation: &str,
) -> Response {
    match outcome {
        Ok(Outcome::Done(records, revision, created, _)) => (
            success,
            Json(list_view(store, article, revision, records, created)),
        )
            .into_response(),
        Ok(Outcome::MissingArticle) => problem(StatusCode::NOT_FOUND, "Article not found"),
        Ok(Outcome::MissingImage) => problem(StatusCode::NOT_FOUND, "Article image not found"),
        Ok(Outcome::Stale) => problem(
            StatusCode::CONFLICT,
            "Article images revision no longer matches",
        ),
        Ok(Outcome::Rejected(detail)) => problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
        Err(error) => unavailable(operation, error),
    }
}

async fn list(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Response {
    let Some(article) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    let result = timeout(DEADLINE, async {
        let mut session = store
            .database()
            .client()
            .start_session()
            .snapshot(true)
            .await?;
        let Some(found) = store
            .articles()
            .clone_with_type::<Counters>()
            .find_one(Store::scoped_id(scope, article))
            .projection(doc! { "management": 1 })
            .session(&mut session)
            .await?
        else {
            return Ok(None);
        };
        let revision = found.management.unwrap_or_default().images_revision;
        let records = load(store.database(), scope, article, &mut session).await?;
        Ok(Some((revision, records)))
    })
    .await
    .unwrap_or_else(|error| Err(mongodb::error::Error::custom(error)));
    match result {
        Ok(Some((revision, records))) => {
            Json(list_view(&store, article, revision, records, None)).into_response()
        }
        Ok(None) => problem(StatusCode::NOT_FOUND, "Article not found"),
        Err(error) => unavailable("list_article_images", error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadQuery {
    alt_text: Option<String>,
    description: Option<String>,
    #[serde(default)]
    primary: bool,
    expected_images_revision: u32,
}

async fn upload(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    query: Result<Query<UploadQuery>, QueryRejection>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let Some(article) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    let Ok(Query(query)) = query else {
        return problem(StatusCode::BAD_REQUEST, "Invalid image upload parameters");
    };
    let (alt, text) = match (
        alt_text(query.alt_text.as_deref()),
        description(query.description.as_deref()),
    ) {
        (Ok(alt), Ok(text)) => (alt, text),
        (Err(detail), _) | (_, Err(detail)) => {
            return problem(StatusCode::UNPROCESSABLE_ENTITY, detail);
        }
    };
    let body = match body {
        Ok(body) => body,
        Err(error) => {
            let status = if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            return problem(status, "Image is too large or could not be read");
        }
    };
    let declared = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        });
    let Some(declared) = declared.as_deref().and_then(Format::from_media_type) else {
        return problem(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Image must be image/png, image/jpeg or image/webp",
        );
    };
    let Some(storage) = store.image_storage() else {
        return problem(StatusCode::SERVICE_UNAVAILABLE, STORAGE_DOWN);
    };
    if body.is_empty() || body.len() > storage.max_object_bytes() {
        return problem(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Image is empty or larger than the configured limit",
        );
    }
    let image = match image_format::process(body.to_vec()).await {
        Ok(image) if image.format == declared => image,
        Ok(_) | Err(Invalid::Unsupported | Invalid::Svg(_)) => {
            return problem(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Image content does not match a supported declared type",
            );
        }
        Err(Invalid::Corrupt) => {
            return problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Image content is damaged or cannot be decoded",
            );
        }
        Err(Invalid::Dimensions) => {
            return problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Image dimensions are outside the supported range",
            );
        }
        Err(Invalid::Busy) => {
            return problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "Image processing is busy; retry shortly",
            );
        }
    };
    let name = match precheck(&store, scope, article, query.expected_images_revision).await {
        Ok(Precheck::Ready(name)) => name,
        Ok(Precheck::Missing) => return problem(StatusCode::NOT_FOUND, "Article not found"),
        Ok(Precheck::Stale) => {
            return problem(
                StatusCode::CONFLICT,
                "Article images revision no longer matches",
            );
        }
        Ok(Precheck::Full) => {
            return problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "An Article can have at most 12 images",
            );
        }
        Err(error) => return unavailable("precheck_article_image", error),
    };
    let image_id = Uuid::new_v4();
    let object_key = format!(
        "articles/{}/{}/{}/{}",
        scope.tenant, scope.organization, article, image_id
    );
    let thumbnail_key = format!("{object_key}.thumb");
    let keys = [object_key.clone(), thumbnail_key.clone()];
    // The keys are recorded first so that a crash after the upload still
    // leads to deletion of the unreferenced objects.
    match cleanup::reserve_upload(store.database(), &keys).await {
        Ok(true) => {}
        Ok(false) => {
            return problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "Image storage is temporarily unavailable",
            );
        }
        Err(error) => return unavailable("schedule_article_image_cleanup", error),
    }
    let thumb = &image.thumbnail;
    let written = async {
        let original_digest = storage
            .put_new(&object_key, declared.media_type(), body.to_vec())
            .await?;
        let thumbnail_digest = storage
            .put_new(
                &thumbnail_key,
                thumb.format.media_type(),
                thumb.bytes.clone(),
            )
            .await?;
        Ok::<_, StorageError>((original_digest, thumbnail_digest))
    }
    .await;
    let Ok((original_digest, thumbnail_digest)) = written else {
        // A PUT may finish after the client gives up. Leave both keys for the
        // grace-period sweep rather than deleting now and forgetting them.
        return problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Image storage is temporarily unavailable",
        );
    };
    let record = ImageRecord {
        id: image_id,
        tenant_id: scope.tenant,
        organization_id: scope.organization,
        article_id: article,
        position: 0,
        alt_text: alt.unwrap_or_else(|| named(name)),
        description: text,
        content_type: declared.media_type().to_owned(),
        size_bytes: i64::try_from(body.len()).unwrap_or(i64::MAX),
        sha256: original_digest,
        width: image.width,
        height: image.height,
        object_key: object_key.clone(),
        thumbnail: Some(ThumbnailRecord {
            object_key: thumbnail_key,
            content_type: thumb.format.media_type().to_owned(),
            size_bytes: i64::try_from(thumb.bytes.len()).unwrap_or(i64::MAX),
            sha256: thumbnail_digest,
            width: thumb.width,
            height: thumb.height,
        }),
        uploaded_by: scope.actor,
        uploaded_at: crate::article_management::now(),
    };
    let outcome = apply(
        &store,
        scope,
        article,
        query.expected_images_revision,
        Operation::Add {
            record: Box::new(record),
            primary: query.primary,
        },
    )
    .await;
    // An error may follow a commit that succeeded, so only a definite refusal
    // deletes the objects now. Otherwise the scheduled entries let the sweeper
    // delete them after the grace period, and only if no record references them.
    if matches!(&outcome, Ok(result) if !matches!(result, Outcome::Done(..))) {
        discard(storage, store.database(), &keys).await;
    }
    respond(
        &store,
        article,
        outcome,
        StatusCode::CREATED,
        "upload_article_image",
    )
}

/// Deletes objects of a failed upload and clears their recovery entries only
/// when every deletion succeeded.
async fn discard(storage: &ObjectStorage, database: &Database, keys: &[String]) {
    for key in keys {
        if storage.delete(key).await.is_err() {
            return;
        }
    }
    cleanup::forget(database, keys).await;
}

enum Precheck {
    /// With the Article name.
    Ready(Option<String>),
    Missing,
    Stale,
    Full,
}

async fn precheck(
    store: &Store,
    scope: Scope,
    article: Uuid,
    expected: u32,
) -> mongodb::error::Result<Precheck> {
    let found = store
        .articles()
        .clone_with_type::<Counters>()
        .find_one(Store::scoped_id(scope, article))
        .projection(doc! { "management": 1, "name": 1 })
        .max_time(Duration::from_secs(2))
        .await?;
    Ok(match found {
        None => Precheck::Missing,
        Some(found) => {
            let management = found.management.unwrap_or_default();
            if management.images_revision != expected {
                Precheck::Stale
            } else if management.image_count as usize >= MAX_IMAGES_PER_ARTICLE {
                Precheck::Full
            } else {
                Precheck::Ready(found.name)
            }
        }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Describe {
    expected_images_revision: u32,
    alt_text: Option<String>,
    description: Option<String>,
}

fn json_error(error: &JsonRejection) -> Response {
    problem(error.status(), "Invalid JSON request")
}

async fn update(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path((id, image)): Path<(String, String)>,
    body: Result<Json<Describe>, JsonRejection>,
) -> Response {
    let (Some(article), Some(image)) = (article_id(&id), article_id(&image)) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid ID");
    };
    let Json(command) = match body {
        Ok(command) => command,
        Err(error) => return json_error(&error),
    };
    let (alt, text) = match (
        alt_text(command.alt_text.as_deref()),
        description(command.description.as_deref()),
    ) {
        (Ok(alt), Ok(text)) => (alt, text),
        (Err(detail), _) | (_, Err(detail)) => {
            return problem(StatusCode::UNPROCESSABLE_ENTITY, detail);
        }
    };
    let outcome = apply(
        &store,
        scope,
        article,
        command.expected_images_revision,
        Operation::Describe {
            image,
            alt_text: alt,
            description: text,
        },
    )
    .await;
    respond(
        &store,
        article,
        outcome,
        StatusCode::OK,
        "update_article_image",
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reorder {
    expected_images_revision: u32,
    image_ids: Vec<String>,
}

async fn reorder(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    body: Result<Json<Reorder>, JsonRejection>,
) -> Response {
    let Some(article) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    let Json(command) = match body {
        Ok(command) => command,
        Err(error) => return json_error(&error),
    };
    if command.image_ids.len() > MAX_IMAGES_PER_ARTICLE {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Reorder must list every current image exactly once",
        );
    }
    let Some(ids) = command
        .image_ids
        .iter()
        .map(|value| article_id(value))
        .collect::<Option<Vec<_>>>()
    else {
        return problem(StatusCode::BAD_REQUEST, "Invalid image ID");
    };
    let outcome = apply(
        &store,
        scope,
        article,
        command.expected_images_revision,
        Operation::Reorder(ids),
    )
    .await;
    respond(
        &store,
        article,
        outcome,
        StatusCode::OK,
        "reorder_article_images",
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    expected_images_revision: u32,
}

async fn make_primary(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path((id, image)): Path<(String, String)>,
    body: Result<Json<Revision>, JsonRejection>,
) -> Response {
    let (Some(article), Some(image)) = (article_id(&id), article_id(&image)) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid ID");
    };
    let Json(command) = match body {
        Ok(command) => command,
        Err(error) => return json_error(&error),
    };
    let outcome = apply(
        &store,
        scope,
        article,
        command.expected_images_revision,
        Operation::MakePrimary(image),
    )
    .await;
    respond(
        &store,
        article,
        outcome,
        StatusCode::OK,
        "make_article_image_primary",
    )
}

async fn remove(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path((id, image)): Path<(String, String)>,
    query: Result<Query<Revision>, QueryRejection>,
) -> Response {
    let (Some(article), Some(image)) = (article_id(&id), article_id(&image)) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid ID");
    };
    let Ok(Query(query)) = query else {
        return problem(StatusCode::BAD_REQUEST, "Invalid expected_images_revision");
    };
    let outcome = apply(
        &store,
        scope,
        article,
        query.expected_images_revision,
        Operation::Remove(image),
    )
    .await;
    if let Ok(Outcome::Done(_, _, _, released)) = &outcome
        && let Some(storage) = store.image_storage()
    {
        // The transaction already queued these keys; a failure here is
        // retried by the sweeper.
        discard(storage, store.database(), released).await;
    }
    respond(
        &store,
        article,
        outcome,
        StatusCode::OK,
        "remove_article_image",
    )
}

struct Served {
    object_key: String,
    content_type: String,
    size_bytes: i64,
    sha256: String,
}

async fn content(
    state: State<Store>,
    scope: Extension<Scope>,
    path: Path<(String, String)>,
) -> Response {
    serve(state, scope, path, false).await
}

async fn thumbnail(
    state: State<Store>,
    scope: Extension<Scope>,
    path: Path<(String, String)>,
) -> Response {
    serve(state, scope, path, true).await
}

async fn serve(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path((id, image)): Path<(String, String)>,
    small: bool,
) -> Response {
    let (Some(article), Some(image)) = (article_id(&id), article_id(&image)) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid ID");
    };
    let mut selector = Store::scope_selector(scope);
    selector.insert("_id", image.to_string());
    selector.insert("article_id", article.to_string());
    let record = match collection(store.database())
        .find_one(selector)
        .max_time(Duration::from_secs(2))
        .await
    {
        Ok(Some(record)) => record,
        Ok(None) => return problem(StatusCode::NOT_FOUND, "Article image not found"),
        Err(error) => return unavailable("read_article_image", error),
    };
    let served = if small {
        match record.thumbnail {
            Some(thumb) => Served {
                object_key: thumb.object_key,
                content_type: thumb.content_type,
                size_bytes: thumb.size_bytes,
                sha256: thumb.sha256,
            },
            None => return problem(StatusCode::NOT_FOUND, "Article image has no thumbnail"),
        }
    } else {
        Served {
            object_key: record.object_key,
            content_type: record.content_type,
            size_bytes: record.size_bytes,
            sha256: record.sha256,
        }
    };
    let Some(storage) = store.image_storage() else {
        return problem(StatusCode::SERVICE_UNAVAILABLE, STORAGE_DOWN);
    };
    let bytes = match storage.get(&served.object_key).await {
        Ok(bytes) => bytes,
        Err(StorageError::NotFound) => {
            return problem(StatusCode::NOT_FOUND, "Article image content not found");
        }
        Err(StorageError::Unavailable) => {
            return problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "Image storage is temporarily unavailable",
            );
        }
    };
    if i64::try_from(bytes.len()).ok() != Some(served.size_bytes)
        || sha256_hex(&bytes) != served.sha256
    {
        tracing::error!("Stored article image does not match its recorded digest");
        return problem(
            StatusCode::BAD_GATEWAY,
            "Stored image content failed integrity verification",
        );
    }
    let Ok(content_type) = HeaderValue::from_str(&served.content_type) else {
        return problem(StatusCode::BAD_GATEWAY, "Stored image metadata is invalid");
    };
    let mut response = (StatusCode::OK, bytes).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, content_type);
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    if let Ok(etag) = HeaderValue::from_str(&format!("\"{}\"", served.sha256)) {
        headers.insert(header::ETAG, etag);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: Uuid) -> ImageRecord {
        ImageRecord {
            id,
            tenant_id: Uuid::nil(),
            organization_id: Uuid::nil(),
            article_id: Uuid::nil(),
            position: 0,
            alt_text: "Front view".into(),
            description: None,
            content_type: "image/png".into(),
            size_bytes: 1,
            sha256: String::new(),
            width: 1,
            height: 1,
            object_key: String::new(),
            thumbnail: None,
            uploaded_by: Uuid::nil(),
            uploaded_at: String::new(),
        }
    }

    fn ids(count: u128) -> Vec<Uuid> {
        (1..=count).map(Uuid::from_u128).collect()
    }

    fn order(plan: Result<Plan, PlanError>) -> Vec<u128> {
        match plan {
            Ok(plan) => plan.order.iter().map(Uuid::as_u128).collect(),
            Err(_) => panic!("plan rejected"),
        }
    }

    #[test]
    fn first_image_is_primary_and_a_new_primary_moves_to_the_front() {
        let current = ids(2);
        let add = |primary| Operation::Add {
            record: Box::new(record(Uuid::from_u128(9))),
            primary,
        };
        assert_eq!(order(plan(&[], &add(false))), [9]);
        assert_eq!(order(plan(&current, &add(false))), [1, 2, 9]);
        assert_eq!(order(plan(&current, &add(true))), [9, 1, 2]);
    }

    #[test]
    fn primary_change_reorder_and_removal_keep_a_total_order() {
        let current = ids(3);
        let third = Uuid::from_u128(3);
        assert_eq!(
            order(plan(&current, &Operation::MakePrimary(third))),
            [3, 1, 2]
        );
        assert_eq!(
            order(plan(
                &current,
                &Operation::Reorder(vec![third, ids(3)[1], ids(3)[0]])
            )),
            [3, 2, 1]
        );
        assert_eq!(order(plan(&current, &Operation::Remove(ids(3)[0]))), [2, 3]);
        assert!(matches!(
            plan(&current, &Operation::Remove(Uuid::from_u128(77))),
            Err(PlanError::MissingImage)
        ));
    }

    #[test]
    fn reorder_must_name_every_image_once() {
        let current = ids(3);
        for ids in [
            vec![Uuid::from_u128(1), Uuid::from_u128(2)],
            vec![Uuid::from_u128(1), Uuid::from_u128(1), Uuid::from_u128(2)],
            vec![Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(4)],
        ] {
            assert!(matches!(
                plan(&current, &Operation::Reorder(ids)),
                Err(PlanError::Invalid(_))
            ));
        }
    }

    #[test]
    fn an_article_holds_at_most_twelve_images() {
        let full = ids(12);
        let add = Operation::Add {
            record: Box::new(record(Uuid::from_u128(99))),
            primary: false,
        };
        assert!(matches!(plan(&full, &add), Err(PlanError::Invalid(_))));
    }

    #[test]
    fn descriptions_are_trimmed_and_bounded() {
        assert_eq!(
            alt_text(Some("  Front view  ")).unwrap().as_deref(),
            Some("Front view")
        );
        assert_eq!(alt_text(None), Ok(None));
        assert!(alt_text(Some("")).is_err());
        assert!(alt_text(Some("a\u{0}b")).is_err());
        assert!(alt_text(Some(&"x".repeat(251))).is_err());
        assert_eq!(named(Some("y".repeat(300))).chars().count(), 250);
        assert_eq!(description(None), Ok(None));
        assert_eq!(description(Some("  ")), Ok(None));
        assert!(description(Some(&"x".repeat(1001))).is_err());
        assert!(description(Some("line one\nline two")).is_ok());
    }
}
