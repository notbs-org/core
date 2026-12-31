"""Ask the assistant about the process and have it prepare commands, through the real
Registry binary.

Synthetic Sales, Procurement, Inventory and Master Data owners answer with contract-shaped
facts and check that every request carries the caller's own bearer and verified scope; the
Procurement fixture refuses one reader like a real owner would, and the Inventory fixture
refuses that reader's commands like an owner whose grant was withdrawn. Exact questions must
be answered without a model, free phrasing through a loopback model fixture, and every answer
must name its sources. A prepared command writes nothing until the person confirms it, the
confirmation is sent once with the person's own token, and the owner's refusal is passed on."""
import base64
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import sys
import uuid
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Thread
from urllib.parse import parse_qs, urlsplit
from zoneinfo import ZoneInfo

import identity_fixture as identity
from fixture_mongo import fixture_replica_databases
from model_protocol import said, tool_call, tool_names, tool_results
from observer_registry import call, registry, setup

sys.path.insert(0, str(Path(__file__).parents[2] / "tools" / "seed"))
import demo_functions  # noqa: E402
import demo_history  # noqa: E402
from seed_master_data import Client  # noqa: E402


GOAL = "/v1/workspace/goals"
ORDER_ID = "6d0f3c1e-2b8a-4f57-9c11-3a5e7d9b0c42"
LINE_ID = "6d0f3c1e-2b8a-4f57-9c11-3a5e7d9b0c43"
PURCHASE_ORDER_ID = "8a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d"
SUPPLIER_ID = "8a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4e"
ARTICLE_ID = "9b2c3d4e-5f60-4b7c-8d9e-0f1a2b3c4d5e"
WAREHOUSE_ID = "9b2c3d4e-5f60-4b7c-8d9e-0f1a2b3c4d5f"
PROCESS = ["sales.order.read", "procurement.purchase-order.read", "inventory.reservation.read",
           "master-data.article.read"]
ACTIONS = ["inventory.shipment.write", "procurement.purchase-order.draft.write",
           "master-data.partner.read"]
SHIPMENTS = f"/v1/inventory/sales-orders/{ORDER_ID}/shipments"
PURCHASE_DRAFTS = f"/v1/procurement/sales-orders/{ORDER_ID}/purchase-orders"
SUPPLIER = {"id": SUPPLIER_ID, "code": "L-20001", "name": "Synthetic Works", "roles": ["supplier"]}
FREE_QUESTION = "Where do we stand with order 42?"
MODEL_ANSWER = "NM-1000 still waits for 2 EA; 1 EA is on purchase order PO-00000007."


BUILT = {"id": "5d6e7f80-1a2b-4c3d-8e4f-5a6b7c8d9e0f", "sku": "BG-4002", "name": "Drive unit"}
CASE = {"id": str(uuid.uuid4()), "number": "SF-00000007", "problem": "Belt stops", "state": "open"}


def each(value):
    return {"value": str(value), "unit": "EA"}


