//! Scoped administration of Registry model configuration.
use super::{Config, model, model::policy};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{DefaultBodyLimit, Path as RoutePath, Request, State, rejection::PathRejection},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use nabs_identity::{Auth, Scope};
use serde::Serialize;
use serde_json::{Value, value::RawValue};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{Mutex, Semaphore},
    time::{Instant, timeout},
};

const PERMISSION: &str = "registry.workspace-model.admin";
const WRITE_POLICY: &str = "registry.workspace-model.policy.write";
const CONFIG_LIMIT: u64 = 16 * 1024;
const REQUEST_DEADLINE: Duration = Duration::from_secs(2);

pub(super) struct ConfigFile {
    path: PathBuf,
    effective_digest: [u8; 32],
}

impl ConfigFile {
    pub(super) fn load(path: PathBuf) -> io::Result<(Config, Self)> {
        let bytes = read_config(&path)?;
        let mut value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid_config())?;
        if let Some(model) = value.get_mut("model")
            && model::drop_embedding(model)
        {
            tracing::warn!(
                "The workspace model file has an embedding route or profile; it is ignored. \
                 Document search embeds through Documents."
            );
        }
        let config = serde_json::from_value(value).map_err(|_| invalid_config())?;
        Ok((
            config,
            Self {
                path,
                effective_digest: Sha256::digest(&bytes).into(),
            },
        ))
    }

    pub(super) fn digest(&self) -> [u8; 32] {
        self.effective_digest
    }

    fn status(&self) -> FileStatus {
        match read_config(&self.path) {
            Ok(bytes) if self.effective_digest == <[u8; 32]>::from(Sha256::digest(&bytes)) => {
                FileStatus::Unchanged
            }
            Ok(_) => FileStatus::RestartRequired,
            Err(_) => FileStatus::Unavailable,
        }
    }
}

fn invalid_config() -> io::Error {
    io::Error::other("Invalid workspace intent configuration")
}

pub(super) fn read_config(path: &Path) -> io::Result<Vec<u8>> {
    if !path.metadata().map_err(|_| invalid_config())?.is_file() {
        return Err(invalid_config());
    }
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(|_| invalid_config())?
        .take(CONFIG_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid_config())?;
    if bytes.len() as u64 > CONFIG_LIMIT {
        return Err(invalid_config());
    }
    Ok(bytes)
}

struct Admin {
    auth: Auth,
    model: Option<Arc<model::Configuration>>,
    file: Option<ConfigFile>,
    operations: Arc<Semaphore>,
    next_probe: Mutex<Option<Instant>>,
}

