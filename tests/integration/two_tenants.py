"""Two companies in one installation: the machine builder's slim flow (quotation → order →
purchase → goods receipt → shipment) runs for two tenants side by side through the same owners,
relays, broker and workers. Each step runs for both tenants before the next one starts, so the
events of both are in flight together.

The second tenant deliberately uses the same organization ID: the tenant alone must keep the data
apart. Each company's people only hold grants in their own tenant. The test proves that every event
travels on its own tenant's subject, that each company's records are found only in its own scope
and that stock is booked only in the company's own warehouse."""
import base64
from datetime import date, datetime, timedelta, timezone
import json
import os
import subprocess
import sys
from urllib.parse import urlencode
from uuid import uuid4

from delivery import broker_probe, eventually
from identity_fixture import ORGANIZATION, SECOND_TENANT, TENANT, second_tenant, token
from machine_builder import MACHINE, SEED, command, each, pick, seed_master_data
from order_purchasing import INVENTORY, PROCUREMENT, call
from sales_confirmation import js_query
from sales_drafts import ORDERS, ORIGIN as SALES
from smoke import base as MASTER_DATA, env, mongo_eval, wait_until_ready

COMPOSE = ["docker", "compose", "-f", "compose.yaml", "-f", "compose.delivery.yaml", "-f", "compose.inventory.yaml"]
STEWARD, SELLER, BUYER = "synthetic-mb-steward", "synthetic-mb-sales", "synthetic-order-buyer"
RECEIVER, SHIPPER = "synthetic-goods-receiver", "synthetic-shipper"
ORDERED = 2


class Company:
    def __init__(self, name, tenant, person, seeder):
        self.name, self.tenant, self.person, self.seeder = name, tenant, person, seeder
        self.scope = (tenant, ORGANIZATION)

    def call(self, origin, path, body=None, role=BUYER):
        return call(path, body, origin=origin, subject=self.person(role), scope=self.scope)

    def get(self, origin, path, role, expected=200):
        status, _, body = self.call(origin, path, role=role)
        assert status == expected, (self.name, path, status, body)
        return body


FIRST = Company("first", TENANT, lambda subject: subject, "synthetic-seed-machine-builder")
SECOND = Company("second", SECOND_TENANT, second_tenant, "synthetic-seed-second-builder")
COMPANIES = (FIRST, SECOND)


def seed(company):
    """The machine-builder data set in the company's tenant (idempotent); its partners and articles."""
    result = subprocess.run(
        [sys.executable, str(SEED), "--base-url", MASTER_DATA, "--tenant", company.tenant,
         "--organization", ORGANIZATION, "--profile", "machine-builder", "--json"],
        env={**os.environ, "NABS_SEED_TOKEN": token(subject=company.seeder)},
        capture_output=True, text=True, timeout=600, check=False)
    assert result.returncode == 0, (company.name, result.stderr)
    data = seed_master_data.generate("machine-builder")
    return ({partner["code"]: partner for partner in data["partners"]},
            {article["sku"]: article for article in data["articles"]})


def partner(company, code):
    after = None
    while True:
        query = {"limit": 50, **({"after": after} if after else {})}
        page = company.get(MASTER_DATA, f"/v1/partners?{urlencode(query)}", STEWARD)
        for row in page["items"]:
            if row["code"] == code:
                return row
        after = page["next_after"]
        assert after, (company.name, code)


def prepare(company):
    partners, articles = seed(company)
    company.customer = partner(company, pick(partners, "customer"))
    company.supplier = partner(company, pick(partners, "supplier", "structural"))
    article = company.get(MASTER_DATA, f"/v1/articles:find-by-sku?sku={MACHINE}", STEWARD)
    facts = {key: articles[MACHINE][key] for key in ("kind", "sales_price", "purchase_price")}
    status, _, article = company.call(MASTER_DATA, f"/v1/articles/{article['id']}/set-commercial", {
        "expected_revision": article["revision"], **facts,
        "preferred_supplier": {"partner_id": company.supplier["id"], "lead_time_days": 14}}, role=STEWARD)
    assert status == 200, (company.name, status, article)