def owner_facts(path, query):
    if path == "/v1/sales/order-directory/combined":
        if query != {"order_number": ["SO-00000042"]}:
            return 200, {"items": [], "next_after": None}
        return 200, {"items": [{"kind": "legacy", "order_number": "SO-00000042", "order": {
            "id": ORDER_ID, "status": "confirmed", "revision": 2,
            "tenant_id": identity.TENANT, "organization_id": identity.ORGANIZATION,
            "lines": [{"id": LINE_ID, "sku": "NM-1000", "product_revision": "A", "quantity": each(3)}],
            "fulfillment": {"status": "not_shipped", "shipments": [], "lines": [
                {"line_id": LINE_ID, "ordered": each(3), "shipped": each(0), "open": each(3)}]},
        }}], "next_after": None}
    if path == "/v1/inventory/service-cases":
        return 200, {"items": [CASE] if query == {"number": [CASE["number"]]} else []}
    if path == f"/v1/inventory/service-cases/{CASE['id']}":
        return 200, CASE
    if path == f"/v1/sales/orders/{ORDER_ID}":
        return 200, {"id": ORDER_ID, "order_number": "SO-00000042", "customer": {"name": "Synthetic Bakery"}}
    if path == f"/v1/sales/stage/sales-order/{ORDER_ID}":
        return 200, {"item": {
            "record": {"kind": "sales-order", "id": ORDER_ID, "number": "SO-00000042"},
            "stage": "procurement", "severity": "blocked", "next_step": None,
            "reasons": [{"severity": "blocked", "key": "sales-order.reason.missing-parts",
                         "params": {"parts": "1"}, "text": "1 article is neither in stock nor ordered"}]}}
    if path == f"/v1/procurement/sales-orders/{ORDER_ID}/availability":
        return 200, {"sales_order_id": ORDER_ID, "order_state": "active", "sales_revision": 2,
                     "blocked": False, "parts": [{
                         "sku": "NM-1000", "product_revision": "A", "line_ids": [LINE_ID],
                         "needed": each(3), "in_stock": each(1), "available": each(0),
                         "reserved": each(1), "drafted": each(0), "ordered": each(1),
                         "missing": each(1)}]}
    if path == "/v1/procurement/order-purchase-orders":
        assert query["limit"] == ["50"], query
        assert (query.get("overdue") == ["true"] or query.get("sales_order_id") == [ORDER_ID]
                or query.get("supplier_id") == [SUPPLIER_ID]), query
        return 200, {"items": [{
            "purchase_order_id": PURCHASE_ORDER_ID, "purchase_order_number": "PO-00000007",
            "sales_order_id": ORDER_ID, "revision": 3, "state": "partly_received",
            "supplier": {"id": SUPPLIER_ID, "code": "SUP-WORKS", "name": "Synthetic Works"},
            "currency": "EUR", "total": {"amount": "4800.00", "currency": "EUR"},
            "expected_date": "2026-11-20", "due_date": "2026-11-25", "due_date_source": "confirmed",
            "overdue": True,
            "lines": [{"line_id": "8a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4f", "sku": "NM-1000",
                       "product_revision": "A", "name": "Linear module", "quantity": each(2),
                       "received": each(1), "due_date": "2026-11-25"}],
            "created_at": "2026-11-01T08:00:00Z", "issued_at": "2026-11-01T09:00:00Z",
            "confirmation": {"delivery_date": "2026-11-25", "supplier_reference": None, "lines": [],
                             "confirmed_at": "2026-11-02T09:00:00Z"},
            "cancellation": None}], "next_cursor": None}
    if path == "/v1/procurement/supplier-invoices":
        assert query == {"supplier_id": [SUPPLIER_ID], "limit": ["50"]}, query
        return 200, {"items": [], "next_cursor": None}
    if path == f"/v1/partners/{SUPPLIER_ID}":
        return 200, SUPPLIER
    if path == "/v1/partners":
        assert query == {"query": ["L-20001"], "limit": ["10"]}, query
        return 200, {"items": [SUPPLIER], "next_after": None}
    if path == "/v1/inventory/article-stock/revisions":
        assert query == {"sku": ["NM-1000"]}, query
        return 200, {"sku": "NM-1000", "revisions": [{"sku": "NM-1000", "product_revision": "A",
                     "warehouses": [{
                         "warehouse_id": WAREHOUSE_ID, "in_stock": each(1), "available": each(0),
                         "reserved": each(1), "outstanding": each(2), "on_order": each(1),
                         "orders": [{"sales_order_id": ORDER_ID, "line_id": LINE_ID, "delivery_date": None,
                                     "needed": each(3), "reserved": each(1), "outstanding": each(2)}],
                         "purchase_orders": []}]}]}
    if path == SHIPMENTS:
        return 200, {"sales_order_id": ORDER_ID, "lines": [{
            "line_id": LINE_ID, "sku": "NM-1000", "product_revision": "A", "ordered": each(3),
            "shipped": each(0), "ready": each(1), "outstanding": each(2)}], "shipments": []}
    if path == f"/v1/procurement/sales-orders/{ORDER_ID}/purchase-proposal":
        return 200, {"sales_order_id": ORDER_ID, "sales_revision": 2, "purchase_orders": [{
            "supplier": {"id": SUPPLIER_ID, "code": "SUP-WORKS", "name": "Synthetic Works"},
            "currency": "EUR", "expected_date": "2026-12-29",
            "total": {"amount": "2400.00", "currency": "EUR"},
            "lines": [{"sku": "NM-1000", "product_revision": "A", "name": "Linear module",
                       "quantity": each(1), "unit_price": {"amount": "2400.00", "currency": "EUR",
                                                           "per": each(1)},
                       "net": {"amount": "2400.00", "currency": "EUR"}, "lead_time_days": 14}]}],
            "unresolved": []}
    if path == f"/v1/articles/{BUILT['id']}" or path == "/v1/articles:find-by-sku" and query["sku"] == [BUILT["sku"]]:
        return 200, BUILT
    if path == f"/v1/manufacturing/workload/orders/{ORDER_ID}/steps":
        return 200, {"order_id": ORDER_ID, "revision": 0, "steps": [STEP]}
    if path == "/v1/manufacturing/workload":
        # Milled, but nobody said that the parts were sawn first.
        sawing = {"id": SAWING, "title": "Sawing", "hours": "1"}
        return 200, {"truncated": False, "jobs": [
            {"kind": "order", "id": ORDER_ID, "number": "SO-00000042", "customer": "Synthetic Bakery",
             "steps": [sawing, {**STEP, "done": {"day": "2026-12-29"}}]}]}
    if path == "/v1/manufacturing/assemblable-articles":
        return 200, {"items": [{"sku": sku, "assemblable": sku == BUILT["sku"], "revisions": []}
                               for sku in query["skus"]]}
    if path == "/v1/articles:find-by-sku":
        return 200, {"article_id": ARTICLE_ID, "sku": "NM-1000", "name": "Linear module", "revision": 1}
    return 404, {}


def subject_of(authorization):
    payload = authorization.removeprefix("Bearer ").split(".")[1]
    return json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))["sub"]


