"""Use the Inventory HTTP API, signed identities and the real replica-set ledger."""

from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPConnection
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from threading import Barrier
from uuid import uuid4

import identity_fixture as identity
from inventory_stock_threshold import inventory_http

BASE = "/warehouses"
READ = "inventory.warehouse.read"
WRITE = "inventory.warehouse.write"
STOCK = "inventory.warehouse-stock.read"
PLACE = "inventory.warehouse-stock.place"
TRANSFER = "inventory.warehouse-stock.transfer"
REVERSE = "inventory.warehouse-stock.reverse"
JOURNAL = "inventory.warehouse-stock.journal.read"
RESERVE = "inventory.warehouse-stock.reserve"
READ_RESERVATION = "inventory.warehouse-stock.reservation.read"
SETTLE = "inventory.warehouse-stock.settle"


def request(port, path, status, *, method="GET", body=None, subject="synthetic-writer",
            tenant=identity.TENANT, organization=identity.ORGANIZATION, version=1):
    headers = {"X-Nabs-Tenant": tenant, "X-Nabs-Organization": organization}
    if subject:
        headers["Authorization"] = "Bearer " + identity.token(subject=subject)
    if body is not None:
        headers["Content-Type"] = "application/json"
    conn = HTTPConnection("127.0.0.1", port, timeout=15)
    try:
        conn.request(method, f"/v{version}/inventory" + path, json.dumps(body) if body is not None else None, headers)
        reply = conn.getresponse()
        data = reply.read()
        assert reply.status in (status if isinstance(status, tuple) else (status,)), (
            method, path, reply.status, status, data,
        )
        assert reply.getheader("Cache-Control") == "no-store"
        is_json = reply.getheader("Content-Type", "").startswith("application/json")
        return reply.status, json.loads(data) if is_json else None
    finally:
        conn.close()


