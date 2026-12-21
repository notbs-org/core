"""Verify exact supplier quote drafts through both real HTTP owners."""
from concurrent.futures import ThreadPoolExecutor
from copy import deepcopy
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Barrier
from uuid import uuid4

from identity_fixture import EXTERNAL_ORGANIZATION, ORGANIZATION, OTHER_ORGANIZATION, OTHER_TENANT, TENANT, token
from smoke import request, wait_until_ready


def exercise(origin, manage):
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Supplier quote tests require an isolated, named project")

    # Enable first writes only in this isolated owner proof. The normal Compose
    # model stays disabled, including when recreated at the end of the proof.
    with TemporaryDirectory(prefix="supplier-quote-review-") as directory:
        overlay = Path(directory) / "compose.json"
        overlay.write_text(json.dumps({"services": {"procurement": {
            "environment": {"NABS_PROCUREMENT_SUPPLIER_QUOTE_REVIEW_KEY_FILE": "/tmp/quote-review-key"},
            "entrypoint": ["/bin/sh", "-ec",
                           "umask 077; head -c 32 /dev/urandom > /tmp/quote-review-key; "
                           "exec /usr/local/bin/procurement serve"],
            "tmpfs": ["/tmp"],
        }}}))
        manage("-f", str(overlay), "up", "--no-deps", "--no-build", "-d", "procurement")
        wait_until_ready(origin)
        try:
            exercise_quotes(origin, manage)
        finally:
            manage("up", "--no-deps", "--no-build", "-d", "procurement")
            wait_until_ready(origin)


