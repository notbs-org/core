"""Verify typed, scoped Master Data writes and retain exact readback checkpoints."""

import json
from concurrent.futures import ThreadPoolExecutor
from threading import Barrier
from urllib.parse import urlencode
from uuid import uuid4

from identity_fixture import EXTERNAL_ORGANIZATION, ORGANIZATION, OTHER_ORGANIZATION, OTHER_TENANT, TENANT, token

ATTRIBUTES = "/v1/classification/attributes"
CLASSES = "/v1/classification/classes"
CATALOG_READER = "synthetic-classified-catalog-reader"
BOOLEAN_TYPES = {"X-Nabs-Classification-Types": "boolean"}
NUMERIC_RANGE = {"X-Nabs-Classification-Constraints": "numeric-range"}
MULTI_SELECT = {"X-Nabs-Classification-Multi-Select": "true"}


def comparable(path, result):
    """Leave out how many articles a listed class has: that moves with every assignment."""
    if path.split("?")[0] != CLASSES or "items" not in result:
        return result
    assert all(row["articles"] >= 0 for row in result["items"])
    return {**result, "items": [
        {key: value for key, value in row.items() if key != "articles"} for row in result["items"]
    ]}


def classes_with_their_attributes(request):
    """Classes named with the attributes they need: known ones are reused, missing ones created."""
    author, mark = token(subject="synthetic-class-author"), uuid4().hex[:8]
    scope = (TENANT, OTHER_ORGANIZATION)

    def send(path, payload, bearer=author):
        status, _, result = request(path, json.dumps(payload).encode(), bearer=bearer, scope=scope)
        return status, result

    duration = {"name": f"Duration {mark}", "required": True, "constraint": {"type": "decimal", "unit": "hour"}}
    proof = {"name": f"Proof {mark}", "required": False, "constraint": {"type": "boolean"}}
    wanted = {"classes": [{"name": f"Commissioning {mark}", "attributes": [duration, proof]},
                          {"name": f"Maintenance {mark}", "attributes": [proof]}]}
    for path in (CLASSES, f"{CLASSES}:check"):
        for subject in ("synthetic-classification-reader", "synthetic-classification-steward"):
            assert send(path, wanted, token(subject=subject))[0] == 403
    status, checked = send(f"{CLASSES}:check", wanted)
    assert status == 200 and all(row["status"] == "new" for row in checked["classes"]), checked
    status, created = send(CLASSES, wanted)
    assert status == 201, (status, created)
    commissioning, maintenance = created["classes"]
    assert commissioning["attributes"][0]["constraint"] == {"type": "decimal", "unit": "H"}
    assert commissioning["attributes"][1]["id"] == maintenance["attributes"][0]["id"]
    status, _, stored = request(f"{CLASSES}/{commissioning['id']}/revisions/1", bearer=author, scope=scope)
    assert (status, stored) == (200, {"name": f"Commissioning {mark}", "attributes": [
        {"attribute_id": row["id"], "required": row["required"]} for row in commissioning["attributes"]]})
    status, again = send(CLASSES, wanted)
    assert status == 200 and [row["id"] for row in again["classes"]] == [
        commissioning["id"], maintenance["id"]], again
    # A name taken by something else stores nothing, not even the other class.
    other = {"classes": [{"name": f"Repair {mark}", "attributes": [proof]},
                         {"name": f"Travel {mark}", "attributes": [{**duration, "constraint": {"type": "text"}}]}]}
    assert send(CLASSES, other)[0] == 409
    status, checked = send(f"{CLASSES}:check", other)
    assert [row["status"] for row in checked["classes"]] == ["new", "new"], checked
    assert checked["classes"][1]["attributes"][0]["status"] == "differs", checked
    assert send(CLASSES, {"classes": [{**wanted["classes"][0], "extra": 1}]})[0] == 422


