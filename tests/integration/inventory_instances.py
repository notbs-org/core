"""Find delivered units by exact serial number through real HTTP, JWT and MongoDB."""
from http.client import HTTPConnection
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.parse import urlencode
from uuid import uuid4

import identity_fixture as identity
from inventory_stock_threshold import inventory_http


def call(port, expected, method, path, body=None, *, subject="synthetic-service-technician",
         organization=identity.ORGANIZATION):
    headers = {"X-Nabs-Tenant": identity.TENANT, "X-Nabs-Organization": organization,
               "Content-Type": "application/json", "Authorization": "Bearer " + identity.token(subject=subject)}
    conn = HTTPConnection("127.0.0.1", port, timeout=8)
    try:
        target = path if path.startswith("/") else "/v1/inventory/" + path
        conn.request(method, target, json.dumps(body) if body is not None else None, headers)
        response = conn.getresponse()
        data = response.read()
        assert response.status == expected, (method, path, body, response.status, data)
        return json.loads(data) if expected in (200, 201) else None
    finally:
        conn.close()


def prove_details(port, machine, cabinet, drive, drive_v1):
    """A part gets its number and details later, a unit its own; both are found by typing them."""
    path, one = f"instances/{machine}/changes", {"value": "1", "unit": "EA"}
    inside = dict(article_id=drive, version_id=drive_v1, quantity=one, serial_number="DRV-17")
    old = dict(article_id=cabinet, version_id=cabinet, quantity=one, serial_number="CAB-1", components=[inside])
    new = {**old, "components": [{**inside, "details": [{"name": "Firmware", "value": "3.2.1"}, {"name": "On loan"}]}]}
    revision = call(port, 200, "GET", path)["revision"]
    note = {"command_id": str(uuid4()), "expected_revision": revision, "kind": "details", "reason": "Drive: Firmware 3.2.1",
            "performed_on": "2026-12-20", "removed": [old], "installed": [new],
            "details": [{"name": "Software", "value": "2.4"}]}
    call(port, 422, "POST", path, {**note, "details": [{"name": "A"}, {"name": "a"}]})
    call(port, 201, "POST", path, note)
    history = call(port, 200, "GET", path)
    assert history["current_components"] == [new] and history["delivered_components"] == [old], history
    assert history["details"] == note["details"], history
    for text, found_by in (("drv-1", "DRV-17"), ("cab-1", "CAB-1"), ("3.2", "Firmware: 3.2.1"), ("on lo", "On loan"),
                           ("software", "Software: 2.4")):
        rows = find(port, 200, {"query": text})["items"]
        assert [(row["instance_id"], row["found_by"]) for row in rows] == [(machine, found_by)], (text, rows)
    assert find(port, 200, {"query": "nothing"})["items"] == []
    assert "found_by" not in find(port, 200, {"query": "nm-ma"})["items"][0]


def find(port, expected, query, **who):
    return call(port, expected, "GET", "instances?" + urlencode(query), **who)


