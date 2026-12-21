"""Join Inventory's frozen alert outbox to the Workspace HTTP inbox on disposable stores."""

import asyncio
from contextlib import contextmanager
from copy import deepcopy
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import secrets
import signal
import subprocess
from tempfile import TemporaryDirectory
from uuid import uuid4

import nats
from nats.js.api import ConsumerConfig, StreamConfig

import identity_fixture as identity
from fixture_mongo import fixture_replica_databases, output
from fixture_nats import restartable_jetstream
from inventory_stock_threshold import inventory_http
from observer_registry import TARGET, call, registry, setup


INBOX = "/v1/workspace/notifications"
STREAM = "NABS_BUSINESS_EVENTS_V1"
DURABLE = "workspace-shortage-v1"
SUBJECT = f"v1.business.{identity.TENANT}.inventory.event.notification.raised.v1"
FOREIGN_SUBJECT = SUBJECT.replace(identity.TENANT, identity.OTHER_TENANT)
PRODUCER = "inventory_shortage_relay"
RECEIVER = "registry_shortage_inbox"
PULL = f"$JS.API.CONSUMER.MSG.NEXT.{STREAM}.{DURABLE}"
INFO = f"$JS.API.CONSUMER.INFO.{STREAM}.{DURABLE}"
ACK = f"$JS.ACK.{STREAM}.{DURABLE}.>"
SEED = "material_plan::shortage_notification::tests::freeze_shortage_for_workspace"


def grants(env):
    policy_path = Path(env["NABS_IDENTITY_POLICY"])
    policy = json.loads(policy_path.read_bytes())
    required = ["inventory.material-plan.read", "manufacturing.plan.read"]

    def grant(tenant, organization, permissions):
        return {"tenant_id": tenant, "organization_id": organization, "permissions": permissions}

    policy["principals"]["synthetic-writer"]["grants"] = [
        grant(tenant, organization, required)
        for tenant, organization in (
            (identity.TENANT, identity.ORGANIZATION),
            (identity.OTHER_TENANT, identity.ORGANIZATION),
            (identity.TENANT, identity.OTHER_ORGANIZATION),
        )
    ]
    policy["principals"]["synthetic-reader"]["grants"] = [
        grant(identity.TENANT, identity.ORGANIZATION, required)
    ]
    policy["principals"]["synthetic-editor"]["grants"] = [
        grant(identity.TENANT, identity.ORGANIZATION, [required[0], "platform.health.read"])
    ]
    policy_path.write_text(json.dumps(policy))


def configure_broker(path, passwords, *, acknowledge):
    def role(user, publish, subscribe):
        return {
            "user": user, "password": passwords[user],
            "permissions": {"publish": {"allow": publish}, "subscribe": {"allow": subscribe}},
        }

    users = [
        {"user": "provisioner", "password": passwords["provisioner"]},
        role(PRODUCER, [SUBJECT], [f"_INBOX.{PRODUCER}.>"]),
        role(RECEIVER, [INFO, PULL, *([ACK] if acknowledge else [])], [f"_INBOX.{RECEIVER}.>"]),
    ]
    if path.exists():
        path.chmod(0o644)
    path.write_text(
        'jetstream { store_dir: "/tmp/nabs-workspace-shortages" }\n'
        "authorization {users: " + json.dumps(users) + "}\n"
    )
    path.chmod(0o444)  # The disposable NATS container reads this file; parent is private.


@contextmanager
def relay(env):
    with subprocess.Popen([TARGET / "debug" / "inventory", "relay-shortage-notifications"], env=env) as process:
        try:
            yield
            assert process.poll() is None, "Inventory shortage relay exited"
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    raise


def access(port, path, status=200, **kwargs):
    return call(port, (status,), path, **kwargs)[1]


def change(port, identifier, state, status=204, **kwargs):
    return access(port, f"{INBOX}/{identifier}/state", status, method="PUT",
                  body={"state": state}, **kwargs)


async def eventually(probe, *, seconds=45):
    async with asyncio.timeout(seconds):
        while True:
            result = await probe()
            if result:
                return result
            await asyncio.sleep(0.2)


