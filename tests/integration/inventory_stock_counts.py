"""Verify count-to-ledger behavior on the Inventory replica set through scoped HTTP."""

from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from threading import Barrier
from uuid import uuid4

import identity_fixture as identity
from inventory_stock_threshold import inventory_http
from inventory_warehouses import BASE, JOURNAL, PLACE, RESERVE, SETTLE, STOCK, TRANSFER, WRITE, request

COUNT_READ = "inventory.warehouse-stock.count.read"
RECORD = "inventory.warehouse-stock.count.record"
RECONCILE = "inventory.warehouse-stock.count.reconcile"
SUPERVISOR = "synthetic-supervisor"


def new_id():
    return str(uuid4())


def compete(left, right):
    barrier = Barrier(2, timeout=5)

    def run(operation):
        barrier.wait()
        return operation()

    with ThreadPoolExecutor(max_workers=2) as pool:
        jobs = [pool.submit(run, operation) for operation in (left, right)]
        return tuple(job.result() for job in jobs)


def prove_stock_counts(inventory, env, mongo, db):
    with TemporaryDirectory() as directory:
        identity.DIRECTORY = Path(directory) / "identity"
        identity.KEY = identity.DIRECTORY / "issuer-test.key"
        identity.AUDIENCE = "nabs-inventory-stock-count-test"
        identity.initialize()
        policy_path = identity.DIRECTORY / "identity-policy.json"
        policy = json.loads(policy_path.read_text())
        supervisor = new_id()
        for subject, actor, scopes, permissions in [
            ("synthetic-writer", identity.ACTOR, [
                (identity.TENANT, identity.ORGANIZATION),
                (identity.TENANT, identity.OTHER_ORGANIZATION),
                (identity.OTHER_TENANT, identity.ORGANIZATION),
            ], [WRITE, STOCK, PLACE, TRANSFER, RESERVE, SETTLE, RECORD, COUNT_READ, JOURNAL]),
            (SUPERVISOR, supervisor, [(identity.TENANT, identity.ORGANIZATION)], [RECONCILE, COUNT_READ]),
            ("synthetic-reader", new_id(), [(identity.TENANT, identity.ORGANIZATION)], [COUNT_READ]),
        ]:
            policy["principals"][subject] = {
                "actor_id": actor,
                "grants": [
                    {"tenant_id": tenant, "organization_id": org, "permissions": permissions}
                    for tenant, org in scopes
                ],
            }
        policy_path.write_text(json.dumps(policy))
        env = env | {
            "NABS_IDENTITY_POLICY": str(policy_path),
            "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
            "INVENTORY_TENANT_ID": identity.TENANT,
            "INVENTORY_ORGANIZATION_ID": identity.ORGANIZATION,
        }
        subprocess.run([inventory, "provision-warehouse"], env=env, check=True, timeout=35)
        with inventory_http(inventory, env) as port:
            warehouse = request(port, BASE, 201, method="POST",
                                body={"name": "Count warehouse", "code": "COUNT"})[1]["id"]
            root = f"{BASE}/{warehouse}"
            first = request(port, root + "/locations", 201, method="POST",
                            body={"name": "Count bin", "code": "COUNT-BIN", "expected_revision": 1})[1]
            second = request(port, root + "/locations", 201, method="POST",
                             body={"name": "Other bin", "code": "OTHER-BIN", "expected_revision": 2})[1]
            layout_revision = second["warehouse_revision"]
            location = first["id"]
            other_bin = second["id"]
            key = dict(tenantId=identity.TENANT, organizationId=identity.ORGANIZATION, warehouseId=warehouse)
            pool = dict(key, catalogSku="COUNT-1", productRevision="A", unit="EA")
            # Existing located balances have no stockRevision. Use actual putaway
            # for the 20 -> 18 example and historical rows for upgrade/race cases.
            historical = [
                {"_id": dict(key, locationId=location, item=dict(catalogSku=sku, productRevision=None, unit="EA"))}
                for sku in ("RESERVED", "TRANSFER", "LEGACY")
            ]
            mongo(db + f"""
                for (const row of {json.dumps([{"_id": pool}, *historical])}) {{
                    dbi.balances.insertOne({{...row, available:NumberInt(20), onHand:NumberInt(20),
                                           schemaVersion:NumberInt(1)}});
                }}
            """)
            putaway = {"movement_id": new_id(), "location_id": location, "expected_revision": layout_revision,
                       "sku": "COUNT-1", "revision": "A", "direction": "put_away", "quantity": "20"}
            request(port, root + "/stock-placements", 201, method="POST", body=putaway)
            main, adjustment, movement = exercise_count(port, root, location, putaway, supervisor)
            exercise_stale(port, root, location, other_bin, layout_revision)
            exercise_competing_stock(port, root, location, other_bin, layout_revision)
            old = stock(port, root, location, sku="LEGACY")
            assert old["count_snapshot"]["stock_revision"] == 0
            zero = observation(old, "0")
            assert record(port, root, zero)["variance"] == "-20"
            zero_movement = reconcile(port, root, zero, adjustment_request(), 201)[1]
            assert zero_movement["after"] == quantities(0)
            matched = observation(stock(port, root, location, sku="LEGACY"), "0")
            assert record(port, root, matched)["status"] == "matched"
            assert reconcile(port, root, matched, adjustment_request(), 409)[1]["code"] == "no_discrepancy"
            gain = observation(stock(port, root, location, sku="LEGACY"), "2")
            assert record(port, root, gain)["variance"] == "2"
            assert reconcile(port, root, gain, adjustment_request(), 201)[1]["after"] == quantities(2)

        with inventory_http(inventory, env) as port:
            detail = f"{root}/stock-counts/{main['count_id']}"
            rows = request(port, root + "/stock-counts", 200, subject="synthetic-reader")[1]["rows"]
            assert next(row for row in rows if row["count_id"] == main["count_id"])["status"] == "reconciled"
            assert request(port, detail + "/reconciliation", 200, subject="synthetic-reader")[1] == movement
            assert reconcile(port, root, main, adjustment, 200)[1] == movement
            assert record(port, root, main, 200)["movement_id"] == adjustment["movement_id"]
            assert stock(port, root, location)["total"] == quantities(18)
            assert stock(port, root, location, sku="LEGACY")["total"] == quantities(2)
            exercise_list(port, root, main)
            # Existing readers still see the original journal profile.
            rows = request(port, root + "/stock-movements", 200)[1]["rows"]
            assert any(row["references"].get("movement_id") == putaway["movement_id"] for row in rows)
            assert not any(row["kind"] == "stock-count-adjustment" for row in rows)
        mongo(db + f"""
            const adjustment = {json.dumps(dict(key, kind="stock-count-adjustment"))};
            const rows = dbi.stock_movements.find({{
                "_id.tenantId": adjustment.tenantId, "_id.organizationId": adjustment.organizationId,
                "_id.warehouseId": adjustment.warehouseId, "_id.kind": adjustment.kind,
                "movement.count_id": "{main['count_id']}"
            }}).toArray();
            if (rows.length !== 1 || rows[0].quantity !== -2 ||
                rows[0]._id.movementId !== "{adjustment['movement_id']}") throw Error("count ledger audit");
        """)
    print("Physical counts, version fence, reservation safety, adjustment audit and restart replay passed")


