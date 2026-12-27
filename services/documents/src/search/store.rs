//! Search records and their MongoDB access (collections `document_index_jobs`
//! and `document_chunks`). Chunks hold extracted text and, when an embedding
//! model is configured, a vector tagged with the model's key.
use crate::{
    model::{DocumentRecord, VersionRecord, scoped},
    store::{Store, index},
};
use mongodb::{
    IndexModel,
    bson::{Binary, Bson, DateTime, Document, doc, spec::BinarySubtype},
    options::{IndexOptions, ReturnDocument},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub(crate) const PENDING: &str = "pending";
pub(crate) const RUNNING: &str = "running";
pub(crate) const DONE: &str = "done";
pub(crate) const FAILED: &str = "failed";

/// How texts are read. After a change every document is read once more in the background.
const READER: i32 = 2;

/// One version waiting to be indexed. Its `_id` is the version's `_id`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct IndexJob {
    #[serde(rename = "_id")]
    pub(crate) id: String,
    pub(crate) tenant_id: String,
    pub(crate) organization_id: String,
    pub(crate) document_id: String,
    pub(crate) version: i64,
    pub(crate) state: String,
    pub(crate) attempts: i32,
    pub(crate) due_at: DateTime,
    pub(crate) claim_until: Option<DateTime>,
    pub(crate) outcome: Option<String>,
    pub(crate) chunks: Option<i32>,
    pub(crate) updated_at: DateTime,
    #[serde(default)]
    reader: i32,
}

impl IndexJob {
    pub(crate) fn for_version(version: &VersionRecord) -> Self {
        let now = DateTime::now();
        Self {
            id: version.id.clone(),
            tenant_id: version.tenant_id.clone(),
            organization_id: version.organization_id.clone(),
            document_id: version.document_id.clone(),
            version: version.version,
            state: PENDING.into(),
            attempts: 0,
            due_at: now,
            claim_until: None,
            outcome: None,
            chunks: None,
            updated_at: now,
            reader: READER,
        }
    }

    fn owner(&self) -> Document {
        doc! { "tenant_id": &self.tenant_id, "organization_id": &self.organization_id }
    }
}

/// A passage of a version's text, with its page when the format has pages.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ChunkRecord {
    #[serde(rename = "_id")]
    pub(crate) id: String,
    pub(crate) tenant_id: String,
    pub(crate) organization_id: String,
    pub(crate) document_id: String,
    pub(crate) version: i64,
    pub(crate) ordinal: i32,
    pub(crate) page: Option<i32>,
    pub(crate) text: String,
    pub(crate) indexed_at: DateTime,
    /// The embedding configuration the vector was made with. A chunk whose key
    /// differs from the configured one is (re-)embedded in the background.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) embedding_key: Option<String>,
    /// Little-endian `f32` values; absent when the model could not embed the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) vector: Option<Binary>,
    /// MongoDB text score of a keyword candidate; never stored.
    #[serde(default, skip_serializing)]
    pub(crate) score: Option<f64>,
}

impl ChunkRecord {
    pub(crate) fn values(&self) -> Option<Vec<f32>> {
        let bytes = &self.vector.as_ref()?.bytes;
        let (values, rest) = bytes.as_chunks::<4>();
        rest.is_empty()
            .then(|| values.iter().copied().map(f32::from_le_bytes).collect())
    }
}

pub(crate) fn binary(values: &[f32]) -> Binary {
    Binary {
        subtype: BinarySubtype::Generic,
        bytes: values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect(),
    }
}

async fn collect<T: serde::de::DeserializeOwned + Send + Sync>(
    mut cursor: mongodb::Cursor<T>,
) -> mongodb::error::Result<Vec<T>> {
    let mut items = Vec::new();
    while cursor.advance().await? {
        items.push(cursor.deserialize_current()?);
    }
    Ok(items)
}

impl Store {
    pub(crate) async fn ensure_search_indexes(&self) -> mongodb::error::Result<()> {
        self.index_jobs
            .create_index(index(
                doc! { "state": 1, "due_at": 1 },
                false,
                "index_jobs_due_v1",
            ))
            .await?;
        let scope = doc! { "tenant_id": 1, "organization_id": 1 };
        let mut by_document = scope.clone();
        by_document.extend(doc! { "document_id": 1, "version": 1 });
        let mut recent = scope.clone();
        recent.extend(doc! { "embedding_key": 1, "indexed_at": -1 });
        let mut text = scope;
        text.insert("text", "text");
        self.chunks
            .create_indexes([
                index(by_document, false, "chunks_document_v1"),
                index(recent, false, "chunks_recent_v1"),
                index(doc! { "embedding_key": 1 }, false, "chunks_embedding_v1"),
                // Language-neutral words: no stemming or stop words, so German and
                // English documents are matched alike.
                IndexModel::builder()
                    .keys(text)
                    .options(
                        IndexOptions::builder()
                            .name("chunks_text_v1".to_owned())
                            .default_language("none".to_owned())
                            .build(),
                    )
                    .build(),
            ])
            .await?;
        self.index_jobs
            .update_many(
                doc! { "state": { "$in": [DONE, FAILED] }, "reader": { "$ne": READER } },
                doc! { "$set": {
                    "state": PENDING, "reader": READER, "attempts": 0, "due_at": DateTime::now(),
                } },
            )
            .await?;
        Ok(())
    }