def prove_warehouse_layout(inventory, env, mongo, db):
    # Pre-feature warehouse balances. One has a physical count and holds,
    # the other only availability. No setup allocates stock to any location.
    warehouse = str(uuid4())
    base = dict(tenantId=identity.TENANT, organizationId=identity.ORGANIZATION,
                warehouseId=warehouse)
    key = dict(base, catalogSku="BOOK-1", productRevision="A", unit="EA")
    unknown = dict(base, catalogSku="BOOK-2", productRevision=None, unit="EA")
    receipt, plan, posting, dispatch = (str(uuid4()) for _ in range(4))
    mongo(db + f"""
        dbi.balances.insertMany([
            {{_id:{json.dumps(key)}, available:NumberInt(6), onHand:NumberInt(10),
              expected:NumberInt(2), schemaVersion:NumberInt(1)}},
            {{_id:{json.dumps(unknown)}, available:NumberInt(5), schemaVersion:NumberInt(1)}}
        ]);
        // Historical ledger shapes written before journal provisioning.
        const stock = {json.dumps(key)};
        const opening = {{schemaVersion:NumberInt(1), createdAt:new Date("2026-01-01T00:00:00Z"),
                          actor:"inventory.preview-seed"}};
        const posted = {{...opening, createdAt:new Date("2026-01-02T00:00:00Z"), actor:"{identity.ACTOR}"}};
        dbi.stock_movements.insertMany([
            {{...opening, _id:{{stock, kind:"preview-opening"}}, quantity:NumberInt(10)}},
            {{...posted, _id:{{stock, kind:"purchase-receipt", receiptId:"{receipt}"}},
              planId:"{plan}", quantity:NumberInt(3)}},
            {{...posted, _id:{{stock, kind:"production-posting", planId:"{plan}", sku:"KIT-1", revision:"A"}},
              postingId:"{posting}", quantity:NumberInt(-2)}},
            {{...posted, _id:{{stock, kind:"dispatch-posting", dispatchId:"{dispatch}"}},
              postingId:"{posting}", quantity:NumberInt(-1)}}
        ]);
    """)
    with TemporaryDirectory() as directory:
        identity.DIRECTORY = Path(directory) / "identity"
        identity.KEY = identity.DIRECTORY / "issuer-test.key"
        identity.AUDIENCE = "nabs-inventory-warehouses-test"
        identity.initialize()
        policy_path = identity.DIRECTORY / "identity-policy.json"
        policy = json.loads(policy_path.read_text())
        grants = [(identity.TENANT, identity.ORGANIZATION),
                  (identity.TENANT, identity.OTHER_ORGANIZATION),
                  (identity.OTHER_TENANT, identity.ORGANIZATION)]
        for subject, permissions in [
            ("synthetic-writer", [READ, WRITE, STOCK, PLACE, TRANSFER, REVERSE, JOURNAL,
                                  RESERVE, READ_RESERVATION, SETTLE, "inventory.stock-threshold.read"]),
            ("synthetic-reader", [READ, STOCK, JOURNAL, READ_RESERVATION]),
            ("synthetic-planning-reader", [READ, WRITE]),
        ]:
            policy["principals"][subject]["grants"] = [
                {"tenant_id": tenant, "organization_id": org, "permissions": permissions}
                for tenant, org in grants
            ]
        policy["principals"]["synthetic-other-picker"] = {
            "actor_id": str(uuid4()),
            "grants": [{"tenant_id": identity.TENANT, "organization_id": identity.ORGANIZATION,
                        "permissions": [PLACE, TRANSFER, REVERSE, RESERVE, SETTLE]}],
        }
        policy_path.write_text(json.dumps(policy))
        env = env | {
            "NABS_IDENTITY_POLICY": str(policy_path),
            "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
            "INVENTORY_TENANT_ID": identity.TENANT,
            "INVENTORY_ORGANIZATION_ID": identity.ORGANIZATION,
            "INVENTORY_WAREHOUSE_ID": warehouse,
        }
        with inventory_http(inventory, env) as port:
            request(port, BASE, 503, method="POST", body={"code": "EARLY", "name": "Too early"})
        for _ in range(2):
            subprocess.run([inventory, "provision-warehouse"], env=env, check=True, timeout=35)
        with inventory_http(inventory, env) as port:
            root, location, revision, foreign_locations = exercise_layout(port, warehouse, inventory, env)
            movement = exercise_stock(port, root, location, revision)
            transfer, reversal_path, reversal = exercise_transfers(
                port, root, location, revision, movement, foreign_locations,
            )
            holds = reserve_competing_stock(port, root, movement, transfer, foreign_locations)

        with inventory_http(inventory, env) as port:
            assert request(port, root, 200)[1]["revision"] == revision
            consumed = settle_after_restart(port, root, location, holds)
            request(port, root + "/stock-transfers", 200, method="POST", body=transfer)
            request(port, reversal_path, 200, method="POST", body=reversal)
            exercise_journal(port, root, receipt, plan, posting, dispatch)
            assert request(port, root + "/stock-placements", 200, method="POST", body=movement)[1] == {
                "movement_id": movement["movement_id"]
            }
            returned = dict(movement, movement_id=str(uuid4()), direction="return_to_pool", quantity="4")
            request(port, root + "/stock-placements", 201, method="POST", body=returned)
            edit = {"name": "Bin", "expected_revision": revision, "active": False,
                    "parent_id": request(port, root + "/locations/" + location, 200)[1]["parent_id"]}
            request(port, root + "/locations/" + location, 200, method="PUT", body=edit)
            request(port, root + "/stock-placements", 200, method="POST", body=movement)
            request(port, root + "/stock-transfers", 200, method="POST", body=transfer)
            request(port, reversal_path, 200, method="POST", body=reversal)
            request(port, root + "/stock-transfers", 409, method="POST",
                    body=dict(transfer, movement_id=str(uuid4()), expected_revision=revision + 1))
            request(port, root + "/stock-placements", 409, method="POST",
                    body=dict(movement, movement_id=str(uuid4()), expected_revision=revision + 1))
            request(port, root + "/stock-reservations", 409, method="POST",
                    body=dict(holds[0][0], reservation_id=str(uuid4()), expected_revision=revision + 1))
            zero = request(port, root + "/stock?sku=BOOK-1&revision=A&location_id=" + location, 200)[1]
            assert zero["total"] == {"physical": "0", "reserved": "0", "available": "0"}
            prove_transfer_rollback(port, mongo, db, base)
    mongo(db + f"""
        const balance = dbi.balances.findOne({{_id:{json.dumps(key)}}});
        if (balance.available !== 4 || balance.onHand !== 8 || balance.expected !== 2)
            throw Error("located consumption or putaway/return corrupted the pool");
        const events = dbi.stock_movements.find({{"_id.warehouseId":"{warehouse}",
            "_id.kind":"location-placement"}}).toArray();
        if (events.length !== 3 || events.some(e => e.intent.actor !== "{identity.ACTOR}"))
            throw Error("wrong immutable movement count or actor");
        const movement = events.find(e => e._id.movementId === "{movement['movement_id']}");
        if (movement.intent.source.locationId || movement.intent.destination.locationId !== "{location}"
            || movement.intent.quantity !== 2) throw Error("placement lost the authoritative destination");
        const original = dbi.stock_movements.findOne({{"_id.warehouseId":"{warehouse}",
            "_id.movementId":"{transfer['movement_id']}"}});
        if (original.intent.source.locationId !== "{location}" || original.intent.reverses)
            throw Error("original transfer changed during correction");
        const commitments = dbi.stock_movements.find({{"_id.warehouse.warehouseId":"{warehouse}",
            "_id.kind": {{$in:["located-allocation", "located-allocation-settlement"]}}}}).toArray();
        if (commitments.length !== 8 || commitments.some(e => e.actor !== "{identity.ACTOR}"))
            throw Error("wrong immutable commitment count or actor");
        const settlement = commitments.find(e => e._id.kind === "located-allocation-settlement"
            && e._id.reservationId === "{consumed}");
        if (settlement.physicalDelta !== -2 || settlement.stock.locationId !== "{location}")
            throw Error("consumption lost its physical quantity or location");
    """)
    print("Scoped warehouse layout, placements, transfers, reservations, settlements and restart passed")