def prove_service_cases(port, machine, customer):
    """A case is opened for a delivered unit, taken on, and done by recording the work on it."""
    facts = {"problem": "Belt stops after ten minutes", "contact": "Kim Example", "due_on": "2027-01-15"}
    opened = {"id": str(uuid4()), "instance_id": machine, **facts}
    case = call(port, 201, "POST", "service-cases", opened)
    assert (case["state"], case["serial_number"], case["customer_id"], case["revision"]) == (
        "open", "SN-2026-001", customer, 1), case
    assert call(port, 200, "POST", "service-cases", opened) == case, "a retry opens no second case"
    call(port, 409, "POST", "service-cases", {**opened, "problem": "Something else"})
    call(port, 404, "POST", "service-cases", {**opened, "id": str(uuid4()), "instance_id": str(uuid4())})
    path = "service-cases/" + case["id"]
    assert call(port, 200, "GET", path) == case
    taken = call(port, 200, "PUT", path, {"expected_revision": 1, "state": "in_work", "assignee": "Lars", **facts})
    assert (taken["state"], taken["assignee"], taken["revision"]) == ("in_work", "Lars", 2), taken
    call(port, 409, "PUT", path, {"expected_revision": 1, "state": "open", **facts})
    assert [row["open_cases"] for row in find(port, 200, {"customer_id": customer})["items"]] == [1]
    assert call(port, 200, "GET", "instances/" + machine)["open_cases"] == 1
    for query, count in ((f"instance_id={machine}", 1), ("state=open", 1), ("state=done", 0),
                         (f"number={case['number']}", 1), (f"customer_id={uuid4()}", 0)):
        assert len(call(port, 200, "GET", "service-cases?" + query)["items"]) == count, query
    work = {"command_id": str(uuid4()), "expected_revision": 0, "kind": "repair", "case_id": case["id"],
            "performed_on": "2026-12-20", "reason": "Belt tensioned"}
    call(port, 201, "POST", f"instances/{machine}/changes", work)
    done = call(port, 200, "GET", path)
    assert (done["state"], done["work_revision"]) == ("done", 1), done
    table = call(port, 200, "POST", "/v1/assistant/tools/service_cases", {"number": case["number"]})
    row = table["rows"][0]
    assert (row["state"], row["work"], row["done_on"]) == ("done", "Belt tensioned", "2026-12-20"), row
    call(port, 409, "POST", f"instances/{machine}/changes",
         {**work, "command_id": str(uuid4()), "expected_revision": 1})
    call(port, 409, "PUT", path, {"expected_revision": done["revision"], "state": "open", **facts})
    assert find(port, 200, {"customer_id": customer})["items"][0]["open_cases"] == 0
    call(port, 403, "GET", "service-cases", subject="synthetic-planning-reader")
    call(port, 204, "GET", f"instances/{machine}/document-attach-check")


def prove_warranty(port, machine, legacy):
    """Only an acceptance closes a commissioning case; the warranty runs from it, unless agreed."""
    def states():
        return {row["instance_id"]: row for row in find(port, 200, {})["items"]}

    def listed(state):
        found = find(port, 200, {"state": state})
        assert found["total"] == len(found["items"]), found
        return [row["instance_id"] for row in found["items"]]
    settings = "service-settings"
    assert call(port, 200, "GET", settings) == {"revision": 0}
    assert "state" not in states()[legacy], "nothing is known without months"
    call(port, 422, "PUT", settings, {"expected_revision": 0, "warranty_months": 0})
    saved = call(port, 200, "PUT", settings, {"expected_revision": 0, "warranty_months": 120})
    assert (saved["revision"], saved["warranty_months"]) == (1, 120), saved
    call(port, 409, "PUT", settings, {"expected_revision": 0, "warranty_months": 12})
    assert states()[legacy]["warranty_until"] == "2036-11-01"
    opened = {"id": str(uuid4()), "instance_id": machine, "kind": "commissioning", "problem": "Commission the machine",
              "due_on": "2026-12-01"}
    case = call(port, 201, "POST", "service-cases", opened)
    assert case["kind"] == "commissioning", case
    later = call(port, 201, "POST", "service-cases",
                 {"id": str(uuid4()), "instance_id": legacy, "problem": "No date yet"})
    due = call(port, 200, "GET", "service-cases?state=open&order=due")["items"]
    assert [item["id"] for item in due] == [case["id"], later["id"]], due
    call(port, 400, "GET", f"service-cases?order=due&after={case['number']}")
    row = states()[machine]
    assert row["state"] == "commissioning" and "warranty_until" not in row, row
    assert (listed("commissioning"), listed("in_warranty"), listed("warranty_over")) == ([machine], [legacy], [])
    visit = {"command_id": str(uuid4()), "expected_revision": 1, "kind": "inspection", "case_id": case["id"],
             "performed_on": "2026-12-10", "reason": "Run stopped, not accepted"}
    call(port, 409, "POST", f"instances/{machine}/changes", visit)
    assert states()[machine]["state"] == "commissioning", "work alone is no acceptance"
    call(port, 201, "POST", f"instances/{machine}/changes",
         {**visit, "kind": "commissioning", "accepted": True, "reason": "Accepted"})
    row = states()[machine]
    assert (row["state"], row["accepted_on"], row["warranty_until"], row["warranty_agreed"]) == (
        "in_warranty", "2026-12-10", "2036-12-10", False), row
    warranty = f"instances/{legacy}/warranty"
    call(port, 422, "PUT", warranty, {"warranty_until": "10.12.2026"})
    call(port, 404, "PUT", f"instances/{uuid4()}/warranty", {"warranty_until": None})
    agreed = call(port, 200, "PUT", warranty, {"warranty_until": "2026-11-30"})
    assert (agreed["warranty_until"], agreed["warranty_agreed"]) == ("2026-11-30", True), agreed
    assert (listed("in_warranty"), listed("warranty_over")) == ([machine], [legacy])
    table = call(port, 200, "POST", "/v1/assistant/tools/delivered_instances", {"state": "warranty_over"})
    assert [r["instance_id"] for r in table["rows"]] == [legacy], table
    call(port, 200, "PUT", warranty, {"warranty_until": None})
    assert states()[legacy]["state"] == "in_warranty"
    find(port, 400, {"state": "in_warranty", "serial_number": "SN-2026-001"})


