//! Whole-stack update to the newest release: preview what changes, then confirm. The host
//! agent accepts only the newest release it found itself and runs one fixed sequence.

use super::{Boundary, Reason, VALIDITY, VALIDITY_MS, release_name, unix_ms};
use crate::catalog::valid_id;
use axum::{
    Json,
    extract::{Extension, State, rejection::JsonRejection},
    response::{IntoResponse, Response},
};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const MAX_PENDING: usize = 16;
/// How long a refusal of the host agent is waited for. The update itself restarts this
/// service, so its result can never be the answer.
const REFUSAL: Duration = Duration::from_secs(5);

/// What the agent reports an update would change.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    pub(super) from: Option<String>,
    pub(super) to: String,
    pub(super) images: Vec<String>,
    pub(super) configuration_changed: bool,
    pub(super) nabsctl_changed: bool,
}

impl Plan {
    fn valid(&self, release: &str) -> bool {
        self.to == release
            && self.from.as_deref().is_none_or(release_name)
            && self.images.len() <= 32
            && self.images.iter().all(|image| valid_id(image))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    pub(super) deployment_id: Uuid,
    pub(super) release: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Confirmation {
    pub(super) preview_id: Uuid,
    pub(super) deployment_id: Uuid,
    pub(super) release: String,
    #[serde(default)]
    pub(super) confirm_update: bool,
}

#[derive(Serialize)]
pub(super) struct Preview {
    pub(super) preview_id: Uuid,
    pub(super) deployment_id: Uuid,
    pub(super) release: String,
    pub(super) plan: Plan,
    expires_at_unix_ms: u64,
}

struct Pending {
    actor: Uuid,
    deployment: Uuid,
    pub(super) release: String,
    issued: Instant,
}

/// Issued previews; each confirms once.
#[derive(Default)]
pub(super) struct Plans(Mutex<HashMap<Uuid, Pending>>);

impl Boundary {
    pub(super) async fn release_preview(
        &self,
        actor: Uuid,
        target: Target,
    ) -> Result<Preview, Reason> {
        self.check_deployment(target.deployment_id)?;
        if !release_name(&target.release) {
            return Err(Reason::InvalidRequest);
        }
        let plan = self
            .host
            .release_plan(target.deployment_id, target.release.clone())
            .await?;
        if !plan.valid(&target.release) {
            return Err(Reason::HostUnavailable);
        }
        let mut bytes = [0; 16];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| Reason::OwnerUnavailable)?;
        let preview_id = uuid::Builder::from_random_bytes(bytes).into_uuid();
        let expires_at_unix_ms = unix_ms()
            .and_then(|now| now.checked_add(VALIDITY_MS))
            .ok_or(Reason::OwnerUnavailable)?;
        let mut pending = self
            .release_plans
            .0
            .lock()
            .map_err(|_| Reason::OwnerUnavailable)?;
        pending.retain(|_, plan| plan.issued.elapsed() < VALIDITY);
        if pending.len() >= MAX_PENDING {
            return Err(Reason::OwnerUnavailable);
        }
        pending.insert(
            preview_id,
            Pending {
                actor,
                deployment: target.deployment_id,
                release: target.release.clone(),
                issued: Instant::now(),
            },
        );
        Ok(Preview {
            preview_id,
            deployment_id: target.deployment_id,
            release: target.release,
            plan,
            expires_at_unix_ms,
        })
    }

    pub(super) async fn release_execute(&self, actor: Uuid, request: Confirmation) -> Reason {
        if !request.confirm_update {
            return Reason::ConfirmationRequired;
        }
        if let Err(reason) = self.check_deployment(request.deployment_id) {
            return reason;
        }
        let pending = match self.release_plans.0.lock() {
            Ok(mut pending) => pending.remove(&request.preview_id),
            Err(_) => return Reason::OwnerUnavailable,
        };
        let Some(pending) = pending.filter(|plan| {
            plan.actor == actor
                && plan.deployment == request.deployment_id
                && plan.release == request.release
                && plan.issued.elapsed() < VALIDITY
        }) else {
            return Reason::PreviewGone;
        };
        let host = Arc::clone(&self.host);
        let update = tokio::spawn(async move {
            let (Ok(reason) | Err(reason)) = host
                .update_release(actor, pending.deployment, pending.release)
                .await;
            tracing::info!(%actor, action = "release_update_finished", ?reason, "Service operation audit");
            reason
        });
        match tokio::time::timeout(REFUSAL, update).await {
            Ok(outcome) => outcome.unwrap_or(Reason::OwnerUnavailable),
            Err(_) => Reason::UpdateStarted,
        }
    }

    pub(super) fn check_deployment(&self, deployment: Uuid) -> Result<(), Reason> {
        match self.deployment {
            _ if deployment.is_nil() => Err(Reason::InvalidRequest),
            Some(id) if id == deployment => Ok(()),
            Some(_) => Err(Reason::TargetDenied),
            None => Err(Reason::HostUnavailable),
        }
    }
}

pub(super) async fn preview(
    State(boundary): State<Arc<Boundary>>,
    Extension(actor): Extension<Uuid>,
    input: Result<Json<Target>, JsonRejection>,
) -> Response {
    let result = match input {
        Ok(Json(target)) => boundary.release_preview(actor, target).await,
        Err(_) => Err(Reason::InvalidRequest),
    };
    match result {
        Ok(preview) => {
            tracing::info!(%actor, release = %preview.release, action = "release_preview_issued", "Service operation audit");
            Json(preview).into_response()
        }
        Err(reason) => {
            tracing::info!(%actor, action = "release_preview_rejected", ?reason, "Service operation audit");
            reason.into_response()
        }
    }
}

pub(super) async fn execute(
    State(boundary): State<Arc<Boundary>>,
    Extension(actor): Extension<Uuid>,
    input: Result<Json<Confirmation>, JsonRejection>,
) -> Reason {
    let reason = match input {
        Ok(Json(request)) => boundary.release_execute(actor, request).await,
        Err(_) => Reason::InvalidRequest,
    };
    tracing::info!(%actor, action = "release_update_outcome", ?reason, "Service operation audit");
    reason
}
