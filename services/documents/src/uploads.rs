//! Staging, content transfer and finalization of document uploads.
//!
//! A version exists only after `finalize` re-reads the stored bytes, recomputes
//! their SHA-256 and validates the structure. The upload attempt owns one opaque
//! storage key; bytes are written once and never overwritten.
use crate::{
    content,
    http::{
        App, Fail, INBOX_MANAGE, Reply, conflict, db_error, fail as problem, invalid, json,
        not_found, parse_json, parse_uuid, require, unavailable,
    },
    model::{
        ABANDONED, AuditRecord, CLEANED, CurrentVersion, DocumentRecord, DocumentView, Entity,
        Link, MAX_REFERENCES, NewDocument, REJECTED, RELEASED, STAGED, STORED, UploadRecord,
        VersionRecord, VersionView, WRITING, description, file_name, rfc3339, search_terms, title,
        valid_category_code,
    },
    owners::Verdict,
    storage::StorageError,
    store::{Release, ReleaseDocument, is_duplicate},
};
use axum::{
    Extension,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
};
use mongodb::bson::DateTime;
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::sync::Semaphore;
use uuid::Uuid;

const MAX_LIVE_UPLOADS: u64 = 20;
const CLAIM_SECONDS: u64 = 60;
const MAX_WRITE_ATTEMPTS: i32 = 8;
static MSG_VALIDATORS: Semaphore = Semaphore::const_new(2);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NewDocumentRequest {
    title: String,
    description: Option<String>,
    category: Option<String>,
    /// None: the document waits in the uploader's inbox until it is filed.
    #[serde(default)]
    references: Vec<Entity>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StageRequest {
    command_id: String,
    document_id: Option<Uuid>,
    expected_version: Option<i64>,
    document: Option<NewDocumentRequest>,
    file_name: String,
    media_type: String,
    size_bytes: i64,
    sha256: String,
}

#[derive(Serialize)]
struct UploadView {
    upload_id: String,
    document_id: String,
    state: &'static str,
    expected_version: i64,
    file_name: String,
    media_type: String,
    size_bytes: i64,
    sha256: String,
    content_path: String,
    expires_at: String,
    version: Option<i64>,
    reason: Option<String>,
}

fn view(upload: &UploadRecord) -> UploadView {
    UploadView {
        upload_id: upload.id.clone(),
        document_id: upload.document_id.clone(),
        state: match upload.state.as_str() {
            STAGED | WRITING | STORED if expired(upload) => "expired",
            STAGED | WRITING => "staged",
            STORED => "stored",
            RELEASED => "released",
            REJECTED => "rejected",
            _ => "expired",
        },
        expected_version: upload.expected_version,
        file_name: upload.file_name.clone(),
        media_type: upload.media_type.clone(),
        size_bytes: upload.size_bytes,
        sha256: upload.sha256.clone(),
        content_path: format!("/v1/documents/uploads/{}/content", upload.id),
        expires_at: rfc3339(upload.expires_at),
        version: upload.version,
        reason: upload.reason.clone(),
    }
}

fn valid_command_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn expired(upload: &UploadRecord) -> bool {
    upload.expires_at <= DateTime::now()
}

/// Maps a non-continuable upload state to its response.
fn terminal(upload: &UploadRecord) -> Option<Fail> {
    match upload.state.as_str() {
        REJECTED => Some(invalid("The upload was rejected and cannot be finalized")),
        ABANDONED | CLEANED => Some(problem(StatusCode::GONE, "The upload expired")),
        _ => None,
    }
}

pub(crate) async fn stage(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let request: StageRequest = parse_json(&headers, &body)?;
    if !valid_command_id(&request.command_id) {
        return Err(invalid("command_id must be 1-64 letters, digits, - or _"));
    }
    let media_type = request.media_type.trim().to_owned();
    if !content::MEDIA_TYPES.contains(&media_type.as_str()) {
        return Err(invalid("Unsupported media type"));
    }
    let name = file_name(&request.file_name).map_err(invalid)?;
    if request.size_bytes <= 0 {
        return Err(invalid("size_bytes must be positive"));
    }
    let max_bytes = if media_type == content::MSG {
        app.config.max_bytes.min(content::MAX_MSG_BYTES)
    } else {
        app.config.max_bytes
    };
    if request.size_bytes as u64 > max_bytes as u64 {
        return Err(problem(
            StatusCode::PAYLOAD_TOO_LARGE,
            "The document exceeds the configured size limit",
        ));
    }
    if !content::is_sha256_hex(&request.sha256) {
        return Err(invalid(
            "sha256 must be 64 lowercase hexadecimal characters",
        ));
    }
    let (document_id, expected_version, new_document) = match (
        request.document_id,
        request.expected_version,
        request.document,
    ) {
        (None, None, Some(new)) => (Uuid::new_v4(), 0, Some(normalize(&app, scope, new).await?)),
        (Some(id), Some(version), None) if version >= 1 => (id, version, None),
        _ => {
            return Err(invalid(
                "Provide either document, or document_id with expected_version >= 1",
            ));
        }
    };
    let declaration = content::sha256_hex(
        serde_json::json!([
            // A new document gets a fresh id per attempt; a replay must still match.
            new_document
                .as_ref()
                .map_or(document_id.to_string(), |_| String::new()),
            expected_version,
            new_document,
            name,
            media_type,
            request.size_bytes,
            request.sha256,
        ])
        .to_string()
        .as_bytes(),
    );

    if let Some(existing) = app
        .store
        .upload_by_command(scope, &request.command_id)
        .await
        .map_err(db_error)?
    {
        return replay(&app, &headers, scope, &existing, &declaration).await;
    }
    if let Some(existing_id) = request.document_id {
        let record = app
            .store
            .document(scope, &existing_id.to_string())
            .await
            .map_err(db_error)?
            .ok_or_else(not_found)?;
        attachable(&app, &headers, scope, &record).await?;
        if record.current_version != expected_version {
            return Err(conflict("The document has a newer version"));
        }
    } else if let Some(new) = new_document
        .as_ref()
        .filter(|new| !new.references.is_empty())
    {
        owner_result(
            app.owners
                .all_allowed(&headers, scope, &new.references, true)
                .await,
        )?;
    }
    if app.store.live_uploads(scope).await.map_err(db_error)? >= MAX_LIVE_UPLOADS {
        return Err(problem(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many uploads are in progress",
        ));
    }

    let id = Uuid::new_v4().to_string();
    let now = DateTime::now();
    let upload = UploadRecord {
        storage_key: format!("{}/{}/{id}", scope.tenant, scope.organization),
        id,
        tenant_id: scope.tenant.to_string(),
        organization_id: scope.organization.to_string(),
        actor_id: scope.actor.to_string(),
        command_id: request.command_id.clone(),
        declaration: declaration.clone(),
        document_id: document_id.to_string(),
        new_document,
        expected_version,
        file_name: name,
        media_type,
        size_bytes: request.size_bytes,
        sha256: request.sha256,
        state: STAGED.into(),
        write_attempts: Some(0),
        discarded_keys: Vec::new(),
        claim_until: None,
        expires_at: DateTime::from_millis(
            now.timestamp_millis() + app.config.upload_ttl.as_millis() as i64,
        ),
        created_at: now,
        reason: None,
        version: None,
        released_at: None,
        first_delete_at: None,
    };
    match app.store.insert_upload(&upload).await {
        Ok(()) => {}
        Err(error) if is_duplicate(&error) => {
            let existing = app
                .store
                .upload_by_command(scope, &request.command_id)
                .await
                .map_err(db_error)?
                .ok_or_else(|| conflict("The command is being processed"))?;
            return replay(&app, &headers, scope, &existing, &declaration).await;
        }
        Err(error) => return Err(db_error(error)),
    }
    audit(
        &app,
        scope,
        &upload.document_id,
        None,
        "upload.stage",
        "accepted",
        None,
    )
    .await;
    Ok(json(StatusCode::CREATED, &view(&upload)))
}

async fn replay(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    existing: &UploadRecord,
    declaration: &str,
) -> Reply {
    authorize_upload(app, headers, scope, existing).await?;
    if existing.declaration == declaration {
        Ok(json(StatusCode::OK, &view(existing)))
    } else {
        Err(conflict(
            "The command_id was used with a different declaration",
        ))
    }
}

async fn normalize(app: &App, scope: Scope, new: NewDocumentRequest) -> Reply<NewDocument> {
    let title = title(&new.title).map_err(invalid)?;
    let description = match new.description.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(value) => Some(description(value).map_err(invalid)?),
    };
    let category = match new.category.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(code) => {
            if !valid_category_code(code) {
                return Err(invalid("Invalid category code"));
            }
            app.store
                .category(scope, code)
                .await
                .map_err(db_error)?
                .ok_or_else(|| invalid("Unknown category"))?;
            Some(code.to_owned())
        }
    };
    let mut references = new.references;
    if references.len() > MAX_REFERENCES {
        return Err(invalid("A document can have at most 10 references"));
    }
    for entity in &references {
        entity.validate().map_err(invalid)?;
        if !app.owners.knows(&entity.kind) {
            return Err(invalid("No owner is configured for this reference kind"));
        }
    }
    references.sort_by_key(Entity::key);
    if references.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(invalid("References must be distinct"));
    }
    Ok(NewDocument {
        title,
        description,
        category,
        references,
    })
}