def prove_maintenance(port, machine, customer):
    """An interval counts from the acceptance, then from the last maintenance; other work does not move it."""
    unit, path = "instances/" + machine, f"instances/{machine}/maintenance"
    assert "maintenance" not in call(port, 200, "GET", unit)
    assert call(port, 200, "PUT", path, {"every_months": 3}) == {"every_months": 3, "due_on": "2027-03-10"}
    assert call(port, 200, "PUT", path, {"every_months": 2}) == {"every_months": 2, "due_on": "2027-02-10"}
    assert call(port, 200, "GET", "maintenance?due_by=2027-02-09") == {"items": [], "total": 0}
    assert call(port, 200, "GET", "maintenance?due_by=2027-02-10") == {"total": 1, "items": [
        {"instance_id": machine, "serial_number": "SN-2026-001", "sku": "NM-MACHINE",
         "customer_id": customer, "every_months": 2, "due_on": "2027-02-10"}]}
    # The end of a shorter month: two months after 31 December is 28 February.
    revision = call(port, 200, "GET", unit + "/changes")["revision"]
    for step, (kind, day) in enumerate((("maintenance", "2025-12-31"), ("inspection", "2026-01-05"))):
        call(port, 201, "POST", unit + "/changes", {
            "command_id": str(uuid4()), "expected_revision": revision + step, "kind": kind,
            "performed_on": day, "reason": "Regular visit"})
    assert call(port, 200, "GET", unit)["maintenance"] == {"every_months": 2, "due_on": "2026-02-28"}
    for months in (0, 121):
        call(port, 422, "PUT", path, {"every_months": months})
    call(port, 404, "PUT", f"instances/{uuid4()}/maintenance", {"every_months": 12})
    call(port, 400, "GET", "maintenance?due_by=tomorrow")
    call(port, 403, "GET", "maintenance?due_by=2027-02-01", subject="synthetic-planning-reader")
    call(port, 403, "PUT", path, {"every_months": 12}, subject="synthetic-planning-reader")
    for _ in range(2):
        call(port, 204, "DELETE", path)
    assert "maintenance" not in call(port, 200, "GET", unit)