@contextmanager
def owners():
    """One loopback port for all four owners; Procurement refuses the synthetic reader's reads
    and Inventory its commands. A command is recorded once per command_id."""
    seen = []
    writes = []

    class Fixture(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def reply(self, status, body):
            data = json.dumps(body).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/problem+json" if status >= 400 else "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_POST(self):
            assert self.headers["X-Nabs-Tenant"] == identity.TENANT
            assert self.headers["X-Nabs-Organization"] == identity.ORGANIZATION
            subject = subject_of(self.headers["Authorization"])
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert self.path in (SHIPMENTS, PURCHASE_DRAFTS), self.path
            if subject == "synthetic-reader":
                return self.reply(403, {"type": "about:blank", "title": "Forbidden", "status": 403})
            replay = any(write[2]["command_id"] == body["command_id"] for write in writes)
            writes.append((subject, self.path, body))
            self.reply(200 if replay else 201, {"shipment_id": body["command_id"],
                                                "delivery_note_number": "DN-00000001"})

        def do_GET(self):
            if self.headers["X-Nabs-Tenant"] == identity.DEMO_TENANT:
                order_id = self.path.removeprefix("/v1/sales/orders/")
                return self.reply(200, {"id": order_id, "order_number": "SO-00000007",
                                        "customer": {"name": "Synthetic Bakery"}})
            assert self.headers["X-Nabs-Tenant"] == identity.TENANT
            assert self.headers["X-Nabs-Organization"] == identity.ORGANIZATION
            subject = subject_of(self.headers["Authorization"])
            url = urlsplit(self.path)
            seen.append((subject, url.path))
            if subject == "synthetic-reader" and url.path.startswith("/v1/procurement/"):
                status, body = 403, {"type": "about:blank", "title": "Forbidden", "status": 403}
            else:
                status, body = owner_facts(url.path, parse_qs(url.query))
            self.reply(status, body)

    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server.server_port, seen, writes
        finally:
            server.shutdown()
            thread.join(timeout=5)


@contextmanager
def model():
    """An OpenAI-compatible fixture that reads the order, then its availability."""
    prompts = []

    class Fixture(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            _, *talk = request["messages"]
            assert {"order_availability", "late_purchase_orders"} <= tool_names(request)
            assert not any(value in message["content"] for message in talk for value in (identity.TENANT, "Bearer"))
            prompts.append(talk)
            results = tool_results(talk)
            if not results:
                output = tool_call("sales_order_by_number", {"order_number": "42"})
            elif len(results) == 1:
                order_id = results[0]["data"]["items"][0]["order"]["id"]
                output = tool_call("order_purchase_orders", {"order_id": order_id})
            else:
                output = said(MODEL_ANSWER)
            body = json.dumps({"choices": [{"message": output,
                                            "finish_reason": "stop"}]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server.server_port, prompts
        finally:
            server.shutdown()
            thread.join(timeout=5)


def ask(port, text, *, status=(200,), **options):
    body = {"text": text, "mode": "assistant_v1", "allow_model": options.pop("allow_model", False)}
    if "session_id" in options:
        body["session_id"] = options.pop("session_id")
    return call(port, status, GOAL, body=body, **options)[1]


def sources(answer):
    return {(source["service"], source["resource"]): source for source in answer["sources"]}


def verify_exact(port, seen):
    answer = ask(port, "What is missing for order 42?")
    assert answer["kind"] == "assistant_answer" and answer["source"] == "deterministic", answer
    assert answer["usage"]["model_calls"] == 0, answer
    assert answer["answer"] == (
        "Order SO-00000042 is confirmed and not shipped yet. "
        "The order file shows SO-00000042 blocked: 1 article is neither in stock nor ordered. "
        "Still waiting for stock: "
        "NM-1000 A: 2 pcs of 3 waiting, 1 pcs on order. "
        "Neither reserved, ordered nor in assembly: NM-1000 A 1 pcs. "
        "Next step: in order SO-00000042 under “What is missing”, order the missing parts, "
        "create the assembly or set the article's supplier. "
        "Open purchase orders: PO-00000007 from Synthetic Works "
        "(partly received, confirmed 2026-11-25, late)."), answer
    cited = sources(answer)
    assert cited[("sales", "sales_order")] == {
        "service": "sales", "resource": "sales_order", "id": ORDER_ID, "label": "SO-00000042",
        "api": f"/v1/sales/orders/{ORDER_ID}", "ui": f"/sales/orders/{ORDER_ID}",
        "basis": "current_fact"}, cited
    assert cited[("procurement", "purchase_order")]["api"] == \
        f"/v1/procurement/order-purchase-orders/{PURCHASE_ORDER_ID}"
    assert identity.TENANT not in json.dumps(answer)

    # A follow-up counts days from the last answer; a lead-in and a closing remark change nothing.
    session = "6f1d2e3c-4b5a-4c6d-8e7f-90a1b2c3d4e5"
    ask(port, "Back to the order: What is missing for order 42? Do not change anything.",
        session_id=session)
    answer = ask(port, "How many days are between this date and 2026-12-01?", session_id=session)
    assert answer["answer"] == ("From my last answer: 2026-11-25. Between 2026-11-25 and "
                                "2026-12-01 there are 6 calendar days; 2026-12-01 is the later one."), answer

    # Whether a part is reserved comes from the same records; a remark changes nothing.
    answer = ask(port, "Is NM-1000 reserved for order 42? Just checking, no booking.")
    assert answer["source"] == "deterministic" and answer["answer"].startswith(
        "Only partly: "), answer
    assert "NM-1000 A Linear module: 3 pcs needed, 1 reserved" in answer["answer"], answer
    assert "PO-00000007 from Synthetic Works" in answer["answer"], answer

    answer = ask(port, "Which purchase orders are late?")
    assert answer["answer"] == ("1 purchase order is late: PO-00000007 from Synthetic Works, "
                                "due 2026-11-25, open 1 pcs NM-1000 A."), answer
    assert [source["label"] for source in answer["sources"]] == ["PO-00000007"]

    answer = ask(port, "What do we have in stock of part NM-1000?")
    assert answer["answer"] == (
        "NM-1000 (Linear module) revision A: 1 pcs in stock, 0 pcs free, 1 pcs reserved for 1 open "
        "order lines, 2 pcs still needed by them, 1 pcs on order."), answer
    assert sources(answer)[("master-data", "article")]["ui"] == f"/products/{ARTICLE_ID}"
    assert sources(answer)[("inventory", "article_stock")]["api"] == \
        "/v1/inventory/article-stock/revisions?sku=NM-1000"

    answer = ask(port, "What is missing for order 43?")
    assert answer["answer"] == "There is no order SO-00000043 that you may see." and not answer["sources"]
    assert {subject for subject, _ in seen} == {"synthetic-writer"}


def verify_permissions(port, seen):
    # The owner refuses: the answer says so instead of hiding the gap.
    answer = ask(port, "What is missing for order 42?", subject="synthetic-reader")
    assert answer["answer"] == ("Order SO-00000042 is confirmed and not shipped yet. "
                                "The order file shows SO-00000042 blocked: 1 article is neither in "
                                "stock nor ordered. "
                                "You may not read the stock and availability of the parts, so they are "
                                "not part of this answer. You may not read the purchase orders, so they "
                                "are not part of this answer."), answer
    assert [step["outcome"] for step in answer["steps"]] == ["found", "found", "forbidden", "forbidden"]
    ask(port, "Which purchase orders are late?", subject="synthetic-reader", status=(403,))
    # Without the grant the read is not made at all, and the gap is named.
    before = len(seen)
    answer = ask(port, "Was fehlt für Auftrag 42?", subject="synthetic-editor")
    assert answer["answer"] == ("Auftrag SO-00000042 ist bestätigt und noch nicht geliefert. "
                                "Laut Auftragsakte ist SO-00000042 blockiert: 1 Artikel ist weder "
                                "am Lager noch bestellt. "
                                "Noch zu liefern: NM-1000 A 3 Stück."), answer
    assert answer["missing_permissions"] == ["procurement.purchase-order.read",
                                             "inventory.reservation.read",
                                             "manufacturing.assembly-order.create",
                                             "manufacturing.assembly-order.read", "manufacturing.plan.read"], answer
    assert [path for _, path in seen[before:]] == ["/v1/sales/order-directory/combined",
                                                   f"/v1/sales/stage/sales-order/{ORDER_ID}"]
    before = len(seen)
    ask(port, "What do we have in stock of part NM-1000?", subject="synthetic-editor", status=(403,))
    call(port, (403,), GOAL, body={"text": "Which purchase orders are late?"},
         tenant=identity.OTHER_TENANT)
    assert len(seen) == before


def verify_partner_file(port, seen):
    path = f"/v1/workspace/partners/{SUPPLIER_ID}/file"
    before = len(seen)
    file = call(port, (200,), path, method="GET")[1]
    assert file["partner"] == SUPPLIER, file
    [figure] = [figure for figure in file["figures"] if figure["key"] == "open_purchase_orders"]
    assert len(figure.pop("history")) == 12, file
    assert figure == {"key": "open_purchase_orders", "count": 1, "overdue": 1,
                      "amounts": [{"amount": "4800.00", "currency": "EUR"}]}, file
    assert [(item["title"]["key"], item["record"]["number"], item["due"]) for item in file["exceptions"]] == [
        ("partner-file.purchase-overdue", "PO-00000007", "2026-11-25")], file
    assert [entry["title"]["key"] for entry in file["entries"]] == ["partner-file.purchase-order"], file
    # Reading the file books nothing: only reads with the caller's token reach the owners.
    assert all(subject == "synthetic-writer" for subject, _ in seen[before:]), seen[before:]

    # The section the reader may not read is left out and named, never read another way.
    file = call(port, (200,), path, method="GET", subject="synthetic-reader")[1]
    assert file["exceptions"] == [] and file["entries"] == [], file
    assert [(item["section"], item["reason"]) for item in file["omitted"]] == [
        ("purchase_orders", "denied"), ("supplier_invoices", "denied")], file

    answer = ask(port, "Wie zuverlässig liefert L-20001?")
    assert answer["source"] == "deterministic", answer
    assert answer["answer"] == (
        "L-20001 Synthetic Works hat noch keine Bestellung vollständig geliefert. "
        "1 offene Bestellung ist überfällig. Zu tun: Bestellung PO-00000007 war am 25.11.2026 "
        "fällig – beim Lieferanten nachfragen."), answer


def verify_partner_notes(port, writes):
    """What was said on the phone, and coming back to it on the day."""
    before = len(writes)
    notes = f"/v1/workspace/partners/{SUPPLIER_ID}/notes"
    today = str(datetime.now(ZoneInfo("Europe/Berlin")).date())
    note = {"id": str(uuid.uuid4()), "text": "Asked for the new price list", "remind_on": today}
    proposal_call(port, "POST", notes, (201,), body=note)
    assert proposal_call(port, "POST", notes, (200,), body=note)["text"] == note["text"]
    proposal_call(port, "POST", notes, (409,), body={**note, "text": "Something else"})
    proposal_call(port, "POST", notes, (422,), body={**note, "text": " "})
    proposal_call(port, "POST", notes, (422,), body={**note, "remind_on": "2020-01-01"})
    unknown = f"/v1/workspace/partners/{uuid.uuid4()}/notes"
    proposal_call(port, "POST", unknown, (404,), body={**note, "id": str(uuid.uuid4())})
    [kept] = proposal_call(port, "GET", notes, (200,), subject="synthetic-reader")["items"]
    assert kept["person"]["id"] == identity.ACTOR and kept["remind_on"] == today, kept

    # Everybody sees the due reminder in the file, only its author among their own work.
    path = f"/v1/workspace/partners/{SUPPLIER_ID}/file"
    file = proposal_call(port, "GET", path, (200,), subject="synthetic-reader")
    assert [item["title"]["key"] for item in file["exceptions"]] == ["partner-file.reminder"], file
    assert [entry["title"]["params"]["text"] for entry in file["entries"]] == [note["text"]], file
    mine = proposal_call(port, "GET", "/v1/workspace/tasks", (200,))["mine"]
    [task] = [item for item in mine if item["kind"] == "note-reminder"]
    assert task["title"]["params"] == {"partner": SUPPLIER["name"], "note": note["text"]}, task
    others = proposal_call(port, "GET", "/v1/workspace/tasks", (200,), subject="synthetic-reader")["mine"]
    assert not [item for item in others if item["kind"] == "note-reminder"], others

    # Only one's own words can be changed; a colleague may say that it is dealt with.
    one = f"/v1/workspace/notes/{note['id']}"
    changed = {"text": "Price list promised", "remind_on": today}
    proposal_call(port, "PUT", one, (404,), body=changed, subject="synthetic-reader")
    assert proposal_call(port, "PUT", one, (200,), body=changed)["text"] == changed["text"]
    assert proposal_call(port, "POST", f"{one}/done", (200,), subject="synthetic-reader")["remind_on"] is None
    mine = proposal_call(port, "GET", "/v1/workspace/tasks", (200,))["mine"]
    assert not [item for item in mine if item["kind"] == "note-reminder"], mine
    proposal_call(port, "DELETE", one, (404,), subject="synthetic-reader")
    proposal_call(port, "DELETE", one, (204,))
    assert proposal_call(port, "GET", notes, (200,))["items"] == []
    assert len(writes) == before


def proposal_call(port, method, path, status, **options):
    return call(port, status, path, method=method, problem=True, **options)[1]


def verify_actions(port, writes):
    answer = ask(port, "Ship order 42")
    assert answer["source"] == "deterministic", answer
    assert answer["answer"] == ("Ship from order SO-00000042: 1 pcs NM-1000 A. Still waiting for stock: "
                                "2 pcs NM-1000 A. Inventory gives the shipment the next delivery note number."), answer
    proposal = answer["proposal"]
    assert proposal["command"] == "shipment" and proposal["status"] == "pending", proposal
    assert proposal["request"]["path"] == SHIPMENTS
    assert proposal["request"]["body"]["lines"] == [{"line_id": LINE_ID, "quantity": each(1)}]
    # Preparing read only; nothing was written.
    assert writes == []
    confirm = proposal["confirm"]
    # Another person cannot confirm it.
    proposal_call(port, "POST", confirm, (404,), subject="synthetic-reader")
    result = proposal_call(port, "POST", confirm, (201,))
    assert result["replayed"] is False and result["result"]["status"] == 201, result
    assert writes == [("synthetic-writer", SHIPMENTS, proposal["request"]["body"])], writes
    # Single use: the recorded answer, no second command.
    again = proposal_call(port, "POST", confirm, (200,))
    assert again["replayed"] is True and again["result"] == result["result"], again
    assert len(writes) == 1
    assert proposal_call(port, "GET", f"/v1/workspace/proposals/{proposal['id']}", (200,))["status"] == "confirmed"

    # Cancelled before confirmation: nothing is sent.
    proposal = ask(port, "Order the missing parts for order 42")["proposal"]
    assert proposal["command"] == "purchase_order_drafts", proposal
    proposal_call(port, "DELETE", f"/v1/workspace/proposals/{proposal['id']}", (204,))
    assert proposal_call(port, "POST", proposal["confirm"], (409,))["title"] == "Proposal cancelled"
    assert len(writes) == 1

    # The owner refuses this person's command: its own 403 is what they get.
    proposal = ask(port, "Liefere Auftrag 42 aus", subject="synthetic-reader")["proposal"]
    refused = proposal_call(port, "POST", proposal["confirm"], (403,), subject="synthetic-reader")
    assert refused == {"type": "about:blank", "title": "Forbidden", "status": 403}, refused
    assert len(writes) == 1

    # Without the owner's write permission nothing is prepared, and the permission is named.
    answer = ask(port, "Ship order 42", subject="synthetic-editor")
    assert "proposal" not in answer, answer
    assert answer["missing_permissions"] == ["inventory.shipment.write", "inventory.reservation.read"], answer


FUNCTIONS = "/v1/registry/functions"
TIME = "/v1/workspace/working-time"
SAWING = "7c0b1d52-3a47-4c1c-9a55-0d5a5b0c4e02"
FOREMAN = "synthetic-sales-observer"
STEP = {"id": "7c0b1d52-3a47-4c1c-9a55-0d5a5b0c4e01", "title": "Milling", "hours": "4"}


def verify_working_time(port, writes):
    """Off until switched on; then one thing at a time, said, confirmed and corrected."""
    before = len(writes)
    assert call(port, (200,), FUNCTIONS, subject="synthetic-editor")[1] == {
        "revision": 0, "working_time": False, "bank_statement": False, "works_alone": False, "workload": False,
        "warehouse": True}
    assert "Administrator" in ask(port, "Ich arbeite jetzt an SO-42")["answer"]
    proposal_call(port, "GET", TIME, (409,))
    switch = {"expected_revision": 0, "working_time": True, "bank_statement": False}
    proposal_call(port, "PUT", FUNCTIONS, (403,), body=switch, subject="synthetic-editor")
    assert proposal_call(port, "PUT", FUNCTIONS, (200,), body=switch)["revision"] == 1
    proposal_call(port, "PUT", FUNCTIONS, (409,), body=switch)
    proposal_call(port, "GET", TIME, (403,), subject="synthetic-editor")

    def said(question):
        proposal = ask(port, question)["proposal"]
        assert proposal["command"] == "working_time", proposal
        return proposal["summary"], proposal_call(port, "POST", proposal["confirm"], (200, 201))["result"]["body"]

    summary, left = said("Ich arbeite seit 2 Stunden an SO-42")
    assert summary == "Du arbeitest seit 2 Std. an SO-00000042 (Synthetic Bakery).", summary
    assert left["running"]["subject"]["id"] == ORDER_ID and left["running"]["minutes"] == 120, left
    assert left["entry"] is None, left
    # The next thing ends it; a repeated start changes nothing.
    # Words alone are no record: the assistant asks for one, the API refuses them.
    asked = ask(port, "Ich arbeite jetzt an der Werkstatt")
    assert "proposal" not in asked and "gehört „Werkstatt“" in asked["answer"], asked
    words = {"kind": "other", "label": "Werkstatt"}
    proposal_call(port, "POST", f"{TIME}:start", (422,), body={"id": str(uuid.uuid4()), "subject": words})
    proposal_call(port, "POST", f"{TIME}:favourite", (422,), body={"subject": words, "favourite": True})
    summary, left = said("Ich arbeite jetzt an SF-7")
    assert summary == "Ab jetzt arbeitest du an SF-00000007 (Belt stops). SO-00000042 (Synthetic Bakery) endet nach 2 Std.", summary
    assert left["entry"]["minutes"] == 120 and left["running"]["subject"]["label"] == "Belt stops", left
    again = {"id": left["running"]["id"], "subject": {"kind": "service_case", "id": CASE["id"]}}
    assert proposal_call(port, "POST", f"{TIME}:start", (200,), body=again)["entry"] is None
    summary, left = said("Das waren nur 90 Minuten")
    assert "auf 1 Std. 30 Min. ändern" in summary and left["entry"]["minutes"] == 90, (summary, left)
    summary, left = said("gestern 3 Stunden an Auftrag 42")
    assert left["entry"]["minutes"] == 180, left
    # A start by mistake leaves nothing behind.
    _, left = said("Feierabend")
    assert left == {"running": None, "entry": None}, left
    assert "4 Std. 30 Min." in ask(port, "Wie viele Stunden sind auf SO-42?")["answer"]
    on_order = proposal_call(port, "GET", f"{TIME}/records/sales_order/{ORDER_ID}", (200,))
    assert on_order["minutes"] == on_order["own_minutes"] == 270 and "people" not in on_order, on_order
    proposal_call(port, "GET", f"{TIME}?person=all", (403,))
    others = proposal_call(port, "GET", f"{TIME}?person=all", (200,), subject="synthetic-reader")
    assert [item["person"]["id"] for item in others["items"]] == [identity.ACTOR] * 2, others
    # What one marks stays at hand, for oneself alone, and can be taken off again.
    mark = f"{TIME}:favourite"
    shop = {"kind": "service_case", "id": CASE["id"]}
    order = {"kind": "sales_order", "id": ORDER_ID}
    proposal_call(port, "POST", mark, (200,), body={"subject": shop, "favourite": True})
    for _ in range(2):
        kept = proposal_call(port, "POST", mark, (200,), body={"subject": order, "favourite": True})["favourites"]
        assert [subject["label"] for subject in kept] == ["Belt stops", "Synthetic Bakery"], kept
    assert proposal_call(port, "GET", TIME, (200,))["favourites"] == kept
    assert proposal_call(port, "GET", TIME, (200,), subject="synthetic-reader")["favourites"] == []
    unknown = {"kind": "sales_order", "number": "SO-99999999"}
    proposal_call(port, "POST", mark, (404,), body={"subject": unknown, "favourite": True})
    proposal_call(port, "POST", mark, (422,), body={"subject": unknown, "favourite": False})
    left = proposal_call(port, "POST", mark, (200,), body={"subject": shop, "favourite": False})
    assert left["favourites"] == kept[1:], left
    left = proposal_call(port, "POST", mark, (200,), body={"subject": order, "favourite": False})
    assert left["favourites"] == [], left
    # A record can be named by its number, too.
    by_number = {"id": str(uuid.uuid4()), "minutes": 30, "subject": {"kind": "sales_order", "number": "SO-00000042"}}
    left = proposal_call(port, "POST", TIME, (201,), body=by_number)
    assert left["entry"]["subject"]["id"] == ORDER_ID, left
    # Sent again it stays one entry; with other minutes it is refused.
    proposal_call(port, "POST", TIME, (201,), body=by_number)
    proposal_call(port, "POST", TIME, (409,), body={**by_number, "minutes": 17})
    proposal_call(port, "POST", f"{TIME}/{by_number['id']}/correct", (200,), body={"minutes": 0})
    # The work step of an order may be said, too; the hours of the order show it apart.
    milling = {**order, "step": STEP["id"]}
    on_step = {"id": str(uuid.uuid4()), "minutes": 45, "subject": milling}
    proposal_call(port, "POST", TIME, (404,), body={**on_step, "subject": {**order, "step": str(uuid.uuid4())}})
    proposal_call(port, "POST", TIME, (404,), body={**on_step, "subject": {**shop, "step": STEP["id"]}})
    left = proposal_call(port, "POST", TIME, (201,), body=on_step)
    assert left["entry"]["subject"]["step"] == {"id": STEP["id"], "title": "Milling"}, left
    on_order = proposal_call(port, "GET", f"{TIME}/records/sales_order/{ORDER_ID}", (200,))
    assert on_order["minutes"] == 315, on_order
    assert on_order["steps"] == [{"id": STEP["id"], "title": "Milling", "minutes": 45}], on_order
    verify_foreman(port, on_step)
    # The order and its step are two favourites.
    for favourite in (order, milling):
        kept = proposal_call(port, "POST", mark, (200,), body={"subject": favourite, "favourite": True})["favourites"]
    assert ["step" in subject for subject in kept] == [False, True], kept
    kept = proposal_call(port, "POST", mark, (200,), body={"subject": order, "favourite": False})["favourites"]
    assert ["step" in subject for subject in kept] == [True], kept
    proposal_call(port, "POST", mark, (200,), body={"subject": milling, "favourite": False})
    proposal_call(port, "POST", f"{TIME}/{on_step['id']}/correct", (200,), body={"minutes": 0})
    # What somebody east of here did "tomorrow" is not of today. Around midnight in Berlin
    # it is that day here too, and nobody lives in a later one yet.
    tomorrow = str(datetime.now(timezone.utc).date() + timedelta(days=1))
    if tomorrow != str(datetime.now(ZoneInfo("Europe/Berlin")).date()):
        today = ask(port, "Meine Stunden heute")["answer"]
        later = {**by_number, "id": str(uuid.uuid4()), "minutes": 67, "day": tomorrow}
        proposal_call(port, "POST", TIME, (201,), body=later)
        assert ask(port, "Meine Stunden heute")["answer"] == today
        proposal_call(port, "POST", f"{TIME}/{later['id']}/correct", (200,), body={"minutes": 0})
    # An old "break" does not end what was begun since.
    said("Ich arbeite jetzt an SF-7")
    old = ask(port, "Pause")["proposal"]
    said("Ich arbeite jetzt an SO-42")
    proposal_call(port, "POST", old["confirm"], (409,))
    said("Ich arbeite seit 5 Minuten an SF-7")
    summary, left = said("Ich arbeite seit 30 Minuten an SO-42")
    assert summary.endswith("Die 5 Min. an SF-00000007 (Belt stops) werden nicht erfasst, weil das hier früher begann."), summary
    assert left["entry"] is None, left
    _, left = said("Feierabend")
    assert left["running"] is None, left
    proposal_call(port, "POST", f"{TIME}/{left['entry']['id']}/correct", (200,), body={"minutes": 0})
    # An assembly built beforehand goes by its article number; a bought article is no work.
    _, left = said("Ich arbeite jetzt an bg-4002")
    assert left["running"]["subject"] == {"kind": "assembly", "id": BUILT["id"], "number": "BG-4002",
                                          "label": "Drive unit"}, left
    bought = {"id": str(uuid.uuid4()), "minutes": 30, "subject": {"kind": "assembly", "number": "NM-1000"}}
    proposal_call(port, "POST", TIME, (404,), body=bought)
    said("Feierabend")
    # Only one's own entries can be corrected; 0 minutes remove one.
    entry = f"{TIME}/{others['items'][0]['id']}/correct"
    proposal_call(port, "POST", entry, (404,), body={"minutes": 5}, subject="synthetic-reader")
    proposal_call(port, "POST", entry, (422,), body={"minutes": 5000})
    proposal_call(port, "POST", entry, (200,), body={"minutes": 0})
    assert len(proposal_call(port, "GET", TIME, (200,))["items"]) == 1
    # Nothing of it went to another owner.
    assert len(writes) == before


def verify_foreman(port, on_step):
    """What does not fit together is listed; the foreman corrects the time of others, for all to see."""
    checks = "/v1/workspace/order-checks"
    # The hours that name no step may have been milling, so there are enough.
    found = proposal_call(port, "GET", checks, (200,), subject=FOREMAN)
    assert found["times"] is True and [(item["kind"], [step["title"] for step in item["steps"]])
                                       for item in found["items"]] == [("step_skipped", ["Sawing"])], found
    twice = {**on_step, "id": str(uuid.uuid4())}
    proposal_call(port, "POST", TIME, (201,), body=twice)
    found = proposal_call(port, "GET", checks, (200,), subject=FOREMAN)["items"]
    assert [item["kind"] for item in found] == ["step_skipped", "same_time_twice"], found
    assert (found[1]["minutes"], found[1]["steps"]) == (45, [{"id": STEP["id"], "title": "Milling"}]), found
    # A colleague hears of what they booked twice themselves, not of the time of others.
    own = proposal_call(port, "GET", checks, (200,))
    assert own["times"] is False and own["items"] == found, own
    proposal_call(port, "GET", checks, (403,), subject="synthetic-editor")
    record = f"{TIME}/records/sales_order/{ORDER_ID}?entries=true"
    proposal_call(port, "GET", record, (403,))
    entries = proposal_call(port, "GET", record, (200,), subject="synthetic-reader")["entries"]
    assert twice["id"] in [entry["id"] for entry in entries] and entries[0]["person"], entries
    entry = f"{TIME}/{twice['id']}/correct"
    proposal_call(port, "POST", entry, (200,), body={"minutes": 20, "note": "Two parts"}, subject=FOREMAN)
    proposal_call(port, "POST", entry, (422,), body={"minutes": 1440}, subject=FOREMAN)
    left = proposal_call(port, "POST", entry, (200,), body={"minutes": 0}, subject=FOREMAN)["entry"]
    assert [change["minutes"] for change in left["changes"]] == [45, 20], left
    # The person still sees it, and may take it off for good.
    own = next(item for item in proposal_call(port, "GET", TIME, (200,))["items"] if item["id"] == twice["id"])
    assert own["minutes"] == 0 and own["changes"] == left["changes"], own
    assert own["changes"][0]["by"]["id"] != identity.ACTOR, own
    proposal_call(port, "POST", entry, (200,), body={"minutes": 0})


def verify_demo_hours(port):
    """The demo seed switches the functions on and books its hours in both machine builders."""
    bearer = identity.token(subject=identity.DEMO_SEED_SUBJECT)
    for company, organization in (("de", identity.ORGANIZATION), ("en", identity.OTHER_ORGANIZATION)):
        client = Client(f"http://127.0.0.1:{port}", identity.DEMO_TENANT, organization, bearer)
        history = object.__new__(demo_history.History)
        history.profile, history.counts, history.registry = f"machine-builder-{company}", {}, client
        history.manufacturing = None
        history.today = datetime.now(ZoneInfo("Europe/Berlin")).date()
        seed = object.__new__(demo_functions.Functions)
        seed.history, seed.text, seed.shop = history, demo_functions.TEXTS[company], False
        seed.company_functions()
        assert history.counts == {"functions_switched_on": 1, "working_times": 13}, history.counts
        # Without dates the list is the last week; the project hours lie before it.
        booked = client.call("GET", TIME)[1]["items"]
        assert (len(booked), sum(item["minutes"] for item in booked)) == (8, 1770), booked


def verify_model(port, prompts, seen):
    answer = ask(port, FREE_QUESTION, allow_model=True)
    assert answer["source"] == "model" and answer["grounding"] == "verified", answer
    assert answer["answer"] == MODEL_ANSWER
    assert [step["tool"] for step in answer["steps"]] == ["sales_order_by_number", "order_purchase_orders"]
    # Of what was read, the records the answer names are its sources.
    assert [(source["resource"], source["label"]) for source in answer["sources"]] == [
        ("purchase_order", "PO-00000007")], answer
    assert len(prompts) == 3
    # Without the model the same assistant answers what it knows in fixed words.
    answer = ask(port, "Which purchase orders are late?")
    assert answer["source"] == "deterministic" and len(prompts) == 3, answer


def exercise(mongo_uri, directory):
    env = setup(directory, mongo_uri)
    policy_path = Path(env["NABS_IDENTITY_POLICY"])
    policy = json.loads(policy_path.read_text())

    def grant(*permissions):
        return [{"tenant_id": identity.TENANT, "organization_id": identity.ORGANIZATION,
                 "permissions": list(permissions)}]

    policy["principals"]["synthetic-writer"]["grants"] = grant(
        *PROCESS, *ACTIONS, "manufacturing.workload.read", "registry.functions.manage", "registry.working-time.record")
    policy["principals"]["synthetic-reader"]["grants"] = grant(
        *PROCESS, *ACTIONS, "registry.working-time.record", "registry.working-time.read")
    policy["principals"]["synthetic-editor"]["grants"] = grant("sales.order.read")
    policy["principals"][FOREMAN]["grants"] = grant(
        "manufacturing.workload.read", "registry.working-time.record", "registry.working-time.read",
        "registry.working-time.correct")
    policy_path.write_text(json.dumps(policy))
    config_file = directory / "workspace.json"
    env = env | {"NABS_WORKSPACE_INTENT_CONFIG": str(config_file)}
    with owners() as (owner_port, seen, writes), model() as (model_port, prompts):
        address = f"127.0.0.1:{owner_port}"
        config = {"master_data": address, "inventory": address, "procurement": address, "sales": address,
                  "manufacturing": address}
        # No model configured at all: exact lookups still answer.
        config_file.write_text(json.dumps(config))
        with registry(env) as (port, _):
            verify_exact(port, seen)
            verify_permissions(port, seen)
            verify_actions(port, writes)
            verify_partner_notes(port, writes)
            verify_working_time(port, writes)
            verify_demo_hours(port)
            verify_partner_file(port, seen)
            assert ask(port, FREE_QUESTION, allow_model=True)["reason"] == "model_disabled"
        config["model"] = {
            "scope": {"tenant": identity.TENANT, "organizations": [identity.ORGANIZATION]},
            "egress": "loopback_no_upstream", "calls_per_minute": 10,
            "routes": {"assistant": "fixture"},
            "profiles": {"fixture": {"capability": "text", "json_mode": True, "cost": "free", "openai": {
                "endpoint": f"127.0.0.1:{model_port}", "model": "synthetic-assistant",
                "max_input_tokens": 8192}}},
            "assistant": {"limits": {"max_request_tokens": 36864}},
            "budget": {"monthly_limit_micro_eur": 1_000_000, "public_demo": True},
        }
        config_file.write_text(json.dumps(config))
        with registry(env) as (port, _):
            verify_model(port, prompts, seen)


if __name__ == "__main__":
    with (
        fixture_replica_databases({"registry": "registry"}) as (uris, _, _),
        TemporaryDirectory(prefix="assistant-answers-") as directory,
    ):
        exercise(uris["registry"], Path(directory))
    print("Assistant answers and actions: exact lookups without a model, model phrasing, sources, working time, "
          "permissions, and commands written only on confirmation passed")