pub(crate) fn owner_result(verdict: Verdict) -> Reply<()> {
    match verdict {
        Verdict::Allowed => Ok(()),
        Verdict::Hidden => Err(not_found()),
        Verdict::Unavailable => Err(unavailable()),
    }
}

/// Who may see and file a document in the inbox: its owner, and whoever looks after
/// everyone's inbox.
pub(crate) fn inbox_access(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    record: &DocumentRecord,
) -> Verdict {
    if record.created_by == scope.actor.to_string() || require(app, headers, INBOX_MANAGE).is_ok() {
        Verdict::Allowed
    } else {
        Verdict::Hidden
    }
}

pub(crate) async fn readable(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    record: &DocumentRecord,
) -> Reply<()> {
    if record.in_inbox() {
        return owner_result(inbox_access(app, headers, scope, record));
    }
    let entities = record.references().ok_or_else(not_found)?;
    owner_result(
        app.owners
            .all_allowed(headers, scope, &entities, false)
            .await,
    )
}

pub(crate) async fn attachable(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    record: &DocumentRecord,
) -> Reply<()> {
    if record.in_inbox() {
        return owner_result(inbox_access(app, headers, scope, record));
    }
    let entities = record.references().ok_or_else(not_found)?;
    owner_result(
        app.owners
            .all_allowed(headers, scope, &entities, true)
            .await,
    )
}