def exercise_quotes(origin, manage):
    fixture = json.loads(Path("contracts/examples/procurement/supplier-quote-draft-v1.json").read_text())
    policy_fixture = json.loads(
        Path("contracts/examples/procurement/supplier-quote-policy-versioned.json").read_text()
    )
    buyer = token(subject="synthetic-quote-buyer")
    denied = token(subject="synthetic-reader")

    def master(path, body=None, **kwargs):
        return request(path, json.dumps(body).encode() if body is not None else None, **kwargs)

    def article():
        status, _, created = master("/v1/articles:register", {
            "sku": f"PACK-{uuid4().hex[:16].upper()}", "name": "Quote pack fixture",
        })
        assert status == 201
        return created["id"]

    article_id = article()
    rule_path = f"/v1/articles/{article_id}/purchase-pack-rule"
    rule_input = fixture["revise_pack_rule"]
    assert master(rule_path, bearer=buyer)[0] == 404
    assert master(rule_path, bearer=denied)[0] == 403
    assert master(rule_path, rule_input, bearer=buyer)[0] == 403
    for unit in ("EA", "CASE"):
        assert master("/v1/units:register", {"code": unit})[0] in (201, 409)
    status, _, rule = master(rule_path, rule_input)
    assert status == 201
    assert master(rule_path, rule_input)[0] == 409
    assert master(rule_path, {**rule_input, "expected_revision": 1,
                              "stock_per_purchase": {"value": "0.5", "unit": "EA"}})[0] == 422
    assert master(rule_path, {**rule_input, "expected_revision": 1,
                              "purchase_unit": f"Z{uuid4().hex[:10].upper()}"})[0] == 422
    assert master(rule_path)[2] == rule
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        assert master(rule_path, bearer=buyer, scope=scope)[0] == 404

    status, _, supplier = master("/v1/partners:register", {
        "code": f"QUOTE-{uuid4().hex[:12].upper()}", "name": "Fixture Supplier", "roles": ["supplier"],
    })
    assert status == 201
    status, _, foreign_supplier = master("/v1/partners:register", {
        "code": f"QUOTE-{uuid4().hex[:12].upper()}", "name": "Foreign Supplier", "roles": ["supplier"],
    }, bearer=token(subject="synthetic-foreign-supplier-writer"), scope=(TENANT, OTHER_ORGANIZATION))
    assert status == 201
    command = fixture["save_draft"]
    command["terms"].update(article_id=article_id, supplier_id=supplier["id"])
    command.update(rule_id=rule["rule_id"], rule_revision=rule["revision"])
    draft_id = str(uuid4())
    prefix = "/v1/procurement/supplier-quote-drafts/"
    path = prefix + draft_id
    preview_path = "/v1/procurement/supplier-quote-draft-preview"
    policy_preview = preview_path + "/policy-versioned"

    def call(body=None, *, target=path, bearer=buyer, **kwargs):
        return request(target, json.dumps(body).encode() if body is not None else None,
                       bearer=bearer, origin=origin, timeout=11, **kwargs)

    def reject(expected, change):
        invalid = deepcopy(command)
        change(invalid["terms"])
        target = prefix + str(uuid4())
        assert call(invalid, target=target)[0] == expected
        assert call(target=target)[0] == 404

    assert call()[0] == 404
    assert call(command, bearer=None)[0] == 401
    assert call(command, bearer=denied)[0] == 403
    no_rule = article()
    reject(404, lambda terms: terms.update(article_id=no_rule))
    reject(422, lambda terms: terms.update(supplier_id=foreign_supplier["id"]))
    for value in ("0", "0.5", "999999999999999999"):
        reject(422, lambda terms: terms["quantity"].update(value=value))
    reject(422, lambda terms: terms["unit_price"]["per"].update(unit="KG"))
    reject(422, lambda terms: terms["unit_price"]["per"].update(value="0"))
    reject(422, lambda terms: terms["unit_price"]["per"].update(value="0.5"))
    reject(422, lambda terms: terms["unit_price"].update(
        amount="999999999999999999", per={"value": "1", "unit": "EA"},
    ))
    reject(400, lambda terms: terms.update(quantity=["2", "CASE"]))
    reject(400, lambda terms: terms.update(tenant_id=OTHER_TENANT))
    assert call()[0] == 404

    expected = fixture["saved_draft"]
    expected["draft_id"] = draft_id
    expected["calculation"].update(
        terms=command["terms"], pack_rule=rule,
        supplier={key: supplier[key] for key in ("id", "code", "name")},
    )
    status, headers, preview = call(command["terms"], target=preview_path)
    assert (status, headers["Cache-Control"], preview) == (200, "no-store", expected["calculation"])
    assert call()[0] == 404

    def save_with_retry(_):
        result = call(command)
        return call(command) if result[0] == 503 else result

    with ThreadPoolExecutor(max_workers=2) as pool:
        responses = list(pool.map(save_with_retry, (None, None)))
    assert sorted(response[0] for response in responses) == [200, 201]
    assert all(response[2] == expected for response in responses)
    assert call(command, bearer=token())[0] == 409
    assert call({**command, "terms": {**command["terms"], "quote_reference": "different"}})[0] == 409
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        assert call(scope=scope)[0] == call(command, scope=scope)[0] == 404

    historical = policy_fixture["historical_half_even_draft"]
    half_up = policy_fixture["half_up_reader_example"]["calculation"]
    for calculation in (historical["calculation"], half_up):
        calculation["terms"].update(article_id=article_id, supplier_id=supplier["id"])
        calculation.update(pack_rule=rule, supplier=expected["calculation"]["supplier"])
    historical["draft_id"] = str(uuid4())
    tie_path = prefix + historical["draft_id"]
    policy_read = tie_path + "/policy-versioned"
    tie_terms = historical["calculation"]["terms"]
    tie_command = {**command, "terms": tie_terms}
    assert call(tie_terms, target=preview_path)[0::2] == (200, historical["calculation"])
    status, headers, preview = call(tie_terms, target=policy_preview)
    assert (status, headers["Cache-Control"], preview) == (200, "no-store", half_up)
    assert call(tie_command, target=policy_read)[0] == 400
    assert call(target=tie_path)[0] == call(target=policy_read)[0] == 404
    assert call({**tie_terms, "rounding": half_up["rounding"]}, target=policy_preview)[0] == 400
    assert call({**tie_command, "rounding": half_up["rounding"]}, target=tie_path)[0] == 400
    for bearer, expected_status in ((None, 401), (denied, 403)):
        assert call(tie_terms, target=policy_preview, bearer=bearer)[0] == expected_status
        assert call(target=policy_read, bearer=bearer)[0] == expected_status

    nonterminating_terms = {
        **tie_terms, "quantity": {"value": "1", "unit": "CASE"},
        "unit_price": {"amount": "0.044999", "currency": "EUR", "per": {"value": "3", "unit": "CASE"}},
    }
    status, _, nonterminating = call(nonterminating_terms, target=policy_preview)
    assert status == 200 and nonterminating["rounding"] == half_up["rounding"]
    assert nonterminating["unrounded_net"] == {"numerator": "44999", "denominator": "3000000", "decimal": None}
    assert nonterminating["rounded_net"] == {"amount": "0.01", "currency": "EUR"}

    def review(terms, *, target=None):
        target = target or prefix + str(uuid4()) + "/policy-versioned"
        status, headers, reviewed = call(terms, target=target + "/preview")
        assert (status, headers["Cache-Control"]) == (200, "no-store")
        assert reviewed["calculation"]["terms"] == terms
        return target, {"terms": terms, "review_token": reviewed["review_token"]}, reviewed["calculation"]

    def concurrent(target, commands):
        start = Barrier(2, timeout=5)

        def save(reviewed_command):
            start.wait()
            result = call(reviewed_command, target=target)
            return call(reviewed_command, target=target) if result[0] == 503 else result

        with ThreadPoolExecutor(max_workers=2) as pool:
            return list(pool.map(save, commands))

    target, reviewed, calculation = review(tie_terms)
    assert calculation == half_up
    frozen = {"draft_id": target.split("/")[-2], "status": "draft", "calculation": half_up}
    stale_target, stale, _ = review(tie_terms)
    other_actor = token()
    assert call(reviewed, target=target, bearer=other_actor)[0] == 409
    assert call(reviewed, target=stale_target)[0] == 409  # Preview is tied to the intended ID.
    changed = {**reviewed, "terms": {**tie_terms, "quote_reference": "different"}}
    assert call(changed, target=target)[0] == 409
    tampered = {**reviewed, "review_token": "0" * 64}
    assert call(tampered, target=target)[0] == 409
    assert call({**reviewed, "rounding": half_up["rounding"]}, target=target)[0] == 400
    assert call(target=target)[0] == 404
    for bearer, expected_status in ((None, 401), (denied, 403)):
        assert call(tie_terms, target=target + "/preview", bearer=bearer)[0] == expected_status
        assert call(reviewed, target=target, bearer=bearer)[0] == expected_status
        assert call(target=target, bearer=bearer)[0] == expected_status

    responses = concurrent(target, (reviewed, reviewed))
    assert sorted(response[0] for response in responses) == [200, 201]
    assert all(response[1]["Cache-Control"] == "no-store" and response[2] == frozen for response in responses)
    assert call(target=target)[0::2] == (200, frozen)
    assert call(reviewed, target=target, bearer=other_actor)[0] == 409
    assert call(changed, target=target)[0] == 409
    assert call(tampered, target=target)[0] == 409
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        assert call(target=target, scope=scope)[0] == 404
        assert call(reviewed, target=target, scope=scope)[0] == 409
        assert call(reviewed, target=target, scope=scope, bearer=other_actor)[0] == 403

    equal_target, first, _ = review(nonterminating_terms)
    _, second, _ = review({**nonterminating_terms, "quote_reference": "another quote"}, target=equal_target)
    responses = concurrent(equal_target, (first, second))
    assert sorted(response[0] for response in responses) == [201, 409]
    winner, receipt = next((body, response[2]) for body, response in zip((first, second), responses)
                           if response[0] == 201)
    assert call(winner, target=equal_target)[0::2] == (200, receipt)
    assert call(target=equal_target)[0::2] == (200, receipt)
    legacy_equal = {**command, "terms": winner["terms"]}
    assert call(winner["terms"], target=preview_path)[2]["rounded_net"] == receipt["calculation"]["rounded_net"]
    assert call(target=equal_target.removesuffix("/policy-versioned"))[0] == 404
    assert call(legacy_equal, target=equal_target.removesuffix("/policy-versioned"))[0] == 409

    assert call(tie_command, target=tie_path)[0::2] == (201, historical)
    assert call(reviewed, target=policy_read)[0] == 409
    status, headers, saved = call(target=policy_read)
    assert (status, headers["Cache-Control"], saved) == (200, "no-store", historical)
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        assert call(target=policy_read, scope=scope)[0] == 404
        assert call(tie_terms, target=policy_preview, scope=scope)[0] == 404
    assert call({**tie_terms, "supplier_id": foreign_supplier["id"]}, target=policy_preview)[0] == 422

    status, _, next_rule = master(rule_path, {
        **rule_input, "expected_revision": 1, "stock_per_purchase": {"value": "10", "unit": "EA"},
    })
    assert status == 201 and next_rule["rule_id"] == rule["rule_id"] and next_rule["revision"] == 2
    assert call(command)[0::2] == (200, expected)
    assert call(target=policy_read)[0::2] == call(tie_command, target=tie_path)[0::2] == (200, historical)
    assert call(target=target)[0::2] == call(reviewed, target=target)[0::2] == (200, frozen)
    assert call(stale, target=stale_target)[0] == 409
    assert call(target=stale_target)[0] == 404
    _, confirmed, updated = review(tie_terms, target=stale_target)
    assert updated["pack_rule"] == next_rule
    assert call(confirmed, target=stale_target)[0::2] == (201, {
        "draft_id": stale_target.split("/")[-2], "status": "draft", "calculation": updated,
    })
    status, _, revised = call(tie_terms, target=policy_preview)
    assert status == 200 and revised["pack_rule"] == next_rule
    assert revised["stock_quantity"] == {"value": "20", "unit": "EA"}
    next_path = prefix + str(uuid4())
    assert call(command, target=next_path)[0] == 409
    assert call(target=next_path)[0] == 404
    status, _, new = call({**command, "rule_revision": 2}, target=next_path)
    assert status == 201
    assert new["calculation"]["stock_quantity"] == {"value": "20", "unit": "EA"}
    assert new["calculation"]["rounded_net"] == {"amount": "0.09", "currency": "EUR"}

    status, _, fractional_rule = master(rule_path, {
        **rule_input, "expected_revision": 2, "purchase_scale": 1,
        "stock_per_purchase": {"value": "10", "unit": "EA"},
    })
    assert status == 201 and fractional_rule["revision"] == 3
    fractional_terms = {
        **command["terms"], "quantity": {"value": "0.5", "unit": "CASE"},
        "unit_price": {"amount": "1.2", "currency": "CHF", "per": {"value": "0.5", "unit": "CASE"}},
    }
    status, _, fractional = call({**command, "rule_revision": 3, "terms": fractional_terms},
                                 target=prefix + str(uuid4()))
    assert status == 201
    assert fractional["calculation"]["terms"] == fractional_terms
    assert fractional["calculation"]["stock_quantity"] == {"value": "5", "unit": "EA"}
    assert fractional["calculation"]["rounded_net"] == {"amount": "1.20", "currency": "CHF"}
    pending_target, pending, _ = review(tie_terms)
    configured_target, configured_command, configured_receipt, configured_buyer = exercise_configured(
        master, article, call, prefix, command["terms"], buyer, foreign_supplier["id"],
    )

    manage("restart", "procurement")
    wait_until_ready(origin)
    manage("stop", "master-data")
    try:
        assert call()[0::2] == call(command)[0::2] == (200, expected)
        assert call(target=policy_read)[0::2] == (200, historical)
        assert call(target=target)[0::2] == call(reviewed, target=target)[0::2] == (200, frozen)
        assert call(configured_command, target=configured_target, bearer=configured_buyer)[0::2] == (
            200, configured_receipt,
        )
        assert call(pending, target=pending_target)[0] == 503
        assert call(target=pending_target)[0] == 404
        assert call(tie_terms, target=policy_preview)[0] == 503
        unavailable = prefix + str(uuid4())
        assert call(command, target=unavailable)[0] == 503
        assert call(target=unavailable)[0] == 404
        manage("up", "--no-deps", "--no-build", "--force-recreate", "-d", "procurement")
        wait_until_ready(origin)
        assert call(target=target)[0::2] == call(reviewed, target=target)[0::2] == (200, frozen)
        assert call(configured_command, target=configured_target, bearer=configured_buyer)[0::2] == (
            200, configured_receipt,
        )
        assert call(target=policy_read)[0::2] == call(tie_command, target=tie_path)[0::2] == (200, historical)
    finally:
        manage("start", "master-data")
    wait_until_ready()
    assert call(tie_terms, target=pending_target + "/preview")[0] == 503
    assert call(pending, target=pending_target)[0] == 503
    assert (rule["tenant_id"], rule["organization_id"]) == (TENANT, ORGANIZATION)
    print("Supplier quote draft preserved exact terms, scope and replay after a pack revision, restart and outage")


