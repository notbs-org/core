"""Inventory stock directory and cross-warehouse transfers against the real replica-set ledger."""

from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPConnection
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from threading import Barrier
from uuid import uuid4

import identity_fixture as identity
from inventory_stock_counts import RECORD, RECONCILE, adjustment_request, compete, observation, quantities
from inventory_stock_threshold import inventory_http
from inventory_warehouses import (
    BASE, JOURNAL, PLACE, READ, RESERVE, REVERSE, STOCK, TRANSFER, WRITE,
    request as signed_request,
)

DIRECTORY = "inventory.warehouse-stock.directory.read"
STOCK_PATH = "/stock"
# Fresh scopes keep the directory independent of the other Inventory proofs sharing this database.
SCOPE = {}


def request(port, path, status, **kwargs):
    kwargs.setdefault("tenant", SCOPE["tenant"])
    kwargs.setdefault("organization", SCOPE["organization"])
    return signed_request(port, path, status, **kwargs)


def make_warehouse(port, code, locations, **scope):
    _, warehouse = request(port, BASE, 201, method="POST", body={"code": code, "name": code.title()}, **scope)
    root = BASE + "/" + warehouse["id"]
    revision, ids = 1, {}
    for location in locations:
        _, created = request(port, root + "/locations", 201, method="POST", **scope, body={
            "expected_revision": revision, "code": location, "name": location.title()})
        revision, ids[location] = created["warehouse_revision"], created["id"]
    return {"id": warehouse["id"], "root": root, "revision": revision, "location": ids}


def seed(mongo, db, warehouse, location, sku, revision, count, organization=None):
    """Free stock lying at one location, as Inventory keeps it: the location's balance and the pool."""
    scope = {"tenantId": SCOPE["tenant"], "organizationId": organization or SCOPE["organization"],
             "warehouseId": warehouse["id"]}
    item = {"catalogSku": sku, "productRevision": revision, "unit": "EA"}
    mongo(db + f"""
        const counts = {{onHand:NumberInt({count}), available:NumberInt({count})}};
        const none = NumberInt(0);
        dbi.balances.insertOne({{_id:{json.dumps({**scope, "locationId": warehouse["location"][location], "item": item})},
            ...counts, held:none, stockRevision:none, schemaVersion:NumberInt(2)}});
        dbi.balances.insertOne({{_id:{json.dumps({**scope, **item})}, ...counts,
            unshelved: {{onHand:none, available:none}}, schemaVersion:NumberInt(1)}});""")


def directory(port, query="", status=200, **scope):
    return request(port, STOCK_PATH + ("?" + query if query else ""), status, **scope)[1]


def collect(port, query):
    rows, path = [], query + "&limit=3"
    while True:
        page = directory(port, path)
        rows += page["rows"]
        if not page["next_after"]:
            return rows
        path = query + "&limit=3&after=" + page["next_after"]


def physical(rows):
    return sum(int(row["physical"]) for row in rows)


def transfer_body(source, destination, quantity, sku="BOLT-8", revision="A", **extra):
    return {"movement_id": str(uuid4()), "source_location_id": source,
            "destination_location_id": destination, "sku": sku, "revision": revision,
            "quantity": str(quantity), "business_reference": "REBALANCE", **extra}