def exercise_layout(port, warehouse, inventory, env):
    root = BASE + "/" + warehouse
    locations = root + "/locations"
    stock = root + "/stock?sku=BOOK-1&revision=A"
    other = {"organization": identity.OTHER_ORGANIZATION}
    request(port, BASE, 401, subject=None)
    # A company has its first warehouse without creating it; reading it stores nothing.
    [first] = request(port, BASE, 200, **other)[1]["rows"]
    assert (first["code"], first["active"], first["revision"]) == ("LAGER", True, 1), first
    [place] = request(port, f"{BASE}/{first['id']}/locations", 200, **other)[1]["rows"]
    assert place["code"] == "GENERAL", place
    request(port, stock, 404, **other)
    request(port, stock, 404, tenant=identity.OTHER_TENANT)
    request(port, stock, 403, subject="synthetic-planning-reader")
    before = request(port, stock, 200)[1]
    assert before["buckets"] == [{"location_id": None, "physical": "10", "reserved": "4", "available": "6"}]
    adoption = {"code": "MAIN", "name": "Main", "adopt_warehouse_id": warehouse}
    request(port, BASE, 403, method="POST", body=adoption, subject="synthetic-reader")
    request(port, BASE, 404, method="POST", body=adoption, **other)
    _, adopted = request(port, BASE, 201, method="POST", body=adoption)
    assert adopted["id"] == warehouse and adopted["linked_existing"]
    assert request(port, stock, 200)[1] == before
    request(port, BASE, 409, method="POST", body=adoption)
    request(port, root, 404, **other)
    _, other_layout = request(port, BASE, 201, method="POST", body={"code": "MAIN", "name": "Other"}, **other)
    other_root = BASE + "/" + other_layout["id"]
    other_location = request(port, other_root + "/locations", 200, **other)[1]["rows"][0]["id"]
    _, empty = request(port, BASE, 201, method="POST", body={"code": "MAIN-2", "name": "Empty"})
    assert empty["id"] != warehouse and not empty["linked_existing"]
    page = request(port, BASE + "?prefix=MAIN&limit=1", 200)[1]
    assert [row["code"] for row in page["rows"]] == ["MAIN"] and page["next_after"] == "MAIN"
    page = request(port, BASE + "?prefix=MAIN&limit=1&after=MAIN", 200)[1]
    assert [row["code"] for row in page["rows"]] == ["MAIN-2"] and page["next_after"] is None

    general = request(port, locations, 200)[1]["rows"][0]
    assert general["code"] == "GENERAL" and general["active"]
    request(port, locations + "/" + other_location, 404)
    rack = {"expected_revision": 1, "code": "RACK", "name": "Rack", "parent_id": general["id"]}
    request(port, locations, 400, method="POST", body=dict(rack, parent_id=other_location))
    rack = request(port, locations, 201, method="POST", body=rack)[1]
    assert rack["warehouse_revision"] == 2
    bin_ = request(port, locations, 201, method="POST", body={
        "expected_revision": 2, "code": "BIN", "name": "Bin", "parent_id": rack["id"]
    })[1]
    location = bin_["id"]
    assert request(port, locations + "?prefix=B", 200)[1]["rows"] == [
        {name: value for name, value in bin_.items() if name != "warehouse_revision"}
    ]
    edit = {"expected_revision": 3, "name": "Rack", "active": True, "parent_id": location}
    request(port, locations + "/" + rack["id"], 400, method="PUT", body=edit)
    request(port, locations + "/" + rack["id"], 409, method="PUT",
            body=dict(edit, active=False, parent_id=general["id"]))
    request(port, root, 409, method="PUT", body={"expected_revision": 3, "name": "Main", "active": False})

    def rename(name):
        return request(port, root, (200, 409), method="PUT",
                       body={"expected_revision": 3, "name": name, "active": True})[0]

    with ThreadPoolExecutor(max_workers=2) as pool:
        assert sorted(pool.map(rename, ["Central", "Main warehouse"])) == [200, 409]
    assert request(port, root, 200)[1]["revision"] == 4
    empty_root = BASE + "/" + empty["id"]
    default_id = request(port, empty_root + "/locations", 200)[1]["rows"][0]["id"]
    request(port, empty_root + "/locations/" + default_id, 200, method="PUT",
            body={"expected_revision": 1, "name": "General", "active": False})
    disabled = request(port, empty_root, 200, method="PUT",
                       body={"expected_revision": 2, "name": "Empty", "active": False})[1]
    assert not disabled["active"]
    request(port, empty_root + "/locations", 409, method="POST",
            body={"expected_revision": 3, "code": "NEW", "name": "New"})
    command = {"contract": "confirmed-stock-line.v1", "orderId": str(uuid4()),
               "lineId": str(uuid4()), "warehouseId": empty["id"], "articleId": str(uuid4()),
               "unit": "EA", "quantity": 1}
    denied = subprocess.run([inventory], env=env, input=json.dumps(command), text=True, capture_output=True, timeout=15)
    assert denied.returncode != 0 and not denied.stdout
    request(port, empty_root, 200, method="PUT", body={"expected_revision": 3, "name": "Empty", "active": True})
    allowed = subprocess.run([inventory], env=env, input=json.dumps(command), text=True,
                             capture_output=True, check=True, timeout=15)
    assert json.loads(allowed.stdout) == {"reserved": 0, "outstanding": 1}
    return root, location, 4, (other_location, default_id)


