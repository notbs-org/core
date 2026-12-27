"""Goal 3 end to end: a small bookstore, the test that nothing in the services is made for machines.

The bookstore demo company (tools/seed/bookstore.py) is loaded into its own tenant, twice; the
second run changes nothing. Its short history fills the customer and supplier files: the reading
club's order is invoiced and paid, one purchase order at the wholesaler is overdue. Then its two
people work through the public APIs: the back room adds a new book and a new pen (ISBN, author and
publisher are class attributes of the book; the pen has colour and brand, no ISBN), reorders everything below its minimum in one purchase order from the
wholesaler, receives it in two deliveries onto shelves and moves a copy between shelves; the sales
floor finds the book by ISBN and author, reserves copies for a customer and hands them over from a
shelf. Physical, reserved and available stock and the pieces per shelf are checked after every
step, and every command is submitted twice. Own assembly stays off.

Runs on the joined stack after machine_builder.py."""
import json
import os
import subprocess
import sys
import time
from datetime import date, datetime, timedelta, timezone
from decimal import Decimal
from urllib.parse import urlencode
from uuid import uuid4

from delivery import eventually
from identity_fixture import (BACK_ROOM, BOOKSELLER, BOOKSTORE_TENANT, DEMO_SEED_SUBJECT, ORGANIZATION,
                              token)
from machine_builder import SEED
from order_purchasing import COMPOSE, INVENTORY, PROCUREMENT
from sales_drafts import MANUFACTURING, ORIGIN as SALES
from smoke import base as MASTER_DATA, is_problem, request, wait_until_ready

sys.path.insert(0, str(SEED.parent))
import bookstore  # noqa: E402

SCOPE = (BOOKSTORE_TENANT, ORGANIZATION)


def call(origin, path, body=None, *, subject, method=None):
    payload = json.dumps(body).encode() if body is not None else None
    return request(path, payload, bearer=token(subject=subject), scope=SCOPE, origin=origin, method=method)


def back_room(origin, path, body=None, method=None):
    return call(origin, path, body, subject=BACK_ROOM, method=method)


def floor(origin, path, body=None, method=None):
    return call(origin, path, body, subject=BOOKSELLER, method=method)


def each(value):
    return {"value": str(value), "unit": "EA"}


def twice(send, expected=201):
    """Submit a command, then the very same command again: the repeat changes nothing."""
    status, _, first = send()
    assert status == expected, (status, first)
    status, _, again = send()
    assert status == (200 if expected == 201 else expected), (status, again)
    return first, again


def load_company():
    """The seed into an empty company, then again: the second run reports it as loaded."""
    bearer = token(subject=DEMO_SEED_SUBJECT, exp=int(time.time()) + 3600)

    def run():
        result = subprocess.run(
            [sys.executable, str(SEED), "--base-url", MASTER_DATA, "--inventory-url", INVENTORY,
             "--sales-url", SALES, "--procurement-url", PROCUREMENT,
             "--manufacturing-url", MANUFACTURING, "--tenant", BOOKSTORE_TENANT, "--organization", ORGANIZATION,
             "--profile", "bookstore", "--into-empty-company", "--json"],
            env={**os.environ, "NABS_SEED_TOKEN": bearer}, capture_output=True, text=True, timeout=600,
            check=False)
        assert result.returncode == 0, result.stderr[-3000:]
        return json.loads(result.stdout)
    first = run()
    assert first["state"] == "loaded" and first["goods"] == 13 and first["machine"] == 0, first
    assert first["shop"]["classes"] == 2 and first["shop"]["shelves"] == 5, first
    again = run()
    assert again["state"] == "already_loaded", again
    return first


