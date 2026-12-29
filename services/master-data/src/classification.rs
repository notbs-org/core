mod catalog;
mod discovery;
mod facets;
mod localization;
mod localized_reads;
mod model;
mod repository;
mod search;
mod together;
mod written;

pub(crate) use repository::{
    AssignedRevision, CURRENT_ASSIGNMENTS, ensure_indexes, technical_data,
};
pub(crate) use search::{ClassFilter, class_lookup};
pub(crate) use written::{
    Change, Classes, Planned, described, load as load_classes, overview, save as save_planned,
};

use self::{
    model::{Assignment, Attribute, Class, Object, SlotError},
    repository::{
        ASSIGNMENTS, ATTRIBUTES, AttributeVisibility, CLASSES, CURRENT_CLASSES, Record,
        append_with_current, attributes, collection, read,
    },
};
use crate::{
    article_pack_rules::article_id,
    domain::Scope,
    http::{authorize, problem, unavailable},
    store::{InsertError, Store},
};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use mongodb::Collection;
use nabs_identity::Auth;
use serde::Serialize;
use std::time::Duration;
use tokio::time::timeout;
use uuid::Uuid;

const READ: &str = "master-data.classification.read";
const DEFINE: &str = "master-data.classification.define";
const ASSIGN: &str = "master-data.classification.assign";
const CLASSIFICATION_TYPES: &str = "x-nabs-classification-types";
const CLASSIFICATION_CONSTRAINTS: &str = "x-nabs-classification-constraints";
const CLASSIFICATION_MULTI_SELECT: &str = "x-nabs-classification-multi-select";
const MULTI_SELECT_OPT_IN: &str = "Multi-select classification requires multi-select opt-in";

fn opted_in(headers: &HeaderMap, name: &'static str, feature: &str) -> bool {
    let values = headers.get_all(name);
    let mut values = values.iter();
    matches!((values.next(), values.next()), (Some(value), None) if value == feature)
}

fn accepts_boolean(headers: &HeaderMap) -> bool {
    opted_in(headers, CLASSIFICATION_TYPES, "boolean")
}

fn accepts_range(headers: &HeaderMap) -> bool {
    opted_in(headers, CLASSIFICATION_CONSTRAINTS, "numeric-range")
}

fn accepts_multi_select(headers: &HeaderMap) -> bool {
    opted_in(headers, CLASSIFICATION_MULTI_SELECT, "true")
}

fn attribute_visibility(headers: &HeaderMap) -> AttributeVisibility {
    AttributeVisibility {
        include_boolean: accepts_boolean(headers),
        include_ranges: accepts_range(headers),
        include_multi_select: accepts_multi_select(headers),
    }
}

fn require_boolean_opt_in(headers: &HeaderMap, has_boolean: bool) -> Result<()> {
    if has_boolean && !accepts_boolean(headers) {
        return Err(Rejection::Invalid(
            "Boolean classification requires type opt-in",
        ));
    }
    Ok(())
}

fn require_multi_select_opt_in(headers: &HeaderMap, has_multi_select: bool) -> Result<()> {
    if has_multi_select && !accepts_multi_select(headers) {
        return Err(Rejection::Invalid(MULTI_SELECT_OPT_IN));
    }
    Ok(())
}

/// Reading what the attributes of an Article say.
pub(crate) const CLASSIFICATION_READ: &str = READ;
pub(crate) const CLASSIFICATION_ASSIGN: &str = ASSIGN;

