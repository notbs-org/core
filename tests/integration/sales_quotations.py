"""Exercise the Sales quotation lifecycle over HTTP against a Mongo replica set."""
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta, timezone
import json
import subprocess
from urllib.error import HTTPError
from urllib.request import Request, urlopen
from uuid import uuid4
from zoneinfo import ZoneInfo

from delivery import eventually
import sales_calculation
from identity_fixture import ACTOR, ORGANIZATION, OTHER_ORGANIZATION, OTHER_TENANT, TENANT, token
from sales_confirmation import COMPOSE, mongo_confirmation
from sales_drafts import ORDERS, ORIGIN, directory, post
from smoke import is_problem, mongo_eval, printed, request, wait_until_ready


QUOTES = "/v1/sales/quotations"


def sales(path, payload=None, **options):
    body = None if payload is None else json.dumps(payload).encode()
    return request(path, body, origin=ORIGIN, **options)


def deadline(seconds):
    return (datetime.now(timezone.utc) + timedelta(seconds=seconds)).isoformat()


def each(value):
    return {"value": value, "unit": "EA"}


def eur(amount):
    return {"amount": amount, "currency": "EUR"}


def new_offer(offer, **options):
    return sales(QUOTES, {"id": str(uuid4()), "offer": offer}, **options)


def single(offer, **line):
    return {**offer, "lines": [{**offer["lines"][0], **line}]}


def order_fields(offer):
    line = offer["lines"][0]
    return {"customer_id": offer["customer_id"], "sku": line["sku"],
            "product_revision": line["product_revision"], "quantity": line["quantity"]}


def pdf(path):
    req = Request(ORIGIN + path + "/pdf", headers={
        "Authorization": f"Bearer {token()}", "X-Nabs-Tenant": TENANT,
        "X-Nabs-Organization": ORGANIZATION,
    })
    try:
        response = urlopen(req, timeout=7)
    except HTTPError as exc:
        response = exc
    with response:
        return response.status, response.headers, response.read()


def change_price(old, new):
    # Fixture-only catalog mutation; Sales reads the actual Manufacturing HTTP API.
    selector = json.dumps({
        "_id": {"tenant": TENANT, "organization": ORGANIZATION},
        "catalog.products": {"$elemMatch": {"sku": "NM-1000", "revision": "A", "price_eur": old}},
    })
    update = json.dumps({"$set": {"catalog.products.$.price_eur": new}})
    assert mongo_eval(COMPOSE, "print(db.getSiblingDB('manufacturing').catalogs.updateOne("
                      f"{selector}, {update}).modifiedCount)") == 1


def edit_quotation(quotation_id, update):
    """Fault injection: changes a stored quotation behind Sales' back."""
    selector = json.dumps({"tenant_id": TENANT, "organization_id": ORGANIZATION, "id": quotation_id})
    assert mongo_eval(COMPOSE, "print(db.getSiblingDB('sales').quotations.updateOne("
                      f"{selector}, {json.dumps(update)}).modifiedCount)") == 1


def berlin(day):
    """The moment a German day ends."""
    return datetime.fromisoformat(day).replace(tzinfo=ZoneInfo("Europe/Berlin")) + timedelta(days=1)


