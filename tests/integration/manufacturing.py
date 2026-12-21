"""Verify the seeded NovaMotion price catalog and structures through the running Manufacturing API."""
import json
import os
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from identity_fixture import EXTERNAL_ORGANIZATION, ORGANIZATION, OTHER_TENANT, TENANT, token
from smoke import wait_until_ready


URL = f"http://127.0.0.1:{os.getenv('NABS_MANUFACTURING_PORT', '8090')}"
PRODUCTS = "/v1/manufacturing/products"
BOMS = "/v1/manufacturing/boms"
EXPLOSION = "/v1/manufacturing/explosions?sku=NM-1000&revision=A&quantity=10"


def request(path, *, credential=None, tenant=TENANT, organization=ORGANIZATION, data=None):
    headers = {"X-Nabs-Tenant": tenant, "X-Nabs-Organization": organization}
    if credential is not None:
        headers["Authorization"] = f"Bearer {credential}"
    if data is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(data).encode()
    try:
        with urlopen(Request(URL + path, headers=headers, data=data), timeout=10) as response:
            return response.status, json.load(response)
    except HTTPError as error:
        body = error.read()
        return error.status, json.loads(body) if body else None


def main():
    wait_until_ready(URL)
    planner = token(subject="synthetic-bom-planner")
    for path in (PRODUCTS, EXPLOSION):
        assert request(path)[0] == 401
        assert request(path, credential=token(subject="synthetic-reader"))[0] == 403
    status, products = request(PRODUCTS, credential=planner)
    assert status == 200
    assert [(product["sku"], product["revision"], product["price_eur"]) for product in products] == [
        ("NM-1000", "A", "2490.00"), ("NM-2000", "A", "890.00"),
    ]
    # The seed is per company: a company without one has no catalog.
    assert request(PRODUCTS, credential=planner, tenant=OTHER_TENANT, organization=EXTERNAL_ORGANIZATION)[0] == 404

    status, result = request(EXPLOSION, credential=planner)
    assert status == 200, result
    assert result["root"]["source"] == "seeded", result["root"]
    assert {row["sku"]: row["quantity"] for row in result["materials"]} == {
        "NM-CABLE": "10", "NM-COUPLING": "10", "NM-ENDPLATE": "20",
        "NM-MOTOR": "10", "NM-PACK": "10", "NM-PROFILE": "20",
        "NM-RAIL": "20", "NM-SCREW": "120", "NM-SENSOR": "20", "NM-SPINDLE": "10",
    }, result["materials"]
    assert sorted(row["sku"] for row in result["assemblies"]) == ["NM-1100", "NM-1200"]
    status, detail = request(f"{BOMS}/NM-1100/A", credential=planner)
    assert status == 200 and detail["status"] == "released" and detail["source"] == "seeded", detail
    assert request(f"{BOMS}/NM-1000/B", credential=planner)[0] == 404
    # A seeded revision is read-only baseline data: its pin cannot be drafted again.
    author = token(subject="synthetic-bom-author")
    status, refused = request(BOMS, credential=author, data={"sku": "NM-1100", "revision": "A"})
    assert status == 409 and refused["code"] == "pin_exists", refused
    print("Seeded price catalog, seeded structures, gross requirements and denials passed")


if __name__ == "__main__":
    main()
