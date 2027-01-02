"""Receive a purchase order bought for a Sales order, against the running Sales, Inventory, Master
Data and Procurement owners: the issued order reaches Inventory, partial and full receipts are
allocated to the waiting order due first, and Procurement learns what was received."""
from datetime import date, timedelta
import json
import os
from uuid import uuid4

from delivery import eventually
from identity_fixture import TENANT
from order_purchasing import (INVENTORY, PROCUREMENT, attention_today, call, orders_of, price,
                              set_commercial, supplier)
from sales_drafts import ORDERS, ORIGIN as SALES, post
from smoke import is_problem, request, wait_until_ready


RECEIVER = "synthetic-goods-receiver"
SKU = "NM-1000"


def each(value):
    return {"value": str(value), "unit": "EA"}


def order_due(customer_id, quantity, delivery_date):
    status, _, draft = post({"id": str(uuid4()), "customer_id": customer_id, "sku": SKU,
                             "product_revision": "A", "quantity": each(quantity)})
    assert status == 201, (status, draft)
    command = {"command_id": str(uuid4()), "expected_revision": 1}
    status, _, order = request(f"{ORDERS}/{draft['id']}/confirmation", json.dumps(command).encode(), origin=SALES)
    assert status == 200, (status, order)
    change = {"command_id": str(uuid4()), "expected_revision": order["revision"], "delivery_date": delivery_date,
              "lines": [{"id": order["line"]["id"], "quantity": each(quantity)}]}
    status, _, changed = request(f"{ORDERS}/{order['id']}/change", json.dumps(change).encode(), origin=SALES)
    assert status == 200, (status, changed)
    return changed


def coverage(order, delivery_date):
    status, _, body = request(f"/v1/inventory/sales-orders/{order['id']}/stock-coverage", origin=INVENTORY)
    assert status in (200, 404), status
    if status == 200 and body.get("delivery_date") == delivery_date:
        return body
    return None


def inventory(path, command=None, **options):
    return call(path, command, origin=INVENTORY, subject=options.pop("subject", RECEIVER), **options)


def expected_in_inventory(purchase_order_id, state="open"):
    status, _, body = inventory(f"/v1/inventory/purchase-orders/{purchase_order_id}/receipts")
    assert status in (200, 404), (status, body)
    return body if status == 200 and body["state"] == state else None


def procurement_state(path, state):
    status, _, body = call(path)
    assert status == 200, (status, body)
    return body if body["state"] == state else None


def short(order_id):
    status, _, body = request(f"/v1/inventory/sales-orders/{order_id}/stock-coverage", origin=INVENTORY)
    assert status == 200, (status, body)
    [line] = body["lines"]
    return int(line["outstanding"]["value"])


