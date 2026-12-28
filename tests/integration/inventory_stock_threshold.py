"""Verify the proposed Inventory answer through real HTTP, JWT and MongoDB."""
from contextlib import contextmanager
from datetime import datetime, timezone
from http.client import HTTPConnection
import json
from pathlib import Path
import socket
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from uuid import uuid4

import identity_fixture as identity


@contextmanager
def inventory_http(inventory, env, *, shutdown_signal=None):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    with subprocess.Popen([inventory, "serve"], env={**env, "NABS_BIND": f"127.0.0.1:{port}"}) as proc:
        try:
            deadline = monotonic() + 10
            while True:
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=0.25):
                        break
                except OSError:
                    assert proc.poll() is None and monotonic() < deadline, "Inventory did not listen"
                    sleep(0.05)
            yield port
            if shutdown_signal is not None:
                proc.send_signal(shutdown_signal)
                assert proc.wait(timeout=8) == 0, "Inventory did not drain successfully"
        finally:
            if proc.poll() is None:
                proc.kill()


def request(port, expected_status, warehouse, query="unit=EA&threshold=10", *,
            tenant=identity.TENANT, organization=identity.ORGANIZATION,
            subject="synthetic-writer", method="GET"):
    headers = {"X-Nabs-Tenant": tenant, "X-Nabs-Organization": organization}
    if subject:
        headers["Authorization"] = "Bearer " + identity.token(subject=subject)
    conn = HTTPConnection("127.0.0.1", port, timeout=8)
    try:
        conn.request(method, f"/v1/inventory/warehouses/{warehouse}/stock-threshold?{query}", headers=headers)
        response = conn.getresponse()
        data = response.read()
        assert response.status == expected_status, (response.status, expected_status)
        assert response.getheader("Cache-Control") == "no-store"
        if expected_status == 401:
            assert response.getheader("WWW-Authenticate") == "Bearer"
        if expected_status != 200:
            # A bare status code becomes a problem body without request details.
            assert response.getheader("Content-Type") == "application/problem+json"
            assert json.loads(data) == {"type": "about:blank", "title": response.reason,
                                        "status": expected_status}
            return None
        return json.loads(data)
    finally:
        conn.close()


