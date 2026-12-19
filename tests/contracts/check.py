import json
from copy import deepcopy
from datetime import datetime, timedelta
from pathlib import Path
from uuid import UUID, uuid4
from zoneinfo import ZoneInfo

import exact_planned_purchasing
from jsonschema import Draft202012Validator, FormatChecker
from openapi_spec_validator import validate_url
from referencing import Registry, Resource
from referencing.jsonschema import DRAFT202012
import yaml


ROOT = Path(__file__).resolve().parents[2] / "contracts"
OPENAPI = ROOT / "openapi/master-data-v1.yaml"


def load(path):
    return json.loads(path.read_text())


schemas = {}
for path in (ROOT / "schemas").glob("*.json"):
    schema = load(path)
    Draft202012Validator.check_schema(schema)
    schemas[path] = schema
registry = Registry().with_resources((path.as_uri(), Resource.from_contents(data))
                                     for path, data in schemas.items())


def validator(name):
    path = ROOT / "schemas" / name
    return Draft202012Validator({"$ref": path.as_uri()}, registry=registry,
                                format_checker=FormatChecker())


def api_validator(api, schema, *, path=None):
    wrapper = {
        "$ref": f"#/components/schemas/{schema}", "components": api["components"],
    }
    if path is not None:
        wrapper["$id"] = path.as_uri()
    return Draft202012Validator(wrapper, registry=registry, format_checker=FormatChecker())


def check_article_classification(api):
    attribute = api_validator(api, "ClassificationAttribute")
    create = api_validator(api, "CreateClassificationAttribute")
    bounded_integer = {"type": "integer", "range": {"min": -2**31, "max": 2**31 - 1}}
    bounded_decimal = {"type": "decimal", "unit": "PCT", "range": {"min": "0", "max": "19.125001"}}
    multi_select = {"type": "multi_select", "allowed_ids": ["sanded", "oiled"], "max_selections": 2}
    for constraint in (
        {"type": "text"}, {"type": "integer"}, {"type": "boolean"}, {"type": "decimal", "unit": "G"},
        {"type": "enum", "allowed_values": ["Stainless steel", "Brass"]},
        bounded_integer, bounded_decimal, multi_select,
    ):
        definition = {"name": "Nominal specification", "constraint": constraint}
        attribute.validate(definition)
        create.validate(definition)
    for invalid in (
        {"type": "text", "unit": "G"}, {"type": "decimal"}, {"type": "object"},
        {"type": "boolean", "unit": "G"}, {"type": "boolean", "default": False},
        {"type": "enum", "allowed_values": ["Brass", "Brass"]},
        {"type": "text", "range": bounded_integer["range"]},
        {"type": "integer", "range": None},
        {**bounded_integer, "range": [-1, 1]},
        {**bounded_integer, "range": {"min": 0}},
        {**bounded_integer, "range": {"min": 0, "max": 2**31}},
        {**bounded_decimal, "range": {"min": "0.0", "max": "1"}},
        {**bounded_decimal, "range": {"min": "0", "max": 1}},
        {**bounded_decimal, "range": {"min": "0", "max": "1", "unit": "G"}},
        *({**multi_select, "allowed_ids": ids} for ids in (
            [], ["oiled", "oiled"], ["Oiled"], ["oiled\n"], ["a" * 33], ["x"] * 17,
        )),
        *({**multi_select, "max_selections": limit} for limit in (None, 0, 9, "2")),
        {"type": "multi_select", "allowed_ids": ["oiled"]},
    ):
        definition = {"name": "Nominal specification", "constraint": invalid}
        assert not attribute.is_valid(definition)
        assert not create.is_valid(definition)

    mass, material = str(uuid4()), str(uuid4())
    api_validator(api, "ArticleClassRevision").validate({
        "name": "Screw", "attributes": [
            {"attribute_id": mass, "required": False}, {"attribute_id": material, "required": True},
        ],
    })
    assignment = api_validator(api, "ArticleClassification")
    values = [
        {"attribute_id": material, "nominal": {"type": "enum", "value": "Stainless steel"}},
        {"attribute_id": mass, "nominal": {"type": "decimal", "value": "8.5", "unit": "G"}},
    ]
    screw = {"class_id": str(uuid4()), "class_revision": 1, "values": values}
    assignment.validate(screw)
    assignment.validate({**screw, "values": values[:1]})
    assert not assignment.is_valid({**screw, "class_revision": 0})
    assert not assignment.is_valid({**screw, "organization_id": str(uuid4())})
    nominal = api_validator(api, "ClassificationNominal")
    nominal.validate({"type": "integer", "value": 2})
    nominal.validate({"type": "integer", "value": 0})
    nominal.validate({"type": "decimal", "value": "0", "unit": "G"})
    for boolean in (False, True):
        explicit = {"type": "boolean", "value": boolean}
        nominal.validate(explicit)
        assert not nominal.is_valid({**explicit, "unit": "G"})
        assignment.validate({**screw, "values": [*values, {
            "attribute_id": str(uuid4()), "nominal": explicit,
        }]})
    for value in (None, "unknown", "false", "true", 0, 1):
        assert not nominal.is_valid({"type": "boolean", "value": value})
    assert not nominal.is_valid({"type": "boolean"})
    for value in (8.5, None, "8.0", "00", "-0", "8e0", "0.0000001", "8\n"):
        assert not nominal.is_valid({"type": "decimal", "value": value, "unit": "G"})
    assert not nominal.is_valid({"type": "text", "value": "\t"})
    assert not nominal.is_valid({"type": "integer", "value": 2**31})
    for selected in ([], ["sanded", "oiled"]):
        explicit = {"type": "multi_select", "values": selected}
        nominal.validate(explicit)
        assignment.validate({**screw, "values": [{"attribute_id": mass, "nominal": explicit}]})
    for selected in (None, "oiled", [1], ["Oiled"], ["oiled", "oiled"], [f"id{i}" for i in range(9)]):
        assert not nominal.is_valid({"type": "multi_select", "values": selected})
    assert not nominal.is_valid({"type": "multi_select", "value": "oiled"})

    revision_path = "/v1/articles/{id}/classification/revisions/{revision}"
    preview_path = api["paths"][f"{revision_path}/preview"]
    preview = preview_path["post"]
    assert preview["operationId"] == "previewArticleClassification"
    assert preview_path["parameters"] == api["paths"][revision_path]["parameters"]
    assert preview["requestBody"] == api["paths"][revision_path]["put"]["requestBody"]
    assert preview["responses"]["200"]["content"]["application/json"]["schema"] == {
        "$ref": "#/components/schemas/ArticleClassificationPreview",
    }
    result = api_validator(api, "ArticleClassificationPreview")
    result.validate({"valid": True})
    for reason in ("duplicate_attribute", "incompatible_value", "outside_bounds",
                   "required_missing", "attribute_not_in_class"):
        result.validate({"valid": False, "reason": reason, "attribute_id": mass})
    for invalid in (
        {"valid": False},
        {"valid": True, "reason": "outside_bounds", "attribute_id": mass},
        {"valid": False, "reason": "other", "attribute_id": mass},
        {"valid": False, "reason": "outside_bounds", "attribute_id": "bad-id"},
        {"valid": False, "reason": "outside_bounds", "attribute_id": mass, "values": values},
    ):
        assert not result.is_valid(invalid)

    for suffix, schema, item in (
        ("attributes", "ClassificationAttributePage", {
            "id": mass, "definition": {"name": "Mass", "constraint": {"type": "decimal", "unit": "G"}},
        }),
        ("classes", "ArticleClassPage", {
            "id": screw["class_id"], "revision": 2, "class": {
                "name": "Screw", "attributes": [{"attribute_id": mass, "required": True}],
            },
        }),
    ):
        path = api["paths"][f"/v1/classification/{suffix}"]
        operation = path["get"]
        assert set(path) == {"parameters", "get"}
        assert not {"requestBody", "security"} & operation.keys()
        assert set(operation["responses"]) == {"200", "400", "401", "403", "503"}
        assert {p["name"]: p["schema"] for p in path["parameters"] if p.get("in") == "query"} == {
            "name": {"$ref": "#/components/schemas/ClassificationText"},
            "after": {"$ref": "#/components/schemas/ClassificationId"},
            "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 25},
        }
        assert operation["responses"]["200"]["content"]["application/json"]["schema"] == {
            "$ref": f"#/components/schemas/{schema}",
        }
        page = api_validator(api, schema)
        page.validate({"items": []})
        page.validate({"items": [item]})
        page.validate({"items": [item], "next_after": item["id"]})
        assert not page.is_valid({"items": [item], "next_after": None})
        assert not page.is_valid({"items": [item] * 51})
        assert not page.is_valid({"items": [{**item, "tenant_id": str(uuid4())}]})
        assert not page.is_valid({"items": [{key: value for key, value in item.items() if key != "id"}]})
        if suffix == "classes":
            assert not page.is_valid({"items": [{**item, "revision": 0}]})

    path = api["paths"]["/v1/classification/classes/{id}/revisions/{revision}/articles"]
    operation = path["get"]
    assert set(operation["responses"]) == {"200", "400", "401", "403", "404", "422", "503"}
    assert operation["responses"]["200"]["content"]["application/json"]["schema"] == {
        "$ref": "#/components/schemas/ClassifiedArticlePage",
    }
    query = {p["name"]: p for p in path["parameters"] if p.get("in") == "query"}
    assert set(query) == {"attribute_id", "type", "value", "criteria", "after", "limit"}
    assert query["type"]["schema"]["enum"] == ["text", "enum", "multi_select"]
    assert not query["criteria"].get("required")
    criteria = query["criteria"]["content"]["application/json"]["schema"]
    assert (criteria["type"], criteria["minItems"], criteria["maxItems"]) == ("array", 1, 4)
    filters = Draft202012Validator({**criteria, "components": api["components"]},
                                  format_checker=FormatChecker())
    text = {"attribute_id": str(uuid4()), "type": "text", "value": "M8"}
    enum = {"attribute_id": material, "type": "enum", "value": "Brass"}
    integer = {"attribute_id": str(uuid4()), "type": "integer", "value": 0}
    decimal = {"attribute_id": mass, "type": "decimal", "value": "999999999999999999.999999", "unit": "G"}
    boolean = {"attribute_id": str(uuid4()), "type": "boolean", "value": False}
    integer_interval = {"attribute_id": integer["attribute_id"], "type": "integer_interval",
                        "min": -(2**31), "max": 2**31 - 1}
    decimal_interval = {"attribute_id": mass, "type": "decimal_interval",
                        "min": "9.999999", "max": "999999999999999999.999999", "unit": "G"}
    for valid in ([text, enum], [integer], [decimal], [text, enum, integer, decimal],
                  [boolean], [{**boolean, "value": True}], [boolean, enum, decimal],
                  [integer_interval], [decimal_interval],
                  [text, enum, integer_interval, decimal_interval]):
        filters.validate(valid)
    for invalid in (
        [], [text], [enum], [text, enum, integer, decimal, text],
        [{**integer, "value": "0"}], [{**integer, "value": 2**31}],
        [{**integer, "unit": "G"}], [{**decimal, "unit": None}], [{**decimal, "value": 8.5}],
        [{**decimal, "value": "8.50"}], [{**decimal, "value": "0.0000001"}],
        [{key: value for key, value in decimal.items() if key != "unit"}],
        [{**decimal, "maximum": "10"}],
        *([{**boolean, "value": value}] for value in (None, "unknown", "false", "true", 0, 1)),
        [{**boolean, "unit": "G"}], [{"attribute_id": boolean["attribute_id"], "type": "boolean"}],
        [text, {"attribute_id": mass, "type": "multi_select", "values": ["oiled"]}],
        [{**integer_interval, "min": "-2"}], [{**integer_interval, "max": 2**31}],
        [{**integer_interval, "unit": "G"}], [{**integer_interval, "value": 0}],
        [{**decimal_interval, "min": 9.5}], [{**decimal_interval, "max": "10.0"}],
        [{**decimal_interval, "unit": None}], [{**decimal_interval, "max": None}],
        [{key: value for key, value in decimal_interval.items() if key != "unit"}],
        [{key: value for key, value in decimal_interval.items() if key != "max"}],
    ):
        assert not filters.is_valid(invalid), invalid
    page = api_validator(api, "ClassifiedArticlePage", path=OPENAPI)
    item = {"id": str(uuid4()), "sku": "NM-SCREW", "name": "Fastening screw",
            "revision": 1, "assignment_revision": 2}
    page.validate({"items": []})
    page.validate({"items": [item], "next_after": item["id"]})
    assert not page.is_valid({"items": [{**item, "assignment_revision": 0}]})
    assert not page.is_valid({"items": [{**item, "stock": 0}]})
    assert not page.is_valid({"items": [item], "next_after": None})

    facets_path = api["paths"]["/v1/classification/classes/{id}/revisions/{revision}/facets"]
    assert set(facets_path["get"]["responses"]) == {"200", "400", "401", "403", "404", "422", "503"}
    assert facets_path["get"]["responses"]["200"]["content"]["application/json"]["schema"] == {
        "$ref": "#/components/schemas/ClassificationFacets",
    }
    assert {p["name"] for p in facets_path["parameters"] if p.get("in") == "query"} == {"criteria"}
    facets = api_validator(api, "ClassificationFacets", path=OPENAPI)
    attribute = str(uuid4())
    summary = {"class_id": str(uuid4()), "class_revision": 1, "articles": 3, "attributes": [
        {"attribute_id": attribute, "name": "Material", "type": "enum", "required": True,
         "recorded": 3, "unknown": 0, "values": [{"value": "Brass", "count": 3}, {"value": "Steel", "count": 0}]},
        {"attribute_id": attribute, "name": "Length", "type": "decimal", "required": True,
         "recorded": 2, "unknown": 1, "unit": "MM", "min": "8.5", "max": "30"},
        {"attribute_id": attribute, "name": "Poles", "type": "integer", "required": False,
         "recorded": 1, "unknown": 2, "min": 2, "max": 4},
        {"attribute_id": attribute, "name": "Coated", "type": "boolean", "required": False,
         "recorded": 0, "unknown": 3, "values": [{"value": True, "count": 0}, {"value": False, "count": 0}]},
    ]}
    facets.validate(summary)
    assert not facets.is_valid({**summary, "articles": -1})
    assert not facets.is_valid({**summary, "extra": 1})
    assert not facets.is_valid({**summary, "attributes": [{**summary["attributes"][0], "type": "range"}]})
    assert not facets.is_valid({**summary, "attributes": [{**summary["attributes"][1], "min": 1.5}]})

    opt_in = {"$ref": "#/components/parameters/ClassificationTypes"}
    header = api["components"]["parameters"]["ClassificationTypes"]
    assert (header["in"], header["name"], header["schema"], header.get("required", False)) == (
        "header", "X-Nabs-Classification-Types", {"type": "string", "const": "boolean"}, False,
    )
    assert opt_in in path["parameters"]
    for route in ("/v1/classification/attributes/{id}", "/v1/articles/{id}/classification",
                  "/v1/articles/{id}/classification/revisions/{revision}"):
        assert opt_in in api["paths"][route]["parameters"]
        assert "406" in api["paths"][route]["get"]["responses"]
    assert opt_in in api["paths"]["/v1/classification/attributes"]["get"]["parameters"]
    assert opt_in in api["paths"]["/v1/classification/classes/{id}/revisions/{revision}"]["put"]["parameters"]
    range_opt_in = {"$ref": "#/components/parameters/ClassificationConstraints"}
    header = api["components"]["parameters"]["ClassificationConstraints"]
    assert (header["in"], header["name"], header["schema"], header.get("required", False)) == (
        "header", "X-Nabs-Classification-Constraints", {"type": "string", "const": "numeric-range"}, False,
    )
    for route in ("/v1/classification/attributes/{id}", "/v1/classification/attributes/{id}/localized"):
        assert range_opt_in in api["paths"][route]["parameters"]
        assert "406" in api["paths"][route]["get"]["responses"]
    assert range_opt_in in api["paths"]["/v1/classification/attributes"]["get"]["parameters"]
    assert range_opt_in in api["paths"]["/v1/classification/attributes/resolve"]["parameters"]
    membership_opt_in = {"$ref": "#/components/parameters/ClassificationMultiSelect"}
    header = api["components"]["parameters"]["ClassificationMultiSelect"]
    assert (header["in"], header["name"], header["schema"], header.get("required", False)) == (
        "header", "X-Nabs-Classification-Multi-Select", {"type": "string", "const": "true"}, False,
    )
    assert membership_opt_in in path["parameters"]
    for route in ("/v1/classification/attributes/{id}", "/v1/classification/attributes/{id}/localized",
                  "/v1/articles/{id}/classification", "/v1/articles/{id}/classification/revisions/{revision}"):
        assert membership_opt_in in api["paths"][route]["parameters"]
        assert "406" in api["paths"][route]["get"]["responses"]
    assert membership_opt_in in api["paths"]["/v1/classification/attributes/resolve"]["parameters"]
    assert membership_opt_in in api["paths"]["/v1/classification/attributes"]["get"]["parameters"]
    assert membership_opt_in in api["paths"]["/v1/classification/classes/{id}/revisions/{revision}"]["put"]["parameters"]


def check_classification_localization(api):
    attribute = {"name": "Thread", "constraint": {"type": "text"}}
    class_revision = {
        "name": "Motor", "attributes": [{"attribute_id": str(uuid4()), "required": True}],
    }
    terms = {"de": {"label": "Gewinde", "synonyms": ["Gewindebezeichnung"]},
             "en": {"label": "Thread size"}}
    for resource, command, legacy, localized in (
        (attribute, "CreateClassificationAttribute", "ClassificationAttribute",
         "LocalizedClassificationAttribute"),
        (class_revision, "PublishArticleClassRevision", "ArticleClassRevision",
         "LocalizedArticleClassRevision"),
    ):
        payload = {**resource, "localizations": terms}
        validator = api_validator(api, command)
        validator.validate(resource)
        validator.validate(payload)
        assert not api_validator(api, legacy).is_valid(payload)
        for invalid in (
            None, {"fr": terms["de"]}, {"en": None}, {"en": {"label": "x" * 121}},
            {"en": {"label": "Thread", "synonyms": ["a"] * 2}},
            {"en": {"label": "Thread", "synonyms": ["a", "b", "c", "d", "e"]}},
        ):
            assert not validator.is_valid({**payload, "localizations": invalid})
        view = {"locale": "de", "label": "Gewinde", "synonyms": ["Gewindebezeichnung"],
                "resource": resource}
        api_validator(api, localized).validate(view)
        assert not api_validator(api, localized).is_valid({**view, "resource": payload})

    match, other = ({"id": str(uuid4()), "revision": 1, "label": "Gewinde"} for _ in range(2))
    resolution = api_validator(api, "ClassificationResolution")
    for outcome, matches in (("none", []), ("unique", [match]), ("ambiguous", [match, other])):
        resolution.validate({"outcome": outcome, "matches": matches})
    for outcome, matches in (("none", [match]), ("unique", []), ("ambiguous", [match]),
                             ("ambiguous", [match, other, match])):
        assert not resolution.is_valid({"outcome": outcome, "matches": matches})


def check_execution_readiness_api(inventory):
    # This validates the proposed contract, not any configured grant or route.
    path = ("/v1/inventory/reservations/{order_id}/{line_id}/material-plan"
            "/execution-readiness/{sku}/{revision}")
    assert set(inventory["paths"][path]) == {"get"}
    operation = inventory["paths"][path]["get"]
    assert operation["x-contract-status"] == "proposed"
    assert inventory["security"] == [{"AccessToken": []}]
    assert not {"security", "requestBody"} & operation.keys()
    assert set(operation["responses"]) == {"200", "400", "401", "403", "404", "409", "503"}
    assert operation["responses"]["200"]["headers"]["Cache-Control"]["schema"]["const"] == "no-store"
    assert {(p["in"], p["name"]) for p in operation["parameters"]} == {
        ("header", "X-Nabs-Tenant"), ("header", "X-Nabs-Organization"),
        ("path", "order_id"), ("path", "line_id"), ("path", "sku"), ("path", "revision"),
    }

    readiness = api_validator(inventory, "ExecutionReadiness")
    blocked = load(ROOT / "examples/inventory/novamotion-frame-readiness-v1.json")
    readiness.validate(blocked)
    ready = {**blocked, "state": "ready", "inputs": [
        {**row, "held_pieces": row["required_pieces"], "missing_pieces": "0"}
        for row in blocked["inputs"]
    ]}
    readiness.validate(ready)
    assert not readiness.is_valid({**blocked, "state": "ready"})
    assert not readiness.is_valid({**ready, "state": "blocked"})
    for change in ({"state": "unknown"}, {"inputs": []}, {"unit": "KG"},
                   {"warehouse_id": blocked["plan_id"]}, {"release_granted": True}):
        assert not readiness.is_valid({**blocked, **change})
    for quantity in (14, "-1", "014", "14.0", "14\n", "1000001"):
        invalid = {**blocked["inputs"][0], "held_pieces": quantity}
        assert not readiness.is_valid({**blocked, "inputs": [invalid]})


