"""Exercise article images, policy, lifecycle, substitutions and the combined catalog.

Runs the built Master Data binary against a disposable Mongo replica set and a
real S3-compatible object store (digest-pinned Garage, see fixture_s3.py). Both run
in Docker. Usage, from the repository root:

    cargo build -p master-data && python3 tests/integration/article_pim.py
"""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from hashlib import sha256
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import base64
import socket
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Event, Thread
from time import monotonic, perf_counter, sleep
from urllib.parse import urlencode
from uuid import UUID, uuid4, uuid5, NAMESPACE_URL
import zlib

from article_rows import with_search_keys
import identity_fixture as identity
from fixture_mongo import fixture_replica_set
from fixture_s3 import fixture_s3

BINARY = Path(os.getenv("MASTER_DATA_BINARY", "target/debug/master-data")).resolve()
TENANT, COMPANY_A, COMPANY_B, OTHER_TENANT = (
    identity.TENANT, identity.ORGANIZATION, identity.OTHER_ORGANIZATION, identity.OTHER_TENANT,
)
BULK = 10_000
MAX_IMAGE_BYTES = 1024 * 1024


def png(width=4, height=3, shade=0):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    rows = b"".join(b"\x00" + bytes([shade] * width) for _ in range(height))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 0, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))


def big_png(width, height):
    """A valid, highly compressible grayscale PNG that is large once decoded."""
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    packer, row = zlib.compressobj(9), b"\x00" * (width + 1)
    data = b"".join(packer.compress(row) for _ in range(height)) + packer.flush()
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 0, 0, 0, 0))
            + chunk(b"IDAT", data) + chunk(b"IEND", b""))


def png_without_pixels(width=4, height=3):
    """Signature, header and end marker only: structurally plausible, not an image."""
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 0, 0, 0, 0))
            + chunk(b"IEND", b""))


def webp_without_picture():
    """A VP8X container that declares a canvas but carries no picture data."""
    body = b"WEBP" + b"VP8X" + struct.pack("<I", 10) + bytes([0, 0, 0, 0]) + (15).to_bytes(3, "little") + (11).to_bytes(3, "little")
    return b"RIFF" + struct.pack("<I", len(body)) + body


# Real encoder output (16x12 pictures), so decoders must accept them as genuine images.
JPEG = base64.b64decode(
    "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAA0JCgsKCA0LCgsODg0PEyAVExISEyccHhcgLikxMC4pLSwzOko+MzZGNywtQFdB"
    "RkxOUlNSMj5aYVpQYEpRUk//2wBDAQ4ODhMREyYVFSZPNS01T09PT09PT09PT09PT09PT09PT09PT09PT09PT09PT09PT09P"
    "T09PT09PT09PT09PT0//wAARCAAMABADASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAA"
    "AgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6"
    "Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXG"
    "x8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREA"
    "AgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5"
    "OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPE"
    "xcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwDkrXS+ny1r22l9PlrVtrePj5a17a3j4+Wo"
    "hUZngMwnof/Z"
)
WEBP = base64.b64decode(
    "UklGRkQAAABXRUJQVlA4IDgAAACwAQCdASoQAAwAAoBCJbACdAEOtOvAAP77GQXn2whfJRU6sN+TmAOCobe7qfnMzH/f1DPX"
    "zIAAAA=="
)


def server_environment(mongo_uri, port):
    return {
        "PATH": os.environ["PATH"], "MASTER_DATA_MONGODB_URI": mongo_uri,
        "NABS_IDENTITY_POLICY": str(identity.DIRECTORY / "identity-policy.json"),
        "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
        "NABS_BIND": f"127.0.0.1:{port}",
    }


def invalid_startup_checks(mongo_uri):
    marker = "synthetic-private-config"
    cases = (
        ("MASTER_DATA_MONGODB_URI", "", "MASTER_DATA_MONGODB_URI"),
        ("MASTER_DATA_MONGODB_URI", f"wrong-scheme://{marker}@127.0.0.1", "InvalidConfiguration"),
        ("NABS_BIND", marker, "NABS_BIND must be a socket address"),
        ("MASTER_DATA_IMAGE_STORAGE_ENDPOINT", "http://127.0.0.1:3900",
         "MASTER_DATA_IMAGE_STORAGE_BUCKET is required"),
    )
    for key, value, diagnostic in cases:
        env = server_environment(mongo_uri, 0)
        env[key] = value
        result = subprocess.run([str(BINARY)], env=env, capture_output=True, text=True, timeout=30)
        assert result.returncode == 1 and diagnostic in result.stderr, (key, result.returncode)
        assert marker not in result.stderr + result.stdout, (key, "configuration leaked")


@contextmanager
def master_data(mongo_uri, directory, s3=None, *, log="server.log", secret=None,
                startup_timeout=30, identity_policy=None, storage_endpoint=None, environment=None):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    env = server_environment(mongo_uri, port) | (environment or {})
    if identity_policy is not None:
        env["NABS_IDENTITY_POLICY"] = str(identity_policy)
    if s3 is not None:
        secret_file = Path(directory) / "s3-secret"
        secret_file.write_text(secret or s3.secret_key)
        env |= {
            "MASTER_DATA_IMAGE_STORAGE_ENDPOINT": storage_endpoint or s3.endpoint,
            "MASTER_DATA_IMAGE_STORAGE_BUCKET": s3.bucket,
            "MASTER_DATA_IMAGE_STORAGE_REGION": "garage",
            "MASTER_DATA_IMAGE_STORAGE_ACCESS_KEY_ID": s3.access_key,
            "MASTER_DATA_IMAGE_STORAGE_SECRET_ACCESS_KEY_FILE": str(secret_file),
            "MASTER_DATA_IMAGE_MAX_BYTES": str(MAX_IMAGE_BYTES),
            "MASTER_DATA_IMAGE_SWEEP_SECONDS": "1",
        }
    output = Path(directory) / log
    with output.open("wb") as sink, subprocess.Popen(
        [str(BINARY)], env=env, stdout=sink, stderr=sink,
    ) as proc:
        try:
            started = monotonic()
            while True:
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=0.25):
                        break
                except OSError:
                    status = proc.poll()
                    if status is not None:
                        raise RuntimeError(
                            f"Master Data exited before listening ({log}, status {status}):\n"
                            f"{output.read_text()}"
                        ) from None
                    if monotonic() - started >= startup_timeout:
                        raise TimeoutError(
                            f"Master Data did not listen within {startup_timeout}s ({log}):\n"
                            f"{output.read_text()}"
                        ) from None
                    sleep(0.1)
            print(f"Master Data listening after {monotonic() - started:.1f}s ({log})", flush=True)
            yield port
            proc.terminate()
            assert proc.wait(timeout=10) == 0, f"Master Data failed to drain on SIGTERM ({log})"
        finally:
            if proc.poll() is None:
                proc.kill()
    if s3 is not None:
        assert s3.secret_key not in output.read_text(), "secret leaked into service log"


class Client:
    def __init__(self, port):
        self.port = port

    def __call__(self, method, path, body=None, *, subject="synthetic-article-steward",
                 scope=(TENANT, COMPANY_A), content_type=None, bearer=True):
        headers = {"Accept": "application/json"}
        if bearer:
            headers["Authorization"] = "Bearer " + identity.token(subject=subject)
        if scope:
            headers["X-Nabs-Tenant"], headers["X-Nabs-Organization"] = scope
        if isinstance(body, (dict, list)):
            body, content_type = json.dumps(body).encode(), content_type or "application/json"
        if content_type:
            headers["Content-Type"] = content_type
        connection = HTTPConnection("127.0.0.1", self.port, timeout=15)
        try:
            connection.request(method, path, body, headers)
            response = connection.getresponse()
            data = response.read()
            kind = response.getheader("Content-Type", "")
            parsed = json.loads(data) if data and "json" in kind else data
            return response.status, {k.lower(): v for k, v in response.getheaders()}, parsed
        finally:
            connection.close()

    def ok(self, expected, *args, **kwargs):
        status, headers, body = self(*args, **kwargs)
        assert status == expected, (args, status, body)
        return body


