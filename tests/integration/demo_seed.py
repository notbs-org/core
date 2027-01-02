"""The demo installation: the German and the English machine-builder company, each with its months of
history, loaded through the public APIs of Master Data, Sales, Inventory and Procurement into two empty
companies, then loaded again; and the small IT service provider, which sells only services."""
import json
import os
import subprocess
import sys
import time
from urllib.parse import quote, urlencode
from uuid import uuid4

from identity_fixture import (DEMO_SEED_SUBJECT, DEMO_TENANT, EXTERNAL_ORGANIZATION, ORGANIZATION,
                              OTHER_ORGANIZATION, token)
from machine_builder import SEED
from order_purchasing import INVENTORY, PROCUREMENT
from sales_drafts import MANUFACTURING, ORIGIN as SALES
from smoke import base as MASTER_DATA, request, wait_until_ready

sys.path.insert(0, str(SEED.parent))
import seed_master_data  # noqa: E402

# The German company is the installation's own; the English one is the second.
COMPANIES = dict(zip(seed_master_data.DEMO_COMPANIES, (ORGANIZATION, OTHER_ORGANIZATION)))
SERVICES = "it-services"
ORGANIZATIONS = {**COMPANIES, SERVICES: EXTERNAL_ORGANIZATION}


def run_seed(profile):
    bearer = token(subject=DEMO_SEED_SUBJECT, exp=int(time.time()) + 3600)
    result = subprocess.run(
        [sys.executable, str(SEED), "--base-url", MASTER_DATA, "--inventory-url", INVENTORY,
         "--sales-url", SALES, "--procurement-url", PROCUREMENT, "--manufacturing-url", MANUFACTURING,
         "--tenant", DEMO_TENANT,
         "--organization", ORGANIZATIONS[profile], "--profile", profile, "--into-empty-company", "--json"],
        env={**os.environ, "NABS_SEED_TOKEN": bearer}, capture_output=True, text=True, timeout=1800,
        check=False)
    assert result.returncode == 0, result.stderr[-3000:]
    return json.loads(result.stdout)


def reader(profile):
    def read(origin, path):
        status, _, body = request(path, bearer=token(subject=DEMO_SEED_SUBJECT),
                                  scope=(DEMO_TENANT, ORGANIZATIONS[profile]), origin=origin)
        assert status == 200, (path, status, body)
        return body
    return read