def check_stock_run_apis(manufacturing, inventory):
    run, warehouse, bin_id, actor = (str(uuid4()) for _ in range(4))
    actuals = dict(sku="CUT-BLANK", revision="A", bom_version=2, warehouse_id=warehouse,
                   location_id=bin_id, unit="EA", planned_output="10", good_output="7",
                   unexplained_shortfall="3", inputs=[dict(sku="RAW-BAR", revision=None, quantity="10")])
    mfg_path = "/v1/manufacturing/stock-runs/{run_id}/completion"
    operations = manufacturing["paths"][mfg_path]
    request_schema = operations["post"]["requestBody"]["content"]["application/json"]["schema"]
    request = Draft202012Validator({**request_schema, "components": manufacturing["components"]},
                                  format_checker=FormatChecker())
    request.validate(actuals)
    for invalid in (
        {"unit": "KG"}, {"good_output": 7}, {"good_output": "7.0"}, {"good_output": "7\n"},
        {"inputs": [dict(sku="RAW-BAR", quantity="10")]}, {"tenant_id": str(uuid4())},
    ):
        assert not request.is_valid(actuals | invalid)
    response_schema = manufacturing["components"]["responses"]["StockRunCompletion"]["content"][
        "application/json"]["schema"]
    response = Draft202012Validator({**response_schema, "components": manufacturing["components"]},
                                   format_checker=FormatChecker())
    pins = [dict(sku=sku, article_id=str(uuid4()), unit_roles_revision=1) for sku in ("RAW-BAR", "CUT-BLANK")]
    completion = actuals | dict(run_id=run, tenant_id=str(uuid4()), organization_id=str(uuid4()),
                               recorded_by=actor, unit_role_pins=pins)
    response.validate(completion)
    assert not response.is_valid(completion | {"unit_role_pins": []})

    inv_path = "/v1/inventory/stock-runs/{run_id}/posting"
    assert "requestBody" not in inventory["paths"][inv_path]["post"]
    schema = api_validator(inventory, "StockRunPosting")
    movements = [
        dict(movement_id=str(uuid4()), sku="RAW-BAR", revision=None, quantity="-10"),
        dict(movement_id=str(uuid4()), sku="CUT-BLANK", revision="A", quantity="7"),
    ]
    posting = dict(run_id=run, posting_id=str(uuid4()), warehouse_id=warehouse, location_id=bin_id,
                   posted_by=actor, posted_at="2026-12-14T00:00:00Z", unit="EA", movements=movements)
    schema.validate(posting)
    for bad_quantity in ("0", "7.5", "07", "-1000001"):
        assert not schema.is_valid(posting | {"movements": [movements[0], movements[1] | {"quantity": bad_quantity}]})


def check_measured_planning_contract(manufacturing):
    root = "/v2/manufacturing/measured-definitions/{sku}/{revision}"
    allowance = manufacturing["paths"][root + "/planned-yield"]["put"]
    preview = manufacturing["paths"][root + "/requirements:preview"]["post"]
    assert allowance["operationId"] == "setMeasuredPlannedYield"
    assert preview["operationId"] == "previewMeasuredRequirements"

    def request(operation):
        body = operation["requestBody"]["content"]["application/json"]["schema"]
        return Draft202012Validator({**body, "components": manufacturing["components"]})

    set_yield = request(allowance)
    for rate in ("0.000001", "0.7", "1"):
        set_yield.validate({"planned_yield": rate})
    for bad in (0.7, None, "0", "0.70", "0.0000001", "1.01", "70", "0.7\n"):
        assert not set_yield.is_valid({"planned_yield": bad})
    target = request(preview)
    target.validate({"target_output": {"value": "70.25", "unit": "KG"}})
    for value, unit in (("70", "EA"), ("70000", "G"), (70, "KG"), ("70.0000001", "KG")):
        assert not target.is_valid({"target_output": {"value": value, "unit": unit}})
    assert not target.is_valid({"target_output": {"value": "70", "unit": "KG"}, "planned_yield": "0.8"})


def check_stock_threshold_api(inventory):
    path = "/v1/inventory/warehouses/{warehouse_id}/stock-threshold"
    assert set(inventory["paths"][path]) == {"get"}
    operation = inventory["paths"][path]["get"]
    assert operation["x-contract-status"] == "proposed"
    assert not {"requestBody", "security"} & operation.keys()
    assert set(operation["responses"]) == {"200", "400", "401", "403", "404", "422", "503"}
    schema = api_validator(inventory, "StockThresholdAnswer")
    answer = load(ROOT / "examples/inventory/stock-threshold-v1.json")
    schema.validate(answer)
    schema.validate({**answer, "rows": []})
    for row in (
        {"sku": "NM-1000", "available": "0"},
        {"sku": "NM-1000", "revision": None, "available": "-1"},
        {"sku": "NM-1000", "revision": None, "available": "0", "physical": "0"},
        {"sku": "NM-1000", "revision": None, "available": "0", "held": "0"},
    ):
        assert not schema.is_valid({**answer, "rows": [row]})
    for invalid in ("0", "010", "10.0", "10\n", "1000001"):
        assert not schema.is_valid({**answer, "threshold": invalid})


def check_warehouse_stock_api(inventory):
    schema = api_validator(inventory, "WarehouseStock")
    answer = load(ROOT / "examples/inventory/warehouse-stock-v1.json")
    schema.validate(answer)
    schema.validate({**answer, "buckets": [], "total": None})
    for physical in (10, "-1", "0.5"):
        assert not schema.is_valid({**answer, "total": {**answer["total"], "physical": physical}})

    placement = api_validator(inventory, "PlaceWarehouseStock")
    command = {"movement_id": answer["warehouse_id"], "location_id": answer["buckets"][1]["location_id"],
               "expected_revision": 1, "sku": answer["sku"], "revision": answer["revision"],
               "direction": "put_away", "quantity": "6"}
    placement.validate(command)
    for invalid in ({"quantity": "0"}, {"expected_revision": 0}, {"direction": "receive"},
                    {"organization_id": answer["warehouse_id"]}):
        assert not placement.is_valid({**command, **invalid})

    transfer = api_validator(inventory, "TransferWarehouseStock")
    destination = str(uuid4())
    move = {name: value for name, value in command.items() if name not in ("direction", "location_id")}
    move.update(source_location_id=command["location_id"], destination_location_id=destination,
                business_reference="MOVE-14")
    transfer.validate(move)
    for invalid in ({"quantity": "-1"}, {"business_reference": " MOVE-14"},
                    {"business_reference": "MOVE-14\n"}, {"destination_warehouse_id": str(uuid4())},
                    {"destination_expected_revision": 1}, {"destination_warehouse_id": "not-a-uuid",
                                                           "destination_expected_revision": 1}):
        assert not transfer.is_valid({**move, **invalid})
    crossing = {**move, "destination_warehouse_id": str(uuid4()), "destination_expected_revision": 3}
    transfer.validate(crossing)
    transfer.validate({**crossing, "unit": "EA", "reason": "Replenish assembly stock"})
    assert not transfer.is_valid({**move, "reason": "Warehouse reason requires a destination"})
    for fields in ({"destination_expected_revision": 0}, {"unit": "KG"}, {"unit": None}, {"reason": ""}):
        assert not transfer.is_valid({**crossing, **fields})

    directory = api_validator(inventory, "StockDirectoryPage")
    page = load(ROOT / "examples/inventory/stock-directory-v1.json")
    directory.validate(page)
    directory.validate({"rows": [], "next_after": None})
    directory.validate({**page, "next_after": "a1" * 8})
    for invalid in ({"next_after": "not-an-owner-cursor"}, {"rows": [{**page["rows"][0], "available": "-1"}]},
                    {"rows": [{**page["rows"][0], "physical": 70}]},
                    {"rows": [{key: value for key, value in page["rows"][0].items() if key != "sku"}]}):
        assert not directory.is_valid({**page, **invalid})
    assert "/v1/inventory/stock" in inventory["paths"]
    assert set(inventory["paths"]["/v1/inventory/stock"]["get"]["responses"]) == {"200", "400", "401", "403", "503"}
    reversal = api_validator(inventory, "ReverseWarehouseStockTransfer")
    correction = {"movement_id": str(uuid4()), "expected_revision": 2, "reason": "Wrong bin"}
    reversal.validate(correction)
    assert not reversal.is_valid({**correction, "quantity": "1"})

    journal = api_validator(inventory, "WarehouseStockMovementPage")
    row = {
        "kind": "location-transfer-reversal", "recorded_at": "2026-12-01T10:00:00Z",
        "actor": str(uuid4()), "item": {"sku": move["sku"], "revision": move["revision"]},
        "unit": "EA", "quantity": move["quantity"], "warehouse_delta": "0",
        "source": {"location_id": destination}, "destination": {"location_id": move["source_location_id"]},
        "references": {"movement_id": correction["movement_id"], "reverses": move["movement_id"],
                       "business_reference": move["business_reference"], "reason": correction["reason"]},
    }
    journal.validate({"rows": [row], "next_after": None})
    crossing_row = {**row, "kind": "location-transfer", "warehouse_delta": "-6",
                    "source": {"location_id": move["source_location_id"], "warehouse_id": answer["warehouse_id"]},
                    "destination": {"location_id": destination, "warehouse_id": crossing["destination_warehouse_id"]},
                    "references": {"movement_id": move["movement_id"], "business_reference": "MOVE-14"}}
    journal.validate({"rows": [crossing_row, {**crossing_row, "kind": "location-transfer-receipt",
                                              "warehouse_delta": "6"}], "next_after": None})
    detail_schema = api_validator(inventory, "InterWarehouseStockTransfer")
    detail = {
        "movement_id": move["movement_id"], **row["item"], "unit": "EA", "quantity": move["quantity"],
        "recorded_at": row["recorded_at"], "actor": row["actor"], "reason": "Replenish assembly stock",
        "business_reference": move["business_reference"],
        "source": {**crossing_row["source"], "warehouse_revision": 1},
        "destination": {**crossing_row["destination"], "warehouse_revision": 3},
    }
    detail_schema.validate({**detail, "reason": None, "reconciliation": None})
    source_change = {
        "before": {"stock_revision": 0, "physical": "20", "reserved": "5", "available": "15"},
        "after": {"stock_revision": 1, "physical": "14", "reserved": "5", "available": "9"},
    }
    destination_change = {
        "before": None, "after": {"stock_revision": 1, "physical": "6", "reserved": "0", "available": "6"},
    }
    evidence = {"source": source_change, "destination": destination_change}
    detail_schema.validate({**detail, "reconciliation": evidence})
    assert not detail_schema.is_valid({**detail, "reconciliation": {"destination": destination_change}})
    assert not detail_schema.is_valid({**detail, "reconciliation": {
        **evidence, "source": {**source_change, "before": None},
    }})
    assert not journal.is_valid({"rows": [{**crossing_row, "source": {"location_id": destination, "x": 1}}],
                                 "next_after": None})
    journal.validate({"rows": [], "next_after": None})
    for invalid in ({"quantity": -6}, {"warehouse_delta": "6"}, {"source": None},
                    {"references": {"movement_id": correction["movement_id"]}}):
        assert not journal.is_valid({"rows": [{**row, **invalid}], "next_after": None})
    assert not journal.is_valid({"rows": [row], "next_after": "not-an-owner-cursor"})


def check_warehouse_stock_count_api(inventory):
    base = "/v1/inventory/warehouses/{warehouse_id}/stock-counts"
    assert set(inventory["paths"][base]["post"]["responses"]) == {
        "200", "201", "400", "401", "403", "404", "409", "413", "415", "503",
    }
    assert set(inventory["paths"][base + "/{count_id}/reconciliation"]) == {"parameters", "get", "put"}
    snapshot = {"warehouse_revision": 1, "stock_revision": 0}
    stock = api_validator(inventory, "WarehouseStock")
    answer = load(ROOT / "examples/inventory/warehouse-stock-v1.json")
    stock.validate({**answer, "count_snapshot": snapshot})
    assert not stock.is_valid({**answer, "count_snapshot": {"warehouse_revision": 1}})
    position = {"location_id": str(uuid4()), "sku": "COUNT-1", "revision": None}
    command = {"count_id": str(uuid4()), **position, "unit": "EA", "snapshot": snapshot,
               "observed_physical": "0", "reason": "Physical shelf check"}
    record = api_validator(inventory, "RecordWarehouseStockCount")
    record.validate(command)
    for fields in ({"unit": "KG"}, {"observed_physical": 0}, {"observed_physical": "-1"},
                   {"observed_physical": "0.5"}, {"observed_physical": "00"},
                   {"snapshot": {**snapshot, "stock_revision": -1}}, {"tenant_id": str(uuid4())}):
        assert not record.is_valid({**command, **fields})
    result = api_validator(inventory, "WarehouseStockCount")
    count = {**command, "warehouse_id": str(uuid4()), "actor": str(uuid4()),
             "recorded_at": "2026-12-01T10:00:00Z", "expected_physical": "20",
             "expected_reserved": "0", "variance": "-20", "status": "discrepancy", "movement_id": None}
    result.validate(count)
    assert not result.is_valid({**count, "status": "reconciled"})
    assert not result.is_valid({**count, "movement_id": str(uuid4())})
    movement_schema = api_validator(inventory, "WarehouseStockCountMovement")
    movement = {"kind": "stock-count-adjustment", "movement_id": str(uuid4()), "count_id": count["count_id"],
                "warehouse_id": count["warehouse_id"], **position, "unit": "EA", "snapshot": snapshot,
                "actor": str(uuid4()), "recorded_at": "2026-12-01T10:05:00Z", "reason": "Reviewed variance",
                "warehouse_delta": "-20", "before": {"physical": "20", "available": "20", "reserved": "0"},
                "after": {"physical": "0", "available": "0", "reserved": "0"}}
    movement_schema.validate(movement)
    result.validate({**count, "status": "reconciled", "movement_id": movement["movement_id"]})
    assert not movement_schema.is_valid({**movement, "warehouse_delta": "0"})
    legacy = api_validator(inventory, "WarehouseStockMovementPage")
    assert not legacy.is_valid({"rows": [{
        "kind": movement["kind"], "recorded_at": movement["recorded_at"], "actor": movement["actor"],
        "item": {"sku": position["sku"], "revision": None}, "unit": "EA",
        "quantity": "-20", "warehouse_delta": "-20", "source": {"location_id": position["location_id"]},
        "destination": None, "references": {},
    }], "next_after": None})


def check_managed_kanban_api(inventory):
    example = load(ROOT / "examples/inventory/managed-kanban-v1.json")
    setup, signal, fulfill, completed = (example[key] for key in ("setup", "signal", "fulfill", "completed"))
    setup_schema = api_validator(inventory, "KanbanSetup")
    setup_schema.validate(setup)
    assert not setup_schema.is_valid(setup | {"active": False})
    for fields in ({"container_quantity": "0"}, {"container_quantity": "10.0"},
                   {"container_quantity": "1000001"}, {"revision": None}, {"unit": "KG"}):
        assert not setup_schema.is_valid(setup | {"terms": setup["terms"] | fields})
    signal_schema = api_validator(inventory, "KanbanSignal")
    signal_schema.validate(signal)
    assert not signal_schema.is_valid(signal | {"actor": str(uuid4())})
    fulfill_schema = api_validator(inventory, "KanbanFulfill")
    fulfill_schema.validate(fulfill)
    assert not fulfill_schema.is_valid(fulfill | {"container_quantity": "1000"})
    assert not fulfill_schema.is_valid(fulfill | {"source_snapshot": {"warehouse_revision": 1, "stock_revision": -1}})
    result_schema = api_validator(inventory, "KanbanRequest")
    result_schema.validate(completed)
    result_schema.validate(completed | {"status": "outstanding", "completion": None})
    assert not result_schema.is_valid(completed | {"completion": None})
    assert not result_schema.is_valid(completed | {"status": "outstanding"})
    assert completed["terms"] == setup["terms"]
    assert completed["request_id"] == signal["request_id"] and completed["point_id"] == signal["point_id"]


def check_current_leaf_allocation_api(inventory):
    path = ("/v1/inventory/reservations/{order_id}/{line_id}/material-plan"
            "/{plan_id}/current-leaf-allocation")
    assert set(inventory["paths"][path]) == {"get"}
    operation = inventory["paths"][path]["get"]
    assert not {"requestBody", "security"} & operation.keys()
    assert set(operation["responses"]) == {"200", "400", "401", "403", "404", "409", "503"}

    schema = api_validator(inventory, "CurrentLeafAllocation")
    observation = load(ROOT / "examples/inventory/novamotion-current-leaf-allocation-v1.json")
    schema.validate(observation)
    for reason in ("missing_structure", "not_waiting", "execution_started"):
        schema.validate({**observation, "allocation": {"state": "unavailable", "reason": reason}})
    leaves = observation["allocation"]["leaves"]
    for invalid in (
        {"state": "ready", "leaves": leaves},
        {"state": "observed"},
        {"state": "unavailable", "reason": "execution_started", "leaves": leaves},
        {"state": "observed", "leaves": [{**leaves[0], "held_pieces": 14}]},
    ):
        assert not schema.is_valid({**observation, "allocation": invalid})


def check_production_release_api(manufacturing):
    path = ("/v1/manufacturing/orders/{order_id}/lines/{line_id}/production-runs"
            "/{sku}/{revision}/release")
    resource = manufacturing["paths"][path]
    assert set(resource) == {"parameters", "get", "post"}
    assert manufacturing["security"] == [{"AccessToken": []}]
    assert len(resource["parameters"]) == 6 and all(p["required"] for p in resource["parameters"])
    for verb in ("get", "post"):
        operation = resource[verb]
        assert operation["x-contract-status"] == "proposed"
        assert "security" not in operation
        assert {"200", "400", "401", "403", "404", "503"} <= operation["responses"].keys()
        assert operation["responses"]["200"]["$ref"] == "#/components/responses/RunRelease"
    assert "requestBody" not in resource["get"]
    assert resource["post"]["responses"]["201"]["$ref"] == "#/components/responses/RunRelease"
    assert "413" in resource["post"]["responses"]
    response = manufacturing["components"]["responses"]["RunRelease"]
    assert response["headers"]["Cache-Control"]["schema"]["const"] == "no-store"

    example = load(ROOT / "examples/manufacturing/novamotion-frame-release-v1.json")
    blocked = load(ROOT / "examples/inventory/novamotion-frame-readiness-v1.json")
    command = example["command"]
    instructions = example["release"]
    request_schema = api_validator(manufacturing, "ReleaseProductionRun")
    response_schema = api_validator(manufacturing, "ReleasedProductionRun")
    request_schema.validate(command)
    response_schema.validate(instructions)
    assert command["expected_plan_id"] == instructions["plan_id"]
    assert all(instructions[key] == blocked[key] for key in (
        "order_id", "line_id", "plan_id", "sku", "revision", "output_pieces", "unit",
    ))
    assert instructions["inputs"] == [
        {"sku": row["sku"], "revision": row["revision"], "pieces": row["required_pieces"]}
        for row in blocked["inputs"]
    ]
    for extra in ("actor_id", "tenant_id", "warehouse_id", "held_pieces", "output_pieces",
                  "inputs", "run_id", "released_at", "operator_override"):
        assert not request_schema.is_valid({**command, extra: instructions["run_id"]})
    for invalid in ("", command["command_id"].upper(), command["command_id"] + "\n",
                    "00000000-0000-0000-0000-000000000000"):
        assert not request_schema.is_valid({**command, "command_id": invalid})
    for change in ({"state": "completed"}, {"stock_posted": True}, {"actor_id": instructions["run_id"]},
                   {"output_pieces": "0"}, {"inputs": []}):
        assert not response_schema.is_valid({**instructions, **change})
    conflict = api_validator(manufacturing, "ReleaseRunConflict")
    conflict.validate({"code": "inputs_blocked"})
    assert not conflict.is_valid({"code": "inputs_blocked", "release": instructions})