def lifecycle(offer):
    client_input = {"id": str(uuid4()), "offer": offer}
    path = f"{QUOTES}/{client_input['id']}"
    assert sales(QUOTES, {**client_input, "offer": {**offer, **order_fields(offer)}})[0] == 400
    assert sales(QUOTES, {**client_input, "offer": single(offer, quantity=each("3.5"))})[0] == 422
    assert sales(QUOTES, {**client_input, "offer": single(offer, quantity="3")})[0] == 400
    assert sales(path)[0] == 404
    with ThreadPoolExecutor(max_workers=2) as pool:
        first, second = pool.map(lambda _: sales(QUOTES, client_input), range(2))
    assert sorted((first[0], second[0])) == [200, 201]
    original = first[2]
    assert second[2] == original and first[1]["Cache-Control"] == "no-store"
    assert original["status"] == "draft" and original["revision"] == 1
    assert "quotation_number" not in original
    assert sales(QUOTES, {**client_input, "offer": single(offer, quantity=each("5"))})[0] == 409
    assert sales(path + "/accept", {"expected_revision": 1})[0] == 409
    assert sales(path + "/issue", {"expected_revision": 1, "valid_until": deadline(-60)})[0] == 422
    assert pdf(path)[0] == 409

    def update(revision):
        return sales(path, {"expected_revision": revision, "offer": single(offer, quantity=each("10"))},
                     method="PUT")

    status, _, revised = update(1)
    assert status == 200 and revised["revision"] == 2 and revised["offer"]["total"] == eur("24900.00")
    assert update(1)[0] == 409
    assert sales(QUOTES, client_input)[2] == original
    assert sales(path + "/issue", {"expected_revision": 1, "valid_until": deadline(120)})[0] == 409
    status, _, issued = sales(path + "/issue", {"expected_revision": 2, "valid_until": deadline(120)})
    assert status == 200 and issued["status"] == "issued" and issued["revision"] == 3
    assert issued["quotation_number"].startswith("SQ-") and issued["issued_by"] == ACTOR
    assert issued["issued_revision"] == 3 and issued["offer"] == revised["offer"]
    assert update(3)[0] == 409
    assert sales(path + "/accept", {"expected_revision": 2})[0] == 409
    status, headers, document = pdf(path)
    assert status == 200 and headers["Content-Type"] == "application/pdf"
    assert headers["Content-Disposition"] == f'inline; filename="{issued["quotation_number"]}.pdf"'
    assert document.startswith(b"%PDF-1.4") and issued["quotation_number"].encode() in document
    # Valid through the whole day the deadline falls on, in the time zone of the company.
    until = datetime.fromisoformat(issued["valid_until"])
    assert until == berlin(issued["valid_through"]) and until > datetime.now(timezone.utc)
    assert german(issued["valid_through"]) in document
    # The stored bytes are served, whatever happens to the record or the program.
    edit_quotation(issued["id"], {"$set": {"issuance.valid_through": "2001-02-03"}})
    assert pdf(path)[2] == document
    edit_quotation(issued["id"], {"$set": {"issuance.valid_through": issued["valid_through"]}})
    return client_input, original, issued


def verify_scope(path, command):
    observer = token(subject="synthetic-quotation-observer")
    operator = token(subject="synthetic-quotation-operator")
    tool = "/v1/assistant/tools/open_quotations"
    status, _, table = sales(tool, {}, bearer=observer)
    assert status == 200 and any(path.endswith(row["quotation_id"]) for row in table["rows"]), table
    assert sales(tool, {}, bearer=token(subject="synthetic-sales-observer"))[0] == 403
    assert sales(tool, {"status": "draft"}, bearer=observer)[0] == 422
    assert sales(path, bearer=None)[0] == 401
    assert sales(path, bearer=token(subject="synthetic-sales-observer"))[0] == 403
    assert sales(path, bearer=observer)[0] == 200
    assert sales(path + "/accept", {"expected_revision": 3}, bearer=observer)[0] == 403
    assert sales(path + "/conversion", command, bearer=observer)[0] == 403
    for foreign in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)):
        assert sales(path, bearer=operator, scope=foreign)[0] == 404
        assert sales(tool, {}, bearer=operator, scope=foreign)[2]["total"] == 0
        assert sales(path + "/accept", {"expected_revision": 3}, bearer=operator, scope=foreign)[0] == 404
        assert sales(path + "/conversion", command, bearer=operator, scope=foreign)[0] == 404
        assert sales(QUOTES, bearer=operator, scope=foreign)[2] == {"items": [], "next_after": None}


