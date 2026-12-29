import json
from concurrent.futures import ThreadPoolExecutor
import os
import subprocess
import sys
from tempfile import TemporaryFile
import time
import tomllib
import unicodedata
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import Request, urlopen
from pathlib import Path
from uuid import UUID, uuid4
from article_classification import exercise as exercise_classification, verify_persisted as verify_classification
from classified_article_search import exercise as exercise_classified_search
from identity_fixture import (ACTOR, EXTERNAL_ORGANIZATION, ORGANIZATION, OTHER_ORGANIZATION,
                              OTHER_TENANT, TENANT, token)


env = dict(line.split("=", 1) for line in Path(os.getenv("NABS_TEST_ENV_FILE", ".env")).read_text().splitlines()
           if line.strip() and not line.lstrip().startswith("#"))
base = f"http://127.0.0.1:{os.getenv('NABS_PORT', env.get('NABS_PORT', '8080'))}"
DEFAULT_BEARER = object()
FOREIGN_ARTICLE_SCOPES = (
    (TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION),
)


def request(path, data=None, bearer=DEFAULT_BEARER, scope=(TENANT, ORGANIZATION), *,
            origin=base, timeout=7, method=None, extra_headers=None):
    headers = {"Accept": "application/json", **(extra_headers or {})}
    if bearer is DEFAULT_BEARER:
        bearer = token()
    if bearer is not None:
        headers["Authorization"] = f"Bearer {bearer}"
    if scope is not None:
        headers["X-Nabs-Tenant"], headers["X-Nabs-Organization"] = scope
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = Request(origin + path, data=data, headers=headers, method=method)
    try:
        response = urlopen(req, timeout=timeout)
    except HTTPError as exc:
        response = exc
    with response:
        body = response.read()
        return response.status, response.headers, json.loads(body) if body else None


def printed(text):
    """How a PDF content stream shows one string: literal when ASCII, else WinAnsi hex."""
    if text.isascii():
        return "({})".format(text.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")).encode()
    return f"<{text.encode('cp1252').hex().upper()}>".encode()


def is_problem(body, status):
    return isinstance(body, dict) and body.get("status") == status and {"type", "title"} <= set(body)


def wait_until_ready(origin=base, *, timeout=60):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            if request("/health/ready", bearer=None, origin=origin)[0] == 204:
                return
        except (URLError, TimeoutError, ConnectionError):
            pass
        time.sleep(1)
    raise RuntimeError(f"Master Data at {origin} did not become ready")


def mongo_tool(project, tool, *args):
    return [
        *project, "exec", "-T", "mongo", "sh", "-ec",
        'tool=$1; shift; exec "$tool" --username "$MONGO_INITDB_ROOT_USERNAME" '
        '--password "$MONGO_INITDB_ROOT_PASSWORD" '
        '--authenticationDatabase admin "$@"', "mongo-tool", tool, *args,
    ]


def mongo_eval(compose, code, *, process_env=None):
    command = mongo_tool(
        compose, "mongosh", "--quiet", "--norc",
        "mongodb://mongo:27017/master_data?replicaSet=nabs", "--eval", code,
    )
    return json.loads(subprocess.check_output(command, text=True, env=process_env))


def verify_outbox(compose, article, traceparent):
    events = mongo_eval(
        compose, f"print(JSON.stringify(db.outbox.find({{'payload.articleId': "
        f"{json.dumps(article['id'])}}}, {{_id: 0}}).toArray()))",
    )
    assert len(events) == 1
    event = events[0]
    event.pop("publishedAt", None)
    manifest = Path(__file__).resolve().parents[2] / "services/master-data/Cargo.toml"
    with manifest.open("rb") as source:
        service_version = tomllib.load(source)["package"]["version"]
    assert str(UUID(event["messageId"])) == event["messageId"]
    assert event == {
        "messageId": event["messageId"],
        "messageType": f"v1.business.{article['tenant_id']}.master-data.event.article.registered.v1",
        "protocolVersion": "1.0.0",
        "schemaVersion": "1.0.0",
        "serviceVersion": service_version,
        "timestamp": article["created_at"],
        "tenantId": article["tenant_id"],
        "organizationId": article["organization_id"],
        "actor": {"kind": "user", "id": article["created_by"]},
        "correlationId": event["messageId"],
        "traceparent": traceparent,
        "sourceService": "nabs.master-data",
        "payload": {"articleId": article["id"], "revision": article["revision"]},
    }

    sku = f"ROLLBACK-{uuid4().hex[:16].upper()}"
    payload = json.dumps({"sku": sku, "name": "Rollback probe"}).encode()
    before = mongo_eval(compose, "print(db.outbox.countDocuments({}))")
    validator = mongo_eval(
        compose, "print(JSON.stringify(db.getCollectionInfos({name: 'outbox'})[0]"
        ".options.validator || {}))",
    )
    try:
        configure_outbox_validator(compose, {"messageId": {"$exists": False}})
        assert request("/v1/articles:register", payload)[0] == 503
        assert mongo_eval(
            compose, f"print(db.articles.countDocuments({{sku: {json.dumps(sku)}}}))",
        ) == 0
        assert mongo_eval(compose, "print(db.outbox.countDocuments({}))") == before
    finally:
        configure_outbox_validator(compose, validator)
    status, _, created = request("/v1/articles:register", payload)
    assert status == 201
    assert mongo_eval(
        compose, f"print(db.outbox.countDocuments({{'payload.articleId': {json.dumps(created['id'])}}}))",
    ) == 1
    print("Master Data transactional outbox passed")


def configure_outbox_validator(compose, validator):
    if mongo_eval(compose, "print(db.runCommand({collMod: 'outbox', "
                  f"validator: {json.dumps(validator)}}}).ok)") != 1:
        raise RuntimeError("Could not configure the outbox validator")


def verify_units():
    path = "/v1/units:register"
    payload = json.dumps({"code": f"EA-{uuid4().hex[:12].upper()}"}).encode()
    assert request(path, payload, bearer=None)[0] == 401
    reader = token(subject="synthetic-reader")
    assert request(path, payload, bearer=reader)[0] == 403
    assert request(path, b'{"code":"kg"}')[0] == 422
    assert request(path, b'{"code":"KG","tenant_id":"other"}')[0] == 422
    status, headers, unit = request(path, payload)
    assert status == 201 and unit["code"] == json.loads(payload)["code"]
    assert unit["schema_version"] == unit["revision"] == 1
    location = f"/v1/units/{unit['id']}"
    assert headers["Location"] == location
    assert request(location, bearer=None)[0] == 401
    assert request(location, bearer=reader)[0] == 403
    assert request(location)[2] == unit
    assert request(path, payload)[0] == 409
    listed = request("/v1/units")[2]["units"]
    assert listed[0] == {"code": "EA", "name": "Piece", "standard": True}, listed[:1]
    assert {"code": unit["code"], "name": unit["code"], "standard": False} in listed
    steward = token(subject="synthetic-foreign-master-data-steward")
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)):
        status, headers, foreign = request(path, payload, bearer=steward, scope=scope)
        assert status == 201 and foreign["code"] == unit["code"] and foreign["id"] != unit["id"]
        assert request(headers["Location"], bearer=steward, scope=scope)[2] == foreign
        assert request(headers["Location"])[0] == 404
        assert request(location, bearer=steward, scope=scope)[0] == 404
    print("Master Data unit registration and scope checks passed")


