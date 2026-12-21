//! Free tags on records. The owner of a record keeps its tags in its own database, in one
//! `record_tags` collection next to its records, and serves them with its reads. The company's
//! tag names and colors are Master data's vocabulary; owners accept any well-formed tag.

use axum::{
    Json,
    extract::rejection::JsonRejection,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use mongodb::{
    Collection, Database, IndexModel,
    bson::{Document, doc},
    options::IndexOptions,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, future::Future};
use uuid::Uuid;

/// At most this many tags on one record.
pub const MAX_TAGS: usize = 20;
/// At most this many characters in one tag.
pub const MAX_TAG_CHARS: usize = 40;
/// At most this many records in one change.
pub const MAX_IDS: usize = 100;
/// A tag filter reads at most this many tagged records of a kind.
pub const MAX_TAGGED: i64 = 1000;
const COLLECTION: &str = "record_tags";

/// The tag as it is kept: without a leading `#`, surrounding or repeated spaces. `None` if
/// it is empty, too long, or holds control characters, commas or `#`.
pub fn normalize(tag: &str) -> Option<String> {
    if tag.chars().any(char::is_control) {
        return None;
    }
    let tag = tag
        .trim()
        .trim_start_matches('#')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let chars = tag.chars().count();
    ((1..=MAX_TAG_CHARS).contains(&chars) && !tag.chars().any(|c| c == ',' || c == '#'))
        .then_some(tag)
}

/// Reads leave `tags` out for a record without tags, so they keep their
/// earlier shape; with `#[serde(skip_serializing_if = "nabs_record_tags::untagged")]`.
pub fn untagged(tags: &Option<Vec<String>>) -> bool {
    tags.as_ref().is_none_or(Vec::is_empty)
}

/// Tags match regardless of case.
pub fn key(tag: &str) -> String {
    tag.to_lowercase()
}

/// Adds and removes tags on up to [`MAX_IDS`] records of one kind.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TagChange {
    pub ids: Vec<String>,
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

impl TagChange {
    /// The change with normalized tags and unique ids, or why it is refused.
    pub fn validate(self) -> Result<Self, &'static str> {
        let mut ids: Vec<String> = Vec::with_capacity(self.ids.len());
        for id in self.ids {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        if ids.is_empty() || ids.len() > MAX_IDS || ids.iter().any(|id| id.len() > 64) {
            return Err("Name 1 to 100 records");
        }
        if self.add.is_empty() && self.remove.is_empty() {
            return Err("Name at least one tag to add or remove");
        }
        if self.add.len() > MAX_TAGS || self.remove.len() > MAX_TAGS {
            return Err("Add or remove at most 20 tags at once");
        }
        let add = self
            .add
            .iter()
            .map(|tag| normalize(tag))
            .collect::<Option<Vec<_>>>();
        let remove = self
            .remove
            .iter()
            .map(|tag| normalize(tag))
            .collect::<Option<Vec<_>>>();
        let (Some(add), Some(remove)) = (add, remove) else {
            return Err("A tag has 1 to 40 characters without line breaks, commas or a # inside");
        };
        Ok(Self { ids, add, remove })
    }
}

/// One record's tags after a change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Tagged {
    pub id: String,
    pub tags: Vec<String>,
}

#[derive(Serialize)]
struct Changed {
    items: Vec<Tagged>,
}

/// The tags of one kind of record (an owner may keep several kinds in one database).
#[derive(Clone)]
pub struct RecordTags {
    collection: Collection<Document>,
    kind: &'static str,
}

/// Applies `remove`, then `add`, to `tags`; the spelling already kept wins.
pub fn changed(tags: &[String], add: &[String], remove: &[String]) -> Vec<String> {
    let removed: Vec<String> = remove.iter().map(|tag| key(tag)).collect();
    let mut result: Vec<String> = tags
        .iter()
        .filter(|tag| !removed.contains(&key(tag)))
        .cloned()
        .collect();
    for tag in add {
        if !result.iter().any(|kept| key(kept) == key(tag)) {
            result.push(tag.clone());
        }
    }
    result
}