def prove_stock_directory(inventory, env, mongo, db):
    with TemporaryDirectory() as directory_path:
        identity.DIRECTORY = Path(directory_path) / "identity"
        identity.KEY = identity.DIRECTORY / "issuer-test.key"
        identity.AUDIENCE = "nabs-inventory-directory-test"
        identity.initialize()
        policy_path = identity.DIRECTORY / "identity-policy.json"
        policy = json.loads(policy_path.read_text())
        SCOPE.update(tenant=str(uuid4()), organization=str(uuid4()),
                     other_organization=str(uuid4()), other_tenant=str(uuid4()))
        scopes = [(SCOPE["tenant"], SCOPE["organization"]),
                  (SCOPE["tenant"], SCOPE["other_organization"]),
                  (SCOPE["other_tenant"], SCOPE["organization"])]
        for subject, permissions in [
            ("synthetic-writer", [READ, WRITE, STOCK, PLACE, TRANSFER, REVERSE, JOURNAL, RESERVE, DIRECTORY, RECORD]),
            ("synthetic-reader", [READ, STOCK, DIRECTORY, JOURNAL]),
            ("synthetic-planning-reader", [READ, WRITE, STOCK]),
            ("synthetic-editor", [TRANSFER, RECONCILE]),
        ]:
            policy["principals"][subject]["grants"] = [
                {"tenant_id": tenant, "organization_id": org, "permissions": permissions}
                for tenant, org in scopes
            ]
        policy_path.write_text(json.dumps(policy))
        env = env | {
            "NABS_IDENTITY_POLICY": str(policy_path),
            "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
            "INVENTORY_TENANT_ID": SCOPE["tenant"],
            "INVENTORY_ORGANIZATION_ID": SCOPE["organization"],
            "INVENTORY_WAREHOUSE_ID": str(uuid4()),
        }
        subprocess.run([inventory, "provision-warehouse"], env=env, check=True, timeout=35)
        other = {"organization": SCOPE["other_organization"]}
        with inventory_http(inventory, env) as port:
            state = exercise_transfers(port, mongo, db, other)
            exercise_directory(port, state, other)
            exercise_ages(port, other)
            command, detail = exercise_reconciliation(port, mongo, db, state)
        with inventory_http(inventory, env) as port:
            verify_restart(port, state)
            for side in ("north", "south"):
                path = state[side]["root"] + "/stock-transfers/" + command["movement_id"]
                assert request(port, path, 200, subject="synthetic-reader")[1] == detail
            request(port, state["north"]["root"] + "/stock-transfers", 200, method="POST", body=command)
            assert position(port, state["north"], "AISLE-1")["total"] == quantities(13, 5)
            assert position(port, state["south"], "DOCK")["total"] == quantities(10)
    print("Stock directory, cross-warehouse transfers, concurrency, isolation and restart passed")


