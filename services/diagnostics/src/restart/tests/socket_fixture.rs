use super::*;
use std::path::PathBuf;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::timeout,
};

const IO_LIMIT: Duration = Duration::from_secs(3);
const SNAPSHOT: &[u8] = br#"{"revision":"00000000-0000-0000-0000-000000000004","state":"running"}"#;

fn snapshot_request() -> Value {
    json!({
        "operation": "snapshot",
        "target": {
            "deployment_id": "00000000-0000-0000-0000-000000000003",
            "service_id": "manufacturing"
        }
    })
}

struct Fixture {
    directory: PathBuf,
    listener: UnixListener,
    uid: u32,
}

impl Fixture {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!("restart-{}", Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let listener = UnixListener::bind(directory.join("agent.sock")).unwrap();
        let (peer, _) = UnixStream::pair().unwrap();
        Self {
            directory,
            listener,
            uid: peer.peer_cred().unwrap().uid(),
        }
    }

    fn host(&self, deadline: Duration) -> host::LocalHost {
        host::LocalHost::fixture(self.directory.join("agent.sock"), self.uid, deadline)
    }

    async fn read(&self) -> (UnixStream, Value) {
        timeout(IO_LIMIT, async {
            let (mut socket, _) = self.listener.accept().await.unwrap();
            let mut request = Vec::new();
            socket.read_to_end(&mut request).await.unwrap();
            assert!(request.len() <= 4096);
            (socket, serde_json::from_slice(&request).unwrap())
        })
        .await
        .unwrap()
    }

    async fn preview(&self, owner: &Boundary) -> Preview {
        let (preview, ()) = tokio::join!(owner.preview(ACTOR, TARGET), async {
            let (mut socket, request) = self.read().await;
            assert_eq!(request, snapshot_request());
            socket.write_all(SNAPSHOT).await.unwrap();
        });
        preview.unwrap()
    }

    fn assert_no_request(&self) {
        assert!(self.listener.accept().now_or_never().is_none());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.directory.join("agent.sock"));
        let _ = fs::remove_dir(&self.directory);
    }
}

