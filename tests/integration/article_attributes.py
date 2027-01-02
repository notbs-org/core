"""Exercise configurable article classes, typed attributes, facets and catalog filters.

Customer-defined screws, motors and timber are created only through the Master Data
HTTP API; nothing in the service knows these industries. Runs the built Master Data
binary against a disposable Mongo replica set. Usage, from the repository root:

    cargo build -p master-data && python3 tests/integration/article_attributes.py
"""

from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from statistics import median
from tempfile import TemporaryDirectory
from threading import Barrier
from time import perf_counter
from urllib.parse import urlencode
from uuid import uuid4
import json

import identity_fixture as identity
from article_pim import Client, catalog_all, master_data, register
from fixture_mongo import fixture_replica_set

TENANT, COMPANY_A, COMPANY_B = identity.TENANT, identity.ORGANIZATION, identity.OTHER_ORGANIZATION
STEWARD = "synthetic-classification-steward"  # defines classes and registers units
ASSIGNER = "synthetic-classification-assigner"
READER = "synthetic-classified-catalog-reader"  # classification.read + article.read
ARTICLES_ONLY = "synthetic-article-catalog-reader"  # article.read without classification.read
CLASSES = "/v1/classification/classes"
ATTRIBUTES = "/v1/classification/attributes"
SCREWS = 300
MATERIALS = ["A2 stainless", "A4 stainless", "Brass"]
THREADS = ["M6", "M8", "M10"]


def definition(call, name, constraint):
    key = str(uuid4())
    call.ok(201, "PUT", f"{ATTRIBUTES}/{key}", {"name": name, "constraint": constraint}, subject=STEWARD)
    return key


def publish(call, name, slots):
    key = str(uuid4())
    call.ok(201, "PUT", f"{CLASSES}/{key}/revisions/1", {
        "name": name, "attributes": [{"attribute_id": attribute, "required": required}
                                     for attribute, required in slots]}, subject=STEWARD)
    return key


def assign(call, article, class_id, values, revision=1, expected=201, scope=(TENANT, COMPANY_A)):
    status, _, body = call("PUT", f"/v1/articles/{article['id']}/classification/revisions/{revision}",
                           {"class_id": class_id, "class_revision": 1, "values": [
                               {"attribute_id": attribute, "nominal": nominal} for attribute, nominal in values]},
                           subject=ASSIGNER, scope=scope)
    assert status == expected, (article["sku"], revision, status, body)
    return body


def text(value):
    return {"type": "text", "value": value}


def enum(value):
    return {"type": "enum", "value": value}


def integer(value):
    return {"type": "integer", "value": value}


def decimal(value, unit):
    return {"type": "decimal", "value": value, "unit": unit}


def facets(call, class_id, criteria=None, *, subject=READER, scope=(TENANT, COMPANY_A), expected=200):
    query = f"?{urlencode({'criteria': json.dumps(criteria)})}" if criteria is not None else ""
    status, headers, body = call("GET", f"{CLASSES}/{class_id}/revisions/1/facets{query}",
                                 subject=subject, scope=scope)
    assert status == expected, (status, body)
    if status == 200:
        assert headers["cache-control"] == "no-store"
    return body


def by_name(summary):
    return {facet["name"]: facet for facet in summary["attributes"]}


def define_customer_model(call):
    """Three unrelated industries configured as data, no source change."""
    for unit in ("MM", "G", "V", "KW", "PCT"):
        assert call("POST", "/v1/units:register", {"code": unit}, subject=STEWARD)[0] in (201, 409)
    screws = {
        "material": definition(call, "Material", {"type": "enum", "allowed_values": MATERIALS}),
        "thread": definition(call, "Thread", {"type": "text"}),
        "length": definition(call, "Length", {"type": "decimal", "unit": "MM"}),
        "weight": definition(call, "Weight", {"type": "decimal", "unit": "G"}),
    }
    motors = {
        "pole_pairs": definition(call, "Pole pairs", {"type": "integer"}),
        "voltage": definition(call, "Rated voltage", {"type": "integer"}),
        "power": definition(call, "Rated power", {"type": "decimal", "unit": "KW"}),
    }
    timber = {
        "species": definition(call, "Wood species", {"type": "enum", "allowed_values": ["Spruce", "Oak"]}),
        "grain": definition(call, "Grain", {"type": "enum", "allowed_values": ["Straight", "Spiral"]}),
        "thickness": definition(call, "Thickness", {"type": "decimal", "unit": "MM"}),
        "moisture": definition(call, "Moisture", {"type": "decimal", "unit": "PCT"}),
    }
    classes = {
        "screws": publish(call, "Screws", [(screws["material"], True), (screws["thread"], True),
                                           (screws["length"], True), (screws["weight"], False)]),
        "motors": publish(call, "Motors", [(motors["pole_pairs"], True), (motors["voltage"], True),
                                           (motors["power"], False)]),
        "timber": publish(call, "Timber", [(timber["species"], True), (timber["grain"], False),
                                           (timber["thickness"], True), (timber["moisture"], False)]),
    }
    return classes, screws, motors, timber


