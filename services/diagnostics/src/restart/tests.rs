use super::*;
use axum::body::Body;
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::fs;
use tokio::net::{TcpListener, TcpStream};

#[path = "../../../../tests/integration/receipt_identity.rs"]
mod identity_fixture;
use identity_fixture::{AUDIENCE, BEARER, ISSUER, JWKS, SUBJECT};

const ACTOR: Uuid = Uuid::from_u128(1);
const OTHER_ACTOR: Uuid = Uuid::from_u128(2);
const TARGET: Target = Target {
    deployment_id: Uuid::from_u128(3),
    service_id: ServiceId::Manufacturing,
    operation: Operation::Restart,
};
const UPDATE: Target = Target {
    operation: Operation::Update,
    ..TARGET
};
const ROLLBACK: Target = Target {
    operation: Operation::Rollback,
    ..TARGET
};
const INITIAL: Snapshot = Snapshot {
    revision: Uuid::from_u128(4),
    state: RuntimeState::Running,
    change: None,
};
const OLD: &str = "ghcr.io/notbs-org/runtime-manufacturing:1111@sha256:aaaa";
const NEW: &str = "ghcr.io/notbs-org/runtime-manufacturing:2222@sha256:bbbb";

#[derive(Clone)]
struct TestHost(Arc<Mutex<TestRuntime>>);

struct TestRuntime {
    snapshot: Snapshot,
    online: bool,
    readiness_after_restart: bool,
    restart_count: u128,
    installed: &'static str,
    available: Option<&'static str>,
    previous: Option<&'static str>,
    history: Vec<Record>,
}

impl TestRuntime {
    fn change(&self, operation: Operation) -> Result<Option<Change>, Reason> {
        let to = match operation {
            Operation::Restart => return Ok(None),
            Operation::Update => self.available,
            Operation::Rollback => self.previous,
            Operation::ReleaseUpdate => return Err(Reason::InvalidRequest),
        };
        match to {
            Some(to) if to != self.installed => Ok(Some(Change {
                from: self.installed.into(),
                to: to.into(),
            })),
            _ => Err(Reason::NoChange),
        }
    }
}

impl TestHost {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(TestRuntime {
            snapshot: INITIAL,
            online: true,
            readiness_after_restart: true,
            restart_count: 0,
            installed: OLD,
            available: Some(NEW),
            previous: None,
            history: Vec::new(),
        })))
    }

    fn boundary(&self) -> Boundary {
        Boundary::new(Some(TARGET.deployment_id), self.clone())
    }
}