def prove_stock_threshold(inventory, env, mongo, db):
    example = json.loads(Path("contracts/examples/inventory/stock-threshold-v1.json").read_text())
    warehouse = example["warehouse_id"]
    other_warehouse = str(uuid4())

    def key(sku, revision=None, **changes):
        return dict(tenantId=identity.TENANT, organizationId=identity.ORGANIZATION,
                    warehouseId=warehouse, catalogSku=sku, productRevision=revision,
                    unit="EA") | changes

    def insert(stock, available, physical=None):
        on_hand = "" if physical is None else f",onHand:NumberInt({physical})"
        mongo(db + f"dbi.balances.insertOne({{_id:{json.dumps(stock)},available:NumberInt({available}),"
              f"expected:NumberInt(90),schemaVersion:NumberInt(1){on_hand}}});")

    def state():
        return mongo(db + '''
            print(EJSON.stringify(dbi.getCollectionNames().sort().map(
                name => [name, dbi[name].find().sort({_id:1}).toArray(), dbi[name].getIndexes()]
            ), {relaxed:false}));
        ''')

    with TemporaryDirectory() as directory:
        identity.DIRECTORY = Path(directory) / "identity"
        identity.KEY = identity.DIRECTORY / "issuer-test.key"
        identity.AUDIENCE = "nabs-inventory-stock-threshold-test"
        identity.initialize()
        policy_path = identity.DIRECTORY / "identity-policy.json"
        policy = json.loads(policy_path.read_text())
        # A grant in another scope still cannot override the configured warehouse.
        policy["principals"]["synthetic-writer"]["grants"] = [
            {"tenant_id": tenant, "organization_id": organization,
             "permissions": ["inventory.stock-threshold.read"]}
            for tenant, organization in (
                (identity.TENANT, identity.ORGANIZATION),
                (identity.TENANT, identity.OTHER_ORGANIZATION),
                (identity.OTHER_TENANT, identity.ORGANIZATION),
            )
        ]
        policy_path.write_text(json.dumps(policy))
        env = env | {
            "NABS_IDENTITY_POLICY": str(policy_path),
            "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
            "INVENTORY_TENANT_ID": identity.TENANT,
            "INVENTORY_ORGANIZATION_ID": identity.ORGANIZATION,
            "INVENTORY_WAREHOUSE_ID": warehouse,
        }

        with inventory_http(inventory, env) as port:
            before = state()
            request(port, 503, warehouse)  # Missing required index must not trigger a scan or create one.
            request(port, 401, warehouse, subject=None)
            request(port, 403, warehouse, subject="synthetic-planning-reader")
            request(port, 403, other_warehouse)
            request(port, 403, warehouse, organization=identity.OTHER_ORGANIZATION)
            request(port, 403, warehouse, tenant=identity.OTHER_TENANT)
            request(port, 405, warehouse, method="POST")
            for query in ("unit=kg&threshold=10", "unit=EA", "threshold=10", "unit=EA&threshold=-1",
                          "unit=EA&threshold=10.0", "unit=EA&threshold=010",
                          "unit=EA&threshold=1000001", "unit=EA&threshold=10&threshold=20"):
                request(port, 400, warehouse, query)
            assert state() == before, "Denied or unprovisioned requests changed Inventory state"

            for _ in range(2):
                subprocess.run([inventory, "provision-stock-threshold"], env=env, check=True, timeout=30)
            insert(key("OTHER-UNIT", unit="KG"), 0, 0)
            insert(key("OTHER-WAREHOUSE", warehouseId=other_warehouse), 0, 0)
            insert(key("OTHER-TENANT", tenantId=identity.OTHER_TENANT), 0, 0)
            insert(key("OTHER-ORG", organizationId=identity.OTHER_ORGANIZATION), 0, 0)
            legacy = key("UNUSED", articleId=str(uuid4()))
            del legacy["catalogSku"], legacy["productRevision"]
            insert(legacy, 0)
            request(port, 404, warehouse)  # No catalog EA balance at this warehouse.

            insert(key("NM-COUPLING"), 10, 10)
            insert(key("NM-RAIL"), 12, 12)
            assert request(port, 200, warehouse)["rows"] == []  # Existing rows, but none below ten.
            insert(key("NM-SENSOR"), 8)
            insert(key("NM-SCREW"), 4, 6)
            insert(key("NM-ENDPLATE", "B"), 4, 4)
            insert(key("NM-ENDPLATE"), 4, 12)
            insert(key("NM-1000", "A"), 0, 0)
            before = state()
            answer = request(port, 200, warehouse)
            age = datetime.now(timezone.utc) - datetime.fromisoformat(answer["observed_at"])
            assert 0 <= age.total_seconds() < 33
            answer["observed_at"] = example["observed_at"]
            assert answer == example
            assert [row["available"] for row in request(port, 200, warehouse, "unit=EA&threshold=20")["rows"]] == [
                "0", "4", "4", "4", "8", "10", "12",
            ]
            assert state() == before, "Threshold reads changed Inventory state"

            for sku, mutation in (
                ("BAD-NEGATIVE", "{$set:{available:NumberInt(-1)}}"),
                ("BAD-PHYSICAL", "{$set:{available:NumberInt(11)}}"),  # Would be filtered out.
                ("BAD-NULL", "{$set:{onHand:null}}"),
                ("BAD-MISSING", "{$unset:{available:1}}"),
            ):
                stock = key(sku)
                insert(stock, 0, 10)
                selector = f"{{_id:{json.dumps(stock)}}}"
                mongo(db + f"dbi.balances.updateOne({selector}, {mutation});")
                request(port, 503, warehouse)
                mongo(db + f"dbi.balances.deleteOne({selector});")
            mongo(db + f'''
                const stock = {json.dumps(key("CAP"))};
                dbi.balances.insertMany(Array.from({{length:249}}, (_, i) => ({{
                    _id:{{...stock, catalogSku:`CAP-${{i}}`}}, schemaVersion:NumberInt(1),
                    available:NumberInt(100)
                }})));
            ''')
            assert request(port, 200, warehouse)["rows"] == example["rows"]
            insert(key("CAP-OVERFLOW"), 100, 100)
            request(port, 422, warehouse)

        with inventory_http(inventory, env | {"INVENTORY_WAREHOUSE_ID": ""}) as port:
            request(port, 403, warehouse)
        # Bind a local port without listening so no MongoDB backend is reachable.
        with socket.socket() as offline:
            offline.bind(("127.0.0.1", 0))
            uri = f"mongodb://127.0.0.1:{offline.getsockname()[1]}/?serverSelectionTimeoutMS=500"
            with inventory_http(inventory, env | {"INVENTORY_MONGO_URI": uri}) as port:
                request(port, 503, warehouse)
    print("Inventory stock threshold: scoped snapshot, evidence gaps, limits and no writes passed")