def exercise_transfers(port, mongo, db, other):
    north = make_warehouse(port, "NORTH", ["AISLE-1", "AISLE-2"])
    south = make_warehouse(port, "SOUTH", ["DOCK"])
    foreign = make_warehouse(port, "FOREIGN", ["BIN"], **other)
    a1, a2 = north["location"]["AISLE-1"], north["location"]["AISLE-2"]
    b1 = south["location"]["DOCK"]
    seed(mongo, db, north, "AISLE-1", "BOLT-8", "A", 100)
    seed(mongo, db, north, "AISLE-2", "NUT-8", None, 5)
    seed(mongo, db, foreign, "BIN", "BOLT-8", "A", 9, organization=SCOPE["other_organization"])
    bolt_quantities = lambda warehouse, location: request(
        port, warehouse["root"] + "/stock?sku=BOLT-8&revision=A&location_id=" + location, 200)[1]["total"]

    # 100 at A, 30 moved to B: 70 + 30 = 100, nothing else changes.
    move = transfer_body(a1, b1, 30, expected_revision=north["revision"],
                         destination_warehouse_id=south["id"],
                         destination_expected_revision=south["revision"])
    request(port, north["root"] + "/stock-transfers", 403, method="POST", body=move, subject="synthetic-reader")
    request(port, north["root"] + "/stock-transfers", 401, method="POST", body=move, subject=None)
    assert request(port, north["root"] + "/stock-transfers", 201, method="POST", body=move)[1] == {
        "movement_id": move["movement_id"]}
    assert bolt_quantities(north, a1) == quantities(70)
    assert bolt_quantities(south, b1) == quantities(30)
    assert physical(collect(port, "sku=BOLT-8&revision=A")) == 100
    _, first = request(port, north["root"] + "/stock-transfers/" + move["movement_id"], 200)
    assert first["reason"] is None
    assert first["reconciliation"]["destination"] == {
        "before": None, "after": {"stock_revision": 1, **quantities(30)},
    }

    # Replay is idempotent; the same id with another intent, stale revisions or other scopes are rejected.
    assert request(port, north["root"] + "/stock-transfers", 200, method="POST", body=move)[1] == {
        "movement_id": move["movement_id"]}
    for changed in (dict(move, quantity="31"), dict(move, destination_location_id=a2),
                    dict(move, destination_expected_revision=south["revision"] + 1)):
        request(port, north["root"] + "/stock-transfers", 409, method="POST", body=changed)
    fresh = dict(move, movement_id=str(uuid4()), quantity="1")
    request(port, north["root"] + "/stock-transfers", 409, method="POST",
            body=dict(fresh, expected_revision=north["revision"] + 1))
    request(port, north["root"] + "/stock-transfers", 409, method="POST",
            body=dict(fresh, destination_expected_revision=south["revision"] + 1))
    request(port, north["root"] + "/stock-transfers", 404, method="POST",
            body=dict(fresh, destination_warehouse_id=foreign["id"], destination_location_id=foreign["location"]["BIN"],
                      destination_expected_revision=foreign["revision"]))
    request(port, north["root"] + "/stock-transfers", 404, method="POST", **other,
            body=dict(fresh, destination_warehouse_id=south["id"]))
    request(port, north["root"] + "/stock-transfers", 404, method="POST",
            body=dict(fresh, destination_location_id=a2))
    request(port, north["root"] + "/stock-transfers", 404, method="POST",
            body=dict(fresh, destination_warehouse_id=str(uuid4())))
    for invalid in (dict(fresh, destination_expected_revision=None),
                    dict(fresh, destination_warehouse_id=None),
                    dict(fresh, destination_warehouse_id=north["id"]),
                    dict(fresh, quantity="0"), dict(fresh, quantity="1.5")):
        request(port, north["root"] + "/stock-transfers", 400, method="POST", body=invalid)
    request(port, north["root"] + "/stock-transfers", 409, method="POST",
            body=dict(fresh, quantity="71", movement_id=str(uuid4())))
    assert bolt_quantities(north, a1)["physical"] == "70"
    assert foreign_untouched(port, foreign, other)

    # Journals show both sides; a transfer between warehouses is corrected by a transfer back.
    issued = request(port, north["root"] + "/stock-movements", 200)[1]["rows"]
    assert [(row["kind"], row["warehouse_delta"], row["destination"]["warehouse_id"])
            for row in issued] == [("location-transfer", "-30", south["id"])]
    received = request(port, south["root"] + "/stock-movements", 200)[1]["rows"]
    assert [(row["kind"], row["warehouse_delta"], row["source"]["warehouse_id"], row["references"]["movement_id"])
            for row in received] == [("location-transfer-receipt", "30", north["id"], move["movement_id"])]
    request(port, north["root"] + "/stock-transfers/" + move["movement_id"] + "/reversals", 409, method="POST",
            body={"movement_id": str(uuid4()), "expected_revision": north["revision"], "reason": "Wrong site"})
    request(port, south["root"] + "/stock-transfers/" + move["movement_id"] + "/reversals", 404, method="POST",
            body={"movement_id": str(uuid4()), "expected_revision": south["revision"], "reason": "Wrong site"})

    # Reserved stock cannot move; free stock can.
    hold = {"reservation_id": str(uuid4()), "location_id": a1, "expected_revision": north["revision"],
            "sku": "BOLT-8", "revision": "A", "quantity": "60", "business_reference": "ORDER-1"}
    request(port, north["root"] + "/stock-reservations", 201, method="POST", body=hold)
    assert bolt_quantities(north, a1) == quantities(70, 60)
    request(port, north["root"] + "/stock-transfers", 409, method="POST",
            body=dict(move, movement_id=str(uuid4()), quantity="11"))
    request(port, north["root"] + "/stock-transfers", 201, method="POST",
            body=dict(move, movement_id=str(uuid4()), quantity="10"))
    assert bolt_quantities(north, a1) == quantities(60, 60)
    assert bolt_quantities(south, b1)["physical"] == "40"

    # Two transfers compete for the same free stock: exactly one wins.
    seed(mongo, db, north, "AISLE-2", "RACE-1", None, 100)
    gate = Barrier(2)

    def race(_):
        body = transfer_body(a2, b1, 60, sku="RACE-1", revision=None, expected_revision=north["revision"],
                             destination_warehouse_id=south["id"],
                             destination_expected_revision=south["revision"])
        gate.wait()
        return request(port, north["root"] + "/stock-transfers", (201, 409), method="POST", body=body)[0]

    with ThreadPoolExecutor(max_workers=2) as pool:
        assert sorted(pool.map(race, range(2))) == [201, 409]
    race_rows = collect(port, "sku=RACE-1")
    assert sorted((row["warehouse_code"], row["physical"]) for row in race_rows) == [("NORTH", "40"), ("SOUTH", "60")]

    # Opposite directions at once take both warehouse fences in one order and conserve stock.
    jobs = 12
    gate = Barrier(jobs)
    seed(mongo, db, south, "DOCK", "SWAP-1", None, 50)
    seed(mongo, db, north, "AISLE-1", "SWAP-1", None, 50)

    def swap(index):
        outbound = index % 2 == 0
        source, destination = (north, south) if outbound else (south, north)
        body = transfer_body(source["location"]["AISLE-1" if outbound else "DOCK"],
                             destination["location"]["DOCK" if outbound else "AISLE-1"], 3,
                             sku="SWAP-1", revision=None, expected_revision=source["revision"],
                             destination_warehouse_id=destination["id"],
                             destination_expected_revision=destination["revision"])
        gate.wait()
        return request(port, source["root"] + "/stock-transfers", 201, method="POST", body=body)[0]

    with ThreadPoolExecutor(max_workers=jobs) as pool:
        assert list(pool.map(swap, range(jobs))) == [201] * jobs
    swapped = collect(port, "sku=SWAP-1")
    assert physical(swapped) == 100 and {row["physical"] for row in swapped} == {"50"}
    for warehouse, location in ((north, "AISLE-1"), (south, "DOCK")):
        assert position(port, warehouse, location, sku="SWAP-1", revision=None)["count_snapshot"]["stock_revision"] == jobs
    mongo(db + f"""
        const rows = dbi.stock_movements.find({{"_id.kind": "location-transfer-receipt"}}).toArray();
        const issues = dbi.stock_movements.find({{"_id.kind": "location-transfer",
            "intent.destinationWarehouseRevision": {{$exists: true}}}}).toArray();
        if (rows.length !== issues.length || rows.length !== 15)
            throw Error("every cross-warehouse transfer needs one issue and one receipt row");
        const total = dbi.balances.aggregate([{{$match: {{"_id.item.catalogSku": "BOLT-8"}}}},
            {{$group: {{_id: null, n: {{$sum: "$onHand"}}}}}}]).toArray();
        if (total.length !== 1 || total[0].n !== 109) throw Error("stock was created or lost");
    """)
    # Same-warehouse transfers keep working next to the new ones and can empty a bin.
    local = transfer_body(a2, a1, 5, sku="NUT-8", revision=None, expected_revision=north["revision"])
    request(port, north["root"] + "/stock-transfers", 201, method="POST", body=local)
    request(port, north["root"] + "/stock-transfers", 200, method="POST", body=local)
    request(port, north["root"] + "/stock-transfers/" + local["movement_id"], 404)
    pool = {"tenantId": SCOPE["tenant"], "organizationId": SCOPE["organization"], "warehouseId": north["id"]}
    for sku, counts in (("POOL-1", "available:NumberInt(7), onHand:NumberInt(10)"),
                        ("LEGACY-1", "available:NumberInt(5)")):
        key = dict(pool, catalogSku=sku, productRevision=None, unit="EA")
        mongo(db + f"""dbi.balances.insertOne({{_id:{json.dumps(key)}, schemaVersion:NumberInt(1), {counts}}})""")
    return {"north": north, "south": south, "foreign": foreign}