def quantities(physical, held=0):
    return {"physical": str(physical), "reserved": str(held), "available": str(physical - held)}


def stock(port, root, location, sku="COUNT-1"):
    revision = "&revision=A" if sku == "COUNT-1" else ""
    return request(port, f"{root}/stock?location_id={location}&sku={sku}{revision}", 200)[1]


def observation(position, observed):
    return {
        **{key: position[key] for key in ("location_id", "sku", "revision", "unit")},
        "snapshot": position["count_snapshot"], "observed_physical": observed,
        "count_id": new_id(), "reason": "Physical shelf check",
    }


def record(port, root, count, status=201, **kwargs):
    return request(port, root + "/stock-counts", status, method="POST", body=count, **kwargs)[1]


def adjustment_request(**changes):
    return {"movement_id": new_id(), "reason": "Reviewed physical discrepancy"} | changes


def reconcile(port, root, count, adjustment, status, *, subject=SUPERVISOR, **kwargs):
    path = f"{root}/stock-counts/{count['count_id']}/reconciliation"
    return request(port, path, status, method="PUT", body=adjustment, subject=subject, **kwargs)


def exercise_count(port, root, location, putaway, supervisor):
    position = stock(port, root, location)
    assert position["total"] == quantities(20)
    count = observation(position, "18")
    adjustment = adjustment_request()
    for fields in ({"unit": "KG"}, {"observed_physical": "-1"}, {"observed_physical": "18.5"},
                   {"observed_physical": "018"}, {"observed_physical": "2147483648"}):
        record(port, root, count | fields, 400)
    record(port, root, count, 403, subject="synthetic-reader")
    record(port, root, count, 401, subject=None)
    record(port, root, count | {"sku": "UNKNOWN"}, 404)
    record(port, root, count | {"location_id": new_id()}, 404)
    old_layout = count["snapshot"] | {"warehouse_revision": count["snapshot"]["warehouse_revision"] - 1}
    assert record(port, root, count | {"snapshot": old_layout}, 409)["code"] == "stale_snapshot"
    for wrong_scope in ({"organization": identity.OTHER_ORGANIZATION}, {"tenant": identity.OTHER_TENANT}):
        request(port, root + "/stock-counts", 404, **wrong_scope)
        record(port, root, count, 404, **wrong_scope)
    result = record(port, root, count)
    assert result == record(port, root, count, 200)
    assert result["expected_physical"] == "20" and result["variance"] == "-2"
    assert result["status"] == "discrepancy" and result["movement_id"] is None
    assert result["actor"] == identity.ACTOR and result["reason"] == count["reason"] and result["recorded_at"]
    assert stock(port, root, location) == position
    detail = f"{root}/stock-counts/{count['count_id']}"
    request(port, detail + "/reconciliation", 404)
    request(port, detail + "/reconciliation", 404, organization=identity.OTHER_ORGANIZATION)
    request(port, detail + "/reconciliation", 403, subject="synthetic-planning-reader")
    assert record(port, root, count | {"observed_physical": "17"}, 409)["code"] == "replay_conflict"
    reconcile(port, root, count, adjustment, 403, subject="synthetic-writer")
    reconcile(port, root, count, adjustment, 403, organization=identity.OTHER_ORGANIZATION)
    assert reconcile(port, root, count, adjustment | {"movement_id": putaway["movement_id"]}, 409)[1] == {
        "code": "replay_conflict",
    }
    results = compete(*(lambda: reconcile(port, root, count, adjustment, (200, 201)) for _ in range(2)))
    assert sorted(result[0] for result in results) == [200, 201]
    movement = results[0][1]
    assert movement == results[1][1]
    assert movement["before"] == quantities(20) and movement["after"] == quantities(18)
    assert movement["warehouse_delta"] == "-2" and movement["actor"] == supervisor
    assert movement["kind"] == "stock-count-adjustment" and movement["snapshot"] == count["snapshot"]
    assert movement["count_id"] == count["count_id"] and movement["reason"] == adjustment["reason"]
    assert reconcile(port, root, count, adjustment | {"reason": "Changed posting reason"}, 409)[1]["code"] == (
        "replay_conflict"
    )
    request(port, root + "/stock-placements", 409, method="POST",
            body=putaway | {"movement_id": adjustment["movement_id"]})
    return count, adjustment, movement


