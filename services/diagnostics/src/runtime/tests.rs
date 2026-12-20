use super::*;
use serde_json::{Value, json};
use std::fs;
use uuid::uuid;

const PROJECT: &str = "nabs-runtime-proof";
const NOW: u64 = 1_800_000_000_000;
const ACTOR: Uuid = uuid!("7ca82604-3f79-4718-bf3d-d6f5f2eb65a4");
const IMAGE: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn sample() -> Value {
    json!({
        "version": 2,
        "project": PROJECT,
        "state": "fresh",
        "observed_at_unix_ms": NOW,
        "expires_at_unix_ms": NOW + 30_000,
        "services": {
            "worker": {"state": "present", "instances": [
                {
                    "replica": 1, "state": "running", "observed_at_unix_ms": NOW + 1,
                    "started_at_unix_ms": NOW - 999, "uptime_ms": 1000,
                    "restart_count": {"state": "available", "value": 0},
                    "configured_image": "localhost:5000/example/worker:0.1.0",
                    "configured_image_tag": "0.1.0", "image_config_digest": IMAGE,
                    "metrics_at_unix_ms": NOW + 50, "cpu_percent": {"state": "available", "value": 0.0},
                    "memory_bytes": {"state": "available", "value": 4096},
                    "memory_limit_bytes": {"state": "available", "value": 1048576},
                    "writable_layer_bytes": {"state": "unsupported", "value": null},
                    "volume_mount_count": 1, "volume_used_bytes": {"state": "unsupported", "value": null}
                },
                {"replica": 2, "state": "unavailable"}
            ]},
            "missing": {"state": "absent", "instances": []},
            "outside-catalog": {"state": "unavailable", "instances": []}
        },
        "logs": {
            "worker": {
                "state": "available", "gap": "observer_started",
                "started_at_unix_ms": NOW - 5000, "through_unix_ms": NOW,
                "window": {
                    "generation": "75f37f4ab1414233ae0f545ba29787bd", "first": 0,
                    "records": [
                        {"observed_at_unix_ms": NOW - 1200, "service": "worker", "replica": 1,
                         "severity": "info", "code": "job_ready", "correlation_id": null},
                        {"observed_at_unix_ms": NOW - 1000, "service": "worker", "replica": 2,
                         "severity": "info", "code": "job_ready",
                         "correlation_id": "4e80d550-66c3-46cf-a3af-befa04b7dc40"}
                    ]
                }
            },
            "missing": {"state": "unsupported", "gap": null, "started_at_unix_ms": null,
                        "through_unix_ms": null, "window": null},
            "outside-catalog": {"state": "unsupported", "gap": null, "started_at_unix_ms": null,
                                "through_unix_ms": null, "window": null}
        },
        "versions": {"state": "not_configured"}
    })
}

fn catalog() -> catalog::Catalog {
    catalog::Catalog::parse(r#"{"services":[
        {"id":"app-worker","runtime_service":"worker","display_name":"Worker","probe":{"kind":"none"}},
        {"id":"mongo","display_name":"MongoDB","probe":{"kind":"mongodb"}},
        {"id":"missing","display_name":"Absent","probe":{"kind":"none"}}
    ]}"#).unwrap()
}

fn decode(value: &Value) -> Option<Artifact> {
    Artifact::decode(&serde_json::to_vec(value).unwrap(), PROJECT)
}

fn report(value: &Value, now: u64) -> Value {
    let catalog = catalog();
    let artifact = decode(value);
    let report = match &artifact {
        Some(artifact) => RuntimeReport::observed(artifact, &catalog, now),
        None => RuntimeReport::without_scan(RuntimeState::Unavailable),
    };
    serde_json::to_value(report).unwrap()
}

#[test]
fn fresh_scan_preserves_replica_evidence_under_catalog_ids_only() {
    let value = sample();
    let response = report(&value, NOW + 100);
    assert_eq!(response["state"], "fresh");
    let rows = response["services"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0],
        json!({
            "id": "app-worker", "state": "present", "instances": value["services"]["worker"]["instances"]
        })
    );
    assert_eq!(
        rows[1],
        json!({"id": "missing", "state": "absent", "instances": []})
    );
    assert_eq!(
        rows[2],
        json!({"id": "mongo", "state": "unsupported", "instances": []})
    );
    assert!(response.get("logs").is_none());
    assert!(response.get("project").is_none());
    assert!(catalog().service("outside-catalog").is_none());
    assert!(catalog().service("worker").is_none());
}