def verify_restore(compose, path, article, payload, classification):
    target = [*compose, "-p", f"nabs-restore-{uuid4().hex}"]
    port = os.getenv("NABS_RESTORE_PORT", "8081")
    config = json.loads(subprocess.check_output([*compose, "config", "--format", "json"], text=True))
    image = config["services"]["master-data"]["image"]
    target_env = {**os.environ, "NABS_PORT": port, "NABS_MASTER_DATA_IMAGE": image}

    count_articles = "print(db.articles.countDocuments({}))"
    snapshot_count = mongo_eval(compose, count_articles)
    with TemporaryFile() as archive:
        backup_started = time.monotonic()
        subprocess.run(
            mongo_tool(compose, "mongodump", "--db", "master_data", "--archive"),
            stdout=archive, check=True,
        )
        backup_seconds = time.monotonic() - backup_started
        archive.seek(0)
        recovery_started = time.monotonic()
        try:
            subprocess.run(
                [*target, "up", "--wait", "--wait-timeout", "90", "mongo", "mongo-init"],
                env=target_env, check=True,
            )
            # Restore authoritative records without the derived discovery collections.
            restore = mongo_tool(target, "mongorestore", "--archive", "--stopOnError",
                                 "--nsInclude=master_data.*")
            assert mongo_eval(target, count_articles, process_env=target_env) == 0
            corrupt = subprocess.run(
                restore, input=b"invalid archive header", stderr=subprocess.PIPE, env=target_env,
            )
            assert corrupt.returncode != 0 and b"does not appear to be a mongodump archive" in corrupt.stderr
            assert mongo_eval(target, count_articles, process_env=target_env) == 0
            subprocess.run(
                restore, stdin=archive, env=target_env, check=True,
            )
            subprocess.run(
                [*target, "up", "--no-build", "--pull", "never", "-d", "master-data"],
                env=target_env, check=True,
            )
            origin = f"http://127.0.0.1:{port}"
            wait_until_ready(origin)
            if "--session-display-names" in sys.argv:
                status, _, configured = request("/v1/session", scope=None)
                assert status == 200 and configured.pop("display_name") == "Robin Example"
                for grant in configured["grants"]:
                    grant.pop("tenant_name", None)
                    grant.pop("organization_name", None)
                status, headers, unconfigured = request("/v1/session", scope=None, origin=origin)
                assert status == 200 and headers["Cache-Control"] == "no-store"
                assert unconfigured == configured
            status, _, restored = request(path, origin=origin)
            assert status == 200 and restored == article
            status, _, taken = request("/v1/articles:register", payload, origin=origin)
            assert status == 409 and taken["code"] == "sku_exists", taken
            assert mongo_eval(target, count_articles, process_env=target_env) == snapshot_count
            assert mongo_eval(compose, count_articles) == snapshot_count
            assert request(path)[2] == article
            verify_classification(request, classification, origin=origin)
            recovery_seconds = time.monotonic() - recovery_started
            print(f"Master Data recovery passed: invalid archive rejected; {snapshot_count} articles "
                  f"in source and target; backup {backup_seconds:.1f}s, rehearsal {recovery_seconds:.1f}s")
        finally:
            subprocess.run([*target, "down", "-v"], env=target_env, check=True)