async def available(port, path=INBOX):
    async def probe():
        status, body = await asyncio.to_thread(call, port, (200, 503), path)
        return body if status == 200 else None
    return await eventually(probe)


async def acl_denials(url, passwords):
    errors = asyncio.Queue()

    async def on_error(error):
        errors.put_nowait(str(error).lower())

    for role, subject, operation in (
        (PRODUCER, FOREIGN_SUBJECT, "publish"),
        (RECEIVER, SUBJECT, "publish"),
        (RECEIVER, SUBJECT, "subscription"),
        (RECEIVER, f"$JS.API.STREAM.MSG.GET.{STREAM}", "publish"),
    ):
        async with await nats.connect(url, user=role, password=passwords[role],
                                      error_cb=on_error, allow_reconnect=False) as client:
            if operation == "publish":
                await client.publish(subject, b"{}")
            else:
                await client.subscribe(subject)
            error = await asyncio.wait_for(errors.get(), timeout=3)
            assert "permissions violation" in error and operation in error and subject.lower() in error


async def commit_without_ack(url, passwords, env, inventory_env, count_rows):
    await acl_denials(url, passwords)
    client = await nats.connect(url, user="provisioner", password=passwords["provisioner"])
    async with client:
        js = client.jetstream(timeout=3)
        with registry(env, stop_signal=signal.SIGTERM) as (port, _):
            access(port, INBOX, 503)
            await js.add_stream(StreamConfig(
                name=STREAM, subjects=[SUBJECT], max_age=30 * 24 * 60 * 60,
                max_msgs=4096, max_bytes=32 * 1024 * 1024, max_msg_size=8192,
                discard="new", storage="file",
            ))
            await js.add_consumer(STREAM, ConsumerConfig(
                durable_name=DURABLE, filter_subject=SUBJECT, deliver_policy="all",
                ack_policy="explicit", ack_wait=30, max_ack_pending=1, max_deliver=-1,
            ))
            assert await available(port) == {"items": [], "nextCursor": None}
            assert access(port, INBOX + "/count") == {"total": 0, "unread": 0, "truncated": False}
            seeded = await asyncio.to_thread(count_rows)
            assert seeded == "0"
            with relay(inventory_env):
                async def persisted():
                    info = await js.consumer_info(STREAM, DURABLE)
                    return info.num_ack_pending == 1 and await asyncio.to_thread(count_rows) == "1"

                await eventually(persisted)
                assert await asyncio.to_thread(count_rows) == "1"
                access(port, INBOX, 503)
                # The worker committed the alert, but its broker principal cannot ACK yet.
                return await js.get_msg(STREAM, seq=1)


async def send(js, body, original_headers, *, key, raw=None):
    overrides = {
        "Nabs-Message-Id": body["messageId"],
        "Nabs-Organization-Id": body["organizationId"],
        "Nats-Msg-Id": key,
    }
    replaced = {name.lower() for name in overrides}
    headers = {name: value for name, value in original_headers.items() if name.lower() not in replaced}
    headers.update(overrides)
    ack = await js.publish(SUBJECT, raw if raw is not None else json.dumps(body).encode(), headers=headers)
    return ack.seq