def exercise_stock(port, root, location, revision):
    query = root + "/stock?sku=BOOK-1&revision=A"
    placements = root + "/stock-placements"
    assert request(port, query + "&location_id=" + location, 200)[1]["total"] is None
    legacy = request(port, root + "/stock?sku=BOOK-2", 200)[1]
    assert legacy["total"] == {"physical": None, "reserved": None, "available": "5"}
    assert request(port, root + "/stock?sku=BOOK-1", 200)[1]["total"] is None
    command = {"movement_id": str(uuid4()), "location_id": location, "expected_revision": revision,
               "sku": "BOOK-1", "revision": "A", "direction": "put_away", "quantity": "4"}
    request(port, placements, 403, method="POST", body=command, subject="synthetic-reader")
    request(port, placements, 404, method="POST", body=command, organization=identity.OTHER_ORGANIZATION)
    request(port, placements, 409, method="POST", body=dict(command, expected_revision=revision - 1))
    request(port, placements, 409, method="POST", body=dict(command, sku="BOOK-2", revision=None))
    request(port, placements, 400, method="POST", body=dict(command, quantity="-4"))

    def post(body):
        return request(port, placements, (201, 409), method="POST", body=body)[0]

    with ThreadPoolExecutor(max_workers=2) as pool:
        assert sorted(pool.map(post, [command, dict(command, movement_id=str(uuid4()))])) == [201, 409]
    second = dict(command, movement_id=str(uuid4()), quantity="2")
    with ThreadPoolExecutor(max_workers=2) as pool:
        assert sorted(pool.map(lambda _: request(port, placements, (200, 201), method="POST", body=second)[0],
                               range(2))) == [200, 201]
    request(port, placements, 409, method="POST", body=second, subject="synthetic-other-picker")
    request(port, placements, 409, method="POST", body=dict(second, quantity="1"))
    request(port, placements, 409, method="POST", body=dict(second, movement_id=str(uuid4()), quantity="1"))
    # The pool update must roll back if the location cannot supply the return.
    request(port, placements, 409, method="POST", body=dict(
        second, movement_id=str(uuid4()), direction="return_to_pool", quantity="7",
    ))
    after = request(port, query, 200)[1]
    example = json.loads(Path("contracts/examples/inventory/warehouse-stock-v1.json").read_text())
    example["warehouse_id"] = root.rsplit("/", 1)[1]
    example["buckets"][1]["location_id"] = location
    assert after == example
    actual = request(port, query + "&location_id=" + location, 200, subject="synthetic-reader")[1]
    assert actual["buckets"] == after["buckets"][1:] and actual["total"]["physical"] == "6"
    threshold = request(port, root + "/stock-threshold?unit=EA&threshold=10", 200)[1]
    assert next(row for row in threshold["rows"] if row["sku"] == "BOOK-1")["available"] == "0"
    request(port, root + "/locations/" + location, 409, method="PUT",
            body={"expected_revision": revision, "name": "Bin", "active": False})
    return second


