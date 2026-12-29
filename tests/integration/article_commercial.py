"""Verify Article kind, prices, preferred supplier and lead time against the running Master Data owner."""
from concurrent.futures import ThreadPoolExecutor
import json
from uuid import uuid4

from identity_fixture import ACTOR, ARTICLE_STEWARD_ACTOR, OTHER_ORGANIZATION, TENANT, token
from smoke import is_problem, request, wait_until_ready


def call(path, command=None, **options):
    payload = json.dumps(command).encode() if command is not None else None
    status, headers, result = request(path, payload, **options)
    return status, headers, result


def price(amount, per="1", unit="EA"):
    return {"amount": amount, "currency": "EUR", "per": {"value": per, "unit": unit}}


def register_article(name, **options):
    status, _, article = call("/v1/articles:register",
                              {"sku": f"MB-{uuid4().hex[:16].upper()}", "name": name}, **options)
    assert status == 201, (status, article)
    return article


def register_partner(roles, **options):
    status, _, partner = call("/v1/partners:register", {
        "code": f"MB-{uuid4().hex[:16].upper()}", "name": "Synthetic Drive Parts", "roles": roles,
    }, **options)
    assert status == 201, (status, partner)
    return partner["id"]


def next_number():
    """The next number of a series keeps its digits and reserves nothing."""
    series = f"NX-{uuid4().hex[:8].upper()}-"

    def proposed(prefix):
        return call(f"/v1/articles:next-sku?prefix={prefix}")

    assert proposed(series)[::2] == (200, {"sku": f"{series}001"})
    for sku in ("011", "009", "X-500", "012A"):
        assert call("/v1/articles:register", {"sku": series + sku, "name": "Synthetic plate"})[0] == 201
    for _ in range(2):
        assert proposed(series)[::2] == (200, {"sku": f"{series}012"})
    status, headers, taken = call("/v1/articles:register", {"sku": f"{series}011", "name": "Another plate"})
    assert status == 409 and taken["code"] == "sku_exists" and taken["detail"], taken
    assert headers["Content-Type"] == "application/problem+json"
    for wrong in ("nx-", "A" * 32, ".*"):
        assert proposed(wrong)[0] == 400, wrong


def without_purchase_price(location, path, stored, clerk):
    """Who may not see purchase prices gets the article without them, on every path, and can
    neither set, clear nor guess one; the rest of the article stays theirs to edit."""
    facts = {key: value for key, value in stored["commercial"].items() if key != "purchase_price"}
    seen = {**stored, "commercial": {**facts, "purchase_price_withheld": True}}
    by_sku = f"/v1/articles:find-by-sku?sku={stored['sku']}"
    for bearer in (token(subject="synthetic-reader"), clerk):
        assert call(location, bearer=bearer)[2] == seen
        assert call(by_sku, bearer=bearer)[2] == seen
    edit = {"kind": "bought_in_part", "sales_price": price("19.9"),
            "preferred_supplier": stored["commercial"]["preferred_supplier"]}
    revision = stored["revision"]
    breaks = [{"from": {"value": "10", "unit": "EA"}, "price": price("1")}]
    for named in ({"purchase_price": price("725", per="100")}, {"purchase_price_breaks": breaks}):
        status, headers, problem = call(path, {**edit, "expected_revision": revision, **named}, bearer=clerk)
        assert status == 403 and "master-data.purchase-price.read" in problem["detail"], problem
        assert headers["Content-Type"] == "application/problem+json"
    # Left out or sent empty, the stored price stays.
    for empty in ({}, {"purchase_price": None, "purchase_price_breaks": None}):
        status, _, edited = call(path, {**edit, "expected_revision": revision, **empty}, bearer=clerk)
        assert status == 200 and edited["commercial"]["purchase_price_withheld"] is True, edited
        assert "purchase_price" not in edited["commercial"], edited
        revision = edited["revision"]
        kept = call(location)[2]["commercial"]
        assert kept["purchase_price"] == stored["commercial"]["purchase_price"], kept
        assert kept["sales_price"] == price("19.9") and "purchase_price_withheld" not in kept, kept
    # A change the hidden price does not allow says so.
    status, _, problem = call(path, {"expected_revision": revision, "kind": "service"}, bearer=clerk)
    assert status == 422 and "purchase price" in problem["detail"], problem
    status, _, renamed = call(f"{location}/rename", {"expectedRevision": revision, "name": stored["name"] + " B"},
                              bearer=clerk)
    assert status == 200 and "purchase_price" not in renamed["commercial"], renamed
    # The assistant's tools and MCP know neither the column nor the sort key.
    tools = "/v1/assistant/tools"
    assert "purchase_price" not in json.dumps(call(tools, bearer=clerk)[2])
    for tool, arguments in (("article_prices", {"sku": stored["sku"], "quantity": 100}),
                            ("article_search", {"skus": [stored["sku"]]})):
        status, _, table = call(f"{tools}/{tool}", arguments, bearer=clerk)
        assert status == 200 and table["total"] == 1 and "purchase_price" not in json.dumps(table), table
    assert call(f"{tools}/article_search", {"sort": "purchase_price"}, bearer=clerk)[0] == 422
    assert call(f"{tools}/article_search", {"sort": "purchase_price"})[0] == 200
    # Back to what the rest of this test expects.
    status, _, back = call(path, {"expected_revision": renamed["revision"], "kind": "bought_in_part",
                                  "sales_price": stored["commercial"]["sales_price"]})
    assert status == 200 and "purchase_price" not in back["commercial"], back


