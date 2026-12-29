"""The internal calculation of a quotation and its versions, called by sales_quotations.py.

Walks one synthetic project from an empty draft to an invoice, with a person who may calculate
and one who may only quote, and checks that the second never sees an internal figure."""
from datetime import datetime, timedelta, timezone
import json
import re
from urllib.error import HTTPError
from urllib.request import Request, urlopen
from uuid import uuid4

from article_commercial import call, price, register_article
from identity_fixture import ORGANIZATION, TENANT, token
from sales_confirmation import COMPOSE
from smoke import mongo_eval

QUOTES = "/v1/sales/quotations"
CALCULATIONS = "/v1/sales/calculations"
ORIGIN = "http://127.0.0.1:8092"
# The approved example: material and direct hours of five packages.
PACKAGES = [("Robot and base", "34050", "84"), ("Gripper", "11400", "80"), ("Safety fence", "2000", "48"),
            ("Conveyor", "3790", "68"), ("Control cabinet", "6760", "124")]
PRICES = ["55200.00", "27200.00", "10500.00", "16000.00", "28900.00"]
SECRET = "Synthetic internal night shift"


def eur(amount):
    return {"amount": amount, "currency": "EUR"}


def valid_until():
    return (datetime.now(timezone.utc) + timedelta(days=30)).isoformat()


def document(path, bearer=None):
    req = Request(ORIGIN + path, headers={
        "Authorization": f"Bearer {bearer or token()}", "X-Nabs-Tenant": TENANT, "X-Nabs-Organization": ORGANIZATION})
    try:
        with urlopen(req, timeout=7) as response:
            return response.status, response.headers, response.read()
    except HTTPError as exc:
        return exc.code, exc.headers, b""


def example(service):
    """The input of the approved example, its labour from a real service article."""
    def labour(hours, **more):
        return {"id": str(uuid4()), "kind": "labour", "sku": service,
                "quantity": {"value": hours, "unit": "H"}, **more}

    return {
        "settings": {"material_markup_percent": "15", "reserve_percent": "5", "rounding_step": eur("100.00")},
        "packages": [{"id": str(uuid4()), "title": title, "costs": [
            {"id": str(uuid4()), "kind": "material", "title": f"Parts for {title}",
             "quantity": {"value": "1", "unit": "EA"}, "cost_rate": price(material)},
            labour(hours)]} for title, material, hours in PACKAGES],
        "shared": [labour("172", title=SECRET), {"id": str(uuid4()), "kind": "other", "title": "Travel",
                                                 "amount": eur("1055.00")}],
    }


def service_article():
    article = register_article("Synthetic commissioning")
    status, _, article = call(f"/v1/articles/{article['id']}/set-commercial", {
        "expected_revision": article["revision"], "kind": "service",
        "sales_price": price("110", unit="H"), "purchase_price": price("75", unit="H")})
    assert status == 200, article
    return article