async fn authorize_upload(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    upload: &UploadRecord,
) -> Reply<Option<DocumentRecord>> {
    if upload.state != RELEASED
        && let Some(new) = &upload.new_document
    {
        // Uploads are the actor's own; one for the inbox needs no record.
        if !new.references.is_empty() {
            owner_result(
                app.owners
                    .all_allowed(headers, scope, &new.references, true)
                    .await,
            )?;
        }
        return Ok(None);
    }
    let record = app
        .store
        .document(scope, &upload.document_id)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    if upload.state == RELEASED {
        readable(app, headers, scope, &record).await?;
    } else {
        attachable(app, headers, scope, &record).await?;
    }
    Ok(Some(record))
}

pub(crate) async fn audit(
    app: &App,
    scope: Scope,
    document_id: &str,
    version: Option<i64>,
    action: &str,
    outcome: &str,
    reason: Option<&str>,
) {
    let record = AuditRecord::new(scope, document_id, version, action, outcome, reason);
    if app.store.audit(&record).await.is_err() {
        tracing::warn!("Audit entry could not be written");
    }
}

pub(crate) async fn status(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Reply {
    let id = parse_uuid(&id)?.to_string();
    let upload = app
        .store
        .upload(scope, &id)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    authorize_upload(&app, &headers, scope, &upload).await?;
    Ok(json(StatusCode::OK, &view(&upload)))
}

pub(crate) async fn content(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let id = parse_uuid(&id)?.to_string();
    let upload = app
        .store
        .upload(scope, &id)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    authorize_upload(&app, &headers, scope, &upload).await?;
    if upload.state == RELEASED {
        return Ok(json(StatusCode::OK, &view(&upload)));
    }
    if let Some(response) = terminal(&upload) {
        return Err(response);
    }
    if expired(&upload) {
        return Err(problem(StatusCode::GONE, "The upload expired"));
    }
    let declared = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or_default().trim());
    if declared != Some(upload.media_type.as_str()) {
        return Err(invalid("Content-Type must equal the declared media type"));
    }
    verify_content(&upload, &body).await?;
    if upload.state == STORED {
        return Ok(json(StatusCode::OK, &view(&upload)));
    }
    if upload.write_attempts.unwrap_or(0) >= MAX_WRITE_ATTEMPTS {
        return Err(conflict(
            "The upload has reached its retry limit; stage a new upload",
        ));
    }

    let Some(key) = app
        .store
        .claim_for_write(scope, &upload, Duration::from_secs(CLAIM_SECONDS))
        .await
        .map_err(db_error)?
    else {
        return Err(conflict("The upload is being written or is no longer open"));
    };
    match app
        .storage
        .put_new(&key, &upload.media_type, body.to_vec())
        .await
    {
        Ok(()) => {}
        Err(_) => {
            let _ = app.store.finish_write(scope, &id, &key, false).await;
            return Err(unavailable_storage());
        }
    }
    if !app
        .store
        .finish_write(scope, &id, &key, true)
        .await
        .map_err(db_error)?
    {
        return Err(conflict("The upload is no longer open"));
    }
    let upload = app
        .store
        .upload(scope, &id)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    audit(
        &app,
        scope,
        &upload.document_id,
        None,
        "upload.content",
        "stored",
        None,
    )
    .await;
    Ok(json(StatusCode::OK, &view(&upload)))
}

