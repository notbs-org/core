"""Verify the read-only preview and separate save against real scoped HTTP owners."""
import json
import os
from uuid import uuid4

from identity_fixture import (EXTERNAL_ORGANIZATION, MANUAL_PREVIEW_BUYER, ORGANIZATION,
                              OTHER_ORGANIZATION, OTHER_TENANT, TENANT, token)
from smoke import request, wait_until_ready


def register_article(name):
    sku = f"PREVIEW-{uuid4().hex[:12].upper()}"
    status, _, article = request("/v1/articles:register", json.dumps({"sku": sku, "name": name}).encode())
    assert status == 201
    return {key: article[key] for key in ("id", "sku", "name", "revision")}


def exercise(origin, manage):
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Manual purchase preview tests require an isolated, named project")

    buyer = token(subject="synthetic-manual-preview-buyer")
    manual_only = token(subject="synthetic-manual-buyer")
    draft_id, command_id = str(uuid4()), str(uuid4())
    draft_path = f"/v1/procurement/manual-drafts/{draft_id}"
    preview_path = "/v1/procurement/manual-draft-preview"
    ids = {"origin": "manual", "draft_id": draft_id, "command_id": command_id}

    def call(path, body=None, *, bearer=buyer, **kwargs):
        data = json.dumps(body).encode() if body is not None else None
        return request(path, data, bearer=bearer, origin=origin, timeout=11, **kwargs)

    def preview(value, **kwargs):
        return call(preview_path, {**ids, "input": value}, **kwargs)

    german_article = register_article("Eingangsbuchsen")
    english_article = register_article("input sockets")
    english = {"kind": "text", "text": "Order twenty new input sockets for the machine."}
    german = {"kind": "text", "text": "Bestell mir bitte zwanzig neue Eingangsbuchsen für die Maschine"}
    sku = {"kind": "exact_sku", "sku": english_article["sku"], "quantity": 20}
    exact_name = {"kind": "exact_name", "name": "input sockets", "quantity": 20}
    manual = {"kind": "free_text", "description": "On-site calibration", "quantity": 20}

    def reviewed(value, article=None, **kwargs):
        status, headers, result = preview(value, **kwargs)
        assert status == 200 and headers["Cache-Control"] == "no-store"
        assert (result["tenant_id"], result["organization_id"]) == (TENANT, ORGANIZATION)
        assert (result["quantity"], result["unit"]) == ("20", "EA")
        review = result["resolution"]
        if article:
            assert result["actor_id"] == MANUAL_PREVIEW_BUYER
            assert review["status"] == "exact_article" and review["article"] == article
        else:
            assert review["status"] == "free_text" and "article" not in review
        proposal = review["proposal"]
        assert proposal["draft_id"] == draft_id
        assert proposal["missing_details"] == ["supplier", "price"]
        command = proposal["command"]
        assert (command["command_id"], command["expected_revision"]) == (command_id, 0)
        assert command["line"] == {
            "description": article["name"] if article else value["description"],
            "quantity": "20", "unit": "EA", "price": None, "supplier_id": None, "source": None,
        }
        return command

    assert call(draft_path)[0] == 404
    reviewed(german, german_article)
    command = reviewed(english, english_article)
    assert reviewed(sku, english_article) == command
    assert reviewed(exact_name, english_article) == command
    punctuation = register_article("Socket + M12 & 1/2")
    reviewed({"kind": "exact_name", "name": punctuation["name"], "quantity": 20}, punctuation)

    duplicates = [english_article] + [register_article(english_article["name"]) for _ in range(5)]
    status, _, result = preview(english)
    assert status == 200
    assert result["resolution"] == {
        "status": "ambiguous", "has_more": True,
        "candidates": sorted(duplicates, key=lambda article: article["sku"])[:5],
    }
    assert reviewed(sku, english_article) == command
    for missing in ({**exact_name, "name": "Input sockets"}, {**sku, "sku": "NO-SUCH-PREVIEW-SKU"}):
        status, _, result = preview(missing)
        assert status == 200 and result["resolution"] == {"status": "no_match"}

    assert preview(sku, bearer=None)[0] == 401
    assert preview(sku, bearer=token(subject="synthetic-reader"))[0] == 403
    assert preview(sku, bearer=manual_only)[0] == 403
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        assert preview(sku, bearer=token(), scope=scope)[0] == 403
        status, _, result = preview(exact_name, scope=scope)
        assert status == 200
        assert (result["tenant_id"], result["organization_id"]) == scope
        assert result["resolution"] == {"status": "no_match"}
    for field in ("actor_id", "tenant_id", "organization_id", "permissions", "plan_id", "price"):
        assert call(preview_path, {**ids, "input": sku, field: "claimed"})[0] == 400
    for invalid in ({**sku, "quantity": 1_000_000}, {**sku, "quantity": 0}, {**sku, "quantity": "20"},
                    {**manual, "description": " "}, {**english, "text": english["text"] + " Send it."}):
        assert preview(invalid)[0] == 400
    assert call(preview_path, {**ids, "origin": "plan", "input": sku})[0] == 400
    assert call(preview_path, {**ids, "input": sku, "origin": None})[0] == 400

    manage("stop", "master-data")
    try:
        assert preview(sku)[0] == 503
        assert preview(exact_name)[0] == 503
        reviewed(manual, bearer=manual_only)
        assert call(draft_path)[0] == 404
        # Send only the reviewed command, separately. Article evidence is not a stored reference.
        status, _, saved = call(draft_path, command)
        assert status == 201
        assert (saved["draft_id"], saved["revision"], saved["status"]) == (draft_id, 1, "draft")
        assert saved["missing_details"] == ["supplier", "price"]
        assert saved["line"] == {
            "description": "input sockets", "quantity": "20", "unit": "EA",
            "source": None, "supplier": None, "price": None,
        }
        manage("restart", "procurement")
        wait_until_ready(origin)
        assert call(draft_path)[2] == saved
        status, _, replay = call(draft_path, command)
        assert status == 200 and replay == saved
    finally:
        manage("start", "master-data")
        wait_until_ready()
    assert reviewed(sku, english_article) == command
    print("Manual preview text and structured input, exact owner evidence, denial, outage and separate save/replay passed")