def main():
    wait_until_ready()
    supplier = register_partner(["supplier"])
    customer = register_partner(["customer"])
    part = register_article("Synthetic linear guide")
    location = f"/v1/articles/{part['id']}"
    path = f"{location}/set-commercial"
    assert "commercial" not in part and call(location)[2] == part

    command = {
        "expected_revision": 1, "kind": "bought_in_part",
        "sales_price": price("18.9"), "purchase_price": price("725", per="100"),
        "preferred_supplier": {"partner_id": supplier, "lead_time_days": 14, "supplier_article_number": "LG-20/7"},
    }
    # Deny by default: no token, a reader, and a writer of another company cannot change it.
    assert call(path, command, bearer=None)[0] == 401
    assert call(path, command, bearer=token(subject="synthetic-reader"))[0] == 403
    merchant = token(subject="synthetic-foreign-article-merchant")
    foreign = {"bearer": merchant, "scope": (TENANT, OTHER_ORGANIZATION)}
    assert call(path, command, **foreign)[0] == 404
    assert call(location, **foreign)[0] == 404

    for invalid in (
        {"kind": "tool"}, {"tenant_id": str(uuid4())}, {"expected_revision": 0},
        {"sales_price": {**price("18.9"), "amount": 18.9}},
        {"sales_price": price("18.90")},
        {"sales_price": price("-1")},
        {"purchase_price": price("1", per="0")},
        {"purchase_price": {**price("1"), "currency": "XYZ"}},
        {"preferred_supplier": {"partner_id": supplier, "lead_time_days": 366}},
        {"preferred_supplier": {"partner_id": supplier}},
    ):
        status, headers, problem = call(path, {**command, **invalid})
        assert status in (400, 422), (invalid, status, problem)
        assert headers["Content-Type"] == "application/problem+json", invalid
    # The preferred supplier must be a supplier of this company.
    foreign_supplier = register_partner(["supplier"], **foreign)
    for partner_id in (customer, foreign_supplier, str(uuid4())):
        status, _, problem = call(path, {**command, "preferred_supplier": {
            "partner_id": partner_id, "lead_time_days": 3}})
        assert status == 422, (partner_id, status, problem)
    assert call(location)[2] == part

    # Two writers racing on the same revision cannot both commit.
    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(lambda _: call(path, command), range(2)))
    assert sorted(result[0] for result in results) == [200, 409]
    changed = next(result[2] for result in results if result[0] == 200)
    commercial = changed["commercial"]
    assert changed["revision"] == 2 and commercial["updated_by"] == ACTOR
    assert {key: commercial[key] for key in ("kind", "sales_price", "purchase_price", "preferred_supplier")} \
        == {key: value for key, value in command.items() if key != "expected_revision"}
    # The supplier's own number finds the article, exactly and only for this supplier.
    for query, found in ((f"preferred_supplier={supplier}", [part["sku"]]),
                         (f"preferred_supplier={supplier}&supplier_article_number=LG-20%2F7", [part["sku"]]),
                         (f"preferred_supplier={supplier}&supplier_article_number=LG-20", []),
                         (f"preferred_supplier={customer}&supplier_article_number=LG-20%2F7", [])):
        status, _, listed = call(f"/v1/articles?{query}")
        assert status == 200 and [item["sku"] for item in listed["items"]] == found, (query, listed)
    assert call("/v1/articles?supplier_article_number=LG-20%2F7")[0] == 400
    assert call(location)[2] == changed
    assert call(f"/v1/articles:find-by-sku?sku={part['sku']}")[2] == changed
    clerk = token(subject="synthetic-article-clerk")
    without_purchase_price(location, path, changed, clerk)
    next_number()
    changed = call(location)[2]

    # A spare part without a supplier; replacing the facts clears what is omitted.
    status, _, spare = call(path, {"expected_revision": changed["revision"], "kind": "spare_part",
                                   "sales_price": price("24")})
    assert status == 200, spare
    revision = spare["revision"]
    assert set(spare["commercial"]) == {"kind", "sales_price", "updated_at", "updated_by"}
    assert call(path, command)[0] == 409

    # A minimum stock in whole pieces: kept when a later write omits it, cleared by null, and
    # listed for the reorder proposal.
    status, _, minimum = call(path, {"expected_revision": revision, "kind": "spare_part",
                                     "minimum_stock": {"value": "20", "unit": "EA"}})
    assert status == 200 and minimum["commercial"]["minimum_stock"] == {"value": "20", "unit": "EA"}, minimum
    for wrong in ({"value": "0", "unit": "EA"}, {"value": "2.5", "unit": "EA"}, {"value": "3", "unit": "KG"}):
        status, _, problem = call(path, {"expected_revision": revision + 1, "kind": "spare_part", "minimum_stock": wrong})
        assert status in (400, 422), (wrong, status, problem)
    status, _, kept = call(path, {"expected_revision": revision + 1, "kind": "spare_part", "sales_price": price("24")})
    assert status == 200 and kept["commercial"]["minimum_stock"] == {"value": "20", "unit": "EA"}, kept
    status, _, listed = call(f"/v1/articles?minimum_stock=true&sku_prefix={part['sku']}")
    assert status == 200 and [item["sku"] for item in listed["items"]] == [part["sku"]], listed
    status, _, cleared = call(path, {"expected_revision": revision + 2, "kind": "spare_part", "minimum_stock": None})
    assert status == 200 and "minimum_stock" not in cleared["commercial"], cleared
    assert call(f"/v1/articles?minimum_stock=true&sku_prefix={part['sku']}")[2]["items"] == []

    def gaps():
        status, _, found = call("/v1/articles:gaps")
        assert status == 200 and all(len(gap["articles"]) == min(gap["count"], 50) for gap in found["items"]), found
        return {gap["missing"]: gap["count"] for gap in found["items"]}

    # A machine without prices; renaming keeps the facts. It misses a class and a sales price,
    # but no supplier.
    before = gaps()
    machine = register_article("Synthetic pick-and-place cell")
    machine_path = f"/v1/articles/{machine['id']}"
    status, _, machine = call(f"{machine_path}/set-commercial", {"expected_revision": 1, "kind": "machine"})
    assert status == 200 and machine["commercial"]["kind"] == "machine"
    assert gaps() == {**before, "class": before["class"] + 1, "sales_price": before["sales_price"] + 1}
    assert call("/v1/articles:gaps", bearer=None)[0] == 401
    status, _, renamed = call(f"{machine_path}/rename", {"name": "Synthetic pick cell", "expectedRevision": 2})
    assert status == 200 and renamed["commercial"] == machine["commercial"]

    # A service is sold per hour and never bought.
    service = register_article("Synthetic commissioning")
    service_path = f"/v1/articles/{service['id']}/set-commercial"
    # The sales text is a template read on its own; the Article does not carry it.
    text_path = f"{location}/sales-text"
    current = call(location)[2]
    status, _, empty = call(text_path)
    assert status == 200 and empty == {"article_id": part["id"], "revision": current["revision"]}, empty
    change = {"expected_revision": current["revision"], "text": " **Führung** \r\n\r\n\r\n- *geschliffen*"}
    assert call(text_path, change, method="PUT", bearer=token(subject="synthetic-reader"))[0] == 403
    assert call(text_path, change, method="PUT", **foreign)[0] == 404
    for wrong in ("<b>x</b>", "[x](https://example.org)", "x" * 2001, " "):
        assert call(text_path, {**change, "text": wrong}, method="PUT")[0] == 422, wrong
    status, _, saved = call(text_path, change, method="PUT")
    assert status == 200 and saved["text"] == "**Führung**\n\n- *geschliffen*", saved
    assert saved["revision"] == current["revision"] + 1 and saved["updated_by"], saved
    assert call(text_path)[2] == saved and call(text_path, change, method="PUT")[0] == 409
    assert "sales_text" not in call(location)[2]
    cleared = {"expected_revision": saved["revision"], "text": None}
    assert "text" not in call(text_path, cleared, method="PUT")[2]

    hourly = price("95", unit="H")
    for invalid in ({"sales_price": price("95")},
                    {"sales_price": hourly,
                     "preferred_supplier": {"partner_id": supplier, "lead_time_days": 1}}):
        status, _, problem = call(service_path, {"expected_revision": 1, "kind": "service", **invalid})
        assert status == 422 and is_problem(problem, 422), (status, problem)
    status, _, service = call(service_path, {"expected_revision": 1, "kind": "service", "sales_price": hourly})
    assert status == 200 and service["commercial"]["sales_price"] == hourly, service
    roles_path = f"/v1/articles/{service['id']}/unit-roles"
    assert call(roles_path, {"expected_revision": 0, "stock": {"unit": "EA"}})[0] == 422
    assert call(roles_path, {"expected_revision": 0, "stock": {"unit": "H", "increment": "0.25"}})[0] == 201

    # A flat-rate service keeps its unit LS and is priced per LS.
    status, _, flat = call("/v1/articles:register", {"sku": f"MB-{uuid4().hex[:16].upper()}",
                                                     "name": "Synthetic site survey", "units": {"stock": {"unit": "LS"}}})
    assert status == 201, (status, flat)
    flat_path = f"/v1/articles/{flat['id']}/set-commercial"
    status, _, problem = call(flat_path, {"expected_revision": 1, "kind": "service", "sales_price": hourly})
    assert status == 422 and is_problem(problem, 422), (status, problem)
    flat_rate = price("450", unit="LS")
    status, _, flat = call(flat_path, {"expected_revision": 1, "kind": "service", "sales_price": flat_rate})
    assert status == 200 and flat["commercial"]["sales_price"] == flat_rate, flat

    # Each company keeps its own facts for its own Articles and suppliers.
    own = register_article("Synthetic guide carriage", **foreign)
    status, _, own = call(f"/v1/articles/{own['id']}/set-commercial", {
        "expected_revision": 1, "kind": "bought_in_part",
        "preferred_supplier": {"partner_id": foreign_supplier, "lead_time_days": 0}}, **foreign)
    assert status == 200 and own["commercial"]["preferred_supplier"]["lead_time_days"] == 0, own
    assert call(f"/v1/articles/{own['id']}")[0] == 404
    assistant_tools(supplier, foreign)
    versions(foreign)
    merge()
    print("Master Data Article commercial checks passed")


