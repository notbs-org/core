"""Exact KG planning, actuals, free/held stock and restart through the real owners."""

from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal
import json
import signal
import subprocess
from threading import Barrier
from uuid import uuid4

from article_pim import register
import identity_fixture as identity
from inventory_stock_threshold import inventory_http
from inventory_warehouses import request
from stock_run_workflow import SUPERVISOR, POSTER, PEER_DENIED

DEFINITIONS = "/v1/manufacturing/measured-definitions"
RUNS = "/v1/manufacturing/measured-runs"
STEP = "0.125"
BOARD = "KG-BOARD"
RESIDUE = "KG-RESIDUE"
PRODUCT = "KG-PRODUCT"
RAW_A, RAW_Z = "KG-RAW-A", "KG-RAW-Z"
PLANNING_PIN = f"{DEFINITIONS}/{BOARD}/PLAN"


def mfg(call, method, path, status, body=None, subject=SUPERVISOR, **kwargs):
    got, headers, result = call(method, path, body, subject=subject, **kwargs)
    assert got in (status if isinstance(status, tuple) else (status,)), (
        method, path, status, got, result,
    )
    assert headers.get("cache-control") == "no-store"
    return got, result


def kg(value):
    return {"value": value, "unit": "KG"}


def item(sku, revision=None):
    return {"sku": sku, "revision": revision}


def measurement(sku, value, revision=None):
    return {"item": item(sku, revision), "quantity": kg(value)}


def balance_path(warehouse, sku, revision=None):
    return f"/warehouses/{warehouse}/exact-stock?sku={sku}" + (f"&revision={revision}" if revision else "")


def balances(on_hand, available, increment=STEP):
    return {"on_hand": kg(on_hand), "available": kg(available), "increment": kg(increment)}


def race(action, count=2):
    ready = Barrier(count, timeout=10)

    def run(index):
        ready.wait()
        return action(index)

    with ThreadPoolExecutor(max_workers=count) as pool:
        return list(pool.map(run, range(count)))


def preview(call, value, status=200, *, pin=PLANNING_PIN, unit="KG", subject=POSTER, **kwargs):
    return mfg(call, "POST", pin + "/requirements:preview", status,
               {"target_output": {"value": value, "unit": unit}}, subject=subject, **kwargs)[1]