async fn verify_content(upload: &UploadRecord, bytes: &Bytes) -> Reply<()> {
    if bytes.len() as i64 != upload.size_bytes {
        return Err(invalid("The content size differs from the declaration"));
    }
    if content::sha256_hex(bytes) != upload.sha256 {
        return Err(invalid("The content checksum differs from the declaration"));
    }
    if upload.media_type != content::MSG {
        return content::validate(&upload.media_type, bytes).map_err(invalid);
    }
    // Keep compound-file parsing off the async executor. The worker keeps its
    // slot even if the request disconnects; rejected capacity can be retried.
    let permit = MSG_VALIDATORS.try_acquire().map_err(|_| {
        problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Mail validation is busy; retry the request",
        )
    })?;
    let bytes = bytes.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        content::validate(content::MSG, &bytes)
    })
    .await
    .map_err(|_| unavailable())?
    .map_err(invalid)
}

fn unavailable_storage() -> Fail {
    problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "Document storage is unavailable; retry the same request",
    )
}

#[derive(Serialize)]
struct Finalized {
    document: DocumentView,
    version: VersionView,
}

fn finalized(document: &DocumentRecord, version: &VersionRecord, status: StatusCode) -> Reply {
    Ok(json(
        status,
        &Finalized {
            document: DocumentView::from(document),
            version: VersionView::from(version),
        },
    ))
}

async fn replay_released(
    app: &App,
    scope: Scope,
    upload: &UploadRecord,
    document: &DocumentRecord,
) -> Reply {
    let version = app
        .store
        .version(
            scope,
            &upload.document_id,
            upload.version.ok_or_else(not_found)?,
        )
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    finalized(document, &version, StatusCode::OK)
}