def check_production_completion_contracts(manufacturing):
    path = ("/v1/manufacturing/orders/{order_id}/lines/{line_id}/production-runs"
            "/{sku}/{revision}/completion")
    resource = manufacturing["paths"][path]
    assert set(resource) == {"parameters", "get", "post"}
    assert resource["parameters"] == manufacturing["paths"][path.replace("/completion", "/release")]["parameters"]
    for verb in ("get", "post"):
        operation = resource[verb]
        assert operation["x-contract-status"] == "proposed" and "security" not in operation
        assert {"200", "400", "401", "403", "404", "503"} <= operation["responses"].keys()
        assert operation["responses"]["200"]["$ref"] == "#/components/responses/RunCompletion"
    assert "requestBody" not in resource["get"]
    assert resource["post"]["responses"]["202"]["$ref"] == "#/components/responses/RunCompletion"
    assert "413" in resource["post"]["responses"]
    headers = manufacturing["components"]["responses"]["RunCompletion"]["headers"]
    assert headers["Cache-Control"]["schema"]["const"] == "no-store"

    release = load(ROOT / "examples/manufacturing/novamotion-frame-release-v1.json")["release"]
    sample = load(ROOT / "examples/nats/manufacturing-production-run-completion-recorded-v1.json")
    event, headers = sample["envelope"], sample["headers"]
    payload = event["payload"]
    wire = validator("nats-manufacturing-production-run-completion-recorded-v1.json")
    wire.validate(event)
    assert sample["subject"] == event["messageType"] == (
        f"v1.business.{event['tenantId']}.manufacturing.event.production-run.completion-recorded.v1"
    )
    for field, header in (("protocolVersion", "Protocol-Version"), ("schemaVersion", "Schema-Version"),
                          ("serviceVersion", "Service-Version"), ("messageId", "Message-Id"),
                          ("correlationId", "Correlation-Id"), ("sourceService", "Source"),
                          ("tenantId", "Tenant-Id"), ("organizationId", "Organization-Id")):
        assert headers[f"Nabs-{header}"] == event[field]
    assert headers["Content-Type"] == "application/json"
    assert headers["Nats-Msg-Id"] == event["messageId"] == event["correlationId"]
    assert len({event["messageId"], payload["completionId"], payload["runId"]}) == 3
    assert "Nabs-Causation-Id" not in headers
    assert len(json.dumps(event).encode()) <= 7 * 1024
    for wire_field, release_field in (("runId", "run_id"), ("orderId", "order_id"), ("lineId", "line_id"),
                                      ("planId", "plan_id"), ("outputPieces", "output_pieces"),
                                      *((key, key) for key in ("sku", "revision", "unit", "inputs"))):
        assert payload[wire_field] == release[release_field]

    request = api_validator(manufacturing, "RecordProductionRunCompletion")
    reply = api_validator(manufacturing, "RecordedProductionRunCompletion")
    command = {
        "command_id": str(uuid4()),
        **{key: release[key] for key in ("run_id", "unit", "output_pieces", "inputs")},
    }
    accepted = {**release, "state": "completion_recorded", "completion_id": payload["completionId"],
                "recorded_at": event["timestamp"]}
    del accepted["released_at"]
    request.validate(command)
    reply.validate(accepted)
    request.validate({**command, "output_pieces": "0"})  # A measured variance, not malformed.
    assert not reply.is_valid({**accepted, "output_pieces": "0"})
    for change in ({"warehouse_id": release["plan_id"]}, {"stock_posted": True}, {"actor_id": str(uuid4())},
                   {"unit": "KG"}, {"inputs": []}, {"output_pieces": "10.0"}, {"output_pieces": 10}):
        assert not request.is_valid({**command, **change})
        assert not reply.is_valid({**accepted, **change})
    assert not reply.is_valid({**accepted, "state": "stock_posted"})
    conflict = api_validator(manufacturing, "RunCompletionConflict")
    conflict.validate({"code": "quantity_variance"})
    assert not conflict.is_valid({"code": "quantity_variance", "result": accepted})
    for change in ({"sourceService": "nabs.inventory"}, {"schemaVersion": "1.1.0"},
                   {"protocolVersion": "1.0.1"}, {"causationId": str(uuid4())}):
        assert not wire.is_valid({**event, **change})
    for key in ("tenantId", "organizationId", "actor"):
        assert not wire.is_valid({field: value for field, value in event.items() if field != key})
    for change in ({"outputPieces": "0"}, {"unit": "KG"}, {"inputs": []},
                   {"warehouseId": str(uuid4())}, {"stockPosted": True}):
        assert not wire.is_valid({**event, "payload": {**payload, **change}})


def check_production_stock_posted():
    parent = load(ROOT / "examples/nats/manufacturing-production-run-completion-recorded-v1.json")["envelope"]
    sample = load(ROOT / "examples/nats/inventory-production-run-stock-posted-v1.json")
    event, headers = sample["envelope"], sample["headers"]
    payload = event["payload"]
    wire = validator("nats-inventory-production-run-stock-posted-v1.json")
    wire.validate(event)
    assert sample["subject"] == event["messageType"] == (
        f"v1.business.{event['tenantId']}.inventory.event.production-run.stock-posted.v1"
    )
    for field, header in (("protocolVersion", "Protocol-Version"), ("schemaVersion", "Schema-Version"),
                          ("serviceVersion", "Service-Version"), ("messageId", "Message-Id"),
                          ("correlationId", "Correlation-Id"), ("causationId", "Causation-Id"),
                          ("sourceService", "Source"), ("tenantId", "Tenant-Id"),
                          ("organizationId", "Organization-Id")):
        assert headers[f"Nabs-{header}"] == event[field]
    assert headers["Content-Type"] == "application/json"
    assert headers["Nats-Msg-Id"] == event["messageId"]
    assert event["causationId"] == parent["messageId"]
    for name in ("correlationId", "tenantId", "organizationId", "actor"):
        assert event[name] == parent[name]
    assert len({event["messageId"], payload["postingId"], payload["runId"], payload["completionId"],
                parent["messageId"]}) == 5
    for name in ("runId", "completionId", "planId", "orderId", "lineId", "sku", "revision", "unit", "outputPieces"):
        assert payload[name] == parent["payload"][name]
    netted = load(ROOT / "examples/nats/inventory-material-plan-netted-v1.json")["payload"]
    assert payload["allocation"] == {"kind": "parent-run", **netted["bom"]}
    assert payload["allocation"]["sku"] != payload["sku"]
    assert len(json.dumps(event).encode()) <= 7 * 1024

    # The root has a different destination shape, never a free-stock branch.
    wire.validate({**event, "payload": {
        **payload, **netted["bom"], "allocation": {"kind": "sales-line"},
    }})
    for allocation in ({"kind": "free-stock"}, {"kind": "parent-run"},
                       {"kind": "sales-line", "sku": payload["sku"]},
                       {"kind": "parent-run", **netted["bom"], "warehouseId": str(uuid4())}):
        assert not wire.is_valid({**event, "payload": {**payload, "allocation": allocation}})
    for change in ({"outputPieces": "0"}, {"outputPieces": 10}, {"unit": "KG"},
                   {"warehouseId": str(uuid4())}, {"freeStock": "10"}, {"shipped": True}):
        assert not wire.is_valid({**event, "payload": {**payload, **change}})
    for change in ({"sourceService": "nabs.manufacturing"}, {"protocolVersion": "1.0.1"},
                   {"schemaVersion": "1.1.0"}, {"causationId": None}):
        assert not wire.is_valid({**event, **change})
    for key in ("tenantId", "organizationId", "actor", "causationId"):
        assert not wire.is_valid({name: value for name, value in event.items() if name != key})


def check_sales_values(sales):
    path = ROOT / "openapi/sales-v1.yaml"
    example = load(ROOT / "examples/sales/order-exact-values-v1.json")
    draft = api_validator(sales, "CreateDraft", path=path)
    order = api_validator(sales, "Order", path=path)
    draft.validate(example["create_draft"])
    order.validate(example["order"])
    for quantity in ("3", 3, {"value": "0", "unit": "EA"}, {"value": "1001", "unit": "EA"},
                     {"value": "1.5", "unit": "EA"}, {"value": "3", "unit": "KG"},
                     {"value": "03", "unit": "EA"}):
        assert not draft.is_valid({**example["create_draft"], "quantity": quantity})
    legacy = {key: value for key, value in example["create_draft"].items() if key != "quantity"}
    assert not draft.is_valid({**legacy, "pieces": "3"})
    line = example["order"]["line"]
    for field, value in (("unit_price", "2490.50"), ("net", "7471.50"),
                         ("net", {"amount": "7471.5", "currency": "EUR"}),
                         ("net", {"amount": "7471.50", "currency": "USD"}),
                         ("unit_price", {**line["unit_price"], "per": {"value": "0.5", "unit": "EA"}}),
                         ("unit_price", {**line["unit_price"], "per": {"value": "010", "unit": "EA"}}),
                         ("unit_price", {**line["unit_price"], "per": {"value": "100", "unit": "KG"}})):
        assert not order.is_valid({**example["order"], "line": {**line, field: value}})
    per_hundred = {**line, "unit_price": {**line["unit_price"], "per": {"value": "100", "unit": "EA"}}}
    order.validate({**example["order"], "line": per_hundred, "lines": [per_hundred]})
    assert not order.is_valid({**example["order"], "total": "7471.50"})
    check_sales_order_changes(sales)
    check_sales_quotations(sales)
    invoice = load(ROOT / "examples/sales/invoice-v1.json")
    api_validator(sales, "IssueInvoice", path=path).validate(invoice["issue"])
    api_validator(sales, "Invoice", path=path).validate(invoice["invoice"])
    api_validator(sales, "RecordPayment", path=path).validate(invoice["payment"])
    for event in ("sales-invoice-issued-v1.json", "sales-payment-recorded-v1.json"):
        validator("nats-" + event).validate(load(ROOT / "examples/nats" / event))


def check_sales_order_changes(sales):
    """A multi-line order, its change and cancellation, and the order events they publish."""
    path = ROOT / "openapi/sales-v1.yaml"
    example = load(ROOT / "examples/sales/order-change-v1.json")
    order = api_validator(sales, "Order", path=path)
    change = api_validator(sales, "ChangeOrder", path=path)
    cancel = api_validator(sales, "CancelOrder", path=path)
    for state in ("confirmed", "changed", "cancelled"):
        order.validate(example[state])
        assert "line" not in example[state]
    change.validate(example["change"])
    cancel.validate(example["cancel"])
    confirmed, changed, cancelled = example["confirmed"], example["changed"], example["cancelled"]
    assert (confirmed["revision"], changed["revision"], cancelled["revision"]) == (2, 3, 4)
    assert example["change"]["expected_revision"] == confirmed["revision"]
    assert example["cancel"]["expected_revision"] == changed["revision"]
    assert changed["delivery_date"] == example["change"]["delivery_date"]
    assert cancelled["cancellation"]["reason"] == example["cancel"]["reason"]
    assert not order.is_valid({**cancelled, "status": "confirmed"})
    assert not order.is_valid({**confirmed, "status": "draft"})
    assert not order.is_valid({**confirmed, "lines": []})
    assert not order.is_valid({**confirmed, "lines": confirmed["lines"] * 26})
    assert not order.is_valid({**confirmed, "delivery_date": "15.01.2027"})
    for invalid in ({"delivery_date": "2027-02-30"}, {}, {"lines": []},
                    {"lines": [{"id": confirmed["lines"][0]["id"]}]},
                    {"lines": [{"id": confirmed["lines"][0]["id"], "sku": "NM-1000",
                                "quantity": {"value": "1", "unit": "EA"}}]},
                    {"status": "confirmed"}):
        assert not change.is_valid({**{key: example["change"][key] for key in ("command_id", "expected_revision")},
                                    **invalid}), invalid
    for reason in ("", " padded", "line\nbreak", "x" * 501):
        assert not cancel.is_valid({**example["cancel"], "reason": reason}), reason

    def wire_lines(snapshot):
        return [{"lineId": line["id"], "sku": line["sku"], "productRevision": line["product_revision"],
                 "quantity": line["quantity"]} for line in snapshot["lines"]]

    events = {}
    for name, schema, snapshot in (("confirmed-v2", "nats-sales-order-confirmed-v2.json", confirmed),
                                   ("changed-v1", "nats-sales-order-changed-v1.json", changed),
                                   ("cancelled-v1", "nats-sales-order-cancelled-v1.json", cancelled)):
        event = load(ROOT / f"examples/nats/sales-order-{name}.json")
        wire = validator(schema)
        wire.validate(event)
        payload = event["payload"]
        assert payload["orderId"] == snapshot["id"] and payload["revision"] == snapshot["revision"]
        # A cancellation carries the lines the order had before.
        assert payload["lines"] == wire_lines(changed if name == "cancelled-v1" else snapshot)
        # An order of service lines only has no goods lines for Inventory.
        assert wire.is_valid({**event, "payload": {**payload, "lines": []}}), name
        for bad in ({"lines": payload["lines"] * 26}, {"revision": 1},
                    {"lines": [{**payload["lines"][0], "quantity": {"value": "0", "unit": "EA"}}]},
                    {"lines": [{**payload["lines"][0], "quantity": {"value": "1", "unit": "KG"}}]},
                    {"lines": [{**payload["lines"][0], "quantity": {"value": "2.5", "unit": "H"}}]},
                    {"lines": [{**payload["lines"][0], "pieces": "1"}]}):
            assert not wire.is_valid({**event, "payload": {**payload, **bad}}), (name, bad)
        # A Master Data article sold without a Manufacturing product revision has none.
        article = {key: value for key, value in payload["lines"][0].items() if key != "productRevision"}
        assert wire.is_valid({**event, "payload": {**payload, "lines": [article]}}), name
        events[name] = event
    assert events["confirmed-v2"]["messageId"] == confirmed["confirmation_event_id"]
    assert events["confirmed-v2"]["payload"]["deliveryDate"] == confirmed["delivery_date"]
    assert events["cancelled-v1"]["payload"]["reason"] == example["cancel"]["reason"]
    versioned = load(ROOT / "examples/nats/sales-order-confirmed-v2.1.json")
    for event_name, minor in (("confirmed-v2", "2.1.0"), ("changed-v1", "1.1.0")):
        original = events[event_name]
        wire = validator(f"nats-sales-order-{event_name}.json")
        payload = {**versioned["payload"], "revision": original["payload"]["revision"]}
        wire.validate({**original, "schemaVersion": minor, "payload": payload})
        assert not wire.is_valid({**original, "payload": payload})
        invalid = {**payload["lines"][0], "productRevision": "B"}
        assert not wire.is_valid({**original, "schemaVersion": minor, "payload": {**payload, "lines": [invalid]}})
    assert not validator("nats-sales-order-confirmed-v1.json").is_valid(events["confirmed-v2"])
    assert not validator("nats-sales-order-confirmed-v2.json").is_valid(
        load(ROOT / "examples/nats/sales-order-confirmed-v1.json"))


def check_sales_quotations(sales):
    path = ROOT / "openapi/sales-v1.yaml"
    example = load(ROOT / "examples/sales/quotation-multi-line-v1.json")
    create = api_validator(sales, "CreateQuotation", path=path)
    quotation = api_validator(sales, "Quotation", path=path)
    create.validate(example["create_quotation"])
    quotation.validate(example["quotation"])
    offer = example["create_quotation"]["offer"]
    line = offer["lines"][0]
    for lines in ([], [line] * 51):
        assert not create.is_valid({**example["create_quotation"], "offer": {**offer, "lines": lines}})
    assert create.is_valid({**example["create_quotation"], "offer": {**offer, "lines": [line] * 50}})
    article = {key: line[key] for key in ("sku", "quantity")}
    assert create.is_valid({**example["create_quotation"], "offer": {**offer, "lines": [article]}})
    # A Master Data service is sold in hours, to the hundredth.
    for hours, valid in (("2.5", True), ("16", True), ("0.25", True), ("0", False), ("2.555", False),
                         ("1000.5", False)):
        service = {**article, "quantity": {"value": hours, "unit": "H"}}
        assert create.is_valid({**example["create_quotation"], "offer": {**offer, "lines": [service]}}) == valid, hours
    single = {key: line[key] for key in ("sku", "product_revision", "quantity")}
    assert not create.is_valid({**example["create_quotation"],
                                "offer": {"customer_id": offer["customer_id"], **single}})
    for percent in ("0", "2.5", "12.05", "99.99", "100"):
        assert create.is_valid({**example["create_quotation"], "offer": {**offer, "discount_percent": percent}})
    for percent in (2.5, "2.50", "100.5", "101", "-1", "0.125", "05"):
        assert not create.is_valid({**example["create_quotation"], "offer": {**offer, "discount_percent": percent}})
        lines = [{**line, "discount_percent": percent}]
        assert not create.is_valid({**example["create_quotation"], "offer": {**offer, "lines": lines}})
    price = {"amount": "1", "currency": "EUR", "per": {"value": "1", "unit": "EA"}}
    create.validate({**example["create_quotation"], "offer": {**offer, "lines": [
        {**line, "unit_price": {**price, "per": {"value": "100", "unit": "EA"}}}]}})
    for invalid in ({**price, "amount": "-1"}, {**price, "currency": "USD"},
                    {**price, "per": {"value": "1.5", "unit": "EA"}},
                    {**price, "per": {"value": "0", "unit": "EA"}}, "1.00"):
        lines = [{**line, "unit_price": invalid}]
        assert not create.is_valid({**example["create_quotation"], "offer": {**offer, "lines": lines}})
    viewed = example["quotation"]
    for field in ("subtotal", "total", "lines", "currency"):
        broken = {key: value for key, value in viewed["offer"].items() if key != field}
        assert not quotation.is_valid({**viewed, "offer": broken}), field
    assert not quotation.is_valid({**viewed, "offer": {**viewed["offer"], "currency": "USD"}})
    assert sales["paths"]["/v1/sales/quotations/{id}/pdf"]["get"]["responses"]["200"]["content"] == {
        "application/pdf": {"schema": {"type": "string", "contentMediaType": "application/pdf"}}}


def check_dispatch_contracts(sales):
    # The fixtures check the handoff shape and identity links, not live grants or stock effects.
    resource = sales["paths"]["/v1/sales/orders/{order_id}/lines/{line_id}/dispatch"]
    assert set(resource) == {"parameters", "get", "post"}
    assert sales["security"] == [{"AccessToken": []}]
    parameters = [
        sales["components"]["parameters"][param["$ref"].split("/")[-1]] if "$ref" in param else param
        for param in resource["parameters"]
    ]
    assert len(parameters) == 4 and all(param["required"] for param in parameters)
    assert {(param["in"], param["name"]) for param in parameters} == {
        ("header", "X-Nabs-Tenant"), ("header", "X-Nabs-Organization"),
        ("path", "order_id"), ("path", "line_id"),
    }
    get, post = resource["get"], resource["post"]
    for operation in (get, post):
        assert operation["x-contract-status"] == "proposed" and "security" not in operation
        assert {"200", "400", "401", "403", "404", "503"} <= operation["responses"].keys()
        assert operation["responses"]["200"]["$ref"] == "#/components/responses/DispatchStatus"
    assert "requestBody" not in get
    assert post["requestBody"]["required"]
    assert post["requestBody"]["content"]["application/json"]["schema"]["$ref"] == (
        "#/components/schemas/RequestShipCompleteDispatch")
    assert post["responses"]["202"]["$ref"] == "#/components/responses/DispatchRequested"
    assert post["responses"]["409"]["content"]["application/json"]["schema"]["$ref"] == (
        "#/components/schemas/DispatchConflict")
    assert {"413", "415"} <= post["responses"].keys()
    for response_name, schema in (("DispatchRequested", "PendingDispatch"), ("DispatchStatus", "Dispatch")):
        response = sales["components"]["responses"][response_name]
        assert response["content"]["application/json"]["schema"]["$ref"] == f"#/components/schemas/{schema}"
        assert response["headers"]["Cache-Control"]["$ref"] == "#/components/headers/DispatchNoStore"
    assert get["responses"]["404"]["headers"]["Cache-Control"]["$ref"] == "#/components/headers/DispatchNoStore"
    assert sales["components"]["headers"]["DispatchNoStore"]["schema"]["const"] == "no-store"

    http = load(ROOT / "examples/sales/novamotion-ship-complete-v1.json")
    request, pending, shipped = (http[key] for key in ("request", "accepted", "shipped"))
    request_schema = api_validator(sales, "RequestShipCompleteDispatch")
    pending_schema = api_validator(sales, "PendingDispatch")
    status_schema = api_validator(sales, "Dispatch")
    request_schema.validate(request)
    pending_schema.validate(pending)
    status_schema.validate(pending)
    status_schema.validate(shipped)
    assert not pending_schema.is_valid(shipped)
    assert not status_schema.is_valid({**pending, "state": "shipped"})
    assert not status_schema.is_valid({**pending, "posting_id": shipped["posting_id"]})
    assert not status_schema.is_valid({**shipped, "posted_at": None})
    assert not status_schema.is_valid({**shipped, "delivered": True})
    for name in ("tenant_id", "organization_id", "actor_id", "terms", "warehouse_id",
                 "available_pieces", "posting_id", "stock_posted"):
        assert not request_schema.is_valid({**request, name: shipped["posting_id"]})
    for quantity in (10, "0", "010", "10.0", "10\n", "1001"):
        assert not request_schema.is_valid({**request, "pieces": quantity})
    invalid_id = "00000000-0000-0000-0000-000000000000"
    for command_id in (invalid_id, request["command_id"].upper(), request["command_id"] + "\n"):
        assert not request_schema.is_valid({**request, "command_id": command_id})

    # A partial amount is well-formed; it conflicts with the saved terms and ten-piece balance.
    request_schema.validate({**request, "pieces": "6"})
    conflict = api_validator(sales, "DispatchConflict")
    conflict.validate({"code": "ship_complete_required"})
    assert not conflict.is_valid({"code": "ship_complete_required", "dispatch": pending})

    confirmation = load(ROOT / "examples/nats/sales-order-confirmed-v1.json")
    command = check_dispatch_message("ship-complete", "command", "nabs.sales", "nabs.inventory")
    posted = check_dispatch_message("stock-posted", "event", "nabs.inventory", "nabs.sales")
    production_posted = load(ROOT / "examples/nats/inventory-production-run-stock-posted-v1.json")["envelope"]
    assert not validator("nats-inventory-dispatch-stock-posted-v1.json").is_valid(production_posted)
    payload = command["payload"]
    assert posted["payload"] == {**payload, "postingId": shipped["posting_id"]}
    assert command["correlationId"] == command["messageId"] == posted["causationId"]
    for field in ("correlationId", "tenantId", "organizationId", "actor"):
        assert command[field] == posted[field]
    assert len({request["command_id"], payload["dispatchId"], command["messageId"],
                posted["messageId"], posted["payload"]["postingId"], confirmation["messageId"]}) == 6
    assert payload["confirmationEventId"] == confirmation["messageId"]
    assert (command["tenantId"], command["organizationId"]) == (confirmation["tenantId"], confirmation["organizationId"])
    for field in ("orderId", "lineId", "sku", "productRevision", "unit", "pieces"):
        assert payload[field] == confirmation["payload"][field]
    for api_field, wire_field in (("order_id", "orderId"), ("line_id", "lineId"), ("dispatch_id", "dispatchId"),
                                  ("sku", "sku"), ("product_revision", "productRevision"),
                                  ("unit", "unit"), ("pieces", "pieces")):
        assert pending[api_field] == shipped[api_field] == payload[wire_field]
    assert request["expected_revision"] == pending["order_revision"] == shipped["order_revision"] == (
        confirmation["payload"]["revision"])
    assert request["pieces"] == pending["pieces"] == "10"
    assert pending["requested_at"] == shipped["requested_at"] == command["timestamp"]
    assert shipped["posted_at"] == posted["timestamp"]


