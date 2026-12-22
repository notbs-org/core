"""Reconcile a numbered order's partial shipments across the live owners."""
import base64
from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal
import json
import os
from urllib.parse import urlencode
from uuid import uuid4

from delivery import broker_probe, eventually
from identity_fixture import ORGANIZATION, OTHER_ORGANIZATION, OTHER_TENANT, TENANT, token
from inventory_order_admission import SKU, WAREHOUSES, WRITER, inventory, seed_warehouse
from sales_confirmation import LINE_SUBJECT as SUBJECT, STREAM, js_query
from sales_drafts import ORDERS, ORIGIN as SALES
from sales_inventory import COMPOSE, INVENTORY, broker_request, by_event, manage
from smoke import env, mongo_eval, request, wait_until_ready

PARTIAL = "/v1/sales/partial-orders"
DIRECTORY = "/v1/sales/order-directory"
FOREIGN_SCOPES = ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION))
EMPTY_PAGE = {"items": [], "next_after": None}


def sales(path, expected, body=None, **options):
    status, _, value = request(path, json.dumps(body).encode() if body is not None else None,
                               origin=SALES, **options)
    assert status == expected, (path, status, expected)
    return value


def combined(expected=200, *, options=None, **query):
    return sales(f"{DIRECTORY}/combined?{urlencode(query)}", expected, **(options or {}))


def verify_read_only(partial_input, confirm):
    observer = token(subject="synthetic-sales-observer")
    draft_path = f"{PARTIAL}/{partial_input['id']}"
    draft = sales(draft_path, 200, bearer=observer)
    entry = {"kind": "partial-delivery", "order_number": None, "order": draft, "late": False}
    assert combined(order_id=draft["id"], options={"bearer": observer}) == {
        "items": [entry], "next_after": None,
    }
    new_input = partial_input | {"id": str(uuid4())}
    sales(PARTIAL, 403, new_input, bearer=observer)
    sales(f"{PARTIAL}/{new_input['id']}", 404, bearer=observer)
    sales(draft_path + "/confirmation", 403, confirm, bearer=observer)
    assert sales(draft_path, 200, bearer=observer) == draft


def set_fixture_number(order, old, new):
    # Fault injection in the disposable DB: normal confirmation shares one
    # counter and cannot create this overlap. Modify only the selected record.
    selector = {"_id.tenant_id": TENANT, "_id.organization_id": ORGANIZATION,
                "_id.id": order["id"], "confirmation.number": old}
    assert mongo_eval(COMPOSE, (
        "print(db.getSiblingDB('sales').partial_orders.updateOne("
        f"{json.dumps(selector)}, {{$set: {{'confirmation.number': {json.dumps(new)}}}}}).modifiedCount)"
    )) == 1