pub(crate) fn routes(auth: Auth) -> Router<Store> {
    let permit = |permission| middleware::from_fn_with_state((auth.clone(), permission), authorize);
    Router::new()
        .route(
            "/v1/classification/attributes",
            get(discovery::list_attributes).layer(permit(READ)),
        )
        .route(
            "/v1/classification/classes",
            get(discovery::list_classes).layer(permit(READ)).merge(
                together::PERMISSIONS
                    .into_iter()
                    .fold(post(together::create), |route, permission| {
                        route.layer(permit(permission))
                    }),
            ),
        )
        .route(
            "/v1/classification/classes:check",
            together::PERMISSIONS
                .into_iter()
                .fold(post(together::check), |route, permission| {
                    route.layer(permit(permission))
                }),
        )
        .route(
            "/v1/classification/attributes/resolve",
            get(localized_reads::resolve_attribute).layer(permit(READ)),
        )
        .route(
            "/v1/classification/classes/resolve",
            get(localized_reads::resolve_class).layer(permit(READ)),
        )
        .route(
            "/v1/classification/attributes/{id}/localized",
            get(localized_reads::get_attribute).layer(permit(READ)),
        )
        .route(
            "/v1/classification/classes/{id}/revisions/{revision}/localized",
            get(localized_reads::get_class).layer(permit(READ)),
        )
        .route(
            "/v1/classification/attributes/{id}",
            get(get_attribute)
                .layer(permit(READ))
                .merge(put(create_attribute).layer(permit(DEFINE))),
        )
        .route(
            "/v1/classification/classes/{id}/revisions/{revision}",
            get(get_class)
                .layer(permit(READ))
                .merge(put(publish_class).layer(permit(DEFINE))),
        )
        .route(
            "/v1/classification/classes/{id}/revisions/{revision}/articles",
            get(catalog::list_articles)
                .layer(permit("master-data.article.read"))
                .layer(permit(READ)),
        )
        .route(
            "/v1/classification/classes/{id}/revisions/{revision}/facets",
            get(facets::facets)
                .layer(permit("master-data.article.read"))
                .layer(permit(READ)),
        )
        .route(
            "/v1/classification/classes/{id}/attribute-order",
            put(facets::put_order).layer(permit(DEFINE)),
        )
        .route(
            "/v1/classification/classes/{id}/revisions/{revision}/articles:search",
            post(search::search)
                .layer(DefaultBodyLimit::max(8192))
                .layer(permit("master-data.article.read"))
                .layer(permit(READ)),
        )
        .route(
            "/v1/articles/{id}/classification",
            get(get_current_assignment).layer(permit(READ)),
        )
        .route(
            "/v1/articles/{id}/classification/revisions/{revision}",
            get(get_assignment)
                .layer(permit(READ))
                .merge(put(assign).layer(permit(ASSIGN))),
        )
        .route(
            "/v1/articles/{id}/classification/revisions/{revision}/preview",
            post(preview_assignment).layer(permit(ASSIGN)),
        )
        .layer(middleware::from_fn(deadline))
}

async fn deadline(request: Request, next: Next) -> Response {
    match timeout(Duration::from_secs(5), next.run(request)).await {
        Ok(response) => response,
        Err(_) => (
            [(header::CACHE_CONTROL, "no-store")],
            problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "Classification operation timed out",
            ),
        )
            .into_response(),
    }
}