def check_dispatch_message(action, kind, source, other_owner):
    name = f"inventory-dispatch-{action}-v1.json"
    sample = load(ROOT / "examples/nats" / name)
    event, headers = sample["envelope"], sample["headers"]
    wire = validator(f"nats-{name}")
    wire.validate(event)
    assert sample["subject"] == event["messageType"] == (
        f"v1.business.{event['tenantId']}.inventory.{kind}.dispatch.{action}.v1")
    for field, header in (("protocolVersion", "Protocol-Version"), ("schemaVersion", "Schema-Version"),
                          ("serviceVersion", "Service-Version"), ("messageId", "Message-Id"),
                          ("correlationId", "Correlation-Id"), ("sourceService", "Source"),
                          ("tenantId", "Tenant-Id"), ("organizationId", "Organization-Id")):
        assert headers[f"Nabs-{header}"] == event[field]
    assert source == event["sourceService"]
    assert headers["Content-Type"] == "application/json"
    assert headers["Nats-Msg-Id"] == event["messageId"]
    assert len(json.dumps(event).encode()) <= 7 * 1024
    required = ["tenantId", "organizationId", "actor"]
    if kind == "command":
        assert "Nabs-Causation-Id" not in headers
        assert not wire.is_valid({**event, "causationId": event["messageId"]})
        assert not wire.is_valid({**event, "payload": {**event["payload"], "postingId": event["messageId"]}})
    else:
        required.append("causationId")
        assert headers["Nabs-Causation-Id"] == event["causationId"]
        assert not wire.is_valid({**event, "payload": {
            field: value for field, value in event["payload"].items() if field != "postingId"
        }})
    for field in required:
        assert not wire.is_valid({key: value for key, value in event.items() if key != field})
    for change in ({"sourceService": other_owner}, {"protocolVersion": "1.0.1"},
                   {"schemaVersion": "1.1.0"}, {"organizationId": "system"},
                   {"messageType": sample["subject"].replace(event["tenantId"], "system")}):
        assert not wire.is_valid({**event, **change})
    for change in ({"pieces": 10}, {"pieces": "0"}, {"pieces": "10.0"}, {"pieces": "10\n"},
                   {"unit": "KG"}, {"confirmationEventId": None}, {"warehouseId": event["messageId"]},
                   {"onHand": "10"}, {"customer": "Atlas"}, {"shipped": True}):
        assert not wire.is_valid({**event, "payload": {**event["payload"], **change}})
    return event


def check_receipt_intent_api(inventory, first_posted, second_posted):
    # Check protocol shapes only; actor binding, duplicate header rejection, atomicity and
    # recovery across sign-in require runtime evidence before activation.
    receipts_path = ("/v1/inventory/reservations/{order_id}/{line_id}/material-plan"
                     "/purchase-orders/{purchase_order_id}/lines/{purchase_line_id}/receipts")
    receipts, intent = (inventory["paths"][path] for path in (receipts_path, f"{receipts_path}/intent"))
    assert set(intent) == {"get", "post", "parameters"}  # No list, close or operator override.
    assert inventory["security"] == [{"AccessToken": []}]
    assert intent["parameters"] == receipts["parameters"]
    parameters = [inventory["components"]["parameters"][param["$ref"].split("/")[-1]]
                  for param in intent["parameters"]]
    assert len(parameters) == 6
    assert {(p["in"], p["name"]) for p in parameters} == {
        ("header", "X-Nabs-Tenant"), ("header", "X-Nabs-Organization"),
        ("path", "order_id"), ("path", "line_id"), ("path", "purchase_order_id"), ("path", "purchase_line_id"),
    }
    for param in parameters:
        assert param["required"] is True
        assert param["schema"]["$ref"] == "#/components/schemas/CanonicalId"
    canonical = api_validator(inventory, "CanonicalId")
    original_id = first_posted["receipt_id"]
    canonical.validate(original_id)
    for malformed in (None, "", "not-a-uuid", f"{original_id},{original_id}", original_id.upper(),
                      original_id + "\n", "00000000-0000-0000-0000-000000000000"):
        assert not canonical.is_valid(malformed)

    prepare, reopen, confirm = intent["post"], intent["get"], receipts["post"]
    for operation in (prepare, reopen, confirm):
        assert operation["x-contract-status"] == "proposed"
        assert "security" not in operation  # Inherit the verified bearer requirement.
        assert {"400", "401", "403", "404", "503"} <= operation["responses"].keys()
    assert "requestBody" not in reopen and "parameters" not in reopen
    for operation, request in ((prepare, "PreparePurchaseReceiptIntent"), (confirm, "PostPurchaseReceipt")):
        body = operation["requestBody"]
        assert body["required"] is True
        assert body["content"]["application/json"]["schema"]["$ref"] == f"#/components/schemas/{request}"
        assert operation["responses"]["409"]["content"]["application/json"]["schema"]["$ref"] == (
            "#/components/schemas/PurchaseReceiptConflict")
        assert "413" in operation["responses"]
    assert {prepare["responses"]["200"]["$ref"], reopen["responses"]["200"]["$ref"]} == {
        "#/components/responses/CurrentPurchaseReceiptIntent"}
    responses = inventory["components"]["responses"]
    original_result = responses["PostedPurchaseReceipt"]
    current = responses["CurrentPurchaseReceiptIntent"]
    assert current["content"]["application/json"]["schema"]["$ref"] == "#/components/schemas/PurchaseReceiptIntent"
    assert prepare["responses"]["201"]["content"]["application/json"]["schema"]["$ref"] == (
        "#/components/schemas/PreparedPurchaseReceiptIntent")
    for status in ("200", "201"):
        assert confirm["responses"][status]["$ref"] == "#/components/responses/PostedPurchaseReceipt"
    no_store = inventory["components"]["headers"]["ReceiptNoStore"]
    assert no_store["required"] and no_store["schema"]["const"] == "no-store"
    for response in (current, original_result, prepare["responses"]["201"], reopen["responses"]["404"]):
        assert response["headers"]["Cache-Control"]["$ref"] == "#/components/headers/ReceiptNoStore"

    prepare_body = api_validator(inventory, "PreparePurchaseReceiptIntent")
    first = {"pieces": first_posted["pieces"], "acknowledged_receipt_id": None}
    later = {"pieces": second_posted["pieces"], "acknowledged_receipt_id": original_id}
    # The same six pieces may describe two physically distinct lots; only the later
    # request carries the explicit acknowledgement, not a client-assigned new ID.
    prepare_body.validate(first)
    prepare_body.validate(later)
    for invalid in ({"pieces": "6"}, {"acknowledged_receipt_id": None},
                    {**later, "acknowledged_receipt_id": True},
                    {**later, "acknowledged_receipt_id": original_id.upper()},
                    {**later, "acknowledged_receipt_id": "00000000-0000-0000-0000-000000000000"}):
        assert not prepare_body.is_valid(invalid)
    for field in ("receipt_id", "actor_id", "tenant_id", "organization_id", "plan_id", "purchase_line_id",
                  "purchase_order_id", "warehouse_id", "receipt_source", "operator_override"):
        assert not prepare_body.is_valid({**later, field: original_id})
    for pieces in (6, "0", "06", "6.0", "6\n", "1000001"):
        assert not prepare_body.is_valid({**later, "pieces": pieces})

    intent_view = api_validator(inventory, "PurchaseReceiptIntent")
    prepared_view = api_validator(inventory, "PreparedPurchaseReceiptIntent")
    confirm_body = api_validator(inventory, "PostPurchaseReceipt")
    assert original_id != second_posted["receipt_id"] and first["pieces"] == later["pieces"]
    for posted in (first_posted, second_posted):
        confirmation = {"receipt_id": posted["receipt_id"], "pieces": posted["pieces"]}
        prepared = {"state": "prepared", **confirmation}
        confirmed = {"state": "confirmed", "receipt": posted}
        confirm_body.validate(confirmation)
        assert not confirm_body.is_valid({**confirmation, "acknowledged_receipt_id": original_id})
        prepared_view.validate(prepared)
        intent_view.validate(prepared)
        intent_view.validate(confirmed)
        assert not prepared_view.is_valid(confirmed)
        for invalid in (posted, posted["allocation_after"], {**prepared, "state": "closed"},
                        {**prepared, "receipt": posted}, {"state": "confirmed", "receipt": None},
                        {"state": "confirmed", "receipt": posted["allocation_after"]}):
            assert not intent_view.is_valid(invalid)
    conflict = api_validator(inventory, "PurchaseReceiptConflict")
    for code in ("receipt_intent_not_current", "receipt_intent_changed", "over_receipt", "plan_ineligible"):
        conflict.validate({"code": code})
        assert not conflict.is_valid({"code": code, "receipt": first_posted})


def check_receipt_contracts(procurement, inventory):
    # Static wire/schema cases only: no authorization, persistence or delivery is exercised.
    sample = load(ROOT / "examples/nats/inventory-purchase-receipt-posted-v1.json")
    event, headers = sample["envelope"], sample["headers"]
    payload = event["payload"]
    wire = validator("nats-inventory-purchase-receipt-posted-v1.json")
    wire.validate(event)
    assert sample["subject"] == event["messageType"] == (
        f"v1.business.{event['tenantId']}.inventory.event.purchase-receipt.posted.v1"
    )
    for field, header in (("protocolVersion", "Protocol-Version"), ("schemaVersion", "Schema-Version"),
                          ("serviceVersion", "Service-Version"), ("messageId", "Message-Id"),
                          ("correlationId", "Correlation-Id"), ("sourceService", "Source"),
                          ("tenantId", "Tenant-Id"), ("organizationId", "Organization-Id")):
        assert headers[f"Nabs-{header}"] == event[field]
    assert headers["Content-Type"] == "application/json"
    assert headers["Nats-Msg-Id"] == event["messageId"] == event["correlationId"] != payload["receiptId"]
    assert "Nabs-Causation-Id" not in headers
    assert len(json.dumps(event).encode()) <= 7 * 1024
    for field in ("tenantId", "organizationId", "actor"):
        assert not wire.is_valid({key: value for key, value in event.items() if key != field})
    for patch in ({"protocolVersion": "1.0.1"}, {"schemaVersion": "1.1.0"},
                  {"sourceService": "nabs.procurement"}, {"causationId": event["messageId"]},
                  {"messageType": sample["subject"].replace(event["tenantId"], "system")}):
        assert not wire.is_valid({**event, **patch})
    for patch in ({"receiptSequence": 0}, {"receiptSequence": "1"}, {"unit": "KG"},
                  {"receiptId": payload["receiptId"] + "\n"},
                  {"price": "30.10"}, {"supplier": "example"}, {"warehouseId": str(uuid4())}):
        assert not wire.is_valid({**event, "payload": {**payload, **patch}})
    netted_example = load(ROOT / "examples/nats/inventory-material-plan-netted-v1.json")
    assert (event["tenantId"], event["organizationId"], payload["planId"]) == (
        netted_example["tenantId"], netted_example["organizationId"], netted_example["payload"]["planId"],
    )

    post = api_validator(inventory, "PostPurchaseReceipt")
    command = {"receipt_id": payload["receiptId"], "pieces": payload["pieces"]}
    post.validate(command)
    for pieces in (6, "0", "06", "6.0", "-1", "6\n", "1000001"):
        assert not post.is_valid({**command, "pieces": pieces})
        assert not wire.is_valid({**event, "payload": {**payload, "pieces": pieces}})
    for patch in ({"warehouse_id": str(uuid4())}, {"receipt_source": {}}, {"plan_id": payload["planId"]},
                  {"unit": "EA"}, {"actor_id": str(uuid4())}, {"receipt_id": payload["receiptId"].upper()},
                  {"receipt_id": "00000000-0000-0000-0000-000000000000"}):
        assert not post.is_valid({**command, **patch})

    purchase_ids = {"purchase_order_id": payload["purchaseOrderId"], "purchase_line_id": payload["purchaseLineId"]}
    item = {"sku": payload["sku"], "revision": payload["revision"], "unit": payload["unit"]}
    assert {**item, "pieces": "12"} in netted_example["payload"]["buyRows"]
    line = {**purchase_ids, **item, "ordered_pieces": "12"}
    source = {"plan_id": payload["planId"], "lines": [line]}
    source_view = api_validator(procurement, "PurchaseReceiptSource")
    source_view.validate(source)
    other_line = {**line, "purchase_line_id": str(uuid4())}
    source_view.validate({**source, "lines": [line, other_line]})
    for lines in ([], [line] * 2, [{**line, "purchase_line_id": str(uuid4())} for _ in range(33)]):
        assert not source_view.is_valid({**source, "lines": lines})
    for field in ("supplier", "unit_price", "approver", "terms_revision", "warehouse_id", "open_pieces"):
        assert not source_view.is_valid({**source, "lines": [{**line, field: "not allowed"}]})

    first_allocation = {
        "plan_id": payload["planId"], **purchase_ids, **item, "through_receipt_sequence": 1,
        "receipt_allocated_pieces": "6", "line_open_pieces": "6", "plan_held_pieces": "14",
        "plan_remaining_shortage_pieces": "6",
    }
    final_allocation = {
        **first_allocation, "through_receipt_sequence": 2, "receipt_allocated_pieces": "12",
        "line_open_pieces": "0", "plan_held_pieces": "20", "plan_remaining_shortage_pieces": "0",
    }
    allocation_view = api_validator(inventory, "PurchaseReceiptAllocation")
    posted = api_validator(inventory, "PostedPurchaseReceipt")
    posted_examples = []
    for allocation, receipt_id in ((first_allocation, command["receipt_id"]), (final_allocation, str(uuid4()))):
        allocation_view.validate(allocation)
        result = {"receipt_id": receipt_id, "pieces": "6", "posted_at": event["timestamp"],
                  "allocation_after": allocation}
        posted.validate(result)
        posted_examples.append(result)
    assert not allocation_view.is_valid({**final_allocation, "reserved": "20", "uncovered": "0"})
    check_receipt_intent_api(inventory, *posted_examples)


def check_order_purchasing(procurement, inventory):
    """What a Sales order is missing, the proposal per preferred supplier and its purchase orders."""
    path = ROOT / "openapi/procurement-v1.yaml"
    example = load(ROOT / "examples/procurement/order-purchasing-v1.json")
    coverage = api_validator(inventory, "SalesOrderStockCoverage", path=ROOT / "openapi/inventory-v1.yaml")
    availability = api_validator(procurement, "SalesOrderAvailability", path=path)
    proposal = api_validator(procurement, "SalesOrderPurchaseProposal", path=path)
    create = api_validator(procurement, "CreateOrderPurchaseDrafts", path=path)
    created = api_validator(procurement, "CreatedOrderPurchaseDrafts", path=path)
    order = api_validator(procurement, "OrderPurchaseOrder", path=path)
    issue = api_validator(procurement, "IssueOrderPurchaseOrder", path=path)
    cancel = api_validator(procurement, "CancelOrderPurchaseOrder", path=path)
    confirm = api_validator(procurement, "ConfirmOrderPurchaseOrder", path=path)
    coverage.validate(example["stock_coverage"])
    confirm.validate(example["confirm"])
    change = {"line_id": example["confirm"]["lines"][0]["line_id"],
              "unit_price": example["issued"]["lines"][0]["unit_price"]}
    def amended(value):
        return {**example["confirm"], "amendments": [{**change, "quantity": {"value": value, "unit": "EA"}}]}
    confirm.validate(amended("1000000"))
    for invalid in ("0", "1.5", "1000001"):
        assert not confirm.is_valid(amended(invalid))
    availability.validate(example["availability"])
    proposal.validate(example["proposal"])
    create.validate(example["create_drafts"])
    created.validate(example["created_drafts"])
    issue.validate(example["issue"])
    cancel.validate(example["cancel"])
    for name in ("issued", "overdue", "confirmed", "partly_received", "received", "cancelled"):
        order.validate(example[name])

    # Availability is Inventory's coverage plus what this order's purchase orders cover.
    lines = {line["line_id"]: line for line in example["stock_coverage"]["lines"]}
    for part in example["availability"]["parts"]:
        [line] = [lines[line_id] for line_id in part["line_ids"]]
        assert (part["needed"], part["reserved"], part["in_stock"], part["available"]) == (
            line["needed"], line["reserved"], line["in_stock"], line["available"])
        count = {key: int(part[key]["value"]) for key in ("needed", "reserved", "drafted", "ordered", "missing")}
        assert count["missing"] == max(0, count["needed"] - count["reserved"] - count["drafted"] - count["ordered"])
    missing = {part["sku"]: part["missing"] for part in example["availability"]["parts"]}
    proposed = [line for po in example["proposal"]["purchase_orders"] for line in po["lines"]]
    listed = proposed + example["proposal"]["unresolved"]
    assert {row["sku"]: row.get("quantity", row.get("missing")) for row in listed} == missing
    for po in example["proposal"]["purchase_orders"]:
        cents = sum(int(line["net"]["amount"].replace(".", "")) for line in po["lines"])
        assert int(po["total"]["amount"].replace(".", "")) == cents
    drafted = example["created_drafts"]["purchase_orders"][0]
    assert drafted["state"] == "draft" and drafted["purchase_order_number"] is None
    assert [{k: v for k, v in line.items() if k not in ("line_id", "received")} for line in drafted["lines"]] == proposed
    assert all(line["received"]["value"] == "0" for line in drafted["lines"])
    assert example["issued"]["revision"] == example["issue"]["expected_revision"] + 1
    assert example["cancelled"]["revision"] == example["cancel"]["expected_revision"] + 1
    assert example["confirmed"]["revision"] == example["confirm"]["expected_revision"] + 1
    assert example["confirmed"]["confirmation"]["delivery_date"] == example["confirm"]["delivery_date"]
    # The receipt state follows the received quantities.
    for name, state in (("issued", "issued"), ("partly_received", "partly_received"), ("received", "received")):
        lines = example[name]["lines"]
        received = [int(line["received"]["value"]) for line in lines]
        ordered = [int(line["quantity"]["value"]) for line in lines]
        assert example[name]["state"] == state
        assert (state == "received") == (received == ordered) and (state == "issued") == (not any(received))
    for bad in ({"supplier_reference": " padded"}, {"supplier_reference": "x" * 65}, {"delivery_date": "08.01.2027"},
                {"lines": [{"line_id": str(uuid4())}]}, {"tenant_id": str(uuid4())}):
        assert not confirm.is_valid({**example["confirm"], **bad}), bad

    # Values keep their exact shapes; unknown fields and client scope are rejected.
    part = example["availability"]["parts"][0]
    for bad in ({"missing": "2"}, {"missing": {"value": "2.5", "unit": "EA"}},
                {"missing": {"value": "2", "unit": "KG"}}, {"tenant_id": str(uuid4())}):
        assert not availability.is_valid({**example["availability"], "parts": [{**part, **bad}]}), bad
    unresolved = example["proposal"]["unresolved"][0]
    for reason in ("dropped", None):
        assert not proposal.is_valid({**example["proposal"], "unresolved": [{**unresolved, "reason": reason}]})
    assert not create.is_valid({**example["create_drafts"], "tenant_id": str(uuid4())})
    assert not create.is_valid({})
    for bad in ({"expected_revision": 0}, {"command_id": "x"}):
        assert not issue.is_valid({**example["issue"], **bad}), bad
    for reason in ("", " padded", "line\nbreak", "x" * 501):
        assert not cancel.is_valid({**example["cancel"], "reason": reason}), reason
    for bad in ({"state": "delivered"}, {"purchase_order_number": "42"}, {"total": "4800.00"},
                {"lines": []}, {"overdue": "no"}):
        assert not order.is_valid({**example["issued"], **bad}), bad
    line = example["issued"]["lines"][0]
    assert not order.is_valid({**example["issued"], "lines": [{**line, "extra": 1}]})
    assert not order.is_valid({**example["issued"], "lines": [{k: v for k, v in line.items() if k != "received"}]})
    assert not order.is_valid({k: v for k, v in example["issued"].items() if k != "confirmation"})
    assert not order.is_valid({**example["issued"], "lines": [{k: v for k, v in line.items() if k != "line_id"}]})
    paths = procurement["paths"]
    assert {"get"} <= set(paths["/v1/procurement/sales-orders/{order_id}/availability"])
    assert {"name": "overdue", "in": "query", "schema": {"type": "boolean", "default": False}} in \
        paths["/v1/procurement/order-purchase-orders"]["get"]["parameters"]
    assert "/v1/inventory/sales-orders/{order_id}/stock-coverage" in inventory["paths"]
    for route in ("/v1/procurement/sales-orders/{order_id}/purchase-orders",
                  "/v1/procurement/order-purchase-orders/{id}/issue",
                  "/v1/procurement/order-purchase-orders/{id}/cancellation",
                  "/v1/procurement/order-purchase-orders/{id}/supplier-confirmation"):
        responses = paths[route]["post"]["responses"]
        assert responses["409"] == {"$ref": "#/components/responses/OrderPurchaseProblem"}, route


