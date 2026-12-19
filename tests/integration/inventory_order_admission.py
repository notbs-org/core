"""Use live Sales, Inventory, MongoDB and JetStream in the joined CI stack."""
import base64
from concurrent.futures import ThreadPoolExecutor
import json
import os
from threading import Barrier
from uuid import uuid4

from delivery import broker_probe, eventually
from identity_fixture import ORGANIZATION, OTHER_ORGANIZATION, OTHER_TENANT, TENANT, token
from sales_confirmation import STREAM, SUBJECT, js_query
from sales_drafts import ORDERS, ORIGIN as SALES, post
from sales_inventory import (
    COMPOSE, INVENTORY, WAREHOUSE, broker_request, by_event, confirmed, lookup, manage,
    replay_confirmation,
)
from smoke import env, mongo_eval, request, wait_until_ready

SKU = "NM-1000"
WAREHOUSES = "/warehouses"
WRITER = "synthetic-admission-operator"
SETTLER = "synthetic-order-settlement-operator"


def inventory(path, expected, *, method="GET", body=None, subject=WRITER, **kwargs):
    status, _, result = request(
        "/v1/inventory" + path, json.dumps(body).encode() if body is not None else None,
        bearer=token(subject=subject) if subject else None, origin=INVENTORY, method=method,
        timeout=20, **kwargs,
    )
    assert status in (expected if isinstance(expected, tuple) else (expected,)), (
        method, path, status, expected,
    )
    return status, result


def path(order):
    return f"/order-admissions/{order['id']}/{order['line']['id']}"


def seed_warehouse(code, bins, sku=SKU):
    _, warehouse = inventory(WAREHOUSES, 201, method="POST", body={"code": code, "name": code})
    root = WAREHOUSES + "/" + warehouse["id"]
    _, locations = inventory(root + "/locations", 200)
    general = locations["rows"][0]["id"]
    revision = warehouse["revision"]
    # Fixture opening stock only. All placement and commitment effects below
    # are performed by the public Inventory API.
    pool = {"tenantId": TENANT, "organizationId": ORGANIZATION, "warehouseId": warehouse["id"],
            "catalogSku": sku, "productRevision": "A", "unit": "EA"}
    total = sum(quantity for _, quantity in bins) + 2
    mongo_eval(COMPOSE, (
        "db.getSiblingDB('inventory').balances.insertOne("
        f"{{_id:{json.dumps(pool)}, available:NumberInt({total}), onHand:NumberInt({total}),"
        "expected:NumberInt(0), schemaVersion:NumberInt(1)}); print('true');"
    ))
    placed = {}
    for bin_code, quantity in bins:
        _, location = inventory(root + "/locations", 201, method="POST", body={
            "parent_id": general, "expected_revision": revision, "code": bin_code, "name": bin_code,
        })
        revision = location["warehouse_revision"]
        placed[bin_code] = location["id"]
        inventory(root + "/stock-placements", 201, method="POST", body={
            "movement_id": str(uuid4()), "location_id": location["id"], "expected_revision": revision,
            "sku": sku, "revision": "A", "direction": "put_away", "quantity": str(quantity),
        })
    return placed, {"warehouse_id": warehouse["id"], "expected_warehouse_revision": revision,
                    "expected_order_revision": 2}


def observe(command, location=None):
    query = f"/stock?sku={SKU}&revision=A"
    if location:
        query += "&location_id=" + location
    return inventory(WAREHOUSES + "/" + command["warehouse_id"] + query, 200)[1]


def check_outcome(order, command, outcome, expected):
    assert (outcome["order_id"], outcome["line_id"], outcome["confirmation_event_id"]) == (
        order["id"], order["line"]["id"], order["confirmation_event_id"],
    )
    assert (outcome["warehouse_id"], outcome["warehouse_revision"], outcome["order_revision"]) == (
        command["warehouse_id"], command["expected_warehouse_revision"], 2,
    )
    assert (outcome["sku"], outcome["product_revision"], outcome["unit"]) == (SKU, "A", "EA")
    allocated = sum(quantity for _, quantity in expected)
    assert (outcome["requested"], outcome["allocated"], outcome["shortage"]) == (
        "10", str(allocated), str(10 - allocated),
    )
    assert outcome["commitments"] == [
        {"location_id": location, "quantity": str(quantity)} for location, quantity in expected
    ]