async def after_restart(url, passwords, env, inventory_env, original, count_rows):
    body = json.loads(original.data)
    message_id = body["messageId"]
    client = await nats.connect(url, user="provisioner", password=passwords["provisioner"])
    async with client:
        js = client.jetstream(timeout=3)
        assert (await js.consumer_info(STREAM, DURABLE)).num_ack_pending == 1
        with registry(env) as (port, _), inventory_http(TARGET / "debug" / "inventory", inventory_env) as inventory_port:
            page = await available(port)
            assert page["nextCursor"] is None and len(page["items"]) == 1
            [item] = page["items"]
            order, line, plan = body["payload"]["entity"]["ids"]
            assert item == {
                "id": message_id, "code": "inventory.material-shortage", "category": "business-alert",
                "severity": "warning", "occurredAt": body["timestamp"], "correlationId": body["correlationId"],
                "parameters": {"uncoveredMaterials": 1}, "state": "unread",
                "evidence": {"kind": "frozen-material-shortages", "orderId": order, "lineId": line,
                             "planId": plan, "path": f"/v1/inventory/reservations/{order}/{line}/material-plan/{plan}/shortages"},
            }
            evidence = access(inventory_port, item["evidence"]["path"])
            assert evidence["plan_id"] == plan and evidence["shortages"][0]["uncovered"] == "12"
            assert (await js.consumer_info(STREAM, DURABLE)).ack_floor.stream_seq == 1
            assert await asyncio.to_thread(count_rows) == "1"

            for path in (INBOX, INBOX + "/count", f"{INBOX}/{message_id}/state"):
                kwargs = {"method": "PUT", "body": {"state": "read"}} if path.endswith("/state") else {}
                access(port, path, 401, subject=None, **kwargs)
                access(port, path, 403, subject="synthetic-editor", **kwargs)
                access(port, path, 403, organization=identity.OTHER_ORGANIZATION, **kwargs)
                access(port, path, 403, tenant=identity.OTHER_TENANT, **kwargs)
            change(port, str(uuid4()), "read", 404)
            change(port, message_id, "read")
            assert access(port, INBOX)["items"][0]["state"] == "read"
            change(port, message_id, "acknowledged")
            change(port, message_id, "read")
            assert access(port, INBOX)["items"][0]["state"] == "acknowledged"
            assert access(port, INBOX + "/count")["unread"] == 0
            assert access(port, INBOX + "/count", subject="synthetic-reader")["unread"] == 1

            # Personal notification settings: every kind on, toasts on, browser only after opting in.
            settings = access(port, INBOX + "/settings")
            assert settings["toasts"] is True and settings["browser"] is False
            assert {"code": "inventory.material-shortage", "enabled": True} in settings["kinds"]
            saved = access(port, INBOX + "/settings", method="PUT",
                           body={"disabled": ["inventory.material-shortage"], "toasts": False, "browser": True})
            assert {"code": "inventory.material-shortage", "enabled": False} in saved["kinds"]
            assert access(port, INBOX + "/settings") == saved
            assert access(port, INBOX + "/settings", subject="synthetic-reader")["toasts"] is True
            access(port, INBOX + "/settings", 422, method="PUT",
                   body={"disabled": ["no.such-kind"], "toasts": True, "browser": False})
            access(port, INBOX + "/settings", 401, subject=None)

            await send(js, body, original.headers, key=f"replay-1-{message_id}", raw=original.data)
            foreign = deepcopy(body)
            foreign["organizationId"] = identity.OTHER_ORGANIZATION
            forged = deepcopy(body)
            forged["actor"]["id"] = str(uuid4())
            wrong_code = deepcopy(body)
            wrong_code["payload"]["code"] = "inventory.another-alert"
            new_message = deepcopy(body)
            new_message["messageId"] = str(uuid4())  # Same logical occurrence under a new transport ID.
            reused_message = deepcopy(body)
            reused_message["payload"]["entity"]["ids"][2] = reused_message["payload"]["deduplicationKey"] = str(uuid4())
            for index, invalid in enumerate((foreign, forged, wrong_code, new_message, reused_message), start=2):
                await send(js, invalid, original.headers, key=f"replay-{index}-{invalid['messageId']}")

            second = deepcopy(body)
            second["messageId"] = str(uuid4())
            second["payload"]["entity"]["ids"][2] = second["payload"]["deduplicationKey"] = str(uuid4())
            second["timestamp"] = (datetime.now(timezone.utc) + timedelta(seconds=1)).isoformat()
            await send(js, second, original.headers, key=second["messageId"])
            expired = deepcopy(second)
            expired["messageId"] = str(uuid4())
            expired["payload"]["entity"]["ids"][2] = expired["payload"]["deduplicationKey"] = str(uuid4())
            expired["timestamp"] = (datetime.now(timezone.utc) - timedelta(days=31)).isoformat()
            last = await send(js, expired, original.headers, key=expired["messageId"])

            async def drained():
                info = await js.consumer_info(STREAM, DURABLE)
                return info.delivered.stream_seq == last and info.num_ack_pending == info.num_pending == 0

            await eventually(drained)
            assert await available(port, INBOX + "/count") == {"total": 2, "unread": 1, "truncated": False}
            first = access(port, INBOX + "?limit=1")
            assert first["items"][0]["id"] == second["messageId"] and first["nextCursor"]
            tail = access(port, f"{INBOX}?limit=1&cursor={first['nextCursor']}")
            assert tail == {"items": [dict(item, state="acknowledged")], "nextCursor": None}
            access(port, INBOX + "?limit=51", 400)
            access(port, INBOX + "?cursor=invalid", 400)

        with registry(env) as (port, _):
            restored = await available(port)
            assert restored["items"][1]["state"] == "acknowledged"
            assert access(port, INBOX + "/count", subject="synthetic-reader")["unread"] == 2


