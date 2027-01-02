"""Goal 1 end to end: a small machine builder that buys every part and keeps one small warehouse
walks quotation → order → purchase → goods receipt → shipment through the public APIs of the
running Master Data, Sales, Procurement and Inventory owners, each step as the person whose job
it is.

The partners and articles come from the synthetic machine-builder data set (tools/seed): the
customer buys a seeded machine, spare parts and screws at their Master Data sales prices; the screws
are priced per 100 EA. No article has a Manufacturing product revision; Inventory keeps their stock
without one. Commissioning is a service sold in hours: never reserved, bought or shipped, it is
marked done on the order and then invoiced. A project offer at own prices needs no catalog price."""
from concurrent.futures import ThreadPoolExecutor
from datetime import date, datetime, timedelta, timezone
from decimal import ROUND_HALF_UP, Decimal
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import zipfile
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen
from uuid import uuid4
from zoneinfo import ZoneInfo

from delivery import eventually
from identity_fixture import ORGANIZATION, TENANT, token
from order_purchasing import INVENTORY, PROCUREMENT, call
from sales_drafts import ORDERS, ORIGIN as SALES
from shipment import delivery_note
from smoke import base, is_problem, printed, request, wait_until_ready

SEED = Path(__file__).resolve().parents[2] / "tools/seed/seed_master_data.py"
sys.path.insert(0, str(SEED.parent))
import seed_master_data  # noqa: E402

MASTER_DATA = base
STEWARD, SELLER, BUYER = "synthetic-mb-steward", "synthetic-mb-sales", "synthetic-order-buyer"
RECEIVER, SHIPPER = "synthetic-goods-receiver", "synthetic-shipper"
MACHINE, SPARE, SCREWS, SERVICE = "MCH-1001", "SPR-2001", "PRT-3028", "SRV-5002"


def hours(value):
    return {"value": str(value), "unit": "H"}


def each(value):
    return {"value": str(value), "unit": "EA"}


def eur(amount):
    return {"amount": amount, "currency": "EUR"}


def cents(value):
    return f"{Decimal(value).quantize(Decimal('0.01'), rounding=ROUND_HALF_UP)}"


def command(**fields):
    return {"command_id": str(uuid4()), **fields}


def master(path, body=None, subject=STEWARD, **options):
    return call(path, body, origin=MASTER_DATA, subject=subject, **options)


def sales(path, body=None, subject=SELLER, method=None):
    return call(path, body, origin=SALES, subject=subject, method=method)


def document(path, subject=SELLER):
    """A Sales PDF: the price basis of the screws prints under their unit price."""
    req = Request(SALES + path + "/pdf", headers={
        "Authorization": f"Bearer {token(subject=subject)}", "X-Nabs-Tenant": TENANT,
        "X-Nabs-Organization": ORGANIZATION})
    try:
        response = urlopen(req, timeout=7)
    except HTTPError as error:
        response = error
    with response:
        status, pdf = response.status, response.read()
    assert status == 200 and pdf.startswith(b"%PDF-"), (path, status)
    return pdf


def download(path, subject=SELLER):
    req = Request(SALES + path, headers={
        "Authorization": f"Bearer {token(subject=subject)}", "X-Nabs-Tenant": TENANT,
        "X-Nabs-Organization": ORGANIZATION})
    with urlopen(req, timeout=15) as response:
        return response.read()


def bank_statement(number, amount, subject=SELLER):
    """What Sales reads in a CAMT.053 file with one incoming payment for this invoice."""
    today = datetime.now(timezone.utc).date().isoformat()
    file = f"""<Document><BkToCstmrStmt><Stmt><Acct><Id><IBAN>DE02120300000000202051</IBAN></Id></Acct><Ntry>
        <Amt Ccy="EUR">{amount}</Amt><CdtDbtInd>CRDT</CdtDbtInd><Sts><Cd>BOOK</Cd></Sts><BookgDt><Dt>{today}</Dt></BookgDt>
        <NtryDtls><TxDtls><RmtInf><Ustrd>Rechnung {number}</Ustrd></RmtInf></TxDtls></NtryDtls>
        </Ntry></Stmt></BkToCstmrStmt></Document>"""
    req = Request(SALES + "/v1/sales/bank-statements:read", data=file.encode(), headers={
        "Authorization": f"Bearer {token(subject=subject)}", "X-Nabs-Tenant": TENANT,
        "X-Nabs-Organization": ORGANIZATION, "Content-Type": "application/xml"})
    with urlopen(req, timeout=7) as response:
        [entry] = json.load(response)["items"]
    return entry


def inventory(path, body=None, subject=RECEIVER):
    return call(path, body, origin=INVENTORY, subject=subject)


def load_data_set():
    """Seed the machine-builder profile (idempotent); return its partners and articles by code."""
    result = subprocess.run(
        [sys.executable, str(SEED), "--base-url", MASTER_DATA, "--tenant", TENANT,
         "--organization", ORGANIZATION, "--profile", "machine-builder", "--json"],
        env={**os.environ, "NABS_SEED_TOKEN": token(subject="synthetic-seed-machine-builder")},
        capture_output=True, text=True, timeout=600, check=False)
    assert result.returncode == 0, result.stderr
    data = seed_master_data.generate("machine-builder")
    summary = json.loads(result.stdout)
    assert summary["machine"] and summary["spare_part"] and summary["suppliers"], summary
    return ({partner["code"]: partner for partner in data["partners"]},
            {article["sku"]: article for article in data["articles"]})


def partner(code):
    after = None
    while True:
        query = {"limit": 50, **({"after": after} if after else {})}
        status, _, page = master(f"/v1/partners?{urlencode(query)}")
        assert status == 200, (status, page)
        for row in page["items"]:
            if row["code"] == code:
                return row
        after = page["next_after"]
        assert after, f"{code} not found"


def pick(partners, role, category=None):
    return next(code for code, row in sorted(partners.items())
                if role in row["roles"] and row["profile"]["currency"] == "EUR"
                and (category is None or row["category"] == category))


def set_commercial(sku, **facts):
    status, _, article = master(f"/v1/articles:find-by-sku?sku={sku}")
    assert status == 200, (sku, status, article)
    status, _, article = master(f"/v1/articles/{article['id']}/set-commercial",
                                {"expected_revision": article["revision"], **facts})
    assert status == 200, (status, article)


def parts(order_id):
    status, _, body = call(f"/v1/procurement/sales-orders/{order_id}/availability")
    assert status == 200, (status, body)
    return {part["sku"]: part for part in body["parts"]}


def shippable(order_id):
    status, _, body = inventory(f"/v1/inventory/sales-orders/{order_id}/shipments", subject=SHIPPER)
    assert status == 200, (status, body)
    return body, {line["line_id"]: line for line in body["lines"]}


def ship(order_id, lines, subject=SHIPPER, shipment_id=None, serials=None):
    serials = serials or {}
    body = {"command_id": shipment_id or str(uuid4()),
            "lines": [{"line_id": line, "quantity": each(qty),
                       **({"serial_numbers": serials[line]} if line in serials else {})}
                      for line, qty in lines]}
    return inventory(f"/v1/inventory/sales-orders/{order_id}/shipments", body, subject=subject)


def warehouse(sku, order_id):
    status, _, article = inventory(f"/v1/inventory/article-stock?sku={sku}", subject=SHIPPER)
    assert status == 200, (status, article)
    [row] = [row for row in article["warehouses"]
             if any(waiting["sales_order_id"] == order_id for waiting in row["orders"])]
    return row


def booked_out(sku, before, shipped):
    status, _, article = inventory(f"/v1/inventory/article-stock?sku={sku}", subject=SHIPPER)
    assert status == 200, (status, article)
    [after] = [row for row in article["warehouses"] if row["warehouse_id"] == before["warehouse_id"]]
    assert int(after["reserved"]["value"]) == int(before["reserved"]["value"]) - shipped, (sku, before, after)
    if before["in_stock"] is not None:
        assert after["in_stock"] == each(int(before["in_stock"]["value"]) - shipped), (sku, before, after)
    return after


def purchase_order(purchase_order_id, state):
    status, _, body = call(f"/v1/procurement/order-purchase-orders/{purchase_order_id}")
    assert status == 200, (status, body)
    return body if body["state"] == state else None


def in_inventory(purchase_order_id):
    status, _, body = inventory(f"/v1/inventory/purchase-orders/{purchase_order_id}/receipts")
    assert status in (200, 404), (status, body)
    return body if status == 200 else None


def sales_order(order_id, wanted, shipments):
    status, _, order = sales(f"{ORDERS}/{order_id}")
    assert status == 200, (status, order)
    fulfillment = order.get("fulfillment")
    if fulfillment and fulfillment["status"] == wanted and len(fulfillment["shipments"]) == shipments:
        return order
    return None