def prove_requirements(call, released, mongo, internal):
    allowance = PLANNING_PIN + "/planned-yield"
    intent = {"planned_yield": "0.7"}
    assert preview(call, "70", 409)["code"] == "planned_yield_not_configured"
    mfg(call, "PUT", allowance, 403, intent, subject=POSTER)
    mfg(call, "PUT", f"{DEFINITIONS}/{BOARD}/MISSING/planned-yield", 404, intent)
    assert mfg(call, "PUT", f"{DEFINITIONS}/{BOARD}/A/planned-yield", 422, intent)[1]["code"] == (
        "unsupported_planned_yield"
    )
    for invalid in ("0", "-0.1", "1.01", "0.7000001", "0.70", "70"):
        error = mfg(call, "PUT", allowance, 422, {"planned_yield": invalid})[1]
        assert error["code"] == "invalid_planned_yield"

    configured = race(lambda _: mfg(call, "PUT", allowance, (200, 201), intent))
    assert sorted(status for status, _ in configured) == [200, 201]
    assert all(result == intent for _, result in configured)
    mfg(call, "PUT", allowance, 409, {"planned_yield": "0.8"})
    assert mfg(call, "GET", PLANNING_PIN, 200)[1] == released

    def owner_state():
        return [
            json.loads(mongo(
                f"const ownerDb = new Mongo({json.dumps(internal[owner])}).getDB({json.dumps(owner)});"
                f"const names = {json.dumps(collections)};"
                "print(EJSON.stringify(names.map(name => ownerDb.getCollection(name).find().sort({_id:1}).toArray())));"
            ))
            for owner, collections in (
                ("inventory", ["balances", "stock_movements", "stock_admissions", "measured_run_postings"]),
                ("manufacturing", ["measured_run_definitions", "measured_run_planned_yields",
                                   "measured_run_completions"]),
            )
        ]

    before = owner_state()
    exact = preview(call, "70")
    assert exact == dict(
        definition_sku=BOARD, definition_revision="PLAN", planned_yield="0.7",
        target_output=kg("70"), input=released["materials"][0], gross_input=kg("100"), rounded_up=False,
    )
    assert preview(call, "70", subject=SUPERVISOR) == exact
    assert preview(call, "71") == dict(exact, target_output=kg("71"), gross_input=kg("101.5"), rounded_up=True)
    # 100.375 is on the released 0.125 increment but off the Article's current 0.25 increment.
    pinned = preview(call, "70.25")
    assert pinned == dict(exact, target_output=kg("70.25"), gross_input=kg("100.375"), rounded_up=True)
    assert pinned["input"]["stock_increment"] == kg(STEP) and pinned["input"]["unit_roles_revision"] == 1
    assert preview(call, "70", 409, pin=f"{DEFINITIONS}/{BOARD}/A")["code"] == "planned_yield_not_configured"
    preview(call, "70", 404, pin=f"{DEFINITIONS}/{BOARD}/MISSING")
    preview(call, "70", 400, pin=f"{DEFINITIONS}/{BOARD}/invalid!")
    preview(call, "70", 401, bearer=False)
    preview(call, "70", 403, subject=PEER_DENIED)
    for scope in ((identity.TENANT, identity.OTHER_ORGANIZATION), (identity.OTHER_TENANT, identity.ORGANIZATION)):
        preview(call, "70", 404, scope=scope)
    for value, unit in (("70", "EA"), ("70000", "G"), ("0", "KG"), ("70.01", "KG"), ("70.0000001", "KG")):
        assert preview(call, value, 422, unit=unit)["code"] == "invalid_target_output"
    assert preview(call, "999999999999999999.875", 422)["code"] == "gross_input_out_of_range"
    assert owner_state() == before, "preview changed durable planning, actuals, stock or ledger state"
    print("Measured requirements: exact and rounded demand, frozen increment, scoped read and zero writes passed")
    return pinned