def merge():
    """A merged duplicate becomes obsolete with the kept Article as its preferred replacement."""
    steward = token(subject="synthetic-article-steward")
    kept = register_article("Synthetic merge bearing", bearer=steward)
    duplicate = register_article("Synthetic merge bearing", bearer=steward)
    pair = {"duplicate_id": duplicate["id"], "kept_id": kept["id"]}
    assert call("/v1/articles:merge", pair)[0] == 403
    status, _, merged = call("/v1/articles:merge", pair, bearer=steward)
    assert status == 200 and merged["kept"]["code"] == kept["sku"] and not merged["replayed"], merged
    assert call("/v1/articles:merge", pair, bearer=steward)[2]["replayed"] is True
    status, _, management = call(f"/v1/articles/{duplicate['id']}/management", bearer=steward)
    assert status == 200 and management["lifecycle"] == "obsolete", management
    assert management["lifecycle_reason"] == f"Merged into {kept['sku']}", management
    status, _, relations = call(f"/v1/articles/{duplicate['id']}/substitutions", bearer=steward)
    assert status == 200 and relations["recommendation"]["article_id"] == kept["id"], relations
    back = {"duplicate_id": kept["id"], "kept_id": duplicate["id"]}
    assert call("/v1/articles:merge", back, bearer=steward)[0] == 422