def prove_building(port, mongo, db):
    """A unit has its file while it is built. An assembly built beforehand is tied to it when it goes
    in, only in a version that fits and in one unit at a time, and brings what is kept about it."""
    scope = dict(tenantId=identity.TENANT, organizationId=identity.ORGANIZATION)
    sales, order, line, drives = (str(uuid4()) for _ in range(4))
    versions = {label: str(uuid4()) for label in ("v1.0", "v1.1", "v1.2", "v2.0")}

    def version(label):
        return dict(articleId=drives, versionId=versions[label], label=label)
    stock = scope | dict(warehouseId=str(uuid4()), catalogSku="NM-DRIVES")
    mongo(db + f"""const now = new Date();
        dbi.reservations.insertOne({{_id: {json.dumps(scope | dict(orderId=sales, lineId=line))},
            stock: {json.dumps(stock)}, offeredVersion: {json.dumps(version("v1.1"))}, assemblyOrderId: "{order}",
            requested: NumberInt(1), reserved: NumberInt(0), outstanding: NumberInt(1)}});
        dbi.assembly_orders.insertOne({{_id: {json.dumps(scope | dict(assemblyOrderId=order))},
            schemaVersion: NumberInt(1), salesOrderId: "{sales}", lineId: "{uuid4()}", sku: "NM-PRESS",
            productRevision: null, quantity: NumberInt(2), completed: NumberInt(0), completions: [],
            actorId: "{uuid4()}", createdAt: now, components: [{{lineId: "{line}", sku: "NM-DRIVES",
                productRevision: null, articleVersion: {json.dumps(version("v1.1"))}, perUnit: NumberInt(1)}}]}});""")

    def unit(sku, serial, assembly, label=None):
        id = str(uuid4())
        document = dict(_id=scope | dict(sku=sku, serialNumber=serial), instanceId=id, salesOrderId=sales,
                        lineId=line, assemblyOrderId=assembly)
        dates = "startedAt: new Date()"
        if label:
            document["articleVersion"] = version(label)
            dates += ", builtAt: new Date()"
        mongo(db + f"dbi.shipped_serial_numbers.insertOne(Object.assign({json.dumps(document)}, {{{dates}}}));")
        return id
    press, second = unit("NM-PRESS", "PRESS-1", order), unit("NM-PRESS", "PRESS-2", order)
    fits, old, other = (unit("NM-DRIVES", f"DRIVES-{label}", str(uuid4()), label) for label in ("v1.2", "v1.0", "v2.0"))

    def part(id, label):
        return dict(article_id=drives, version_id=versions[label], quantity={"value": "1", "unit": "EA"}, instance_id=id)

    def record(target, expected, revision=0, **fields):
        return call(port, expected, "POST", f"instances/{target}/changes",
                    {"command_id": str(uuid4()), "expected_revision": revision, "kind": "assembly", "reason": "Built in"} | fields)

    def refused(target, reason, **fields):
        conn = HTTPConnection("127.0.0.1", port, timeout=8)
        conn.request("POST", f"/v1/inventory/instances/{target}/changes",
                     json.dumps({"command_id": str(uuid4()), "expected_revision": 0, "kind": "assembly", "reason": "Built in"} | fields),
                     {"X-Nabs-Tenant": identity.TENANT, "X-Nabs-Organization": identity.ORGANIZATION,
                      "Content-Type": "application/json",
                      "Authorization": "Bearer " + identity.token(subject="synthetic-service-technician")})
        response = conn.getresponse()
        problem = json.loads(response.read())
        conn.close()
        assert response.status == 409 and problem["type"].endswith("/" + reason), problem

    def row(id):
        return call(port, 200, "GET", "instances/" + id)
    assert press not in [item["instance_id"] for item in find(port, 200, {})["items"]]
    house = {item["instance_id"]: item["state"] for item in find(port, 200, {"state": "in_house"})["items"]}
    call(port, 404, "PUT", f"instances/{press}/maintenance", {"every_months": 12})
    assert house == {press: "building", second: "building", fits: "in_house", old: "in_house", other: "in_house"}, house
    for id, label in ((old, "v1.0"), (other, "v2.0")):
        refused(press, "inventory-version-does-not-fit", installed=[part(id, label)])
    record(press, 201, installed=[part(fits, "v1.2")])
    refused(second, "inventory-unit-installed-elsewhere", installed=[part(fits, "v1.2")])
    mongo(db + f"""dbi.shipped_serial_numbers.updateOne({{instanceId: "{press}"}},
        {{$set: {{articleVersion: {json.dumps(version("v1.1"))}}}}});""")
    refused(fits, "inventory-unit-inside-itself", installed=[part(press, "v1.1")])
    inside = row(fits)
    assert (inside["state"], inside["installed_in"], inside["installed_in_id"]) == ("installed", "PRESS-1", press), inside
    # What people note on the assembly shows in the machine, and searching for it leads there.
    record(fits, 201, kind="details", reason="Firmware", details=[{"name": "Firmware", "value": "7.4"}])
    history = call(port, 200, "GET", f"instances/{press}/changes")
    assert history["delivered_components"] == [] and history["current_components"] == [part(fits, "v1.2")], history
    [drive_unit] = history["units"]
    assert (drive_unit["serial_number"], drive_unit["version"], drive_unit["details"]) == (
        "DRIVES-v1.2", "v1.2", [{"name": "Firmware", "value": "7.4"}]), drive_unit
    [found] = find(port, 200, {"query": "7.4"})["items"]
    assert (found["instance_id"], found["installed_in"]) == (fits, "PRESS-1"), found
    table = call(port, 200, "POST", "/v1/assistant/tools/instance_components", {"serial_number": "PRESS-1"})
    assert [(r["serial_number"], r["state"]) for r in table["rows"]] == [("DRIVES-v1.2", "in it now")], table
    record(press, 201, revision=1, reason="Taken out again", removed=[part(fits, "v1.2")])
    assert row(fits)["state"] == "in_house"
    record(second, 201, installed=[part(fits, "v1.2")])


