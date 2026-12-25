"""Correct counted stock and set opening stock, one by one or from a spreadsheet, through scoped
HTTP on the Inventory replica set."""
from http.client import HTTPConnection
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from uuid import UUID, uuid4, uuid5

import identity_fixture as identity
from inventory_stock_threshold import inventory_http
from inventory_warehouses import request

READ = "inventory.reservation.read"
CORRECT = "inventory.stock-correction.write"
# A file's storage locations: put goods away, create the missing ones, read what lies there.
SHELVE = ["inventory.warehouse-stock.place", "inventory.warehouse.write", "inventory.warehouse-stock.read"]


def each(value):
    return {"value": str(value), "unit": "EA"}


def prove_stock_corrections(inventory, env, mongo, db):
    # The warehouse a company has without creating one.
    warehouse = str(uuid5(UUID(identity.ORGANIZATION), f"first-warehouse:{identity.TENANT}"))
    scope = dict(tenantId=identity.TENANT, organizationId=identity.ORGANIZATION)
    stock = dict(scope, warehouseId=warehouse, catalogSku="CORR-1", productRevision="A", unit="EA")
    due_first, due_later = str(uuid4()), str(uuid4())
    first_line, later_line = str(uuid4()), str(uuid4())
    # The other proofs wrote warehouses of their own to this disposable database.
    mongo(db + """dbi.warehouse_layouts.deleteMany({});""")
    # Seven on hand: two free, three reserved for the order due first, two for the later one,
    # which still waits for two more.
    mongo(db + f"""
        dbi.balances.insertOne({{_id:{json.dumps(stock)}, available:NumberInt(2), expected:NumberInt(0),
                                onHand:NumberInt(7), schemaVersion:NumberInt(1)}});
        for (const [order, line, requested, reserved, date] of {json.dumps([
            [due_first, first_line, 3, 3, "2030-02-01"], [due_later, later_line, 4, 2, "2030-03-01"]])}) {{
            dbi.reservations.insertOne({{_id:{{...{json.dumps(scope)}, orderId:order, lineId:line}},
                stock:{json.dumps(stock)}, requested:NumberInt(requested), reserved:NumberInt(reserved),
                outstanding:NumberInt(requested - reserved), schemaVersion:NumberInt(1), createdAt:new Date(),
                actor:"inventory.sales-order", sourceEventId:"{uuid4()}", salesRevision:NumberInt(1)}});
            dbi.sales_orders.insertOne({{_id:{{...{json.dumps(scope)}, orderId:order}}, deliveryDate:date}});
        }}
    """)

    def state():
        return mongo(db + """print(EJSON.stringify(["balances", "reservations", "stock_corrections"].map(
            name => dbi[name].find().sort({_id:1}).toArray()), {relaxed:false}));""")

    def held(line):
        row = mongo(db + f'print(EJSON.stringify(dbi.reservations.findOne({{"_id.lineId":"{line}"}})))')
        row = json.loads(row)
        return row["reserved"], row["outstanding"]

    with TemporaryDirectory() as directory:
        identity.DIRECTORY = Path(directory) / "identity"
        identity.KEY = identity.DIRECTORY / "issuer-test.key"
        identity.AUDIENCE = "nabs-inventory-stock-correction-test"
        identity.initialize()
        policy_path = identity.DIRECTORY / "identity-policy.json"
        policy = json.loads(policy_path.read_text())
        for subject, permissions in (("synthetic-writer", [READ, CORRECT, *SHELVE]), ("synthetic-reader", [READ])):
            policy["principals"][subject] = {"actor_id": str(uuid4()), "grants": [
                {"tenant_id": identity.TENANT, "organization_id": identity.ORGANIZATION,
                 "permissions": permissions}]}
        policy_path.write_text(json.dumps(policy))
        env = env | {
            "NABS_IDENTITY_POLICY": str(policy_path),
            "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
            "INVENTORY_TENANT_ID": identity.TENANT,
            "INVENTORY_ORGANIZATION_ID": identity.ORGANIZATION,
            "INVENTORY_WAREHOUSE_ID": warehouse,
        }
        with inventory_http(inventory, env) as port:
            def correct(counted, status, *, expected=None, command_id=None, sku="CORR-1", **options):
                body = {"command_id": command_id or str(uuid4()), "sku": sku, "product_revision": "A",
                        "counted": each(counted), "reason": "Counted on the shelf"}
                if expected is not None:
                    body["expected"] = each(expected)
                return request(port, "/stock-corrections", status, method="POST", body=body, **options)[1]

            before = state()
            # "We only have one left": the preview names the orders that lose reserved pieces,
            # the one due last first. It writes nothing.
            preview = request(port, "/stock-corrections/preview?sku=CORR-1&product_revision=A&counted=1", 200,
                              subject="synthetic-reader")[1]
            assert (preview["expected"], preview["counted"], preview["difference"], preview["available"]) == (
                each(7), each(1), each(-6), each(0)), preview
            assert preview["warehouse_id"] == warehouse and preview["allocations"] == []
            assert [(row["sales_order_id"], row["quantity"], row["delivery_date"]) for row in preview["withdrawals"]] == [
                (due_later, each(2), "2030-03-01"), (due_first, each(2), "2030-02-01")]
            for query in ("sku=CORR-1&counted=-1", "sku=CORR-1&counted=1.5", "sku=bad%20sku&counted=1", "sku=CORR-1"):
                request(port, "/stock-corrections/preview?" + query, 400)
            request(port, "/stock-corrections/preview?sku=CORR-1&counted=1", 401, subject=None)
            correct(5, 401, subject=None)
            correct(5, 403, subject="synthetic-reader")
            correct(5, 403, organization=identity.OTHER_ORGANIZATION)
            # The stock moved since the person looked: refused rather than booked silently.
            correct(5, 409, expected=6)
            assert state() == before, "Previews and refused corrections changed Inventory state"

            # Two pieces broke: free stock covers them; no order loses anything.
            command_id = str(uuid4())
            broken = correct(5, 201, expected=7, command_id=command_id)
            assert (broken["difference"], broken["available"], broken["allocations"], broken["withdrawals"]) == (
                each(-2), each(0), [], []), broken
            assert broken["reason"] == "Counted on the shelf" and broken["sku"] == "CORR-1"
            assert correct(5, 200, expected=7, command_id=command_id) == broken
            correct(4, 409, expected=7, command_id=command_id)
            correct(5, 422)

            # One more is missing: the order due last gives one reserved piece back and waits again.
            lost = correct(4, 201)
            assert [(row["sales_order_id"], row["line_id"], row["quantity"]) for row in lost["withdrawals"]] == [
                (due_later, later_line, each(1))], lost
            assert held(first_line) == (3, 0) and held(later_line) == (1, 3)

            # Five found: the waiting order gets three, two stay free.
            found = correct(9, 201)
            assert (found["expected"], found["difference"], found["available"]) == (each(4), each(5), each(2))
            assert [(row["sales_order_id"], row["quantity"]) for row in found["allocations"]] == [
                (due_later, each(3))], found
            assert held(later_line) == (4, 0)

            # Opening stock: the first count of an article nobody kept yet.
            opening = correct(12, 201, sku="CORR-NEW")
            assert (opening["expected"], opening["difference"], opening["available"]) == (
                each(0), each(12), each(12)), opening
            new_stock = dict(stock, catalogSku="CORR-NEW")
            assert mongo(db + f'print(dbi.balances.findOne({{_id:{json.dumps(new_stock)}}}).onHand)') == "12"

            listed = request(port, "/stock-corrections?sku=CORR-1", 200, subject="synthetic-reader")[1]["items"]
            assert [row["correction_id"] for row in listed] == [
                found["correction_id"], lost["correction_id"], broken["correction_id"]], listed
            # One movement per booked correction, nothing else.
            assert mongo(db + "print(dbi.stock_corrections.countDocuments({}))") == "4"
            assert mongo(db + f'print(dbi.balances.findOne({{_id:{json.dumps(stock)}}}).onHand)') == "9"
            prove_stock_import(port, correct, mongo, db, stock)
    print("Inventory stock corrections: preview, guarded command, reserved pieces, opening stock and import passed")