def verify_terminal_offers(offer, accepted_number):
    declined, expiring = [new_offer(offer)[2] for _ in range(2)]
    declined_path = f"{QUOTES}/{declined['id']}"
    expiring_path = f"{QUOTES}/{expiring['id']}"
    status, _, issued_decline = sales(declined_path + "/issue", {
        "expected_revision": 1, "valid_until": deadline(120),
    })
    assert status == 200 and issued_decline["quotation_number"] != accepted_number
    status, _, declined = sales(declined_path + "/decline", {"expected_revision": 2})
    assert status == 200 and declined["status"] == "declined"
    assert sales(declined_path + "/decline", {"expected_revision": 2})[0:3:2] == (200, declined)
    assert sales(declined_path + "/accept", {"expected_revision": 2})[0] == 409
    assert sales(declined_path + "/accept", {"expected_revision": 3})[0] == 409

    today = datetime.now(ZoneInfo("Europe/Berlin")).date()
    issue = {"expected_revision": 1, "valid_until": str(today - timedelta(days=1))}
    assert sales(expiring_path + "/issue", issue)[0] == 422
    assert sales(expiring_path + "/issue", {**issue, "valid_until": "2099-02-30"})[0] == 422
    status, _, issued_expiry = sales(expiring_path + "/issue", {**issue, "valid_until": str(today)})
    assert status == 200 and issued_expiry["status"] == "issued"
    assert issued_expiry["valid_through"] == str(today)
    assert datetime.fromisoformat(issued_expiry["valid_until"]) == berlin(str(today))
    edit_quotation(expiring["id"], {"$set": {"issuance.valid_until": deadline(-1)}})
    issued_expiry["valid_until"] = sales(expiring_path)[2]["valid_until"]
    expired = sales(expiring_path)[2]
    assert expired == {**issued_expiry, "status": "expired"}
    for outcome in ("accept", "decline"):
        status, headers, problem = sales(f"{expiring_path}/{outcome}", {"expected_revision": 2})
        assert status == 422 and is_problem(problem, 422)
        assert headers["Content-Type"] == "application/problem+json"
        assert sales(f"{expiring_path}/{outcome}", {"expected_revision": 1})[0] == 409
    assert pdf(expiring_path)[0] == 200
    for path, revision in ((declined_path, 3), (expiring_path, 2)):
        assert sales(path + "/conversion", {
            "expected_revision": revision, "command_id": str(uuid4()), "order_id": str(uuid4()),
        })[0] == 409

    first = sales(QUOTES + "?limit=1")[2]
    assert len(first["items"]) == 1 and first["next_after"] == first["items"][0]["id"]
    page = sales(f"{QUOTES}?limit=2&after={first['next_after']}")[2]
    all_quotes = sales(QUOTES)[2]["items"]
    assert first["items"] + page["items"] == all_quotes[:3]
    assert page["next_after"] == page["items"][-1]["id"]
    created = [item["created_at"] for item in all_quotes]
    assert created == sorted(created, reverse=True), "newest first"
    assert sales(QUOTES + "?limit=51")[0] == 400

    # Issued quotations by number, exactly or by its beginning, paged like the plain list.
    numbers = sorted({accepted_number, issued_decline["quotation_number"],
                      issued_expiry["quotation_number"]})
    status, _, outstanding = sales("/v1/assistant/tools/open_quotations", {})
    assert status == 200 and not set(numbers).intersection(row["quotation_number"] for row in outstanding["rows"])
    exact = sales(f"{QUOTES}?quotation_number={numbers[0]}")[2]["items"]
    assert [item["quotation_number"] for item in exact] == numbers[:1]
    assert sales(f"{QUOTES}/by-number/{numbers[0]}")[:3:2] == (200, exact[0])
    assert sales(f"{QUOTES}/by-number/SQ-99999999")[0] == 404
    prefixed = sales(f"{QUOTES}?number_prefix=sq-0")[2]["items"]
    assert {item["quotation_number"] for item in prefixed} >= set(numbers)
    assert all(item["quotation_number"].startswith("SQ-0") for item in prefixed)
    created = [item["created_at"] for item in prefixed]
    assert created == sorted(created, reverse=True), "newest first"
    head = sales(f"{QUOTES}?number_prefix=SQ-&limit=1")[2]
    rest = sales(f"{QUOTES}?number_prefix=SQ-&limit=50&after={head['next_after']}")[2]["items"]
    assert len(head["items"]) == 1 and head["items"] + rest == sales(f"{QUOTES}?number_prefix=SQ&limit=50")[2]["items"]
    assert sales(f"{QUOTES}?number_prefix={numbers[-1]}9")[2]["items"] == []
    for wrong in ("number_prefix=SO-1", "number_prefix=SQ-.*", "number_prefix=",
                  f"number={numbers[0]}&number_prefix=SQ", "number=SQ-12"):
        assert sales(f"{QUOTES}?{wrong}")[0] == 400, wrong