impl RecordTags {
    /// Opens the collection and makes sure its indexes exist.
    pub async fn open(database: &Database, kind: &'static str) -> mongodb::error::Result<Self> {
        let collection = database.collection::<Document>(COLLECTION);
        collection
            .create_indexes([
                IndexModel::builder()
                    .keys(doc! { "tenant_id": 1, "organization_id": 1, "kind": 1, "record_id": 1 })
                    .options(
                        IndexOptions::builder()
                            .name("record_tags_record_v1".to_owned())
                            .unique(true)
                            .build(),
                    )
                    .build(),
                IndexModel::builder()
                    .keys(doc! { "tenant_id": 1, "organization_id": 1, "kind": 1, "keys": 1 })
                    .options(
                        IndexOptions::builder()
                            .name("record_tags_keys_v1".to_owned())
                            .build(),
                    )
                    .build(),
            ])
            .await?;
        Ok(Self { collection, kind })
    }

    fn scope(&self, tenant: Uuid, organization: Uuid) -> Document {
        doc! {
            "tenant_id": tenant.to_string(),
            "organization_id": organization.to_string(),
            "kind": self.kind,
        }
    }

    /// The tags of the given records; records without tags are absent.
    pub async fn of<I, S>(
        &self,
        tenant: Uuid,
        organization: Uuid,
        ids: I,
    ) -> mongodb::error::Result<BTreeMap<String, Vec<String>>>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let ids: Vec<String> = ids.into_iter().map(Into::into).collect();
        let mut tags = BTreeMap::new();
        if ids.is_empty() {
            return Ok(tags);
        }
        let mut filter = self.scope(tenant, organization);
        filter.insert("record_id", doc! { "$in": ids });
        let mut cursor = self
            .collection
            .find(filter)
            .projection(doc! { "_id": 0, "record_id": 1, "tags": 1 })
            .await?;
        while cursor.advance().await? {
            let row = cursor.deserialize_current()?;
            if let Ok(id) = row.get_str("record_id") {
                tags.insert(id.to_owned(), strings(&row));
            }
        }
        Ok(tags)
    }

    /// The tags of one record, empty if it has none.
    pub async fn one(
        &self,
        tenant: Uuid,
        organization: Uuid,
        id: &str,
    ) -> mongodb::error::Result<Vec<String>> {
        Ok(self
            .of(tenant, organization, [id])
            .await?
            .remove(id)
            .unwrap_or_default())
    }

    /// The ids of the records carrying `tag` (any case), at most [`MAX_TAGGED`].
    pub async fn tagged(
        &self,
        tenant: Uuid,
        organization: Uuid,
        tag: &str,
    ) -> mongodb::error::Result<Vec<String>> {
        let mut filter = self.scope(tenant, organization);
        filter.insert("keys", key(tag.trim().trim_start_matches('#')));
        let mut cursor = self
            .collection
            .find(filter)
            .projection(doc! { "_id": 0, "record_id": 1 })
            .limit(MAX_TAGGED)
            .await?;
        let mut ids = Vec::new();
        while cursor.advance().await? {
            if let Ok(id) = cursor.deserialize_current()?.get_str("record_id") {
                ids.push(id.to_owned());
            }
        }
        Ok(ids)
    }

    /// Applies a validated change to records the owner found in the scope.
    pub async fn apply(
        &self,
        tenant: Uuid,
        organization: Uuid,
        change: &TagChange,
    ) -> Result<Vec<Tagged>, Refusal> {
        let current = self
            .of(tenant, organization, change.ids.iter().cloned())
            .await
            .map_err(Refusal::Database)?;
        let mut items = Vec::with_capacity(change.ids.len());
        for id in &change.ids {
            let before = current.get(id).map(Vec::as_slice).unwrap_or_default();
            let tags = changed(before, &change.add, &change.remove);
            if tags.len() > MAX_TAGS {
                return Err(Refusal::Invalid("A record carries at most 20 tags"));
            }
            items.push(Tagged {
                id: id.clone(),
                tags,
            });
        }
        for item in &items {
            let mut filter = self.scope(tenant, organization);
            filter.insert("record_id", &item.id);
            let result = if item.tags.is_empty() {
                self.collection.delete_one(filter).await.map(|_| ())
            } else {
                let keys: Vec<String> = item.tags.iter().map(|tag| key(tag)).collect();
                self.collection
                    .update_one(
                        filter,
                        doc! { "$set": { "tags": &item.tags, "keys": keys } },
                    )
                    .upsert(true)
                    .await
                    .map(|_| ())
            };
            result.map_err(Refusal::Database)?;
        }
        Ok(items)
    }
}