def prove(call, md, mfg_port, binary, env, mongo, internal_uris):
    internal = internal_uris["inventory"]
    articles = {}
    for sku in (RAW_A, RAW_Z, BOARD, RESIDUE, PRODUCT):
        article = register(md, sku, sku)
        articles[sku] = article["id"]
        md.ok(201, "POST", f"/v1/articles/{article['id']}/unit-roles",
              {"expected_revision": 0, "stock": {"unit": "KG", "increment": STEP}},
              subject="synthetic-writer")

    definition_path = f"{DEFINITIONS}/{BOARD}/A"
    definition = dict(inputs=[item(RAW_Z), item(RAW_A)], stockable_residues=[RESIDUE])
    mfg(call, "PUT", definition_path, 403, definition, subject=POSTER)
    mfg(call, "PUT", definition_path, 422, dict(definition, inputs=[item("RAW-BAR")]))
    released = mfg(call, "PUT", definition_path, 201, definition)[1]
    assert mfg(call, "PUT", definition_path, 200, dict(definition, inputs=definition["inputs"][::-1]))[1] == released
    mfg(call, "PUT", definition_path, 409, dict(definition, stockable_residues=[]))
    for scope in ((identity.TENANT, identity.OTHER_ORGANIZATION), (identity.OTHER_TENANT, identity.ORGANIZATION)):
        mfg(call, "GET", definition_path, 404, scope=scope)

    stage_two = f"{DEFINITIONS}/{PRODUCT}/B"
    mfg(call, "PUT", stage_two, 422, dict(inputs=[item(BOARD, "B")], stockable_residues=[]))
    next_definition = mfg(call, "PUT", stage_two, 201, dict(
        inputs=[item(BOARD, "A"), item(RESIDUE)], stockable_residues=[],
    ))[1]
    planning_definition = mfg(call, "PUT", PLANNING_PIN, 201, dict(
        inputs=[item(RAW_A)], stockable_residues=[RESIDUE],
    ))[1]
    # A new Article revision can affect a new definition; A keeps its historical increment.
    md.ok(201, "POST", f"/v1/articles/{articles[RAW_A]}/unit-roles",
          {"expected_revision": 1, "stock": {"unit": "KG", "increment": "0.25"}},
          subject="synthetic-writer")
    assert released["materials"][0]["stock_increment"] == kg(STEP)
    assert released["materials"][0]["unit_roles_revision"] == 1

    with inventory_http(binary, {**env, "INVENTORY_STOCK_RUN_MANUFACTURING_PEER": f"127.0.0.1:{mfg_port}"},
                        shutdown_signal=signal.SIGTERM) as port:
        def exact(path, status, **kwargs):
            return request(port, path, status, version=2, **({"subject": POSTER} | kwargs))

        warehouse = request(port, "/warehouses", 201, method="POST", subject=POSTER,
                            body={"code": "MEASURED", "name": "Measured stock proof"})[1]["id"]
        legacy = dict(tenantId=identity.TENANT, organizationId=identity.ORGANIZATION,
                      warehouseId=warehouse, catalogSku="EA-COMPAT", productRevision=None, unit="EA")
        mongo(f'new Mongo({json.dumps(internal)}).getDB("inventory").balances.insertOne('
              f'{{_id:{json.dumps(legacy)},available:NumberInt(4),onHand:NumberInt(4),schemaVersion:NumberInt(1)}})')

        def read_balance(sku, revision=None, status=200):
            return exact(balance_path(warehouse, sku, revision), status)[1]

        def seed(sku, physical, free, increment=STEP):
            # Only opening/held stock is a fixture. The exact receipt rehearsal cannot
            # release holds; every run debit/credit below is written by the real owner.
            key = dict(tenantId=identity.TENANT, organizationId=identity.ORGANIZATION,
                       warehouseId=warehouse, catalogSku=sku, productRevision=None)
            balance_id = dict(key, unit="EA")  # Historical address, not the stock unit.
            exact_balance = dict(onHand=kg(physical), available=kg(free), increment=kg(increment))
            mongo(f'const dbi = new Mongo({json.dumps(internal)}).getDB("inventory"); '
                  f'dbi.stock_admissions.updateOne({{_id:{json.dumps(key)}}},'
                  '{$set:{representation:"exact-v2:KG"}},{upsert:true});'
                  f'dbi.balances.replaceOne({{_id:{json.dumps(balance_id)}}},'
                  f'{{_id:{json.dumps(balance_id)},schemaVersion:NumberInt(2),'
                  f'exactBalance:{json.dumps(exact_balance)}}},{{upsert:true}});')

        seed(RAW_A, "64.125", "60.125")
        seed(RAW_Z, "39.875", "30")
        requirement = prove_requirements(call, planning_definition, mongo, internal_uris)
        # Actuals at the same pin can differ from planned consumption and do not change the preview.
        observed = f"{RUNS}/{uuid4()}/completion"
        recorded = mfg(call, "POST", observed, 201, dict(
            definition_sku=BOARD, definition_revision="PLAN", warehouse_id=warehouse,
            inputs=[measurement(RAW_A, "80")], good_output=kg("70"),
            stockable_residues=[measurement(RESIDUE, "5")], unexplained_variance=kg("5"),
        ))[1]
        assert recorded["materials"][0]["quantity"] == kg("80")
        assert preview(call, "70")["gross_input"] == kg("100")

        first = str(uuid4())
        first_completion = f"{RUNS}/{first}/completion"
        first_posting = f"/measured-runs/{first}/posting"
        actuals = dict(definition_sku=BOARD, definition_revision="A", warehouse_id=warehouse,
                       inputs=[measurement(RAW_Z, "39.875"), measurement(RAW_A, "60.125")],
                       good_output=kg("70"), stockable_residues=[measurement(RESIDUE, "25")],
                       unexplained_variance=kg("5"))

        mfg(call, "POST", first_completion, 403, actuals, subject=POSTER)
        mfg(call, "POST", first_completion, 404, dict(actuals, definition_revision="B"))
        mfg(call, "POST", first_completion, 422, dict(actuals, unexplained_variance=kg("0")))
        mfg(call, "POST", first_completion, 422, dict(actuals, good_output=kg("100")))
        mfg(call, "POST", first_completion, 422, dict(actuals, good_output={"value": "70", "unit": "EA"}))
        mfg(call, "POST", first_completion, 422, dict(actuals, good_output=kg("70.0000001")))
        mfg(call, "POST", first_completion, 422, dict(
            actuals, inputs=[measurement(RAW_Z, "39.874"), measurement(RAW_A, "60.126")],
        ))
        mfg(call, "POST", first_completion, 422, dict(actuals, stockable_residues=[measurement(PRODUCT, "25")]))
        mfg(call, "POST", first_completion, 422, dict(actuals, stockable_residues=[]))
        assert exact(first_posting, 404, method="POST")[1] is None

        recorded = race(lambda i: mfg(call, "POST", first_completion, (200, 201),
                                     actuals if i else dict(actuals, inputs=actuals["inputs"][::-1])))
        assert sorted(status for status, _ in recorded) == [200, 201]
        assert recorded[0][1] == recorded[1][1]
        first_record = recorded[0][1]
        assert first_record["unexplained_variance"] == kg("5")
        assert [line["pin"] for line in first_record["materials"]] == released["materials"]
        mfg(call, "POST", first_completion, 409, dict(actuals, good_output=kg("71"), unexplained_variance=kg("4")))
        mfg(call, "GET", first_completion, 404, scope=(identity.TENANT, identity.OTHER_ORGANIZATION))
        mfg(call, "GET", first_completion, 404, scope=(identity.OTHER_TENANT, identity.ORGANIZATION))

        exact(first_posting, 403, method="POST", subject=SUPERVISOR)
        exact(first_posting, 403, method="POST", subject=PEER_DENIED)
        exact(first_posting, 400, method="POST", body={"quantity": kg("100")})
        exact(first_posting, 409, method="POST")
        exact(first_posting, 404)
        assert read_balance(RAW_A) == balances("64.125", "60.125")
        assert read_balance(RAW_Z) == balances("39.875", "30")
        read_balance(BOARD, "A", 404)
        read_balance(RESIDUE, status=404)
        assert ledger(mongo, internal, warehouse) == []

        seed(RAW_Z, "49.875", "40", increment="0.005")
        exact(first_posting, 409, method="POST")
        assert read_balance(RAW_A) == balances("64.125", "60.125")
        assert read_balance(RAW_Z) == balances("49.875", "40", increment="0.005")
        assert ledger(mongo, internal, warehouse) == []
        seed(RAW_Z, "49.875", "40")
        results = race(lambda _: exact(first_posting, (200, 201), method="POST"))
        assert sorted(status for status, _ in results) == [200, 201]
        assert results[0][1] == results[1][1]
        first_post = results[0][1]
        assert first_post["unexplained_variance"] == kg("5")
        assert read_balance(RAW_A) == balances("4", "0")
        assert read_balance(RAW_Z) == balances("10", "0.125")
        assert read_balance(BOARD, "A") == balances("70", "70")
        assert read_balance(RESIDUE) == balances("25", "25")
        exact(first_posting, 409, method="POST", subject=PEER_DENIED)
        for other_scope in ({"organization": identity.OTHER_ORGANIZATION}, {"tenant": identity.OTHER_TENANT}):
            exact(first_posting, 404, **other_scope)
            exact(balance_path(warehouse, BOARD, "A"), 404, **other_scope)
            exact(first_posting, 403, method="POST", **other_scope)

        next_actuals = dict(actuals, definition_sku=PRODUCT, definition_revision="B",
                            inputs=[measurement(BOARD, "69.875", "A"), measurement(RESIDUE, "25")],
                            good_output=kg("94.75"), stockable_residues=[], unexplained_variance=kg("0.125"))
        competing = [str(uuid4()), str(uuid4())]
        for run in competing:
            mfg(call, "POST", f"{RUNS}/{run}/completion", 201, next_actuals)
        settlements = race(lambda i: exact(f"/measured-runs/{competing[i]}/posting", (201, 409), method="POST"))
        assert sorted(status for status, _ in settlements) == [201, 409]
        next_post = next(post for status, post in settlements if status == 201)
        next_record = mfg(call, "GET", f"{RUNS}/{next_post['run_id']}/completion", 200)[1]
        loser = next(run for run in competing if run != next_post["run_id"])
        exact(f"/measured-runs/{loser}/posting", 404)
        assert read_balance(BOARD, "A") == balances("0.125", "0.125")
        assert read_balance(RESIDUE) == balances("0", "0")
        assert read_balance(PRODUCT, "B") == balances("94.75", "94.75")
        ea_page = request(port, f"/stock?warehouse_id={warehouse}", 200, subject=POSTER)[1]
        assert [(row["sku"], row["available"], row["unit"]) for row in ea_page["rows"]] == [
            ("EA-COMPAT", "4", "EA"),
        ]
        assert exact(first_posting, 200)[1] == first_post
        assert_reconciled(ledger(mongo, internal, warehouse), (first_post, next_post), (first_record, next_record))

    return (released, next_definition), ((first_record, first_post), (next_record, next_post)), requirement


