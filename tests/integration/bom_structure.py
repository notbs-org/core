"""Exercise revision-aware BOM authoring, explosion, where-used and the directory.

Runs the built Manufacturing and Master Data binaries against one disposable Mongo
replica set. Articles are registered through Master Data and every Manufacturing call
carries a real signed token. Usage, from the repository root:

    cargo build -p manufacturing -p master-data -p inventory && python3 tests/integration/bom_structure.py
"""

from concurrent.futures import ThreadPoolExecutor
from threading import Barrier
from contextlib import contextmanager
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, perf_counter, sleep
from urllib.parse import urlencode

import identity_fixture as identity
from article_pim import Client, master_data, percentile, register
from fixture_mongo import fixture_replica_databases
import stock_run_workflow as stock_run
import measured_run_workflow as measured_run

BINARY = Path(os.getenv(
    "MANUFACTURING_BINARY", str(Path(os.getenv("CARGO_TARGET_DIR", "target")) / "debug/manufacturing"),
)).resolve()
TENANT, COMPANY_A, COMPANY_B = identity.TENANT, identity.ORGANIZATION, identity.OTHER_ORGANIZATION
A, B = (TENANT, COMPANY_A), (TENANT, COMPANY_B)
RELEASER, AUTHOR, READER = "synthetic-bom-releaser", "synthetic-bom-author", "synthetic-bom-reader"
BOMS = "/v1/manufacturing/boms"


def manufacturing_policy(directory):
    policy = json.loads((identity.DIRECTORY / "identity-policy.json").read_text())
    grant = next(grant for grant in policy["principals"][READER]["grants"]
                 if grant["organization_id"] == COMPANY_B)
    # Manufacturing admits this actor in B; the real peer's own policy still denies Article reads.
    grant["permissions"] += ["manufacturing.bom-revision.draft",
                             "master-data.article.read"]
    (Path(directory) / "manufacturing-policy.json").write_text(json.dumps(policy))


@contextmanager
def manufacturing(mongo_uri, master_port, directory, log="manufacturing.log", *, stop_signal=signal.SIGTERM):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    env = {
        "PATH": os.environ["PATH"], "MANUFACTURING_MONGODB_URI": mongo_uri,
        "MANUFACTURING_MASTER_DATA_ADDR": f"127.0.0.1:{master_port}",
        "NABS_IDENTITY_POLICY": str(Path(directory) / "manufacturing-policy.json"),
        "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
        "NABS_BIND": f"127.0.0.1:{port}",
    }
    output = Path(directory) / log
    with output.open("wb") as sink, subprocess.Popen([str(BINARY)], env=env, stdout=sink, stderr=sink) as proc:
        try:
            deadline = monotonic() + 30
            while True:
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=0.25):
                        break
                except OSError:
                    assert proc.poll() is None and monotonic() < deadline, output.read_text()
                    sleep(0.1)
            for kind in ("live", "ready"):
                status, headers, body = Client(port)("GET", f"/health/{kind}", scope=None, bearer=False)
                assert (status, headers.get("cache-control"), body) == (204, "no-store", b""), kind
            yield port
            proc.send_signal(stop_signal)
            assert proc.wait(timeout=10) == 0, f"Manufacturing failed to drain on {stop_signal.name} ({log})"
        finally:
            if proc.poll() is None:
                proc.kill()


def startup_errors():
    cases = (
        ({}, "MANUFACTURING_MONGODB_URI is required"),
        ({"MANUFACTURING_MONGODB_URI": "bad://synthetic-uri-marker@localhost"},
         "invalid MongoDB client configuration"),
        ({"MANUFACTURING_MONGODB_URI": "mongodb://127.0.0.1:1"}, "NABS_IDENTITY_POLICY is required"),
    )
    for settings, expected in cases:
        failed = subprocess.run([str(BINARY)], env={"PATH": os.environ["PATH"], **settings},
                                timeout=8, capture_output=True, text=True)
        assert failed.returncode == 1 and expected in failed.stderr, expected
        assert "synthetic-uri-marker" not in failed.stdout + failed.stderr


def code(body):
    return body.get("code") if isinstance(body, dict) else None


def expect(call, status, method, path, body=None, *, subject=RELEASER, scope=A, error=None):
    got, _, payload = call(method, path, body, subject=subject, scope=scope)
    assert got == status, (method, path, body, got, payload)
    if error:
        assert code(payload) == error, (method, path, payload)
    return payload


def lines(*items):
    return [{"sku": sku, "pieces": pieces, **({"revision": revision} if revision else {})}
            for sku, pieces, revision in items]


def author(call, sku, items, *, release=True, replaces=None, scope=A, **extra):
    """A draft, released as the article's version: the first one, or the next after `replaces`."""
    body = {"sku": sku, **extra, **({"lines": lines(*items)} if items is not None else {})}
    draft = expect(call, 201, "POST", BOMS, body, scope=scope)
    if not release:
        return draft
    answer = {} if replaces is None else {"replaces_previous": replaces}
    return expect(call, 200, "POST", f"{BOMS}/{sku}/draft/release",
                  {"expected_version": draft["version"], **answer}, scope=scope)


def register_articles(md, scope, names):
    for sku, name in names.items():
        register(md, sku, name, scope=scope)


def totals(result, field="materials"):
    return {row["sku"]: row["quantity"] for row in result[field]}


def walk(tree):
    for node in tree:
        yield node
        yield from walk(node["children"])


def machine_structures(call, md):
    names = {"MOTOR": "Servo motor", "SCREW-M8": "M8 screw", "DRIVE": "Drive module", "GRIPPER": "Gripper module",
             "FRAME": "Base frame", "MACHINE-A": "Machine A", "MACHINE-B": "Machine B"}
    register_articles(md, A, names)
    drive = author(call, "DRIVE", [("MOTOR", 1, None), ("SCREW-M8", 8, None)])
    assert drive["status"] == "released" and drive["version"] == 2 and drive["identifier"] == "DRIVE/v1.0"
    author(call, "GRIPPER", [("SCREW-M8", 4, None)])
    author(call, "FRAME", [("SCREW-M8", 16, None)])
    author(call, "MACHINE-A", [("DRIVE", 2, "v1.0"), ("GRIPPER", 1, "v1.0"), ("FRAME", 1, "v1.0")])
    author(call, "MACHINE-B", [("DRIVE", 1, "v1.0"), ("FRAME", 1, "v1.0")])
    return names


def explosion_checks(call):
    query = lambda **p: f"/v1/manufacturing/explosions?{urlencode(p)}"
    one = expect(call, 200, "GET", query(sku="MACHINE-A", revision="v1.0"))
    assert one["basis"] == "gross" and one["quantity"] == "1" and one["unit"] == "EA"
    assert totals(one) == {"MOTOR": "2", "SCREW-M8": "36"}, one["materials"]
    assert {(row["sku"], row["revision"]): row["quantity"] for row in one["assemblies"]} == {
        ("DRIVE", "v1.0"): "2", ("GRIPPER", "v1.0"): "1", ("FRAME", "v1.0"): "1"}
    assert one["edges"] == 7 and one["depth"] == 2
    ten = expect(call, 200, "GET", query(sku="MACHINE-A", revision="v1.0", quantity=10))
    assert totals(ten) == {"MOTOR": "20", "SCREW-M8": "360"}
    nodes = list(walk(ten["tree"]))
    drives = [node for node in nodes if node["sku"] == "DRIVE"]
    assert drives[0]["kind"] == "assembly" and drives[0]["quantity"] == "20" and drives[0]["pieces_per_parent"] == 2
    assert drives[0]["path"] == "MACHINE-A/v1.0>DRIVE/v1.0" and drives[0]["level"] == 1
    assert sum(1 for node in nodes if node["sku"] == "SCREW-M8") == 3
    assert "tree" not in expect(call, 200, "GET", query(sku="MACHINE-A", revision="v1.0", view="summary"))
    only_tree = expect(call, 200, "GET", query(sku="MACHINE-A", revision="v1.0", view="tree"))
    assert "materials" not in only_tree and only_tree["tree"]
    # Gross requirements stay a pure BOM statement, however many pieces are wanted.
    big = expect(call, 200, "GET", query(sku="MACHINE-A", revision="v1.0", quantity=1_000_000))
    assert totals(big)["SCREW-M8"] == "36000000"
    for bad in ({"quantity": 0}, {"quantity": 1_000_001}, {"quantity": "1.5"}, {"quantity": "-1"}, {"view": "x"},
                {"as_of": "2026-02-30"}):
        expect(call, 400 if "as_of" not in bad else 422, "GET", query(sku="MACHINE-A", revision="v1.0", **bad))
    expect(call, 404, "GET", query(sku="MACHINE-A", revision="v9.9"))
    expect(call, 404, "GET", query(sku="UNKNOWN"))
    return ten