def partner_files():
    """What the customer and supplier files (GET /v1/workspace/partners/{id}/file) are made of, read
    from the owners' lists the Workspace reads: the reading club's revenue and timeline, and the
    wholesaler's overdue purchase order and late delivery."""
    seed = lambda origin, path: call(origin, path, subject=DEMO_SEED_SUBJECT)
    status, _, partners = back_room(MASTER_DATA, "/v1/partners?limit=50")
    assert status == 200, (status, partners)
    ids = {partner["code"]: partner["id"] for partner in partners["items"]}
    status, _, invoices = seed(SALES, f"/v1/sales/invoices?customer_id={ids['K-10006']}")
    assert status == 200 and [item["status"] for item in invoices["items"]] == ["paid"], (status, invoices)
    # Three copies at 25.00 incl. 7 % VAT.
    amounts = [Decimal(invoices["items"][0][key]["amount"]) for key in ("net", "total")]
    assert amounts == [Decimal("70.09"), 75], invoices
    status, _, orders = seed(SALES, f"/v1/sales/order-directory/combined?customer_id={ids['K-10006']}")
    assert status == 200 and len(orders["items"]) == 1, (status, orders)
    status, _, invoices = seed(SALES, "/v1/sales/invoices?limit=50")
    assert sorted(item["status"] for item in invoices["items"]) == ["open", "paid", "partly_paid"], invoices
    wanted = ["issued", "issued", "partly_received", "received", "received"]

    def purchases():
        # The partial receipt reaches Procurement as an event, a moment after the seed.
        status, _, page = seed(PROCUREMENT, f"/v1/procurement/order-purchase-orders?supplier_id={ids[bookstore.WHOLESALER]}")
        assert status == 200, (status, page)
        return page if sorted(item["state"] for item in page["items"]) == wanted else None
    purchases = eventually(purchases, "the wholesaler's purchase orders in their states")
    day = lambda offset: (datetime.now(timezone.utc).date() + timedelta(days=offset)).isoformat()
    overdue = [item["confirmation"]["delivery_date"] for item in purchases["items"] if item["overdue"]]
    assert overdue == [day(-5)], purchases
    # One of the two received orders came after its confirmed date: delivery reliability is 1 of 2.
    received = sorted(item["confirmation"]["delivery_date"] for item in purchases["items"]
                      if item["state"] == "received")
    assert received == [day(-19), day(-3)], purchases
    status, _, bills = seed(PROCUREMENT, f"/v1/procurement/supplier-invoices?supplier_id={ids[bookstore.WHOLESALER]}")
    assert status == 200 and sorted(item["status"] for item in bills["items"]) == ["exception", "paid"], bills


def stock(sku):
    """Physical, reserved and available pieces and the pieces per shelf code (None: on no shelf)."""
    status, _, body = floor(INVENTORY, f"/v1/inventory/article-stock?{urlencode({'sku': sku})}")
    if status == 404:
        return {"in_stock": 0, "reserved": 0, "available": 0, "shelves": {}}
    assert status == 200 and len(body["warehouses"]) == 1, (status, body)
    [row] = body["warehouses"]
    count = lambda quantity: int(quantity["value"])
    shelves = {shelf["code"]: count(shelf["quantity"]) for shelf in row["shelves"]}
    if count(row["unshelved"]):
        shelves[None] = count(row["unshelved"])
    assert sum(shelves.values()) == count(row["in_stock"]), row
    return {"in_stock": count(row["in_stock"]), "reserved": count(row["reserved"]),
            "available": count(row["available"]), "shelves": shelves}


def expect(sku, in_stock, reserved, available, shelves):
    found = stock(sku)
    wanted = {"in_stock": in_stock, "reserved": reserved, "available": available, "shelves": shelves}
    assert found == wanted, (sku, found, wanted)


def article(sku):
    status, _, body = back_room(MASTER_DATA, f"/v1/articles:find-by-sku?{urlencode({'sku': sku})}")
    assert status == 200, (status, body)
    return body