def verify_lookup_access(endpoint, path, reader, registration_only):
    status, headers, body = request(endpoint, bearer=reader, method="HEAD")
    assert status == 204 and headers["Cache-Control"] == "no-store" and body is None
    for address, method in ((endpoint, "HEAD"), (path, "GET")):
        assert request(address, bearer=None, method=method)[0] == 401
        assert request(address, bearer=token(exp=int(time.time()) - 600), method=method)[0] == 401
        assert request(address, bearer=reader, scope=None, method=method)[0] == 400
        assert request(address, bearer=registration_only, method=method)[0] == 403
        for scope in FOREIGN_ARTICLE_SCOPES:
            assert request(address, bearer=reader, scope=scope, method=method)[0] == 403
    assert request(path, b"{}", reader)[0] == 405


def verify_name_lookup(reader, writer, registration_only):
    endpoint = "/v1/articles:find-by-name"
    marker = uuid4().hex[:12].upper()
    name = f"Servo  Gehäuse {marker}"
    foreign_only_name = f"Private part {marker}"
    local_scope = (TENANT, ORGANIZATION)

    def register(sku, label, bearer=writer, scope=local_scope):
        body = json.dumps({"sku": sku, "name": label}).encode()
        status, _, result = request("/v1/articles:register", body, bearer, scope)
        assert status == 201
        return {key: result[key] for key in ("id", "sku", "name", "revision")}

    path = f"{endpoint}?{urlencode({'name': name})}"
    verify_lookup_access(endpoint, path, reader, registration_only)
    for scope in FOREIGN_ARTICLE_SCOPES:
        foreign = register(f"A-FOREIGN-{marker}", name, registration_only, scope)
        register(f"B-FOREIGN-{marker}", foreign_only_name, registration_only, scope)
        assert request(path, bearer=writer, scope=scope)[2] == {"matches": [foreign], "hasMore": False}
    for query in ("", "?name=", "?name=%20", "?name=A%0A", "?name=A&name=B", "?name=A&limit=100",
                  "?name%5B%24regex%5D=%2E", f"?name={'A' * 121}"):
        assert request(endpoint + query, bearer=reader)[0] == 400
    for unequal in (name.lower(), name.replace("  ", " "), unicodedata.normalize("NFD", name), foreign_only_name):
        status, _, entity = request(f"{endpoint}?{urlencode({'name': unequal})}", bearer=reader)
        assert status == 200 and entity == {"matches": [], "hasMore": False}

    records = [register(f"NAME-{marker}-{i}", name) for i in reversed(range(5))]
    ordered = list(reversed(records))
    assert request(path, bearer=reader)[2] == {"matches": ordered, "hasMore": False}
    last = register(f"NAME-{marker}-5", name)
    expected = {"matches": ordered, "hasMore": True}
    status, headers, entity = request(path, bearer=reader)
    assert status == 200 and headers["Cache-Control"] == "no-store" and entity == expected
    assert request(path, bearer=reader)[2] == expected

    # A name lookup returns current evidence after a revisioned rename.
    article = ordered[0]
    new_name = f"Renamed {name}"
    rename = json.dumps({"name": new_name, "expectedRevision": article["revision"]}).encode()
    assert request(f"/v1/articles/{article['id']}/rename", rename, writer)[0] == 200
    status, _, entity = request(f"{endpoint}?{urlencode({'name': new_name})}", bearer=reader)
    assert status == 200 and entity == {
        "matches": [{**article, "name": new_name, "revision": article["revision"] + 1}],
        "hasMore": False,
    }
    remaining = {"matches": ordered[1:] + [last], "hasMore": False}
    assert request(path, bearer=reader)[2] == remaining
    return path, remaining