    /// Take one due job, or one whose claim lapsed after a crash.
    pub(crate) async fn claim_index_job(
        &self,
        claim: Duration,
    ) -> mongodb::error::Result<Option<IndexJob>> {
        let now = DateTime::now();
        let until = DateTime::from_millis(now.timestamp_millis() + claim.as_millis() as i64);
        self.index_jobs
            .find_one_and_update(
                doc! { "$or": [
                    { "state": PENDING, "due_at": { "$lte": now } },
                    { "state": RUNNING, "claim_until": { "$lt": now } },
                ] },
                doc! {
                    "$set": { "state": RUNNING, "claim_until": until, "updated_at": now },
                    "$inc": { "attempts": 1 },
                },
            )
            .sort(doc! { "due_at": 1 })
            .return_document(ReturnDocument::After)
            .await
    }

    /// Record the result of a claimed job; a lapsed claim taken over by another run is left alone.
    pub(crate) async fn settle_index_job(
        &self,
        job: &IndexJob,
        state: &str,
        outcome: &str,
        chunks: Option<i32>,
        due_at: DateTime,
    ) -> mongodb::error::Result<()> {
        let mut filter = job.owner();
        filter.extend(doc! { "_id": &job.id, "state": RUNNING, "claim_until": job.claim_until });
        self.index_jobs
            .update_one(
                filter,
                doc! { "$set": {
                    "state": state, "outcome": outcome, "chunks": chunks,
                    "due_at": due_at, "claim_until": Bson::Null, "updated_at": DateTime::now(),
                } },
            )
            .await
            .map(drop)
    }

    pub(crate) async fn indexed_version(
        &self,
        job: &IndexJob,
    ) -> mongodb::error::Result<Option<(DocumentRecord, VersionRecord)>> {
        let mut filter = job.owner();
        filter.insert("_id", &job.document_id);
        let Some(document) = self.documents.find_one(filter).await? else {
            return Ok(None);
        };
        let mut filter = job.owner();
        filter.extend(doc! { "document_id": &job.document_id, "version": job.version });
        Ok(self
            .versions
            .find_one(filter)
            .await?
            .map(|version| (document, version)))
    }

    /// Replace the passages of a document with those of `job`'s version.
    /// Older versions' passages go; a newer version's are kept.
    pub(crate) async fn replace_chunks(
        &self,
        job: &IndexJob,
        chunks: &[ChunkRecord],
    ) -> mongodb::error::Result<()> {
        let mut filter = job.owner();
        filter.extend(doc! { "document_id": &job.document_id, "version": { "$lte": job.version } });
        self.chunks.delete_many(filter).await?;
        if !chunks.is_empty() {
            self.chunks.insert_many(chunks).await?;
        }
        Ok(())
    }

    pub(crate) async fn chunks_to_embed(
        &self,
        key: &str,
        limit: i64,
    ) -> mongodb::error::Result<Vec<ChunkRecord>> {
        let cursor = self
            .chunks
            .find(doc! { "embedding_key": { "$ne": key } })
            .limit(limit)
            .await?;
        collect(cursor).await
    }

    /// Store a vector (or the absence of one) for the text the chunk still has.
    pub(crate) async fn set_embedding(
        &self,
        chunk: &ChunkRecord,
        key: &str,
        values: Option<&[f32]>,
    ) -> mongodb::error::Result<()> {
        let vector = values.map_or(Bson::Null, |values| Bson::Binary(binary(values)));
        self.chunks
            .update_one(
                doc! {
                    "_id": &chunk.id, "tenant_id": &chunk.tenant_id,
                    "organization_id": &chunk.organization_id, "indexed_at": chunk.indexed_at,
                },
                doc! { "$set": { "embedding_key": key, "vector": vector } },
            )
            .await
            .map(drop)
    }

    pub(crate) async fn keyword_candidates(
        &self,
        scope: Scope,
        search: &str,
        limit: i64,
    ) -> mongodb::error::Result<Vec<ChunkRecord>> {
        let mut filter = scoped(scope);
        filter.insert("$text", doc! { "$search": search });
        let cursor = self
            .chunks
            .find(filter)
            .projection(doc! { "score": { "$meta": "textScore" } })
            .sort(doc! { "score": { "$meta": "textScore" } })
            .limit(limit)
            .max_time(Duration::from_secs(5))
            .await?;
        collect(cursor).await
    }