def service_history(record, component, replacement):
    technician = "synthetic-service-technician"
    path = f"/v1/inventory/instances/{record['instance_id']}/changes"
    read = "/v1/assistant/tools/instance_components"

    def installed():
        status, _, table = inventory(read, record, subject=SHIPPER)
        assert status == 200, table
        return [{key: value for key, value in row.items() if key not in ("product", "sku", "name", "changed_on")}
                for row in table["rows"]]

    before = inventory(path, subject=technician)[2]
    assert before["revision"] == 0 and before["items"] == []
    assert before["current_components"] == before["delivered_components"] == [component]
    remove = command(expected_revision=0, reason="Replace two worn fasteners",
                     removed=[{**component, "quantity": each(2)}])
    assert inventory(path, remove, subject=SHIPPER)[0] == 403
    excessive = {**remove, "removed": [{**component, "quantity": each(5)}]}
    assert inventory(path, excessive, subject=technician)[0] == 409
    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(lambda _: inventory(path, remove, subject=technician), range(2)))
    assert sorted(result[0] for result in results) == [200, 201], results
    first = results[0][2]
    assert first == results[1][2] and first["revision"] == 1 and first["changed_by"] and first["changed_at"]
    assert inventory(path, {**remove, "reason": "Other work"}, subject=technician)[0] == 409
    assert inventory(path, {**remove, "command_id": str(uuid4())}, subject=technician)[0] == 409
    fit = command(expected_revision=1, reason="Fit one replacement", installed=[{**component, "quantity": each(1)}])
    status, _, second = inventory(path, fit, subject=technician)
    assert status == 201 and second["revision"] == 2, second
    assert inventory(path, remove, subject=technician)[2] == first
    history = inventory(path, subject=technician)[2]
    assert history["items"] == [first, second]
    assert inventory(path + "?after_revision=1", subject=technician)[2]["items"] == [second]
    now = {**component, "quantity": each(3)}
    assert history["delivered_components"] == [component] and history["current_components"] == [now]
    assert installed() == [{**now, "state": "at delivery and now, other quantity",
                            "delivered_quantity": component["quantity"]}]
    search = "/v1/assistant/tools/delivered_instances"

    def matching(part, current):
        query = {"contains_article_id": part["article_id"], "contains_version_id": part["version_id"],
                 "current": current}
        status, _, table = inventory(search, query, subject=technician)
        assert status == 200 and table["total"] == len(table["rows"]), table
        return [{"instance_id": unit["instance_id"]} for unit in table["rows"]]

    assert matching(component, True) == [record]
    clear = command(expected_revision=2, reason="Remove the remaining fasteners", removed=[now])
    assert inventory(path, clear, subject=technician)[0] == 201
    assert matching(component, True) == [] and matching(component, False) == [record]
    fit = command(expected_revision=3, reason="Fit replacement assembly", installed=[replacement])
    assert inventory(path, fit, subject=technician)[0] == 201
    assert matching(replacement, True) == [record] and matching(replacement, False) == []
    assert inventory(search, record, subject=technician)[2]["rows"][0]["instance_id"] == record["instance_id"]
    # A numbered cabinet with a numbered drive inside replaces the loose part; later the drive is swapped.
    drive = {**replacement, "serial_number": "DRV-0017"}
    cabinet = {**component, "quantity": each(1), "serial_number": "CAB-0001", "components": [drive]}
    fit = command(expected_revision=4, reason="Fit drive cabinet", kind="retrofit",
                  removed=[replacement], installed=[cabinet])
    assert inventory(path, fit, subject=technician)[0] == 201
    shell = {key: value for key, value in cabinet.items() if key != "components"}
    today = datetime.now(timezone.utc).date().isoformat()
    swap = command(expected_revision=5, reason="Drive failed", kind="part_replaced", performed_on=today,
                   removed=[shell], installed=[{**shell, "components": [{**drive, "serial_number": "DRV-0042"}]}])
    assert inventory(path, {**swap, "installed": []}, subject=technician)[0] == 422
    status, _, entry = inventory(path, swap, subject=technician)
    assert status == 201 and entry["command"]["kind"] == "part_replaced", entry
    assert entry["command"]["removed"] == [shell] and entry["command"]["performed_on"] == today, entry
    rows = [{key: value for key, value in row.items() if key != "state"}
            for row in installed() if row["state"] != "at delivery only, removed since"]
    assert rows == [shell, {**drive, "serial_number": "DRV-0042", "within_serial_number": "CAB-0001"}], rows
    # Where-used finds the machine through the cabinet, in its current state only.
    assert matching(replacement, True) == [record] and matching(replacement, False) == []
    query = urlencode({"contains_article_id": replacement["article_id"], "current": "true"})
    status, _, found = inventory(f"/v1/inventory/instances?{query}", subject=technician)
    assert status == 200 and [unit["instance_id"] for unit in found["items"]] == [record["instance_id"]], found
    assert found["total"] == 1, found


def project_offer(customer):
    """A project sold at own prices: goods without a catalog price and a service as a flat rate,
    each with a text that starts from the article's template and stays as it was offered."""
    sku = f"LE-{uuid4().hex[:12].upper()}"
    seeder = "synthetic-seed-machine-builder"
    status, _, cabinet = master("/v1/articles:register", {"sku": sku, "name": "Control cabinet"},
                                subject=seeder)
    assert status == 201, (status, cabinet)
    template = f"/v1/articles/{cabinet['id']}/sales-text"
    text = "**Enthält den Industrie-PC.** Aufbau:\n\n- Schaltschrank\n- Bedienpanel"
    status, _, saved = master(template, {"expected_revision": 1, "text": text}, method="PUT", subject=seeder)
    assert status == 200 and saved["text"] == text and saved["revision"] == 2, (status, saved)

    def own(amount, unit):
        return {"amount": amount, "currency": "EUR", "per": {"value": "1", "unit": unit}}

    flat = {"value": "1", "unit": "LS"}
    lines = [{"sku": sku, "quantity": each(1), "text": saved["text"]},
             {"sku": SERVICE, "quantity": flat, "unit_price": own("55200", "LS"),
              "text": "Montage und *Inbetriebnahme* vor Ort"}]
    offer = {"customer_id": customer["id"], "lines": lines}
    status, _, problem = sales("/v1/sales/quotations", {"id": str(uuid4()), "offer": offer})
    assert status == 422 and problem["type"].endswith("/sales-line-price-missing"), (status, problem)
    assert problem["sku"] == sku, problem
    lines[0]["unit_price"] = own("8900", "EA")
    full = {"id": str(uuid4()), "offer": {**offer, "lines": [{**lines[1], "text": "x" * 2000}] * 50}}
    assert sales("/v1/sales/quotations", full)[0] == 201
    status, _, quote = sales("/v1/sales/quotations", {"id": str(uuid4()), "offer": offer})
    assert status == 201 and quote["offer"]["total"] == eur("64100.00"), (status, quote)
    path = f"/v1/sales/quotations/{quote['id']}"
    valid_until = (datetime.now(timezone.utc) + timedelta(days=14)).isoformat()
    assert sales(path + "/issue", {"expected_revision": 1, "valid_until": valid_until})[0] == 200
    pdf = document(path)
    for expected in ("Bedienpanel", "1 pauschal", "Control cabinet"):
        assert printed(expected) in pdf, expected
    # A new template changes neither the issued quotation nor what comes from it.
    assert master(template, {"expected_revision": 2, "text": "Neu"}, method="PUT", subject=seeder)[0] == 200
    assert document(path) == pdf
    status, _, used = sales(f"/v1/sales/quotation-line-texts?sku={sku}")
    assert status == 200 and [item["text"] for item in used["items"]] == [text], used
    assert sales(f"/v1/sales/quotation-line-texts?sku={sku}", subject=SHIPPER)[0] == 403
    assert sales(path + "/accept", {"expected_revision": 2})[0] == 200
    status, _, order = sales(path + "/conversion", command(expected_revision=3))
    assert status == 201 and [line["text"] for line in order["lines"]] == [
        line["text"] for line in lines], (status, order)
    # The service can be billed before the goods ship; then the order no longer changes.
    bill = f"{ORDERS}/{order['id']}/invoices"
    service = order["lines"][1]["id"]
    assert sales(bill, command(expected_revision=2, service_line_ids=[service]))[0] == 422
    assert sales(f"{ORDERS}/{order['id']}/service-lines/{service}/done", {})[0] == 200
    status, _, invoice = sales(bill, command(expected_revision=2, service_line_ids=[service]))
    assert status == 201 and invoice["net"] == eur("55200.00") and not invoice["final_invoice"], (status, invoice)
    assert invoice["lines"][0]["text"] == lines[1]["text"], invoice
    assert printed("Montage und ") in document(f"/v1/sales/invoices/{invoice['id']}")
    assert sales(f"{ORDERS}/{order['id']}/cancellation", command(expected_revision=2, reason="Zu spät"))[0] == 422
    assert sales(bill, command(expected_revision=2, service_line_ids=[service]))[0] == 409


def service_order(customer, prices):
    """A confirmed order over services at flat rates, all done; `prices` is one amount per line."""
    lines = [{"sku": SERVICE, "quantity": {"value": "1", "unit": "LS"}, "unit_price": {
        "amount": amount, "currency": "EUR", "per": {"value": "1", "unit": "LS"}}} for amount in prices]
    order_id, product = str(uuid4()), str(uuid4())
    status, _, order = sales(ORDERS, {"id": order_id, "offer": {"customer_id": customer["id"], "lines": lines},
                                      "for_instance_id": product, "customer_reference": "4500012345"})
    assert status == 201 and order["for_instance_id"] == product, (status, order)
    assert order["customer_reference"] == "4500012345", order
    listed = sales(f"/v1/sales/order-directory/combined?for_instance_id={product}")[2]["items"]
    assert [item["order"]["id"] for item in listed] == [order_id], listed
    status, _, order = sales(f"{ORDERS}/{order_id}/confirmation", command(expected_revision=order["revision"]))
    assert status == 200, (status, order)
    for line in order["lines"]:
        assert sales(f"{ORDERS}/{order_id}/service-lines/{line['id']}/done", {})[0] == 200
    return order