def verify_combined_directory(order):
    order_id, number = order["id"], order["order_number"]
    observer = {"bearer": token(subject="synthetic-sales-observer")}
    partial = {"kind": "partial-delivery", "order_number": number, "order": order, "late": False}
    expected_partial = {"items": [partial], "next_after": None}
    assert combined(order_number=number, options=observer) == expected_partial
    assert sales(f"{PARTIAL}/by-number/{number}", 200, **observer) == order
    sales(f"{PARTIAL}/by-number/SO-99999999", 404, **observer)
    assert sales(f"{DIRECTORY}?order_number={number}", 200) == EMPTY_PAGE
    combined(401, order_number=number, options={"bearer": None})
    combined(403, order_number=number, options={"bearer": token(subject="synthetic-reader")})
    for foreign in FOREIGN_SCOPES:
        options = {"bearer": token(subject=WRITER), "scope": foreign}
        assert combined(order_number=number, options=options) == EMPTY_PAGE
        assert combined(order_id=order_id, options=options) == EMPTY_PAGE
        assert combined(limit=1, options=options) == EMPTY_PAGE

    # The two kinds accept independent technical IDs. A colliding UUID must
    # produce two rows, even with a page break between those rows.
    legacy_input = {"id": order_id, "customer_id": order["customer"]["id"],
                    "sku": SKU, "product_revision": "A", "quantity": {"value": "1", "unit": "EA"}}
    legacy_draft = sales(ORDERS, 201, legacy_input)
    legacy = {"kind": "legacy", "order_number": None, "order": legacy_draft, "late": False}
    first = combined(order_id=order_id, limit=1)
    assert first["items"] == [legacy] and first["next_after"] is not None
    assert combined(order_id=order_id, limit=1, after=first["next_after"]) == expected_partial
    # The whole list is newest first after the late orders.
    listed = [item for item in combined(limit=50)["items"] if not item["late"]]
    assert listed[:2] == [legacy, partial]
    assert combined(limit=1, after=first["next_after"])["items"] == [partial]
    for query in ({"customer_id": order["customer"]["id"]}, {"customer_code": order["customer"]["code"]},
                  {"sku": order["lines"][1]["sku"]}):
        assert combined(limit=1, after=first["next_after"], **query)["items"] == [partial]
    for query in ({"order_number": number, "after": first["next_after"]}, {"after": order_id},
                  {"limit": 51}, {"order_number": number, "order_id": order_id}):
        combined(400, **query)

    confirm = {"command_id": str(uuid4()), "expected_revision": 1}
    status, headers, legacy_order = request(f"{ORDERS}/{order_id}/confirmation", json.dumps(confirm).encode(),
                                            origin=SALES)
    assert status == 200 and legacy_order["status"] == "confirmed"
    legacy_number = headers["Sales-Order-Number"]
    assert legacy_number == f"SO-{int(number[3:]) + 1:08d}"
    legacy_entry = {"order_number": legacy_number, "order": legacy_order}
    legacy_lookup = f"{DIRECTORY}?order_number={legacy_number}"
    assert sales(legacy_lookup, 200) == {"items": [legacy_entry], "next_after": None}
    assert combined(order_number=legacy_number, options=observer) == {
        "items": [{"kind": "legacy", **legacy_entry, "late": False}], "next_after": None,
    }
    set_fixture_number(order, number, legacy_number)
    try:
        assert combined(409, order_number=legacy_number, limit=1, options=observer) == {
            "code": "ambiguous_order_number",
        }
        assert sales(legacy_lookup, 200)["items"] == [legacy_entry]
    finally:
        set_fixture_number(order, legacy_number, number)
    assert combined(order_number=number, options=observer) == expected_partial
    print("Combined Sales directory: exact lookup, mixed pages, ambiguity and scoped reads")


def warehouse(admission):
    return WAREHOUSES + "/" + admission["warehouse_id"]


def bin_balance(admission, location, sku=SKU):
    return inventory(warehouse(admission) + f"/stock?sku={sku}&revision=A&location_id={location}", 200)[1]["total"]


def quantities(physical, held):
    return {"physical": str(physical), "reserved": str(held), "available": str(physical - held)}


def assert_line(path, ordered, *, shipped, held, backordered, revision):
    state = inventory(path, 200)[1]
    position = state["position"]
    assert state["admission"]["requested"] == str(ordered)
    assert ordered == shipped + held + backordered
    expected = {"shipped": str(shipped), "held": str(held), "backordered": str(backordered),
                "revision": revision}
    assert {name: position[name] for name in expected} == expected
    assert sum(int(bin_["quantity"]) for bin_ in position["commitments"]) == held
    return position


def mutate(path, revision, layout, action, pieces=None):
    command = {"action": action, "expected_revision": revision,
               "expected_warehouse_revision": layout["expected_warehouse_revision"]}
    if pieces is not None:
        command["pieces"] = str(pieces)
    return path + "/" + str(uuid4()), command


def put(path, expected, command, **options):
    return inventory(path, expected, method="PUT", body=command, **options)


def partial_facts(order_id):
    selector = {"_id.tenant_id": TENANT, "_id.organization_id": ORGANIZATION, "_id.id": order_id}
    return mongo_eval(COMPOSE, (
        "const order = db.getSiblingDB('sales').partial_orders.findOne("
        f"{json.dumps(selector)}); print(JSON.stringify(order.confirmation.events));"
    ))


def order_sequence():
    scope = {"tenant_id": TENANT, "organization_id": ORGANIZATION}
    return mongo_eval(COMPOSE, (
        "const series = db.getSiblingDB('sales').order_sequences.findOne("
        f"{{_id: {json.dumps(scope)}}}); print(series ? series.last.toString() : '0');"
    ))


def expire_dispatch_replay(order_id, line_id, command_path):
    # Age only the replay marker on the isolated owner. The accounted quantity
    # and the immutable journal response stay intact.
    selector = {
        "_id.kind": "located-order-fulfillment",
        "_id.line.tenantId": TENANT, "_id.line.organizationId": ORGANIZATION,
        "_id.line.orderId": order_id, "_id.line.lineId": line_id,
        "_id.commandId": command_path.rsplit("/", 1)[1],
    }
    assert mongo_eval(COMPOSE, (
        "print(db.getSiblingDB('inventory').stock_movements.updateOne("
        f"{json.dumps(selector)}, {{$set: {{createdAt: new Date(Date.now() - 8 * 86400000)}}}}).modifiedCount)"
    )) == 1