#[test]
fn stale_future_foreign_unavailable_and_tampered_scans_have_no_current_inventory() {
    let value = sample();
    let expired = report(&value, NOW + 30_000);
    assert_eq!(expired["state"], "stale");
    assert_eq!(expired["expires_at_unix_ms"], NOW + 30_000);
    assert!(expired["services"].is_null());
    assert_eq!(report(&value, NOW - 1)["state"], "unavailable");
    let mut unavailable = value.clone();
    unavailable["state"] = json!("unavailable");
    for field in ["observed_at_unix_ms", "expires_at_unix_ms", "services"] {
        unavailable[field] = Value::Null;
    }
    assert!(decode(&unavailable).is_some());
    assert_eq!(report(&unavailable, NOW)["state"], "unavailable");
    for (field, invalid) in [
        ("/project", json!("foreign")),
        ("/version", json!(1)),
        ("/state", json!("unavailable")),
        ("/expires_at_unix_ms", json!(NOW + 30_001)),
        ("/services/missing/state", json!("present")),
        ("/services/worker/instances/1/replica", json!(1)),
        (
            "/services/worker/instances/0/configured_image",
            json!("https://user:token@host/worker"),
        ),
        (
            "/services/worker/instances/0/configured_image_tag",
            json!("wrong-tag"),
        ),
        (
            "/services/worker/instances/0/image_config_digest",
            json!("sha256:not-a-digest"),
        ),
        (
            "/services/worker/instances/0/restart_count/value",
            Value::Null,
        ),
        (
            "/services/worker/instances/0/memory_bytes/value",
            json!(1_u64 << 53),
        ),
        (
            "/services/worker/instances/0/metrics_at_unix_ms",
            json!(NOW + 500),
        ),
    ] {
        let mut bad = value.clone();
        *bad.pointer_mut(field).unwrap() = invalid;
        let response = report(&bad, NOW + 100);
        assert_eq!(response["state"], "unavailable", "{field}");
        assert!(response["services"].is_null(), "{field}");
    }
    let duplicate = value.to_string().replace(
        "\"services\":{",
        r#""services":{"missing":{"state":"unavailable","instances":[]},"#,
    );
    assert!(Artifact::decode(duplicate.as_bytes(), PROJECT).is_none());
}

#[test]
fn release_evidence_has_independent_freshness_and_no_image_tag_fallback() {
    let mut value = sample();
    value["versions"] = json!({
        "state": "available", "observed_at_unix_ms": NOW + 100,
        "installed": {"platform_version": "0.2.0-nightly.1", "manifest_sha256": &IMAGE[7..]},
        "candidate": {"state": "verified", "relation": "newer",
                      "platform_version": "0.2.0-nightly.2", "manifest_sha256": "a".repeat(64)}
    });
    let fresh_versions = report(&value, NOW + 30_000);
    assert_eq!(fresh_versions["state"], "stale");
    assert_eq!(fresh_versions["versions"], value["versions"]);
    assert_eq!(
        report(&value, NOW + 30_100)["versions"],
        json!({"state": "stale"})
    );
    value["versions"]["installed"]["manifest_sha256"] = json!("bad");
    assert_eq!(
        report(&value, NOW + 100)["versions"],
        json!({"state": "unavailable"})
    );
}

fn log_page(
    value: &Value,
    source: &Source,
    anchor: Option<crate::observation::Anchor>,
) -> Result<Value, StatusCode> {
    let artifact = decode(value).unwrap();
    let now = NOW + 100;
    let Scan::Fresh {
        observed,
        expires,
        services,
    } = artifact.scan(now)
    else {
        panic!("expected current inventory");
    };
    let policy = EventCatalog::parse(
        r#"{"version":1,"services":{"worker":{
        "job_ready":{"severity":"info","correlation":true}
    }}}"#,
    )
    .unwrap();
    let has_cursor = anchor.is_some();
    let report = artifact.logs.0["worker"]
        .report(
            FeedContext {
                id: "app-worker",
                service_name: "worker",
                sample: &services.0["worker"],
                policy: &policy,
                observed,
                expires,
            },
            CursorContext {
                source,
                actor: ACTOR,
                scope: "app-worker",
                now,
            },
            anchor,
            1,
        )?
        .require_continuity(has_cursor)?;
    Ok(serde_json::to_value(report).unwrap())
}

