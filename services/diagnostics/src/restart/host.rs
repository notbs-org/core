//! Diagnostics client for the authenticated socket of the installation's host agent.

use super::{
    Host, HostFigures, Maintenance, Preview, Reason, ReleaseList, Snapshot, Target,
    release_update::Plan,
};
use futures_util::{FutureExt, future::BoxFuture};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct LocalHost {
    #[cfg(target_os = "linux")]
    socket: Option<linux::Socket>,
}

impl LocalHost {
    pub(super) fn from_env() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            socket: linux::Socket::configured(
                std::env::var_os("NABS_RESTART_AGENT_SOCKET").map(std::path::PathBuf::from),
                std::env::var("NABS_RESTART_AGENT_UID").ok().as_deref(),
            ),
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn fixture(
        path: std::path::PathBuf,
        uid: u32,
        deadline: std::time::Duration,
    ) -> Self {
        Self {
            socket: Some(linux::Socket::new(path, uid, deadline, deadline)),
        }
    }
}

impl Host for LocalHost {
    fn maintenance(&self, _actor: Uuid, _change: Maintenance) -> BoxFuture<'_, Result<(), Reason>> {
        async move {
            #[cfg(target_os = "linux")]
            if let Some(socket) = &self.socket {
                return socket.maintenance(_actor, _change).await;
            }
            Err(Reason::HostUnavailable)
        }
        .boxed()
    }

    fn snapshot(&self, _target: Target) -> BoxFuture<'_, Result<Snapshot, Reason>> {
        async move {
            #[cfg(target_os = "linux")]
            if let Some(socket) = &self.socket {
                return socket.snapshot(_target).await;
            }
            Err(Reason::HostUnavailable)
        }
        .boxed()
    }

    fn releases(&self) -> BoxFuture<'_, Result<ReleaseList, Reason>> {
        async move {
            #[cfg(target_os = "linux")]
            if let Some(socket) = &self.socket {
                return socket.releases().await;
            }
            Err(Reason::HostUnavailable)
        }
        .boxed()
    }

    fn compare_and_run(
        &self,
        _actor: Uuid,
        _preview: Preview,
    ) -> BoxFuture<'_, Result<Reason, Reason>> {
        async move {
            #[cfg(target_os = "linux")]
            if let Some(socket) = &self.socket {
                return socket.execute(_actor, _preview).await;
            }
            Err(Reason::HostUnavailable)
        }
        .boxed()
    }

    fn release_plan(
        &self,
        _deployment: Uuid,
        _release: String,
    ) -> BoxFuture<'_, Result<Plan, Reason>> {
        async move {
            #[cfg(target_os = "linux")]
            if let Some(socket) = &self.socket {
                return socket.release_plan(_deployment, _release).await;
            }
            Err(Reason::HostUnavailable)
        }
        .boxed()
    }

    fn update_release(
        &self,
        _actor: Uuid,
        _deployment: Uuid,
        _release: String,
    ) -> BoxFuture<'_, Result<Reason, Reason>> {
        async move {
            #[cfg(target_os = "linux")]
            if let Some(socket) = &self.socket {
                return socket.update_release(_actor, _deployment, _release).await;
            }
            Err(Reason::HostUnavailable)
        }
        .boxed()
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{HostFigures, Maintenance, Plan, Preview, Reason, ReleaseList, Snapshot, Target};
    use crate::restart::Progress;
    use serde::{Deserialize, Serialize};
    use std::{path::PathBuf, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixStream,
        sync::Semaphore,
        time::{Instant, timeout_at},
    };
    use uuid::Uuid;

    /// A dispatch carries the preview with both image references.
    const MAX_MESSAGE: u64 = 4096;
    const MAX_REPLY: u64 = 64 * 1024;
    const DEADLINE: Duration = Duration::from_secs(45);
    /// Pulling an image and waiting for health takes longer than a restart.
    const UPDATE_DEADLINE: Duration = Duration::from_secs(900);
    /// A whole-stack update includes a backup and pulls every changed image.
    const RELEASE_DEADLINE: Duration = Duration::from_secs(3600);

    pub(super) struct Socket {
        path: PathBuf,
        uid: u32,
        deadline: Duration,
        update_deadline: Duration,
        in_flight: Semaphore,
    }

    #[derive(Serialize)]
    #[serde(tag = "operation", rename_all = "snake_case")]
    enum Request {
        Maintenance {
            actor_id: Uuid,
            change: Maintenance,
            expires_at_unix_ms: u64,
        },
        Snapshot {
            target: Target,
        },
        Releases,
        Host,
        Execute {
            dispatch: Dispatch,
        },
        ReleasePlan {
            deployment_id: Uuid,
            release: String,
        },
        UpdateRelease {
            actor_id: Uuid,
            deployment_id: Uuid,
            release: String,
            confirm_update: bool,
        },
    }

    #[derive(Serialize)]
    struct Dispatch {
        actor_id: Uuid,
        preview: Preview,
        /// Named as in the first restart agent, which still reads it.
        confirm_restart: bool,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Reply {
        Maintenance { on: bool },
        Snapshot(Snapshot),
        Releases(ReleaseList),
        Progress(Progress),
        ReleasePlan(Plan),
        // Every field is optional: last, so that it takes no other reply.
        Host(HostFigures),
    }

    impl Socket {
        pub(super) fn new(
            path: PathBuf,
            uid: u32,
            deadline: Duration,
            update_deadline: Duration,
        ) -> Self {
            Self {
                path,
                uid,
                deadline,
                update_deadline,
                in_flight: Semaphore::new(1),
            }
        }

        pub(super) fn configured(path: Option<PathBuf>, uid: Option<&str>) -> Option<Self> {
            let path = path.filter(|path| path.is_absolute())?;
            let uid = uid?.parse().ok()?;
            Some(Self::new(path, uid, DEADLINE, UPDATE_DEADLINE))
        }

        pub(super) async fn maintenance(
            &self,
            actor_id: Uuid,
            change: Maintenance,
        ) -> Result<(), Reason> {
            let wanted = change.on;
            let expires_at_unix_ms = crate::unix_ms()
                .and_then(|now| now.checked_add(15_000))
                .ok_or(Reason::OwnerUnavailable)?;
            match self
                .exchange(Request::Maintenance {
                    actor_id,
                    change,
                    expires_at_unix_ms,
                })
                .await?
            {
                Reply::Maintenance { on } if on == wanted => Ok(()),
                Reply::Progress(progress)
                    if matches!(
                        progress.reason,
                        Reason::TargetDenied
                            | Reason::InvalidRequest
                            | Reason::StateChanged
                            | Reason::HostUnavailable
                    ) =>
                {
                    Err(progress.reason)
                }
                _ => Err(Reason::RecoveryRequired),
            }
        }

        pub(super) async fn snapshot(&self, target: Target) -> Result<Snapshot, Reason> {
            match self.exchange(Request::Snapshot { target }).await? {
                Reply::Snapshot(snapshot) if !snapshot.revision.is_nil() => Ok(snapshot),
                Reply::Progress(progress) => match progress.reason {
                    Reason::TargetDenied | Reason::RecoveryRequired | Reason::NoChange => {
                        Err(progress.reason)
                    }
                    _ => Err(Reason::HostUnavailable),
                },
                _ => Err(Reason::HostUnavailable),
            }
        }

        pub(super) async fn releases(&self) -> Result<ReleaseList, Reason> {
            let Reply::Releases(mut releases) = self.exchange(Request::Releases).await? else {
                return Err(Reason::HostUnavailable);
            };
            // An older agent refuses the question; the releases count without the answer.
            if releases.valid()
                && let Ok(Reply::Host(host)) = self.exchange(Request::Host).await
            {
                releases.host = Some(host);
            }
            Ok(releases)
        }

        pub(super) async fn execute(
            &self,
            actor_id: Uuid,
            preview: Preview,
        ) -> Result<Reason, Reason> {
            let operation = preview.target.operation;
            let request = Request::Execute {
                dispatch: Dispatch {
                    actor_id,
                    preview,
                    confirm_restart: true,
                },
            };
            match self.exchange(request).await? {
                Reply::Progress(progress) if progress.reason.succeeded(operation) => {
                    Ok(progress.reason)
                }
                Reply::Progress(progress) => Err(progress.reason),
                _ => Err(Reason::RecoveryRequired),
            }
        }

        pub(super) async fn release_plan(
            &self,
            deployment_id: Uuid,
            release: String,
        ) -> Result<Plan, Reason> {
            let request = Request::ReleasePlan {
                deployment_id,
                release,
            };
            match self.exchange(request).await? {
                Reply::ReleasePlan(plan) => Ok(plan),
                Reply::Progress(progress) => match progress.reason {
                    Reason::TargetDenied
                    | Reason::NoChange
                    | Reason::InsufficientSpace
                    | Reason::RecoveryRequired => Err(progress.reason),
                    _ => Err(Reason::HostUnavailable),
                },
                _ => Err(Reason::HostUnavailable),
            }
        }

        pub(super) async fn update_release(
            &self,
            actor_id: Uuid,
            deployment_id: Uuid,
            release: String,
        ) -> Result<Reason, Reason> {
            let request = Request::UpdateRelease {
                actor_id,
                deployment_id,
                release,
                confirm_update: true,
            };
            match self.exchange(request).await? {
                Reply::Progress(progress) if progress.reason == Reason::UpdateVerified => {
                    Ok(progress.reason)
                }
                Reply::Progress(progress) => Err(progress.reason),
                _ => Err(Reason::RecoveryRequired),
            }
        }

        async fn exchange(&self, request: Request) -> Result<Reply, Reason> {
            // The agent serves requests serially. Avoid queuing socket work in Diagnostics.
            let _slot = self
                .in_flight
                .try_acquire()
                .map_err(|_| Reason::HostUnavailable)?;
            let bytes = serde_json::to_vec(&request).map_err(|_| Reason::HostUnavailable)?;
            if bytes.len() as u64 > MAX_MESSAGE {
                return Err(Reason::HostUnavailable);
            }
            let deadline = Instant::now()
                + match &request {
                    Request::Execute { dispatch }
                        if !dispatch.preview.target.operation.is_restart() =>
                    {
                        self.update_deadline
                    }
                    Request::UpdateRelease { .. } => RELEASE_DEADLINE,
                    _ => self.deadline,
                };
            let mut stream = timeout_at(deadline, UnixStream::connect(&self.path))
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or(Reason::HostUnavailable)?;
            if !stream.peer_cred().is_ok_and(|peer| peer.uid() == self.uid) {
                return Err(Reason::HostUnavailable);
            }

            // From the first write onward a lost reply does not rule out dispatch.
            let invalid_reply = match request {
                Request::Snapshot { .. }
                | Request::Releases
                | Request::Host
                | Request::ReleasePlan { .. } => Reason::HostUnavailable,
                Request::Execute { .. }
                | Request::UpdateRelease { .. }
                | Request::Maintenance { .. } => Reason::RecoveryRequired,
            };
            let bytes = timeout_at(deadline, async {
                stream.write_all(&bytes).await?;
                stream.shutdown().await?;
                let mut reply = Vec::new();
                stream.take(MAX_REPLY + 1).read_to_end(&mut reply).await?;
                Ok::<_, std::io::Error>(reply)
            })
            .await
            .ok()
            .and_then(Result::ok)
            .filter(|reply| reply.len() as u64 <= MAX_REPLY)
            .ok_or(invalid_reply)?;
            let reply = serde_json::from_slice(&bytes).map_err(|_| invalid_reply)?;
            if let Reply::Progress(progress) = &reply
                && (progress.reason == Reason::OwnerUnavailable
                    || progress.reason.state() != progress.state)
            {
                return Err(invalid_reply);
            }
            Ok(reply)
        }
    }

    #[cfg(test)]
    #[test]
    fn socket_requires_explicit_absolute_path_and_numeric_uid() {
        let absolute = || Some(PathBuf::from("/run/fixture/agent.sock"));
        assert!(Socket::configured(None, Some("42")).is_none());
        assert!(Socket::configured(Some("agent.sock".into()), Some("42")).is_none());
        assert!(Socket::configured(absolute(), None).is_none());
        assert!(Socket::configured(absolute(), Some("operator")).is_none());
        assert!(Socket::configured(absolute(), Some("42")).is_some());
    }
}