def exercise_stale(port, root, location, other_bin, revision):
    count = observation(stock(port, root, location), "17")
    record(port, root, count)
    transfer = {"movement_id": new_id(), "source_location_id": location, "destination_location_id": other_bin,
                "expected_revision": revision, "sku": "COUNT-1", "revision": "A", "quantity": "1",
                "business_reference": "Recheck stale count"}
    request(port, root + "/stock-transfers", 201, method="POST", body=transfer)
    request(port, root + "/stock-transfers", 201, method="POST",
            body=transfer | {"movement_id": new_id(), "source_location_id": other_bin,
                             "destination_location_id": location})
    assert stock(port, root, location)["total"] == quantities(18)
    assert record(port, root, count | {"count_id": new_id()}, 409)["code"] == "stale_snapshot"
    assert reconcile(port, root, count, adjustment_request(), 409)[1]["code"] == "stale_snapshot"


def exercise_competing_stock(port, root, location, other_bin, revision):
    count = observation(stock(port, root, location, sku="TRANSFER"), "18")
    record(port, root, count)
    transfer = {"movement_id": new_id(), "source_location_id": location, "destination_location_id": other_bin,
                "expected_revision": revision, "sku": "TRANSFER", "quantity": "19",
                "business_reference": "Competing transfer"}
    posting = adjustment_request()
    (adjusted, adjustment), (moved, _) = compete(
        lambda: reconcile(port, root, count, posting, (201, 409)),
        lambda: request(port, root + "/stock-transfers", (201, 409), method="POST", body=transfer),
    )
    assert sorted((adjusted, moved)) == [201, 409]
    if moved == 201:
        assert adjustment["code"] == "stale_snapshot"
        assert stock(port, root, location, sku="TRANSFER")["total"] == quantities(1)
        assert stock(port, root, other_bin, sku="TRANSFER")["total"] == quantities(19)
    else:
        assert stock(port, root, location, sku="TRANSFER")["total"] == quantities(18)
        assert stock(port, root, other_bin, sku="TRANSFER")["total"] is None

    count = observation(stock(port, root, location, sku="RESERVED"), "18")
    record(port, root, count)
    hold = {"reservation_id": new_id(), "location_id": location, "expected_revision": revision,
            "sku": "RESERVED", "quantity": "19", "business_reference": "Competing hold"}
    hold_path = root + "/stock-reservations"
    posting = adjustment_request()
    (adjusted, adjustment), (_, allocation) = compete(
        lambda: reconcile(port, root, count, posting, (201, 409)),
        lambda: request(port, hold_path, 201, method="POST", body=hold),
    )
    physical, reserved = (18, 18) if adjusted == 201 else (20, 19)
    if adjusted == 409:
        assert adjustment["code"] == "reservation_conflict"
    assert allocation["allocated"] == str(reserved)
    assert stock(port, root, location, sku="RESERVED")["total"] == quantities(physical, reserved)
    blocked = observation(stock(port, root, location, sku="RESERVED"), "0")
    assert record(port, root, blocked)["expected_reserved"] == str(reserved)
    posting = adjustment_request()
    assert reconcile(port, root, blocked, posting, 409)[1]["code"] == "reservation_conflict"
    request(port, f"{hold_path}/{hold['reservation_id']}/settlement", 201,
            method="PUT", body={"action": "release", "reason": "Fixture commitment released"})
    assert reconcile(port, root, blocked, posting, 409)[1]["code"] == "stale_snapshot"
    assert stock(port, root, location, sku="RESERVED")["total"] == quantities(physical)

    request(port, hold_path, 201, method="POST",
            body=hold | {"reservation_id": new_id(), "quantity": "5"})
    safe = observation(stock(port, root, location, sku="RESERVED"), str(physical - 1))
    record(port, root, safe)
    posted = reconcile(port, root, safe, adjustment_request(), 201)[1]
    assert posted["before"] == quantities(physical, 5)
    assert posted["after"] == quantities(physical - 1, 5)
    assert stock(port, root, location, sku="RESERVED")["total"] == posted["after"]


def exercise_list(port, root, main):
    path = root + "/stock-counts"
    all_rows = request(port, path, 200)[1]["rows"]
    assert len(all_rows) == 9
    assert [row["count_id"] for row in all_rows] == sorted(row["count_id"] for row in all_rows)
    filtered = path + f"?sku=COUNT-1&revision=A&location_id={main['location_id']}&limit=1"
    first = request(port, filtered, 200)[1]
    assert first["next_after"] == first["rows"][0]["count_id"]
    second = request(port, filtered + "&after=" + first["next_after"], 200)[1]
    assert second["next_after"] is None
    assert {row["status"] for row in first["rows"] + second["rows"]} == {"reconciled", "discrepancy"}
    unrevisioned = path + f"?sku=COUNT-1&location_id={main['location_id']}"
    assert request(port, unrevisioned, 200)[1] == {"rows": [], "next_after": None}
    request(port, path + "?sku=COUNT-1", 400)
    request(port, path + "?limit=51", 400)