def verify_lookup_failure(compose, reader):
    marker = uuid4().hex[:12].upper()
    sku, name = f"FAULT-{marker}", f"Lookup fault probe {marker}"
    status, _, article = request("/v1/articles:register", json.dumps({"sku": sku, "name": name}).encode())
    assert status == 201
    selector = json.dumps({"_id": article["id"], "tenant_id": TENANT, "organization_id": ORGANIZATION})
    lookups = (
        ("/v1/articles:find-by-sku", {"sku": sku}),
        ("/v1/articles:find-by-name", {"name": name}),
    )
    try:
        # A scoped storage decode error must not appear as an empty search result or leak raw details.
        fault = json.dumps({"$set": {"revision": "unreadable"}})
        assert mongo_eval(compose, f"print(db.articles.updateOne({selector}, {fault}).modifiedCount)") == 1
        for endpoint, query in lookups:
            assert request(endpoint, bearer=reader, method="HEAD")[0] == 204
            status, headers, entity = request(f"{endpoint}?{urlencode(query)}", bearer=reader)
            assert status == 503 and entity == {"type": "about:blank", "title": "Service Unavailable",
                                            "status": 503, "detail": "Persistence unavailable"}
            assert headers["Cache-Control"] == "no-store"
            assert headers.get_content_type() == "application/problem+json"
    finally:
        repair = json.dumps({"$set": {"revision": article["revision"]}})
        assert mongo_eval(compose, f"print(db.articles.updateOne({selector}, {repair}).matchedCount)") == 1
    for endpoint, query in lookups:
        assert request(f"{endpoint}?{urlencode(query)}", bearer=reader)[0] == 200


def verify_rename(path, original, writer, reader):
    editor = token(subject="synthetic-editor")
    endpoint = f"{path}/rename"
    revision = original["revision"]

    def rename(name, bearer, scope=(TENANT, ORGANIZATION), target=endpoint):
        body = json.dumps({"name": name, "expectedRevision": revision}).encode()
        return request(target, body, bearer, scope)

    while revision < 4:
        status, _, original = rename(f"Preparation {revision}", writer)
        assert status == 200 and original["revision"] == revision + 1
        revision += 1
    assert request(path, bearer=writer)[2] == original
    assert request(path, bearer=editor)[2] == original
    assert rename("Read only", reader)[0] == 403
    absent = rename("Missing", editor, target=f"/v1/articles/{uuid4()}/rename")
    assert absent[0] == 404
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        denied = rename("Foreign", editor, scope=scope)
        assert (denied[0], denied[2]) == (absent[0], absent[2])
    with ThreadPoolExecutor(max_workers=2) as pool:
        results = [pool.submit(rename, name, bearer) for name, bearer in
                   (("Edited bracket A", writer), ("Edited bracket B", editor))]
        results = [result.result() for result in results]
    assert sorted(result[0] for result in results) == [200, 409]
    winner = next(body for status, _, body in results if status == 200)
    assert winner["name"] in ("Edited bracket A", "Edited bracket B")
    assert winner == {**original, "name": winner["name"], "revision": revision + 1}
    assert rename(winner["name"], editor)[0] == 409
    assert request(path, bearer=reader)[2] == winner


