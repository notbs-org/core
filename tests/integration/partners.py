import json
from concurrent.futures import ThreadPoolExecutor
from uuid import uuid4

from identity_fixture import ACTOR, ORGANIZATION, OTHER_ORGANIZATION, OTHER_TENANT, PARTNER_STEWARD, TENANT, token
from partner_catalog import verify_catalog
from smoke import DEFAULT_BEARER, request, wait_until_ready


def main():
    wait_until_ready()
    path = "/v1/partners:register"
    partner = {"code": f"BP-{uuid4().hex[:16].upper()}",
               "name": "Example Trading", "roles": ["customer", "supplier"]}

    def register(body, **kwargs):
        return request(path, json.dumps(body).encode(), **kwargs)

    assert register(partner, bearer=None)[0] == 401
    reader = token(subject="synthetic-reader")
    assert register(partner, bearer=reader)[0] == 403
    for invalid in ({"roles": []}, {"roles": ["customer", "customer"]},
                    {"roles": ["other"]}, {"tenant_id": str(uuid4())},
                    {"name": "\u2000"}, {"code": "BP\n"}):
        assert register({**partner, **invalid})[0] == 422

    status, headers, created = register(partner)
    assert status == 201
    assert all(created[key] == value for key, value in partner.items())
    assert created["revision"] == created["schema_version"] == 1
    location = f"/v1/partners/{created['id']}"
    assert headers["Location"] == location
    assert request(location, bearer=None)[0] == 401
    assert request(location, bearer=reader)[0] == 403
    assert request(location)[2] == created
    assert register({**partner, "roles": ["supplier"]})[0] == 409
    assert register({**partner, "code": f"BP-{uuid4().hex[:16].upper()}",
                     "roles": ["supplier"]})[0] == 201

    billing = {"street": "Market Street 1", "postal_code": "01067", "city": "Dresden", "country": "DE"}
    delivery = {**billing, "street": "Industrial Road 2"}
    addresses = {"billing": billing, "delivery": delivery}
    profile = {"contact": "Dispatch", "address": billing, "delivery_address": billing,
               "payment_days": 30, "currency": "EUR", "language": "de"}

    def command(location, action, revision=1, *, bearer=DEFAULT_BEARER, scope=(TENANT, ORGANIZATION), **fields):
        body = {"expected_revision": revision, **fields}
        return request(f"{location}/{action}", json.dumps(body).encode(), bearer=bearer, scope=scope)

    # Existing v1 profiles remain readable, with both views tracking the same address.
    code = f"BP-{uuid4().hex[:16].upper()}"
    status, headers, legacy = register({**partner, "code": code, "roles": ["customer"], "profile": profile})
    assert status == 201 and legacy["profile"] == profile
    legacy_location = headers["Location"]
    assert command(legacy_location, "assign-role", role="supplier", bearer=reader)[0] == 403
    assert command(legacy_location, "set-addresses", addresses=addresses, bearer=reader)[0] == 403
    assert command(legacy_location, "assign-role", role="other")[0] == 422
    assert command(legacy_location, "assign-role", role="supplier", tenant_id=str(uuid4()))[0] == 422
    assert command(legacy_location, "set-addresses", revision=0, addresses=addresses)[0] == 422
    invalid = {**addresses, "delivery": {**delivery, "country": "de"}}
    assert command(legacy_location, "set-addresses", addresses=invalid)[0] == 422
    assert command(legacy_location, "assign-role", role="customer")[0] == 409
    assert request(legacy_location)[2] == legacy

    # Two authorized writers racing on revision 1 cannot both commit.
    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(lambda _: command(legacy_location, "assign-role", role="supplier"), range(2)))
    assert sorted(result[0] for result in results) == [204, 409]
    assert next(result[2] for result in results if result[0] == 204) is None
    assigned = request(legacy_location)[2]
    assert assigned == {**legacy, "roles": ["customer", "supplier"], "revision": 2, "updated_by": ACTOR}
    assert command(legacy_location, "set-addresses", addresses=addresses)[0] == 409
    assert request(legacy_location)[2] == assigned
    status, _, body = command(legacy_location, "set-addresses", revision=2, addresses=addresses)
    assert status == 204 and body is None
    changed = request(legacy_location)[2]
    assert changed == {**assigned, "revision": 3, "addresses": addresses,
                       "profile": {**profile, "delivery_address": delivery}}

    # A partner without a contact profile can also have addresses.
    steward = token(subject="synthetic-partner-steward")
    status, _, body = command(location, "set-addresses", addresses=addresses, bearer=steward)
    assert status == 204 and body is None
    assert request(location, bearer=steward)[0] == 403
    updated = request(location)[2]
    assert updated == {**created, "revision": 2, "addresses": addresses, "updated_by": PARTNER_STEWARD}

    # The first contact and payment terms of a partner without a profile build one from its addresses.
    terms = {"contact": "Purchasing desk", "payment_days": 14, "currency": "EUR", "language": "en"}
    status, _, bare = register({**partner, "code": f"BP-{uuid4().hex[:16].upper()}", "roles": ["customer"]})
    assert status == 201
    bare_location = f"/v1/partners/{bare['id']}"
    details = {"name": bare["name"], "profile_details": terms}
    assert command(bare_location, "update-details", **details)[0] == 409
    assert command(bare_location, "set-addresses", addresses=addresses)[0] == 204
    assert command(bare_location, "update-details", revision=2, **details)[0] == 204
    profiled = request(bare_location)[2]
    assert profiled == {**bare, "revision": 3, "addresses": addresses, "updated_by": ACTOR,
                        "profile": {**terms, "address": billing, "delivery_address": delivery},
                        "contacts": [{"name": "Purchasing desk"}]}
    later = {**terms, "payment_days": 30}
    assert command(bare_location, "update-details", revision=3, name=bare["name"], profile_details=later)[0] == 204
    assert request(bare_location)[2]["profile"]["payment_days"] == 30
    # Omitted terms get the company defaults; an omitted contact is removed.
    assert command(bare_location, "update-details", revision=4, name=bare["name"], profile_details={})[0] == 204
    defaulted = request(bare_location)[2]["profile"]
    assert "contact" not in defaulted and (defaulted["payment_days"], defaulted["currency"]) == (30, "EUR")
    assert defaulted["language"] == ("de" if billing["country"] == "DE" else "en")

    # Several people to talk to; the first is the one documents name.
    erika = {"name": "Erika Muster", "role": "Purchasing", "email": "erika@example.com", "phone": "+49 711 1234"}
    desk = {"name": "Service desk", "email": f"desk-{uuid4().hex[:12]}@example.com"}
    assert command(bare_location, "set-contacts", revision=5, contacts=[erika], bearer=reader)[0] == 403
    assert command(bare_location, "set-contacts", revision=5, contacts=[{**erika, "email": "erika"}])[0] == 422
    assert command(bare_location, "set-contacts", revision=4, contacts=[erika])[0] == 409
    assert command(bare_location, "set-contacts", revision=5, contacts=[erika, desk])[0] == 204
    several = request(bare_location)[2]
    assert several["contacts"] == [erika, desk]
    assert several["profile"]["contact"] == "Erika Muster <erika@example.com>"
    found = request("/v1/partners:search", json.dumps({"query": desk["email"], "limit": 5}).encode())[2]
    assert [match["id"] for match in found["matches"]] == [bare["id"]]
    # Another program that only knows the one contact changes it: the others stay.
    assert command(bare_location, "update-details", revision=6, name=bare["name"],
                   profile_details={"contact": "Anna Neu"})[0] == 204
    assert [one["name"] for one in request(bare_location)[2]["contacts"]] == \
        ["Anna Neu", "Erika Muster", "Service desk"]

    foreign_steward = token(subject="synthetic-foreign-master-data-steward")
    missing_location = f"/v1/partners/{uuid4()}"
    missing_status, _, missing = command(missing_location, "assign-role", role="supplier")
    assert missing_status == 404
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)):
        context = {"scope": scope, "bearer": foreign_steward}
        status, headers, foreign = register(partner, **context)
        assert status == 201 and foreign["id"] != created["id"]
        foreign_location = headers["Location"]
        assert request(foreign_location, **context)[2] == foreign
        assert request(foreign_location)[0] == request(location, **context)[0] == 404
        assert command(location, "set-addresses", revision=2, addresses=addresses, **context)[0] == 404
        denied_status, _, denied = command(foreign_location, "assign-role", role="supplier")
        assert denied_status == 404 and denied == missing
        page = request(f"/v1/partners?role=customer&after={partner['code'][:-1]}", **context)[2]
        assert foreign in page["items"] and updated not in page["items"]
        if scope == (TENANT, OTHER_ORGANIZATION):
            registrar = token(subject="synthetic-foreign-supplier-writer")
            assert request(foreign_location, bearer=registrar, scope=scope)[0] == 200
            assert command(foreign_location, "assign-role", role="supplier", bearer=registrar, scope=scope)[0] == 403
            assert command(foreign_location, "set-addresses", addresses=addresses,
                           bearer=registrar, scope=scope)[0] == 403
    assert request(location)[2] == updated
    supplier_page = request(f"/v1/partners?role=supplier&after={code[:-1]}")[2]
    assert changed in supplier_page["items"]
    check_merge(register, reader)
    print("Master Data business partner and scope checks passed")
    verify_catalog()


