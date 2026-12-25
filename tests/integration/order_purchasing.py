"""Buy what a confirmed Sales order is missing, against the running Sales, Inventory, Master Data
and Procurement owners: availability, proposal per preferred supplier, drafts, issue, overdue, and
the proposed delivery date."""
from datetime import date, datetime, timedelta, timezone
import json
import os
from urllib.error import HTTPError
from urllib.request import Request, urlopen
from uuid import uuid4

from delivery import eventually
from identity_fixture import ORGANIZATION, OTHER_ORGANIZATION, OTHER_TENANT, TENANT, token
from sales_drafts import ORDERS, ORIGIN as SALES, post
from smoke import is_problem, mongo_eval, request, wait_until_ready


PROCUREMENT = f"http://127.0.0.1:{os.getenv('NABS_PROCUREMENT_PORT', '8094')}"
INVENTORY = f"http://127.0.0.1:{os.getenv('NABS_INVENTORY_PORT', '8093')}"
COMPOSE = ["docker", "compose", "-f", "compose.yaml", "-f", "compose.delivery.yaml",
           "-f", "compose.manufacturing.yaml", "-f", "compose.sales.yaml", "-f", "compose.sales-events.yaml",
           "-f", "compose.inventory.yaml", "-f", "compose.procurement.yaml"]
BUYER = "synthetic-order-buyer"
ATTENTION = "/v1/procurement/order-purchase-orders/attention-today"


def call(path, command=None, *, origin=PROCUREMENT, subject=BUYER, **options):
    payload = json.dumps(command).encode() if command is not None else None
    options.setdefault("bearer", token(subject=subject))
    return request(path, payload, origin=origin, **options)


def printed(path, subject=BUYER):
    """The printed purchase order: status, content type and bytes."""
    req = Request(PROCUREMENT + path + "/pdf", headers={
        "Authorization": f"Bearer {token(subject=subject)}",
        "X-Nabs-Tenant": TENANT, "X-Nabs-Organization": ORGANIZATION})
    try:
        response = urlopen(req, timeout=7)
    except HTTPError as exc:
        response = exc
    with response:
        return response.status, response.headers.get("Content-Type"), response.read()


def price(amount, per="1"):
    return {"amount": amount, "currency": "EUR", "per": {"value": per, "unit": "EA"}}


def supplier(name):
    status, _, partner = call("/v1/partners:register", {
        "code": f"SUP-{uuid4().hex[:12].upper()}", "name": name, "roles": ["supplier"]},
        origin="http://127.0.0.1:8080", subject="synthetic-writer")
    assert status == 201, (status, partner)
    return partner


def set_commercial(sku, **facts):
    master = {"origin": "http://127.0.0.1:8080", "subject": "synthetic-writer"}
    status, _, article = call(f"/v1/articles:find-by-sku?sku={sku}", **master)
    if status == 404:
        status, _, article = call("/v1/articles:register", {"sku": sku, "name": f"Synthetic {sku}"}, **master)
        assert status == 201, (status, article)
    assert status in (200, 201), (status, article)
    status, _, article = call(f"/v1/articles/{article['id']}/set-commercial",
                              {"expected_revision": article["revision"], **facts}, **master)
    assert status == 200, (status, article)


def confirmed_order(customer_id):
    status, _, draft = post({"id": str(uuid4()), "customer_id": customer_id, "sku": "NM-1000",
                             "product_revision": "A", "quantity": {"value": "2", "unit": "EA"}})
    assert status == 201, (status, draft)
    command = {"command_id": str(uuid4()), "expected_revision": 1}
    status, _, order = request(f"{ORDERS}/{draft['id']}/confirmation", json.dumps(command).encode(), origin=SALES)
    assert status == 200, (status, order)
    change = {"command_id": str(uuid4()), "expected_revision": order["revision"], "delivery_date": "2099-01-15",
              "lines": [{"id": order["line"]["id"], "quantity": {"value": "2", "unit": "EA"}},
                        {"sku": "NM-2000", "product_revision": "A", "quantity": {"value": "3", "unit": "EA"}}]}
    status, _, changed = request(f"{ORDERS}/{order['id']}/change", json.dumps(change).encode(), origin=SALES)
    assert status == 200, (status, changed)
    return changed