impl Admin {
    fn authorize(&self, headers: &HeaderMap) -> Result<Scope, StatusCode> {
        let scope = self
            .auth
            .authorize(headers, PERMISSION)
            .map_err(crate::denial_status)?;
        if self
            .model
            .as_ref()
            .is_some_and(|model| !model.operator.scope.includes(scope))
        {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(scope)
    }

    fn policy(&self) -> Option<&policy::Policy> {
        self.model.as_ref()?.policy.as_ref()
    }

    async fn policy_snapshot(&self, scope: Scope) -> Result<Option<policy::Snapshot>, StatusCode> {
        match self.policy() {
            Some(policy) => policy.read(scope).await.map(Some).map_err(policy_status),
            None => Ok(None),
        }
    }
}

fn policy_status(error: policy::Failure) -> StatusCode {
    match error {
        policy::Failure::Malformed => StatusCode::BAD_REQUEST,
        policy::Failure::Forbidden => StatusCode::FORBIDDEN,
        policy::Failure::Conflict => StatusCode::CONFLICT,
        policy::Failure::Invalid => StatusCode::UNPROCESSABLE_ENTITY,
        policy::Failure::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum FileStatus {
    NotConfigured,
    Unchanged,
    RestartRequired,
    Unavailable,
}

#[derive(Serialize)]
struct Status<T> {
    configuration_management: &'static str,
    configuration_file: FileStatus,
    effective: Option<T>,
}

async fn status(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let scope = admin.authorize(&headers)?;
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let permit = Arc::clone(&admin.operations)
        .try_acquire_owned()
        .map_err(|_| unavailable)?;
    let snapshot = admin.policy_snapshot(scope).await?;
    // Keep file I/O and the ledger mutex (also held during writes) off the executor.
    let read = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        serde_json::to_value(Status {
            configuration_management: "operator_file_restart",
            configuration_file: admin
                .file
                .as_ref()
                .map_or(FileStatus::NotConfigured, ConfigFile::status),
            effective: admin
                .model
                .as_deref()
                .map(|model| model.operator_status(snapshot.as_ref())),
        })
    });
    let body = timeout(REQUEST_DEADLINE, read)
        .await
        .map_err(|_| unavailable)?
        .map_err(|_| unavailable)?
        .map_err(|_| unavailable)?;
    Ok(Json(body))
}

async fn get_policy(
    State(admin): State<Arc<Admin>>,
    headers: HeaderMap,
) -> Result<Json<policy::View>, StatusCode> {
    let scope = admin.authorize(&headers)?;
    let policy = admin.policy().ok_or(StatusCode::CONFLICT)?;
    let _permit = admin
        .operations
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let snapshot = policy.read(scope).await.map_err(policy_status)?;
    Ok(Json(policy.view(snapshot)))
}

async fn replace_policy(
    State(admin): State<Arc<Admin>>,
    request: Request,
) -> Result<Json<policy::View>, StatusCode> {
    let scope = admin.authorize(request.headers())?;
    admin
        .auth
        .authorize(request.headers(), WRITE_POLICY)
        .map_err(crate::denial_status)?;
    let policy = admin.policy().ok_or(StatusCode::CONFLICT)?;
    let body: Box<RawValue> = crate::request_json(request).await?;
    if !body.get().starts_with('{') {
        return Err(StatusCode::BAD_REQUEST);
    }
    let command = serde_json::from_str(body.get()).map_err(|_| StatusCode::BAD_REQUEST)?;
    let _permit = admin
        .operations
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let snapshot = policy
        .replace(scope, command)
        .await
        .map_err(policy_status)?;
    Ok(Json(policy.view(snapshot)))
}

#[derive(Serialize)]
struct TestResult {
    observation: model::Observation,
}

async fn connection_test(
    State(admin): State<Arc<Admin>>,
    role: Result<RoutePath<model::Role>, PathRejection>,
    request: Request,
) -> Result<Json<TestResult>, StatusCode> {
    let scope = admin.authorize(request.headers())?;
    let RoutePath(role) = role.map_err(|_| StatusCode::BAD_REQUEST)?;
    let snapshot = {
        let _permit = admin
            .policy()
            .map(|_| {
                admin
                    .operations
                    .try_acquire()
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
            })
            .transpose()?;
        admin.policy_snapshot(scope).await?
    };
    let probe = admin
        .model
        .as_ref()
        .and_then(|model| model.connection_test(role, snapshot.as_ref()))
        .ok_or(StatusCode::CONFLICT)?;
    timeout(REQUEST_DEADLINE, to_bytes(request.into_body(), 0))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::BAD_REQUEST)?;

    let busy = StatusCode::TOO_MANY_REQUESTS;
    let mut next = admin.next_probe.try_lock().map_err(|_| busy)?;
    let now = Instant::now();
    if next.is_some_and(|next| next > now) {
        return Err(busy);
    }
    *next = Some(now + Duration::from_secs(5));
    Ok(Json(TestResult {
        observation: probe.run().await,
    }))
}

pub(super) fn router(
    auth: Auth,
    model: Option<Arc<model::Configuration>>,
    file: Option<ConfigFile>,
) -> Router {
    Router::new()
        .route("/v1/admin/workspace-models", get(status))
        .route(
            "/v1/admin/workspace-models/policy",
            get(get_policy)
                .put(replace_policy)
                .layer(DefaultBodyLimit::max(2048)),
        )
        .route(
            "/v1/admin/workspace-models/{role}/connection-test",
            post(connection_test),
        )
        .with_state(Arc::new(Admin {
            auth,
            model,
            file,
            operations: Arc::new(Semaphore::new(4)),
            next_probe: Mutex::new(None),
        }))
}
