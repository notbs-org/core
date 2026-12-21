//! `GET /v1/documents/admin/search-status`: whether search ranks by meaning or by keywords
//! only, and why. For administrators; no document text, model names or provider messages.
use super::embedding::{Embedder, Failure, Recent};
use crate::{
    http::{App, Reply, db_error, json},
    model::rfc3339,
};
use axum::{Extension, extract::State, http::StatusCode};
use nabs_identity::Scope;
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Embedding {
    On,
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    NotConfigured,
    InvalidConfiguration,
    /// The latest call found the model unreachable or too slow.
    Unreachable,
}

#[derive(Serialize)]
struct CallError {
    kind: Failure,
    at: String,
}

#[derive(Serialize)]
struct Passages {
    total: u64,
    with_embedding: u64,
}

#[derive(Serialize)]
struct Kind {
    /// The document category; null for documents without one.
    category: Option<String>,
    count: u64,
}

#[derive(Serialize)]
struct Failed {
    document_id: String,
    version: i64,
    at: String,
}

#[derive(Serialize)]
struct Indexing {
    /// Versions waiting to be indexed or being indexed now.
    pending: u64,
    /// Versions whose text could not be extracted after every attempt.
    failed: u64,
    /// The latest of those, newest first.
    errors: Vec<Failed>,
}

#[derive(Serialize)]
struct Storage {
    /// The object storage answered just now.
    reachable: bool,
    objects: u64,
    bytes: u64,
}

#[derive(Serialize)]
struct Status {
    embedding: Embedding,
    reason: Option<Reason>,
    /// Search currently ranks by keywords only: embeddings are off or no passage has one yet.
    keywords_only: bool,
    vector_size: Option<u16>,
    last_success_at: Option<String>,
    last_error: Option<CallError>,
    passages: Passages,
    documents: Vec<Kind>,
    indexing: Indexing,
    storage: Storage,
}

/// Off without a model, with an invalid configuration, or while the latest call failed to
/// reach it. A text the model refused does not switch embeddings off.
fn reason(configured: bool, invalid: bool, recent: Recent) -> Option<Reason> {
    if invalid {
        return Some(Reason::InvalidConfiguration);
    }
    if !configured {
        return Some(Reason::NotConfigured);
    }
    match (recent.failure, recent.success) {
        (Some((Failure::Unavailable, failed)), success)
            if success.is_none_or(|success| success < failed) =>
        {
            Some(Reason::Unreachable)
        }
        _ => None,
    }
}

pub(crate) async fn status(State(app): State<App>, Extension(scope): Extension<Scope>) -> Reply {
    let embedder = app.embedder.as_deref();
    let recent = embedder.map(Embedder::recent).unwrap_or_default();
    let reason = reason(embedder.is_some(), app.embedding_invalid, recent);
    let vector_size = embedder.and_then(Embedder::dimensions);
    let key = embedder
        .zip(vector_size)
        .map(|(embedder, size)| embedder.key_for(size.into()));
    let (total, with_embedding) = app
        .store
        .passage_counts(scope, key.as_deref())
        .await
        .map_err(db_error)?;
    let (kinds, backlog, stored, reachable) = tokio::join!(
        app.store.documents_by_category(scope),
        app.store.index_backlog(scope),
        app.store.stored_objects(scope),
        tokio::time::timeout(std::time::Duration::from_secs(5), app.storage.ping()),
    );
    let (kinds, (pending, failed, errors), (objects, bytes)) = (
        kinds.map_err(db_error)?,
        backlog.map_err(db_error)?,
        stored.map_err(db_error)?,
    );
    Ok(json(
        StatusCode::OK,
        &Status {
            embedding: if reason.is_none() {
                Embedding::On
            } else {
                Embedding::Off
            },
            reason,
            keywords_only: reason.is_some() || with_embedding == 0,
            vector_size,
            last_success_at: recent.success.map(rfc3339),
            last_error: recent.failure.map(|(kind, at)| CallError {
                kind,
                at: rfc3339(at),
            }),
            passages: Passages {
                total,
                with_embedding,
            },
            documents: kinds
                .into_iter()
                .map(|(category, count)| Kind { category, count })
                .collect(),
            indexing: Indexing {
                pending,
                failed,
                errors: errors
                    .into_iter()
                    .map(|job| Failed {
                        document_id: job.document_id,
                        version: job.version,
                        at: rfc3339(job.updated_at),
                    })
                    .collect(),
            },
            storage: Storage {
                reachable: matches!(reachable, Ok(Ok(()))),
                objects,
                bytes,
            },
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::DateTime;

    #[test]
    fn embeddings_are_off_while_the_latest_call_could_not_reach_the_model() {
        let at = |millis| DateTime::from_millis(millis);
        let recent = |success, failure| Recent { success, failure };
        assert_eq!(
            reason(false, true, Recent::default()),
            Some(Reason::InvalidConfiguration)
        );
        assert_eq!(
            reason(false, false, Recent::default()),
            Some(Reason::NotConfigured)
        );
        assert_eq!(reason(true, false, Recent::default()), None);
        let down = Some((Failure::Unavailable, at(2)));
        assert_eq!(
            reason(true, false, recent(Some(at(1)), down)),
            Some(Reason::Unreachable)
        );
        assert_eq!(
            reason(true, false, recent(None, down)),
            Some(Reason::Unreachable)
        );
        assert_eq!(reason(true, false, recent(Some(at(3)), down)), None);
        let refused = Some((Failure::Rejected, at(2)));
        assert_eq!(reason(true, false, recent(None, refused)), None);
    }
}