def second_warehouse():
    """The second company's one warehouse. These workers are configured for the first company, so
    they serve another one only once a person has created a warehouse there."""
    subprocess.run([*COMPOSE, "exec", "-T", "inventory", "/usr/local/bin/inventory", "provision-warehouse"],
                   check=True, timeout=60)
    admin = "synthetic-warehouse-admin"
    status, _, body = SECOND.call(INVENTORY, "/v1/inventory/warehouses",
                                  {"code": "MAIN", "name": "Second company warehouse"}, role=admin)
    if status == 201:
        return body["id"]
    assert status == 409, (status, body)
    page = SECOND.get(INVENTORY, "/v1/inventory/warehouses?limit=50", admin)
    [row] = [row for row in page["rows"] if row["code"] == "MAIN"]
    return row["id"]


def check_producers():
    """An event is evidence of its company because nobody but its owner can publish it: Sales and
    Procurement accept a command only from a person with a grant in the company, and the broker
    accepts their events only from their own relays."""
    unknown = str(uuid4())
    draft = {"id": str(uuid4()), "offer": {"customer_id": SECOND.customer["id"],
                                            "lines": [{"sku": MACHINE, "quantity": each(1)}]}}
    for origin, path, body, role in (
        (SALES, "/v1/sales/quotations", draft, SELLER),
        (PROCUREMENT, "/v1/procurement/reorder-purchase-orders", command(), BUYER),
    ):
        status, _, _ = call(path, body, origin=origin, subject=SECOND.person(role), scope=(SECOND.tenant, unknown))
        assert status in (403, 404), (path, status)
    subjects = [f"v1.business.{SECOND.tenant}.{name}" for name in (
        "sales.event.order.confirmed.v2", "sales.event.order.changed.v1", "sales.event.order.cancelled.v1",
        "procurement.event.purchase-order.issued.v1", "procurement.event.purchase-order.cancelled.v1")]
    for user, secret, own in (
        ("sales_relay", "SALES_RELAY", "sales."), ("procurement_relay", "PROCUREMENT_RELAY", "procurement."),
        ("sales_inventory", "SALES_INVENTORY", None), ("procurement_inventory", "PROCUREMENT", None),
        ("inventory_sales", "INVENTORY", None), ("inventory_relay", "INVENTORY_RELAY", None),
        ("article_relay", "RELAY", None), ("article_replay", "REPLAY", None),
        ("article_receipts", "RECEIPTS", None), ("article_config_reader", "CONFIG_READER", None),
        ("platform_diagnostics", "DIAGNOSTICS", None),
    ):
        foreign = [subject for subject in subjects if not own or f".{own}event." not in subject]
        output = broker_probe(COMPOSE, user, env[f"DEV_NATS_{secret}_PASSWORD"],
                              [part for subject in foreign for part in (f"PUB {subject} 2", "{}")])
        denied = [line for line in output.splitlines() if "Permissions Violation" in line]
        assert all(any(subject in line for line in denied) for subject in foreign), (user, denied)


def inventory_db(code):
    return mongo_eval(COMPOSE, f"""const d = db.getSiblingDB("inventory");
        const scope = {{tenantId: "{SECOND.tenant}", organizationId: "{ORGANIZATION}"}};
        {code}""")


def issued_event(company):
    """The company's last issued purchase order as JetStream keeps it: its sequence and message ID."""
    subject = f"v1.business.{company.tenant}.procurement.event.purchase-order.issued.v1"
    message = js_query("MSG.GET", {"last_by_subj": subject})["message"]
    event = json.loads(base64.b64decode(message["data"]))
    assert event["payload"]["purchaseOrderId"] == company.purchase_order, event
    return {"order": company.purchase_order, "message": event["messageId"],
            "place": f"NABS_BUSINESS_EVENTS_V1:{message['seq']}"}


def record_of(event):
    """What Inventory keeps of a purchase order, and how often it applied its issue."""
    return inventory_db(f"""const row = d.purchase_order_receipts.findOne(
            {{_id: {{...scope, purchaseOrderId: "{event['order']}"}}}});
        print(JSON.stringify({{state: row?.state, lines: row?.lines?.length,
            applied: d.purchase_order_inbox.countDocuments({{"_id.messageId": "{event['message']}"}}),
            aside: d.purchase_order_quarantine.countDocuments({{_id: "{event['place']}"}})}}));""")


