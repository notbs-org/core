"""Scoped Sales drafts, exact snapshots and safe retry against live owners."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
import subprocess
from urllib.parse import urlencode
from uuid import uuid4

from identity_fixture import (EXTERNAL_ORGANIZATION, ORGANIZATION, OTHER_ORGANIZATION,
                              OTHER_TENANT, TENANT, token)
from smoke import request, wait_until_ready


ORIGIN = f"http://127.0.0.1:{os.getenv('NABS_SALES_PORT', '8092')}"
MANUFACTURING = f"http://127.0.0.1:{os.getenv('NABS_MANUFACTURING_PORT', '8090')}"
ORDERS = "/v1/sales/orders"
COMPOSE = [
    "docker", "compose", "-f", "compose.yaml", "-f", "compose.manufacturing.yaml",
    "-f", "compose.sales.yaml",
]


def post(document, **options):
    return request(ORDERS, json.dumps(document).encode(), origin=ORIGIN, **options)


def directory(**query):
    return request(f"/v1/sales/order-directory?{urlencode(query)}", origin=ORIGIN)


def verify_owner_denials(draft):
    partner = f"/v1/partners/{draft['customer_id']}"
    products = "/v1/manufacturing/products"
    for missing_grant, expected in (("partner-read", (403, 200)), ("plan-read", (200, 403))):
        bearer = token(subject=f"synthetic-sales-without-{missing_grant}")
        upstream = (request(partner, bearer=bearer)[0],
                    request(products, bearer=bearer, origin=MANUFACTURING)[0])
        assert upstream == expected, f"Missing {missing_grant}: expected {expected}, got {upstream}"
        assert post(draft, bearer=bearer)[0] == 403, f"Sales accepted a caller missing {missing_grant}"
    assert request(f"{ORDERS}/{draft['id']}", origin=ORIGIN)[0] == 404


def verify_order_read_boundary(detail, saved):
    status, headers, body = request(detail, origin=ORIGIN)
    assert (status, body) == (200, saved)
    assert headers.get_all("Cache-Control") == ["no-store"]
    assert headers.get_all("WWW-Authenticate") is None

    for expected, options in (
        (401, {"bearer": None, "scope": None}),
        (401, {"bearer": "invalid"}),
        (400, {"scope": None}),
        (400, {"scope": ("invalid", ORGANIZATION)}),
        (403, {"bearer": token(subject="synthetic-reader")}),
        (404, {"scope": (OTHER_TENANT, EXTERNAL_ORGANIZATION)}),
    ):
        status, headers, body = request(detail, origin=ORIGIN, **options)
        assert status == expected and body["status"] == expected, (expected, status, body)
        assert headers.get_all("Cache-Control") == ["no-store"], expected
        assert headers.get_all("WWW-Authenticate") == (["Bearer"] if expected == 401 else None), expected


def main():
    wait_until_ready(ORIGIN)
    status, _, partners = request("/v1/partners?role=customer&after=BZ")
    assert status == 200
    atlas = next(partner for partner in partners["items"] if partner["code"] == "CUS-ATLAS")
    status, _, suppliers = request("/v1/partners?role=supplier&after=SUP-")
    assert status == 200
    # Earlier partner tests create randomly ordered dual-role partners with valid profiles.
    # Use a known supplier-only seed, never the first arbitrary supplier in the directory.
    supplier = next((partner for partner in suppliers["items"]
                     if partner["code"] == "SUP-ALUFORM"), None)
    assert supplier is not None, "Missing seeded supplier SUP-ALUFORM"
    assert supplier["roles"] == ["supplier"] and supplier["profile"]["currency"] == "EUR"
    draft = {"id": str(uuid4()), "customer_id": atlas["id"],
             "sku": "NM-1000", "product_revision": "A", "quantity": {"value": "10", "unit": "EA"}}
    verify_owner_denials(draft)
    for change in ({"unit_price": "1.00"}, {"status": "confirmed"}, {"pieces": "10"},
                   {"quantity": "10"}, {"quantity": {"value": "10.0", "unit": "EA"}},
                   {"quantity": {"value": 10, "unit": "EA"}}):
        assert post({**draft, **change})[0] == 400
    missing_partner = str(uuid4())
    assert request(f"/v1/partners/{missing_partner}")[0] == 404
    for change in ({"quantity": {"value": "1000001", "unit": "EA"}},
                   {"quantity": {"value": "0", "unit": "EA"}},
                   {"quantity": {"value": "1.5", "unit": "EA"}},
                   {"quantity": {"value": "10", "unit": "KG"}}, {"product_revision": "a"},
                   {"customer_id": missing_partner}, {"customer_id": supplier["id"]}):
        status, _, _ = post({**draft, **change})
        assert status == 422, f"Invalid Sales draft field {next(iter(change))}: expected 422, got {status}"

    with ThreadPoolExecutor(max_workers=2) as pool:
        outcomes = list(pool.map(post, [draft, draft]))
    assert sorted(outcome[0] for outcome in outcomes) == [200, 201]
    _, headers, saved = outcomes[0]
    assert headers["Cache-Control"] == "no-store"
    assert saved == outcomes[1][2] and saved["id"] == draft["id"]
    assert saved["revision"] == 1 and saved["status"] == "draft"
    assert saved["customer"]["profile"] == atlas["profile"]
    assert saved["customer"]["id"] == atlas["id"]
    assert saved["currency"] == "EUR"
    assert saved["total"] == {"amount": "24900.00", "currency": "EUR"}
    assert saved["line"]["quantity"] == {"value": "10", "unit": "EA"}
    assert saved["line"]["unit_price"] == {
        "amount": "2490", "currency": "EUR", "per": {"value": "1", "unit": "EA"}}
    assert saved["line"]["net"] == saved["total"]
    assert "pieces" not in saved["line"] and "unit" not in saved["line"]
    assert post({**draft, "quantity": {"value": "11", "unit": "EA"}})[0] == 409
    detail = f"{ORDERS}/{draft['id']}"
    verify_order_read_boundary(detail, saved)
    foreign = (OTHER_TENANT, EXTERNAL_ORGANIZATION)
    assert request(ORDERS, scope=foreign, origin=ORIGIN)[2] == {"items": [], "next_after": None}
    assert request(ORDERS, json.dumps(draft).encode(), scope=foreign, origin=ORIGIN)[0] == 403
    scoped_reader = token(subject="synthetic-admission-operator")
    for foreign in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)):
        assert request(detail, scope=foreign, bearer=scoped_reader, origin=ORIGIN)[0] == 404

    second = {**draft, "id": str(uuid4()), "quantity": {"value": "1", "unit": "EA"}}
    assert post(second)[0] == 201
    # Newest first; the next page goes on with what was created before.
    status, _, page = request(f"{ORDERS}?limit=1", origin=ORIGIN)
    assert status == 200 and page["items"][0]["id"] == second["id"] == page["next_after"]
    status, _, page = request(f"{ORDERS}?limit=1&after={second['id']}", origin=ORIGIN)
    assert status == 200 and page["items"][0]["id"] == draft["id"]

    status, _, first_page = directory(customer_code=atlas["code"], limit=1)
    assert status == 200 and len(first_page["items"]) == 1
    after = first_page["items"][0]["order"]["id"]
    assert first_page["next_after"] == after
    status, _, second_page = directory(customer_code=atlas["code"], limit=1, after=after)
    assert status == 200 and len(second_page["items"]) == 1
    assert [after, second_page["items"][0]["order"]["id"]] == [second["id"], draft["id"]]
    expected = {"items": [{"order_number": None, "order": saved}], "next_after": None}
    assert directory(order_id=draft["id"])[2] == expected
    assert directory(order_id=draft["id"], after=draft["id"])[2] == {"items": [], "next_after": None}
    for query in ({"customer_id": atlas["id"]}, {"sku": "NM-1000"}):
        assert expected["items"][0] in directory(**query, limit=50)[2]["items"]
    for query in ({"customer_id": atlas["id"], "customer_code": atlas["code"]},
                  {"order_number": "SO-00000000"}, {"sku": "$ne"}, {"limit": 51}):
        assert directory(**query)[0] == 400

    # An order takes the offer a quotation would carry; its own prices need no catalog.
    offered = {"id": str(uuid4()), "offer": {
        "customer_id": atlas["id"], "discount_percent": "10", "delivery_date": "2099-01-15",
        "lines": [{"title": "Commissioning", "quantity": {"value": "1", "unit": "LS"},
                   "unit_price": {"amount": "1250", "currency": "EUR",
                                  "per": {"value": "1", "unit": "LS"}}}]}}
    status, _, order = post(offered)
    assert status == 201 and order["status"] == "draft", (status, order)
    assert order["total"] == {"amount": "1125.00", "currency": "EUR"}
    assert order["delivery_date"] == "2099-01-15"
    assert post(offered)[0] == 200
    empty = {**offered, "id": str(uuid4()), "offer": {**offered["offer"], "lines": []}}
    assert post(empty)[0] == 422

    during_outage = {**draft, "id": str(uuid4())}
    try:
        subprocess.run([*COMPOSE, "stop", "manufacturing"], check=True, timeout=40)
        assert request("/health/ready", bearer=None, origin=ORIGIN)[0] == 204
        status, _, retry = post(draft)
        assert status == 200 and retry == saved
        assert post(during_outage)[0] == 503
        assert request(f"{ORDERS}/{during_outage['id']}", origin=ORIGIN)[0] == 404
        assert directory(order_id=draft["id"])[2] == expected
    finally:
        subprocess.run([*COMPOSE, "start", "manufacturing"], check=True, timeout=40)
    wait_until_ready(MANUFACTURING)
    status, _, recovered = post(during_outage)
    assert status == 201 and recovered["customer"] == saved["customer"]
    assert recovered["line"]["product_revision"] == "A"
    subprocess.run([*COMPOSE, "restart", "sales"], check=True, timeout=40)
    wait_until_ready(ORIGIN)
    assert request(detail, origin=ORIGIN)[2] == saved
    print("Sales exact snapshots, concurrent retry, pagination, tenant isolation and restart checks passed")


if __name__ == "__main__":
    main()