impl Host for TestHost {
    fn maintenance(&self, actor: Uuid, change: Maintenance) -> BoxFuture<'_, Result<(), Reason>> {
        assert_eq!((actor, change.deployment_id), (ACTOR, TARGET.deployment_id));
        async { Ok(()) }.boxed()
    }

    fn snapshot(&self, target: Target) -> BoxFuture<'_, Result<Snapshot, Reason>> {
        async move {
            assert_eq!(target.deployment_id, TARGET.deployment_id);
            assert_eq!(target.service_id, TARGET.service_id);
            let runtime = self.0.lock().unwrap();
            if !runtime.online {
                return Err(Reason::HostUnavailable);
            }
            Ok(Snapshot {
                change: runtime.change(target.operation)?,
                ..runtime.snapshot.clone()
            })
        }
        .boxed()
    }

    fn releases(&self) -> BoxFuture<'_, Result<ReleaseList, Reason>> {
        async move {
            let runtime = self.0.lock().unwrap();
            Ok(ReleaseList {
                services: vec![Release {
                    service_id: ServiceId::Manufacturing,
                    installed: runtime.installed.into(),
                    available: runtime.available.map(Into::into),
                    previous: runtime.previous.map(Into::into),
                    differs_from_release: runtime.previous.is_some(),
                }],
                history: runtime.history.clone(),
                release: Some("2026.12.15.2".into()),
                available_release: Some("2026.12.16.1".into()),
                whats_new: vec![ReleaseNotes {
                    release: "2026.12.16.1".into(),
                    changes: vec![ChangeNote {
                        group: "sales".into(),
                        text: "Orders show the open rest after a partial delivery.".into(),
                    }],
                }],
                components: vec![Component {
                    id: "nats".into(),
                    version: "2.12.15".into(),
                }],
                host: Some(HostFigures {
                    disk_free_bytes: Some(83_000_000_000),
                    disk_total_bytes: Some(220_000_000_000),
                    ..HostFigures::default()
                }),
            })
        }
        .boxed()
    }

    fn compare_and_run(
        &self,
        actor: Uuid,
        preview: Preview,
    ) -> BoxFuture<'_, Result<Reason, Reason>> {
        async move {
            assert_eq!(actor, ACTOR);
            let operation = preview.target.operation;
            let mut runtime = self.0.lock().unwrap();
            if !runtime.online {
                return Err(Reason::HostUnavailable);
            }
            let current = Snapshot {
                change: runtime.change(operation).ok().flatten(),
                ..runtime.snapshot.clone()
            };
            if current != preview.snapshot || unix_ms().unwrap() >= preview.expires_at_unix_ms {
                return Err(Reason::StateChanged);
            }
            runtime.restart_count += 1;
            runtime.snapshot.revision =
                Uuid::from_u128(INITIAL.revision.as_u128() + runtime.restart_count);
            if let Some(change) = &preview.snapshot.change {
                if !runtime.readiness_after_restart {
                    return Ok(Reason::RolledBack);
                }
                runtime.history.insert(
                    0,
                    Record {
                        at_unix_ms: unix_ms().unwrap(),
                        actor_id: actor,
                        service_id: preview.target.service_id,
                        operation,
                        change: Some(change.clone()),
                        outcome: Reason::UpdateVerified,
                    },
                );
                runtime.previous = Some(if change.from == OLD { OLD } else { NEW });
                runtime.installed = if change.to == OLD { OLD } else { NEW };
                return Ok(Reason::UpdateVerified);
            }
            if runtime.readiness_after_restart {
                runtime.snapshot.state = RuntimeState::Running;
                Ok(Reason::RestartVerified)
            } else {
                runtime.snapshot.state = RuntimeState::Exited;
                Err(Reason::RecoveryRequired)
            }
        }
        .boxed()
    }

    fn release_plan(
        &self,
        deployment: Uuid,
        release: String,
    ) -> BoxFuture<'_, Result<release_update::Plan, Reason>> {
        async move {
            assert_eq!(deployment, TARGET.deployment_id);
            if release != NEXT_RELEASE {
                return Err(Reason::NoChange);
            }
            Ok(release_update::Plan {
                from: Some("2026.12.15.2".into()),
                to: release,
                images: vec!["sales".into()],
                configuration_changed: false,
                nabsctl_changed: true,
            })
        }
        .boxed()
    }

    fn update_release(
        &self,
        actor: Uuid,
        deployment: Uuid,
        release: String,
    ) -> BoxFuture<'_, Result<Reason, Reason>> {
        async move {
            assert_eq!((actor, deployment), (ACTOR, TARGET.deployment_id));
            let mut runtime = self.0.lock().unwrap();
            runtime.history.insert(
                0,
                Record {
                    at_unix_ms: unix_ms().unwrap(),
                    actor_id: actor,
                    service_id: ServiceId::Stack,
                    operation: Operation::ReleaseUpdate,
                    change: Some(Change {
                        from: "2026.12.15.2".into(),
                        to: release,
                    }),
                    outcome: Reason::UpdateVerified,
                },
            );
            Ok(Reason::UpdateVerified)
        }
        .boxed()
    }
}

const NEXT_RELEASE: &str = "2026.12.16.1";

