"""Live owner contract proof; run by partners.py in the Compose core lane."""

from concurrent.futures import ThreadPoolExecutor
import json
import os
import subprocess
from urllib.parse import urlencode
from uuid import uuid4

from identity_fixture import ACTOR, ORGANIZATION, OTHER_ORGANIZATION, OTHER_TENANT, TENANT, token
from smoke import request, wait_until_ready


def get(path, bearer, scope, expected=200):
    status, _, body = request(path, bearer=bearer, scope=scope)
    assert status == expected, (path, scope, expected, status)
    return body


def pages(path, bearer, scope, key, *, limit=7, **filters):
    """Bound the walk and verify ordered, advancing cursors."""
    after = None
    by_name = filters.get("sort") == "name"
    for _ in range(250):
        query = {"limit": limit, **filters}
        if after is not None:
            query["after"] = after[-1]
            if by_name:
                query["after_name"] = after[0]
        page = get(f"{path}?{urlencode(query)}", bearer, scope)
        items = page["items"]
        keys = [(item["name"], item[key]) if by_name else (item[key],) for item in items]
        assert keys == sorted(set(keys)) and len(items) <= limit
        assert after is None or all(position > after for position in keys)
        yield from items
        if page["next_after"] is None:
            return
        after = keys[-1]
        assert len(items) == limit and page["next_after"] == after[-1]
    raise AssertionError(f"Too many pages for {path}")