def where_used_checks(call):
    def usage(sku, **p):
        return expect(call, 200, "GET", f"/v1/manufacturing/where-used/{sku}?{urlencode(p)}")

    paths = usage("SCREW-M8")
    assert paths["complete"] is True and "incomplete_reason" not in paths
    got = [(i["cursor"], i["quantity_per_top_level_piece"], i["relation"]) for i in paths["items"]]
    assert got == [
        ("MACHINE-A/v1.0>DRIVE/v1.0", "16", "indirect"), ("MACHINE-A/v1.0>FRAME/v1.0", "16", "indirect"),
        ("MACHINE-A/v1.0>GRIPPER/v1.0", "4", "indirect"), ("MACHINE-B/v1.0>DRIVE/v1.0", "8", "indirect"),
        ("MACHINE-B/v1.0>FRAME/v1.0", "16", "indirect"),
    ], got
    first = paths["items"][0]
    assert first["top_level"]["name"] == "Machine A"
    assert [(s["identifier"], s["pieces"]) for s in first["steps"]] == [("MACHINE-A/v1.0", 2), ("DRIVE/v1.0", 8)]
    expect(call, 403, "GET", "/v1/manufacturing/where-used/DRIVE?include=drafts", subject=READER)
    direct = usage("SCREW-M8", mode="direct")
    assert [(i["parent"]["identifier"], i["pieces"]) for i in direct["items"]] == [
        ("DRIVE/v1.0", 8), ("FRAME/v1.0", 16), ("GRIPPER/v1.0", 4)]
    top = usage("SCREW-M8", mode="top-level")
    assert [(i["top_level"]["identifier"], i["path_count"], i["quantity_per_top_level_piece"]) for i in top["items"]] == [
        ("MACHINE-A/v1.0", 3, "36"), ("MACHINE-B/v1.0", 2, "24")]
    # The assistant's typed tools answer the same facts as tables, in the caller's scope.
    catalog = expect(call, 200, "GET", "/v1/assistant/tools", subject=READER)
    assert [tool["name"] for tool in catalog["tools"]] == ["bom_where_used", "bom_components", "bom_plausibility"], catalog
    table = expect(call, 200, "POST", "/v1/assistant/tools/bom_where_used", {"sku": "screw-m8"}, subject=READER)
    assert table["kind"] == "article" and table["query"]["arguments"] == {"sku": "SCREW-M8"}
    assert [(r["sku"], r["relation"], r["quantity"]) for r in table["rows"]] == [
        ("DRIVE", "direct", {"value": "8", "unit": "EA"}), ("FRAME", "direct", {"value": "16", "unit": "EA"}),
        ("GRIPPER", "direct", {"value": "4", "unit": "EA"}),
        ("MACHINE-A", "indirect", {"value": "36", "unit": "EA"}),
        ("MACHINE-B", "indirect", {"value": "24", "unit": "EA"})], table["rows"]
    # How many sit in the assembly itself, beside its whole need.
    assert {r["sku"]: r.get("direct_quantity", {}).get("value") for r in table["rows"]} == {
        "DRIVE": "8", "FRAME": "16", "GRIPPER": "4", "MACHINE-A": None, "MACHINE-B": None}, table["rows"]
    top_rows = expect(call, 200, "POST", "/v1/assistant/tools/bom_where_used",
                      {"sku": "SCREW-M8", "level": "top_level"})["rows"]
    assert [row["sku"] for row in top_rows] == ["MACHINE-A", "MACHINE-B"]
    exploded = expect(call, 200, "GET", "/v1/manufacturing/explosions?sku=MACHINE-A&view=summary")
    parts = expect(call, 200, "POST", "/v1/assistant/tools/bom_components", {"sku": "MACHINE-A", "level": "materials"})
    assert {r["sku"]: r["quantity"]["value"] for r in parts["rows"]} == {
        m["sku"]: m["quantity"] for m in exploded["materials"]}, parts
    assert expect(call, 200, "POST", "/v1/assistant/tools/bom_components",
                  {"sku": "MACHINE-A", "revision": "V1.0", "level": "materials"})["rows"] == parts["rows"]
    expect(call, 404, "POST", "/v1/assistant/tools/bom_components", {"sku": "SCREW-M8"})
    expect(call, 422, "POST", "/v1/assistant/tools/bom_where_used", {"sku": "SCREW-M8", "level": "x"})
    expect(call, 404, "POST", "/v1/assistant/tools/bom_explode_everything", {})
    # An assembly revision: direct use is a path of length one, indirect use is longer.
    drive = usage("DRIVE", revision="v1.0")
    assert [(i["cursor"], i["relation"], i["quantity_per_top_level_piece"]) for i in drive["items"]] == [
        ("MACHINE-A/v1.0", "direct", "2"), ("MACHINE-B/v1.0", "direct", "1")]
    assert usage("DRIVE", revision="v9.9")["items"] == []
    # Stable pagination: pages join to the full list without gaps or duplicates.
    seen, after = [], None
    while True:
        page = usage("SCREW-M8", limit=2, **({"after": after} if after else {}))
        seen += [i["cursor"] for i in page["items"]]
        after = page["next_after"]
        if not after:
            break
    assert seen == [i["cursor"] for i in paths["items"]]
    for bad in ({"mode": "x"}, {"limit": 0}, {"limit": 101}, {"as_of": "x"}):
        expect(call, 400 if "as_of" not in bad else 422, "GET", f"/v1/manufacturing/where-used/SCREW-M8?{urlencode(bad)}")
    return paths