def coverage(order_id):
    status, _, body = request(f"/v1/inventory/sales-orders/{order_id}/stock-coverage", origin=INVENTORY)
    assert status in (200, 404), status
    return body if status == 200 and len(body["lines"]) == 2 else None


def parts(order_id):
    status, headers, body = call(f"/v1/procurement/sales-orders/{order_id}/availability")
    assert status == 200 and headers["Cache-Control"] == "no-store", (status, body)
    for part in body["parts"]:
        counts = {key: int(part[key]["value"]) for key in ("needed", "reserved", "drafted", "ordered", "missing")}
        assert counts["missing"] == max(0, counts["needed"] - counts["reserved"] - counts["drafted"]
                                        - counts["ordered"]), part
    return {part["sku"]: part for part in body["parts"]}


def orders_of(order_id, **query):
    path = f"/v1/procurement/order-purchase-orders?sales_order_id={order_id}"
    path += "".join(f"&{key}={value}" for key, value in query.items())
    status, _, page = call(path)
    assert status == 200, (status, page)
    return page["items"]


def attention_today():
    status, _, counts = call(ATTENTION)
    assert status == 200 and set(counts) == {"overdue", "unconfirmed"}, counts
    return counts


def dated(body, today):
    """Every line names where its pieces come from; the order date is the latest line date."""
    for line in body["lines"]:
        sources = line["sources"]
        if line["delivery_date"] is None:
            assert line["unknown"] in ("unknown_article", "no_lead_time", "supplier_unavailable"), line
            continue
        assert line["unknown"] is None and line["delivery_date"] >= today, line
        assert sum(int(s["quantity"]["value"]) for s in sources) == int(line["quantity"]["value"]), line
        assert all(s["date"] <= line["delivery_date"] for s in sources), line
    dates = [line["delivery_date"] for line in body["lines"]]
    assert body["delivery_date"] == (None if None in dates or not dates else max(dates)), body
    return {line["sku"]: line for line in body["lines"]}