def verify_supplier_catalog(compose, original, writer, reader, foreign_article_ids):
    steward = token(subject="synthetic-catalog-steward")
    endpoint = "/v1/supplier-catalog"

    def create(path, body, bearer=writer, scope=(TENANT, ORGANIZATION)):
        status, _, record = request(path, json.dumps(body).encode(), bearer, scope)
        assert status == 201
        return record["id"]

    def import_bindings(*bindings, bearer=steward, scope=(TENANT, ORGANIZATION)):
        return request(f"{endpoint}:import", json.dumps({"bindings": bindings}).encode(), bearer, scope)

    def find(supplier, value="77", scope=(TENANT, ORGANIZATION), *, bearer=steward):
        return request(f"{endpoint}?supplierId={supplier}&value={value}", bearer=bearer, scope=scope)

    def preview(supplier, *lines, bearer=steward, scope=(TENANT, ORGANIZATION)):
        csv = "\n".join(("supplier_item_id,price,currency,unit,effective_date", *lines))
        payload = json.dumps({"supplierId": supplier, "csv": csv}).encode()
        return request(f"{endpoint}:preview-prices", payload, bearer, scope)

    suffix = uuid4().hex[:12].upper()
    a, b, customer = [
        create("/v1/partners:register",
               {"code": f"{label}-{suffix}", "name": label, "roles": [role]})
        for label, role in (("SUPA", "supplier"), ("SUPB", "supplier"), ("CUSTOMER", "customer"))
    ]
    foreign_supplier = create(
        "/v1/partners:register",
        {"code": f"SUPFOREIGN-{suffix}", "name": "Foreign supplier", "roles": ["supplier"]},
        bearer=token(subject="synthetic-foreign-supplier-writer"),
        scope=(TENANT, OTHER_ORGANIZATION),
    )
    other = create("/v1/articles:register", {"sku": f"PLATE-{suffix}", "name": "Steel plate"})
    first = {"supplierId": a, "value": "77", "articleId": original["id"]}
    second = {"supplierId": b, "value": "77", "articleId": other}
    leading_zero = {**first, "value": "077", "articleId": other}
    fresh = {**first, "value": "55"}
    assert import_bindings(first, bearer=reader)[0] == 403
    assert import_bindings(first, {**first, "articleId": other})[0] == 409
    assert find(a)[0] == 404
    assert import_bindings(first, second, leading_zero)[0] == 204
    assert find(a, bearer=reader)[0] == 403
    assert import_bindings(second, leading_zero, first, first)[0] == 204
    assert import_bindings(fresh, {**first, "articleId": other})[0] == 409
    assert find(a, "55")[0] == 404
    assert import_bindings(fresh, {**first, "supplierId": customer})[0] == 404
    assert import_bindings(fresh, {**first, "supplierId": foreign_supplier})[0] == 404
    for foreign_article_id in foreign_article_ids:
        assert import_bindings(fresh, {**first, "articleId": foreign_article_id})[0] == 404
    assert import_bindings(fresh, {**first, "articleId": str(uuid4())})[0] == 404
    assert find(a, "55")[0] == 404
    assert find(a)[2] == {"articleId": original["id"]}
    assert find(b)[2] == find(a, "077")[2] == {"articleId": other}
    external_binding = {"supplierId": foreign_supplier, "value": "77", "articleId": foreign_article_ids[0]}
    assert import_bindings(external_binding, scope=(TENANT, OTHER_ORGANIZATION))[0] == 204
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION)):
        status, _, denied = find(a, scope=scope)
        assert status == 404 and denied == find(str(uuid4()), scope=scope)[2]
        assert import_bindings(first, scope=scope)[0] == 404

    line = "77,12.50,EUR,EA,2027-03-17"
    assert preview(a, line, bearer=None)[0] == 401
    assert preview(a, line, bearer=reader)[0] == 403
    assert preview(a, line, bearer=writer, scope=(TENANT, OTHER_ORGANIZATION))[0] == 403
    before = request(f"/v1/articles/{original['id']}", bearer=reader)[2]
    collection_counts = (
        "print(JSON.stringify(['articles', 'partners', 'supplier_catalog', 'outbox']"
        ".map(name => db.getCollection(name).countDocuments({}))))"
    )
    counts_before = mongo_eval(compose, collection_counts) if "--outbox" in sys.argv else None
    invalid = "77,=1+2,EUR,EA,2027-03-17"
    conflict = "077,12.50,EUR,EA,2027-03-18"
    unknown = "55,1.00,EUR,EA,2027-03-17"
    rows = (line, line, invalid, "077,12.50,EUR,EA,2027-03-17", conflict, unknown)
    status, headers, result = preview(a, *rows)
    assert status == 200 and headers["Cache-Control"] == "no-store"
    assert result["supplierId"] == a
    assert [(row["sourceLine"], row["source"]) for row in result["rows"]] == list(enumerate(rows, 2))
    assert result["rows"][0]["proposed"] == {
        "supplierItemId": "77", "price": "12.50", "currency": "EUR",
        "unit": "EA", "effectiveDate": "2027-03-17",
    }
    assert [row["outcome"] for row in result["rows"]] == [
        {"status": "currentPriceUnknown", "articleId": original["id"],
         "mappingSource": "master-data.supplier-catalog"},
        {"status": "duplicateRow"},
        {"status": "invalidRow", "reason": "price"},
        {"status": "conflictingRows"}, {"status": "conflictingRows"},
        {"status": "mappingNotFound"},
    ]
    assert "proposed" not in result["rows"][2]
    assert preview(a, *rows)[2] == result
    assert preview(b, line)[2]["rows"][0]["outcome"]["articleId"] == other
    assert preview(foreign_supplier, line, scope=(TENANT, OTHER_ORGANIZATION))[2]["rows"][0][
        "outcome"]["articleId"] == foreign_article_ids[0]
    missing = [{"status": "mappingNotFound"}]
    for supplier, scope in ((foreign_supplier, (TENANT, ORGANIZATION)),
                            (a, (TENANT, OTHER_ORGANIZATION)),
                            (a, (OTHER_TENANT, EXTERNAL_ORGANIZATION))):
        assert [row["outcome"] for row in preview(supplier, line, scope=scope)[2]["rows"]] == missing
    assert preview(a)[0] == 422
    assert preview(a, *[line] * 21)[0] == 422
    assert preview(a, "X" * 4096)[0] == 413
    assert request(f"/v1/articles/{original['id']}", bearer=reader)[2] == before
    assert find(a)[2] == {"articleId": original["id"]}
    assert find(a, "55")[0] == 404

    if "--outbox" in sys.argv:
        assert mongo_eval(compose, collection_counts) == counts_before
        # A storage fault must not leak its details or yield an apparently complete preview.
        key = json.dumps({"_id": {"tenant": TENANT, "organization": ORGANIZATION,
                                  "supplier": a, "scheme": "supplier-catalog", "value": "77"}})

        def set_target(article_id):
            update = json.dumps({"$set": {"articleId": article_id}})
            return mongo_eval(compose, f"print(db.supplier_catalog.updateOne({key}, {update}).matchedCount)")

        try:
            assert set_target("unreadable") == 1
            status, _, unavailable = preview(a, line, unknown, invalid)
            assert status == 200
            assert [row["outcome"] for row in unavailable["rows"]] == [
                {"status": "mappingUnavailable"}, {"status": "mappingUnavailable"},
                {"status": "invalidRow", "reason": "price"},
            ]
        finally:
            assert set_target(original["id"]) == 1
        assert preview(a, *rows)[2] == result