#[tokio::test]
async fn release_update_needs_a_fresh_preview_of_the_same_actor() {
    let host = TestHost::new();
    let boundary = host.boundary();
    let target = |release: &str| release_update::Target {
        deployment_id: TARGET.deployment_id,
        release: release.into(),
    };
    assert_eq!(
        boundary
            .release_preview(ACTOR, target("2026.12.14.1"))
            .await
            .err(),
        Some(Reason::NoChange)
    );
    assert_eq!(
        boundary
            .release_preview(ACTOR, target("latest"))
            .await
            .err(),
        Some(Reason::InvalidRequest)
    );
    let preview = boundary
        .release_preview(ACTOR, target(NEXT_RELEASE))
        .await
        .unwrap();
    assert_eq!(preview.plan.images, ["sales"]);
    let confirm = |confirm_update| release_update::Confirmation {
        preview_id: preview.preview_id,
        deployment_id: TARGET.deployment_id,
        release: NEXT_RELEASE.into(),
        confirm_update,
    };
    assert_eq!(
        boundary.release_execute(ACTOR, confirm(false)).await,
        Reason::ConfirmationRequired
    );
    assert_eq!(
        boundary.release_execute(OTHER_ACTOR, confirm(true)).await,
        Reason::PreviewGone
    );
    // The mismatched attempt used the preview up.
    assert_eq!(
        boundary.release_execute(ACTOR, confirm(true)).await,
        Reason::PreviewGone
    );
    let preview = boundary
        .release_preview(ACTOR, target(NEXT_RELEASE))
        .await
        .unwrap();
    let request = release_update::Confirmation {
        preview_id: preview.preview_id,
        ..confirm(true)
    };
    assert_eq!(
        boundary.release_execute(ACTOR, request).await,
        Reason::UpdateVerified
    );
    let history = host.0.lock().unwrap().history.clone();
    assert_eq!(history[0].service_id, ServiceId::Stack);
    assert_eq!(history[0].operation, Operation::ReleaseUpdate);
}

fn confirmation(preview: Preview) -> Confirmation {
    Confirmation {
        preview_id: preview.preview_id,
        target: preview.target,
        confirm_restart: preview.target.operation.is_restart(),
        confirm_update: !preview.target.operation.is_restart(),
    }
}

#[tokio::test]
async fn confirmation_is_one_use_and_bound_to_actor_and_deployment() {
    let host = TestHost::new();
    let boundary = host.boundary();
    let preview = boundary.preview(ACTOR, TARGET).await.unwrap();
    assert_eq!(preview.snapshot, INITIAL);
    assert_eq!(host.0.lock().unwrap().restart_count, 0);
    let request = confirmation(preview);
    assert_eq!(
        boundary.execute(OTHER_ACTOR, request).await,
        Reason::PreviewGone
    );
    assert_eq!(
        boundary
            .execute(
                ACTOR,
                Confirmation {
                    target: Target {
                        deployment_id: OTHER_ACTOR,
                        ..TARGET
                    },
                    ..request
                }
            )
            .await,
        Reason::TargetDenied
    );
    assert_eq!(
        boundary
            .execute(
                ACTOR,
                Confirmation {
                    confirm_restart: false,
                    ..request
                }
            )
            .await,
        Reason::ConfirmationRequired
    );
    assert_eq!(host.0.lock().unwrap().restart_count, 0);

    let (first, second) = tokio::join!(
        boundary.execute(ACTOR, request),
        boundary.execute(ACTOR, request)
    );
    assert_eq!(first, Reason::RestartVerified);
    assert_eq!(second, Reason::RestartVerified);
    assert_eq!(host.0.lock().unwrap().restart_count, 1);
    {
        let mut plans = boundary.plans.lock().unwrap();
        plans.get_mut(&request.preview_id).unwrap().issued -= VALIDITY;
    }
    assert_eq!(
        boundary.execute(ACTOR, request).await,
        Reason::RestartVerified
    );
    {
        let mut plans = boundary.plans.lock().unwrap();
        plans.get_mut(&request.preview_id).unwrap().issued -= RETENTION;
    }
    assert_eq!(boundary.execute(ACTOR, request).await, Reason::PreviewGone);
    assert_eq!(
        host.boundary().execute(ACTOR, request).await,
        Reason::PreviewGone
    );
}