def check(profile, summary):
    read = reader(profile)
    history = summary["history"]
    errors = {key: value for key, value in history.items() if key.endswith("_error")}
    assert not errors, errors
    # Compose runs Master Data without image storage: the seed goes on without pictures.
    assert summary.get("images") == 0 and "images_error" not in summary, summary
    for key, least in (("sales_orders", 12), ("quotations", 18), ("purchase_orders", 20), ("goods_receipts", 12),
                       ("shipments", 6), ("delivered_units", 3), ("invoices", 4), ("payments", 2),
                       ("cash_discounts", 1), ("progress_invoices", 1), ("credit_notes", 1),
                       ("direct_invoices", 1), ("recurring_invoices", 2),
                       ("service_entries", 4), ("service_cases", 5), ("slow_movers", 3), ("bins", 6), ("versions_released", 2), ("orders_blocked", 1),
                       ("price_history_articles", 6), ("supplier_invoices", 6), ("export_runs", 2),
                       ("stock_corrections", 1), ("classes", 10), ("classified_articles", 65),
                       ("articles_by_unit", 5), ("lifecycle_changes", 2), ("bom_revisions", 22),
                       ("bom_references", 2), ("bom_imports", 1),
                       ("versions_spare_parts_only", 1), ("quotations_to_convert", 1), ("calculations", 11), ("quotation_versions_open", 1),
                       ("articles_in_cartons", 1), ("articles_with_further_suppliers", 1), ("flat_rate_services", 1), ("sales_texts", 2),
                       ("quotations_with_free_lines", 2), ("orders_without_quotation", 1), ("look_alikes", 2),
                       ("kanban_points", 4), ("machines_only_drafted", 1), ("product_files_in_assembly", 3),
                       ("goods_receipts_partial", 2), ("goods_not_accepted", 1), ("measured_parts_in_stock", 2),
                       ("machine_groups", 4)):
        assert history.get(key, 0) >= least, (profile, key, history)
    attention = read(PROCUREMENT, "/v1/procurement/order-purchase-orders/attention-today")
    assert attention["overdue"] >= 2 and attention["unconfirmed"] >= 2, attention
    checked = read(PROCUREMENT, "/v1/procurement/supplier-invoices?limit=20")["items"]
    assert sorted(item["status"] for item in checked) == [
        "approved", "approved", "disputed", "exception", "matched", "paid"], checked
    assert [item["overdue"] for item in checked if item["status"] == "approved"].count(True) == 1, checked
    numbers = [item["invoice"]["number"] for item in checked]
    unique = next(item for item in checked if numbers.count(item["invoice"]["number"]) == 1)
    by_number = read(PROCUREMENT, f"/v1/procurement/supplier-invoices/by-number/{quote(unique['invoice']['number'], safe='')}")
    assert by_number["id"] == unique["id"], by_number
    paid = next(item for item in checked if item["status"] == "paid")
    status, _, told = request("/v1/assistant/tools/supplier_invoice_by_number",
                              json.dumps({"number": paid["invoice"]["number"]}).encode(),
                              bearer=token(subject=DEMO_SEED_SUBJECT), scope=(DEMO_TENANT, COMPANIES[profile]), origin=PROCUREMENT)
    row = next(row for row in told["rows"] if row["invoice_id"] == paid["id"])
    assert status == 200 and row["status"] == "paid" and row["paid_on"], told
    deviation = next(item for item in checked if item["status"] == "exception")["check"]["deviations"]
    assert [d["code"] for d in deviation] == ["price"], deviation
    assert len(read(PROCUREMENT, "/v1/procurement/supplier-invoices/open-items")["items"]) == 2, "approved, unpaid"
    assert read(PROCUREMENT, "/v1/procurement/reorder-proposal")["purchase_orders"], "reorder proposal empty"
    orders = history["orders"]
    invoices = read(SALES, "/v1/sales/invoices?limit=50")["items"]
    assert sorted(item["status"] for item in invoices) == ["open"] * 5 + ["paid", "partly_paid"], invoices
    receivable = read(SALES, "/v1/sales/invoices/open-items")
    assert sorted(item["status"] for item in receivable["items"]) == ["open"] * 5 + ["partly_paid"], receivable
    assert len({item["due_date"] for item in receivable["items"]}) == 6, "open items due on different days"
    # A machine billed in part before its delivery, a credited invoice, and a cash discount to come.
    progress = next(item for item in invoices if item["order_id"] == orders["waiting"])
    assert progress["progress"] is True, progress
    credited = next(item for item in invoices if item["order_id"] == orders["billed-in-part"])
    assert float(credited["credited"]["amount"]) > 0, credited
    # A yearly maintenance contract waits for its invoice; the monthly licence has its one.
    recurring = {item["interval"]: item for item in read(SALES, "/v1/sales/recurring-invoices")["items"]}
    assert (recurring["year"]["state"], recurring["month"]["billed_periods"]) == ("due", 1), recurring
    assert read(SALES, "/v1/sales/recurring-invoices?due=true")["total"] == 1, recurring
    # It covers a machine of its customer, which wants maintenance twice a year.
    machine = read(INVENTORY, f"/v1/inventory/instances/{recurring['year']['for_instance_ids'][0]}")
    assert machine["customer_id"] == recurring["year"]["customer"]["id"], (machine, recurring)
    assert machine["maintenance"]["every_months"] == 6, machine
    terms = read(SALES, f"/v1/sales/orders/{orders['shipped']}")["customer"]["profile"]
    assert terms["cash_discount"] == {"percent": "2", "days": 10}, terms
    # A calculation in every status, two of them without a customer yet, not all with one margin.
    # The offer that expires is valid through today, so it reads as issued until midnight.
    calculations = read(SALES, "/v1/sales/calculations")
    assert {item["status"] for item in calculations["items"]} - {"expired"} == {
        "in_work", "offered", "issued", "accepted", "declined"}, calculations
    assert calculations["total"] == 11, calculations
    assert sum("customer" not in item for item in calculations["items"]) == 2, calculations
    # Delivered to another EU country without German VAT, and the invoice says why.
    abroad = next(item for item in invoices if item["order_id"] == orders["invoiced"])
    invoice = read(SALES, f"/v1/sales/invoices/{abroad['invoice_id']}")
    assert invoice["taxes"][0]["tax_case"] == "eu_delivery" and invoice["customer"]["profile"]["vat_id"], invoice
    # Delivered or done and not billed: the shipped orders without an invoice.
    waiting = {item["order"]["id"] for item in read(SALES, "/v1/sales/order-directory/combined?to_bill=true")["items"]}
    assert {orders["shipped"], orders["partly-shipped"], orders["paid"]} == waiting, waiting
    # The running project shows what it has cost so far against its calculation.
    costs = read(SALES, f"/v1/sales/orders/{history['project_order']}/costs")
    assert costs["planned"]["material"]["amount"] == "11000.00", costs
    assert 0 < float(costs["so_far"]["material"]["amount"]) < 11000, costs
    # The hours of the calculations fill the machine groups; the open quotation comes on top.
    load = read(MANUFACTURING, "/v1/manufacturing/workload")
    assert read(MANUFACTURING, "/v1/manufacturing/machine-groups")["holidays"]["calendar"] == "DE-BW"
    milling = load["groups"][0]["weeks"]
    assert len(load["weeks"]) == len(milling) == 12 and max(week.get("percent", 0) for week in milling) > 100, load
    assert any(float(week["quotations"]) > 0 for week in milling), milling
    # Milling works in one shift and turning in two; the others only name their hours.
    assert [len(shift["name"]) > 0 for shift in load["shifts"]] == [True] * 3, load["shifts"]
    assert [len(group.get("shifts", [[]])[0]) for group in load["groups"]] == [1, 2, 0, 0], load["groups"]
    # A week with a public holiday is shorter; the first one has only its remaining days.
    full = [turning for week, turning in zip(load["weeks"][1:], load["groups"][1]["weeks"][1:])
            if not week.get("holidays")]
    assert full and {week["capacity"] for week in full} == {"67.5"}, load["groups"][1]
    parts = [job for job in load["jobs"] if job["steps_from"] == "person"]
    assert sorted(len(job["steps"]) for job in parts) == [2, 2, 3], parts
    assert sum("done" in step for job in parts for step in job["steps"]) == 2, parts
    # The lathe reported its own time for the turning that is done; nobody's working time grew.
    turned = [step for job in parts for step in job["steps"] if "machine" in step]
    assert [step["machine"] for step in turned] == [
        {"setup_minutes": 90, "run_minutes": 1350, "good": 108, "scrap": 2, "running": False}], turned
    assert "done" in turned[0] and [len(group.get("units", [])) for group in load["groups"]] == [1, 1, 0, 0], load
    machine = load["groups"][1]["units"][0]["id"]
    reports = read(MANUFACTURING, f"/v1/manufacturing/machine-reports?machine_id={machine}")["items"]
    assert [report["kind"] for report in reports] == ["run", "run", "run", "setup"], reports
    # The milling machine stands still and says why.
    stands = load["groups"][0]["units"][0]["now"]
    assert stands["kind"] == "standstill" and stands["reason"] and "step" not in stands, stands
    status, _, busy = request(f"/v1/manufacturing/machine-reports/{uuid4()}", json.dumps(
        {key: reports[0][key] for key in ("machine_id", "kind", "from", "to", "step")}).encode(), method="PUT",
        bearer=token(subject=DEMO_SEED_SUBJECT), scope=(DEMO_TENANT, COMPANIES[profile]), origin=MANUFACTURING)
    assert (status, busy["code"], busy["report_id"]) == (409, "machine_busy", reports[0]["id"]), busy
    project = next(job for job in load["jobs"] if job["id"] == history["project_order"])
    # Its five packages are one step for each machine group.
    assert len(project["steps"]) == 2 and project["ready"] < project["delivery_date"], project
    assert [("done" in step, "begun" in step) for step in project["steps"]] == [(True, False), (False, True)], project
    assert any(job["steps_from"] == "calculation" for job in load["jobs"]), load
    own = read(MANUFACTURING, f"/v1/manufacturing/workload/orders/{project['id']}/steps")
    assert [step["id"] for step in own["steps"]] == [step["id"] for step in project["steps"]], own
    assert not any(word in json.dumps(load) for word in ("price", "rate", "margin", "cost")), load
    status, _, told = request("/v1/assistant/tools/machine_workload", b'{"weeks": 8}', bearer=token(subject=DEMO_SEED_SUBJECT),
                              scope=(DEMO_TENANT, COMPANIES[profile]), origin=MANUFACTURING)
    assert status == 200 and len(told["rows"]) == 32, told
    status, _, told = request("/v1/assistant/tools/order_work_steps", json.dumps({"order": project["number"]}).encode(),
                              bearer=token(subject=DEMO_SEED_SUBJECT), scope=(DEMO_TENANT, COMPANIES[profile]), origin=MANUFACTURING)
    assert status == 200 and told["rows"][0]["order_id"] == project["id"], told
    for path in ("/v1/articles:duplicates", "/v1/partners:duplicates"):
        assert read(MASTER_DATA, path)["items"], path
    gaps = read(MASTER_DATA, "/v1/articles:gaps")["items"]
    assert [gap["missing"] for gap in gaps] == ["class", "sales_price", "supplier"], gaps
    assert all(len(gap["articles"]) == min(gap["count"], 50) for gap in gaps), gaps
    packed = [line["packed"]["quantity"] for order in read(PROCUREMENT, "/v1/procurement/reorder-proposal")["purchase_orders"]
              for line in order["lines"] if line.get("packed")]
    assert {"value": "2", "unit": "CASE"} in packed, packed
    # Purchases, deliveries and service work spread over the past months.
    cases = read(INVENTORY, "/v1/inventory/service-cases")["items"]
    assert sorted(case["state"] for case in cases) == ["done", "done", "in_work", "open", "open"], cases
    machines = read(INVENTORY, "/v1/inventory/instances")["items"]
    assert sorted(machine["open_cases"] for machine in machines) == [0, 1, 2], machines
    assert {machine["state"] for machine in machines} == {"commissioning", "in_warranty", "warranty_over"}, machines
    assert len({machine["shipped_at"][:10] for machine in machines}) == 2, machines
    idle = read(INVENTORY, "/v1/inventory/stock/ages?sort=slowest&limit=3")["rows"]
    assert all(row["days_without_issue"] > 365 for row in idle), idle
    requests = read(INVENTORY, "/v1/inventory/kanban/requests")["rows"]
    assert sorted(row["status"] for row in requests) == ["completed", "outstanding", "outstanding"], requests
    # The order board suggests a next step of each kind the data allows without back-dating.
    board = read(SALES, "/v1/sales/board/sales-order")
    steps = {(card.get("next_step") or {}).get("key", "").rsplit(".", 1)[-1] for card in board["items"]}
    # Orders from quotations are confirmed at once, so no card waits for confirmation.
    expected = {"order-part", "issue-purchase-order", "expedite-purchase-order", "chase-purchase-order",
                "await-goods", "ship", "invoice", "await-payment"}
    assert expected <= steps, (profile, sorted(expected - steps), board.get("incomplete"))
    states = {key: (read(SALES, f"/v1/sales/orders/{order}").get("fulfillment") or {}).get("status")
              for key, order in orders.items()}
    assert states["partly-shipped"] == "partly_shipped" and states["shipped"] == "shipped", states
    # Three machine families with a reference each; the palletizer's draft came through the BOM import.
    references = {item["sku"] for item in read(MANUFACTURING, "/v1/manufacturing/references")["items"]}
    assert {"MCH-1901", "MCH-1902"} <= references and len(references) >= 3, references
    cabinet = read(MANUFACTURING, "/v1/manufacturing/boms/BG-4003/v1.0")["lines"]
    assert cabinet[-1]["quantity"] == {"value": "12.5", "unit": "M"}, cabinet
    origin = read(MANUFACTURING, "/v1/manufacturing/boms/MCH-1902/draft")["origin"]
    assert (origin["kind"], origin["cad_revision"], origin["drawing_number"]) == ("import", "C.1", "ZN-1902-000"), origin
    used = read(MANUFACTURING, "/v1/manufacturing/where-used/BG-4003?mode=direct")["items"]
    assert len(used) >= 3, used
    # Tags: the vocabulary and a few tagged records of each kind, found by tag in any case.
    german = profile.endswith("-de")
    key, series, urgent = ("Stammkunde", "Serienmaschine", "Eilig") if german else (
        "Key account", "Series machine", "Urgent")
    assert {key, series, urgent} <= {tag["name"] for tag in read(MASTER_DATA, "/v1/tags")["items"]}
    for origin, path, field, least in (
            (MASTER_DATA, f"/v1/partners?{urlencode({'tag': key.upper()})}", None, 4),
            (MANUFACTURING, f"/v1/manufacturing/boms?{urlencode({'tag': series, 'status': 'all'})}", None, 1),
            (SALES, f"/v1/sales/order-directory/combined?{urlencode({'tag': urgent})}", "order", 1)):
        items = read(origin, path)["items"]
        tags = [(item[field] if field else item)["tags"] for item in items]
        assert len(items) >= least and all(any(t.lower() in (key.lower(), series.lower(), urgent.lower())
                                                for t in found) for found in tags), (path, items)
    return read(MASTER_DATA, "/v1/company-profile")["legal_name"]