def verify_session_names():
    path = "/v1/session"
    named_reader = json.loads(
        (Path(__file__).resolve().parents[2] / "contracts/examples/identity/verified-session-v1.json")
        .read_text(encoding="utf-8")
    )
    writer = token(name="Ignored Claim", display_name="Ignored Claim")
    reader = token(
        subject="synthetic-reader", actor_id=ACTOR, display_name="Ignored Claim",
        tenant_name="Ignored Tenant", organization_name="Ignored Company",
        grants=[{"tenant_id": OTHER_TENANT, "organization_id": OTHER_ORGANIZATION,
                 "permissions": ["master-data.article.read"]}],
    )
    platform = token(subject="synthetic-platform", name="Ignored Claim", preferred_username="ignored")

    def session(bearer, scope=None, query=""):
        status, headers, body = request(path + query, bearer=bearer, scope=scope)
        assert status == 200 and headers["Cache-Control"] == "no-store"
        return body

    first = session(writer)
    assert first["actor_id"] == ACTOR and first["display_name"] == "Robin Example"
    assert [
        (grant["tenant_id"], grant["organization_id"], grant.get("tenant_name"),
         grant.get("organization_name"))
        for grant in first["grants"]
    ] == [
        (TENANT, ORGANIZATION, "NovaMotion", "NovaMotion Drives"),
        (TENANT, OTHER_ORGANIZATION, "NovaMotion", "NovaMotion Field Service"),
        (OTHER_TENANT, ORGANIZATION, "External Example", None),
        (OTHER_TENANT, EXTERNAL_ORGANIZATION, None, None),
    ]
    assert "organization_name" not in first["grants"][2]
    assert set(first["grants"][3]) == {"tenant_id", "organization_id", "permissions"}

    assert session(reader) == named_reader
    for scope in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION),
                  (OTHER_TENANT, OTHER_ORGANIZATION)):
        query = "?" + urlencode(dict(zip(("tenant_id", "organization_id"), scope)))
        # Selectors are irrelevant to the session, and unauthorized on a business read.
        assert session(reader, scope=scope, query=query) == named_reader
        assert request("/v1/articles", bearer=reader, scope=scope)[0] == 403
    assert session(platform) == {
        "actor_id": "263494cf-c105-473e-9843-38dd023d8a39",
        "grants": [],
        "platform_permissions": ["platform.health.read"],
    }
    assert session(reader) == named_reader
    assert session(writer) == first
    status, headers, body = request(
        path, bearer=token(subject="unbound", actor_id=ACTOR, name="Robin Example"),
    )
    assert status == 403 and headers["Cache-Control"] == "no-store" and is_problem(body, 403)
    print("Verified session actor and scope names, scope denials and account switching passed")


