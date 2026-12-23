//! Owner-side confirmation boundary for restarting, updating and rolling back one
//! service through the host agent of the installation.

mod host;
mod release_update;

use super::{platform_denial, unix_ms};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Extension, Request, State, rejection::JsonRejection},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use nabs_identity::{Auth, ORGANIZATION_HEADER, TENANT_HEADER};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, hash_map::Entry},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const PERMISSION: &str = "platform.service.restart";
const UPDATE_PERMISSION: &str = "platform.service.update";
const MAX_REFERENCE: usize = 256;
const MAX_RELEASES: usize = 32;
const MAX_HISTORY: usize = 50;
const VALIDITY_MS: u64 = 60_000;
const VALIDITY: Duration = Duration::from_millis(VALIDITY_MS);
const RETENTION: Duration = Duration::from_secs(300);
const MAX_PLANS: usize = 128;
const MAX_NOTES: usize = 20;
const MAX_CHANGES: usize = 100;
const MAX_TEXT: usize = 300;

/// The services the host agent may restart or update one at a time. Diagnostics itself,
/// Keycloak and the one-shot jobs are updated with the whole installation (`nabsctl update`).
#[derive(Clone, Copy, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum ServiceId {
    MasterData,
    Registry,
    Documents,
    Ui,
    Sales,
    Procurement,
    Inventory,
    Manufacturing,
    /// The whole installation, in the history of release updates only.
    Stack,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Operation {
    #[default]
    Restart,
    /// To the image that the platform's images.lock names.
    Update,
    /// Back to the image the service ran before its last update.
    Rollback,
    /// The whole stack to a newer release; only through the release-update routes.
    ReleaseUpdate,
}

impl Operation {
    fn is_restart(&self) -> bool {
        *self == Self::Restart
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Target {
    deployment_id: Uuid,
    service_id: ServiceId,
    #[serde(default, skip_serializing_if = "Operation::is_restart")]
    operation: Operation,
}

/// The image reference a service runs now and the one an update or rollback starts.
#[derive(Clone, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Change {
    from: String,
    to: String,
}

fn reference(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_REFERENCE
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".:/@_-".contains(&b))
}

#[derive(Clone, Copy, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RuntimeState {
    Running,
    Exited,
}

#[derive(Clone, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    revision: Uuid,
    state: RuntimeState,
    /// Present exactly for an update or a rollback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    change: Option<Change>,
}

impl Snapshot {
    fn fits(&self, operation: Operation) -> bool {
        !self.revision.is_nil()
            && match (&self.change, operation) {
                (None, Operation::Restart) => true,
                (Some(change), Operation::Update | Operation::Rollback) => {
                    reference(&change.from) && reference(&change.to) && change.from != change.to
                }
                _ => false,
            }
    }
}

/// Installed, available and previous image of one service, as the host agent reports them.
#[derive(Clone, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Release {
    service_id: ServiceId,
    installed: String,
    available: Option<String>,
    previous: Option<String>,
    /// Updated or rolled back on its own, so it no longer runs the image its release names.
    #[serde(default)]
    differs_from_release: bool,
}

/// What a release changed: the `Changelog:` lines of its pull requests, by service or `ui`.
#[derive(Clone, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ReleaseNotes {
    release: String,
    changes: Vec<ChangeNote>,
}

#[derive(Clone, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ChangeNote {
    group: String,
    text: String,
}

/// A third-party part of the stack, such as Keycloak, MongoDB or NATS, and its version.
#[derive(Clone, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Component {
    id: String,
    version: String,
}

/// `YYYY.MM.DD.N`, the name platform CI gives each new images.lock.
fn release_name(value: &str) -> bool {
    let parts: Vec<&str> = value.split('.').collect();
    parts.len() == 4
        && parts.iter().zip([4, 2, 2, 4]).all(|(part, max)| {
            !part.is_empty() && part.len() <= max && part.bytes().all(|b| b.is_ascii_digit())
        })
}

