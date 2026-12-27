"""Answer from documents: a synthetic PDF data sheet is indexed in the background, found by
keywords without an embedding model, ranked by meaning with a loopback embedding model, and
cited with its page by the assistant.

Runs the built Documents and Registry binaries against a disposable Mongo replica set and a
digest-pinned Garage object store. A synthetic owner authorizes the two article references:
the reader may see the motor, not the confidential prototype, so its passages never reach
them. One loopback model fixture serves embeddings to Documents and chat to Registry. Usage,
from base64 import b64decode
from the repository root:

    cargo build -p documents -p registry && python3 tests/integration/document_search.py
"""

import base64
from contextlib import contextmanager
from hashlib import sha256
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
import os
from pathlib import Path
import socket
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic, sleep
from urllib.parse import urlsplit
from uuid import uuid4

import identity_fixture as identity
from fixture_mongo import fixture_replica_databases
from fixture_s3 import fixture_s3
from model_protocol import said, tool_call, tool_results
from observer_registry import call, registry, setup

TARGET = Path(os.getenv("CARGO_TARGET_DIR", Path(__file__).resolve().parents[2] / "target")).resolve()
SCOPE = (identity.TENANT, identity.ORGANIZATION)
MOTOR = "5b0e3c1a-7f42-4d8e-9a61-3c2b1d0e9f71"
PROTOTYPE = "5b0e3c1a-7f42-4d8e-9a61-3c2b1d0e9f72"
AUTHOR, READER, EDITOR = "synthetic-writer", "synthetic-reader", "synthetic-editor"
READ = ["documents.document.read", "documents.version.read"]
EMBEDDING_TOKEN = "synthetic-embedding-token-0123456789"
SEMANTIC = "How much turning force does the drive deliver?"
# The mock model's meaning: words of one concept share a dimension.
CONCEPTS = {"torque": 0, "turning": 0, "force": 0, "nm": 0, "speed": 1, "rpm": 1,
            "payment": 2, "days": 2, "motor": 3, "drive": 3}


def pdf(pages):
    """A synthetic multi-page PDF with Helvetica text on positioned (Td) lines."""
    objects = ["<< /Type /Catalog /Pages 2 0 R >>", None,
               "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>"]
    kids = []
    for lines in pages:
        operations = ["BT", "/F1 12 Tf"]
        for index, line in enumerate(lines):
            operations += [f"72 {700 if index == 0 else -20} Td", f"({line}) Tj"]
        stream = "\n".join(operations + ["ET"])
        objects.append(f"<< /Length {len(stream)} >>\nstream\n{stream}\nendstream")
        objects.append(f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
                       f"/Resources << /Font << /F1 3 0 R >> >> /Contents {len(objects)} 0 R >>")
        kids.append(f"{len(objects)} 0 R")
    objects[1] = f"<< /Type /Pages /Kids [{' '.join(kids)}] /Count {len(kids)} >>"
    out, offsets = b"%PDF-1.4\n", []
    for number, body in enumerate(objects, 1):
        offsets.append(len(out))
        out += f"{number} 0 obj\n{body}\nendobj\n".encode()
    xref = len(out)
    out += f"xref\n0 {len(objects) + 1}\n0000000000 65535 f \n".encode()
    out += b"".join(f"{offset:010d} 00000 n \n".encode() for offset in offsets)
    out += f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
    return out


def data_sheet(torque):
    return pdf([["Synthetic motor SM-48", "Data sheet", "Manufacturer: Synthetic Works"],
                [f"Max. torque: {torque} Nm", "Motor speed: 3000 rpm"]])


SUPPLIER_TERMS = (b"Supplier terms for the confidential prototype CP-9.\n"
                  b"Max. torque of the confidential prototype: 99 Nm.\n"
                  b"Payment within 30 days net.\n")


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def subject_of(authorization):
    payload = authorization.removeprefix("Bearer ").split(".")[1]
    return json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))["sub"]


@contextmanager
def serve(handler):
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server.server_port
        finally:
            server.shutdown()
            thread.join(timeout=5)


