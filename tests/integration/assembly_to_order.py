"""Goal 2 end to end: a machine builder that assembles to order. The machine has a released bill
of materials; its parts are bought for the order. Quotation → order → assembly order → missing
parts bought → goods receipt → partial and final completion → shipment with the proposed serial
numbers → invoice, through the public APIs of the running owners, each step as the person whose
job it is. Stock numbers are checked at every step. Assembly is switched on per company; until
then nothing is assemblable. A cancelled order releases its open assembly orders and their parts.

Runs after machine_builder.py on the same stack; it uses its own machine and parts of the
synthetic machine-builder data set."""
import os
from datetime import date, datetime, timedelta, timezone
from decimal import Decimal
from urllib.parse import urlencode
from uuid import uuid4

from delivery import eventually
from machine_builder import (
    SELLER, SHIPPER, cents, command, each, eur, in_inventory, inventory, load_data_set, master, partner, pick,
    purchase_order, sales, sales_order, set_commercial,
)
from order_purchasing import call
from sales_drafts import ORDERS
from smoke import is_problem, wait_until_ready

MANUFACTURING = f"http://127.0.0.1:{os.getenv('NABS_MANUFACTURING_PORT', '8090')}"
ASSEMBLER = "synthetic-assembler"
ADMIN = "synthetic-writer"
SETTINGS = "/v1/manufacturing/settings"
MACHINE, FILTER, FRAME, SPARE = "MCH-1002", "SPR-2003", "SPR-2005", "SPR-2004"
FILTERS_PER_MACHINE, FRAMES_PER_MACHINE = 4, 1
ASSEMBLY = "/v1/manufacturing/assembly-orders"


def manufacturing(path, body=None, subject=ASSEMBLER):
    return call(path, body, origin=MANUFACTURING, subject=subject)


def count(quantity):
    assert quantity is None or quantity["unit"] == "EA", quantity
    return 0 if quantity is None else int(quantity["value"])


def stock(sku):
    """Physical, free and reserved pieces of an article in the one warehouse."""
    status, _, article = inventory(f"/v1/inventory/article-stock?{urlencode({'sku': sku})}", subject=SHIPPER)
    if status == 404:
        return {"in_stock": 0, "available": 0, "reserved": 0}
    assert status == 200 and len(article["warehouses"]) == 1, (status, article)
    [row] = article["warehouses"]
    return {key: count(row[key]) for key in ("in_stock", "available", "reserved")}


def moved(before, **delta):
    return {key: before[key] + delta.get(key, 0) for key in before}


def availability(order_id):
    status, _, body = call(f"/v1/procurement/sales-orders/{order_id}/availability")
    assert status == 200, (status, body)
    return {part["sku"]: part for part in body["parts"]}


def released_bom():
    """The machine's bill of materials: four filter cartridges and one frame per machine."""
    path = f"/v1/manufacturing/boms/{MACHINE}/v1.0"
    status, _, bom = manufacturing(path)
    if status == 404:
        lines = [{"sku": FILTER, "pieces": FILTERS_PER_MACHINE}, {"sku": FRAME, "pieces": FRAMES_PER_MACHINE}]
        status, _, bom = manufacturing("/v1/manufacturing/boms", {"sku": MACHINE, "lines": lines})
        assert status == 201, (status, bom)
        status, _, bom = manufacturing(f"/v1/manufacturing/boms/{MACHINE}/draft/release",
                                       {"expected_version": bom["version"]})
    assert status == 200 and bom["status"] == "released", (status, bom)
    return bom


def switch_assembly(on):
    """The company setting, as the administrator switches it; repeated runs start from off."""
    status, _, settings = manufacturing(SETTINGS, subject=ADMIN)
    assert status == 200 and settings["released_boms"], (status, settings)
    if settings["assembly"] != on:
        body = {"expected_revision": settings["revision"], "assembly": on}
        assert call(SETTINGS, body, origin=MANUFACTURING, subject=ASSEMBLER, method="PUT")[0] == 403
        status, _, settings = call(SETTINGS, body, origin=MANUFACTURING, subject=ADMIN, method="PUT")
        assert status == 200 and settings["assembly"] is on, (status, settings)
        stale = call(SETTINGS, body, origin=MANUFACTURING, subject=ADMIN, method="PUT")
        assert stale[0] == 409 and stale[2]["code"] == "settings_changed", stale
    status, _, read = manufacturing(SETTINGS)
    assert status == 200 and read["assembly"] is on, read


def confirmed_order(customer, lines, due):
    """A quotation accepted and converted into its confirmed order: (order, number)."""
    quote_id = str(uuid4())
    status, _, quote = sales("/v1/sales/quotations", {"id": quote_id, "offer": {
        "customer_id": customer["id"], "lines": lines}})
    assert status == 201, (status, quote)
    path = f"/v1/sales/quotations/{quote_id}"
    valid_until = (datetime.now(timezone.utc) + timedelta(days=14)).isoformat()
    assert sales(path + "/issue", {"expected_revision": 1, "valid_until": valid_until})[0] == 200
    assert sales(path + "/accept", {"expected_revision": 2})[0] == 200
    status, _, order = sales(path + "/conversion", command(expected_revision=3, delivery_date=due))
    assert status == 201 and order["status"] == "confirmed", (status, order)
    return order, order["order_number"]