pub(crate) async fn finalize(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Reply {
    let id = parse_uuid(&id)?.to_string();
    let upload = app
        .store
        .upload(scope, &id)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    let existing = authorize_upload(&app, &headers, scope, &upload).await?;
    if upload.state == RELEASED {
        return replay_released(
            &app,
            scope,
            &upload,
            existing.as_ref().ok_or_else(not_found)?,
        )
        .await;
    }
    if let Some(response) = terminal(&upload) {
        return Err(response);
    }
    if expired(&upload) {
        return Err(problem(StatusCode::GONE, "The upload expired"));
    }
    if upload.state != STORED {
        return Err(conflict("The content has not been uploaded"));
    }
    if existing
        .as_ref()
        .is_some_and(|record| record.current_version != upload.expected_version)
    {
        return stale(&app, &headers, scope, &upload).await;
    }

    let bytes = match app.storage.get(&upload.storage_key).await {
        Ok(bytes) => Bytes::from(bytes),
        Err(StorageError::NotFound) => {
            return reject(
                &app,
                &headers,
                scope,
                &upload,
                invalid("The stored content is missing"),
                "rejected",
                "The stored content is missing",
            )
            .await;
        }
        Err(_) => return Err(unavailable_storage()),
    };
    if let Err(error) = verify_content(&upload, &bytes).await {
        if error.status() != StatusCode::UNPROCESSABLE_ENTITY {
            return Err(error);
        }
        return reject(
            &app,
            &headers,
            scope,
            &upload,
            invalid("The stored content failed verification"),
            "rejected",
            "The stored content failed verification",
        )
        .await;
    }

    let now = DateTime::now();
    let version_number = upload
        .expected_version
        .checked_add(1)
        .ok_or_else(|| conflict("The document has reached its version limit"))?;
    let version = VersionRecord {
        id: format!("{}:{version_number}", upload.document_id),
        tenant_id: upload.tenant_id.clone(),
        organization_id: upload.organization_id.clone(),
        document_id: upload.document_id.clone(),
        version: version_number,
        file_name: upload.file_name.clone(),
        media_type: upload.media_type.clone(),
        size_bytes: upload.size_bytes,
        sha256: upload.sha256.clone(),
        storage_key: upload.storage_key.clone(),
        upload_id: upload.id.clone(),
        released_at: now,
        released_by: scope.actor.to_string(),
        released_by_name: released_by_name(&app, &headers),
    };
    let current = CurrentVersion {
        file_name: upload.file_name.clone(),
        media_type: upload.media_type.clone(),
        size_bytes: upload.size_bytes,
        released_at: Some(now),
        released_by: Some(scope.actor.to_string()),
        released_by_name: version.released_by_name.clone(),
    };
    let new_record = upload.new_document.as_ref().map(|new| DocumentRecord {
        id: upload.document_id.clone(),
        tenant_id: upload.tenant_id.clone(),
        organization_id: upload.organization_id.clone(),
        title_key: new.title.to_lowercase(),
        search_terms: search_terms(&new.title, &upload.file_name),
        title: new.title.clone(),
        description: new.description.clone(),
        category: new.category.clone(),
        revision: 1,
        current_version: version_number,
        current,
        link_keys: new.references.iter().map(Entity::key).collect(),
        links: new
            .references
            .iter()
            .map(|entity| Link {
                kind: entity.kind.clone(),
                id: entity.id.to_string(),
                linked_at: now,
                linked_by: scope.actor.to_string(),
            })
            .collect(),
        created_at: now,
        created_by: scope.actor.to_string(),
        updated_at: now,
        updated_by: scope.actor.to_string(),
        received_from: None,
    });
    let entry = AuditRecord::new(
        scope,
        &upload.document_id,
        Some(version_number),
        "version.release",
        "released",
        None,
    );
    let document = match (new_record.as_ref(), existing.as_ref()) {
        (Some(new), None) => ReleaseDocument::New(new),
        (None, Some(current)) => ReleaseDocument::Existing(current),
        _ => return Err(conflict("The upload has no valid document declaration")),
    };
    let outcome = app
        .store
        .release(scope, &upload, document, &version, &entry)
        .await
        .map_err(db_error)?;
    match outcome {
        Release::Released(document) => finalized(&document, &version, StatusCode::CREATED),
        Release::NotStored => finalize_replay_or_closed(&app, &headers, scope, &id).await,
        Release::Changed => {
            let current = app
                .store
                .document(scope, &upload.document_id)
                .await
                .map_err(db_error)?
                .ok_or_else(not_found)?;
            if current.current_version != upload.expected_version {
                stale(&app, &headers, scope, &upload).await
            } else {
                Err(conflict("The document was edited; retry finalization"))
            }
        }
    }
}

/// The uploader's display name from the token the route already verified.
fn released_by_name(app: &App, headers: &HeaderMap) -> Option<String> {
    app.auth
        .authorize_named(headers, "documents.upload")
        .ok()
        .and_then(|named| named.actor_name)
}

async fn finalize_replay_or_closed(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    id: &str,
) -> Reply {
    let current = app
        .store
        .upload(scope, id)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    let document = authorize_upload(app, headers, scope, &current).await?;
    if current.state == RELEASED {
        return replay_released(
            app,
            scope,
            &current,
            document.as_ref().ok_or_else(not_found)?,
        )
        .await;
    }
    if let Some(response) = terminal(&current) {
        return Err(response);
    }
    if expired(&current) {
        return Err(problem(StatusCode::GONE, "The upload expired"));
    }
    Err(conflict("The upload is no longer open"))
}

async fn reject(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    upload: &UploadRecord,
    response: Fail,
    outcome: &str,
    reason: &'static str,
) -> Reply {
    if !app
        .store
        .reject_stored(scope, &upload.id, reason)
        .await
        .map_err(db_error)?
    {
        return finalize_replay_or_closed(app, headers, scope, &upload.id).await;
    }
    audit(
        app,
        scope,
        &upload.document_id,
        None,
        "upload.finalize",
        outcome,
        Some(reason),
    )
    .await;
    Err(response)
}

async fn stale(app: &App, headers: &HeaderMap, scope: Scope, upload: &UploadRecord) -> Reply {
    let reason = "The document changed after this upload was staged";
    reject(
        app,
        headers,
        scope,
        upload,
        conflict(reason),
        "stale",
        reason,
    )
    .await
}