def bill(order, free=None, preview=False, **issue):
    """What billing the order answers; `free` is the tax case of its last line."""
    rates = [{"line_id": order["lines"][-1]["id"], "percent": "0", "tax_case": free}] if free else []
    status, _, invoice = sales(f"{ORDERS}/{order['id']}/invoices{':preview' if preview else ''}",
                               command(expected_revision=order["revision"], vat_rates=rates, **issue))
    return status, invoice


def service_invoice(customer, prices, **issue):
    """An order over services, all done and billed."""
    status, invoice = bill(service_order(customer, prices), **issue)
    assert status == 201 and invoice["final_invoice"], (status, invoice)
    return invoice


def open_item(invoice):
    status, _, ledger = sales(f"/v1/sales/invoices/{invoice['id']}/payments")
    assert status == 200, (status, ledger)
    return ledger["item"]


def month_revenue():
    status, _, table = sales("/v1/assistant/tools/monthly_revenue", {})
    assert status == 200, (status, table)
    return Decimal(table["rows"][0]["net"]["amount"])


def credit_notes(customer):
    """Two credit notes over parts of one invoice, before and after it was paid."""
    invoice = service_invoice(customer, ["1000", "500"], free="export")
    path = f"/v1/sales/invoices/{invoice['id']}"
    taxed, free = (line["line_id"] for line in invoice["lines"])
    revenue = month_revenue()
    assert invoice["total"] == eur("1690.00"), invoice
    status, _, left = sales(f"{path}/credits")
    assert status == 200 and left["items"] == [], (status, left)
    assert [line["amount"] for line in left["creditable"]] == [eur("1000.00"), eur("500.00")], left
    part = command(reason="Nachlass wegen Kratzern", lines=[
        {"line_id": taxed, "amount": eur("100.00")}, {"line_id": free, "amount": eur("50.00")}])
    status, _, shown = sales(f"{path}/credits:preview", part)
    assert status == 200 and shown["total"] == eur("169.00"), (status, shown)
    assert sales(f"{path}/credits", part, subject=SHIPPER)[0] == 403
    too_much = command(reason="Zu viel", lines=[{"line_id": taxed, "amount": eur("1000.01")}])
    status, _, problem = sales(f"{path}/credits", too_much)
    assert status == 422 and problem["type"].endswith("/sales-invoice-credit-invalid"), (status, problem)
    status, _, credit = sales(f"{path}/credits", part)
    assert status == 201 and credit["credit_number"].startswith("CAN-"), (status, credit)
    assert (credit["net"], credit["vat"], credit["remaining"]) == (eur("150.00"), eur("19.00"), eur("1521.00")), credit
    assert {tax.get("tax_case"): tax["amount"] for tax in credit["taxes"]} == {
        None: eur("19.00"), "export": eur("0.00")}, credit
    assert sales(f"{path}/credits", part)[::2] == (200, credit)
    assert sales(f"{path}/credits", {**part, "reason": "Anders"})[0] == 409
    paper = f"{path}/credits/{credit['id']}"
    assert printed(credit["credit_number"]) in document(paper)
    xml = download(f"{paper}/xml").decode()
    assert "<ram:TypeCode>381</ram:TypeCode>" in xml and invoice["invoice_number"] in xml, xml
    item = open_item(invoice)
    assert (item["status"], item["remaining"], item["credited"]) == ("open", eur("1521.00"), eur("169.00")), item
    assert month_revenue() == revenue - 150
    status, _, problem = sales(f"{path}/cancellation", command(reason="Doch ganz"))
    assert status == 409 and problem["type"].endswith("/sales-invoice-credited"), (status, problem)
    today = datetime.now(ZoneInfo("Europe/Berlin")).date().isoformat()
    payment = command(amount=eur("1521.00"), payment_date=today, reference="Synthetic transfer 02")
    assert sales(f"{path}/payments", payment)[2]["remaining"] == eur("0.00")
    # The paid invoice is credited once more: now the customer gets money back.
    piece = command(reason="Leistung nicht erbracht", lines=[{"line_id": taxed, "quantity": {"value": "1", "unit": "LS"}}])
    status, _, credit = sales(f"{path}/credits", piece)
    assert status == 201 and (credit["net"], credit["vat"]) == (eur("900.00"), eur("171.00")), (status, credit)
    item = open_item(invoice)
    assert (item["status"], item["to_refund"]) == ("paid", eur("1071.00")), item
    back = command(amount=eur("1071.00"), payment_date=today, reference="Synthetic refund", refund=True)
    assert sales(f"{path}/payments", {**back, "amount": eur("1071.01")})[0] == 409
    assert sales(f"{path}/payments", back)[2]["remaining"] == eur("0.00")
    item = open_item(invoice)
    assert item["status"] == "paid" and "to_refund" not in item and len(item["credits"]) == 2, item
    # Taking back the payment opens what is left of the invoice and what went back.
    undo = f"{path}/payments/{payment['command_id']}/reversal"
    undone = command(reason="Synthetic mix-up")
    ledger = eventually(lambda: next((body for status, _, body in [sales(undo, undone)] if status == 200), None),
                        "payment taken back")
    assert ledger["item"]["remaining"] == eur("1521.00") and ledger["item"]["status"] != "paid", ledger
    status, _, unpaid = sales(f"/v1/sales/invoices?unpaid=true&customer_id={customer['id']}")
    assert status == 200 and invoice["id"] in [row["invoice_id"] for row in unpaid["items"]], unpaid
    return [invoice["invoice_number"], *(own["credit_number"] for own in item["credits"])]


def cash_discounts(customer):
    """The customer's cash discount goes from Master Data onto the invoice; a payment short by it settles
    the invoice once a person confirms it, and late only when they say so."""
    path, writer = f"/v1/partners/{customer['id']}", "synthetic-writer"
    terms = {"percent": "2", "days": 14}
    kept = {key: customer["profile"][key] for key in ("contact", "currency", "language") if key in customer["profile"]}

    def agree(discount, days=30):
        status, _, stored = master(path)
        assert status == 200, (status, stored)
        return master(f"{path}/update-details", {
            "expected_revision": stored["revision"], "name": stored["name"],
            "profile_details": {**kept, "payment_days": days, "cash_discount": discount}}, subject=writer)[0]

    assert agree(terms, days=10) == 422, "a discount longer than the payment days"
    assert agree(terms) == 204 and master(path)[2]["profile"]["cash_discount"] == terms
    invoice = service_invoice(customer, ["1000", "500"], free="export")
    assert agree(None, customer["profile"]["payment_days"]) == 204
    assert "cash_discount" not in master(path)[2]["profile"]
    granted = invoice["cash_discount"]
    assert (granted["percent"], granted["days"], granted["amount"]) == ("2", 14, eur("33.80")), invoice
    path = f"/v1/sales/invoices/{invoice['id']}"
    assert "#SKONTO#TAGE=14#PROZENT=2.00#\n" in download(f"{path}/xml").decode()
    assert open_item(invoice)["cash_discount"] == granted
    # The bank statement: exactly the amount less the discount is clear, and the command confirms it.
    entry = bank_statement(invoice["invoice_number"], "1656.20")
    assert entry["state"] == "clear" and entry["payment"]["cash_discount"], entry
    unsaid = {key: value for key, value in entry["payment"].items() if key != "cash_discount"}
    more = {**entry["payment"], "command_id": str(uuid4()), "amount": eur("1656.19")}
    assert sales(f"{path}/payments", more)[0] == 409, "short by more than the discount"
    status, _, receipt = sales(f"{path}/payments", entry["payment"])
    assert status == 200 and receipt["remaining"] == eur("0.00"), (status, receipt)
    assert receipt["cash_discount"] == {"amount": eur("33.80"), "taxes": [
        {"percent": "19", "taxable": eur("20.00"), "amount": eur("3.80")},
        {"percent": "0", "tax_case": "export", "taxable": eur("10.00"), "amount": eur("0.00")}]}, receipt
    assert sales(f"{path}/payments", unsaid)[0] == 409, "the same command without the discount"
    item = open_item(invoice)
    assert item["status"] == "paid" and "cash_discount" not in item, item
    # Without a word the invoice takes the terms of the order; a shorter payment stays a part payment.
    plain = service_invoice(customer, ["100"], cash_discount=None)
    assert "cash_discount" not in plain, plain
    late = service_invoice(customer, ["100"], cash_discount={"percent": "3", "days": 1})
    today = datetime.now(ZoneInfo("Europe/Berlin")).date()
    pays = command(amount=eur("115.43"), payment_date=today.isoformat(), reference="Synthetic transfer 03")
    assert sales(f"/v1/sales/invoices/{plain['id']}/payments", {**pays, "cash_discount": True})[0] == 409
    assert sales(f"/v1/sales/invoices/{plain['id']}/payments", pays)[2]["remaining"] == eur("3.57")
    status, _, receipt = sales(f"/v1/sales/invoices/{late['id']}/payments",
                               {**pays, "command_id": str(uuid4()), "cash_discount": True})
    assert status == 200 and receipt["cash_discount"]["amount"] == eur("3.57"), (status, receipt)
    return invoice["invoice_number"]


