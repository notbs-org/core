use super::{
    Rejection, Result, attribute_visibility,
    model::{Attribute, Class},
    repository::{ATTRIBUTES, AttributeVisibility, CURRENT_CLASSES, class_sizes, collection, list},
};
use crate::{
    article_pack_rules::article_id,
    domain::{Scope, validate_article_name},
    store::Store,
};
use axum::{
    Extension, Json,
    extract::{Query, State, rejection::QueryRejection},
    http::HeaderMap,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListQuery {
    name: Option<String>,
    after: Option<String>,
    limit: Option<u8>,
}

fn page_query(
    query: std::result::Result<Query<ListQuery>, QueryRejection>,
) -> Result<(Option<String>, Option<Uuid>, u8)> {
    let Query(query) = query.map_err(|_| Rejection::BadQuery)?;
    if query
        .name
        .as_deref()
        .is_some_and(|name| validate_article_name(name).is_err())
    {
        return Err(Rejection::BadQuery);
    }
    let (after, limit) = page_position(query.after.as_deref(), query.limit)?;
    Ok((query.name, after, limit))
}

pub(super) fn page_position(after: Option<&str>, limit: Option<u8>) -> Result<(Option<Uuid>, u8)> {
    let limit = limit.unwrap_or(25);
    if !(1..=50).contains(&limit) {
        return Err(Rejection::BadQuery);
    }
    let after = after
        .map(|value| article_id(value).ok_or(Rejection::BadQuery))
        .transpose()?;
    Ok((after, limit))
}

#[derive(Serialize)]
pub(super) struct Page<T> {
    pub(super) items: Vec<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) next_after: Option<Uuid>,
}

#[derive(Serialize)]
pub(super) struct AttributeEntry {
    id: Uuid,
    definition: Attribute,
}

#[derive(Serialize)]
pub(super) struct ClassEntry {
    id: Uuid,
    revision: i32,
    /// Articles classified under this revision.
    articles: i64,
    class: Class,
}

pub(super) async fn list_attributes(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    query: std::result::Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Page<AttributeEntry>>> {
    let (name, after, limit) = page_query(query)?;
    let (rows, next_after) = list(
        &collection(store.database(), ATTRIBUTES),
        scope,
        name.as_deref(),
        after,
        limit,
        attribute_visibility(&headers),
    )
    .await?;
    Ok(Json(Page {
        items: rows
            .into_iter()
            .map(|row| AttributeEntry {
                id: row.id,
                definition: row.body,
            })
            .collect(),
        next_after,
    }))
}

pub(super) async fn list_classes(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    query: std::result::Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Page<ClassEntry>>> {
    let (name, after, limit) = page_query(query)?;
    let (rows, next_after) = list(
        &collection(store.database(), CURRENT_CLASSES),
        scope,
        name.as_deref(),
        after,
        limit,
        AttributeVisibility::ALL,
    )
    .await?;
    let sizes = class_sizes(&store, scope, rows.iter().map(|row| row.id).collect()).await?;
    Ok(Json(Page {
        items: rows
            .into_iter()
            .map(|row| ClassEntry {
                id: row.id,
                revision: row.revision,
                articles: sizes
                    .get(&(row.id.to_string(), row.revision))
                    .copied()
                    .unwrap_or(0),
                class: row.body,
            })
            .collect(),
        next_after,
    }))
}