def convert_and_verify(path, offer, issued, command):
    def convert(payload, **options):
        return sales(path + "/conversion", payload, **options)

    assert convert(command)[0] == 409  # Issued, but no customer acceptance.
    change_price("2490.00", "2500.07")
    try:
        status, _, new_price = new_offer(offer)
        assert status == 201 and new_price["offer"]["lines"][0]["unit_price"] == {
            "amount": "2500.07", "currency": "EUR", "per": each("1")}
        assert new_price["offer"]["lines"][0]["net"] == eur("7500.21")
        issued_pdf = pdf(path)[2]
        status, _, accepted = sales(path + "/accept", {"expected_revision": 3})
        assert status == 200 and accepted["status"] == "accepted" and accepted["revision"] == 4
        assert sales(path + "/accept", {"expected_revision": 3})[0:3:2] == (200, accepted)
        assert sales(path + "/decline", {"expected_revision": 3})[0] == 409
        assert pdf(path)[2] == issued_pdf
        assert accepted["offer"] == issued["offer"]
        assert accepted["decision"]["outcome"] == "accepted"
        assert accepted["decision"]["recorded_by"] == ACTOR
        assert convert({**command, "expected_revision": 3})[0] == 409
        occupied = str(uuid4())
        assert post({"id": occupied, **order_fields(offer)})[0] == 201
        assert convert({**command, "order_id": occupied})[0] == 409
        assert sales(path)[2] == accepted  # A duplicate order ID rolls back the quote write.

        alternate = {**command, "command_id": str(uuid4()), "order_id": str(uuid4())}
        with ThreadPoolExecutor(max_workers=3) as pool:
            results = list(pool.map(convert, [command, command, alternate]))
        assert sum(status == 201 for status, _, _ in results) == 1
        winner = next(index for index, result in enumerate(results) if result[0] == 201)
        order = results[winner][2]
        winning_command, losing_command = (alternate, command) if winner == 2 else (command, alternate)
        if winner == 2:
            assert [result[0] for result in results] == [409, 409, 201]
        else:
            assert results[1 - winner][0] == 200 and results[1 - winner][2] == order
            assert results[2][0] == 409
        status, _, replay = convert(winning_command)
        assert status == 200 and replay == order
        assert convert(losing_command)[0] == 409
        assert sales(f"{ORDERS}/{losing_command['order_id']}")[0] == 404
    finally:
        change_price("2500.07", "2490.00")

    operator = token(subject="synthetic-quotation-operator")
    assert convert(winning_command, bearer=operator)[0] == 409
    assert convert({**winning_command, "expected_revision": 5})[0] == 409
    # The conversion confirms the order: number and order event in the same write.
    assert order["status"] == "confirmed" and order["revision"] == 2
    assert order["order_number"].startswith("SO-")
    assert order["customer"] == issued["offer"]["customer"]
    quoted = issued["offer"]["lines"][0]
    assert order["line"] == {**quoted, "id": order["line"]["id"]}
    assert order["line"]["id"] != quoted["id"]
    assert order["total"] == eur("24900.00") and order["currency"] == "EUR"
    assert order["source_quotation"] == {
        "id": issued["id"], "quotation_number": issued["quotation_number"], "accepted_revision": 4,
    }
    assert post({"id": order["id"], **order_fields(offer), "quantity": each("10")})[0] == 409
    order_path = f"{ORDERS}/{order['id']}"
    assert sales(order_path)[2] == order
    assert sales(order_path + "/confirmation", {"expected_revision": 1, "command_id": str(uuid4())})[0] == 409
    assert directory(order_id=order["id"])[2]["items"] == [{"order_number": order["order_number"], "order": order}]
    quote = sales(path)[2]
    assert quote["status"] == "accepted" and quote["revision"] == 5
    assert quote["quotation_number"] == issued["quotation_number"]
    assert quote["offer"] == issued["offer"] and quote["decision"] == accepted["decision"]
    assert quote["conversion"]["order_id"] == order["id"]

    outbox = json.loads(mongo_confirmation(order["id"])["envelope_json"])
    assert outbox["messageType"].endswith(".sales.event.order.confirmed.v2")
    assert outbox["payload"] == {"orderId": order["id"], "customerId": order["customer"]["id"], "revision": 2, "lines": [{
        "lineId": order["line"]["id"], "sku": quoted["sku"],
        "productRevision": quoted["product_revision"], "quantity": each("10"),
    }]}

    subprocess.run([*COMPOSE, "restart", "sales"], check=True, timeout=45)
    wait_until_ready(ORIGIN)
    status, _, replay = convert(winning_command)
    assert status == 200 and replay == order
    assert sales(order_path)[2] == order and sales(path)[2] == quote


