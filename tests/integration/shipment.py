"""Ship a confirmed Sales order partly and then completely, against the running Sales, Inventory,
Master Data and Procurement owners: only reserved stock ships, physical stock is booked out, Sales
learns shipped and open quantities and prints a delivery note per shipment."""
from datetime import date, timedelta
import json
import os
from urllib.error import HTTPError
from urllib.request import Request, urlopen
from uuid import uuid4

from delivery import eventually
from goods_receipt import SKU, each, expected_in_inventory, order_due
from identity_fixture import ORGANIZATION, TENANT, token
from order_purchasing import INVENTORY, PROCUREMENT, call, price, set_commercial, supplier
from sales_drafts import ORDERS, ORIGIN as SALES
from smoke import is_problem, printed, request, wait_until_ready


SHIPPER = "synthetic-shipper"


def inventory(path, command=None, **options):
    return call(path, command, origin=INVENTORY, subject=options.pop("subject", SHIPPER), **options)


def ship(order_id, lines, command_id=None, **options):
    command = {"command_id": command_id or str(uuid4()),
               "lines": [{"line_id": line_id, "quantity": each(quantity)} for line_id, quantity in lines]}
    return inventory(f"/v1/inventory/sales-orders/{order_id}/shipments", command, **options)


def shippable(order_id):
    status, _, body = inventory(f"/v1/inventory/sales-orders/{order_id}/shipments")
    assert status == 200, (status, body)
    [line] = body["lines"]
    return body, line


def in_stock(warehouse_id):
    status, _, article = inventory(f"/v1/inventory/article-stock?sku={SKU}&product_revision=A")
    assert status == 200, article
    [row] = [row for row in article["warehouses"] if row["warehouse_id"] == warehouse_id]
    return row["in_stock"]


def sales_order(order_id, status_wanted, shipments):
    status, _, order = request(f"{ORDERS}/{order_id}", origin=SALES)
    assert status == 200, (status, order)
    fulfillment = order.get("fulfillment")
    if fulfillment and fulfillment["status"] == status_wanted and len(fulfillment["shipments"]) == shipments:
        return order
    return None


def delivery_note(order_id, shipment_id, subject=SHIPPER, paper="delivery-note"):
    headers = {"Authorization": f"Bearer {token(subject=subject)}", "X-Nabs-Tenant": TENANT,
               "X-Nabs-Organization": ORGANIZATION}
    req = Request(f"{SALES}{ORDERS}/{order_id}/shipments/{shipment_id}/{paper}", headers=headers)
    try:
        response = urlopen(req, timeout=7)
    except HTTPError as error:
        response = error
    with response:
        return response.status, response.headers, response.read()


