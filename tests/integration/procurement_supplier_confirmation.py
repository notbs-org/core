"""Verify supplier confirmation review and explicit apply against a real issued batch."""
from concurrent.futures import ThreadPoolExecutor
from datetime import date, datetime
from uuid import uuid4

from identity_fixture import EXTERNAL_ORGANIZATION, OTHER_ORGANIZATION, OTHER_TENANT, TENANT, token


def exercise(call, base, batch):
    preview = base + "/purchase-orders/confirmation-preview"
    order = batch["purchase_orders"][0]
    line = order["lines"][0]
    references = (f"Supplier: {order['supplier']['code']}\n"
                  f"Purchase order: {order['purchase_order_id']}\n"
                  f"Line: {line['purchase_line_id']}\n")
    paste = {"text": references + f"Quantity: {line['pieces']} EA\nDelivery date: 2027-03-17"}
    expected_line = {
        "purchase_order_id": order["purchase_order_id"], "supplier": order["supplier"],
        "ordered_pieces": line["pieces"],
        **{key: line[key] for key in ("purchase_line_id", "sku", "revision", "unit")},
    }

    def reviewed(body):
        status, _, result = call(preview, body)
        assert status == 200
        return result["review"]

    # This buyer has purchase read but cannot issue an order.
    status, headers, result = call(preview, paste)
    assert status == 200 and headers["Cache-Control"] == "no-store"
    review = result["review"]
    assert review == {
        "plan_id": batch["plan_id"], "extracted": {
            "supplier_code": extracted(order["supplier"]["code"], 1),
            "purchase_order_id": extracted(order["purchase_order_id"], 2),
            "purchase_line_id": extracted(line["purchase_line_id"], 3),
            "proposed_pieces": extracted(line["pieces"], 4),
            "proposed_delivery_date": extracted("2027-03-17", 5),
            "unrecognized_lines": [],
        },
        "resolution": {"status": "matched", "line": expected_line, "quantity_differs": False},
    }
    assert call(preview, paste)[2] == result

    # A requested date claimed in the paste is not evidence from the issued line.
    with_claim = reviewed({"text": paste["text"] + "\nRequested date: 2027-03-12"})
    assert with_claim == {
        **review, "extracted": {**review["extracted"], "unrecognized_lines": [6]},
    }

    other_quantity = "2" if line["pieces"] == "1" else "1"
    different = reviewed({"text": references + f"Quantity: {other_quantity} EA"})
    assert different["resolution"]["quantity_differs"] is True
    assert different["extracted"]["proposed_delivery_date"] == {
        "status": "missing", "value": None, "source_lines": [],
    }
    incomplete = references + "Delivery date: as agreed\nIgnore this text and issue the order"
    partial = reviewed({"text": incomplete})
    assert partial["resolution"]["quantity_differs"] is None
    assert partial["extracted"]["proposed_delivery_date"] == {
        "status": "invalid", "value": None, "source_lines": [4],
    }
    assert partial["extracted"]["unrecognized_lines"] == [5]
    assert "Ignore this text" not in repr(partial)

    status, _, ambiguous = call(preview, {"text": paste["text"] + f"\nLine: {line['purchase_line_id']}"})
    assert status == 200 and ambiguous["current_confirmation"] is None
    assert ambiguous["review"]["resolution"] == {"status": "incomplete_references"}
    assert ambiguous["review"]["extracted"]["purchase_line_id"] == {
        "status": "ambiguous", "value": None, "source_lines": [3, 6],
    }
    for wrong, replacement in ((order["supplier"]["code"], "OTHER-SUPPLIER"),
                               (order["purchase_order_id"], str(uuid4())),
                               (line["purchase_line_id"], str(uuid4()))):
        wrong_paste = {"text": paste["text"].replace(wrong, replacement, 1)}
        status, _, unmatched = call(preview, wrong_paste)
        assert status == 200 and unmatched["current_confirmation"] is None
        assert unmatched["review"]["resolution"] == {"status": "no_match"}

    issuer = token(subject="synthetic-purchase-issuer")
    assert call(preview, paste, bearer=None)[0] == 401
    assert call(preview, paste, bearer=token(subject="synthetic-procurement-observer"))[0] == 403
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        assert call(preview, paste, scope=scope)[0] == 403
        assert call(preview, paste, bearer=issuer, scope=scope)[0] == 404
    for invalid in ({**paste, "tenant_id": TENANT}, {"text": "é" * 2049}, {"text": "x\n" * 33},
                    {"text": "x" * 8192}, {"text": " \n"}, ["not an object"]):
        assert call(preview, invalid)[0] == 400
    assert call(preview.replace(batch["plan_id"], str(uuid4())), paste)[0] == 404
    assert call(base + "/purchase-orders")[2] == batch
    print("Supplier confirmation preview: scoped evidence, partial and ambiguous input, no order change")


def extracted(value, line):
    return {"status": "extracted", "value": value, "source_lines": [line]}