def recovered_after_update(company):
    """Older releases put the purchase orders of a company without a warehouse aside. A person then
    created the warehouse, cancelled the lost order and issued a replacement, or left it as it was.
    The worker applies what was put aside when it starts: once, and nothing cancelled comes back."""
    eventually(lambda: expected_in_inventory(company), f"{company.name} issued purchase order in Inventory")
    lost = issued_event(company)
    path = f"/v1/procurement/order-purchase-orders/{company.purchase_order}"
    revision = company.get(PROCUREMENT, path, BUYER)["revision"]
    status, _, cancelled = company.call(PROCUREMENT, f"{path}/cancellation", command(
        expected_revision=revision, reason="Never arrived in goods receipt"))
    assert status == 200 and cancelled["state"] == "cancelled", (status, cancelled)
    eventually(lambda: record_of(lost)["state"] == "cancelled", "cancellation in Inventory")
    purchase(company)  # The replacement.
    assert company.purchase_order != lost["order"]
    eventually(lambda: expected_in_inventory(company), f"{company.name} replacement in Inventory")
    waiting = issued_event(company)
    # As the older release left it: the cancellation kept a record without lines, the replacement
    # of a second lost order would have none at all.
    aside = f"""for (const [order, message, place] of {json.dumps(
        [[event['order'], event['message'], event['place']] for event in (lost, waiting)])}) {{
            d.purchase_order_inbox.deleteOne({{"_id.messageId": message}});
            d.purchase_order_quarantine.insertOne({{_id: place, reason: "invalid-or-forbidden-envelope"}});
        }}"""
    inventory_db(aside + f"""
        d.purchase_order_receipts.updateOne({{_id: {{...scope, purchaseOrderId: "{lost['order']}"}}}},
            {{$set: {{lines: []}}}});
        d.purchase_order_receipts.deleteOne({{_id: {{...scope, purchaseOrderId: "{waiting['order']}"}}}});
        print(1);""")
    assert not expected_in_inventory(company)

    def restarted():
        subprocess.run([*COMPOSE, "restart", "inventory-purchase-worker"], check=True, timeout=60)
        eventually(lambda: not record_of(lost)["aside"] and not record_of(waiting)["aside"], "empty quarantine")
        assert record_of(lost) == {"state": "cancelled", "lines": 0, "applied": 1, "aside": 0}, record_of(lost)
        assert record_of(waiting) == {"state": "open", "lines": 1, "applied": 1, "aside": 0}, record_of(waiting)
        body = company.get(INVENTORY, f"/v1/inventory/purchase-orders/{waiting['order']}/receipts", RECEIVER)
        assert body["state"] == "open" and body["receipts"] == [], body
        company.get(INVENTORY, f"/v1/inventory/purchase-orders/{lost['order']}/receipts", RECEIVER, 404)

    restarted()
    # The worker stopped before it cleared the quarantine: the same events come once more.
    inventory_db(f"""d.purchase_order_quarantine.insertMany({json.dumps(
        [{'_id': event['place'], 'reason': 'invalid-or-forbidden-envelope'} for event in (lost, waiting)])});
        print(1);""")
    restarted()


def order(company):
    """Quotation for the machine, issued, accepted and converted into a confirmed order."""
    quote_id = str(uuid4())
    offer = {"customer_id": company.customer["id"], "lines": [{"sku": MACHINE, "quantity": each(ORDERED)}]}
    status, _, quote = company.call(SALES, "/v1/sales/quotations", {"id": quote_id, "offer": offer}, role=SELLER)
    assert status == 201, (company.name, status, quote)
    path = f"/v1/sales/quotations/{quote_id}"
    valid_until = (datetime.now(timezone.utc) + timedelta(days=14)).isoformat()
    for step, body in (("issue", {"expected_revision": 1, "valid_until": valid_until}),
                       ("accept", {"expected_revision": 2})):
        status, _, quote = company.call(SALES, f"{path}/{step}", body, role=SELLER)
        assert status == 200, (company.name, step, status, quote)
    due = (date.today() + timedelta(days=21)).isoformat()
    status, _, confirmed = company.call(SALES, f"{path}/conversion", command(
        expected_revision=3, delivery_date=due), role=SELLER)
    assert status == 201 and confirmed["status"] == "confirmed", (company.name, status, confirmed)
    company.number = confirmed["order_number"]
    company.order, [company.line] = confirmed["id"], [line["id"] for line in confirmed["lines"]]


def missing(company):
    status, _, body = company.call(PROCUREMENT, f"/v1/procurement/sales-orders/{company.order}/availability")
    parts = {part["sku"]: part for part in body["parts"]} if status == 200 else {}
    return parts.get(MACHINE)