def cancelled_order_releases_its_assembly(customer):
    """Cancelling an order cancels its open assembly order and releases the reserved parts, once."""
    before = {sku: stock(sku) for sku in (FILTER, FRAME)}
    order, order_number = confirmed_order(customer, [{"sku": MACHINE, "quantity": each(1)}],
                                          (date.today() + timedelta(days=20)).isoformat())
    [line] = order["lines"]
    eventually(lambda: in_coverage(order["id"]), "order reserved in Inventory")
    assembly_id = str(uuid4())
    body = {"id": assembly_id, "sales_order_id": order["id"], "line_id": line["id"], "quantity": each(1)}
    status, _, created = manufacturing(ASSEMBLY, body)
    assert status == 201 and created["sales_order_number"] == order_number, (status, created)
    reserved = stock(FILTER)["reserved"] - before[FILTER]["reserved"]
    assert reserved == min(4, before[FILTER]["available"]), (before, stock(FILTER))
    status, _, cancelled = sales(f"{ORDERS}/{order['id']}/cancellation",
                                 command(expected_revision=order["revision"], reason="Customer withdrew"))
    assert status == 200 and cancelled["status"] == "cancelled", (status, cancelled)

    def gone():
        status, _, read = manufacturing(f"{ASSEMBLY}/{assembly_id}")
        return read if status == 200 and read["state"] == "cancelled" else None
    read = eventually(gone, "assembly order cancelled with its Sales order")
    assert read["open"] == each(0) and read["sales_order_number"] == order_number, read
    assert {sku: stock(sku) for sku in (FILTER, FRAME)} == before
    status, _, listed = manufacturing(f"{ASSEMBLY}?{urlencode({'sales_order_id': order['id'], 'state': 'open'})}")
    assert status == 200 and listed["items"] == [], listed
    status, _, listed = manufacturing(f"{ASSEMBLY}?{urlencode({'sales_order_id': order['id'], 'state': 'cancelled'})}")
    assert status == 200 and [item["id"] for item in listed["items"]] == [assembly_id], listed
    status, _, problem = manufacturing(f"{ASSEMBLY}/{assembly_id}/completions",
                                       {"command_id": str(uuid4()), "quantity": each(1)})
    assert status == 409 and "cancelled" in problem["detail"], (status, problem)
    # Cancelling again changes nothing: the same state, the same stock.
    assert sales(f"{ORDERS}/{order['id']}/cancellation", command(
        expected_revision=cancelled["revision"], reason="Customer withdrew"))[0] in (200, 409, 422)
    assert manufacturing(f"{ASSEMBLY}/{assembly_id}")[2] == read
    assert {sku: stock(sku) for sku in (FILTER, FRAME)} == before
    print(f"Cancellation passed: {order_number} cancelled → {read['assembly_order_number']} cancelled,"
          " parts released")


def fewer_pieces_are_built(customer):
    """An assembly order can build fewer pieces: the parts of the others are free again."""
    before = {sku: stock(sku) for sku in (FILTER, FRAME)}
    order, order_number = confirmed_order(customer, [{"sku": MACHINE, "quantity": each(3)}],
                                          (date.today() + timedelta(days=20)).isoformat())
    [line] = order["lines"]
    eventually(lambda: in_coverage(order["id"]), "order reserved in Inventory")
    assembly = f"{ASSEMBLY}/{uuid4()}"
    body = {"id": assembly.rsplit("/", 1)[1], "sales_order_id": order["id"], "line_id": line["id"], "quantity": each(3)}
    status, _, created = manufacturing(ASSEMBLY, body)
    assert status == 201, (status, created)

    def build(pieces, subject=ASSEMBLER):
        status, _, answer = call(f"{assembly}/quantity", {"quantity": each(pieces)}, origin=MANUFACTURING,
                                 subject=subject, method="PUT")
        return status, answer
    assert build(1, SHIPPER)[0] == 403
    assert build(4)[0] == 409
    status, lowered = build(1)
    assert status == 200 and (lowered["quantity"], lowered["open"], lowered["state"]) == (
        each(1), each(1), "open"), (status, lowered)
    assert [part["quantity"] for part in lowered["components"]] == [
        part["per_unit"] for part in lowered["components"]], lowered
    held = stock(FILTER)["reserved"] - before[FILTER]["reserved"]
    assert held == min(4, before[FILTER]["available"]), (before, stock(FILTER))
    assert build(1) == (200, lowered) and build(2)[0] == 409
    [covered] = [item for item in in_coverage(order["id"]) if item["line_id"] == line["id"]]
    assert covered["in_assembly"] == each(1), covered
    # The same creation again is still the same one.
    assert manufacturing(ASSEMBLY, body)[0] == 200
    # None at all: nothing was finished yet, so the assembly order is cancelled.
    status, dropped = build(0)
    assert status == 200 and (dropped["state"], dropped["open"]) == ("cancelled", each(0)), (status, dropped)
    assert build(0) == (200, dropped) and manufacturing(assembly)[2] == dropped
    assert {sku: stock(sku) for sku in (FILTER, FRAME)} == before
    status, _, file = manufacturing(f"/v1/manufacturing/timeline/sales-order/{order['id']}")
    said = [entry["title"]["params"]["quantity"] for entry in file["entries"]
            if entry["title"]["key"] == "assembly-order.lowered"]
    assert status == 200 and sorted(said) == ["0", "1"], file
    assert sales(f"{ORDERS}/{order['id']}/cancellation", command(
        expected_revision=order["revision"], reason="Test"))[0] == 200
    print(f"Fewer pieces passed: {created['assembly_order_number']} for {order_number} built 1 instead of 3, then none")


def in_coverage(order_id):
    status, _, body = inventory(f"/v1/inventory/sales-orders/{order_id}/stock-coverage", subject=SHIPPER)
    return status == 200 and body["lines"]


def order_card(order_id):
    """The order's card as on the order board, as the salesperson sees it."""
    status, _, stage = sales(f"/v1/sales/stage/sales-order/{order_id}")
    assert status == 200 and stage["incomplete"] == [], (status, stage)
    return stage["item"]


def at_risk_cards(order_id):
    status, _, board = sales(f"/v1/sales/board/sales-order?{urlencode({'severity': 'at_risk'})}")
    assert status == 200, (status, board)
    return [card for card in board["items"] if card["record"]["id"] == order_id]