def progress_invoices(customer):
    """A part of an order is billed in advance; the final invoice deducts it per VAT rate and tax case."""
    order, transfer = service_order(customer, ["1000", "500"]), "Synthetic transfer 04"
    path = f"{ORDERS}/{order['id']}"
    part = {"progress": {"percent": "30"}, "free": "export"}
    status, preview = bill(order, preview=True, **part)
    assert status == 200 and preview["total"] == eur("507.00"), (status, preview)
    assert {hint["line_id"] for hint in preview["hints"]} <= {line["id"] for line in order["lines"]}, preview
    status, progress = bill(order, **part)
    assert status == 201 and not progress["final_invoice"] and not progress["delivery_notes"], (status, progress)
    assert [(line["net"], line["vat_percent"], line.get("tax_case")) for line in progress["lines"]] == [
        (eur("150.00"), "0", "export"), (eur("300.00"), "19", None)], progress["lines"]
    first = f"/v1/sales/invoices/{progress['id']}"
    assert "<ram:TypeCode>326</ram:TypeCode>" in download(f"{first}/xml").decode()
    assert open_item(progress)["progress"] is True
    entry = bank_statement(progress["invoice_number"], "507.00")
    assert entry["state"] == "clear" and sales(f"{first}/payments", entry["payment"])[0] == 200, entry
    status, problem = bill(order, free="export", progress={"percent": "70.01"})
    assert status == 422 and problem["type"].endswith("/sales-invoice-invalid"), (status, problem)
    revision = {"expected_revision": order["revision"], "reason": "Synthetic"}
    assert sales(f"{path}/cancellation", command(**revision))[0] == 422, "a progress invoice is open"
    # A part of it is credited; only the rest is deducted, and that cannot be credited again.
    line = progress["lines"][1]["line_id"]
    credit = {"reason": "Billed too much", "lines": [{"line_id": line, "amount": eur("100.00")}]}
    assert sales(f"{first}/credits", command(**credit))[0] == 201
    # Billed with VAT after all, the tax-free part has nothing to be deducted from.
    status, preview = bill(order, preview=True)
    assert status == 200 and preview["progress_left"] == eur("150.00"), (status, preview)
    status, problem = bill(order)
    assert status == 409 and problem["type"].endswith("/sales-progress-left"), (status, problem)
    status, final = bill(order, free="export")
    assert status == 201 and final["final_invoice"], (status, final)
    [taken] = final["deductions"]
    assert taken["invoice_number"] == progress["invoice_number"], taken
    assert (taken["net"], taken["vat"], taken["total"]) == (eur("350.00"), eur("38.00"), eur("388.00")), taken
    assert final["taxes"] == [
        {"percent": "19", "taxable": eur("800.00"), "amount": eur("152.00")},
        {"percent": "0", "tax_case": "export", "taxable": eur("350.00"), "amount": eur("0.00")}], final["taxes"]
    assert (final["net"], final["total"]) == (eur("1150.00"), eur("1302.00")), final
    assert progress["invoice_number"] in download(f"/v1/sales/invoices/{final['id']}/xml").decode()
    assert download(f"/v1/sales/invoices/{final['id']}/pdf")[:4] == b"%PDF"
    assert all(line["amount"] == eur("0.00") for line in sales(f"{first}/credits")[2]["creditable"])
    # Billed in full in advance, nothing is left to pay. Cancelling the final invoice frees the
    # progress invoice again.
    order = service_order(customer, ["333.33"])
    status, progress = bill(order, progress={"amount": eur("333.33")})
    assert status == 201, (status, progress)
    first = f"/v1/sales/invoices/{progress['id']}/cancellation"
    status, final = bill(order)
    assert status == 201 and final["total"] == eur("0.00"), (status, final)
    assert open_item(final)["status"] == "paid"
    status, _, problem = sales(first, command(reason="Synthetic"))
    assert status == 409 and problem["type"].endswith("/sales-invoice-deducted"), (status, problem)
    assert sales(f"/v1/sales/invoices/{final['id']}/cancellation", command(reason="Synthetic"))[0] == 201
    assert sales(first, command(reason="Synthetic"))[0] == 201
    status, final = bill(order)
    assert status == 201 and "deductions" not in final and final["net"] == eur("333.33"), (status, final)
    return taken["invoice_number"]


def hours_and_internal_order(customer):
    """The hours worked go on the invoice; an order of the company for itself is never billed."""
    line = {"sku": SERVICE, "quantity": hours(8), "unit_price": {**eur("95"), "per": hours(1)}}
    order_id = str(uuid4())
    path = f"{ORDERS}/{order_id}"
    status, _, order = sales(ORDERS, {"id": order_id, "offer": {"customer_id": customer["id"], "lines": [line]}})
    assert status == 201, (status, order)
    status, _, order = sales(f"{path}/confirmation", command(expected_revision=order["revision"]))
    assert status == 200, (status, order)
    work = order["lines"][0]["id"]
    status, _, order = sales(f"{path}/details", command(
        expected_revision=order["revision"], hours=[{"id": work, "quantity": hours("13.5")}]))
    assert status == 200 and order["total"] == eur("1282.50"), (status, order)
    assert sales(f"{path}/service-lines/{work}/done", {})[0] == 200
    assert sales(f"{path}/details", command(
        expected_revision=order["revision"], hours=[{"id": work, "quantity": hours(9)}]))[0] == 422
    status, invoice = bill(order)
    assert status == 201 and invoice["net"] == eur("1282.50"), (status, invoice)

    internal = command(title="Neue Greiferserie")
    status, _, project = sales("/v1/sales/internal-orders", internal)
    assert status == 201 and project["internal"] and project["status"] == "confirmed", (status, project)
    assert project["order_number"] and project["total"] == eur("0.00"), project
    assert sales("/v1/sales/internal-orders", internal)[2]["order_number"] == project["order_number"]
    assert sales("/v1/sales/internal-orders", {**internal, "title": "Anderes"})[0] == 409
    assert sales(f"{ORDERS}/{project['id']}/service-lines/{project['lines'][0]['id']}/done", {})[0] == 200
    assert bill(project)[0] == 422
    waiting = sales("/v1/sales/order-directory/combined?to_bill=true")[2]["items"]
    assert project["id"] not in [item["order"]["id"] for item in waiting]