#[tokio::test]
async fn state_revision_and_expiry_are_each_checked_before_mutation() {
    let host = TestHost::new();
    let boundary = host.boundary();
    for changed in [
        Snapshot {
            state: RuntimeState::Exited,
            ..INITIAL
        },
        Snapshot {
            revision: Uuid::from_u128(42),
            ..INITIAL
        },
    ] {
        host.0.lock().unwrap().snapshot = INITIAL;
        let request = confirmation(boundary.preview(ACTOR, TARGET).await.unwrap());
        host.0.lock().unwrap().snapshot = changed;
        assert_eq!(boundary.execute(ACTOR, request).await, Reason::StateChanged);
        host.0.lock().unwrap().snapshot = INITIAL;
        assert_eq!(boundary.execute(ACTOR, request).await, Reason::StateChanged);
    }

    let request = confirmation(boundary.preview(ACTOR, TARGET).await.unwrap());
    boundary
        .plans
        .lock()
        .unwrap()
        .get_mut(&request.preview_id)
        .unwrap()
        .issued -= VALIDITY;
    assert_eq!(boundary.execute(ACTOR, request).await, Reason::PreviewGone);
    assert_eq!(host.0.lock().unwrap().restart_count, 0);
}

#[tokio::test]
async fn outage_and_failed_readiness_require_a_new_preview_after_recovery() {
    let host = TestHost::new();
    let boundary = host.boundary();
    let before_outage = confirmation(boundary.preview(ACTOR, TARGET).await.unwrap());
    host.0.lock().unwrap().online = false;
    assert_eq!(
        boundary.preview(ACTOR, TARGET).await.unwrap_err(),
        Reason::HostUnavailable
    );
    assert_eq!(
        boundary.execute(ACTOR, before_outage).await,
        Reason::HostUnavailable
    );
    {
        let mut runtime = host.0.lock().unwrap();
        runtime.online = true;
        runtime.readiness_after_restart = false;
    }
    assert_eq!(
        boundary.execute(ACTOR, before_outage).await,
        Reason::HostUnavailable
    );
    assert_eq!(host.0.lock().unwrap().restart_count, 0);

    let before_failure = confirmation(boundary.preview(ACTOR, TARGET).await.unwrap());
    assert_eq!(
        boundary.execute(ACTOR, before_failure).await,
        Reason::RecoveryRequired
    );
    host.0.lock().unwrap().readiness_after_restart = true;
    assert_eq!(
        boundary.execute(ACTOR, before_failure).await,
        Reason::RecoveryRequired
    );
    let recovery = boundary.preview(ACTOR, TARGET).await.unwrap();
    assert_eq!(recovery.snapshot.state, RuntimeState::Exited);
    assert_eq!(
        boundary.execute(ACTOR, confirmation(recovery)).await,
        Reason::RestartVerified
    );
    assert_eq!(host.0.lock().unwrap().restart_count, 2);
}

fn auth(platform_grants: &[&str], business_grants: &[&str]) -> Auth {
    let directory = std::env::temp_dir().join(format!("diagnostics-restart-{}", Uuid::new_v4()));
    fs::create_dir(&directory).unwrap();
    let policy = directory.join("policy.json");
    let jwks = directory.join("jwks.json");
    fs::write(&jwks, JWKS).unwrap();
    fs::write(
        &policy,
        json!({
            "issuer": ISSUER,
            "audience": AUDIENCE,
            "principals": {(SUBJECT): {
                "actor_id": ACTOR,
                "platform_permissions": platform_grants,
                "grants": [{
                    "tenant_id": Uuid::from_u128(51),
                    "organization_id": Uuid::from_u128(52),
                    "permissions": business_grants
                }]
            }}
        })
        .to_string(),
    )
    .unwrap();
    let auth = Auth::load(policy.to_str().unwrap(), jwks.to_str().unwrap()).unwrap();
    fs::remove_file(policy).unwrap();
    fs::remove_file(jwks).unwrap();
    fs::remove_dir(directory).unwrap();
    auth
}

async fn call(
    router: Router,
    path: &str,
    token: Option<&str>,
    headers: &[(&str, &str)],
    body: Value,
) -> (StatusCode, Value) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, router).await.unwrap() });
    let socket = TcpStream::connect(address).await.unwrap();
    let (mut client, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .unwrap();
    tasks.spawn(async move { connection.await.unwrap() });
    let mut request = hyper::Request::post(path).header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, token);
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = client
        .send_request(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, body)
}