def exercise_configured(master, article, call, prefix, terms, legacy_buyer, foreign_supplier):
    fixture = json.loads(Path("contracts/examples/master-data/article-unit-roles-v1.json").read_text())
    buyer = token(subject="synthetic-configured-quote-buyer")
    terms = {**terms, "article_id": article()}
    article_path = f"/v1/articles/{terms['article_id']}"
    rule_path = article_path + "/purchase-pack-rule"
    roles_path = article_path + "/unit-roles"
    case = fixture["case_to_each"]
    # The legacy pack explicitly allows fractions. The Article increment does not.
    pack = {**case["pack_command"], "purchase_scale": 1, "stock_scale": 1}
    status, _, first_rule = master(rule_path, pack)
    assert status == 201

    def target():
        return prefix + str(uuid4()) + "/configured-units"

    def send(path, body=None, **options):
        return call(body, target=path, bearer=options.pop("bearer", buyer), **options)

    def review(path, quote_terms):
        status, headers, result = send(path + "/preview", quote_terms)
        assert (status, headers["Cache-Control"]) == (200, "no-store")
        return {"terms": quote_terms, "review_token": result["review_token"]}, result["calculation"]

    path = target()
    assert send(path + "/preview", terms)[0] == 404  # A legacy rule is not configured evidence.
    assert send(path + "/preview", terms, bearer=legacy_buyer)[0] == 403
    status, _, roles = master(roles_path, case["command"])
    assert status == 201
    command, calculation = review(path, terms)
    assert send(path)[0] == 404
    assert calculation["unit_roles"] == {key: value for key, value in roles.items() if key != "sales"}
    assert calculation["unit_roles"]["purchase_pack_rule"] == {
        "rule_id": first_rule["rule_id"], "revision": 1,
    }
    assert "pack_rule" not in calculation
    assert calculation["stock_quantity"] == {"value": "24", "unit": "EA"}
    assert calculation["unrounded_net"]["decimal"] == "0.108"
    assert calculation["rounded_net"] == {"amount": "0.11", "currency": "EUR"}

    for rejected in (
        {**terms, "quantity": {"value": "0.5", "unit": "CASE"}},
        {**terms, "quantity": {"value": "999999999999999999", "unit": "CASE"}},
        {**terms, "unit_price": {**terms["unit_price"], "per": {"value": "0.5", "unit": "EA"}}},
        {**terms, "unit_price": {**terms["unit_price"], "per": {"value": "0.5", "unit": "CASE"}}},
        {**terms, "supplier_id": foreign_supplier},
    ):
        assert send(path + "/preview", rejected)[0] == 422
    assert send(path, command, bearer=legacy_buyer)[0] == 403
    assert send(path, command, bearer=token())[0] == 409
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        assert send(path + "/preview", terms, scope=scope)[0] == 404
        assert send(path, command, scope=scope)[0] == 409
        assert send(path, scope=scope)[0] == 404

    status, _, frozen = send(path, command)
    assert status == 201 and frozen["calculation"] == calculation
    legacy_path = path.removesuffix("/configured-units")
    assert send(legacy_path, bearer=legacy_buyer)[0] == 404
    assert send(legacy_path + "/policy-versioned", bearer=legacy_buyer)[0] == 404
    assert send(legacy_path + "/policy-versioned", command, bearer=legacy_buyer)[0] == 409

    pending_path = target()
    pending, _ = review(pending_path, terms)
    assert master(rule_path, {
        **pack, "expected_revision": 1, "stock_per_purchase": {"value": "10", "unit": "EA"},
    })[0] == 201
    assert review(pending_path, terms) == (pending, calculation)
    # A role-only revision invalidates a prior review even when the ratio is unchanged.
    assert master(roles_path, {**case["command"], "expected_revision": 1})[0] == 201
    assert send(pending_path, pending)[0] == 409 and send(pending_path)[0] == 404
    pending, _ = review(pending_path, terms)
    assert master(roles_path, {
        **case["command"], "expected_revision": 2,
        "purchase": {**case["command"]["purchase"], "pack_rule_revision": 2},
    })[0] == 201
    assert send(pending_path, pending)[0] == 409 and send(pending_path)[0] == 404
    fresh, updated = review(pending_path, terms)
    assert updated["unit_roles"]["purchase_pack_rule"]["revision"] == 2
    assert updated["stock_quantity"] == {"value": "20", "unit": "EA"}
    assert send(pending_path, fresh)[0] == 201
    assert send(path)[0::2] == send(path, command)[0::2] == (200, frozen)

    kg_article = article()
    assert master("/v1/units:register", {"code": "KG"})[0] in (201, 409)
    assert master(f"/v1/articles/{kg_article}/unit-roles", {
        "expected_revision": 0, "stock": {"unit": "KG", "increment": "0.005"},
    })[0] == 201
    kg_terms = {
        **terms, "article_id": kg_article, "quantity": {"value": "0.125", "unit": "KG"},
        "unit_price": {"amount": "4", "currency": "EUR", "per": {"value": "0.005", "unit": "KG"}},
    }
    kg_path = target()
    kg_command, kg = review(kg_path, kg_terms)
    assert "purchase_pack_rule" not in kg["unit_roles"]
    assert kg["stock_quantity"] == kg_terms["quantity"]
    assert kg["rounded_net"] == {"amount": "100.00", "currency": "EUR"}
    assert send(kg_path, kg_command)[0] == 201
    assert send(kg_path + "/preview", {
        **kg_terms, "quantity": {"value": "0.127", "unit": "KG"},
    })[0] == 422
    print("Configured quote drafts validated exact increments and replayed frozen owner evidence")
    return path, command, frozen, buyer