def requirement_checks(call, md):
    root = register(md, "VERSION-KIT", "Kit")
    part = register(md, "VERSION-PIN", "Pin")
    path = f"/v1/articles/{part['id']}/versions"
    first = md.ok(200, "GET", path)["current_version_id"]
    draft = author(call, root["sku"], [(part["sku"], 1, None)], release=False)
    assert draft["lines"][0]["requirement"] == {"kind": "at_least", "version_id": first}

    def release(replaces):
        new = md.ok(201, "POST", path, {"reason": "Synthetic pin change"})
        return md.ok(200, "POST", f"{path}/{new['id']}/release",
                     {"expected_revision": new["revision"], "replaces_previous": replaces})["id"]

    second, third, major = release(True), release(True), release(False)
    bom = f"{BOMS}/{root['sku']}/draft"
    line = f"{bom}/lines/{part['sku']}"

    def matches():
        return expect(call, 200, "GET", f"{bom}?include=article-status")["lines"][0]["article"]["matching_version_ids"]

    assert matches() == [first, second, third]
    expect(call, 422, "PUT", line, {"expected_version": 1, "pieces": 2,
           "requirement": {"kind": "exact", "version_id": root["id"]}}, error="version_not_usable")
    for number, (kind, allowed) in enumerate([("compatible", [first, second, third]), ("at_least", [second, third]), ("exact", [second])], 1):
        requirement = {"kind": kind, "version_id": second}
        expect(call, 200, "PUT", line, {"expected_version": number, "pieces": 2, "requirement": requirement})
        assert matches() == allowed and major not in allowed
    edit = expect(call, 200, "PUT", line, {"expected_version": 4, "pieces": 3})
    assert edit["lines"][0]["requirement"] == requirement
    expect(call, 200, "POST", f"{bom}/release", {"expected_version": 5})
    copy = author(call, root["sku"], None, based_on="v1.0", release=False)
    assert copy["lines"][0]["requirement"] == requirement
    plan = expect(call, 200, "GET", f"/v1/manufacturing/explosions?sku={root['sku']}&revision=v1.0&quantity=3")
    assert plan["materials"][0]["requirement"] == requirement
    md.ok(200, "POST", f"{path}/{second}/change-lifecycle",
          {"expected_revision": 2, "state": "spare_parts_only", "reason": "For existing machines"})
    assert matches() == []
    copied = f"{BOMS}/{root['sku']}/draft"
    expect(call, 422, "PUT", f"{copied}/lines/{part['sku']}",
           {"expected_version": copy["version"], "pieces": 1, "requirement": requirement},
           error="version_not_usable")
    expect(call, 422, "POST", f"{copied}/release", {"expected_version": copy["version"], "replaces_previous": True},
           error="release_blocked")


def authoring_checks(call, md):
    register_articles(md, A, {"CLIP": "Clip", "OLD-PART": "Old part", "KIT": "Kit"})
    expect(call, 404, "GET", f"{BOMS}/KIT/draft")
    draft = expect(call, 201, "POST", BOMS, {"sku": "KIT", "note": "First"})
    assert draft["status"] == "draft" and draft["lines"] == [] and draft["version"] == 1
    expect(call, 409, "POST", BOMS, {"sku": "KIT"}, error="draft_exists")
    # A draft is visible only with the draft grant.
    expect(call, 404, "GET", f"{BOMS}/KIT/draft", subject=READER)
    assert expect(call, 200, "GET", f"{BOMS}/KIT/draft", subject=AUTHOR)["status"] == "draft"
    version = draft["version"]
    with_line = expect(call, 200, "PUT", f"{BOMS}/KIT/draft/lines/CLIP", {"expected_version": version, "pieces": 4})
    assert with_line["version"] == 2 and with_line["lines"][0]["name"] == "Clip" and with_line["lines"][0]["unit"] == "EA"
    # A stale writer is refused and the draft is unchanged.
    expect(call, 409, "PUT", f"{BOMS}/KIT/draft/lines/CLIP", {"expected_version": 1, "pieces": 9}, error="stale_revision")
    changed = expect(call, 200, "PUT", f"{BOMS}/KIT/draft/lines/CLIP", {"expected_version": 2, "pieces": 6})
    assert changed["lines"][0]["pieces"] == 6 and len(changed["lines"]) == 1
    # Invalid input never reaches storage.
    for body, error in (({"pieces": 0}, "invalid_line"), ({"pieces": 1_000_001}, "invalid_line"),
                        ({"pieces": 2, "unit": "KG"}, "unsupported_unit")):
        expect(call, 422, "PUT", f"{BOMS}/KIT/draft/lines/CLIP", {"expected_version": 3, **body}, error=error)
    expect(call, 422, "PUT", f"{BOMS}/KIT/draft/lines/CLIP", {"expected_version": 3, "pieces": -1}, error="invalid_body")
    expect(call, 422, "PUT", f"{BOMS}/KIT/draft/lines/CLIP", {"expected_version": 3, "pieces": 1.5}, error="invalid_body")
    expect(call, 422, "PUT", f"{BOMS}/KIT/draft/lines/KIT", {"expected_version": 3, "pieces": 1}, error="self_reference")
    expect(call, 422, "PUT", f"{BOMS}/KIT/draft/lines/GHOST", {"expected_version": 3, "pieces": 1}, error="article_missing")
    expect(call, 422, "PUT", f"{BOMS}/KIT/draft/lines/DRIVE",
           {"expected_version": 3, "pieces": 1, "revision": "v9.9"}, error="missing_assembly")
    # Concurrent writers with the same version: exactly one wins.
    with ThreadPoolExecutor(4) as pool:
        results = list(pool.map(lambda n: call("PUT", f"{BOMS}/KIT/draft/lines/DRIVE",
                                               {"expected_version": 3, "pieces": n + 1, "revision": "v1.0"},
                                               subject=RELEASER, scope=A), range(4)))
    assert sorted(status for status, _, _ in results) == [200, 409, 409, 409], results
    current = expect(call, 200, "GET", f"{BOMS}/KIT/draft", subject=AUTHOR)
    assert current["version"] == 4 and [l["sku"] for l in current["lines"]] == ["CLIP", "DRIVE"]
    assert current["lines"][1]["kind"] == "assembly" and current["lines"][0]["kind"] == "component"
    removed = expect(call, 200, "DELETE", f"{BOMS}/KIT/draft/lines/DRIVE?expected_version=4")
    assert [l["sku"] for l in removed["lines"]] == ["CLIP"] and removed["lines"][0]["position"] == 1
    expect(call, 409, "DELETE", f"{BOMS}/KIT/draft/lines/CLIP?expected_version=4", error="stale_revision")
    expect(call, 404, "DELETE", f"{BOMS}/KIT/draft/lines/DRIVE?expected_version=5")
    # Validation reports without changing anything; the author may validate but not release.
    report = expect(call, 200, "POST", f"{BOMS}/KIT/draft/validate", {}, subject=AUTHOR)
    assert report["valid"] is True and report["version"] == 5
    assert report["gross_requirement_for_1000"]["materials"][0]["quantity"] == "6000"
    expect(call, 403, "POST", f"{BOMS}/KIT/draft/release", {"expected_version": 5}, subject=AUTHOR)
    # Lifecycle: a blocked article cannot be added and blocks release of an existing draft.
    old = register(md, "OLD-USE", "Old use", scope=A)
    replacement = register(md, "NEW-USE", "New use", scope=A)
    md.ok(201, "PUT", f"/v1/articles/{old['id']}/substitutions/{replacement['id']}",
          {"expected_revision": 0, "status": "approved", "preferred": True, "reason": "Compatible fixture"})
    expect(call, 200, "PUT", f"{BOMS}/KIT/draft/lines/OLD-USE", {"expected_version": 5, "pieces": 1})
    md.ok(200, "POST", f"/v1/articles/{old['id']}/change-lifecycle",
          {"expected_revision": old["revision"], "lifecycle": "blocked", "reason": "Quality hold"})
    blocked = expect(call, 200, "POST", f"{BOMS}/KIT/draft/validate", {}, subject=AUTHOR)
    assert blocked["valid"] is False and {
        i["code"] for i in blocked["issues"] if i["sku"] == "OLD-USE"
    } == {"article_not_usable", "replacement_available"}, blocked
    detail = expect(call, 200, "GET", f"{BOMS}/KIT/draft?include=article-status", subject=AUTHOR)
    old_line = next(line for line in detail["lines"] if line["sku"] == "OLD-USE")
    assert old_line["article"] == {"lifecycle": "blocked", "new_document_use": "denied", "replacement_count": 1,
                                   "matching_version_ids": []}
    assert old_line["pieces"] == 1 and old_line["unit"] == "EA"
    released_blocked = expect(call, 422, "POST", f"{BOMS}/KIT/draft/release", {"expected_version": 6}, error="release_blocked")
    assert any(i["code"] == "article_not_usable" for i in released_blocked["issues"])
    still_draft = expect(call, 200, "GET", f"{BOMS}/KIT/draft", subject=AUTHOR)
    assert still_draft["status"] == "draft"
    expect(call, 200, "DELETE", f"{BOMS}/KIT/draft/lines/OLD-USE?expected_version=6")
    expect(call, 422, "PUT", f"{BOMS}/KIT/draft/lines/OLD-USE", {"expected_version": 7, "pieces": 1}, error="article_not_usable")
    # Release, then immutability.
    released = expect(call, 200, "POST", f"{BOMS}/KIT/draft/release", {"expected_version": 7})
    assert released["status"] == "released" and released["revision"] == "v1.0" and released["released_at"]
    for method, path, body in (
        ("PUT", f"{BOMS}/KIT/v1.0/lines/CLIP", {"expected_version": 8, "pieces": 1}),
        ("DELETE", f"{BOMS}/KIT/v1.0/lines/CLIP?expected_version=8", None),
        ("PATCH", f"{BOMS}/KIT/v1.0", {"expected_version": 8, "note": "x"}),
        ("DELETE", f"{BOMS}/KIT/v1.0?expected_version=8", None),
        ("POST", f"{BOMS}/KIT/v1.0/release", {"expected_version": 8}),
    ):
        expect(call, 409, method, path, body, error="revision_released")
    assert expect(call, 200, "GET", f"{BOMS}/KIT/v1.0", subject=READER)["status"] == "released"
    # A released revision is a subassembly once another revision pins it.
    register_articles(md, A, {"CASE": "Case"})
    author(call, "CASE", [("KIT", 2, "v1.0")])
    assert totals(expect(call, 200, "GET", "/v1/manufacturing/explosions?sku=CASE&revision=v1.0&quantity=5")) == {"CLIP": "60"}
    # A new revision starts from the released one; the original stays as it was.
    changed = author(call, "KIT", None, release=False, based_on="v1.0")
    assert [l["pieces"] for l in changed["lines"]] == [6] and changed["based_on_revision"] == "v1.0"
    return old