def purchase(company):
    part = eventually(lambda: missing(company), f"{company.name} order reserved in Inventory")
    company.missing = int(part["missing"]["value"])
    assert 0 < company.missing <= ORDERED and part["reserved"] == each(ORDERED - company.missing), part
    drafts = f"/v1/procurement/sales-orders/{company.order}/purchase-orders"
    status, _, created = company.call(PROCUREMENT, drafts, command())
    assert status == 201 and created["unresolved"] == [], (company.name, status, created)
    [draft] = created["purchase_orders"]
    assert draft["supplier"]["id"] == company.supplier["id"], draft
    assert [(line["sku"], line["quantity"]) for line in draft["lines"]] == [(MACHINE, each(company.missing))]
    status, _, issued = company.call(PROCUREMENT, f"/v1/procurement/order-purchase-orders/"
                                     f"{draft['purchase_order_id']}/issue", command(expected_revision=1))
    assert status == 200 and issued["state"] == "issued", (company.name, issued)
    company.purchase_order, [company.purchase_line] = draft["purchase_order_id"], draft["lines"]


def expected_in_inventory(company):
    status, _, body = company.call(INVENTORY, f"/v1/inventory/purchase-orders/{company.purchase_order}/receipts",
                                   role=RECEIVER)
    assert status in (200, 404), (company.name, status, body)
    return status == 200


def receive(company):
    eventually(lambda: expected_in_inventory(company), f"{company.name} issued purchase order in Inventory")
    line = company.purchase_line
    status, _, receipt = company.call(
        INVENTORY, f"/v1/inventory/purchase-orders/{company.purchase_order}/receipts",
        command(lines=[{"line_id": line["line_id"], "quantity": each(company.missing)}]), role=RECEIVER)
    assert status == 201, (company.name, status, receipt)
    assert [(row["sales_order_id"], row["quantity"]) for row in receipt["allocations"]] == [
        (company.order, each(company.missing))], receipt


def purchase_state(company):
    body = company.get(PROCUREMENT, f"/v1/procurement/order-purchase-orders/{company.purchase_order}", BUYER)
    return body["state"] == "received"


def ship(company):
    eventually(lambda: purchase_state(company), f"{company.name} receipt in Procurement")
    path = f"/v1/inventory/sales-orders/{company.order}/shipments"
    lines = {line["line_id"]: line for line in company.get(INVENTORY, path, SHIPPER)["lines"]}
    assert lines[company.line]["ready"] == each(ORDERED), (company.name, lines)
    company.shipment = str(uuid4())
    line = {"line_id": company.line, "quantity": each(ORDERED)}
    # The machine builder scenario may have made the article serial-numbered.
    if lines[company.line].get("serial_numbered"):
        line["serial_numbers"] = [f"TT-{uuid4().hex[:12].upper()}" for _ in range(int(ORDERED))]
    status, _, shipped = company.call(INVENTORY, path, {"command_id": company.shipment, "lines": [line]},
                                      role=SHIPPER)
    assert status == 201 and shipped["delivery_note_number"].startswith("DN-"), (company.name, status, shipped)


def shipped(company):
    body = company.get(SALES, f"{ORDERS}/{company.order}", SELLER)
    fulfillment = body.get("fulfillment") or {}
    return fulfillment.get("status") == "shipped" and [
        row["shipment_id"] for row in fulfillment["shipments"]] == [company.shipment]


def last_event(company, domain, event):
    """The newest event of this type on the company's tenant subject, as stored by JetStream."""
    subject = f"v1.business.{company.tenant}.{domain}.event.{event}"
    message = js_query("MSG.GET", {"last_by_subj": subject})["message"]
    assert message["subject"] == subject, message
    return json.loads(base64.b64decode(message["data"]))


def check_events(company):
    """Every fact of the company's flow went out on its own tenant's subject."""
    for domain, event, identity in (
        ("sales", "order.confirmed.v2", lambda payload: payload["orderId"] == company.order),
        ("procurement", "purchase-order.issued.v1",
         lambda payload: payload["purchaseOrderId"] == company.purchase_order),
        ("inventory", "purchase-receipt.recorded.v1",
         lambda payload: payload["purchaseOrderId"] == company.purchase_order),
        ("inventory", "shipment.recorded.v1", lambda payload: payload["shipmentId"] == company.shipment),
    ):
        envelope = last_event(company, domain, event)
        assert (envelope["tenantId"], envelope["organizationId"]) == company.scope, (company.name, event)
        assert identity(envelope["payload"]), (company.name, event, envelope["payload"])


