//! The company's tag vocabulary (names and colors, offered while tagging) and tagging of
//! Articles and partners. Owners of other records keep their tags themselves; they accept any
//! well-formed tag, so the vocabulary only suggests and colors.
use crate::{
    domain::Scope,
    http::{authorize, problem, unavailable},
    store::Store,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use mongodb::{
    Collection, Database, IndexModel,
    bson::{Document, doc},
    options::IndexOptions,
};
use nabs_identity::Auth;
use nabs_record_tags::TagChange;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

const READ: &str = "master-data.tag.read";
const DEFINE: &str = "master-data.tag.define";
pub(crate) const TAG_ASSIGN: &str = "master-data.tag.assign";
const MAX_VOCABULARY: i64 = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Color {
    Gray,
    Red,
    Orange,
    Amber,
    Green,
    Teal,
    Blue,
    Violet,
    Pink,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    key: String,
    name: String,
    color: Option<Color>,
}

#[derive(Serialize)]
struct Tag {
    name: String,
    color: Option<Color>,
}

#[derive(Serialize)]
struct Vocabulary {
    items: Vec<Tag>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Define {
    #[serde(default)]
    color: Option<Color>,
}

fn collection(database: &Database) -> Collection<Entry> {
    database.collection("tag_vocabulary")
}

pub(crate) async fn ensure_index(database: &Database) -> mongodb::error::Result<()> {
    collection(database)
        .create_index(
            IndexModel::builder()
                .keys(doc! { "tenant_id": 1, "organization_id": 1, "key": 1 })
                .options(
                    IndexOptions::builder()
                        .name("tag_vocabulary_key_v1".to_owned())
                        .unique(true)
                        .build(),
                )
                .build(),
        )
        .await?;
    Ok(())
}

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    let layer = |permission: &'static str| {
        middleware::from_fn_with_state((auth.clone(), permission), authorize)
    };
    Router::new()
        .route("/v1/tags", get(list).layer(layer(READ)))
        .route(
            "/v1/tags/{name}",
            put(define).delete(remove).layer(layer(DEFINE)),
        )
        .route(
            "/v1/articles:tag",
            post(tag_articles).layer(layer(TAG_ASSIGN)),
        )
        .route(
            "/v1/partners:tag",
            post(tag_partners).layer(layer(TAG_ASSIGN)),
        )
}

fn scoped(scope: Scope) -> Document {
    Store::scope_selector(scope)
}

/// Whether an Article carries the tag or the company's list names it.
pub(crate) async fn known(store: &Store, scope: Scope, tag: &str) -> mongodb::error::Result<bool> {
    let mut entry = scoped(scope);
    entry.insert("key", nabs_record_tags::key(tag));
    if collection(store.database())
        .find_one(entry)
        .await?
        .is_some()
    {
        return Ok(true);
    }
    let tags = store.article_tags();
    let carrying = tags.tagged(scope.tenant, scope.organization, tag).await?;
    Ok(!carrying.is_empty())
}

async fn list(State(store): State<Store>, Extension(scope): Extension<Scope>) -> Response {
    let read = async {
        let mut cursor = collection(store.database())
            .find(scoped(scope))
            .sort(doc! { "key": 1 })
            .limit(MAX_VOCABULARY)
            .max_time(Duration::from_secs(2))
            .await?;
        let mut items = Vec::new();
        while cursor.advance().await? {
            let entry = cursor.deserialize_current()?;
            items.push(Tag {
                name: entry.name,
                color: entry.color,
            });
        }
        mongodb::error::Result::Ok(items)
    };
    match read.await {
        Ok(items) => Json(Vocabulary { items }).into_response(),
        Err(error) => unavailable("list_tags", error),
    }
}

async fn define(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(name): Path<String>,
    body: Result<Json<Define>, JsonRejection>,
) -> Response {
    let Json(command) = match body {
        Ok(body) => body,
        Err(rejection) => return problem(rejection.status(), "Invalid JSON request"),
    };
    let Some(name) = nabs_record_tags::normalize(&name) else {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "A tag has 1 to 40 characters without line breaks, commas or a # inside",
        );
    };
    let mut filter = scoped(scope);
    filter.insert("key", nabs_record_tags::key(&name));
    let color = match command.color {
        Some(color) => mongodb::bson::to_bson(&color).unwrap_or_default(),
        None => mongodb::bson::Bson::Null,
    };
    let entries = collection(store.database());
    let count = entries.count_documents(scoped(scope)).await;
    match count {
        Ok(count) if count >= MAX_VOCABULARY as u64 => {
            let known = entries.find_one(filter.clone()).await;
            if !matches!(known, Ok(Some(_))) {
                return problem(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "A company keeps at most 500 tags",
                );
            }
        }
        Ok(_) => {}
        Err(error) => return unavailable("define_tag", error),
    }
    match entries
        .update_one(filter, doc! { "$set": { "name": &name, "color": color } })
        .upsert(true)
        .await
    {
        Ok(_) => Json(Tag {
            name,
            color: command.color,
        })
        .into_response(),
        Err(error) => unavailable("define_tag", error),
    }
}

async fn remove(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(name): Path<String>,
) -> Response {
    let mut filter = scoped(scope);
    filter.insert(
        "key",
        nabs_record_tags::key(name.trim().trim_start_matches('#')),
    );
    match collection(store.database()).delete_one(filter).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => unavailable("remove_tag", error),
    }
}

async fn tag_articles(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    body: Result<Json<TagChange>, JsonRejection>,
) -> Response {
    nabs_record_tags::tag(
        store.article_tags(),
        scope.tenant,
        scope.organization,
        body,
        |ids| store.existing_articles(scope, ids),
    )
    .await
}

async fn tag_partners(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    body: Result<Json<TagChange>, JsonRejection>,
) -> Response {
    nabs_record_tags::tag(
        store.partner_tags(),
        scope.tenant,
        scope.organization,
        body,
        |ids| crate::partners::existing(store.database(), scope, ids),
    )
    .await
}
