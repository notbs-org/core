"""Exercise the combined catalog through the scoped Master Data HTTP owner."""

import json
from concurrent.futures import ThreadPoolExecutor
from statistics import median
from time import perf_counter
from urllib.parse import urlencode
from uuid import uuid4

from article_classification import ATTRIBUTES, CATALOG_READER, CLASSES
from article_rows import SKU_KEYS_JS, name_keys
from identity_fixture import EXTERNAL_ORGANIZATION, ORGANIZATION, OTHER_ORGANIZATION, OTHER_TENANT, TENANT, token


def exercise(request, *, mongo=None, restart=None):
    reader = token(subject=CATALOG_READER)
    steward = token(subject="synthetic-classification-steward")
    assigner = token(subject="synthetic-classification-assigner")
    class_id, thread, material, mass = (str(uuid4()) for _ in range(4))
    marker = uuid4().hex[:8].upper()
    class_path = f"{CLASSES}/{class_id}/revisions/1"
    search_path = f"{class_path}/articles:search"
    text_path = "/v1/articles:search-page"
    scope = (TENANT, ORGANIZATION)

    def write(path, body, bearer, method="PUT"):
        status, _, result = request(path, json.dumps(body).encode(), bearer=bearer, method=method)
        assert status == 201, (path, status, result)
        return result

    assert request("/v1/units:register", b'{"code":"G"}', bearer=steward)[0] in (201, 409)
    for key, name, constraint in (
        (thread, "Thread", {"type": "text"}),
        (material, "Material", {"type": "enum", "allowed_values": ["Stainless steel", "Brass"]}),
        (mass, "Nominal mass", {"type": "decimal", "unit": "G"}),
    ):
        write(f"{ATTRIBUTES}/{key}", {"name": name, "constraint": constraint}, steward)
    write(class_path, {"name": "Catalog search fasteners", "attributes": [
        {"attribute_id": key, "required": key != mass} for key in (thread, material, mass)
    ]}, steward)

    def article(suffix, name, *, size="M8", alloy="Stainless steel", grams="9.999999"):
        created = write("/v1/articles:register", {"sku": f"FACET-{marker}-{suffix}", "name": name},
                        token(), "POST")
        values = [
            {"attribute_id": thread, "nominal": {"type": "text", "value": size}},
            {"attribute_id": material, "nominal": {"type": "enum", "value": alloy}},
        ]
        if grams is not None:
            values.append({"attribute_id": mass, "nominal": {"type": "decimal", "value": grams, "unit": "G"}})
        write(f"/v1/articles/{created['id']}/classification/revisions/1",
              {"class_id": class_id, "class_revision": 1, "values": values}, assigner)
        return {**{key: created[key] for key in ("id", "sku", "name", "revision")}, "assignment_revision": 1}

    zeta = article("A", "Zeta stainless bolt")
    alpha = article("B", "Alpha stainless bolt", grams="10")
    twin = article("C", alpha["name"])
    article("M10", alpha["name"], size="M10")
    brass_decoy = article("BRASS", alpha["name"], alloy="Brass")
    article("HIGH", alpha["name"], grams="10.000001")
    article("UNKNOWN", alpha["name"], grams=None)
    non_text = article("NUT", "Stainless nut")
    criteria = [
        {"attribute_id": thread, "type": "text", "value": "M8"},
        {"attribute_id": material, "type": "enum", "value": "Stainless steel"},
        {"attribute_id": mass, "type": "decimal_interval", "min": "9.999999", "max": "10", "unit": "G"},
    ]
    mixed = {"query": "bol", "criteria": criteria}

    def search(body, *, expected=200, bearer=reader, target=search_path, selected_scope=scope):
        status, headers, result = request(target, json.dumps(body).encode(), bearer=bearer, scope=selected_scope)
        assert status == expected, (status, result, body)
        assert headers["Cache-Control"] == "no-store"
        if status != 200:
            assert result["status"] == expected
        return result

    def assert_pages(body, expected, *, limit=1, target=search_path, after=None):
        timings = []
        for start in range(0, len(expected), limit):
            batch = expected[start:start + limit]
            cursor = ({key: batch[-1][key] for key in ("sku", "name")}
                      if start + limit < len(expected) else None)
            begin = perf_counter()
            result = search({**body, "limit": limit, "after": after}, target=target)
            timings.append(perf_counter() - begin)
            assert result == {
                "items": batch, "next_after": cursor, "truncated": False,
            }, (body, start, [row["sku"] for row in result["items"]],
                [row["sku"] for row in batch], result["next_after"], result["truncated"])
            after = cursor
        return timings

    assert_pages(mixed, [zeta, alpha, twin])
    assert_pages({**mixed, "sort": "sku"}, [zeta, alpha, twin])
    assert_pages({**mixed, "sort": "name"}, [alpha, twin, zeta])
    assert_pages({**mixed, "query": "ALPHA stainless bol"}, [alpha, twin])
    assert_pages({**mixed, "query": "stainless blot"}, [zeta, alpha, twin])
    assert search({**mixed, "query": "stainless bolt M8"})["items"] == []  # M8 is a facet, not name text.
    assert search({**mixed, "query": "hydraulic pump"}) == {"items": [], "next_after": None, "truncated": False}
    for change in ({"unit": "KG"}, {"attribute_id": thread}, {"max": "9.999998"}):
        search({**mixed, "criteria": [{**criteria[-1], **change}]}, expected=422)
    search({**mixed, "criteria": [criteria[0], criteria[0]]}, expected=400)
    search({**mixed, "criteria": [{**criteria[-1], "min": 9.999999}]}, expected=400)
    search({**mixed, "after": {"name": alpha["name"]}}, expected=400)
    search({**mixed, "after": {"sku": non_text["sku"], "name": non_text["name"]}}, expected=400)
    search({**mixed, "query": " "}, expected=422)
    for padding, expected in ((4096, 200), (8192, 413)):
        assert request(search_path, json.dumps(mixed).encode() + b" " * padding, bearer=reader)[0] == expected
    search(mixed, bearer=None, expected=401)
    for subject in ("synthetic-reader", "synthetic-classification-reader", "synthetic-classification-assigner"):
        search(mixed, bearer=token(subject=subject), expected=403)
    search(mixed, selected_scope=(TENANT, EXTERNAL_ORGANIZATION), expected=403)
    for foreign in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)):
        search(mixed, selected_scope=foreign, expected=404)
    search(mixed, target=search_path.replace("/revisions/1/", "/revisions/2/"), expected=404)

    # More eligible results than either legacy operation can return. Repeat the
    # number so different fixture SKUs are never one edit apart.
    seeded = [article(f"SEED-{i:03}-{i:03}", "Standard brass bolt", alloy="Brass") for i in range(129)]
    seeded.sort(key=lambda row: row["id"])
    exact = seeded[-1]  # 128 other brass assignments precede this Article.
    brass = {**criteria[1], "value": "Brass"}
    broad = {"query": "bol", "criteria": [brass]}
    assert_pages(broad, sorted([*seeded, brass_decoy], key=lambda row: row["sku"]), limit=50)
    assert_pages({**mixed, "sort": "name"}, [alpha, twin, zeta])
    assert search({**broad, "query": "hydraulic pump"}) == {"items": [], "next_after": None, "truncated": False}

    # A name collision must not outrank an exact SKU that used to be outside the window.
    collision = seeded[0]
    status, _, renamed = request(f"/v1/articles/{collision['id']}/rename", json.dumps({
        "expectedRevision": collision["revision"], "name": exact["sku"],
    }).encode())
    assert status == 200
    collision = {**collision, "name": renamed["name"], "revision": renamed["revision"]}
    for sort in ("relevance", "name", "sku"):
        assert_pages({**broad, "query": exact["sku"].lower(), "sort": sort},
                     [exact, collision])
        assert_pages({"query": exact["sku"].lower(), "sort": sort},
                     [summary(exact), summary(collision)], target=text_path)
    assert search({**mixed, "query": exact["sku"]}) == {"items": [], "next_after": None, "truncated": False}

    # Existing owner operations retain their independent shapes and defaults.
    status, _, page = request(f"/v1/articles?{urlencode({'name': alpha['name'], 'sort': 'name', 'limit': 1})}",
                              bearer=reader)
    assert status == 200 and page["items"][0]["sku"] == alpha["sku"] and page["next_after"] == alpha["sku"]
    status, _, hits = request("/v1/articles:search", json.dumps({"query": exact["sku"], "limit": 1}).encode(),
                              bearer=reader)
    legacy_first = min((exact, collision), key=lambda row: row["sku"])
    assert status == 200 and hits == {
        "matches": [{key: value for key, value in legacy_first.items() if key != "assignment_revision"}],
        "truncated": True,
    }
    status, _, page = request(f"{class_path}/articles?{urlencode({'criteria': json.dumps(criteria)})}",
                              bearer=reader)
    assert status == 200 and page == {"items": sorted([zeta, alpha, twin, non_text], key=lambda row: row["id"])}
    search({"query": "bolt"}, target=text_path, bearer=None, expected=401)
    search({"query": "bolt"}, target=text_path, bearer=assigner, expected=403)
    search({"query": "bolt"}, target=text_path, selected_scope=(TENANT, EXTERNAL_ORGANIZATION), expected=403)
    for foreign in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)):
        assert search({"query": exact["sku"]}, target=text_path, selected_scope=foreign)["items"] == []

    # The cursor is a saved position, not a reference requiring the original
    # row. Race a reassignment of a later hit and then verify the committed view.
    checkpoint = search({**mixed, "limit": 1})
    assert checkpoint["items"] == [zeta]
    continuation = {**mixed, "after": checkpoint["next_after"]}
    with ThreadPoolExecutor(max_workers=1) as pool:
        mutation = pool.submit(
            write, f"/v1/articles/{alpha['id']}/classification/revisions/2", {
                "class_id": class_id, "class_revision": 1, "values": [
                    {"attribute_id": thread, "nominal": {"type": "text", "value": "M10"}},
                    {"attribute_id": material, "nominal": {"type": "enum", "value": "Stainless steel"}},
                ],
            }, assigner,
        )
        assert search(continuation)["items"] in ([alpha, twin], [twin])
        mutation.result()
    assert search(continuation)["items"] == [twin]

    if mongo is not None:
        # A failed owner read is unavailable, including when a valid hit was
        # already read from an earlier rank. It cannot certify a partial page.
        selector = json.dumps({"_id": twin["id"], "tenant_id": TENANT, "organization_id": ORGANIZATION})
        try:
            assert mongo(f"print(db.articles.updateOne({selector}, "
                         "{$set: {revision: 'unreadable'}}).modifiedCount)") == 1
            for body, target in ((mixed, search_path), ({"query": twin["sku"]}, text_path)):
                assert search(body, target=target, expected=503)["detail"] == "Persistence unavailable"
        finally:
            assert mongo(f"print(db.articles.updateOne({selector}, "
                         f"{{$set: {{revision: {twin['revision']}}}}}).matchedCount)") == 1

    if restart is not None:
        # Clone real owner documents in bulk, with the search keys and current
        # assignment heads Master Data writes with every article.
        motor = article("MOTOR", "AC drive motor")
        decoy = article("PUMP", "Pump assembly")
        resume_query = {"query": "AC drive mot", "sort": "sku"}
        first = search({**resume_query, "limit": 1}, target=text_path)
        assert first["items"] == [summary(motor)]  # Single result before import.
        first = search({**mixed, "limit": 1})
        assert first["items"] == [zeta] and first["next_after"] is not None
        groups = [(motor, 1200), (decoy, 7800), (twin, 200), (brass_decoy, 800)]
        batches = seed_legacy_catalog(mongo, marker, groups)
        restart()
        motors, _, steel, _ = batches
        text_timings = assert_pages(resume_query, [summary(motor), *map(summary, motors)],
                                    target=text_path, limit=50)
        facet_timings = assert_pages(mixed, [twin, *steel], limit=50, after=first["next_after"])
        assert_pages({**mixed, "sort": "name"}, [twin, *steel, zeta], limit=50)
        assert_pages({**mixed, "query": "blot"}, [zeta, twin, *steel], limit=50)
        for mode, timings in (("text", text_timings), ("mixed facets", facet_timings)):
            print(f"10k Article catalog ({mode}): {len(timings)} HTTP pages, "
                  f"median {median(timings) * 1000:.1f} ms, max {max(timings) * 1000:.1f} ms")
    print("Master Data classified and unclassified search, paging, scope and v1 compatibility passed")


