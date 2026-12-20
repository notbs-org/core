"""Probe the real application endpoints before, during and after a Compose stop."""
import json
import os
import subprocess
from time import monotonic, sleep
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen
from uuid import uuid4

from delivery import broker_probe, eventually
from identity_fixture import ORGANIZATION, SCOPED_DEMO_SUBJECT, TENANT, token
from smoke import env, request


ORIGIN = f"http://127.0.0.1:{os.getenv('NABS_DIAGNOSTICS_PORT', '8091')}"
COMPOSE = ["docker", "compose", "-f", "compose.yaml", "-f", "compose.delivery.yaml",
           "-f", "compose.manufacturing.yaml", "-f", "compose.diagnostics.yaml"]
HEARTBEAT = "v1.diagnostics.system.article-delivery.event.service.heartbeat.v1"
FOREIGN_HEARTBEATS = "v1.diagnostics.system.*.event.service.heartbeat.v1"
STREAM = "NABS_BUSINESS_EVENTS_V1"
BUSINESS_FILTER = "v1.business.*.*.event.*.*.*"
CONSUMERS = ("article-receipts", "inventory-sales-v1", "procurement-material-plans-v1")
NATS_PATH = "/v1/admin/nats"


def query(credential=None, path="/v1/admin/application-health", *, method="GET", headers=None):
    headers = dict(headers or {})
    if credential is not None:
        headers["Authorization"] = f"Bearer {credential}"
    try:
        with urlopen(Request(ORIGIN + path, headers=headers, method=method), timeout=8) as response:
            assert response.headers["Cache-Control"] == "no-store"
            return response.status, json.load(response)
    except HTTPError as error:
        private_paths = (NATS_PATH, "/v1/admin/services", "/v1/admin/databases",
                         "/v1/admin/runtime", "/v1/admin/diagnostic-logs")
        if path.split("?", 1)[0] in private_paths and error.status != 405:
            assert error.headers["Cache-Control"] == "no-store"
            assert error.headers["Content-Type"] == "application/problem+json"
            assert json.loads(error.read())["status"] == error.status
        return error.status, None


def wait(credential, desired, matches=lambda _: True):
    deadline = monotonic() + 30
    while monotonic() < deadline:
        try:
            status, report = query(credential)
        except URLError:
            sleep(0.5)
            continue
        assert status == 200
        states = {entry["service"]: entry["readiness"] for entry in report["application_checks"]}
        if all(states[name] == state for name, state in desired.items()) and matches(report):
            return report
        sleep(0.5)
    raise RuntimeError(f"Application checks did not transition to {desired}")


def check_broker_permissions():
    subjects = (
        "$JS.API.STREAM.MSG.GET.NABS_BUSINESS_EVENTS_V1",
        f"$JS.API.STREAM.DELETE.DIAG_NOT_A_REAL_STREAM_{uuid4().hex}",
        "$JS.API.CONSUMER.MSG.NEXT.NABS_BUSINESS_EVENTS_V1.article-receipts",
        "$JS.API.CONSUMER.MSG.NEXT.NABS_BUSINESS_EVENTS_V1.inventory-sales-v1",
        "$JS.API.CONSUMER.MSG.NEXT.NABS_BUSINESS_EVENTS_V1.procurement-material-plans-v1",
        "$JS.API.STREAM.LIST",
        "$JS.API.CONSUMER.LIST.NABS_BUSINESS_EVENTS_V1",
        "$SYS.REQ.SERVER.PING.CONNZ",
        "v1.config.system.article-delivery.event.heartbeat.changed.v1",
        HEARTBEAT,
    )
    # Test the delete ACL without targeting a real stream.
    output = broker_probe(COMPOSE, "platform_diagnostics", env["DEV_NATS_DIAGNOSTICS_PASSWORD"], [
        "SUB _INBOX.article-consumer.> 1", f"SUB {FOREIGN_HEARTBEATS} 2",
        *(command for subject in subjects for command in (f"PUB {subject} 1", "!")),
    ])
    for denied in (*subjects, "_INBOX.article-consumer.>", FOREIGN_HEARTBEATS):
        assert any("Permissions Violation" in line and denied in line for line in output.splitlines()), denied


