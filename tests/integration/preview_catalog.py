"""Verify the NovaMotion fixture catalog, its replay and scoped HTTP pages on disposable Compose."""
import json
import os
from pathlib import Path
from urllib.parse import urlencode

import manufacturing
from identity_fixture import token
from novamotion_seed import seed
from smoke import FOREIGN_ARTICLE_SCOPES, mongo_eval, request, wait_until_ready


FIXTURE = Path("fixtures/demo/novamotion/articles.json")
EMPTY = {"items": [], "next_after": None}


def catalog(bearer, **query):
    status, headers, page = request(f"/v1/articles?{urlencode(query)}", bearer=bearer)
    assert status == 200 and headers["Cache-Control"] == "no-store"
    return page


def verify_pages(reader, expected):
    unfiltered = catalog(reader)
    assert 0 < len(unfiltered["items"]) <= 25
    skus = [row["sku"] for row in unfiltered["items"]]
    assert skus == sorted(set(skus))
    matching = [row for row in expected if row["sku"].startswith("NM-")]
    position = None
    for offset in range(0, len(matching), 2):
        query = {"sku_prefix": "NM-", "limit": 2}
        if position is not None:
            query["after"] = position
        items = matching[offset:offset + 2]
        position = items[-1]["sku"] if offset + 2 < len(matching) else None
        assert catalog(reader, **query) == {"items": items, "next_after": position}
    assert catalog(reader, sku_prefix="NM-", limit=50) == {"items": matching, "next_after": None}
    assert catalog(reader, sku_prefix="NM-1", name="Base frame assembly") == {
        "items": [expected[1]], "next_after": None,
    }
    assert catalog(reader, sku_prefix="NM-2", name="Base frame assembly") == EMPTY
    assert catalog(reader, name="base frame assembly") == EMPTY
    assert catalog(reader, sku_prefix="NM-", after="NM-Z") == EMPTY


def search(bearer, query, *, limit=10, sku_first=False, expected=200, **options):
    payload = {"query": query, "limit": limit}
    if sku_first:
        payload["exact_sku_first"] = True
    status, headers, body = request(
        "/v1/articles:search", json.dumps(payload).encode(),
        bearer=bearer, **options,
    )
    assert status == expected, (query, expected, status, body)
    assert headers["Cache-Control"] == "no-store"
    return body


def verify_motor_catalog(reader, expected):
    writer = token()
    editor = token(subject="synthetic-editor")
    register = "/v1/articles:register"

    def create(sku, name):
        body = json.dumps({"sku": sku, "name": name}).encode()
        status, headers, article = request(register, body, bearer=writer)
        assert status == 201, (status, article)
        assert headers["Location"] == f"/v1/articles/{article['id']}"
        return article

    def summary(article):
        return {key: article[key] for key in ("id", "sku", "name", "revision")}

    seeded = next(row for row in expected if row["sku"] == "NM-MOTOR")
    assert seeded in search(reader, "motor")["matches"]
    assert seeded in search(reader, "SERVO MOT")["matches"]
    german = create("A518-DE", "Großer Motor für Förderanlage")
    english = create("A518-EN", "Motor for conveyor")
    twin = create("A518-TWIN", english["name"])
    german_summary = summary(german)
    assert german_summary in search(reader, "MOTOR GROSSER")["matches"]
    assert german_summary in search(reader, "fo\u0308rder")["matches"]
    assert {row["sku"] for row in search(reader, "motro")["matches"]} >= {
        german["sku"], english["sku"], seeded["sku"],
    }

    ordered = [german_summary, summary(english), summary(twin)]
    params = {"sort": "name", "sku_prefix": "A518-", "limit": 1}
    for index, row in enumerate(ordered):
        assert catalog(reader, **params) == {
            "items": [row], "next_after": row["sku"] if index < len(ordered) - 1 else None,
        }
        params.update(after=row["sku"], after_name=row["name"])
    assert catalog(reader, **params) == EMPTY
    assert catalog(reader, sort="name", name=english["name"], after=english["sku"],
                   after_name=english["name"]) == {"items": [summary(twin)], "next_after": None}

    search(reader, "   ", expected=422)
    assert search(reader, "zzzzzzzzzzzz") == {"matches": [], "truncated": False}
    for scope in FOREIGN_ARTICLE_SCOPES:
        search(reader, "motor", expected=403, scope=scope)
        assert search(writer, "förderanlage", scope=scope) == {"matches": [], "truncated": False}
        assert request(f"/v1/articles/{german['id']}", bearer=writer, scope=scope)[0] == 404
    assert request(register, b'{"sku":"A518-MISSING","name":" "}', bearer=writer)[0] == 422
    assert request(register, b'{"sku":"A518-DE","name":"Duplicate"}', bearer=writer)[0] == 409
    assert request(register, b'{"sku":"A518-DENIED","name":"Denied"}', bearer=reader)[0] == 403
    detail = f"/v1/articles/{german['id']}"
    edit = b'{"name":"Kompakter Stellantrieb","expectedRevision":1}'
    assert request(detail + "/rename", edit, bearer=reader)[0] == 403
    status, _, revised = request(detail + "/rename", edit, bearer=editor)
    assert (status, revised) == (200, {**german, "revision": 2, "name": "Kompakter Stellantrieb"})
    assert request(detail + "/rename", edit, bearer=editor)[0] == 409
    assert request(detail, bearer=reader)[2] == revised
    assert search(reader, "förderanlage") == {"matches": [], "truncated": False}
    assert search(reader, "stellantr") == {"matches": [summary(revised)], "truncated": False}

    # More exact name hits than a candidate lane can hold must not evict SKU=MOTOR.
    first_hit = create("A518-HIT-00", "motor")
    for index in range(1, 65):
        create(f"A518-HIT-{index:02d}", "motor")
    exact = create("MOTOR", "Spare drive")
    assert search(reader, "motor", limit=1)["matches"] == [summary(first_hit)]
    assert search(reader, "motor", limit=2, sku_first=True) == {
        "matches": [summary(exact), summary(first_hit)],
        "truncated": True,
    }