fn strings(row: &Document) -> Vec<String> {
    row.get_array("tags")
        .map(|tags| {
            tags.iter()
                .filter_map(|tag| tag.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Why a change was not applied.
#[derive(Debug)]
pub enum Refusal {
    Invalid(&'static str),
    NotFound,
    Database(mongodb::error::Error),
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let (status, detail) = match self {
            Self::Invalid(detail) => (StatusCode::UNPROCESSABLE_ENTITY, detail),
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                "A named record does not exist in this scope",
            ),
            Self::Database(_) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Tags are unavailable right now",
            ),
        };
        nabs_owner_http::problem::Problem::new(status)
            .with_detail(detail)
            .into_response()
    }
}

/// The owner's handler for `POST …:tag`: validates the change, lets `known` say which of the
/// named ids exist in the scope, then applies it to all of them or none.
pub async fn tag<F, Fut>(
    tags: &RecordTags,
    tenant: Uuid,
    organization: Uuid,
    body: Result<Json<TagChange>, JsonRejection>,
    known: F,
) -> Response
where
    F: FnOnce(Vec<String>) -> Fut,
    Fut: Future<Output = mongodb::error::Result<Vec<String>>>,
{
    let change = match body {
        Ok(Json(change)) => change,
        Err(rejection) => {
            return nabs_owner_http::problem::Problem::new(rejection.status())
                .with_detail("Invalid JSON request")
                .into_response();
        }
    };
    let change = match change.validate() {
        Ok(change) => change,
        Err(detail) => return Refusal::Invalid(detail).into_response(),
    };
    let found = match known(change.ids.clone()).await {
        Ok(found) => found,
        Err(error) => return Refusal::Database(error).into_response(),
    };
    if change.ids.iter().any(|id| !found.contains(id)) {
        return Refusal::NotFound.into_response();
    }
    match tags.apply(tenant, organization, &change).await {
        Ok(items) => Json(Changed { items }).into_response(),
        Err(refusal) => refusal.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_tags() {
        assert_eq!(
            normalize("  #Ersatz   teil "),
            Some("Ersatz teil".to_owned())
        );
        assert_eq!(
            normalize("Sicherheitsteil"),
            Some("Sicherheitsteil".to_owned())
        );
        for refused in ["", " # ", "a,b", "a#b", "line\nbreak", &"x".repeat(41)] {
            assert_eq!(normalize(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn changes_keep_the_first_spelling_and_ignore_case() {
        let tags = vec!["Ersatzteil".to_owned(), "Schnelldreher".to_owned()];
        assert_eq!(
            changed(
                &tags,
                &["ersatzteil".to_owned(), "Neu".to_owned()],
                &["SCHNELLDREHER".to_owned()]
            ),
            vec!["Ersatzteil".to_owned(), "Neu".to_owned()]
        );
    }

    #[test]
    fn validates_changes() {
        let change: TagChange =
            serde_json::from_value(serde_json::json!({ "ids": ["a", "a"], "add": ["#Neu "] }))
                .expect("change");
        let change = change.validate().expect("valid");
        assert_eq!(change.ids, vec!["a".to_owned()]);
        assert_eq!(change.add, vec!["Neu".to_owned()]);
        for invalid in [
            serde_json::json!({ "ids": [], "add": ["Neu"] }),
            serde_json::json!({ "ids": ["a"] }),
            serde_json::json!({ "ids": ["a"], "add": ["a,b"] }),
        ] {
            let change: TagChange = serde_json::from_value(invalid).expect("change");
            assert!(change.validate().is_err());
        }
    }
}