def main():
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Run order purchasing against a fresh, explicitly named test stack")
    for origin in (PROCUREMENT, INVENTORY):
        wait_until_ready(origin)
    status, _, partners = request("/v1/partners?role=customer&after=BZ")
    assert status == 200
    atlas = next(row["id"] for row in partners["items"] if row["code"] == "CUS-ATLAS")
    machines, spares = supplier("Synthetic Machine Works"), supplier("Synthetic Spares")
    set_commercial("NM-1000", kind="machine", purchase_price=price("2400"),
                   preferred_supplier={"partner_id": machines["id"], "lead_time_days": 21})
    set_commercial("NM-2000", kind="spare_part", sales_price=price("90"))

    order = confirmed_order(atlas)
    eventually(lambda: coverage(order["id"]), "both order lines reserved")
    base = f"/v1/procurement/sales-orders/{order['id']}"
    # Deny by default: no token, a principal without the grants, a foreign order.
    assert call(base + "/availability", bearer=None)[0] == 401
    status, headers, problem = call(base + "/availability", subject="synthetic-reader")
    assert status == 403 and headers["Content-Type"] == "application/problem+json" and is_problem(problem, 403)
    assert call(f"/v1/procurement/sales-orders/{uuid4()}/availability")[0] == 404
    assert call("/v1/procurement/sales-orders/not-an-id/availability")[0] == 400

    before = parts(order["id"])
    machine, spare = before["NM-1000"], before["NM-2000"]
    assert machine["needed"] == {"value": "2", "unit": "EA"} and machine["reserved"]["value"] == "0"
    assert machine["missing"]["value"] == "2" and machine["line_ids"] == [order["lines"][0]["id"]]
    spare_missing = int(spare["missing"]["value"])

    # The proposal is computed: reading it writes nothing.
    status, _, proposal = call(base + "/purchase-proposal")
    assert status == 200, proposal
    assert orders_of(order["id"]) == []
    [proposed] = proposal["purchase_orders"]
    assert proposed["supplier"]["id"] == machines["id"] and proposed["total"] == {"amount": "4800.00", "currency": "EUR"}
    expected = (datetime.now(timezone.utc).date() + timedelta(days=21)).isoformat()
    assert proposed["expected_date"] in (expected, (date.fromisoformat(expected) + timedelta(days=1)).isoformat())
    unresolved = {row["sku"]: row["reason"] for row in proposal["unresolved"]}
    assert unresolved == ({"NM-2000": "no_preferred_supplier"} if spare_missing else {}), unresolved

    # The proposed delivery date: per line from stock, open purchase orders or a new purchase
    # with the lead time. Without a lead time it is unknown, never guessed. A read.
    today = datetime.now(timezone.utc).date().isoformat()
    status, _, proposed_date = call(base + "/delivery-date-proposal")
    assert status == 200 and proposed_date["sales_order_id"] == order["id"], proposed_date
    lines = dated(proposed_date, proposed_date["today"])
    assert proposed_date["today"] >= today and lines["NM-1000"]["line_id"] == order["lines"][0]["id"]
    assert lines["NM-1000"]["delivery_date"] is not None, lines
    assert lines["NM-1000"]["delivery_date"] <= (date.fromisoformat(proposed_date["today"]) + timedelta(days=21)).isoformat()
    if spare_missing and lines["NM-2000"]["delivery_date"] is None:
        assert lines["NM-2000"]["unknown"] == "no_lead_time" and proposed_date["delivery_date"] is None
    assert call(base + "/delivery-date-proposal", subject="synthetic-reader")[0] == 403
    question = {"lines": [{"sku": "NM-1000", "product_revision": "A", "quantity": {"value": "2", "unit": "EA"}}]}
    status, _, answer = call("/v1/procurement/delivery-date-proposal", question)
    assert status == 200 and "sales_order_id" not in answer, answer
    asked = dated(answer, answer["today"])["NM-1000"]
    assert asked["delivery_date"] is not None and "line_id" not in asked, asked
    # Without a revision the question counts the article in every revision.
    status, _, any_revision = call("/v1/procurement/delivery-date-proposal",
                                   {"lines": [{"sku": "NM-1000", "quantity": {"value": "2", "unit": "EA"}}]})
    assert status == 200 and dated(any_revision, any_revision["today"])["NM-1000"]["delivery_date"], any_revision
    for bad in ({"lines": []}, {"lines": [{**question["lines"][0], "quantity": {"value": "0", "unit": "EA"}}]},
                {**question, "tenant_id": TENANT}, {"lines": [{**question["lines"][0], "sku": "nm 1000"}]}):
        assert call("/v1/procurement/delivery-date-proposal", bad)[0] == 400, bad
    status, _, unknown = call("/v1/procurement/delivery-date-proposal",
                              {"lines": [{"sku": f"NM-X{uuid4().hex[:8].upper()}", "quantity": {"value": "1", "unit": "EA"}}]})
    assert status == 200 and unknown["delivery_date"] is None, unknown
    assert unknown["lines"][0]["unknown"] == "unknown_article", unknown
    assert orders_of(order["id"]) == []

    # Creating the drafts is an explicit, idempotent command of a permitted person.
    create = {"command_id": str(uuid4())}
    assert call(base + "/purchase-orders", create, subject="synthetic-writer")[0] == 403
    assert call(base + "/purchase-orders", {**create, "tenant_id": TENANT})[0] == 400
    status, _, created = call(base + "/purchase-orders", create)
    assert status == 201, created
    [draft] = created["purchase_orders"]
    assert draft["state"] == "draft" and draft["purchase_order_number"] is None and draft["revision"] == 1
    assert [line["sku"] for line in draft["lines"]] == ["NM-1000"]
    status, _, replay = call(base + "/purchase-orders", create)
    assert status == 200 and replay == created, replay
    status, _, again = call(base + "/purchase-orders", {"command_id": str(uuid4())})
    assert status == 201 and again["purchase_orders"] == [], again
    drafted = parts(order["id"])["NM-1000"]
    assert (drafted["drafted"]["value"], drafted["missing"]["value"]) == ("2", "0")

    # The spare part gets a supplier: the next command buys only what is still missing.
    set_commercial("NM-2000", kind="spare_part", purchase_price=price("35.5"),
                   preferred_supplier={"partner_id": spares["id"], "lead_time_days": 0})
    status, _, more = call(base + "/purchase-orders", {"command_id": str(uuid4())})
    assert status == 201 and more["unresolved"] == []
    assert [o["supplier"]["id"] for o in more["purchase_orders"]] == ([spares["id"]] if spare_missing else [])

    # Issue: the number comes from the shared purchase order sequence.
    assert call(ATTENTION, bearer=None)[0] == 401
    assert call(ATTENTION, subject="synthetic-reader")[0] == 403
    for scope in ((OTHER_TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION)):
        assert call(ATTENTION, scope=scope)[0] == 403
    assert call(ATTENTION + "?tenant_id=" + TENANT)[0] == 400
    assert orders_of(order["id"], unconfirmed="true") == []
    baseline = attention_today()
    path = f"/v1/procurement/order-purchase-orders/{draft['purchase_order_id']}"
    issue = {"command_id": str(uuid4()), "expected_revision": 1}
    assert call(path + "/issue", issue, subject="synthetic-writer")[0] == 403
    assert printed(path)[0] == 409  # a draft has no document yet
    status, _, issued = call(path + "/issue", issue)
    assert status == 200 and issued["state"] == "issued" and issued["revision"] == 2, issued
    assert issued["purchase_order_number"].startswith("PO-") and issued["issued_at"]
    assert call(path + "/issue", issue)[2] == issued
    assert call(path + "/issue", {**issue, "command_id": str(uuid4())})[0] == 409
    assert call(path)[2] == issued
    status, media, document = printed(path)
    assert (status, media) == (200, "application/pdf") and document.startswith(b"%PDF-"), status
    assert issued["purchase_order_number"].encode() in document
    assert printed(path)[2] == document == printed(path + "/issued")[2]
    assert printed(path, subject="synthetic-goods-receiver")[0] == 403
    ordered = parts(order["id"])["NM-1000"]
    assert (ordered["drafted"]["value"], ordered["ordered"]["value"]) == ("0", "2")
    # The issued purchase order is now a source the date can name.
    status, _, proposed_date = call(base + "/delivery-date-proposal")
    assert status == 200, proposed_date
    dated(proposed_date, proposed_date["today"])

    # Overdue: issued, the expected date has passed, nothing received. Fault injection moves
    # the expected date into the past.
    assert orders_of(order["id"], overdue="true") == []
    assert orders_of(order["id"], unconfirmed="true") == [issued]
    assert attention_today() == {**baseline, "unconfirmed": baseline["unconfirmed"] + 1}
    key = {"_id": issued["purchase_order_id"], "tenantId": TENANT, "organizationId": ORGANIZATION}
    assert mongo_eval(COMPOSE, "print(db.getSiblingDB('procurement').order_purchase_orders.updateOne("
                      f"{json.dumps(key)}, {{$set: {{expectedDate: '2000-01-03'}}}}).modifiedCount)") == 1
    [late] = orders_of(order["id"], overdue="true")
    assert orders_of(order["id"], overdue="true", unconfirmed="true") == [late]
    assert attention_today() == {key: count + 1 for key, count in baseline.items()}
    assert late["purchase_order_id"] == issued["purchase_order_id"] and late["overdue"] is True
    status, _, table = call("/v1/assistant/tools/supplier_reliability", {})
    assert status == 200 and any(row["code"] == late["supplier"]["code"] and row["overdue"] >= 1
                                 for row in table["rows"]), table
    status, _, page = call("/v1/procurement/order-purchase-orders?overdue=true&limit=50")
    assert status == 200 and issued["purchase_order_id"] in [row["purchase_order_id"] for row in page["items"]]
    assert call("/v1/procurement/order-purchase-orders?state=delivered")[0] == 400

    # Cancelling returns what it covered to missing.
    cancel = {"command_id": str(uuid4()), "expected_revision": 2, "reason": "Supplier cannot deliver"}
    assert call(path + "/cancellation", {**cancel, "reason": " padded"})[0] == 400
    status, _, cancelled = call(path + "/cancellation", cancel)
    assert status == 200 and cancelled["state"] == "cancelled" and not cancelled["overdue"], cancelled
    # The cancellation is a document of its own; the order the supplier got stays, also after the
    # dates of the record changed.
    cancellation = printed(path)[2]
    assert b"Supplier cannot deliver" in cancellation and printed(path + "/issued")[2] == document
    assert printed(path + "/issued", subject="synthetic-goods-receiver")[0] == 403
    assert orders_of(order["id"], unconfirmed="true") == []
    assert attention_today() == baseline
    assert parts(order["id"])["NM-1000"]["missing"]["value"] == "2"
    stock_purchasing(spares)
    print("Order purchasing checks passed")


