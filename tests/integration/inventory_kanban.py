"""Verify managed Kanban via scoped HTTP and an authenticated MongoDB replica set."""

import json
from http.client import HTTPConnection
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from uuid import uuid4

import identity_fixture as identity
from inventory_stock_counts import compete, quantities
from inventory_stock_threshold import inventory_http
from inventory_warehouses import BASE, JOURNAL, PLACE, RESERVE, SETTLE, STOCK, WRITE, request, shelve

POINTS = "/kanban/replenishment-points"
REQUESTS = "/kanban/requests"
OPERATOR = "synthetic-kanban-operator"
OTHER_ACTOR = "synthetic-kanban-other"
READER = "synthetic-reader"
READ = "inventory.kanban.read"
SETUP = "inventory.kanban.setup"
SIGNAL = "inventory.kanban.signal"
FULFILL = "inventory.kanban.fulfill"
SKU = "FERRULE"
REVISION = "A"
OTHER_SCOPES = ({"organization": identity.OTHER_ORGANIZATION}, {"tenant": identity.OTHER_TENANT})


def new_id():
    return str(uuid4())


def configure_auth(directory, env):
    identity.DIRECTORY = Path(directory) / "identity"
    identity.KEY = identity.DIRECTORY / "issuer-test.key"
    identity.AUDIENCE = "nabs-inventory-kanban-test"
    identity.initialize()
    policy_path = identity.DIRECTORY / "identity-policy.json"
    policy = json.loads(policy_path.read_text())
    primary = (identity.TENANT, identity.ORGANIZATION)
    all_scopes = [primary, (identity.TENANT, identity.OTHER_ORGANIZATION),
                  (identity.OTHER_TENANT, identity.ORGANIZATION)]
    fulfiller = new_id()
    for subject, actor, scopes, permissions in [
        ("synthetic-writer", identity.ACTOR, all_scopes, [WRITE, PLACE, STOCK, RESERVE, SETTLE, SETUP, SIGNAL]),
        (OPERATOR, fulfiller, all_scopes, [FULFILL, READ, STOCK, JOURNAL]),
        (OTHER_ACTOR, new_id(), [primary], [SIGNAL, FULFILL]),
        (READER, new_id(), [primary], [READ]),
    ]:
        policy["principals"][subject] = {
            "actor_id": actor,
            "grants": [
                {"tenant_id": tenant, "organization_id": org, "permissions": permissions}
                for tenant, org in scopes
            ],
        }
    policy_path.write_text(json.dumps(policy))
    return env | {
        "NABS_IDENTITY_POLICY": str(policy_path),
        "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
        "INVENTORY_TENANT_ID": identity.TENANT,
        "INVENTORY_ORGANIZATION_ID": identity.ORGANIZATION,
    }, fulfiller


def warehouse(port, code, **scope):
    return request(port, BASE, 201, method="POST", body={"code": code, "name": code}, **scope)[1]["id"]


def bin_at(port, warehouse_id, code, expected, **scope):
    path = f"{BASE}/{warehouse_id}/locations"
    location = request(port, path, 201, method="POST", body={
        "expected_revision": expected, "code": code, "name": code,
    }, **scope)[1]
    return {"warehouse_id": warehouse_id, "location_id": location["id"]}


def root(position):
    return f"{BASE}/{position['warehouse_id']}"


def stock(port, position, revision=REVISION):
    return request(port, root(position) + f"/stock?location_id={position['location_id']}"
                   f"&sku={SKU}" + (f"&revision={revision}" if revision else ""), 200)[1]


def setup(port, point, terms, expected=0, active=True, status=201, **kwargs):
    return request(port, f"{POINTS}/{point}", status, method="PUT", body={
        "expected_revision": expected, "active": active, "terms": terms,
    }, **kwargs)[1]


def signal(port, command, status=201, **kwargs):
    return request(port, REQUESTS, status, method="POST", body=command, **kwargs)


def detail(request_id):
    return f"{REQUESTS}/{request_id}"


