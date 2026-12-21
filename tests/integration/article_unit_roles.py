"""Verify Article unit roles against the real Master Data owner and store."""
from concurrent.futures import ThreadPoolExecutor
from copy import deepcopy
from decimal import Decimal
import json
from pathlib import Path
from threading import Barrier
from uuid import uuid4

from identity_fixture import EXTERNAL_ORGANIZATION, OTHER_ORGANIZATION, OTHER_TENANT, TENANT, token
from smoke import request


def call(path, command=None, **options):
    payload = json.dumps(command).encode() if command is not None else None
    status, _, result = request(path, payload, **options)
    return status, result


def article():
    status, result = call("/v1/articles:register", {
        "sku": f"ROLE-{uuid4().hex[:16].upper()}", "name": "Article unit role fixture",
    })
    assert status == 201, (status, result)
    return f"/v1/articles/{result['id']}", result["id"]


def assert_conversion(roles, role, example):
    trade = roles[role]
    quantity = Decimal(example["trade_value"])
    assert quantity % Decimal(trade["increment"]) == 0
    stock = quantity * Decimal(trade["stock_per_unit"])
    assert stock % Decimal(roles["stock"]["increment"]) == 0
    assert stock == Decimal(example["stock_quantity"]["value"])
    assert roles["stock"]["unit"] == example["stock_quantity"]["unit"]


