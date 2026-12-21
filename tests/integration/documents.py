"""Exercise the Documents service end to end against real Mongo and S3-compatible storage.

Runs the built Documents and Master Data binaries against a disposable Mongo
replica set and a digest-pinned Garage object store (see fixture_s3.py). Master
Data is the real owner that authorizes article references. Usage, from the
repository root:

    cargo build -p documents -p master-data && python3 tests/integration/documents.py
"""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from hashlib import sha256
from http.client import HTTPConnection
import json
import os
import re
from pathlib import Path
import socket
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, perf_counter, sleep
from uuid import uuid4

import article_pim
from article_pim import Client, eventually, garage_fault_proxy, percentile, register
import identity_fixture as identity
from fixture_mongo import fixture_replica_databases
from fixture_s3 import fixture_s3

BINARY = Path(os.getenv("DOCUMENTS_BINARY", "target/debug/documents")).resolve()
TENANT, COMPANY_A, COMPANY_B, OTHER_TENANT = (
    identity.TENANT, identity.ORGANIZATION, identity.OTHER_ORGANIZATION, identity.OTHER_TENANT,
)
MAX_BYTES = 1024 * 1024
GRANT_TTL = 3
BULK = 120
WHO = {
    "author": "synthetic-doc-author", "reader": "synthetic-doc-reader",
    "blind": "synthetic-doc-blind", "auditor": "synthetic-doc-auditor",
    "outsider": "synthetic-doc-outsider", "clerk": "synthetic-doc-clerk",
}


try:  # Optional locally and in the contract job: checks live responses against the OpenAPI schemas.
    from jsonschema import Draft202012Validator, FormatChecker
    import yaml
    API = yaml.safe_load(Path("contracts/openapi/documents-v1.yaml").read_text())
except ImportError:
    API = None
SHAPES = (
    ("GET", r"/v1/documents/mailbox", "Mailbox"), ("POST", r"/v1/documents/mailbox/test", "MailboxTest"),
    ("GET", r"/v1/documents/mail", "MailPage"), ("GET", r"/v1/documents/mail/work", "MailWorkPage"),
    ("GET", r"/v1/documents/mail/[^/]+", "Mail"), ("DELETE", r"/v1/documents/mail/[^/]+", "Mail"),
    ("POST", r"/v1/documents/mail/[^/]+/(?:assign|priority|done)", "Mail"),
    ("POST", r"/v1/documents/mail/outbound", "Mail"),
    ("GET", r"/v1/documents/mailboxes", "MailboxList"), ("POST", r"/v1/documents/mailboxes", "MailboxEntry"),
    ("POST", r"/v1/documents/mailboxes/[^/]+/(?:enable|disable)", "MailboxEntry"),
    ("POST", r"/v1/documents/mailboxes/[^/]+/test", "MailboxTest"),
    ("POST", r"/v1/documents/uploads", "Upload"), ("GET", r"/v1/documents/uploads/[^/]+", "Upload"),
    ("PUT", r"/v1/documents/uploads/[^/]+/content", "Upload"),
    ("GET", r"/v1/documents/[^/]+", "Document"), ("PATCH", r"/v1/documents/[^/]+", "Document"),
    ("POST", r"/v1/documents/[^/]+/links", "Document"),
    ("DELETE", r"/v1/documents/[^/]+/links/[^/]+/[^/?]+", "Document"),
    ("GET", r"/v1/documents/[^/]+/versions/\d+", "Version"),
    ("GET", r"/v1/documents/[^/]+/versions/\d+/purchase-orders/[^/]+/mail-evidence", "PurchaseOrderMailEvidence"),
    ("GET", r"/v1/documents/[^/]+/versions/\d+/purchase-orders/[^/]+/pdf-evidence", "PurchaseOrderPdfEvidence"),
    ("POST", r"/v1/documents/[^/]+/versions/\d+/download-grants", "DownloadGrant"),
    ("POST", r"/v1/documents/categories", "Category"),
)
checked = set()


def conforms(method, path, status, body):
    if API is None or status >= 300 or not isinstance(body, (dict, list)):
        return
    route = path.split("?")[0]
    name = None
    if method == "GET" and route in ("/v1/documents", "/v1/documents/inbox"):
        name, body = "Document", body["items"]
        shape = {"type": "array", "items": {"$ref": "#/components/schemas/Document"}}
    elif method == "GET" and route.endswith("/versions"):
        shape = {"type": "array", "items": {"$ref": "#/components/schemas/Version"}}
    elif method == "GET" and route.endswith("/audit"):
        body, shape = body["items"], {"type": "array", "items": {"$ref": "#/components/schemas/AuditEntry"}}
    elif method == "GET" and route == "/v1/documents/categories":
        shape = {"type": "array", "items": {"$ref": "#/components/schemas/Category"}}
    elif method == "POST" and route.endswith("/finalize"):
        body = [body["document"], body["version"]]
        shape = {"type": "array", "prefixItems": [{"$ref": "#/components/schemas/Document"},
                                                 {"$ref": "#/components/schemas/Version"}]}
    else:
        name = next((n for m, p, n in SHAPES if m == method and re.fullmatch(p, route)), None)
        if name is None:
            return
        shape = {"$ref": f"#/components/schemas/{name}"}
    Draft202012Validator({**shape, "components": API["components"]}, format_checker=FormatChecker()).validate(body)
    checked.add((method, shape.get("$ref") or json.dumps(shape)[:40]))


def pdf(label, pad=0):
    """A small, structurally valid synthetic PDF datasheet."""
    body = (f"%PDF-1.4\n1 0 obj\n<< /Type /Catalog /Title ({label}) >>\nendobj\n"
            f"% {'x' * pad}\n").encode()
    return body + (f"xref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size 1 >>\n"
                   f"startxref\n{len(body)}\n%%EOF\n").encode()


def digest(data):
    return sha256(data).hexdigest()


def article_owner(port):
    return {"article": {"host": "127.0.0.1", "port": port,
                        "path": "/v1/articles/{id}",
                        "attach_path": "/v1/articles/{id}/document-attach-check"}}


@contextmanager
def articles_outside_scope(mongo, uri, articles):
    """Make fixture records unavailable to real scoped reads, then restore them."""
    ids = [article["id"] for article in articles]
    other_scope = str(uuid4())

    def move(previous, target):
        selector = {"_id": {"$in": ids}, "tenant_id": TENANT, "organization_id": previous}
        mongo(f'const db = new Mongo({json.dumps(uri)}).getDB("master_data"); '
              f'const result = db.articles.updateMany({json.dumps(selector)}, '
              f'{{$set: {{organization_id: {json.dumps(target)}}}}}); '
              f'if (result.modifiedCount !== {len(ids)}) throw Error("Article fixture scope did not change");')

    move(COMPANY_A, other_scope)
    try:
        yield
    finally:
        move(other_scope, COMPANY_A)