def verify(customer, sales):
    quoter = token(subject="synthetic-quotation-operator")
    service = service_article()
    quotation = str(uuid4())
    path = f"{QUOTES}/{quotation}"
    calculation = f"{path}/calculation"
    offer = {"customer_id": customer, "lines": [], "subject": "Synthetic loading cell"}
    status, _, draft = sales(QUOTES, {"id": quotation, "offer": offer})
    assert status == 201 and draft["version"] == 1 and draft["offer"]["total"] == eur("0.00"), draft
    # An empty offer is a start, not something to send.
    assert sales(path + "/issue", {"expected_revision": 1, "valid_until": valid_until()})[0] == 422
    assert sales(calculation)[0] == 404

    # The server computes the approved example to the cent.
    lines = example(service["sku"])
    status, _, first = sales(calculation, {"expected_revision": 0, "calculation": lines}, method="PUT")
    assert status == 200, first
    assert [item["figures"]["price"]["amount"] for item in first["packages"]] == PRICES
    total = first["figures"]
    assert (total["price"], total["before_rounding"]) == (eur("137800.00"), eur("137670.75")), total
    assert (total["cost"], total["margin"], total["margin_percent"]) == (eur("102255.00"), eur("35545.00"), "25.8")
    assert first["offer"] == {"total": eur("0.00"), "matches": False}
    assert first["packages"][0]["costs"][1]["source"]["cost_rate"]["amount"] == "75"
    assert sales(calculation, {"expected_revision": 0, "calculation": lines}, method="PUT")[0] == 409
    unknown = {"id": str(uuid4()), "kind": "material", "sku": "NOT-THERE", "quantity": {"value": "1", "unit": "EA"}}
    status, _, problem = sales(calculation, {"expected_revision": 1, "calculation": {
        **lines, "shared": [*lines["shared"], unknown]}}, method="PUT")
    assert status == 422 and problem["sku"] == "NOT-THERE", problem

    # A bill of materials brings its cost, or says what is missing instead of a margin.
    structure = {"id": str(uuid4()), "kind": "material", "sku": "NM-1000", "bom_revision": "A",
                 "quantity": {"value": "2", "unit": "EA"}}
    with_structure = {**lines, "shared": [*lines["shared"], structure]}
    status, _, second = sales(calculation, {"expected_revision": 1, "calculation": with_structure}, method="PUT")
    assert status == 200, second
    exploded = second["shared"][-1]
    if "cost" not in exploded:
        assert exploded["source"]["without_price"] > 0 and "margin" not in second["figures"], exploded
        assert second["gaps"] == [{"cost_id": structure["id"], "name": exploded["name"], "missing": "price"}]
        status, _, problem = sales(calculation + "/offer", {"expected_revision": 2, "expected_quotation_revision": 1})
        assert status == 422 and problem["type"].endswith("/sales-calculation-incomplete"), problem
    status, _, second = sales(calculation, {"expected_revision": 2, "calculation": lines}, method="PUT")
    assert status == 200 and second["figures"] == total

    # The packages become the offer; the article keeps its price.
    write = {"expected_revision": 3, "expected_quotation_revision": 1}
    assert sales(calculation + "/offer", {**write, "expected_revision": 2})[0] == 409
    status, _, offered = sales(calculation + "/offer", write)
    assert status == 200 and offered["offer"]["total"] == eur("137800.00"), offered
    assert offered["offer"]["subject"] == offer["subject"]
    assert [(line["name"], line["net"]["amount"], line["quantity"]) for line in offered["offer"]["lines"]] == [
        (title, amount, {"value": "1", "unit": "LS"}) for (title, _, _), amount in zip(PACKAGES, PRICES)]
    assert all("sku" not in line for line in offered["offer"]["lines"])
    assert sales(calculation)[2]["offer"] == {"total": eur("137800.00"), "matches": True}
    assert call(f"/v1/articles/{service['id']}")[2]["commercial"]["sales_price"]["amount"] == "110"

    status, _, issued = sales(path + "/issue", {"expected_revision": 2, "valid_until": valid_until()})
    assert status == 200 and issued["version"] == 1, issued
    number = issued["quotation_number"]
    first_pdf = document(path + "/pdf")[2]
    assert b"(Synthetic loading cell)" in first_pdf and b"(Ersetzt)" not in first_pdf
    assert b"(1 pauschal)" in first_pdf and b"(137.800,00 EUR)" in first_pdf
    # Its calculation is closed with it.
    assert sales(calculation, {"expected_revision": 3, "calculation": lines}, method="PUT")[0] == 409
    assert sales(calculation + "/recalculate", {"expected_revision": 3})[0] == 409
    frozen = sales(calculation)[2]
    assert frozen["frozen_at"] and frozen["figures"] == total

    # The next version starts as a copy; the issued one stays valid until it is replaced.
    assert sales(path + "/versions", {"expected_revision": 2})[0] == 409
    status, _, started = sales(path + "/versions", {"expected_revision": 3})
    assert status == 201 and started["status"] == "issued" and started["draft"]["version"] == 2, started
    assert started["draft"]["offer"] == started["offer"] == issued["offer"]
    assert sales(path + "/versions", {"expected_revision": 4})[0] == 409
    status, _, discarded = sales(path + "/draft-version/discard", {"expected_revision": 4})
    assert status == 200 and "draft" not in discarded and sales(calculation + "?version=2")[0] == 404
    assert sales(path + "/versions", {"expected_revision": 5})[0] == 201

    # A new purchase price is noticed and taken only when somebody asks for it. Without the right
    # to purchase prices nothing is recalculated to "costs nothing"; the refusal says why.
    status, _, refused = sales(calculation + "/recalculate", {"expected_revision": 1},
                               bearer=token(subject="synthetic-calculator-without-prices"))
    assert status == 403 and "purchase prices" in refused["detail"], refused
    assert sales(calculation + "/price-changes")[2]["costs"] == []
    dearer = {"expected_revision": call(f"/v1/articles/{service['id']}")[2]["revision"], "kind": "service",
              "sales_price": price("120", unit="H"), "purchase_price": price("80", unit="H")}
    assert call(f"/v1/articles/{service['id']}/set-commercial", dearer)[0] == 200
    notice = sales(calculation + "/price-changes")[2]
    assert len(notice["costs"]) == 6 and notice["before"] == total, notice
    assert sales(calculation)[2]["figures"] == total
    changed = {**lines, "shared": lines["shared"][:1]}
    changed["packages"] = [{**package, "costs": list(package["costs"])} for package in lines["packages"]]
    changed["packages"][1]["costs"][1] = {**changed["packages"][1]["costs"][1],
                                          "quantity": {"value": "100", "unit": "H"}}
    copied = sales(calculation)[2]
    assert copied["version"] == 2 and copied["revision"] == 1 and "frozen_at" not in copied
    status, _, kept = sales(calculation, {"expected_revision": 1, "calculation": changed}, method="PUT")
    # Known lines keep the prices they were calculated with.
    assert status == 200 and kept["packages"][1]["costs"][1]["value"] == eur("11000.00"), kept
    status, _, current = sales(calculation + "/recalculate", {"expected_revision": 2})
    assert status == 200 and current["packages"][1]["costs"][1]["value"] == eur("12000.00"), current
    reasons = sales(calculation + "/changes")[2]
    assert reasons["since_version"] == 1 and reasons["before"] == total
    assert {(cost["name"], cost["kind"]) for cost in reasons["costs"]} >= {("Travel", "removed"), (SECRET, "changed")}
    status, _, offered = sales(calculation + "/offer", {"expected_revision": 3, "expected_quotation_revision": 6})
    assert status == 200 and offered["offer"] == issued["offer"], offered
    assert offered["draft"]["offer"]["total"] == current["figures"]["price"]
    text = {"customer_id": customer, "subject": offer["subject"], "lines": [
        {"title": line["name"], "quantity": line["quantity"], "unit_price": line["unit_price"],
         **({"text": "- Assembly\n- Test run"} if index == 0 else {})}
        for index, line in enumerate(offered["draft"]["offer"]["lines"])]}
    status, _, worded = sales(path, {"expected_revision": 7, "offer": text}, method="PUT")
    assert status == 200 and worded["draft"]["offer"]["lines"][0]["text"] == "- Assembly\n- Test run", worded
    # An edited line is still the same line.
    assert [line["id"] for line in worded["draft"]["offer"]["lines"]] == [item["id"] for item in lines["packages"]]
    assert document(path + "/versions/2/pdf")[0] == 409
    status, _, replaced = sales(path + "/issue", {"expected_revision": 8, "valid_until": valid_until()})
    assert status == 200 and replaced["version"] == 2 and replaced["quotation_number"] == number, replaced
    assert replaced["replaces"]["version"] == 1 and "draft" not in replaced
    versions = sales(path + "/versions")[2]["items"]
    assert [(item["version"], item["status"]) for item in versions] == [(2, "issued"), (1, "replaced")]
    older = sales(path + "/versions/1")[2]
    assert older["offer"] == issued["offer"] and "changes" not in older
    newer = sales(path + "/versions/2")[2]
    assert newer["changes"]["total_before"] == eur("137800.00")
    assert newer["changes"]["lines"][0]["kind"] == "changed" and newer["changes"]["lines"][0]["text_changed"]
    # The first version still prints what the customer got; the second says what it replaces.
    status, headers, old_pdf = document(path + "/versions/1/pdf")
    assert status == 200 and old_pdf == first_pdf
    assert headers["Content-Disposition"] == f'inline; filename="{number}-v1.pdf"'
    new_pdf = document(path + "/pdf")[2]
    assert new_pdf == document(path + "/versions/2/pdf")[2]
    assert b"(Ersetzt)" in new_pdf and b"(Version 1, " in new_pdf
    assert sales(calculation + "?version=1")[2]["figures"] == total
    internal_pdf = document(calculation + "/pdf?version=1")[2]
    assert b"(INTERN - nicht an den Kunden geben)" in internal_pdf and b"35.545,00" in internal_pdf

    copy_and_memory(quotation, number, customer, sales)
    without_customer(quotation, customer, sales, quoter)
    no_leak(quotation, number, sales, quoter, current)
    accept_and_bill(path, sales, replaced)