def exercise_ages(port, other):
    ages = STOCK_PATH + "/ages"
    pieces = lambda value: {"value": value, "unit": "EA"}
    # The bolts went from one warehouse to the other: they neither came nor were they used.
    assert request(port, ages + "?sku=BOLT-8", 200, subject="synthetic-reader")[1] == {"total": 1, "rows": [{
        "sku": "BOLT-8", "on_hand": pieces("100"), "in_stock_since": None, "days_in_stock": None,
        "last_issue": None, "days_without_issue": None, "issued_last_year": pieces("0"),
        "recorded_since": None, "at_least": True}]}
    page = request(port, ages + "?sort=slowest&limit=1", 200)[1]
    assert len(page["rows"]) == 1 and page["total"] > 1
    assert request(port, ages + "?min_days=1", 200)[1] == {"rows": [], "total": 0}
    assert request(port, ages, 200, **other)[1]["total"] == 1
    for query in ("limit=0", "limit=101", "sort=newest", "min_days=-1", "tenant_id=x"):
        request(port, ages + "?" + query, 400)
    request(port, ages, 401, subject=None)
    request(port, ages, 403, subject="synthetic-planning-reader")


def foreign_untouched(port, foreign, other):
    rows = directory(port, "sku=BOLT-8", **other)["rows"]
    return [(row["warehouse_code"], row["physical"]) for row in rows] == [("FOREIGN", "9")]