def summary(row):
    return {key: row[key] for key in ("id", "sku", "name", "revision")}


def seed_legacy_catalog(mongo, marker, groups):
    # Place the bulk fixture after the owner-created rows in SKU order, but
    # before them in Article ID order so the old cap would lose real hits.
    batches = []
    for source, count in groups:
        id_prefix = f"00000000-0522-4000-8000-{marker[:7].lower()}{len(batches):01x}"
        batch = [{
            **source, "id": f"{id_prefix}{i:04x}",
            "sku": f"FACET-{marker}-Z{len(batches)}-{i:04}",
        } for i in range(count)]
        # Build documents in Mongo in small batches without replaying business writes.
        assert mongo(f"""
            {SKU_KEYS_JS}
            const prototype = db.articles.findOne({{_id: {json.dumps(source['id'])}}});
            const head = db.article_classification_current.findOne({{id: prototype._id}});
            const named = {json.dumps(sorted(name_keys(source['name'])))};
            delete head._id;
            for (let start = 0; start < {count}; start += 250) {{
                const articles = [], assignments = [];
                for (let i = start; i < Math.min(start + 250, {count}); i++) {{
                    const id = "{id_prefix}" + i.toString(16).padStart(4, "0");
                    const sku = "FACET-{marker}-Z{len(batches)}-" + i.toString().padStart(4, "0");
                    const search_keys_v1 = [...new Set([...named, ...skuKeys(sku)])].sort();
                    articles.push({{...prototype, _id: id, sku, search_keys_v1}});
                    assignments.push({{...head, id}});
                }}
                db.articles.insertMany(articles);
                db.article_classification_revisions.insertMany(assignments);
                db.article_classification_current.insertMany(assignments.map((row) => ({{...row}})));
            }}
            print({count});
        """) == count
        batches.append(batch)
    return batches