def wait_nats(credential, state, predicate=lambda _: True):
    def observe():
        try:
            status, report = query(credential, NATS_PATH)
        except URLError:
            return None
        assert status == 200 and report["expires_at_unix_ms"] == report["observed_at_unix_ms"] + 10_000
        assert set(report) == {"observed_at_unix_ms", "expires_at_unix_ms", "server", "jetstream", "unobserved"}
        assert report["unobserved"] == dict.fromkeys(
            ("connections", "traffic_rates", "quarantine", "correlation_history"), "unavailable",
        )
        assert report["jetstream"]["stream"]["name"] == STREAM
        assert tuple(row["name"] for row in report["jetstream"]["consumers"]) == CONSUMERS
        if report["server"]["state"] == state and predicate(report):
            return report
        return None

    return eventually(observe, f"NATS diagnostics {state}")


def check_nats_denials(credential):
    assert query(None, NATS_PATH)[0] == 401
    assert query(token(subject="synthetic-nats-operator", aud="unrelated-service"), NATS_PATH)[0] == 401
    for subject in ("synthetic-writer", "synthetic-tenant-admin", "synthetic-platform"):
        assert query(token(subject=subject), NATS_PATH)[0] == 403, subject
    demo = token(subject=SCOPED_DEMO_SUBJECT)
    assert query(demo)[0] == 200 and query(demo, NATS_PATH)[0] == 403
    scope_headers = {"x-nabs-tenant": TENANT, "x-nabs-organization": ORGANIZATION}
    assert query(token(subject="synthetic-tenant-admin"), NATS_PATH, headers=scope_headers)[0] == 403
    for header, scope in scope_headers.items():
        assert query(credential, NATS_PATH, headers={header: scope})[0] == 400
    assert query(credential, NATS_PATH + "?stream=other")[0] == 400
    assert query(credential, NATS_PATH + "?")[0] == 400
    assert query(None, NATS_PATH + "?stream=other")[0] == 401
    for method in ("POST", "DELETE"):
        assert query(credential, NATS_PATH, method=method)[0] == 405


def provisioner(commands):
    return broker_probe(COMPOSE, "provisioner", env["DEV_NATS_ADMIN_PASSWORD"], commands)


def broker_request(subject, value):
    inbox = "_INBOX.diagnostics-proof"
    body = json.dumps(value, separators=(",", ":"), ensure_ascii=True)
    lines = provisioner([f"SUB {inbox} 1", f"PUB {subject} {inbox} {len(body)}", body]).splitlines()
    frame = next(i for i, line in enumerate(lines) if line.startswith(f"MSG {inbox} "))
    return json.loads(lines[frame + 1])