def position(port, warehouse, location, sku="TRANSFER-575", revision="A"):
    query = f"sku={sku}&location_id={warehouse['location'][location]}"
    if revision is not None:
        query += "&revision=" + revision
    return request(port, warehouse["root"] + "/stock?" + query, 200)[1]


def paged_transfer(port, warehouse, movement_id):
    root = warehouse["root"] + "/stock-movements"
    rows = request(port, root, 200)[1]["rows"]
    collected, after = [], None
    for _ in range(len(rows) + 1):
        cursor = ("&after=" + after) if after else ""
        page = request(port, root + "?limit=2" + cursor, 200)[1]
        collected.extend(page["rows"])
        after = page["next_after"]
        if after is None:
            break
    assert after is None and collected == rows
    matches = [row for row in collected if row["references"].get("movement_id") == movement_id]
    assert len(matches) == 1
    return matches[0]


def exercise_reconciliation(port, mongo, db, state):
    north, south = state["north"], state["south"]
    source, destination = north["root"] + "/stock-transfers", south["root"] + "/stock-transfers"
    seed(mongo, db, north, "AISLE-1", "TRANSFER-575", "A", 20)
    seed(mongo, db, south, "DOCK", "TRANSFER-575", "A", 3)
    request(port, north["root"] + "/stock-reservations", 201, method="POST", body={
        "reservation_id": str(uuid4()), "location_id": north["location"]["AISLE-1"],
        "expected_revision": north["revision"], "sku": "TRANSFER-575", "revision": "A",
        "quantity": "5", "business_reference": "ORDER-575",
    })
    counts = []
    for warehouse, bin_code, observed in ((north, "AISLE-1", "19"), (south, "DOCK", "2")):
        count = observation(position(port, warehouse, bin_code), observed)
        path = warehouse["root"] + "/stock-counts"
        assert request(port, path, 201, method="POST", body=count)[1]["variance"] == "-1"
        counts.append(path + "/" + count["count_id"] + "/reconciliation")
    move = transfer_body(north["location"]["AISLE-1"], south["location"]["DOCK"], 7,
                         sku="TRANSFER-575", unit="EA", reason="Replenish assembly stock",
                         expected_revision=north["revision"], destination_warehouse_id=south["id"],
                         destination_expected_revision=south["revision"])
    for fields, status in (({"unit": "KG"}, 400), ({"reason": ""}, 400), ({"revision": "B"}, 409),
                           ({"quantity": "16"}, 409), ({"tenant_id": SCOPE["other_tenant"]}, 400)):
        request(port, source, status, method="POST", body=move | fields)
    request(port, source, 404, method="POST", body=move, tenant=SCOPE["other_tenant"])

    def submit():
        status, posted = request(port, source, (200, 201), method="POST", body=move)
        assert posted == {"movement_id": move["movement_id"]}
        return status

    assert sorted(compete(submit, submit)) == [200, 201]
    request(port, source, 409, method="POST", body=move | {"reason": "Changed reason"})
    request(port, source, 409, method="POST", body=move, subject="synthetic-editor")
    for count_path in counts:
        _, error = request(port, count_path, 409, method="PUT", body=adjustment_request(), subject="synthetic-editor")
        assert error["code"] == "stale_snapshot"

    for path in (source, destination):
        detail_path = path + "/" + move["movement_id"]
        request(port, detail_path, 401, subject=None)
        request(port, detail_path, 403, subject="synthetic-editor")
        request(port, detail_path, 404, organization=SCOPE["other_organization"])
        request(port, detail_path, 404, tenant=SCOPE["other_tenant"])
    detail = request(port, source + "/" + move["movement_id"], 200)[1]
    assert request(port, destination + "/" + move["movement_id"], 200)[1] == detail
    assert detail["reconciliation"] == {
        "source": {"before": {"stock_revision": 1, **quantities(20, 5)},
                   "after": {"stock_revision": 2, **quantities(13, 5)}},
        "destination": {"before": {"stock_revision": 0, **quantities(3)},
                        "after": {"stock_revision": 1, **quantities(10)}},
    }
    for warehouse, side, location, kind, delta in (
        (north, "source", "AISLE-1", "location-transfer", "-7"),
        (south, "destination", "DOCK", "location-transfer-receipt", "7"),
    ):
        assert detail[side] == {"warehouse_id": warehouse["id"], "location_id": warehouse["location"][location],
                                "warehouse_revision": warehouse["revision"]}
        observed = position(port, warehouse, location)
        assert detail["reconciliation"][side]["after"] == {
            "stock_revision": observed["count_snapshot"]["stock_revision"], **observed["total"],
        }
        row = paged_transfer(port, warehouse, detail["movement_id"])
        assert (row["kind"], row["warehouse_delta"]) == (kind, delta)
        assert row["recorded_at"] == detail["recorded_at"] and row["actor"] == detail["actor"] == identity.ACTOR
        assert row["references"]["reason"] == detail["reason"] == move["reason"]
    assert all(detail[field] == move[field] for field in ("sku", "revision", "unit", "quantity", "business_reference"))

    exercise_destination_failures(port, mongo, db, north, south, move)
    exercise_historical_transfer(port, mongo, db, north, south, move)
    request(port, south["root"], 200, method="PUT", body={
        "expected_revision": south["revision"], "name": "South Assembly", "active": True,
    })
    return move, detail