def main():
    test = ["cargo", "test", "--locked", "-p", "inventory", "--", "--ignored"]
    assert f"{SEED}: test" in output(*test, "--list").splitlines()
    passwords = {role: secrets.token_hex(24) for role in ("provisioner", PRODUCER, RECEIVER)}
    with (TemporaryDirectory(prefix="workspace-shortage-") as directory,
          fixture_replica_databases({"inventory_fixture": "inventory", "workspace_fixture": "registry"})
          as (uris, mongo, internal)):
        directory = Path(directory)
        env = setup(directory, uris["workspace_fixture"])
        grants(env)
        with registry(env) as (port, _):
            access(port, INBOX, 503)
            access(port, INBOX + "/count", 503)
            assert call(port, (204,), "/health/live", subject=None) == (204, None)

        config = directory / "nats.conf"
        configure_broker(config, passwords, acknowledge=False)
        actor = str(uuid4())
        with restartable_jetstream(config) as (port, restart):
            url = f"nats://127.0.0.1:{port}"
            inventory_env = os.environ | {
                "NABS_IDENTITY_POLICY": env["NABS_IDENTITY_POLICY"],
                "NABS_ISSUER_JWKS": env["NABS_ISSUER_JWKS"],
                "INVENTORY_MONGO_URI": uris["inventory_fixture"],
                "INVENTORY_TENANT_ID": identity.TENANT,
                "INVENTORY_ORGANIZATION_ID": identity.ORGANIZATION,
                "INVENTORY_SHORTAGE_NOTIFICATION_ACTOR_ID": actor,
                "NATS_URL": url, "NATS_PASSWORD": passwords[PRODUCER],
            }
            subprocess.run([*test, "--exact", SEED], env=inventory_env, check=True, timeout=120)
            env |= {
                "REGISTRY_SHORTAGE_TENANT_ID": identity.TENANT,
                "REGISTRY_SHORTAGE_ORGANIZATION_ID": identity.ORGANIZATION,
                "REGISTRY_SHORTAGE_PRODUCER_ACTOR_ID": actor,
                "REGISTRY_SHORTAGE_NATS_URL": url,
                "REGISTRY_SHORTAGE_NATS_PASSWORD": passwords[RECEIVER],
            }

            def count_rows():
                return mongo(f'const dbi = new Mongo("{internal["workspace_fixture"]}").getDB("registry"); '
                             'print(dbi.workspace_shortage_v1.countDocuments({}));')

            original = asyncio.run(commit_without_ack(url, passwords, env, inventory_env, count_rows))
            configure_broker(config, passwords, acknowledge=True)
            # Docker can reassign an automatically published port on restart.
            url = f"nats://127.0.0.1:{restart()}"
            env["REGISTRY_SHORTAGE_NATS_URL"] = url
            inventory_env["NATS_URL"] = url
            asyncio.run(after_restart(url, passwords, env, inventory_env, original, count_rows))
            assert count_rows() == "2"
            quarantine = mongo(
                f'const dbi = new Mongo("{internal["workspace_fixture"]}").getDB("registry"); '
                'print(JSON.stringify(dbi.workspace_shortage_quarantine_v1.find().toArray()));'
            )
            reasons = []
            for row in json.loads(quarantine):
                assert set(row) == {"_id", "reason", "expiresAt"}
                reasons.append(row["reason"])
            assert sorted(reasons) == ["conflicting-identity"] * 2 + ["invalid-binding-or-wire"] * 3
    print("Frozen Inventory alert, scoped pull and missed ACK recovery, retained inbox and personal state passed")


if __name__ == "__main__":
    main()