def fulfill(port, request_id, snapshots, status=201, *, subject=OPERATOR, **scope):
    return request(port, detail(request_id) + "/fulfillment", status, method="PUT", body=snapshots,
                   subject=subject, **scope)


def discard_reply(port, path, method, command, subject):
    # Let the owner commit and discard the response before the caller uses its outcome.
    conn = HTTPConnection("127.0.0.1", port, timeout=15)
    try:
        conn.request(method, "/v1/inventory" + path, json.dumps(command), {
            "Authorization": "Bearer " + identity.token(subject=subject),
            "X-Nabs-Tenant": identity.TENANT, "X-Nabs-Organization": identity.ORGANIZATION,
            "Content-Type": "application/json",
        })
        conn.getresponse().close()
    finally:
        conn.close()


def observe_snapshots(port, terms, absent_destination_revision):
    return {
        "source_snapshot": stock(port, terms["source"], terms["revision"])["count_snapshot"],
        "destination_snapshot": stock(port, terms["destination"], terms["revision"]).get("count_snapshot") or {
            "warehouse_revision": absent_destination_revision, "stock_revision": 0,
        },
    }


def seed_stock(port, source, mongo, db):
    # A real putaway of seeded free warehouse stock, plus a different item revision.
    key = dict(tenantId=identity.TENANT, organizationId=identity.ORGANIZATION,
               warehouseId=source["warehouse_id"], catalogSku=SKU, productRevision=REVISION, unit="EA")
    mongo(db + f"""
        dbi.balances.insertMany([
            {{_id:{json.dumps(key)}, available:NumberInt(1800), onHand:NumberInt(1800), schemaVersion:1}},
            {{_id:{json.dumps(key | {"productRevision": "B"})}, available:NumberInt(20),
              onHand:NumberInt(20), schemaVersion:1}},
            {{_id:{json.dumps(key | {"productRevision": None})}, available:NumberInt(30),
              onHand:NumberInt(30), schemaVersion:1}}
        ]);
    """)
    for revision, quantity in ((REVISION, "1800"), ("B", "20"), (None, "30")):
        shelve(port, source["warehouse_id"], (SKU, revision), None, source["location_id"], quantity)


def hold(port, source, quantity):
    reservation_id = new_id()
    path = root(source) + "/stock-reservations"
    allocation = request(port, path, 201, method="POST", body={
        "reservation_id": reservation_id, "location_id": source["location_id"], "expected_revision": 3,
        "sku": SKU, "revision": REVISION, "quantity": quantity, "business_reference": "Other work",
    })[1]
    assert allocation["allocated"] == quantity
    return f"{path}/{reservation_id}"