def prove_tools(port, mongo, db):
    """A tool goes to somebody and comes back in one step; off the list it keeps its file."""
    drill, wrench = (str(uuid4()) for _ in range(2))
    for id, serial in ((drill, "DRILL-1"), (wrench, "WRENCH-1")):
        key = dict(tenantId=identity.TENANT, organizationId=identity.ORGANIZATION, sku="NM-TOOL", serialNumber=serial)
        mongo(db + f"""dbi.shipped_serial_numbers.insertOne(Object.assign(
            {json.dumps(dict(_id=key, instanceId=id, tool={}))}, {{startedAt: new Date()}}));""")

    def tools():
        return [(row["instance_id"], row.get("holder")) for row in find(port, 200, {"state": "tool"})["items"]]
    assert tools() == [(wrench, None), (drill, None)]
    assert not {drill, wrench} & {row["instance_id"] for row in find(port, 200, {"state": "in_house"})["items"]}
    holder = f"tools/{drill}/holder"
    out = call(port, 200, "PUT", holder, {"holder": "Kim Example"})
    assert (out["state"], out["holder"]) == ("tool", "Kim Example") and out["held_since"], out
    assert "sales_order_id" not in out, out
    assert tools() == [(drill, "Kim Example"), (wrench, None)], "what is out comes first"
    call(port, 422, "PUT", holder, {"holder": " "})
    call(port, 404, "PUT", f"tools/{uuid4()}/holder", {"holder": None})
    call(port, 403, "PUT", holder, {"holder": None}, subject="synthetic-planning-reader")
    back = call(port, 200, "PUT", holder, {"holder": None})
    assert "holder" not in back and "held_since" not in back, back
    gone = call(port, 200, "DELETE", f"tools/{drill}")
    assert gone["state"] == "in_house" and tools() == [(wrench, None)], gone
    call(port, 404, "DELETE", f"tools/{drill}")