@contextmanager
def documents(uri, directory, s3, owners, *, log, upload_ttl=300, sweep=1, secret=None, storage_endpoint=None, port=None,
              extra_env=None):
    if port is None:
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
    secret_file = Path(directory) / "documents-s3-secret"
    secret_file.write_text(secret or s3.secret_key)
    owners_file = Path(directory) / "owners.json"
    owners_file.write_text(json.dumps(owners))
    env = {
        "PATH": os.environ["PATH"], "DOCUMENTS_MONGODB_URI": uri,
        "NABS_IDENTITY_POLICY": str(identity.DIRECTORY / "identity-policy.json"),
        "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
        "NABS_BIND": f"127.0.0.1:{port}",
        "DOCUMENTS_STORAGE_ENDPOINT": storage_endpoint or s3.endpoint, "DOCUMENTS_STORAGE_BUCKET": s3.bucket,
        "DOCUMENTS_STORAGE_REGION": "garage", "DOCUMENTS_STORAGE_ACCESS_KEY_ID": s3.access_key,
        "DOCUMENTS_STORAGE_SECRET_ACCESS_KEY_FILE": str(secret_file),
        "DOCUMENTS_ENTITY_OWNERS": str(owners_file), "DOCUMENTS_MAX_BYTES": str(MAX_BYTES),
        "DOCUMENTS_UPLOAD_TTL_SECONDS": str(upload_ttl), "DOCUMENTS_GRANT_TTL_SECONDS": str(GRANT_TTL),
        "DOCUMENTS_SWEEP_SECONDS": str(sweep), **(extra_env or {}),
    }
    output = Path(directory) / log
    with output.open("wb") as sink, subprocess.Popen([str(BINARY)], env=env, stdout=sink, stderr=sink) as proc:
        try:
            started = monotonic()
            while True:
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=0.25):
                        break
                except OSError:
                    assert proc.poll() is None, f"Documents exited early ({log}):\n{output.read_text()}"
                    assert monotonic() - started < 30, f"Documents did not listen ({log})"
                    sleep(0.1)
            print(f"Documents listening after {monotonic() - started:.1f}s ({log})", flush=True)
            yield port
        finally:
            proc.kill()
    text = output.read_text()
    assert s3.secret_key not in text, "storage secret leaked into the service log"
    return text


class Docs:
    def __init__(self, port):
        self.client = Client(port)

    def __call__(self, method, path, body=None, who="author", scope=(TENANT, COMPANY_A), **kwargs):
        subject = WHO.get(who, who)
        status, headers, parsed = self.client(method, path, body, subject=subject, scope=scope, **kwargs)
        conforms(method, path, status, parsed)
        return status, headers, parsed

    def ok(self, expected, *args, **kwargs):
        status, headers, body = self(*args, **kwargs)
        assert status == expected, (args, status, body)
        return body

    def fails(self, expected, *args, **kwargs):
        status, headers, body = self(*args, **kwargs)
        assert status == expected, (args, status, body)
        return body

    def upload(self, data, *, command=None, media="application/pdf", name="datasheet.pdf",
               document=None, document_id=None, expected_version=None, who="author",
               scope=(TENANT, COMPANY_A), put=True, finalize=True):
        declaration = {
            "command_id": command or uuid4().hex, "file_name": name, "media_type": media,
            "size_bytes": len(data), "sha256": digest(data),
        }
        if document is not None:
            declaration["document"] = document
        else:
            declaration |= {"document_id": document_id, "expected_version": expected_version}
        staged = self.ok(201, "POST", "/v1/documents/uploads", declaration, who=who, scope=scope)
        if put:
            self.ok(200, "PUT", f"/v1/documents/uploads/{staged['upload_id']}/content", data,
                    who=who, scope=scope, content_type=media)
        if finalize:
            return staged, self.ok(201, "POST", f"/v1/documents/uploads/{staged['upload_id']}/finalize",
                                   who=who, scope=scope)
        return staged, None

    def download(self, document_id, version, who="author", scope=(TENANT, COMPANY_A)):
        grant = self.ok(201, "POST", f"/v1/documents/{document_id}/versions/{version}/download-grants",
                        who=who, scope=scope)
        status, headers, body = self("POST", grant["redeem_path"], {"grant": grant["grant"]},
                                     who=who, scope=scope)
        return grant, status, headers, body


def reference(article):
    return {"kind": "article", "id": article["id"]}


def mongo_js(mongo, internal, js):
    return mongo(f'const d = new Mongo({json.dumps(internal)}).getDB("documents"); {js}')


def stored_objects(s3):
    return {digest(s3.get(key)): key for key in s3.keys()}


def acceptance_flow(call, md, s3):
    """Datasheet upload, link to an authorized article, a second revision, integrity."""
    article = register(md, "MOTOR-48V-01", "Servo motor 48V")
    article_path = f"/v1/articles/{article['id']}"
    status, headers, body = md("GET", article_path + "/document-attach-check", subject=WHO["author"])
    assert (status, headers["cache-control"], body) == (204, "no-store", b"")
    assert md.ok(200, "GET", article_path, subject=WHO["author"]) == article
    call.ok(201, "POST", "/v1/documents/categories", {"code": "datasheet", "name": "Datasheet"})
    call.fails(409, "POST", "/v1/documents/categories", {"code": "datasheet", "name": "Again"})
    call.fails(403, "POST", "/v1/documents/categories", {"code": "other", "name": "Other"}, who="reader")
    call.fails(422, "POST", "/v1/documents/categories", {"code": "Bad Code", "name": "x"})

    first = pdf("Servo motor 48V datasheet rev A", pad=200)
    document = {"title": "Servo motor 48V datasheet", "description": "Synthetic example",
                "category": "datasheet", "references": [reference(article)]}
    staged, _ = call.upload(first, command="motor-datasheet-1", document=document, put=False, finalize=False)
    assert staged["state"] == "staged" and "storage" not in json.dumps(staged)
    # Staging twice with the same command is a replay; a different declaration is a conflict.
    again = call.ok(200, "POST", "/v1/documents/uploads", {
        "command_id": "motor-datasheet-1", "file_name": "datasheet.pdf", "media_type": "application/pdf",
        "size_bytes": len(first), "sha256": digest(first), "document": document})
    assert again["upload_id"] == staged["upload_id"]
    call.fails(409, "POST", "/v1/documents/uploads", {
        "command_id": "motor-datasheet-1", "file_name": "other.pdf", "media_type": "application/pdf",
        "size_bytes": len(first), "sha256": digest(first), "document": document})
    upload_path = f"/v1/documents/uploads/{staged['upload_id']}"
    call.fails(409, "POST", upload_path + "/finalize")  # no content yet: checksum cannot be proven
    with ThreadPoolExecutor(4) as pool:
        writes = list(pool.map(lambda _: call("PUT", upload_path + "/content", first,
                                              content_type="application/pdf")[0], range(4)))
    assert 200 in writes and set(writes) <= {200, 409}, writes
    call.ok(200, "PUT", upload_path + "/content", first, content_type="application/pdf")  # replay
    (key,) = s3.keys()
    anonymous = HTTPConnection("127.0.0.1", s3.port, timeout=5)
    try:
        anonymous.request("GET", f"/{s3.bucket}/{key}")
        assert anonymous.getresponse().status in (401, 403)
    finally:
        anonymous.close()
    assert s3.get(key) == first
    with ThreadPoolExecutor(4) as pool:
        finalizes = list(pool.map(lambda _: call("POST", upload_path + "/finalize"), range(4)))
    assert sorted(status for status, _, _ in finalizes) == [200, 200, 200, 201], finalizes
    done = next(body for status, _, body in finalizes if status == 201)
    assert all(body == done for _, _, body in finalizes)
    assert done["version"]["version"] == 1 and done["version"]["sha256"] == digest(first)
    assert call.ok(200, "POST", upload_path + "/finalize") == done  # duplicate finalize
    doc_id = done["document"]["document_id"]
    assert done["document"]["references"][0]["id"] == article["id"]
    assert done["document"]["category"] == "datasheet" and done["document"]["revision"] == 1

    second = pdf("Servo motor 48V datasheet rev B", pad=400)
    _, revised = call.upload(second, command="motor-datasheet-2", name="datasheet-b.pdf",
                             document_id=doc_id, expected_version=1)
    assert revised["version"]["version"] == 2 and revised["document"]["current"]["version"] == 2
    current = revised["document"]["current"]
    assert current["released_at"] == revised["version"]["released_at"]
    assert current["released_by"] == revised["version"]["released_by"]
    assert "released_by_name" in current and "released_by_name" in revised["version"]
    versions = call.ok(200, "GET", f"/v1/documents/{doc_id}/versions")
    assert [v["version"] for v in versions] == [1, 2]
    assert [v["sha256"] for v in versions] == [digest(first), digest(second)]
    assert [v["file_name"] for v in versions] == ["datasheet.pdf", "datasheet-b.pdf"]
    # Version 1 is unchanged after the revision.
    assert call.ok(200, "GET", f"/v1/documents/{doc_id}/versions/1") == versions[0]
    listed = call.ok(200, "GET", f"/v1/documents?entity_kind=article&entity_id={article['id']}", who="reader")
    assert [row["document_id"] for row in listed["items"]] == [doc_id]
    assert md.ok(200, "GET", article_path, subject=WHO["author"]) == article

    # Integrity: bytes served through the grant equal what was declared and stored.
    for number, data in ((1, first), (2, second)):
        grant, status, headers, body = call.download(doc_id, number)
        assert status == 200 and body == data, (number, status)
        assert headers["x-document-sha256"] == digest(data) and headers["cache-control"] == "no-store"
        assert headers["x-content-type-options"] == "nosniff"
        assert headers["content-disposition"].startswith("attachment;")
        assert "storage" not in json.dumps(grant) and "127.0.0.1" not in json.dumps(grant)
    assert set(stored_objects(s3)) == {digest(first), digest(second)}
    _, status, _, downloaded = call.download(doc_id, 1, who="reader")
    assert status == 200 and downloaded == first
    return article, doc_id, first, second