def article_read_checks(call, md):
    # A legitimate similar result must never supply facts for the requested exact SKU.
    near = register(md, "SCOPE-PART-M8", "Scope part M8", scope=A)
    foreign = register(md, "SCOPE-PART", "Other company's exact part", scope=B)
    path = "/v1/articles:find-by-sku?sku=SCOPE-PART"
    catalog = "/v1/articles:catalog"
    lookup = expect(md, 200, "GET", path, subject=AUTHOR, scope=B)
    assert lookup["id"] == foreign["id"] and lookup["organization_id"] == COMPANY_B
    expect(md, 404, "GET", path, subject=AUTHOR, scope=A)
    matches = expect(md, 200, "POST", catalog, {"query": "SCOPE-PART", "limit": 10}, subject=AUTHOR)
    assert near["id"] in {item["id"] for item in matches["items"]}, matches
    assert all(item["sku"] != "SCOPE-PART" for item in matches["items"]), matches

    for rejected in ("scope-part", "SCOPE-PART", "NO-SUCH-PART"):
        expect(call, 422, "POST", BOMS, {"sku": "CASE", "lines": lines((rejected, 2, None))},
               error="invalid_line" if rejected == "scope-part" else "article_missing")
    expect(call, 404, "GET", f"{BOMS}/CASE/draft", subject=AUTHOR)

    # The same bearer and company pass Manufacturing's guards, then Master Data denies both reads.
    expect(md, 403, "GET", path, subject=READER, scope=B)
    expect(md, 403, "POST", catalog, {"query": "SCOPE-PART", "limit": 10}, subject=READER, scope=B)
    expect(call, 403, "POST", BOMS, {"sku": "SCOPE-PART"},
           subject=READER, scope=B, error="forbidden")
    expect(call, 404, "GET", f"{BOMS}/SCOPE-PART/draft", subject=AUTHOR, scope=B)

    # This SKU is registrable and exact-searchable, but the catalog requires a search term.
    hyphens = register(md, "---", "Hyphen-only fixture", scope=B)
    exact = expect(md, 200, "GET", "/v1/articles:find-by-sku?sku=---", subject=AUTHOR, scope=B)
    assert exact["id"] == hyphens["id"]
    query = {"query": "---", "limit": 10}
    rejected = expect(md, 422, "POST", catalog, query, subject=AUTHOR, scope=B)
    assert rejected == {"type": "about:blank", "title": "Unprocessable Entity", "status": 422,
                        "detail": "Invalid Article search query"}
    expect(md, 403, "POST", catalog, query, subject=READER, scope=B)
    command = {"sku": "---"}
    expect(call, 503, "POST", BOMS, command, subject=AUTHOR, scope=B, error="unavailable")
    expect(call, 403, "POST", BOMS, command, subject=READER, scope=B, error="forbidden")
    expect(call, 404, "GET", f"{BOMS}/---/draft", subject=AUTHOR, scope=B)


def race_once(call, sku, lag=0):
    """Creates one scoped pin twice at once, with different content."""
    gate = Barrier(2)

    def first():
        gate.wait()
        sleep(lag)
        return call("POST", BOMS, {"sku": sku, "lines": lines(("RACE-C1", 3, None))},
                    subject=RELEASER, scope=A)

    def second():
        gate.wait()
        return call("POST", BOMS, {"sku": sku, "lines": lines(("RACE-C2", 5, None))},
                    subject=RELEASER, scope=A)

    with ThreadPoolExecutor(2) as pool:
        one, other = pool.submit(first), pool.submit(second)
        return one.result(), other.result()


def one_identity(call, sku, first_result, second_result):
    """Exactly one create won; the detail, the directory and the explosion show only it."""
    assert sorted([first_result[0], second_result[0]]) == [201, 409], (sku, first_result, second_result)
    first_won = first_result[0] == 201
    component, pieces = ("RACE-C1", 3) if first_won else ("RACE-C2", 5)
    assert code((second_result if first_won else first_result)[2]) == "draft_exists"
    detail = expect(call, 200, "GET", f"{BOMS}/{sku}/draft", subject=RELEASER)
    assert [(l["sku"], l["pieces"]) for l in detail["lines"]] == [(component, pieces)], (sku, detail)
    expect(call, 200, "POST", f"{BOMS}/{sku}/draft/release", {"expected_version": detail["version"]})
    assert totals(expect(call, 200, "GET", f"/v1/manufacturing/explosions?sku={sku}&revision=v1.0&quantity=2",
                         subject=READER)) == {component: str(pieces * 2)}
    listed = expect(call, 200, "GET", f"{BOMS}?sku={sku}&revision=v1.0", subject=READER)["items"]
    assert [i["identifier"] for i in listed] == [f"{sku}/v1.0"], listed
    return first_won


def pin_race_checks(call, md, rounds=20):
    """Two creations of one scoped pin race: exactly one wins and every read agrees with it."""
    register_articles(md, A, {"RACE-C1": "Race one", "RACE-C2": "Race two"})
    winners = set()
    for n in range(rounds):
        sku = f"RACE-{n:02d}"
        register_articles(md, A, {sku: f"Race {n}"})
        lag = (0, 0.01, 0.03, 0.06, 0.1)[n % 5]  # shifts the overlap so either API can win
        first_result, second_result = race_once(call, sku, lag)
        winners.add("first" if one_identity(call, sku, first_result, second_result) else "second")
    print(f"Pin race: {rounds} rounds, winners seen: {sorted(winners)}")