def prove_instances(inventory, env, mongo, db):
    machine, legacy = str(uuid4()), str(uuid4())
    article, version, customer = str(uuid4()), str(uuid4()), str(uuid4())
    shipment, order = str(uuid4()), str(uuid4())
    cabinet, drive, drive_v1, drive_v2 = (str(uuid4()) for _ in range(4))
    one = {"value": "1", "unit": "EA"}

    def unit(sku, organization=identity.ORGANIZATION, **fields):
        key = dict(tenantId=identity.TENANT, organizationId=organization, sku=sku,
                   serialNumber="SN-2026-001")
        document = dict(_id=key, shipmentId=shipment, salesOrderId=order, lineId=str(uuid4()),
                        shippedBy=str(uuid4())) | fields
        stamp = 'new Date("2026-12-01T10:00:00Z")' if sku == "NM-MACHINE" else 'new Date("2026-11-01T10:00:00Z")'
        mongo(db + f"dbi.shipped_serial_numbers.insertOne(Object.assign({json.dumps(document)},"
                   f"{{shippedAt:{stamp}}}));")

    # The machine holds a numbered cabinet with a drive v1 inside; the spindle holds drive v2 directly.
    unit("NM-MACHINE", instanceId=machine, customerId=customer,
         articleVersion=dict(articleId=article, versionId=version, label="v1.1"),
         components=[dict(article_id=cabinet, version_id=cabinet, quantity=one, serial_number="CAB-1",
                          components=[dict(article_id=drive, version_id=drive_v1, quantity=one,
                                           serial_number="DRV-17")])])
    unit("NM-SPINDLE", instanceId=legacy,
         components=[dict(article_id=drive, version_id=drive_v2, quantity=one)])
    unit("NM-OLD")  # Shipped before delivery records: no unit to show.
    unit("NM-MACHINE", organization=identity.OTHER_ORGANIZATION, instanceId=str(uuid4()))

    with TemporaryDirectory() as directory:
        identity.DIRECTORY = Path(directory) / "identity"
        identity.KEY = identity.DIRECTORY / "issuer-test.key"
        identity.AUDIENCE = "nabs-inventory-instances-test"
        identity.initialize()
        env = env | {
            "NABS_IDENTITY_POLICY": str(identity.DIRECTORY / "identity-policy.json"),
            "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
        }
        with inventory_http(inventory, env) as port:
            found = find(port, 200, {"serial_number": "SN-2026-001"})["items"]
            assert found == [
                {"serial_number": "SN-2026-001", "sku": "NM-MACHINE", "instance_id": machine,
                 "shipment_id": shipment, "sales_order_id": order,
                 "shipped_at": "2026-12-01T10:00:00Z", "customer_id": customer,
                 "article_id": article, "version_id": version, "version": "v1.1", "open_cases": 0},
                {"serial_number": "SN-2026-001", "sku": "NM-SPINDLE", "instance_id": legacy,
                 "shipment_id": shipment, "sales_order_id": order,
                 "shipped_at": "2026-11-01T10:00:00Z", "open_cases": 0},
            ], found
            only = find(port, 200, {"serial_number": "SN-2026-001", "sku": "NM-SPINDLE"})["items"]
            assert [item["instance_id"] for item in only] == [legacy]
            assert find(port, 200, {"serial_number": "SN-2026-00"})["items"] == []
            for query in ({"serial_number": ""}, {"serial_number": " SN-2026-001"},
                          {"serial_number": "x" * 65}, {"serial_number": "SN", "sku": "lower"},
                          {"serial_number": "SN", "limit": "5"}):
                find(port, 400, query)
            # Without a filter all delivered units, the newest first; typing the start finds them too.
            for query in ({}, {"query": "sn-2026"}):
                assert [item["instance_id"] for item in find(port, 200, query)["items"]] == [machine, legacy]
            assert [item["instance_id"] for item in find(port, 200, {"query": "nm-sp"})["items"]] == [legacy]
            assert [item["instance_id"] for item in find(port, 200, {"offset": "1"})["items"]] == [legacy]
            # Where-used: directly and inside a numbered part, by article and by version.
            def used(**query):
                body = find(port, 200, query)
                assert body["total"] == len(body["items"]), body
                return [item["instance_id"] for item in body["items"]]
            assert used(contains_article_id=drive) == [machine, legacy]
            assert used(contains_article_id=drive, contains_version_id=drive_v1) == [machine]
            assert used(contains_version_id=drive_v2, current="true") == [legacy]
            assert used(contains_article_id=cabinet, sku="NM-SPINDLE") == []
            assert used(contains_article_id=str(uuid4())) == []
            for query in ({"serial_number": "SN-2026-001", "contains_article_id": drive},
                          {"serial_number": "SN-2026-001", "current": "true"},
                          {"contains_article_id": drive.upper()}, {"contains_article_id": drive, "current": "1x"}):
                find(port, 400, query)
            prove_service_cases(port, machine, customer)
            prove_warranty(port, machine, legacy)
            prove_details(port, machine, cabinet, drive, drive_v1)
            prove_building(port, mongo, db)
            prove_maintenance(port, machine, customer)
            prove_tools(port, mongo, db)
            find(port, 403, {"serial_number": "SN-2026-001"}, subject="synthetic-planning-reader")
            find(port, 403, {"serial_number": "SN-2026-001"}, organization=identity.OTHER_ORGANIZATION)
    print("Delivered unit lookup by serial number, where-used, SKU, scope and missing evidence passed")