def exercise_signals(port, point, terms):
    command = {"request_id": new_id(), "point_id": point, "expected_point_revision": 1}
    for bad_terms in ({"container_quantity": "0"}, {"container_quantity": "1000.5"}, {"unit": "kg"},
                      {"revision": ""}, {"destination": terms["source"]}, {"container_quantity": "1000001"}):
        setup(port, point, terms | bad_terms, status=400)
    setup(port, point, terms | {"unit": "KG"}, status=409)  # The article is kept in pieces.
    setup(port, point, terms, status=403, subject=READER)
    setup(port, point, terms, active=False, status=400)
    foreign = warehouse(port, "FOREIGN-KANBAN", **OTHER_SCOPES[0])
    foreign_bin = bin_at(port, foreign, "BIN", 1, **OTHER_SCOPES[0])
    setup(port, point, terms | {"destination": foreign_bin}, status=404)
    result = setup(port, point, terms)
    assert result["revision"] == 1 and result["terms"] == terms and result["configured_by"] == identity.ACTOR
    assert request(port, f"{POINTS}/{point}", 200, subject=READER)[1] == result
    setup(port, point, terms, status=409)
    second = setup(port, new_id(), terms | {"container_quantity": "500"})
    page = request(port, f"{POINTS}?limit=1", 200, subject=READER)[1]
    rest = request(port, f"{POINTS}?limit=1&after={page['next_after']}", 200, subject=READER)[1]
    assert page["rows"] + rest["rows"] == sorted((result, second), key=lambda row: row["point_id"])
    assert rest["next_after"] is None
    request(port, POINTS, 403)
    for scope in OTHER_SCOPES:
        assert request(port, POINTS, 200, subject=OPERATOR, **scope)[1] == {"rows": [], "next_after": None}
    signal(port, command, 401, subject=None)
    signal(port, command, 403, subject=READER)
    for scope in OTHER_SCOPES:
        request(port, f"{POINTS}/{point}", 404, subject=OPERATOR, **scope)
        signal(port, command, 404, **scope)

    before = stock(port, terms["source"])
    discard_reply(port, REQUESTS, "POST", command, "synthetic-writer")
    saved = signal(port, command, 200)[1]
    assert saved == request(port, detail(command["request_id"]), 200, subject=READER)[1]
    assert saved["terms"] == terms and saved["signaled_by"] == identity.ACTOR
    assert saved["status"] == "outstanding" and saved["completion"] is None
    signal(port, command | {"expected_point_revision": 2}, 409)
    signal(port, command | {"point_id": new_id()}, 409)
    signal(port, command, 409, subject=OTHER_ACTOR)
    other = command | {"request_id": new_id()}
    outcomes = compete(*(lambda: signal(port, other, (200, 201)) for _ in range(2)))
    assert sorted(status for status, _ in outcomes) == [200, 201]
    assert outcomes[0][1] == outcomes[1][1]
    assert stock(port, terms["source"]) == before

    cursor = f"{REQUESTS}?point_id={point}&status=outstanding&limit=1"
    page = request(port, cursor, 200, subject=READER)[1]
    assert len(page["rows"]) == 1 and page["rows"][0]["request_id"] == page["next_after"]
    next_page = request(port, cursor + "&after=" + page["next_after"], 200, subject=READER)[1]
    assert next_page["next_after"] is None
    assert [row["request_id"] for row in page["rows"] + next_page["rows"]] == sorted(
        [command["request_id"], other["request_id"]]
    )
    request(port, REQUESTS + "?limit=51", 400, subject=READER)
    request(port, REQUESTS + "?status=fulfilled", 400, subject=READER)
    return command, other


def exercise_posting(port, point, terms, first, second):
    source, destination = terms["source"], terms["destination"]
    first_id, second_id = first["request_id"], second["request_id"]
    snapshots = observe_snapshots(port, terms, 2)
    fulfill(port, first_id, snapshots, 403, subject=READER)
    fulfill(port, first_id, snapshots, 403, subject="synthetic-writer")
    for scope in OTHER_SCOPES:
        request(port, detail(first_id), 404, subject=OPERATOR, **scope)
        assert request(port, REQUESTS, 200, subject=OPERATOR, **scope)[1] == {"rows": [], "next_after": None}
        fulfill(port, first_id, snapshots, 404, **scope)
    for field in ("source_snapshot", "destination_snapshot"):
        fulfill(port, first_id, snapshots | {field: snapshots[field] | {"warehouse_revision": 1}}, 409)
        fulfill(port, first_id, snapshots | {field: snapshots[field] | {"stock_revision": 20}}, 409)

    held = hold(port, source, "900")
    fulfill(port, first_id, observe_snapshots(port, terms, 2), 409)
    assert stock(port, source)["total"] == quantities(1800, 900) and stock(port, destination)["total"] is None
    assert request(port, detail(first_id), 200, subject=READER)[1]["completion"] is None
    request(port, held + "/settlement", 201, method="PUT", body={
        "action": "release", "reason": "Other work cancelled",
    })
    hold(port, source, "200")

    setup(port, point, terms, expected=1, active=False, status=200)
    paused = request(port, f"{REQUESTS}?point_id={point}", 200, subject=READER)[1]["rows"]
    assert paused and all(row["point_active"] is False for row in paused)
    snapshots = observe_snapshots(port, terms, 2)
    signal(port, first, 200)
    signal(port, first | {"request_id": new_id(), "expected_point_revision": 2}, 409)
    fulfill(port, first_id, snapshots, 409)
    setup(port, point, terms, expected=1, status=409)
    edited = setup(port, point, terms | {"container_quantity": "700"}, expected=2, status=200)
    assert edited["revision"] == 3 and edited["terms"]["container_quantity"] == "700"

    results = compete(lambda: fulfill(port, first_id, snapshots, (201, 409)),
                      lambda: fulfill(port, second_id, snapshots, (201, 409)))
    assert sorted(status for status, _ in results) == [201, 409]
    winner = first if results[0][0] == 201 else second
    loser = second_id if winner == first else first_id
    completed = next(row for status, row in results if status == 201)
    assert completed["terms"] == terms and completed["point_revision"] == 1
    assert completed["status"] == "completed" and completed["completion"]["movement_id"]
    fulfill(port, loser, observe_snapshots(port, terms, 2), 409)
    assert request(port, detail(loser), 200, subject=READER)[1]["status"] == "outstanding"
    assert stock(port, source)["total"] == quantities(800, 200)
    assert stock(port, destination)["total"] == quantities(1000)
    assert stock(port, source, revision="B")["total"] == quantities(20)
    fulfill(port, winner["request_id"], snapshots, 409, subject=OTHER_ACTOR)
    fulfill(port, winner["request_id"], observe_snapshots(port, terms, 2), 409)
    return winner, snapshots, completed


