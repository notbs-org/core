"""Prove exact editable draft terms without supplier commitments."""
from concurrent.futures import ThreadPoolExecutor
from copy import deepcopy
from decimal import Decimal
import json
import os
from uuid import uuid4

from identity_fixture import ACTOR, EXTERNAL_ORGANIZATION, ORGANIZATION, OTHER_ORGANIZATION, OTHER_TENANT, TENANT, token
from procurement_handoff import COMPOSE, PROCUREMENT, manage
from smoke import mongo_eval, request, wait_until_ready


PRICES = {"NM-ENDPLATE": "30.10", "NM-MOTOR": "149.95", "NM-SPINDLE": "45.20",
          "NM-RAIL": "12.00", "NM-SENSOR": "7.35"}
REQUESTED_DATE = "2027-03-12"


def exercise(proposal, planned_quotes):
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Purchase terms tests require an isolated, named Compose project")
    path = f"/v1/procurement/proposals/by-plan/{proposal['plan_id']}/terms"
    v2_path = path.replace("/v1/", "/v2/", 1)
    observer = token(subject="synthetic-procurement-observer")

    def terms(command=None, **kwargs):
        data = json.dumps(command).encode() if command is not None else None
        return request(path, data, origin=PROCUREMENT, timeout=11, **kwargs)

    def reviewed(query="", **kwargs):
        return request(v2_path + query, origin=PROCUREMENT, timeout=11, **kwargs)

    def check_review(snapshot, evidence=None):
        status, headers, body = reviewed(f"?expected_revision={snapshot['revision']}", bearer=observer)
        assert status == 200 and headers["Cache-Control"] == "no-store"
        assert body == {**snapshot, "lines": [
            {**line, "requested_delivery": evidence if (line["sku"], line["revision"]) == target_key else None}
            for line in snapshot["lines"]
        ]}
        return body

    assert terms()[0] == 404
    assert terms(bearer=None)[0] == 401
    assert reviewed()[0] == 404
    assert reviewed(bearer=None)[0] == 401
    status, _, partners = request("/v1/partners?role=supplier")
    assert status == 200
    suppliers = {row["code"]: row for row in partners["items"]}
    supplier = suppliers["SUP-VECTORDRIVE"]
    command = {"command_id": str(uuid4()), "expected_revision": 0, "lines": [
        {"sku": row["sku"], "revision": row["revision"],
         "supplier_id": supplier["id"], "unit_price": PRICES[row["sku"]]} for row in proposal["lines"]
    ]}
    assert terms(command, bearer=observer)[0] == 403
    requested = deepcopy(command)
    target = requested["lines"][0]
    target_key = (target["sku"], target["revision"])
    target["requested_delivery_date"] = "2027-03-11"
    assert terms(requested, bearer=observer)[0] == 403
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        assert terms(requested, scope=scope)[0] == 403
    for invalid_date in (None, "2027-02-29", "2027-3-12", "2027-03-12T00:00:00Z"):
        invalid = deepcopy(requested)
        invalid["lines"][0]["requested_delivery_date"] = invalid_date
        assert terms(invalid)[0] == 400
    invalid = deepcopy(command)
    invalid["lines"][0]["unit_price"] = "30.100"
    assert terms(invalid)[0] == 400
    invalid = deepcopy(command)
    invalid["lines"].pop()
    assert terms(invalid)[0] == 400
    status, _, customers = request("/v1/partners?role=customer")
    assert status == 200
    invalid = deepcopy(command)
    invalid["lines"][0]["supplier_id"] = next(row["id"] for row in customers["items"] if row["code"] == "CUS-ATLAS")
    assert terms(invalid)[0] == 400
    status, _, foreign_supplier = request("/v1/partners:register", json.dumps({
        "code": f"SUP-OTHER-{uuid4().hex[:12].upper()}",
        "name": "Other organization supplier",
        "roles": ["supplier"],
    }).encode(), bearer=token(subject="synthetic-foreign-supplier-writer"), scope=(TENANT, OTHER_ORGANIZATION))
    assert status == 201
    invalid["lines"][0]["supplier_id"] = foreign_supplier["id"]
    assert terms(invalid)[0] == 400
    assert terms()[0] == 404

    ordered_differently = {**command, "lines": list(reversed(command["lines"]))}
    with ThreadPoolExecutor(max_workers=2) as pool:
        responses = list(pool.map(terms, (command, ordered_differently)))
    assert sorted(reply[0] for reply in responses) == [200, 201]
    created = responses[0][2]
    assert responses[1][2] == created
    assert created["status"] == "draft"
    assert (created["proposal_id"], created["plan_id"], created["revision"], created["currency"], created["total"]) == (
        proposal["proposal_id"], proposal["plan_id"], 1, "EUR", "1882.40")
    assert [line["sku"] for line in created["lines"]] == [line["sku"] for line in proposal["lines"]]
    for saved, original in zip(created["lines"], proposal["lines"], strict=True):
        assert (saved["sku"], saved["revision"], saved["pieces"], saved["unit"]) == (
            original["sku"], original["revision"], original["pieces"], original["unit"])
        assert saved["unit_price"] == PRICES[original["sku"]]
        assert saved["line_total"] == f"{Decimal(saved['unit_price']) * int(saved['pieces']):.2f}"
        assert saved["supplier"] == {key: supplier[key] for key in ("id", "code", "name")}
    check_review(created)

    from procurement_approval import check_revision_race, check_superseded, exercise as exercise_approval

    approval_command = exercise_approval(proposal, created)

    stale = {**requested, "command_id": str(uuid4())}
    assert terms(stale)[0] == 409
    changed_price = deepcopy(command)
    changed_price["lines"][0]["unit_price"] = "50.00"
    assert terms(changed_price)[0] == 409
    assert terms(requested)[0] == 409  # Omitted on the original command.
    new = {**requested, "command_id": str(uuid4()), "expected_revision": 1}
    competing = deepcopy(new)
    competing["command_id"] = str(uuid4())
    with ThreadPoolExecutor(max_workers=2) as pool:
        responses = list(pool.map(terms, (new, competing)))
    assert sorted(reply[0] for reply in responses) == [201, 409]
    winner, dated_terms = next((body, reply[2]) for body, reply in zip((new, competing), responses, strict=True)
                               if reply[0] == 201)
    # This date-only edit invalidates approval even though all prices are unchanged.
    assert dated_terms == {**created, "revision": 2}
    check_review(dated_terms, {"date": "2027-03-11", "terms_revision": 2, "actor_id": ACTOR})
    check_superseded(proposal, dated_terms, approval_command)

    revised_date = deepcopy(winner)
    revised_date.update(command_id=str(uuid4()), expected_revision=2)
    revised_date["lines"][0]["requested_delivery_date"] = REQUESTED_DATE
    status, _, revised = terms(revised_date)
    assert status == 201 and revised == {**created, "revision": 3}
    evidence = {"date": REQUESTED_DATE, "terms_revision": revised["revision"], "actor_id": ACTOR}
    check_review(revised, evidence)
    assert reviewed("?expected_revision=2", bearer=observer)[0] == 409
    assert reviewed("?expected_revision=0")[0] == 400
    assert terms({**revised_date, "command_id": str(uuid4())})[0] == 409

    omitted = {**command, "command_id": str(uuid4()), "expected_revision": revised["revision"]}
    status, _, latest = terms(omitted)
    assert status == 201 and latest == {**created, "revision": 4}
    latest_review = check_review(latest, evidence)
    assert reviewed(bearer=token(subject="synthetic-purchase-issuer"))[0] == 403
    assert reviewed(scope=(TENANT, OTHER_ORGANIZATION), bearer=observer)[0] == 403
    assert reviewed(scope=(TENANT, OTHER_ORGANIZATION), bearer=token(subject="synthetic-budget-approver"))[0] == 404
    assert reviewed(scope=(OTHER_TENANT, EXTERNAL_ORGANIZATION))[0] == 404

    # Break the provenance only in this isolated owner database.
    selector = json.dumps({
        "tenantId": TENANT, "organizationId": ORGANIZATION,
        "terms.plan_id": proposal["plan_id"], "terms.revision": evidence["terms_revision"],
    })
    collection = "db.getSiblingDB('procurement').purchase_terms_revisions"
    field = "terms.lines.0.requested_delivery"

    def replace_source(value):
        update = json.dumps({"$set": {field: value}})
        assert mongo_eval(COMPOSE, f"print({collection}.updateOne({selector}, {update}, "
                          "{writeConcern: {w: 'majority'}}).matchedCount)") == 1

    try:
        for invalid_source in ({"date": REQUESTED_DATE}, {**evidence, "date": "2027-03-13"}):
            replace_source(invalid_source)
            assert reviewed()[0] == 503
    finally:
        replace_source(evidence)

    manage("restart", "procurement")
    wait_until_ready(PROCUREMENT)
    assert terms(bearer=observer)[2] == latest
    assert reviewed(bearer=observer)[::2] == (200, latest_review)
    assert terms(scope=(OTHER_TENANT, EXTERNAL_ORGANIZATION))[0] == 404
    changed = deepcopy(winner)
    changed["lines"][0]["requested_delivery_date"] = "2027-03-13"
    assert terms(changed)[0] == 409
    assert terms({**winner, "lines": command["lines"]})[0] == 409
    assert terms({**omitted, "lines": requested["lines"]})[0] == 409

    try:
        manage("stop", "master-data")
        assert terms(command)[::2] == (200, created)
        assert terms(winner)[::2] == (200, dated_terms)
        assert terms(revised_date)[::2] == (200, revised)
        assert terms(omitted)[::2] == (200, latest)
        assert terms()[2] == latest
        assert reviewed(bearer=observer)[::2] == (200, latest_review)
        new_intent = {**new, "command_id": str(uuid4()), "expected_revision": latest["revision"]}
        assert terms(new_intent)[0] == 503
        assert terms()[2] == latest
    finally:
        manage("start", "master-data")
    wait_until_ready()
    status, _, untouched = request(path.removesuffix("/terms"), origin=PROCUREMENT)
    assert status == 200 and untouched == proposal and untouched["status"] == "draft"
    check_superseded(proposal, latest, approval_command)
    check_revision_race(proposal, latest)
    status, _, after_race = terms()
    assert status == 200 and after_race["revision"] == latest["revision"] + 1
    check_review(after_race, evidence)  # The source now precedes even the previous revision.
    print("Draft terms verified dates, exact cents, scope, revision conflicts and outage-safe replay passed")
    from procurement_issuance import exercise as exercise_issuance

    exercise_issuance(proposal, created, command, target_key, evidence, planned_quotes)
