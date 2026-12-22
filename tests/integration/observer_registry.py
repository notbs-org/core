"""Exercise durable scoped discovery and the external Article access refusal."""

import asyncio
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, nullcontext
from copy import deepcopy
from hashlib import sha256
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import selectors
import signal
import subprocess
from tempfile import TemporaryDirectory
import time
from uuid import uuid4

import identity_fixture as identity
from fixture_mongo import fixture_replica_databases
from observer_broker import broker, prove_delivery_boundary


ROOT = Path(__file__).resolve().parents[2]
FIXTURE = Path(__file__).resolve().parent / "fixtures" / "observer-bundle"
TARGET = Path(os.getenv("CARGO_TARGET_DIR", ROOT / "target")).resolve()
INDEX = "examples/article-observer/bundle-v1.json"
MANIFEST = "examples/article-observer/manifest.json"
DIGEST = "6fb0e873737e7b680753891a7f805288de5b5bdd78c04d3e57434e6037f017bb"
PUBLISHER = "synthetic:sdk-publisher"
URL = "/v1/registry/observer"
MANAGE = "registry.observer.manage"
DISCOVER = "registry.observer.discover"


def setup(directory, mongo_uri):
    identity.DIRECTORY = directory / "identity"
    identity.KEY = identity.DIRECTORY / "issuer-test.key"
    identity.AUDIENCE = "nabs-observer-registry-test"
    identity.initialize()
    policy_path = identity.DIRECTORY / "identity-policy.json"
    policy = json.loads(policy_path.read_bytes())

    def grant(tenant, organization, *permissions):
        return {"tenant_id": tenant, "organization_id": organization, "permissions": permissions}

    # Give the operator verified grants in other scopes to exercise the separate
    # registry approval boundary. Also give another actor the management grant.
    policy["principals"]["synthetic-writer"]["grants"] = [
        grant(tenant, org, MANAGE, DISCOVER, "master-data.article.register")
        for tenant, org in (
            (identity.TENANT, identity.ORGANIZATION),
            (identity.OTHER_TENANT, identity.ORGANIZATION),
            (identity.TENANT, identity.OTHER_ORGANIZATION),
        )
    ]
    policy["principals"]["synthetic-reader"]["grants"] = [
        grant(identity.TENANT, identity.ORGANIZATION, DISCOVER)
    ]
    policy["principals"]["synthetic-editor"]["grants"] = [
        grant(identity.TENANT, identity.ORGANIZATION, MANAGE)
    ]
    policy_path.write_text(json.dumps(policy))
    approval = directory / "approval.json"
    approval.write_text(json.dumps({
        "publisherId": PUBLISHER,
        "bundleSha256": DIGEST,
        "tenantId": identity.TENANT,
        "organizationId": identity.ORGANIZATION,
        "operatorActorId": identity.ACTOR,
    }))
    return {
        **os.environ,
        "NABS_IDENTITY_POLICY": str(policy_path),
        "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
        "NABS_OBSERVER_APPROVAL": str(approval),
        "NABS_REGISTRY_PORT": "0",
        "NABS_REGISTRY_MONGO_URI": mongo_uri,
    }


@contextmanager
def master_data(env, mongo_uri):
    with subprocess.Popen(
        [TARGET / "debug" / "master-data"], stdout=subprocess.PIPE, text=True,
        env={**env, "MASTER_DATA_MONGODB_URI": mongo_uri, "NABS_BIND": "127.0.0.1:0"},
    ) as process:
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(process.stdout, selectors.EVENT_READ)
                assert selector.select(timeout=15), "Master Data did not start"
            startup = json.loads(process.stdout.readline())
            yield int(startup["fields"]["address"].rsplit(":", 1)[1])
        finally:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                raise