def new_article(sku, name, vat, minimum, purchase, sales, supplier):
    status, _, created = back_room(MASTER_DATA, "/v1/articles:register", {"sku": sku, "name": name})
    assert status == 201, (status, created)
    price = lambda amount: {"amount": amount, "currency": "EUR", "per": {"value": "1", "unit": "EA"}}
    facts = {"expected_revision": created["revision"], "kind": "goods", "purchase_price": price(purchase),
             "sales_price": price(sales), "minimum_stock": each(minimum), "vat_percent": vat,
             "preferred_supplier": {"partner_id": supplier, "lead_time_days": 2}}
    status, _, body = back_room(MASTER_DATA, f"/v1/articles/{created['id']}/set-commercial", facts)
    assert status in (200, 204), (status, body)
    return created


def classify(created, class_key, values):
    attribute = lambda key: bookstore.uuid("attribute", key)
    body = {"class_id": bookstore.uuid("class", class_key), "class_revision": 1, "values": [
        {"attribute_id": attribute(key), "nominal": {"type": "text", "value": value}} for key, value in values]}
    path = f"/v1/articles/{created['id']}/classification/revisions/1"
    status, _, saved = back_room(MASTER_DATA, path, body, method="PUT")
    assert status == 201, (status, saved)
    if class_key == "book":
        # A book needs its ISBN, author and publisher.
        status, _, refused = back_room(MASTER_DATA, f"/v1/articles/{created['id']}/classification/revisions/2", {
            **body, "values": body["values"][1:]}, method="PUT")
        assert status == 422, (status, refused)


def found(query):
    status, _, body = floor(MASTER_DATA, "/v1/articles:search-page", {"query": query, "limit": 10})
    assert status == 200, (status, body)
    return [item["sku"] for item in body["items"]]


def shelves():
    status, _, page = back_room(INVENTORY, "/v1/inventory/warehouses?limit=5")
    assert status == 200 and len(page["rows"]) == 1, (status, page)
    assert page["rows"][0]["primary"] is True, page
    warehouse = page["rows"][0]["id"]
    status, _, body = back_room(INVENTORY, f"/v1/inventory/warehouses/{warehouse}/shelves")
    assert status == 200, (status, body)
    return warehouse, {shelf["code"]: shelf for shelf in body["shelves"]}


def move(sku, source, target, pieces, ids):
    body = {"command_id": str(uuid4()), "sku": sku, "quantity": each(pieces)}
    if source:
        body["from_location_id"] = ids[source]
    if target:
        body["to_location_id"] = ids[target]
    return body


def nothing_of_manufacturing(skus):
    status, _, settings = back_room(MANUFACTURING, "/v1/manufacturing/settings")
    # The seed switched it off; without that a company that never chose keeps manufacturing in view.
    assert status == 200 and settings["assembly"] is False and not settings["released_boms"], settings
    assert settings["revision"] == 1, settings
    status, _, answer = back_room(MANUFACTURING, f"/v1/manufacturing/assemblable-articles?{urlencode({'skus': ','.join(skus)})}")
    assert status == 200 and not any(item["assemblable"] for item in answer["items"]), answer


def reorder_rows(skus):
    status, _, proposal = back_room(PROCUREMENT, "/v1/procurement/reorder-proposal")
    assert status == 200, (status, proposal)
    return {row["sku"]: int(row["reorder"]["value"]) for row in proposal["articles"] if row["sku"] in skus}, proposal


