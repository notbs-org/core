"""Two standalone stock runs through the real Manufacturing and Inventory owners."""

from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import signal
import subprocess
from uuid import uuid4

import identity_fixture as identity
from inventory_stock_threshold import inventory_http
from inventory_warehouses import JOURNAL, PLACE, READ, STOCK, WRITE, request, shelve

SUPERVISOR = "synthetic-stock-run-supervisor"
POSTER = "synthetic-stock-run-poster"
PEER_DENIED = "synthetic-stock-run-peer-denied"
MFG_READ = "manufacturing.stock-run.read"
MFG_COMPLETE = "manufacturing.stock-run.complete"
INV_READ = "inventory.stock-run.read"
INV_POST = "inventory.stock-run.post"
MEASURED_READ = "manufacturing.measured-run.read"
MEASURED_RELEASE = "manufacturing.measured-run.release"
MEASURED_COMPLETE = "manufacturing.measured-run.complete"
EXACT_READ = "inventory.measured-run.read"
EXACT_POST = "inventory.measured-run.post"


def grants(directory):
    manufacturing_path = Path(directory) / "manufacturing-policy.json"
    manufacturing = json.loads(manufacturing_path.read_text())
    master_path = identity.DIRECTORY / "identity-policy.json"
    master = json.loads(master_path.read_text())
    inventory = {**manufacturing, "principals": {}}
    for subject, mfg_permissions, inv_permissions in (
        (SUPERVISOR, [MFG_READ, MFG_COMPLETE, MEASURED_READ, MEASURED_RELEASE, MEASURED_COMPLETE],
         [INV_READ, EXACT_READ]),
        (POSTER, [MFG_READ, MEASURED_READ], [INV_READ, INV_POST, READ, WRITE, STOCK, PLACE, JOURNAL,
                                             EXACT_READ, EXACT_POST, "inventory.warehouse-stock.directory.read",
                                             "inventory.stock-threshold.read"]),
        (PEER_DENIED, [], [INV_READ, INV_POST, EXACT_READ, EXACT_POST]),
    ):
        actor_id = str(uuid4())
        if subject == SUPERVISOR:
            master["principals"][subject] = {
                "actor_id": actor_id, "grants": [{
                    "tenant_id": identity.TENANT, "organization_id": identity.ORGANIZATION,
                    "permissions": [identity.UNIT_ROLES_READ, "master-data.article.read"],
                }],
            }
        # Permit scoped reads in other organizations so a foreign key has to be hidden
        # by the owner query, independently of the grant checks.
        for policy, permissions, reads in (
            (manufacturing, mfg_permissions, [MFG_READ, MEASURED_READ]),
            (inventory, inv_permissions, [INV_READ, EXACT_READ]),
        ):
            policy["principals"][subject] = {
                "actor_id": actor_id,
                "grants": [
                    {"tenant_id": identity.TENANT, "organization_id": identity.ORGANIZATION,
                     "permissions": permissions},
                    {"tenant_id": identity.TENANT, "organization_id": identity.OTHER_ORGANIZATION,
                     "permissions": reads},
                    {"tenant_id": identity.OTHER_TENANT, "organization_id": identity.ORGANIZATION,
                     "permissions": reads},
                ],
            }
    manufacturing_path.write_text(json.dumps(manufacturing))
    master_path.write_text(json.dumps(master))
    inventory_path = Path(directory) / "inventory-policy.json"
    inventory_path.write_text(json.dumps(inventory))
    return inventory_path


def inventory_settings(uri, policy):
    binary = Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "debug/inventory"
    return binary.resolve(), {
        "PATH": os.environ["PATH"], "INVENTORY_MONGO_URI": uri,
        "NABS_IDENTITY_POLICY": str(policy),
        "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
    }


def measure_expect(call, method, run, status, body=None, subject=SUPERVISOR, scope=None):
    path = f"/v1/manufacturing/stock-runs/{run}/completion"
    got, headers, result = call(method, path, body, subject=subject, **({"scope": scope} if scope else {}))
    assert got == status, (method, path, status, got, result)
    assert headers.get("cache-control") == "no-store"
    return result