fn short_text(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.chars().count() <= max && !value.chars().any(char::is_control)
}

/// The release list and the agent's latest operations, newest first.
#[derive(Clone, Default, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ReleaseList {
    services: Vec<Release>,
    #[serde(default)]
    history: Vec<Record>,
    /// The release the installation runs; unknown for a development build.
    #[serde(default)]
    release: Option<String>,
    /// A newer release on the platform's main branch, when the host could check.
    #[serde(default)]
    available_release: Option<String>,
    /// Notes of the installed release and of every newer one, newest first.
    #[serde(default)]
    whats_new: Vec<ReleaseNotes>,
    #[serde(default)]
    components: Vec<Component>,
    /// Space, memory and the last backup of the host. Asked for on its own, so that agent and
    /// Diagnostics of different releases understand each other.
    #[serde(skip)]
    host: Option<HostFigures>,
}

/// What the host agent measures on the machine. A value it could not read is absent.
#[derive(Clone, Default, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct HostFigures {
    disk_free_bytes: Option<u64>,
    disk_total_bytes: Option<u64>,
    memory_available_bytes: Option<u64>,
    memory_total_bytes: Option<u64>,
    /// When the newest complete backup in the installation's folder was made.
    last_backup_at_unix_ms: Option<u64>,
}

impl ReleaseList {
    fn valid(&self) -> bool {
        self.services.len() <= MAX_RELEASES
            && self.services.iter().all(|release| {
                reference(&release.installed)
                    && release.available.as_deref().is_none_or(reference)
                    && release.previous.as_deref().is_none_or(reference)
            })
            && self.history.len() <= MAX_HISTORY
            && self.history.iter().all(|record| {
                record
                    .change
                    .as_ref()
                    .is_none_or(|change| reference(&change.from) && reference(&change.to))
            })
            && self.release.as_deref().is_none_or(release_name)
            && self.available_release.as_deref().is_none_or(release_name)
            && self.whats_new.len() <= MAX_NOTES
            && self.whats_new.iter().all(|notes| {
                release_name(&notes.release)
                    && notes.changes.len() <= MAX_CHANGES
                    && notes.changes.iter().all(|change| {
                        super::catalog::valid_id(&change.group)
                            && short_text(&change.text, MAX_TEXT)
                    })
            })
            && self.components.len() <= 8
            && self.components.iter().all(|component| {
                super::catalog::valid_id(&component.id)
                    && short_text(&component.version, 64)
                    && !component.version.contains(char::is_whitespace)
            })
    }
}

/// One restart, update or rollback the host agent ran, for the admin panel.
#[derive(Clone, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Record {
    at_unix_ms: u64,
    actor_id: Uuid,
    service_id: ServiceId,
    operation: Operation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    change: Option<Change>,
    outcome: Reason,
}

#[derive(Serialize)]
struct ReleaseRow {
    #[serde(flatten)]
    release: Release,
    update_available: bool,
}