def reply(handler, status, body=None):
    data = b"" if body is None else json.dumps(body).encode()
    handler.send_response(status)
    if body is not None:
        handler.send_header("Content-Type", "application/json")
    handler.send_header("Content-Length", str(len(data)))
    handler.end_headers()
    handler.wfile.write(data)


@contextmanager
def article_owner():
    """Master Data stand-in: the reader may read the motor, not the prototype."""
    class Owner(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            assert self.headers["X-Nabs-Tenant"] == identity.TENANT
            subject = subject_of(self.headers["Authorization"])
            parts = urlsplit(self.path).path.split("/")
            article = parts[3] if len(parts) > 3 else ""
            known = article in (MOTOR, PROTOTYPE)
            if not known or (subject != AUTHOR and article == PROTOTYPE):
                return reply(self, 404, {"type": "about:blank", "title": "Not Found", "status": 404})
            if parts[-1] == "document-attach-check":
                return reply(self, 204 if subject == AUTHOR else 403)
            reply(self, 200, {"article_id": article})

    with serve(Owner) as port:
        yield port


def vector(text):
    values = [0.0] * 8
    for word in "".join(c if c.isalnum() else " " for c in text.lower()).split():
        if word in CONCEPTS:
            values[CONCEPTS[word]] += 1.0
    values[7] = 0.1
    norm = math.sqrt(sum(v * v for v in values))
    return [v / norm for v in values]


@contextmanager
def model():
    """Embeddings for Documents and a scripted assistant for Registry."""
    seen = {"embeddings": [], "prompts": []}

    class Model(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.path == "/v1/embeddings":
                assert self.headers["Authorization"] == f"Bearer {EMBEDDING_TOKEN}"
                seen["embeddings"].append((request["model"], request["input"]))
                return reply(self, 200, {"data": [{"embedding": vector(request["input"])}],
                                         "usage": {"prompt_tokens": 8}})
            assert self.path == "/v1/chat/completions", self.path
            results = tool_results(request["messages"])
            seen["prompts"].append(results)
            if not results:
                output = tool_call("search_documents", {"query": "max torque motor SM-48"})
            else:
                passages = results[0]["data"]["passages"]
                best = passages[0]
                torque = best["snippet"].split("torque: ")[1].split(" ")[0]
                output = said(f"SM-48 has a max. torque of {torque} Nm (data sheet, page {best['page']}).")
            reply(self, 200, {"choices": [{"message": output,
                                           "finish_reason": "stop"}]})

    with serve(Model) as port:
        yield port, seen


@contextmanager
def documents(directory, uri, s3, owner_port, port, *, embedding=None, log):
    secret = directory / "s3-secret"
    secret.write_text(s3.secret_key)
    owners = directory / "owners.json"
    owners.write_text(json.dumps({"article": {
        "host": "127.0.0.1", "port": owner_port, "path": "/v1/articles/{id}",
        "attach_path": "/v1/articles/{id}/document-attach-check"}}))
    env = {
        "PATH": os.environ["PATH"], "DOCUMENTS_MONGODB_URI": uri,
        "NABS_IDENTITY_POLICY": str(identity.DIRECTORY / "identity-policy.json"),
        "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
        "NABS_BIND": f"127.0.0.1:{port}",
        "DOCUMENTS_STORAGE_ENDPOINT": s3.endpoint, "DOCUMENTS_STORAGE_BUCKET": s3.bucket,
        "DOCUMENTS_STORAGE_REGION": "garage", "DOCUMENTS_STORAGE_ACCESS_KEY_ID": s3.access_key,
        "DOCUMENTS_STORAGE_SECRET_ACCESS_KEY_FILE": str(secret),
        "DOCUMENTS_ENTITY_OWNERS": str(owners), "DOCUMENTS_INDEX_SECONDS": "1",
    }
    if embedding is not None:
        config = directory / "embedding.json"
        config.write_text(json.dumps(embedding))
        env["DOCUMENTS_EMBEDDING_CONFIG"] = str(config)
    output = directory / log
    with output.open("wb") as sink, subprocess.Popen(
            [str(TARGET / "debug" / "documents")], env=env, stdout=sink, stderr=sink) as process:
        try:
            started = monotonic()
            while True:
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=0.25):
                        break
                except OSError:
                    assert process.poll() is None, output.read_text()
                    assert monotonic() - started < 30, "Documents did not listen"
                    sleep(0.1)
            yield
        finally:
            process.kill()
    text = output.read_text()
    for private in (s3.secret_key, EMBEDDING_TOKEN, "torque", "Synthetic Works", "prototype"):
        assert private not in text, f"Documents logged private text: {private}"


class Docs:
    def __init__(self, port):
        self.port = port

    def __call__(self, method, path, body=None, *, who=AUTHOR, scope=SCOPE, content_type=None):
        headers = {"Authorization": "Bearer " + identity.token(subject=who),
                   "X-Nabs-Tenant": scope[0], "X-Nabs-Organization": scope[1]}
        if isinstance(body, dict):
            body, content_type = json.dumps(body).encode(), "application/json"
        if content_type:
            headers["Content-Type"] = content_type
        connection = HTTPConnection("127.0.0.1", self.port, timeout=15)
        try:
            connection.request(method, path, body, headers)
            response = connection.getresponse()
            data = response.read()
            return response.status, json.loads(data) if data else None
        finally:
            connection.close()

    def ok(self, expected, *args, **kwargs):
        status, body = self(*args, **kwargs)
        assert status == expected, (args, status, body)
        return body

    def upload(self, data, media, name, *, document=None, document_id=None, expected_version=None):
        declaration = {"command_id": uuid4().hex, "file_name": name, "media_type": media,
                       "size_bytes": len(data), "sha256": sha256(data).hexdigest()}
        if document:
            declaration["document"] = document
        else:
            declaration |= {"document_id": document_id, "expected_version": expected_version}
        staged = self.ok(201, "POST", "/v1/documents/uploads", declaration)
        upload = f"/v1/documents/uploads/{staged['upload_id']}"
        self.ok(200, "PUT", upload + "/content", data, content_type=media)
        return self.ok(201, "POST", upload + "/finalize")["document"]["document_id"]

    def search(self, query, *, who=AUTHOR, status=200, **options):
        return self.ok(status, "POST", "/v1/documents/search", {"query": query, **options}, who=who)


def eventually(check, what, seconds=60):
    deadline = monotonic() + seconds
    while True:
        result = check()
        if result:
            return result
        assert monotonic() < deadline, f"timed out waiting for {what}"
        sleep(0.25)


def pages(result):
    return [(p["document_id"], p["version"], p["page"]) for p in result["passages"]]


# A picture of one dot.
DOT = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg=="


def keyword_search(docs):
    """No embedding model: finalize returns at once, the indexer makes the text searchable."""
    sheet = docs.upload(data_sheet(12), "application/pdf", "sm-48.pdf", document={
        "title": "SM-48 data sheet", "references": [{"kind": "article", "id": MOTOR}]})
    terms = docs.upload(SUPPLIER_TERMS, "text/plain", "terms.txt", document={
        "title": "Prototype supplier terms", "references": [{"kind": "article", "id": PROTOTYPE}]})
    found = eventually(lambda: docs.search("What is the max. torque of motor SM-48?")["passages"]
                       and docs.search("payment days")["passages"], "the keyword index")
    result = docs.search("What is the max. torque of motor SM-48?")
    assert result["ranking"] == "keyword" and not result["incomplete"], result
    best = result["passages"][0]
    assert (best["document_id"], best["version"], best["page"]) == (sheet, 1, 2), result
    assert "Max. torque: 12 Nm" in best["snippet"] and best["title"] == "SM-48 data sheet"
    assert best["download_grant_path"] == f"/v1/documents/{sheet}/versions/1/download-grants"
    assert {p["document_id"] for p in result["passages"]} == {sheet, terms}, result
    assert found and docs.search("payment days")["passages"][0]["page"] is None
    # A file is found by its name, also one without any text.
    drawing = docs.upload(base64.b64decode(DOT), "image/png", "bracket-7781.png", document={
        "title": "Synthetic bracket", "references": [{"kind": "article", "id": PROTOTYPE}]})
    named = eventually(lambda: docs.search("bracket-7781")["passages"], "the file name")
    assert named[0]["document_id"] == drawing, named
    # Without a model, a question in other words finds nothing.
    assert docs.search(SEMANTIC)["passages"] == []
    return sheet, terms


def permissions(docs, sheet, terms):
    # The reader may read the motor but not the prototype: its passages never appear.
    assert docs.search("confidential prototype CP-9", who=READER)["passages"] == []
    assert docs.search("confidential prototype CP-9")["passages"][0]["document_id"] == terms
    reader = docs.search("What is the max. torque of motor SM-48?", who=READER)
    assert {p["document_id"] for p in reader["passages"]} == {sheet}, reader
    # Search needs both document and content (version) read grants, in the verified scope.
    docs.search("torque", who=EDITOR, status=403)
    docs.ok(403, "POST", "/v1/documents/search", {"query": "torque"},
            scope=(identity.OTHER_TENANT, identity.ORGANIZATION))
    docs.search("", status=422)
    docs.search("torque", limit=11, status=422)
    docs.ok(422, "POST", "/v1/documents/search", {"query": "torque", "extra": 1})


def link_changes(docs, sheet):
    """Read permission is decided at search time from the document's current links."""
    question = "What is the max. torque of motor SM-48?"
    revision = docs.ok(200, "GET", f"/v1/documents/{sheet}")["revision"]
    linked = docs.ok(200, "POST", f"/v1/documents/{sheet}/links", {
        "expected_revision": revision, "reference": {"kind": "article", "id": PROTOTYPE}})
    docs.ok(404, "GET", f"/v1/documents/{sheet}", who=READER)
    assert docs.search(question, who=READER)["passages"] == []
    assert docs.search(question)["passages"][0]["document_id"] == sheet
    docs.ok(200, "DELETE", f"/v1/documents/{sheet}/links/article/{PROTOTYPE}"
            f"?expected_revision={linked['revision']}")
    reader = docs.search(question, who=READER)
    assert {p["document_id"] for p in reader["passages"]} == {sheet}, reader


def new_version(docs, sheet):
    docs.upload(data_sheet(15), "application/pdf", "sm-48-b.pdf", document_id=sheet, expected_version=1)
    def indexed():
        result = docs.search("max torque SM-48")
        return result["passages"] and result["passages"][0]["version"] == 2 and result

    result = eventually(indexed, "version 2 in the index")
    assert all(p["version"] == 2 for p in result["passages"] if p["document_id"] == sheet), result
    assert "15 Nm" in result["passages"][0]["snippet"]


def semantic_search(docs, seen, name):
    def ready():
        # Embedding runs in batches: wait until the data sheet's page 2 has its vector.
        result = docs.search(SEMANTIC)
        return any(p["page"] == 2 for p in result["passages"]) and result

    result = eventually(ready, f"embeddings of {name}")
    assert result["ranking"] == "hybrid", result
    assert result["passages"][0]["page"] == 2, result
    # A search by keywords only reaches no embedding model.
    asked = len(seen["embeddings"])
    assert docs.search(SEMANTIC, ranking="keyword")["ranking"] == "keyword"
    assert [text for _, text in seen["embeddings"][asked:] if text == SEMANTIC] == []
    embedded = {text for model, text in seen["embeddings"] if model == name and text != SEMANTIC}
    assert any("Max. torque: 15 Nm" in text for text in embedded), embedded
    return result


def assistant(env, directory, docs_port, owner_port, model_port, seen, sheet):
    config = directory / "workspace.json"
    config.write_text(json.dumps({
        "master_data": f"127.0.0.1:{owner_port}", "inventory": f"127.0.0.1:{owner_port}",
        "documents": f"127.0.0.1:{docs_port}",
        "model": {
            "scope": {"tenant": identity.TENANT, "organizations": [identity.ORGANIZATION]},
            "egress": "loopback_no_upstream", "calls_per_minute": 10,
            "routes": {"assistant": "fixture"},
            "profiles": {"fixture": {"capability": "text", "json_mode": True, "cost": "free", "openai": {
                "endpoint": f"127.0.0.1:{model_port}", "model": "synthetic-assistant",
                "max_input_tokens": 8192}}},
            "assistant": {"limits": {"max_request_tokens": 36864}},
            "budget": {"monthly_limit_micro_eur": 1_000_000, "public_demo": True},
        }}))
    with registry(env | {"NABS_WORKSPACE_INTENT_CONFIG": str(config)}) as (port, _):
        for who in (AUTHOR, READER):
            _, answer = call(port, (200,), "/v1/workspace/goals", subject=who, body={
                "text": "What is the max. torque of motor SM-48?", "mode": "assistant_v1",
                "allow_model": True})
            assert answer["source"] == "model" and answer["grounding"] == "verified", answer
            assert answer["answer"] == "SM-48 has a max. torque of 15 Nm (data sheet, page 2).", answer
            assert answer["sources"] == [{
                "service": "documents", "resource": "document", "id": sheet,
                "label": "SM-48 data sheet", "version": 2, "page": 2, "basis": "document",
                "api": f"/v1/documents/{sheet}/versions/2"}], answer
            searched = answer["steps"][0]["data"]["passages"]
            assert answer["steps"][0]["tool"] == "search_documents"
            if who == READER:
                assert {p["document_id"] for p in searched} == {sheet}, searched
        # Without the content grant there is nothing the assistant may read for this person.
        prompts = len(seen["prompts"])
        call(port, (403,), "/v1/workspace/goals", subject=EDITOR, body={
            "text": "What is the max. torque of motor SM-48?", "mode": "assistant_v1",
            "allow_model": True})
        assert len(seen["prompts"]) == prompts


def exercise(uris, directory, s3):
    env = setup(directory, uris["registry"])
    policy_path = Path(env["NABS_IDENTITY_POLICY"])
    policy = json.loads(policy_path.read_text())

    def grant(*permissions):
        return [{"tenant_id": identity.TENANT, "organization_id": identity.ORGANIZATION,
                 "permissions": list(permissions)}]

    policy["principals"][AUTHOR]["grants"] = grant("documents.upload", "documents.link.write", *READ)
    policy["principals"][READER]["grants"] = grant(*READ)
    policy["principals"][EDITOR]["grants"] = grant("documents.document.read")
    policy_path.write_text(json.dumps(policy))
    docs_port = free_port()
    docs = Docs(docs_port)

    def embedding(name):
        token = directory / "embedding-token"
        token.write_text(EMBEDDING_TOKEN + "\n")
        return {"endpoint": f"127.0.0.1:{model_port}", "model": name, "dimensions": 8,
                "max_input_tokens": 512, "secret_file": str(token)}

    with article_owner() as owner_port, model() as (model_port, seen):
        with documents(directory, uris["documents"], s3, owner_port, docs_port, log="keyword.log"):
            sheet, terms = keyword_search(docs)
            permissions(docs, sheet, terms)
            link_changes(docs, sheet)
            new_version(docs, sheet)
        assert seen["embeddings"] == []
        with documents(directory, uris["documents"], s3, owner_port, docs_port,
                       embedding=embedding("synthetic-embed-a"), log="embed-a.log"):
            semantic_search(docs, seen, "synthetic-embed-a")
            # Meaning never widens access.
            assert docs.search("confidential prototype CP-9", who=READER)["passages"] == []
        # A different model makes the stored vectors incompatible: they are rebuilt.
        with documents(directory, uris["documents"], s3, owner_port, docs_port,
                       embedding=embedding("synthetic-embed-b"), log="embed-b.log"):
            semantic_search(docs, seen, "synthetic-embed-b")
            assistant(env, directory, docs_port, owner_port, model_port, seen, sheet)


if __name__ == "__main__":
    with (
        fixture_replica_databases({"documents": "documents", "registry": "registry"}) as (uris, _, _),
        fixture_s3(bucket="documents") as s3,
        TemporaryDirectory(prefix="document-search-") as directory,
    ):
        exercise(uris, Path(directory), s3)
    print("Document search: background indexing, keyword search without a model, hybrid "
          "ranking with embeddings, reindexing on a model change, read permissions and cited "
          "assistant answers passed")