def reconcile_broker(order, baseline):
    facts = partial_facts(order["id"])
    if any(fact["pending"] for fact in facts):
        return None
    expected = {fact["message_id"]: json.loads(fact["envelope"]) for fact in facts}
    lines = {line["id"]: line for line in order["lines"]}
    seen = {}
    last = js_query("INFO", {})["state"]["last_seq"]
    assert last - baseline <= 64, "Unexpected activity on the isolated rehearsal broker"
    for sequence in range(baseline + 1, last + 1):
        message = js_query("MSG.GET", {"seq": sequence}).get("message")
        if not message or message["subject"] != SUBJECT:
            continue
        envelope = json.loads(base64.b64decode(message["data"]))
        if envelope["payload"]["orderId"] != order["id"]:
            continue
        assert envelope == expected[envelope["messageId"]]
        assert envelope["tenantId"] == TENANT and envelope["organizationId"] == ORGANIZATION
        assert envelope["correlationId"] == envelope["messageId"]
        headers = base64.b64decode(message["hdrs"]).decode()
        assert f"Nats-Msg-Id: {envelope['messageId']}".lower() in headers.lower()
        line_id = envelope["payload"]["lineId"]
        assert line_id not in seen
        line = lines[line_id]
        assert envelope["payload"] == {
            "orderId": order["id"], "revision": 2, "lineId": line_id, "sku": line["sku"],
            "productRevision": line["product_revision"], "unit": line["quantity"]["unit"],
            "pieces": line["quantity"]["value"],
        }
        seen[line_id] = message
    assert set(seen) == set(lines)
    return seen


def replay(message, message_id):
    payload = base64.b64decode(message["data"]).decode()
    headers = base64.b64decode(message["hdrs"]).decode().strip("\r\n").split("\r\n")
    headers = [field for field in headers if not field.lower().startswith("nats-msg-id:")]
    wire = "\r\n".join([*headers, f"Nats-Msg-Id: replay-{message['seq']}-{message_id}", "", ""])
    inbox = f"_INBOX.partial-fulfillment.{uuid4().hex}"
    reply = broker_probe(COMPOSE, "provisioner", env["DEV_NATS_ADMIN_PASSWORD"], [
        f"SUB {inbox} 1", f"HPUB {SUBJECT} {inbox} {len(wire)} {len(wire) + len(payload)}", wire + payload,
    ]).splitlines()
    frame = next(index for index, line in enumerate(reply) if line.startswith(f"MSG {inbox} "))
    return json.loads(reply[frame + 1])["seq"]


def receive(order_number, source, source_bin, destination, receiving_bin):
    command = {
        "movement_id": str(uuid4()), "sku": SKU, "revision": "A", "unit": "EA", "quantity": "4",
        "business_reference": order_number, "reason": "Replenish the shipping warehouse",
        "source_location_id": source_bin, "destination_location_id": receiving_bin,
        "expected_revision": source["expected_warehouse_revision"],
        "destination_warehouse_id": destination["warehouse_id"],
        "destination_expected_revision": destination["expected_warehouse_revision"],
    }
    outbound = warehouse(source) + "/stock-transfers"
    inventory(outbound, 201, method="POST", body=command)
    inventory(outbound, 200, method="POST", body=command)
    receipt = inventory(warehouse(destination) + "/stock-transfers/" + command["movement_id"], 200)[1]
    assert receipt["destination"]["location_id"] == receiving_bin
    assert receipt["quantity"] == "4" and receipt["business_reference"] == order_number
    assert receipt["reconciliation"]["destination"]["before"]["physical"] == "0"
    assert receipt["reconciliation"]["destination"]["after"]["physical"] == "4"
    assert receipt["reconciliation"]["destination"]["after"]["available"] == "4"
    assert bin_balance(source, source_bin) == quantities(0, 0)
    return int(receipt["quantity"])