def late_part_held_up(order_id, order_number, po_id, assembly_id, assembly_number, due):
    """A late part of an assembly puts the order at risk once, with its reason and evidence;
    a repeated confirmation changes nothing; a date back in time resolves it."""
    path = f"/v1/procurement/order-purchase-orders/{po_id}"
    status, _, po = call(path)
    assert status == 200 and po["confirmation"] is None, (status, po)
    expected = date.fromisoformat(po["expected_date"])
    assert expected + timedelta(days=2) <= date.fromisoformat(due), (po, due)
    [frame_line] = [line for line in po["lines"] if line["sku"] == FRAME]
    assert order_card(order_id)["severity"] != "at_risk"

    def confirm(day, revision):
        body = {"command_id": str(uuid4()), "expected_revision": revision, "delivery_date": day.isoformat(),
                "lines": [{"line_id": frame_line["line_id"], "delivery_date": day.isoformat()}]}
        status, _, confirmed = call(path + "/supplier-confirmation", body)
        assert status == 200 and confirmed["confirmation"]["delivery_date"] == day.isoformat(), confirmed
        return confirmed

    def risk(card):
        return [reason for reason in card["reasons"] if reason["severity"] == "at_risk"]

    late = expected + timedelta(days=2)
    ready = (late + timedelta(days=2)).isoformat()
    confirmed = confirm(late, po["revision"])

    def held_up():
        card = order_card(order_id)
        return card if card["severity"] == "at_risk" else None
    try:
        card = eventually(held_up, "order at risk after the late confirmation")
    except AssertionError:
        # What each owner said, to see where the chain stopped.
        print("card", order_card(order_id))
        print("proposal", call(f"/v1/procurement/sales-orders/{order_id}/delivery-date-proposal"))
        print("availability", call(f"/v1/procurement/sales-orders/{order_id}/availability"))
        for sku in (FRAME, FILTER):
            print("stock", sku, inventory(f"/v1/inventory/article-stock?{urlencode({'sku': sku})}"))
        print("coverage", inventory(f"/v1/inventory/sales-orders/{order_id}/stock-coverage"))
        raise
    [reason] = risk(card)
    assert reason["key"] == "sales-order.reason.assembly-after-due", card
    assert reason["params"]["assembly_order"] == assembly_number and reason["params"]["part"] == FRAME, reason
    assert reason["params"]["purchase_order"] == po["purchase_order_number"], reason
    assert (reason["params"]["ready_date"], reason["params"]["due_date"]) == (ready, due), reason
    assert reason["params"]["date_basis"] == "confirmed" and reason["params"]["lead_time_days"] == "2", reason
    assert reason["record"]["id"] == po_id and [ref["id"] for ref in reason["refs"]] == [assembly_id], reason
    assert card["next_step"]["key"] == "sales-order.next.propose-date", card
    assert card["next_step"]["params"]["ready_date"] == ready, card
    [listed] = at_risk_cards(order_id)
    since = listed["severity_since"]
    # The same reason from the delivery date Procurement proposes for the order.
    status, _, proposal = call(f"/v1/procurement/sales-orders/{order_id}/delivery-date-proposal")
    assert status == 200 and proposal["delivery_date"] == ready, (status, proposal)
    assembled = [source for line in proposal["lines"] for source in line["sources"] if source["source"] == "assembly"]
    assert [(s["assembly_order_id"], s["latest_part"]["sku"], s["latest_part"]["purchase_order_id"])
            for s in assembled] == [(assembly_id, FRAME, po_id)], proposal

    # The supplier sends the same confirmation again: still one at-risk order, same since.
    confirmed = confirm(late, confirmed["revision"])
    card = order_card(order_id)
    assert len(risk(card)) == 1 and card["severity_since"] == since, card
    assert [card["severity_since"] for card in at_risk_cards(order_id)] == [since]

    # The order file records each confirmation; the late one names the late part.
    status, _, file = sales(f"{ORDERS}/{order_id}/file")
    assert status == 200, (status, file)
    entries = [entry for entry in file["entries"] if entry["title"]["key"] == "order-purchase-order.confirmed"
               and entry["record"]["id"] == po_id]
    assert len(entries) == 2 and all(entry["severity"] == "warning" for entry in entries), entries
    assert all(entry["title"]["params"]["late_parts"] == FRAME for entry in entries), entries

    # The supplier is back on time: the risk resolves itself.
    confirm(expected, confirmed["revision"])
    eventually(lambda: None if order_card(order_id)["severity"] == "at_risk" else True, "risk resolved")
    assert at_risk_cards(order_id) == []
    print(f"Late part passed: {FRAME} on {po['purchase_order_number']} 2 days late → {order_number} at risk"
          f" through {assembly_number} once → back in time, resolved")


def needs_of_the_next_machine():
    """What one more machine needs: net of what is there and on order, and never ordered twice."""
    path = "/v1/procurement/material-needs"
    question = f"{path}?{urlencode({'sku': MACHINE, 'product_revision': 'v1.0', 'quantity': '1'})}"

    def workshop(path, body=None):
        return call(path, body, subject="synthetic-workshop")

    free = {sku: stock(sku)["available"] for sku in (FILTER, FRAME)}
    status, _, needs = workshop(question)
    assert status == 200, (status, needs)
    assert count(needs["in_stock"]) == stock(MACHINE)["available"], needs
    [build] = needs["builds"]
    parts = {part["sku"]: part for part in build["parts"]}
    wanted = {FILTER: FILTERS_PER_MACHINE, FRAME: FRAMES_PER_MACHINE}
    assert {sku: count(part["needed"]) for sku, part in parts.items()} == wanted, needs
    assert all(count(parts[sku]["in_stock"]) == min(free[sku], n) for sku, n in wanted.items()), (free, needs)
    assert build["ready"] == all(free[sku] >= n for sku, n in wanted.items()), needs
    assert workshop(question.replace("quantity=1", "quantity=0"))[0] == 400
    assert workshop(question.replace("revision=v1.0", "revision=NOPE"))[0] == 404

    # Drafts for what a hundred machines miss; the same command and the next question add nothing.
    build = {"sku": MACHINE, "product_revision": "v1.0", "quantity": each(100)}
    order = command(**build)
    status, _, created = workshop(f"{path}/purchase-orders", order)
    assert status == 201 and created["purchase_orders"] and created["unresolved"] == [], (status, created)
    drafted = {line["sku"]: count(line["quantity"]) for draft in created["purchase_orders"] for line in draft["lines"]}
    assert set(drafted) == {FILTER, FRAME}, created
    status, _, again = workshop(f"{path}/purchase-orders", order)
    assert status == 200 and [row["purchase_order_id"] for row in again["purchase_orders"]] == [
        row["purchase_order_id"] for row in created["purchase_orders"]], again
    status, _, needs = workshop(question.replace("quantity=1", "quantity=100"))
    assert status == 200 and needs["purchase_orders"] == [], needs
    assert all(count(part["missing"]) == 0 and count(part["on_order"]) == 0 for part in needs["purchases"]), needs
    assert all(count(part["drafted"]) >= drafted[part["sku"]] for part in needs["purchases"]), needs
    drafts = {row["purchase_order_id"] for row in created["purchase_orders"]}
    assert {row["purchase_order_id"] for row in needs["drafts"]} >= drafts, needs

    # When could we deliver one? The company builds it, so its parts decide, not a supplier of machines.
    status, _, proposal = workshop("/v1/procurement/delivery-date-proposal", {"lines": [
        {"sku": MACHINE, "quantity": each(1 + stock(MACHINE)["available"])}]})
    [line] = proposal["lines"]
    assert status == 200 and line["delivery_date"] and line["unknown"] is None, proposal
    [built] = [source for source in line["sources"] if source["source"] == "build"]
    assert built["product_revision"] == "v1.0" and built["latest_part"]["sku"] in wanted, proposal