def stock_purchasing(spares):
    """Buy for stock without a Sales order (#681): reorder below the minimum stock, and a stated
    purchase order with an article line and a text line that creates no stock."""
    sku = f"SYN-STOCK-{uuid4().hex[:8].upper()}"
    set_commercial(sku, kind="spare_part", purchase_price=price("12.5"), minimum_stock={"value": "20", "unit": "EA"},
                   preferred_supplier={"partner_id": spares["id"], "lead_time_days": 10,
                                       "supplier_article_number": "SP-4711"})
    assert call("/v1/procurement/reorder-proposal", subject="synthetic-reader")[0] == 403

    def below():
        status, _, proposal = call("/v1/procurement/reorder-proposal")
        assert status == 200, proposal
        return [row for row in proposal["articles"] if row["sku"] == sku], proposal

    # Who reads purchase orders without the right to purchase prices is told why nothing is priced.
    status, _, hidden = call("/v1/procurement/reorder-proposal", subject="synthetic-mb-sales")
    assert status == 200 and hidden["purchase_orders"] == [], hidden
    assert {row["reason"] for row in hidden["unresolved"] if row["sku"] == sku} == {"purchase_price_withheld"}, hidden
    [row], proposal = below()
    # Nothing in stock, nothing on order, nobody waiting: buy up to the minimum.
    assert (row["available"]["value"], row["on_order"]["value"], row["reorder"]["value"]) == ("0", "0", "20"), row
    [line] = [line for order in proposal["purchase_orders"] for line in order["lines"] if line.get("sku") == sku]
    assert line["quantity"]["value"] == "20" and line["net"] == {"amount": "250.00", "currency": "EUR"}, line
    assert line["supplier_article_number"] == "SP-4711", line

    # A stated order: five of the article and a tool as text. Validation before any read.
    stated = {"command_id": str(uuid4()), "supplier_id": spares["id"], "lines": [
        {"sku": sku, "quantity": {"value": "5", "unit": "EA"}},
        {"text": "Synthetic torque wrench", "quantity": {"value": "1", "unit": "EA"}, "unit_price": price("89")}]}
    path = "/v1/procurement/order-purchase-orders"
    assert call(path, stated, subject="synthetic-reader")[0] == 403
    assert call(path, {**stated, "lines": [{"text": "No price", "quantity": {"value": "1", "unit": "EA"}}]})[0] == 400
    assert call(path, {**stated, "lines": []})[0] == 400
    assert call(path, {**stated, "lines": [{"sku": "SYN-NO-SUCH-ARTICLE", "quantity": {"value": "1", "unit": "EA"}}]})[0] == 409
    assert call(path, {**stated, "supplier_id": str(uuid4())})[0] == 409
    status, _, draft = call(path, stated)
    assert status == 201 and draft["state"] == "draft" and draft["sales_order_id"] is None, draft
    assert draft["total"] == {"amount": "151.50", "currency": "EUR"}, draft
    text = draft["lines"][1]
    assert "sku" not in text and text["name"] == "Synthetic torque wrench", text
    # The supplier article number is a snapshot on the article line only (#686).
    assert draft["lines"][0]["supplier_article_number"] == "SP-4711" and "supplier_article_number" not in text
    status, _, again = call(path, stated)
    assert status == 200 and again == draft, again

    # The draft counts, though nothing is on order yet: the reorder is now 15.
    [row], _ = below()
    assert [row[key]["value"] for key in ("on_order", "drafted", "reorder")] == ["0", "5", "15"], row

    # Issued; Inventory expecting only the article line and the receipt are checked in goods_receipt.py.
    issue = {"command_id": str(uuid4()), "expected_revision": 1}
    status, _, issued = call(f"{path}/{draft['purchase_order_id']}/issue", issue)
    assert status == 200 and issued["state"] == "issued", issued

    without_prices(f"{path}/{issued['purchase_order_id']}", issued)

    # Saving the reorder proposal drafts what is still below the minimum, once.
    reorder = {"command_id": str(uuid4())}
    status, _, created = call("/v1/procurement/reorder-purchase-orders", reorder)
    assert status == 201, created
    mine = [order for order in created["purchase_orders"] if any(line.get("sku") == sku for line in order["lines"])]
    assert len(mine) == 1 and mine[0]["sales_order_id"] is None and mine[0]["state"] == "draft", created
    assert call("/v1/procurement/reorder-purchase-orders", reorder)[2] == created
    assert below()[0] == []
    article_versions(sku, draft, mine[0])
    price_history(sku, spares, issued)