def assistant_tools(supplier, foreign):
    """The assistant's typed tools answer tables in the caller's own scope."""
    tools = "/v1/assistant/tools"
    status, _, catalog = call(tools)
    assert status == 200, catalog
    assert [tool["name"] for tool in catalog["tools"]] == ["article_search", "article_prices"]
    assert all(tool["permission"] == "master-data.article.read" for tool in catalog["tools"])
    assert call(tools, bearer=None)[0] == 401
    assert call(tools, bearer=token(subject="synthetic-tenant-admin"))[2] == {"tools": []}

    motor, cheaper = (register_article(name) for name in ("Synthetic tool motor", "Synthetic motor"))
    for article, amount in ((motor, "48.5"), (cheaper, "39")):
        status, _, changed = call(f"/v1/articles/{article['id']}/set-commercial", {
            "expected_revision": 1, "kind": "bought_in_part", "sales_price": price(amount),
            "purchase_price": price("31.2"), "preferred_supplier": {
                "partner_id": supplier, "lead_time_days": 9, "supplier_article_number": "SDP-48"}})
        assert status == 200, changed
    skus = [motor["sku"], cheaper["sku"]]

    status, _, table = call(f"{tools}/article_prices", {"sku": motor["sku"].lower()})
    assert status == 200, table
    assert table["kind"] == "article" and table["total"] == 1
    assert table["query"] == {"tool": "article_prices", "arguments": {"sku": motor["sku"].lower()}}
    assert [column["key"] for column in table["columns"]][:2] == ["sku", "name"]
    assert table["rows"] == [{
        "sku": motor["sku"], "name": "Synthetic tool motor", "sales_price": price("48.5"), "sales_price_vat": "net",
        "purchase_price": price("31.2"), "supplier": "Synthetic Drive Parts",
        "supplier_article_number": "SDP-48", "lead_time_days": 9}]

    status, _, table = call(f"{tools}/article_search",
                            {"skus": skus, "sort": "sales_price", "limit": 1})
    assert status == 200 and table["total"] == 2, table
    assert [row["sku"] for row in table["rows"]] == [cheaper["sku"]]
    status, _, table = call(f"{tools}/article_search", {"limit": 3})
    assert status == 200 and len(table["rows"]) == 3 and table["total"] >= 3, table
    status, _, table = call(f"{tools}/article_search",
                            {"name_contains": "MOTOR", "kind": "bought_in_part", "skus": skus,
                             "sort": "sales_price", "direction": "desc", "limit": 1})
    assert status == 200 and table["total"] == 2 and table["rows"][0]["article_id"] == motor["id"], table
    for wrong in ({"direction": "down"}, {"text": ""}, {"limit": 51}, {"name_contains": " "}):
        assert call(f"{tools}/article_search", wrong)[0] == 422
    status, _, table = call(f"{tools}/article_search", {"text": "synthetic tool motor"})
    assert status == 200 and motor["sku"] in [row["sku"] for row in table["rows"]], table

    # Another company sees none of it; wrong arguments and unknown tools are refused.
    status, _, table = call(f"{tools}/article_prices", {"skus": skus}, **foreign)
    assert status == 200 and table["rows"] == [] and table["total"] == 0, table
    for wrong in ({"sku": motor["sku"], "price": 1}, {"skus": []}, {"sku": ""}, ["x"]):
        status, _, problem = call(f"{tools}/article_prices", wrong)
        assert status in (400, 422) and is_problem(problem, status), (wrong, status, problem)
    assert call(f"{tools}/article_prices", {"sku": "X"}, bearer=None)[0] == 401
    assert call(f"{tools}/delete_everything", {})[0] == 404