#[test]
fn event_pages_use_policy_replica_generation_and_retained_start() {
    let source = Source::at_path(PROJECT.into(), PathBuf::from(ARTIFACT_PATH)).unwrap();
    let mut value = sample();
    let latest = log_page(&value, &source, None).unwrap();
    assert_eq!(latest["state"], "available");
    assert_eq!(latest["id"], "app-worker");
    assert_eq!(
        latest["page"]["records"][0],
        json!({
            "observed_at_unix_ms": NOW - 1000, "replica": 2, "severity": "info", "code": "job_ready",
            "correlation_id": "4e80d550-66c3-46cf-a3af-befa04b7dc40"
        })
    );
    let cursor = latest["page"]["before_cursor"].as_str().unwrap();
    assert!(matches!(
        source.decode_scoped_cursor(ACTOR, "other", cursor, NOW + 100),
        Err(StatusCode::GONE)
    ));
    let anchor = || {
        source
            .decode_scoped_cursor(ACTOR, "app-worker", cursor, NOW + 100)
            .unwrap()
    };
    let prior = log_page(&value, &source, Some(anchor())).unwrap();
    assert_eq!(prior["page"]["records"][0]["replica"], 1);
    assert_eq!(prior["page"]["gap_before"], true);
    let window = &mut value["logs"]["worker"]["window"];
    window["first"] = json!(1);
    window["records"].as_array_mut().unwrap().remove(0);
    assert_eq!(
        log_page(&value, &source, Some(anchor())),
        Err(StatusCode::GONE)
    );

    let mut value = sample();
    value["logs"]["worker"]["window"]["generation"] = json!("f7af3b84-4b2e-40bd-9db0-026f3d993bcc");
    assert_eq!(
        log_page(&value, &source, Some(anchor())),
        Err(StatusCode::GONE)
    );
    for (field, invalid) in [
        ("service", json!("outside-catalog")),
        ("replica", json!(3)),
        ("severity", json!("warning")),
        ("code", json!("payload_canary")),
        (
            "correlation_id",
            json!("4e80d550-66c3-16cf-a3af-befa04b7dc40"),
        ),
        ("observed_at_unix_ms", json!(NOW)),
    ] {
        let mut bad = sample();
        bad["logs"]["worker"]["window"]["records"][1][field] = invalid;
        let response = log_page(&bad, &source, None).unwrap();
        assert_eq!(response["state"], "unavailable", "{field}");
        assert!(response["page"].is_null(), "{field}");
    }
    let mut bad = sample();
    bad["logs"]["worker"]["window"]["records"][0]["message"] = json!("payload-canary");
    assert!(decode(&bad).is_none());
}

#[tokio::test]
async fn fixed_file_reader_rejects_missing_oversized_and_symlink_artifacts() {
    let root = env::temp_dir().join(format!("diagnostics-v2-proof-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let path = root.join("observation-v2.json");
    let source = Arc::new(Source::at_path(PROJECT.into(), path.clone()).unwrap());
    assert!(source.read(Artifact::decode).await.unwrap().is_none());
    fs::write(&path, sample().to_string()).unwrap();
    assert!(source.read(Artifact::decode).await.unwrap().is_some());
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(5 * 1024 * 1024 + 1)
        .unwrap();
    assert!(source.read(Artifact::decode).await.unwrap().is_none());
    #[cfg(unix)]
    {
        let target = root.join("other.json");
        fs::write(&target, sample().to_string()).unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(source.read(Artifact::decode).await.unwrap().is_none());
        fs::remove_file(target).unwrap();
    }
    fs::remove_file(path).unwrap();
    fs::remove_dir(root).unwrap();
}