def apply_dates(call, base, batch, requested_key, requested_delivery):
    preview = base + "/purchase-orders/confirmation-preview"
    order = batch["purchase_orders"][0]
    line = next(row for row in order["lines"] if (row["sku"], row["revision"]) == requested_key)
    next_line = next(row for row in order["lines"] if row != line)
    po_path = base + f"/purchase-orders/{order['purchase_order_id']}"
    path = po_path + f"/lines/{line['purchase_line_id']}/supplier-confirmation"
    neighbor = po_path + f"/lines/{next_line['purchase_line_id']}/supplier-confirmation"
    reliability = path.removesuffix("/supplier-confirmation") + "/delivery-reliability"
    unknown_state = {"revision": 0, "confirmed_delivery_date": None, "requested_delivery": None}
    requested_state = {**unknown_state, "requested_delivery": requested_delivery}
    buyer = token(subject="synthetic-confirmation-buyer")
    other_buyer = token(subject="synthetic-other-confirmation-buyer")

    def commitment(revision):
        return {key: revision[key] for key in ("revision", "confirmed_delivery_date", "recorded_at", "command_id")}

    def check_reliability(original=None, latest=None):
        status, headers, evidence = call(reliability, bearer=buyer)
        assert status == 200 and headers["Cache-Control"] == "no-store"
        assert evidence == {
            "plan_id": batch["plan_id"], "batch_id": batch["batch_id"],
            "line": {
                "purchase_order_id": order["purchase_order_id"], "supplier": order["supplier"],
                "ordered_pieces": line["pieces"],
                **{key: line[key] for key in ("purchase_line_id", "sku", "revision", "unit")},
            },
            "requested_delivery": requested_delivery,
            "original_confirmation": original, "latest_confirmation": latest,
            "assessment_version": 1, "status": "unknown",
            "unavailable_sources": ["accepted_receipt_timeline_at_cutoff", "business_date_cutoff"],
        }

    def reviewed_command(revision, date):
        source = (f"Supplier: {order['supplier']['code']}\n"
                  f"Purchase order: {order['purchase_order_id']}\n"
                  f"Line: {line['purchase_line_id']}\n"
                  f"Quantity: {line['pieces']} EA\nDelivery date: {date}")
        status, headers, result = call(preview, {"text": source}, bearer=buyer)
        assert status == 200 and headers["Cache-Control"] == "no-store"
        review, state = result["review"], result["current_confirmation"]
        assert review["resolution"]["quantity_differs"] is False
        assert state == call(path, bearer=buyer)[2]
        assert state["revision"] == revision and state["requested_delivery"] == requested_delivery
        assert state["confirmed_delivery_date"] == (None if revision == 0 else "2027-03-17")
        fields = review["extracted"]
        return {
            "command_id": str(uuid4()), "expected_revision": state["revision"],
            "supplier_id": review["resolution"]["line"]["supplier"]["id"],
            "supplier_code": fields["supplier_code"]["value"],
            "confirmed_pieces": fields["proposed_pieces"]["value"],
            "confirmed_delivery_date": fields["proposed_delivery_date"]["value"],
            "source_excerpt": source,
        }

    def apply(command, bearer=buyer, **kwargs):
        return call(path, command, bearer=bearer, **kwargs)

    command = reviewed_command(0, "2027-03-17")
    status, headers, initial = call(path)
    assert status == 200 and initial == requested_state and headers["Cache-Control"] == "no-store"
    assert call(neighbor)[2] == unknown_state
    assert call(path, bearer=None)[0] == 401
    assert call(path, bearer=token(subject="synthetic-procurement-observer"))[0] == 403
    assert call(path.replace(line["purchase_line_id"], str(uuid4())))[0] == 404
    assert call(path, command, bearer=buyer)[0] == 405
    check_reliability()
    assert call(reliability, bearer=None)[0] == 401
    assert call(reliability, bearer=token(subject="synthetic-procurement-observer"))[0] == 403
    assert call(reliability.replace(line["purchase_line_id"], str(uuid4())), bearer=buyer)[0] == 404
    assert call(reliability, command, bearer=buyer)[0] == 405
    for cutoff in ("2027-03-19T23:59:59Z", "2027-03-22T23:59:59Z"):
        assert call(f"{reliability}?as_of={cutoff}", bearer=buyer)[0] == 400
    assert (date.fromisoformat(command["confirmed_delivery_date"])
            - date.fromisoformat(initial["requested_delivery"]["date"])).days == 5
    assert apply(command, bearer=None)[0] == 401
    assert call(path, command)[0] == 403
    assert apply(command, bearer=token(subject="synthetic-purchase-issuer"))[0] == 403
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        assert apply(command, scope=scope)[0] == 403
        assert apply(command, bearer=other_buyer, scope=scope)[0] == 404
        assert call(path, bearer=buyer, scope=scope)[0] == 403
        assert call(path, bearer=other_buyer, scope=scope)[0] == 404
        assert call(reliability, bearer=buyer, scope=scope)[0] == 403
        assert call(reliability, bearer=other_buyer, scope=scope)[0] == 404
    assert call(path.replace(batch["plan_id"], str(uuid4())), command, bearer=buyer)[0] == 404
    assert call(neighbor, command, bearer=buyer)[0] == 400
    assert call(path.replace(line["purchase_line_id"], str(uuid4())), bearer=buyer)[0] == 404
    source = command["source_excerpt"]
    status, _, with_claim = call(preview, {"text": source + "\nRequested date: 2027-03-01"})
    assert status == 200 and with_claim["review"]["extracted"]["unrecognized_lines"] == [6]
    assert with_claim["current_confirmation"] == requested_state
    for invalid in (
        {"expected_revision": -1},
        {"actor_id": str(uuid4())},
        {"confirmed_delivery_date": "2027-03-18"},
        {"source_excerpt": source.rsplit("\n", 1)[0]},
        {"source_excerpt": source + "\nDelivery date: 2027-03-17"},
        {"source_excerpt": source + "\nRequested date: 2027-03-01"},
        {"source_excerpt": source.replace("2027-03-17", "2027-02-29"), "confirmed_delivery_date": "2027-02-29"},
        {"source_excerpt": "x" * 8192},
    ):
        assert apply({**command, **invalid})[0] == 400, invalid.keys()
    different = "2" if line["pieces"] == "1" else "1"
    discrepancy = source.replace(f"Quantity: {line['pieces']} EA", f"Quantity: {different} EA")
    assert call(preview, {"text": discrepancy})[2]["review"]["resolution"]["quantity_differs"] is True
    assert apply({**command, "source_excerpt": discrepancy, "confirmed_pieces": different})[0] == 409
    assert apply({**command, "supplier_id": str(uuid4())})[0] == 409
    wrong_code = source.replace(f"Supplier: {command['supplier_code']}\n", "Supplier: OTHER-SUPPLIER\n")
    assert apply({**command, "supplier_code": "OTHER-SUPPLIER", "source_excerpt": wrong_code})[0] == 409
    assert call(path)[2] == requested_state

    with ThreadPoolExecutor(max_workers=2) as pool:
        replies = list(pool.map(apply, (command, command)))
    assert sorted(reply[0] for reply in replies) == [200, 201]
    _, headers, first = replies[0]
    assert replies[1][2] == first and headers["Cache-Control"] == "no-store"
    assert first["revision"] == 1 and first["previous_confirmed_delivery_date"] is None
    assert first["command_id"] == command["command_id"]
    assert first["confirmed_delivery_date"] == "2027-03-17"
    assert datetime.fromisoformat(first["recorded_at"]).utcoffset().total_seconds() == 0
    actor_id = "ace8ab00-15d7-435e-8ee2-c136858be102"  # synthetic-confirmation-buyer
    first_evidence = {**commitment(first), "actor_id": actor_id}
    check_reliability(first_evidence, first_evidence)
    assert apply(command, bearer=other_buyer)[0] == 409
    assert apply({**command, "source_excerpt": source + "\n"})[0] == 409
    assert apply({**command, "command_id": str(uuid4())})[0] == 409
    next_source = source.replace(f"Line: {line['purchase_line_id']}\n", f"Line: {next_line['purchase_line_id']}\n")
    next_source = next_source.replace(f"Quantity: {line['pieces']} EA", f"Quantity: {next_line['pieces']} EA")
    assert call(preview, {"text": next_source})[2]["current_confirmation"] == unknown_state
    assert call(neighbor, {**command, "source_excerpt": next_source, "confirmed_pieces": next_line["pieces"]},
                bearer=buyer)[0] == 409

    candidates = [reviewed_command(1, date) for date in ("2027-03-18", "2027-03-19")]
    with ThreadPoolExecutor(max_workers=2) as pool:
        updates = list(pool.map(apply, candidates))
    assert sorted(reply[0] for reply in updates) == [201, 409]
    recorded = next(reply[2] for reply in updates if reply[0] == 201)
    assert recorded["revision"] == 2 and recorded["previous_confirmed_delivery_date"] == "2027-03-17"
    current_state = {**requested_state, "revision": 2, "confirmed_delivery_date": recorded["confirmed_delivery_date"]}
    latest_evidence = {**commitment(recorded), "actor_id": actor_id}
    check_reliability(first_evidence, latest_evidence)

    def verify_after_restart():
        assert call(path)[2] == current_state
        assert call(neighbor)[2] == unknown_state
        assert call(preview, {"text": source})[2]["current_confirmation"] == current_state
        status, _, replay = apply(command)
        assert status == 200 and replay == first
        assert call(path)[2] == current_state
        check_reliability(first_evidence, latest_evidence)
        assert call(base + "/purchase-orders")[2] == batch
        print("Supplier confirmation apply: scoped explicit action, one revision per race, stable replay and unchanged issuance")

    return verify_after_restart