def invalid_content_checks(call, s3, article):
    before = set(s3.keys())
    good = pdf("invalid-content", pad=50)
    document = {"title": "Invalid content probes", "references": [reference(article)]}

    def stage(data, **kw):
        declaration = {"command_id": uuid4().hex, "file_name": "probe.pdf", "media_type": "application/pdf",
                       "size_bytes": len(data), "sha256": digest(data), "document": document} | kw
        return call.ok(201, "POST", "/v1/documents/uploads", declaration)

    path = lambda s: f"/v1/documents/uploads/{s['upload_id']}"
    staged = stage(good)
    tampered = bytearray(good)
    tampered[20] ^= 1
    call.fails(422, "PUT", path(staged) + "/content", bytes(tampered), content_type="application/pdf")  # checksum
    call.fails(422, "PUT", path(staged) + "/content", good + b"x", content_type="application/pdf")  # size
    call.fails(422, "PUT", path(staged) + "/content", good, content_type="image/png")  # media type
    call.fails(409, "POST", path(staged) + "/finalize")  # nothing was stored
    fake = b"%PDF-1.4 only a header with a matching hash and length"
    fake_upload = stage(fake)
    call.fails(422, "PUT", path(fake_upload) + "/content", fake, content_type="application/pdf")
    call.fails(422, "POST", "/v1/documents/uploads", {
        "command_id": uuid4().hex, "file_name": "x.exe", "media_type": "application/x-msdownload",
        "size_bytes": 10, "sha256": "0" * 64, "document": document})
    call.fails(422, "POST", "/v1/documents/uploads", {
        "command_id": uuid4().hex, "file_name": "../x.pdf", "media_type": "application/pdf",
        "size_bytes": 10, "sha256": "0" * 64, "document": document})
    call.fails(422, "POST", "/v1/documents/uploads", {
        "command_id": uuid4().hex, "file_name": "x.pdf", "media_type": "application/pdf",
        "size_bytes": 10, "sha256": "ABC", "document": document})
    call.fails(413, "POST", "/v1/documents/uploads", {
        "command_id": uuid4().hex, "file_name": "x.pdf", "media_type": "application/pdf",
        "size_bytes": MAX_BYTES + 1, "sha256": "0" * 64, "document": document})
    huge = stage(good)
    call.fails(413, "PUT", path(huge) + "/content", b"0" * (MAX_BYTES + 1), content_type="application/pdf")
    call.fails(422, "POST", "/v1/documents/uploads", {
        "command_id": uuid4().hex, "file_name": "x.pdf", "media_type": "application/pdf",
        "size_bytes": 10, "sha256": "0" * 64, "document": document, "storage_key": "x"})
    call.fails(400, "POST", "/v1/documents/uploads", b"{not json", content_type="application/json")
    call.fails(415, "POST", "/v1/documents/uploads", b"{}", content_type="text/plain")
    assert set(s3.keys()) == before, "rejected content must never reach storage"

    # Bytes replaced in storage after upload fail verification at finalize.
    swapped = stage(pdf("swapped", pad=10))
    call.ok(200, "PUT", path(swapped) + "/content", pdf("swapped", pad=10), content_type="application/pdf")
    key = next(iter(set(s3.keys()) - before))
    s3.put(key, pdf("swapped", pad=11))
    body = call.fails(422, "POST", path(swapped) + "/finalize")
    assert call.ok(200, "GET", path(swapped))["state"] == "rejected", body
    call.fails(422, "POST", path(swapped) + "/finalize")
    s3.put(key, b"")  # leave nothing referenced behind; the sweeper removes it after expiry