def exercise(request):
    reader = token(subject="synthetic-classification-reader")
    steward = token(subject="synthetic-classification-steward")
    assigner = token(subject="synthetic-classification-assigner")
    legacy_reader = token(subject="synthetic-reader")
    catalog_reader = token(subject=CATALOG_READER)
    checkpoints = {}

    def put(path, payload, expected=201, *, canonical=None, **options):
        default = assigner if path.startswith("/v1/articles/") else steward
        bearer = options.pop("bearer", default)
        status, headers, result = request(path, json.dumps(payload).encode(), method="PUT",
                                          bearer=bearer, **options)
        assert status == expected, (path, status, result)
        assert headers["Cache-Control"] == "no-store"
        if status == 201:
            canonical = payload if canonical is None else canonical
            assert result == {key: value for key, value in canonical.items() if key != "localizations"}
        else:
            assert result["status"] == expected

    def preview(path, payload, expected=200, *, failure=None, bearer=assigner, **options):
        status, headers, result = request(f"{path}/preview", json.dumps(payload).encode(),
                                          method="POST", bearer=bearer, **options)
        assert status == expected, (path, status, result)
        assert headers["Cache-Control"] == "no-store"
        assert "Content-Location" not in headers and "Location" not in headers
        if failure is not None:
            reason, attribute = failure
            assert result == {"valid": False, "reason": reason, "attribute_id": attribute}, result
        elif status == 200:
            assert result == {"valid": True}, result
        else:
            assert result["status"] == expected and "attribute_id" not in result, result
        return result

    def retain(path, payload, *, location=None, bearer=reader, opt_in=None):
        status, headers, result = request(path, bearer=bearer, extra_headers=opt_in)
        result = comparable(path, result)
        assert (status, result) == (200, payload), (path, status, result)
        assert headers["Cache-Control"] == "no-store"
        assert headers.get("Content-Location") == location
        checkpoints[path, tuple((opt_in or {}).items())] = (result, location)

    def register_article(name, **options):
        status, headers, result = request("/v1/articles:register", json.dumps({
            "sku": f"CLASS-{uuid4().hex[:16].upper()}", "name": name,
        }).encode(), **options)
        assert status == 201, (status, result)
        return headers["Location"], result

    def attribute_path(key):
        return f"/v1/classification/attributes/{key}"

    def class_path(key, revision):
        return f"/v1/classification/classes/{key}/revisions/{revision}"

    def catalog_path(revision, **query):
        # A single filter is one criterion; criteria and page parameters pass through.
        criterion = {key: query.pop(key) for key in ("attribute_id", "type", "value") if key in query}
        if criterion:
            query["criteria"] = json.dumps([criterion])
        path = f"{class_path(screw_class, revision)}/articles"
        return f"{path}?{urlencode(query)}" if query else path

    def article_match(article, assignment_revision):
        return {**{key: article[key] for key in ("id", "sku", "name", "revision")},
                "assignment_revision": assignment_revision}

    def named(path, name):
        return f"{path}?{urlencode({'name': name})}"

    def resolved(path, term, locale="de"):
        return f"{path}/resolve?{urlencode({'locale': locale, 'term': term})}"

    def localized(path, locale="de"):
        return f"{path}/localized?locale={locale}"

    def translated(body, label, *synonyms, locale="de"):
        return {"locale": locale, "label": label, "synonyms": list(synonyms), "resource": body}

    def candidates(*rows):
        return {"outcome": ("none", "unique", "ambiguous")[min(len(rows), 2)], "matches": [
            {"id": key, "revision": revision, "label": label}
            for key, revision, label in sorted(rows)[:2]
        ]}

    def class_entry(key, revision, body):
        return {"id": key, "revision": revision, "class": body}

    def attribute_entry(key, definition):
        return {"id": key, "definition": definition}

    def retain_pages(path, entries):
        expected = sorted(entries, key=lambda row: row["id"])
        query = {"limit": 1}
        for index, row in enumerate(expected):
            page = {"items": [row]}
            if index < len(expected) - 1:
                page["next_after"] = row["id"]
            retain(f"{path}?{urlencode(query)}", page)
            query["after"] = row["id"]
        retain(f"{path}?{urlencode(query)}", {"items": []})

    def slot(key, required):
        return {"attribute_id": key, "required": required}

    def value(key, kind, nominal, **fields):
        return {"attribute_id": key, "nominal": {"type": kind, "value": nominal, **fields}}

    def register_unit(code, scope=(TENANT, ORGANIZATION)):
        status, _, result = request("/v1/units:register", json.dumps({"code": code}).encode(),
                                    bearer=steward, scope=scope)
        assert status in (201, 409), (status, result)

    material, mass, thread, poles, inspection, packaging_mass = (str(uuid4()) for _ in range(6))
    lifecycle = str(uuid4())
    screw_class, motor_class = str(uuid4()), str(uuid4())
    screw, legacy_screw = register_article("Stainless steel screw")
    second_screw, other_screw = register_article("Brass screw")
    unknown_screw, unknown_thread = register_article("Screw pending thread identification")
    motor, motor_article = register_article("Motor")
    service, _ = register_article("Engineering consultation")
    screw_current = f"{screw}/classification"
    screw_first = f"{screw_current}/revisions/1"
    screw_second = f"{screw_current}/revisions/2"
    motor_first = f"{motor}/classification/revisions/1"
    assert request(screw_current, bearer=reader)[0] == 404
    assert request(f"{service}/classification", bearer=reader)[0] == 404

    register_unit("G")
    definitions = {
        material: {"name": "Material", "constraint": {"type": "enum", "allowed_values": ["Stainless steel", "Brass"]}},
        mass: {"name": "Nominal mass", "constraint": {"type": "decimal", "unit": "G"}},
        thread: {"name": "Thread", "constraint": {"type": "text"}},
        poles: {"name": "Pole pairs", "constraint": {"type": "integer"}},
        lifecycle: {"name": "Catalog lifecycle", "constraint": {"type": "enum",
                    "allowed_values": ["Active", "Phase-out"]}},
        inspection: {"name": "Inspection code", "constraint": {"type": "text"}},
        packaging_mass: {"name": "Packaging mass", "constraint": {"type": "decimal", "unit": "G"}},
    }
    localized_definitions = {
        thread: {
            "de": {"label": "Gewinde", "synonyms": ["Gewindebezeichnung", "Thread", "Gewindegröße"]},
            "en": {"label": "Thread designation", "synonyms": ["Thread size", "Thread"]},
        },
        poles: {
            "de": {"label": "Polpaarzahl", "synonyms": ["Polpaare"]},
            "en": {"label": "Pole-pair count", "synonyms": ["Magnetic pole pairs"]},
        },
        # Two other attributes intentionally share a term. No priority by match type.
        inspection: {"de": {"label": "Gewindebezeichnung", "synonyms": ["Thread"]}},
        packaging_mass: {"de": {"label": "Gewindebezeichnung"}},
    }
    mass_path = attribute_path(mass)
    material_path = attribute_path(material)
    put(mass_path, definitions[mass], 401, bearer=None)
    put(mass_path, definitions[mass], 403, bearer=reader)
    put(mass_path, definitions[mass], 403, bearer=assigner)
    put(mass_path, {"name": "Mass", "constraint": {"type": "decimal", "unit": "G", "extra": 1}}, 422)
    put(material_path, {"name": "Material", "constraint": {"type": "enum", "allowed_values": ["Brass", "Brass"]}}, 422)
    foreign_unit = f"X{uuid4().hex[:10].upper()}"
    register_unit(foreign_unit, (TENANT, OTHER_ORGANIZATION))
    put(mass_path, {"name": "Foreign mass", "constraint": {"type": "decimal", "unit": foreign_unit}}, 422)
    thread_path = attribute_path(thread)
    for invalid in (
        None, [], {"fr": {"label": "Filetage"}}, {"de": None}, {"de": ["Gewinde", []]},
        {"de": {"synonyms": ["Gewinde"]}}, {"de": {"label": "Gewinde", "extra": 1}},
        {"de": {"label": " "}}, {"de": {"label": "x" * 121}}, {"de": {"label": "a\nb"}},
        {"de": {"label": "Gewinde", "synonyms": ["Gewinde"]}},
        {"de": {"label": "Gewinde", "synonyms": ["a", "a"]}},
        {"de": {"label": "Gewinde", "synonyms": ["a", "b", "c", "d", "e"]}},
        {"de": {"label": "Gewinde", "synonyms": [" "]}},
    ):
        put(thread_path, {**definitions[thread], "localizations": invalid}, 422)
    for key, definition in definitions.items():
        command = definition
        if key in localized_definitions:
            command = {**definition, "localizations": localized_definitions[key]}
        put(attribute_path(key), command)
        retain(attribute_path(key), definition)
    put(thread_path, {**definitions[thread], "localizations": localized_definitions[thread]}, 409)
    put(thread_path, {**definitions[thread], "localizations": {"de": {"label": "Other thread"}}}, 409)
    put(material_path, {**definitions[material], "name": "Modified material"}, 409)

    optional_slots = [slot(thread, False), slot(inspection, False)]
    screw_v1 = {"name": "Screw", "attributes": [slot(material, True), slot(mass, False), *optional_slots]}
    screw_v2 = {**screw_v1, "attributes": [
        slot(material, True), slot(mass, True), slot(thread, False), slot(packaging_mass, False),
    ]}
    motor_slots = [slot(poles, False), slot(lifecycle, False)]
    motor_v1 = {"name": "Motor", "attributes": [*motor_slots, slot(material, False)]}
    screw_terms = {
        "de": {"label": "Schraube", "synonyms": ["Gewindeschraube"]},
        "en": {"label": "Machine screw", "synonyms": ["Threaded fastener"]},
    }
    motor_terms = {
        "de": {"label": "Elektromotor", "synonyms": ["Antriebsmotor", "Schraube"]},
        "en": {"label": "Electric motor", "synonyms": ["Drive motor"]},
    }
    put(class_path(screw_class, 2), screw_v2, 409)
    put(class_path(screw_class, 1), {**screw_v1, "attributes": [[material, True]]}, 422)
    put(class_path(screw_class, 1), {**screw_v1, "attributes": [slot(material, True), slot(material, False)]}, 422)
    localized_screw = {**screw_v1, "localizations": screw_terms}
    put(class_path(screw_class, 1), localized_screw)
    put(class_path(screw_class, 1), localized_screw, 409)
    put(class_path(screw_class, 1), screw_v2, 409)
    class_barrier = Barrier(2, timeout=5)

    def publish_motor(body):
        class_barrier.wait()
        command = {**body, "localizations": motor_terms if len(body["attributes"]) == 3 else {
            **motor_terms, "en": {"label": "Electric motor", "synonyms": ["Drive motor", "Motor"]},
        }}
        return request(class_path(motor_class, 1), json.dumps(command).encode(), bearer=steward, method="PUT")

    # Competing publishers must leave exactly one matching immutable revision and list entry.
    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(publish_motor, (motor_v1, {**motor_v1, "attributes": motor_slots})))
    assert sorted(result[0] for result in results) == [201, 409], results
    motor_v1 = next(result[2] for result in results if result[0] == 201)
    motor_en_synonyms = ["Drive motor"] if len(motor_v1["attributes"]) == 3 else ["Drive motor", "Motor"]
    retain(localized(class_path(motor_class, 1), "en"),
           translated(motor_v1, "Electric motor", *motor_en_synonyms, locale="en"))
    assert request(resolved(CLASSES, "Schraube"), bearer=reader)[2] == candidates(
        (screw_class, 1, "Schraube"), (motor_class, 1, "Elektromotor"),
    )
    assert request(resolved(CLASSES, "Threaded fastener", "en"), bearer=reader)[2] == candidates(
        (screw_class, 1, "Machine screw"),
    )

    for path in (ATTRIBUTES, CLASSES):
        assert request(path, bearer=None)[0] == 401
        for ungranted in (legacy_reader, steward, assigner):
            assert request(path, bearer=ungranted)[0] == 403
        assert request(path, bearer=reader, scope=(OTHER_TENANT, EXTERNAL_ORGANIZATION))[0] == 403
        for invalid in ("limit=0", "limit=51", "limit=1&limit=2", "name=%20", "after=no",
                        "after=00000000-0000-0000-0000-000000000000", "tenant_id=ignored"):
            assert request(f"{path}?{invalid}", bearer=reader)[0] == 400

    for class_id, body in ((screw_class, screw_v1), (motor_class, motor_v1)):
        retain(named(CLASSES, body["name"]), {"items": [class_entry(class_id, 1, body)]})
        for attribute in body["attributes"]:
            key = attribute["attribute_id"]
            definition = definitions[key]
            retain(named(ATTRIBUTES, definition["name"]), {"items": [attribute_entry(key, definition)]})
    retain(named(CLASSES, "screw"), {"items": []})

    without_mass = {"class_id": screw_class, "class_revision": 1,
                    "values": [value(material, "enum", "Stainless steel"), value(thread, "text", "M8")]}
    with_mass = {"class_id": screw_class, "class_revision": 2,
                 "values": [*without_mass["values"], value(mass, "decimal", "8.5", unit="G")]}
    preview(screw_first, without_mass, 401, bearer=None)
    for ungranted in (reader, steward, legacy_reader):
        preview(screw_first, without_mass, 403, bearer=ungranted)
        put(screw_first, without_mass, 403, bearer=ungranted)
    preview(screw_first, without_mass, 403, scope=(OTHER_TENANT, EXTERNAL_ORGANIZATION))
    preview(screw_second, without_mass, 409)  # Cannot skip the first assignment.
    preview(screw_first, with_mass, 422)
    put(screw_first, with_mass, 422)  # Revision 2 has not been published.
    for invalid_values, failure in (
        ([], ("required_missing", material)),
        ([value(material, "enum", "Copper")], ("incompatible_value", material)),
        ([value(mass, "decimal", "8.5", unit="KG")], ("required_missing", material)),
        ([value(material, "text", "Stainless steel")], ("incompatible_value", material)),
        ([*without_mass["values"], value(material, "enum", "Brass")], ("duplicate_attribute", material)),
        ([*without_mass["values"], value(poles, "integer", 2)], ("attribute_not_in_class", poles)),
        ([*without_mass["values"], value(mass, "decimal", "8.5", unit="KG")], ("incompatible_value", mass)),
        ([*without_mass["values"], value(mass, "decimal", "8.0000001", unit="G")], ("incompatible_value", mass)),
        ([*without_mass["values"], value(mass, "decimal", 8.5, unit="G")], None),
        ([*without_mass["values"], value(mass, "decimal", None, unit="G")], None),
        ([[material, {"type": "enum", "value": "Brass"}]], None),
    ):
        candidate = {**without_mass, "values": invalid_values}
        preview(screw_first, candidate, 422 if failure is None else 200, failure=failure)
        put(screw_first, candidate, 422)
    preview(screw_first, without_mass)
    preview(screw_first, without_mass)
    assert request(screw_first, bearer=reader)[0] == 404
    assert request(screw_current, bearer=reader)[0] == 404
    assert request(catalog_path(1), bearer=catalog_reader)[2] == {"items": []}
    put(screw_first, without_mass)
    also_m8 = {**without_mass, "values": [
        value(material, "enum", "Brass"), value(thread, "text", "M8"), value(inspection, "text", "0"),
        value(mass, "decimal", "0", unit="G"),
    ]}
    unresolved = {**without_mass, "values": [
        value(material, "enum", "Stainless steel"), value(inspection, "text", "M8"),
    ]}
    put(f"{second_screw}/classification/revisions/1", also_m8)
    put(f"{unknown_screw}/classification/revisions/1", unresolved)
    retain(screw_first, without_mass, location=screw_first)
    retain(screw_current, without_mass, location=screw_first)

    put(class_path(screw_class, 2), {**screw_v2, "localizations": {
        "de": {"label": "Maschinenschraube", "synonyms": ["Befestigungsschraube"]},
    }})
    assert request(resolved(CLASSES, "Befestigungsschraube"), bearer=reader)[2] == candidates(
        (screw_class, 2, "Maschinenschraube"),
    )
    assert request(resolved(CLASSES, "Gewindeschraube"), bearer=reader)[2] == candidates()
    m8 = {"attribute_id": thread, "type": "text", "value": "M8"}
    stainless = {"attribute_id": material, "type": "enum", "value": "Stainless steel"}
    conjunction = {"criteria": json.dumps([m8, stainless])}
    assert request(catalog_path(1, **conjunction), bearer=catalog_reader)[2] == {
        "items": [article_match(legacy_screw, 1)],
    }
    matches = sorted((article_match(legacy_screw, 1), article_match(other_screw, 1)), key=lambda row: row["id"])
    assert request(catalog_path(1, **m8), bearer=catalog_reader)[2] == {"items": matches}
    assert request(catalog_path(1, limit=1, **m8), bearer=catalog_reader)[2] == {
        "items": matches[:1], "next_after": matches[0]["id"],
    }
    assert request(catalog_path(1, limit=1, after=matches[0]["id"], **m8), bearer=catalog_reader)[2] == {
        "items": matches[1:],
    }
    retain(class_path(screw_class, 1), screw_v1)
    retain(class_path(screw_class, 2), screw_v2)
    retain(class_path(motor_class, 1), motor_v1)
    retain(named(CLASSES, "Screw"), {"items": [class_entry(screw_class, 2, screw_v2)]})
    renamed_screw = {**screw_v2, "name": "Machine screw"}
    put(class_path(screw_class, 3), renamed_screw)
    put(class_path(screw_class, 2), {**screw_v2, "localizations": screw_terms}, 409)
    retain(named(CLASSES, "Screw"), {"items": []})
    retain(named(CLASSES, renamed_screw["name"]), {"items": [class_entry(screw_class, 3, renamed_screw)]})
    # Revision 1 remains valid without mass; revision 2 requires it even though 3 is current.
    preview(screw_second, without_mass)
    needs_mass = {**without_mass, "class_revision": 2}
    preview(screw_second, needs_mass, failure=("required_missing", mass))
    put(screw_second, needs_mass, 422)
    other_class = {**without_mass, "class_id": motor_class}
    preview(screw_second, other_class, 422)
    put(screw_second, other_class, 422)
    preview(screw_second, with_mass)
    assert request(screw_second, bearer=reader)[0] == 404
    assert request(screw_first, bearer=reader)[2] == without_mass
    assert request(screw_current, bearer=reader)[2] == without_mass
    assert request(catalog_path(1, **conjunction), bearer=catalog_reader)[2] == {
        "items": [article_match(legacy_screw, 1)],
    }
    assert request(catalog_path(2), bearer=catalog_reader)[2] == {"items": []}
    put(screw_second, with_mass)
    preview(screw_second, with_mass, 409)
    put(screw_second, with_mass, 409)  # Exact replay is recoverable by GET.
    preview(f"{screw_current}/revisions/3", without_mass, 422)
    put(f"{screw_current}/revisions/3", without_mass, 422)  # Cannot downgrade the pinned revision.
    retain(screw_current, with_mass, location=screw_second)
    retain(screw_second, with_mass, location=screw_second)

    matching_screw, matching_article = register_article("Another stainless steel M8 screw")
    put(f"{matching_screw}/classification/revisions/1", with_mass)
    pinned_matches = sorted(
        (article_match(legacy_screw, 2), article_match(matching_article, 1)), key=lambda row: row["id"],
    )
    multi = catalog_path(1, **conjunction)
    retain(multi, {"items": []}, bearer=catalog_reader)
    retain(catalog_path(2, **conjunction), {"items": pinned_matches}, bearer=catalog_reader)
    retain(catalog_path(2, limit=1, **conjunction),
           {"items": pinned_matches[:1], "next_after": pinned_matches[0]["id"]}, bearer=catalog_reader)
    retain(catalog_path(2, limit=1, after=pinned_matches[0]["id"], criteria=json.dumps([stainless, m8])),
           {"items": pinned_matches[1:]}, bearer=catalog_reader)
    retain(catalog_path(2, limit=1, after=pinned_matches[1]["id"], **conjunction),
           {"items": []}, bearer=catalog_reader)
    retain(catalog_path(1, criteria=json.dumps([
        stainless, m8, {"attribute_id": inspection, "type": "text", "value": "M8"},
    ])), {"items": []}, bearer=catalog_reader)
    retain(catalog_path(1, criteria=json.dumps([
        {**stainless, "value": "Brass"}, m8, {"attribute_id": inspection, "type": "text", "value": "0"},
    ])), {"items": [article_match(other_screw, 1)]}, bearer=catalog_reader)

    for bad in (
        "",
        "{}",
        " " * 8193 + conjunction["criteria"],
        json.dumps([]),
        json.dumps([m8, stainless] * 2 + [m8]),
        json.dumps([m8, {**m8, "attribute_id": thread.upper(), "value": "M10"}]),
        json.dumps([list(m8.values()), stainless]),
        json.dumps([m8, {**stainless, "organization_id": ORGANIZATION}]),
        json.dumps([m8, {**stainless, "value": None}]),
        json.dumps([m8, {**stainless, "value": "x" * 121}]),
    ):
        assert request(catalog_path(1, criteria=bad), bearer=catalog_reader)[0] == 400
    for changes in ({"attribute_id": poles}, {"type": "text"}, {"value": "Copper"}):
        wrong = json.dumps([m8, {**stainless, **changes}])
        assert request(catalog_path(1, criteria=wrong), bearer=catalog_reader)[0] == 422
    assert request(multi + "&" + urlencode(conjunction), bearer=catalog_reader)[0] == 400

    catalog = catalog_path(1, **m8)
    for path in (catalog, multi):
        assert request(path, bearer=None)[0] == 401
        for ungranted in (legacy_reader, reader, steward, assigner):
            assert request(path, bearer=ungranted)[0] == 403
        for scope in ((TENANT, EXTERNAL_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
            assert request(path, bearer=catalog_reader, scope=scope)[0] == 403
    assert request(catalog_path(4, **m8), bearer=catalog_reader)[0] == 404
    for changes in ({"attribute_id": poles}, {"type": "enum"}, {"attribute_id": material}):
        assert request(catalog_path(1, **{**m8, **changes}), bearer=catalog_reader)[0] == 422
    assert request(catalog_path(2, **{**m8, "attribute_id": inspection}), bearer=catalog_reader)[0] == 422
    for query in ("attribute_id=bad&type=text&value=M8", "type=text&value=M8", "criteria=[]", "limit=51",
                  "after=bad", "type=integer", "value=M8&value=M10", "tenant_id=ignored"):
        assert request(f"{catalog_path(1)}?{query}", bearer=catalog_reader)[0] == 400
    for value_that_does_not_match in ("m8", "M8 ", "0", "unknown"):
        retain(catalog_path(1, **{**m8, "value": value_that_does_not_match}), {"items": []},
               bearer=catalog_reader)
    retain(catalog, {"items": [article_match(other_screw, 1)]}, bearer=catalog_reader)
    retain(catalog_path(2, **m8), {"items": pinned_matches}, bearer=catalog_reader)
    retain(catalog_path(3, **m8), {"items": []}, bearer=catalog_reader)
    retain(catalog_path(1, attribute_id=material, type="enum", value="Stainless steel"),
           {"items": [article_match(unknown_thread, 1)]}, bearer=catalog_reader)
    # Omitting the predicate includes the unrecorded thread; a different slot with M8 cannot match it.
    by_id = sorted((article_match(other_screw, 1), article_match(unknown_thread, 1)), key=lambda row: row["id"])
    retain(catalog_path(1, limit=1), {"items": by_id[:1], "next_after": by_id[0]["id"]}, bearer=catalog_reader)
    retain(catalog_path(1, limit=1, after=by_id[0]["id"]), {"items": by_id[1:]}, bearer=catalog_reader)
    retain(catalog_path(1, limit=1, after=by_id[1]["id"]), {"items": []}, bearer=catalog_reader)

    def exact_query(*criteria, **page):
        return {"criteria": json.dumps(criteria), **page}

    mass_filter = {"attribute_id": mass, "type": "decimal", "value": "8.5", "unit": "G"}
    zero_mass = catalog_path(1, **exact_query({**mass_filter, "value": "0"}))
    retain(zero_mass, {"items": [article_match(other_screw, 1)]}, bearer=catalog_reader)
    retain(catalog_path(2, **exact_query(mass_filter)), {"items": pinned_matches}, bearer=catalog_reader)
    retain(catalog_path(2, **exact_query(mass_filter, stainless, m8, limit=1)),
           {"items": pinned_matches[:1], "next_after": pinned_matches[0]["id"]}, bearer=catalog_reader)
    retain(catalog_path(2, **exact_query(m8, mass_filter, stainless, limit=1, after=pinned_matches[0]["id"])),
           {"items": pinned_matches[1:]}, bearer=catalog_reader)

    # These neighboring values cannot be distinguished by binary floating point.
    # The exact target also appears in the decoy's packaging slot, not its nominal mass slot.
    precise = "999999999999999999.999998"
    neighbor = "999999999999999999.999999"
    precision_matches = {}
    for mass_value, packaging in ((precise, neighbor), (neighbor, precise)):
        article_path, article = register_article("Screw with verified nominal mass")
        put(f"{article_path}/classification/revisions/1", {**with_mass, "values": [
            value(material, "enum", "Stainless steel"),
            value(mass, "decimal", mass_value, unit="G"),
            value(packaging_mass, "decimal", packaging, unit="G"),
        ]})
        precision_matches[mass_value] = article_match(article, 1)
    for mass_value, match in precision_matches.items():
        retain(catalog_path(2, **exact_query({**mass_filter, "value": mass_value}, stainless)),
               {"items": [match]}, bearer=catalog_reader)
    retain(catalog_path(2, **exact_query(
        {**mass_filter, "value": precise}, {**mass_filter, "attribute_id": packaging_mass, "value": neighbor},
    )), {"items": [precision_matches[precise]]}, bearer=catalog_reader)

    def mass_interval(minimum, maximum, **fields):
        return {"attribute_id": mass, "type": "decimal_interval", "min": minimum, "max": maximum,
                "unit": "G", **fields}

    ten_grams = {}
    for mass_value in ("10", "10.000001"):
        article_path, article = register_article("Screw near the upper nominal mass limit")
        put(f"{article_path}/classification/revisions/1", {**with_mass, "values": [
            value(material, "enum", "Stainless steel"),
            value(mass, "decimal", mass_value, unit="G"),
        ]})
        ten_grams[mass_value] = article_match(article, 1)
    window = mass_interval("8.5", "10")
    window_path = catalog_path(2, **exact_query(window))
    window_matches = sorted([*pinned_matches, ten_grams["10"]], key=lambda row: row["id"])
    retain(window_path, {"items": window_matches}, bearer=catalog_reader)
    retain(catalog_path(2, **exact_query(window, stainless, m8, limit=1)),
           {"items": pinned_matches[:1], "next_after": pinned_matches[0]["id"]}, bearer=catalog_reader)
    retain(catalog_path(2, **exact_query(m8, window, stainless, limit=1, after=pinned_matches[0]["id"])),
           {"items": pinned_matches[1:]}, bearer=catalog_reader)
    retain(catalog_path(2, **exact_query(window, stainless, m8, limit=1, after=pinned_matches[1]["id"])),
           {"items": []}, bearer=catalog_reader)
    retain(catalog_path(2, **exact_query(mass_interval(precise, precise))),
           {"items": [precision_matches[precise]]}, bearer=catalog_reader)
    retain(catalog_path(2, **exact_query(
        mass_interval(precise, neighbor), mass_interval(neighbor, neighbor, attribute_id=packaging_mass),
    )), {"items": [precision_matches[precise]]}, bearer=catalog_reader)
    retain(catalog_path(1, **exact_query(mass_interval("0", "0"))),
           {"items": [article_match(other_screw, 1)]}, bearer=catalog_reader)
    for criterion, expected in (
        (mass_interval("10", "9.999999"), 422),
        (mass_interval("0", "10.0"), 422),
        (mass_interval("0.0000001", "10"), 422),
        (mass_interval("0", "1000000000000000000"), 422),
        (mass_interval("8.5", "10", unit="KG"), 422),
        (mass_interval("8.5", "10", unit="g"), 422),
        (mass_interval("8.5", "10", attribute_id=material), 422),
        (mass_interval("8.5", "10", attribute_id=poles), 422),
        (mass_interval(8.5, "10"), 400),
        (mass_interval("8.5", None), 200),
        ({key: val for key, val in window.items() if key not in ("min", "max")}, 422),
        (mass_interval("8.5", "10", value="8.5"), 400),
        ({key: val for key, val in window.items() if key != "unit"}, 400),
        ({key: val for key, val in window.items() if key != "min"}, 200),
    ):
        assert request(catalog_path(2, **exact_query(criterion)), bearer=catalog_reader)[0] == expected, criterion
    integer_filter = {"attribute_id": poles, "type": "integer", "value": 0}
    for query in (
        exact_query(window, mass_filter),
        exact_query(window, stainless, m8, {**window, "attribute_id": packaging_mass}, integer_filter),
        {"criteria": "[" + json.dumps(window).replace('"max": "10"', '"max": "10", "max": "10"') + "]"},
    ):
        assert request(catalog_path(2, **query), bearer=catalog_reader)[0] == 400
    assert request(window_path, bearer=None)[0] == 401
    for ungranted in (legacy_reader, reader, steward, assigner):
        assert request(window_path, bearer=ungranted)[0] == 403
    for scope in ((TENANT, EXTERNAL_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        assert request(window_path, bearer=catalog_reader, scope=scope)[0] == 403

    for criterion, expected in (
        ({**mass_filter, "unit": "KG"}, 422),
        ({**mass_filter, "unit": "g"}, 422),
        ({**mass_filter, "value": "8.50"}, 422),
        ({**mass_filter, "value": "0.0000001"}, 422),
        ({**mass_filter, "value": "1000000000000000000"}, 422),
        ({**mass_filter, "value": 8.5}, 400),
        ({**mass_filter, "unit": None}, 400),
        ({key: val for key, val in mass_filter.items() if key != "unit"}, 400),
        ({**mass_filter, "minimum": "8"}, 400),
        ({"attribute_id": mass, "type": "integer", "value": 8}, 422),
        ({**mass_filter, "attribute_id": poles}, 422),
        ({**integer_filter, "value": 2**31}, 400),
        ({**integer_filter, "value": -2**31 - 1}, 400),
        ({**integer_filter, "value": 0.0}, 400),
        ({**integer_filter, "value": "0"}, 400),
        ({**integer_filter, "unit": "G"}, 400),
    ):
        assert request(catalog_path(2, **exact_query(criterion)), bearer=catalog_reader)[0] == expected, criterion
    for query in (
        exact_query(mass_filter, {**mass_filter, "value": "0"}),
        {"criteria": "[" + json.dumps(mass_filter).replace('"unit": "G"', '"unit": "G", "unit": "G"') + "]"},
    ):
        assert request(catalog_path(2, **query), bearer=catalog_reader)[0] == 400
    assert request(zero_mass, bearer=None)[0] == 401
    for ungranted in (legacy_reader, reader, steward, assigner):
        assert request(zero_mass, bearer=ungranted)[0] == 403
    assert request(zero_mass, bearer=catalog_reader, scope=(OTHER_TENANT, EXTERNAL_ORGANIZATION))[0] == 403

    # Competing writes of the same assignment revision cannot overwrite each other.
    active = value(lifecycle, "enum", "Active")
    phase_out = value(lifecycle, "enum", "Phase-out")
    motor_assignment = {"class_id": motor_class, "class_revision": 1,
                        "values": [value(poles, "integer", 2), active]}
    alternate = {**motor_assignment, "values": [value(poles, "integer", 4), active]}
    for candidate in (motor_assignment, alternate):
        preview(motor_first, candidate)
    barrier = Barrier(2, timeout=5)

    def compete(candidate):
        barrier.wait()
        return request(motor_first, json.dumps(candidate).encode(), bearer=assigner, method="PUT")

    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(compete, (motor_assignment, alternate)))
    assert sorted(result[0] for result in results) == [201, 409], results
    retain(motor_first, next(result[2] for result in results if result[0] == 201), location=motor_first)
    known_zero = {**motor_assignment, "values": [value(poles, "integer", 0), phase_out]}
    motor_second = f"{motor}/classification/revisions/2"
    preview(motor_second, known_zero)
    put(motor_second, known_zero)
    put(motor_second, known_zero, 409)
    retain(motor_second, known_zero, location=motor_second)
    unknown_motor, unknown_motor_row = register_article("Motor pending pole-pair identification")
    put(f"{unknown_motor}/classification/revisions/1", {**motor_assignment, "values": []})
    motor_catalog = f"{class_path(motor_class, 1)}/articles"
    motor_row = article_match(motor_article, 2)
    retain(motor_catalog, {"items": sorted(
        [motor_row, article_match(unknown_motor_row, 1)], key=lambda row: row["id"],
    )}, bearer=catalog_reader)
    retain(f"{motor_catalog}?{urlencode(exact_query(integer_filter))}",
           {"items": [motor_row]}, bearer=catalog_reader)
    for absent in (2, 4, -(2**31), 2**31 - 1):
        retain(f"{motor_catalog}?{urlencode(exact_query({**integer_filter, 'value': absent}))}",
               {"items": []}, bearer=catalog_reader)
    pole_interval = {"attribute_id": poles, "type": "integer_interval", "min": -(2**31), "max": 0}
    retain(f"{motor_catalog}?{urlencode(exact_query(pole_interval))}", {"items": [motor_row]}, bearer=catalog_reader)
    lifecycle_filter = {"attribute_id": lifecycle, "type": "enum", "value": "Phase-out"}
    for query in (exact_query(lifecycle_filter), exact_query(pole_interval, lifecycle_filter)):
        retain(f"{motor_catalog}?{urlencode(query)}", {"items": [motor_row]}, bearer=catalog_reader)
    retain(f"{motor_catalog}?{urlencode(exact_query({**lifecycle_filter, 'value': 'Active'}))}",
           {"items": []}, bearer=catalog_reader)
    retain(f"{motor_catalog}?{urlencode(exact_query({**pole_interval, 'min': 1, 'max': 4}))}",
           {"items": []}, bearer=catalog_reader)  # Previous assignments cannot match.
    for changes, expected in (
        ({"min": 1}, 422), ({"max": 2**31}, 400), ({"max": "0"}, 400), ({"min": -1.0}, 400),
        ({"unit": "G"}, 400),
    ):
        path = f"{motor_catalog}?{urlencode(exact_query({**pole_interval, **changes}))}"
        assert request(path, bearer=catalog_reader)[0] == expected, changes

    foreign_writer = token(subject="synthetic-registration")
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)):
        for path in (material_path, class_path(screw_class, 1), screw_current, screw_first):
            assert request(path, bearer=reader, scope=scope)[0] == 404
        assert request(catalog, bearer=catalog_reader, scope=scope)[0] == 404
        assert request(multi, bearer=catalog_reader, scope=scope)[0] == 404
        assert request(zero_mass, bearer=catalog_reader, scope=scope)[0] == 404
        assert request(window_path, bearer=catalog_reader, scope=scope)[0] == 404
        for path in (ATTRIBUTES, CLASSES):
            assert request(path, bearer=reader, scope=scope)[2] == {"items": []}
        missing_article = f"/v1/articles/{uuid4()}/classification/revisions/1"
        assert preview(screw_first, without_mass, 404, scope=scope) == preview(
            missing_article, without_mass, 404, scope=scope,
        )
        put(screw_first, without_mass, 404, scope=scope)
        put(class_path(screw_class, 1), screw_v1, 422, scope=scope)
        foreign_article, foreign_row = register_article("Foreign screw", bearer=foreign_writer, scope=scope)
        foreign_revision = f"{foreign_article}/classification/revisions/1"
        assert preview(foreign_revision, without_mass, 422, scope=scope) == preview(
            foreign_revision, {**without_mass, "class_id": str(uuid4())}, 422, scope=scope,
        )
        put(foreign_revision, without_mass, 422, scope=scope)
        # A caller-chosen UUID can exist independently in a different scope.
        foreign_definition = {**definitions[material], "name": "Foreign material"}
        foreign_class = {"name": "Foreign screw", "attributes": [slot(material, True), slot(thread, False)]}
        put(material_path, foreign_definition, scope=scope)
        foreign_thread = {**definitions[thread], "name": "Foreign thread"}
        assert request(localized(thread_path), bearer=reader, scope=scope)[0] == 404
        assert request(localized(class_path(screw_class, 1)), bearer=reader, scope=scope)[0] == 404
        assert request(resolved(ATTRIBUTES, "Gewinde"), bearer=reader, scope=scope)[2] == candidates()
        assert request(resolved(CLASSES, "Elektromotor"), bearer=reader, scope=scope)[2] == candidates()
        put(thread_path, {**foreign_thread, "localizations": {"de": {
            "label": "Fremdes Gewinde", "synonyms": ["Gewinde"],
        }}}, scope=scope)
        put(class_path(screw_class, 1), {**foreign_class, "localizations": {"de": {
            "label": "Andere Schraube", "synonyms": ["Elektromotor"],
        }}}, scope=scope)
        assert request(resolved(ATTRIBUTES, "Gewinde"), bearer=reader, scope=scope)[2] == candidates(
            (thread, 1, "Fremdes Gewinde"),
        )
        assert request(resolved(CLASSES, "Elektromotor"), bearer=reader, scope=scope)[2] == candidates(
            (screw_class, 1, "Andere Schraube"),
        )
        assert request(catalog_path(1), bearer=catalog_reader, scope=scope)[2] == {"items": []}
        put(f"{foreign_article}/classification/revisions/1", {
            "class_id": screw_class, "class_revision": 1,
            "values": [value(material, "enum", "Stainless steel"), value(thread, "text", "M8")],
        }, scope=scope)
        assert request(multi, bearer=catalog_reader, scope=scope)[2] == {"items": [article_match(foreign_row, 1)]}
        material_filter = catalog_path(1, attribute_id=material, type="enum", value="Stainless steel")
        assert request(material_filter, bearer=catalog_reader, scope=scope)[2] == {
            "items": [article_match(foreign_row, 1)],
        }
        retain(material_filter, {"items": [article_match(unknown_thread, 1)]}, bearer=catalog_reader)
        for path, entry in ((ATTRIBUTES, attribute_entry(material, foreign_definition)),
                            (CLASSES, class_entry(screw_class, 1, foreign_class))):
            entries = [entry]
            if path == ATTRIBUTES:
                entries.append(attribute_entry(thread, foreign_thread))
                entries.sort(key=lambda row: row["id"])
            assert comparable(path, request(path, bearer=reader, scope=scope)[2]) == {"items": entries}
            name = foreign_class["name"] if path == CLASSES else foreign_definition["name"]
            retain(named(path, name), {"items": []})
        retain(material_path, definitions[material])
        register_unit("G", scope)
        put(mass_path, definitions[mass], scope=scope)
        put(class_path(screw_class, 2), {**foreign_class, "attributes": [
            *foreign_class["attributes"], slot(mass, False),
        ]}, scope=scope)
        put(f"{foreign_article}/classification/revisions/2", {
            "class_id": screw_class, "class_revision": 2,
            "values": [value(material, "enum", "Stainless steel"), value(mass, "decimal", "8.5", unit="G")],
        }, scope=scope)
        foreign_mass = catalog_path(2, **exact_query(mass_filter))
        assert request(foreign_mass, bearer=catalog_reader, scope=scope)[2] == {
            "items": [article_match(foreign_row, 2)],
        }
        assert request(window_path, bearer=catalog_reader, scope=scope)[2] == {
            "items": [article_match(foreign_row, 2)],
        }
        retain(foreign_mass, {"items": pinned_matches}, bearer=catalog_reader)
    retain(window_path, {"items": window_matches}, bearer=catalog_reader)
    assert request(screw_current, bearer=legacy_reader)[0] == 403
    assert request(screw, bearer=legacy_reader)[2] == legacy_screw

    galvanized, coated, bolt_class = (str(uuid4()) for _ in range(3))
    boolean_opt_in = {"extra_headers": BOOLEAN_TYPES}
    galvanized_path = attribute_path(galvanized)
    galvanized_definition = {"name": "Galvanized", "constraint": {"type": "boolean"}}
    put(galvanized_path, galvanized_definition, 422)
    put(galvanized_path, galvanized_definition, 403, bearer=reader, **boolean_opt_in)
    put(galvanized_path, {**galvanized_definition, "localizations": {"de": {"label": "Verzinkt"}}},
        **boolean_opt_in)
    put(galvanized_path, galvanized_definition, 409, **boolean_opt_in)
    put(attribute_path(coated), {"name": "Coated", "constraint": {"type": "boolean"}}, **boolean_opt_in)
    retain(galvanized_path, galvanized_definition, opt_in=BOOLEAN_TYPES)
    assert request(galvanized_path, bearer=reader)[0] == 406
    assert request(galvanized_path, bearer=legacy_reader, **boolean_opt_in)[0] == 403
    assert request(galvanized_path, bearer=reader, extra_headers={
        "X-Nabs-Classification-Types": "Boolean",
    })[0] == 406

    # Legacy discovery must paginate past the boolean row, not discard it after applying the limit.
    before_id, boolean_id, after_id = sorted(str(uuid4()) for _ in range(3))
    label = "Nominal finish"
    legacy_definition = {"name": label, "constraint": {"type": "text"}}
    for key in (before_id, after_id):
        put(attribute_path(key), legacy_definition)
    boolean_definition = {"name": label, "constraint": {"type": "boolean"}}
    put(attribute_path(boolean_id), boolean_definition, **boolean_opt_in)
    legacy_page = f"{ATTRIBUTES}?{urlencode({'name': label, 'limit': 1, 'after': before_id})}"
    retain(legacy_page, {"items": [attribute_entry(after_id, legacy_definition)]})
    retain(legacy_page, {"items": [attribute_entry(boolean_id, boolean_definition)],
                         "next_after": boolean_id}, opt_in=BOOLEAN_TYPES)

    bolt_v1 = {"name": "Bolt", "attributes": [
        slot(galvanized, False), slot(coated, True), slot(thread, True), slot(poles, True),
    ]}
    bolt_path = class_path(bolt_class, 1)
    put(bolt_path, bolt_v1, 422)
    put(bolt_path, bolt_v1, **boolean_opt_in)
    retain(bolt_path, bolt_v1)
    bolt_catalog = f"{bolt_path}/articles"

    def boolean_catalog(*criteria):
        return f"{bolt_catalog}?{urlencode(exact_query(*criteria))}"

    def bolt_assignment(state, dimension="M8"):
        values = [value(coated, "boolean", False), value(thread, "text", dimension),
                  value(poles, "integer", 0)]
        if state is not None:
            values.append(value(galvanized, "boolean", state))
        return {"class_id": bolt_class, "class_revision": 1, "values": values}

    bolt, bolt_article = register_article("Explicitly ungalvanized bolt")
    bolt_current = f"{bolt}/classification"
    bolt_first = f"{bolt_current}/revisions/1"
    bolt_second = f"{bolt_current}/revisions/2"
    false_assignment = bolt_assignment(False)
    preview(bolt_first, false_assignment, 422)
    preview(bolt_first, {**false_assignment, "values": []}, 422)
    put(bolt_first, false_assignment, 422)
    put(bolt_first, {**false_assignment, "values": false_assignment["values"][1:]}, 422, **boolean_opt_in)
    put(bolt_first, false_assignment, 403, bearer=reader, **boolean_opt_in)
    for invalid in ("false", "true", 0, 1, "unknown"):
        put(bolt_first, bolt_assignment(invalid), 422, **boolean_opt_in)
    explicit_null = bolt_assignment(None)
    explicit_null["values"].append(value(galvanized, "boolean", None))
    preview(bolt_first, explicit_null, 422, **boolean_opt_in)
    put(bolt_first, explicit_null, 422, **boolean_opt_in)
    preview(bolt_first, false_assignment, **boolean_opt_in)
    preview(bolt_first, bolt_assignment(None), **boolean_opt_in)
    put(bolt_first, false_assignment, **boolean_opt_in)
    put(bolt_second, bolt_assignment(True), **boolean_opt_in)
    put(bolt_second, false_assignment, 409, **boolean_opt_in)
    bolt_third = f"{bolt_current}/revisions/3"
    put(bolt_third, false_assignment, **boolean_opt_in)
    put(bolt_third, bolt_assignment(None), 409, **boolean_opt_in)
    for path, assignment, location in (
        (bolt_first, false_assignment, bolt_first),
        (bolt_second, bolt_assignment(True), bolt_second),
        (bolt_current, false_assignment, bolt_third),
    ):
        retain(path, assignment, location=location, opt_in=BOOLEAN_TYPES)
        assert request(path, bearer=reader)[0] == 406

    rows = {}
    for state, dimension in ((True, "M8"), (None, "M8"), (False, "M10")):
        path, article = register_article("Catalog bolt")
        put(f"{path}/classification/revisions/1", bolt_assignment(state, dimension), **boolean_opt_in)
        rows[state] = article_match(article, 1)
    false_filter = {"attribute_id": galvanized, "type": "boolean", "value": False}
    true_filter = {**false_filter, "value": True}
    mixed_filter = boolean_catalog(false_filter, {"attribute_id": thread, "type": "text", "value": "M8"},
                                   integer_filter)
    matches_false = sorted([article_match(bolt_article, 3), rows[False]], key=lambda row: row["id"])
    retain(boolean_catalog(false_filter), {"items": matches_false}, bearer=catalog_reader, opt_in=BOOLEAN_TYPES)
    retain(boolean_catalog(true_filter), {"items": [rows[True]]}, bearer=catalog_reader, opt_in=BOOLEAN_TYPES)
    retain(mixed_filter, {"items": [article_match(bolt_article, 3)]}, bearer=catalog_reader, opt_in=BOOLEAN_TYPES)
    retain(bolt_catalog, {"items": sorted([article_match(bolt_article, 3), *rows.values()],
                                          key=lambda row: row["id"])}, bearer=catalog_reader)
    retain(f"{boolean_catalog(false_filter)}&limit=1",
           {"items": matches_false[:1], "next_after": matches_false[0]["id"]},
           bearer=catalog_reader, opt_in=BOOLEAN_TYPES)
    retain(f"{boolean_catalog(false_filter)}&limit=1&after={matches_false[0]['id']}",
           {"items": matches_false[1:]}, bearer=catalog_reader, opt_in=BOOLEAN_TYPES)
    assert request(mixed_filter, bearer=catalog_reader)[0] == 422
    assert request(mixed_filter, bearer=reader, **boolean_opt_in)[0] == 403
    for invalid in ("false", "true", "unknown", 0, 1, None):
        path = boolean_catalog({**false_filter, "value": invalid})
        assert request(path, bearer=catalog_reader, **boolean_opt_in)[0] == 400
    wrong_slot = boolean_catalog({**false_filter, "attribute_id": thread})
    assert request(wrong_slot, bearer=catalog_reader, **boolean_opt_in)[0] == 422
    assert request(boolean_catalog(false_filter, true_filter), bearer=catalog_reader, **boolean_opt_in)[0] == 400

    bolt_v2 = {**bolt_v1, "attributes": [slot(galvanized, False)]}
    put(class_path(bolt_class, 2), bolt_v2, **boolean_opt_in)
    optional_bolt, _ = register_article("Bolt with no recorded finish")
    optional_assignment = {"class_id": bolt_class, "class_revision": 2, "values": []}
    optional_first = f"{optional_bolt}/classification/revisions/1"
    put(optional_first, optional_assignment, 422)
    put(optional_first, optional_assignment, **boolean_opt_in)
    retain(optional_first, optional_assignment, location=optional_first)
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)):
        assert request(galvanized_path, bearer=reader, scope=scope, **boolean_opt_in)[0] == 404
        assert request(bolt_current, bearer=reader, scope=scope, **boolean_opt_in)[0] == 404
        assert request(mixed_filter, bearer=catalog_reader, scope=scope, **boolean_opt_in)[0] == 404
        put(bolt_path, bolt_v1, 422, scope=scope, **boolean_opt_in)
        for key in (galvanized, coated):
            put(attribute_path(key), galvanized_definition, scope=scope, **boolean_opt_in)
        foreign_class = {**bolt_v1, "attributes": bolt_v1["attributes"][:2]}
        put(bolt_path, foreign_class, scope=scope, **boolean_opt_in)
        foreign_path, foreign_article = register_article("Foreign bolt", bearer=foreign_writer, scope=scope)
        put(f"{foreign_path}/classification/revisions/1", {
            **false_assignment, "values": [value(galvanized, "boolean", False), value(coated, "boolean", False)],
        }, scope=scope, **boolean_opt_in)
        assert request(boolean_catalog(false_filter), bearer=catalog_reader, scope=scope, **boolean_opt_in)[2] == {
            "items": [article_match(foreign_article, 1)],
        }
    retain(boolean_catalog(false_filter), {"items": matches_false}, bearer=catalog_reader, opt_in=BOOLEAN_TYPES)
    retain(resolved(ATTRIBUTES, "Verzinkt"), candidates())
    retain(resolved(ATTRIBUTES, "Verzinkt"), candidates((galvanized, 1, "Verzinkt")), opt_in=BOOLEAN_TYPES)
    retain(localized(galvanized_path), translated(galvanized_definition, "Verzinkt"), opt_in=BOOLEAN_TYPES)
    assert request(localized(galvanized_path), bearer=reader)[0] == 406
    retain(localized(thread_path), translated(definitions[thread], "Gewinde", "Gewindebezeichnung", "Thread",
                                              "Gewindegröße"))
    retain(localized(thread_path, "en"),
           translated(definitions[thread], "Thread designation", "Thread size", "Thread", locale="en"))
    retain(localized(mass_path), translated(definitions[mass], "Nominal mass"))
    retain(resolved(ATTRIBUTES, "Nominal mass"), candidates((mass, 1, "Nominal mass")))
    retain(resolved(ATTRIBUTES, "Gewinde"), candidates((thread, 1, "Gewinde")))
    retain(resolved(ATTRIBUTES, "Gewindegröße"), candidates((thread, 1, "Gewinde")))
    retain(resolved(ATTRIBUTES, "Thread", "en"), candidates((thread, 1, "Thread designation")))
    retain(resolved(ATTRIBUTES, "Thread"), candidates((thread, 1, "Gewinde"),
                                                      (inspection, 1, "Gewindebezeichnung")))
    retain(resolved(ATTRIBUTES, "Gewindebezeichnung"), candidates(
        (thread, 1, "Gewinde"), (inspection, 1, "Gewindebezeichnung"), (packaging_mass, 1, "Gewindebezeichnung"),
    ))
    retain(resolved(ATTRIBUTES, "Magnetic pole pairs", "en"), candidates((poles, 1, "Pole-pair count")))
    retain(resolved(CLASSES, "Elektromotor"), candidates((motor_class, 1, "Elektromotor")))
    retain(resolved(CLASSES, "Drive motor", "en"), candidates((motor_class, 1, "Electric motor")))
    retain(resolved(CLASSES, "Machine screw"), candidates((screw_class, 3, "Machine screw")))
    retain(resolved(CLASSES, "Gewindeschraube"), candidates())
    retain(resolved(CLASSES, "Befestigungsschraube"), candidates())
    retain(localized(class_path(screw_class, 1)), translated(screw_v1, "Schraube", "Gewindeschraube"))
    retain(localized(class_path(screw_class, 2)), translated(screw_v2, "Maschinenschraube", "Befestigungsschraube"))
    retain(localized(class_path(screw_class, 2), "en"), translated(screw_v2, "Screw", locale="en"))
    retain(localized(class_path(screw_class, 3)), translated(renamed_screw, "Machine screw"))
    retain(named(ATTRIBUTES, "Gewinde"), {"items": []})  # v1 name still searches canonical names only.
    retain(named(CLASSES, "Elektromotor"), {"items": []})
    for exact_term in ("gewinde", "Gewinde ", "Gewin", "Gewindegro\u0308ße"):
        retain(resolved(ATTRIBUTES, exact_term), candidates())
    retain(resolved(ATTRIBUTES, "Gewinde", "en"), candidates())
    for path in (localized(thread_path), localized(class_path(screw_class, 1)),
                 resolved(CLASSES, "Elektromotor"), resolved(ATTRIBUTES, "Gewinde")):
        assert request(path, bearer=None)[0] == 401
        assert request(path, bearer=steward)[0] == 403
        assert request(path, bearer=reader, scope=(TENANT, EXTERNAL_ORGANIZATION))[0] == 403
        assert request(f"{path}&locale=en", bearer=reader)[0] == 400
        assert request(f"{path}&organization_id={ORGANIZATION}", bearer=reader)[0] == 400
    for term, locale in (("Gear", "fr"), (" ", "de"), ("x" * 121, "de")):
        assert request(resolved(ATTRIBUTES, term, locale), bearer=reader)[0] == 400
    assert request(f"{CLASSES}/resolve?locale=de", bearer=reader)[0] == 400

    bounded_poles, moisture, revised_moisture, bounded_motor_class, board_class = (str(uuid4()) for _ in range(5))
    range_opt_in = {"extra_headers": NUMERIC_RANGE}
    pole_path, moisture_path = attribute_path(bounded_poles), attribute_path(moisture)
    pole_definition = {"name": "Pole pairs", "constraint": {"type": "integer", "range": {"min": 1, "max": 8}}}
    moisture_definition = {
        "name": "Board moisture", "constraint": {"type": "decimal", "unit": "PCT",
                                                "range": {"min": "0", "max": "19.125001"}},
    }
    put(pole_path, pole_definition, 422)
    put(pole_path, pole_definition, 422, extra_headers=BOOLEAN_TYPES)
    put(pole_path, pole_definition, 403, bearer=reader, **range_opt_in)
    for bounds in (None, [1, 8], {"min": 1}, {"min": 9, "max": 8}, {"min": 1, "max": 2**31}):
        put(pole_path, {**pole_definition, "constraint": {"type": "integer", "range": bounds}},
            422, **range_opt_in)
    put(pole_path, pole_definition, **range_opt_in)
    put(pole_path, {**pole_definition, "constraint": {"type": "integer", "range": {"min": 2, "max": 8}}},
        409, **range_opt_in)
    assert request(pole_path, bearer=reader)[0] == 406
    assert request(pole_path, bearer=reader, extra_headers={
        "X-Nabs-Classification-Constraints": "Numeric-range",
    })[0] == 406
    assert request(galvanized_path, bearer=reader, **range_opt_in)[0] == 406
    retain(pole_path, pole_definition, opt_in=NUMERIC_RANGE)
    retain(resolved(ATTRIBUTES, "Pole pairs"), candidates((poles, 1, "Polpaarzahl")))
    retain(resolved(ATTRIBUTES, "Pole pairs"), candidates((poles, 1, "Polpaarzahl"),
                                                        (bounded_poles, 1, "Pole pairs")), opt_in=NUMERIC_RANGE)
    pole_list = f"{named(ATTRIBUTES, 'Pole pairs')}&limit=1"
    pole_entries = sorted([attribute_entry(poles, definitions[poles]), attribute_entry(bounded_poles, pole_definition)],
                          key=lambda row: row["id"])
    retain(pole_list, {"items": [attribute_entry(poles, definitions[poles])]})
    retain(pole_list, {"items": pole_entries[:1], "next_after": pole_entries[0]["id"]}, opt_in=NUMERIC_RANGE)
    retain(f"{pole_list}&after={pole_entries[0]['id']}", {"items": pole_entries[1:]}, opt_in=NUMERIC_RANGE)

    # PCT is a standard unit: no registration needed.
    for bounds in ({"min": "0", "max": "0.0"}, {"min": "19.125002", "max": "19.125001"},
                   {"min": "0", "max": "19.1250001"}, {"min": "0", "max": 19},
                   {"min": "0", "max": "19", "unit": "G"}):
        put(moisture_path, {**moisture_definition, "constraint": {
            "type": "decimal", "unit": "PCT", "range": bounds,
        }}, 422, **range_opt_in)
    put(moisture_path, {**moisture_definition, "localizations": {"de": {"label": "Holzfeuchte"}}},
        **range_opt_in)
    put(moisture_path, moisture_definition, 409, **range_opt_in)
    assert request(localized(moisture_path), bearer=reader)[0] == 406
    retain(localized(moisture_path), translated(moisture_definition, "Holzfeuchte"), opt_in=NUMERIC_RANGE)

    bounded_motor = {"name": "Bounded motor", "attributes": [slot(bounded_poles, True)]}
    board_v1 = {"name": "Timber board", "attributes": [slot(moisture, False)]}
    put(class_path(bounded_motor_class, 1), bounded_motor)
    put(class_path(board_class, 1), board_v1)
    motor_path, _ = register_article("Motor with bounded pole pairs")
    motor_current = f"{motor_path}/classification"
    motor_rev1, motor_rev2 = (f"{motor_current}/revisions/{revision}" for revision in (1, 2))
    motor_nominal = {"class_id": bounded_motor_class, "class_revision": 1, "values": []}
    put(motor_rev1, motor_nominal, 422)  # Required even when the value is unknown.
    for count in (0, 9):
        candidate = {**motor_nominal, "values": [value(bounded_poles, "integer", count)]}
        preview(motor_rev1, candidate, failure=("outside_bounds", bounded_poles))
        put(motor_rev1, candidate, 422)
    assert request(motor_current, bearer=reader)[0] == 404
    for count, path in ((1, motor_rev1), (8, motor_rev2)):
        saved = {**motor_nominal, "values": [value(bounded_poles, "integer", count)]}
        preview(path, saved)
        put(path, saved)
        retain(path, saved, location=path)

    board_path, board_article = register_article("Timber board")
    board_current = f"{board_path}/classification"
    board_rev1, board_rev2, board_rev3, board_rev4 = (f"{board_current}/revisions/{i}" for i in range(1, 5))
    unknown_moisture = {"class_id": board_class, "class_revision": 1, "values": []}
    put(board_rev1, unknown_moisture)
    retain(board_rev1, unknown_moisture, location=board_rev1)
    board_catalog = f"{class_path(board_class, 1)}/articles"

    def exact_moisture(amount):
        criterion = {"attribute_id": moisture, "type": "decimal", "value": amount, "unit": "PCT"}
        return f"{board_catalog}?{urlencode(exact_query(criterion))}"

    assert request(exact_moisture("0"), bearer=catalog_reader)[2] == {"items": []}
    for amount, unit in ((None, "PCT"), ("19.125002", "PCT"), ("0", "G"), ("0.0", "PCT")):
        put(board_rev2, {**unknown_moisture, "values": [value(moisture, "decimal", amount, unit=unit)]}, 422)
    preview(board_rev2, {**unknown_moisture, "values": [value(moisture, "decimal", "19.125002", unit="PCT")]},
            failure=("outside_bounds", moisture))
    assert request(board_rev2, bearer=reader)[0] == 404
    assert request(board_current, bearer=reader)[2] == unknown_moisture
    for revision, amount, path in ((2, "0", board_rev2), (3, "19.125001", board_rev3)):
        saved = {**unknown_moisture, "values": [value(moisture, "decimal", amount, unit="PCT")]}
        preview(path, saved)
        put(path, saved)
        assert request(exact_moisture(amount), bearer=catalog_reader)[2] == {
            "items": [article_match(board_article, revision)],
        }
        retain(path, saved, location=path)
        put(path, saved, 409)
    retain(exact_moisture("19.125002"), {"items": []}, bearer=catalog_reader)
    legacy_interval = {"attribute_id": moisture, "type": "decimal", "range": {"min": "10", "max": "12"}, "unit": "PCT"}
    assert request(f"{board_catalog}?{urlencode(exact_query(legacy_interval))}", bearer=catalog_reader)[0] == 400
    moisture_interval = mass_interval("19.125001", "20", attribute_id=moisture, unit="PCT")
    moisture_window = f"{board_catalog}?{urlencode(exact_query(moisture_interval))}"
    assert request(moisture_window, bearer=catalog_reader)[2] == {
        "items": [article_match(board_article, 3)],
    }

    revised_definition = {"name": "Board moisture (revised)", "constraint": {
        "type": "decimal", "unit": "PCT", "range": {"min": "10", "max": "19.125"},
    }}
    put(attribute_path(revised_moisture), revised_definition, **range_opt_in)
    board_v2 = {**board_v1, "attributes": [slot(revised_moisture, False)]}
    put(class_path(board_class, 2), board_v2)
    new_board = {**unknown_moisture, "class_revision": 2}
    put(board_rev4, {**new_board, "values": [value(revised_moisture, "decimal", "19.125001", unit="PCT")]}, 422)
    put(board_rev4, new_board)
    retain(moisture_window, {"items": []}, bearer=catalog_reader)
    retain(board_current, new_board, location=board_rev4)
    retain(class_path(board_class, 1), board_v1)
    retain(moisture_path, moisture_definition, opt_in=NUMERIC_RANGE)
    retain(attribute_path(revised_moisture), revised_definition, opt_in=NUMERIC_RANGE)
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)):
        assert request(moisture_path, bearer=reader, scope=scope, **range_opt_in)[0] == 404
        assert request(board_rev3, bearer=reader, scope=scope)[0] == 404
        assert request(resolved(ATTRIBUTES, "Holzfeuchte"), bearer=reader, scope=scope,
                       **range_opt_in)[2] == candidates()
        put(class_path(board_class, 1), board_v1, 422, scope=scope)
        put(board_rev1, unknown_moisture, 404, scope=scope)

    finish, sample_finish, finish_class = (str(uuid4()) for _ in range(3))
    finish_path = attribute_path(finish)
    membership_opt_in = {"extra_headers": MULTI_SELECT}
    finish_definition = {"name": "Surface treatments", "constraint": {
        "type": "multi_select", "allowed_ids": ["oiled", "sanded", "sealed"], "max_selections": 2,
    }}
    constraint = finish_definition["constraint"]
    unsorted_finish = {**finish_definition, "constraint": {
        **constraint, "allowed_ids": list(reversed(constraint["allowed_ids"])),
    }}
    put(finish_path, finish_definition, 422, extra_headers={**BOOLEAN_TYPES, **NUMERIC_RANGE})
    put(finish_path, finish_definition, 403, bearer=reader, **membership_opt_in)
    for fields in ({"allowed_ids": []}, {"allowed_ids": ["oiled", "oiled"]},
                   {"allowed_ids": ["Oiled"]}, {"allowed_ids": ["oiled"]},
                   {"allowed_ids": [f"id{i}" for i in range(17)]},
                   {"max_selections": 0}, {"max_selections": 9}):
        put(finish_path, {**finish_definition, "constraint": {**constraint, **fields}}, 422,
            **membership_opt_in)
    put(finish_path, {**unsorted_finish, "localizations": {"de": {"label": "Oberflächenbehandlung"}}},
        canonical=finish_definition, **membership_opt_in)
    put(finish_path, finish_definition, 409, **membership_opt_in)
    sample_definition = {**finish_definition, "name": "Sample surface treatments"}
    put(attribute_path(sample_finish), sample_definition, **membership_opt_in)
    for path in (finish_path, localized(finish_path)):
        assert request(path, bearer=reader)[0] == 406
    retain(finish_path, finish_definition, opt_in=MULTI_SELECT)
    retain(localized(finish_path), translated(finish_definition, "Oberflächenbehandlung"), opt_in=MULTI_SELECT)
    finish_list = named(ATTRIBUTES, finish_definition["name"])
    retain(f"{finish_list}&limit=1", {"items": []})
    retain(f"{finish_list}&limit=1", {"items": [attribute_entry(finish, finish_definition)]}, opt_in=MULTI_SELECT)
    finish_resolve = resolved(ATTRIBUTES, "Oberflächenbehandlung")
    retain(finish_resolve, candidates())
    retain(finish_resolve, candidates((finish, 1, "Oberflächenbehandlung")), opt_in=MULTI_SELECT)

    finished_board = {"name": "Board surface specification",
                      "attributes": [slot(finish, False), slot(sample_finish, True)]}
    finish_class_path = class_path(finish_class, 1)
    put(finish_class_path, finished_board, 422)
    put(finish_class_path, finished_board, **membership_opt_in)
    # Reuse the same immutable treatment definition in another class revision.
    finish_class_v2 = class_path(finish_class, 2)
    revised_board = {**finished_board, "attributes": [slot(sample_finish, True)]}
    put(finish_class_v2, revised_board, **membership_opt_in)
    surface_catalog = f"{finish_class_path}/articles"

    def contains(path=surface_catalog, attribute=finish, choice="oiled", **query):
        criterion = {"attribute_id": attribute, "type": "multi_select", "value": choice}
        return f"{path}?{urlencode(dict(criteria=json.dumps([criterion]), **query))}"

    oiled_path, oiled_board = register_article("Oiled and sanded board")
    plain_path, plain_board = register_article("Board with confirmed untreated surface")
    unknown_path, unknown_board = register_article("Board with unknown surface treatments")
    second_path, second_board = register_article("Oiled board")
    oiled_current = f"{oiled_path}/classification"
    oiled_rev1, oiled_rev2, oiled_rev3 = (f"{oiled_current}/revisions/{i}" for i in range(1, 4))

    def select(*ids, attribute=finish):
        return {"attribute_id": attribute, "nominal": {"type": "multi_select", "values": list(ids)}}

    empty_sample = select(attribute=sample_finish)
    base = {"class_id": finish_class, "class_revision": 1}
    oiled = {**base, "values": [select("oiled", "sanded"), empty_sample]}
    unsorted = {**base, "values": [select("sanded", "oiled"), empty_sample]}
    preview(oiled_rev1, oiled, 422)
    preview(oiled_rev1, {**base, "values": []}, 422)
    preview(oiled_rev1, {**base, "values": [select("sealed", "oiled", "sanded"), empty_sample]},
            failure=("incompatible_value", finish), **membership_opt_in)
    preview(oiled_rev1, unsorted, **membership_opt_in)
    put(oiled_rev1, oiled, 422)
    put(oiled_rev1, oiled, 403, bearer=reader, **membership_opt_in)
    for values in ([select("oiled")], [select("oiled", "oiled"), empty_sample],
                   [select("Oiled"), empty_sample], [select("unknown"), empty_sample],
                   [select("sealed", "oiled", "sanded"), empty_sample],
                   [value(finish, "enum", "oiled"), empty_sample]):
        put(oiled_rev1, {**base, "values": values}, 422, **membership_opt_in)
    put(oiled_rev1, {**oiled, "class_revision": 2}, 422, **membership_opt_in)
    put(oiled_rev1, {**oiled, "class_revision": 3}, 422, **membership_opt_in)
    assert request(oiled_current, bearer=reader)[0] == 404
    put(oiled_rev1, unsorted, canonical=oiled, **membership_opt_in)
    put(oiled_rev1, unsorted, 409, **membership_opt_in)
    retain(oiled_rev1, oiled, location=oiled_rev1, opt_in=MULTI_SELECT)
    assert request(oiled_current, bearer=reader, extra_headers=BOOLEAN_TYPES)[0] == 406

    plain = {**base, "values": [select(), select("oiled", attribute=sample_finish)]}
    unknown = {**base, "values": [empty_sample]}
    only_oiled = {**base, "values": [select("oiled"), empty_sample]}
    for path, saved in ((plain_path, plain), (unknown_path, unknown), (second_path, only_oiled)):
        revision = f"{path}/classification/revisions/1"
        preview(revision, saved, **membership_opt_in)
        put(revision, saved, **membership_opt_in)
        retain(revision, saved, location=revision, opt_in=MULTI_SELECT)
    assert request(f"{plain_path}/classification", bearer=reader)[0] == 406

    assert request(contains(), bearer=catalog_reader)[0] == 422
    assert request(contains(), bearer=reader, **membership_opt_in)[0] == 403
    assert request(contains(), bearer=legacy_reader, **membership_opt_in)[0] == 403
    assert request(contains(choice="Oiled"), bearer=catalog_reader, **membership_opt_in)[0] == 400
    assert request(contains(choice="unknown"), bearer=catalog_reader, **membership_opt_in)[0] == 422
    assert request(contains(attribute=material), bearer=catalog_reader, **membership_opt_in)[0] == 422
    unsupported_criterion = {"attribute_id": finish, "type": "multi_select", "values": ["oiled"]}
    other_criterion = {"attribute_id": sample_finish, "type": "text", "value": "oiled"}
    assert request(f"{surface_catalog}?{urlencode(exact_query(unsupported_criterion, other_criterion))}",
                   bearer=catalog_reader, **membership_opt_in)[0] == 400
    enum_criterion = {"attribute_id": finish, "type": "enum", "value": "oiled"}
    assert request(f"{surface_catalog}?{urlencode(exact_query(enum_criterion))}",
                   bearer=catalog_reader, **membership_opt_in)[0] == 422
    exact_matches = sorted([article_match(oiled_board, 1), article_match(second_board, 1)], key=lambda row: row["id"])
    cursor = exact_matches[0]["id"]
    assert request(contains(limit=1), bearer=catalog_reader, **membership_opt_in)[2] == {
        "items": exact_matches[:1], "next_after": cursor,
    }
    assert request(contains(limit=1, after=cursor), bearer=catalog_reader, **membership_opt_in)[2] == {
        "items": exact_matches[1:],
    }
    retain(contains(attribute=sample_finish), {"items": [article_match(plain_board, 1)]},
           bearer=catalog_reader, opt_in=MULTI_SELECT)
    assert request(surface_catalog, bearer=catalog_reader)[2] == {"items": sorted(
        [article_match(row, 1) for row in (oiled_board, plain_board, unknown_board, second_board)],
        key=lambda row: row["id"],
    )}

    # Adding a selection in the same class revision updates the current facet result.
    plain_revision_two = f"{plain_path}/classification/revisions/2"
    sealed = {**base, "values": [select("sealed"), select("oiled", attribute=sample_finish)]}
    put(plain_revision_two, sealed, **membership_opt_in)
    retain(contains(choice="sealed"), {"items": [article_match(plain_board, 2)]},
           bearer=catalog_reader, opt_in=MULTI_SELECT)
    retain(contains(attribute=sample_finish), {"items": [article_match(plain_board, 2)]},
           bearer=catalog_reader, opt_in=MULTI_SELECT)

    revision_two = {**base, "class_revision": 2, "values": [select("sanded", attribute=sample_finish)]}
    put(oiled_rev2, revision_two, **membership_opt_in)
    put(oiled_rev3, oiled, 422, **membership_opt_in)
    retain(oiled_current, revision_two, location=oiled_rev2, opt_in=MULTI_SELECT)
    retain(contains(), {"items": [article_match(second_board, 1)]}, bearer=catalog_reader, opt_in=MULTI_SELECT)
    retain(contains(f"{finish_class_v2}/articles", sample_finish, "sanded"),
           {"items": [article_match(oiled_board, 2)]}, bearer=catalog_reader, opt_in=MULTI_SELECT)
    assert request(contains(f"{finish_class_v2}/articles"), bearer=catalog_reader, **membership_opt_in)[0] == 422
    retain(finish_class_path, finished_board)
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)):
        assert request(finish_path, bearer=reader, scope=scope, **membership_opt_in)[0] == 404
        assert request(oiled_rev1, bearer=reader, scope=scope, **membership_opt_in)[0] == 404
        assert request(contains(), bearer=catalog_reader, scope=scope, **membership_opt_in)[0] == 404
        put(finish_class_path, finished_board, 422, scope=scope, **membership_opt_in)
        put(oiled_rev1, oiled, 404, scope=scope, **membership_opt_in)
        # A colliding class and choice ID in an authorized foreign scope still yields no local Articles.
        put(finish_path, finish_definition, scope=scope, **membership_opt_in)
        put(attribute_path(sample_finish), sample_definition, scope=scope, **membership_opt_in)
        put(finish_class_path, finished_board, scope=scope, **membership_opt_in)
        assert request(contains(), bearer=catalog_reader, scope=scope, **membership_opt_in)[2] == {"items": []}

    retain_pages(CLASSES, [
        class_entry(screw_class, 3, renamed_screw), class_entry(motor_class, 1, motor_v1),
        class_entry(bolt_class, 2, bolt_v2),
        class_entry(bounded_motor_class, 1, bounded_motor), class_entry(board_class, 2, board_v2),
        class_entry(finish_class, 2, revised_board),
    ])
    retain_pages(ATTRIBUTES, [
        *(attribute_entry(key, definition) for key, definition in definitions.items()),
        attribute_entry(before_id, legacy_definition), attribute_entry(after_id, legacy_definition),
    ])
    print("Typed Article classification, scoped discovery, validation and concurrency checks passed")
    # Last, because the checks above want the other organization empty.
    classes_with_their_attributes(request)
    return checkpoints


def verify_persisted(request, checkpoints, **options):
    reader = token(subject="synthetic-classification-reader")
    catalog_reader = token(subject=CATALOG_READER)
    for (path, opt_in), (expected, location) in checkpoints.items():
        bearer = catalog_reader if path.split("?")[0].endswith("/articles") else reader
        status, headers, result = request(path, bearer=bearer, extra_headers=dict(opt_in), **options)
        result = comparable(path, result)
        assert (status, result) == (200, expected), (path, status, result)
        assert headers.get("Content-Location") == location
    print("Article classification persisted with exact historical revisions and current discovery pages")