def check_stock_purchasing(procurement):
    """Reordering below the minimum stock and purchase orders for stock with text lines (#681)."""
    path = ROOT / "openapi/procurement-v1.yaml"
    example = load(ROOT / "examples/procurement/stock-purchasing-v1.json")
    proposal = api_validator(procurement, "ReorderProposal", path=path)
    create = api_validator(procurement, "CreateOrderPurchaseDrafts", path=path)
    created = api_validator(procurement, "CreatedReorderPurchaseOrders", path=path)
    stated = api_validator(procurement, "CreateStatedPurchaseOrder", path=path)
    order = api_validator(procurement, "OrderPurchaseOrder", path=path)
    proposal.validate(example["reorder_proposal"])
    create.validate(example["create_reorder"])
    created.validate(example["created_reorder"])
    stated.validate(example["stated"])
    order.validate(example["stated_order"])
    # Up to the minimum again: minimum + waiting - available - on order.
    for row in example["reorder_proposal"]["articles"]:
        count = {key: int(row[key]["value"]) for key in ("minimum_stock", "available", "on_order", "waiting", "reorder")}
        assert count["reorder"] == count["minimum_stock"] + count["waiting"] - count["available"] - count["on_order"] > 0
    # A text line has no article; it cannot also name one, and needs its price.
    text = example["stated"]["lines"][1]
    assert not stated.is_valid({**example["stated"], "lines": [{**text, "sku": "NM-1000"}]})
    assert not stated.is_valid({**example["stated"], "lines": [{key: text[key] for key in ("text", "quantity")}]})
    assert not stated.is_valid({**example["stated"], "lines": []})
    lines = example["stated_order"]["lines"]
    assert not order.is_valid({**example["stated_order"], "lines": [{**lines[1], "product_revision": None}]})
    assert example["stated_order"]["sales_order_id"] is None
    # The supplier article number is a snapshot on article lines (#686); never empty.
    assert lines[0]["supplier_article_number"] == "SP-4711" and "supplier_article_number" not in lines[1]
    assert not order.is_valid({**example["stated_order"], "lines": [{**lines[0], "supplier_article_number": ""}]})


def check_delivery_dates(procurement):
    """The proposed delivery date of a question, a quotation or an order (#685)."""
    path = ROOT / "openapi/procurement-v1.yaml"
    example = load(ROOT / "examples/procurement/delivery-date-v1.json")
    question = api_validator(procurement, "DeliveryDateQuestion", path=path)
    proposal = api_validator(procurement, "DeliveryDateProposal", path=path)
    order = api_validator(procurement, "SalesOrderDeliveryDateProposal", path=path)
    question.validate(example["question"])
    proposal.validate(example["proposal"])
    order.validate(example["order_proposal"])
    # The order date is the latest line date, and unknown as soon as one line is.
    for body in (example["proposal"], example["order_proposal"]):
        dates = [line["delivery_date"] for line in body["lines"]]
        assert body["delivery_date"] == (None if None in dates else max(dates))
        for line in body["lines"]:
            assert (line["delivery_date"] is None) == (line["unknown"] is not None)
            if line["delivery_date"]:
                assert sum(int(s["quantity"]["value"]) for s in line["sources"]) == int(line["quantity"]["value"])
    line = example["question"]["lines"][0]
    for bad in ({"lines": []}, {"lines": [{**line, "quantity": {"value": "0", "unit": "EA"}}]},
                {"lines": [{**line, "quantity": {"value": "1.5", "unit": "EA"}}]},
                {"lines": [{**line, "sku": "nm 1000"}]}, {**example["question"], "tenant_id": str(uuid4())}):
        assert not question.is_valid(bad), bad
    dated = example["proposal"]["lines"][1]
    source = dated["sources"][0]
    for bad in ({"date_basis": "guessed"}, {"supplier": None}, {"source": "kanban"}):
        assert not proposal.is_valid({**example["proposal"], "lines": [{**dated, "sources": [{**source, **bad}]}]}), bad
    assert not proposal.is_valid({**example["proposal"], "lines": [{**dated, "unknown": "capacity"}]})
    assert not proposal.is_valid({**example["proposal"], "sales_order_id": example["order_proposal"]["sales_order_id"]})
    paths = procurement["paths"]
    assert {"post"} == set(paths["/v1/procurement/delivery-date-proposal"]) - {"parameters"}
    assert {"get"} == set(paths["/v1/procurement/sales-orders/{order_id}/delivery-date-proposal"]) - {"parameters"}


def check_goods_receipt(inventory):
    """Receipts against issued purchase orders and the events between Procurement and Inventory."""
    path = ROOT / "openapi/inventory-v1.yaml"
    receive = api_validator(inventory, "ReceiveOrderPurchaseOrder", path=path)
    receipt = api_validator(inventory, "PurchaseReceipt", path=path)
    receipts = api_validator(inventory, "PurchaseOrderReceipts", path=path)
    article = api_validator(inventory, "ArticleStock", path=path)
    example = load(ROOT / "examples/inventory/goods-receipt-v1.json")
    receive.validate(example["receive"])
    receipt.validate(example["receipt"])
    receipts.validate(example["receipts"])
    article.validate(example["article_stock"])
    issued = load(ROOT / "examples/nats/procurement-purchase-order-issued-v1.json")
    cancelled = load(ROOT / "examples/nats/procurement-purchase-order-cancelled-v1.json")
    recorded = load(ROOT / "examples/nats/inventory-purchase-receipt-recorded-v1.json")
    issued_wire = validator("nats-procurement-purchase-order-issued-v1.json")
    cancelled_wire = validator("nats-procurement-purchase-order-cancelled-v1.json")
    recorded_wire = validator("nats-inventory-purchase-receipt-recorded-v1.json")
    issued_wire.validate(issued)
    amended = load(ROOT / "examples/nats/procurement-purchase-order-amended-v1.json")
    amended_wire = validator("nats-procurement-purchase-order-amended-v1.json")
    amended_wire.validate(amended)
    versioned = load(ROOT / "examples/nats/procurement-purchase-order-issued-v1.1.json")
    issued_wire.validate(versioned)
    assert not issued_wire.is_valid({**versioned, "schemaVersion": "1.0.0"})
    version = versioned["payload"]["lines"][0]["articleVersion"]
    amended["payload"]["lines"][0]["articleVersion"] = version
    assert not amended_wire.is_valid(amended)
    amended_wire.validate({**amended, "schemaVersion": "1.1.0"})
    expected = example["receipts"]["lines"][0]["article_version"]
    assert expected == example["receipt"]["lines"][0]["article_version"]
    assert expected == {"article_id": version["articleId"], "version_id": version["versionId"], "label": version["label"]}
    assert not amended_wire.is_valid({**amended, "payload": issued["payload"]})
    assert not amended_wire.is_valid(issued)
    cancelled_wire.validate(cancelled)
    recorded_wire.validate(recorded)

    # One purchase order across both owners: what was issued is what is expected and received.
    assert receipt_line_ids(example["receipt"]) == [line["lineId"] for line in issued["payload"]["lines"]]
    assert example["receipts"]["receipts"] == [example["receipt"]]
    assert example["receipt"]["receipt_id"] == example["receive"]["command_id"] == recorded["payload"]["receiptId"]
    for line, sent in zip(example["receipt"]["lines"], recorded["payload"]["lines"]):
        assert (line["quantity"], line["received_total"]) == (sent["quantity"], sent["receivedTotal"])
    allocated = sum(int(row["quantity"]["value"]) for row in example["receipt"]["allocations"])
    assert allocated <= sum(int(line["quantity"]["value"]) for line in example["receipt"]["lines"])
    dates = [row["delivery_date"] or "9999-12-31" for row in example["receipt"]["allocations"]]
    assert dates == sorted(dates), "the order due first is served first"
    [stock] = example["article_stock"]["warehouses"]
    order_dates = [row["delivery_date"] or "9999-12-31" for row in stock["orders"]]
    assert order_dates == sorted(order_dates)
    for row in example["receipts"]["lines"]:
        assert int(row["open"]["value"]) == int(row["ordered"]["value"]) - int(row["received"]["value"])

    # Values keep their exact shapes; unknown fields and client scope are rejected.
    line = example["receive"]["lines"][0]
    for bad in ({"quantity": {"value": "0", "unit": "EA"}}, {"quantity": {"value": "1.5", "unit": "EA"}},
                {"quantity": {"value": "1", "unit": "KG"}}, {"quantity": "1"}, {"extra": 1}):
        assert not receive.is_valid({**example["receive"], "lines": [{**line, **bad}]}), bad
    for bad in ({"lines": []}, {"tenant_id": str(uuid4())}, {"command_id": "x"}):
        assert not receive.is_valid({**example["receive"], **bad}), bad
    assert not receipts.is_valid({**example["receipts"], "state": "partly_received"})
    for bad in ({"revision": 1}, {"lines": []}, {"expectedDate": "06.01.2027"}, {"tenantId": str(uuid4())}):
        assert not issued_wire.is_valid({**issued, "payload": {**issued["payload"], **bad}}), bad
    assert not cancelled_wire.is_valid({**cancelled, "payload": {**cancelled["payload"], "revision": 2}})
    assert not cancelled_wire.is_valid({**cancelled, "sourceService": "nabs.inventory"})
    sent = recorded["payload"]["lines"][0]
    for bad in ({"quantity": {"value": "0", "unit": "EA"}}, {"receivedTotal": {"value": "1", "unit": "KG"}}):
        assert not recorded_wire.is_valid({**recorded, "payload": {**recorded["payload"], "lines": [{**sent, **bad}]}})
    assert not recorded_wire.is_valid({**recorded, "messageType": issued["messageType"]})
    for event in (issued, cancelled, recorded):
        assert len(json.dumps(event).encode()) < 64 * 1024
    paths = inventory["paths"]
    post = paths["/v1/inventory/purchase-orders/{purchase_order_id}/receipts"]["post"]["responses"]
    assert {"200", "201", "404", "409", "422"} <= set(post)
    assert {"get"} <= set(paths["/v1/inventory/article-stock"])


def check_shipment(inventory, sales):
    """Shipments of Sales orders across Inventory (stock booked out) and Sales (shipped and open)."""
    inventory_path, sales_path = ROOT / "openapi/inventory-v1.yaml", ROOT / "openapi/sales-v1.yaml"
    ship = api_validator(inventory, "ShipSalesOrder", path=inventory_path)
    shipment = api_validator(inventory, "Shipment", path=inventory_path)
    shipments = api_validator(inventory, "SalesOrderShipments", path=inventory_path)
    order = api_validator(sales, "Order", path=sales_path)
    example = load(ROOT / "examples/inventory/shipment-v1.json")
    sold = load(ROOT / "examples/sales/order-fulfillment-v1.json")["order"]
    recorded = load(ROOT / "examples/nats/inventory-shipment-recorded-v1.json")
    recorded_wire = validator("nats-inventory-shipment-recorded-v1.json")
    ship.validate(example["ship"])
    shipment.validate(example["shipment"])
    shipments.validate(example["order_shipments"])
    order.validate(sold)
    recorded_wire.validate(recorded)

    # One shipment across both owners: what Inventory booked out is what Sales shows.
    sent = recorded["payload"]
    assert example["shipment"]["shipment_id"] == example["ship"]["command_id"] == sent["shipmentId"]
    assert example["shipment"]["delivery_note_number"] == sent["deliveryNoteNumber"]
    assert example["shipment"]["sales_order_id"] == sent["salesOrderId"] == sold["id"]
    assert example["order_shipments"]["shipments"][-1] == example["shipment"]
    for line, wire in zip(example["shipment"]["lines"], sent["lines"]):
        assert (line["line_id"], line["quantity"], line["shipped_total"]) == (
            wire["lineId"], wire["quantity"], wire["shippedTotal"])
        assert [row["serial_number"] for row in line.get("serials", [])] == [
            row["serialNumber"] for row in wire.get("serials", [])]
    fulfillment = sold["fulfillment"]
    assert [row["delivery_note_number"] for row in fulfillment["shipments"]] == [
        row["delivery_note_number"] for row in example["order_shipments"]["shipments"]]
    count = lambda quantity: int(quantity["value"])
    for line in example["order_shipments"]["lines"]:
        assert count(line["ordered"]) == count(line["shipped"]) + count(line["ready"]) + count(line["outstanding"])
    for line, ordered in zip(fulfillment["lines"], sold["lines"]):
        assert line["ordered"] == ordered["quantity"]
        assert count(line["open"]) == count(line["ordered"]) - count(line["shipped"])
        shipped = [count(row["shipped_total"]) for s in fulfillment["shipments"] for row in s["lines"]
                   if row["line_id"] == line["line_id"]]
        assert count(line["shipped"]) == max(shipped, default=0)
    assert fulfillment["status"] == "partly_shipped"

    # Values keep their exact shapes; unknown fields and client scope are rejected.
    line = example["ship"]["lines"][0]
    for bad in ({"quantity": {"value": "0", "unit": "EA"}}, {"quantity": {"value": "1.5", "unit": "EA"}},
                {"quantity": {"value": "1", "unit": "KG"}}, {"quantity": "1"}, {"extra": 1}):
        assert not ship.is_valid({**example["ship"], "lines": [{**line, **bad}]}), bad
    for bad in ({"lines": []}, {"tenant_id": str(uuid4())}, {"command_id": "x"}):
        assert not ship.is_valid({**example["ship"], **bad}), bad
    assert not shipment.is_valid({**example["shipment"], "delivery_note_number": "SO-00000001"})
    for bad in ({"status": "delivered"}, {"extra": 1},
                {"services": [{"line_id": str(uuid4()), "status": "shipped",
                               "ordered": {"value": "2.5", "unit": "H"}}]}):
        assert not order.is_valid({**sold, "fulfillment": {**fulfillment, **bad}}), bad
    # Service lines are open or done, never shipped; an order of services only ships nothing.
    services = [{"line_id": str(uuid4()), "status": "done", "ordered": {"value": "2.5", "unit": "H"},
                 "done_at": "2026-12-15T16:00:00Z", "done_by": str(uuid4())}]
    assert order.is_valid({**sold, "fulfillment": {**fulfillment, "lines": [], "services": services}})
    wire_line = sent["lines"][0]
    for bad in ({"quantity": {"value": "0", "unit": "EA"}}, {"shippedTotal": {"value": "1", "unit": "KG"}}):
        assert not recorded_wire.is_valid({**recorded, "payload": {**sent, "lines": [{**wire_line, **bad}]}})
    assert not recorded_wire.is_valid({**recorded, "payload": {**sent, "deliveryNoteNumber": "DN-1"}})
    for bad in ([], ["M-1"], [{"serialNumber": ""}], [{"serialNumber": " M-1"}], [{}]):
        assert not recorded_wire.is_valid(
            {**recorded, "payload": {**sent, "lines": [{**wire_line, "serials": bad}]}}), bad
    assert not recorded_wire.is_valid({**recorded, "sourceService": "nabs.sales"})
    assert len(json.dumps(recorded).encode()) < 64 * 1024
    post = inventory["paths"]["/v1/inventory/sales-orders/{order_id}/shipments"]["post"]["responses"]
    assert {"200", "201", "404", "409", "422"} <= set(post)
    note = sales["paths"]["/v1/sales/orders/{id}/shipments/{shipment_id}/delivery-note"]["get"]
    assert "application/pdf" in note["responses"]["200"]["content"]


def receipt_line_ids(receipt):
    return [line["line_id"] for line in receipt["lines"]]


def check_article_reader(api, response_schema, previous):
    for expected in previous["operations"]:
        path, method = expected["path"], expected["method"]
        operation = api["paths"].get(path, {}).get(method, {})
        if operation.get("operationId") != expected["operationId"]:
            raise AssertionError(f"Article v1 reader lost {method.upper()} {path}")
        if method == "post":
            body = operation.get("requestBody", {}).get("content", {}).get("application/json", {})
            if body.get("schema", {}).get("$ref") != "../schemas/register-article-v1.json":
                raise AssertionError(f"Article v1 client lost its JSON request for POST {path}")
        response = operation.get("responses", {}).get(expected["status"], {})
        schema = response.get("content", {}).get("application/json", {}).get("schema", {})
        if schema.get("$ref") != "../schemas/article-v1.json":
            raise AssertionError(f"Article v1 reader lost its JSON response for {method.upper()} {path}")

    guaranteed = set(response_schema.get("required", [])) & response_schema.get("properties", {}).keys()
    missing = previous["response"].keys() - guaranteed
    if missing:
        raise AssertionError(f"Article v1 reader lost guaranteed fields: {', '.join(sorted(missing))}")
    path = ROOT / "schemas/article-v1.json"
    current = registry.with_resource(path.as_uri(), Resource.from_contents(response_schema))
    Draft202012Validator({"$ref": path.as_uri()}, registry=current,
                        format_checker=FormatChecker()).validate(previous["response"])


validate_url(OPENAPI.as_uri())
directory_path = ROOT / "openapi/master-data-identity-directory-v1.yaml"
validate_url(directory_path.as_uri())
directory_api = yaml.safe_load(directory_path.read_text())
for name in ("organizations", "users"):
    path = f"/v1/admin/identity/{name}"
    example = directory_api["paths"][path]["get"]["responses"]["200"]["content"]["application/json"]["example"]
    pointer = path.replace("/", "~1")
    resources = Registry().with_resource(directory_path.as_uri(), DRAFT202012.create_resource(directory_api))
    schema = {"$ref": f"{directory_path.as_uri()}#/paths/{pointer}/get/responses/200/content/application~1json/schema"}
    Draft202012Validator(schema, registry=resources, format_checker=FormatChecker()).validate(example)
validate_url((ROOT / "openapi/manufacturing-v1.yaml").as_uri())
manufacturing_v2_path = ROOT / "openapi/manufacturing-v2.yaml"
validate_url(manufacturing_v2_path.as_uri())
check_measured_planning_contract(yaml.safe_load(manufacturing_v2_path.read_text()))
validate_url((ROOT / "openapi/diagnostics-v1.yaml").as_uri())
validate_url((ROOT / "openapi/registry-observer-v1.yaml").as_uri())
validate_url((ROOT / "openapi/registry-workspace-attention-v1.yaml").as_uri())
validate_url((ROOT / "openapi/registry-workspace-tasks-v1.yaml").as_uri())
validate_url((ROOT / "openapi/registry-workspace-notifications-v1.yaml").as_uri())
preferences_path = ROOT / "openapi/registry-workspace-preferences-v1.yaml"
validate_url(preferences_path.as_uri())
preferences = yaml.safe_load(preferences_path.read_text())
layout_change = api_validator(preferences, "Change")
layout_example = preferences["components"]["schemas"]["Change"]["example"]
layout_change.validate(layout_example)
layout_key = api_validator(preferences, "ListKey")
category_id, attribute_id = str(uuid4()), str(uuid4())
for revision in (1, 999999999, 1000000000, 2147483647):
    layout_key.validate(f"articles.{category_id}.{revision}")
for key in ("unknown", "articles.foo.1", "articles.00000000-0000-0000-0000-000000000000.1",
            f"articles.{category_id}.01", f"articles.{category_id}.0", f"articles.{category_id}.1.more",
            f"articles.{category_id}.2147483648", f"articles.{category_id}.9999999999"):
    assert not layout_key.is_valid(key)
for columns in (layout_example["columns"], [], [attribute_id]):
    layout_change.validate(layout_example | {"columns": columns})
    api_validator(preferences, "Layout").validate({"revision": 1, "columns": columns})