def hold_claim(mongo, uri, sku, hold, outcome):
    """A writer whose transaction holds the pin claim for `hold` seconds before it commits or aborts."""
    js = f"""
        const c = new Mongo({json.dumps(uri)});
        const s = c.startSession();
        s.startTransaction({{readConcern: {{level: "snapshot"}}, writeConcern: {{w: "majority"}}}});
        s.getDatabase("manufacturing").bom_pin_claims.insertOne(
            {{tenant: {json.dumps(TENANT)}, organization: {json.dumps(COMPANY_A)}, sku: {json.dumps(sku)}, revision: "draft"}});
        c.getDB("manufacturing").hold_marker.insertOne({{sku: {json.dumps(sku)}}});
        sleep({int(hold * 1000)});
        s.{outcome}Transaction();
    """
    pool = ThreadPoolExecutor(1)
    held = pool.submit(mongo, js)
    deadline = monotonic() + 60
    while mongo(f'print(new Mongo({json.dumps(uri)}).getDB("manufacturing").hold_marker.countDocuments({{sku: {json.dumps(sku)}}}))').strip() != "1":
        assert monotonic() < deadline, "the claim holder never started"
    return held


def slow_write_checks(call, md, mongo, uri):
    """Delayed or uncertain writers: a claim is never taken over or freed by time, only by its own transaction."""
    register_articles(md, A, {"SLOW-A": "Slow A", "SLOW-B": "Slow B", "SLOW-C": "Slow C"})

    # A delayed writer that rolls back: both creates wait for it, then exactly one wins.
    held = hold_claim(mongo, uri, "SLOW-A", 4, "abort")
    started = monotonic()
    first_result, second_result = race_once(call, "SLOW-A")
    assert monotonic() - started >= 0.5, "the creates did not wait for the claim holder"
    held.result()
    one_identity(call, "SLOW-A", first_result, second_result)

    # A delayed writer that commits: neither API may create the pin, now or later.
    held = hold_claim(mongo, uri, "SLOW-B", 4, "commit")
    first_result, second_result = race_once(call, "SLOW-B")
    held.result()
    assert (first_result[0], second_result[0]) == (409, 409), (first_result, second_result)
    assert code(second_result[2]) == "draft_exists"
    # The claim holder wrote no record: the pin stays unusable and nothing half-exists.
    for _ in range(2):
        first_result, second_result = race_once(call, "SLOW-B")
        assert (first_result[0], second_result[0]) == (409, 409), (first_result, second_result)
    expect(call, 404, "GET", f"{BOMS}/SLOW-B/draft", subject=RELEASER)

    # A writer slower than the request limit: the creates fail closed with 503 and the late commit wins.
    held = hold_claim(mongo, uri, "SLOW-C", 16, "commit")
    first_result, second_result = race_once(call, "SLOW-C")
    assert (first_result[0], second_result[0]) == (503, 503), (first_result, second_result)
    held.result()
    first_result, second_result = race_once(call, "SLOW-C")
    assert (first_result[0], second_result[0]) == (409, 409), (first_result, second_result)
    expect(call, 404, "GET", f"{BOMS}/SLOW-C/draft", subject=RELEASER)

    print("Slow writers: a claim is never taken over or freed by time")


def revision_checks(call, md):
    # Cycle: A new DRIVE version would contain a machine that contains DRIVE.
    draft = expect(call, 201, "POST", BOMS, {"sku": "DRIVE"})
    expect(call, 422, "PUT", f"{BOMS}/DRIVE/draft/lines/MACHINE-A", {"expected_version": 1, "pieces": 1, "revision": "v1.0"},
           error="cycle")
    expect(call, 204, "DELETE", f"{BOMS}/DRIVE/draft?expected_version={draft['version']}")
    expect(call, 404, "GET", f"{BOMS}/DRIVE/draft", subject=AUTHOR)
    # Multiple revisions with effectivity windows; the newest that applies counts.
    author(call, "MACHINE-B", [("DRIVE", 2, "v1.0"), ("FRAME", 1, "v1.0")], valid_from="2027-01-01",
           replaces=False)
    old = expect(call, 200, "GET", "/v1/manufacturing/explosions?sku=MACHINE-B&revision=v1.0")
    assert totals(old)["SCREW-M8"] == "24"
    later = expect(call, 200, "GET", "/v1/manufacturing/explosions?sku=MACHINE-B&as_of=2027-06-01")
    assert later["root"]["revision"] == "v2.0"
    jan = expect(call, 200, "GET", "/v1/manufacturing/explosions?sku=MACHINE-B&as_of=2026-12-31")
    assert jan["root"]["revision"] == "v1.0"
    detail = expect(call, 200, "GET", f"{BOMS}/MACHINE-B/v2.0", subject=READER)
    assert [r["revision"] for r in detail["revisions"]] == ["v1.0", "v2.0"] and detail["valid_from"] == "2027-01-01"
    # Where-used for a revision that is not valid yet disappears from an earlier date.
    early = expect(call, 200, "GET", "/v1/manufacturing/where-used/DRIVE?as_of=2026-06-01&mode=top-level")
    assert [i["top_level"]["identifier"] for i in early["items"]] == ["MACHINE-A/v1.0", "MACHINE-B/v1.0"]
    latest = expect(call, 200, "GET", "/v1/manufacturing/where-used/DRIVE?as_of=2027-06-01&mode=top-level")
    assert "MACHINE-B/v2.0" in [i["top_level"]["identifier"] for i in latest["items"]]


def version_checks(call, md):
    """Article and bill of materials share one version: a replacement reaches every structure that
    takes the version it replaces, any other change stays where it is asked for."""
    register_articles(md, A, {"V-MOTOR": "Motor", "V-BOLT": "Bolt", "V-FRAME": "Frame", "V-LINE": "Line"})
    author(call, "V-FRAME", [("V-MOTOR", 2, None)])
    author(call, "V-LINE", [("V-FRAME", 1, "v1.0")])

    def parts():
        return totals(expect(call, 200, "GET", "/v1/manufacturing/explosions?sku=V-LINE&revision=v1.0"))

    def change(items, replaces):
        draft = author(call, "V-FRAME", items, release=False)
        path = f"{BOMS}/V-FRAME/draft/release"
        expect(call, 422, "POST", path, {"expected_version": draft["version"]}, error="replaces_previous_missing")
        released = expect(call, 200, "POST", path,
                          {"expected_version": draft["version"], "replaces_previous": replaces})
        article = md.ok(200, "GET", "/v1/articles:find-by-sku?sku=V-FRAME")
        versions = md.ok(200, "GET", f"/v1/articles/{article['id']}/versions")
        assert versions["items"][0]["label"] == released["revision"], (versions, released)
        return released["revision"]

    assert parts() == {"V-MOTOR": "2"}
    assert change([("V-MOTOR", 2, None), ("V-BOLT", 4, None)], True) == "v1.1"
    assert parts() == {"V-MOTOR": "2", "V-BOLT": "4"}
    assert change([("V-BOLT", 9, None)], False) == "v2.0"
    assert parts() == {"V-MOTOR": "2", "V-BOLT": "4"}