def check_altered_replay(order, sequence):
    retained = js_query("MSG.GET", {"seq": sequence})["message"]
    event = json.loads(base64.b64decode(retained["data"]))
    assert event["messageId"] == order["confirmation_event_id"]
    event["payload"]["lines"][0]["quantity"]["value"] = "9"
    payload = json.dumps(event, separators=(",", ":"), ensure_ascii=True)
    original = base64.b64decode(retained["hdrs"]).decode()
    headers = original.strip("\r\n").split("\r\n")
    headers = [field for field in headers if not field.lower().startswith("nats-msg-id:")]
    dedup_key = f"replay-{sequence}-{event['messageId']}"
    wire = "\r\n".join([*headers, f"Nats-Msg-Id: {dedup_key}", "", ""])
    inbox = f"_INBOX.located-admission-test.{uuid4().hex}"
    lines = broker_probe(COMPOSE, "provisioner", env["DEV_NATS_ADMIN_PASSWORD"], [
        f"SUB {inbox} 1", f"HPUB {SUBJECT} {inbox} {len(wire)} {len(wire) + len(payload)}",
        wire + payload,
    ]).splitlines()
    index = next(i for i, line in enumerate(lines) if line.startswith(f"MSG {inbox} "))
    altered_sequence = json.loads(lines[index + 1])["seq"]
    assert altered_sequence > sequence
    selector = {"_id": f"{STREAM}:{altered_sequence}", "reason": "conflicting-confirmation"}
    eventually(lambda: mongo_eval(COMPOSE, (
        "print(db.getSiblingDB('inventory').sales_quarantine.countDocuments("
        f"{json.dumps(selector)}))"
    )), "changed confirmation rejected")


def settle(order, expected, command, **kwargs):
    return inventory(path(order) + "/settlement", expected, method="PUT", body=command, **kwargs)


def review(order, admission, action):
    _, lifecycle = inventory(path(order) + "/settlement", 200)
    assert lifecycle["admission"] == admission
    assert lifecycle["settlement"] is None
    return {
        "action": action,
        "reason": "Reviewed Inventory commitment",
        "warehouse_id": admission["warehouse_id"],
        "expected_warehouse_revision": lifecycle["current_warehouse_revision"],
        "expected_order_revision": admission["order_revision"],
        "confirmation_event_id": admission["confirmation_event_id"],
        "commitments": admission["commitments"],
    }


def settlement_count(order):
    selector = {
        "_id.kind": "located-order-settlement", "_id.line.tenantId": TENANT,
        "_id.line.organizationId": ORGANIZATION, "_id.line.orderId": order["id"],
        "_id.line.lineId": order["line"]["id"],
    }
    return mongo_eval(COMPOSE, (
        "print(db.getSiblingDB('inventory').stock_movements.countDocuments("
        f"{json.dumps(selector)}))"
    ))


def check_journal_failure(order, command, warehouse):
    collection = "db.getSiblingDB('inventory')"
    previous = mongo_eval(COMPOSE, (
        f"print(JSON.stringify({collection}.getCollectionInfos({{name: 'stock_movements'}})[0]"
        ".options.validator || {}))"
    ))

    def set_validator(validator):
        assert mongo_eval(COMPOSE, (
            f"print({collection}.runCommand({{collMod: 'stock_movements', "
            f"validator: {json.dumps(validator)}}}).ok)"
        )) == 1

    before = observe(warehouse)
    set_validator({"_id.kind": {"$ne": "located-order-settlement"}})
    try:
        # Fail the final write after both bin updates. Neither may commit.
        settle(order, 503, command)
        assert observe(warehouse) == before
        assert settlement_count(order) == 0
    finally:
        set_validator(previous)