def check_merge(register, reader):
    """A duplicate merged into the partner kept leaves lists; both stay readable by ID."""
    def merge(body, **kwargs):
        return request("/v1/partners:merge", json.dumps(body).encode(), **kwargs)

    stem = uuid4().hex[:12].upper()
    kept = register({"code": f"MK-{stem}", "name": "Merge Keep", "roles": ["customer"]})[2]
    duplicate = register({"code": f"MD-{stem}", "name": "Merge Keep", "roles": ["customer", "supplier"]})[2]
    contacts = [{"name": "Max Beispiel", "phone": "+49 711 99"}]
    body = json.dumps({"expected_revision": 1, "contacts": contacts}).encode()
    assert request(f"/v1/partners/{duplicate['id']}/set-contacts", body)[0] == 204
    pair = {"duplicate_id": duplicate["id"], "kept_id": kept["id"]}
    assert merge(pair, bearer=reader)[0] == 403
    assert merge({**pair, "kept_id": duplicate["id"]})[0] == 422
    status, _, merged = merge(pair)
    assert status == 200 and merged["kept"]["code"] == kept["code"], merged
    assert merged["merged"]["id"] == duplicate["id"] and merged["replayed"] is False
    assert merge(pair)[2]["replayed"] is True
    assert merge({"duplicate_id": kept["id"], "kept_id": duplicate["id"]})[0] == 422
    assert request(f"/v1/partners/{duplicate['id']}")[2]["merged_into"]["code"] == kept["code"]
    saved = request(f"/v1/partners/{kept['id']}")[2]
    assert saved["merged"] == [{"id": duplicate["id"], "code": duplicate["code"], "name": duplicate["name"]}]
    # The kept partner stays findable as what the duplicate was, with the people known there.
    assert saved["contacts"] == contacts
    assert (saved["roles"], saved["revision"]) == (["customer", "supplier"], 2)
    page = request(f"/v1/partners?role=customer&after=MD-{stem[:-1]}&limit=50")[2]
    assert all(item["id"] != duplicate["id"] for item in page["items"])


if __name__ == "__main__":
    main()