def pinned_subassembly_keeps_its_date(customer, facts, supplier):
    """A bill of materials that names the frame's revision has it built, before and after the assembly order."""
    set_commercial(FRAME, **facts, preferred_supplier={"partner_id": supplier["id"], "lead_time_days": 60})
    cell = f"CELL-{uuid4().hex[:8].upper()}"
    status, _, article = master("/v1/articles:register", {"sku": cell, "name": "Synthetic cell"},
                                subject="synthetic-writer")
    assert status == 201, (status, article)
    set_commercial(cell, kind=facts["kind"], sales_price=facts["sales_price"])
    status, _, bom = manufacturing("/v1/manufacturing/boms", {
        "sku": cell, "lines": [{"sku": FRAME, "revision": "v1.0", "pieces": 1}]})
    assert status == 201, (status, bom)
    assert manufacturing(f"/v1/manufacturing/boms/{cell}/draft/release", {"expected_version": bom["version"]})[0] == 200
    pieces = each(stock(FRAME)["available"] + 1)
    order, _ = confirmed_order(customer, [{"sku": cell, "quantity": pieces}],
                               (date.today() + timedelta(days=20)).isoformat())
    eventually(lambda: in_coverage(order["id"]), "order reserved in Inventory")

    def read(what):
        status, _, body = call(f"/v1/procurement/sales-orders/{order['id']}/{what}", subject="synthetic-workshop")
        assert status == 200, (status, body)
        return body
    before = read("delivery-date-proposal")
    assert before["delivery_date"] and before["lines"][0]["sources"][0]["source"] == "build", before
    status, _, created = manufacturing(ASSEMBLY, {"id": str(uuid4()), "sales_order_id": order["id"],
                                                  "line_id": order["lines"][0]["id"], "quantity": pieces})
    assert status == 201, (status, created)
    proposal = read("purchase-proposal")
    assert proposal["purchase_orders"] == [], proposal
    assert [(part["sku"], part["reason"]) for part in proposal["unresolved"]] == [(FRAME, "assembled")], proposal
    after = read("delivery-date-proposal")
    assert after["delivery_date"] == before["delivery_date"], (before, after)
    status, _, cancelled = sales(f"{ORDERS}/{order['id']}/cancellation",
                                 command(expected_revision=order["revision"], reason="Customer withdrew"))
    assert status == 200, (status, cancelled)


def frame_is_built_beforehand(order_id, machine_order, machines):
    """The company builds the frame the machine still needs, for the same order. The finished one is
    there for the machine, with its own product file to choose from."""
    def frame_line():
        status, _, coverage = inventory(f"/v1/inventory/sales-orders/{order_id}/stock-coverage")
        assert status == 200, (status, coverage)
        return next(line for line in coverage["lines"]
                    if line["sku"] == FRAME and line.get("assembly_order_id") == machine_order)
    before = frame_line()
    pieces = int(before["outstanding"]["value"])
    assert pieces >= 1, before
    status, _, frames = manufacturing(ASSEMBLY, {"id": str(uuid4()), "sales_order_id": order_id,
                                                 "line_id": before["line_id"], "quantity": each(pieces)})
    assert status == 201, (status, frames)
    assert frame_line()["in_assembly"] == each(pieces), frame_line()
    status, _, done = manufacturing(f"{ASSEMBLY}/{frames['id']}/completions", {
        "command_id": str(uuid4()), "quantity": each(pieces), "parts_later": True})
    assert status == 201, (status, done)
    after = frame_line()
    assert (after["reserved"], after["outstanding"]) == (
        each(int(before["reserved"]["value"]) + pieces), each(0)), (before, after)
    machine = str(uuid4())
    status, _, started = inventory(f"/v1/inventory/assembly-orders/{machine_order}/units",
                                   {"instance_id": machine}, subject=ASSEMBLER)
    assert status == 201, (status, started)
    technician = "synthetic-service-technician"
    status, _, wanted = inventory(f"/v1/inventory/instances/{machine}/parts-to-record", subject=technician)
    [offered] = [part for part in wanted["items"] if part["sku"] == FRAME]
    serial = done["completions"][0]["serial_numbers"][0]
    [unit] = [unit for unit in offered["units"] if unit["serial_number"] == serial]
    status, _, noted = inventory(f"/v1/inventory/instances/{machine}/changes", command(
        expected_revision=0, kind="assembly", reason="Frame fitted", installed=[{
            "article_id": offered["article_id"], "version_id": unit["version_id"], "quantity": each(1),
            "instance_id": unit["instance_id"]}]), subject=technician)
    assert status == 201, (status, noted)
    status, _, frame = inventory(f"/v1/inventory/instances/{unit['instance_id']}", subject=technician)
    assert (frame["state"], frame["installed_in_id"]) == ("installed", machine), frame


def own_subassembly_is_built(customer, frame, supplier):
    """A component the company builds itself waits for its assembly, not for a supplier to be chosen."""
    path = f"/v1/manufacturing/boms/{FRAME}/v1.0"
    if manufacturing(path)[0] == 404:
        status, _, bom = manufacturing("/v1/manufacturing/boms", {
            "sku": FRAME, "lines": [{"sku": SPARE, "pieces": 1}]})
        assert status == 201, (status, bom)
        assert manufacturing(f"/v1/manufacturing/boms/{FRAME}/draft/release",
                             {"expected_version": bom["version"]})[0] == 200
    facts = {"kind": frame["kind"], "sales_price": frame["sales_price"], "purchase_price": frame["purchase_price"]}
    short = stock(FRAME)["available"] // FRAMES_PER_MACHINE + 1
    order, _ = confirmed_order(customer, [{"sku": MACHINE, "quantity": each(short)}],
                               (date.today() + timedelta(days=20)).isoformat())
    [line] = order["lines"]
    eventually(lambda: in_coverage(order["id"]), "order reserved in Inventory")
    status, _, created = manufacturing(ASSEMBLY, {"id": str(uuid4()), "sales_order_id": order["id"],
                                                  "line_id": line["id"], "quantity": each(short)})
    assert status == 201, (status, created)

    def proposed():
        status, _, proposal = call(f"/v1/procurement/sales-orders/{order['id']}/purchase-proposal",
                                   subject="synthetic-workshop")
        assert status == 200, (status, proposal)
        bought = {row["sku"] for draft in proposal["purchase_orders"] for row in draft["lines"]}
        return FRAME in bought, {part["sku"]: part["reason"] for part in proposal["unresolved"]}.get(FRAME)
    # With a supplier the frame is bought complete, although it could be built.
    assert proposed() == (True, None), proposed()
    set_commercial(FRAME, **facts)
    assert proposed() == (False, "assembled"), proposed()
    frame_is_built_beforehand(order["id"], created["id"], short)
    pinned_subassembly_keeps_its_date(customer, facts, supplier)
    set_commercial(FRAME, **facts, preferred_supplier={"partner_id": supplier["id"], "lead_time_days": 7})
    status, _, cancelled = sales(f"{ORDERS}/{order['id']}/cancellation",
                                 command(expected_revision=order["revision"], reason="Customer withdrew"))
    assert status == 200, (status, cancelled)