def check_nats_metrics(credential):
    """Prove projection using real stream metadata, a pending message and a forced redelivery."""
    require_isolated_project()
    inventory = CONSUMERS[1]
    query_consumer = f"$JS.API.CONSUMER.INFO.{STREAM}.{inventory}"
    assert broker_request(query_consumer, {})["error"]["err_code"] == 10014
    info = broker_request(f"$JS.API.STREAM.INFO.{STREAM}", {})
    original_config = info["config"]
    assert original_config["subjects"] == [BUSINESS_FILTER]

    reachable = wait_nats(credential, "reachable", lambda report: report["jetstream"]["readiness"] == "ready")
    assert reachable["server"]["observer_connection"] == "connected"
    assert reachable["server"]["observer_successful_connections"] >= 1
    assert reachable["jetstream"]["account_storage"]["file_bytes"] > 0
    assert reachable["jetstream"]["stream"]["metrics"]["max_bytes"] == original_config["max_bytes"]
    assert reachable["jetstream"]["consumers"][1]["metrics"] is None

    fixture_scope = str(uuid4())
    subject = f"v1.business.{fixture_scope}.diagnostics-proof.event.test.queued.v1"
    withheld_subject = f"synthetic-diagnostics-private.{uuid4()}"
    metadata_canary = f"diagnostics-metadata-canary-{uuid4()}"
    payload_canary = f"diagnostics-payload-canary-{uuid4()}"
    stream_update = f"$JS.API.STREAM.UPDATE.{STREAM}"

    def sample_consumer(pending, ack_pending, redelivered):
        def matches(report):
            metrics = report["jetstream"]["consumers"][1]["metrics"]
            return metrics is not None and (metrics["pending"], metrics["ack_pending"], metrics["redelivered"]) == (
                pending, ack_pending, redelivered,
            )

        report = wait_nats(credential, "reachable", matches)
        stream = report["jetstream"]["stream"]["metrics"]
        assert set(stream) == {"messages", "bytes", "storage", "max_bytes", "subject_filter", "other_subject_filters"}
        assert stream["messages"] >= 1 and stream["bytes"] > 0 and stream["storage"] == "file"
        assert stream["subject_filter"] == BUSINESS_FILTER and stream["other_subject_filters"]
        wire = json.dumps(report)
        for canary in (fixture_scope, withheld_subject, metadata_canary, payload_canary):
            assert canary not in wire
        return report["jetstream"]["consumers"][1]["metrics"]

    def pull():
        lines = provisioner(["SUB _INBOX.diagnostics-pull 1",
                             f"PUB $JS.API.CONSUMER.MSG.NEXT.{STREAM}.{inventory} _INBOX.diagnostics-pull 1",
                             "1"]).splitlines()
        frame = next(i for i, line in enumerate(lines) if line.startswith(f"MSG {subject} "))
        assert payload_canary in lines[frame + 1]
        ack = lines[frame].split()[3]
        assert ack.startswith(f"$JS.ACK.{STREAM}.{inventory}.")
        return ack

    created = False
    sequence = None
    try:
        updated = broker_request(stream_update, {
            **original_config, "description": metadata_canary, "subjects": [BUSINESS_FILTER, withheld_subject],
        })
        assert updated["config"]["description"] == metadata_canary
        consumer = broker_request(f"$JS.API.CONSUMER.DURABLE.CREATE.{STREAM}.{inventory}", {
            "stream_name": STREAM,
            "config": {"durable_name": inventory, "ack_policy": "explicit", "filter_subject": subject,
                       "description": metadata_canary, "ack_wait": 30_000_000_000},
        })
        assert consumer["name"] == inventory
        created = True
        publish = broker_request(subject, {"canary": payload_canary})
        assert publish["stream"] == STREAM
        sequence = publish["seq"]
        before = sample_consumer(1, 0, 0)
        assert before["delivered_consumer_sequence"] == before["ack_floor_consumer_sequence"] == 0
        first_ack = pull()
        assert sample_consumer(0, 1, 0)["delivered_consumer_sequence"] == 1
        provisioner([f"PUB {first_ack} 4", "-NAK"])
        second_ack = pull()
        retry = sample_consumer(0, 1, 1)
        assert retry["delivered_consumer_sequence"] == 2 and retry["ack_floor_consumer_sequence"] == 0
        provisioner([f"PUB {second_ack} 4", "+ACK"])
        assert sample_consumer(0, 0, 0)["ack_floor_consumer_sequence"] == 2
    finally:
        if created:
            removed_consumer = broker_request(f"$JS.API.CONSUMER.DELETE.{STREAM}.{inventory}", {})
        if sequence is not None:
            removed_message = broker_request(f"$JS.API.STREAM.MSG.DELETE.{STREAM}", {"seq": sequence})
        restored = broker_request(stream_update, original_config)
        assert restored["config"]["subjects"] == original_config["subjects"]
        assert not created or removed_consumer["success"]
        assert sequence is None or removed_message["success"]
    return reachable


def check_nats_unavailable(credential):
    report = wait_nats(credential, "unavailable")
    jetstream = report["jetstream"]
    assert jetstream["readiness"] == "unreachable"
    assert jetstream["account_storage"] is jetstream["stream"]["metrics"] is None
    assert all(consumer["metrics"] is None for consumer in jetstream["consumers"])


def require_isolated_project():
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Diagnostics tests need a named isolated Compose project")


def heartbeat(credential, state, *, different_from=None):
    def matches(report):
        observation = report["article_relay_heartbeat"]
        return observation["state"] == state and (
            different_from is None or observation["instance_id"] != different_from)

    return wait(credential, {}, matches)["article_relay_heartbeat"]