def authorization_checks(call, md, article, doc_id):
    # Authentication, grants, and owner authorization.
    attach_path = f"/v1/articles/{article['id']}/document-attach-check"
    md.ok(401, "GET", attach_path, bearer=False)
    md.ok(400, "GET", attach_path, subject=WHO["author"], scope=None)
    md.ok(400, "GET", "/v1/articles/not-a-uuid/document-attach-check", subject=WHO["author"])
    md.ok(403, "GET", attach_path, subject=WHO["reader"])
    missing = md.ok(404, "GET", f"/v1/articles/{uuid4()}/document-attach-check", subject=WHO["author"])
    status, _, _ = call("GET", f"/v1/documents/{doc_id}", bearer=False)
    assert status == 401
    call.fails(403, "GET", f"/v1/documents/{doc_id}", who="outsider")
    call.fails(403, "POST", "/v1/documents/uploads", {}, who="outsider")
    call.fails(403, "POST", "/v1/documents/uploads", {}, who="reader")
    call.fails(403, "PATCH", f"/v1/documents/{doc_id}", {"expected_revision": 1, "title": "x"}, who="reader")
    call.fails(403, "GET", f"/v1/documents/{doc_id}/audit", who="reader")
    # Documents grants are not enough without owner access to a reference.
    for method, path, body in (("GET", f"/v1/documents/{doc_id}", None),
                               ("GET", f"/v1/documents/{doc_id}/versions", None),
                               ("POST", f"/v1/documents/{doc_id}/versions/1/download-grants", None)):
        call.fails(404, method, path, body, who="blind")
    data = pdf("blind", pad=5)
    call.fails(404, "POST", "/v1/documents/uploads", {
        "command_id": uuid4().hex, "file_name": "b.pdf", "media_type": "application/pdf", "size_bytes": len(data),
        "sha256": digest(data), "document": {"title": "Blind", "references": [reference(article)]}}, who="blind")
    # A fabricated article, and one that belongs to another organization, are not authorized.
    foreign = register(md, "MOTOR-FOREIGN", "Other company motor", scope=(TENANT, COMPANY_B))
    for ref in ({"kind": "article", "id": str(uuid4())}, reference(foreign)):
        call.fails(404, "POST", "/v1/documents/uploads", {
            "command_id": uuid4().hex, "file_name": "b.pdf", "media_type": "application/pdf",
            "size_bytes": len(data), "sha256": digest(data),
            "document": {"title": "Forged reference", "references": [ref]}})
    call.fails(422, "POST", "/v1/documents/uploads", {
        "command_id": uuid4().hex, "file_name": "b.pdf", "media_type": "application/pdf",
        "size_bytes": len(data), "sha256": digest(data),
        "document": {"title": "Unknown owner", "references": [{"kind": "spaceship", "id": str(uuid4())}]}})
    # Tenant and organization isolation.
    for scope in ((TENANT, COMPANY_B), (OTHER_TENANT, COMPANY_A)):
        assert md.ok(404, "GET", attach_path, subject=WHO["author"], scope=scope) == missing
        for path in (f"/v1/documents/{doc_id}", f"/v1/documents/{doc_id}/versions",
                     f"/v1/documents/{doc_id}/versions/1"):
            call.fails(404, "GET", path, scope=scope)
        call.fails(404, "POST", f"/v1/documents/{doc_id}/versions/1/download-grants", scope=scope)
        call.fails(404, "POST", f"/v1/documents/{doc_id}/links", {"expected_revision": 1, "reference": reference(foreign)},
                   scope=scope)
        # Only the built-in kinds; configured categories stay in their scope.
        codes = [item["code"] for item in call.ok(200, "GET", "/v1/documents/categories", scope=scope)]
        assert codes == ["data-sheet", "drawing", "supplier-quote"], codes
    call.fails(403, "GET", f"/v1/documents/{doc_id}", scope=(OTHER_TENANT, COMPANY_B))
    call.fails(400, "GET", f"/v1/documents/{doc_id}", scope=None)
    call.fails(404, "GET", "/v1/documents/not-a-uuid")


def grant_checks(call, doc_id, data):
    grant = call.ok(201, "POST", f"/v1/documents/{doc_id}/versions/1/download-grants")
    body = {"grant": grant["grant"]}
    call.fails(404, "POST", grant["redeem_path"], body, who="reader")  # copied by another actor
    call.fails(404, "POST", grant["redeem_path"], body, scope=(TENANT, COMPANY_B))
    call.fails(404, "POST", grant["redeem_path"], body, scope=(OTHER_TENANT, COMPANY_A))
    call.fails(404, "POST", f"/v1/documents/downloads/{uuid4()}", body)
    assert grant["grant"] not in grant["redeem_path"]
    call.fails(404, "POST", grant["redeem_path"], {"grant": "0" * 64})
    call.fails(404, "POST", grant["redeem_path"], {"grant": "short"})
    call.fails(403, "POST", grant["redeem_path"], body, who="outsider")
    status, _, served = call("POST", grant["redeem_path"], body)
    assert status == 200 and served == data
    sleep(GRANT_TTL + 1.5)
    call.fails(410, "POST", grant["redeem_path"], body)  # only the bound actor learns it expired
    call.fails(404, "POST", grant["redeem_path"], body, who="reader")
    call.fails(404, "GET", "/v1/documents/" + doc_id + "/versions/99")
    call.fails(404, "POST", f"/v1/documents/{doc_id}/versions/99/download-grants")


def concurrency_checks(call, s3, doc_id):
    current = call.ok(200, "GET", f"/v1/documents/{doc_id}")["current"]["version"]
    call.fails(409, "POST", "/v1/documents/uploads", {
        "command_id": uuid4().hex, "document_id": doc_id, "expected_version": current - 1,
        "file_name": "late.pdf", "media_type": "application/pdf", "size_bytes": 10, "sha256": "0" * 64})
    uploads = []
    for label in ("alpha", "beta", "gamma", "delta"):
        data = pdf(f"race {label}", pad=len(label))
        staged, _ = call.upload(data, document_id=doc_id, expected_version=current, finalize=False)
        uploads.append(staged["upload_id"])
    with ThreadPoolExecutor(len(uploads)) as pool:
        results = list(pool.map(lambda u: call("POST", f"/v1/documents/uploads/{u}/finalize"), uploads))
    codes = sorted(status for status, _, _ in results)
    assert codes == [201, 409, 409, 409], codes
    versions = call.ok(200, "GET", f"/v1/documents/{doc_id}/versions")
    assert [v["version"] for v in versions] == list(range(1, current + 2))
    winner = next(u for u, (s, _, _) in zip(uploads, results) if s == 201)
    # A lost response is safe to repeat; losers stay rejected.
    with ThreadPoolExecutor(4) as pool:
        retry = list(pool.map(lambda _: call("POST", f"/v1/documents/uploads/{winner}/finalize"),
                              range(4)))
    assert {status for status, _, _ in retry} == {200}
    assert {body["version"]["version"] for _, _, body in retry} == {current + 1}
    for u, (status, _, _) in zip(uploads, results):
        if status == 409:
            assert call.ok(200, "GET", f"/v1/documents/uploads/{u}")["state"] == "rejected"
    # Concurrent identical commands create exactly one upload.
    data = pdf("same command", pad=3)
    command = uuid4().hex
    declaration = {"command_id": command, "file_name": "c.pdf", "media_type": "application/pdf",
                   "size_bytes": len(data), "sha256": digest(data), "document_id": doc_id,
                   "expected_version": current + 1}
    with ThreadPoolExecutor(6) as pool:
        replies = list(pool.map(lambda _: call("POST", "/v1/documents/uploads", declaration), range(6)))
    assert {s for s, _, _ in replies} <= {200, 201} and len({b["upload_id"] for _, _, b in replies}) == 1, replies
    # Concurrent metadata edits: one writer wins per revision.
    revision = call.ok(200, "GET", f"/v1/documents/{doc_id}")["revision"]
    with ThreadPoolExecutor(4) as pool:
        edits = list(pool.map(lambda n: call("PATCH", f"/v1/documents/{doc_id}",
                                             {"expected_revision": revision, "title": f"Edit {n}"}), range(4)))
    assert sorted(s for s, _, _ in edits) == [200, 409, 409, 409], edits