def prove_stock_runs(call, mfg_port, binary, env, mongo, internal, definitions):
    blank, finished, mass_only = definitions
    subprocess.run([binary, "provision-warehouse"], env=env, check=True, timeout=30)
    # Created before the first posting: two simultaneous first postings must not race its creation.
    mongo(f'const names = new Mongo({json.dumps(internal)}).getDB("inventory").getCollectionNames();'
          'for (const name of ["stock_run_postings", "measured_run_postings"])'
          '  if (!names.includes(name)) throw Error(name + " is not provisioned");')
    with inventory_http(binary, {**env, "INVENTORY_STOCK_RUN_MANUFACTURING_PEER": f"127.0.0.1:{mfg_port}"},
                        shutdown_signal=signal.SIGTERM) as port:
        def inv(path, status, **kwargs):
            return request(port, path, status, **({"subject": POSTER} | kwargs))

        warehouse = inv("/warehouses", 201, method="POST",
                        body={"code": "STOCK-RUN", "name": "Stock-run proof"})[1]["id"]
        root = f"/warehouses/{warehouse}"
        location = inv(root + "/locations", 200)[1]["rows"][0]["id"]
        # One Inventory-owned opening-stock fixture. Every subsequent change uses real owner APIs.
        def opened(sku, pieces):
            key = dict(tenantId=identity.TENANT, organizationId=identity.ORGANIZATION,
                       warehouseId=warehouse, catalogSku=sku, productRevision=None, unit="EA")
            mongo(f'new Mongo({json.dumps(internal)}).getDB("inventory").balances.updateOne({{_id:{json.dumps(key)}}},'
                  f'{{$inc:{{available:NumberInt({pieces}), onHand:NumberInt({pieces})}},'
                  '$setOnInsert:{schemaVersion:NumberInt(1)}}, {upsert:true})')

        opened("RAW-BAR", 10)
        opened("Z-CAP", 8)

        def balance(sku, revision=None):
            query = f'?sku={sku}&location_id={location}' + (f"&revision={revision}" if revision else "")
            return inv(root + "/stock" + query, 200)[1]["total"]

        # The bars lie at the run's location, the caps at no recorded one: both are usable.
        shelve(port, warehouse, ("RAW-BAR", None), None, location, "10", subject=POSTER)
        first, second = str(uuid4()), str(uuid4())
        start = f"/stock-runs/{first}/posting"
        finish = f"/stock-runs/{second}/posting"
        actuals = dict(sku="CUT-BLANK", revision="v1.0", bom_version=blank["version"],
                       warehouse_id=warehouse, location_id=location, unit="EA",
                       planned_output="10", good_output="7", unexplained_shortfall="3",
                       # One bar less than planned: what was really used counts.
                       inputs=[dict(sku=sku, revision=None, quantity=used)
                               for sku, used in (("Z-CAP", "10"), ("RAW-BAR", "9"))])
        next_stage = dict(actuals, sku="FINISHED-SHAFT", revision="v1.0", bom_version=finished["version"],
                          planned_output="7", unexplained_shortfall="0",
                          inputs=[dict(sku="CUT-BLANK", revision="v1.0", quantity="7")])

        inv(start, 404, method="POST")
        measure_expect(call, "POST", first, 403, actuals, subject=POSTER)
        measure_expect(call, "POST", first, 422, dict(actuals, unit="KGM"))
        measure_expect(call, "POST", str(uuid4()), 422,
                       dict(actuals, sku=mass_only["sku"], bom_version=mass_only["version"]))
        measure_expect(call, "POST", first, 422, dict(actuals, unexplained_shortfall="0"))
        measure_expect(call, "POST", first, 409, dict(actuals, bom_version=blank["version"] + 1))
        measure_expect(call, "POST", first, 422, dict(actuals, inputs=actuals["inputs"][:1]))
        recorded = measure_expect(call, "POST", first, 201, actuals)
        assert recorded["good_output"] == "7" and recorded["unexplained_shortfall"] == "3"
        assert measure_expect(call, "GET", first, 200) == recorded
        assert recorded == measure_expect(call, "POST", first, 200, dict(actuals, inputs=actuals["inputs"][::-1]))
        measure_expect(call, "POST", first, 409, dict(actuals, good_output="8", unexplained_shortfall="2"))
        measure_expect(call, "GET", first, 404, scope=(identity.TENANT, identity.OTHER_ORGANIZATION))
        measure_expect(call, "GET", first, 404, scope=(identity.OTHER_TENANT, identity.ORGANIZATION))

        wrong_revision = dict(next_stage, inputs=[dict(sku="CUT-BLANK", revision="v2.0", quantity="7")])
        measure_expect(call, "POST", second, 422, wrong_revision)
        recorded_next = measure_expect(call, "POST", second, 201, next_stage)
        inv(finish, 409, method="POST")  # The intermediate has been measured, not stocked.
        inv(start, 403, method="POST", subject=SUPERVISOR)
        inv(start, 403, method="POST", subject=PEER_DENIED)
        inv(start, 400, method="POST", body={"quantity": "70"})
        status, short = inv(start, 409, method="POST")
        assert short["missing"] == [{"sku": "Z-CAP", "revision": None, "unit": "EA", "needed": "10", "free": "8"}], short
        inv(start, 404)
        status, _, recent = call("GET", "/v1/manufacturing/stock-runs?limit=2", subject=SUPERVISOR)
        assert status == 200 and recent["items"] == [recorded_next, recorded], recent
        status, _, recent = call("GET", "/v1/manufacturing/stock-runs?sku=CUT-BLANK", subject=SUPERVISOR)
        assert status == 200 and recent["items"] == [recorded], recent
        assert balance("RAW-BAR") == {"physical": "10", "available": "10", "reserved": "0"}
        assert balance("CUT-BLANK") is None
        assert all(row["kind"] != "production-posting" for row in inv(root + "/stock-movements", 200)[1]["rows"])

        opened("Z-CAP", 2)
        with ThreadPoolExecutor(max_workers=2) as pool:
            results = list(pool.map(lambda _: inv(start, (200, 201), method="POST"), range(2)))
        assert sorted(status for status, _ in results) == [200, 201]
        posted = results[0][1]
        assert posted == results[1][1]
        assert balance("CUT-BLANK") == {"physical": "7", "available": "7", "reserved": "0"}
        inv(start, 409, method="POST", subject=PEER_DENIED)
        inv(start, 404, organization=identity.OTHER_ORGANIZATION)
        inv(start, 404, tenant=identity.OTHER_TENANT)
        final = inv(finish, 201, method="POST")[1]
        assert inv(start, 200, method="POST")[1] == posted
        assert inv(finish, 200, method="POST")[1] == final
        assert balance("RAW-BAR") == {"physical": "1", "available": "1", "reserved": "0"}
        assert balance("CUT-BLANK") == {"physical": "0", "available": "0", "reserved": "0"}
        assert inv(root + "/stock?sku=Z-CAP", 200)[1]["total"]["physical"] == "0"
        assert balance("FINISHED-SHAFT") == {"physical": "7", "available": "7", "reserved": "0"}

        journal = [row for row in inv(root + "/stock-movements", 200)[1]["rows"]
                   if row["kind"] == "production-posting"]
        assert len(journal) == 5
        for posting, expected in (
            (posted, {("RAW-BAR", None): "-9", ("Z-CAP", None): "-10", ("CUT-BLANK", None): "7"}),
            (final, {("CUT-BLANK", None): "-7", ("FINISHED-SHAFT", None): "7"}),
        ):
            assert {(x["sku"], x["revision"]): x["quantity"] for x in posting["movements"]} == expected
            for movement in posting["movements"]:
                matches = [row for row in journal if row["references"] == {
                    "movement_id": movement["movement_id"], "posting_id": posting["posting_id"],
                }]
                assert len(matches) == 1
                row = matches[0]
                debit = movement["quantity"].startswith("-")
                assert row["source" if debit else "destination"] == {"location_id": location}
                assert row["destination" if debit else "source"] is None
                assert row["warehouse_delta"] == movement["quantity"]

    return ((first, recorded, posted), (second, recorded_next, final))


def recover_inventory(binary, env, runs):
    # No Manufacturing peer is configured after restart; readback and replay use
    # the original committed movements regardless of how current stock has changed.
    with inventory_http(binary, env, shutdown_signal=signal.SIGTERM) as port:
        for run, _, posting in runs:
            path = f"/stock-runs/{run}/posting"
            assert request(port, path, 200, subject=POSTER)[1] == posting
            assert request(port, path, 200, method="POST", subject=POSTER)[1] == posting
    print("Standalone stock runs: exact actuals, rollback, scoped denial, two stages and immutable restart replay passed")