def service_provider():
    """Hours and flat rates only: nothing to ship or to reorder, and every invoice comes from work done."""
    summary = run_seed(SERVICES)
    history, read = summary["it_services"], reader(SERVICES)
    assert summary["service"] == summary["articles"] == 7 and "stock_booked" not in summary, summary
    errors = {key: value for key, value in history.items() if key.endswith("_error")}
    assert not errors, errors
    orders = {row["order"]["customer"]["code"]: row["order"]["id"]
              for row in read(SALES, "/v1/sales/order-directory/combined?limit=50")["items"]}
    website = read(SALES, f"/v1/sales/orders/{orders['K-10001']}/costs")
    assert (website["net"]["amount"], website["planned"]["hours"]["value"]) == ("1500.00", "16"), website
    own = read(SALES, f"/v1/sales/orders/{orders['INTERN']}")
    assert own["internal"] and own["status"] == "confirmed", own
    waiting = [row["order"]["id"] for row in read(SALES, "/v1/sales/order-directory/combined?to_bill=true")["items"]]
    assert waiting == [orders["K-10003"]], waiting
    invoices = read(SALES, "/v1/sales/invoices?limit=50")["items"]
    assert sorted(item["status"] for item in invoices) == ["open", "open", "paid"], invoices
    states = sorted(item["state"] for item in read(SALES, "/v1/sales/recurring-invoices")["items"])
    assert states == ["active", "due"], states
    assert read(PROCUREMENT, "/v1/procurement/supplier-invoices/attention-today")["overdue"] == 1
    assert not read(PROCUREMENT, "/v1/procurement/reorder-proposal")["articles"]
    assert read(MANUFACTURING, "/v1/manufacturing/settings")["assembly"] is False
    assert run_seed(SERVICES)["state"] == "already_loaded"
    print(f"{SERVICES} loaded in {summary['seconds']} s; a second run changed nothing")


def main():
    for origin in (MASTER_DATA, SALES, PROCUREMENT, INVENTORY):
        wait_until_ready(origin)
    names = {}
    for profile in COMPANIES:
        summary = run_seed(profile)
        names[profile] = check(profile, summary)
        again = run_seed(profile)
        assert again["state"] == "already_loaded" and "history" not in again, again
        print(f"{names[profile]} ({profile}) loaded in {summary['seconds']} s "
              f"(history {summary['history']['seconds']} s): {summary['history']['sales_orders']} orders, "
              f"{summary['history']['purchase_orders']} purchase orders; a second run changed nothing")
    assert len(set(names.values())) == 2, names
    service_provider()
    # German names in the German company, so a German search finds them.
    status, _, found = request("/v1/articles:search", json.dumps({"query": "Servoantrieb", "limit": 5}).encode(),
                               bearer=token(subject=DEMO_SEED_SUBJECT), scope=(DEMO_TENANT, ORGANIZATION))
    assert status == 200 and found["matches"], found


if __name__ == "__main__":
    main()