const PREVIEW: &str = "/v1/admin/service-restarts:preview";
const EXECUTE: &str = "/v1/admin/service-restarts:execute";

fn disabled_router(auth: Auth, deployment: Option<Uuid>) -> Router {
    router(auth, Boundary::new(deployment, host::LocalHost::default()))
}

#[tokio::test]
async fn server_checks_grant_target_and_selectors_and_fails_closed_without_a_host() {
    let operator = disabled_router(auth(&[PERMISSION], &[]), Some(TARGET.deployment_id));
    let observer = disabled_router(
        auth(
            &[
                "platform.health.read",
                "platform.runtime.read",
                "platform.logs.read",
            ],
            &[],
        ),
        Some(TARGET.deployment_id),
    );
    // Even the exact permission string in tenant scope confers no platform authority.
    let company_admin = disabled_router(
        auth(&[], &["tenant.admin", PERMISSION]),
        Some(TARGET.deployment_id),
    );
    let business = disabled_router(
        auth(&[], &["procurement.purchase-order.read"]),
        Some(TARGET.deployment_id),
    );
    let target = json!(TARGET);
    for path in [PREVIEW, EXECUTE] {
        assert_eq!(
            call(operator.clone(), path, None, &[], Value::Null).await.0,
            StatusCode::UNAUTHORIZED
        );
        for denied in [&observer, &company_admin, &business] {
            assert_eq!(
                call(denied.clone(), path, Some(BEARER), &[], Value::Null)
                    .await
                    .0,
                StatusCode::FORBIDDEN
            );
        }
    }
    for selector in [TENANT_HEADER, ORGANIZATION_HEADER] {
        assert_eq!(
            call(
                operator.clone(),
                PREVIEW,
                Some(BEARER),
                &[(selector, "foreign-scope")],
                target.clone()
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
    }
    let foreign = json!(Target {
        deployment_id: OTHER_ACTOR,
        ..TARGET
    });
    assert_eq!(
        call(operator.clone(), PREVIEW, Some(BEARER), &[], foreign)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let invalid =
        json!({"deployment_id": TARGET.deployment_id, "service_id": "synthetic-raw-canary"});
    assert_eq!(
        call(operator.clone(), PREVIEW, Some(BEARER), &[], invalid).await,
        (
            StatusCode::BAD_REQUEST,
            json!({"state": "not_started", "reason": "invalid_request"}),
        )
    );
    assert_eq!(
        call(operator.clone(), PREVIEW, Some(BEARER), &[], target.clone()).await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"state": "not_started", "reason": "host_unavailable"}),
        )
    );
    assert_eq!(
        call(
            operator,
            EXECUTE,
            Some(BEARER),
            &[],
            json!({
                "target": target, "preview_id": Uuid::new_v4(), "confirm_restart": true,
            })
        )
        .await,
        (
            StatusCode::GONE,
            json!({"state": "not_started", "reason": "preview_gone"}),
        )
    );
}

#[cfg(target_os = "linux")]
mod socket_fixture;