def exercise_destination_failures(port, mongo, db, north, south, move):
    west = make_warehouse(port, "WEST", ["BIN", "SPARE"])
    seed(mongo, db, west, "BIN", "TRANSFER-575", "A", 9)
    source, destination = north["root"] + "/stock-transfers", south["root"] + "/stock-transfers"
    request(port, west["root"] + "/stock-transfers", 409, method="POST", body=move | {
        "expected_revision": west["revision"], "source_location_id": west["location"]["BIN"],
    })
    assert position(port, west, "BIN")["total"] == quantities(9)
    request(port, destination, 409, method="POST", body=move | {
        "source_location_id": south["location"]["DOCK"], "expected_revision": south["revision"],
        "destination_location_id": north["location"]["AISLE-1"], "destination_expected_revision": north["revision"],
        "destination_warehouse_id": north["id"],
    })
    bin_id = west["location"]["SPARE"]
    closed = request(port, west["root"] + "/locations/" + bin_id, 200, method="PUT", body={
        "expected_revision": west["revision"], "name": "Closed bin", "active": False,
    })[1]
    request(port, source, 409, method="POST", body=move | {
        "movement_id": str(uuid4()), "destination_warehouse_id": west["id"], "destination_location_id": bin_id,
        "destination_expected_revision": closed["warehouse_revision"],
    })
    seed(mongo, db, north, "AISLE-1", "OVERFLOW-575", "A", 3)
    seed(mongo, db, south, "DOCK", "OVERFLOW-575", "A", 2147483647)
    overflow = move | {"movement_id": str(uuid4()), "sku": "OVERFLOW-575", "quantity": "1"}
    request(port, source, 409, method="POST", body=overflow)
    # The destination failed after the source update was attempted in the transaction.
    for warehouse, location, quantity in ((north, "AISLE-1", 3), (south, "DOCK", 2147483647)):
        unchanged = position(port, warehouse, location, sku="OVERFLOW-575")
        assert unchanged["total"] == quantities(quantity) and unchanged["count_snapshot"]["stock_revision"] == 0
    for path in (source, destination):
        request(port, path + "/" + overflow["movement_id"], 404)