def main():
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Run goods receipt against a fresh, explicitly named test stack")
    for origin in (PROCUREMENT, INVENTORY):
        wait_until_ready(origin)
    status, _, partners = request("/v1/partners?role=customer&after=BZ")
    assert status == 200
    atlas = next(row["id"] for row in partners["items"] if row["code"] == "CUS-ATLAS")
    works = supplier("Synthetic Receipt Works")
    set_commercial(SKU, kind="machine", purchase_price=price("2400"),
                   preferred_supplier={"partner_id": works["id"], "lead_time_days": 14})

    # Two orders wait for the same machine. The later one triggers the purchase; the earlier
    # one is due first and gets the goods first. Their dates are before any other test order.
    today = date.today()
    later_date, sooner_date = (today + timedelta(days=60)).isoformat(), (today + timedelta(days=30)).isoformat()
    later = order_due(atlas, 5, later_date)
    sooner = order_due(atlas, 2, sooner_date)
    for order, due in ((later, later_date), (sooner, sooner_date)):
        covered = eventually(lambda: coverage(order, due), "order reserved with its delivery date")
        [line] = covered["lines"]
        assert line["reserved"]["value"] == "0", f"{SKU} must start without free stock: {covered}"
    later_line, sooner_line = later["lines"][0]["id"], sooner["lines"][0]["id"]

    base = f"/v1/procurement/sales-orders/{later['id']}"
    status, _, created = call(base + "/purchase-orders", {"command_id": str(uuid4())})
    assert status == 201, created
    [draft] = created["purchase_orders"]
    [po_line] = draft["lines"]
    assert po_line["quantity"] == each(5), draft
    path = f"/v1/procurement/order-purchase-orders/{draft['purchase_order_id']}"
    receipts = f"/v1/inventory/purchase-orders/{draft['purchase_order_id']}/receipts"
    # Nothing to receive before the order is issued.
    assert inventory(receipts, {"command_id": str(uuid4()), "lines": [
        {"line_id": po_line["line_id"], "quantity": each(1)}]})[0] == 404
    status, _, issued = call(path + "/issue", {"command_id": str(uuid4()), "expected_revision": 1})
    assert status == 200 and issued["state"] == "issued", issued

    # Supplier confirmation: idempotent per command, guarded by the revision.
    waiting = attention_today()["unconfirmed"]
    assert orders_of(later["id"], unconfirmed="true") == [issued]
    confirmed_date = (today + timedelta(days=10)).isoformat()
    # The supplier's line date is later than the date for the order; it came by mail.
    line_date = (today + timedelta(days=12)).isoformat()
    confirm = {"command_id": str(uuid4()), "expected_revision": 2, "delivery_date": confirmed_date,
               "supplier_reference": "AB-4711", "mail_id": "mail-ab-4711",
               "lines": [{"line_id": po_line["line_id"], "delivery_date": line_date}]}
    assert call(path + "/supplier-confirmation", confirm, subject="synthetic-writer")[0] == 403
    assert call(path + "/supplier-confirmation", {**confirm, "delivery_date": "10.01.2030"})[0] == 400
    assert call(path + "/supplier-confirmation", {**confirm, "lines": [
        {"line_id": str(uuid4()), "delivery_date": confirmed_date}]})[0] == 400
    status, _, confirmed = call(path + "/supplier-confirmation", confirm)
    assert status == 200 and confirmed["revision"] == 3 and confirmed["state"] == "issued", confirmed
    assert confirmed["confirmation"]["delivery_date"] == confirmed_date
    assert confirmed["confirmation"]["supplier_reference"] == "AB-4711"
    # The supplier names its own number, in capital letters or not.
    assert orders_of(later["id"], supplier_reference="ab-4711") == [confirmed]
    assert orders_of(later["id"], supplier_reference="AB-471") == []
    # One read model: the order detail names the confirmed date and where it came from.
    detail = call(path)[2]
    assert detail["expected_date"] == issued["expected_date"], detail
    assert (detail["due_date"], detail["due_date_source"]) == (line_date, "confirmed"), detail
    assert detail["lines"][0]["due_date"] == line_date, detail
    assert detail["confirmation"]["mail_id"] == "mail-ab-4711", detail
    assert issued["due_date"] == issued["expected_date"] and issued["due_date_source"] == "expected"
    assert orders_of(later["id"], unconfirmed="true") == []
    assert attention_today()["unconfirmed"] == waiting - 1
    assert call(path + "/supplier-confirmation", confirm)[2] == confirmed
    assert call(path + "/supplier-confirmation", {**confirm, "command_id": str(uuid4())})[0] == 409

    # The issued order and then the supplier's date reach Inventory through durable events.
    def dated_in_inventory():
        found = expected_in_inventory(draft["purchase_order_id"])
        return found if found and found["expected_date"] == line_date else None
    expected = eventually(dated_in_inventory, "confirmed date in Inventory")
    assert expected["purchase_order_number"] == issued["purchase_order_number"]
    assert expected["lines"][0]["article_version"] == po_line["article_version"]
    assert expected["sales_order_id"] == later["id"] and expected["receipts"] == []
    assert [(row["line_id"], row["ordered"], row["open"]) for row in expected["lines"]] == [
        (po_line["line_id"], each(5), each(5))]

    # Deny by default; reject what was not ordered.
    receive = {"command_id": str(uuid4()), "lines": [{"line_id": po_line["line_id"], "quantity": each(3)}]}
    assert inventory(receipts, receive, bearer=None)[0] == 401
    status, headers, problem = inventory(receipts, receive, subject="synthetic-order-buyer")
    assert status == 403 and headers["Content-Type"] == "application/problem+json" and is_problem(problem, 403)
    assert inventory(receipts, {**receive, "tenant_id": TENANT})[0] == 400
    assert inventory(f"/v1/inventory/purchase-orders/{uuid4()}/receipts", receive)[0] == 404
    over = {"command_id": str(uuid4()), "lines": [{"line_id": po_line["line_id"], "quantity": each(6)}]}
    assert inventory(receipts, over)[0] == 422
    assert inventory(receipts, {"command_id": str(uuid4()), "lines": [
        {"line_id": str(uuid4()), "quantity": each(1)}]})[0] == 422

    # Delivered and not accepted: recorded with its reason, and nothing else changes.
    refused = {"command_id": str(uuid4()), "lines": [], "not_accepted": [
        {"line_id": po_line["line_id"], "quantity": each(5), "reason": "damaged", "note": "Synthetic dent"}]}
    assert inventory(receipts, {**refused, "not_accepted": []})[0] == 400
    assert inventory(receipts, {**refused, "not_accepted": refused["not_accepted"] * 2})[0] == 400
    status, _, nothing = inventory(receipts, refused)
    assert status == 201 and (nothing["lines"], nothing["allocations"]) == ([], []), nothing
    assert nothing["not_accepted"] == [{"sku": SKU, **refused["not_accepted"][0]}], nothing
    assert inventory(receipts, refused)[::2] == (200, nothing)
    expected = expected_in_inventory(draft["purchase_order_id"])
    assert expected["lines"][0]["open"] == each(5) and expected["receipts"] == [nothing], expected

    # Partial receipt: the order due first is served first, the rest goes to the next one.
    status, _, first = inventory(receipts, receive)
    assert status == 201, (status, first)
    assert [(row["quantity"], row["received_total"]) for row in first["lines"]] == [(each(3), each(3))]
    assert first["lines"][0]["article_version"] == po_line["article_version"]
    assert [(row["sales_order_id"], row["line_id"], row["quantity"], row["delivery_date"])
            for row in first["allocations"]] == [
        (sooner["id"], sooner_line, each(2), sooner_date), (later["id"], later_line, each(1), later_date)]
    status, _, replay = inventory(receipts, receive)
    assert status == 200 and replay == first, replay
    assert inventory(receipts, {**receive, "lines": [{"line_id": po_line["line_id"], "quantity": each(2)}]})[0] == 409
    assert short(sooner["id"]) == 0 and short(later["id"]) == 4

    partly = eventually(lambda: procurement_state(path, "partly_received"), "partial receipt in Procurement")
    delivery_times = f"/v1/procurement/delivery-times?sku={po_line['sku']}"
    assert call(delivery_times)[2]["usual_days"] is None
    assert partly["lines"][0]["received"] == each(3) and partly["revision"] == confirmed["revision"] + 1
    status, _, availability = call(base + "/availability")
    assert status == 200, availability
    [machine] = [part for part in availability["parts"] if part["sku"] == SKU]
    assert (machine["reserved"], machine["ordered"]) == (each(1), each(2)), machine

    # Stock per article: the open purchase and the orders in the order they are served.
    status, _, article = inventory(f"/v1/inventory/article-stock?sku={SKU}&product_revision=A")
    assert status == 200, article
    [warehouse] = [row for row in article["warehouses"] if any(
        purchase["purchase_order_id"] == draft["purchase_order_id"] for purchase in row["purchase_orders"])]
    order_ids = [row["sales_order_id"] for row in warehouse["orders"]]
    assert order_ids.index(sooner["id"]) < order_ids.index(later["id"]), order_ids
    [purchase] = [row for row in warehouse["purchase_orders"] if row["purchase_order_id"] == draft["purchase_order_id"]]
    assert (purchase["received"], purchase["open"]) == (each(3), each(2)), purchase
    assert purchase["expected_date"] == line_date, purchase
    assert inventory("/v1/inventory/article-stock?sku=NM-NOT-STOCKED&product_revision=A")[0] == 404
    # Without a known revision: every revision of the article, each exactly as above.
    status, _, revisions = inventory(f"/v1/inventory/article-stock/revisions?sku={SKU}")
    assert status == 200 and revisions["sku"] == SKU, revisions
    assert [row for row in revisions["revisions"] if row["product_revision"] == "A"] == [article], revisions
    assert inventory("/v1/inventory/article-stock/revisions?sku=NM-NOT-STOCKED")[0] == 404
    assert inventory(f"/v1/inventory/article-stock/revisions?sku={SKU}&product_revision=A")[0] == 400

    # Full receipt closes the purchase order in both owners.
    rest = {"command_id": str(uuid4()), "lines": [{"line_id": po_line["line_id"], "quantity": each(2)}]}
    status, _, second = inventory(receipts, rest)
    assert status == 201, (status, second)
    assert [(row["sales_order_id"], row["quantity"]) for row in second["allocations"]] == [(later["id"], each(2))]
    assert short(later["id"]) == 2
    done = expected_in_inventory(draft["purchase_order_id"], "received")
    assert done and [row["receipt_id"] for row in done["receipts"]] == [
        nothing["receipt_id"], first["receipt_id"], second["receipt_id"]]
    # The assistant lists both receipts of the purchase order, not the refused delivery.
    status, _, table = inventory("/v1/assistant/tools/goods_received", {"until": "2999-12-31"})
    arrived = [row for row in table["rows"] if row["purchase_order_id"] == draft["purchase_order_id"]]
    assert status == 200 and len(arrived) == 2 and all(row["goods"] for row in arrived), table
    status, _, history = inventory(f"/v1/inventory/timeline/order-purchase-order/{draft['purchase_order_id']}")
    assert status == 200 and [entry["title"]["params"]["complete"] for entry in history["entries"]] == [
        "true", "false", "false"], history
    assert history["entries"][-1]["title"]["key"] == "goods-receipt.not-accepted", history
    assert inventory(receipts, {"command_id": str(uuid4()), "lines": [
        {"line_id": po_line["line_id"], "quantity": each(1)}]})[0] == 422
    received = eventually(lambda: procurement_state(path, "received"), "full receipt in Procurement")
    assert received["lines"][0]["received"] == each(5) and received["overdue"] is False
    status, _, times = call(delivery_times)
    [delivery] = times["deliveries"]
    assert status == 200 and times["usual_days"] == delivery["days"] <= 1, times
    assert delivery["purchase_order_id"] == draft["purchase_order_id"], times
    assert call(delivery_times, bearer=None)[0] == 401 and call(delivery_times + "&page=1")[0] == 400
    cancel = {"command_id": str(uuid4()), "expected_revision": received["revision"], "reason": "Too late"}
    assert call(path + "/cancellation", cancel)[0] == 409
    status, _, page = call(f"/v1/procurement/order-purchase-orders?sales_order_id={later['id']}&state=received")
    assert status == 200 and [row["purchase_order_id"] for row in page["items"]] == [draft["purchase_order_id"]]
    stock_receipt(works)
    print("Goods receipt checks passed")