def measured_part_is_bought_and_used(customer, supplier):
    """2.35 M of cable go into each lamp: needed, bought, received and used in metres."""
    def metres(value):
        return {"value": value, "unit": "M"}

    def in_metres(sku):
        status, _, article = inventory(f"/v1/inventory/article-stock?{urlencode({'sku': sku})}", subject=SHIPPER)
        assert status == 200, (status, article)
        [row] = article["warehouses"]
        return tuple(row[key] for key in ("in_stock", "available", "reserved"))

    lamp, cable = f"LAMP-{uuid4().hex[:8].upper()}", f"CABLE-{uuid4().hex[:8].upper()}"
    assert master("/v1/units:register", {"code": "M"}, subject=ADMIN)[0] in (201, 409)
    for sku, units in ((lamp, {}), (cable, {"units": {"stock": {"unit": "M", "increment": "0.001"}}})):
        status, _, article = master("/v1/articles:register", {"sku": sku, "name": "Synthetic part", **units},
                                    subject=ADMIN)
        assert status == 201, (status, article)
    set_commercial(lamp, kind="machine", sales_price={**eur("90"), "per": each(1)})
    set_commercial(cable, kind="bought_in_part", purchase_price={**eur("2"), "per": metres("1")},
                   preferred_supplier={"partner_id": supplier["id"], "lead_time_days": 3})
    # Sold by the piece it could never be reserved, so no quotation takes it.
    status, _, problem = sales("/v1/sales/quotations", {"id": str(uuid4()), "offer": {
        "customer_id": customer["id"], "lines": [
            {"sku": cable, "quantity": each(1), "unit_price": {**eur("3"), "per": each(1)}}]}})
    assert status == 422 and f"{cable} is counted in M" in problem["detail"], (status, problem)

    status, _, problem = manufacturing("/v1/manufacturing/boms", {"sku": lamp, "lines": [
        {"sku": cable, "pieces": 2}]})
    assert status == 422 and "counted in M" in str(problem), (status, problem)
    status, _, bom = manufacturing("/v1/manufacturing/boms", {"sku": lamp, "lines": [
        {"sku": cable, "quantity": metres("2.35")}]})
    assert status == 201, (status, bom)
    [line] = bom["lines"]
    assert line["quantity"] == metres("2.35") and "pieces" not in line, bom
    assert manufacturing(f"/v1/manufacturing/boms/{lamp}/draft/release", {"expected_version": bom["version"]})[0] == 200

    order, number = confirmed_order(customer, [{"sku": lamp, "quantity": each(2)}],
                                    (date.today() + timedelta(days=20)).isoformat())
    eventually(lambda: in_coverage(order["id"]), "order reserved in Inventory")
    assembly_id = str(uuid4())
    status, _, created = manufacturing(ASSEMBLY, {"id": assembly_id, "sales_order_id": order["id"],
                                                  "line_id": order["lines"][0]["id"], "quantity": each(2)})
    assert status == 201, (status, created)
    assert [(c["sku"], c["per_unit"], c["quantity"]) for c in created["components"]] == [
        (cable, metres("2.35"), metres("4.7"))], created
    completions = f"{ASSEMBLY}/{assembly_id}/completions"
    status, _, problem = manufacturing(completions, {"command_id": str(uuid4()), "quantity": each(1)})
    assert status == 409 and f"2.35 M {cable}" in problem["detail"], (status, problem)
    assert availability(order["id"])[cable]["missing"] == metres("4.7")

    status, _, drafted = call(f"/v1/procurement/sales-orders/{order['id']}/purchase-orders", command())
    assert status == 201 and drafted["unresolved"] == [], (status, drafted)
    [draft] = drafted["purchase_orders"]
    [bought] = draft["lines"]
    assert (bought["quantity"], bought["net"]) == (metres("4.7"), eur("9.40")), drafted
    purchase = draft["purchase_order_id"]
    status, _, issued = call(f"/v1/procurement/order-purchase-orders/{purchase}/issue", command(expected_revision=1))
    assert status == 200 and issued["state"] == "issued", (status, issued)
    eventually(lambda: in_inventory(purchase), "issued purchase order in Inventory")
    status, _, receipt = inventory(f"/v1/inventory/purchase-orders/{purchase}/receipts",
                                   command(lines=[{"line_id": bought["line_id"], "quantity": metres("4.7")}]))
    assert status == 201, (status, receipt)
    eventually(lambda: purchase_order(purchase, "received"), "cable received in Procurement")
    assert in_metres(cable) == (metres("4.7"), metres("0"), metres("4.7"))

    # One of two lamps leaves the cable of the other; the second uses it up.
    for state, left in (("open", "2.35"), ("completed", "0")):
        status, _, done = manufacturing(completions, {"command_id": str(uuid4()), "quantity": each(1)})
        assert status == 201 and done["state"] == state, (status, done)
        assert in_metres(cable) == (metres(left), metres("0"), metres(left)), left
    assert stock(lamp) == {"in_stock": 2, "available": 0, "reserved": 2}

    # The second was reported by mistake: its cable is back, the lamp is still to build.
    mistake = done["completions"][1]["command_id"]
    back = {"command_id": str(uuid4()), "completion_id": mistake, "quantity": each(1), "reason": "Counted twice"}
    take_backs = f"{ASSEMBLY}/{assembly_id}/take-backs"
    status, _, taken = manufacturing(take_backs, back)
    assert status == 201 and (taken["state"], taken["completed"], taken["open"]) == ("open", each(1), each(1)), taken
    assert len(taken["completions"]) == 2 and taken["take_backs"][0]["reason"] == "Counted twice", taken
    assert manufacturing(take_backs, back)[::2] == (200, taken)
    assert in_metres(cable) == (metres("2.35"), metres("0"), metres("2.35"))
    assert stock(lamp) == {"in_stock": 1, "available": 0, "reserved": 1}
    status, _, problem = manufacturing(take_backs, {**back, "command_id": str(uuid4())})
    assert status == 409 and problem["pieces_left"] == each(0), problem
    status, _, problem = manufacturing(take_backs, {**back, "reason": "Another"})
    assert status == 409 and problem["reason"] == "command_reused", problem
    status, _, done = manufacturing(completions, {"command_id": str(uuid4()), "quantity": each(1)})
    assert status == 201 and done["state"] == "completed", done
    assert in_metres(cable) == (metres("0"), metres("0"), metres("0"))
    assert stock(lamp) == {"in_stock": 2, "available": 0, "reserved": 2}
    print(f"Measured part passed: {number} needed 4.7 M of {cable}, bought, received and used")