def assert_journal(port, result, fulfiller):
    terms, completion = result["terms"], result["completion"]
    source, destination = terms["source"], terms["destination"]
    movement = completion["movement_id"]
    reference = "kanban:" + result["request_id"]
    assert completion["fulfilled_by"] == fulfiller
    cross = source["warehouse_id"] != destination["warehouse_id"]
    expected = [(source, "location-transfer", "-1000"), (destination, "location-transfer-receipt", "1000")] if cross else [
        (source, "location-transfer", "0"),
    ]
    for position, kind, delta in expected:
        rows = request(port, root(position) + "/stock-movements", 200, subject=OPERATOR)[1]["rows"]
        row, = (row for row in rows if row["references"].get("business_reference") == reference)
        assert (row["kind"], row["warehouse_delta"], row["quantity"]) == (kind, delta, terms["container_quantity"])
        assert row["references"]["movement_id"] == movement and row["actor"] == fulfiller
    if cross:
        path = f"{root(source)}/stock-transfers/{movement}"
        cross_detail = request(port, path, 200, subject=OPERATOR)[1]
        assert cross_detail == request(port, f"{root(destination)}/stock-transfers/{movement}", 200, subject=OPERATOR)[1]
        assert cross_detail["business_reference"] == reference and cross_detail["quantity"] == "1000"
        assert {k: cross_detail["reconciliation"]["source"]["after"][k] for k in quantities(800, 200)} == (
            quantities(800, 200)
        )
        assert cross_detail["reconciliation"]["destination"]["after"]["physical"] == "1000"


def assert_rollback(port, terms, mongo, db):
    # The other warehouse cannot take one more piece: the source must not lose any.
    source, destination = terms["source"], terms["destination"]
    scope = dict(tenantId=identity.TENANT, organizationId=identity.ORGANIZATION,
                 warehouseId=destination["warehouse_id"])
    item = dict(catalogSku=SKU, productRevision="B", unit="EA")
    located = dict(scope, locationId=destination["location_id"], item=item)
    mongo(db + f"""
        const full = {{onHand:NumberInt(2147483647), available:NumberInt(2147483647)}}, none = NumberInt(0);
        dbi.balances.insertOne({{_id:{json.dumps(located)}, ...full, held:none, stockRevision:none,
                                 schemaVersion:NumberInt(2)}});
        dbi.balances.insertOne({{_id:{json.dumps(scope | item)}, ...full,
                                 unshelved:{{onHand:none, available:none}}, schemaVersion:NumberInt(1)}});""")
    point, request_id = new_id(), new_id()
    setup(port, point, terms)
    signal(port, {"request_id": request_id, "point_id": point, "expected_point_revision": 1})
    before = stock(port, source, "B")
    journal_path = root(source) + "/stock-movements"
    journal_before = request(port, journal_path, 200, subject=OPERATOR)[1]
    fulfill(port, request_id, observe_snapshots(port, terms, 3), 409)
    assert stock(port, source, "B") == before
    assert stock(port, destination, "B")["total"] == quantities(2147483647)
    assert request(port, journal_path, 200, subject=OPERATOR)[1] == journal_before
    saved = request(port, detail(request_id), 200, subject=READER)[1]
    assert saved["status"] == "outstanding" and saved["completion"] is None