def direct_invoices(customer):
    """Services billed without an order, once and every month; the order behind an invoice makes itself."""
    def flat(amount):
        return {"title": "Synthetic licence", "quantity": {"value": "1", "unit": "LS"}, "unit_price": {
            "amount": amount, "currency": "EUR", "per": {"value": "1", "unit": "LS"}}}

    def dates(period):
        return [period[end].replace("-", "") for end in ("from", "to")]

    path = "/v1/sales/invoices"
    today = datetime.now(ZoneInfo("Europe/Berlin")).date()
    period = {"from": (today - timedelta(days=3)).isoformat(), "to": today.isoformat()}
    offer = {"customer_id": customer["id"], "lines": [flat("100"), {"sku": SERVICE, "quantity": hours("1.5")}],
             "customer_reference": "4500012345"}
    body = command(offer=offer, service_period=period, payment_days=10)
    status, _, preview = sales(f"{path}:preview", body)
    assert status == 200 and preview["service_period"] == period, (status, preview)
    assert sales(f"{path}/{body['command_id']}")[0] == 404, "a preview writes nothing"
    # The preview names the lines the invoice will have, so one of them can take another rate.
    body["vat_rates"] = [{"line_id": preview["lines"][0]["line_id"], "percent": "7"}]
    status, _, invoice = sales(path, body)
    assert status == 201 and invoice["direct"] and invoice["service_period"] == period, (status, invoice)
    assert [line["vat_percent"] for line in invoice["lines"]] == ["7", "19"], invoice
    assert (invoice["id"], invoice["net"]) == (body["command_id"], preview["net"]), invoice
    assert sales(path, body)[::2] == (200, invoice), "the same command again"
    status, _, problem = sales(path, {**body, "payment_days": 11})
    assert status == 409 and problem["type"].endswith("/sales-invoice-command-in-use"), (status, problem)
    status, _, order = sales(f"{ORDERS}/{invoice['order_id']}")
    assert status == 200 and order["status"] == "confirmed", (status, order)
    assert order["order_number"] == invoice["order_number"], order
    paper = document(f"{path}/{invoice['id']}")
    german = " - ".join(date.fromisoformat(period[end]).strftime("%d.%m.%Y") for end in ("from", "to"))
    assert printed(f"Leistungszeitraum: {german}") in paper or printed(
        f"Service period: {period['from']} - {period['to']}") in paper, "no service period"
    assert printed(invoice["order_number"]) not in paper, "the customer never saw this order"
    xml = download(f"{path}/{invoice['id']}/xml").decode()
    billing = xml.split("<ram:BillingSpecifiedPeriod>")[1].split("</ram:BillingSpecifiedPeriod>")[0]
    assert all(day in billing for day in dates(period)), billing
    goods = command(offer={**offer, "lines": [{"sku": SPARE, "quantity": each(1)}]})
    status, _, problem = sales(path, goods)
    assert status == 422 and problem["type"].endswith("/sales-direct-invoice-goods"), (status, problem)
    assert problem["sku"] == SPARE and sales(f"{ORDERS}/{goods['command_id']}")[0] == 404, problem
    assert sales(path, body, subject=SHIPPER)[0] == 403
    # Cancelled, the order can be billed again and still names the period.
    assert sales(f"{path}/{invoice['id']}/cancellation", command(reason="Synthetic"))[0] == 201
    status, problem = bill(order, expected_total=eur("1.00"))
    assert status == 409 and problem["type"].endswith("/sales-invoice-total-changed"), (status, problem)
    status, again = bill(order)
    assert status == 201 and again["service_period"] == period, (status, again)

    # Every month since 62 days ago: two or three periods are due, billed one after the other.
    recurring = "/v1/sales/recurring-invoices"
    product = str(uuid4())
    draft = {"id": str(uuid4()), "title": "Synthetic licence", "interval": "month", "for_instance_ids": [product],
             "starts_on": (today - timedelta(days=62)).isoformat(),
             "offer": {"customer_id": customer["id"], "lines": [flat("49")]}}
    status, _, own = sales(recurring, draft)
    assert status == 201 and (own["state"], own["total"]) == ("due", eur("49.00")), (status, own)
    assert sales(recurring, draft)[0] == 200
    assert sales(recurring, {**draft, "title": "Other"})[0] == 409
    path = f"{recurring}/{own['id']}"
    first = own["next_period"]
    listed = sales(f"{recurring}?due=true")[2]
    assert own["id"] in [item["id"] for item in listed["items"]] and listed["total"] >= 1, listed
    covering = [sales(f"{recurring}?for_instance_id={unit}")[2]["items"] for unit in (product, uuid4())]
    assert [[item["id"] for item in found] for found in covering] == [[own["id"]], []], covering
    assert covering[0][0]["for_instance_ids"] == [product], covering
    status, _, table = sales("/v1/assistant/tools/orders_to_bill", {})
    assert status == 200 and "Synthetic licence" in [row.get("recurring_invoice") for row in table["rows"]], table
    issue = command(period_from=first["from"])
    status, _, preview = sales(f"{path}/invoices:preview", issue)
    assert status == 200 and preview["total"] == eur("58.31"), (status, preview)
    # Two people click at the same time: one invoice.
    other = command(period_from=first["from"])
    with ThreadPoolExecutor(2) as pool:
        answers = list(pool.map(lambda body: sales(f"{path}/invoices", body), (issue, other)))
    assert sorted(status for status, _, _ in answers) == [201, 409], answers
    won = 0 if answers[0][0] == 201 else 1
    invoice, refused = answers[won][2], answers[1 - won][2]
    assert refused["type"].endswith("/sales-recurring-invoice-period-billed"), refused
    assert invoice["service_period"] == first, invoice
    assert sales(f"{path}/invoices", (issue, other)[won])[::2] == (200, invoice)
    own = sales(path)[2]
    assert own["last_invoice"] == {"id": invoice["id"], "invoice_number": invoice["invoice_number"],
                                   "order_id": invoice["order_id"]}, own
    # Cancelled and billed again, the new invoice is the last one; the period stays billed.
    assert sales(f"/v1/sales/invoices/{invoice['id']}/cancellation", command(reason="Synthetic"))[0] == 201
    status, again = bill(sales(f"{ORDERS}/{invoice['order_id']}")[2])
    assert status == 201 and again["service_period"] == first, (status, again)
    billed, own = own, sales(path)[2]
    assert own["last_invoice"]["invoice_number"] == again["invoice_number"], own
    assert (own["billed_periods"], own["next_period"]) == (1, billed["next_period"]), own
    # Repriced after the preview: neither the old page nor the old total is issued.
    terms = {key: draft[key] for key in ("title", "interval", "starts_on")}
    dearer = {**draft["offer"], "lines": [flat("80")]}
    status, _, own = sales(path, {**terms, "offer": dearer, "expected_revision": own["revision"]}, method="PUT")
    assert status == 200, (status, own)
    stale = command(period_from=own["next_period"]["from"], expected_total=eur("58.31"))
    status, _, problem = sales(f"{path}/invoices", stale)
    assert status == 409 and problem["type"].endswith("/sales-invoice-total-changed"), (status, problem)
    assert problem["total"] == eur("95.20") and sales(path)[2]["revision"] == own["revision"], problem
    status, _, problem = sales(f"{path}/invoices", {
        **stale, "expected_total": eur("95.20"), "expected_revision": own["revision"] - 1})
    assert status == 409 and problem["type"].endswith("/sales-recurring-invoice-changed"), (status, problem)
    following = own["next_period"]
    assert following["from"] == (date.fromisoformat(first["to"]) + timedelta(days=1)).isoformat(), own
    status, _, second = sales(f"{path}/invoices", command(
        period_from=following["from"], expected_total=eur("95.20"), expected_revision=own["revision"]))
    assert status == 201 and second["service_period"] == following, (status, second)
    xml = download(f"/v1/sales/invoices/{second['id']}/xml").decode()
    assert all(day in xml for day in dates(following)), xml
    own = sales(path)[2]
    ahead = (today + timedelta(days=400)).isoformat()
    status, _, problem = sales(f"{path}/invoices", command(period_from=ahead))
    assert status == 409 and problem["type"].endswith("/sales-recurring-invoice-not-due"), (status, problem)
    # The schedule is fixed now; the end is not.
    change = {**{key: draft[key] for key in ("title", "interval", "starts_on", "offer")},
              "offer": dearer, "expected_revision": own["revision"]}
    status, _, problem = sales(path, {**change, "interval": "year"}, method="PUT")
    assert status == 422 and problem["type"].endswith("/sales-recurring-invoice-schedule-fixed"), (status, problem)
    status, _, ended = sales(path, {**change, "ends_on": following["to"]}, method="PUT")
    assert status == 200 and ended["state"] == "ended" and "next_period" not in ended, (status, ended)
    assert sales(path, {**change, "title": "Late"}, method="PUT")[0] == 409, "an old revision"
    assert own["id"] not in [item["id"] for item in sales(f"{recurring}?due=true")[2]["items"]]