def check_heartbeat(credential):
    baseline = heartbeat(credential, "fresh")
    delay = baseline["interval_seconds"]
    assert isinstance(delay, int) and delay > 0
    assert 0 <= baseline["age_seconds"] < delay * 3
    assert baseline["instance_id"]

    try:
        subprocess.run([*COMPOSE, "stop", "article-relay"], check=True, timeout=40)
        assert heartbeat(credential, "unavailable") == {
            "state": "unavailable", "interval_seconds": None, "instance_id": None, "age_seconds": None,
        }
    finally:
        subprocess.run([*COMPOSE, "start", "article-relay"], check=True, timeout=40)
    resumed = heartbeat(credential, "fresh", different_from=baseline["instance_id"])
    assert resumed["instance_id"] and resumed["interval_seconds"] == delay

    result = subprocess.run(
        [*COMPOSE, "run", "--rm", "--no-deps", "-T", "article-config-reader"],
        capture_output=True, text=True, check=True, timeout=25,
    )
    config = json.loads(result.stdout)
    assert config["heartbeatSeconds"] == delay

    def set_interval(expected, seconds):
        subprocess.run(
            [*COMPOSE, "exec", "-T", "article-relay", "/usr/local/bin/article-delivery",
             "set-heartbeat", str(expected), str(seconds)], check=True, timeout=25,
        )

    set_interval(config["revision"], 0)
    try:
        assert heartbeat(credential, "disabled") == {
            "state": "disabled", "interval_seconds": 0, "instance_id": None, "age_seconds": None,
        }
    finally:
        set_interval(config["revision"] + 1, delay)
    assert heartbeat(credential, "fresh")["interval_seconds"] == delay


if __name__ == "__main__":
    require_isolated_project()
    credential = token(subject="synthetic-platform")
    nats_operator = token(subject="synthetic-nats-operator")
    before = wait(credential, {"master-data": "ready", "manufacturing": "ready", "jetstream": "ready"},
                  lambda report: all(report["jetstream"][key] is not None for key in ("stream", "consumer")))
    # Neither business durable has been installed in this application-readiness stack yet.
    assert before["jetstream"]["pipeline_consumers"] == {
        "inventory_sales": None, "procurement_material_plans": None,
    }
    assert query()[0] == 401
    assert query(token())[0] == 403  # Tenant writer is not a platform monitor.
    assert request("/v1/partners", bearer=credential)[0] == 403
    check_broker_permissions()
    check_nats_denials(nats_operator)
    count = before["jetstream"]["stream"]["messages"]
    article = json.dumps({"sku": f"DIAG-{uuid4().hex[:12].upper()}", "name": "Diagnostic fixture"}).encode()
    assert request("/v1/articles:register", article)[0] == 201
    wait(credential, {"jetstream": "ready"},
         lambda report: (report["jetstream"]["stream"] or {}).get("messages", 0) > count)
    nats_before = check_nats_metrics(nats_operator)
    try:
        subprocess.run([*COMPOSE, "stop", "manufacturing"], check=True, timeout=40)
        down = wait(credential, {"manufacturing": "unreachable", "master-data": "ready"})
        assert down["observed_at_unix_ms"] > before["observed_at_unix_ms"]
    finally:
        subprocess.run([*COMPOSE, "start", "manufacturing"], check=True, timeout=40)
    wait(credential, {"manufacturing": "ready"})
    try:
        subprocess.run([*COMPOSE, "stop", "nats"], check=True, timeout=40)
        down = wait(credential, {"jetstream": "unreachable", "manufacturing": "ready"})
        assert down["jetstream"] == {"stream": None, "consumer": None, "pipeline_consumers": {
            "inventory_sales": None, "procurement_material_plans": None,
        }}
        assert down["article_relay_heartbeat"]["state"] == "unavailable"
        check_nats_unavailable(nats_operator)
    finally:
        subprocess.run([*COMPOSE, "start", "nats"], check=True, timeout=40)
    wait(credential, {"jetstream": "ready"},
         lambda report: (report["jetstream"]["stream"] or {}).get("messages", 0) > count)
    wait_nats(nats_operator, "reachable", lambda report: (
        report["server"]["observer_successful_connections"] >
        nats_before["server"]["observer_successful_connections"] and
        report["jetstream"]["stream"]["metrics"] is not None and
        report["jetstream"]["consumers"][1]["metrics"] is None
    ))
    check_heartbeat(credential)
    print("Platform-only readiness, live NATS diagnostics/redaction, heartbeat/recovery and broker ACLs passed")
