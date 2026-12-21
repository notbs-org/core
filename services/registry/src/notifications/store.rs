use super::{Advance, DEADLINE, PersonalState, UNAVAILABLE, canonical_id};
use axum::http::StatusCode;
use futures_util::TryStreamExt;
use mongodb::{
    Collection, Database, IndexModel,
    bson::{self, DateTime, Document, doc},
    error::{Error, ErrorKind, WriteFailure},
    options::{CollectionOptions, IndexOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use std::{collections::BTreeMap, future::IntoFuture, time::Duration};
use tokio::time::timeout;
use uuid::Uuid;

const STATE: &str = "workspace_inbox_personal_v1";
pub(super) const COUNT_LIMIT: usize = 1_000;
pub(super) const RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Clone)]
pub(super) struct Store {
    personal: Collection<Document>,
}

pub(super) struct Position {
    expires_at: DateTime,
    message_id: String,
}

impl Position {
    pub fn parse(cursor: &str) -> Result<Self, StatusCode> {
        let invalid = StatusCode::BAD_REQUEST;
        if cursor.len() > 64 {
            return Err(invalid);
        }
        let (millis, id) = cursor.split_once(':').ok_or(invalid)?;
        let timestamp: i64 = millis.parse().map_err(|_| invalid)?;
        if timestamp <= 0 || timestamp.to_string() != millis {
            return Err(invalid);
        }
        Ok(Self {
            expires_at: DateTime::from_millis(timestamp),
            message_id: canonical_id(id)?.to_string(),
        })
    }

    /// Whether `key` comes after this position (newest first).
    pub fn before(&self, key: &Key) -> bool {
        (key.expires_at, key.id.as_str()) < (self.expires_at.timestamp_millis(), &*self.message_id)
    }
}

/// The inbox order of an entry: when it leaves the inbox, then its id (both descending).
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Key {
    expires_at: i64,
    id: String,
}

impl Key {
    pub fn new(expires_at: DateTime, id: Uuid) -> Self {
        Self {
            expires_at: expires_at.timestamp_millis(),
            id: id.to_string(),
        }
    }

    pub fn encode(&self) -> String {
        format!("{}:{}", self.expires_at, self.id)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    fn expires(&self) -> DateTime {
        DateTime::from_millis(self.expires_at)
    }
}

pub(super) async fn db<T>(
    work: impl IntoFuture<Output = mongodb::error::Result<T>>,
) -> mongodb::error::Result<T> {
    timeout(DEADLINE, work.into_future())
        .await
        .map_err(|_| Error::custom("Workspace inbox store timeout"))?
}

fn unavailable(_: Error) -> StatusCode {
    tracing::warn!(event = "workspace_inbox_store_unavailable");
    UNAVAILABLE
}

fn duplicate(error: &Error) -> bool {
    matches!(
        error.kind.as_ref(),
        ErrorKind::Write(WriteFailure::WriteError(error)) if error.code == 11000
    )
}

fn scope_filter(scope: Scope) -> Document {
    doc! { "tenantId": scope.tenant.to_string(), "organizationId": scope.organization.to_string() }
}

// Field order is significant for equality on composite Mongo _ids. Use this same
// shape in the personal update and the actor-restricted aggregate join.
fn personal_key(scope: Scope, message_id: &str, expires_at: impl Into<bson::Bson>) -> Document {
    let mut key = scope_filter(scope);
    key.insert("actorId", scope.actor.to_string());
    key.insert("messageId", message_id);
    key.insert("expiresAt", expires_at);
    key
}

impl Store {
    pub fn new(database: &Database) -> Self {
        let options = CollectionOptions::builder()
            .read_concern(ReadConcern::majority())
            .write_concern(WriteConcern::majority())
            .build();
        Self {
            personal: database.collection_with_options(STATE, options),
        }
    }

    /// The personal state is forgotten when its entry leaves the inbox.
    pub async fn initialize(&self) -> mongodb::error::Result<()> {
        let ttl = IndexModel::builder()
            .keys(doc! { "expiresAt": 1 })
            .options(IndexOptions::builder().expire_after(Duration::ZERO).build())
            .build();
        db(self.personal.create_index(ttl)).await?;
        Ok(())
    }

    /// The caller's state of derived entries that is not unread, by id.
    pub async fn states(
        &self,
        scope: Scope,
        keys: impl Iterator<Item = &Key>,
    ) -> Result<BTreeMap<String, PersonalState>, StatusCode> {
        let ids: Vec<Document> = keys
            .map(|key| personal_key(scope, &key.id, key.expires()))
            .collect();
        if ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let rows: Vec<Document> = db(async {
            self.personal
                .find(doc! { "_id": { "$in": ids } })
                .max_time(DEADLINE)
                .await?
                .try_collect()
                .await
        })
        .await
        .map_err(unavailable)?;
        rows.into_iter()
            .map(|row| {
                let id = row
                    .get_document("_id")
                    .and_then(|key| key.get_str("messageId"))
                    .map_err(|_| UNAVAILABLE)?
                    .to_owned();
                let state =
                    PersonalState::try_from(row.get_i32("state").map_err(|_| UNAVAILABLE)?)?;
                Ok((id, state))
            })
            .filter(|row| !matches!(row, Ok((_, PersonalState::Unread))))
            .collect()
    }

    /// Advances the caller's state of one entry; it is forgotten when the entry expires.
    pub async fn mark(
        &self,
        scope: Scope,
        message_id: &str,
        expires_at: DateTime,
        state: Advance,
    ) -> Result<(), StatusCode> {
        let key = doc! { "_id": personal_key(scope, message_id, expires_at) };
        let change = doc! {
            "$max": { "state": state as i32 },
            "$setOnInsert": { "expiresAt": expires_at },
        };
        match db(self
            .personal
            .update_one(key.clone(), change.clone())
            .upsert(true))
        .await
        {
            Err(error) if duplicate(&error) => {
                db(self.personal.update_one(key, change))
                    .await
                    .map_err(unavailable)?;
            }
            result => {
                result.map_err(unavailable)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_continues_after_its_entry_newest_first() {
        let id = |n| Uuid::from_u128(n);
        let at = DateTime::from_millis(1_000);
        let cursor = Position::parse(&Key::new(at, id(5)).encode()).unwrap();
        assert!(cursor.before(&Key::new(at, id(4))));
        assert!(cursor.before(&Key::new(DateTime::from_millis(999), id(9))));
        assert!(!cursor.before(&Key::new(at, id(5))));
        assert!(!cursor.before(&Key::new(DateTime::from_millis(1_001), id(1))));
    }
}