def exercise_transfers(port, root, location, revision, placement, foreign_locations):
    transfers = root + "/stock-transfers"
    query = root + "/stock?sku=BOOK-1&revision=A"
    before = request(port, query, 200)[1]
    general = request(port, root + "/locations?prefix=GENERAL", 200)[1]["rows"][0]["id"]
    command = {"movement_id": str(uuid4()), "source_location_id": location,
               "destination_location_id": general, "expected_revision": revision,
               "sku": "BOOK-1", "revision": "A", "quantity": "4", "business_reference": "MOVE-14"}

    def post(body, status, **scope):
        return request(port, transfers, status, method="POST", body=body, **scope)

    post(command, 403, subject="synthetic-reader")
    post(command, 404, organization=identity.OTHER_ORGANIZATION)
    post(command, 404, tenant=identity.OTHER_TENANT)
    for foreign_location in foreign_locations:
        post(dict(command, destination_location_id=foreign_location), 404)
    post(dict(command, destination_location_id=location), 400)
    post(dict(command, movement_id=placement["movement_id"]), 409)
    post(dict(command, expected_revision=revision - 1), 409)
    with ThreadPoolExecutor(max_workers=2) as pool:
        choices = [command, dict(command, movement_id=str(uuid4()))]
        results = list(pool.map(lambda move: post(move, (201, 409))[0], choices))
    assert sorted(results) == [201, 409]
    original = choices[results.index(201)]
    post(original, 200)
    post(original, 409, subject="synthetic-other-picker")
    post(dict(original, business_reference="CHANGED"), 409)
    after = request(port, query, 200)[1]
    assert after["total"] == before["total"] and after["buckets"][0] == before["buckets"][0]
    assert {row["location_id"]: row["available"] for row in after["buckets"]} == {
        None: "0", location: "2", general: "4",
    }

    reverse_path = transfers + "/" + original["movement_id"] + "/reversals"
    reverse = {"movement_id": str(uuid4()), "expected_revision": revision, "reason": "Wrong bin"}
    request(port, reverse_path, 403, method="POST", body=reverse, subject="synthetic-reader")
    request(port, reverse_path, 404, method="POST", body=reverse, organization=identity.OTHER_ORGANIZATION)
    request(port, reverse_path, 404, method="POST", body=reverse, tenant=identity.OTHER_TENANT)
    request(port, reverse_path, 409, method="POST", body=dict(reverse, movement_id=original["movement_id"]))
    moved_again = dict(command, movement_id=str(uuid4()), source_location_id=general,
                       destination_location_id=location, quantity="1", business_reference="MOVE-15")
    post(moved_again, 201)
    request(port, reverse_path, 409, method="POST", body=reverse)
    second_path = transfers + "/" + moved_again["movement_id"] + "/reversals"
    request(port, second_path, 201, method="POST", body=dict(reverse, movement_id=str(uuid4())))
    with ThreadPoolExecutor(max_workers=2) as pool:
        reversals = [reverse, dict(reverse, movement_id=str(uuid4()))]
        results = list(pool.map(lambda move: request(port, reverse_path, (201, 409),
                                                     method="POST", body=move)[0], reversals))
    assert sorted(results) == [201, 409]
    reverse = reversals[results.index(201)]
    request(port, reverse_path, 200, method="POST", body=reverse)
    request(port, reverse_path, 409, method="POST", body=dict(reverse, reason="Changed"))
    request(port, transfers + "/" + str(uuid4()) + "/reversals", 409, method="POST", body=reverse)
    request(port, transfers + "/" + reverse["movement_id"] + "/reversals", 404,
            method="POST", body=dict(reverse, movement_id=str(uuid4())))
    after = request(port, query, 200)[1]
    assert after["total"] == before["total"]
    assert {row["location_id"]: row["available"] for row in after["buckets"]} == {
        None: "0", location: "6", general: "0",
    }
    return original, reverse_path, reverse