def register(call, sku, name, scope=(TENANT, COMPANY_A), **extra):
    return call.ok(201, "POST", "/v1/articles:register", {"sku": sku, "name": name, **extra}, scope=scope)


def management(call, article, **kwargs):
    return call.ok(200, "GET", f"/v1/articles/{article['id']}/management", **kwargs)


def catalog(call, **body):
    scope = body.pop("scope", (TENANT, COMPANY_A))
    return call.ok(200, "POST", "/v1/articles:catalog", body, scope=scope, subject=body.pop("subject", "synthetic-article-steward"))


def catalog_all(call, **body):
    items, after = [], None
    while True:
        page = catalog(call, **body, limit=50, **({"after": after} if after else {}))
        items += page["items"]
        after = page["next_after"]
        if not after:
            return items


def seed_bulk(mongo, uri):
    """Insert 10,000 articles for company A directly (most without management facts)."""
    rows = []
    for i in range(BULK):
        row = {"_id": f"00000000-0538-4000-8000-{i:012x}", "tenant_id": TENANT, "organization_id": COMPANY_A,
               "created_by": identity.ACTOR, "schema_version": 1, "revision": 1,
               "created_at": "2026-01-01T00:00:00Z", "sku": f"BULK-{i:05d}",
               "name": "Bulk motor" if i % 10 == 0 else "Bulk fitting"}
        if i % 2 == 0:
            state = "obsolete" if i % 7 == 0 else "phase_out" if i % 11 == 0 else "active"
            row["management"] = {"lifecycle": state,
                                 "standard_kind": "standard_part" if i % 3 == 0 else "regular",
                                 "standard_references": ["DIN 933"] if i % 3 == 0 else [],
                                 "preferred": state == "active" and i % 20 == 0,
                                 "image_count": 1 if i % 4 == 0 else 0, "images_revision": 0,
                                 "replacement_count": 1 if state == "obsolete" and i % 14 == 0 else 0}
        rows.append(with_search_keys(row))
    batches = "\n".join(f"dbm.articles.insertMany({json.dumps(rows[start:start + 500])});"
                         for start in range(0, BULK, 500))
    code = f"""
        const dbm = new Mongo({json.dumps(uri)}).getDB("master_data");
        {batches}
        print(dbm.articles.countDocuments({{}}));
    """
    assert mongo(code).strip() == str(BULK)


def bulk_expectations():
    rows = []
    for i in range(BULK):
        facts = {"lifecycle": "active", "kind": "regular", "preferred": False, "image": False, "replacement": False}
        if i % 2 == 0:
            state = "obsolete" if i % 7 == 0 else "phase_out" if i % 11 == 0 else "active"
            facts = {"lifecycle": state, "kind": "standard_part" if i % 3 == 0 else "regular",
                     "preferred": state == "active" and i % 20 == 0, "image": i % 4 == 0,
                     "replacement": state == "obsolete" and i % 14 == 0}
        rows.append({"sku": f"BULK-{i:05d}", "name": "Bulk motor" if i % 10 == 0 else "Bulk fitting", **facts})
    return rows


def bulk_checks(call):
    rows = bulk_expectations()

    def expect(predicate, **body):
        want = sorted(row["sku"] for row in rows if predicate(row))
        started = perf_counter()
        got = [item["sku"] for item in catalog_all(call, sort="sku", **body)]
        elapsed = perf_counter() - started
        assert got == want, (body, len(got), len(want))
        return len(got), elapsed

    runs = {
        "preferred motors": expect(lambda r: r["preferred"] and r["name"] == "Bulk motor",
                                   query="motor", filters={"preferred": True}),
        "active standard parts": expect(lambda r: r["lifecycle"] == "active" and r["kind"] == "standard_part",
                                        filters={"lifecycle": ["active"], "standard_kind": ["standard_part"]}),
        "obsolete with replacement": expect(lambda r: r["lifecycle"] == "obsolete" and r["replacement"],
                                            filters={"lifecycle": ["obsolete"], "has_replacement": True}),
        "without image": expect(lambda r: not r["image"], filters={"has_image": False}),
        "standard reference": expect(lambda r: r["kind"] == "standard_part",
                                     filters={"standard_reference": "din 933"}),
    }
    assert all(count > 0 for count, _ in runs.values()), runs
    # Name ordering with a SKU tie-break, and a full unfiltered walk across 200 pages.
    by_name = [item["sku"] for item in catalog_all(call, sort="name", filters={"preferred": True})]
    want = [r["sku"] for r in sorted((r for r in rows if r["preferred"]), key=lambda r: (r["name"], r["sku"]))]
    assert by_name == want
    started = perf_counter()
    everything = catalog_all(call, sort="sku")
    walk = perf_counter() - started
    assert [item["sku"] for item in everything][:BULK] == sorted(row["sku"] for row in rows)[:len(everything)]
    assert len({item["id"] for item in everything}) == len(everything) >= BULK
    for item in everything[:200]:
        assert set(item["management"]) >= {"lifecycle", "preferred", "has_image", "standard_kind"}
    legacy = next(item for item in everything if item["sku"] == "BULK-00001")
    assert legacy["management"]["lifecycle"] == "active" and legacy["management"]["preferred"] is False
    print("Bulk catalog workload:", {name: f"{count} hits in {seconds * 1000:.0f} ms" for name, (count, seconds) in runs.items()},
          f"full walk {walk:.1f}s")


def percentile(values, fraction):
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(len(ordered) * fraction))]


def performance_report(call, mongo, internal):
    """First-page latency of each representative catalog query and its MongoDB plan.

    The first page is what a screen waits for; walking every page of a 7,500-hit
    result is 150 sequential requests and is reported separately by bulk_checks.
    """
    queries = {
        "without image": ({"has_image": False}, {"management.image_count": {"$in": [0, None]}}),
        "with image": ({"has_image": True}, {"management.image_count": {"$gt": 0}}),
        "preferred": ({"preferred": True}, {"management.preferred": True}),
        "active standard parts": (
            {"lifecycle": ["active"], "standard_kind": ["standard_part"]},
            {"management.lifecycle": {"$in": ["active", None]},
             "management.standard_kind": {"$in": ["standard_part"]}}),
        "obsolete with replacement": (
            {"lifecycle": ["obsolete"], "has_replacement": True},
            {"management.lifecycle": {"$in": ["obsolete"]}, "management.replacement_count": {"$gt": 0}}),
        "standard reference DIN 933": (
            {"standard_reference": "din 933"}, {"management.standard_references": "DIN 933"}),
    }
    report = []
    for name, (filters, match) in queries.items():
        call.ok(200, "POST", "/v1/articles:catalog", {"filters": filters, "sort": "sku", "limit": 25})
        samples = []
        for _ in range(30):
            started = perf_counter()
            page = catalog(call, filters=filters, sort="sku", limit=25)
            samples.append((perf_counter() - started) * 1000)
        assert len(page["items"]) == 25 and page["next_after"], name
        plan = json.loads(db(mongo, internal, f"""
            const match = Object.assign({{tenant_id: {json.dumps(TENANT)}, organization_id: {json.dumps(COMPANY_A)}}},
                {json.dumps(match)});
            const out = d.articles.aggregate([{{$match: match}}, {{$sort: {{sku: 1}}}}, {{$limit: 26}}],
                {{explain: "executionStats", collation: {{locale: "simple"}}}});
            const cursor = out.stages ? out.stages[0].$cursor : out;
            const stats = cursor.executionStats;
            let stage = cursor.queryPlanner.winningPlan, names = [];
            while (stage) {{ names.push(stage.stage + (stage.indexName ? "(" + stage.indexName + ")" : ""));
                stage = stage.inputStage || (stage.inputStages && stage.inputStages[0]); }}
            print(JSON.stringify({{keys: stats.totalKeysExamined, docs: stats.totalDocsExamined,
                returned: stats.nReturned, plan: names.join(" > ")}}));"""))
        report.append((name, percentile(samples, 0.5), percentile(samples, 0.95), plan))
    for name, p50, p95, plan in report:
        print(f"  first page of '{name}': p50 {p50:.1f} ms, p95 {p95:.1f} ms; "
              f"examined {plan['keys']} keys / {plan['docs']} docs for {plan['returned']} rows via {plan['plan']}")
        assert plan["docs"] <= 400, (name, plan)