def verify_multi_line(customer_id):
    line = {"sku": "NM-1000", "product_revision": "A", "quantity": each("2")}
    offer = {"customer_id": customer_id, "discount_percent": "5", "lines": [
        line,
        {"sku": "NM-2000", "product_revision": "A", "quantity": each("3"), "discount_percent": "12.5"},
        {**line, "quantity": each("1"),
         "unit_price": {"amount": "1999.995", "currency": "EUR", "per": each("1")}},
    ], "delivery_date": "2099-03-15"}
    assert new_offer({**offer, "delivery_date": "2000-01-01"})[0] == 422
    assert new_offer({**offer, "delivery_date": "15.03.2099"})[0] == 400
    assert new_offer({**offer, "lines": [line] * 51})[0] == 422
    assert new_offer({**offer, "lines": [{**line, "sku": "NM-9999"}]})[0] == 422
    assert new_offer({**offer, "discount_percent": "100.5"})[0] == 422
    assert new_offer({**offer, "discount_percent": "2.50"})[0] == 400
    assert new_offer({**offer, "lines": [line] * 50})[0] == 201
    status, _, draft = new_offer(offer)
    assert status == 201 and draft["offer"]["currency"] == "EUR"
    assert draft["offer"]["delivery_date"] == "2099-03-15"
    lines = draft["offer"]["lines"]
    assert [item["net"] for item in lines] == [eur("4980.00"), eur("2336.25"), eur("2000.00")]
    assert [item["unit_price"]["amount"] for item in lines] == ["2490", "890", "1999.995"]
    assert lines[1]["discount_percent"] == "12.5" and "discount_percent" not in lines[0]
    assert len({item["id"] for item in lines}) == 3
    # 9316.25 × 5 % = 465.8125 → 465.81, rounded once.
    assert draft["offer"]["subtotal"] == eur("9316.25")
    assert draft["offer"]["discount"] == {"percent": "5", "amount": eur("465.81")}
    assert draft["offer"]["total"] == eur("8850.44")

    path = f"{QUOTES}/{draft['id']}"
    status, _, issued = sales(path + "/issue", {"expected_revision": 1, "valid_until": deadline(600)})
    assert status == 200 and issued["offer"] == draft["offer"]
    status, headers, document = pdf(path)
    assert status == 200 and headers["Content-Type"] == "application/pdf" and headers["Cache-Control"] == "no-store"
    # CUS-ATLAS reads German documents.
    assert b"(8.850,44 EUR)" in document and b"(-465,81 EUR)" in document and pdf(path)[2] == document
    assert b"(Wunschtermin)" in document and b"(15.03.2099)" in document
    status, _, accepted = sales(path + "/accept", {"expected_revision": 2})
    assert status == 200 and accepted["status"] == "accepted"
    convert_multi_line(path, accepted)