    /// The scope's passages, and of those the ones with a vector of the given model.
    pub(crate) async fn passage_counts(
        &self,
        scope: Scope,
        key: Option<&str>,
    ) -> mongodb::error::Result<(u64, u64)> {
        let total = self.chunks.count_documents(scoped(scope)).await?;
        let Some(key) = key else {
            return Ok((total, 0));
        };
        let mut filter = scoped(scope);
        filter.extend(doc! { "embedding_key": key, "vector": { "$type": "binData" } });
        Ok((total, self.chunks.count_documents(filter).await?))
    }

    /// Documents of the scope per category (`None`: without one), most first.
    pub(crate) async fn documents_by_category(
        &self,
        scope: Scope,
    ) -> mongodb::error::Result<Vec<(Option<String>, u64)>> {
        let mut cursor = self
            .documents
            .aggregate([
                doc! { "$match": scoped(scope) },
                doc! { "$group": { "_id": "$category", "count": { "$sum": 1 } } },
                doc! { "$sort": { "count": -1, "_id": 1 } },
                doc! { "$limit": 50 },
            ])
            .max_time(Duration::from_secs(5))
            .await?;
        let mut kinds = Vec::new();
        while cursor.advance().await? {
            let row = cursor.deserialize_current()?;
            let count = match row.get("count") {
                Some(Bson::Int32(count)) => u64::try_from(*count).unwrap_or_default(),
                Some(Bson::Int64(count)) => u64::try_from(*count).unwrap_or_default(),
                _ => 0,
            };
            kinds.push((row.get_str("_id").ok().map(str::to_owned), count));
        }
        Ok(kinds)
    }

    /// Index jobs of the scope still waiting, and the latest ones that failed for good.
    pub(crate) async fn index_backlog(
        &self,
        scope: Scope,
    ) -> mongodb::error::Result<(u64, u64, Vec<IndexJob>)> {
        let state = |state: &str| {
            let mut filter = scoped(scope);
            filter.insert("state", state);
            filter
        };
        let mut waiting = scoped(scope);
        waiting.insert("state", doc! { "$in": [PENDING, RUNNING] });
        let pending = self.index_jobs.count_documents(waiting).await?;
        let failed = self.index_jobs.count_documents(state(FAILED)).await?;
        let cursor = self
            .index_jobs
            .find(state(FAILED))
            .sort(doc! { "updated_at": -1 })
            .limit(20)
            .max_time(Duration::from_secs(5))
            .await?;
        Ok((pending, failed, collect(cursor).await?))
    }

    /// Stored objects of the scope (document versions and received or sent mail with their
    /// attachments) and their bytes, as recorded when they were written.
    pub(crate) async fn stored_objects(&self, scope: Scope) -> mongodb::error::Result<(u64, u64)> {
        let mut objects = 0;
        let mut bytes = 0;
        for collection in ["document_versions", "mail_messages"] {
            let mut filter = scoped(scope);
            filter.insert("storage_key", doc! { "$type": "string", "$ne": "" });
            let mut cursor = self
                .database
                .collection::<Document>(collection)
                .aggregate([
                    doc! { "$match": filter },
                    doc! { "$group": { "_id": Bson::Null, "objects": { "$sum": 1 }, "bytes": { "$sum": "$size_bytes" } } },
                ])
                .max_time(Duration::from_secs(5))
                .await?;
            if cursor.advance().await? {
                let row = cursor.deserialize_current()?;
                let number = |key: &str| match row.get(key) {
                    Some(Bson::Int32(value)) => u64::try_from(*value).unwrap_or_default(),
                    Some(Bson::Int64(value)) => u64::try_from(*value).unwrap_or_default(),
                    Some(Bson::Double(value)) if *value >= 0.0 => *value as u64,
                    _ => 0,
                };
                objects += number("objects");
                bytes += number("bytes");
            }
        }
        Ok((objects, bytes))
    }

    /// The most recently indexed passages that have a vector of the given model.
    pub(crate) async fn vector_candidates(
        &self,
        scope: Scope,
        key: &str,
        limit: i64,
    ) -> mongodb::error::Result<Vec<ChunkRecord>> {
        let mut filter = scoped(scope);
        filter.extend(doc! { "embedding_key": key, "vector": { "$type": "binData" } });
        let cursor = self
            .chunks
            .find(filter)
            .sort(doc! { "indexed_at": -1 })
            .limit(limit)
            .max_time(Duration::from_secs(5))
            .await?;
        collect(cursor).await
    }

    pub(crate) async fn documents_by_id(
        &self,
        scope: Scope,
        ids: &[String],
    ) -> mongodb::error::Result<Vec<DocumentRecord>> {
        let mut filter = scoped(scope);
        filter.insert("_id", doc! { "$in": ids });
        let cursor = self.documents.find(filter).await?;
        collect(cursor).await
    }
}