def without_prices(path, order):
    """Sales and the warehouse read the purchase order, not its prices: on no route."""
    secret = ("unit_price", "net", "total", "price_break_from", "cheaper_break")
    number = order["purchase_order_number"]
    assert call(path)[2]["total"] == order["total"] and "prices_withheld" not in call(path)[2]
    for subject in ("synthetic-procurement-observer", "synthetic-mb-sales"):
        status, _, seen = call(path, subject=subject)
        expected = {key: value for key, value in order.items() if key != "total"}
        expected["lines"] = [{key: value for key, value in line.items() if key not in secret}
                             for line in order["lines"]]
        seen.pop("tags", None)
        assert status == 200 and seen == {**expected, "prices_withheld": True}, seen
        for other in (f"/v1/procurement/order-purchase-orders/by-number/{number}",
                      f"/v1/procurement/order-purchase-orders?purchase_order_number={number}"):
            status, _, body = call(other, subject=subject)
            text = json.dumps(body)
            assert status == 200 and '"prices_withheld": true' in text, body
            assert not any(f'"{field}"' in text for field in secret), body
        status, _, timeline = call(f"/v1/procurement/timeline/order-purchase-order/{order['purchase_order_id']}",
                                   subject=subject)
        assert status == 200 and '"total"' not in json.dumps(timeline), timeline
        assert all(entry["attachments"] == [] for entry in timeline["entries"]), timeline
        assert printed(path, subject)[0] == 403
        status, _, table = call("/v1/assistant/tools/open_po_lines", {}, subject=subject)
        assert status == 200 and "price" not in json.dumps(table["rows"]), table