def verify_earlier_documents(offer):
    """Quotations issued before documents were stored: fixed once, valid through their day."""
    draft = new_offer(offer)[2]
    path = f"{QUOTES}/{draft['id']}"
    assert sales(path + "/issue", {"expected_revision": 1, "valid_until": "2099-07-20"})[0] == 200
    edit_quotation(draft["id"], {"$set": {"issuance.valid_until": "2099-07-20T15:00:00Z"},
                                 "$unset": {"issuance.valid_through": ""}})
    assert mongo_eval(COMPOSE, "const sales = db.getSiblingDB('sales'); sales.issued_documents.deleteMany({});"
                      "print(sales.issued_documents_state.deleteMany({}).deletedCount)") == 1
    subprocess.run([*COMPOSE, "restart", "sales"], check=True, timeout=45)
    wait_until_ready(ORIGIN)
    saved = sales(path)[2]
    assert (saved["valid_through"], saved["valid_until"]) == ("2099-07-20", "2099-07-20T22:00:00Z"), saved
    eventually(lambda: mongo_eval(COMPOSE, "print(db.getSiblingDB('sales')"
                                  ".issued_documents_state.countDocuments())") == 1, "earlier documents")
    document = pdf(path)[2]
    assert german("2099-07-20") in document
    edit_quotation(draft["id"], {"$set": {"issuance.valid_through": "2001-02-03"}})
    assert pdf(path)[2] == document
    # A stored document that was damaged is refused, never served.
    key = json.dumps({"key": f"quotation/{draft['id']}/v1"})
    assert mongo_eval(COMPOSE, "print(db.getSiblingDB('sales').issued_documents.updateOne("
                      f"{key}, {{$set: {{sha256: '0'}}}}).modifiedCount)") == 1
    assert pdf(path)[0] == 503


def german(day):
    year, month, date = day.split("-")
    return f"({date}.{month}.{year})".encode()


def order_pdf(order_id):
    return pdf(f"{ORDERS}/{order_id}")