def reserve_competing_stock(port, root, placement, transfer, foreign_locations):
    collection = root + "/stock-reservations"
    location = placement["location_id"]
    revision = placement["expected_revision"]
    command = {"reservation_id": str(uuid4()), "location_id": location, "expected_revision": revision,
               "sku": "BOOK-1", "revision": "A", "quantity": "7", "business_reference": "PICK-10"}

    def reserve(body, status, **scope):
        return request(port, collection, status, method="POST", body=body, **scope)[1]

    reserve(command, 403, subject="synthetic-reader")
    reserve(command, 404, organization=identity.OTHER_ORGANIZATION)
    reserve(command, 404, tenant=identity.OTHER_TENANT)
    reserve(dict(command, quantity="01"), 400)
    reserve(dict(command, expected_revision=revision - 1), 409)
    for foreign_location in foreign_locations:
        reserve(dict(command, location_id=foreign_location), 404)

    commands = [command, dict(command, reservation_id=str(uuid4()), business_reference="PICK-11")]
    start = Barrier(2, timeout=10)

    def competing_hold(body):
        start.wait()
        return reserve(body, 201)

    with ThreadPoolExecutor(max_workers=2) as pool:
        allocations = list(pool.map(competing_hold, commands))
    assert sorted((row["allocated"], row["shortage"]) for row in allocations) == [("0", "7"), ("6", "1")]
    for body, allocation in zip(commands, allocations, strict=True):
        assert allocation["requested"] == "7" and allocation["unit"] == "EA"
        assert allocation["actor"] == identity.ACTOR and allocation["recorded_at"].endswith("Z")
        assert allocation["reservation_id"] == body["reservation_id"]
        assert allocation["location_id"] == location and allocation["business_reference"] == body["business_reference"]
        assert reserve(body, 200) == allocation
        reserve(dict(body, quantity="6"), 409)
        reserve(body, 409, subject="synthetic-other-picker")

    assert book_stock(port, root)["total"] == {"physical": "10", "reserved": "10", "available": "0"}
    assert book_stock(port, root, location)["total"] == {"physical": "6", "reserved": "6", "available": "0"}
    request(port, root + "/stock-transfers", 409, method="POST",
            body=dict(transfer, movement_id=str(uuid4()), quantity="1"))
    request(port, root + "/stock-placements", 409, method="POST",
            body=dict(placement, movement_id=str(uuid4()), direction="return_to_pool", quantity="1"))
    request(port, root + "/locations/" + location, 409, method="PUT",
            body={"expected_revision": revision, "name": "Bin", "active": False})
    return list(zip(commands, allocations, strict=True))