for invalid in ({"actor": str(uuid4())}, {"expected_revision": -1}, {"expected_revision": 2147483647},
                {"columns": [attribute_id, attribute_id]},
                {"columns": ["sku", "sku"]}, {"columns": ["a" * 65]}, {"columns": ["sku\n"]},
                {"columns": ["price $"]}, {"columns": [f"field{i}" for i in range(65)]}):
    assert not layout_change.is_valid(layout_example | invalid)
validate_url((ROOT / "openapi/registry-workspace-proposals-v1.yaml").as_uri())
access_path = ROOT / "openapi/registry-access-v1.yaml"
validate_url(access_path.as_uri())
access_contract = yaml.safe_load(access_path.read_text())
for schema in ("Role", "User"):
    api_validator(access_contract, schema).validate(access_contract["components"]["schemas"][schema]["example"])
assert not api_validator(access_contract, "RoleChange").is_valid({"name": "Buyer", "permissions": ["Not A Permission"]})
model_admin_path = ROOT / "openapi/registry-workspace-models-v1.yaml"
validate_url(model_admin_path.as_uri())
model_admin = yaml.safe_load(model_admin_path.read_text())
model_budget = api_validator(model_admin, "Budget")
known_budget = {"currency": "EUR", "limit": "20.000000", "demo_ceiling": "20.000000",
                "state": "known", "month": "2026-12", "spent": "12.000000",
                "reserved": "4.000000", "available": "4.000000", "warning": True}
unknown_budget = {"currency": "EUR", "limit": "20.000000", "demo_ceiling": "20.000000",
                  "state": "unknown", "reason": "ledger_unsettled"}
model_budget.validate(known_budget)
model_budget.validate(unknown_budget)
assert not model_budget.is_valid(known_budget | {"spent": 12})
assert not model_budget.is_valid(unknown_budget | {"available": "0.000000"})
policy_example = load(ROOT / "examples/registry/workspace-model-policy-v1.json")
policy_view = api_validator(model_admin, "Policy")
policy_view.validate(policy_example["read_before_edit"])
policy_view.validate(policy_example["read_after_edit"])
replace_policy = api_validator(model_admin, "ReplacePolicy")
command = policy_example["replace"]
replace_policy.validate(command)
for invalid in ({"endpoint": "http://example.invalid"}, {"routes": {"fast": "local-assistant"}},
                {"routes": {}}, {"expected_revision": "not-a-revision"}, {"monthly_limit_micro_eur": 0}):
    assert not replace_policy.is_valid(command | invalid)
validate_url((ROOT / "openapi/diagnostics-restart-preview-v1.yaml").as_uri())
# Syntax validation of the proposed artifact views is not implementation evidence.
validate_url((ROOT / "openapi/diagnostics-runtime-preview-v1.yaml").as_uri())
validate_url((ROOT / "openapi/sales-v1.yaml").as_uri())
validate_url((ROOT / "openapi/documents-v1.yaml").as_uri())
validate_url((ROOT / "openapi/inventory-v1.yaml").as_uri())
validate_url((ROOT / "openapi/inventory-v2.yaml").as_uri())
validate_url((ROOT / "openapi/procurement-v1.yaml").as_uri())
procurement_v2_path = ROOT / "openapi/procurement-v2.yaml"
validate_url(procurement_v2_path.as_uri())
budget_policy = load(ROOT / "examples/procurement/budget-policy-v1.json")
budget_wire = validator("procurement-budget-policy-v1.json")
budget_wire.validate(budget_policy)
budget_wire.validate(load(ROOT.parent / "tests/integration/fixtures/disposable-automation-budget-policy-v1.json"))
assert not budget_wire.is_valid({**budget_policy, "currency": "USD"})
assert not budget_wire.is_valid({**budget_policy, "stages": []})
assert not budget_wire.is_valid({**budget_policy, "require_distinct_approvers": "true"})
for amount in (1500, "01500.00", "-0.00", "1500.001", "1E3"):
    assert not budget_wire.is_valid({**budget_policy, "stages": [{"key": "budget", "minimum_amount": amount}]})
assert not budget_wire.is_valid({key: value for key, value in budget_policy.items()
                                 if key != "require_distinct_approvers"})
procurement_api = yaml.safe_load((ROOT / "openapi/procurement-v1.yaml").read_text())
inventory_api = yaml.safe_load((ROOT / "openapi/inventory-v1.yaml").read_text())
check_execution_readiness_api(inventory_api)
check_current_leaf_allocation_api(inventory_api)
check_stock_threshold_api(inventory_api)
check_warehouse_stock_api(inventory_api)
check_warehouse_stock_count_api(inventory_api)
check_managed_kanban_api(inventory_api)
manufacturing_api = yaml.safe_load((ROOT / "openapi/manufacturing-v1.yaml").read_text())
check_production_release_api(manufacturing_api)
check_production_completion_contracts(manufacturing_api)
check_stock_run_apis(manufacturing_api, inventory_api)
check_production_stock_posted()
sales_api = yaml.safe_load((ROOT / "openapi/sales-v1.yaml").read_text())
check_dispatch_contracts(sales_api)
check_sales_values(sales_api)
check_receipt_contracts(procurement_api, inventory_api)
check_order_purchasing(procurement_api, inventory_api)
check_delivery_dates(procurement_api)
check_stock_purchasing(procurement_api)
check_goods_receipt(inventory_api)
check_shipment(inventory_api, sales_api)
supply_path = procurement_api["paths"][
    "/v1/procurement/proposals/by-plan/{plan_id}/purchase-orders/expected-supply"
]
assert supply_path["get"]["operationId"] == "getPreviewExpectedPurchaseSupply"
supply_wire = api_validator(procurement_api, "ExpectedPurchaseSupply")
supply_line = {
    "purchase_order_id": str(uuid4()), "purchase_line_id": str(uuid4()),
    "sku": "NM-ENDPLATE", "revision": None, "unit": "EA", "ordered_pieces": "12",
    "delivery": {"status": "unknown"},
}
supply = {
    "plan_id": str(uuid4()), "batch_id": str(uuid4()), "sku": "NM-ENDPLATE",
    "issued_at": "2026-12-01T10:00:00Z", "observed_at": "2026-12-05T10:00:00Z",
    "balance_status": "unavailable", "outstanding_pieces": None, "lines": [supply_line],
}
supply_wire.validate(supply)
supply_wire.validate({**supply, "lines": []})
confirmed = {
    "status": "confirmed", "confirmed_delivery_date": "2026-12-03",
    "confirmation_revision": 2, "recorded_at": "2026-12-02T10:00:00Z",
}
supply_wire.validate({**supply, "lines": [{**supply_line, "delivery": confirmed}]})
lifecycle_wire = api_validator(procurement_api, "PurchaseLineLifecycleEvidence")
lifecycle = {
    **{key: value for key, value in supply_line.items() if key != "delivery"},
    **{key: str(uuid4()) for key in ("tenant_id", "organization_id", "order_id", "line_id", "plan_id", "batch_id")},
    "issued_at": supply["issued_at"], "issuance_observed_at": supply["observed_at"],
    "lifecycle_status": "unavailable", "balance_status": "unavailable", "outstanding_pieces": None,
}
lifecycle_wire.validate(lifecycle)
attestation = {
    "state": "closed", "revision": 1, "source": "synthetic_procurement_fixture",
    "source_id": str(uuid4()), "recorded_at": "2026-12-02T10:00:00Z",
    "valid_until": "2026-12-02T10:01:00Z",
}
for state in ("closed", "cancelled"):
    lifecycle_wire.validate({**lifecycle, "lifecycle_attestation": {**attestation, "state": state}})
for invalid in ({"state": "open"}, {"revision": 2}, {"source": "inventory"}, {"source_id": ""},
                {"cancelled_pieces": "4"}):
    assert not lifecycle_wire.is_valid({**lifecycle, "lifecycle_attestation": {**attestation, **invalid}})
assert not lifecycle_wire.is_valid({**lifecycle, "lifecycle_attestation": attestation, "outstanding_pieces": "0"})
for status in ("issued", "open", "closed", "cancelled"):
    assert not lifecycle_wire.is_valid({**lifecycle, "lifecycle_status": status})
for quantity in ("0", "4", 4):
    assert not lifecycle_wire.is_valid({**lifecycle, "outstanding_pieces": quantity})
for field in ("received_pieces", "through_receipt_sequence", "lifecycle_revision"):
    assert not lifecycle_wire.is_valid({**lifecycle, field: 1})
# A recent observation of the exact issued line is not a complete, lifecycle-aware balance.
assert not supply_wire.is_valid({**supply, "outstanding_pieces": "4"})
assert not supply_wire.is_valid({
    **supply, "balance_status": "observed", "outstanding_pieces": "4",
})
assert not supply_wire.is_valid({**supply, "lines": [{**supply_line, "open_pieces": "4"}]})
for unavailable_source_fallback in ("0", 0):
    assert not supply_wire.is_valid({**supply, "outstanding_pieces": unavailable_source_fallback})
assert not supply_wire.is_valid({**supply, "outstanding_pieces": 4})
assert not supply_wire.is_valid({**supply, "lines": [{**supply_line, "delivery": {"status": "confirmed"}}]})

manual_path = procurement_api["paths"]["/v1/procurement/manual-drafts/{draft_id}"]
assert (manual_path["get"]["operationId"], manual_path["post"]["operationId"]) == (
    "getManualPurchaseDraft", "saveManualPurchaseDraft")
manual_command = api_validator(procurement_api, "SaveManualDraft")
base_manual = {"command_id": str(uuid4()), "expected_revision": 0}
manual_line = {"description": "On-site calibration",
               "source": {"kind": "url", "value": "https://offers.example.invalid/calibration"}}
manual_command.validate({**base_manual, "line": manual_line})
manual_command.validate({**base_manual, "line": {**manual_line, "quantity": "0.125", "unit": "H",
                                                 "price": {"currency": "EUR", "unit_price": "60.07"}}})
for extra in ("plan_id", "sku", "cost_attribution", "status"):
    assert not manual_command.is_valid({**base_manual, "line": {**manual_line, extra: "unexpected"}})
for quantity in (0.125, "0", "01", "0.1250", "1e2", "1000000"):
    assert not manual_command.is_valid({**base_manual, "line": {**manual_line, "quantity": quantity}})
manual_draft = api_validator(procurement_api, "ManualDraft")
manual_result = {"draft_id": str(uuid4()), "revision": 1, "status": "draft", "cost_attribution": "unsupported",
                 "missing_details": ["quantity", "unit", "supplier", "price"],
                 "line": {**manual_line, "quantity": None, "unit": None, "price": None, "supplier": None}}
manual_draft.validate(manual_result)
assert not manual_draft.is_valid({**manual_result, "status": "issued"})
preview_path = procurement_api["paths"]["/v1/procurement/manual-draft-preview"]["post"]
assert preview_path["operationId"] == "previewManualPurchaseDraft"
assert set(preview_path["responses"]) == {"200", "400", "401", "403", "503"}
preview_request = api_validator(procurement_api, "PreviewManualDraft")
preview_result = api_validator(procurement_api, "ManualDraftPreview")
preview_ids = {"origin": "manual", "draft_id": str(uuid4()), "command_id": base_manual["command_id"]}
preview_input = {"kind": "exact_sku", "sku": "INPUT-SOCKETS", "quantity": 20}
for intent in (
    {"kind": "text", "text": "Bestell mir bitte zwanzig neue Eingangsbuchsen für die Maschine"},
    {"kind": "exact_name", "name": "Eingangsbuchsen", "quantity": 20},
    preview_input,
    {"kind": "free_text", "description": "On-site calibration", "quantity": 1},
):
    preview_request.validate({**preview_ids, "input": intent})
assert not preview_request.is_valid({"input": preview_input, **{k: v for k, v in preview_ids.items() if k != "origin"}})
for invalid in (
    {**preview_ids, "input": preview_input, "actor_id": str(uuid4())},
    {**preview_ids, "input": {**preview_input, "price": "60.07"}},
    {**preview_ids, "input": {**preview_input, "quantity": "20"}},
    {**preview_ids, "input": {**preview_input, "quantity": 1000000}},
    {**preview_ids, "input": preview_input, "origin": "plan"},
):
    assert not preview_request.is_valid(invalid)
preview_base = {**{field: str(uuid4()) for field in ("actor_id", "tenant_id", "organization_id")},
                "quantity": "20", "unit": "EA"}
preview_article = {"id": str(uuid4()), "sku": "INPUT-SOCKETS", "name": "Eingangsbuchsen", "revision": 1}
preview_proposal = {
    "draft_id": preview_ids["draft_id"], "missing_details": ["supplier", "price"],
    "command": {**base_manual, "line": {"description": "Eingangsbuchsen", "quantity": "20", "unit": "EA"}},
}
manual_command.validate(preview_proposal["command"])
preview_exact = {"status": "exact_article", "article": preview_article, "proposal": preview_proposal}
preview_ambiguous = {"status": "ambiguous", "has_more": False, "candidates": [
    {**preview_article, "id": str(uuid4()), "sku": "INPUT-SOCKET"}, preview_article,
]}
for resolution in (
    preview_exact, preview_ambiguous, {"status": "no_match"},
    {"status": "free_text", "proposal": preview_proposal},
):
    preview_result.validate({**preview_base, "resolution": resolution})
for invalid in (
    {"status": "no_match", "proposal": preview_proposal},
    {**preview_ambiguous, "has_more": True},
    {**preview_ambiguous, "proposal": preview_proposal},
    {**preview_exact, "proposal": {**preview_proposal, "missing_details": []}},
    {**preview_exact, "proposal": {**preview_proposal, "command": {
        **preview_proposal["command"], "expected_revision": 1,
    }}},
):
    assert not preview_result.is_valid({**preview_base, "resolution": invalid})
confirmation_operation = procurement_api["paths"][
    "/v1/procurement/proposals/by-plan/{plan_id}/purchase-orders/confirmation-preview"
]["post"]
assert confirmation_operation["operationId"] == "previewSupplierConfirmation"
assert set(confirmation_operation["responses"]) == {"200", "400", "401", "403", "404", "503"}
confirmation_input = api_validator(procurement_api, "PreviewSupplierConfirmation")
confirmation_example = confirmation_operation["requestBody"]["content"]["application/json"]["example"]
confirmation_input.validate(confirmation_example)
for invalid in ({}, {"text": ""}, {"text": "x" * 4097}, {**confirmation_example, "tenant_id": str(uuid4())}):
    assert not confirmation_input.is_valid(invalid)

confirmation_review = api_validator(procurement_api, "SupplierConfirmationReview")
confirmation_line = {
    "purchase_order_id": str(uuid4()), "purchase_line_id": str(uuid4()),
    "supplier": {"id": str(uuid4()), "code": "SUP-1042", "name": "Synthetic supplier"},
    "sku": "ENDPLATE", "revision": None, "unit": "EA", "ordered_pieces": "12",
}
confirmed = {
    "plan_id": str(uuid4()),
    "extracted": {
        key: {"status": "extracted", "value": value, "source_lines": [index]}
        for index, (key, value) in enumerate((
            ("supplier_code", "SUP-1042"), ("purchase_order_id", confirmation_line["purchase_order_id"]),
            ("purchase_line_id", confirmation_line["purchase_line_id"]),
            ("proposed_pieces", "20"), ("proposed_delivery_date", "2027-03-17"),
        ), start=1)
    },
    "resolution": {"status": "matched", "line": confirmation_line, "quantity_differs": True},
}
confirmed["extracted"]["unrecognized_lines"] = []
confirmation_review.validate(confirmed)
incomplete_confirmation = deepcopy(confirmed)
incomplete_confirmation["extracted"]["purchase_line_id"] = {
    "status": "ambiguous", "value": None, "source_lines": [3, 6],
}
incomplete_confirmation["resolution"] = {"status": "incomplete_references"}
confirmation_review.validate(incomplete_confirmation)
for key, value in (("proposed_pieces", "20.5"), ("proposed_delivery_date", "2027-02-29"),
                   ("supplier_code", "sup-1042"), ("purchase_line_id", None)):
    invalid = deepcopy(confirmed)
    invalid["extracted"][key]["value"] = value
    assert not confirmation_review.is_valid(invalid)
assert not confirmation_review.is_valid({**confirmed, "command": {}})
assert not confirmation_review.is_valid({**confirmed, "resolution": {"status": "no_match", "line": confirmation_line}})

confirmation_resource = procurement_api["paths"][
    "/v1/procurement/proposals/by-plan/{plan_id}/purchase-orders/"
    "{purchase_order_id}/lines/{purchase_line_id}/supplier-confirmation"
]
assert confirmation_resource["get"]["operationId"] == "getSupplierConfirmation"
assert confirmation_resource["post"]["operationId"] == "applySupplierConfirmation"
assert set(confirmation_resource["post"]["responses"]) == {"200", "201", "400", "401", "403", "404", "409", "503"}
apply_confirmation = api_validator(procurement_api, "ApplySupplierConfirmation")
confirmation_command = {
    "command_id": str(uuid4()), "expected_revision": 0, "supplier_id": confirmation_line["supplier"]["id"],
    "supplier_code": "SUP-1042", "confirmed_pieces": "20", "confirmed_delivery_date": "2027-03-17",
    "source_excerpt": confirmation_example["text"],
}
apply_confirmation.validate(confirmation_command)
for field in confirmation_command:
    assert not apply_confirmation.is_valid({key: value for key, value in confirmation_command.items() if key != field})
for invalid in ({"actor_id": str(uuid4())}, {"confirmed_pieces": "20.0"}, {"expected_revision": -1},
                {"confirmed_delivery_date": "2027-02-29"}, {"source_excerpt": ""}):
    assert not apply_confirmation.is_valid({**confirmation_command, **invalid})
current_confirmation = api_validator(procurement_api, "SupplierConfirmationState")
current_confirmation.validate({"revision": 0, "requested_delivery_date": None, "confirmed_delivery_date": None})
current_confirmation.validate({"revision": 1, "requested_delivery_date": None, "confirmed_delivery_date": "2027-03-17"})
assert not current_confirmation.is_valid({
    "revision": 1, "requested_delivery_date": "2027-03-16", "confirmed_delivery_date": "2027-03-17",
})
confirmation_result = api_validator(procurement_api, "SupplierConfirmationResult")
confirmation_result.validate({
    "command_id": confirmation_command["command_id"], "revision": 1, "previous_confirmed_delivery_date": None,
    "confirmed_delivery_date": "2027-03-17", "recorded_at": "2026-12-05T12:15:00Z",
})

procurement_v2 = yaml.safe_load(procurement_v2_path.read_text())
v2_registry = registry.with_resources(
    (path.as_uri(), DRAFT202012.create_resource(api))
    for path, api in ((procurement_v2_path, procurement_v2),
                      (ROOT / "openapi/procurement-v1.yaml", procurement_api),
                      (ROOT / "openapi/inventory-v1.yaml", inventory_api))
)

# Resolve the additive owner operations and the pinned vocabulary locally.
quote_fixture = load(ROOT / "examples/procurement/supplier-quote-draft-v1.json")
master_data_api = yaml.safe_load(OPENAPI.read_text())
session_operation = master_data_api["paths"]["/v1/session"]["get"]
session_schema = session_operation["responses"]["200"]["content"]["application/json"]["schema"]
verified_session = Draft202012Validator(session_schema, format_checker=FormatChecker())
named_session = load(ROOT / "examples/identity/verified-session-v1.json")
verified_session.validate(named_session)
named_grant, = named_session["grants"]
unnamed_grant = {key: named_grant[key] for key in ("tenant_id", "organization_id", "permissions")}
verified_session.validate({"actor_id": named_session["actor_id"], "grants": [unnamed_grant]})
for field in ("tenant_name", "organization_name"):
    verified_session.validate({**named_session, "grants": [{**unnamed_grant, field: named_grant[field]}]})
    for invalid in (None, "", 42, "界" * 121):
        assert not verified_session.is_valid({**named_session, "grants": [{**named_grant, field: invalid}]})

companies = load(ROOT.parent / "tests/integration/fixtures/novamotion/companies.json")
assert load(ROOT / "examples/identity/novamotion-session-scope-names.json") == [
    {"tenant_id": companies["tenant"], "organization_id": company["organization"],
     "tenant_name": "NovaMotion", "organization_name": company["name"]}
    for company in companies["companies"]
]
quote_registry = v2_registry.with_resource(OPENAPI.as_uri(), DRAFT202012.create_resource(master_data_api))
roles_path = master_data_api["paths"]["/v1/articles/{id}/unit-roles"]
assert roles_path["get"]["operationId"] == "getArticleUnitRoles"
assert roles_path["post"]["operationId"] == "reviseArticleUnitRoles"

def roles_schema(pointer):
    return Draft202012Validator(
        {"$ref": f"{OPENAPI.as_uri()}#/paths/~1v1~1articles~1{{id}}~1unit-roles/{pointer}"},
        registry=quote_registry, format_checker=FormatChecker(),
    )

roles_command = roles_schema("post/requestBody/content/application~1json/schema")
roles_examples = load(ROOT / "examples/master-data/article-unit-roles-v1.json")
for example in (roles_examples["case_to_each"], roles_examples["fractional_kg"]):
    roles_command.validate(example["command"])
    for method, status in (("post", "201"), ("get", "200")):
        roles_schema(f"{method}/responses/{status}/content/application~1json/schema").validate(
            example["roles"]
        )