def access_checks(call):
    status, headers, body = call("GET", BOMS, bearer=False)
    assert status == 401 and code(body) == "unauthenticated", (status, body)
    assert headers.get("cache-control") == "no-store"
    assert headers.get("www-authenticate") == "Bearer"

    for method, path, body in (("POST", BOMS, {"sku": "NOPE"}), ("GET", f"{BOMS}?status=draft", None)):
        expect(call, 403, method, path, body, subject=READER)
    expect(call, 403, "POST", BOMS, {"sku": "NOPE"}, subject="synthetic-bom-planner")
    # A grant for one company is never valid for another, and the other company sees none of the data.
    external = (identity.OTHER_TENANT, identity.EXTERNAL_ORGANIZATION)
    expect(call, 403, "GET", f"{BOMS}", subject=READER, scope=external)
    expect(call, 403, "GET", "/v1/manufacturing/where-used/SCREW-M8", subject=READER, scope=(identity.OTHER_TENANT, COMPANY_A))
    assert expect(call, 200, "GET", BOMS, subject=READER, scope=B)["items"] == []
    expect(call, 404, "GET", f"{BOMS}/MACHINE-A/v1.0", subject=READER, scope=B)
    expect(call, 404, "GET", "/v1/manufacturing/explosions?sku=MACHINE-A&revision=v1.0", subject=READER, scope=B)
    assert expect(call, 200, "GET", "/v1/manufacturing/where-used/SCREW-M8", subject=READER, scope=B)["items"] == []
    status, _, body = call("POST", BOMS, b"{" + b" " * 40_000 + b"}", subject=RELEASER, scope=A, content_type="application/json")
    assert status == 413, status
    padded = json.dumps({"sku": "PADDED"}).replace("{", "{" + " " * 8000, 1)
    register_failed = call("POST", BOMS, padded.encode(), subject=RELEASER, scope=A, content_type="application/json")
    assert register_failed[0] == 422 and code(register_failed[2]) == "article_missing", register_failed
    # Article lifecycle information is shown when the reader may see articles.
    detail = expect(call, 200, "GET", f"{BOMS}/MACHINE-A/v1.0?include=article-status", subject=AUTHOR)
    assert detail["article_status"] == "included" and detail["lines"][0]["article"]["lifecycle"] == "active"
    expect(call, 403, "GET", f"{BOMS}/MACHINE-A/v1.0?include=article-status", subject=READER)


def reference_checks(call, md):
    """Costs from Master Data's purchase prices, a reference revision and the plausibility check."""
    motor = md.ok(200, "GET", "/v1/articles:find-by-sku?sku=MOTOR")
    md.ok(200, "POST", f"/v1/articles/{motor['id']}/set-commercial", {
        "expected_revision": motor["revision"], "kind": "bought_in_part",
        "purchase_price": {"amount": "120", "currency": "EUR", "per": {"value": "1", "unit": "EA"}}},
        subject="synthetic-writer")
    priced = expect(call, 200, "GET", "/v1/manufacturing/explosions?sku=MACHINE-A&revision=v1.0&include=costs")
    assert priced["cost"] == {"priced": 1, "unpriced": 1, "without_supplier": 2}, priced["cost"]
    node = next(n for n in walk(priced["tree"]) if n["sku"] == "MOTOR")
    assert node["cost"] == {"amount": "240.00", "currency": "EUR"} and node["supplier"] == "missing", node
    # Without the right to purchase prices the tree comes with its suppliers and without a cost.
    hidden = expect(call, 200, "GET", "/v1/manufacturing/explosions?sku=MACHINE-A&revision=v1.0&include=costs",
                    subject=AUTHOR)
    assert hidden["costs_withheld"] is True and "cost" not in hidden, hidden
    for part in [*walk(hidden["tree"]), *hidden["materials"]]:
        assert "cost" not in part and "unit_price" not in part, part
    assert "costs_withheld" not in priced
    expect(call, 403, "PUT", f"{BOMS}/MACHINE-A/v1.0/reference", {"family": "Machines"}, subject=AUTHOR)
    marked = expect(call, 200, "PUT", f"{BOMS}/MACHINE-A/v1.0/reference", {"family": "Machines"})
    assert marked["reference"] == {"family": "Machines"}, marked
    listed = expect(call, 200, "GET", "/v1/manufacturing/references?family=Machines", subject=READER)
    assert [i["identifier"] for i in listed["items"]] == ["MACHINE-A/v1.0"], listed
    draft = author(call, "MACHINE-A", [("DRIVE", 4, "v1.0"), ("FRAME", 1, "v1.0")], release=False)
    expect(call, 409, "PUT", f"{BOMS}/MACHINE-A/draft/reference", {}, error="not_released")
    report = expect(call, 200, "POST", f"{BOMS}/MACHINE-A/draft/plausibility", {})
    assert report["family"] == "Machines" and report["reference"]["identifier"] == "MACHINE-A/v1.0", report
    found = {(f["code"], f.get("sku")) for f in report["findings"]}
    assert found == {("quantity_deviation", "MOTOR"), ("no_price", "SCREW-M8"),
                     ("no_supplier", "MOTOR"), ("no_supplier", "SCREW-M8")}, found
    unpriced = expect(call, 200, "POST", f"{BOMS}/MACHINE-A/draft/plausibility", {}, subject=AUTHOR)
    assert unpriced["costs_withheld"] is True and "cost" not in unpriced, unpriced
    assert {(f["code"], f.get("sku")) for f in unpriced["findings"]} == found - {("no_price", "SCREW-M8")}, unpriced
    assert not any(key in f["evidence"] for f in unpriced["findings"]
                   for key in ("unit_price", "reference_unit_price", "cost", "reference_cost")), unpriced
    motors = next(f for f in report["findings"] if f["code"] == "quantity_deviation")
    assert motors["evidence"]["quantity"] == "4" and motors["evidence"]["reference_quantity"] == "2", motors
    # Without a reference the check says so; nothing was written by reading.
    expect(call, 204, "DELETE", f"{BOMS}/MACHINE-A/v1.0/reference")
    alone = expect(call, 200, "POST", f"{BOMS}/MACHINE-A/draft/plausibility", {})
    assert "reference" not in alone and any(f["code"] == "no_reference" for f in alone["findings"]), alone
    expect(call, 204, "DELETE", f"{BOMS}/MACHINE-A/draft?expected_version={draft['version']}")