def versions(foreign):
    """Every Article starts at a released v1.0; one question decides minor or major."""
    steward = token(subject="synthetic-article-steward")

    def write(path, command):
        return call(path, command, bearer=steward)

    plate = register_article("Synthetic nozzle plate")
    assert plate["current_version"]["label"] == "v1.0", plate
    path = f"/v1/articles/{plate['id']}/versions"
    status, _, listed = call(path)
    assert status == 200 and [item["label"] for item in listed["items"]] == ["v1.0"], listed
    first = listed["items"][0]
    assert first["state"] == "released" and listed["current_version_id"] == first["id"]
    assert first["id"] == plate["current_version"]["id"]
    assert call(path, bearer=token(subject="synthetic-reader"))[0] == 200
    assert call(path, **foreign)[0] == 404
    assert call(path, {"reason": "Thicker"})[0] == 403

    drawing = {"document_id": str(uuid4()), "document_version": 2}
    for wrong in ({"reason": " "}, {"reason": "x", "files": [{**drawing, "document_version": 0}]},
                  {"reason": "x", "state": "released"}):
        status, _, problem = write(path, wrong)
        assert status in (400, 422) and is_problem(problem, status), (wrong, status, problem)
    status, _, draft = write(path, {"reason": "Plate 2 mm thicker", "files": [drawing]})
    assert status == 201 and draft["state"] == "draft" and draft["label"] is None, draft
    assert write(path, {"reason": "Second draft"})[0] == 409
    release = f"{path}/{draft['id']}/release"
    preparer = token(subject="synthetic-version-preparer")
    assert call(release, {"expected_revision": 1, "replaces_previous": True}, bearer=preparer)[0] == 403
    assert write(release, {"expected_revision": 2, "replaces_previous": True})[0] == 409
    status, _, minor = write(release, {"expected_revision": 1, "replaces_previous": True})
    assert status == 200 and minor["label"] == "v1.1" and minor["files"] == [drawing], minor
    assert minor["released_by"] == ARTICLE_STEWARD_ACTOR and minor["released_at"], minor
    assert write(release, {"expected_revision": 2, "replaces_previous": True})[0] == 409
    assert call(f"/v1/articles/{plate['id']}")[2]["current_version"]["label"] == "v1.1"

    status, _, draft = write(path, {"reason": "New hole pattern"})
    status, _, major = write(f"{path}/{draft['id']}/release", {"expected_revision": 1, "replaces_previous": False})
    assert status == 200 and (major["line"], major["order"], major["label"]) == (2, 0, "v2.0"), major
    status, _, listed = call(path)
    assert [item["label"] for item in listed["items"]] == ["v2.0", "v1.1", "v1.0"], listed
    assert listed["current_version_id"] == major["id"]
    files = f"{path}/{first['id']}/files"
    status, _, first = write(files, {"expected_revision": 1, "files": [drawing]})
    assert status == 200 and first["files"] == [drawing] and first["revision"] == 2, first
    assert write(files, {"expected_revision": 1, "files": []})[0] == 409

    def lifecycle(item):
        return f"{path}/{item['id']}/change-lifecycle"

    spare = {"expected_revision": major["revision"], "state": "spare_parts_only",
             "reason": "Keep for installed machines"}
    retire = {**spare, "state": "discontinued", "reason": "Replacement approved"}
    assert call(lifecycle(major), spare, bearer=preparer)[0] == 403
    assert call(lifecycle(major), spare, bearer=steward, scope=(TENANT, OTHER_ORGANIZATION))[0] == 404
    assert write(lifecycle(major), retire)[0] == 409
    assert write(lifecycle(major), {**spare, "reason": " "})[0] == 422
    assert write(lifecycle(major), {**spare, "changed_by": ACTOR})[0] in (400, 422)
    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(lambda _: write(lifecycle(major), spare), range(2)))
    assert sorted(result[0] for result in results) == [200, 409], results
    changed = next(item for status, _, item in results if status == 200)
    article_path = f"/v1/articles/{plate['id']}"
    assert call(article_path)[2]["current_version"]["state"] == "spare_parts_only"
    assert write(lifecycle(major), retire)[0] == 409
    status, _, retired = write(lifecycle(major), {**retire, "expected_revision": changed["revision"]})
    assert status == 200 and retired["changes"][:1] == changed["changes"]
    assert [(entry["state"], entry["reason"], entry["changed_by"]) for entry in retired["changes"]] == [
        (command["state"], command["reason"], ARTICLE_STEWARD_ACTOR) for command in (spare, retire)]
    assert write(lifecycle(major), {**spare, "expected_revision": retired["revision"]})[0] == 409
    assert call(path)[2]["current_version_id"] == major["id"]
    assert call(article_path)[2]["current_version"]["state"] == "discontinued"
    status, _, draft = write(path, {"reason": "New plate"})
    assert write(lifecycle(draft), {**spare, "expected_revision": 1})[0] == 409
    status, _, newer = write(f"{path}/{draft['id']}/release", {"expected_revision": 1, "replaces_previous": True})
    assert status == 200 and newer["label"] == "v2.1"
    assert write(lifecycle(first), {**spare, "expected_revision": first["revision"]})[0] == 200
    current = call(article_path)[2]["current_version"]
    assert current["id"] == newer["id"] and current["state"] == "released"


if __name__ == "__main__":
    main()
