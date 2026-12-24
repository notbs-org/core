"""Verify authorized catalog and MongoDB observations on the isolated business stack."""
import json
import os
from pathlib import Path
from secrets import token_hex
import subprocess
from tempfile import TemporaryDirectory
from time import time_ns
from urllib.error import URLError

from delivery import eventually
from diagnostics import COMPOSE, query, require_isolated_project
from identity_fixture import ORGANIZATION, SCOPED_DEMO_SUBJECT, TENANT, token
from smoke import mongo_tool


SERVICES = "/v1/admin/services"
DATABASES = "/v1/admin/databases"
RUNTIME = "/v1/admin/runtime"
EVENTS = "/v1/admin/diagnostic-logs?service=manufacturing"
MANUFACTURING = {
    "id": "manufacturing",
    "display_name": "Manufacturing",
    "probe": {"kind": "http", "host": "manufacturing", "port": 8090,
              "path": "/health/ready", "ready_status": 204},
}
CATALOG = {"services": [
    MANUFACTURING,
    {"id": "mongo", "display_name": "MongoDB", "probe": {"kind": "mongodb"}},
    {"id": "jetstream", "display_name": "NATS / JetStream", "probe": {"kind": "jetstream"}},
    {"id": "worker", "display_name": "Example worker", "probe": {"kind": "none"}},
    {"id": "diagnostics", "display_name": "Diagnostics", "probe": {"kind": "diagnostics"}},
]}
ALLOWLIST = {"databases": [
    {"name": "diagnostics_metrics", "owner_service": "worker", "collections": [
        {"name": "entries", "index_names": ["by_kind"]}, {"name": "missing"}, {"name": "forbidden"},
    ]},
    {"name": "diagnostics_capacity", "owner_service": "worker", "collections": [{"name": "empty"}]},
]}
PRIVATE = "diagnostics-private-canary"


def mongo_shell(command, script, description):
    # Keep synthetic credentials off the command line and suppress raw shell diagnostics.
    result = subprocess.run(command, input=script, text=True, capture_output=True, timeout=30)
    if result.returncode or result.stdout.strip() != "proof passed":
        # Forward only a fixed step name, never the driver's error or URI.
        step = next((name for name in ("connect", "collStats", "listIndexes", "find", "insert", "listDatabases")
                     if f"proof failed: {name}" in result.stdout.splitlines()), "shell execution")
        raise RuntimeError(f"The isolated MongoDB shell proof failed: {description} ({step})")


def provision(uri_password):
    mongo_shell(
        mongo_tool(COMPOSE, "mongosh", "--quiet", "--norc",
                   "mongodb://mongo:27017/admin?replicaSet=nabs", "--file", "/dev/stdin"),
        f"""
        const metrics = db.getSiblingDB("diagnostics_metrics");
        metrics.entries.insertMany([{{ kind: "a", sensitive: "{PRIVATE}" }}, {{ kind: "b" }}]);
        metrics.entries.createIndex({{kind: 1}}, {{
            name: "by_kind", unique: true, partialFilterExpression: {{sensitive: "{PRIVATE}"}}
        }});
        metrics.entries.createIndex({{"{PRIVATE}": 1}}, {{name: "{PRIVATE}"}});
        metrics.createCollection("forbidden");
        metrics.createCollection("unlisted");
        db.getSiblingDB("diagnostics_capacity").createCollection("empty");
        db.createRole({{
            role: "diagnosticsCatalogProof",
            privileges: [
                ["diagnostics_metrics", "entries"],
                ["diagnostics_metrics", "missing"],
                ["diagnostics_capacity", "empty"]
            ].map(([db, collection]) => ({{resource: {{db, collection}}, actions: ["collStats", "listIndexes"]}})),
            roles: []
        }});
        db.createUser({{
            user: "diagnostics_catalog_proof", pwd: {json.dumps(uri_password)}, roles: ["diagnosticsCatalogProof"]
        }});
        print("proof passed");
        """,
        "provisioning",
    )