#[derive(Clone, Serialize, Debug)]
struct Preview {
    preview_id: Uuid,
    target: Target,
    snapshot: Snapshot,
    expires_at_unix_ms: u64,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirmation {
    preview_id: Uuid,
    target: Target,
    #[serde(default)]
    confirm_restart: bool,
    #[serde(default)]
    confirm_update: bool,
}

impl Confirmation {
    fn confirmed(&self) -> bool {
        match self.target.operation {
            Operation::Restart => self.confirm_restart && !self.confirm_update,
            Operation::Update | Operation::Rollback => self.confirm_update && !self.confirm_restart,
            Operation::ReleaseUpdate => false,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Maintenance {
    deployment_id: Uuid,
    on: bool,
    reason: Option<String>,
    revision: Option<Uuid>,
}

trait Host: Send + Sync {
    fn maintenance(&self, actor: Uuid, change: Maintenance) -> BoxFuture<'_, Result<(), Reason>>;

    fn snapshot(&self, target: Target) -> BoxFuture<'_, Result<Snapshot, Reason>>;

    fn releases(&self) -> BoxFuture<'_, Result<ReleaseList, Reason>>;

    // Compare the entire snapshot and check expiry under the shared lifecycle lock
    // before changing anything. The success reason requires a healthy service; a failed
    // update that is back on its previous image is RolledBack. HostUnavailable means no
    // mutation; uncertainty after dispatch requires recovery.
    fn compare_and_run(
        &self,
        actor: Uuid,
        preview: Preview,
    ) -> BoxFuture<'_, Result<Reason, Reason>>;

    /// What an update of the whole stack to `release` would change.
    fn release_plan(
        &self,
        deployment: Uuid,
        release: String,
    ) -> BoxFuture<'_, Result<release_update::Plan, Reason>>;

    /// Runs the agent's fixed whole-stack update; the success reason is UpdateVerified.
    fn update_release(
        &self,
        actor: Uuid,
        deployment: Uuid,
        release: String,
    ) -> BoxFuture<'_, Result<Reason, Reason>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    RestartVerified,
    UpdateVerified,
    /// The host agent is updating the installation; its history tells the result.
    UpdateStarted,
    RolledBack,
    RecoveryRequired,
    InvalidRequest,
    ConfirmationRequired,
    TargetDenied,
    PreviewGone,
    StateChanged,
    HostUnavailable,
    OwnerUnavailable,
    /// Nothing to update to or roll back to.
    NoChange,
    /// This service can only go back together with the whole installation.
    NotAlone,
    /// The host has too little free disk space for the backup and the new images.
    InsufficientSpace,
}

impl Reason {
    fn state(self) -> ProgressState {
        match self {
            Self::RestartVerified => ProgressState::Restarted,
            Self::UpdateVerified => ProgressState::Updated,
            Self::UpdateStarted => ProgressState::Started,
            Self::RolledBack => ProgressState::RolledBack,
            Self::RecoveryRequired => ProgressState::RecoveryRequired,
            _ => ProgressState::NotStarted,
        }
    }

    fn succeeded(self, operation: Operation) -> bool {
        match operation {
            Operation::Restart => self == Self::RestartVerified,
            Operation::Update | Operation::Rollback | Operation::ReleaseUpdate => {
                matches!(self, Self::UpdateVerified | Self::RolledBack)
            }
        }
    }
}

impl IntoResponse for Reason {
    fn into_response(self) -> Response {
        let status = match self {
            Self::RestartVerified | Self::UpdateVerified => StatusCode::OK,
            Self::UpdateStarted => StatusCode::ACCEPTED,
            Self::RolledBack
            | Self::RecoveryRequired
            | Self::HostUnavailable
            | Self::OwnerUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::InvalidRequest | Self::ConfirmationRequired => StatusCode::BAD_REQUEST,
            Self::TargetDenied => StatusCode::FORBIDDEN,
            Self::PreviewGone => StatusCode::GONE,
            Self::StateChanged | Self::NoChange | Self::NotAlone => StatusCode::CONFLICT,
            Self::InsufficientSpace => StatusCode::INSUFFICIENT_STORAGE,
        };
        (
            status,
            Json(Progress {
                state: self.state(),
                reason: self,
            }),
        )
            .into_response()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Progress {
    state: ProgressState,
    reason: Reason,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ProgressState {
    NotStarted,
    RecoveryRequired,
    Restarted,
    Started,
    Updated,
    RolledBack,
}

type Outcome = Shared<BoxFuture<'static, Reason>>;

struct Plan {
    actor: Uuid,
    preview: Preview,
    issued: Instant,
    outcome: Option<Outcome>,
}

struct Boundary {
    deployment: Option<Uuid>,
    host: Arc<dyn Host>,
    versions: super::versions::Targets,
    plans: Mutex<HashMap<Uuid, Plan>>,
    release_plans: release_update::Plans,
}

impl Boundary {
    fn new(deployment: Option<Uuid>, host: impl Host + 'static) -> Self {
        Self {
            deployment,
            host: Arc::new(host),
            versions: super::versions::Targets::default(),
            plans: Mutex::default(),
            release_plans: release_update::Plans::default(),
        }
    }

    fn check_target(&self, target: Target) -> Result<(), Reason> {
        if target.deployment_id.is_nil() {
            return Err(Reason::InvalidRequest);
        }
        match self.deployment {
            Some(id) if id == target.deployment_id => Ok(()),
            Some(_) => Err(Reason::TargetDenied),
            None => Err(Reason::HostUnavailable),
        }
    }

    async fn preview(&self, actor: Uuid, target: Target) -> Result<Preview, Reason> {
        self.check_target(target)?;
        // Older Inventory versions cannot read stock at locations once it is part of the pools.
        if target.operation == Operation::Rollback && target.service_id == ServiceId::Inventory {
            return Err(Reason::NotAlone);
        }
        let snapshot = self.host.snapshot(target).await?;
        if !snapshot.fits(target.operation) {
            return Err(Reason::HostUnavailable);
        }
        let mut plans = self.plans.lock().map_err(|_| Reason::OwnerUnavailable)?;
        let issued = Instant::now();
        plans.retain(|_, plan| issued.duration_since(plan.issued) < RETENTION);
        if plans.len() >= MAX_PLANS {
            return Err(Reason::OwnerUnavailable);
        }
        let mut bytes = [0; 16];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| Reason::OwnerUnavailable)?;
        let preview_id = uuid::Builder::from_random_bytes(bytes).into_uuid();
        let expires_at_unix_ms = unix_ms()
            .and_then(|now| now.checked_add(VALIDITY_MS))
            .ok_or(Reason::OwnerUnavailable)?;
        let preview = Preview {
            preview_id,
            target,
            snapshot,
            expires_at_unix_ms,
        };
        let Entry::Vacant(slot) = plans.entry(preview_id) else {
            return Err(Reason::OwnerUnavailable);
        };
        slot.insert(Plan {
            actor,
            preview: preview.clone(),
            issued,
            outcome: None,
        });
        Ok(preview)
    }

    async fn execute(&self, actor: Uuid, request: Confirmation) -> Reason {
        match self.confirm(actor, request) {
            Ok(outcome) => outcome.await,
            Err(reason) => reason,
        }
    }

    async fn releases(&self) -> Result<(Vec<ReleaseRow>, ReleaseList), Reason> {
        if self.deployment.is_none() {
            return Err(Reason::HostUnavailable);
        }
        let mut list = self.host.releases().await?;
        if !list.valid() {
            return Err(Reason::HostUnavailable);
        }
        let rows = std::mem::take(&mut list.services)
            .into_iter()
            .map(|release| ReleaseRow {
                update_available: release
                    .available
                    .as_ref()
                    .is_some_and(|available| *available != release.installed),
                release,
            })
            .collect();
        Ok((rows, list))
    }

    fn confirm(&self, actor: Uuid, request: Confirmation) -> Result<Outcome, Reason> {
        if !request.confirmed() {
            return Err(Reason::ConfirmationRequired);
        }
        self.check_target(request.target)?;
        let mut plans = self.plans.lock().map_err(|_| Reason::OwnerUnavailable)?;
        let plan = plans
            .get_mut(&request.preview_id)
            .filter(|plan| plan.actor == actor && plan.preview.target == request.target)
            .ok_or(Reason::PreviewGone)?;
        let age = plan.issued.elapsed();
        if age >= RETENTION {
            return Err(Reason::PreviewGone);
        }
        if let Some(outcome) = &plan.outcome {
            tracing::info!(%actor, deployment = %request.target.deployment_id, service = ?request.target.service_id, operation = ?request.target.operation, action = "replay", "Service operation audit");
            return Ok(outcome.clone());
        }
        let now = unix_ms().ok_or(Reason::OwnerUnavailable)?;
        if age >= VALIDITY || now >= plan.preview.expires_at_unix_ms {
            plan.outcome = Some(std::future::ready(Reason::PreviewGone).boxed().shared());
            return Err(Reason::PreviewGone);
        }
        tracing::info!(%actor, deployment = %request.target.deployment_id, service = ?request.target.service_id, operation = ?request.target.operation, change = ?plan.preview.snapshot.change, action = "confirmation_accepted", "Service operation audit");
        // Consume once under the owner lock. The bounded task owns dispatch even
        // if the HTTP caller disconnects, and replays share its terminal result.
        let host = Arc::clone(&self.host);
        let preview = plan.preview.clone();
        let outcome = tokio::spawn(async move {
            let target = preview.target;
            let reason = match host.compare_and_run(actor, preview).await {
                Ok(reason) if reason.succeeded(target.operation) => reason,
                Ok(_) => Reason::RecoveryRequired,
                Err(reason) => reason,
            };
            tracing::info!(%actor, deployment = %target.deployment_id, service = ?target.service_id, operation = ?target.operation, action = "dispatch_outcome", ?reason, "Service operation audit");
            reason
        })
        .map(|result| result.unwrap_or(Reason::RecoveryRequired))
        .boxed()
        .shared();
        plan.outcome = Some(outcome.clone());
        Ok(outcome)
    }
}

pub(super) fn routes(auth: Auth) -> Router {
    let deployment = std::env::var("NABS_RESTART_DEPLOYMENT_ID")
        .ok()
        .and_then(|id| id.parse::<Uuid>().ok())
        .filter(|id| !id.is_nil());
    let boundary = Boundary {
        versions: super::versions::Targets::from_env(),
        ..Boundary::new(deployment, host::LocalHost::from_env())
    };
    router(auth, boundary)
}

/// Which routes a request came through: restarts and updates need their own permission
/// and accept only their own operations.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Restart,
    Update,
    Releases,
}

impl Family {
    fn permission(self) -> &'static str {
        match self {
            Self::Restart => PERMISSION,
            Self::Update => UPDATE_PERMISSION,
            Self::Releases => super::catalog::PERMISSION,
        }
    }

    fn accepts(self, operation: Operation) -> bool {
        match self {
            Self::Restart => operation == Operation::Restart,
            Self::Update => matches!(operation, Operation::Update | Operation::Rollback),
            Self::Releases => false,
        }
    }
}

fn router(auth: Auth, boundary: Boundary) -> Router {
    let boundary = Arc::new(boundary);
    let family = |family: Family, routes: Router<Arc<Boundary>>| {
        routes
            .layer(DefaultBodyLimit::max(1024))
            .route_layer(middleware::from_fn_with_state(
                (auth.clone(), family),
                authorize,
            ))
            .with_state(Arc::clone(&boundary))
    };
    Router::new()
        .merge(family(
            Family::Restart,
            Router::new()
                .route("/v1/admin/service-restarts:preview", post(preview))
                .route("/v1/admin/service-restarts:execute", post(execute)),
        ))
        .merge(family(
            Family::Update,
            Router::new()
                .route("/v1/admin/maintenance", post(maintenance))
                .route("/v1/admin/service-updates:preview", post(preview))
                .route("/v1/admin/service-updates:execute", post(execute))
                .route(
                    "/v1/admin/release-updates:preview",
                    post(release_update::preview),
                )
                .route(
                    "/v1/admin/release-updates:execute",
                    post(release_update::execute),
                ),
        ))
        .merge(family(
            Family::Releases,
            Router::new().route("/v1/admin/service-releases", get(releases)),
        ))
}

async fn authorize(
    State((auth, family)): State<(Auth, Family)>,
    mut request: Request,
    next: Next,
) -> Response {
    let response = match auth.platform_actor(request.headers(), family.permission()) {
        Err(denial) => {
            tracing::info!(action = "authorization_denied", "Service operation audit");
            platform_denial(denial)
        }
        Ok(actor) => {
            let headers = request.headers();
            if request.uri().query().is_some()
                || headers.contains_key(TENANT_HEADER)
                || headers.contains_key(ORGANIZATION_HEADER)
            {
                tracing::info!(%actor, action = "invalid_selectors", "Service operation audit");
                Reason::InvalidRequest.into_response()
            } else {
                request.extensions_mut().insert(actor);
                request.extensions_mut().insert(family);
                next.run(request).await
            }
        }
    };
    ([(header::CACHE_CONTROL, "no-store")], response).into_response()
}

async fn maintenance(
    State(boundary): State<Arc<Boundary>>,
    Extension(actor): Extension<Uuid>,
    input: Result<Json<Maintenance>, JsonRejection>,
) -> Result<Json<serde_json::Value>, Reason> {
    let Json(change) = input.map_err(|_| Reason::InvalidRequest)?;
    boundary.check_deployment(change.deployment_id)?;
    let on = change.on;
    match (on, &change.reason, change.revision) {
        (true, Some(reason), None)
            if !reason.trim().is_empty()
                && reason.chars().count() <= 200
                && !reason.chars().any(char::is_control) => {}
        (false, None, Some(revision)) if !revision.is_nil() => {}
        _ => return Err(Reason::InvalidRequest),
    }
    let outcome = boundary.host.maintenance(actor, change).await;
    tracing::info!(%actor, on, ?outcome, action = "maintenance_change", "Service operation audit");
    outcome?;
    Ok(Json(serde_json::json!({ "on": on })))
}

async fn preview(
    State(boundary): State<Arc<Boundary>>,
    Extension(actor): Extension<Uuid>,
    Extension(family): Extension<Family>,
    input: Result<Json<Target>, JsonRejection>,
) -> Response {
    let result = match input {
        Ok(Json(target)) if family.accepts(target.operation) => {
            boundary.preview(actor, target).await
        }
        _ => Err(Reason::InvalidRequest),
    };
    match result {
        Ok(preview) => {
            tracing::info!(%actor, deployment = %preview.target.deployment_id, service = ?preview.target.service_id, operation = ?preview.target.operation, action = "preview_issued", "Service operation audit");
            Json(preview).into_response()
        }
        Err(reason) => {
            tracing::info!(%actor, action = "preview_rejected", ?reason, "Service operation audit");
            reason.into_response()
        }
    }
}

async fn execute(
    State(boundary): State<Arc<Boundary>>,
    Extension(actor): Extension<Uuid>,
    Extension(family): Extension<Family>,
    input: Result<Json<Confirmation>, JsonRejection>,
) -> Reason {
    let reason = match input {
        Ok(Json(request)) if family.accepts(request.target.operation) => {
            boundary.execute(actor, request).await
        }
        _ => Reason::InvalidRequest,
    };
    tracing::info!(%actor, action = "execute_outcome", ?reason, "Service operation audit");
    reason
}

#[derive(Serialize)]
struct Releases {
    /// The deployment that previews and confirmations name.
    deployment_id: Uuid,
    services: Vec<ReleaseRow>,
    /// The host agent's latest restarts, updates and rollbacks, newest first.
    history: Vec<Record>,
    release: Option<String>,
    available_release: Option<String>,
    whats_new: Vec<ReleaseNotes>,
    components: Vec<Component>,
    host: Option<HostFigures>,
    /// What every reachable service reports on `GET /v1/version`, Diagnostics first.
    builds: Vec<nabs_service_runtime::version::Version>,
}

async fn releases(State(boundary): State<Arc<Boundary>>) -> Response {
    let (result, builds) = tokio::join!(boundary.releases(), boundary.versions.builds());
    match (boundary.deployment, result) {
        (Some(deployment_id), Ok((services, list))) => Json(Releases {
            deployment_id,
            services,
            history: list.history,
            release: list.release,
            available_release: list.available_release,
            whats_new: list.whats_new,
            components: list.components,
            host: list.host,
            builds,
        })
        .into_response(),
        (None, _) => Reason::HostUnavailable.into_response(),
        (_, Err(reason)) => reason.into_response(),
    }
}

#[cfg(test)]
mod tests;