def upload(port, data, status, media_type="text/csv"):
    headers = {"X-Nabs-Tenant": identity.TENANT, "X-Nabs-Organization": identity.ORGANIZATION,
               "Authorization": "Bearer " + identity.token(subject="synthetic-writer"),
               "Content-Type": media_type}
    conn = HTTPConnection("127.0.0.1", port, timeout=30)
    try:
        conn.request("POST", "/v1/inventory/stock-imports", data, headers)
        reply = conn.getresponse()
        body = reply.read()
        assert reply.status == status, (reply.status, body)
        return json.loads(body)
    finally:
        conn.close()


def prove_stock_import(port, correct, mongo, db, stock):
    upload(port, b"{}", 415, "application/json")
    assert upload(port, b"sku;name\nCORR-1;x\n", 422)["detail"] == "The header row must name the columns sku and quantity"
    csv = ("SKU;Revision;Quantity;Reason;Note\nCORR-1;A;9;;on the shelf\nCORR-NEW;A;10;Two broken;\n"
           "CORR-OPEN;A;5;;\nbad sku;;1;;\nCORR-TWICE;A;20;;GENERAL\nCORR-TWICE;A;5;;A-01\nCORR-LATER;A;;;\n").encode()
    before = mongo(db + "print(dbi.stock_corrections.countDocuments({}))")
    checked = upload(port, csv, 201)
    assert checked["status"] == "checked" and checked["ignored_columns"] == ["Note"], checked
    assert checked["uncounted_rows"] == 1, checked
    assert checked["check"]["counts"] == {"new": 1, "changed": 1, "unchanged": 1, "error": 3}, checked
    rows = {row["row"]: row for row in checked["check"]["rows"]}
    assert (rows[3]["expected"], rows[3]["counted"], rows[3]["reason"]) == (12, 10, "Two broken")
    assert (rows[4]["status"], rows[4]["reason"]) == ("new", "Opening stock")
    # Two shelves of one article: neither count is taken for the whole stock.
    assert rows[6]["errors"] == ["Repeats CORR-TWICE of row 7"]
    assert rows[7]["errors"] == ["Repeats CORR-TWICE of row 6"]
    assert checked["check"]["withdrawals"] == [], checked
    assert mongo(db + "print(dbi.stock_corrections.countDocuments({}))") == before, "A check booked stock"
    path = f"/stock-imports/{checked['id']}"
    errors = request(port, path + "?only=errors", 200)[1]
    assert [row["row"] for row in errors["check"]["rows"]] == [5, 6, 7]
    assert errors["check"]["counts"] == checked["check"]["counts"]
    request(port, path, 403, subject="synthetic-reader")
    request(port, f"/stock-imports/{uuid4()}", 404)

    applied = request(port, path + "/apply", 200, method="POST", body={})[1]
    assert applied["status"] == "applied"
    assert applied["result"]["counts"] == {"booked": 2, "unchanged": 1, "error": 3}, applied
    assert request(port, path + "/apply", 200, method="POST", body={})[1] == applied
    opening = dict(stock, catalogSku="CORR-OPEN")
    assert mongo(db + f'print(dbi.balances.findOne({{_id:{json.dumps(opening)}}}).onHand)') == "5"
    assert int(mongo(db + "print(dbi.stock_corrections.countDocuments({}))")) == int(before) + 2

    # A named shelf that is missing is created, and the opening stock lies on it.
    shelved = upload(port, "Nummer;Menge;Revision;Lagerplatz\nCORR-SHELF;6;A;Regal Süd 3\n".encode(), 201)
    [row] = shelved["check"]["rows"]
    place = {"code": "REGAL-SUED-3", "name": "Regal Süd 3", "new": True}
    assert row["location"] == place and shelved["ignored_columns"] == [], shelved
    for _ in range(2):
        applied = request(port, f"/stock-imports/{shelved['id']}/apply", 200, method="POST", body={})[1]
        assert applied["result"]["rows"][0]["location"] == place, applied
    shelves = request(port, f"/warehouses/{stock['warehouseId']}/shelves", 200)[1]["shelves"]
    assert [(shelf["name"], [(a["sku"], a["quantity"]) for a in shelf["articles"]])
            for shelf in shelves if shelf["code"] == place["code"]] == [("Regal Süd 3", [("CORR-SHELF", each(6))])], shelves

    # The first stock of one article on two shelves is one correction, each shelf with its pieces.
    split = upload(port, "Nummer;Menge;Revision;Lagerplatz\nCORR-SPLIT;6;A;Regal Süd 3\nCORR-SPLIT;4;A;Regal Süd 4\n"
                   .encode(), 201)
    assert split["check"]["counts"] == {"new": 2, "changed": 0, "unchanged": 0, "error": 0}, split
    assert {row["article_total"] for row in split["check"]["rows"]} == {10}, split
    assert len({row["correction_id"] for row in split["check"]["rows"]}) == 1, split
    count = "print(dbi.stock_corrections.countDocuments({}))"
    booked = int(mongo(db + count))
    for _ in range(2):
        result = request(port, f"/stock-imports/{split['id']}/apply", 200, method="POST", body={})[1]["result"]
        assert result["counts"] == {"booked": 2, "unchanged": 0, "error": 0}, result
    assert int(mongo(db + count)) == booked + 1
    shelves = request(port, f"/warehouses/{stock['warehouseId']}/shelves", 200)[1]["shelves"]
    assert {shelf["name"]: a["quantity"] for shelf in shelves for a in shelf["articles"]
            if a["sku"] == "CORR-SPLIT"} == {"Regal Süd 3": each(6), "Regal Süd 4": each(4)}, shelves
    # The same file again changes nothing; another count of it stays unclear.
    again = "Nummer;Menge;Revision;Lagerplatz\nCORR-SPLIT;{};A;Regal Süd 3\nCORR-SPLIT;4;A;Regal Süd 4\n"
    for pieces, status in [(6, "unchanged"), (5, "error")]:
        rows = upload(port, again.format(pieces).encode(), 201)["check"]["rows"]
        assert [row["status"] for row in rows] == [status, status], rows

    # A row whose stock moved after the check is not booked.
    stale = upload(port, b"sku,product_revision,quantity\nCORR-NEW,A,8\n", 201)
    correct(7, 201, sku="CORR-NEW")
    result = request(port, f"/stock-imports/{stale['id']}/apply", 200, method="POST", body={})[1]
    [row] = result["result"]["rows"]
    assert (row["status"], row["errors"]) == ("error", ["The stock changed since the check; check the file again"])