def check_mongo_role(uri):
    mongo_shell(
        [*COMPOSE, "exec", "-T", "mongo", "mongosh", "--nodb", "--quiet", "--norc", "--file", "/dev/stdin"],
        f"""
        function outcome(db, command) {{
            try {{
                const reply = db.runCommand(command);
                return reply.ok === 1 ? 0 : reply.code;
            }} catch (error) {{
                return error.code;
            }}
        }}

        function check(db, command, expected) {{
            if (outcome(db, command) !== expected) {{
                print("proof failed: " + Object.keys(command)[0]);
                quit(1);
            }}
        }}

        let observer;
        try {{
            observer = new Mongo({json.dumps(uri)});
        }} catch (_) {{
            print("proof failed: connect");
            quit(1);
        }}
        const metrics = observer.getDB("diagnostics_metrics");
        check(metrics, {{collStats: "entries"}}, 0);
        check(metrics, {{listIndexes: "entries"}}, 0);
        check(metrics, {{find: "entries"}}, 13);
        check(metrics, {{insert: "entries", documents: [{{kind: "unexpected-write"}}]}}, 13);
        check(metrics, {{collStats: "unlisted"}}, 13);
        check(metrics, {{listIndexes: "forbidden"}}, 13);
        check(observer.getDB("admin"), {{listDatabases: 1, authorizedDatabases: false}}, 13);
        print("proof passed");
        """,
        "metadata role permissions",
    )


def report(credential, path, ready=lambda _: True):
    def observe():
        try:
            status, sample = query(credential, path)
        except URLError:
            return None
        if status != 200 or not ready(sample):
            return None
        assert sample["expires_at_unix_ms"] == sample["observed_at_unix_ms"] + 10_000
        return sample
    return eventually(observe, f"{path} report")


def check_access(service, database):
    for path, credential, wrong in ((SERVICES, service, database), (DATABASES, database, service)):
        assert query(None, path)[0] == 401
        assert query(token(subject="synthetic-service-operator", aud="unrelated-service"), path)[0] == 401
        assert query(wrong, path)[0] == 403
        for subject in ("synthetic-platform", "synthetic-nats-operator", "synthetic-tenant-admin",
                        "synthetic-writer", SCOPED_DEMO_SUBJECT):
            assert query(token(subject=subject), path)[0] == 403, (path, subject)
        for header, value in (("x-nabs-tenant", TENANT), ("x-nabs-organization", ORGANIZATION)):
            assert query(credential, path, headers={header: value})[0] == 400
        assert query(credential, path + "?")[0] == 400
        assert query(credential, path + "?target=unexpected")[0] == 400
        assert query(credential, path, method="POST")[0] == 405


def services(credential, **expected):
    def matches(sample):
        rows = {row["id"]: row for row in sample["services"]}
        return all(rows[id]["readiness"] == state for id, state in expected.items())

    sample = report(credential, SERVICES, matches)
    assert [row["id"] for row in sample["services"]] == sorted(entry["id"] for entry in CATALOG["services"])
    assert all(set(row) == {"id", "display_name", "version", "readiness"} for row in sample["services"])
    return sample


def check_catalog(credential):
    before = services(credential, manufacturing="ready", jetstream="ready", mongo="ready",
                      worker="unknown", diagnostics="ready")
    rows = {row["id"]: row for row in before["services"]}
    assert rows["manufacturing"]["display_name"] == "Manufacturing"
    assert rows["worker"]["version"] is None and rows["diagnostics"]["version"]
    try:
        subprocess.run([*COMPOSE, "stop", "manufacturing"], check=True, timeout=40)
        stopped = services(credential, manufacturing="unavailable", mongo="ready")
        assert stopped["observed_at_unix_ms"] > before["observed_at_unix_ms"]
    finally:
        subprocess.run([*COMPOSE, "start", "manufacturing"], check=True, timeout=40)
    services(credential, manufacturing="ready")