def directory_checks(call):
    everything = expect(call, 200, "GET", f"{BOMS}?limit=100", subject=READER)
    ids = [i["identifier"] for i in everything["items"]]
    assert ids == sorted(ids, key=lambda s: tuple(s.split("/"))), ids
    assert {"DRIVE/v1.0", "MACHINE-A/v1.0", "MACHINE-B/v1.0", "MACHINE-B/v2.0", "KIT/v1.0"} <= set(ids)
    assert "KIT/draft" not in ids, "drafts are not listed by default"
    usage = {i["identifier"]: i["usage"] for i in everything["items"]}
    assert usage["DRIVE/v1.0"] == "subassembly" and usage["MACHINE-A/v1.0"] == "top_level" and usage["KIT/v1.0"] == "subassembly"
    assert [i["identifier"] for i in expect(call, 200, "GET", f"{BOMS}?q=machine&sku=MACHINE-A", subject=READER)["items"]] == ["MACHINE-A/v1.0"]
    assert {i["sku"] for i in expect(call, 200, "GET", f"{BOMS}?q=MACHINE", subject=READER)["items"]} == {"MACHINE-A", "MACHINE-B"}
    assert [i["identifier"] for i in expect(call, 200, "GET", f"{BOMS}?q=machine-b/v2", subject=READER)["items"]] == ["MACHINE-B/v2.0"]
    assert [i["identifier"] for i in expect(call, 200, "GET", f"{BOMS}?q=gripper", subject=READER)["items"]] == ["GRIPPER/v1.0"]
    assert expect(call, 200, "GET", f"{BOMS}?q=.*", subject=READER)["items"] == []
    # Which articles of a list are assemblies, drafts only for those who may draft.
    marked = "/v1/manufacturing/bom-articles?skus=KIT,DRIVE,SCREW-M8"
    revisions = {row["sku"]: [(r["revision"], r["status"]) for r in row["revisions"]]
                 for row in expect(call, 200, "GET", marked, subject=AUTHOR)["items"]}
    assert set(revisions) == {"KIT", "DRIVE"} and ("draft", "draft") in revisions["KIT"], revisions
    assert revisions["KIT"][-1] == ("draft", "draft"), "released revisions come first"
    seen = expect(call, 200, "GET", marked, subject=READER)["items"]
    assert all(r["status"] == "released" for row in seen for r in row["revisions"])
    expect(call, 400, "GET", "/v1/manufacturing/bom-articles?skus=not%20valid")
    # All of them, to filter the article list; one with only a draft is named to who may draft.
    every = expect(call, 200, "GET", "/v1/manufacturing/assembly-skus", subject=READER)
    assert every["skus"] == sorted(every["skus"]) and not every["truncated"], every
    assert {"DRIVE", "MACHINE-A", "MACHINE-B"} <= set(every["skus"]) and "SCREW-M8" not in every["skus"], every
    drafts = expect(call, 200, "GET", f"{BOMS}?status=draft", subject=AUTHOR)
    assert [i["identifier"] for i in drafts["items"]] == ["KIT/draft"]
    assert {i["status"] for i in expect(call, 200, "GET", f"{BOMS}?status=all&limit=100", subject=AUTHOR)["items"]} == {"draft", "released"}
    by_name = expect(call, 200, "GET", f"{BOMS}?sort=name&order=desc&limit=100", subject=READER)
    names = [i["name"] for i in by_name["items"]]
    assert names == sorted(names, reverse=True)
    for sort, order in (("sku", "asc"), ("sku", "desc"), ("name", "asc"), ("name", "desc")):
        seen, cursor = [], {}
        while True:
            page = expect(call, 200, "GET", f"{BOMS}?{urlencode({'limit': 3, 'sort': sort, 'order': order, **cursor})}", subject=READER)
            seen += [i["identifier"] for i in page["items"]]
            nxt = page["next_after"]
            if not nxt:
                break
            cursor = {"after_key": nxt["key"], "after_sku": nxt["sku"], "after_revision": nxt["revision"]}
        full = expect(call, 200, "GET", f"{BOMS}?{urlencode({'limit': 100, 'sort': sort, 'order': order})}", subject=READER)
        assert seen == [i["identifier"] for i in full["items"]] and len(seen) == len(set(seen)), (sort, order, seen)
    for bad in ("limit=0", "limit=101", "sort=x", "order=x", "status=x", "q=", "as_of=2026-13-01", "after_sku=A"):
        expect(call, 400 if not bad.startswith("as_of") else 422, "GET", f"{BOMS}?{bad}", subject=READER)
    dated = expect(call, 200, "GET", f"{BOMS}?sku=MACHINE-B&as_of=2026-06-01", subject=READER)
    assert [(i["identifier"], i["effective"]) for i in dated["items"]] == [("MACHINE-B/v1.0", True)]


def seed_bulk(mongo, internal, per_company=100):
    """Shared subassemblies, three levels, two revisions each, two companies."""
    code_js = f"""
        const d = new Mongo({json.dumps(internal)}).getDB("manufacturing");
        const companies = [[{json.dumps(TENANT)}, {json.dumps(COMPANY_A)}], [{json.dumps(TENANT)}, {json.dumps(COMPANY_B)}]];
        const N = {per_company};
        let total = 0, lineTotal = 0;
        for (const [tenant, organization] of companies) {{
            const rows = [];
            const row = (sku, revision, items) => {{
                total++; lineTotal += items.length;
                rows.push({{tenant, organization, sku, revision, name: "Bulk " + sku, status: "released",
                    source: "authored", version: 2, line_count: items.length,
                    lines: items.map((l, i) => ({{position: i + 1, sku: l[0], name: "Bulk " + l[0], pieces: l[1],
                        ...(l[2] ? {{revision: l[2]}} : {{}}), unit: "EA"}}))}});
            }};
            for (const rev of ["A", "B"]) for (let i = 0; i < N; i++) {{
                const part = (k) => "PART-" + String((i * 7 + k * 13) % 400).padStart(3, "0");
                row("SUB-" + String(i).padStart(3, "0"), rev, Array.from({{length: 12}}, (_, k) => [part(k), k % 5 + 1]));
            }}
            for (const rev of ["A", "B"]) for (let i = 0; i < N; i++) {{
                const items = Array.from({{length: 6}}, (_, k) => ["SUB-" + String((i * 3 + k * 17) % N).padStart(3, "0"), k % 3 + 1, rev]);
                for (let k = 0; k < 4; k++) items.push(["PART-" + String((i + k * 31) % 400).padStart(3, "0"), 2]);
                row("MOD-" + String(i).padStart(3, "0"), rev, items);
            }}
            for (const rev of ["A", "B"]) for (let i = 0; i < N; i++) {{
                const items = Array.from({{length: 5}}, (_, k) => ["MOD-" + String((i * 5 + k * 11) % N).padStart(3, "0"), k % 2 + 1, rev]);
                for (let k = 0; k < 3; k++) items.push(["PART-" + String((i * 3 + k) % 400).padStart(3, "0"), 1]);
                row("TOP-" + String(i).padStart(3, "0"), rev, items);
            }}
            d.bom_revisions.insertMany(rows);
        }}
        print(JSON.stringify({{documents: total, lines: lineTotal}}));
    """
    return json.loads(mongo(code_js).strip().splitlines()[-1])


def explain(mongo, internal, filter_js, sort_js="{}"):
    plan = mongo(f"""
        const d = new Mongo({json.dumps(internal)}).getDB("manufacturing");
        const e = d.bom_revisions.find({filter_js}).sort({sort_js}).explain("executionStats");
        const stage = JSON.stringify(e.queryPlanner.winningPlan);
        const s = e.executionStats;
        print(JSON.stringify({{ixscan: stage.includes("IXSCAN"), collscan: stage.includes("COLLSCAN"),
            returned: s.nReturned, keys: s.totalKeysExamined, docs: s.totalDocsExamined, ms: s.executionTimeMillis}}));
    """)
    return json.loads(plan.strip().splitlines()[-1])


def timed(call, path, subject=READER, scope=A, repeat=25, status=200):
    samples = []
    for _ in range(repeat):
        started = perf_counter()
        got, _, body = call("GET", path, subject=subject, scope=scope)
        samples.append((perf_counter() - started) * 1000)
        assert got == status, (path, got, body)
    return round(percentile(samples, 0.5), 1), round(percentile(samples, 0.95), 1), body