def main():
    for origin in (MASTER_DATA, SALES, PROCUREMENT, INVENTORY, MANUFACTURING):
        wait_until_ready(origin)
    # An installation creates the indexes of the movement list before Inventory starts.
    subprocess.run([*COMPOSE, "exec", "-T", "inventory", "/usr/local/bin/inventory", "provision-warehouse"],
                   check=True, timeout=60)
    load_company()
    partner_files()
    suffix = uuid4().hex[:6].upper()
    book_sku, pen_sku = f"BUCH-T{suffix}", f"SW-T{suffix}"
    isbn = bookstore.isbn(f"978-3-00-{int(suffix, 16) % 1000000:06d}")
    author = f"Testautorin {suffix.lower()}"
    warehouse, by_code = shelves()
    ids = {code: shelf["location_id"] for code, shelf in by_code.items()}
    assert {"VR-ROMANE", "VR-KASSE", "LAGER"} <= set(ids), by_code
    # The seed's opening stock lies on its shelves.
    assert {item["sku"]: int(item["quantity"]["value"]) for item in by_code["VR-KASSE"]["articles"]} == {
        "GS-3001": 30, "SW-2001": 24, "SW-2002": 4, "SW-2003": 3}, by_code["VR-KASSE"]

    # 1. The back room adds a book and a pen; the book has ISBN, author and publisher, the pen none
    # of these but a colour and a brand. Both come from the wholesaler.
    status, _, partners = back_room(MASTER_DATA, "/v1/partners?limit=50")
    wholesaler = next(p for p in partners["items"] if p["code"] == bookstore.WHOLESALER)["id"]
    book = new_article(book_sku, f"Testroman {suffix}", "7", 3, "9", "14.9", wholesaler)
    pen = new_article(pen_sku, f"Bleistift HB {suffix}", "19", 5, "0.4", "1.2", wholesaler)
    classify(book, "book", [("isbn", isbn), ("author", author), ("publisher", "Verlag Lindenblatt")])
    classify(pen, "stationery", [("colour", "Grün"), ("brand", "Schreibgut")])
    # The sales floor finds the book by its ISBN and by its author, as it finds any article by name.
    assert found(isbn)[:1] == [book_sku], found(isbn)
    assert book_sku in found(author) and pen_sku not in found(author)
    assert found("Kranich") and set(found("Kranich")) <= {"BUCH-1003", "BUCH-1004", "BUCH-1008"}
    expect(book_sku, 0, 0, 0, {})
    nothing_of_manufacturing([book_sku, pen_sku, "BUCH-1001"])

    # 2. Below the minimum: both are proposed for reordering, with the seed's articles that are low,
    # in one purchase order from the wholesaler with several lines.
    rows, proposal = reorder_rows({book_sku, pen_sku})
    assert rows == {book_sku: 3, pen_sku: 5}, rows
    [wholesale] = [order for order in proposal["purchase_orders"] if order["supplier"]["id"] == wholesaler]
    skus = {line["sku"] for line in wholesale["lines"]}
    # The seed's books below their minimum are on order already; its notebooks are not.
    assert {book_sku, pen_sku, "SW-2003"} <= skus and "BUCH-1002" not in skus, wholesale
    assert all(row["article_id"] for row in proposal["articles"] if row["sku"] in {book_sku, pen_sku}), proposal
    # Only the wholesaler's proposal becomes a draft; the other suppliers' stay proposals.
    created, replayed = twice(lambda command={"command_id": str(uuid4()), "supplier_id": wholesaler}: back_room(
        PROCUREMENT, "/v1/procurement/reorder-purchase-orders", command))
    assert {order["supplier"]["id"] for order in created["purchase_orders"]} == {wholesaler}, created
    assert replayed == created
    [order] = [order for order in created["purchase_orders"]
               if any(line.get("sku") == book_sku for line in order["lines"])]
    assert order["supplier"]["id"] == wholesaler and len(order["lines"]) >= 3, order
    assert any(line.get("sku") == pen_sku for line in order["lines"]), order
    po_id = order["purchase_order_id"]
    issue = {"command_id": str(uuid4()), "expected_revision": 1}
    issued, _ = twice(lambda: back_room(PROCUREMENT, f"/v1/procurement/order-purchase-orders/{po_id}/issue", issue),
                      expected=200)
    assert issued["state"] == "issued" and issued["purchase_order_number"], issued
    assert reorder_rows({book_sku, pen_sku})[0] == {}, "on order now"

    # 3. Goods receipt in one delivery: the books are split over two shelves.
    def expected_lines():
        status, _, body = back_room(INVENTORY, f"/v1/inventory/purchase-orders/{po_id}/receipts")
        return body if status == 200 else None
    lines = {line["sku"]: line["line_id"] for line in eventually(expected_lines, "purchase order in Inventory")["lines"]}
    path = f"/v1/inventory/purchase-orders/{po_id}/receipts"
    refused = back_room(INVENTORY, path, {"command_id": str(uuid4()), "lines": [
        {"line_id": lines[book_sku], "quantity": each(1), "location_id": str(uuid4())}]})
    assert refused[0] == 422 and is_problem(refused[2], 422), refused
    assert refused[2]["type"].endswith("inventory-unknown-shelf"), refused
    first = {"command_id": str(uuid4()), "lines": [
        {"line_id": lines[book_sku], "quantity": each(2), "location_id": ids["VR-ROMANE"]},
        {"line_id": lines[pen_sku], "quantity": each(5), "location_id": ids["VR-KASSE"]},
        {"line_id": lines[book_sku], "quantity": each(1), "location_id": ids["LAGER"]}]}
    received, _ = twice(lambda: back_room(INVENTORY, path, first))
    assert [(line["quantity"], line["received_total"]) for line in received["lines"]] == [
        (each(2), each(2)), (each(5), each(5)), (each(1), each(3))], received
    expect(pen_sku, 5, 0, 5, {"VR-KASSE": 5})
    expect(book_sku, 3, 0, 3, {"VR-ROMANE": 2, "LAGER": 1})

    # 4. The copy from the back room goes onto the sales floor; more than lies there is refused.
    shelve = move(book_sku, "LAGER", "VR-ROMANE", 1, ids)
    moved, _ = twice(lambda: back_room(INVENTORY, "/v1/inventory/shelf-moves", shelve))
    assert [(s["code"], s["quantity"]["value"]) for s in moved["shelves"]] == [("VR-ROMANE", "3")], moved
    status, _, problem = back_room(INVENTORY, "/v1/inventory/shelf-moves", move(book_sku, "LAGER", "VR-ROMANE", 1, ids))
    assert status == 409 and "Only 0 pieces lie on shelf LAGER" in problem["detail"], (status, problem)
    expect(book_sku, 3, 0, 3, {"VR-ROMANE": 3})

    # 5. A customer reserves two copies and a pen at the counter: an order, confirmed at once.
    customers = [p for p in partners["items"] if "customer" in p["roles"]]
    quote_id = str(uuid4())
    status, _, quote = floor(SALES, "/v1/sales/quotations", {"id": quote_id, "offer": {
        "customer_id": customers[0]["id"],
        "lines": [{"sku": book_sku, "quantity": each(2)}, {"sku": pen_sku, "quantity": each(1)}]}})
    assert status == 201, (status, quote)
    quote_path = f"/v1/sales/quotations/{quote_id}"
    valid_until = (datetime.now(timezone.utc) + timedelta(days=7)).isoformat()
    assert floor(SALES, quote_path + "/issue", {"expected_revision": 1, "valid_until": valid_until})[0] == 200
    assert floor(SALES, quote_path + "/accept", {"expected_revision": 2})[0] == 200
    conversion = {"command_id": str(uuid4()), "expected_revision": 3,
                  "delivery_date": (date.today() + timedelta(days=2)).isoformat()}
    sale, _ = twice(lambda: floor(SALES, quote_path + "/conversion", conversion))
    assert sale["status"] == "confirmed", sale
    order_id = sale["id"]
    book_line, pen_line = (line["id"] for line in sale["lines"])

    def reserved():
        return stock(book_sku)["reserved"] == 2 and stock(pen_sku)["reserved"] == 1
    eventually(reserved, "copies reserved for the customer")
    expect(book_sku, 3, 2, 1, {"VR-ROMANE": 3})
    expect(pen_sku, 5, 1, 4, {"VR-KASSE": 5})
    # Only one copy is free: the book is below its minimum of three again, the pen too.
    # Procurement hears of the received pieces by message; until then it still counts them as on order.
    eventually(lambda: reorder_rows({book_sku, pen_sku})[0] == {book_sku: 2, pen_sku: 1},
               "the reorder proposal after the reservation")

    # 6. Hand over at the counter: from the shelf the copies lie on. The back room holds none.
    ship = f"/v1/inventory/sales-orders/{order_id}/shipments"
    status, _, problem = floor(INVENTORY, ship, {"command_id": str(uuid4()), "lines": [
        {"line_id": book_line, "quantity": each(2), "location_id": ids["LAGER"]}]})
    assert status == 409 and "Only 0 pieces lie on shelf LAGER" in problem["detail"], (status, problem)
    expect(book_sku, 3, 2, 1, {"VR-ROMANE": 3})
    handover = {"command_id": str(uuid4()), "lines": [
        {"line_id": book_line, "quantity": each(2), "location_id": ids["VR-ROMANE"]},
        {"line_id": pen_line, "quantity": each(1), "location_id": ids["VR-KASSE"]}]}
    handed, again = twice(lambda: floor(INVENTORY, ship, handover))
    assert handed == again and handed["delivery_note_number"].startswith("DN-"), handed
    expect(book_sku, 1, 0, 1, {"VR-ROMANE": 1})
    expect(pen_sku, 4, 0, 4, {"VR-KASSE": 4})
    # Handing over changes nothing of what is to be reordered: the reservation was already counted.
    assert reorder_rows({book_sku, pen_sku})[0] == {book_sku: 2, pen_sku: 1}
    nothing_of_manufacturing([book_sku, pen_sku])

    # Both the goods receipt and the handover are in the warehouse's list of movements.
    status, _, page = back_room(INVENTORY, f"/v1/inventory/warehouses/{warehouse}/stock-movements")
    assert status == 200, page
    moved = [(row["kind"], row["warehouse_delta"], row["references"].get("business_reference"))
             for row in page["rows"] if row["item"].get("sku") == book_sku]
    assert ("shipment", "-2", handed["delivery_note_number"]) in moved, moved
    assert any(kind == "goods-receipt" and int(delta) > 0 for kind, delta, _ in moved), moved

    # 7. The shop's prices include VAT: the invoice is the fixed prices, 2 × 14.90 + 1.20, to the
    # cent. The preview says so before anything is written.
    assert sale["prices_include_vat"] is True and sale["total"]["amount"] == "31.00", sale

    def handed_over():
        status, _, current = floor(SALES, f"/v1/sales/orders/{order_id}")
        return current if status == 200 and current["fulfillment"]["status"] == "shipped" else None
    current = eventually(handed_over, "the shipment in Sales")
    issue = {"command_id": str(uuid4()), "expected_revision": current["revision"]}
    status, _, preview = floor(SALES, f"/v1/sales/orders/{order_id}/invoices:preview", issue)
    assert status == 200 and preview["total"]["amount"] == "31.00", (status, preview)
    assert floor(SALES, f"/v1/sales/invoices/{issue['command_id']}")[0] == 404, "the preview wrote an invoice"
    invoice, _ = twice(lambda: floor(SALES, f"/v1/sales/orders/{order_id}/invoices", issue))
    for key in ("prices_include_vat", "lines", "taxes", "net", "vat", "total"):
        assert invoice[key] == preview[key], (key, invoice, preview)
    # 29.80 holds 1.95 at 7 %, 1.20 holds 0.19 at 19 %.
    assert [(tax["percent"], tax["taxable"]["amount"], tax["amount"]["amount"]) for tax in invoice["taxes"]] == [
        ("7", "27.85", "1.95"), ("19", "1.01", "0.19")], invoice
    assert [line["gross"]["amount"] for line in invoice["lines"]] == ["29.80", "1.20"], invoice
    assert floor(SALES, f"/v1/sales/orders/{order_id}/invoices:preview", issue)[0] in (409, 422), "billed already"

    # 8. The invoice was wrong: it is cancelled once with a document of its own, no longer counts,
    # and the same delivery is billed again.
    def revenue():
        status, _, table = floor(SALES, "/v1/assistant/tools/monthly_revenue", {})
        assert status == 200, (status, table)
        net = Decimal(table["rows"][0]["net"]["amount"])
        # The same revenue by customer.
        status, _, ranked = floor(SALES, "/v1/assistant/tools/top_customers_by_revenue",
                                  {"period": "this_month"})
        assert status == 200, (status, ranked)
        assert sum(Decimal(row["revenue"]["amount"]) for row in ranked["rows"]) == net, ranked
        return net
    status, _, table = floor(SALES, "/v1/assistant/tools/invoice_payments", {"invoice_number": invoice["invoice_number"]})
    assert status == 200 and [row.get("paid") for row in table["rows"]] == [None], (status, table)
    before, path = revenue(), f"/v1/sales/invoices/{issue['command_id']}"
    cancel = {"command_id": str(uuid4()), "reason": "Wrong address"}
    cancelled, again = twice(lambda: floor(SALES, f"{path}/cancellation", cancel))
    assert cancelled == again and cancelled["cancellation_number"].startswith("CAN-"), cancelled
    status, _, problem = floor(SALES, f"{path}/cancellation", {**cancel, "command_id": str(uuid4())})
    assert status == 409 and problem["type"].endswith("sales-invoice-cancelled"), (status, problem)
    item = floor(SALES, f"{path}/payments")[2]["item"]
    assert (item["status"], item["remaining"]["amount"]) == ("cancelled", "0.00"), item
    assert item["cancellation"] == cancelled and floor(SALES, path)[2] == invoice, item
    assert before - revenue() == Decimal(invoice["net"]["amount"]), before
    payment = {"command_id": str(uuid4()), "amount": {"amount": "1.00", "currency": "EUR"},
               "payment_date": invoice["issued_at"][:10], "reference": "Late"}
    assert floor(SALES, f"{path}/payments", payment)[0] == 409, "paid a cancelled invoice"
    correct = {**issue, "command_id": str(uuid4())}
    status, _, second = floor(SALES, f"/v1/sales/orders/{order_id}/invoices", correct)
    assert status == 201 and second["total"] == invoice["total"], (status, second)
    assert second["invoice_number"] != invoice["invoice_number"] and revenue() == before, second
    # Once money came in, cancelling is refused.
    path = f"/v1/sales/invoices/{correct['command_id']}"
    assert floor(SALES, f"{path}/payments", payment)[0] == 200
    again = payment | {"command_id": str(uuid4())}
    status, _, problem = floor(SALES, f"{path}/payments", again)
    assert status == 409 and problem["type"].endswith("/sales-payment-repeated"), "one transfer booked twice"
    assert floor(SALES, f"{path}/payments", again | {"second_payment": True})[0] == 200
    status, _, problem = floor(SALES, f"{path}/cancellation", {**cancel, "command_id": str(uuid4())})
    assert status == 409 and problem["type"].endswith("sales-invoice-paid"), (status, problem)
    print(f"Bookstore passed: {book_sku} (ISBN {isbn}) and {pen_sku} reordered on {issued['purchase_order_number']}"
          f" with {len(order['lines'])} lines, received 2 + 1 onto shelves, moved, reserved 2 + 1 and handed over"
          f" on {handed['delivery_note_number']}, invoiced at {invoice['total']['amount']} incl. VAT; nothing of"
          " manufacturing")


if __name__ == "__main__":
    main()