def convert_multi_line(path, accepted):
    """Every quoted line converts; the order is confirmed, changed and cancelled before shipment."""
    offer = accepted["offer"]
    # Without a date of its own the order keeps the date the customer asked for.
    command = {"expected_revision": 3, "command_id": str(uuid4()), "order_id": str(uuid4())}
    past = {**command, "delivery_date": "2000-01-01"}
    status, _, problem = sales(path + "/conversion", past)
    assert status == 422 and is_problem(problem, 422)
    assert sales(path + "/conversion", {**command, "delivery_date": "15.03.2099"})[0] == 400
    status, _, order = sales(path + "/conversion", command)
    assert status == 201, status
    assert sales(path + "/conversion", command)[0:3:2] == (200, order)
    assert sales(path + "/conversion", {**command, "delivery_date": "2099-03-16"})[0] == 409
    assert order["status"] == "confirmed" and order["revision"] == 2 and "line" not in order
    assert order["delivery_date"] == "2099-03-15"
    assert [{**line, "id": None} for line in order["lines"]] == [
        {**line, "id": None} for line in offer["lines"]]
    assert not {line["id"] for line in order["lines"]} & {line["id"] for line in offer["lines"]}
    for field in ("customer", "currency", "subtotal", "discount", "total"):
        assert order[field] == offer[field], field
    order_path = f"{ORDERS}/{order['id']}"
    number = order["order_number"]
    outbox = json.loads(mongo_confirmation(order["id"])["envelope_json"])
    assert outbox["payload"] == {
        "orderId": order["id"], "customerId": order["customer"]["id"], "revision": 2, "deliveryDate": "2099-03-15",
        "lines": [{"lineId": line["id"], "sku": line["sku"], "productRevision": line["product_revision"],
                   "quantity": line["quantity"]} for line in order["lines"]],
    }
    status, headers, document = order_pdf(order["id"])
    assert status == 200 and headers["Content-Type"] == "application/pdf"
    assert headers["Content-Disposition"] == f'inline; filename="{number}-r2.pdf"'
    for text in (printed(f"Auftragsbestätigung {number}"), b"(15.03.2099)", b"(8.850,44 EUR)",
                 accepted["quotation_number"].encode()):
        assert text in document, text
    assert order_pdf(order["id"])[2] == document
    confirmed = document

    first, dropped, kept = (line["id"] for line in order["lines"])
    change = {"command_id": str(uuid4()), "expected_revision": 2, "delivery_date": "2099-04-01",
              "lines": [{"id": first, "quantity": each("4")}, {"id": kept, "quantity": each("1")},
                        {"sku": "NM-2000", "product_revision": "A", "quantity": each("1")}]}
    assert sales(order_path + "/change", {**change, "expected_revision": 1})[0] == 409
    assert sales(order_path + "/change", {**change, "delivery_date": "2000-01-01"})[0] == 422
    assert sales(order_path + "/change", {**change, "lines": [{"id": str(uuid4()), "quantity": each("1")}]})[0] == 422
    assert sales(order_path + "/change", {**change, "lines": [{"id": first, "quantity": each("1000001")}]})[0] == 422
    assert sales(order_path + "/change", {**change, "lines": [{"id": first}]})[0] == 400
    observer = token(subject="synthetic-sales-observer")
    assert sales(order_path + "/change", change, bearer=observer)[0] == 403
    status, _, changed = sales(order_path + "/change", change)
    assert status == 200 and changed["revision"] == 3 and changed["status"] == "confirmed"
    assert sales(order_path + "/change", change)[0:3:2] == (200, changed)
    assert sales(order_path + "/change", {**change, "command_id": str(uuid4())})[0] == 409
    assert [line["id"] for line in changed["lines"]][:2] == [first, kept] and dropped not in {
        line["id"] for line in changed["lines"]}
    # 4 × 2490 + 1 × 1999.995 → 2000.00 + 1 × 890 = 12850.00; 5 % = 642.50.
    assert [line["net"] for line in changed["lines"]] == [eur("9960.00"), eur("2000.00"), eur("890.00")]
    assert changed["subtotal"] == eur("12850.00") and changed["total"] == eur("12207.50")
    assert changed["discount"] == {"percent": "5", "amount": eur("642.50")}
    assert changed["delivery_date"] == "2099-04-01" and sales(order_path)[2] == changed
    event = mongo_eval(COMPOSE, "print(db.getSiblingDB('sales').orders.findOne("
        f"{{'tenant_id': '{TENANT}', 'organization_id': '{ORGANIZATION}', 'draft.id': {json.dumps(order['id'])}}},"
        "{_id: 0, events: 1}).events[0].envelope_json)")
    assert event["messageType"].endswith(".sales.event.order.changed.v1")
    assert event["payload"]["revision"] == 3 and len(event["payload"]["lines"]) == 3
    status, headers, document = order_pdf(order["id"])
    assert status == 200 and b"(12.207,50 EUR)" in document and b"(01.04.2099)" in document
    assert headers["Content-Disposition"] == f'inline; filename="{number}-r3.pdf"'
    # The confirmation the customer already has stays as it was issued, and the file links it.
    assert order_pdf(order["id"] + "/revisions/2")[2] == confirmed
    assert order_pdf(order["id"] + "/revisions/3")[2] == document
    assert order_pdf(order["id"] + "/revisions/9")[0] == 404
    linked = {item["href"] for entry in sales(f"/v1/sales/timeline/sales-order/{order['id']}")[2]["entries"]
              for item in entry.get("attachments", [])}
    assert linked == {f"{order_path}/revisions/{revision}/pdf" for revision in (2, 3)}, linked

    cancel = {"command_id": str(uuid4()), "expected_revision": 3, "reason": "Customer withdrew the order"}
    assert sales(order_path + "/cancellation", {**cancel, "reason": " "})[0] == 400
    status, _, cancelled = sales(order_path + "/cancellation", cancel)
    assert status == 200 and cancelled["status"] == "cancelled" and cancelled["revision"] == 4
    assert cancelled["cancellation"]["reason"] == cancel["reason"]
    assert cancelled["cancellation"]["cancelled_by"] == ACTOR
    assert sales(order_path + "/cancellation", cancel)[0:3:2] == (200, cancelled)
    assert sales(order_path + "/cancellation", {**cancel, "command_id": str(uuid4()),
                                               "expected_revision": 4})[0] == 422
    assert sales(order_path + "/change", {**change, "command_id": str(uuid4()),
                                         "expected_revision": 4})[0] == 422
    assert b"(STORNIERT am " in order_pdf(order["id"])[2]
    assert sales(path)[2]["conversion"]["order_id"] == order["id"]