def check_metadata(credential, uri_token):
    sample = report(credential, DATABASES, lambda row: row["server"]["readiness"] == "ready")
    assert sample["server"]["version"].startswith("8.0.")
    capacity, metrics = sample["databases"]
    assert capacity["name"] == "diagnostics_capacity" and capacity["owner_service"] == "worker"
    empty, = capacity["collections"]
    assert empty["state"] == "observed" and empty["stats"]["documents"] == 0
    assert capacity["storage_bytes"] == empty["stats"]["storage_bytes"]
    assert metrics["name"] == "diagnostics_metrics" and metrics["storage_bytes"] is None
    entries, forbidden, missing = metrics["collections"]
    assert entries["name"] == "entries" and entries["state"] == "observed"
    assert entries["stats"]["documents"] == 2
    assert entries["stats"]["data_bytes"] > 0 and entries["stats"]["index_bytes"] > 0
    primary, approved, withheld = entries["indexes"]
    assert primary == {"name": "_id_", "key_count": 1, "unique": True, "sparse": False, "hidden": False}
    assert approved["name"] == "by_kind" and approved["unique"]
    assert withheld["name"] is None and withheld["key_count"] == 1
    assert forbidden == {"name": "forbidden", "state": "unavailable", "stats": None, "indexes": None}
    assert missing == {"name": "missing", "state": "missing", "stats": None, "indexes": None}
    wire = json.dumps(sample)
    for withheld_value in (PRIVATE, uri_token, "unlisted", "sensitive"):
        assert withheld_value not in wire


def check_runtime_access(runtime, logs):
    for path, credential, wrong in ((RUNTIME, runtime, logs), (EVENTS, logs, runtime)):
        assert query(None, path)[0] == 401
        assert query(wrong, path)[0] == 403
        for subject in ("synthetic-service-operator", "synthetic-tenant-admin", SCOPED_DEMO_SUBJECT):
            assert query(token(subject=subject), path)[0] == 403, (path, subject)
        for key, value in (("x-nabs-tenant", TENANT), ("x-nabs-organization", ORGANIZATION)):
            assert query(credential, path, headers={key: value})[0] == 400
    assert query(runtime, RUNTIME + "?project=other")[0] == 400
    for suffix in ("&source=/var/log/messages", "&limit=101", "&service=worker"):
        assert query(logs, EVENTS + suffix)[0] == 400
    assert query(logs, "/v1/admin/diagnostic-logs?service=outside-catalog")[0] == 404


def check_runtime_projection(directory, runtime, logs):
    assert query(runtime, RUNTIME)[1]["state"] == "unavailable"
    assert query(logs, EVENTS)[1]["page"] is None
    now = time_ns() // 1_000_000
    project = os.environ["COMPOSE_PROJECT_NAME"]
    unavailable_feed = {"state": "unsupported", "gap": None, "started_at_unix_ms": None,
                        "through_unix_ms": None, "window": None}
    generation = "75f37f4ab1414233ae0f545ba29787bd"
    artifact = {
        "version": 2, "project": project, "state": "fresh",
        "observed_at_unix_ms": now, "expires_at_unix_ms": now + 30_000,
        "services": {
            "manufacturing": {"state": "present", "instances": [{"state": "unavailable", "replica": 1}]},
            "outside-catalog": {"state": "absent", "instances": []},
        },
        "logs": {
            "manufacturing": {
                "state": "available", "gap": "observer_started",
                "started_at_unix_ms": now - 1000, "through_unix_ms": now,
                "window": {"generation": generation, "first": 0, "records": [
                    {"observed_at_unix_ms": now - 1, "service": "manufacturing", "replica": 1,
                     "severity": "info", "code": "manufacturing_listening", "correlation_id": None},
                ]},
            },
            "outside-catalog": unavailable_feed,
        },
        "versions": {"state": "not_configured"},
    }

    def publish(**changes):
        staging = directory / "observation.next"
        staging.write_text(json.dumps({**artifact, **changes}))
        staging.chmod(0o444)
        staging.replace(directory / "observation-v2.json")

    publish()
    status, inventory = query(runtime, RUNTIME)
    assert status == 200 and inventory["state"] == "fresh"
    assert [row["id"] for row in inventory["services"]] == sorted(entry["id"] for entry in CATALOG["services"])
    rows = {row["id"]: row for row in inventory["services"]}
    assert rows["manufacturing"]["instances"] == [{"state": "unavailable", "replica": 1}]
    assert rows["mongo"]["state"] == "unsupported"
    status, feed = query(logs, EVENTS)
    assert status == 200 and feed["state"] == "available"
    assert [event["code"] for event in feed["page"]["records"]] == ["manufacturing_listening"]
    cursor = feed["page"]["after_cursor"]
    assert query(logs, EVENTS + "&cursor=" + cursor)[1]["page"]["records"] == []
    assert query(logs, "/v1/admin/diagnostic-logs?service=worker&cursor=" + cursor)[0] == 410

    publish(project="different-diagnostics-project")
    assert query(runtime, RUNTIME)[1]["state"] == "unavailable"
    assert query(logs, EVENTS)[1]["page"] is None
    assert query(logs, EVENTS + "&cursor=" + cursor)[0] == 410
    publish(observed_at_unix_ms=now - 40_000, expires_at_unix_ms=now - 10_000)
    assert query(runtime, RUNTIME)[1]["state"] == "stale"
    assert query(logs, EVENTS)[1]["state"] == "stale"
    artifact["logs"]["manufacturing"]["window"]["records"][0]["code"] = PRIVATE
    publish()
    assert query(logs, EVENTS)[1]["state"] == "unavailable"
    assert PRIVATE not in json.dumps(query(logs, EVENTS)[1])


