//! MongoDB persistence for the Documents service (database `documents`).
//!
//! Every query carries tenant and organization from the verified credential.
//! Versions have no update path; uploads and documents change only through
//! conditional updates so concurrent requests cannot both win.
use crate::model::{
    ABANDONED, AuditRecord, BUILT_IN_CATEGORIES, CLEANED, CategoryRecord, DocumentRecord,
    GrantRecord, Link, MAX_CATEGORIES, REJECTED, RELEASED, STAGED, STORED, UploadRecord,
    VersionRecord, WRITING, built_in_category, scoped, search_terms,
};
use crate::search::{ChunkRecord, IndexJob};
use mongodb::{
    Client, Collection, Database, IndexModel,
    bson::{Bson, DateTime, Document, doc},
    error::{Error, ErrorKind, WriteFailure},
    options::{ClientOptions, IndexOptions, ReturnDocument},
};
use nabs_identity::Scope;
use nabs_service_runtime::mongo;
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

const TRANSACTION_ATTEMPTS: usize = 3;
const RELEASE_ATTEMPTS: u32 = 6;
const RELEASE_BACKOFF: std::time::Duration = std::time::Duration::from_millis(25);

#[derive(Clone)]
pub(crate) struct Store {
    pub(crate) database: Database,
    pub(crate) documents: Collection<DocumentRecord>,
    pub(crate) versions: Collection<VersionRecord>,
    uploads: Collection<UploadRecord>,
    categories: Collection<CategoryRecord>,
    grants: Collection<GrantRecord>,
    audit: Collection<AuditRecord>,
    directory_cursors: Collection<Document>,
    pub(crate) index_jobs: Collection<IndexJob>,
    pub(crate) chunks: Collection<ChunkRecord>,
    pub(crate) tags: nabs_record_tags::RecordTags,
    ping: Arc<mongo::Ping>,
}

pub(crate) fn is_duplicate(error: &Error) -> bool {
    matches!(error.kind.as_ref(), ErrorKind::Write(WriteFailure::WriteError(e)) if e.code == 11000)
}

pub(crate) enum Release {
    Released(Box<DocumentRecord>),
    /// The upload is no longer `stored` and unexpired for this actor.
    NotStored,
    /// The document changed after its references were authorized.
    Changed,
}