def performance_report(call, mongo, internal):
    counts = seed_bulk(mongo, internal)
    report = []

    def measure(label, path, **kwargs):
        p50, p95, body = timed(call, path, **kwargs)
        report.append((label, p50, p95))
        return body

    page = measure("directory first page", f"{BOMS}?limit=25")
    assert len(page["items"]) == 25 and page["next_after"]
    measure("directory search q=MOD-04", f"{BOMS}?q=MOD-04&limit=25")
    measure("directory sort=name page", f"{BOMS}?sort=name&limit=25")
    deep = measure("directory keyset page 2", f"{BOMS}?limit=25&{urlencode({'after_key': page['next_after']['key'], 'after_sku': page['next_after']['sku'], 'after_revision': page['next_after']['revision']})}")
    assert deep["items"][0]["identifier"] > page["items"][-1]["identifier"]
    tree = measure("explosion TOP-007/A x100", "/v1/manufacturing/explosions?sku=TOP-007&revision=A&quantity=100")
    assert tree["edges"] > 0 and tree["depth"] == 3 and tree["materials"]
    measure("explosion summary TOP-042/B", "/v1/manufacturing/explosions?sku=TOP-042&revision=B&view=summary")
    shared = measure("where-used PART-013 paths", "/v1/manufacturing/where-used/PART-013?limit=100")
    assert shared["items"], "shared purchased part is used"
    measure("where-used PART-013 top-level", "/v1/manufacturing/where-used/PART-013?mode=top-level&limit=100")
    measure("where-used SUB-010/A direct", "/v1/manufacturing/where-used/SUB-010?revision=A&mode=direct")
    other = measure("other company directory", f"{BOMS}?limit=25", scope=B)
    assert other["items"] and all(not item["identifier"].startswith(("MACHINE", "DRIVE", "KIT")) for item in other["items"])
    # The other company's usage is its own: identical shape, never merged with company A.
    assert expect(call, 200, "GET", "/v1/manufacturing/where-used/PART-013?limit=100", subject=READER, scope=B)["items"] == shared["items"]
    scope_js = f'tenant: {json.dumps(TENANT)}, organization: {json.dumps(COMPANY_A)}'
    plans = {
        "where-used elemMatch": explain(mongo, internal, f'{{{scope_js}, status: "released", lines: {{$elemMatch: {{sku: "PART-013"}}}}}}'),
        "directory keyset": explain(mongo, internal, f'{{{scope_js}, status: "released"}}', '{sku: 1, revision: 1}'),
        "pin lookup": explain(mongo, internal, f'{{{scope_js}, sku: "TOP-007", revision: "A"}}'),
    }
    for name, plan in plans.items():
        assert plan["ixscan"] and not plan["collscan"], (name, plan)
    print(f"BOM performance: {counts['documents']} documents, {counts['lines']} lines, 2 companies, "
          f"3 levels, 2 revisions, 25 samples each over local HTTP (Docker Mongo, debug build)")
    for label, p50, p95 in report:
        print(f"  {label:34} p50 {p50:7.1f} ms   p95 {p95:7.1f} ms")
    for name, plan in plans.items():
        print(f"  explain {name:22} {plan}")
    assert max(p95 for _, _, p95 in report) < 2000


def build_sdk_reader():
    # Compile before starting the owners so a cold Cargo cache cannot consume
    # the live check's deadline or the synthetic tokens' lifetime.
    build = subprocess.run(
        ["cargo", "test", "--locked", "-p", "manufacturing", "--test", "bom_owner_reads",
         "--no-run", "--message-format=json-render-diagnostics"],
        stdout=subprocess.PIPE, text=True, check=True, timeout=600,
    )
    executables = [
        message["executable"] for message in map(json.loads, build.stdout.splitlines())
        if message["reason"] == "compiler-artifact" and message["target"]["name"] == "bom_owner_reads"
        and message.get("executable")
    ]
    assert len(executables) == 1, "expected one SDK BOM reader test executable"
    return executables[0]


def sdk_reads(reader, port, directory):
    fixture = Path(directory) / "bom-sdk-fixture.json"
    fixture.write_text(json.dumps({
        "port": port, "tenant": TENANT, "company_a": COMPANY_A, "company_b": COMPANY_B,
        "foreign_tenant": identity.OTHER_TENANT, "foreign_company": identity.EXTERNAL_ORGANIZATION,
        "reader": identity.token(subject=READER), "author": identity.token(subject=AUTHOR),
        "no_plan_grant": identity.token(subject="synthetic-planning-no-bom"),
    }))
    subprocess.run(
        [reader, "--ignored"],
        env=dict(os.environ, MANUFACTURING_BOM_SDK_FIXTURE=str(fixture)),
        check=True, timeout=30,
    )


def main():
    assert BINARY.exists(), f"Build {BINARY} first"
    startup_errors()
    sdk_reader = build_sdk_reader()
    with TemporaryDirectory() as directory, fixture_replica_databases(
        {"master": "master_data", "manufacturing": "manufacturing", "inventory": "inventory"}
    ) as (uris, mongo, internal):
        identity.DIRECTORY = Path(directory) / "identity"
        identity.KEY = identity.DIRECTORY / "issuer-test.key"
        identity.initialize()
        manufacturing_policy(directory)
        inventory, inventory_env = stock_run.inventory_settings(
            uris["inventory"], stock_run.grants(directory),
        )
        with master_data(uris["master"], directory, None) as md_port:
            md = Client(md_port)
            with manufacturing(uris["manufacturing"], md_port, directory) as port:
                call = Client(port)
                machine_structures(call, md)
                explosion_checks(call)
                where_used_checks(call)
                authoring_checks(call, md)
                pin_race_checks(call, md)
                slow_write_checks(call, md, mongo, internal["manufacturing"])
                revision_checks(call, md)
                version_checks(call, md)
                access_checks(call)
                directory_checks(call)
                reference_checks(call, md)
                article_read_checks(call, md)
                sdk_reads(sdk_reader, port, directory)
                requirement_checks(call, md)
                for code in ("EA", "KG"):
                    md.ok(201, "POST", "/v1/units:register", {"code": code}, subject="synthetic-writer")
                for sku in ("RAW-BAR", "Z-CAP", "CUT-BLANK", "FINISHED-SHAFT", "MASS-ONLY"):
                    article = register(md, sku, sku)
                    if sku == "Z-CAP":
                        continue  # Without a unit configuration an article is kept in whole pieces.
                    unit = "KG" if sku == "MASS-ONLY" else "EA"
                    md.ok(201, "POST", f"/v1/articles/{article['id']}/unit-roles",
                          {"expected_revision": 0, "stock": {"unit": unit, "increment": "1"}},
                          subject="synthetic-writer")
                blank = author(call, "CUT-BLANK", [("RAW-BAR", 1, None), ("Z-CAP", 1, None)])
                finished = author(call, "FINISHED-SHAFT", [("CUT-BLANK", 1, "v1.0")])
                mass_only = author(call, "MASS-ONLY", [("RAW-BAR", 1, None), ("Z-CAP", 1, None)])
                runs = stock_run.prove_stock_runs(
                    call, port, inventory, inventory_env, mongo, internal["inventory"],
                    (blank, finished, mass_only),
                )
                measured = measured_run.prove(call, md, port, inventory, inventory_env, mongo, internal)
                reads = {
                    "directory": (f"{BOMS}?limit=100", READER),
                    "detail": (f"{BOMS}/MACHINE-A/v1.0?include=article-status", AUTHOR),
                    "explosion": ("/v1/manufacturing/explosions?sku=MACHINE-A&revision=v1.0&quantity=10", READER),
                    "where_used": ("/v1/manufacturing/where-used/SCREW-M8", READER),
                }
                snapshot = {key: expect(call, 200, "GET", path, subject=actor)
                            for key, (path, actor) in reads.items()}
        # Restart both owners: released structures, drafts and live facts survive and answer identically.
        stock_run.recover_inventory(inventory, inventory_env, runs)
        measured_run.recover_inventory(inventory, inventory_env, measured)
        with master_data(uris["master"], directory, None, log="master-data-restart.log") as md_port:
            with manufacturing(uris["manufacturing"], md_port, directory, "restart.log",
                               stop_signal=signal.SIGINT) as port:
                call = Client(port)
                for run, recorded, _ in runs:
                    assert stock_run.measure_expect(call, "GET", run, 200) == recorded
                measured_run.recover_manufacturing(call, measured)
                for key, (path, actor) in reads.items():
                    assert expect(call, 200, "GET", path, subject=actor) == snapshot[key], key
                assert expect(call, 200, "GET", f"{BOMS}/KIT/draft", subject=AUTHOR)["status"] == "draft"
                performance_report(call, mongo, internal["manufacturing"])
    print("Manufacturing BOM structure integration passed")


if __name__ == "__main__":
    main()