def exercise_historical_transfer(port, mongo, db, north, south, move):
    historical = move | {"movement_id": str(uuid4()), "sku": "OLD-TRANSFER", "quantity": "1"}
    del historical["reason"], historical["unit"]
    scope = {"tenantId": SCOPE["tenant"], "organizationId": SCOPE["organization"]}
    rows = []
    for warehouse, location, kind in ((north, "AISLE-1", "location-transfer"),
                                       (south, "DOCK", "location-transfer-receipt")):
        key = dict(scope, warehouseId=warehouse["id"])
        rows.append((dict(key, kind=kind, movementId=historical["movement_id"]),
                     dict(key, locationId=warehouse["location"][location],
                          item=dict(catalogSku=historical["sku"], productRevision="A", unit="EA"))))
    mongo(db + f"""
        const rows = {json.dumps(rows)};
        const intent = {{source: rows[0][1], destination: rows[1][1], quantity: NumberInt(1),
                         businessReference: "REBALANCE", warehouseRevision: NumberInt({north["revision"]}),
                         destinationWarehouseRevision: NumberInt({south["revision"]}), actor: "{identity.ACTOR}"}};
        dbi.stock_movements.insertMany(rows.map(([id]) => ({{_id: id, intent, schemaVersion: NumberInt(1),
                                                            createdAt: ISODate("2026-12-01T10:00:00Z")}})));
    """)
    request(port, north["root"] + "/stock-transfers", 200, method="POST", body=historical)
    for warehouse in (north, south):
        detail = request(port, warehouse["root"] + "/stock-transfers/" + historical["movement_id"], 200)[1]
        assert detail["reconciliation"] is None and detail["reason"] is None and detail["quantity"] == "1"


def exercise_directory(port, state, other):
    north, south = state["north"], state["south"]
    a1, a2 = north["location"]["AISLE-1"], north["location"]["AISLE-2"]
    request(port, STOCK_PATH, 401, subject=None)
    request(port, STOCK_PATH, 403, subject="synthetic-planning-reader")
    everything = collect(port, "include_empty=true")
    keys = [(r["sku"], r["revision"] or "", r["warehouse_id"], r["location_id"] or "") for r in everything]
    assert len(keys) == len(set(keys)) and keys == sorted(keys)
    assert "FOREIGN" not in {row["warehouse_code"] for row in everything}
    assert directory(port, "", **other)["rows"][0]["warehouse_code"] == "FOREIGN"
    assert directory(port, "", tenant=SCOPE["other_tenant"]) == {"rows": [], "next_after": None}

    bolt = [row for row in everything if row["sku"] == "BOLT-8"]
    assert {(row["warehouse_code"], row["location_code"], row["physical"], row["reserved"], row["available"])
            for row in bolt} == {("NORTH", "AISLE-1", "60", "60", "0"), ("SOUTH", "DOCK", "40", "0", "40")}
    row = next(row for row in bolt if row["warehouse_code"] == "NORTH")
    assert row["warehouse_id"] == north["id"] and row["location_id"] == a1 and row["unit"] == "EA"
    assert row["location_path"] == ["AISLE-1"] and row["warehouse_name"] == "North" and row["location_name"] == "Aisle-1"

    # Combined filters.
    assert collect(port, f"warehouse_id={south['id']}&sku_prefix=BOLT") == [
        r for r in everything if r["warehouse_code"] == "SOUTH" and r["sku"] == "BOLT-8"]
    assert [r["sku"] for r in collect(port, f"location_id={a2}")] == sorted(
        r["sku"] for r in everything if r["location_id"] == a2 and int(r["physical"]) > 0)
    assert {r["sku"] for r in collect(port, "sku_prefix=SWAP")} == {"SWAP-1"}
    assert [r["revision"] for r in collect(port, "sku=BOLT-8&revision=A")] == ["A", "A"]
    assert collect(port, "sku=BOLT-8&revision=B") == []
    pool = collect(port, "placement=pool")
    assert [(r["sku"], r["location_id"], r["physical"], r["reserved"], r["available"]) for r in pool] == [
        ("LEGACY-1", None, None, None, "5"), ("POOL-1", None, "10", "3", "7")]
    assert all(r["location_code"] is None and r["location_path"] is None for r in pool)
    assert all(r["location_id"] for r in collect(port, "placement=located"))
    # The article indexes cover pool rows as well as bins.
    assert [r["sku"] for r in collect(port, "sku=POOL-1")] == ["POOL-1"]
    assert [r["sku"] for r in collect(port, "sku_prefix=LEG")] == ["LEGACY-1"]
    # Sorting is total and pages never repeat or skip a row.
    for order in ("asc", "desc"):
        for sort in ("article", "physical", "available"):
            rows = collect(port, f"sort={sort}&order={order}")
            assert rows == directory(port, f"sort={sort}&order={order}&limit=50")["rows"]
            if sort != "article":
                values = [-1 if r[sort] is None else int(r[sort]) for r in rows]
                assert values == sorted(values, reverse=order == "desc")
    assert collect(port, "sort=physical&order=desc")[0]["physical"] == "60"

    # Emptied bins stay hidden by default but remain visible on request.
    emptied = [r for r in everything if r["physical"] == "0"]
    assert [(r["sku"], r["location_code"]) for r in emptied] == [("NUT-8", "AISLE-2")]
    assert not [r for r in collect(port, "") if r["physical"] == "0"]

    for bad in ("sku=A&sku_prefix=B", "revision=A", "sku=bad", "sku_prefix=bad", "limit=0", "limit=51",
                "after=zz", "location_id=" + a1 + "&placement=pool", "warehouse_id=nope", "unknown=1",
                "sort=name", "order=up"):
        directory(port, bad, 400)
    page = directory(port, "limit=1")
    directory(port, "sort=physical&after=" + page["next_after"], 400)
    directory(port, "order=desc&after=" + page["next_after"], 400)
    assistant_stock_tool(port, everything)