def verify_identity_directory():
    organizations = "/v1/admin/identity/organizations"
    users = "/v1/admin/identity/users"
    reader = token(subject="synthetic-directory-reader")
    for path in (organizations, users):
        assert request(path, bearer=reader, scope=None)[0] == 400
        assert request(path, bearer=None)[0] == 401
        for bearer in (token(subject="synthetic-reader"), token(subject="synthetic-platform"),
                       token(subject="synthetic-alpha3-demo"), token(subject="unbound", actor_id=ACTOR)):
            status, headers, _ = request(path, bearer=bearer)
            assert status == 403 and headers["Cache-Control"] == "no-store"
        for scope in ((TENANT, EXTERNAL_ORGANIZATION), (OTHER_TENANT, OTHER_ORGANIZATION)):
            assert request(path, bearer=reader, scope=scope)[0] == 403
    assert request(users, bearer=reader)[0] == 404
    status, headers, page = request(organizations + "?limit=1", bearer=reader)
    assert status == 200 and headers["Cache-Control"] == "no-store"
    assert page == {"items": [{
        "tenant_id": TENANT, "organization_id": ORGANIZATION,
        "tenant_name": "NovaMotion", "organization_name": "NovaMotion Drives",
    }], "next_after": ORGANIZATION}
    status, _, page = request(organizations + "?after=" + ORGANIZATION, bearer=reader)
    assert status == 200 and page == {"items": [{
        "tenant_id": TENANT, "organization_id": OTHER_ORGANIZATION,
        "tenant_name": "NovaMotion", "organization_name": "NovaMotion Field Service",
    }], "next_after": None}
    assert request(organizations + "?q=FIELD+SERVICE", bearer=reader)[2] == page
    assert request(organizations + "?q=external", bearer=reader)[2] == {"items": [], "next_after": None}
    assert request(organizations, bearer=reader, scope=(OTHER_TENANT, ORGANIZATION))[2] == {
        "items": [{"tenant_id": OTHER_TENANT, "organization_id": ORGANIZATION, "tenant_name": "External Example"}],
        "next_after": None,
    }
    for invalid in ("q=%00", "q=+", "limit=51", "limit=0", "after=invalid", "q=x&q=y",
                    f"organization_id={OTHER_ORGANIZATION}"):
        assert request(organizations + "?" + invalid, bearer=reader)[0] == 400

    timing = "/v1/session/timing"
    expiry = int(time.time()) + 240
    status, headers, body = request(timing, bearer=token(exp=expiry), scope=None)
    assert status == 200 and headers["Cache-Control"] == "no-store"
    assert body == {
        "access_token_expires_at": expiry,
        "sso_idle": "unknown", "sso_max": "unknown", "client_idle": "unknown", "client_max": "unknown",
    }
    status, headers, _ = request(timing, bearer=token(subject="unbound"), scope=None)
    assert status == 403 and headers["Cache-Control"] == "no-store"
    print("Verified private organization paging, search, scope denials and bearer expiry")


