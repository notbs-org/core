"""Verify the manual Procurement draft against the real HTTP owners."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from uuid import uuid4

from identity_fixture import EXTERNAL_ORGANIZATION, OTHER_ORGANIZATION, OTHER_TENANT, TENANT, token
from smoke import request, wait_until_ready


def register_partner(role, **kwargs):
    status, _, partner = request("/v1/partners:register", json.dumps({
        "code": f"MANUAL-{uuid4().hex[:12].upper()}",
        "name": f"Manual draft fixture {role}",
        "roles": [role],
    }).encode(), **kwargs)
    assert status == 201
    return partner


def exercise(origin, manage):
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Manual drafts tests require an isolated, named project")

    draft_id = str(uuid4())
    path = f"/v1/procurement/manual-drafts/{draft_id}"
    writer = token()
    buyer = token(subject="synthetic-manual-buyer")
    denied = token(subject="synthetic-procurement-observer")

    def call(command=None, *, target=path, bearer=writer, **kwargs):
        body = json.dumps(command).encode() if command is not None else None
        return request(target, body, origin=origin, timeout=11, bearer=bearer, **kwargs)

    def save_with_retry(command, *, bearer=writer):
        result = call(command, bearer=bearer)
        # A concurrent winner may still be reaching majority durability.
        return call(command, bearer=bearer) if result[0] == 503 else result

    create = {"command_id": str(uuid4()), "expected_revision": 0, "line": {
        "description": "On-site calibration",
        "source": {"kind": "url", "value": "https://offers.example.invalid/calibration"},
    }}
    assert call()[0] == 404
    for unauthorized, status in ((None, 401), (denied, 403)):
        assert call(bearer=unauthorized)[0] == status
        assert call(create, bearer=unauthorized)[0] == status
    for field in ("cost_attribution", "plan_id", "sku", "actor_id", "organization_id"):
        assert call({**create, "line": {**create["line"], field: str(uuid4())}})[0] == 400

    with ThreadPoolExecutor(max_workers=2) as pool:
        responses = list(pool.map(lambda command: save_with_retry(command, bearer=buyer), (create, create)))
    assert sorted(reply[0] for reply in responses) == [200, 201]
    original = {
        "draft_id": draft_id, "revision": 1, "status": "draft", "cost_attribution": "unsupported",
        "missing_details": ["quantity", "unit", "supplier", "price"],
        "line": {**create["line"], "quantity": None, "unit": None, "supplier": None, "price": None},
    }
    assert all(result == original and headers["Cache-Control"] == "no-store"
               for _, headers, result in responses)
    assert call(create)[0] == 409
    assert call({**create, "line": {"description": "Different intent"}}, bearer=buyer)[0] == 409
    assert call(create, target=f"/v1/procurement/manual-drafts/{uuid4()}", bearer=buyer)[0] == 409
    assert call({**create, "command_id": str(uuid4())})[0] == 409

    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        edit = {**create, "expected_revision": 1}
        assert call(scope=scope)[0] == call(edit, scope=scope)[0] == 403
        # This buyer has both grants in the foreign scope. It must still be empty.
        assert call(bearer=buyer, scope=scope)[0] == call(edit, bearer=buyer, scope=scope)[0] == 404
    assert call()[2] == original

    supplier = register_partner("supplier")
    customer = register_partner("customer")
    foreign = register_partner("supplier", scope=(TENANT, OTHER_ORGANIZATION),
                               bearer=token(subject="synthetic-foreign-supplier-writer"))
    edit = {"command_id": str(uuid4()), "expected_revision": 1, "line": {
        "description": "On-site calibration", "quantity": "1.125", "unit": "H",
        "price": {"currency": "EUR", "unit_price": "60.07"}, "supplier_id": supplier["id"],
        "source": {"kind": "quote_reference", "value": "Q-42"},
    }}
    assert call(edit, bearer=buyer)[0] == 403
    for invalid_id in (customer["id"], foreign["id"], str(uuid4())):
        assert call({**edit, "line": {**edit["line"], "supplier_id": invalid_id}})[0] == 400
    assert call()[2] == original

    competing = {**edit, "command_id": str(uuid4())}
    with ThreadPoolExecutor(max_workers=2) as pool:
        responses = list(pool.map(save_with_retry, (edit, competing)))
    assert sorted(reply[0] for reply in responses) == [201, 409]
    winner = edit if responses[0][0] == 201 else competing
    updated = next(reply[2] for reply in responses if reply[0] == 201)
    assert updated == {
        **original, "revision": 2, "missing_details": [],
        "line": {**{key: value for key, value in winner["line"].items() if key != "supplier_id"},
                 "supplier": {key: supplier[key] for key in ("id", "code", "name")}},
    }
    assert call(create, bearer=buyer)[2] == original

    manage("restart", "procurement")
    wait_until_ready(origin)
    manage("stop", "master-data")
    try:
        assert call(bearer=buyer)[2] == updated
        status, _, replay = call(winner)
        assert status == 200 and replay == updated
        assert call(winner, bearer=buyer)[0] == 403
        assert call({**winner, "expected_revision": 2, "command_id": str(uuid4())})[0] == 503
        assert call()[2] == updated
    finally:
        manage("start", "master-data")
    wait_until_ready()

    assert call()[2] == updated
    print("Manual draft scope, exact terms, concurrency and restart passed")