def main():
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Run shipments against a fresh, explicitly named test stack")
    for origin in (PROCUREMENT, INVENTORY, SALES):
        wait_until_ready(origin)
    status, _, partners = request("/v1/partners?role=customer&after=BZ")
    assert status == 200
    atlas = next(row["id"] for row in partners["items"] if row["code"] == "CUS-ATLAS")
    works = supplier("Synthetic Shipment Works")
    set_commercial(SKU, kind="machine", purchase_price=price("2400"),
                   preferred_supplier={"partner_id": works["id"], "lead_time_days": 14})

    # An order due before every other waiting order gets the next goods first.
    due = (date.today() + timedelta(days=3)).isoformat()
    order = order_due(atlas, 3, due)
    line_id = order["lines"][0]["id"]
    eventually(lambda: inventory(f"/v1/inventory/sales-orders/{order['id']}/shipments")[0] == 200,
               "confirmed order in Inventory")
    body, line = shippable(order["id"])
    assert body["shipments"] == [] and line["line_id"] == line_id, body
    assert (line["ordered"], line["shipped"], line["ready"]) == (each(3), each(0), each(0)), line

    # Nothing is reserved yet: nothing ships. Deny by default.
    assert ship(order["id"], [(line_id, 1)])[0] == 422
    assert ship(order["id"], [(line_id, 1)], bearer=None)[0] == 401
    status, headers, problem = ship(order["id"], [(line_id, 1)], subject="synthetic-goods-receiver")
    assert status == 403 and headers["Content-Type"] == "application/problem+json" and is_problem(problem, 403)
    assert inventory(f"/v1/inventory/sales-orders/{order['id']}/shipments",
                     {"command_id": str(uuid4()), "lines": [{"line_id": line_id, "quantity": each(1)}],
                      "tenant_id": TENANT})[0] == 400
    assert ship(str(uuid4()), [(line_id, 1)])[0] == 404

    # Buy the machines and receive two of three: they go to this order first.
    status, _, created = call(f"/v1/procurement/sales-orders/{order['id']}/purchase-orders",
                              {"command_id": str(uuid4())})
    assert status == 201, created
    [draft] = created["purchase_orders"]
    [po_line] = draft["lines"]
    path = f"/v1/procurement/order-purchase-orders/{draft['purchase_order_id']}"
    status, _, issued = call(path + "/issue", {"command_id": str(uuid4()), "expected_revision": 1})
    assert status == 200, issued
    eventually(lambda: expected_in_inventory(draft["purchase_order_id"]), "issued order in Inventory")
    receipts = f"/v1/inventory/purchase-orders/{draft['purchase_order_id']}/receipts"
    receive = {"command_id": str(uuid4()), "lines": [{"line_id": po_line["line_id"], "quantity": each(2)}]}
    status, _, receipt = call(receipts, receive, origin=INVENTORY, subject="synthetic-goods-receiver")
    assert status == 201, receipt
    assert receipt["allocations"][0]["sales_order_id"] == order["id"], receipt
    _, line = shippable(order["id"])
    assert (line["ready"], line["outstanding"]) == (each(2), each(1)), line

    # Partial shipment: one of the two ready machines leaves; stock is booked out.
    status, _, article = inventory(f"/v1/inventory/article-stock?sku={SKU}&product_revision=A")
    [warehouse] = [row for row in article["warehouses"]
                   if any(waiting["sales_order_id"] == order["id"] for waiting in row["orders"])]
    before = warehouse["in_stock"]
    assert ship(order["id"], [(line_id, 3)])[0] == 422
    assert ship(order["id"], [(str(uuid4()), 1)])[0] == 422
    first_id = str(uuid4())
    status, _, first = ship(order["id"], [(line_id, 1)], first_id)
    assert status == 201, (status, first)
    assert first["delivery_note_number"].startswith("DN-") and first["sales_order_id"] == order["id"]
    assert [(row["quantity"], row["shipped_total"], row["ordered"]) for row in first["lines"]] == [
        (each(1), each(1), each(3))]
    status, _, replay = ship(order["id"], [(line_id, 1)], first_id)
    assert status == 200 and replay == first, replay
    assert ship(order["id"], [(line_id, 2)], first_id)[0] == 409
    if before is not None:
        assert in_stock(warehouse["warehouse_id"]) == each(int(before["value"]) - 1)
    _, line = shippable(order["id"])
    assert (line["shipped"], line["ready"], line["outstanding"]) == (each(1), each(1), each(1)), line
    status, _, coverage = request(f"/v1/inventory/sales-orders/{order['id']}/stock-coverage", origin=INVENTORY)
    assert status == 200 and coverage["lines"][0]["needed"] == each(2), coverage

    # Sales learns the shipment: shipped and open per line, no more changes.
    partly = eventually(lambda: sales_order(order["id"], "partly_shipped", 1), "partial shipment in Sales")
    assert partly["fulfillment"]["lines"] == [
        {"line_id": line_id, "ordered": each(3), "shipped": each(1), "open": each(2)}]
    assert partly["fulfillment"]["shipments"][0]["delivery_note_number"] == first["delivery_note_number"]
    change = {"command_id": str(uuid4()), "expected_revision": partly["revision"],
              "lines": [{"id": line_id, "quantity": each(2)}]}
    assert request(f"{ORDERS}/{order['id']}/change", json.dumps(change).encode(), origin=SALES)[0] == 422
    cancel = {"command_id": str(uuid4()), "expected_revision": partly["revision"], "reason": "Too late"}
    assert request(f"{ORDERS}/{order['id']}/cancellation", json.dumps(cancel).encode(), origin=SALES)[0] == 422

    # The customer no longer wants one of the two open machines: the open rest shrinks, never below
    # what shipped, and Inventory stops waiting for the cancelled machine.
    remainder = f"{ORDERS}/{order['id']}/remainder-cancellation"
    below = {"command_id": str(uuid4()), "expected_revision": partly["revision"], "reason": "Fewer machines",
             "lines": [{"id": line_id, "quantity": each(0)}]}
    assert request(remainder, json.dumps(below).encode(), origin=SALES)[0] == 422
    reduce = {"command_id": str(uuid4()), "expected_revision": partly["revision"], "reason": "Fewer machines",
              "lines": [{"id": line_id, "quantity": each(2)}]}
    status, _, reduced = request(remainder, json.dumps(reduce).encode(), origin=SALES)
    assert status == 200 and reduced["revision"] == partly["revision"] + 1, (status, reduced)
    assert reduced["lines"][0]["quantity"] == each(2), reduced
    assert [(row["line_id"], row["from"], row["to"]) for row in reduced["reductions"][0]["lines"]] == [
        (line_id, each(3), each(2))], reduced
    removed = reduced["reductions"][0]["lines"][0]
    assert (removed["sku"], removed["name"]) == (reduced["lines"][0]["sku"], reduced["lines"][0]["name"]), reduced
    status, _, replay = request(remainder, json.dumps(reduce).encode(), origin=SALES)
    assert status == 200 and replay["revision"] == reduced["revision"], (status, replay)
    status, _, denied = request(remainder, json.dumps({**reduce, "command_id": str(uuid4())}).encode(),
                                origin=SALES, bearer=token(subject=SHIPPER))
    assert status == 403 and is_problem(denied, 403), (status, denied)

    def reduced_in_inventory():
        _, line = shippable(order["id"])
        return line if line["ordered"] == each(2) else None

    line = eventually(reduced_in_inventory, "reduced order in Inventory")
    assert (line["shipped"], line["ready"], line["outstanding"]) == (each(1), each(1), each(0)), line

    status, headers, pdf = delivery_note(order["id"], first_id)
    assert status == 200 and headers["Content-Type"] == "application/pdf", status
    assert headers["Content-Disposition"] == f'inline; filename="{first["delivery_note_number"]}.pdf"'
    assert pdf.startswith(b"%PDF-") and f'({first["delivery_note_number"]})'.encode() in pdf
    assert printed("Teillieferung: Die offenen Mengen folgen mit einer späteren Lieferung.") in pdf
    assert delivery_note(order["id"], first_id)[2] == pdf
    assert delivery_note(order["id"], str(uuid4()))[0] == 404
    assert delivery_note(order["id"], first_id, subject="synthetic-goods-receiver")[0] == 403
    status, headers, label = delivery_note(order["id"], first_id, paper="label")
    assert status == 200 and headers["Content-Type"] == "application/pdf", status
    assert headers["Cache-Control"] == "no-store"
    assert f'({first["delivery_note_number"]})'.encode() in label and b"(SO-" in label
    assert delivery_note(order["id"], str(uuid4()), paper="label")[0] == 404
    assert delivery_note(order["id"], first_id, subject="synthetic-goods-receiver", paper="label")[0] == 403

    # The last machine arrives; the one still wanted ships and completes the order.
    rest = {"command_id": str(uuid4()), "lines": [{"line_id": po_line["line_id"], "quantity": each(1)}]}
    assert call(receipts, rest, origin=INVENTORY, subject="synthetic-goods-receiver")[0] == 201
    second_id = str(uuid4())
    assert ship(order["id"], [(line_id, 2)])[0] == 422
    status, _, second = ship(order["id"], [(line_id, 1)], second_id)
    assert status == 201, (status, second)
    assert second["delivery_note_number"] > first["delivery_note_number"]
    assert second["lines"][0]["shipped_total"] == each(2)
    body, line = shippable(order["id"])
    assert (line["shipped"], line["ready"], line["outstanding"]) == (each(2), each(0), each(0)), line
    assert [row["shipment_id"] for row in body["shipments"]] == [first_id, second_id]
    assert ship(order["id"], [(line_id, 1)])[0] == 422
    shipped = eventually(lambda: sales_order(order["id"], "shipped", 2), "complete shipment in Sales")
    assert shipped["fulfillment"]["lines"][0]["open"] == each(0)
    # The order is found by either of its delivery notes.
    for note in (first, second):
        found = request(f"/v1/sales/order-directory?delivery_note_number={note['delivery_note_number']}",
                        origin=SALES)[2]["items"]
        assert [row["order"]["id"] for row in found] == [order["id"]]
    status, _, pdf = delivery_note(order["id"], second_id)
    assert status == 200 and printed("Mit dieser Lieferung ist Ihr Auftrag vollständig geliefert.") in pdf
    print("Shipment checks passed")


if __name__ == "__main__":
    main()