def db(mongo, internal, js):
    return mongo(f'const d = new Mongo({json.dumps(internal)}).getDB("master_data"); {js}')


def eventually(predicate, what, seconds=30):
    deadline = monotonic() + seconds
    while not predicate():
        assert monotonic() < deadline, f"timed out waiting for {what}"
        sleep(0.3)


def article_objects(s3, article):
    return s3.keys(f"articles/{TENANT}/{COMPANY_A}/{article['id']}/")


def invalid_image_checks(call, s3, upload, revision):
    """Everything below must be refused before any object reaches storage."""
    damaged = bytearray(png(8, 8, 5))
    damaged[45] ^= 0xFF
    refused = {
        "gif": (b"GIF89a....", "image/gif", 415),
        "svg as png": (b"<svg/>", "image/png", 415),
        "type mismatch": (png(), "image/jpeg", 415),
        "truncated png": (png()[:-6], "image/png", 422),
        "half png": (png(64, 64)[:60], "image/png", 422),
        "damaged png": (bytes(damaged), "image/png", 422),
        "png header and end only": (png_without_pixels(), "image/png", 422),
        "png with trailing bytes": (png() + b"<script>", "image/png", 422),
        "truncated jpeg": (JPEG[:-2], "image/jpeg", 422),
        "half jpeg": (JPEG[:len(JPEG) // 2], "image/jpeg", 422),
        "jpeg without scan": (JPEG[:JPEG.index(b"\xff\xda")] + b"\xff\xd9", "image/jpeg", 422),
        "jpeg with trailing bytes": (JPEG + b"x", "image/jpeg", 422),
        "truncated webp": (WEBP[:-1], "image/webp", 422),
        "half webp": (WEBP[:40], "image/webp", 422),
        "webp without picture": (webp_without_picture(), "image/webp", 422),
        "too many pixels": (big_png(5000, 5000), "image/png", 422),
        "side too long": (big_png(13000, 8), "image/png", 422),
        "above byte limit": (b"\x89PNG\r\n\x1a\n" + b"0" * MAX_IMAGE_BYTES, "image/png", 413),
    }
    for name, (data, kind, want) in refused.items():
        status, _, body = upload(data, kind, revision=revision)
        assert status == want, (name, status, body)
    assert upload(png(), revision=revision, alt=" ")[0] == 422
    assert upload(png(), revision=revision + 1)[0] == 409
    assert not s3.keys(), "rejected uploads must not reach storage"


def image_checks(call, s3, mongo, internal):
    article = register(call, "IMG-1", "Image article")
    path = f"/v1/articles/{article['id']}/images"
    listing = call.ok(200, "GET", path)
    assert listing["items"] == [] and listing["storage"]["configured"] is True
    assert listing["primary_image_id"] is None
    revision = listing["images_revision"]

    def upload(data, kind="image/png", *, revision, alt="Front view", **extra):
        query = urlencode({**({"alt_text": alt} if alt else {}), "expected_images_revision": revision, **extra})
        return call("POST", f"{path}?{query}", data, content_type=kind)

    invalid_image_checks(call, s3, upload, revision)

    first = upload(png(4, 3, 10), revision=revision, description="Catalog photo")
    assert first[0] == 201, first
    first = first[2]
    first_id = first["created_image_id"]
    assert first["primary_image_id"] == first_id and first["items"][0]["is_primary"]
    assert (first["items"][0]["width"], first["items"][0]["height"]) == (4, 3)
    thumb = first["items"][0]["thumbnail"]
    assert (thumb["width"], thumb["height"]) == (4, 3), "small images are not enlarged"
    assert thumb["url"] == f"{path}/{first_id}/thumbnail"
    second = upload(JPEG, "image/jpeg", revision=first["images_revision"], alt=None)
    assert second[0] == 201, second
    second = second[2]
    assert (second["items"][1]["width"], second["items"][1]["height"]) == (16, 12)
    assert second["items"][1]["alt_text"] == "Image article", "without alt text the Article name describes it"
    second = call.ok(200, "PUT", f"{path}/{second['created_image_id']}", {
        "expected_images_revision": second["images_revision"], "alt_text": "Side view"})
    second["created_image_id"] = second["items"][1]["id"]
    third = upload(WEBP, "image/webp", revision=second["images_revision"], alt="Detail", primary="true")
    assert third[0] == 201, third
    third = third[2]
    ids = [item["id"] for item in third["items"]]
    assert third["primary_image_id"] == third["created_image_id"] == ids[0]
    assert ids[1:] == [first_id, second["created_image_id"]]
    stored = article_objects(s3, article)
    assert len(stored) == 6 and sum(key.endswith(".thumb") for key in stored) == 3, stored
    assert s3.keys("articles/") == stored, "only this Article's images exist"
    assert management(call, article)["image_count"] == 3

    # Retrieval is authorized, scope bound and served with safe headers; the bytes
    # are what an independent S3 client reads from the private bucket.
    key = f"articles/{TENANT}/{COMPANY_A}/{article['id']}/{first_id}"
    anonymous = HTTPConnection("127.0.0.1", s3.port, timeout=5)
    try:
        anonymous.request("GET", f"/{s3.bucket}/{key}")
        assert anonymous.getresponse().status in (401, 403)
    finally:
        anonymous.close()
    status, headers, body = call("GET", f"{path}/{first_id}/content")
    assert (status, body) == (200, png(4, 3, 10)) and s3.get(key) == body
    assert headers["content-type"] == "image/png" and headers["x-content-type-options"] == "nosniff"
    assert headers["cache-control"] == "no-store" and "sandbox" in headers["content-security-policy"]
    status, headers, body = call("GET", f"{path}/{first_id}/thumbnail")
    assert status == 200 and headers["content-type"] == thumb["content_type"], (status, headers)
    assert body == s3.get(key + ".thumb") and body[:2] in (b"\xff\xd8", b"\x89P")
    for suffix in ("content", "thumbnail"):
        url = f"{path}/{first_id}/{suffix}"
        assert call("GET", url, subject="synthetic-article-image-reader")[0] == 200
        assert call("GET", url, subject="synthetic-article-catalog-reader")[0] == 403
        assert call("GET", url, bearer=False)[0] == 401
        assert call("GET", url, scope=(TENANT, COMPANY_B))[0] == 404
        assert call("GET", url, scope=(OTHER_TENANT, COMPANY_A))[0] == 403
    assert call("GET", path, scope=(TENANT, COMPANY_B))[0] == 404
    for scope, subject in (((TENANT, COMPANY_A), "synthetic-article-image-reader"), ((TENANT, COMPANY_B), None)):
        extra = {"subject": subject} if subject else {}
        assert call("POST", f"{path}?alt_text=x&expected_images_revision=0", png(), content_type="image/png",
                    scope=scope, **extra)[0] in (403, 404)
    assert call("GET", f"{path}/{uuid4()}/content")[0] == 404

    # Describe, reorder, make primary, remove.
    described = call.ok(200, "PUT", f"{path}/{first_id}", {
        "expected_images_revision": third["images_revision"], "alt_text": "Front, updated",
        "description": None})
    assert described["items"][1]["alt_text"] == "Front, updated"
    reordered = call.ok(200, "POST", f"{path}:reorder", {
        "expected_images_revision": described["images_revision"], "image_ids": [ids[2], ids[1], ids[0]]})
    assert [item["id"] for item in reordered["items"]] == [ids[2], ids[1], ids[0]]
    assert reordered["primary_image_id"] == ids[2]
    assert call("POST", f"{path}:reorder", {
        "expected_images_revision": reordered["images_revision"], "image_ids": [ids[2], ids[1]]})[0] == 422
    assert call("POST", f"{path}:reorder", {
        "expected_images_revision": described["images_revision"], "image_ids": ids})[0] == 409
    status, _, primary = call("POST", f"{path}/{ids[0]}/make-primary",
                              {"expected_images_revision": reordered["images_revision"]})
    assert status == 200 and primary["primary_image_id"] == ids[0], (status, primary)
    revision = primary["images_revision"]
    removed = call("DELETE", f"{path}/{ids[0]}?expected_images_revision={revision}")
    assert removed[0] == 200 and removed[2]["primary_image_id"] == ids[2], removed
    assert removed[2]["items"][0]["is_primary"] and len(removed[2]["items"]) == 2
    assert call("DELETE", f"{path}/{ids[1]}?expected_images_revision={revision}")[0] == 409
    assert call("GET", f"{path}/{ids[0]}/content")[0] == 404
    assert call("GET", f"{path}/{ids[0]}/thumbnail")[0] == 404
    assert len(article_objects(s3, article)) == 4, "removal deletes the original and the thumbnail"
    assert db(mongo, internal, "print(d.article_image_cleanup.countDocuments({}))").strip() == "0"

    # Concurrent identical retries against one revision: exactly one wins.
    revision = removed[2]["images_revision"]
    before_retry = {key: s3.get(key) for key in article_objects(s3, article)}
    with ThreadPoolExecutor(6) as pool:
        replies = list(pool.map(lambda _: upload(png(3, 3, 42), revision=revision), range(6)))
    codes = sorted(status for status, _, _ in replies)
    assert codes == [201] + [409] * 5, codes
    winner = next(body for status, _, body in replies if status == 201)
    assert winner["images_revision"] == revision + 1
    listing = call.ok(200, "GET", path)
    assert listing["images_revision"] == revision + 1 and listing["items"] == winner["items"]
    assert call.ok(200, "GET", f"{path}/{winner['created_image_id']}/content") == png(3, 3, 42)
    assert len(article_objects(s3, article)) == 6, "losing uploads must not leave storage objects"
    assert all(s3.get(key) == body for key, body in before_retry.items())
    assert db(mongo, internal, "print(d.article_image_cleanup.countDocuments({}))").strip() == "0"

    storage_failure_checks(call, s3, mongo, internal, article, upload)

    # A large but valid picture is decoded, bounded and thumbnailed.
    large = register(call, "IMG-LARGE", "Large picture")
    started = perf_counter()
    status, _, body = call("POST", f"/v1/articles/{large['id']}/images?alt_text=Large&expected_images_revision=0",
                           big_png(3000, 2000), content_type="image/png")
    elapsed = perf_counter() - started
    assert status == 201, (status, body)
    item = body["items"][0]
    assert (item["width"], item["height"]) == (3000, 2000)
    assert item["thumbnail"]["width"] == 256 and item["thumbnail"]["height"] in (170, 171), item["thumbnail"]
    print(f"Upload of a 3000x2000 PNG (decode, thumbnail, 2 objects): {elapsed * 1000:.0f} ms")

    # An Article without any image still works and is reported as image-less.
    bare = register(call, "IMG-NONE", "No picture")
    assert call.ok(200, "GET", f"/v1/articles/{bare['id']}/images")["items"] == []
    missing = catalog_all(call, filters={"has_image": False}, query="picture")
    assert [i["sku"] for i in missing] == ["IMG-NONE"] and missing[0]["primary_image"] is None
    # The catalog shows the primary image and its thumbnail without extra requests.
    shown = catalog_all(call, filters={"has_image": True}, query="Image article")
    assert [i["sku"] for i in shown] == ["IMG-1"]
    summary = shown[0]["primary_image"]
    current = call.ok(200, "GET", path)
    assert summary["id"] == current["primary_image_id"] == ids[2]
    assert summary["thumbnail"]["url"] == f"{path}/{ids[2]}/thumbnail" and summary["alt_text"] == "Side view"
    assert summary["content_url"] == f"{path}/{ids[2]}/content"
    assert shown[0]["management"]["image_count"] == 2 and shown[0]["management"]["has_image"] is True
    assert call("GET", summary["thumbnail"]["url"])[0] == 200
    assert call("GET", summary["thumbnail"]["url"], scope=(TENANT, COMPANY_B))[0] == 404
    return article, ids[2]


def storage_failure_checks(call, s3, mongo, internal, article, upload):
    """Outages leave no half-written metadata, and every orphan is recovered."""
    path = f"/v1/articles/{article['id']}/images"
    cleanup = lambda: int(db(mongo, internal, "print(d.article_image_cleanup.countDocuments({}))").strip())
    before = call.ok(200, "GET", path)
    objects = article_objects(s3, article)
    s3.stop()
    try:
        status, _, body = upload(png(), revision=before["images_revision"])
        assert status == 503 and s3.secret_key not in json.dumps(body), (status, body)
        status, _, body = call("GET", f"{path}/{before['items'][0]['id']}/content")
        assert status == 503 and s3.secret_key not in json.dumps(body), (status, body)
        assert call.ok(200, "GET", path) == before, "metadata is unchanged and still listable"
        assert cleanup() == 2, "the abandoned upload is queued for cleanup"

        # Removal commits even though the objects cannot be deleted right now.
        victim = before["items"][-1]["id"]
        removed = call.ok(200, "DELETE", f"{path}/{victim}?expected_images_revision={before['images_revision']}")
        assert victim not in [item["id"] for item in removed["items"]]
        assert cleanup() == 4
    finally:
        s3.start()
    db(mongo, internal, "d.article_image_cleanup.updateMany({}, {$set: {due_at: new Date(Date.now() - 60000)}})")
    eventually(lambda: cleanup() == 0, "the sweeper to clear the cleanup queue")
    remaining = article_objects(s3, article)
    assert len(remaining) == len(objects) - 2 and not any(victim in key for key in remaining), remaining

    # A crash after the object upload but before the commit: only the queue knows the keys.
    ghost = f"articles/{TENANT}/{COMPANY_A}/{article['id']}/{uuid4()}"
    s3.put(ghost, png())
    s3.put(ghost + ".thumb", png())
    db(mongo, internal, f"""d.article_image_cleanup.insertMany([
        {{_id: {json.dumps(ghost)}, due_at: new Date(Date.now() - 1000)}},
        {{_id: {json.dumps(ghost + '.thumb')}, due_at: new Date(Date.now() - 1000)}}])""")
    eventually(lambda: ghost not in s3.keys() and cleanup() == 0, "the orphan to be deleted")
    assert not any(key.startswith(ghost) for key in s3.keys())

    # The sweeper never deletes an object that an image record still uses.
    kept = remaining[0]
    db(mongo, internal, f"d.article_image_cleanup.insertOne({{_id: {json.dumps(kept)}, due_at: new Date(Date.now() - 1000)}})")
    eventually(lambda: cleanup() == 0, "the stale queue entry to be dropped")
    assert kept in s3.keys()
    assert article_objects(s3, article) == remaining
    assert call("GET", f"{path}/{before['items'][0]['id']}/content")[0] == 200


@contextmanager
def garage_fault_proxy(s3):
    """Forward signed requests unchanged, interrupting only the selected exchange."""
    stopped = Event()
    calls = []

    class Proxy(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def forward(self):
            key_path = self.path.partition("?")[0]
            calls.append((self.command, key_path))
            if self.command == "DELETE" and key_path in self.server.rejected_deletes:
                self.send_response_only(503)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            fault = self.server.fault
            thumbnail_put = self.command == "PUT" and key_path.endswith(".thumb")
            data = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            if thumbnail_put and fault == "drop-thumbnail-request":
                return
            conn = HTTPConnection("127.0.0.1", s3.port, timeout=5)
            try:
                conn.request(self.command, self.path, data or None, dict(self.headers))
                upstream = conn.getresponse()
                body = upstream.read()
                if thumbnail_put and fault == "drop-thumbnail-reply" and upstream.status == 200:
                    return
                self.send_response_only(upstream.status)
                self.send_header("Content-Type", upstream.getheader("Content-Type", "application/octet-stream"))
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                if fault == "slow-body" and self.command == "GET" and upstream.status == 200:
                    # Keep making progress so an idle-read guard alone would not end this GET.
                    try:
                        for offset in range(0, len(body), 2):
                            self.wfile.write(body[offset:offset + 2])
                            self.wfile.flush()
                            if stopped.wait(0.5):
                                break
                    except (BrokenPipeError, ConnectionResetError):
                        pass  # The owner reached its whole-body deadline.
                else:
                    self.wfile.write(body)
            finally:
                conn.close()

        do_GET = do_PUT = do_DELETE = forward

    with ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as server:
        server.fault = None
        server.calls = calls
        server.rejected_deletes = set()
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server
        finally:
            stopped.set()
            server.shutdown()
            thread.join()


def seed_legacy_image(call, s3, mongo, internal):
    """Lay down pre-SDK Article image metadata and bytes without the new writer."""
    article = register(call, "IMG-LEGACY", "Legacy image")
    image = str(uuid4())
    key = f"articles/{TENANT}/{COMPANY_A}/{article['id']}/{image}"
    data = png(shade=12)
    s3.put(key, data)
    row = {
        "_id": image, "tenant_id": TENANT, "organization_id": COMPANY_A, "article_id": article["id"],
        "alt_text": "Legacy front", "description": "Original description", "position": 0,
        "content_type": "image/png", "size_bytes": len(data), "sha256": sha256(data).hexdigest(),
        "width": 4, "height": 3, "object_key": key, "uploaded_by": identity.ARTICLE_STEWARD_ACTOR,
        "uploaded_at": "2026-01-01T00:00:00Z",
    }
    db(mongo, internal, f"""d.article_images.insertOne({json.dumps(row)});
       d.articles.updateOne({{_id: {json.dumps(article['id'])}}}, {{$set: {{
           "management.image_count": 1, "management.images_revision": 1,
           "management.primary_image_id": {json.dumps(image)}
       }}}})""")
    return article, row, data


def interrupted_image_checks(uri, directory, s3, mongo, internal, legacy):
    article, old, legacy_bytes = legacy
    path = f"/v1/articles/{article['id']}/images"
    old_content = f"{path}/{old['_id']}/content"

    with garage_fault_proxy(s3) as proxy, master_data(
        uri, directory, s3, storage_endpoint=f"http://127.0.0.1:{proxy.server_port}", log="storage-faults.log",
    ) as port:
        call = Client(port)
        before = call.ok(200, "GET", path)
        assert before["images_revision"] == 1 and before["primary_image_id"] == old["_id"]
        item, = before["items"]
        assert (item["alt_text"], item["description"], item["sha256"]) == (
            old["alt_text"], old["description"], old["sha256"])
        status, headers, body = call("GET", old_content)
        assert (status, headers["etag"], body) == (200, f'"{old["sha256"]}"', legacy_bytes)
        assert call("GET", f"{path}/{old['_id']}/thumbnail")[0] == 404

        # Garage accepts the thumbnail, but the service never sees the PUT reply.
        proxy.fault = "drop-thumbnail-reply"
        proxy.calls.clear()
        data = png(shade=21)
        added = call.ok(201, "POST", f"{path}?alt_text=New+main&primary=true&expected_images_revision=1",
                        data, content_type="image/png")
        key = f"articles/{TENANT}/{COMPANY_A}/{article['id']}/{added['created_image_id']}"
        target = f"/{s3.bucket}/{key}"
        assert proxy.calls == [("PUT", target), ("PUT", target + ".thumb"), ("GET", target + ".thumb")], proxy.calls
        assert added["images_revision"] == 2 and added["primary_image_id"] == added["created_image_id"]
        assert [item["id"] for item in added["items"]] == [added["created_image_id"], old["_id"]]
        assert call.ok(200, "GET", added["items"][0]["content_url"]) == s3.get(key) == data
        assert call.ok(200, "GET", added["items"][0]["thumbnail"]["url"]) == s3.get(key + ".thumb")

        # This time the thumbnail never reaches Garage. The original must stay
        # queued until the grace period expires, without publishing an image.
        proxy.fault = "drop-thumbnail-request"
        proxy.calls.clear()
        listing = call.ok(200, "GET", path)
        assert call("POST", f"{path}?alt_text=Interrupted&primary=true&expected_images_revision=2",
                    png(shade=33), content_type="image/png")[0] == 503
        (method, abandoned), thumb_put, thumb_get = proxy.calls
        assert method == "PUT" and abandoned != target
        assert thumb_put == ("PUT", abandoned + ".thumb") and thumb_get == ("GET", thumb_put[1])
        assert call.ok(200, "GET", path) == listing
        abandoned_key = abandoned.removeprefix(f"/{s3.bucket}/")
        assert s3.get(abandoned_key) == png(shade=33) and s3.get(abandoned_key + ".thumb") is None
        selector = json.dumps({"_id": {"$in": [abandoned_key, abandoned_key + ".thumb"]}})
        pending = lambda: int(db(mongo, internal, f"print(d.article_image_cleanup.countDocuments({selector}))").strip())
        assert pending() == 2
        # Model a store that finishes the interrupted PUT after the 503.
        s3.put(abandoned_key + ".thumb", png(shade=33))
        db(mongo, internal, f"d.article_image_cleanup.updateMany({selector}, {{$set: {{due_at: new Date(0)}}}})")
        eventually(lambda: pending() == 0, "cleanup of the interrupted upload")
        assert article_objects(s3, article) == sorted([old["object_key"], key, key + ".thumb"])
        assert call.ok(200, "GET", old_content) == s3.get(old["object_key"]) == legacy_bytes

        # A same-length body with a different digest must not be served.
        original = added["items"][0]["content_url"]
        s3.put(key, bytes([data[0] ^ 1]) + data[1:])
        try:
            assert call("GET", original)[0] == 502
        finally:
            s3.put(key, data)
        assert call.ok(200, "GET", original) == data

        # Headers arrive and the stream makes progress, but GET still has a deadline.
        proxy.fault = "slow-body"
        started = monotonic()
        assert call("GET", old_content)[0] == 503
        elapsed = monotonic() - started
        assert 8 <= elapsed < 15, f"expected the full GET deadline to fire, took {elapsed:.2f}s"


def management_checks(call):
    a = register(call, "MGMT-1", "Management motor")
    assert a["revision"] == 1
    current = management(call, a)
    assert current["lifecycle"] == "active" and current["new_document_use"] == "allowed"
    assert current["standard_kind"] == "regular" and current["preferred"] is False

    draft = register(call, "MGMT-DRAFT", "Draft part", lifecycle="draft")
    assert management(call, draft)["lifecycle"] == "draft"
    assert call("POST", "/v1/articles:register", {"sku": "MGMT-BAD", "name": "x", "lifecycle": "obsolete"})[0] == 422
    assert call("POST", "/v1/articles:register", {"sku": "MGMT-BAD2", "name": "x", "surprise": 1})[0] in (400, 422)
    activated = call.ok(200, "POST", f"/v1/articles/{draft['id']}/change-lifecycle",
                        {"expected_revision": 1, "lifecycle": "active"})
    assert activated["article_revision"] == 2 and activated["lifecycle"] == "active"

    # Policy: a standard part may also be preferred; references are normalized.
    policy_path = f"/v1/articles/{a['id']}/set-policy"
    policy = call.ok(200, "POST", policy_path, {
        "expected_revision": 1, "standard_kind": "standard_part",
        "standard_references": ["din  933", "ISO 4017"], "preferred": True, "reason": "Stock part"})
    assert policy["article_revision"] == 2 and policy["preferred"] is True
    assert policy["standard_references"] == ["DIN 933", "ISO 4017"], policy
    assert call("POST", policy_path, {"expected_revision": 1, "standard_kind": "regular"})[0] == 409
    assert call("POST", policy_path, {"expected_revision": 2, "standard_kind": "regular",
                                      "standard_references": ["DIN 1"]})[0] == 422
    assert call("POST", policy_path, {"expected_revision": 2, "standard_kind": "standard_part"},
                subject="synthetic-article-catalog-reader")[0] == 403
    # The article's identity and name are unchanged by policy and lifecycle changes.
    shown = call.ok(200, "GET", f"/v1/articles/{a['id']}")
    assert (shown["sku"], shown["name"]) == ("MGMT-1", "Management motor")

    # Lifecycle: reason required, terminal state, preferred cleared when leaving active.
    life = f"/v1/articles/{a['id']}/change-lifecycle"
    assert call("POST", life, {"expected_revision": 2, "lifecycle": "phase_out"})[0] == 422
    assert call("POST", life, {"expected_revision": 2, "lifecycle": "draft", "reason": "back"})[0] == 422
    phase = call.ok(200, "POST", life, {"expected_revision": 2, "lifecycle": "phase_out", "reason": "Successor planned"})
    assert phase["preferred"] is False and phase["new_document_use"] == "discouraged"
    assert phase["lifecycle_reason"] == "Successor planned" and phase["lifecycle_changed_at"]
    assert phase["lifecycle_changed_by"] == identity.ARTICLE_STEWARD_ACTOR
    assert call("POST", policy_path, {"expected_revision": 3, "standard_kind": "standard_part",
                                      "standard_references": ["DIN 933"], "preferred": True})[0] == 422
    obsolete = call.ok(200, "POST", life, {"expected_revision": 3, "lifecycle": "obsolete", "reason": "Discontinued"})
    assert obsolete["new_document_use"] == "denied"
    assert call("POST", life, {"expected_revision": 4, "lifecycle": "active"})[0] == 422
    # Obsolete articles remain readable and searchable.
    assert call.ok(200, "GET", f"/v1/articles/{a['id']}")["sku"] == "MGMT-1"
    history = call.ok(200, "GET", f"/v1/articles/{a['id']}/management-history")
    assert [h["article_revision"] for h in history["items"]] == [4, 3, 2], history
    assert history["items"][0]["after"]["lifecycle"] == "obsolete" and history["items"][0]["reason"] == "Discontinued"
    assert history["items"][1]["preference_cleared"] is True
    page = call.ok(200, "GET", f"/v1/articles/{a['id']}/management-history?limit=1&before_revision=4")
    assert [h["article_revision"] for h in page["items"]] == [3] and page["next_before_revision"] == 3
    assert call("GET", f"/v1/articles/{a['id']}/management-history", scope=(TENANT, COMPANY_B))[0] == 404

    # Stale and concurrent writers: one winner.
    racer = register(call, "MGMT-RACE", "Race part")
    with ThreadPoolExecutor(8) as pool:
        codes = sorted(pool.map(lambda _: call("POST", f"/v1/articles/{racer['id']}/change-lifecycle", {
            "expected_revision": 1, "lifecycle": "blocked", "reason": "Quality hold"})[0], range(8)))
    assert codes == [200] + [409] * 7, codes
    assert len(call.ok(200, "GET", f"/v1/articles/{racer['id']}/management-history")["items"]) == 1
    assert call("POST", life, {"expected_revision": 1, "lifecycle": "blocked", "reason": "x"},
                scope=(TENANT, COMPANY_B))[0] == 404
    assert call("POST", life, {"expected_revision": 4, "lifecycle": "blocked", "reason": "x"},
                subject="synthetic-article-catalog-reader")[0] == 403
    return a


def company_policy_checks(call):
    """Two companies hold different preferences for the same shared SKU family."""
    a_sku, b_sku = "M8-SS-A", "M8-SS-B"
    for scope in ((TENANT, COMPANY_A), (TENANT, COMPANY_B)):
        mine = register(call, a_sku, "Screw M8 stainless family A", scope=scope)
        other = register(call, b_sku, "Screw M8 stainless family B", scope=scope)
        chosen = mine if scope[1] == COMPANY_A else other
        call.ok(200, "POST", f"/v1/articles/{chosen['id']}/set-policy", {
            "expected_revision": 1, "standard_kind": "standard_part",
            "standard_references": ["DIN 933"], "preferred": True}, scope=scope)
    for scope, preferred in (((TENANT, COMPANY_A), a_sku), ((TENANT, COMPANY_B), b_sku)):
        found = catalog_all(call, query="screw m8", filters={"preferred": True}, scope=scope)
        assert [item["sku"] for item in found] == [preferred], (scope, found)
        assert {item["sku"] for item in catalog_all(call, query="screw m8", scope=scope)} == {a_sku, b_sku}
    # Assemblies or single parts, as Manufacturing names them, together with paging.
    first, second = catalog(call, sort="sku", limit=2)["items"]
    named = [first["sku"], second["sku"]]
    page = catalog(call, filters={"skus": named}, sort="sku", limit=1)
    assert [item["sku"] for item in page["items"]] == named[:1], page
    page = catalog(call, filters={"skus": named}, sort="sku", limit=1, after=page["next_after"])
    assert [item["sku"] for item in page["items"]] == named[1:] and not page["next_after"], page
    assert catalog(call, filters={"skus": []})["items"] == []
    others = catalog(call, filters={"without_skus": named[:1]}, sort="sku", limit=50)["items"]
    assert others and not {item["sku"] for item in others} & set(named[:1]), others
    call.ok(422, "POST", "/v1/articles:catalog", {"filters": {"skus": ["not valid"]}})
    assert call("POST", "/v1/articles:catalog", {"filters": {"preferred": True}},
                scope=(OTHER_TENANT, COMPANY_A))[0] == 403


def substitution_checks(call):
    old = register(call, "SUB-OLD-MOTOR", "Old motor")
    new = register(call, "SUB-NEW-MOTOR", "New motor")
    alt = register(call, "SUB-ALT-MOTOR", "Alternative motor")
    other = register(call, "SUB-OTHER", "Other company article", scope=(TENANT, COMPANY_B))

    def path(a, b):
        return f"/v1/articles/{a['id']}/substitutions/{b['id']}"

    body = {"expected_revision": 0, "status": "approved", "preferred": True,
            "reason": "Same flange, 10% more torque", "applicability": "Only for 48V drives",
            "valid_from": "2020-01-01"}
    assert call("PUT", path(old, old), body)[0] == 422
    assert call("PUT", path(old, other), body)[0] == 422
    assert call("PUT", path(old, new), {**body, "reason": " "})[0] == 422
    assert call("PUT", path(old, new), body, subject="synthetic-article-catalog-reader")[0] == 403
    assert call("PUT", path(old, new), body, scope=(TENANT, COMPANY_B))[0] == 404
    created = call.ok(201, "PUT", path(old, new), body)
    assert created["revision"] == 1 and created["preferred"] is True
    # Directional: the replacement does not replace the original; cycles are refused.
    assert call("PUT", path(new, old), body)[0] == 422, "direct cycle"
    assert call("PUT", path(new, alt), body | {"preferred": False})[0] == 201
    assert call("PUT", path(alt, old), body | {"preferred": False})[0] == 422, "old -> new -> alt -> old is a cycle"
    # A second preferred replacement conflicts; a non-preferred one coexists.
    assert call("PUT", path(old, alt), body)[0] == 409
    assert call.ok(201, "PUT", path(old, alt), body | {"preferred": False})["preferred"] is False
    assert call("PUT", path(old, alt), {**body, "expected_revision": 0})[0] == 409
    view = call.ok(200, "GET", f"/v1/articles/{old['id']}/substitutions")
    assert {r["article"]["sku"] for r in view["replaced_by"]} == {"SUB-ALT-MOTOR", "SUB-NEW-MOTOR"}
    assert view["recommendation"]["sku"] == "SUB-NEW-MOTOR" and view["recommendation"]["basis"] == "preferred"
    assert view["needs_replacement"] is False
    reverse = call.ok(200, "GET", f"/v1/articles/{new['id']}/substitutions")
    assert [r["article"]["sku"] for r in reverse["replaces"]] == ["SUB-OLD-MOTOR"]
    assert call("GET", f"/v1/articles/{old['id']}/substitutions", scope=(TENANT, COMPANY_B))[0] == 404
    assert call("GET", f"/v1/articles/{old['id']}/substitutions", subject="synthetic-article-image-reader")[0] == 403

    # Retiring the old motor flags the need for a replacement and exposes the recommendation.
    call.ok(200, "POST", f"/v1/articles/{old['id']}/change-lifecycle",
            {"expected_revision": 1, "lifecycle": "obsolete", "reason": "End of life"})
    view = call.ok(200, "GET", f"/v1/articles/{old['id']}/substitutions")
    assert view["needs_replacement"] is True and view["recommendation"]["sku"] == "SUB-NEW-MOTOR"
    found = catalog_all(call, filters={"lifecycle": ["obsolete"], "has_replacement": True}, query="SUB-OLD-MOTOR")
    assert [i["sku"] for i in found] == ["SUB-OLD-MOTOR"] and found[0]["management"]["replacement_count"] == 2
    # An obsolete article cannot become a new approved replacement; withdrawing keeps history.
    newer = register(call, "SUB-NEWER", "Newer motor")
    assert call("PUT", path(newer, old), body | {"preferred": False})[0] == 422
    withdrawn = call.ok(200, "PUT", path(old, new), {**body, "expected_revision": 1, "status": "withdrawn", "preferred": False,
                                                      "reason": "Torque mismatch found"})
    assert withdrawn["status"] == "withdrawn" and withdrawn["revision"] == 2
    assert call("PUT", path(old, new), {**body, "expected_revision": 1, "status": "withdrawn", "preferred": False})[0] == 409
    visible = call.ok(200, "GET", f"/v1/articles/{old['id']}/substitutions")
    assert [r["article"]["sku"] for r in visible["replaced_by"]] == ["SUB-ALT-MOTOR"]
    assert len(call.ok(200, "GET", f"/v1/articles/{old['id']}/substitutions?include_withdrawn=true")["replaced_by"]) == 2
    assert call("GET", f"/v1/articles/{old['id']}/substitutions?include_withdrawn=maybe")[0] == 400
    # Nothing was rewritten: the old article is untouched in the owner record.
    assert call.ok(200, "GET", f"/v1/articles/{old['id']}")["sku"] == "SUB-OLD-MOTOR"

    # Concurrent preferred writers: exactly one wins.
    target = register(call, "SUB-RACE-OLD", "Race old")
    candidates = [register(call, f"SUB-RACE-{n}", f"Race candidate {n}") for n in range(5)]
    with ThreadPoolExecutor(5) as pool:
        codes = sorted(pool.map(lambda c: call("PUT", path(target, c), body)[0], candidates))
    assert codes == [201] + [409] * 4, codes
    return old, new


def classified_checks(call):
    steward, assigner = "synthetic-classification-steward", "synthetic-classification-assigner"
    thread, standard = str(uuid4()), str(uuid4())
    class_id = str(uuid4())
    for key, name, constraint in ((thread, "Thread", {"type": "text"}),):
        call.ok(201, "PUT", f"/v1/classification/attributes/{key}", {"name": name, "constraint": constraint}, subject=steward)
    call.ok(201, "PUT", f"/v1/classification/classes/{class_id}/revisions/1",
            {"name": "PIM screws", "attributes": [{"attribute_id": thread, "required": True}]}, subject=steward)

    def screw(sku, size, **policy):
        article = register(call, sku, f"{sku} hexagon screw")
        call.ok(201, "PUT", f"/v1/articles/{article['id']}/classification/revisions/1", {
            "class_id": class_id, "class_revision": 1,
            "values": [{"attribute_id": thread, "nominal": {"type": "text", "value": size}}]}, subject=assigner)
        if policy:
            call.ok(200, "POST", f"/v1/articles/{article['id']}/set-policy",
                    {"expected_revision": 1, **policy})
        return article

    want = screw("PIM-M8-DIN", "M8", standard_kind="standard_part", standard_references=["DIN 933"])
    screw("PIM-M8-REG", "M8")
    screw("PIM-M10-DIN", "M10", standard_kind="standard_part", standard_references=["DIN 933"])
    blocked = screw("PIM-M8-BLOCKED", "M8", standard_kind="standard_part", standard_references=["DIN 933"])
    call.ok(200, "POST", f"/v1/articles/{blocked['id']}/change-lifecycle",
            {"expected_revision": 2, "lifecycle": "blocked", "reason": "Recall"})
    request = {"filters": {"lifecycle": ["active"], "standard_kind": ["standard_part"]},
               "classification": {"class_id": class_id, "class_revision": 1,
                                  "criteria": [{"attribute_id": thread, "type": "text", "value": "M8"}]}}
    assert [i["sku"] for i in catalog_all(call, **request)] == [want["sku"]]
    assert [i["sku"] for i in catalog_all(call, **request, query="hexagon")] == [want["sku"]]
    # Classification search needs its own read permission.
    status, _, _ = call("POST", "/v1/articles:catalog", request, subject="synthetic-article-catalog-reader")
    assert status == 403
    assert call("POST", "/v1/articles:catalog", request, scope=(TENANT, COMPANY_B))[0] in (404, 422)
    return class_id


def request_checks(call):
    for body in ({"limit": 0}, {"limit": 51}, {"filters": {"lifecycle": ["nope"]}}, {"sort": "price"},
                 {"unknown": 1}, {"after": {"sku": "A"}}, {"filters": {"standard_reference": "x" * 200}}):
        status = call("POST", "/v1/articles:catalog", body)[0]
        assert status in (400, 422), (body, status)
    assert call("POST", "/v1/articles:catalog", {}, bearer=False)[0] == 401
    assert call("POST", "/v1/articles:catalog", {}, subject="synthetic-article-image-reader")[0] == 403
    exact = catalog(call, query="MGMT-1")
    assert [item["sku"] for item in exact["items"]][:1] == ["MGMT-1"]


def seed_picture_checks(call):
    """The demo seed's pictures (tools/seed/demo_images.py) decode in the service, and a rerun adds none."""
    seed = Path(__file__).resolve().parents[2] / "tools" / "seed"
    sys.path.insert(0, str(seed))
    import demo_images
    import seed_master_data
    register(call, "BUCH-1003", "Die Uhr im Turm")
    register(call, "SW-2003", "Notizbuch A5, liniert")
    data = {"articles": [{"sku": "BUCH-1003", "name": "Die Uhr im Turm", "kind": "goods"},
                         {"sku": "SW-2003", "name": "Notizbuch A5, liniert", "kind": "goods"},
                         {"sku": "BUCH-9999", "name": "Not registered", "kind": "goods"}]}
    master = seed_master_data.Client(f"http://127.0.0.1:{call.port}", TENANT, COMPANY_A,
                                     identity.token(subject="synthetic-article-steward"))
    assert demo_images.attach(master, data, "bookstore") == 2
    assert demo_images.attach(master, data, "bookstore") == 0
    book = call.ok(200, "GET", "/v1/articles:find-by-sku?sku=BUCH-1003")
    images = call.ok(200, "GET", f"/v1/articles/{book['id']}/images")
    assert [i["alt_text"] for i in images["items"]] == ["Die Uhr im Turm"], images
    for picture in demo_images.IMAGES.glob("*.png"):
        assert picture.stat().st_size < 40_000, picture


def main():
    assert BINARY.exists(), f"Build {BINARY} first"
    with TemporaryDirectory() as directory, fixture_s3() as s3, fixture_replica_set("master_data") as (uri, mongo, internal):
        identity.DIRECTORY = Path(directory) / "identity"
        identity.KEY = identity.DIRECTORY / "issuer-test.key"
        identity.initialize()
        seed_bulk(mongo, internal)

        with master_data(uri, directory, s3, startup_timeout=60) as port:
            call = Client(port)
            started = perf_counter()
            call.ok(204, "GET", "/health/ready", bearer=False)
            assert call.ok(200, "GET", "/v1/articles/" + "00000000-0538-4000-8000-000000000001")["sku"] == "BULK-00001"
            bulk_checks(call)
            performance_report(call, mongo, internal)
            image_article, primary = image_checks(call, s3, mongo, internal)
            legacy = seed_legacy_image(call, s3, mongo, internal)
            management_checks(call)
            company_policy_checks(call)
            old, new = substitution_checks(call)
            classified_checks(call)
            request_checks(call)
            seed_picture_checks(call)
            print(f"Primary flow finished in {perf_counter() - started:.1f}s")
            snapshot = {
                "images": call.ok(200, "GET", f"/v1/articles/{image_article['id']}/images"),
                "management": management(call, image_article),
                "subs": call.ok(200, "GET", f"/v1/articles/{old['id']}/substitutions"),
                "history": call.ok(200, "GET", f"/v1/articles/{old['id']}/management-history"),
                "catalog": catalog_all(call, filters={"lifecycle": ["obsolete"]}),
            }
        interrupted_image_checks(uri, directory, s3, mongo, internal, legacy)
        stored = {key: s3.get(key) for key in s3.keys()}

        # Restart persistence: metadata, objects, relations and history survive.
        with master_data(uri, directory, s3, log="restart.log") as port:
            call = Client(port)
            assert call.ok(200, "GET", f"/v1/articles/{image_article['id']}/images") == snapshot["images"]
            assert management(call, image_article) == snapshot["management"]
            assert call.ok(200, "GET", f"/v1/articles/{old['id']}/substitutions") == snapshot["subs"]
            assert call.ok(200, "GET", f"/v1/articles/{old['id']}/management-history") == snapshot["history"]
            assert catalog_all(call, filters={"lifecycle": ["obsolete"]}) == snapshot["catalog"]
            status, _, body = call("GET", f"/v1/articles/{image_article['id']}/images/{primary}/content")
            assert status == 200 and body == stored[next(k for k in stored if k.endswith(primary))]
            assert [i["sku"] for i in catalog_all(call, query="motor", filters={"preferred": True})][:1] == ["BULK-00020"]

        # Wrong storage credentials: images fail closed, metadata and secrets stay intact.
        wrong = "wrong-" + uuid4().hex
        with master_data(uri, directory, s3, log="wrong-secret.log", secret=wrong) as port:
            call = Client(port)
            listing = call.ok(200, "GET", f"/v1/articles/{image_article['id']}/images")
            assert listing["storage"]["configured"] is True and len(listing["items"]) == 2
            status, _, body = call("GET", f"/v1/articles/{image_article['id']}/images/{primary}/content")
            assert status == 503 and wrong not in json.dumps(body), (status, body)
            status, _, body = call("POST", f"/v1/articles/{image_article['id']}/images?alt_text=x"
                                   f"&expected_images_revision={listing['images_revision']}", png(), content_type="image/png")
            assert status == 503 and wrong not in json.dumps(body) and s3.keys() == sorted(stored), (status, body)
        assert wrong not in (Path(directory) / "wrong-secret.log").read_text()

        # Optional storage: everything but image bytes keeps working without S3.
        with master_data(uri, directory, None, log="no-storage.log") as port:
            call = Client(port)
            call.ok(204, "GET", "/health/ready", bearer=False)
            listing = call.ok(200, "GET", f"/v1/articles/{image_article['id']}/images")
            assert listing["storage"]["configured"] is False and len(listing["items"]) == 2
            assert call("GET", f"/v1/articles/{image_article['id']}/images/{primary}/content")[0] == 503
            assert call("POST", f"/v1/articles/{image_article['id']}/images?alt_text=x&expected_images_revision=0",
                        png(), content_type="image/png")[0] == 503
            fresh = register(call, "NO-STORAGE-1", "Works without storage")
            assert call.ok(200, "POST", f"/v1/articles/{fresh['id']}/change-lifecycle",
                           {"expected_revision": 1, "lifecycle": "blocked", "reason": "Test"})["lifecycle"] == "blocked"
            assert catalog(call, query="without storage")["items"][0]["sku"] == "NO-STORAGE-1"
        invalid_startup_checks(uri)
    print("Master Data article PIM integration passed")


if __name__ == "__main__":
    main()