def copy_and_memory(quotation, number, customer, sales):
    """A calculation starts another quotation, and earlier ones answer what was needed before."""
    target = str(uuid4())
    command = {"quotation_id": target, "customer_id": customer, "version": 1}
    source = f"{QUOTES}/{quotation}/calculation"
    status, _, created = sales(source + "/copy", command)
    assert status == 201 and created["offer"]["lines"] == [] and created["status"] == "draft", created
    assert sales(source + "/copy", command)[0] == 200
    copy = sales(f"{QUOTES}/{target}/calculation")[2]
    assert copy["figures"]["price"] == eur("137800.00") and copy["revision"] == 1
    ids = {cost["id"] for package in copy["packages"] for cost in package["costs"]}
    assert not ids & {cost["id"] for package in sales(source + "?version=1")[2]["packages"]
                      for cost in package["costs"]}

    similar = str(uuid4())
    assert sales(QUOTES, {"id": similar, "offer": {"customer_id": customer, "lines": []}})[0] == 201
    path = f"{QUOTES}/{similar}/calculation"
    assert sales(path, {"expected_revision": 0, "calculation": {
        "settings": {"material_markup_percent": "0", "reserve_percent": "0", "rounding_step": eur("0.00")},
        "packages": [{"id": str(uuid4()), "title": "Gripper for sheet metal", "costs": []}]}}, method="PUT")[0] == 200
    found = sales(path + "/suggestions")[2]["items"]
    assert any(item["name"] == SECRET and item["kind"] == "missing" for item in found), found
    assert {item["quotation_id"] for item in found} <= {quotation, target}
    status, _, table = sales("/v1/assistant/tools/similar_calculations", {"text": "gripper"})
    assert status == 200 and any(row.get("package") == "Gripper" for row in table["rows"]), table
    status, _, table = sales("/v1/assistant/tools/quotation_calculation", {"quotation_number": number})
    assert status == 200 and len(table["rows"]) == 5 and "margin" in table["rows"][0], table
    status, _, table = sales("/v1/assistant/tools/calculation_changes", {"quotation_number": number})
    assert status == 200 and any(row["item"] == "Travel" for row in table["rows"]), table