def ledger(mongo, internal, warehouse):
    return json.loads(mongo(f'const dbi = new Mongo({json.dumps(internal)}).getDB("inventory"); '
                            'print(JSON.stringify(dbi.stock_movements.find({'
                            f'"_id.stock.warehouseId":"{warehouse}"'
                            '}).toArray()));'))


def assert_reconciled(rows, postings, completions):
    assert len(rows) == 7
    by_id = {row["_id"]["movementId"]: row for row in rows}
    for posting, completion in zip(postings, completions):
        assert posting["run_id"] == completion["run_id"]
        assert posting["unexplained_variance"] == completion["unexplained_variance"]
        assert [m["material"] for m in posting["movements"]] == completion["materials"]
        net = Decimal("0")
        for move in posting["movements"]:
            row = by_id.pop(move["movement_id"])
            material = move["material"]
            pin = material["pin"]
            assert row["materialPin"] == pin and row["exactDelta"] == material["quantity"]
            assert row["postingId"] == posting["posting_id"] and row["runId"] == posting["run_id"]
            assert row["_id"]["stock"]["catalogSku"] == pin["item"]["sku"]
            assert row["_id"]["stock"]["productRevision"] == pin["item"]["revision"]
            debit = pin["role"] == "input"
            assert row["direction"] == ("debit" if debit else "credit")
            value = Decimal(material["quantity"]["value"])
            net += value if debit else -value
        assert net == Decimal(posting["unexplained_variance"]["value"])
    assert not by_id