def screw_values(i, a):
    values = [(a["material"], enum(MATERIALS[i % 3])), (a["thread"], text(THREADS[(i // 3) % 3])),
              (a["length"], decimal(str(10 + 5 * (i % 40)), "MM"))]
    if i % 2 == 0:
        values.append((a["weight"], decimal(f"{i}.5", "G")))
    return values


def expected_screws(a, matches):
    return sorted(f"SCR-{i:04}" for i in range(SCREWS) if matches(i, dict((k, v) for k, v in screw_values(i, a))))


def imported(call, table, apply=True, subject="synthetic-article-describer"):
    """The rows of an imported table by SKU: applied, or only checked."""
    check = call.ok(201, "POST", "/v1/imports", table.encode(), subject=subject, content_type="text/csv")
    if apply:
        check = call.ok(200, "POST", f"/v1/imports/{check['id']}/apply", {}, subject=subject)
    return {row["key"]: row for row in (check["result"] if apply else check["check"])["rows"]}


def stored_article(call, sku):
    found = call.ok(200, "GET", f"/v1/articles:find-by-sku?sku={sku}", subject="synthetic-article-describer")
    return call.ok(200, "GET", f"/v1/articles/{found['id']}", subject="synthetic-article-describer")


def described_by_file(call):
    """A list names class, attributes and tags; only what the company defined is taken."""
    head = "sku,name,class,attributes,tags\n"
    table = (head + 'IMP-M1,Drive motor,motors,"Pole pairs: 2; rated voltage: 400; Rated power: 1,5 kW","drive, #new"\n'
             + "IMP-M2,Plain part,,,\n")
    rows = imported(call, table)
    assert {row["status"] for row in rows.values()} == {"created"}, rows
    assert rows["IMP-M1"]["attributes"][0] == {"name": "Pole pairs", "after": "2"}, rows
    article = stored_article(call, "IMP-M1")
    assert article["tags"] == ["drive", "new"], article
    stored = call.ok(200, "GET", f"/v1/articles/{article['id']}/classification", subject=READER)
    assert [value["nominal"] for value in stored["values"] if value["nominal"]["type"] == "decimal"] == [
        decimal("1.5", "KW")], stored
    assert set(row["status"] for row in imported(call, table, apply=False).values()) == {"unchanged"}

    # An existing Article: the name may be left out, one value changes, one is cleared, a tag is added.
    change = "sku,attributes,tags\nIMP-M1,Rated voltage: 230; Rated power: -,spare\n"
    row = imported(call, change)["IMP-M1"]
    assert row["status"] == "updated" and row["changes"] == ["attributes", "tags"], row
    assert row["class"], row
    assert row["attributes"] == [{"name": "Rated voltage", "before": "400", "after": "230"},
                                 {"name": "Rated power", "before": "1.5 KW"}], row
    after = stored_article(call, "IMP-M1")
    assert after["name"] == "Drive motor" and after["tags"] == ["drive", "new", "spare"], after

    # Only the tags it gets are named, and one is new until an Article carries it.
    tags = "sku,tags\nIMP-M1,\"drive, from-a-file\"\n"
    row = imported(call, tags, apply=False)["IMP-M1"]
    assert row["tags"] == [{"name": "from-a-file", "new": True}], row
    imported(call, tags)
    row = imported(call, "sku,tags\nIMP-M2,from-a-file\n", apply=False)["IMP-M2"]
    assert row["tags"] == [{"name": "from-a-file", "new": False}], row

    # What does not fit is said with what there is, and nothing is written.
    for cells, reason in (
        ("IMP-X,Part,Pumps,,", "Pumps is not a class; there are: Motors, Screws, Timber"),
        ("IMP-X,Part,,Rated voltage: 400,", "name the class these attributes belong to"),
        ("IMP-X,Part,Motors,Colour: red,", "Colour is not an attribute of Motors; it has: Pole pairs (whole number)"),
        ("IMP-X,Part,Motors,Pole pairs: 2; Rated voltage: 400; Rated power: 1500 W,", "1500 W does not fit Rated power (KW)"),
        ("IMP-X,Part,Motors,Pole pairs: 2,", "Motors needs a value for Rated voltage"),
        ("IMP-M1,Drive motor,Screws,,", "already has another class"),
        ("IMP-X,Part,,," + "x" * 41, "tags: up to 40 characters"),
    ):
        [row] = imported(call, head + cells + "\n").values()
        assert row["status"] == "error" and reason in row["errors"][0], (cells, row)
    assert call("GET", "/v1/articles:find-by-sku?sku=IMP-X")[0] == 404

    # Without the rights for them the columns are refused, and the rest can be imported without.
    clerk = "synthetic-article-clerk"
    [row] = imported(call, head + "IMP-X,Part,Motors,,drive\n", subject=clerk).values()
    assert "may not assign classes" in row["errors"][0], row
    [row] = imported(call, "sku,name,tags\nIMP-X,Part,drive\n", subject=clerk).values()
    assert "may not tag" in row["errors"][0], row
    assert imported(call, "sku,name\nIMP-X,Part\n", subject=clerk)["IMP-X"]["status"] == "created"
    # An export names them, and imported again it changes nothing, whoever does it.
    status, _, file = call("POST", "/v1/articles:catalog/export?format=csv&language=de", {"query": "IMP-M1"},
                           subject="synthetic-article-describer")
    text_ = file.decode("utf-8-sig")
    assert status == 200 and "Klasse" in text_ and "Pole pairs: 2; Rated voltage: 230" in text_, text_
    for subject in ("synthetic-article-describer", clerk):
        assert imported(call, text_, apply=False, subject=subject)["IMP-M1"]["status"] == "unchanged"


def main():
    with TemporaryDirectory() as directory, fixture_replica_set("master_data") as (uri, _mongo, _internal):
        identity.DIRECTORY = Path(directory) / "identity"
        identity.KEY = identity.DIRECTORY / "issuer-test.key"
        identity.initialize()
        with master_data(uri, directory) as port:
            call = Client(port)
            classes, screws, motors, timber = define_customer_model(call)
            listed = call.ok(200, "GET", f"{CLASSES}?limit=50", subject=READER)["items"]
            assert {"Screws", "Motors", "Timber"} <= {item["class"]["name"] for item in listed}

            # Articles: historical ones have no classification at all.
            legacy = [register(call, f"LEGACY-{i}", f"Plain legacy screw {i}") for i in range(2)]
            screw_articles = []
            for i in range(SCREWS):
                article = register(call, f"SCR-{i:04}", f"Hex screw {i}")
                assign(call, article, classes["screws"], screw_values(i, screws))
                screw_articles.append(article)
            motor_articles = []
            for i, (poles, volts, kw) in enumerate([(2, 400, "1.5"), (2, 230, "0.75"), (4, 400, "7.5"), (4, 400, None)]):
                article = register(call, f"MOT-{i}", f"Drive motor {i}")
                values = [(motors["pole_pairs"], integer(poles)), (motors["voltage"], integer(volts))]
                if kw:
                    values.append((motors["power"], decimal(kw, "KW")))
                assign(call, article, classes["motors"], values)
                motor_articles.append(article)
            for i, (species, thickness) in enumerate([("Spruce", "24"), ("Spruce", "40"), ("Oak", "40")]):
                article = register(call, f"TIM-{i}", f"Timber board {i}")
                assign(call, article, classes["timber"], [(timber["species"], enum(species)),
                                                          (timber["thickness"], decimal(thickness, "MM")),
                                                          (timber["moisture"], decimal("12.5", "PCT"))])

            # Typed validation: wrong type, wrong unit, unknown choice, missing required, foreign attribute.
            probe = register(call, "PROBE-1", "Probe article")
            ok = [(screws["material"], enum("Brass")), (screws["thread"], text("M8")),
                  (screws["length"], decimal("20", "MM"))]
            for bad in (
                [(screws["material"], enum("Titanium"))] + ok[1:],
                [(screws["material"], text("Brass"))] + ok[1:],
                ok[:2] + [(screws["length"], decimal("20", "G"))],
                ok[:2] + [(screws["length"], integer(20))],
                ok[:2] + [(screws["length"], decimal("20.0000001", "MM"))],
                ok[:2],
                ok + [(motors["voltage"], integer(400))],
                ok + [ok[0]],
            ):
                assign(call, probe, classes["screws"], bad, expected=422)
            assert call("GET", f"/v1/articles/{probe['id']}/classification", subject=READER)[0] == 404

            # Combined typed filters through the one article catalog.
            def all_skus(class_key, criteria, **extra):
                return [item["sku"] for item in catalog_all(
                    call, classification={"class_id": classes[class_key], "class_revision": 1,
                                          "criteria": criteria}, sort="sku", subject=READER, **extra)]

            material_a4 = {"attribute_id": screws["material"], "type": "enum", "value": MATERIALS[1]}
            thread_m8 = {"attribute_id": screws["thread"], "type": "text", "value": "M8"}
            length = {"attribute_id": screws["length"], "type": "decimal_interval", "min": "100", "max": "150", "unit": "MM"}
            expected = expected_screws(screws, lambda i, v: v[screws["material"]]["value"] == MATERIALS[1]
                                       and v[screws["thread"]]["value"] == "M8"
                                       and 100 <= int(v[screws["length"]]["value"]) <= 150)
            assert expected, "fixture must contain matches"
            assert all_skus("screws", [material_a4, thread_m8, length]) == expected
            assert all_skus("screws", [material_a4, thread_m8, length], query="hex screw") == expected
            assert all_skus("motors", [{"attribute_id": motors["pole_pairs"], "type": "integer", "value": 4},
                                       {"attribute_id": motors["voltage"], "type": "integer_interval",
                                        "min": 400, "max": 400}]) == ["MOT-2", "MOT-3"]
            assert all_skus("timber", [{"attribute_id": timber["species"], "type": "enum", "value": "Spruce"},
                                       {"attribute_id": timber["thickness"], "type": "decimal_interval",
                                        "min": "30", "max": "50", "unit": "MM"}]) == ["TIM-1"]
            # Incompatible filter unit and foreign attribute are rejected, not ignored.
            for bad in ({**length, "unit": "G"}, {"attribute_id": motors["voltage"], "type": "integer", "value": 1}):
                call.ok(422, "POST", "/v1/articles:catalog", {
                    "classification": {"class_id": classes["screws"], "class_revision": 1, "criteria": [bad]}},
                        subject=READER)
            # Classless catalog still lists historical articles without attributes.
            assert {item["sku"] for item in catalog_all(call, query="legacy")} == {"LEGACY-0", "LEGACY-1"}
            for article in legacy:
                assert call("GET", f"/v1/articles/{article['id']}/classification", subject=READER)[0] == 404

            # Facets: counts describe exactly the articles the filtered list returns.
            summary = facets(call, classes["screws"])
            assert summary["articles"] == SCREWS and summary["class_revision"] == 1
            shape = by_name(summary)
            # The most telling attribute comes first; a person can set another order for the class.
            relevant = [facet["name"] for facet in summary["attributes"]]
            assert relevant == ["Length", "Material", "Weight", "Thread"], summary
            assert [facet["relevance"] for facet in summary["attributes"]] == sorted(
                (facet["relevance"] for facet in summary["attributes"]), reverse=True)
            assert summary["ordered_by_hand"] is False
            order = f"{CLASSES}/{classes['screws']}/attribute-order"
            by_hand = {"attribute_ids": [shape["Thread"]["attribute_id"], shape["Weight"]["attribute_id"]]}
            assert call("PUT", order, by_hand, subject=READER)[0] == 403
            assert call.ok(200, "PUT", order, by_hand, subject=STEWARD) == by_hand
            for wrong in (motors["voltage"], str(uuid4())):
                call.ok(422, "PUT", order, {"attribute_ids": [wrong]}, subject=STEWARD)
            call.ok(404, "PUT", f"{CLASSES}/{uuid4()}/attribute-order", by_hand, subject=STEWARD)
            ordered = facets(call, classes["screws"])
            assert ordered["ordered_by_hand"] is True
            assert [facet["name"] for facet in ordered["attributes"]] == ["Thread", "Weight", "Length", "Material"]
            call.ok(200, "PUT", order, {"attribute_ids": []}, subject=STEWARD)
            assert facets(call, classes["screws"]) == summary
            material = shape["Material"]
            assert material["type"] == "enum" and material["required"] and material["unknown"] == 0
            assert {entry["value"]: entry["count"] for entry in material["values"]} == {
                value: sum(1 for i in range(SCREWS) if i % 3 == n) for n, value in enumerate(MATERIALS)}
            assert shape["Thread"]["type"] == "text"
            assert {entry["value"]: entry["count"] for entry in shape["Thread"]["values"]} == {
                value: sum(1 for i in range(SCREWS) if (i // 3) % 3 == n) for n, value in enumerate(THREADS)}
            assert "values" not in shape["Length"], "more values than a person chooses from"
            assert shape["Length"] == {**shape["Length"], "type": "decimal", "unit": "MM", "min": "10", "max": "205",
                                       "recorded": SCREWS}
            assert shape["Weight"]["recorded"] == SCREWS // 2 and shape["Weight"]["unknown"] == SCREWS // 2
            assert shape["Weight"]["min"] == "0.5" and shape["Weight"]["max"] == "298.5" and not shape["Weight"]["required"]

            narrowed = facets(call, classes["screws"], [material_a4, thread_m8])
            assert narrowed["articles"] == len(all_skus("screws", [material_a4, thread_m8]))
            assert {entry["value"]: entry["count"] for entry in by_name(narrowed)["Material"]["values"]} == {
                MATERIALS[0]: 0, MATERIALS[1]: narrowed["articles"], MATERIALS[2]: 0}
            facets(call, classes["screws"], [thread_m8, {**thread_m8, "value": "M10"}], expected=400)
            empty = facets(call, classes["screws"], [{**length, "min": "500", "max": "600"}])
            assert empty["articles"] == 0 and all(facet["recorded"] == 0 and facet["unknown"] == 0
                                                  for facet in empty["attributes"])
            assert all("min" not in facet for facet in empty["attributes"])

            motor_summary = by_name(facets(call, classes["motors"]))
            assert motor_summary["Pole pairs"] == {**motor_summary["Pole pairs"], "type": "integer",
                                                   "min": 2, "max": 4, "recorded": 4, "unknown": 0}
            assert motor_summary["Rated voltage"]["values"] == [{"value": 230, "count": 1}, {"value": 400, "count": 3}]
            assert [entry["value"] for entry in motor_summary["Rated power"]["values"]] == ["0.75", "1.5", "7.5"]
            sizes = {item["class"]["name"]: item["articles"]
                     for item in call.ok(200, "GET", f"{CLASSES}?limit=50", subject=READER)["items"]}
            assert (sizes["Screws"], sizes["Motors"], sizes["Timber"]) == (SCREWS, 4, 3), sizes
            assert motor_summary["Rated voltage"]["min"] == 230 and motor_summary["Rated voltage"]["max"] == 400
            assert motor_summary["Rated power"]["recorded"] == 3 and motor_summary["Rated power"]["unknown"] == 1
            assert (motor_summary["Rated power"]["min"], motor_summary["Rated power"]["max"]) == ("0.75", "7.5")
            timber_summary = by_name(facets(call, classes["timber"]))
            assert {e["value"]: e["count"] for e in timber_summary["Wood species"]["values"]} == {"Spruce": 2, "Oak": 1}
            assert {e["value"]: e["count"] for e in timber_summary["Grain"]["values"]} == {"Straight": 0, "Spiral": 0}
            assert timber_summary["Grain"]["unknown"] == 3

            # Authorization and isolation: facets need both read grants and the owner's scope.
            facets(call, classes["screws"], subject=ARTICLES_ONLY, expected=403)
            facets(call, classes["screws"], subject=ASSIGNER, expected=403)
            facets(call, classes["screws"], subject="synthetic-classification-reader", expected=403)
            assert call("GET", f"{CLASSES}/{classes['screws']}/revisions/1/facets", bearer=False)[0] == 401
            facets(call, classes["screws"], scope=(TENANT, COMPANY_B), expected=404)
            facets(call, classes["screws"], scope=(identity.OTHER_TENANT, COMPANY_A), expected=404)
            facets(call, str(uuid4()), expected=404)
            for bad in ("?criteria=%5B", "?criteria=%5B%5D&extra=1", "?after=1"):
                status, _, _ = call("GET", f"{CLASSES}/{classes['screws']}/revisions/1/facets{bad}", subject=READER)
                assert status == 400, bad
            assert call("GET", f"{CLASSES}/{classes['screws']}/revisions/0/facets", subject=READER)[0] == 400
            # The same class in another company is invisible; its own articles stay separate.
            foreign = register(call, "SCR-FOREIGN", "Foreign screw", scope=(TENANT, COMPANY_B))
            status, _, _ = call("PUT", f"/v1/articles/{foreign['id']}/classification/revisions/1", {
                "class_id": classes["screws"], "class_revision": 1, "values": [
                    {"attribute_id": a, "nominal": n} for a, n in ok]}, subject=ASSIGNER, scope=(TENANT, COMPANY_B))
            assert status in (404, 422), status

            # Concurrent edits of one assignment: exactly one next revision wins.
            target = screw_articles[0]
            barrier = Barrier(2)

            def edit(material_name):
                barrier.wait()
                status, _, _ = call("PUT", f"/v1/articles/{target['id']}/classification/revisions/2", {
                    "class_id": classes["screws"], "class_revision": 1, "values": [
                        {"attribute_id": screws["material"], "nominal": enum(material_name)},
                        {"attribute_id": screws["thread"], "nominal": text("M12")},
                        {"attribute_id": screws["length"], "nominal": decimal("999", "MM")}]},
                                    subject=ASSIGNER)
                return status

            with ThreadPoolExecutor(2) as pool:
                outcomes = sorted(pool.map(edit, ["Brass", "A4 stainless"]))
            assert outcomes == [201, 409], outcomes
            assert call("GET", f"/v1/articles/{target['id']}/classification/revisions/2", subject=READER)[0] == 200
            assert call("GET", f"/v1/articles/{target['id']}/classification/revisions/3", subject=READER)[0] == 404
            current = call.ok(200, "GET", f"/v1/articles/{target['id']}/classification", subject=READER)
            assert current == call.ok(200, "GET", f"/v1/articles/{target['id']}/classification/revisions/2",
                                      subject=READER)
            # Facets and filters follow the committed current assignment, not history.
            after_edit = by_name(facets(call, classes["screws"]))
            assert after_edit["Length"]["max"] == "999" and after_edit["Weight"]["recorded"] == SCREWS // 2 - 1

            timings = []
            for _ in range(20):
                started = perf_counter()
                facets(call, classes["screws"], [material_a4])
                timings.append((perf_counter() - started) * 1000)
            print(f"Facet summary over {SCREWS} classified articles: median {median(timings):.1f} ms, "
                  f"max {max(timings):.1f} ms (single Mongo replica set, local binary)")
            snapshot = {
                "screws": facets(call, classes["screws"]), "motors": facets(call, classes["motors"]),
                "narrow": facets(call, classes["screws"], [material_a4, thread_m8]),
                "list": all_skus("screws", [material_a4, thread_m8, length]),
            }

        with master_data(uri, directory, log="restart.log") as port:
            call = Client(port)
            assert facets(call, classes["screws"]) == snapshot["screws"]
            assert facets(call, classes["motors"]) == snapshot["motors"]
            assert facets(call, classes["screws"], [material_a4, thread_m8]) == snapshot["narrow"]
            assert [i["sku"] for i in catalog_all(call, classification={
                "class_id": classes["screws"], "class_revision": 1,
                "criteria": [material_a4, thread_m8, length]}, subject=READER, sort="sku")] == snapshot["list"]
            assert {legacy[0]["sku"], legacy[1]["sku"]} <= {
                item["sku"] for item in catalog_all(call, query="legacy", subject=READER)}
            described_by_file(call)
    print("Master Data configurable classification, facets and typed catalog filters passed")


if __name__ == "__main__":
    main()