def without_customer(source, customer, sales, quoter):
    """A project is estimated before anybody knows whose it is; the customer comes before it is issued."""
    def refused(answer, code):
        assert answer[0] == 422 and answer[2]["type"].endswith(f"/{code}"), answer

    refused(sales(QUOTES, {"id": str(uuid4()), "offer": {"lines": []}}), "sales-quotation-unnamed")
    quotation = str(uuid4())
    path = f"{QUOTES}/{quotation}"
    package = {"id": str(uuid4()), "title": "Gripper", "text": "With **two** jaws", "costs": [
        {"id": str(uuid4()), "kind": "other", "title": "Bought-in gripper", "amount": eur("900.00")}]}
    lines = {"settings": {"material_markup_percent": "0", "reserve_percent": "10", "rounding_step": eur("1.00")},
             "packages": [package], "shared": []}
    begin = {"quotation_id": quotation, "subject": "Open estimate", "calculation": lines}
    refused(sales(CALCULATIONS, {**begin, "quotation_id": str(uuid4()), "subject": None}), "sales-quotation-unnamed")
    assert sales(CALCULATIONS, begin, bearer=quoter)[0] == 403
    status, _, draft = sales(CALCULATIONS, begin)
    assert status == 201 and draft["calculation_only"] and "customer" not in draft["offer"], draft
    assert sales(CALCULATIONS, begin)[0] == 200
    assert sales(path + "/calculation")[2]["figures"]["price"] == eur("990.00")

    # Until an offer is written it is a calculation only: listed there, and unknown to who may not calculate.
    def listed(query=""):
        return sales(f"{CALCULATIONS}?{query}")[2]["items"]

    def quoted(bearer):
        pages = [sales(f"{QUOTES}?{query}limit=50", bearer=bearer)[2]["items"] for query in ("", "pending=issue&")]
        return [any(item["id"] == quotation for item in page) for page in pages]

    row = next(item for item in listed("text=open+ESTIMATE") if item["quotation_id"] == quotation)
    assert row["status"] == "in_work" and row["discardable"] and "customer" not in row, row
    assert (row["price"], row["margin"], row["margin_percent"]) == (eur("990.00"), eur("90.00"), "9.1"), row
    assert row["updated_by"], row
    assert quoted(token()) == quoted(quoter) == [False, False]
    assert sales(path)[0] == 200
    for hidden in ("", "/versions", "/versions/1", "/document-attach-check", "/pdf"):
        assert sales(path + hidden, bearer=quoter)[0] == 404, hidden
    assert sales(f"/v1/sales/timeline/sales-quotation/{quotation}", bearer=quoter)[0] == 404
    assert sales(path + "/heading", {"expected_revision": 1, "customer_id": customer}, method="PUT",
                 bearer=quoter)[0] == 404
    assert sales(CALCULATIONS, bearer=quoter)[0] == 403
    assert all("customer" not in item for item in listed("without_customer=true"))
    assert not listed("text=.*") and not listed("status=accepted&text=open+estimate")
    assert sales(CALCULATIONS + "?limit=51")[0] == sales(CALCULATIONS + "?sort=cost")[0] == 400
    prices = [float(item["price"]["amount"]) for item in listed("sort=price")]
    assert len(prices) > 2 and prices == sorted(prices, reverse=True)
    pages = [listed(f"sort=subject&limit=1&offset={offset}")[0]["quotation_id"] for offset in range(3)]
    assert len(set(pages)) == 3
    number = sales(f"{QUOTES}/{source}")[2]["quotation_number"]
    assert [(item["quotation_id"], item["status"], item["version"]) for item in listed(f"text={number}")] == [
        (source, "issued", 2)]

    status, _, offered = sales(path + "/calculation/offer", {"expected_revision": 1, "expected_quotation_revision": 1})
    assert status == 200 and "customer" not in offered["offer"] and "calculation_only" not in offered, offered
    assert quoted(quoter) == [True, True] and sales(path, bearer=quoter)[0] == 200
    assert listed("text=open+estimate")[0]["status"] == "offered"
    # Every reader copes with it, and it is named by its subject.
    assert not any(item["id"] == quotation for item in sales(f"{QUOTES}?customer_id={customer}&limit=50")[2]["items"])
    entry = sales(f"/v1/sales/timeline/sales-quotation/{quotation}")[2]["entries"][0]
    assert entry["title"]["key"] == "sales-quotation.created-without-customer", entry
    assert b"(Noch nicht festgelegt)" in document(path + "/calculation/pdf")[2]
    rows = sales("/v1/assistant/tools/similar_calculations", {"text": "gripper"})[2]["rows"]
    assert any(row.get("subject") == "Open estimate" and "customer" not in row for row in rows), rows
    refused(sales(path + "/issue", {"expected_revision": 2, "valid_until": valid_until()}),
            "sales-quotation-customer-missing")

    # A copy can wait for its customer too, under a subject of its own.
    copied = str(uuid4())
    status, _, copy = sales(f"{QUOTES}/{source}/calculation/copy", {"quotation_id": copied, "subject": "Second cell"})
    assert status == 201 and copy["offer"]["subject"] == "Second cell" and "customer" not in copy["offer"], copy
    # A template is a copy people start from. It has a list of its own and is never offered.
    template, started = str(uuid4()), str(uuid4())
    status, _, saved = sales(f"{QUOTES}/{source}/calculation/copy", {
        "quotation_id": template, "subject": "Template cell", "template": True})
    assert status == 201, saved
    held = sales(f"{QUOTES}/{template}/calculation")[2]
    assert held["template"] and not listed("text=template+cell"), held
    assert [item["quotation_id"] for item in listed("templates=true&text=template+cell")] == [template]
    # Sold as three pieces of an article, the offer names the price of one.
    package = {"id": str(uuid4()), "title": "Three machines", "pieces": 3,
               "sku": register_article("Synthetic machine")["sku"], "costs": [
                   {"id": str(uuid4()), "kind": "other", "title": "All of it", "amount": eur("1000.00")}]}
    settings = {"material_markup_percent": "0", "reserve_percent": "0", "rounding_step": eur("0.00")}
    status, _, held = sales(f"{QUOTES}/{template}/calculation", {
        "expected_revision": 1, "calculation": {"settings": settings, "packages": [package]}}, method="PUT")
    assert status == 200 and held["template"] and held["figures"]["price"] == eur("999.99"), held
    revisions = {"expected_revision": 2, "expected_quotation_revision": 1}
    assert sales(f"{QUOTES}/{template}/calculation/offer", revisions)[0] == 409
    assert sales(f"{QUOTES}/{template}/calculation/copy", {"quotation_id": started, "subject": "From it"})[0] == 201
    revisions = {"expected_revision": 1, "expected_quotation_revision": 1}
    status, _, offered = sales(f"{QUOTES}/{started}/calculation/offer", revisions)
    assert status == 200 and offered["offer"]["lines"][0]["quantity"]["value"] == "3", offered
    assert offered["offer"]["lines"][0]["unit_price"]["amount"] == "333.33", offered
    status, _, begun = sales(f"{QUOTES}/{started}/calculation")
    assert "template" not in begun and begun["offer"]["matches"], begun

    # Nobody has seen it yet: it can go again, at the revisions that were read.
    discard = f"{CALCULATIONS}/{copied}/discard"
    revisions = {"expected_revision": 1, "expected_quotation_revision": 1}
    assert sales(discard, revisions, bearer=quoter)[0] == 403
    assert sales(discard, {**revisions, "expected_revision": 2})[0] == 409
    assert sales(f"{QUOTES}/{copied}/calculation")[0] == 200
    assert sales(discard, revisions)[0] == 204
    assert sales(f"{QUOTES}/{copied}")[0] == 404 and not listed("text=second+cell")

    # A new customer may have a name and a number only; the address is asked for when issuing.
    code = f"NEW-{uuid4().hex[:8].upper()}"
    status, _, fresh = call("/v1/partners:register", {"code": code, "name": "New Works", "roles": ["customer"]})
    assert status == 201 and "profile" not in fresh, fresh
    early = str(uuid4())
    line = {"title": "Study", "quantity": {"value": "1", "unit": "LS"}, "unit_price": price("500", unit="LS")}
    status, _, draft = sales(QUOTES, {"id": early, "offer": {"customer_id": fresh["id"], "lines": [line]}})
    assert status == 201 and "profile" not in draft["offer"]["customer"], draft
    issue = {"expected_revision": 1, "valid_until": valid_until()}
    answer = sales(f"{QUOTES}/{early}/issue", issue)
    refused(answer, "sales-customer-address-missing")
    assert (answer[2]["customer"], answer[2]["customer_id"]) == (code, fresh["id"]), answer
    refused(sales("/v1/sales/orders", {"id": str(uuid4()), "offer": {"customer_id": fresh["id"], "lines": [line]}}),
            "sales-customer-address-missing")
    known = call(f"/v1/partners/{customer}")[2]["profile"]
    partner = f"/v1/partners/{fresh['id']}"
    assert call(f"{partner}/set-addresses", {"expected_revision": 1, "addresses": {
        "billing": known["address"], "delivery": known["delivery_address"]}})[0] == 204
    assert call(f"{partner}/update-details", {"expected_revision": 2, "name": "New Works", "profile_details": {
        key: value for key, value in known.items() if "address" not in key}})[0] == 204
    status, _, issued = sales(f"{QUOTES}/{early}/issue", issue)
    assert status == 200 and issued["offer"]["customer"]["profile"] == known, issued

    # Naming the customer changes nothing else.
    name = {"expected_revision": 2, "customer_id": customer}
    observer = token(subject="synthetic-quotation-observer")
    assert sales(path + "/heading", name, method="PUT", bearer=observer)[0] == 403
    assert sales(path + "/heading", {**name, "customer_id": str(uuid4())}, method="PUT")[0] in (404, 422)
    status, _, named = sales(path + "/heading", name, method="PUT")
    assert status == 200 and named["offer"]["customer"]["id"] == customer, named
    assert {**named["offer"], "customer": None} == {**offered["offer"], "customer": None}
    assert sales(path + "/heading", name, method="PUT")[0] == 409
    assert sales(path + "/calculation")[2]["offer"]["matches"] is True
    assert sales(path + "/heading", {"expected_revision": 3}, method="PUT")[0] == 400
    assert sales(path + "/heading", {"expected_revision": 3, "subject": "x" * 81}, method="PUT")[0] == 422
    status, _, renamed = sales(path + "/heading", {"expected_revision": 3, "subject": "Known project"}, method="PUT")
    assert status == 200 and renamed["offer"] == {**named["offer"], "subject": "Known project"}, renamed
    status, _, issued = sales(path + "/issue", {"expected_revision": 4, "valid_until": valid_until()})
    assert status == 200 and issued["quotation_number"], issued
    assert sales(f"{CALCULATIONS}/{quotation}/discard", {
        "expected_revision": 1, "expected_quotation_revision": 5})[0] == 409
    assert sales(path + "/heading", {**name, "expected_revision": 5}, method="PUT")[0] == 409
    # The next version is for the same customer.
    assert sales(path + "/versions", {"expected_revision": 5})[0] == 201
    refused(sales(path + "/heading", {"expected_revision": 6, "customer_id": str(uuid4())}, method="PUT"),
            "sales-quotation-customer-kept")
    refused(sales(path, {"expected_revision": 6, "offer": {"lines": [], "subject": "Open estimate"}}, method="PUT"),
            "sales-quotation-customer-kept")
    order = {"id": str(uuid4()), "offer": {"subject": "No customer", "lines": [
        {"title": "Robot", "quantity": {"value": "1", "unit": "LS"}, "unit_price": price("10", unit="LS")}]}}
    assert sales("/v1/sales/orders", order)[0] == 422