def book_stock(port, root, location=None):
    path = root + "/stock?sku=BOOK-1&revision=A"
    if location:
        path += "&location_id=" + location
    return request(port, path, 200)[1]


def settle_after_restart(port, root, location, holds):
    collection = root + "/stock-reservations"
    release = {"action": "release", "reason": "Pick cancelled"}
    consume = {"action": "consume", "reason": "Materials used"}

    def settle(path, body, status, **scope):
        return request(port, path + "/settlement", status, method="PUT", body=body, **scope)

    assert book_stock(port, root, location)["total"] == {"physical": "6", "reserved": "6", "available": "0"}
    for body, allocation in holds:
        path = collection + "/" + body["reservation_id"]
        assert request(port, collection, 200, method="POST", body=body)[1] == allocation
        assert request(port, path, 200, subject="synthetic-reader")[1] == {
            "allocation": allocation, "settlement": None,
        }
        request(port, path, 403, subject="synthetic-other-picker")
        settle(path, release, 403, subject="synthetic-reader")
        for scope in ({"tenant": identity.OTHER_TENANT}, {"organization": identity.OTHER_ORGANIZATION}):
            request(port, path, 404, **scope)
            settle(path, release, 404, **scope)
        if allocation["allocated"] == "0":
            settle(path, consume, 409)
        with ThreadPoolExecutor(max_workers=2) as pool:
            results = list(pool.map(lambda _: settle(path, release, (200, 201)), range(2)))
        assert sorted(status for status, _ in results) == [200, 201]
        saved = results[0][1]
        assert results[1][1] == saved
        assert saved["actor"] == identity.ACTOR and saved["reason"] == release["reason"]
        assert saved["quantity"] == allocation["allocated"] and saved["physical_delta"] == "0"
        assert request(port, path, 200)[1] == {"allocation": allocation, "settlement": saved}
        assert request(port, collection, 200, method="POST", body=body)[1] == allocation
        settle(path, release, 409, subject="synthetic-other-picker")
        settle(path, consume, 409)

    assert book_stock(port, root, location)["total"] == {"physical": "6", "reserved": "0", "available": "6"}
    command = dict(holds[0][0], reservation_id=str(uuid4()), quantity="2", business_reference="PICK-12")
    allocation = request(port, collection, 201, method="POST", body=command)[1]
    assert (allocation["allocated"], allocation["shortage"]) == ("2", "0")
    path = collection + "/" + command["reservation_id"]
    other = dict(command, reservation_id=str(uuid4()), quantity="3", business_reference="PICK-13")
    other_path = collection + "/" + other["reservation_id"]
    assert request(port, collection, 201, method="POST", body=other)[1]["allocated"] == "3"
    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(lambda _: settle(path, consume, (200, 201)), range(2)))
    assert sorted(status for status, _ in results) == [200, 201]
    saved = results[0][1]
    assert results[1][1] == saved and saved["quantity"] == "2" and saved["physical_delta"] == "-2"
    assert request(port, path, 200)[1] == {"allocation": allocation, "settlement": saved}
    settle(path, release, 409)
    assert book_stock(port, root, location)["total"] == {"physical": "4", "reserved": "3", "available": "1"}
    assert request(port, other_path, 200)[1]["settlement"] is None
    assert settle(other_path, release, 201)[1]["quantity"] == "3"
    stock = book_stock(port, root)
    assert stock["total"] == {"physical": "8", "reserved": "4", "available": "4"}
    assert stock["buckets"][0] == {"location_id": None, "physical": "4", "reserved": "4", "available": "0"}
    assert book_stock(port, root, location)["total"] == {"physical": "4", "reserved": "0", "available": "4"}
    return command["reservation_id"]