def link_checks(call, md, doc_id, article, mongo, master_data_uri):
    other = register(md, "MOTOR-LINK-2", "Linked motor 2")
    revision = call.ok(200, "GET", f"/v1/documents/{doc_id}")["revision"]
    call.fails(409, "POST", f"/v1/documents/{doc_id}/links", {"expected_revision": revision - 1, "reference": reference(other)})
    linked = call.ok(200, "POST", f"/v1/documents/{doc_id}/links", {"expected_revision": revision, "reference": reference(other)})
    assert {r["id"] for r in linked["references"]} == {article["id"], other["id"]}
    assert linked["revision"] == revision + 1
    again = call.ok(200, "POST", f"/v1/documents/{doc_id}/links", {"expected_revision": linked["revision"], "reference": reference(other)})
    assert again["revision"] == linked["revision"]  # idempotent
    # The document is visible through each reference only to callers the owner authorizes.
    for target in (article, other):
        page = call.ok(200, "GET", f"/v1/documents?entity_kind=article&entity_id={target['id']}")
        assert doc_id in [i["document_id"] for i in page["items"]]
    call.fails(404, "GET", f"/v1/documents?entity_kind=article&entity_id={uuid4()}")
    call.fails(404, "GET", f"/v1/documents?entity_kind=article&entity_id={other['id']}", who="blind")
    grant = call.ok(201, "POST", f"/v1/documents/{doc_id}/versions/1/download-grants")
    with articles_outside_scope(mongo, master_data_uri, [other]):
        call.fails(404, "GET", f"/v1/documents/{doc_id}")
        call.fails(404, "POST", grant["redeem_path"], {"grant": grant["grant"]})
        filtered = call.ok(200, "GET", f"/v1/documents?entity_kind=article&entity_id={article['id']}")
        broad = call.ok(200, "GET", "/v1/documents", who="auditor")
        for page in (filtered, broad):
            assert doc_id not in {row["document_id"] for row in page["items"]}
    removed = call.ok(200, "DELETE", f"/v1/documents/{doc_id}/links/article/{other['id']}?expected_revision={linked['revision']}")
    assert [r["id"] for r in removed["references"]] == [article["id"]]
    call.fails(409, "DELETE", f"/v1/documents/{doc_id}/links/article/{article['id']}?expected_revision={removed['revision']}")
    call.fails(404, "DELETE", f"/v1/documents/{doc_id}/links/article/{other['id']}?expected_revision={removed['revision']}")


def inbox_checks(call, md, s3, article):
    """A file without a record waits in its uploader's inbox until it is filed or deleted."""
    data = pdf("Inbox quotation", pad=30)
    _, done = call.upload(data, name="quotation.pdf", document={"title": "Supplier quotation"})
    inbox_id = done["document"]["document_id"]
    assert done["document"]["references"] == []
    mine = call.ok(200, "GET", "/v1/documents/inbox")
    assert inbox_id in [row["document_id"] for row in mine["items"]]
    # Others do not see it; whoever looks after everyone's inbox does.
    assert inbox_id not in [row["document_id"] for row in call.ok(200, "GET", "/v1/documents/inbox", who="blind")["items"]]
    call.fails(404, "GET", f"/v1/documents/{inbox_id}", who="blind")
    call.fails(404, "GET", f"/v1/documents/{inbox_id}/text", who="blind")
    call.fails(404, "POST", f"/v1/documents/{inbox_id}/versions/1/download-grants", who="blind")
    call.fails(404, "DELETE", f"/v1/documents/{inbox_id}?expected_revision=1", who="blind")
    call.fails(403, "GET", "/v1/documents/inbox", who="outsider")
    assert inbox_id in [row["document_id"] for row in call.ok(200, "GET", "/v1/documents/inbox", who="clerk")["items"]]
    assert call.ok(200, "GET", f"/v1/documents/{inbox_id}", who="clerk")["references"] == []
    # The directory lists filed documents only.
    assert inbox_id not in [row["document_id"] for row in call.ok(200, "GET", "/v1/documents?limit=100", who="auditor")["items"]]
    assert call.ok(200, "GET", f"/v1/documents/{inbox_id}/text")["file_name"] == "quotation.pdf"
    _, status, _, body = call.download(inbox_id, 1)
    assert status == 200 and body == data
    # Filing it moves it out of the inbox; a filed document cannot be deleted.
    filed = call.ok(200, "POST", f"/v1/documents/{inbox_id}/links",
                    {"expected_revision": 1, "reference": reference(article)})
    assert [r["id"] for r in filed["references"]] == [article["id"]]
    assert inbox_id not in [row["document_id"] for row in call.ok(200, "GET", "/v1/documents/inbox")["items"]]
    call.fails(409, "DELETE", f"/v1/documents/{inbox_id}?expected_revision={filed['revision']}")
    # The clerk files someone else's file too.
    _, other = call.upload(pdf("Second inbox file", pad=10), document={"title": "Delivery note"})
    other_id = other["document"]["document_id"]
    call.ok(200, "POST", f"/v1/documents/{other_id}/links",
            {"expected_revision": 1, "reference": reference(article)}, who="clerk")
    # Deleting removes the document, its versions and its file.
    gone = pdf("Wrong file", pad=12)
    _, wrong = call.upload(gone, name="wrong.pdf", document={"title": "Wrong file"})
    wrong_id = wrong["document"]["document_id"]
    assert digest(gone) in stored_objects(s3)
    call.fails(409, "DELETE", f"/v1/documents/{wrong_id}?expected_revision=7")
    call.fails(400, "DELETE", f"/v1/documents/{wrong_id}")
    call.ok(204, "DELETE", f"/v1/documents/{wrong_id}?expected_revision=1")
    call.fails(404, "GET", f"/v1/documents/{wrong_id}")
    assert digest(gone) not in stored_objects(s3)
    assert wrong_id not in [row["document_id"] for row in call.ok(200, "GET", "/v1/documents/inbox")["items"]]


def attachment_checks(call, denied, article, doc_id):
    data = pdf("authorized before upload")
    declaration = {"command_id": uuid4().hex, "file_name": "permissions.pdf",
                   "media_type": "application/pdf", "size_bytes": len(data), "sha256": digest(data),
                   "document": {"title": "Permission recovery", "references": [reference(article)]}}
    staged = call.ok(201, "POST", "/v1/documents/uploads", declaration)
    path = f"/v1/documents/uploads/{staged['upload_id']}"
    doc = denied.ok(200, "GET", f"/v1/documents/{doc_id}")
    denied.fails(404, "POST", "/v1/documents/uploads", declaration)
    denied.fails(404, "POST", "/v1/documents/uploads", {**declaration, "command_id": uuid4().hex})
    replacement = {key: value for key, value in declaration.items() if key != "document"}
    denied.fails(404, "POST", "/v1/documents/uploads", {
        **replacement, "command_id": uuid4().hex, "document_id": doc_id,
        "expected_version": doc["current"]["version"],
    })
    denied.fails(404, "POST", f"/v1/documents/{doc_id}/links", {
        "expected_revision": doc["revision"], "reference": reference(article),
    })
    denied.fails(404, "PUT", path + "/content", data, content_type="application/pdf")
    call.ok(200, "PUT", path + "/content", data, content_type="application/pdf")
    denied.fails(404, "POST", path + "/finalize")
    denied.fails(404, "GET", f"/v1/documents/{staged['document_id']}")
    call.ok(201, "POST", path + "/finalize")