def no_leak(quotation, number, sales, quoter, current):
    """Whoever may quote but not calculate gets the offer, and nothing of what is behind it."""
    path = f"{QUOTES}/{quotation}"
    calculation = f"{path}/calculation"
    for refused in ("", "?version=1", "/price-changes", "/changes", "/suggestions", "/pdf"):
        assert sales(calculation + refused, bearer=quoter)[0] == 403, refused
    assert sales(calculation, {"expected_revision": 0, "calculation": {}}, method="PUT", bearer=quoter)[0] == 403
    for command, body in (("recalculate", {"expected_revision": 1}),
                          ("offer", {"expected_revision": 1, "expected_quotation_revision": 1}),
                          ("copy", {"quotation_id": str(uuid4()), "customer_id": str(uuid4())})):
        assert sales(f"{calculation}/{command}", body, bearer=quoter)[0] == 403, command
    tools = {tool["name"] for tool in sales("/v1/assistant/tools", bearer=quoter)[2]["tools"]}
    assert {"quotation_version_changes", "quotation_versions"} <= tools
    versions = sales("/v1/assistant/tools/quotation_versions", {"quotation_number": number}, bearer=quoter)[2]["rows"]
    assert [row["version"] for row in versions] == list(range(len(versions), 0, -1)), versions
    assert all(row["state"].startswith("replaced") for row in versions[2:]), versions
    for internal in ("similar_calculations", "quotation_calculation", "calculation_changes"):
        assert internal not in tools
        assert sales(f"/v1/assistant/tools/{internal}", {}, bearer=quoter)[0] == 403

    figures = current["figures"]
    secrets = [SECRET, "Parts for", "Travel", "102255", "35545", '"25.8"', '"margin', '"markup', '"hours"',
               "calculation", figures["cost"]["amount"], figures["margin"]["amount"],
               figures["markup"]["amount"], figures["reserve"]["amount"], figures["labour"]["amount"]]
    seen = [json.dumps(sales(read, bearer=quoter)[2]) for read in (
        path, QUOTES + "?limit=50", f"{QUOTES}/by-number/{number}", f"{path}/versions", f"{path}/versions/1",
        f"{path}/versions/2", f"/v1/sales/timeline/sales-quotation/{quotation}")]
    seen.append(json.dumps(sales("/v1/assistant/tools/quotation_version_changes", {"quotation_number": number},
                                 bearer=quoter)[2]))
    assert all(len(answer) > 40 for answer in seen), seen
    seen += [document(f"{path}/{name}", quoter)[2].decode("latin-1") for name in (
        "pdf", "versions/1/pdf", "versions/2/pdf")]
    for answer in seen:
        for secret in secrets:
            printed = secret if not answer.startswith("%PDF") else (
                f"{float(secret):,.2f}".replace(",", "_").replace(".", ",").replace("_", ".")
                if secret.replace(".", "").isdigit() else secret)
            # A figure stands alone; the same digits inside an ID or a timestamp are not a leak.
            pattern = re.escape(printed)
            if secret.replace(".", "").isdigit():
                pattern = rf"(?<![0-9A-Za-z]){pattern}(?![0-9A-Za-z])"
            found = re.search(pattern, answer)
            assert not found, (secret, answer[max(0, found.start() - 200):found.end() + 200])