def exercise_journal(port, root, receipt, plan, posting, dispatch):
    journal = root + "/stock-movements"
    request(port, journal, 401, subject=None)
    request(port, journal, 403, subject="synthetic-planning-reader")
    request(port, journal + "?limit=0", 400)
    request(port, journal + "?limit=51", 400)
    request(port, journal + "?after=invalid", 400)
    expected = request(port, journal, 200, subject="synthetic-reader")[1]
    assert len(expected["rows"]) == 10 and expected["next_after"] is None
    for scope in ({"tenant": identity.OTHER_TENANT}, {"organization": identity.OTHER_ORGANIZATION}):
        assert request(port, journal, 200, **scope)[1] == {"rows": [], "next_after": None}

    path = journal + "?limit=1"
    collected = []
    for _ in expected["rows"]:
        page = request(port, path, 200)[1]
        assert len(page["rows"]) == 1
        collected += page["rows"]
        if page["next_after"]:
            path = journal + "?limit=1&after=" + page["next_after"]
            request(port, path, 400, tenant=identity.OTHER_TENANT)
            request(port, path, 400, organization=identity.OTHER_ORGANIZATION)
            request(port, BASE + "/" + str(uuid4()) + "/stock-movements?after=" + page["next_after"], 400)
    assert collected == expected["rows"] and page["next_after"] is None
    assert [row["recorded_at"][:10] for row in collected] == sorted(
        (row["recorded_at"][:10] for row in collected), reverse=True,
    )
    receipt_row = next(row for row in collected if row["kind"] == "purchase-receipt")
    assert receipt_row["references"] == {"receipt_id": receipt, "plan_id": plan}
    assert receipt_row["quantity"] == receipt_row["warehouse_delta"] == "3"
    production = next(row for row in collected if row["kind"] == "production-posting")
    assert production["references"] == {"plan_id": plan, "posting_id": posting}
    assert production["source"] == {"location_id": None} and production["warehouse_delta"] == "-2"
    dispatch_row = next(row for row in collected if row["kind"] == "dispatch-posting")
    assert dispatch_row["references"] == {"dispatch_id": dispatch, "posting_id": posting}
    transfers = {row["references"]["movement_id"]: row for row in collected if row["kind"] == "location-transfer"}
    for row in (row for row in collected if row["kind"] == "location-transfer-reversal"):
        original = transfers[row["references"]["reverses"]]
        assert row["source"] == original["destination"] and row["destination"] == original["source"]
        assert row["quantity"] == original["quantity"] and row["warehouse_delta"] == "0"
        assert row["references"]["reason"] == "Wrong bin"
        assert row["references"]["business_reference"] == original["references"]["business_reference"]


def prove_transfer_rollback(port, mongo, db, scope):
    _, warehouse = request(port, BASE, 201, method="POST", body={"code": "ROLLBACK", "name": "Rollback fixture"})
    root = BASE + "/" + warehouse["id"]
    source = request(port, root + "/locations", 200)[1]["rows"][0]["id"]
    _, destination = request(port, root + "/locations", 201, method="POST",
                             body={"expected_revision": 1, "code": "BIN", "name": "Full bin"})
    stock = dict(scope, warehouseId=warehouse["id"])
    item = {"catalogSku": "BOOK-3", "productRevision": None, "unit": "EA"}
    for location, count in ((source, 1), (destination["id"], 2147483647)):
        key = dict(stock, locationId=location, item=item)
        mongo(db + f"""dbi.balances.insertOne({{_id:{json.dumps(key)}, schemaVersion:NumberInt(1),
                         onHand:NumberInt({count}), available:NumberInt({count})}})""")
    command = {"movement_id": str(uuid4()), "source_location_id": source,
               "destination_location_id": destination["id"], "expected_revision": 2,
               "sku": "BOOK-3", "quantity": "1", "business_reference": "OVERFLOW"}
    request(port, root + "/stock-transfers", 409, method="POST", body=command)
    assert request(port, root + "/stock?sku=BOOK-3&location_id=" + source, 200)[1]["total"]["physical"] == "1"
    assert request(port, root + "/stock-movements", 200)[1] == {"rows": [], "next_after": None}