def main():
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Run against a fresh, explicitly named test stack")
    wait_until_ready(SALES)
    wait_until_ready(INVENTORY)
    manage("run", "--rm", "-T", "--no-deps", "inventory", "provision-warehouse")
    bins, shipping = seed_warehouse("PARTIAL-SHIPPING", [("A", 6)])
    source_bins, source = seed_warehouse("PARTIAL-SOURCE", [("A", 4)])
    second_bins, second = seed_warehouse("PARTIAL-SECOND", [("A", 3)], "NM-2000")
    _, _, customers = request("/v1/partners?role=customer&after=BZ")
    draft_input = {
        "id": str(uuid4()),
        "customer_id": next(row["id"] for row in customers["items"] if row["code"] == "CUS-ATLAS"),
        "shipment_terms": "partial-delivery",
        "lines": [{"sku": sku, "product_revision": "A", "quantity": {"value": amount, "unit": "EA"}}
                  for sku, amount in ((SKU, "10"), ("NM-2000", "3"))],
    }
    draft = sales(PARTIAL, 201, draft_input)
    assert draft["status"] == "draft" and "order_number" not in draft
    net = sum(Decimal(line["net"]["amount"]) for line in draft["lines"])
    assert draft["total"] == {"amount": f"{net:.2f}", "currency": "EUR"}
    assert draft == sales(PARTIAL, 200, draft_input)
    order_path = PARTIAL + "/" + draft["id"]
    confirm_path = order_path + "/confirmation"
    confirm = {"command_id": str(uuid4()), "expected_revision": 1}
    verify_read_only(draft_input, confirm)
    first, other = draft["lines"]
    assert first["id"] != other["id"]
    paths = [f"/order-admissions/{draft['id']}/{line['id']}/fulfillment" for line in (first, other)]
    first_path, second_path = paths
    put(first_path, 409, shipping)  # No holds against an unconfirmed draft.
    baseline = js_query("INFO", {})["state"]["last_seq"]
    previous_sequence = order_sequence()
    manage("stop", "inventory-worker", "nats")
    try:
        with ThreadPoolExecutor(max_workers=2) as pool:
            outcomes = list(pool.map(lambda _: sales(confirm_path, 200, confirm), range(2)))
        order = outcomes[0]
        assert order == outcomes[1]
        assert order["order_number"] == f"SO-{previous_sequence + 1:08d}"
        assert order["lines"] == draft["lines"]
        assert order["revision"] == 2 and order["shipment_terms"] == "partial-delivery"
        assert len(partial_facts(order["id"])) == 2 and all(fact["pending"] for fact in partial_facts(order["id"]))
        sales(confirm_path, 409, confirm | {"command_id": str(uuid4())})
        sales(f"{ORDERS}/{order['id']}", 404)
        assert sales(PARTIAL, 200, draft_input) == draft
        for scope in FOREIGN_SCOPES:
            sales(order_path, 404, scope=scope, bearer=token(subject=WRITER))
            put(first_path, 404, shipping, scope=scope)
        put(first_path, 403, shipping, subject="synthetic-admission-no-sales")
        for line, path, layout in zip(order["lines"], paths, (shipping, second), strict=True):
            fact = sales(f"{order_path}/lines/{line['id']}", 200)
            admitted = put(path, 201, layout)[1]
            assert admitted["confirmation_event_id"] == fact["confirmation_event_id"]
            assert (admitted["sku"], admitted["requested"]) == (line["sku"], line["quantity"]["value"])
            assert put(path, 200, layout)[1] == admitted
            inventory(path.removesuffix("/fulfillment") + "/settlement", 409)
    finally:
        manage("start", "nats", "inventory-worker")

    messages = eventually(lambda: reconcile_broker(order, baseline), "both Sales line facts")
    assert_line(first_path, 10, shipped=0, held=6, backordered=4, revision=1)
    assert_line(second_path, 3, shipped=0, held=3, backordered=0, revision=1)
    dispatch_path, dispatch = mutate(first_path, 1, shipping, "dispatch", 6)
    put(dispatch_path, 403, dispatch, subject="synthetic-reader")
    put(dispatch_path, 401, dispatch, subject=None)
    put(dispatch_path, 409, dispatch | {"pieces": "7"})
    put(dispatch_path, 409, dispatch | {"expected_revision": 2})
    for scope in FOREIGN_SCOPES:
        inventory(first_path, 404, scope=scope)
        put(dispatch_path, 404, dispatch, scope=scope)
    with ThreadPoolExecutor(max_workers=2) as pool:
        outcomes = list(pool.map(lambda _: put(dispatch_path, (200, 201), dispatch), range(2)))
    assert sorted(status for status, _ in outcomes) == [200, 201]
    first_post = outcomes[0][1]
    assert first_post == outcomes[1][1]
    assert first_post["effects"] == [{"location_id": bins["A"], "physical_delta": "-6",
                                      "held_delta": "-6", "free_delta": "0"}]
    assert_line(first_path, 10, shipped=6, held=0, backordered=4, revision=2)
    assert_line(second_path, 3, shipped=0, held=3, backordered=0, revision=1)
    assert bin_balance(shipping, bins["A"]) == quantities(0, 0)

    manage("restart", "sales", "inventory", "sales-relay", "nats")
    wait_until_ready(SALES)
    wait_until_ready(INVENTORY)
    assert sales(confirm_path, 200, confirm) == order
    assert put(dispatch_path, 200, dispatch)[1] == first_post
    put(dispatch_path, 409, dispatch | {"pieces": "4"})
    put(dispatch_path, 409, dispatch, subject="synthetic-order-settlement-operator")
    for scope in FOREIGN_SCOPES:
        inventory(dispatch_path, 404, scope=scope)
    assert inventory(dispatch_path, 200)[1] == first_post

    allocation_path, allocation = mutate(first_path, 2, shipping, "allocate")
    put(allocation_path, 400, allocation | {"pieces": None})
    put(allocation_path, 409, allocation)  # No new eligible stock yet.
    received = receive(order["order_number"], source, source_bins["A"], shipping, bins["A"])
    assert_line(first_path, 10, shipped=6, held=0, backordered=4, revision=2)
    assert bin_balance(shipping, bins["A"]) == quantities(4, 0)
    _, allocated = put(allocation_path, 201, allocation)
    assert allocated["effects"] == [{"location_id": bins["A"], "physical_delta": "0",
                                     "held_delta": "4", "free_delta": "-4"}]
    assert_line(first_path, 10, shipped=6, held=4, backordered=0, revision=3)
    last_path, last_dispatch = mutate(first_path, 3, shipping, "dispatch", 4)
    _, last_post = put(last_path, 201, last_dispatch)
    other_path, other_dispatch = mutate(second_path, 1, second, "dispatch", 3)
    _, other_post = put(other_path, 201, other_dispatch)
    for path, command, saved in ((last_path, last_dispatch, last_post), (other_path, other_dispatch, other_post),
                                 (allocation_path, allocation, allocated), (dispatch_path, dispatch, first_post)):
        assert put(path, 200, command)[1] == inventory(path, 200)[1] == saved
    expire_dispatch_replay(order["id"], first["id"], dispatch_path)
    put(dispatch_path, 409, dispatch)
    assert inventory(dispatch_path, 200)[1] == first_post

    message = messages[first["id"]]
    event_id = sales(f"{order_path}/lines/{first['id']}", 200)["confirmation_event_id"]
    sequence = replay(message, event_id)
    assert sequence > message["seq"]
    eventually(lambda: broker_request(f"$JS.API.CONSUMER.INFO.{STREAM}.inventory-sales-v1", {})
               ["ack_floor"]["stream_seq"] >= sequence, "original confirmation replay after fulfillment")
    assert by_event({"confirmation_event_id": event_id}, "sales_inbox") == 1
    assert_line(first_path, 10, shipped=10, held=0, backordered=0, revision=4)
    assert_line(second_path, 3, shipped=3, held=0, backordered=0, revision=2)
    posted = sum(int(effect["physical_delta"]) for entry in (first_post, last_post) for effect in entry["effects"])
    assert 6 + received + posted == 0 and posted == -10
    assert 3 + sum(int(effect["physical_delta"]) for effect in other_post["effects"]) == 0
    assert bin_balance(shipping, bins["A"]) == quantities(0, 0)
    assert bin_balance(second, second_bins["A"], "NM-2000") == quantities(0, 0)
    journal_scope = {"_id.kind": "located-order-fulfillment", "_id.line.tenantId": TENANT,
                     "_id.line.organizationId": ORGANIZATION, "_id.line.orderId": order["id"]}
    assert mongo_eval(COMPOSE, (
        "print(db.getSiblingDB('inventory').stock_movements.countDocuments("
        f"{json.dumps(journal_scope)}))"
    )) == 4  # Three dispatches and one additional allocation.
    assert sales(order_path, 200) == order
    assert order_sequence() == previous_sequence + 1
    print("Numbered two-line order: held, backordered, received and dispatched quantities reconcile after restart and replay")
    verify_combined_directory(order)


if __name__ == "__main__":
    main()