def directory_checks(call, md, article, mongo, master_data_uri):
    call.fails(403, "GET", "/v1/documents")  # the whole scope needs documents.directory.read
    call.fails(400, "GET", "/v1/documents?sort=random", who="auditor")
    call.fails(400, "GET", "/v1/documents?limit=0", who="auditor")
    call.fails(400, "GET", "/v1/documents?cursor=zz", who="auditor")
    call.fails(400, "GET", "/v1/documents?entity_kind=article", who="auditor")
    started = perf_counter()
    articles = [register(md, f"DIR-{n:03d}", f"Directory motor {n:03d}") for n in range(8)]
    kinds = [("application/pdf", "sheet.pdf"), ("text/plain", "notes.txt")]

    def make(n):
        media, name = kinds[n % 2]
        data = pdf(f"bulk {n}", pad=n) if media == "application/pdf" else f"Synthetic note {n}\n".encode()
        document = {"title": f"Bulk Gearbox {n:03d}" if n % 3 else f"Bulk Winding {n:03d}",
                    "references": [reference(articles[n % len(articles)])]}
        if n % 4 == 0:
            document["category"] = "datasheet"
        return call.upload(data, document=document, media=media, name=name)[1]["document"]["document_id"]

    with ThreadPoolExecutor(8) as pool:
        ids = list(pool.map(make, range(BULK)))
    print(f"Created {BULK} documents in {perf_counter() - started:.1f}s")
    assert len(set(ids)) == BULK

    def pages(query, who="auditor", limit=25):
        items, cursor, count = [], None, 0
        while True:
            page = call.ok(200, "GET", f"/v1/documents?limit={limit}{query}" + (f"&cursor={cursor}" if cursor else ""), who=who)
            items += page["items"]
            count += 1
            cursor = page["next_cursor"]
            if not cursor:
                return items, count

    for sort in ("updated_desc", "created_desc", "title_asc", "title_desc"):
        items, count = pages(f"&sort={sort}&q=bulk")
        found = [i["document_id"] for i in items]
        assert len(found) == len(set(found)) == BULK and count == 5, (sort, len(found), count)
        titles = [i["title"].lower() for i in items]
        if sort == "title_asc":
            assert titles == sorted(titles)
        if sort == "title_desc":
            assert titles == sorted(titles, reverse=True)
        if sort == "updated_desc":
            stamps = [i["updated_at"] for i in items]
            assert stamps == sorted(stamps, reverse=True), [(i, a, b) for i, (a, b) in enumerate(zip(stamps, sorted(stamps, reverse=True))) if a != b][:5]
    assert len(pages("&q=winding")[0]) == len([n for n in range(BULK) if n % 3 == 0])
    assert len(pages("&q=bulk+wind")[0]) == len([n for n in range(BULK) if n % 3 == 0])
    assert len(pages("&category=datasheet&q=bulk")[0]) == BULK // 4
    assert len(pages("&media_type=text/plain&q=bulk")[0]) == BULK // 2
    assert len(pages("&q=notes")[0]) == BULK // 2  # file names are searchable too
    assert pages("&q=nomatchatall")[0] == []
    per_article, _ = pages(f"&entity_kind=article&entity_id={articles[0]['id']}", who="author")
    assert len(per_article) == BULK // len(articles)
    base = "/v1/documents?limit=1"
    first = call.ok(200, "GET", base + "&q=bulk", who="auditor")
    cursor = first["next_cursor"]
    call.fails(400, "GET", base + f"&q=winding&cursor={cursor}", who="auditor")
    with articles_outside_scope(mongo, master_data_uri, articles):
        hidden = call.ok(200, "GET", base + "&q=bulk", who="auditor")
        assert hidden["items"] == [] and hidden["next_cursor"]
        second = call.ok(200, "GET", base + f"&q=bulk&cursor={hidden['next_cursor']}", who="auditor")
        assert second["items"] == [] and second["next_cursor"] != hidden["next_cursor"]
    # A caller without directory access cannot enumerate the scope by guessing filters.
    call.fails(403, "GET", "/v1/documents?q=bulk", who="reader")
    return ids


def directory_performance(call):
    timings = {"directory": [], "search": [], "filtered": []}
    for _ in range(40):
        for name, query in (("directory", "limit=25"), ("search", "limit=25&q=bulk+gear"),
                            ("filtered", "limit=25&category=datasheet&sort=title_asc")):
            started = perf_counter()
            call.ok(200, "GET", f"/v1/documents?{query}", who="auditor")
            timings[name].append((perf_counter() - started) * 1000)
    for name, values in timings.items():
        print(f"{name} p50={percentile(values, 0.5):.1f}ms p95={percentile(values, 0.95):.1f}ms "
              f"max={max(values):.1f}ms over {len(values)} requests with {BULK + 3} documents")
        assert percentile(values, 0.95) < 500, (name, values)


def storage_outage_checks(call, s3, article):
    data = pdf("outage", pad=9)
    document = {"title": "Storage outage", "references": [reference(article)]}
    staged, _ = call.upload(data, document=document, finalize=False, put=False)
    path = f"/v1/documents/uploads/{staged['upload_id']}"
    s3.stop()
    try:
        call.fails(503, "PUT", path + "/content", data, content_type="application/pdf")
        status, _, _ = call.client("GET", "/health/ready", scope=None, bearer=False)
        assert status == 503
    finally:
        s3.start()
    assert call.ok(200, "GET", path)["state"] == "staged"  # the claim was released
    call.ok(200, "PUT", path + "/content", data, content_type="application/pdf")
    s3.stop()
    try:
        call.fails(503, "POST", path + "/finalize")
    finally:
        s3.start()
    done = call.ok(201, "POST", path + "/finalize")
    s3.stop()
    try:
        grant = call.ok(201, "POST", f"/v1/documents/{done['document']['document_id']}/versions/1/download-grants")
        call.fails(503, "POST", grant["redeem_path"], {"grant": grant["grant"]})
    finally:
        s3.start()
    assert call("POST", grant["redeem_path"], {"grant": grant["grant"]})[0] == 200


def uncertain_write_checks(call, s3, article, mongo, internal):
    data = pdf("retry after storage acknowledgement was lost")
    document = {"title": "Recover uncertain intake", "references": [reference(article)]}
    staged, _ = call.upload(data, document=document, finalize=False)
    upload_id = staged["upload_id"]
    path = f"/v1/documents/uploads/{upload_id}"
    selector = json.dumps({"_id": upload_id})
    first_key = stored_objects(s3)[digest(data)]
    # Model interruption after Garage accepted the bytes but before Mongo acknowledged the claim.
    mongo_js(mongo, internal, f'd.document_uploads.updateOne({selector}, '
             '{$set: {state: "writing", claim_until: new Date(0)}})')
    call.ok(200, "PUT", path + "/content", data, content_type="application/pdf")
    record = json.loads(mongo_js(mongo, internal,
                                 f'print(JSON.stringify(d.document_uploads.findOne({selector})))'))
    second_key = record["storage_key"]
    assert record["discarded_keys"] == [first_key] and first_key != second_key
    done = call.ok(201, "POST", path + "/finalize")
    eventually(lambda: s3.get(first_key) is None, "discarded write cleanup", seconds=30)
    # A transport that completes the old PUT much later cannot replace the released object's bytes.
    s3.put(first_key, b"late old PUT")
    mongo_js(mongo, internal,
             f'd.document_uploads.updateOne({selector}, {{$set: {{cleanup_checked_at: new Date(0)}}}})')
    eventually(lambda: s3.get(first_key) is None, "discarded write recheck", seconds=30)
    assert s3.get(second_key) == data
    _, status, _, downloaded = call.download(done["document"]["document_id"], 1)
    assert status == 200 and downloaded == data