def main():
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Run the machine builder scenario against a fresh, explicitly named test stack")
    for origin in (MASTER_DATA, SALES, PROCUREMENT, INVENTORY):
        wait_until_ready(origin)

    # 1. Master data: the machine-builder data set, a customer and the two suppliers it buys from.
    # The articles keep their seeded prices; the buyer orders them from these two. The screws are
    # priced per 100 EA.
    partners, articles = load_data_set()
    customer = partner(pick(partners, "customer"))
    frames = partner(pick(partners, "supplier", "structural"))
    drives = partner(pick(partners, "supplier", "drive"))
    machine, spare, screws = articles[MACHINE], articles[SPARE], articles[SCREWS]
    service = articles[SERVICE]
    assert service["kind"] == "service" and service["sales_price"]["per"] == hours(1), service
    assert [article["sales_price"]["per"] for article in (machine, spare, screws)] == [
        each(1), each(1), each(100)] and screws["purchase_price"]["per"] == each(100), screws
    # Each machine ships with its own serial number.
    for article, supplier, days in ((machine, frames, 21), (spare, drives, 7), (screws, drives, 7)):
        set_commercial(article["sku"], kind=article["kind"], sales_price=article["sales_price"],
                       purchase_price=article["purchase_price"],
                       preferred_supplier={"partner_id": supplier["id"], "lead_time_days": days},
                       serial_numbered=article is machine)

    # 2. Quotation with a machine, spare parts, screws and 2.5 hours of commissioning at their
    # Master Data sales prices; the customer accepts, it becomes an order.
    quote_id = str(uuid4())
    offer = {"customer_id": customer["id"], "lines": [
        {"sku": MACHINE, "quantity": each(2)},
        {"sku": SPARE, "quantity": each(8), "discount_percent": "10"},
        {"sku": SCREWS, "quantity": each(250)},
        {"sku": SERVICE, "quantity": hours("2.5")},
    ]}
    # A service is sold in hours, goods in whole pieces.
    for wrong in ({"sku": SERVICE, "quantity": each(2)}, {"sku": SPARE, "quantity": hours(2)}):
        status, _, problem = sales("/v1/sales/quotations", {"id": str(uuid4()), "offer": {
            "customer_id": customer["id"], "lines": [wrong]}})
        assert status == 422 and is_problem(problem, 422), (wrong, status, problem)
    # A customer billing in CHF cannot be quoted yet; the refusal names the customer and currency.
    franc = partner(next(code for code, row in sorted(partners.items())
                         if "customer" in row["roles"] and row["profile"]["currency"] == "CHF"))
    status, _, problem = sales("/v1/sales/quotations", {"id": str(uuid4()), "offer": {
        **offer, "customer_id": franc["id"]}})
    assert status == 422 and problem["type"].endswith("/sales-customer-currency-unsupported"), problem
    assert (problem["customer"], problem["currency"]) == (franc["code"], "CHF"), problem
    status, _, quote = sales("/v1/sales/quotations", {"id": quote_id, "offer": offer})
    assert status == 201, (status, quote)
    nets = [cents(2 * Decimal(machine["sales_price"]["amount"])),
            cents(8 * Decimal(spare["sales_price"]["amount"]) * Decimal("0.9")),
            cents(250 * Decimal(screws["sales_price"]["amount"]) / 100),
            cents(Decimal("2.5") * Decimal(service["sales_price"]["amount"]))]
    lines = quote["offer"]["lines"]
    assert all(line["article_version"]["version_id"] for line in lines[:3]), lines
    assert "article_version" not in lines[3], lines
    assert [line["net"] for line in lines] == [eur(net) for net in nets], lines
    assert [(line["name"], Decimal(line["unit_price"]["amount"]), line["unit_price"]["per"]) for line in lines] == [
        (article["name"], Decimal(article["sales_price"]["amount"]), article["sales_price"]["per"])
        for article in (machine, spare, screws, service)], lines
    assert lines[2]["quantity"] == each(250), lines
    assert not any("product_revision" in line for line in lines), lines
    total = cents(sum(Decimal(net) for net in nets))
    assert quote["offer"]["total"] == eur(total) and quote["offer"]["customer"]["code"] == customer["code"]
    path = f"/v1/sales/quotations/{quote_id}"
    valid_until = (datetime.now(timezone.utc) + timedelta(days=14)).isoformat()
    status, _, issued = sales(path + "/issue", {"expected_revision": 1, "valid_until": valid_until})
    assert status == 200 and issued["quotation_number"].startswith("SQ-"), issued
    assert sales(path + "/accept", {"expected_revision": 2}, subject=BUYER)[0] == 403
    status, _, accepted = sales(path + "/accept", {"expected_revision": 2})
    assert status == 200 and accepted["status"] == "accepted", accepted
    due = (date.today() + timedelta(days=2)).isoformat()
    status, _, order = sales(path + "/conversion", command(expected_revision=3, delivery_date=due))
    assert status == 201 and order["source_quotation"]["id"] == quote_id, (status, order)
    assert order["status"] == "confirmed", order
    order_number = order["order_number"]
    assert order_number.startswith("SO-")
    assert [line["unit_price"]["per"] for line in order["lines"]] == [each(1), each(1), each(100), hours(1)], order
    assert [line["net"] for line in order["lines"]] == [eur(net) for net in nets], order
    assert [line.get("article_version") for line in order["lines"]] == [line.get("article_version") for line in lines]
    machine_line, spare_line, screw_line, service_line = (line["id"] for line in order["lines"])
    for pdf in (document(path), document(f"{ORDERS}/{order['id']}")):
        assert f"({MACHINE} {lines[0]['article_version']['label']})".encode() in pdf
        german = nets[2].replace(".", ",")
        assert b"(je 100 Stk.)" in pdf and f"({german} EUR)".encode() in pdf

    # 3. What is missing: no machine in stock, a few spare parts and screws at most. The screws
    # are counted in EA, not in their price basis.
    def reserved():
        status, _, body = call(f"/v1/procurement/sales-orders/{order['id']}/availability")
        found = {part["sku"]: part for part in body["parts"]} if status == 200 else {}
        return found if {MACHINE, SPARE, SCREWS} <= set(found) else None
    missing = eventually(reserved, "order reserved in Inventory")
    assert SERVICE not in missing, missing
    assert missing[MACHINE]["reserved"] == each(0) and missing[MACHINE]["missing"] == each(2), missing
    spare_missing = int(missing[SPARE]["missing"]["value"])
    assert 0 < spare_missing <= 8 and int(missing[SPARE]["reserved"]["value"]) == 8 - spare_missing, missing
    screws_missing = int(missing[SCREWS]["missing"]["value"])
    assert 0 < screws_missing <= 250, missing
    assert int(missing[SCREWS]["reserved"]["value"]) == 250 - screws_missing, missing

    # 4. One purchase order per preferred supplier, created and issued by the buyer.
    drafts = f"/v1/procurement/sales-orders/{order['id']}/purchase-orders"
    assert call(drafts, command(), subject=SELLER)[0] == 403
    status, _, created = call(drafts, command())
    assert status == 201 and created["unresolved"] == [], created
    by_supplier = {draft["supplier"]["id"]: draft for draft in created["purchase_orders"]}
    assert set(by_supplier) == {frames["id"], drives["id"]}, created
    machine_po, spare_po = by_supplier[frames["id"]], by_supplier[drives["id"]]
    assert [(line["sku"], line["quantity"]) for line in machine_po["lines"]] == [(MACHINE, each(2))]
    assert sorted((line["sku"], line["quantity"]) for line in spare_po["lines"]) == [
        (SCREWS, each(screws_missing)), (SPARE, each(spare_missing))], spare_po
    assert machine_po["total"] == eur(cents(2 * Decimal(machine["purchase_price"]["amount"]))), machine_po
    spare_nets = (spare_missing * Decimal(spare["purchase_price"]["amount"]),
                  screws_missing * Decimal(screws["purchase_price"]["amount"]) / 100)
    assert spare_po["total"] == eur(cents(sum(Decimal(cents(net)) for net in spare_nets))), spare_po
    for draft in (machine_po, spare_po):
        status, _, po = call(f"/v1/procurement/order-purchase-orders/{draft['purchase_order_id']}/issue",
                             command(expected_revision=1))
        assert status == 200 and po["state"] == "issued" and po["purchase_order_number"].startswith("PO-"), po
    ordered = parts(order["id"])
    assert ordered[MACHINE]["ordered"] == each(2) and ordered[SPARE]["missing"] == each(0), ordered
    assert ordered[SCREWS]["missing"] == each(0), ordered

    # 5. Goods receipt: one machine first, then all spare parts and screws; all go to this order.
    def receive(draft, quantities, actual=None):
        eventually(lambda: in_inventory(draft["purchase_order_id"]), "issued purchase order in Inventory")
        assert {line["sku"] for line in draft["lines"]} == set(quantities), draft
        received = [{"line_id": line["line_id"], "quantity": each(quantities[line["sku"]])}
                    for line in draft["lines"]]
        if actual:
            [unit] = received
            unit["version_id"] = actual
        status, _, receipt = inventory(f"/v1/inventory/purchase-orders/{draft['purchase_order_id']}/receipts",
                                       command(lines=received))
        assert status == 201, (status, receipt)
        assert sorted((row["sku"], row["sales_order_id"], row["quantity"]) for row in receipt["allocations"]) == [
            (sku, order["id"], each(quantity)) for sku, quantity in sorted(quantities.items())], receipt
        return receipt

    assert ship(order["id"], [(machine_line, 1)], subject=RECEIVER)[0] == 403
    receive(machine_po, {MACHINE: 1})
    eventually(lambda: purchase_order(machine_po["purchase_order_id"], "partly_received"), "partial receipt")
    receive(spare_po, {SPARE: spare_missing, SCREWS: screws_missing})
    eventually(lambda: purchase_order(spare_po["purchase_order_id"], "received"), "spare parts received")
    _, lines = shippable(order["id"])
    assert service_line not in lines, lines
    assert (lines[machine_line]["ready"], lines[machine_line]["outstanding"]) == (each(1), each(1)), lines
    assert (lines[spare_line]["ready"], lines[spare_line]["outstanding"]) == (each(8), each(0)), lines
    assert (lines[screw_line]["ready"], lines[screw_line]["outstanding"]) == (each(250), each(0)), lines
    assert lines[machine_line].get("serial_numbered") and "serial_numbered" not in lines[spare_line], lines

    # 6. Partial shipment of what is there, with a delivery note.
    machines, spares = warehouse(MACHINE, order["id"]), warehouse(SPARE, order["id"])
    screw_stock = warehouse(SCREWS, order["id"])
    status, headers, problem = ship(order["id"], [(machine_line, 2)])
    assert status == 422 and is_problem(problem, 422), problem
    first_serial, second_serial = (f"MB-{uuid4().hex[:10].upper()}" for _ in range(2))
    status, _, problem = ship(order["id"], [(machine_line, 1)])
    assert status == 422 and problem["detail"] == "Enter one serial number per unit", problem
    status, _, problem = ship(order["id"], [(spare_line, 1)], serials={spare_line: ["S-1"]})
    assert status == 422 and problem["detail"] == "This article has no serial numbers", problem
    first_id = str(uuid4())
    status, _, first = ship(order["id"], [(machine_line, 1), (spare_line, 8), (screw_line, 250)],
                            shipment_id=first_id, serials={machine_line: [f" {first_serial} "]})
    assert status == 201 and first["delivery_note_number"].startswith("DN-"), (status, first)
    assert [unit["serial_number"] for unit in first["lines"][0]["serials"]] == [first_serial], first
    instances = "/v1/assistant/tools/delivered_instances"
    assert inventory(instances, {"serial_number": first_serial})[0] == 403
    status, _, table = inventory(instances, {"serial_number": first_serial}, subject=SHIPPER)
    assert status == 200 and table["total"] == 1, (status, table)
    unit = table["rows"][0]
    assert unit["instance_id"] == first["lines"][0]["serials"][0]["instance_id"], (unit, first)
    assert unit["customer_id"] == customer["id"] and unit["sales_order_id"] == order["id"]
    assert unit["delivery_note"] == first["delivery_note_number"], (unit, first)
    assert unit["version_id"] == first["lines"][0]["versions"][0]["article_version"]["version_id"]
    assert unit["shipped_at"] == first["shipped_at"]
    machines, spares = booked_out(MACHINE, machines, 1), booked_out(SPARE, spares, 8)
    booked_out(SCREWS, screw_stock, 250)
    partly = eventually(lambda: sales_order(order["id"], "partly_shipped", 1), "partial shipment in Sales")
    assert {line["line_id"]: line["open"] for line in partly["fulfillment"]["lines"]} == {
        machine_line: each(1), spare_line: each(0), screw_line: each(0)}
    status, headers, pdf = delivery_note(order["id"], first_id)
    assert status == 200 and headers["Content-Type"] == "application/pdf" and pdf.startswith(b"%PDF-"), status
    assert f'({first["delivery_note_number"]})'.encode() in pdf
    assert printed("Teillieferung: Die offenen Mengen folgen mit einer späteren Lieferung.") in pdf
    assert f"(S/N: {first_serial})".encode() in pdf
    parcels = f"/v1/inventory/shipments/{first_id}/parcels"
    parcel = {"carrier": "DHL", "tracking_number": "00340434161094042557"}
    assert call(parcels, {"parcels": [parcel]}, origin=INVENTORY, method="PUT")[0] == 403

    def to_announce():
        before = f"DN-{int(first['delivery_note_number'][3:]) - 1:08}"
        status, _, page = inventory(
            f"/v1/inventory/shipments?without_parcels=true&after={before}", subject=SHIPPER)
        assert status == 200, page
        return [row["shipment_id"] for row in page["items"]]

    assert to_announce() == [first_id]
    for sent in ([], [parcel]):
        status, _, noted = call(parcels, {"parcels": sent}, origin=INVENTORY, subject=SHIPPER, method="PUT")
        assert status == 200 and noted.get("parcels", []) == sent, (status, noted)
    assert shippable(order["id"])[0]["shipments"][0]["parcels"] == [parcel]
    assert to_announce() == []
    tools, technician = "/v1/inventory/tools", "synthetic-service-technician"
    for expected in (201, 200):
        status, _, tool = inventory(tools, {"sku": MACHINE, "serial_number": "OWN-1"}, subject=technician)
        assert (status, tool["state"], tool["serial_number"]) == (expected, "tool", "OWN-1"), (status, tool)
    for sku, serial, expected, reason in ((SPARE, "OWN-2", 422, "inventory-tool-without-serial-number"),
                                          (MACHINE, first_serial, 409, "inventory-tool-not-in-house")):
        status, _, problem = inventory(tools, {"sku": sku, "serial_number": serial}, subject=technician)
        assert status == expected and problem["type"].endswith("/" + reason), (status, problem)

    # The supplier delivers a newer compatible release on the second trip.
    ordered_version = machine_po["lines"][0]["article_version"]
    versions = f"/v1/articles/{ordered_version['article_id']}/versions"
    steward = "synthetic-article-steward"
    status, _, draft = master(versions, {"reason": "Stronger mounting plate"}, subject=steward)
    assert status == 201, draft
    status, _, actual = master(f"{versions}/{draft['id']}/release",
                               {"expected_revision": draft["revision"], "replaces_previous": True},
                               subject=steward)
    assert status == 200 and actual["id"] != ordered_version["version_id"], actual
    receipt = receive(machine_po, {MACHINE: 1}, actual["id"])
    assert receipt["lines"][0]["article_version"]["version_id"] == actual["id"], receipt
    machines = warehouse(MACHINE, order["id"])
    second_id = str(uuid4())
    status, _, problem = ship(order["id"], [(machine_line, 1)], serials={machine_line: [first_serial]})
    assert status == 409 and first_serial in problem["detail"], (status, problem)
    # Only the second unit has a confirmed installation. The first shipment's
    # spare parts and screws do not establish that they were installed.
    screws_version = next(line["article_version"] for line in spare_po["lines"] if line["sku"] == SCREWS)
    component = {"article_id": screws_version["article_id"], "version_id": screws_version["version_id"],
                 "quantity": each(4)}
    assignment = {"serial_number": second_serial, "version_id": actual["id"],
                  "components": [{**component, "version_id": actual["id"]}]}
    shipment = {"command_id": second_id,
                "lines": [{"line_id": machine_line, "quantity": each(1), "serials": [assignment]}]}
    shipments = f"/v1/inventory/sales-orders/{order['id']}/shipments"
    assert inventory(shipments, shipment, subject=SHIPPER)[0] == 409
    assignment["components"] = [component]
    status, _, second = inventory(shipments, shipment, subject=SHIPPER)
    assert status == 201, (status, second)
    assert inventory(shipments, shipment, subject=SHIPPER)[0] == 200
    assignment["components"] = []
    assert inventory(shipments, shipment, subject=SHIPPER)[0] == 409
    installed = "/v1/assistant/tools/instance_components"
    assert inventory(installed, {"instance_id": unit["instance_id"]}, subject=SHIPPER)[2]["rows"] == []
    filters = {"contains_article_id": component["article_id"], "contains_version_id": component["version_id"]}
    status, _, matching = inventory(instances, filters, subject=SHIPPER)
    assert status == 200 and [row["serial_number"] for row in matching["rows"]] == [second_serial], matching
    record = {"instance_id": matching["rows"][0]["instance_id"]}
    assert inventory(instances, {**filters, "current": True}, subject=SHIPPER)[2]["rows"] == matching["rows"]
    rows = inventory(installed, {"serial_number": second_serial}, subject=SHIPPER)[2]["rows"]
    assert [{**row, **component} for row in rows] == rows and len(rows) == 1 and rows[0]["product"] == MACHINE, rows
    status, _, table = inventory(instances, {"customer_id": customer["id"]}, subject=SHIPPER)
    assert status == 200, table
    delivered = {row["serial_number"]: row["version_id"] for row in table["rows"]}
    assert delivered[first_serial] == ordered_version["version_id"] and delivered[second_serial] == actual["id"]
    booked_out(MACHINE, machines, 1)

    # 7. Final states: order shipped, purchase orders received, nothing left to ship or buy.
    shipped = eventually(lambda: sales_order(order["id"], "shipped", 2), "complete shipment in Sales")
    assert all(line["open"] == each(0) for line in shipped["fulfillment"]["lines"]), shipped
    assert shipped["fulfillment"]["services"] == [
        {"line_id": service_line, "ordered": hours("2.5"), "status": "open"}], shipped

    # Commissioning on site is done: the seller marks the service line done, once.
    done_path = f"{ORDERS}/{order['id']}/service-lines/{service_line}/done"
    assert sales(done_path, {}, subject=SHIPPER)[0] == 403
    assert sales(f"{ORDERS}/{order['id']}/service-lines/{machine_line}/done", {})[0] == 422
    status, _, done = sales(done_path, {})
    assert status == 200, (status, done)
    service_state = done["fulfillment"]["services"][0]
    assert service_state["status"] == "done" and service_state["done_by"], done
    assert sales(done_path, {})[2]["fulfillment"]["services"] == [service_state]
    assert done["revision"] == shipped["revision"], done
    status, _, pdf = delivery_note(order["id"], second_id)
    assert status == 200 and printed("Mit dieser Lieferung ist Ihr Auftrag vollständig geliefert.") in pdf
    assert f"(S/N: {second_serial})".encode() in pdf
    for draft in (machine_po, spare_po):
        done = eventually(lambda: purchase_order(draft["purchase_order_id"], "received"), "purchase order received")
        assert not done["overdue"], done
    body, lines = shippable(order["id"])
    assert [row["shipment_id"] for row in body["shipments"]] == [first_id, second_id]
    assert all(line["shipped"] == line["ordered"] and line["outstanding"] == each(0) for line in lines.values())
    assert ship(order["id"], [(machine_line, 1)])[0] == 422
    # The customer's own order number and the building site come late; they still get on the invoice.
    details = f"{ORDERS}/{order['id']}/details"
    amend = command(expected_revision=shipped["revision"], customer_reference="4500012345", delivery_address={
        "name": "Halle 3", "street": "Hafen 7", "postal_code": "20457", "city": "Hamburg", "country": "DE"})
    assert sales(details, amend, subject=SHIPPER)[0] == 403
    status, _, amended = sales(details, amend)
    assert status == 200 and amended["revision"] == shipped["revision"] + 1, (status, amended)
    assert amended["customer"]["delivery_name"] == "Halle 3" and amended["fulfillment"]["status"] == "shipped", amended
    assert sales(details, amend)[2] == amended
    assert sales(details, command(expected_revision=shipped["revision"], customer_reference="x"))[0] == 409
    for expected in ("4500012345", "Lieferanschrift: Halle 3, Hafen 7, 20457 Hamburg, DE"):
        assert printed(expected) in document(f"{ORDERS}/{order['id']}"), expected
    shipped = amended
    # Invoices continue the numbers of the system before, until the first one is issued.
    numbers = "/v1/sales/invoice-numbers"
    status, _, start = sales(numbers)
    assert status == 200, (status, start)
    if start["changeable"]:
        assert sales(numbers, {"next": 0}, method="PUT")[0] == 422
        status, _, start = sales(numbers, {"next": 4711}, method="PUT")
        assert status == 200 and start["next_number"] == "INV-00004711", start
    # 8. Bill both delivery notes. The commissioning hours are not on a delivery note.
    issue = command(expected_revision=shipped["revision"], shipment_ids=[first_id, second_id],
                    vat_rates=[{"line_id": line, "percent": "19"} for line in (machine_line, spare_line, screw_line)])
    status, _, invoice = sales(f"{ORDERS}/{order['id']}/invoices", issue)
    assert status == 201 and not invoice["final_invoice"], (status, invoice)
    assert invoice["invoice_number"] == start["next_number"], (invoice, start)
    assert invoice["customer_reference"] == "4500012345", invoice
    # The invoice carries the date of the company, which is at home in Germany.
    assert invoice["issued_at"][-6:] in ("+01:00", "+02:00"), invoice
    assert sales(numbers, {"next": 9000}, method="PUT")[0] == 409
    cheaper = {"id": machine_line, "unit_price": {"amount": "1", "currency": "EUR", "per": {"value": "1", "unit": "EA"}}}
    assert sales(details, command(expected_revision=shipped["revision"], prices=[cheaper]))[0] == 422
    goods = sum(Decimal(net) for net in nets[:3])
    assert invoice["net"] == eur(cents(goods)) and invoice["total"] == eur(cents(goods * Decimal("1.19")))
    status, _, receivable = sales("/v1/sales/invoices/open-items")
    assert status == 200 and [(i["status"], i["open_amount"]) for i in receivable["items"]
                              if i["invoice_id"] == invoice["id"]] == [("open", invoice["total"])], receivable
    # The service done is still open: naming nothing bills it, and completes the order.
    status, _, rest = sales(f"{ORDERS}/{order['id']}/invoices", command(expected_revision=shipped["revision"]))
    assert status == 201 and rest["final_invoice"] and rest["delivery_notes"] == [], (status, rest)
    [billed] = rest["lines"]
    assert (billed["line_id"], billed["quantity"], billed["net"]) == (service_line, hours("2.5"), eur(nets[3])), rest
    assert billed["performed_at"] == service_state["done_at"], rest
    assert sales(f"{ORDERS}/{order['id']}/invoices", command(expected_revision=shipped["revision"]))[0] == 422
    payments = f"/v1/sales/invoices/{invoice['id']}/payments"
    payment = command(amount=invoice["total"], payment_date=datetime.now(timezone.utc).date().isoformat(),
                      reference="Synthetic transfer 01")
    assert sales(payments, payment, subject=SHIPPER)[0] == 403
    status, _, receipt = sales(payments, payment)
    assert status == 200 and receipt["remaining"] == eur("0.00"), (status, receipt)
    assert sales(payments, payment)[2] == receipt
    status, _, ledger = sales(payments)
    assert status == 200 and ledger["item"]["status"] == "paid" and ledger["payments"] == [receipt]
    assert ledger["item"]["order_id"] == order["id"], ledger
    # Recorded on the wrong invoice: taken back it stays visible, and the invoice is open again.
    reversal = f"{payments}/{payment['command_id']}/reversal"
    undo = command(reason="Synthetic mix-up")
    assert sales(reversal, command(reason=""))[0] == 422 and sales(reversal, undo, subject=SHIPPER)[0] == 403
    # Right after recording, the payment is still being announced; that takes a moment.
    ledger = eventually(lambda: next((body for status, _, body in [sales(reversal, undo)] if status == 200), None),
                        "payment taken back")
    assert ledger["item"]["status"] == "open" and ledger["payments"] == [], ledger
    assert ledger["item"]["remaining"] == invoice["total"], ledger
    assert [own["reason"] for own in ledger["reversed"]] == [undo["reason"]], ledger
    assert sales(reversal, undo)[2] == ledger and sales(reversal, command(reason="again"))[0] == 404
    status, _, receipt = sales(payments, {**payment, "command_id": str(uuid4())})
    assert status == 200 and receipt["remaining"] == eur("0.00"), (status, receipt)
    status, _, read = sales(f"{ORDERS}/{order['id']}")
    assert status == 200 and read["billed_shipment_ids"] == [first_id, second_id], read
    assert read["billed_service_ids"] == [service_line], read
    assert [(i["invoice_id"], i["status"]) for i in read["invoices"]] == [
        (invoice["id"], "paid"), (rest["id"], "open")], read
    # The assistant reads what one customer owes; an unknown name is no settled account.
    owed = "/v1/assistant/tools/open_invoices"
    status, _, table = sales(owed, {"customer": customer["code"].lower()})
    assert status == 200 and rest["id"] in [row["invoice_id"] for row in table["rows"]], table
    assert {row["customer"] for row in table["rows"]} == {customer["name"]} and table["sums"], table
    status, _, table = sales(owed, {"customer": "nobody of this name"})
    assert status == 200 and table["rows"] == [] and "sums" not in table, table
    # The bank statement names the second invoice; its payment is confirmed once.
    entry = bank_statement(rest["invoice_number"], rest["total"]["amount"])
    [named] = entry["invoices"]
    assert entry["state"] == "clear" and named["remaining"] == entry["payment"]["amount"], entry
    # A text without a number gets a proposal instead: the only invoice with this amount open.
    guessed = bank_statement("ohne Nummer", rest["total"]["amount"])
    assert guessed["state"] == "unnamed" and guessed["invoices"] == [], guessed
    assert guessed["proposal"]["invoice"]["invoice_id"] == named["invoice_id"], guessed
    status, _, receipt = sales(f"/v1/sales/invoices/{named['invoice_id']}/payments", entry["payment"])
    assert status == 200 and receipt["remaining"] == eur("0.00"), (status, receipt)
    entry = bank_statement(rest["invoice_number"], rest["total"]["amount"])
    assert entry["state"] == "recorded" and entry["invoices"][0]["status"] == "paid", entry
    # Another entry with this amount is probably the same payment, typed in by hand.
    entry = bank_statement(f"{rest['invoice_number']} noch einmal", rest["total"]["amount"])
    assert entry["state"] == "probably_recorded" and entry["payment"] != receipt["payment"], entry
    status, _, counted = sales("/v1/sales/invoices?paid=true&count_only=true")
    assert status == 200 and counted["items"] == [] and counted["count"] >= 1, counted
    assert sales("/v1/sales/invoices?paid=true&unpaid=true")[0] == 400
    # The customer file reads one customer's invoices and quotations.
    status, _, own = sales(f"/v1/sales/invoices?customer_id={customer['id']}")
    assert status == 200 and invoice["id"] in [i["invoice_id"] for i in own["items"]], own
    assert all(i["net"]["currency"] == "EUR" for i in own["items"]), own
    status, _, other = sales(f"/v1/sales/invoices?customer_id={franc['id']}")
    assert status == 200 and other["items"] == [], other
    status, _, offers = sales(f"/v1/sales/quotations?customer_id={customer['id']}")
    assert status == 200 and quote_id in [q["id"] for q in offers["items"]], offers
    project_offer(customer)
    credited = credit_notes(customer)
    discounted = cash_discounts(customer)
    advance = progress_invoices(customer)
    direct_invoices(customer)
    hours_and_internal_order(customer)
    # 9. Export the period for the tax advisor: a logged run, its booking batch and the documents.
    today = datetime.now(ZoneInfo("Europe/Berlin")).date().isoformat()
    period = {"from": today, "to": today}
    export = command(**period, overlap="repeat", settings={
        "partner_account": "10000", "accounts": {"19": "8400", "discount_19": "8736", "progress_19": "1718"}})
    status, _, run = sales("/v1/sales/invoice-exports", export)
    assert status == 201 and invoice["invoice_number"] in [d["document_number"] for d in run["documents"]], run
    assert set(credited) <= {d["document_number"] for d in run["documents"]}, run
    assert sales("/v1/sales/invoice-exports", command(**period))[0] == 409
    with zipfile.ZipFile(io.BytesIO(download(f"/v1/sales/invoice-exports/{run['id']}/archive"))) as archive:
        names = archive.namelist()
        batch = archive.read(names[0]).decode("cp1252")
    assert {f"documents/{number}.pdf" for number in [invoice["invoice_number"], *credited]} <= set(names), names
    assert batch.startswith('"EXTF";700;21;"Buchungsstapel";13;'), batch[:80]
    assert ';"S";"EUR";;;"";10000;8400;"3";' in batch and f'"{invoice["invoice_number"]}"' in batch, batch
    # The granted cash discount goes against its own account, with the VAT share of its rate.
    assert [row for row in batch.splitlines() if row.startswith('23,80;"H";') and ";10000;8736;" in row
            and discounted in row], batch
    # What was billed in advance has its own account until the final invoice takes it back.
    assert [row for row in batch.splitlines() if row.startswith('357,00;"S";') and ";10000;1718;" in row
            and advance in row], batch
    assert [row for row in batch.splitlines() if row.startswith('238,00;"H";') and ";10000;1718;" in row], batch
    spare_version = next(line["article_version"] for line in spare_po["lines"] if line["sku"] == SPARE)
    service_history(record, component, {"article_id": spare_version["article_id"],
                                        "version_id": spare_version["version_id"], "quantity": each(1)})
    print(f"Machine builder scenario passed: {issued['quotation_number']} → {order_number}"
          f" → {len(created['purchase_orders'])} purchase orders → 3 receipts → 2 delivery notes"
          f" → {invoice['invoice_number']} paid")


if __name__ == "__main__":
    main()