LETTERHEAD = {
    "legal_name": "Synthetische Angebote GmbH",
    "address": {"street": "Beispielweg 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
    "contact_lines": ["sales@example.com"],
    "vat_id": "DE000000009",
    "bank": {"bank_name": "Beispielbank", "iban": "DE22600501010001234567"},
}


def put_letterhead(legal_name):
    status, _, current = request("/v1/company-profile")
    revision = current["revision"] if status == 200 else 0
    body = {**LETTERHEAD, "legal_name": legal_name, "expected_revision": revision}
    status, _, profile = request("/v1/company-profile", json.dumps(body).encode(), method="PUT")
    assert status == 200, profile
    return profile["revision"]


def verify_letterhead(path, issued, revision):
    """An issued quotation keeps printing the letterhead revision it was issued with."""
    assert issued["letterhead_revision"] == revision, issued
    _, _, document = pdf(path)
    # The customer writes German, so the footer does too.
    assert b"(IBAN DE22 6005 0101 0001 2345 67)" in document and b"(USt-IdNr. DE000000009)" in document
    assert b"Synthetische Angebote GmbH" in document
    put_letterhead("Umbenannte Angebote GmbH")
    assert pdf(path)[2] == document


def main():
    wait_until_ready(ORIGIN)
    letterhead = put_letterhead("Synthetische Angebote GmbH")
    status, _, customers = request("/v1/partners?role=customer&after=BZ")
    assert status == 200
    atlas = next(item for item in customers["items"] if item["code"] == "CUS-ATLAS")
    offer = {"customer_id": atlas["id"], "lines": [
        {"sku": "NM-1000", "product_revision": "A", "quantity": each("3")},
    ]}
    original_input, original, issued = lifecycle(offer)
    path = f"{QUOTES}/{issued['id']}"
    verify_letterhead(path, issued, letterhead)
    command = {"expected_revision": 4, "command_id": str(uuid4()), "order_id": str(uuid4())}
    verify_scope(path, command)
    convert_and_verify(path, offer, issued, command)
    assert sales(QUOTES, original_input)[2] == original
    verify_terminal_offers(offer, issued["quotation_number"])
    verify_multi_line(atlas["id"])
    sales_calculation.verify(atlas["id"], sales)
    verify_earlier_documents(offer)
    print("Sales quotation lines, discounts, PDF, permissions, lifecycle, atomic conversion, calculation, versions and restart verified")


if __name__ == "__main__":
    main()