def main():
    compose = [os.environ["COMPOSE_BIN"]] if "COMPOSE_BIN" in os.environ else ["docker", "compose"]

    def restart(*, timeout=60):
        subprocess.run([*compose, "restart", "master-data"], check=True)
        wait_until_ready(timeout=timeout)

    wait_until_ready()
    assert request("/health/live", bearer=None)[0] == 204
    collection = "/v1/articles:register"
    article = {"sku": f"BRACKET-{uuid4().hex[:16].upper()}", "name": "Steel bracket"}
    payload = json.dumps(article).encode()
    writer = token()
    reader = token(subject="synthetic-reader", header_type="JWT", typ="Bearer")
    separate_writer = token(subject="synthetic-registration")
    signed_data, signature = writer.rsplit(".", 1)
    altered_signature = ("B" if signature[0] == "A" else "A") + signature[1:]
    if "--session-display-names" in sys.argv:
        verify_session_names()
        verify_identity_directory()
    for unauthorized in (None, "not-a-token", token(iss="https://other.invalid"),
                         token(aud="different-api"), token(exp=int(time.time()) - 600),
                         token(nbf=int(time.time()) + 600), token(header_type="JWT", typ="ID"),
                         f"{signed_data}.{altered_signature}"):
        status, headers, _ = request(collection, payload, bearer=unauthorized)
        assert status == 401 and headers["WWW-Authenticate"] == "Bearer"
        for path in ("/v1/session", "/v1/session/timing"):
            status, headers, body = request(path, bearer=unauthorized, scope=None)
            assert status == 401 and headers["WWW-Authenticate"] == "Bearer"
            assert headers["Cache-Control"] == "no-store" and is_problem(body, 401)
    assert request(collection, payload, writer, None)[0] == 400
    assert request(collection, payload, writer, ("not-a-uuid", ORGANIZATION))[0] == 400
    assert request(collection, payload, token(subject="unbound"))[0] == 403
    assert request(collection, payload, reader)[0] == 403
    assert request(collection, b"{", writer)[0] == 400
    assert request(collection, b" " * 4097, writer)[0] == 413
    assert request(collection, b'{"sku":"invalid lowercase","name":"x"}', writer)[0] == 422
    assert request(collection, json.dumps({**article, "tenant_id": str(uuid4())}).encode(), writer)[0] == 422
    status, headers, body = request(collection, payload, writer)
    assert status == 201 and body["sku"] == article["sku"] and body["name"] == article["name"]
    assert body["revision"] == body["schema_version"] == 1
    assert (body["tenant_id"], body["organization_id"], body["created_by"]) == (
        TENANT, ORGANIZATION, ACTOR
    )
    assert "_id" not in body
    path = f"/v1/articles/{body['id']}"
    assert headers["Location"] == path and headers["Cache-Control"] == "no-store"
    traceparent = headers["traceparent"]
    assert request(path, bearer=None)[0] == 401
    assert request(path, bearer=reader)[2] == body
    assert request(path, bearer=separate_writer)[0] == 403
    assert request(f"/v1/articles/{uuid4()}", bearer=writer)[0] == 404
    assert request(path, bearer=writer, scope=(OTHER_TENANT, OTHER_ORGANIZATION))[0] == 403
    sku_endpoint = "/v1/articles:find-by-sku"
    sku_path = f"{sku_endpoint}?sku={article['sku']}"
    verify_lookup_access(sku_endpoint, sku_path, reader, separate_writer)
    status, headers, found = request(sku_path, bearer=reader)
    assert status == 200 and headers["Cache-Control"] == "no-store" and found == body
    for query in ("", "?sku=", "?sku=lowercase", "?sku=ABC%0A", "?sku=ABC%2FDEF", f"?sku={'A' * 33}",
                  "?sku=A&sku=B", "?sku=A&organization_id=B"):
        assert request(sku_endpoint + query, bearer=reader)[0] == 400
    foreign_article_ids = []
    for scope in FOREIGN_ARTICLE_SCOPES:
        assert request(path, bearer=reader, scope=scope)[0] == 403
        assert request(path, bearer=writer, scope=scope)[0] == 404
        assert request(sku_path, bearer=writer, scope=scope)[0] == 404
        assert request(collection, payload, writer, scope)[0] == 403
        status, _, sibling = request(collection, payload, separate_writer, scope)
        assert status == 201 and tuple(sibling[key] for key in ("tenant_id", "organization_id")) == scope
        assert request(f"/v1/articles/{sibling['id']}", bearer=writer)[0] == 404
        assert request(sku_path, bearer=writer, scope=scope)[2] == sibling
        private_sku = f"PRIVATE-{uuid4().hex[:12].upper()}"
        private = json.dumps({"sku": private_sku, "name": "Other scope"}).encode()
        assert request(collection, private, separate_writer, scope)[0] == 201
        assert request(f"{sku_endpoint}?sku={private_sku}", bearer=reader)[0] == 404
        foreign_article_ids.append(sibling["id"])
    status, headers, problem = request(collection, payload, writer)
    assert status == problem["status"] == 409
    assert headers.get_content_type() == "application/problem+json"
    name_path, name_result = verify_name_lookup(reader, writer, separate_writer)
    classification = exercise_classification(request)
    if "--restart" in sys.argv:
        restart()
        assert request(path, bearer=token())[2] == body
        assert request(sku_path, bearer=token(subject="synthetic-reader"))[2] == body
        assert request(name_path, bearer=token(subject="synthetic-reader"))[2] == name_result
        verify_classification(request, classification)
    if "--outbox" in sys.argv:
        verify_lookup_failure(compose, reader)
        verify_outbox(compose, body, traceparent)
    if "--units" in sys.argv:
        verify_units()
    if "--restore" in sys.argv:
        verify_restore(compose, path, body, payload, classification)
    exercise_classified_search(
        request, mongo=lambda code: mongo_eval(compose, code),
        restart=(lambda: restart(timeout=120)) if "--restart" in sys.argv else None,
    )
    verify_rename(path, body, writer, reader)
    verify_supplier_catalog(compose, body, writer, reader, foreign_article_ids)
    print("Master Data HTTP smoke passed" + (" (including restart)" if "--restart" in sys.argv else ""))


if __name__ == "__main__":
    main()