def article_versions(sku, issued, drafted):
    """Lines order the current released version (#753); after a release, the open lines on the
    older version are listed for the buyer."""
    master = {"origin": "http://127.0.0.1:8080", "subject": "synthetic-article-steward"}
    status, _, article = call(f"/v1/articles:find-by-sku?sku={sku}", **master)
    first = article["current_version"]
    for order in (issued, drafted):
        [line] = [line for line in order["lines"] if line.get("sku") == sku]
        assert line["article_version"] == {"article_id": article["id"], "version_id": first["id"],
                                           "label": "v1.0"}, line
    versions = f"/v1/articles/{article['id']}/versions"
    status, _, draft = call(versions, {"reason": "Synthetic thicker plate"}, **master)
    assert status == 201, draft
    status, _, released = call(f"{versions}/{draft['id']}/release",
                               {"expected_revision": 1, "replaces_previous": True}, **master)
    assert status == 200 and released["label"] == "v1.1", released
    status, _, initial = call(f"/v1/articles:initial-versions?skus={sku},UNKNOWN-753", **master)
    assert status == 200 and initial["items"] == [
        {"sku": sku, "article_id": article["id"], "version_id": first["id"]}], initial
    assert call(f"/v1/articles:initial-versions?skus={sku},{sku}", **master)[0] == 400
    lines = "/v1/procurement/order-purchase-orders:other-version-lines"
    status, _, older = call(f"{lines}?sku={sku}&version_id={released['id']}")
    assert status == 200 and not older["truncated"], older
    assert sorted((line["purchase_order_id"], line["article_version"]["label"]) for line in older["items"]) \
        == sorted((order["purchase_order_id"], "v1.0") for order in (issued, drafted)), older
    status, _, none = call(f"{lines}?sku={sku}&version_id={first['id']}")
    assert status == 200 and none["items"] == [], none
    assert call(f"{lines}?sku={sku}")[0] == 400