def main():
    fixture = json.loads(Path("contracts/examples/master-data/article-unit-roles-v1.json").read_text())
    case = fixture["case_to_each"]
    kg = fixture["fractional_kg"]
    case_article, case_id = article()
    case_path = f"{case_article}/unit-roles"
    pack_path = f"{case_article}/purchase-pack-rule"
    for code in ("EA", "CASE", "KG", "BAG", "H"):
        assert call("/v1/units:register", {"code": code})[0] in (201, 409)
    pack_command = case["pack_command"]
    status, legacy = call(pack_path, pack_command)
    assert status == 201, (status, legacy)
    assert call(case_path)[0] == 404  # A legacy pack rule is not explicit unit configuration.
    assert call(case_path, case["command"], bearer=None)[0] == 401
    assert call(case_path, bearer=token(subject="synthetic-reader"))[0] == 403
    reader = token(subject="synthetic-unit-role-reader")
    assert call(case_path, case["command"], bearer=reader)[0] == 403
    status, roles = call(case_path, case["command"])
    expected = deepcopy(case["roles"])
    expected.update(article_id=case_id, purchase_pack_rule={"rule_id": legacy["rule_id"], "revision": 1})
    assert (status, roles) == (201, expected), (status, roles)
    assert call(case_path, bearer=reader) == (200, roles)
    assert call(pack_path) == (200, legacy)
    assert_conversion(roles, "purchase", case["conversion"])
    assert call(case_path, case["command"])[0] == 409
    assert call(case_path, {
        **case["command"], "expected_revision": 1,
        "sales": {"unit": "CASE", "increment": "1", "stock_per_unit": "10"},
    })[0] == 422
    assert call(case_path, {
        **case["command"], "expected_revision": 1,
        "purchase": {"pack_rule_revision": 1, "increment": "0.5"},
    })[0] == 422

    next_pack = {**pack_command, "expected_revision": 1, "stock_per_purchase": {"unit": "EA", "value": "10"}}
    status, changed_pack = call(pack_path, next_pack)
    assert status == 201 and changed_pack["revision"] == 2, (status, changed_pack)
    assert call(case_path) == (200, roles)
    assert call(pack_path) == (200, changed_pack)

    kg_article, kg_id = article()
    kg_path = f"{kg_article}/unit-roles"
    assert call(kg_path, case["command"])[0] == 422  # Another Article's revision cannot be bound.
    assert call(kg_path, fixture["nonrepresentable_each"])[0] == 422
    assert call(kg_path, {**kg["command"], "stock": {"unit": "KG", "increment": "0"}})[0] == 422
    assert call(kg_path, {**kg["command"], "sales": ["BAG", "1", "0.125"]})[0] == 422
    missing = f"Z{uuid4().hex[:10].upper()}"
    assert call(kg_path, {**kg["command"], "stock": {"unit": missing, "increment": "1"}})[0] == 422
    foreign_steward = token(subject="synthetic-foreign-unit-steward")
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        assert call(case_path, bearer=reader, scope=scope)[0] == 404
        assert call(case_path, case["command"], bearer=foreign_steward, scope=scope)[0] == 404
        assert call("/v1/units:register", {"code": missing}, bearer=foreign_steward, scope=scope)[0] == 201
    assert call(kg_path, {**kg["command"], "sales": {**kg["command"]["sales"], "unit": missing}})[0] == 422
    assert call(kg_path)[0] == 404  # Rejected writes produced no revision.
    status, half_each = call(f"{kg_article}/purchase-pack-rule", {
        **pack_command, "stock_scale": 1, "stock_per_purchase": {"unit": "EA", "value": "0.5"},
    })
    assert status == 201 and half_each["revision"] == 1
    assert call(kg_path, case["command"])[0] == 422  # A legacy scale is not a stock increment.
    assert call(kg_path, kg["command"]) == (201, {**kg["roles"], "article_id": kg_id})
    status, kg_roles = call(kg_path)
    assert status == 200 and "purchase_pack_rule" not in kg_roles
    assert_conversion(kg_roles, "sales", kg["conversion"])

    # Competing edits of the same version cannot both take effect.
    barrier = Barrier(2, timeout=5)

    def revise(unit, increment):
        barrier.wait()
        return call(kg_path, {"expected_revision": 1, "stock": {"unit": unit, "increment": increment}})

    with ThreadPoolExecutor(max_workers=2) as pool:
        first = pool.submit(revise, "KG", "0.005")
        second = pool.submit(revise, "H", "0.01")
        outcomes = [first.result(), second.result()]
    assert sorted(status for status, _ in outcomes) == [201, 409], outcomes
    saved = next(result for status, result in outcomes if status == 201)
    assert saved["revision"] == 2 and "purchase_pack_rule" not in saved
    for role in ("purchase", "sales"):
        assert saved[role] == {**saved["stock"], "stock_per_unit": "1"}
    assert call(kg_path) == (200, saved)
    # Omitted increments and factors are 1.
    status, plain = call(kg_path, {"expected_revision": 2, "stock": {"unit": "EA"}, "sales": {"unit": "BAG"}})
    assert status == 201, (status, plain)
    assert plain["stock"] == {"unit": "EA", "increment": "1"}
    assert plain["sales"] == {"unit": "BAG", "increment": "1", "stock_per_unit": "1"}
    assert call(case_path) == (200, roles)

    # Units given with the registration become the first pack rule and unit roles in one step.
    at_registration = fixture["at_registration"]
    command = {**at_registration["request"], "sku": f"ROLE-{uuid4().hex[:16].upper()}"}
    steward = token(subject="synthetic-article-steward")  # May register, but not write units.
    assert call("/v1/articles:register", command, bearer=steward)[0] == 403
    for invalid in ({"stock": {"unit": "EA"}, "purchase": {"unit": "CASE", "stock_per_unit": "0.5"}},
                    {"stock": {"unit": missing}}):
        assert call("/v1/articles:register", {**command, "units": invalid})[0] == 422
    status, registered = call("/v1/articles:register", command)
    assert status == 201, (status, registered)
    path = f"/v1/articles/{registered['id']}"
    status, pack = call(f"{path}/purchase-pack-rule")
    assert status == 200 and pack["revision"] == 1 and pack["purchase_unit"] == "CASE", (status, pack)
    expected = deepcopy(at_registration["roles"])
    expected.update(article_id=registered["id"], purchase_pack_rule={"rule_id": pack["rule_id"], "revision": 1})
    assert call(f"{path}/unit-roles") == (200, expected)
    status, units = call("/v1/units", extra_headers={"Accept-Language": "de-DE,de;q=0.9"})
    assert status == 200 and {"code": "CASE", "name": "Karton", "standard": True} in units["units"], units
    print("Article unit roles retained exact conversion, defaults, scoped isolation and optimistic revisions")


if __name__ == "__main__":
    main()