def settle_commitments(main_outcomes, west, west_outcome, legacy, main_bins,
                       main_command, west_command, hold, root):
    allocated, original = next(row for row in main_outcomes if row[1]["allocated"] == "7")
    zero, zero_original = next(row for row in main_outcomes if row[1]["allocated"] == "0")
    consume = review(allocated, original, "consume")
    inventory(path(legacy) + "/settlement", 409)
    settle(legacy, 409, consume)
    settle(allocated, 401, consume, subject=None)
    settle(allocated, 403, consume, subject="synthetic-reader")
    inventory(path(allocated) + "/settlement", 403, subject=SETTLER)
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)):
        inventory(path(allocated) + "/settlement", 404, scope=scope)
        settle(allocated, 404, consume, scope=scope)
    large_review = [{"location_id": str(uuid4()), "quantity": "1"} for _ in range(256)]
    settle(allocated, 409, dict(consume, commitments=large_review))
    settle(allocated, 413, dict(consume, reason="x" * (32 * 1024)))
    for changed in (
        {"confirmation_event_id": west_outcome["confirmation_event_id"]},
        {"warehouse_id": west_command["warehouse_id"]},
        {"expected_order_revision": 1},
        {"commitments": consume["commitments"][:-1]},
        {"commitments": list(reversed(consume["commitments"]))},
        {"commitments": [dict(consume["commitments"][0], quantity="5"), consume["commitments"][1]]},
    ):
        settle(allocated, 409, dict(consume, **changed))
    wrong_line = f"/order-admissions/{allocated['id']}/{west['line']['id']}/settlement"
    inventory(wrong_line, 404, method="PUT", body=consume)

    start_revision = consume["expected_warehouse_revision"]
    inventory(root, 200, method="PUT", body={
        "expected_revision": start_revision, "name": "Reviewed East warehouse", "active": True,
    })
    settle(allocated, 409, consume)
    assert settlement_count(allocated) == 0
    consume = review(allocated, original, "consume")
    assert consume["expected_warehouse_revision"] == start_revision + 1
    assert observe(main_command)["total"] == {"physical": "11", "available": "2", "reserved": "9"}
    check_journal_failure(allocated, consume, main_command)

    barrier = Barrier(2, timeout=15)
    def consume_once(_):
        barrier.wait()
        return settle(allocated, (200, 201), consume)

    with ThreadPoolExecutor(max_workers=2) as pool:
        first, retry = pool.map(consume_once, range(2))
    assert sorted((first[0], retry[0])) == [200, 201]
    consumed = first[1]
    assert consumed == retry[1]
    assert consumed["intent"] == consume
    assert consumed["quantity"] == "7" and consumed["physical_delta"] == "-7"
    assert consumed["effects"] == [
        {"location_id": main_bins["A"], "physical_delta": "-4", "held_delta": "-4", "free_delta": "0"},
        {"location_id": main_bins["B"], "physical_delta": "-3", "held_delta": "-3", "free_delta": "0"},
    ]
    assert observe(main_command, main_bins["A"])["total"] == {
        "physical": "0", "available": "0", "reserved": "0",
    }
    assert observe(main_command, main_bins["B"])["total"] == {
        "physical": "2", "available": "0", "reserved": "2",
    }
    assert observe(main_command)["total"] == {"physical": "4", "available": "2", "reserved": "2"}
    settle(allocated, 409, dict(consume, action="release"))
    settle(allocated, 409, dict(consume, reason="Changed after posting"))
    settle(allocated, 409, consume, subject=SETTLER)

    zero_command = review(zero, zero_original, "consume")
    settle(zero, 409, zero_command)
    zero_release = dict(zero_command, action="release")
    _, closed_zero = settle(zero, 201, zero_release)
    assert closed_zero["quantity"] == closed_zero["physical_delta"] == "0"
    assert closed_zero["effects"] == []

    release = review(west, west_outcome, "release")
    _, released = settle(west, 201, release, subject=SETTLER)
    assert (released["quantity"], released["physical_delta"]) == ("7", "0")
    assert released["effects"] == [{
        "location_id": west_outcome["commitments"][0]["location_id"],
        "physical_delta": "0", "held_delta": "-7", "free_delta": "7",
    }]
    assert observe(west_command)["total"] == {"physical": "9", "available": "9", "reserved": "0"}
    inventory(root + f"/stock-reservations/{hold}/settlement", 201, method="PUT",
              body={"action": "release", "reason": "Independent hold released"})
    assert observe(main_command)["total"] == {"physical": "4", "available": "4", "reserved": "0"}

    # Replay still returns the exact prior outcome after a subsequent layout edit and restart.
    inventory(root, 200, method="PUT", body={
        "expected_revision": start_revision + 1, "name": "East after posting", "active": True,
    })
    manage("restart", "inventory", "inventory-worker")
    wait_until_ready(INVENTORY)
    for order, outcome, command, saved, actor in (
        (allocated, original, consume, consumed, WRITER),
        (zero, zero_original, zero_release, closed_zero, WRITER),
        (west, west_outcome, release, released, SETTLER),
    ):
        assert settle(order, 200, command, subject=actor)[1] == saved
        _, lifecycle = inventory(path(order) + "/settlement", 200)
        assert lifecycle["admission"] == outcome and lifecycle["settlement"] == saved
        assert lifecycle["current_warehouse_revision"] == (
            west_command["expected_warehouse_revision"] if order == west else start_revision + 2
        )
        assert inventory(path(order), 200)[1] == outcome
        admission_command = (west_command if order == west else main_command)
        assert inventory(path(order), 200, method="PUT", body=admission_command)[1] == outcome
        assert lookup(order)[0] == 404
        assert settlement_count(order) == 1
        status, _, sales = request(f"{ORDERS}/{order['id']}", origin=SALES)
        assert status == 200 and sales["status"] == "confirmed" and sales["revision"] == 2
    assert settlement_count(legacy) == 0
    replayed = replay_confirmation(west)
    eventually(lambda: broker_request(f"$JS.API.CONSUMER.INFO.{STREAM}.inventory-sales-v1", {})
               ["ack_floor"]["stream_seq"] >= replayed, "confirmation replay after settlement")
    assert by_event(west, "sales_inbox") == 1
    assert inventory(path(west) + "/settlement", 200)[1]["settlement"] == released

    # The standard Inventory service can read retained evidence with the
    # peer disabled; it cannot start or replay the proof's write command.
    manage("up", "--no-build", "-d", "--no-deps", "--force-recreate", "inventory")
    wait_until_ready(INVENTORY)
    settle(west, 503, release, subject=SETTLER)
    assert inventory(path(west) + "/settlement", 200)[1]["settlement"] == released