# The owner, rather than JSON Schema, checks exact conversion against an increment.
roles_command.validate(roles_examples["nonrepresentable_each"])
defaults = {"expected_revision": 0, "stock": {"unit": "H", "increment": "0.01"}}
roles_command.validate(defaults)
roles_command.validate({**defaults, "purchase": None, "sales": None})
for invalid in ("0", "0.0", "0.010", ".01", "-1", "1e2", "0.0000001", "1000000000000000000", 1):
    assert not roles_command.is_valid({**defaults, "stock": {"unit": "H", "increment": invalid}})
for invalid in (
    {"purchase": {"pack_rule_revision": 0, "increment": "1"}},
    {"sales": ["BAG", "1", "0.125"]},
    {"sales": {"unit": "BAG", "increment": "1", "stock_per_unit": "0.125", "extra": True}},
    {"tenant_id": str(uuid4())},
):
    assert not roles_command.is_valid({**defaults, **invalid})

for api_path, component, fixture in (
    (OPENAPI, "ReviseArticlePackRule", roles_examples["case_to_each"]["pack_command"]),
    (OPENAPI, "ReviseArticlePackRule", quote_fixture["revise_pack_rule"]),
    (OPENAPI, "ArticlePackRule", quote_fixture["saved_draft"]["calculation"]["pack_rule"]),
    (ROOT / "openapi/procurement-v1.yaml", "SaveSupplierQuoteDraft", quote_fixture["save_draft"]),
    (ROOT / "openapi/procurement-v1.yaml", "SupplierQuoteDraft", quote_fixture["saved_draft"]),
):
    schema = Draft202012Validator(
        {"$ref": f"{api_path.as_uri()}#/components/schemas/{component}"},
        registry=quote_registry, format_checker=FormatChecker(),
    )
    schema.validate(fixture)
quote_terms = Draft202012Validator(
    {"$ref": f"{(ROOT / 'openapi/procurement-v1.yaml').as_uri()}#/components/schemas/SupplierQuoteTerms"},
    registry=quote_registry, format_checker=FormatChecker(),
)
terms = quote_fixture["save_draft"]["terms"]
for invalid in (0, "0", "1.0", "1e2", "1000000000000000000", "0.0000001"):
    assert not quote_terms.is_valid({**terms, "quantity": {"value": invalid, "unit": "CASE"}})
    assert not quote_terms.is_valid({**terms, "unit_price": {
        **terms["unit_price"], "per": {"value": invalid, "unit": "EA"},
    }})

policy_fixture = load(ROOT / "examples/procurement/supplier-quote-policy-versioned.json")
historical = policy_fixture["historical_half_even_draft"]
half_up = policy_fixture["half_up_reader_example"]
quote_uri = (ROOT / "openapi/procurement-v1.yaml").as_uri()
policy_preview_path = "/v1/procurement/supplier-quote-draft-preview/policy-versioned"
policy_read_path = "/v1/procurement/supplier-quote-drafts/{draft_id}/policy-versioned"
review_path = policy_read_path + "/preview"
for path, operations in (
    (policy_preview_path, {"post": "previewPolicyVersionedSupplierQuoteDraft"}),
    (policy_read_path, {"get": "getPolicyVersionedSupplierQuoteDraft",
                        "post": "savePolicyVersionedSupplierQuoteDraft"}),
    (review_path, {"post": "reviewPolicyVersionedSupplierQuoteDraft"}),
):
    endpoint = procurement_api["paths"][path]
    assert set(endpoint) == {"parameters", *operations}
    for method, operation in operations.items():
        assert endpoint[method]["operationId"] == operation

def quote_response(path, method):
    pointer = path.replace("~", "~0").replace("/", "~1")
    return Draft202012Validator(
        {"$ref": f"{quote_uri}#/paths/{pointer}/{method}/responses/200/content/application~1json/schema"},
        registry=quote_registry, format_checker=FormatChecker(),
    )

policy_preview = quote_response(policy_preview_path, "post")
policy_reader = quote_response(policy_read_path, "get")
policy_reader.validate(historical)
policy_reader.validate(half_up)
policy_preview.validate(half_up["calculation"])
assert not policy_preview.is_valid(historical["calculation"])
legacy_reader = Draft202012Validator(
    {"$ref": f"{quote_uri}#/components/schemas/SupplierQuoteDraft"},
    registry=quote_registry, format_checker=FormatChecker(),
)
legacy_reader.validate(historical)
assert not legacy_reader.is_valid(half_up)
for invalid_evidence in (
    {"policy": "other"}, {"revision": 3}, {"revision": 1}, {"mode": "half-even"}, {"scale": 3},
):
    calculation = {**half_up["calculation"],
                   "rounding": {**half_up["calculation"]["rounding"], **invalid_evidence}}
    assert not policy_preview.is_valid(calculation)
    assert not policy_reader.is_valid({**half_up, "calculation": calculation})
assert not quote_terms.is_valid({**terms, "rounding": half_up["calculation"]["rounding"]})

review_fixture = load(ROOT / "examples/procurement/supplier-quote-reviewed-save.json")
review = review_fixture["review_response"]
review_save = review_fixture["save_request"]
review_reader = quote_response(review_path, "post")
review_reader.validate(review)
assert not review_reader.is_valid({**review, "calculation": historical["calculation"]})
assert review_fixture["draft_id"] == half_up["draft_id"]
assert review["calculation"] == half_up["calculation"]
assert review_save == {"terms": review["calculation"]["terms"], "review_token": review["review_token"]}
save_pointer = policy_read_path.replace("~", "~0").replace("/", "~1")
save_body = Draft202012Validator(
    {"$ref": f"{quote_uri}#/paths/{save_pointer}/post/requestBody/content/application~1json/schema"},
    registry=quote_registry, format_checker=FormatChecker(),
)
save_body.validate(review_save)
assert not save_body.is_valid({"terms": review_save["terms"]})
assert not save_body.is_valid({**review_save, "review_token": "X" * 64})
assert not save_body.is_valid({**review_save, "review_token": review_save["review_token"] + "\n"})
assert not save_body.is_valid({**review_save, "rounding": half_up["calculation"]["rounding"]})
for status in ("200", "201"):
    response = procurement_api["paths"][policy_read_path]["post"]["responses"][status]
    assert response == {"$ref": "#/components/responses/SavedHalfUpSupplierQuoteDraft"}
    saved = Draft202012Validator(
        {"$ref": f"{quote_uri}#/components/responses/SavedHalfUpSupplierQuoteDraft/content/application~1json/schema"},
        registry=quote_registry, format_checker=FormatChecker(),
    )
    saved.validate(half_up)
    assert not saved.is_valid(historical)

configured_path = "/v1/procurement/supplier-quote-drafts/{draft_id}/configured-units"
configured = load(ROOT / "examples/procurement/supplier-quote-configured-units.json")
configured_reader = Draft202012Validator(
    {"$ref": f"{quote_uri}#/components/responses/ConfiguredSupplierQuoteDraft/content/application~1json/schema"},
    registry=quote_registry, format_checker=FormatChecker(),
)
configured_reader.validate(configured)
configured_review = quote_response(configured_path + "/preview", "post")
configured_review.validate({**review, "calculation": configured["calculation"]})
assert not configured_review.is_valid(review)
assert not configured_reader.is_valid(half_up)
assert not policy_reader.is_valid(configured)
for method, statuses in (("get", ("200",)), ("post", ("200", "201"))):
    for status in statuses:
        assert procurement_api["paths"][configured_path][method]["responses"][status] == {
            "$ref": "#/components/responses/ConfiguredSupplierQuoteDraft",
        }

selection_path = "/v1/procurement/proposals/by-plan/{plan_id}/terms/configured-quote"
selection_pointer = selection_path.replace("/", "~1")
selection_command = Draft202012Validator(
    {"$ref": f"{quote_uri}#/paths/{selection_pointer}/post/requestBody/content/application~1json/schema"},
    registry=quote_registry, format_checker=FormatChecker(),
)
choice = {
    "command_id": configured["draft_id"], "expected_revision": 1, "sku": "PACK-ITEM",
    "revision": None, "quote_draft_id": configured["draft_id"],
}
selection_command.validate(choice)
assert not selection_command.is_valid({key: value for key, value in choice.items() if key != "revision"})
assert not selection_command.is_valid({**choice, "expected_revision": 0})
assert not selection_command.is_valid({**choice, "calculation": configured["calculation"]})
selected = {
    "plan_id": configured["draft_id"], "terms_revision": 2, "sku": choice["sku"],
    "revision": None, "quote_draft_id": configured["draft_id"], "compatible_with_issuance": False,
    "calculation": configured["calculation"],
}
selection_reader = quote_response(selection_path, "get")
selection_reader.validate([selected])
selection_reader.validate([])
assert not selection_reader.is_valid([{**selected, "calculation": half_up["calculation"]}])
for status in ("200", "201"):
    assert procurement_api["paths"][selection_path]["post"]["responses"][status] == {
        "$ref": "#/components/responses/PlannedLineConfiguredQuote",
    }

v2_preview_path = "/v2/procurement/proposals/by-plan/{plan_id}/purchase-orders/confirmation-preview"
v2_read_path = (
    "/v2/procurement/proposals/by-plan/{plan_id}/purchase-orders/"
    "{purchase_order_id}/lines/{purchase_line_id}/supplier-confirmation"
)
v2_terms_path = "/v2/procurement/proposals/by-plan/{plan_id}/terms"
v2_reliability_path = v2_read_path.removesuffix("/supplier-confirmation") + "/delivery-reliability"
v2_timing_path = v2_reliability_path + "/receipt-timing"
v2_explanation_path = v2_reliability_path + "/explanation"
assert set(procurement_v2["paths"]) == {
    v2_preview_path, v2_read_path, v2_terms_path, v2_reliability_path, v2_timing_path, v2_explanation_path,
}
for path, method, operation in (
    (v2_preview_path, "post", "previewSupplierConfirmationV2"),
    (v2_read_path, "get", "getSupplierConfirmationV2"),
    (v2_reliability_path, "get", "getPurchaseLineDeliveryReliabilityV2"),
    (v2_timing_path, "get", "getPurchaseLineDeliveryReliabilityReceiptTimingV2"),
    (v2_explanation_path, "get", "explainObservedPurchaseLineDeliveryV2"),
):
    endpoint = procurement_v2["paths"][path]
    assert set(endpoint) == {"parameters", method}
    assert endpoint[method]["operationId"] == operation
    assert set(endpoint[method]["responses"]) == {"200", "400", "401", "403", "404", "503"}


def procurement_v2_validator(path, method):
    response = procurement_v2["paths"][path][method]["responses"]["200"]
    ref = response["content"]["application/json"]["schema"]["$ref"]
    return Draft202012Validator({"$ref": procurement_v2_path.as_uri() + ref},
                                registry=v2_registry, format_checker=FormatChecker())


state_v2 = procurement_v2_validator(v2_read_path, "get")
unknown = {"revision": 0, "requested_delivery": None, "confirmed_delivery_date": None}
state_v2.validate(unknown)
original = {"date": "2027-03-12", "actor_id": str(uuid4()), "terms_revision": 1}
known = {"revision": 2, "requested_delivery": original, "confirmed_delivery_date": "2027-03-16"}
state_v2.validate(known)
state_v2.validate({**known, "requested_delivery": None})
assert not state_v2.is_valid({**known, "revision": 0})
assert not state_v2.is_valid({**known, "confirmed_delivery_date": None})
for invalid in ({"date": "2027-02-29"}, {"terms_revision": 0}, {"actor_id": str(UUID(int=0))}):
    assert not state_v2.is_valid({**known, "requested_delivery": {**original, **invalid}})
for field in original:
    assert not state_v2.is_valid({**known, "requested_delivery": {
        key: value for key, value in original.items() if key != field
    }})
assert not current_confirmation.is_valid(known)

reliability_v2 = procurement_v2_validator(v2_reliability_path, "get")
friday_commitment = {
    "revision": 1, "confirmed_delivery_date": "2027-03-19", "recorded_at": "2027-03-17T12:15:00Z",
    "actor_id": str(uuid4()), "command_id": str(uuid4()),
}
monday_amendment = {
    **friday_commitment, "revision": 2, "confirmed_delivery_date": "2027-03-22",
    "command_id": str(uuid4()),
}
unknown_reliability = {
    "plan_id": confirmed["plan_id"], "batch_id": str(uuid4()),
    "line": {**confirmation_line, "ordered_pieces": "10"},
    "requested_delivery": original, "original_confirmation": friday_commitment,
    "latest_confirmation": monday_amendment, "assessment_version": 1, "status": "unknown",
    "unavailable_sources": ["accepted_receipt_timeline_at_cutoff", "business_date_cutoff"],
}
reliability_v2.validate(unknown_reliability)
reliability_v2.validate({**unknown_reliability, "requested_delivery": None,
                         "original_confirmation": None, "latest_confirmation": None})
for invalid in (
    {"original_confirmation": monday_amendment}, {"latest_confirmation": None},
    {"original_confirmation": None}, {"on_time_pieces": "6"}, {"full_on_time": False},
    {"as_of": "2027-03-22T23:59:59Z"}, {"unavailable_sources": []},
    *({"status": status} for status in ("on_time", "not_yet_due", "overdue_open")),
):
    assert not reliability_v2.is_valid({**unknown_reliability, **invalid})

timing_v2 = procurement_v2_validator(v2_timing_path, "get")
unavailable = {"commitment_evidence": unknown_reliability, "receipt_timing": None}
timing_v2.validate(unavailable)
assert not reliability_v2.is_valid(unavailable)
assert not timing_v2.is_valid(unknown_reliability)
late_posting = "2027-03-22T16:30:00Z"
timing = {
    "checkpoint": {
        **{field: str(uuid4()) for field in ("tenant_id", "organization_id", "order_id", "line_id")},
        "plan_id": unknown_reliability["plan_id"], "completeness": "complete",
        **{key: confirmation_line[key] for key in ("purchase_order_id", "purchase_line_id", "sku", "revision", "unit")},
        "accepted_pieces": "10", "through_receipt_sequence": 2, "observed_at": "2027-03-22T16:40:00Z",
    },
    "source": "inventory_confirmed_purchase_receipts", "corrections": "unsupported",
    "record_completeness": "complete", "effective_time_completeness": "complete",
    "receipts": [
        {"receipt_id": str(uuid4()), "sequence": sequence, "pieces": amount, "posted_at": late_posting,
         "effective_accepted_at": effective, "effective_time_source": "receiver_attested"}
        for sequence, amount, effective in ((1, "6", "2027-03-19T13:00:00Z"), (2, "4", "2027-03-22T09:00:00Z"))
    ],
}
timing_v2.validate({**unavailable, "receipt_timing": timing})
assert not timing_v2.is_valid({**unavailable, "receipt_timing": {
    **timing, "record_completeness": "limit_exceeded", "effective_time_completeness": "unavailable", "receipts": [],
}})
assert not timing_v2.is_valid({**unavailable, "on_time_pieces": "6"})

explanation_v2 = procurement_v2_validator(v2_explanation_path, "get")
assessment = {
    "definition": "observed-purchase-line-delivery/1-proposal", "business_zone": "Europe/Berlin",
    "exclusive_deadline_utc": "2027-03-19T23:00:00Z", "business_observation_date": "2027-03-22",
    "promise_window": "deadline_passed", "posting_fulfillment": "full", "timing_evidence": "complete",
    "posted_fulfillment_ratio": {"numerator_ea": 10, "denominator_ea": 10},
    "on_time_observed_ratio": {"numerator_ea": 6, "denominator_ea": 10}, "late_observed_ea": 4,
}
line_explanation = {
    **{key: timing["checkpoint"][key] for key in ("tenant_id", "organization_id")},
    "evidence": {**unavailable, "receipt_timing": timing}, "assessment": assessment,
}
explanation_v2.validate(line_explanation)
assert not explanation_v2.is_valid({**line_explanation, "evidence": unavailable})
explanation_v2.validate({
    **line_explanation, "evidence": unavailable,
    "assessment": {
        **assessment, "exclusive_deadline_utc": None, "business_observation_date": None,
        "promise_window": "unknown", "posting_fulfillment": "unknown", "posted_fulfillment_ratio": None,
        "on_time_observed_ratio": None, "late_observed_ea": None, "timing_evidence": "receipt_source_unavailable",
    },
})
for invalid in (
    {"business_zone": ""}, {"as_of": late_posting}, {"overdue_open": True}, {"historical_otif": True},
    {"on_time_observed_ratio": {"numerator_ea": "6", "denominator_ea": 10}},
    {"on_time_observed_ratio": {"numerator_ea": 6, "denominator_ea": 0}},
    {"timing_evidence": "incomplete"}, {"late_observed_ea": None},
):
    assert not explanation_v2.is_valid({**line_explanation, "assessment": {**assessment, **invalid}})

review_v2 = procurement_v2_validator(v2_preview_path, "post")
review_v2.validate({"review": confirmed, "current_confirmation": known})
review_v2.validate({"review": incomplete_confirmation, "current_confirmation": None})
assert not review_v2.is_valid({"review": confirmed, "current_confirmation": None})
assert not review_v2.is_valid({"review": incomplete_confirmation, "current_confirmation": known})

draft_terms = api_validator(procurement_api, "SavePurchaseTerms")
terms_command = {"command_id": str(uuid4()), "expected_revision": 0, "lines": [
    {"sku": "NM-ENDPLATE", "revision": None, "supplier_id": str(uuid4()), "unit_price": "30.10"},
]}
draft_terms.validate(terms_command)
dated_terms = deepcopy(terms_command)
dated_terms["lines"][0]["requested_delivery_date"] = "2028-02-29"
draft_terms.validate(dated_terms)
for date in (None, 20270312, "0000-03-12", "2027-02-29", "2027-3-12", "2027-03-12\n", "2027-03-12T00:00:00Z"):
    dated_terms["lines"][0]["requested_delivery_date"] = date
    assert not draft_terms.is_valid(dated_terms)
for price in (30.10, "030.10", "-30.10", "30.100", "10000000.00", "30.10\n"):
    invalid = deepcopy(terms_command)
    invalid["lines"][0]["unit_price"] = price
    assert not draft_terms.is_valid(invalid)
for extra in ("pieces", "currency", "line_total", "requested_delivery", "actor_id"):
    invalid = deepcopy(terms_command)
    invalid["lines"][0][extra] = "1"
    assert not draft_terms.is_valid(invalid)

terms_endpoint = procurement_v2["paths"][v2_terms_path]
assert set(terms_endpoint) == {"parameters", "get"}
assert terms_endpoint["get"]["operationId"] == "getDraftPurchaseTermsByPlanV2"
assert set(terms_endpoint["get"]["responses"]) == {"200", "400", "401", "403", "404", "409", "503"}
terms_v2 = procurement_v2_validator(v2_terms_path, "get")
terms_v1 = api_validator(procurement_api, "PurchaseTerms")
terms_row = {
    "sku": "NM-ENDPLATE", "revision": None, "unit": "EA", "pieces": "12",
    "supplier": confirmation_line["supplier"], "unit_price": "30.10", "line_total": "361.20",
}
legacy_terms = {
    "proposal_id": str(uuid4()), "plan_id": str(uuid4()), "status": "draft", "revision": 3,
    "currency": "EUR", "total": "722.40", "lines": [terms_row, {**terms_row, "revision": "B"}],
}
reviewed_terms = {**legacy_terms, "lines": [
    {**terms_row, "requested_delivery": None},
    {**terms_row, "revision": "B", "requested_delivery": original},
]}
terms_v1.validate(legacy_terms)
terms_v2.validate(reviewed_terms)
assert not terms_v1.is_valid(reviewed_terms)
assert not terms_v2.is_valid(legacy_terms)
for invalid in ({}, {"date": "2027-03-12"}, {**original, "date": "2027-02-29"},
                {**original, "terms_revision": 0}, {**original, "actor_id": str(UUID(int=0))}):
    bad_terms = deepcopy(reviewed_terms)
    bad_terms["lines"][1]["requested_delivery"] = invalid
    assert not terms_v2.is_valid(bad_terms)

sales_event = load(ROOT / "examples/nats/sales-order-confirmed-v1.json")
sales_wire = validator("nats-sales-order-confirmed-v1.json")
sales_wire.validate(sales_event)
for quantity in (10, "01", "10.0", "1001"):
    assert not sales_wire.is_valid({**sales_event, "payload": {**sales_event["payload"], "pieces": quantity}})
netted = load(ROOT / "examples/nats/inventory-material-plan-netted-v1.json")
netted_wire = validator("nats-inventory-material-plan-netted-v1.json")
netted_wire.validate(netted)
assert netted["causationId"] == sales_event["messageId"]
assert netted["correlationId"] == sales_event["correlationId"]
assert not netted_wire.is_valid({**netted, "payload": {**netted["payload"], "buyRows": []}})
for pieces in (0, "0", "01", "1.0", "1000001"):
    invalid = deepcopy(netted)
    invalid["payload"]["buyRows"][0]["pieces"] = pieces
    assert not netted_wire.is_valid(invalid)