def owner_outage_checks(doc_id, md_port, directory, uri, s3, article, data):
    """The service fails closed when an owner cannot answer."""
    dead = socket.socket()
    dead.bind(("127.0.0.1", 0))
    port = dead.getsockname()[1]
    dead.close()
    with documents(uri, directory, s3, {"article": {"host": "127.0.0.1", "port": port,
                                                     "path": "/v1/articles/{id}"}},
                   log="owner-down.log") as down_port:
        down = Docs(down_port)
        call_status = down("GET", f"/v1/documents/{doc_id}")[0]
        assert call_status == 503, call_status
        assert down("POST", f"/v1/documents/{doc_id}/versions/1/download-grants")[0] == 503
    with documents(uri, directory, s3, {}, log="no-owners.log") as none_port:
        assert Docs(none_port)("GET", f"/v1/documents/{doc_id}")[0] == 404  # no owner can authorize it
    with documents(uri, directory, s3, {"article": {"host": "127.0.0.1", "port": md_port,
                                                     "path": "/v1/articles/{id}"}},
                   log="owner-read-only.log") as read_port:
        reader = Docs(read_port)
        assert reader.download(doc_id, 1)[1] == 200
        reader.fails(404, "POST", "/v1/documents/uploads", {
            "command_id": uuid4().hex, "file_name": "read-only.pdf", "media_type": "application/pdf",
            "size_bytes": len(data), "sha256": digest(data),
            "document": {"title": "Read is not attach", "references": [reference(article)]},
        })


def interrupted_upload_checks(uri, directory, s3, owners, mongo, internal, article, doc_id, data):
    released_keys = set(json.loads(mongo_js(mongo, internal, 'print(JSON.stringify(d.document_versions.distinct("storage_key")))')))
    mongo_js(mongo, internal, 'd.document_uploads.updateMany({state: {$ne: "released"}}, {$set: {expires_at: new Date(0)}})')
    with documents(uri, directory, s3, owners, log="short.log", upload_ttl=3, sweep=1) as port:
        short = Docs(port)
        eventually(lambda: set(s3.keys()) == released_keys, "earlier orphan removal", seconds=30)
        document = {"title": "Interrupted upload", "references": [reference(article)]}
        staged_only, _ = short.upload(pdf("never sent", pad=1), document=document, finalize=False, put=False)
        current = short.ok(200, "GET", f"/v1/documents/{doc_id}")["current"]["version"]
        stored_only, _ = short.upload(pdf("never finalized", pad=2), document_id=doc_id,
                                    expected_version=current, finalize=False)
        keys = set(s3.keys()) - released_keys
        assert len(keys) == 1
        (key,) = keys
        selector = json.dumps({"_id": stored_only["upload_id"]})
        mongo_js(mongo, internal, f'd.document_uploads.updateOne({selector}, '
                 '{$set: {state: "writing", expires_at: new Date(0), claim_until: new Date(Date.now() + 60000)}})')
        eventually(lambda: short.ok(200, "GET", f"/v1/documents/uploads/{staged_only['upload_id']}")["state"] == "expired",
                   "short upload expiration", seconds=15)
        assert s3.get(key) is not None, "cleanup must wait for the in-flight write claim"
        # Expired uploads are terminal: they cannot be written or finalized.
        assert short.ok(200, "GET", f"/v1/documents/uploads/{stored_only['upload_id']}")["state"] == "expired"
        short.fails(410, "PUT", f"/v1/documents/uploads/{staged_only['upload_id']}/content", pdf("never sent", pad=1),
                    content_type="application/pdf")
        short.fails(410, "POST", f"/v1/documents/uploads/{stored_only['upload_id']}/finalize")
        mongo_js(mongo, internal,
                 f'd.document_uploads.updateOne({selector}, {{$set: {{claim_until: new Date(0)}}}})')
        eventually(lambda: not (set(s3.keys()) - set(released_keys)), "orphan removal", seconds=30)
        assert short.ok(200, "GET", f"/v1/documents/uploads/{stored_only['upload_id']}")["state"] == "expired"
        def record():
            return json.loads(mongo_js(mongo, internal,
                                       f'print(JSON.stringify(d.document_uploads.findOne({selector})))'))

        assert key == record()["storage_key"]
        s3.put(key, b"write arriving after first delete")
        eventually(lambda: record()["state"] == "cleaned" and s3.get(key) is None,
                   "late write removed by the second pass", seconds=60)
        s3.put(key, b"write arriving after both deletes")
        mongo_js(mongo, internal,
                 f'd.document_uploads.updateOne({selector}, {{$set: {{cleanup_checked_at: new Date(0)}}}})')
        eventually(lambda: set(s3.keys()) == released_keys, "tombstone recheck", seconds=30)
        assert short.ok(200, "GET", f"/v1/documents/{doc_id}")["current"]["version"] == current
        _, status, _, downloaded = short.download(doc_id, 1)
        assert status == 200 and downloaded == data


def cleanup_retry_checks(uri, directory, s3, owners, mongo, internal, article):
    with documents(uri, directory, s3, owners, log="cleanup-seed.log") as port:
        seed, _ = Docs(port).upload(
            pdf("cleanup queue template"),
            document={"title": "Cleanup queue", "references": [reference(article)]},
            put=False, finalize=False,
        )
    prefix = f"{TENANT}/{COMPANY_A}/{seed['upload_id']}"
    # Fill an entire first-delete batch with requests that the proxy will fail.
    blocked = [f"{prefix}/blocked-{n}" for n in range(100)]
    discarded, ready = f"{prefix}/discarded", f"{prefix}/ready"

    def enqueue(keys, offset):
        mongo_js(mongo, internal, f"""
            const seed = d.document_uploads.findOne({{_id: {json.dumps(seed['upload_id'])}}});
            d.document_uploads.insertMany({json.dumps(keys)}.map((key, index) => {{
                const number = index + {offset};
                return {{...seed, _id: `00000000-0000-4000-8000-${{String(number).padStart(12, '0')}}`,
                    command_id: `cleanup-queue-${{number}}`, state: "abandoned", expires_at: new Date(0),
                    storage_key: key, discarded_keys: number === 0 ? [{json.dumps(discarded)}] : []}};
            }}));
        """)

    enqueue(blocked, 0)
    for key in (blocked[0], discarded, ready):
        s3.put(key, b"unpublished synthetic bytes")
    with garage_fault_proxy(s3) as proxy:
        endpoint = f"http://127.0.0.1:{proxy.server_port}"
        refused = {f"/{s3.bucket}/{key}" for key in blocked}
        proxy.rejected_deletes = refused
        with documents(uri, directory, s3, owners, log="cleanup-failed.log", storage_endpoint=endpoint):
            eventually(lambda: refused <= {path for method, path in proxy.calls if method == "DELETE"},
                       "all blocked deletes attempted", seconds=45)
            eventually(lambda: discarded not in s3.keys(), "discarded key removed despite failed current key")
            assert s3.get(blocked[0]) is not None

        enqueue([ready], len(blocked))
        with documents(uri, directory, s3, owners, log="cleanup-resumed.log", storage_endpoint=endpoint):
            eventually(lambda: ready not in s3.keys(), "unattempted orphan removed after restart")
            assert s3.get(blocked[0]) is not None
            proxy.rejected_deletes = set()
            eventually(lambda: blocked[0] not in s3.keys(), "failed delete retried once storage permits it")