def main():
    require_isolated_project()
    service = token(subject="synthetic-service-operator")
    database = token(subject="synthetic-database-operator")
    runtime = token(subject="synthetic-runtime-operator")
    logs = token(subject="synthetic-logs-operator")

    def unconfigured():
        try:
            return query(service, SERVICES)[0] == 404
        except URLError:
            return False

    eventually(unconfigured, "Diagnostics with catalog disabled")
    check_access(service, database)
    check_runtime_access(runtime, logs)
    assert query(runtime, RUNTIME)[1]["state"] == "unsupported"
    assert query(service, SERVICES)[0] == query(database, DATABASES)[0] == 404

    password = token_hex(24)
    uri = f"mongodb://diagnostics_catalog_proof:{password}@mongo:27017/admin?replicaSet=nabs"
    provision(password)
    check_mongo_role(uri)
    with TemporaryDirectory(prefix="diagnostics-catalog-") as directory:
        observation_dir = Path(directory, "runtime")
        observation_dir.mkdir(mode=0o755)
        observation_dir.chmod(0o755)
        for file, value in (("service-catalog.json", json.dumps(CATALOG)),
                            ("mongo-allowlist.json", json.dumps(ALLOWLIST)), ("mongo-observer-uri", uri)):
            path = Path(directory, file)
            path.write_text(value)
            # Only the disposable container gets the single-file bind; the host directory is private.
            path.chmod(0o444)
        configure = [*COMPOSE, "-f", "tests/integration/compose.diagnostics-catalog.yaml"]
        recreate = ["up", "--no-build", "--no-deps", "--force-recreate", "-d", "diagnostics"]
        try:
            subprocess.run([*configure, *recreate], check=True, timeout=45,
                           env={**os.environ, "NABS_DIAGNOSTICS_TEST_DIR": directory})
            services(service, diagnostics="ready")
            check_runtime_projection(observation_dir, runtime, logs)
            check_catalog(service)
            check_metadata(database, password)
            try:
                subprocess.run([*COMPOSE, "stop", "mongo"], check=True, timeout=40)
                services(service, mongo="unavailable", diagnostics="ready")
                down = report(database, DATABASES, lambda row: row["server"]["readiness"] == "unavailable")
                assert down["server"]["version"] is None
                assert all(row["state"] == "unavailable" and row["stats"] is row["indexes"] is None
                           for db in down["databases"] for row in db["collections"])
            finally:
                subprocess.run([*COMPOSE, "start", "mongo"], check=True, timeout=40)
            services(service, mongo="ready")
            check_metadata(database, password)
        finally:
            subprocess.run([*COMPOSE, *recreate], check=True, timeout=45)
    print("Configured service catalog, scoped MongoDB metadata, least privilege and recovery passed")


if __name__ == "__main__":
    main()