def prove_kanban(inventory, env, mongo, db):
    with TemporaryDirectory() as directory:
        env, fulfiller = configure_auth(directory, env)
        subprocess.run([inventory, "provision-warehouse"], env=env, check=True, timeout=35)
        with inventory_http(inventory, env) as port:
            central = warehouse(port, "KANBAN-CENTRAL")
            source = bin_at(port, central, "BULK", 1)
            local = bin_at(port, central, "LOCAL", 2)
            destination = bin_at(port, warehouse(port, "KANBAN-LINE"), "LINE", 1)
            terms = {"source": source, "destination": destination, "sku": SKU, "revision": REVISION,
                     "unit": "EA", "container_quantity": "1000"}
            seed_stock(port, source, mongo, db)
            point = new_id()
            first, second = exercise_signals(port, point, terms)
            winner, snapshots, completed = exercise_posting(port, point, terms, first, second)

            local_point, local_id = new_id(), new_id()
            local_terms = terms | {"destination": local, "container_quantity": "50"}
            setup(port, local_point, local_terms)
            local_command = {"point_id": local_point, "request_id": local_id, "expected_point_revision": 1}
            signal(port, local_command)
            local_snapshots = observe_snapshots(port, local_terms, 3)
            discard_reply(port, detail(local_id) + "/fulfillment", "PUT", local_snapshots, OPERATOR)

        with inventory_http(inventory, env) as port:
            assert request(port, detail(winner["request_id"]), 200, subject=READER)[1] == completed
            assert signal(port, winner, 200)[1] == completed
            assert fulfill(port, winner["request_id"], snapshots, 200)[1] == completed
            assert request(port, f"{REQUESTS}?status=completed&point_id={point}", 200, subject=READER)[1]["rows"] == [
                completed | {"point_active": True},
            ]
            local_completed = fulfill(port, local_id, local_snapshots, 200)[1]
            assert local_completed["status"] == "completed" and local_completed["terms"] == local_terms
            assert stock(port, source)["total"] == quantities(750, 200)
            assert stock(port, local)["total"] == quantities(50)
            assert stock(port, destination)["total"] == quantities(1000)
            assert_journal(port, completed, fulfiller)
            assert_journal(port, local_completed, fulfiller)
            retry_id = new_id()
            signal(port, local_command | {"request_id": retry_id})
            retry_snapshots = observe_snapshots(port, local_terms, 3)
            same_request = compete(*(lambda: fulfill(port, retry_id, retry_snapshots, (200, 201))
                                     for _ in range(2)))
            assert sorted(status for status, _ in same_request) == [200, 201]
            assert same_request[0][1] == same_request[1][1]
            assert stock(port, source)["total"] == quantities(700, 200)
            assert stock(port, local)["total"] == quantities(100)
            assert_journal(port, same_request[0][1], fulfiller)
            # Goods bought without a version are refilled the same way.
            plain_point, plain_id = new_id(), new_id()
            plain = local_terms | {"revision": None, "container_quantity": "30"}
            setup(port, plain_point, plain)
            signal(port, {"point_id": plain_point, "request_id": plain_id, "expected_point_revision": 1})
            assert fulfill(port, plain_id, observe_snapshots(port, plain, 3))[1]["terms"] == plain
            assert stock(port, local, None)["total"] == quantities(30)
            assert_rollback(port, terms | {"revision": "B", "container_quantity": "20"}, mongo, db)
    print("Managed Kanban signals, free-stock replenishment, scope, restart and linked journal passed")