def main():
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Run the assembly scenario against a fresh, explicitly named test stack")
    wait_until_ready(MANUFACTURING)

    # 1. Master data: the machine is built here, so it has no supplier; every machine gets a serial
    # number. Its parts and the spare part are bought from their preferred suppliers.
    partners, articles = load_data_set()
    customer = partner(pick(partners, "customer"))
    frames = partner(pick(partners, "supplier", "structural"))
    drives = partner(pick(partners, "supplier", "drive"))
    machine, spare = articles[MACHINE], articles[SPARE]
    set_commercial(MACHINE, kind=machine["kind"], sales_price=machine["sales_price"],
                   purchase_price=machine["purchase_price"], serial_numbered=True)
    # Frames have numbers of their own, filters come in lots.
    for sku, supplier, days, kept in ((FILTER, drives, 3, {"lot_tracked": True}),
                                      (FRAME, frames, 7, {"serial_numbered": True}), (SPARE, drives, 7, {})):
        article = articles[sku]
        set_commercial(sku, kind=article["kind"], sales_price=article["sales_price"],
                       purchase_price=article["purchase_price"],
                       preferred_supplier={"partner_id": supplier["id"], "lead_time_days": days}, **kept)
    bom = released_bom()
    assert [(line["sku"], line["pieces"]) for line in bom["lines"]] == [
        (FILTER, FILTERS_PER_MACHINE), (FRAME, FRAMES_PER_MACHINE)], bom
    start = {sku: stock(sku) for sku in (MACHINE, FILTER, FRAME)}
    assert start[MACHINE]["available"] == 0, start

    # 2. Quotation for two machines and one spare part; accepted and confirmed as an order.
    due = (date.today() + timedelta(days=10)).isoformat()
    order, order_number = confirmed_order(customer, [
        {"sku": MACHINE, "quantity": each(2)}, {"sku": SPARE, "quantity": each(1)}], due)
    order_id = order["id"]
    machine_line, spare_line = (line["id"] for line in order["lines"])

    def reserved():
        status, _, body = call(f"/v1/procurement/sales-orders/{order_id}/availability")
        found = {part["sku"]: part for part in body["parts"]} if status == 200 else {}
        return found if {MACHINE, SPARE} <= set(found) else None
    before = eventually(reserved, "order reserved in Inventory")
    # Without an assembly order the machine would be bought.
    assert before[MACHINE]["missing"] == each(2) and before[MACHINE]["in_assembly"] == each(0), before

    # 3. The assembly order: only the line whose article has a released BOM, at most what is open.
    def assemble(line, quantity, id=None, subject=ASSEMBLER):
        body = {"id": id or str(uuid4()), "sales_order_id": order_id, "line_id": line, "quantity": each(quantity)}
        return manufacturing(ASSEMBLY, body, subject=subject)

    # Until the company switches assembly on, the machine is bought like any article.
    switch_assembly(False)
    status, _, answer = manufacturing(f"/v1/manufacturing/assemblable-articles?{urlencode({'skus': MACHINE})}")
    assert status == 200 and answer["items"] == [{"sku": MACHINE, "assemblable": False, "revisions": []}], answer
    status, _, problem = assemble(machine_line, 2)
    assert status == 409 and problem["code"] == "assembly_off", (status, problem)
    switch_assembly(True)
    status, _, answer = manufacturing(f"/v1/manufacturing/assemblable-articles?{urlencode({'skus': f'{MACHINE},{SPARE},{MACHINE}'})}")
    assert status == 200 and answer["items"] == [
        {"sku": MACHINE, "assemblable": True, "revisions": ["v1.0"]},
        {"sku": SPARE, "assemblable": False, "revisions": []}], answer
    status, _, problem = assemble(spare_line, 1)
    assert status == 422 and problem["code"] == "no_released_bom" and SPARE in problem["detail"], problem
    assert assemble(machine_line, 2, subject=SELLER)[0] == 403
    status, _, problem = assemble(machine_line, 3)
    assert status == 409 and is_problem(problem, 409) and "2 pieces left" in problem["detail"], problem
    assert problem["code"] == "inventory_refused" and problem["pieces_left"] == each(2), problem
    assembly_id = str(uuid4())
    status, _, created = assemble(machine_line, 2, assembly_id)
    assert status == 201, (status, created)
    number = created["assembly_order_number"]
    assert created["sales_order_number"] == order_number, created
    assert number.startswith("AO-") and created["state"] == "open" and created["bom_revision"] == "v1.0", created
    assert isinstance(created["article_name"], str) and created["article_name"].strip(), created
    assert (created["quantity"], created["completed"], created["open"]) == (each(2), each(0), each(2)), created
    assert [(c["sku"], c["per_unit"], c["quantity"]) for c in created["components"]] == [
        (FILTER, each(4), each(8)), (FRAME, each(1), each(2))], created
    # A retry with the same ID changes nothing; a second order for the same pieces is refused.
    status, _, replayed = assemble(machine_line, 2, assembly_id)
    assert (status, replayed) == (200, created), (status, replayed)
    status, _, problem = assemble(machine_line, 1)
    assert status == 409 and "0 pieces left" in problem["detail"] and problem["pieces_left"] == each(0), problem
    status, _, listed = manufacturing(f"{ASSEMBLY}?{urlencode({'number': number.removeprefix('AO-')})}")
    assert status == 200 and listed["items"] == [{**created, "buildable": 0}], listed
    status, _, listed = manufacturing(f"{ASSEMBLY}?{urlencode({'sales_order_id': order_id, 'state': 'open'})}")
    assert status == 200 and [item["id"] for item in listed["items"]] == [assembly_id], listed
    # What to build next: the open orders by delivery date, found by the article's name.
    due_first = {"state": "open", "sort": "delivery_date", "q": created["article_name"][:6].lower()}
    status, _, listed = manufacturing(f"{ASSEMBLY}?{urlencode(due_first)}")
    [own] = [item for item in listed["items"] if item["id"] == assembly_id]
    assert status == 200 and own["buildable"] == 0 and own["delivery_date"] == due, own
    dates = [item.get("delivery_date", "9999") for item in listed["items"]]
    assert dates == sorted(dates) and not listed["truncated"], listed
    assert manufacturing(f"{ASSEMBLY}?sort=delivery_date")[0] == 400

    # 4. What is missing: the machine is assembled, not bought; its parts are needed for the order.
    components = [line["sku"] for line in in_coverage(order_id) if line.get("assembly_order_id")]
    assert components == [FILTER, FRAME], components
    parts = availability(order_id)
    assert parts[MACHINE]["in_assembly"] == each(2) and parts[MACHINE]["missing"] == each(0), parts
    filters_missing = max(0, 8 - start[FILTER]["available"])
    frames_missing = max(0, 2 - start[FRAME]["available"])
    # The scenario receives the frames one by one; the stack holds none of them before.
    assert frames_missing == 2, start
    assert parts[FILTER]["needed"] == each(8) and parts[FILTER]["missing"] == each(filters_missing), parts
    assert parts[FRAME]["needed"] == each(2) and parts[FRAME]["missing"] == each(frames_missing), parts
    assert stock(FILTER) == moved(start[FILTER], available=-(8 - filters_missing), reserved=8 - filters_missing)

    # Nothing can be finished before the parts are there; nothing is booked.
    completions = f"{ASSEMBLY}/{assembly_id}/completions"
    status, _, problem = manufacturing(completions, {"command_id": str(uuid4()), "quantity": each(1)})
    assert status == 409 and "Not enough components" in problem["detail"] and f"1 {FRAME}" in problem["detail"], problem
    assert {"sku": FRAME, "quantity": each(1)} in problem["missing"], problem
    assert stock(FILTER) == moved(start[FILTER], available=-(8 - filters_missing), reserved=8 - filters_missing)

    # 5. The buyer orders the missing parts from their preferred suppliers.
    status, _, drafted = call(f"/v1/procurement/sales-orders/{order_id}/purchase-orders", command())
    assert status == 201 and drafted["unresolved"] == [], drafted
    lines = {line["sku"]: (draft, line) for draft in drafted["purchase_orders"] for line in draft["lines"]}
    assert MACHINE not in lines, drafted
    assert lines[FRAME][1]["quantity"] == each(frames_missing) and lines[FRAME][0]["supplier"]["id"] == frames["id"]
    if filters_missing:
        assert lines[FILTER][1]["quantity"] == each(filters_missing), drafted
    for draft in drafted["purchase_orders"]:
        status, _, issued = call(f"/v1/procurement/order-purchase-orders/{draft['purchase_order_id']}/issue",
                                 command(expected_revision=1))
        assert status == 200 and issued["state"] == "issued", issued
    assert all(part["missing"] == each(0) for part in availability(order_id).values())

    # 5b. The frame supplier confirms two days late. The date is entered once, on the purchase
    # order; the order is at risk because the assembly can only start when the frame is there.
    frame_po = lines[FRAME][0]
    late_part_held_up(order_id, order_number, frame_po["purchase_order_id"], assembly_id, number, due)

    # 6. Goods receipt: all filters and the spare part, but only one frame for now.
    def receive(draft, quantities):
        eventually(lambda: in_inventory(draft["purchase_order_id"]), "issued purchase order in Inventory")
        received = [{"line_id": line["line_id"], "quantity": each(quantities[line["sku"]]),
                     **({"lot": "LOT-7"} if line["sku"] == FILTER else {})}
                    for line in draft["lines"] if quantities.get(line["sku"])]
        status, _, receipt = inventory(f"/v1/inventory/purchase-orders/{draft['purchase_order_id']}/receipts",
                                       command(lines=received))
        assert status == 201, (status, receipt)
        assert {(row["sku"], row["sales_order_id"]) for row in receipt["allocations"]} == {
            (sku, order_id) for sku, quantity in quantities.items() if quantity}, receipt
        return receipt

    for draft in drafted["purchase_orders"]:
        if draft is not frame_po:
            receive(draft, {line["sku"]: int(line["quantity"]["value"]) for line in draft["lines"]})
    receive(frame_po, {FRAME: 1})
    eventually(lambda: purchase_order(frame_po["purchase_order_id"], "partly_received"), "one frame received")
    filters, frames_now = stock(FILTER), stock(FRAME)
    assert filters == moved(start[FILTER], in_stock=filters_missing, available=-(8 - filters_missing), reserved=8)
    assert frames_now["reserved"] == 1, frames_now
    status, _, view = inventory(f"/v1/inventory/assembly-orders/{assembly_id}", subject=ASSEMBLER)
    assert status == 200, (status, view)
    assert [(c["sku"], c["needed"], c["reserved"], c["outstanding"], c["consumed"]) for c in view["components"]] == [
        (FILTER, each(8), each(8), each(0), each(0)), (FRAME, each(2), each(1), each(1), each(0))], view
    assert view["serial_numbered"] is True and view["units"] == [], view

    # 6b. The product file starts with the assembly, and what is built in is written down meanwhile.
    units = f"/v1/inventory/assembly-orders/{assembly_id}/units"
    unit_id = str(uuid4())
    status, _, started = inventory(units, {"instance_id": unit_id}, subject=ASSEMBLER)
    assert status == 201 and [unit["finished"] for unit in started["units"]] == [False], (status, started)
    started_serial = started["units"][0]["serial_number"]
    assert inventory(units, {"instance_id": unit_id}, subject=ASSEMBLER)[0] == 200
    technician = "synthetic-service-technician"
    file = f"/v1/inventory/instances/{unit_id}"
    status, _, wanted = inventory(f"{file}/parts-to-record", subject=technician)
    asked = {item["sku"]: item for item in wanted["items"]}
    assert status == 200 and set(asked) == {FILTER, FRAME}, (status, wanted)
    assert (asked[FRAME]["serial_numbered"], asked[FILTER]["lot_tracked"], asked[FILTER]["lots"]) == (
        True, True, ["LOT-7"]), asked
    parts = [{**{key: asked[sku][key] for key in ("article_id", "version_id")}, "quantity": each(pieces), **number}
             for sku, pieces, number in ((FRAME, 1, {"serial_number": "FR-1"}), (FILTER, 4, {"lot": "LOT-7"}))]
    status, _, noted = inventory(f"{file}/changes", command(
        expected_revision=0, kind="assembly", reason="Built in", installed=parts), subject=technician)
    assert status == 201, (status, noted)

    # 7. Partial completion: one machine. Two would need a second frame.
    status, _, problem = manufacturing(completions, {"command_id": str(uuid4()), "quantity": each(2)})
    assert status == 409 and f"missing 1 {FRAME}" in problem["detail"], problem
    assert stock(FILTER) == filters and stock(FRAME) == frames_now
    first = {"command_id": str(uuid4()), "quantity": each(1)}
    assert manufacturing(completions, first, subject=SHIPPER)[0] == 403
    status, _, done = manufacturing(completions, first)
    assert status == 201 and done["completed"] == each(1) and done["open"] == each(1), done
    [completion] = done["completions"]
    [first_serial] = completion["serial_numbers"]
    assert first_serial.startswith(f"{MACHINE}-") and first_serial == started_serial, completion
    after_first = {sku: stock(sku) for sku in (MACHINE, FILTER, FRAME)}
    assert after_first[FILTER] == moved(filters, in_stock=-4, reserved=-4), after_first
    assert after_first[FRAME] == moved(frames_now, in_stock=-1, reserved=-1), after_first
    assert after_first[MACHINE] == moved(start[MACHINE], in_stock=1, reserved=1), after_first
    # The same report again books nothing; the same command with other facts is refused.
    status, _, again = manufacturing(completions, first)
    assert status == 200 and again == done, (status, again)
    assert {sku: stock(sku) for sku in (MACHINE, FILTER, FRAME)} == after_first
    assert manufacturing(completions, {**first, "quantity": each(2)})[0] == 409
    status, _, ready = inventory(f"/v1/inventory/sales-orders/{order_id}/shipments", subject=SHIPPER)
    assert status == 200, (status, ready)
    line = next(line for line in ready["lines"] if line["line_id"] == machine_line)
    assert (line["ready"], line["outstanding"], line["serial_numbers"]) == (each(1), each(1), [first_serial]), line

    # 8. The second frame arrives; the second machine is finished with the serial number on its plate.
    receive(frame_po, {FRAME: 1})
    second_serial = f"VIC-{uuid4().hex[:8].upper()}"
    second = {"command_id": str(uuid4()), "quantity": each(1), "serial_numbers": [second_serial]}
    status, _, done = manufacturing(completions, second)
    assert status == 201 and done["state"] == "completed" and done["open"] == each(0), done
    assert done["completions"][1]["serial_numbers"] == [second_serial], done
    status, _, problem = manufacturing(completions, {"command_id": str(uuid4()), "quantity": each(1)})
    assert status == 409 and problem["code"] == "over_completion", problem
    final = {sku: stock(sku) for sku in (MACHINE, FILTER, FRAME)}
    assert final[MACHINE] == moved(start[MACHINE], in_stock=2, reserved=2), final
    assert final[FILTER] == moved(start[FILTER], in_stock=filters_missing - 8, available=-(8 - filters_missing)), final
    assert final[FRAME] == moved(start[FRAME], in_stock=frames_missing - 2, available=-(2 - frames_missing)), final
    status, _, listed = manufacturing(f"{ASSEMBLY}?{urlencode({'sales_order_id': order_id, 'state': 'completed'})}")
    assert status == 200 and [item["id"] for item in listed["items"]] == [assembly_id], listed

    # 9. Shipment with the serial numbers Inventory proposes: nobody types them again.
    status, _, ready = inventory(f"/v1/inventory/sales-orders/{order_id}/shipments", subject=SHIPPER)
    lines_ready = {line["line_id"]: line for line in ready["lines"]}
    assert lines_ready[machine_line]["serial_numbers"] == [first_serial, second_serial], ready
    shipment_id = str(uuid4())
    shipment = {"command_id": shipment_id, "lines": [
        {"line_id": machine_line, "quantity": each(2),
         "serial_numbers": lines_ready[machine_line]["serial_numbers"]},
        {"line_id": spare_line, "quantity": each(1)}]}
    status, _, shipped = inventory(f"/v1/inventory/sales-orders/{order_id}/shipments", shipment, subject=SHIPPER)
    assert status == 201 and shipped["delivery_note_number"].startswith("DN-"), (status, shipped)
    assert stock(MACHINE) == start[MACHINE], stock(MACHINE)
    # The machine takes its file along: what was built in is what was delivered.
    status, _, history = inventory(f"{file}/changes", subject=technician)
    assert status == 200 and history["delivered_components"] == history["current_components"] == parts, history
    status, _, unit = inventory(file, subject=technician)
    assert (unit["serial_number"], unit["shipment_id"], unit["assembly_order_id"]) == (
        first_serial, shipment_id, assembly_id), unit
    sold = eventually(lambda: sales_order(order_id, "shipped", 1), "shipment in Sales")

    # What the material cost: the machines count with the components they consumed, each part at
    # the price agreed for this order.
    status, _, cost = call(f"/v1/procurement/sales-orders/{order_id}/material-cost")
    assert status == 200, (status, cost)
    parts = {part["sku"]: part for part in cost["parts"]}
    assert {sku: part["quantity"] for sku, part in parts.items() if part["state"] == "used"} == {
        FILTER: each(8), FRAME: each(2), SPARE: each(1)}, cost
    assert parts[FRAME]["unit_price"] == lines[FRAME][1]["unit_price"], cost
    assert parts[FRAME]["purchase_order"]["id"] == frame_po["purchase_order_id"], cost
    assert cost["used_total"] == eur(cents(sum(Decimal(part["net"]["amount"]) for part in cost["parts"]))), cost
    # Nothing was calculated for it: Sales has the material as its only cost, and with everything
    # shipped the margin.
    status, _, costs = sales(f"{ORDERS}/{order_id}/costs", subject="synthetic-writer")
    assert status == 200 and costs["complete"] and "planned" not in costs, (status, costs)
    assert costs["so_far"]["material"] == costs["so_far"]["cost"] == cost["used_total"], costs
    margin = Decimal(costs["net"]["amount"]) - Decimal(cost["used_total"]["amount"])
    assert costs["so_far"]["margin"] == eur(cents(margin)), costs
    assert sales(f"{ORDERS}/{order_id}/costs")[0] == 403

    # 10. The invoice bills two machines and the spare part.
    issue = command(expected_revision=sold["revision"], shipment_ids=[shipment_id],
                    vat_rates=[{"line_id": line, "percent": "19"} for line in (machine_line, spare_line)])
    status, _, invoice = sales(f"{ORDERS}/{order_id}/invoices", issue)
    assert status == 201 and invoice["final_invoice"], (status, invoice)
    net = 2 * Decimal(machine["sales_price"]["amount"]) + Decimal(spare["sales_price"]["amount"])
    assert invoice["net"] == eur(cents(net)), invoice
    cancelled_order_releases_its_assembly(customer)
    fewer_pieces_are_built(customer)
    needs_of_the_next_machine()
    own_subassembly_is_built(customer, articles[FRAME], frames)
    measured_part_is_bought_and_used(customer, drives)
    print(f"Assembly to order passed: {order_number} → {number} (2 × {MACHINE}, components bought and"
          f" received, completed 1 + 1) → {shipped['delivery_note_number']} → {invoice['invoice_number']}")


if __name__ == "__main__":
    main()