enum Rejection {
    BadPath,
    BadQuery,
    Body(StatusCode),
    Invalid(&'static str),
    InvalidSlot(SlotError),
    Missing,
    TypeNotAccepted,
    RangeNotAccepted,
    MultiSelectNotAccepted,
    Conflict,
    Database(mongodb::error::Error),
}

impl IntoResponse for Rejection {
    fn into_response(self) -> Response {
        match self {
            Self::BadPath => problem(StatusCode::BAD_REQUEST, "Invalid ID or revision"),
            Self::BadQuery => problem(
                StatusCode::BAD_REQUEST,
                "Invalid classification list parameters",
            ),
            Self::Body(status) => problem(status, "Invalid JSON request"),
            Self::Invalid(detail) => problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
            Self::InvalidSlot(error) => {
                problem(StatusCode::UNPROCESSABLE_ENTITY, error.reason.detail())
            }
            Self::Missing => problem(StatusCode::NOT_FOUND, "Classification resource not found"),
            Self::TypeNotAccepted => problem(
                StatusCode::NOT_ACCEPTABLE,
                "Boolean classification requires type opt-in",
            ),
            Self::RangeNotAccepted => problem(
                StatusCode::NOT_ACCEPTABLE,
                "Numeric classification bounds require constraint opt-in",
            ),
            Self::MultiSelectNotAccepted => {
                problem(StatusCode::NOT_ACCEPTABLE, MULTI_SELECT_OPT_IN)
            }
            Self::Conflict => problem(StatusCode::CONFLICT, "Classification revision conflict"),
            Self::Database(error) => unavailable("article_classification", error),
        }
    }
}

impl From<mongodb::error::Error> for Rejection {
    fn from(error: mongodb::error::Error) -> Self {
        Self::Database(error)
    }
}

impl From<InsertError> for Rejection {
    fn from(error: InsertError) -> Self {
        match error {
            InsertError::Conflict => Self::Conflict,
            InsertError::Database(error) => Self::Database(error),
        }
    }
}

type Result<T> = std::result::Result<T, Rejection>;

fn id(value: &str) -> Result<Uuid> {
    article_id(value).ok_or(Rejection::BadPath)
}

fn exact_path((key, revision): (String, String)) -> Result<(Uuid, i32)> {
    let revision = revision
        .parse::<i32>()
        .ok()
        .filter(|&value| value > 0)
        .ok_or(Rejection::BadPath)?;
    Ok((id(&key)?, revision))
}

fn body<T>(value: std::result::Result<Json<Object<T>>, JsonRejection>) -> Result<T> {
    value
        .map(|Json(Object(command))| command)
        .map_err(|error| Rejection::Body(error.status()))
}

async fn insert<T: Serialize + Send + Sync>(
    target: &Collection<Record<T>>,
    record: Record<T>,
) -> Result<T> {
    target
        .insert_one(&record)
        .await
        .map_err(Store::classify_insert)?;
    Ok(record.body)
}

fn check_next(revision: i32, latest: i32) -> Result<()> {
    if latest.checked_add(1) != Some(revision) {
        return Err(Rejection::Conflict);
    }
    Ok(())
}

async fn get_attribute(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(key): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Attribute>> {
    Ok(Json(
        read_attribute(&store, scope, id(&key)?, &headers)
            .await?
            .body,
    ))
}

async fn read_attribute(
    store: &Store,
    scope: Scope,
    id: Uuid,
    headers: &HeaderMap,
) -> Result<Record<Attribute>> {
    let record: Record<Attribute> = read(
        &collection(store.database(), ATTRIBUTES),
        scope,
        id,
        Some(1),
    )
    .await?
    .ok_or(Rejection::Missing)?;
    if record.body.is_boolean() && !accepts_boolean(headers) {
        return Err(Rejection::TypeNotAccepted);
    }
    if record.body.has_range() && !accepts_range(headers) {
        return Err(Rejection::RangeNotAccepted);
    }
    if record.body.is_multi_select() && !accepts_multi_select(headers) {
        return Err(Rejection::MultiSelectNotAccepted);
    }
    Ok(record)
}

async fn create_attribute(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(key): Path<String>,
    headers: HeaderMap,
    command: std::result::Result<Json<Object<Attribute>>, JsonRejection>,
) -> Result<(StatusCode, Json<Attribute>)> {
    let id = id(&key)?;
    let mut attribute = body(command)?;
    require_boolean_opt_in(&headers, attribute.is_boolean())?;
    require_multi_select_opt_in(&headers, attribute.is_multi_select())?;
    if attribute.has_range() && !accepts_range(&headers) {
        return Err(Rejection::Invalid(
            "Numeric classification bounds require constraint opt-in",
        ));
    }
    attribute.validate().map_err(Rejection::Invalid)?;
    attribute.normalize();
    if let Some(unit) = attribute.unit()
        && !store.unit_code_exists(scope, unit).await?
    {
        return Err(Rejection::Invalid("Unit not registered in scope"));
    }
    let localizations = std::mem::take(&mut attribute.localizations);
    let record = Record::new(scope, id, 1, attribute).with_localizations(localizations);
    let saved = insert(&collection(store.database(), ATTRIBUTES), record).await?;
    Ok((StatusCode::CREATED, Json(saved)))
}

async fn get_class(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(path): Path<(String, String)>,
) -> Result<Json<Class>> {
    Ok(Json(
        read_class(&store, scope, exact_path(path)?).await?.body,
    ))
}

async fn read_class(
    store: &Store,
    scope: Scope,
    (id, revision): (Uuid, i32),
) -> Result<Record<Class>> {
    read(
        &collection(store.database(), CLASSES),
        scope,
        id,
        Some(revision),
    )
    .await?
    .ok_or(Rejection::Missing)
}

async fn publish_class(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(path): Path<(String, String)>,
    headers: HeaderMap,
    command: std::result::Result<Json<Object<Class>>, JsonRejection>,
) -> Result<(StatusCode, Json<Class>)> {
    let (id, revision) = exact_path(path)?;
    let mut class = body(command)?;
    class.validate().map_err(Rejection::Invalid)?;
    let target: Collection<Record<Class>> = collection(store.database(), CLASSES);
    let latest = read(&target, scope, id, None).await?;
    check_next(revision, latest.map_or(0, |row| row.revision))?;
    let definitions = attributes(&store, scope, class.attribute_ids()).await?;
    if definitions.len() != class.attribute_ids().count() {
        return Err(Rejection::Invalid("Class attributes must exist in scope"));
    }
    require_boolean_opt_in(&headers, definitions.values().any(Attribute::is_boolean))?;
    require_multi_select_opt_in(
        &headers,
        definitions.values().any(Attribute::is_multi_select),
    )?;
    let localizations = std::mem::take(&mut class.localizations);
    let record = Record::new(scope, id, revision, class).with_localizations(localizations);
    let saved = append_with_current(&store, scope, record, (CLASSES, CURRENT_CLASSES)).await?;
    Ok((StatusCode::CREATED, Json(saved)))
}

async fn get_current_assignment(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(key): Path<String>,
    headers: HeaderMap,
) -> Result<Response> {
    read_assignment(&store, scope, id(&key)?, None, &headers).await
}

async fn get_assignment(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(path): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    let (id, revision) = exact_path(path)?;
    read_assignment(&store, scope, id, Some(revision), &headers).await
}

async fn read_assignment(
    store: &Store,
    scope: Scope,
    id: Uuid,
    revision: Option<i32>,
    headers: &HeaderMap,
) -> Result<Response> {
    let record: Record<Assignment> = read(
        &collection(store.database(), ASSIGNMENTS),
        scope,
        id,
        revision,
    )
    .await?
    .ok_or(Rejection::Missing)?;
    if record.body.has_boolean() && !accepts_boolean(headers) {
        return Err(Rejection::TypeNotAccepted);
    }
    if record.body.has_multi_select() && !accepts_multi_select(headers) {
        return Err(Rejection::MultiSelectNotAccepted);
    }
    Ok(assignment_response(
        StatusCode::OK,
        id,
        record.revision,
        record.body,
    ))
}

fn assignment_response(
    status: StatusCode,
    id: Uuid,
    revision: i32,
    assignment: Assignment,
) -> Response {
    let location = format!("/v1/articles/{id}/classification/revisions/{revision}");
    (
        status,
        [(header::CONTENT_LOCATION, location)],
        Json(assignment),
    )
        .into_response()
}

async fn assign(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(path): Path<(String, String)>,
    headers: HeaderMap,
    command: std::result::Result<Json<Object<Assignment>>, JsonRejection>,
) -> Result<Response> {
    let (id, revision) = exact_path(path)?;
    let mut assignment = body(command)?;
    validate_assignment(&store, scope, id, revision, &headers, &assignment).await?;
    assignment.normalize();
    let saved = store_assignment(&store, scope, id, revision, assignment).await?;
    Ok(assignment_response(
        StatusCode::CREATED,
        id,
        revision,
        saved,
    ))
}

/// Appends a checked assignment and keeps the search in step with its texts.
async fn store_assignment(
    store: &Store,
    scope: Scope,
    id: Uuid,
    revision: i32,
    assignment: Assignment,
) -> std::result::Result<Assignment, InsertError> {
    let texts = assignment.texts();
    let saved = append_with_current(
        store,
        scope,
        Record::new_assignment(scope, id, revision, assignment),
        (ASSIGNMENTS, CURRENT_ASSIGNMENTS),
    )
    .await?;
    store
        .set_attribute_texts(scope, id, texts)
        .await
        .map_err(InsertError::Database)?;
    Ok(saved)
}

#[derive(Serialize)]
struct AssignmentPreview {
    valid: bool,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    error: Option<SlotError>,
}

async fn preview_assignment(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(path): Path<(String, String)>,
    headers: HeaderMap,
    command: std::result::Result<Json<Object<Assignment>>, JsonRejection>,
) -> Result<Json<AssignmentPreview>> {
    let (id, revision) = exact_path(path)?;
    let assignment = body(command)?;
    let error = match validate_assignment(&store, scope, id, revision, &headers, &assignment).await
    {
        Ok(()) => None,
        Err(Rejection::InvalidSlot(error)) => Some(error),
        Err(error) => return Err(error),
    };
    Ok(Json(AssignmentPreview {
        valid: error.is_none(),
        error,
    }))
}

async fn validate_assignment(
    store: &Store,
    scope: Scope,
    id: Uuid,
    revision: i32,
    headers: &HeaderMap,
    assignment: &Assignment,
) -> Result<()> {
    assignment
        .validate_reference()
        .map_err(Rejection::Invalid)?;
    if store.get(scope, id).await?.is_none() {
        return Err(Rejection::Missing);
    }
    let target = collection(store.database(), ASSIGNMENTS);
    let latest = read(&target, scope, id, None).await?;
    check_next(revision, latest.as_ref().map_or(0, |row| row.revision))?;
    if latest.is_some_and(|row| !assignment.follows(&row.body)) {
        return Err(Rejection::Invalid("Incompatible class or class revision"));
    }
    let class: Record<Class> = read(
        &collection(store.database(), CLASSES),
        scope,
        assignment.class_id,
        Some(assignment.class_revision),
    )
    .await?
    .ok_or(Rejection::Invalid(
        "Published class revision not found in scope",
    ))?;
    let definitions = attributes(store, scope, class.body.attribute_ids()).await?;
    if definitions.len() != class.body.attribute_ids().count() {
        return Err(Rejection::Database(mongodb::error::Error::custom(
            "Missing published attribute",
        )));
    }
    require_boolean_opt_in(headers, definitions.values().any(Attribute::is_boolean))?;
    require_multi_select_opt_in(
        headers,
        definitions.values().any(Attribute::is_multi_select),
    )?;
    assignment
        .validate_values(&class.body, |id| definitions.get(id))
        .map_err(Rejection::InvalidSlot)
}