def verify_catalog():
    own = (TENANT, ORGANIZATION)
    neighbor = (TENANT, OTHER_ORGANIZATION)
    other_tenant = (OTHER_TENANT, ORGANIZATION)
    writer = token()
    foreign = token(subject="synthetic-foreign-master-data-steward")
    registrar = token(subject="synthetic-foreign-supplier-writer")
    prefix = f"ZZ-PC-{uuid4().hex[:8].upper()}"
    billing = {"street": "Market Street 1", "postal_code": "01067", "city": "Dresden", "country": "DE"}
    delivery = {**billing, "street": "Workshop Road 3"}
    profile = {"contact": "Dispatch", "address": billing, "delivery_address": delivery,
               "payment_days": 30, "currency": "EUR", "language": "de"}

    def call(path, *, body=None, expected=200, bearer=writer, scope=own):
        data = json.dumps(body).encode() if body is not None else None
        status, _, response = request(path, data, bearer=bearer, scope=scope)
        assert status == expected, (path, expected, status)
        return response

    def create_rows(count, bearer, scope):
        rows = []
        for index in range(count):
            # Reverse name groups relative to code, with repeated names crossing page boundaries.
            roles = (["customer"], ["supplier"], ["customer", "supplier"])[index % 3]
            row = {"code": f"{prefix}-{index:03}", "name": f"Große Werke {7 - index % 8}", "roles": roles}
            if index == 0:
                row["profile"] = profile
            rows.append(call("/v1/partners:register", body=row, expected=201, bearer=bearer, scope=scope))
        return rows

    primary = create_rows(240, writer, own)
    secondary = create_rows(120, foreign, neighbor)
    external = create_rows(1, foreign, other_tenant)[0]
    path = "/v1/partners"
    browse = f"{path}?{urlencode({'query': prefix.lower(), 'sort': 'name', 'limit': 7})}"
    first_page = call(browse)
    assert first_page == call(browse)

    def walk(bearer, scope, **filters):
        return list(pages(path, bearer, scope, "code", limit=7, **filters))

    def by_name(row):
        return row["name"], row["code"]

    assert walk(writer, own, query=prefix.lower()) == primary
    assert walk(writer, own, query=prefix.lower(), sort="name") == sorted(primary, key=by_name)
    assert walk(foreign, neighbor, query=prefix.lower(), sort="name") == sorted(secondary, key=by_name)
    assert walk(foreign, other_tenant, query=prefix.lower()) == [external]
    for role in ("customer", "supplier"):
        expected = [row for row in primary if role in row["roles"] and row["name"].endswith(" 7")]
        # Whole normalized name also matches the token lane; each row appears once.
        assert walk(writer, own, query=" GROSSE WERKE 7 ", role=role, sort="name") == expected

    call(browse, expected=401, bearer=None)
    call(browse, expected=403, bearer=token(subject="synthetic-reader"))
    call(browse, expected=403, scope=neighbor)
    call(browse, expected=403, scope=other_tenant)
    for params in ({"query": "\u2000"}, {"query": "Werk\n"}, {"limit": 51},
                   {"sort": "name", "after": primary[0]["code"]},
                   {"sort": "name", "after_name": "Große Werke"},
                   {"sort": "code", "after_name": "Große Werke"}):
        call(f"{path}?{urlencode(params)}", expected=400)
    assert call(f"{path}?query=ZZ-UNMATCHED-CATALOG") == {"items": [], "next_after": None}

    # The next number continues what most partners of a role have.
    for role in ("customer", "supplier"):
        assert call(f"{path}:next-code?role={role}") == {"code": f"{prefix}-240"}
    assert call(f"{path}:next-code?role=customer", bearer=foreign, scope=neighbor) == {"code": f"{prefix}-120"}
    call(f"{path}:next-code", expected=400)
    call(f"{path}:next-code?role=customer", expected=403, bearer=token(subject="synthetic-reader"))

    row = primary[0]
    detail = f"{path}/{row['id']}"
    assert call(detail) == row
    edit = {"expected_revision": 1, "name": f"A Precision Service {prefix}", "profile_details": {
        "contact": f"Service Desk, desk.{prefix.lower()}@example.com", "payment_days": 45, "currency": "CHF", "language": "fr",
    }}

    def update(location=detail, body=edit, expected=204, **context):
        return call(f"{location}/update-details", body=body, expected=expected, **context)

    update(expected=401, bearer=None)
    update(expected=403, bearer=token(subject="synthetic-partner-steward"))
    update(f"{path}/{secondary[0]['id']}", expected=403, bearer=registrar, scope=neighbor)
    for scope in (neighbor, other_tenant):
        assert update(expected=404, bearer=foreign, scope=scope) == update(
            f"{path}/{uuid4()}", expected=404, bearer=foreign, scope=scope)
    for extra in ({"code": "OTHER"}, {"roles": ["supplier"]}, {"name": "\u2000"},
                  {"expected_revision": 0}, {"expected_revision": 4294967295},
                  {"profile_details": {**edit["profile_details"], "payment_days": 366}},
                  {"profile_details": {**edit["profile_details"], "address": billing}}):
        update(body={**edit, **extra}, expected=422)
    bare = primary[1]
    bare_detail = f"{path}/{bare['id']}"
    update(bare_detail, expected=409)
    assert call(bare_detail) == bare
    assert call(detail) == row

    def competing_update(_):
        return request(f"{detail}/update-details", json.dumps(edit).encode(), bearer=writer)[0]

    with ThreadPoolExecutor(max_workers=2) as pool:
        assert sorted(pool.map(competing_update, range(2))) == [204, 409]
    update(expected=409)
    edited = {**row, "name": edit["name"], "revision": 2, "updated_by": ACTOR,
              "profile": {**profile, **edit["profile_details"]},
              "contacts": [{"name": "Service Desk", "email": f"desk.{prefix.lower()}@example.com"}]}
    assert call(detail) == edited
    call(f"{detail}/assign-role", body={"expected_revision": 1, "role": "supplier"}, expected=409)
    call(f"{detail}/assign-role", body={"expected_revision": 2, "role": "supplier"}, expected=204)
    edited.update(revision=3, roles=["customer", "supplier"])
    assert call(detail) == edited
    update(bare_detail, body={"expected_revision": 1, "name": f"Solo Desk {prefix}", "profile_details": None})
    assert call(bare_detail) == {**bare, "name": f"Solo Desk {prefix}", "revision": 2, "updated_by": ACTOR}

    fresh_name = f"{path}?{urlencode({'query': edit['name'], 'role': 'supplier'})}"
    old_name = f"{path}?{urlencode({'query': row['name']})}"
    modified_page = call(browse)
    assert modified_page != first_page
    assert call(fresh_name) == {"items": [edited], "next_after": None}
    assert all(item["id"] != row["id"] for item in walk(writer, own, query=row["name"]))
    assert call("/v1/partners:search", body={"query": edit["name"], "role": "supplier"}) == {
        "matches": [{key: edited[key] for key in ("id", "code", "name", "roles")}], "truncated": False,
    }
    # The number without its prefix finds the partner too.
    digits = edited["code"].rsplit("-", 1)[1]
    found = call("/v1/partners:search", body={"query": digits, "role": "supplier", "limit": 20})
    assert edited["id"] in [match["id"] for match in found["matches"]], found
    # So does the whole mail address of its contact, but not a part of it.
    address = f"Desk.{prefix.lower()}@example.com"
    for query, wanted in ((address, [edited["id"]]), (address[1:], []), (address[:-1], [])):
        found = call("/v1/partners:search", body={"query": query, "role": "supplier"})
        assert [match["id"] for match in found["matches"]] == wanted, (query, found)
        # No role searches customers and suppliers alike.
        assert call("/v1/partners:search", body={"query": query}) == found

    old_name_page = call(old_name)
    compose = [os.environ["COMPOSE_BIN"]] if "COMPOSE_BIN" in os.environ else ["docker", "compose"]
    subprocess.run([*compose, "restart", "master-data"], check=True, timeout=40)
    wait_until_ready()
    assert call(detail) == edited
    assert call(browse) == modified_page
    assert call(fresh_name) == {"items": [edited], "next_after": None}
    assert call(old_name) == old_name_page
    print("Partner catalog: scoped paging across 361 partners, revisioned edits and restart passed")