def price_history(sku, spares, first):
    """What the article cost (ui#479): the issued order counts, the draft of the reorder does not."""
    path = f"/v1/procurement/price-history?sku={sku}"
    status, _, history = call(path)
    assert status == 200 and history["period"] == "6m" and history["trend"] is None, history
    [point] = history["points"]
    assert point == history["current"] and point["purchase_order_number"] == first["purchase_order_number"], history
    assert point["unit_price"] == price("12.5") and point["article_version"]["label"] == "v1.0", point

    # The article gets cheaper: the next purchase is low against the median of both.
    set_commercial(sku, kind="spare_part", purchase_price=price("1000", per="100"),
                   preferred_supplier={"partner_id": spares["id"], "lead_time_days": 10})
    orders = "/v1/procurement/order-purchase-orders"
    status, _, draft = call(orders, {"command_id": str(uuid4()), "supplier_id": spares["id"], "lines": [
        {"sku": sku, "quantity": {"value": "2", "unit": "EA"}}]})
    assert status == 201, draft
    assert call(path)[2] == history
    second = f"{orders}/{draft['purchase_order_id']}"
    assert call(second + "/issue", {"command_id": str(uuid4()), "expected_revision": 1})[0] == 200
    status, _, history = call(path + f"&period=1w&supplier_id={spares['id']}")
    assert status == 200 and [p["unit_price"] for p in history["points"]] == [price("12.5"), price("10")], history
    assert history["current"]["article_version"]["label"] == "v1.1", history
    assert history["trend"] == {"level": "low", "deviation_percent": "-11.1", "low": price("10"),
                                "median": price("11.25"), "high": price("12.5")}, history
    assert history["periods"] == ["1w", "1m", "3m", "6m", "1y"] and not history["truncated"], history
    assert [row["id"] for row in history["suppliers"]] == [spares["id"]] and history["other_currencies"] == []
    assert call(path + f"&supplier_id={uuid4()}")[2]["current"] is None

    # A cancelled order was not bought.
    assert call(second + "/cancellation", {"command_id": str(uuid4()), "expected_revision": 2,
                                           "reason": "Synthetic cancellation"})[0] == 200
    assert call(path)[2]["points"] == [point]

    # Every figure is a purchase price: refused as a whole to who may not see them.
    for subject in ("synthetic-procurement-observer", "synthetic-mb-sales", "synthetic-reader"):
        status, headers, problem = call(path, subject=subject)
        assert status == 403 and is_problem(problem, 403), (subject, problem)
    assert call(path, bearer=None)[0] == 401
    for bad in ("/v1/procurement/price-history", path + "&period=2y", path + "&supplier_id=x", path + "&page=1"):
        assert call(bad)[0] == 400, bad
    assert call(path.replace(sku, "SYN-NEVER-BOUGHT"))[2]["current"] is None


if __name__ == "__main__":
    main()