def main():
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Run against a fresh, explicitly named test stack")
    wait_until_ready(INVENTORY)
    manage("run", "--rm", "-T", "--no-deps", "inventory", "provision-warehouse")
    main_bins, main_command = seed_warehouse("ADMISSION-EAST", [("B", 5), ("A", 4)])
    west_bins, west_command = seed_warehouse("ADMISSION-WEST", [("C", 7)])
    root = WAREHOUSES + "/" + main_command["warehouse_id"]
    hold = str(uuid4())
    inventory(root + "/stock-reservations", 201, method="POST", body={
        "reservation_id": hold, "location_id": main_bins["B"], "sku": SKU, "revision": "A",
        "expected_revision": main_command["expected_warehouse_revision"], "quantity": "2",
        "business_reference": "Independent synthetic hold",
    })
    assert observe(main_command)["total"] == {"physical": "11", "available": "9", "reserved": "2"}
    status, _, partners = request("/v1/partners?role=customer&after=BZ")
    assert status == 200
    customer = next(row["id"] for row in partners["items"] if row["code"] == "CUS-ATLAS")
    legacy = confirmed(customer, SKU)
    eventually(lambda: lookup(legacy)[0] == 200, "legacy confirmation reservation")
    legacy_before = lookup(legacy)[2]
    assert legacy_before["warehouse_id"] == WAREHOUSE
    inventory(path(legacy), 409, method="PUT", body=main_command)
    manage("stop", "inventory-worker")
    try:
        status, _, draft = post({"id": str(uuid4()), "customer_id": customer,
                                 "sku": SKU, "product_revision": "A",
                                 "quantity": {"value": "10", "unit": "EA"}})
        assert status == 201
        inventory(path(draft), 409, method="PUT", body=main_command)
        first, second, west = [confirmed(customer, SKU) for _ in range(3)]
        target = path(first)
        inventory(target, 401, method="PUT", body=main_command, subject=None)
        inventory(target, 403, method="PUT", body=main_command, subject="synthetic-writer")
        inventory(target, 403, method="PUT", body=main_command, subject="synthetic-admission-no-sales")
        for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)):
            inventory(target, 404, method="PUT", body=main_command, scope=scope)
        inventory(target, 409, method="PUT", body=dict(main_command, expected_order_revision=1))
        inventory(target, 409, method="PUT", body=dict(main_command, expected_warehouse_revision=1))
        inventory(target, 404, method="PUT", body=dict(main_command, warehouse_id=str(uuid4())))
        inventory(target.rsplit("/", 1)[0] + "/" + str(uuid4()), 404, method="PUT", body=main_command)

        before_outage = observe(main_command)
        manage("stop", "sales")
        try:
            inventory(target, 503, method="PUT", body=main_command)
            inventory(target, 404)
            assert observe(main_command) == before_outage
            wait_until_ready(INVENTORY)
        finally:
            manage("start", "sales")
        wait_until_ready(SALES)

        barrier = Barrier(3, timeout=15)
        def place(order, command):
            barrier.wait()
            return inventory(path(order), (200, 201), method="PUT", body=command)

        with ThreadPoolExecutor(max_workers=3) as pool:
            results = [pool.submit(place, order, main_command) for order in (first, first, second)]
            same_line, duplicate, competing = [result.result() for result in results]
        assert sorted((same_line[0], duplicate[0])) == [200, 201]
        assert same_line[1] == duplicate[1] and competing[0] == 201
        main_outcomes = ((first, same_line[1]), (second, competing[1]))
        assert sorted(result["allocated"] for _, result in main_outcomes) == ["0", "7"]
        for order, outcome in main_outcomes:
            expected = [(main_bins["A"], 4), (main_bins["B"], 3)] if outcome["allocated"] == "7" else []
            check_outcome(order, main_command, outcome, expected)
        _, west_outcome = inventory(path(west), 201, method="PUT", body=west_command)
        check_outcome(west, west_command, west_outcome, [(west_bins["C"], 7)])
        inventory(target, 409, method="PUT", body=west_command)
        inventory(target, 403, method="PUT", body=main_command, subject="synthetic-admission-no-sales")
        for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)):
            inventory(target, 404, scope=scope)
        assert lookup(first)[0] == 404  # No legacy projection or handoff for a located line.
    finally:
        manage("start", "inventory-worker")

    manage("restart", "inventory")
    wait_until_ready(INVENTORY)
    for order, outcome in (*main_outcomes, (west, west_outcome)):
        eventually(lambda: by_event(order, "sales_inbox") == 1, "original confirmation consumed")
        assert inventory(path(order), 200)[1] == outcome
    replayed = replay_confirmation(west)
    eventually(lambda: broker_request(f"$JS.API.CONSUMER.INFO.{STREAM}.inventory-sales-v1", {})
               ["ack_floor"]["stream_seq"] >= replayed, "located confirmation replay consumed")
    assert by_event(west, "sales_inbox") == 1
    check_altered_replay(west, replayed)
    assert inventory(path(west), 200, method="PUT", body=west_command)[1] == west_outcome
    assert lookup(legacy)[2] == legacy_before
    assert observe(main_command)["total"] == {"physical": "11", "available": "2", "reserved": "9"}
    assert observe(west_command)["total"] == {"physical": "9", "available": "2", "reserved": "7"}
    settle_commitments(main_outcomes, west, west_outcome, legacy, main_bins,
                       main_command, west_command, hold, root)
    assert lookup(legacy)[2] == legacy_before
    assert observe(main_command)["total"] == {"physical": "4", "available": "4", "reserved": "0"}
    assert observe(west_command)["total"] == {"physical": "9", "available": "9", "reserved": "0"}
    print("Scoped admission and terminal settlement, stock reconciliation and durable replay passed")


if __name__ == "__main__":
    main()