def check_isolation(company, other):
    """The other company's people find none of this company's records: another tenant's ID gets
    the same answer as an ID that does not exist. Stock stays apart."""
    unknown = str(uuid4())
    for origin, path, role in (
        (SALES, f"{ORDERS}/{{order}}", SELLER),
        (SALES, f"{ORDERS}/{{order}}/shipments/{{shipment}}/delivery-note", SHIPPER),
        (PROCUREMENT, "/v1/procurement/order-purchase-orders/{purchase_order}", BUYER),
        (INVENTORY, "/v1/inventory/purchase-orders/{purchase_order}/receipts", RECEIVER),
        (INVENTORY, "/v1/inventory/reservations/{order}/{line}", RECEIVER),
        (PROCUREMENT, "/v1/procurement/sales-orders/{order}/availability", BUYER),
        (INVENTORY, "/v1/inventory/sales-orders/{order}/shipments", SHIPPER),
    ):
        ids = {"order": company.order, "line": company.line, "shipment": company.shipment,
               "purchase_order": company.purchase_order}
        foreign = other.call(origin, path.format(**ids), role=role)
        missing = other.call(origin, path.format(**{key: unknown for key in ids}), role=role)
        assert foreign[0] == missing[0] and foreign[0] in (404, 422), (
            other.name, "sees", company.name, path, foreign[0], missing[0])
        answer = json.dumps(foreign[2], sort_keys=True)
        for value in ids.values():
            answer = answer.replace(value, unknown)
        assert answer == json.dumps(missing[2], sort_keys=True), (path, foreign[2], missing[2])
    for viewer in COMPANIES:
        stock = viewer.get(INVENTORY, f"/v1/inventory/article-stock?sku={MACHINE}", SHIPPER)
        warehouses = {row["warehouse_id"] for row in stock["warehouses"]}
        waiting = {entry["sales_order_id"] for row in stock["warehouses"] for entry in row["orders"]}
        assert other.order not in waiting or viewer is other, (viewer.name, waiting)
        if viewer is SECOND:
            assert warehouses == {SECOND.warehouse}, warehouses
        else:
            assert SECOND.warehouse not in warehouses, warehouses
    reservation = company.get(INVENTORY, f"/v1/inventory/reservations/{company.order}/{company.line}", RECEIVER)
    if company is SECOND:
        assert reservation["warehouse_id"] == SECOND.warehouse, reservation
    else:
        assert reservation["warehouse_id"] != SECOND.warehouse, reservation


def directory(company, number):
    """The company's orders with this number, through the order search."""
    page = company.get(SALES, f"/v1/sales/order-directory?order_number={number}", SELLER)
    return [item["order"]["id"] for item in page["items"]]


def check_numbers():
    """Each tenant numbers its own orders from SO-00000001; a number never resolves across tenants."""
    assert SECOND.number == "SO-00000001", SECOND.number
    assert directory(SECOND, "SO-00000001") == [SECOND.order]
    first = directory(FIRST, "SO-00000001")
    assert len(first) == 1 and SECOND.order not in first, first
    assert directory(FIRST, FIRST.number) == [FIRST.order]
    if FIRST.number != SECOND.number:
        assert directory(SECOND, FIRST.number) == [], FIRST.number


def main():
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Run the two-tenant scenario against a fresh, explicitly named test stack")
    for origin in (MASTER_DATA, SALES, PROCUREMENT, INVENTORY):
        wait_until_ready(origin)
    SECOND.warehouse = second_warehouse()
    for step in (prepare, order, purchase, receive, ship):
        for company in COMPANIES:
            step(company)
        if step is prepare:
            check_producers()
        if step is purchase:
            recovered_after_update(SECOND)
    for company in COMPANIES:
        eventually(lambda: shipped(company), f"{company.name} shipment in Sales")
    assert FIRST.order != SECOND.order and FIRST.purchase_order != SECOND.purchase_order
    for company, other in ((FIRST, SECOND), (SECOND, FIRST)):
        check_events(company)
        check_isolation(company, other)
    check_numbers()
    print("Two tenants side by side: quotation → order → purchase → receipt → shipment, "
          "events on their own tenant subjects, numbers per tenant, no data across tenants")


if __name__ == "__main__":
    main()