#[derive(Clone, Copy)]
pub(crate) enum ReleaseDocument<'a> {
    New(&'a DocumentRecord),
    Existing(&'a DocumentRecord),
}

#[derive(Serialize, Deserialize)]
pub(crate) struct DirectoryPosition {
    pub(crate) key: Bson,
    pub(crate) id: String,
}

pub(crate) fn index(keys: Document, unique: bool, name: &str) -> IndexModel {
    IndexModel::builder()
        .keys(keys)
        .options(
            IndexOptions::builder()
                .unique(unique)
                .name(name.to_owned())
                .build(),
        )
        .build()
}

fn upload_filter(scope: Scope, id: &str) -> Document {
    let mut filter = scoped(scope);
    filter.insert("_id", id);
    filter.insert("actor_id", scope.actor.to_string());
    filter
}

impl Store {
    pub(crate) async fn open(uri: &str) -> mongodb::error::Result<Self> {
        let mut options = ClientOptions::parse(uri).await?;
        options.server_selection_timeout = Some(Duration::from_secs(5));
        let database = Client::with_options(options)?.database("documents");
        let tags = nabs_record_tags::RecordTags::open(&database, "document").await?;
        let store = Self {
            tags,
            documents: database.collection("documents"),
            versions: database.collection("document_versions"),
            uploads: database.collection("document_uploads"),
            categories: database.collection("document_categories"),
            grants: database.collection("download_grants"),
            audit: database.collection("document_audit"),
            directory_cursors: database.collection("document_directory_cursors"),
            index_jobs: database.collection("document_index_jobs"),
            chunks: database.collection("document_chunks"),
            ping: Arc::new(mongo::Ping::new(database.clone())),
            database,
        };
        store.ensure_indexes().await?;
        store.ensure_search_indexes().await?;
        Ok(store)
    }

    async fn ensure_indexes(&self) -> mongodb::error::Result<()> {
        let scope = |extra: Document| {
            let mut keys = doc! { "tenant_id": 1, "organization_id": 1 };
            keys.extend(extra);
            keys
        };
        self.documents
            .create_indexes([
                index(
                    scope(doc! { "updated_at": -1, "_id": -1 }),
                    false,
                    "documents_updated_v1",
                ),
                index(
                    scope(doc! { "created_at": -1, "_id": -1 }),
                    false,
                    "documents_created_v1",
                ),
                index(
                    scope(doc! { "title_key": 1, "_id": 1 }),
                    false,
                    "documents_title_v1",
                ),
                index(
                    scope(doc! { "search_terms": 1 }),
                    false,
                    "documents_terms_v1",
                ),
                index(
                    scope(doc! { "link_keys": 1, "updated_at": -1 }),
                    false,
                    "documents_links_v1",
                ),
                index(
                    scope(doc! { "category": 1, "updated_at": -1 }),
                    false,
                    "documents_category_v1",
                ),
            ])
            .await?;
        self.versions
            .create_index(index(
                scope(doc! { "document_id": 1, "version": 1 }),
                true,
                "versions_document_version_v1",
            ))
            .await?;
        self.uploads
            .create_indexes([
                index(
                    scope(doc! { "actor_id": 1, "command_id": 1 }),
                    true,
                    "uploads_command_v1",
                ),
                index(
                    doc! { "state": 1, "expires_at": 1 },
                    false,
                    "uploads_sweep_v1",
                ),
                index(
                    doc! { "state": 1, "first_delete_at": 1 },
                    false,
                    "uploads_first_delete_v1",
                ),
                index(
                    doc! { "state": 1, "cleanup_checked_at": 1 },
                    false,
                    "uploads_cleanup_recheck_v1",
                ),
                IndexModel::builder()
                    .keys(doc! { "cleanup_checked_at": 1 })
                    .options(
                        IndexOptions::builder()
                            .name("uploads_discarded_recheck_v1".to_owned())
                            .partial_filter_expression(doc! {
                                "state": RELEASED,
                                "discarded_keys.0": { "$exists": true },
                            })
                            .build(),
                    )
                    .build(),
            ])
            .await?;
        self.categories
            .create_index(index(scope(doc! { "code": 1 }), true, "categories_code_v1"))
            .await?;
        self.audit
            .create_index(index(
                scope(doc! { "document_id": 1, "at": -1, "_id": -1 }),
                false,
                "audit_document_v1",
            ))
            .await?;
        self.grants
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "purge_at": 1 })
                    .options(
                        IndexOptions::builder()
                            .expire_after(Duration::ZERO)
                            .name("grants_purge_v1".to_owned())
                            .build(),
                    )
                    .build(),
            )
            .await?;
        self.directory_cursors
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "expires_at": 1 })
                    .options(IndexOptions::builder().expire_after(Duration::ZERO).build())
                    .build(),
            )
            .await?;
        Ok(())
    }

    pub(crate) fn client(&self) -> &Client {
        self.database.client()
    }

    pub(crate) async fn ready(&self) -> bool {
        matches!(
            tokio::time::timeout(Duration::from_secs(2), self.ping.check()).await,
            Ok(Ok(()))
        )
    }

    pub(crate) async fn audit(&self, record: &AuditRecord) -> mongodb::error::Result<()> {
        self.audit.insert_one(record).await.map(drop)
    }

    // --- uploads -----------------------------------------------------

    pub(crate) async fn insert_upload(&self, upload: &UploadRecord) -> mongodb::error::Result<()> {
        self.uploads.insert_one(upload).await.map(drop)
    }

    pub(crate) async fn upload_by_command(
        &self,
        scope: Scope,
        command_id: &str,
    ) -> mongodb::error::Result<Option<UploadRecord>> {
        let mut filter = scoped(scope);
        filter.insert("actor_id", scope.actor.to_string());
        filter.insert("command_id", command_id);
        self.uploads.find_one(filter).await
    }

    pub(crate) async fn upload(
        &self,
        scope: Scope,
        id: &str,
    ) -> mongodb::error::Result<Option<UploadRecord>> {
        self.uploads.find_one(upload_filter(scope, id)).await
    }

    pub(crate) async fn live_uploads(&self, scope: Scope) -> mongodb::error::Result<u64> {
        let mut filter = scoped(scope);
        filter.insert("actor_id", scope.actor.to_string());
        filter.insert("state", doc! { "$in": [STAGED, WRITING, STORED] });
        filter.insert("expires_at", doc! { "$gt": DateTime::now() });
        self.uploads.count_documents(filter).await
    }

    /// Takes the single write claim for an upload. A claim that was never
    /// completed becomes available again after `claim_until`.
    pub(crate) async fn claim_for_write(
        &self,
        scope: Scope,
        upload: &UploadRecord,
        duration: Duration,
    ) -> mongodb::error::Result<Option<String>> {
        let now = DateTime::now();
        let claim_until =
            DateTime::from_millis(now.timestamp_millis() + duration.as_millis() as i64);
        let key = format!(
            "{}/{}/{}/{}",
            scope.tenant,
            scope.organization,
            upload.id,
            Uuid::new_v4()
        );
        let mut filter = upload_filter(scope, &upload.id);
        // The observed key also fences a claim whose predecessor timed out.
        filter.insert("storage_key", &upload.storage_key);
        filter.insert("expires_at", doc! { "$gt": now });
        filter.insert(
            "$or",
            vec![
                doc! { "state": STAGED },
                doc! { "state": WRITING, "claim_until": { "$lt": now } },
            ],
        );
        let mut update = doc! { "$set": {
            "state": WRITING,
            "claim_until": claim_until,
            "storage_key": &key,
            "write_attempts": upload.write_attempts.unwrap_or(0) + 1,
        } };
        // An upload staged by the original draft may have written its original key.
        if upload.write_attempts != Some(0) {
            update.insert("$push", doc! { "discarded_keys": &upload.storage_key });
        }
        let result = self.uploads.update_one(filter, update).await?;
        Ok((result.matched_count == 1).then_some(key))
    }

    pub(crate) async fn finish_write(
        &self,
        scope: Scope,
        id: &str,
        key: &str,
        stored: bool,
    ) -> mongodb::error::Result<bool> {
        let now = DateTime::now();
        let mut filter = upload_filter(scope, id);
        filter.insert("state", WRITING);
        filter.insert("storage_key", key);
        filter.insert("claim_until", doc! { "$gt": now });
        filter.insert("expires_at", doc! { "$gt": now });
        let state = if stored { STORED } else { STAGED };
        Ok(self
            .uploads
            .update_one(
                filter,
                doc! { "$set": { "state": state, "claim_until": Bson::Null } },
            )
            .await?
            .matched_count
            == 1)
    }

    /// A stored upload that failed verification is rejected exactly once.
    pub(crate) async fn reject_stored(
        &self,
        scope: Scope,
        id: &str,
        reason: &str,
    ) -> mongodb::error::Result<bool> {
        let mut filter = upload_filter(scope, id);
        filter.insert("state", STORED);
        filter.insert("expires_at", doc! { "$gt": DateTime::now() });
        Ok(self
            .uploads
            .update_one(
                filter,
                doc! { "$set": { "state": REJECTED, "reason": reason } },
            )
            .await?
            .matched_count
            == 1)
    }

    // --- finalization --------------------------------------------------

    /// Releases a stored upload as an immutable version, atomically with the
    /// document change and its audit entry.
    pub(crate) async fn release(
        &self,
        scope: Scope,
        upload: &UploadRecord,
        document: ReleaseDocument<'_>,
        version: &VersionRecord,
        audit: &AuditRecord,
    ) -> mongodb::error::Result<Release> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self
                .try_release(scope, upload, document, version, audit)
                .await
            {
                // Concurrent finalizations of one upload conflict until the first commits;
                // back off so a retry sees the committed release and replays it.
                Err(error)
                    if attempt < RELEASE_ATTEMPTS
                        && error.contains_label("TransientTransactionError") =>
                {
                    tokio::time::sleep(RELEASE_BACKOFF * attempt).await;
                }
                other => return other,
            }
        }
    }

    async fn try_release(
        &self,
        scope: Scope,
        upload: &UploadRecord,
        document: ReleaseDocument<'_>,
        version: &VersionRecord,
        audit: &AuditRecord,
    ) -> mongodb::error::Result<Release> {
        let now = DateTime::now();
        let mut session = self.database.client().start_session().await?;
        session.start_transaction().await?;
        let result = async {
            let mut filter = scoped(scope);
            filter.insert("_id", &upload.id);
            filter.insert("actor_id", scope.actor.to_string());
            filter.insert("state", STORED);
            filter.insert("storage_key", &upload.storage_key);
            filter.insert("expires_at", doc! { "$gt": now });
            let released = self
                .uploads
                .update_one(
                    filter,
                    doc! { "$set": {
                        "state": RELEASED,
                        "version": version.version,
                        "released_at": now,
                    } },
                )
                .session(&mut session)
                .await?;
            if released.matched_count != 1 {
                return Ok(Release::NotStored);
            }
            let released_document = match document {
                ReleaseDocument::New(new) => {
                    self.documents.insert_one(new).session(&mut session).await?;
                    new.clone()
                }
                ReleaseDocument::Existing(current) => {
                    let mut filter = scoped(scope);
                    filter.insert("_id", &upload.document_id);
                    filter.insert("current_version", upload.expected_version);
                    filter.insert("revision", current.revision);
                    let Some(updated) = self
                        .documents
                        .find_one_and_update(
                            filter,
                            doc! {
                                "$set": {
                                    "current_version": version.version,
                                    "current": {
                                        "file_name": &version.file_name,
                                        "media_type": &version.media_type,
                                        "size_bytes": version.size_bytes,
                                        "released_at": version.released_at,
                                        "released_by": &version.released_by,
                                        "released_by_name": version.released_by_name.as_deref(),
                                    },
                                    "updated_at": now,
                                    "updated_by": scope.actor.to_string(),
                                    "search_terms": search_terms(&current.title, &version.file_name),
                                },
                                "$inc": { "revision": 1 },
                            },
                        )
                        .return_document(ReturnDocument::After)
                        .session(&mut session)
                        .await?
                    else {
                        return Ok(Release::Changed);
                    };
                    updated
                }
            };
            self.versions
                .insert_one(version)
                .session(&mut session)
                .await?;
            // Indexing for search runs later in the background; the job commits with the version.
            self.index_jobs
                .insert_one(IndexJob::for_version(version))
                .session(&mut session)
                .await?;
            self.audit.insert_one(audit).session(&mut session).await?;
            Ok(Release::Released(Box::new(released_document)))
        }
        .await;
        match result {
            Ok(Release::Released(document)) => {
                session.commit_transaction().await?;
                Ok(Release::Released(document))
            }
            Ok(other) => {
                let _ = session.abort_transaction().await;
                Ok(other)
            }
            Err(error) => {
                let _ = session.abort_transaction().await;
                Err(error)
            }
        }
    }

    // --- documents -----------------------------------------------------

    pub(crate) async fn save_directory_position(
        &self,
        scope: Scope,
        query: &str,
        position: DirectoryPosition,
    ) -> mongodb::error::Result<String> {
        let id = Uuid::new_v4().to_string();
        let mut record = scoped(scope);
        record.insert("_id", &id);
        record.insert("actor_id", scope.actor.to_string());
        record.insert("query", query);
        record.insert(
            "expires_at",
            DateTime::from_millis(DateTime::now().timestamp_millis() + 900_000),
        );
        record.insert("position", mongodb::bson::to_bson(&position)?);
        self.directory_cursors.insert_one(record).await?;
        Ok(id)
    }

    pub(crate) async fn directory_position(
        &self,
        scope: Scope,
        id: &str,
        query: &str,
    ) -> mongodb::error::Result<Option<DirectoryPosition>> {
        let mut filter = scoped(scope);
        filter.insert("_id", id);
        filter.insert("actor_id", scope.actor.to_string());
        filter.insert("query", query);
        filter.insert("expires_at", doc! { "$gt": DateTime::now() });
        self.directory_cursors
            .find_one(filter)
            .await?
            .and_then(|mut record| record.remove("position"))
            .map(mongodb::bson::from_bson)
            .transpose()
            .map_err(Into::into)
    }

    pub(crate) async fn document(
        &self,
        scope: Scope,
        id: &str,
    ) -> mongodb::error::Result<Option<DocumentRecord>> {
        let mut filter = scoped(scope);
        filter.insert("_id", id);
        self.documents.find_one(filter).await
    }

    pub(crate) async fn list_documents(
        &self,
        filter: Document,
        sort: Document,
        limit: i64,
    ) -> mongodb::error::Result<Vec<DocumentRecord>> {
        let mut cursor = self
            .documents
            .find(filter)
            .sort(sort)
            .limit(limit)
            .max_time(Duration::from_secs(5))
            .await?;
        let mut items = Vec::new();
        while cursor.advance().await? {
            items.push(cursor.deserialize_current()?);
        }
        Ok(items)
    }

    /// Conditional document change used by metadata and link edits.
    pub(crate) async fn update_document(
        &self,
        scope: Scope,
        id: &str,
        expected_revision: i64,
        extra_filter: Document,
        update: Document,
        audit: &AuditRecord,
    ) -> mongodb::error::Result<Option<DocumentRecord>> {
        let mut filter = scoped(scope);
        filter.insert("_id", id);
        filter.insert("revision", expected_revision);
        filter.extend(extra_filter);
        let mut update = update;
        update.insert("$inc", doc! { "revision": 1 });
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut session = self.database.client().start_session().await?;
            session.start_transaction().await?;
            let result: mongodb::error::Result<Option<DocumentRecord>> = async {
                let Some(updated) = self
                    .documents
                    .find_one_and_update(filter.clone(), update.clone())
                    .return_document(ReturnDocument::After)
                    .session(&mut session)
                    .await?
                else {
                    return Ok(None);
                };
                self.audit.insert_one(audit).session(&mut session).await?;
                Ok(Some(updated))
            }
            .await;
            match result {
                Ok(Some(updated)) => match session.commit_transaction().await {
                    Err(error)
                        if attempt < TRANSACTION_ATTEMPTS
                            && error.contains_label("TransientTransactionError") => {}
                    other => return other.map(|()| Some(updated)),
                },
                Ok(None) => {
                    let _ = session.abort_transaction().await;
                    return Ok(None);
                }
                Err(error) => {
                    let _ = session.abort_transaction().await;
                    if attempt < TRANSACTION_ATTEMPTS
                        && error.contains_label("TransientTransactionError")
                    {
                        continue;
                    }
                    return Err(error);
                }
            }
        }
    }

    /// Removes a document that is still in the inbox, with its versions, search text, index
    /// jobs and tags, in one transaction. Returns the storage keys of its files for the
    /// caller to delete, or `None` if the revision moved or the document was filed.
    pub(crate) async fn delete_inbox_document(
        &self,
        scope: Scope,
        id: &str,
        expected_revision: i64,
        audit: &AuditRecord,
    ) -> mongodb::error::Result<Option<Vec<String>>> {
        let mut filter = scoped(scope);
        filter.insert("_id", id);
        filter.insert("revision", expected_revision);
        filter.insert("link_keys", doc! { "$size": 0 });
        let mut owned = scoped(scope);
        owned.insert("document_id", id);
        let mut tags = scoped(scope);
        tags.insert("kind", "document");
        tags.insert("record_id", id);
        let record_tags = self.database.collection::<Document>("record_tags");
        let mut session = self.database.client().start_session().await?;
        session.start_transaction().await?;
        let result: mongodb::error::Result<Option<Vec<String>>> = async {
            let removed = self
                .documents
                .delete_one(filter)
                .session(&mut session)
                .await?;
            if removed.deleted_count != 1 {
                return Ok(None);
            }
            let mut cursor = self
                .versions
                .find(owned.clone())
                .session(&mut session)
                .await?;
            let mut keys = Vec::new();
            while cursor.advance(&mut session).await? {
                keys.push(cursor.deserialize_current()?.storage_key);
            }
            self.versions
                .delete_many(owned.clone())
                .session(&mut session)
                .await?;
            self.chunks
                .delete_many(owned.clone())
                .session(&mut session)
                .await?;
            self.index_jobs
                .delete_many(owned)
                .session(&mut session)
                .await?;
            record_tags.delete_many(tags).session(&mut session).await?;
            self.audit.insert_one(audit).session(&mut session).await?;
            Ok(Some(keys))
        }
        .await;
        match result {
            Ok(Some(keys)) => {
                session.commit_transaction().await?;
                Ok(Some(keys))
            }
            Ok(None) => {
                let _ = session.abort_transaction().await;
                Ok(None)
            }
            Err(error) => {
                let _ = session.abort_transaction().await;
                Err(error)
            }
        }
    }

    /// Files received by mail: the document, its first version and its index job in one
    /// transaction. A document that already exists (a mail read again) is left as it is.
    pub(crate) async fn receive(
        &self,
        document: &DocumentRecord,
        version: &VersionRecord,
        audit: &AuditRecord,
    ) -> mongodb::error::Result<()> {
        let mut session = self.database.client().start_session().await?;
        session.start_transaction().await?;
        let result: mongodb::error::Result<()> = async {
            self.documents
                .insert_one(document)
                .session(&mut session)
                .await?;
            self.versions
                .insert_one(version)
                .session(&mut session)
                .await?;
            self.index_jobs
                .insert_one(IndexJob::for_version(version))
                .session(&mut session)
                .await?;
            self.audit.insert_one(audit).session(&mut session).await?;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => session.commit_transaction().await,
            Err(error) => {
                let _ = session.abort_transaction().await;
                if is_duplicate(&error) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }

    pub(crate) async fn version(
        &self,
        scope: Scope,
        document_id: &str,
        version: i64,
    ) -> mongodb::error::Result<Option<VersionRecord>> {
        let mut filter = scoped(scope);
        filter.insert("document_id", document_id);
        filter.insert("version", version);
        self.versions.find_one(filter).await
    }

    pub(crate) async fn versions(
        &self,
        scope: Scope,
        document_id: &str,
    ) -> mongodb::error::Result<Vec<VersionRecord>> {
        let mut filter = scoped(scope);
        filter.insert("document_id", document_id);
        let mut cursor = self
            .versions
            .find(filter)
            .sort(doc! { "version": 1 })
            .limit(1000)
            .await?;
        let mut items = Vec::new();
        while cursor.advance().await? {
            items.push(cursor.deserialize_current()?);
        }
        Ok(items)
    }

    pub(crate) async fn audit_page(
        &self,
        filter: Document,
        limit: i64,
    ) -> mongodb::error::Result<Vec<AuditRecord>> {
        let mut cursor = self
            .audit
            .find(filter)
            .sort(doc! { "at": -1, "_id": -1 })
            .limit(limit)
            .await?;
        let mut items = Vec::new();
        while cursor.advance().await? {
            items.push(cursor.deserialize_current()?);
        }
        Ok(items)
    }

    // --- categories ----------------------------------------------------

    pub(crate) async fn category(
        &self,
        scope: Scope,
        code: &str,
    ) -> mongodb::error::Result<Option<CategoryRecord>> {
        let mut filter = scoped(scope);
        filter.insert("code", code);
        match self.categories.find_one(filter).await? {
            Some(record) => Ok(Some(record)),
            None => Ok(built_in_category(scope, code)),
        }
    }

    pub(crate) async fn categories(
        &self,
        scope: Scope,
    ) -> mongodb::error::Result<Vec<CategoryRecord>> {
        let mut cursor = self
            .categories
            .find(scoped(scope))
            .sort(doc! { "code": 1 })
            .limit(MAX_CATEGORIES)
            .await?;
        let mut items: Vec<CategoryRecord> = Vec::new();
        while cursor.advance().await? {
            items.push(cursor.deserialize_current()?);
        }
        for (code, _, _) in BUILT_IN_CATEGORIES {
            if !items.iter().any(|item| item.code == code) {
                items.extend(built_in_category(scope, code));
            }
        }
        items.sort_by(|a, b| a.code.cmp(&b.code));
        Ok(items)
    }

    pub(crate) async fn insert_category(
        &self,
        record: &CategoryRecord,
    ) -> mongodb::error::Result<()> {
        self.categories.insert_one(record).await.map(drop)
    }

    pub(crate) async fn count_categories(&self, scope: Scope) -> mongodb::error::Result<u64> {
        self.categories.count_documents(scoped(scope)).await
    }

    // --- download grants -----------------------------------------------

    pub(crate) async fn insert_grant(&self, grant: &GrantRecord) -> mongodb::error::Result<()> {
        self.grants.insert_one(grant).await.map(drop)
    }

    pub(crate) async fn grant(
        &self,
        scope: Scope,
        download_id: &str,
        hash: &str,
    ) -> mongodb::error::Result<Option<GrantRecord>> {
        let mut filter = scoped(scope);
        filter.insert("_id", hash);
        filter.insert("download_id", download_id);
        self.grants.find_one(filter).await
    }

    // --- sweeper ---------------------------------------------------------

    /// Unreleased uploads past expiry whose write claim (if any) has ended.
    pub(crate) async fn abandon_expired(
        &self,
        limit: i64,
    ) -> mongodb::error::Result<Vec<UploadRecord>> {
        let now = DateTime::now();
        let filter = doc! {
            "expires_at": { "$lt": now },
            "$or": [
                { "state": { "$in": [STAGED, STORED, REJECTED] } },
                { "state": WRITING, "claim_until": { "$lt": now } },
            ],
        };
        let mut cursor = self.uploads.find(filter).limit(limit).await?;
        let mut candidates = Vec::new();
        while cursor.advance().await? {
            candidates.push(cursor.deserialize_current()?);
        }
        let mut abandoned = Vec::new();
        for upload in candidates {
            // The condition repeats the guard: a concurrent finalize may have won.
            let won = self
                .uploads
                .find_one_and_update(
                    doc! {
                        "_id": &upload.id,
                        "expires_at": { "$lt": now },
                        "$or": [
                            { "state": { "$in": [STAGED, STORED, REJECTED] } },
                            { "state": WRITING, "claim_until": { "$lt": now } },
                        ],
                    },
                    doc! { "$set": { "state": ABANDONED, "claim_until": mongodb::bson::Bson::Null } },
                )
                .return_document(ReturnDocument::After)
                .await?;
            if let Some(upload) = won {
                abandoned.push(upload);
            }
        }
        Ok(abandoned)
    }

    pub(crate) async fn abandoned_pending_first(
        &self,
        limit: i64,
    ) -> mongodb::error::Result<Vec<UploadRecord>> {
        self.uploads_where(
            doc! { "state": ABANDONED, "first_delete_at": mongodb::bson::Bson::Null },
            limit,
        )
        .await
    }

    pub(crate) async fn abandoned_pending_second(
        &self,
        before: DateTime,
        limit: i64,
    ) -> mongodb::error::Result<Vec<UploadRecord>> {
        self.uploads_where(
            doc! { "state": ABANDONED, "first_delete_at": { "$lt": before } },
            limit,
        )
        .await
    }

    pub(crate) async fn cleaned_pending_recheck(
        &self,
        before: DateTime,
        limit: i64,
    ) -> mongodb::error::Result<Vec<UploadRecord>> {
        self.uploads_where(
            doc! { "state": CLEANED, "$or": [
                { "cleanup_checked_at": Bson::Null },
                { "cleanup_checked_at": { "$lt": before } },
            ] },
            limit,
        )
        .await
    }

    pub(crate) async fn released_with_discarded_keys(
        &self,
        before: DateTime,
        limit: i64,
    ) -> mongodb::error::Result<Vec<UploadRecord>> {
        self.uploads_where(
            doc! { "state": RELEASED, "discarded_keys.0": { "$exists": true }, "$or": [
                { "cleanup_checked_at": Bson::Null },
                { "cleanup_checked_at": { "$lt": before } },
            ] },
            limit,
        )
        .await
    }

    async fn uploads_where(
        &self,
        filter: Document,
        limit: i64,
    ) -> mongodb::error::Result<Vec<UploadRecord>> {
        // A full batch of unsuccessful deletes must not starve other candidates.
        // Rows not tried yet have no attempt timestamp and sort first.
        let mut cursor = self
            .uploads
            .find(filter)
            .sort(doc! { "cleanup_attempted_at": 1, "_id": 1 })
            .limit(limit)
            .await?;
        let mut items = Vec::new();
        while cursor.advance().await? {
            items.push(cursor.deserialize_current()?);
        }
        Ok(items)
    }

    pub(crate) async fn record_cleanup_attempt(
        &self,
        upload: &UploadRecord,
    ) -> mongodb::error::Result<()> {
        self.uploads
            .update_one(
                doc! {
                    "_id": &upload.id,
                    "tenant_id": &upload.tenant_id,
                    "organization_id": &upload.organization_id,
                    "state": &upload.state,
                },
                doc! { "$max": { "cleanup_attempted_at": DateTime::now() } },
            )
            .await
            .map(drop)
    }

    pub(crate) async fn mark_first_delete(&self, id: &str) -> mongodb::error::Result<()> {
        self.uploads
            .update_one(
                doc! { "_id": id, "state": ABANDONED, "first_delete_at": Bson::Null },
                doc! { "$set": { "first_delete_at": DateTime::now() } },
            )
            .await
            .map(drop)
    }

    pub(crate) async fn mark_cleaned(&self, id: &str) -> mongodb::error::Result<()> {
        self.uploads
            .update_one(
                doc! { "_id": id, "state": { "$in": [ABANDONED, CLEANED] } },
                doc! { "$set": { "state": CLEANED, "cleanup_checked_at": DateTime::now() } },
            )
            .await
            .map(drop)
    }

    pub(crate) async fn mark_discarded_checked(&self, id: &str) -> mongodb::error::Result<()> {
        self.uploads
            .update_one(
                doc! { "_id": id, "state": RELEASED },
                doc! { "$set": { "cleanup_checked_at": DateTime::now() } },
            )
            .await
            .map(drop)
    }
}

pub(crate) fn link_update(link: &Link) -> Document {
    doc! {
        "$push": {
            "links": mongodb::bson::to_bson(link).unwrap_or(mongodb::bson::Bson::Null),
            "link_keys": format!("{}:{}", link.kind, link.id),
        }
    }
}