#[tokio::test]
async fn one_service_is_updated_rolled_back_and_a_failed_update_returns_to_its_image() {
    let host = TestHost::new();
    let boundary = host.boundary();
    let (releases, list) = boundary.releases().await.unwrap();
    assert!(list.history.is_empty());
    assert_eq!(
        json!(releases),
        json!([{"service_id": "manufacturing", "installed": OLD, "available": NEW,
                "previous": null, "differs_from_release": false, "update_available": true}])
    );
    assert_eq!(
        boundary.preview(ACTOR, ROLLBACK).await.unwrap_err(),
        Reason::NoChange
    );

    let preview = boundary.preview(ACTOR, UPDATE).await.unwrap();
    let change = preview.snapshot.change.clone().unwrap();
    assert_eq!((change.from.as_str(), change.to.as_str()), (OLD, NEW));
    let request = confirmation(preview);
    let restart_confirmation = Confirmation {
        confirm_restart: true,
        confirm_update: false,
        ..request
    };
    assert_eq!(
        boundary.execute(ACTOR, restart_confirmation).await,
        Reason::ConfirmationRequired
    );
    assert_eq!(
        boundary.execute(ACTOR, request).await,
        Reason::UpdateVerified
    );
    let (releases, ReleaseList { history, .. }) = boundary.releases().await.unwrap();
    let releases = json!(releases);
    assert_eq!(
        json!(history),
        json!([{"at_unix_ms": history[0].at_unix_ms, "actor_id": ACTOR,
                "service_id": "manufacturing", "operation": "update",
                "change": {"from": OLD, "to": NEW}, "outcome": "update_verified"}])
    );
    assert_eq!(releases[0]["installed"], NEW);
    assert_eq!(releases[0]["previous"], OLD);
    assert_eq!(releases[0]["update_available"], false);
    assert_eq!(
        boundary.preview(ACTOR, UPDATE).await.unwrap_err(),
        Reason::NoChange
    );

    // Older Inventory versions cannot read today's stock.
    let inventory = Target {
        service_id: ServiceId::Inventory,
        ..ROLLBACK
    };
    assert_eq!(
        boundary.preview(ACTOR, inventory).await.unwrap_err(),
        Reason::NotAlone
    );
    let rollback = boundary.preview(ACTOR, ROLLBACK).await.unwrap();
    assert_eq!(rollback.snapshot.change.as_ref().unwrap().to, OLD);
    assert_eq!(
        boundary.execute(ACTOR, confirmation(rollback)).await,
        Reason::UpdateVerified
    );
    assert_eq!(host.0.lock().unwrap().installed, OLD);

    host.0.lock().unwrap().readiness_after_restart = false;
    let failing = confirmation(boundary.preview(ACTOR, UPDATE).await.unwrap());
    assert_eq!(boundary.execute(ACTOR, failing).await, Reason::RolledBack);
    assert_eq!(host.0.lock().unwrap().installed, OLD);
}