def recover_inventory(binary, env, measured):
    warehouse = measured[1][-1][1]["warehouse_id"]
    env = dict(env, INVENTORY_TENANT_ID=identity.TENANT, INVENTORY_ORGANIZATION_ID=identity.ORGANIZATION,
               INVENTORY_WAREHOUSE_ID=warehouse)
    subprocess.run([binary, "provision-stock-threshold"], env=env, check=True, timeout=30)
    with inventory_http(binary, env, shutdown_signal=signal.SIGTERM) as port:
        for record, posting in measured[1]:
            path = f"/measured-runs/{record['run_id']}/posting"
            assert request(port, path, 200, subject=POSTER, version=2)[1] == posting
            assert request(port, path, 200, method="POST", subject=POSTER, version=2)[1] == posting
        path = balance_path(warehouse, PRODUCT, "B")
        assert request(port, path, 200, subject=POSTER, version=2)[1] == balances("94.75", "94.75")
        threshold = request(port, f"/warehouses/{warehouse}/stock-threshold?unit=EA&threshold=10",
                            200, subject=POSTER)[1]
        assert [(row["sku"], row["available"]) for row in threshold["rows"]] == [("EA-COMPAT", "4")]


def recover_manufacturing(call, measured):
    for definition in measured[0]:
        path = f"{DEFINITIONS}/{definition['sku']}/{definition['revision']}"
        assert mfg(call, "GET", path, 200)[1] == definition
    for record, _ in measured[1]:
        assert mfg(call, "GET", f"{RUNS}/{record['run_id']}/completion", 200)[1] == record
    assert preview(call, "70.25") == measured[2]
    print("Measured KG runs: exact variance, free/held stock, scoped rollback, competing posts and restart passed")