def tool(port, method, path, status, body=None, subject="synthetic-writer"):
    headers = {"X-Nabs-Tenant": SCOPE["tenant"], "X-Nabs-Organization": SCOPE["organization"],
               "Authorization": "Bearer " + identity.token(subject=subject)}
    if body is not None:
        headers["Content-Type"] = "application/json"
    conn = HTTPConnection("127.0.0.1", port, timeout=15)
    try:
        conn.request(method, path, json.dumps(body) if body is not None else None, headers)
        reply = conn.getresponse()
        data = reply.read()
        assert reply.status == status, (method, path, reply.status, data)
        return json.loads(data) if data else None
    finally:
        conn.close()


def assistant_stock_tool(port, everything):
    """The assistant's stock tool sums every warehouse and location per article."""
    assert tool(port, "GET", "/v1/assistant/tools", 200)["tools"][0]["name"] == "article_stock"
    assert tool(port, "GET", "/v1/assistant/tools", 200, subject="synthetic-planning-reader") == {"tools": []}
    skus = ["BOLT-8", "NUT-8", "MISSING-1"]
    tool(port, "POST", "/v1/assistant/tools/article_stock", 403, {"skus": skus}, subject="synthetic-planning-reader")

    def each(value):
        return {"value": str(value), "unit": "EA"}

    expected = [{"sku": sku,
                 "on_hand": each(sum(int(r["physical"] or 0) for r in everything if r["sku"] == sku)),
                 "available": each(sum(int(r["available"]) for r in everything if r["sku"] == sku))}
                for sku in skus]
    table = tool(port, "POST", "/v1/assistant/tools/article_stock", 200, {"skus": ["bolt-8", "NUT-8", "MISSING-1"]})
    assert table["rows"] == expected and table["total"] == 3, table
    assert expected[0] == {"sku": "BOLT-8", "on_hand": each(100), "available": each(40)}
    stocked = tool(port, "POST", "/v1/assistant/tools/article_stock", 200, {"skus": skus, "in_stock": True})
    assert stocked["rows"] == [row for row in expected
                               if row["on_hand"]["value"] != "0" or row["available"]["value"] != "0"], stocked
    assert stocked["query"] == {"tool": "article_stock", "arguments": {"skus": skus, "in_stock": True}}
    # Without articles: everything in stock, a few of them, and how many there are.
    rest = tool(port, "POST", "/v1/assistant/tools/article_stock", 200, {"limit": 1})
    assert rest["rows"] == expected[:1] and rest["total"] > 1, rest


def verify_restart(port, state):
    north, south = state["north"], state["south"]
    rows = collect(port, "sku=BOLT-8&revision=A")
    assert {(r["warehouse_code"], r["physical"]) for r in rows} == {("NORTH", "60"), ("SOUTH", "40")}
    journal = request(port, north["root"] + "/stock-movements", 200)[1]["rows"]
    first = next(row for row in journal if row["item"]["sku"] == "BOLT-8" and row["quantity"] == "30")
    body = transfer_body(north["location"]["AISLE-1"], south["location"]["DOCK"], 30,
                         expected_revision=north["revision"], destination_warehouse_id=south["id"],
                         destination_expected_revision=south["revision"])
    body["movement_id"] = first["references"]["movement_id"]
    request(port, north["root"] + "/stock-transfers", 200, method="POST", body=body)
    assert collect(port, "sku=BOLT-8&revision=A") == rows