def accept_and_bill(path, sales, issued):
    """Only the latest version is accepted; its packages become services that are done and billed."""
    assert sales(path + "/accept", {"expected_revision": 3})[0] == 409
    revision = issued["revision"]
    assert sales(path + "/versions", {"expected_revision": revision})[0] == 201
    status, _, accepted = sales(path + "/accept", {"expected_revision": revision + 1})
    assert status == 200 and accepted["status"] == "accepted" and "draft" not in accepted, accepted
    assert accepted["offer"] == issued["offer"]
    assert sales(path + "/versions", {"expected_revision": revision + 2})[0] == 409
    status, _, order = sales(path + "/conversion", {"expected_revision": revision + 2, "command_id": str(uuid4())})
    assert status == 201 and order["total"] == issued["offer"]["total"], order
    events = mongo_eval(COMPOSE, "print(db.getSiblingDB('sales').orders.findOne("
                        f"{{'draft.id': '{order['id']}'}}, {{_id: 0, confirmation: 1}}).confirmation.envelope_json)")
    assert SECRET not in json.dumps(events) and "calculation" not in json.dumps(events)
    office = token(subject="synthetic-mb-sales")
    order_path = f"/v1/sales/orders/{order['id']}"
    status, _, stored = sales(order_path, bearer=office)
    assert status == 200 and all("sku" not in line for line in stored["lines"])
    for line in stored["lines"]:
        status, _, done = sales(f"{order_path}/service-lines/{line['id']}/done", method="POST", bearer=office)
        assert status == 200, done
    # What is done waits for its invoice; an unusual VAT is named before the invoice is final.
    to_bill = "/v1/sales/order-directory/combined?to_bill=true"
    assert order["id"] in [item["order"]["id"] for item in sales(to_bill, bearer=office)[2]["items"]]
    status, _, seen = sales(order_path + "/invoices:preview", {
        "command_id": str(uuid4()), "expected_revision": stored["revision"], "vat_rates": [
            {"line_id": stored["lines"][0]["id"], "percent": "70"}]}, bearer=office)
    assert status == 200 and seen["hints"] == [
        {"line_id": stored["lines"][0]["id"], "usual_vat_percent": "19"}], seen
    assert sales(order_path + "/invoices:preview", {
        "command_id": str(uuid4()), "expected_revision": stored["revision"], "vat_rates": [
            {"line_id": stored["lines"][0]["id"], "percent": "19", "tax_case": "export"}]}, bearer=office)[0] == 422
    status, _, abroad = sales(f"/v1/sales/customers/{stored['customer']['id']}/delivery-abroad", bearer=office)
    assert status == 200 and abroad["goods"] == abroad["services"] == "domestic", abroad
    status, _, invoice = sales(order_path + "/invoices", {
        "command_id": str(uuid4()), "expected_revision": stored["revision"]}, bearer=office)
    assert order["id"] not in [item["order"]["id"] for item in sales(to_bill, bearer=office)[2]["items"]]
    assert status == 201 and invoice["net"] == issued["offer"]["total"], invoice
    assert all(line["vat_percent"] == "19" and "sku" not in line for line in invoice["lines"])
    status, _, xml = document(f"/v1/sales/invoices/{invoice['id']}/xml", office)
    assert status == 200 and b"Robot and base" in xml