assert not netted_wire.is_valid({**netted, "actor": {"kind": "user", "id": "non-uuid"}})
for partner in load(ROOT.parent / "fixtures/demo/novamotion/partners.json"):
    validator("register-partner-v1.json").validate(partner)
billing = {"street": "Market Street 1", "postal_code": "01067", "city": "Dresden", "country": "DE"}
addresses = {"billing": billing, "delivery": {**billing, "street": "Industrial Road 2"}}
set_addresses = validator("set-partner-addresses-v1.json")
assign_role = validator("assign-partner-role-v1.json")
update_details = validator("update-partner-details-v1.json")
set_addresses.validate({"expected_revision": 1, "addresses": addresses})
assign_role.validate({"expected_revision": 1, "role": "supplier"})
partner_edit = {"expected_revision": 1, "name": "Example Trading & Service"}
profile_details = {"contact": "Dispatch", "payment_days": 30, "currency": "EUR", "language": "de"}
update_details.validate(partner_edit)
update_details.validate({**partner_edit, "profile_details": None})
update_details.validate({**partner_edit, "profile_details": profile_details})
for invalid in ({"code": "NEW"}, {"roles": ["supplier"]}, {"tenant_id": str(uuid4())}, {"name": "\u2000"},
                {"profile_details": {**profile_details, "address": billing}},
                {"profile_details": {**profile_details, "payment_days": 366}},
                {"profile_details": {"contact": "Dispatch"}}):
    assert not update_details.is_valid({**partner_edit, **invalid})
assert not set_addresses.is_valid({"expected_revision": 1, "addresses": {"billing": billing}})
assert not assign_role.is_valid({"expected_revision": 1, "role": "carrier"})
for revision in (0, 4294967295, "1"):
    assert not set_addresses.is_valid({"expected_revision": revision, "addresses": addresses})
    assert not assign_role.is_valid({"expected_revision": revision, "role": "supplier"})
    assert not update_details.is_valid({**partner_edit, "expected_revision": revision})
assert not set_addresses.is_valid({"expected_revision": 1, "addresses": addresses, "tenant_id": str(uuid4())})
partner_view = {key: str(uuid4()) for key in ("id", "tenant_id", "organization_id", "created_by")}
partner_view.update(schema_version=1, revision=1, code="P-1", name="Example Trading", roles=["customer"])
validator("partner-v1.json").validate(partner_view)
validator("partner-v1.json").validate({
    **partner_view, "revision": 2, "addresses": addresses, "updated_by": str(uuid4()),
})
manifest_path = ROOT / "manifests/master-data-v1.json"
manifest = load(manifest_path)
validator("service-manifest-v1.json").validate(manifest)
registered_route, released_route = manifest["messaging"]
released = load(ROOT / "examples/nats/article-version-released-v1.json")
for route, example in ((released_route, "article-version-released-v1.json"),
                       (registered_route, "article-registered-v1.json")):
    message = load(ROOT / "examples/nats" / example)
    wire_schema = (manifest_path.parent / route["contract"]).resolve()
    assert wire_schema in schemas
    wire = validator(wire_schema.name)
    body = message["envelope"]
    wire.validate(body)
    assert message["subject"] == body["messageType"] == route["subject"].format(tenantId=body["tenantId"])
    for field, header in (("protocolVersion", "Protocol-Version"), ("schemaVersion", "Schema-Version"),
                          ("tenantId", "Tenant-Id"), ("organizationId", "Organization-Id"),
                          ("serviceVersion", "Service-Version"), ("messageId", "Message-Id")):
        assert message["headers"][f"Nabs-{header}"] == body[field]
    assert wire.is_valid({**body, "payload": {**body["payload"], "optionalExtra": True}})
    assert not wire.is_valid({**body, "schemaVersion": "2.0.0"})
    assert not wire.is_valid({**body, "protocolVersion": "2.0.0"})
    assert not wire.is_valid({**body, "payload": {"revision": 1}})
assert not validator("nats-article-version-released-v1.json").is_valid(
    {**released["envelope"], "payload": {**released["envelope"]["payload"], "label": "rev. A"}})

config_path = ROOT / "schemas/nats-relay-heartbeat-config-v1.json"
config = load(ROOT / "examples/nats/relay-heartbeat-config-v1.json")
for kind, example in config.items():
    contract = Draft202012Validator({"$ref": f"{config_path.as_uri()}#/$defs/{kind}"},
                                    registry=registry, format_checker=FormatChecker())
    contract.validate(example)
    if kind in ("query", "changed"):
        assert not contract.is_valid({**example, "tenantId": body["tenantId"], "actor": body["actor"]})
        assert not contract.is_valid({**example, "schemaVersion": "2.0.0"})
        assert not contract.is_valid({**example, "protocolVersion": "2.0.0"})
    if kind == "changed":
        assert not contract.is_valid({**example, "payload": {"revision": 0}})
    if kind == "reply":
        for period in (-1, 3601, "30"):
            assert not contract.is_valid({"result": {"revision": 1, "heartbeatSeconds": period}})

assert (manifest_path.parent / manifest["openapi"]).resolve() == OPENAPI
api = yaml.safe_load(OPENAPI.read_text())
check_article_classification(api)
check_classification_localization(api)
operations = {op["operationId"]: (url, method, op) for url, path in api["paths"].items()
              for method, op in path.items() if isinstance(op, dict) and "operationId" in op}
for ref in manifest["entities"]:
    entity_path = (manifest_path.parent / ref).resolve()
    entity = load(entity_path)
    validator("semantic-entity-v1.json").validate(entity)
    assert (entity_path.parent / entity["schema"]).resolve() in schemas
    for key, operation in entity["operations"].items():
        url, method, spec = operations[operation["operationId"]]
        assert method == {"command": "post", "query": "get"}[operation["kind"]]
        if "discovery" not in operation:
            continue
        assert entity["entity"] in manifest["capabilities"]
        assert operation["permission"] == entity["operations"]["get"]["permission"]
        discovery = operation["discovery"]
        probe_url, probe_method, probe = operations[discovery["authorizationOperationId"]]
        assert (probe_url, probe_method) == (url, "head")
        assert set(api["paths"][url]) == {"parameters", "head", "get"}
        assert set(probe["responses"]) == {"204", "400", "401", "403"}
        assert api["security"] == [{"AccessToken": []}]
        assert "security" not in spec and "security" not in probe
        assert api["paths"][url]["parameters"] == [
            {"$ref": "#/components/parameters/Tenant"},
            {"$ref": "#/components/parameters/Organization"},
        ]
        parameter, = spec["parameters"]
        assert parameter["in"] == "query" and parameter["required"]
        assert parameter["name"] == discovery["parameter"]
        assert all(phrase == " ".join(phrase.lower().split()) for phrases in discovery["phrases"].values()
                   for phrase in phrases)
        bad = deepcopy(entity)
        bad["operations"][key]["kind"] = "command"
        assert not validator("semantic-entity-v1.json").is_valid(bad)
for path in manifest["health"].values():
    assert api["paths"][path]["get"]["security"] == []

name_matches = validator("article-name-matches-v1.json")
name_item = {"id": str(uuid4()), "sku": "MOTOR-A", "name": "Drive  housing", "revision": 1}
name_matches.validate({"matches": [], "hasMore": False})
name_matches.validate({"matches": [name_item], "hasMore": False})
valid_group = [{**name_item, "id": str(uuid4()), "sku": f"MOTOR-{i}"} for i in range(5)]
for has_more in (True, False):
    name_matches.validate({"matches": valid_group, "hasMore": has_more})
for invalid_matches in (
    {"matches": valid_group + [name_item], "hasMore": False},
    {"matches": [], "hasMore": True},
    {"matches": [{"sku": "MOTOR-A"}], "hasMore": False},
    {"matches": [{**name_item, "name": " \u0085"}], "hasMore": False},
):
    assert not name_matches.is_valid(invalid_matches)
for operation_id, schema in (
    ("findArticleBySku", "article-v1.json"),
    ("findArticlesByName", "article-name-matches-v1.json"),
):
    responses = operations[operation_id][2]["responses"]
    expected_statuses = {"200", "400", "401", "403", "503"}
    if operation_id == "findArticleBySku":
        expected_statuses.add("404")
    assert set(responses) == expected_statuses
    assert responses["200"]["content"]["application/json"]["schema"] == {"$ref": f"../schemas/{schema}"}

command = validator("register-article-v1.json")
previous_article = load(Path(__file__).with_name("fixtures") / "article-reader-v1.json")
command.validate(previous_article["request"])
for bad in ({"sku": "A\n", "name": "Name"}, {"sku": "A", "name": "\u0085"},
            {"sku": "A", "name": " ", "tenant_id": str(uuid4())}):
    assert not command.is_valid(bad)
article_schema = schemas[ROOT / "schemas/article-v1.json"]
rename = validator("rename-article-v1.json")
rename.validate({"name": "Steel bracket", "expectedRevision": 4})
for invalid in ({"expectedRevision": 0}, {"expectedRevision": 4294967295},
                {"name": " "}, {"tenantId": str(uuid4())}):
    assert not rename.is_valid({"name": "Steel bracket", "expectedRevision": 4, **invalid})
supplier_import = validator("import-supplier-catalog-v1.json")
binding = {"supplierId": str(uuid4()), "value": "077", "articleId": str(uuid4())}
supplier_import.validate({"bindings": [binding]})
for invalid in ({"value": " "}, {"value": "77\n"}, {"supplierId": str(UUID(int=0))},
                {"organizationId": str(uuid4())}):
    assert not supplier_import.is_valid({"bindings": [{**binding, **invalid}]})
assert not supplier_import.is_valid({"bindings": [binding] * 21})
supplier_prices = validator("supplier-price-preview-v1.json")
price_row = {
    "sourceLine": 2, "source": "M-48,12.50,EUR,EA,2027-03-17",
    "proposed": {"supplierItemId": "M-48", "price": "12.50", "currency": "EUR",
                 "unit": "EA", "effectiveDate": "2027-03-17"},
    "outcome": {"status": "currentPriceUnknown", "articleId": binding["articleId"],
                "mappingSource": "master-data.supplier-catalog"},
}
supplier_prices.validate({"supplierId": binding["supplierId"], "rows": [price_row]})
for invalid in (
    {**price_row, "proposed": {**price_row["proposed"], "price": 12.50}},
    {**price_row, "outcome": {"status": "mappingUnavailable", "articleId": binding["articleId"]}},
    {**price_row, "outcome": {"status": "invalidRow", "reason": "price"}},
):
    assert not supplier_prices.is_valid({"supplierId": binding["supplierId"], "rows": [invalid]})
check_article_reader(api, article_schema, previous_article)

set_commercial = validator("set-article-commercial-v1.json")
commercial_operation = api["paths"]["/v1/articles/{id}/set-commercial"]["post"]
commercial_command = commercial_operation["requestBody"]["content"]["application/json"]["example"]
set_commercial.validate(commercial_command)
set_commercial.validate({"expected_revision": 3, "kind": "machine"})
eur = {"amount": "7.25", "currency": "EUR", "per": {"value": "1", "unit": "EA"}}
for invalid in (
    {"kind": "tool"}, {"expected_revision": 0}, {"tenant_id": str(uuid4())},
    {"sales_price": {**eur, "amount": "7.250"}}, {"sales_price": {**eur, "amount": 7.25}},
    {"sales_price": {**eur, "amount": "-1"}}, {"purchase_price": {**eur, "per": {"value": "0", "unit": "EA"}}},
    {"preferred_supplier": {"partner_id": str(uuid4())}},
    {"preferred_supplier": {"partner_id": str(uuid4()), "lead_time_days": 366}},
    {"preferred_supplier": {"partner_id": str(uuid4()), "lead_time_days": 1.5}},
    {"preferred_supplier": {"partner_id": str(uuid4()), "lead_time_days": 1, "supplier_article_number": ""}},
    {"preferred_supplier": {"partner_id": str(uuid4()), "lead_time_days": 1, "supplier_article_number": " LG-1"}},
    {"preferred_supplier": {"partner_id": str(uuid4()), "lead_time_days": 1, "supplier_article_number": "L" * 65}},
    {"minimum_stock": {"value": "0", "unit": "EA"}}, {"minimum_stock": {"value": "2.5", "unit": "EA"}},
    {"minimum_stock": {"value": "5", "unit": "H"}}, {"minimum_stock": 5},
):
    assert not set_commercial.is_valid({**commercial_command, **invalid}), invalid
set_commercial.validate({**commercial_command, "minimum_stock": None})
assert commercial_operation["responses"]["200"]["content"]["application/json"]["schema"] == {
    "$ref": "../schemas/article-v1.json"}
article_validator = validator("article-v1.json")
commercial_article = {
    **previous_article["response"], "revision": 2,
    "commercial": {**{k: v for k, v in commercial_command.items() if k != "expected_revision"},
                   "updated_at": "2026-12-14T09:00:00Z", "updated_by": str(uuid4())},
}
article_validator.validate(commercial_article)
assert not article_validator.is_valid({**commercial_article, "commercial": {"kind": "tool"}})

additive = deepcopy(article_schema)
additive["properties"]["description"] = {"type": "string"}
check_article_reader(api, additive, previous_article)

breaking_api = deepcopy(api)
del breaking_api["paths"]["/v1/articles/{id}"]["get"]
breaking_schema = deepcopy(article_schema)
breaking_schema["required"].remove("name")
for candidate_api, candidate_schema, expected_error in (
    (breaking_api, article_schema, "lost GET /v1/articles/{id}"),
    (api, breaking_schema, "lost guaranteed fields: name"),
):
    try:
        check_article_reader(candidate_api, candidate_schema, previous_article)
    except AssertionError as error:
        assert expected_error in str(error)
    else:
        raise AssertionError(f"Compatibility check missed regression: {expected_error}")
envelope = validator("event-envelope-v1.json")
event = {
    "messageId": str(uuid4()), "messageType": "business.sales.order.confirmed.v1",
    "schemaVersion": 1, "timestamp": "2026-11-23T12:00:00Z", "tenantId": str(uuid4()),
    "actor": {"kind": "service", "id": "nabs.sales"}, "correlationId": str(uuid4()),
    "sourceService": "nabs.sales", "payload": {"orderId": str(uuid4())},
}
envelope.validate(event)
assert not envelope.is_valid({**event, "tenantId": "not-a-uuid"})
registered = validator("article-registered-v1.json")
article_event = {
    **event, "messageType": "business.master-data.article.registered.v1",
    "sourceService": "nabs.master-data", "organizationId": str(uuid4()),
    "payload": {"articleId": str(uuid4()), "revision": 1},
}
registered.validate(article_event)
assert not registered.is_valid({**article_event, "payload": {"articleId": str(uuid4())}})
assert not registered.is_valid({**article_event, "messageType": event["messageType"]})
shortage = load(ROOT / "fixtures" / "stock-shortage-v1.json")
shortage_validator = validator("stock-shortage-v1.json")
shortage_validator.validate(shortage)
shortage_validator.validate({**shortage, "missingQuantity": 0})
for invalid in ({"missingQuantity": -1}, {"missingQuantity": 2147483648},
                {"missingQuantity": 0.5}, {"unit": "kg"}, {"tenantId": str(uuid4())}):
    assert not shortage_validator.is_valid({**shortage, **invalid})
proposal_query = validator("get-draft-proposal-v1.json")
query = {"contract": "get-draft-proposal.v1", "shortageId": shortage["shortageId"]}
proposal_query.validate(query)
assert not proposal_query.is_valid({**query, "organizationId": str(uuid4())})

line = load(ROOT / "fixtures" / "confirmed-stock-line-v1.json")
confirmed = validator("confirmed-stock-line-v1.json")
confirmed.validate(line)
for invalid in ({"unit": "kg"}, {"quantity": 0}, {"quantity": 1.5}, {"tenantId": str(uuid4())}):
    assert not confirmed.is_valid({**line, **invalid})
cancel = load(ROOT / "fixtures" / "cancel-stock-line-v1.json")
cancellation = validator("cancel-stock-line-v1.json")
cancellation.validate(cancel)
for invalid in ({"quantity": 6}, {"organizationId": str(uuid4())}, {"contract": line["contract"]}):
    assert not cancellation.is_valid({**cancel, **invalid})
register_unit = validator("register-unit-v1.json")
register_unit.validate({"code": "EA"})
for invalid in ({"code": ""}, {"code": "kg"}, {"code": "EA\n"}, {"code": "1EA"},
                {"code": "A" * 17}, {"code": "EA", "tenant_id": str(uuid4())}):
    assert not register_unit.is_valid(invalid)
validator("unit-v1.json").validate({
    "id": str(uuid4()), "tenant_id": str(uuid4()), "organization_id": str(uuid4()),
    "created_by": str(uuid4()), "schema_version": 1, "revision": 1, "code": "EA",
})

business_date = load(ROOT / "examples" / "business-date-v1.json")
postings = business_date["officePostings"]
instants = [datetime.fromisoformat(posting["instant"]) for posting in postings]
assert len(instants) == 2 and instants[0] == instants[1]
assert all(instant.utcoffset() == timedelta(0) for instant in instants)
for posting, instant in zip(postings, instants, strict=True):
    assert posting["calendar"] == "iso8601"
    local_date = instant.astimezone(ZoneInfo(posting["timeZone"])).date().isoformat()
    assert posting["businessDate"] == local_date
assert postings[0]["businessDate"] != postings[1]["businessDate"]
change = business_date["afterOfficeZoneChange"]
index = change["postingIndex"]
assert change["expectedHistoricalDate"] == postings[index]["businessDate"]
recomputed = instants[index].astimezone(ZoneInfo(change["newDefaultTimeZone"])).date()
assert recomputed.isoformat() != change["expectedHistoricalDate"]
exact_planned_purchasing.check(
    ROOT, registry, netted_wire, validator("nats-inventory-purchase-receipt-posted-v1.json"),
    api_validator(procurement_api, "PurchaseReceiptSource"),
    api_validator(procurement_api, "IssuedPurchaseBatch"),
    api_validator(procurement_api, "BudgetApproval"),
)


def check_problem_details():
    """Every error body follows RFC 9457: type, title, status (+ optional detail)."""
    problem = validator("problem-v1.json")
    problem.validate({"type": "about:blank", "title": "Not Found", "status": 404})
    problem.validate({"type": "about:blank", "title": "Conflict", "status": 409,
                      "detail": "Stale revision", "code": "stale_revision"})
    for invalid in ({"status": 404, "detail": "x"}, {"type": "about:blank", "title": "OK",
                    "status": 200}, {"type": "", "title": "Not Found", "status": 404}):
        assert not problem.is_valid(invalid), invalid
    for name in ("master-data-v1.yaml", "documents-v1.yaml", "manufacturing-v1.yaml"):
        path = ROOT / "openapi" / name
        api = yaml.safe_load(path.read_text())
        for schema in ("Problem", "StructureProblem"):
            if schema in api["components"]["schemas"]:
                check = api_validator(api, schema, path=path)
                assert not check.is_valid({"status": 400, "detail": "x"}), (name, schema)
        for response in api["components"].get("responses", {}).values():
            content = response.get("content", {})
            if any("Problem" in json.dumps(media) for media in content.values()):
                assert set(content) == {"application/problem+json"}, (name, content)


check_problem_details()


def check_company_profiles():
    """The seeded letterheads are valid profile writes; unknown fields are not."""
    import importlib.util
    path = ROOT.parent / "tools/seed/seed_master_data.py"
    spec = importlib.util.spec_from_file_location("seed_master_data", path)
    seed = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(seed)
    put = api_validator(master_data_api, "PutCompanyProfile", path=OPENAPI)
    for company in seed.COMPANIES.values():
        put.validate({"expected_revision": 0, **company})
    company = next(iter(seed.COMPANIES.values()))
    assert not put.is_valid({"expected_revision": 0, **company, "fax": "+49"})
    assert not put.is_valid({"expected_revision": 0, **company, "accent_color": "blue"})


# The generic record timeline: the order file example, and a reader's view of it.
timeline = validator("record-timeline-v1.json")
order_file = load(ROOT / "examples/sales/order-file-v1.json")
timeline.validate(order_file)
assert [entry["at"] for entry in order_file["entries"]] == sorted(
    (entry["at"] for entry in order_file["entries"]), reverse=True)
assert not timeline.is_valid({**order_file, "entries": [{**order_file["entries"][0], "severity": "bad"}]})
board = validator("record-stage-v1.json")
order_board = load(ROOT / "examples/sales/order-board-v1.json")
board.validate(order_board)
stage_ids = [column["id"] for column in order_board["columns"]]
assert all(item["stage"] in stage_ids for item in order_board["items"])
assert not board.is_valid({**order_board, "items": [{**order_board["items"][0], "severity": "late"}]})
for path in ("sales-v1.yaml", "procurement-v1.yaml", "documents-v1.yaml"):
    validate_url((ROOT / "openapi" / path).as_uri())

check_company_profiles()
print("OpenAPI, JSON Schemas and protocol examples validated")