def stock_receipt(works):
    """A purchase order for stock (#681): Inventory expects only its article line, and the receipt
    raises free stock that the reorder proposal counts."""
    sku = f"SYN-STOCK-{uuid4().hex[:8].upper()}"
    set_commercial(sku, kind="spare_part", purchase_price=price("12.5"), minimum_stock=each(20),
                   preferred_supplier={"partner_id": works["id"], "lead_time_days": 10})
    status, _, draft = call("/v1/procurement/order-purchase-orders", {
        "command_id": str(uuid4()), "supplier_id": works["id"], "lines": [
            {"sku": sku, "quantity": each(5)},
            {"text": "Synthetic torque wrench", "quantity": each(1), "unit_price": price("89")}]})
    assert status == 201 and draft["sales_order_id"] is None, draft
    article_line = draft["lines"][0]["line_id"]
    path = f"/v1/procurement/order-purchase-orders/{draft['purchase_order_id']}"
    waiting = attention_today()["unconfirmed"]
    status, _, issued = call(path + "/issue", {"command_id": str(uuid4()), "expected_revision": 1})
    assert status == 200 and issued["state"] == "issued", issued
    # One order for stock, not two lines. Receiving it closes the task without confirmation.
    assert attention_today()["unconfirmed"] == waiting + 1
    expected = eventually(lambda: expected_in_inventory(draft["purchase_order_id"]), "stock order in Inventory")
    assert expected.get("sales_order_id") is None, expected
    assert [row["line_id"] for row in expected["lines"]] == [article_line], expected
    receipts = f"/v1/inventory/purchase-orders/{draft['purchase_order_id']}/receipts"
    status, _, receipt = inventory(receipts, {"command_id": str(uuid4()), "lines": [
        {"line_id": article_line, "quantity": each(5)}]})
    assert status == 201 and receipt["allocations"] == [], (status, receipt)
    eventually(lambda: procurement_state(path, "received"), "stock order received in Procurement")
    assert attention_today()["unconfirmed"] == waiting
    status, _, proposal = call("/v1/procurement/reorder-proposal")
    assert status == 200, proposal
    [row] = [row for row in proposal["articles"] if row["sku"] == sku]
    assert (row["available"]["value"], row["on_order"]["value"], row["reorder"]["value"]) == ("5", "0", "15"), row


if __name__ == "__main__":
    main()