def persistence_snapshot(call, doc_id):
    return {
        "document": call.ok(200, "GET", f"/v1/documents/{doc_id}"),
        "versions": call.ok(200, "GET", f"/v1/documents/{doc_id}/versions"),
        "audit": call.ok(200, "GET", f"/v1/documents/{doc_id}/audit?limit=100", who="auditor"),
    }


def audit_checks(call, doc_id):
    audit = call.ok(200, "GET", f"/v1/documents/{doc_id}/audit?limit=100", who="auditor")
    actions = [e["action"] for e in audit["items"]]
    for expected in ("version.release", "download.redeem", "link.add", "link.remove", "document.update"):
        assert expected in actions, (expected, actions)
    denied = [e for e in audit["items"] if e["action"] == "download.redeem" and e["outcome"] == "denied"]
    assert denied, "a copied grant must leave a denial record"
    page = call.ok(200, "GET", f"/v1/documents/{doc_id}/audit?limit=3", who="auditor")
    assert len(page["items"]) == 3 and page["next_cursor"]
    nxt = call.ok(200, "GET", f"/v1/documents/{doc_id}/audit?limit=3&cursor={page['next_cursor']}", who="auditor")
    assert nxt["items"] and nxt["items"][0] not in page["items"]
    call.fails(403, "GET", f"/v1/documents/{doc_id}/audit", who="auditor", scope=(TENANT, COMPANY_B))


def tamper_check(call, s3, article):
    data = pdf("tamper", pad=4)
    _, done = call.upload(data, document={"title": "Tamper check", "references": [reference(article)]})
    doc_id = done["document"]["document_id"]
    key = stored_objects(s3)[digest(data)]
    s3.put(key, pdf("tamper", pad=5))
    grant = call.ok(201, "POST", f"/v1/documents/{doc_id}/versions/1/download-grants")
    status, _, body = call("POST", grant["redeem_path"], {"grant": grant["grant"]})
    assert status == 503 and b"tamper" not in json.dumps(body).encode(), (status, body)
    s3.put(key, data)
    assert call("POST", grant["redeem_path"], {"grant": grant["grant"]})[0] == 200


def main():
    assert BINARY.exists(), f"Build {BINARY} first"
    with TemporaryDirectory() as directory, fixture_s3("documents") as s3, \
            fixture_replica_databases({"master_data": "master_data", "documents": "documents"}) as (uris, mongo, internal):
        identity.DIRECTORY = Path(directory) / "identity"
        identity.KEY = identity.DIRECTORY / "issuer-test.key"
        identity.initialize()
        article_pim.BINARY = Path(os.getenv("MASTER_DATA_BINARY", "target/debug/master-data")).resolve()
        with article_pim.master_data(uris["master_data"], directory, log="master-data.log") as md_port:
            md, owners = Client(md_port), article_owner(md_port)
            with documents(uris["documents"], directory, s3, owners, log="documents.log") as port:
                call = Docs(port)
                assert call.client("GET", "/health/live", scope=None, bearer=False)[0] == 204
                assert call.client("GET", "/health/ready", scope=None, bearer=False)[0] == 204
                article, doc_id, first, second = acceptance_flow(call, md, s3)
                invalid_content_checks(call, s3, article)
                authorization_checks(call, md, article, doc_id)
                grant_checks(call, doc_id, first)
                concurrency_checks(call, s3, doc_id)
                link_checks(call, md, doc_id, article, mongo, internal["master_data"])
                inbox_checks(call, md, s3, article)

                # Exercise the same actor and upload against a real owner loaded
                # with the Article editor permission withdrawn.
                revoked = Path(directory) / "revoked"
                revoked.mkdir()
                policy = json.loads((identity.DIRECTORY / "identity-policy.json").read_text())
                for grant in policy["principals"][WHO["author"]]["grants"]:
                    grant["permissions"].remove("master-data.article.rename")
                revoked_policy = revoked / "policy.json"
                revoked_policy.write_text(json.dumps(policy))
                with article_pim.master_data(uris["master_data"], revoked,
                                             identity_policy=revoked_policy) as revoked_md, \
                        documents(uris["documents"], revoked, s3, article_owner(revoked_md),
                                  log="documents.log") as revoked_docs:
                    attachment_checks(call, Docs(revoked_docs), article, doc_id)
                storage_outage_checks(call, s3, article)
                uncertain_write_checks(call, s3, article, mongo, internal["documents"])
                tamper_check(call, s3, article)
                directory_checks(call, md, article, mongo, internal["master_data"])
                directory_performance(call)
                audit_checks(call, doc_id)
                snapshot = persistence_snapshot(call, doc_id)
            interrupted_upload_checks(uris["documents"], directory, s3, owners, mongo,
                                      internal["documents"], article, doc_id, first)
            cleanup_retry_checks(uris["documents"], directory, s3, owners, mongo,
                                 internal["documents"], article)
            owner_outage_checks(doc_id, md_port, directory, uris["documents"], s3, article, first)

            # Restart persistence: metadata, versions, audit and bytes survive.
            with documents(uris["documents"], directory, s3, owners, log="restart.log") as port:
                call = Docs(port)
                assert persistence_snapshot(call, doc_id)["document"] == snapshot["document"]
                assert persistence_snapshot(call, doc_id)["versions"] == snapshot["versions"]
                _, status, _, body = call.download(doc_id, 1)
                assert status == 200 and body == first
                _, status, _, body = call.download(doc_id, 2)
                assert status == 200 and body == second

            # Wrong storage credentials: content fails closed and nothing leaks.
            wrong = "wrong-" + uuid4().hex
            with documents(uris["documents"], directory, s3, owners, log="wrong-secret.log", secret=wrong) as port:
                call = Docs(port)
                assert call("GET", f"/v1/documents/{doc_id}")[0] == 200
                grant = call.ok(201, "POST", f"/v1/documents/{doc_id}/versions/1/download-grants")
                status, _, body = call("POST", grant["redeem_path"], {"grant": grant["grant"]})
                assert status == 503 and wrong not in json.dumps(body), (status, body)
                assert call.client("GET", "/health/ready", scope=None, bearer=False)[0] == 503
            assert wrong not in (Path(directory) / "wrong-secret.log").read_text()
        log = (Path(directory) / "documents.log").read_text()
        assert not any(secret in log for secret in (first.decode("latin1")[:30],)), "document content in log"
    print(f"Contract shapes checked: {len(checked)}" if API else "Contract shapes not checked (jsonschema missing)")
    print("Documents integration passed")


if __name__ == "__main__":
    main()