#[tokio::test]
async fn signed_http_confirmation_sends_exact_wire_plan_and_shares_one_receipt() {
    let fixture = Fixture::new();
    let app = router(
        auth(&[PERMISSION], &[]),
        Boundary::new(Some(TARGET.deployment_id), fixture.host(IO_LIMIT)),
    );
    let ((status, preview), ()) = tokio::join!(
        call(app.clone(), PREVIEW, Some(BEARER), &[], json!(TARGET)),
        async {
            let (mut socket, request) = fixture.read().await;
            assert_eq!(request, snapshot_request());
            socket.write_all(SNAPSHOT).await.unwrap();
        }
    );
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["target"], snapshot_request()["target"]);
    assert_eq!(
        preview["snapshot"],
        serde_json::from_slice::<Value>(SNAPSHOT).unwrap()
    );
    let confirm = json!({
        "target": TARGET, "preview_id": preview["preview_id"], "confirm_restart": true
    });
    let mut forged = confirm.clone();
    forged["actor_id"] = json!(OTHER_ACTOR);
    assert_eq!(
        call(app.clone(), EXECUTE, Some(BEARER), &[], forged)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    fixture.assert_no_request();
    let (a, b, ()) = tokio::join!(
        call(app.clone(), EXECUTE, Some(BEARER), &[], confirm.clone()),
        call(app.clone(), EXECUTE, Some(BEARER), &[], confirm.clone()),
        async {
            let (mut socket, request) = fixture.read().await;
            assert_eq!(
                request,
                json!({
                    "operation":"execute",
                "dispatch":{
                    "actor_id":"00000000-0000-0000-0000-000000000001",
                    "preview":preview,
                    "confirm_restart":true
                }
                })
            );
            socket
                .write_all(br#"{"state":"restarted","reason":"restart_verified"}"#)
                .await
                .unwrap();
        },
    );
    assert_eq!(
        a,
        (
            StatusCode::OK,
            json!({"state":"restarted","reason":"restart_verified"})
        )
    );
    assert_eq!(b, a);
    fixture.assert_no_request();
}

#[tokio::test]
async fn wrong_peer_and_unreachable_socket_fail_before_sending() {
    let fixture = Fixture::new();
    let wrong = host::LocalHost::fixture(
        fixture.directory.join("agent.sock"),
        fixture.uid ^ 1,
        IO_LIMIT,
    );
    let (result, ()) = tokio::join!(wrong.snapshot(TARGET), async {
        timeout(IO_LIMIT, async {
            let (mut socket, _) = fixture.listener.accept().await.unwrap();
            assert_eq!(
                socket.read_u8().await.unwrap_err().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        })
        .await
        .unwrap();
    });
    assert_eq!(result, Err(Reason::HostUnavailable));
    let missing =
        host::LocalHost::fixture(fixture.directory.join("absent.sock"), fixture.uid, IO_LIMIT);
    assert_eq!(missing.snapshot(TARGET).await, Err(Reason::HostUnavailable));
}

#[tokio::test]
async fn invalid_snapshots_never_issue_previews() {
    let fixture = Fixture::new();
    let owner = Boundary::new(Some(TARGET.deployment_id), fixture.host(IO_LIMIT));
    for reply in [
        json!({"revision":Uuid::nil(),"state":"running"}),
        json!({"revision":INITIAL.revision,"state":"paused"}),
        json!({"revision":INITIAL.revision,"state":"running","extra":true}),
        json!({"state":"restarted","reason":"restart_verified"}),
    ] {
        let (result, ()) = tokio::join!(owner.preview(ACTOR, TARGET), async {
            let (mut socket, _) = fixture.read().await;
            socket
                .write_all(reply.to_string().as_bytes())
                .await
                .unwrap();
        });
        assert_eq!(result.unwrap_err(), Reason::HostUnavailable);
    }
}

#[tokio::test]
async fn expired_preview_never_reaches_the_socket() {
    let fixture = Fixture::new();
    let owner = Boundary::new(Some(TARGET.deployment_id), fixture.host(IO_LIMIT));
    let confirm = confirmation(fixture.preview(&owner).await);
    owner
        .plans
        .lock()
        .unwrap()
        .get_mut(&confirm.preview_id)
        .unwrap()
        .issued -= VALIDITY;
    assert_eq!(owner.execute(ACTOR, confirm).await, Reason::PreviewGone);
    fixture.assert_no_request();
}

#[tokio::test]
async fn refusals_and_invalid_or_lost_dispatch_replies_are_terminal() {
    let fixture = Fixture::new();
    let owner = Boundary::new(Some(TARGET.deployment_id), fixture.host(IO_LIMIT));
    let oversized = format!(
        r#"{{"state":"restarted","reason":"restart_verified"}}{}"#,
        " ".repeat(64 * 1024)
    );
    for (reply, expected) in [
        (
            r#"{"state":"not_started","reason":"target_denied"}"#,
            Reason::TargetDenied,
        ),
        (
            r#"{"state":"not_started","reason":"preview_gone"}"#,
            Reason::PreviewGone,
        ),
        (
            r#"{"state":"not_started","reason":"state_changed"}"#,
            Reason::StateChanged,
        ),
        (
            r#"{"state":"not_started","reason":"host_unavailable"}"#,
            Reason::HostUnavailable,
        ),
        (
            r#"{"state":"recovery_required","reason":"recovery_required"}"#,
            Reason::RecoveryRequired,
        ),
        (
            r#"{"state":"restarted","reason":"target_denied"}"#,
            Reason::RecoveryRequired,
        ),
        (
            r#"{"state":"restarted","reason":"restart_verified","raw":"canary"}"#,
            Reason::RecoveryRequired,
        ),
        (
            r#"{"state":"restarted","reason":"restart_verified","reason":"restart_verified"}"#,
            Reason::RecoveryRequired,
        ),
        (
            r#"{"state":"restarted","reason":"restart_verified"}{}"#,
            Reason::RecoveryRequired,
        ),
        (oversized.as_str(), Reason::RecoveryRequired),
        ("", Reason::RecoveryRequired),
    ] {
        let confirm = confirmation(fixture.preview(&owner).await);
        let (result, ()) = tokio::join!(owner.execute(ACTOR, confirm), async {
            let (mut socket, request) = fixture.read().await;
            assert_eq!(
                request["dispatch"]["preview"]["preview_id"],
                json!(confirm.preview_id)
            );
            // The client may close early when the size bound is exceeded.
            let result = socket.write_all(reply.as_bytes()).await;
            if reply.len() <= 64 * 1024 {
                result.unwrap();
            }
        });
        assert_eq!(result, expected, "response: {reply}");
        assert_eq!(owner.execute(ACTOR, confirm).await, expected);
        fixture.assert_no_request();
    }
}

#[tokio::test]
async fn abandoned_confirmation_keeps_its_bounded_dispatch_and_replay() {
    let fixture = Fixture::new();
    let owner = Arc::new(Boundary::new(
        Some(TARGET.deployment_id),
        fixture.host(Duration::from_millis(500)),
    ));
    let confirm = confirmation(fixture.preview(&owner).await);
    let caller = tokio::spawn({
        let owner = Arc::clone(&owner);
        async move { owner.execute(ACTOR, confirm).await }
    });
    let (mut socket, request) = fixture.read().await;
    assert_eq!(request["operation"], "execute");
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    // Send a valid prefix, but deliberately keep the connection open. Success
    // requires EOF; the total deadline must become a cached uncertain outcome.
    socket
        .write_all(br#"{"state":"restarted","reason":"restart_verified"}"#)
        .await
        .unwrap();
    assert_eq!(
        timeout(IO_LIMIT, owner.execute(ACTOR, confirm))
            .await
            .unwrap(),
        Reason::RecoveryRequired
    );
    assert_eq!(
        owner.execute(ACTOR, confirm).await,
        Reason::RecoveryRequired
    );
    fixture.assert_no_request();
}

#[tokio::test]
async fn releases_come_from_the_agent_and_malformed_references_are_refused() {
    let fixture = Fixture::new();
    let owner = Boundary::new(Some(TARGET.deployment_id), fixture.host(IO_LIMIT));
    let row = |installed: &str| {
        json!({"services": [{"service_id": "sales", "installed": installed,
                             "available": NEW, "previous": null}]})
    };
    for (reply, expected) in [
        (row(OLD), Ok(true)),
        (row(NEW), Ok(false)),
        (row("ghcr.io/x y"), Err(Reason::HostUnavailable)),
        (row(""), Err(Reason::HostUnavailable)),
        (
            json!({"services": [], "history": [{"at_unix_ms": 1, "actor_id": ACTOR,
                   "service_id": "sales", "operation": "update",
                   "change": {"from": OLD, "to": "bad ref"}, "outcome": "update_verified"}]}),
            Err(Reason::HostUnavailable),
        ),
        (
            json!({"services": [{"service_id": "keycloak", "installed": OLD,
                                 "available": null, "previous": null}]}),
            Err(Reason::HostUnavailable),
        ),
    ] {
        let (result, ()) = tokio::join!(owner.releases(), async {
            let (mut socket, request) = fixture.read().await;
            assert_eq!(request, json!({"operation": "releases"}));
            socket
                .write_all(reply.to_string().as_bytes())
                .await
                .unwrap();
            drop(socket);
            if expected.is_err() {
                return;
            }
            let (mut socket, request) = fixture.read().await;
            assert_eq!(request, json!({"operation": "host"}));
            // An agent from before this question refuses it; its releases still count.
            let host = if reply == row(OLD) {
                json!({"disk_free_bytes": 7, "disk_total_bytes": null})
            } else {
                json!({"state": "not_started", "reason": "invalid_request"})
            };
            socket.write_all(host.to_string().as_bytes()).await.unwrap();
        });
        if let Ok((_, list)) = &result {
            assert_eq!(
                list.host.as_ref().and_then(|host| host.disk_free_bytes),
                (reply == row(OLD)).then_some(7)
            );
        }
        assert_eq!(
            result.map(|(rows, _)| rows[0].update_available),
            expected,
            "reply: {reply}"
        );
    }
}