#[tokio::test]
async fn maintenance_requires_a_platform_updater_and_the_observed_hold_to_reopen() {
    let path = "/v1/admin/maintenance";
    let host = TestHost::new();
    let denied = router(auth(&[PERMISSION], &[UPDATE_PERMISSION]), host.boundary());
    let allowed = router(auth(&[UPDATE_PERMISSION], &[]), host.boundary());
    let mut body = json!({"deployment_id": TARGET.deployment_id, "on":true, "reason":"Restore"});
    assert_eq!(
        call(denied, path, Some(BEARER), &[], body.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(allowed.clone(), path, Some(BEARER), &[], body.clone()).await,
        (StatusCode::OK, json!({"on":true}))
    );
    body["deployment_id"] = json!(Uuid::from_u128(71));
    assert_eq!(
        call(allowed.clone(), path, Some(BEARER), &[], body).await.0,
        StatusCode::FORBIDDEN
    );
    let off = json!({"deployment_id":TARGET.deployment_id, "on":false});
    assert_eq!(
        call(allowed, path, Some(BEARER), &[], off).await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn updates_need_their_own_permission_and_routes_accept_only_their_operations() {
    const UPDATES: &str = "/v1/admin/service-updates:preview";
    const UPDATE_EXECUTE: &str = "/v1/admin/service-updates:execute";
    let host = TestHost::new();
    let restarter = router(auth(&[PERMISSION], &[]), host.boundary());
    let updater = router(auth(&[UPDATE_PERMISSION], &[]), host.boundary());
    assert_eq!(
        call(restarter.clone(), UPDATES, Some(BEARER), &[], json!(UPDATE))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(updater.clone(), PREVIEW, Some(BEARER), &[], json!(TARGET))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    for (router, path, target) in [
        (&restarter, PREVIEW, json!(UPDATE)),
        (&updater, UPDATES, json!(TARGET)),
    ] {
        assert_eq!(
            call(router.clone(), path, Some(BEARER), &[], target).await,
            (
                StatusCode::BAD_REQUEST,
                json!({"state": "not_started", "reason": "invalid_request"}),
            )
        );
    }

    let (status, preview) = call(updater.clone(), UPDATES, Some(BEARER), &[], json!(UPDATE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["target"]["operation"], "update");
    assert_eq!(
        preview["snapshot"]["change"],
        json!({"from": OLD, "to": NEW})
    );
    let confirm =
        json!({"target": UPDATE, "preview_id": preview["preview_id"], "confirm_update": true});
    assert_eq!(
        call(updater.clone(), UPDATE_EXECUTE, Some(BEARER), &[], confirm).await,
        (
            StatusCode::OK,
            json!({"state": "updated", "reason": "update_verified"}),
        )
    );
    assert_eq!(
        call(updater, UPDATES, Some(BEARER), &[], json!(UPDATE)).await,
        (
            StatusCode::CONFLICT,
            json!({"state": "not_started", "reason": "no_change"}),
        )
    );
}

#[tokio::test]
async fn releases_need_the_service_read_permission_and_a_host() {
    const RELEASES: &str = "/v1/admin/service-releases";
    let reader = router(
        auth(&[super::super::catalog::PERMISSION], &[]),
        TestHost::new().boundary(),
    );
    let (status, body) = get_json(reader, RELEASES).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["services"][0]["update_available"], true);
    assert_eq!(body["deployment_id"], json!(TARGET.deployment_id));
    assert_eq!(body["history"], json!([]));
    assert_eq!(body["release"], "2026.12.15.2");
    assert_eq!(body["available_release"], "2026.12.16.1");
    assert_eq!(body["whats_new"][0]["changes"][0]["group"], "sales");
    assert_eq!(
        body["components"],
        json!([{"id": "nats", "version": "2.12.15"}])
    );
    assert_eq!(body["host"]["disk_free_bytes"], 83_000_000_000_u64);
    assert_eq!(body["host"]["last_backup_at_unix_ms"], json!(null));
    assert_eq!(body["builds"][0]["service"], "diagnostics");
    let restarter = router(auth(&[PERMISSION], &[]), TestHost::new().boundary());
    assert_eq!(get_json(restarter, RELEASES).await.0, StatusCode::FORBIDDEN);
    let without_host = disabled_router(
        auth(&[super::super::catalog::PERMISSION], &[]),
        Some(TARGET.deployment_id),
    );
    assert_eq!(
        get_json(without_host, RELEASES).await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"state": "not_started", "reason": "host_unavailable"}),
        )
    );
}

async fn get_json(router: Router, path: &str) -> (StatusCode, Value) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, router).await.unwrap() });
    let socket = TcpStream::connect(address).await.unwrap();
    let (mut client, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .unwrap();
    tasks.spawn(async move { connection.await.unwrap() });
    let request = hyper::Request::get(path)
        .header(header::AUTHORIZATION, BEARER)
        .body(Body::empty())
        .unwrap();
    let response = client.send_request(request).await.unwrap();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, body)
}

#[test]
fn release_names_and_notes_from_the_host_are_bounded() {
    assert!(release_name("2026.12.15.2"));
    for bad in [
        "2026.12.15",
        "v2026.12.15.2",
        "2026.12.15.2.1",
        "2026.1x.15.2",
        "",
    ] {
        assert!(!release_name(bad), "{bad}");
    }
    let notes = |group: &str, text: &str| ReleaseList {
        whats_new: vec![ReleaseNotes {
            release: "2026.12.15.2".into(),
            changes: vec![ChangeNote {
                group: group.into(),
                text: text.into(),
            }],
        }],
        ..ReleaseList::default()
    };
    assert!(notes("ui", "Lists remember the sort order.").valid());
    assert!(!notes("UI", "Lists remember the sort order.").valid());
    assert!(!notes("ui", "line\nbreak").valid());
    assert!(!notes("ui", &"x".repeat(301)).valid());
    let unnamed = ReleaseList {
        release: Some("latest".into()),
        ..ReleaseList::default()
    };
    assert!(!unnamed.valid());
}