def verify_isolation(reader):
    register = token(subject="synthetic-registration")
    for scope in FOREIGN_ARTICLE_SCOPES:
        assert request("/v1/articles", bearer=reader, scope=scope)[0] == 403
        for sku in ("NM-1000", "NM-0PRIVATE"):
            status, _, _ = request(
                "/v1/articles:register", json.dumps({"sku": sku, "name": "Private record"}).encode(),
                bearer=register, scope=scope,
            )
            assert status == 201
        status, _, page = request("/v1/articles?sku_prefix=NM-", scope=scope)
        assert status == 200 and [row["sku"] for row in page["items"]] == ["NM-0PRIVATE", "NM-1000"]
    assert catalog(reader, name="Private record") == EMPTY
    assert catalog(reader, sku_prefix="NM-", limit=1)["next_after"] == "NM-1000"
    assert request("/v1/articles", bearer=None)[0] == 401
    assert request("/v1/articles", bearer=register)[0] == 403
    assert request("/v1/articles", bearer=reader, scope=None)[0] == 400
    for query in ("limit=0", "limit=51", "limit=1&limit=2", "sku_prefix=nm",
                  "sku_prefix=", "sku_prefix=NM-&after=X", "after=", "name=%20",
                  "name%5B%24regex%5D=.", "name=x&name=y", "tenant_id=other",
                  "sort=name&after=NM-1000", "sort=name&after_name=x", "sort=sku&after_name=x",
                  "sort=name&name=x&after_name=y&after=NM-1000", "sort=price", "q=motor",
                  "lifecycle=blocked", "criteria=%5B%5D"):
        assert request("/v1/articles?" + query, bearer=reader)[0] == 400


def verify_manufacturing(expected):
    writer = token()
    planner = token(subject="synthetic-bom-planner")
    status, products = manufacturing.request(manufacturing.PRODUCTS, credential=writer)
    assert status == 200
    assert {(p["sku"], p["revision"]) for p in products} == {("NM-1000", "A"), ("NM-2000", "A")}
    names = {row["sku"]: row["name"] for row in expected}
    covered = set()
    for product in products:
        sku = product["sku"]
        assert names[sku] == product["name"]
        covered.add(sku)
        status, plan = manufacturing.request(
            f"/v1/manufacturing/explosions?sku={sku}&revision={product['revision']}",
            credential=planner,
        )
        assert status == 200, plan
        parts = plan["tree"][:]
        while parts:
            part = parts.pop()
            covered.add(part["sku"])
            assert names[part["sku"]] == part["name"]
            parts.extend(part["children"])
    assert set(names) - covered == {"SVC-COMMISSION"}


def verify_unavailable(compose, reader, row):
    identifier = json.dumps(row["id"])
    try:
        assert mongo_eval(
            compose, f'print(db.articles.updateOne({{_id: {identifier}}}, '
            '{$set: {revision: "unreadable"}}).modifiedCount)',
        ) == 1
        status, headers, problem = request("/v1/articles?sku_prefix=NM-", bearer=reader)
        assert status == 503 and problem == {"type": "about:blank", "title": "Service Unavailable",
                                             "status": 503, "detail": "Persistence unavailable"}
        assert headers.get_content_type() == "application/problem+json"
        assert headers["Cache-Control"] == "no-store"
        assert search(reader, row["sku"], sku_first=True, expected=503) == problem
    finally:
        assert mongo_eval(
            compose, f"print(db.articles.updateOne({{_id: {identifier}}}, "
            f"{{$set: {{revision: {row['revision']}}}}}).matchedCount)",
        ) == 1


def main():
    if compose_bin := os.getenv("COMPOSE_BIN"):
        compose = [compose_bin]
    else:
        compose = ["docker", "compose", "-f", "compose.yaml", "-f", "compose.manufacturing.yaml"]
        if env_file := os.getenv("NABS_TEST_ENV_FILE"):
            compose += ["--env-file", env_file]
    wait_until_ready()
    reader = token(subject="synthetic-reader")
    fixture = sorted(json.loads(FIXTURE.read_text()), key=lambda row: row["sku"])
    seed("master-data")
    expected = []
    for row in fixture:
        status, _, article = request(f"/v1/articles:find-by-sku?sku={row['sku']}", bearer=reader)
        assert status == 200 and (article["name"], article["revision"]) == (row["name"], 1), article
        expected.append({key: article[key] for key in ("id", "sku", "name", "revision")})
    # Other application fixtures may already be present in the CI stack.
    seeded = {"items": [row for row in expected if row["sku"].startswith("NM-")], "next_after": None}
    assert catalog(reader, sku_prefix="NM-") == seeded
    assert catalog(reader, sku_prefix="SVC-")["items"] == expected[-1:]
    seed("master-data")
    assert catalog(reader, sku_prefix="NM-") == seeded
    ids = json.dumps([row["id"] for row in expected])
    assert mongo_eval(
        compose, f"print(db.outbox.countDocuments({{'payload.articleId': {{$in: {ids}}}}}))",
    ) == len(expected)
    verify_pages(reader, expected)
    verify_manufacturing(expected)
    verify_isolation(reader)
    verify_unavailable(compose, reader, expected[0])
    verify_motor_catalog(reader, expected)
    assert catalog(reader, sku_prefix="NM-") == seeded
    print("Catalog seed replay, scoped pagination, motor search/edit, owner BOM links and unavailable evidence passed")


if __name__ == "__main__":
    main()