@contextmanager
def registry(env, *, forbidden_log_text=(), stop_signal=signal.SIGINT):
    with subprocess.Popen(
        [TARGET / "debug" / "registry"], stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT if forbidden_log_text else None, env=env,
    ) as process:
        audit = []
        startup_output = bytearray()
        try:
            deadline = time.monotonic() + 10
            pending = b""
            port = None
            with selectors.DefaultSelector() as selector:
                selector.register(process.stdout, selectors.EVENT_READ)
                while port is None:
                    remaining = deadline - time.monotonic()
                    assert remaining > 0 and selector.select(remaining), "Registry did not start"
                    # A warning and the listening event may arrive in the same pipe read.
                    chunk = process.stdout.read1(4096)
                    assert chunk, "Registry exited before reporting its listening port"
                    startup_output.extend(chunk)
                    *lines, pending = (pending + chunk).split(b"\n")
                    for line in lines:
                        fields = json.loads(line)["fields"]
                        if fields.get("message") == "Observer registry listening":
                            port = fields["port"]
                            break
            yield port, audit
        finally:
            if process.poll() is None:
                process.send_signal(stop_signal)
            try:
                output, _ = process.communicate(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.communicate()
                raise
            log = (startup_output + output).decode()
            assert all(value not in log for value in forbidden_log_text), (
                "Registry logged private model configuration or input"
            )
            for line in log.splitlines():
                fields = json.loads(line)["fields"]
                if fields.get("event") == "observer_discovery_transition":
                    audit.append(fields)
        assert process.returncode == 0, (
            f"Registry did not exit cleanly on {stop_signal.name}: {process.returncode}"
        )


def call(port, status, path=URL, *, body=None, subject="synthetic-writer",
         tenant=identity.TENANT, organization=identity.ORGANIZATION, claims=None, method=None,
         problem=False):
    headers = {"x-nabs-tenant": tenant, "x-nabs-organization": organization}
    if subject:
        headers["Authorization"] = "Bearer " + identity.token(subject=subject, **(claims or {}))
    if body is not None:
        headers["Content-Type"] = "application/json"
    connection = HTTPConnection("127.0.0.1", port, timeout=10)
    try:
        connection.request(method or ("GET" if body is None else "POST"), path,
                           None if body is None else json.dumps(body), headers)
        response = connection.getresponse()
        data = response.read()
        assert response.status in status, (path, response.status, status)
        assert response.getheader("Cache-Control") == "no-store"
        if response.status >= 400:
            if problem:
                assert response.getheader("Content-Type") == "application/problem+json"
                assert json.loads(data)["status"] == response.status
            else:
                assert response.getheader("Content-Type") == "application/problem+json"
                assert set(json.loads(data)) == {"type", "title", "status"}, \
                    "Error returned request or implementation details"
        if response.status == 401:
            assert response.getheader("WWW-Authenticate") == "Bearer"
        return response.status, json.loads(data) if data else None
    finally:
        connection.close()


def submission():
    raw_index = (FIXTURE / INDEX).read_bytes()
    assert sha256(raw_index).hexdigest() == DIGEST
    return {
        "publisherId": PUBLISHER,
        "bundleSha256": DIGEST,
        "bundleIndex": raw_index.decode(),
        "files": [
            {"path": path, "contents": (FIXTURE / path).read_bytes().decode()}
            for path in json.loads(raw_index)["files"]
        ],
    }


def reject_invalid_startup(env):
    command = [TARGET / "debug" / "registry"]
    for key in ("NABS_REGISTRY_MONGO_URI", "NABS_IDENTITY_POLICY", "NABS_ISSUER_JWKS",
                "NABS_OBSERVER_APPROVAL", "NABS_REGISTRY_PORT"):
        variables = dict(env)
        variables.pop(key)
        missing = subprocess.run(command, env=variables, capture_output=True, timeout=10)
        assert missing.returncode != 0 and not missing.stdout and key.encode() in missing.stderr

    marker = "fixture-mongo-password"
    invalid_uri = subprocess.run(
        command, env={**env, "NABS_REGISTRY_MONGO_URI": f"invalid://fixture:{marker}@127.0.0.1"},
        capture_output=True, timeout=10,
    )
    assert invalid_uri.returncode != 0 and not invalid_uri.stdout
    assert marker.encode() not in invalid_uri.stderr, "Registry reported private MongoDB input"

    approval_file = Path(env["NABS_OBSERVER_APPROVAL"])
    unsupported = approval_file.with_name("unsupported.json")
    approval = json.loads(approval_file.read_bytes())
    unsupported.write_text(json.dumps({**approval, "bundleSha256": "0" * 64}))
    invalid = subprocess.run(
        command, env={**env, "NABS_OBSERVER_APPROVAL": str(unsupported)},
        capture_output=True, timeout=10,
    )
    assert invalid.returncode != 0 and not invalid.stdout


def invalid_submissions(port, body, path):
    call(port, (401,), path, body=body, subject=None)
    call(port, (401,), path, body=body, claims={"exp": int(time.time()) - 600})
    call(port, (401,), path, body=body, claims={"aud": "wrong-audience"})
    call(port, (403,), path, body=body, subject="synthetic-reader")
    call(port, (403,), path, body=body, subject="synthetic-editor")
    call(port, (403,), path, body=body, tenant=identity.OTHER_TENANT)
    call(port, (403,), path, body=body, organization=identity.OTHER_ORGANIZATION)
    call(port, (403,), path, body={**body, "publisherId": "Unverified SDK example"})
    call(port, (422,), path, body={**body, "bundleSha256": "0" * 64})
    call(port, (422,), path, body={**body, "files": body["files"][1:]})
    call(port, (422,), path, body={**body, "files": body["files"][:-1] + body["files"][:1]})
    call(port, (413,), path, body={**body, "bundleIndex": " " * 65536})

    for original, replacement in (
        ("health.openapi.json", "https://invalid.example/health.json"),
        ("health.openapi.json", "../../../health.json"),
        ("1.0-draft", "2.0-draft"),
    ):
        tampered = deepcopy(body)
        manifest = next(member for member in tampered["files"] if member["path"] == MANIFEST)
        manifest["contents"] = manifest["contents"].replace(original, replacement)
        call(port, (422,), path, body=tampered)
        # A self-consistent new index is still outside the approved byte set.
        index = json.loads(tampered["bundleIndex"])
        index["files"][MANIFEST] = sha256(manifest["contents"].encode()).hexdigest()
        tampered["bundleIndex"] = json.dumps(index)
        tampered["bundleSha256"] = sha256(tampered["bundleIndex"].encode()).hexdigest()
        call(port, (422,), path, body=tampered)


def assert_intent(record, phase, body):
    assert record["phase"] == phase
    assert record["observedState"] == "unknown"
    assert record["bundleSha256"] == DIGEST and record["publisherId"] == PUBLISHER
    assert record["manifest"] == json.loads(next(
        member["contents"] for member in body["files"] if member["path"] == MANIFEST
    ))
    assert "grantPlan" not in record
    if phase == "active":
        assert record["runtimeBlocker"] == "organization_isolation_unavailable"
    else:
        assert "runtimeBlocker" not in record


def replacement_approval(env, **changes):
    approval_file = Path(env["NABS_OBSERVER_APPROVAL"])
    replacement = approval_file.with_name("replacement.json")
    replacement.write_text(json.dumps({**json.loads(approval_file.read_bytes()), **changes}))
    return {**env, "NABS_OBSERVER_APPROVAL": str(replacement)}


def exercise_broker(env, mongo_uri):
    scopes = (
        (identity.TENANT, identity.ORGANIZATION),
        (identity.TENANT, identity.OTHER_ORGANIZATION),
        (identity.OTHER_TENANT, identity.ORGANIZATION),
    )
    with master_data(env, mongo_uri) as port:
        articles = []
        for tenant, organization in scopes:
            _, article = call(
                port, (201,), "/v1/articles:register", tenant=tenant, organization=organization,
                body={"sku": "OBSERVER-SCOPE", "name": "Synthetic Article"},
            )
            assert (article["tenant_id"], article["organization_id"]) == (tenant, organization)
            articles.append(article)
    with broker() as (url, passwords):
        variables = {
            "MONGODB_URI": mongo_uri,
            "NATS_URL": url,
            "NATS_USER": "provisioner",
            "NATS_PASSWORD": passwords["provisioner"],
            "HEARTBEAT_SECONDS": "0",
        }
        relay = TARGET / "debug" / "article-delivery"
        subprocess.run([relay, "init"], env=variables, check=True, timeout=15)
        with subprocess.Popen([relay, "relay"], env=variables) as process:
            try:
                asyncio.run(prove_delivery_boundary(url, passwords, articles))
            finally:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    raise


def exercise(env, master_data_uri):
    reject_invalid_startup(env)
    body = submission()
    path = URL + "/registration"
    activate = URL + "/activate"
    deactivate = URL + "/deactivate"
    with registry(env, stop_signal=signal.SIGTERM) as (port, audit):
        call(port, (204,), "/health/live", subject=None)
        call(port, (204,), "/health/ready", subject=None)
        invalid_submissions(port, body, path)
        call(port, (404,), path)
        call(port, (404,), activate, body={"expectedRevision": str(uuid4())})
        _, record = call(port, (201,), path, body=body)
        assert_intent(record, "registered", body)
        assert call(port, (200,), path, body=body)[1] == record
        call(port, (404,), subject="synthetic-reader")
        intent = {"expectedRevision": record["revision"]}
        call(port, (409,), deactivate, body=intent)
        call(port, (403,), activate, body=intent, subject="synthetic-reader")
        call(port, (403,), activate, body=intent, subject="synthetic-editor")
        call(port, (403,), activate, body=intent, tenant=identity.OTHER_TENANT)
        call(port, (403,), activate, body=intent, organization=identity.OTHER_ORGANIZATION)
        call(port, (422,), activate, body={**intent, "organizationId": identity.OTHER_ORGANIZATION})
        call(port, (422,), activate, body={**intent, "grantPlan": {}})
        with ThreadPoolExecutor(max_workers=2) as pool:
            requests = [pool.submit(call, port, (200, 409), activate, body=intent) for _ in range(2)]
            outcomes = sorted(request.result() for request in requests)
        assert [code for code, _ in outcomes] == [200, 409]
        active = outcomes[0][1]
        assert_intent(active, "active", body)
        assert active["revision"] != record["revision"]
        assert call(port, (200,), path, body=body)[1] == active
        _, discovered = call(port, (200,), subject="synthetic-reader")
        assert discovered == {
            "publisherId": PUBLISHER, "bundleSha256": DIGEST, "manifest": record["manifest"],
        }
        assert discovered["manifest"]["service"] == "example.article-observer"
        call(port, (403,), subject="synthetic-editor")
        call(port, (403,), path, subject="synthetic-reader")
        call(port, (404,), tenant=identity.OTHER_TENANT)
        call(port, (404,), organization=identity.OTHER_ORGANIZATION)
        call(port, (403,), path, tenant=identity.OTHER_TENANT)
        call(port, (403,), path, organization=identity.OTHER_ORGANIZATION)
        call(port, (409,), deactivate, body=intent)
    with registry(env) as (port, restart_audit):
        assert call(port, (200,), path)[1] == active
        assert call(port, (200,), subject="synthetic-reader")[1] == discovered
        change = {"expectedRevision": active["revision"]}
        call(port, (403,), deactivate, body=change, subject="synthetic-reader")
        call(port, (403,), deactivate, body=change, tenant=identity.OTHER_TENANT)
        call(port, (403,), deactivate, body=change, organization=identity.OTHER_ORGANIZATION)
        exercise_broker(env, master_data_uri)
        _, inactive = call(port, (200,), deactivate, body=change)
        assert_intent(inactive, "inactive", body)
        call(port, (404,), subject="synthetic-reader")
        # A conflicting retry must not roll back or advance the committed revision.
        call(port, (409,), deactivate, body=change)
        assert call(port, (200,), path)[1] == inactive
        assert inactive["revision"] != active["revision"]
        assert call(port, (200,), path, body=body)[1] == inactive
    with registry(replacement_approval(env, publisherId="synthetic:different")) as (port, _):
        call(port, (404,), path)
        call(port, (409,), path, body={**body, "publisherId": "synthetic:different"})
    with registry(replacement_approval(env, organizationId=identity.OTHER_ORGANIZATION)) as (port, _):
        foreign = {"organization": identity.OTHER_ORGANIZATION}
        call(port, (404,), path, **foreign)
        call(port, (404,), activate, body={"expectedRevision": inactive["revision"]}, **foreign)
    with registry(env) as (port, reactivation_audit):
        call(port, (404,), subject="synthetic-reader")
        assert call(port, (200,), path)[1] == inactive
        call(port, (409,), deactivate, body={"expectedRevision": active["revision"]})
        call(port, (409,), activate, body={"expectedRevision": record["revision"]})
        _, reactivated = call(port, (200,), activate, body={"expectedRevision": inactive["revision"]})
        assert_intent(reactivated, "active", body)
        assert reactivated["revision"] not in (record["revision"], active["revision"], inactive["revision"])
        assert call(port, (200,), subject="synthetic-reader")[1] == discovered
    entries = audit + restart_audit + reactivation_audit
    assert [(entry["previous"], entry["phase"]) for entry in entries] == [
        ("absent", "registered"), ("registered", "active"),
        ("active", "inactive"), ("inactive", "active"),
    ]
    for entry, result in zip(entries, (record, active, inactive, reactivated), strict=True):
        assert entry["actor_id"] == identity.ACTOR
        assert entry["tenant_id"] == identity.TENANT
        assert entry["organization_id"] == identity.ORGANIZATION
        assert entry["publisher_id"] == PUBLISHER
        assert entry["bundle_sha256"] == DIGEST
        assert entry["revision"] == result["revision"]


if __name__ == "__main__":
    native_uris = {
        "registry": os.getenv("OBSERVER_TEST_MONGO_URI"),
        "master_data": os.getenv("OBSERVER_TEST_MASTER_DATA_MONGO_URI"),
    }
    if any(native_uris.values()) and not all(native_uris.values()):
        raise RuntimeError("Both disposable MongoDB fixture URIs are required in native mode")
    databases = (
        nullcontext((native_uris, None, None)) if all(native_uris.values())
        else fixture_replica_databases({"registry": "registry", "master_data": "master_data"})
    )
    with databases as (uris, _, _), TemporaryDirectory(prefix="observer-registry-") as directory:
        exercise(setup(Path(directory), uris["registry"]), uris["master_data"])
    print("Observer registry verified: immutable provenance, durable intent and no external grant.")
