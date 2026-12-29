"""Import a nested BOM in one call, as a CAD or PDM system does with an API access.

Runs the built Manufacturing and Master Data binaries against one disposable Mongo replica
set with real signed tokens. Usage, from the repository root:

    cargo build -p manufacturing -p master-data && python3 tests/integration/bom_import.py
"""

from http.client import HTTPConnection
import json
from pathlib import Path
from tempfile import TemporaryDirectory

import identity_fixture as identity
from article_pim import Client, master_data, register
from bom_structure import AUTHOR, BOMS, READER, RELEASER, manufacturing
from fixture_mongo import fixture_replica_databases

TENANT, COMPANY = identity.TENANT, identity.ORGANIZATION
IMPORTER = "synthetic-cad-import"
UNPRICED = "synthetic-cad-import-unpriced"
IMPORTER_NAME = "Synthetic CAD bridge"
IMPORT = "/v1/manufacturing/boms:import"


def grant_importer():
    """An API access with the role a CAD import needs; its token names the access."""
    path = identity.DIRECTORY / "identity-policy.json"
    policy = json.loads(path.read_text())
    policy["principals"][IMPORTER] = {
        "actor_id": "6f1d0e62-3b6c-4a55-9b0e-4d0a8a1c7e10",
        "grants": [{"tenant_id": TENANT, "organization_id": COMPANY, "permissions": [
            "manufacturing.plan.read", "manufacturing.bom-revision.draft", "master-data.article.read",
            "master-data.article.register", "master-data.article-commercial.write",
            "master-data.partner.read", identity.PURCHASE_PRICE,
        ]}],
    }
    # The same access before an administrator gave its role the right to purchase prices.
    policy["principals"][UNPRICED] = {
        "actor_id": "6f1d0e62-3b6c-4a55-9b0e-4d0a8a1c7e11",
        "grants": [{"tenant_id": TENANT, "organization_id": COMPANY, "permissions": [
            permission for permission in policy["principals"][IMPORTER]["grants"][0]["permissions"]
            if permission != identity.PURCHASE_PRICE]}],
    }
    path.write_text(json.dumps(policy))
    return path


def send(port, body, *, key=None, dry_run=False, subject=IMPORTER):
    headers = {
        "Authorization": "Bearer " + identity.token(subject=subject, name=IMPORTER_NAME),
        "X-Nabs-Tenant": TENANT, "X-Nabs-Organization": COMPANY,
        "Content-Type": "application/json", "Accept": "application/json",
    }
    if key:
        headers["Idempotency-Key"] = key
    connection = HTTPConnection("127.0.0.1", port, timeout=60)
    try:
        connection.request("POST", IMPORT + ("?dry_run=true" if dry_run else ""),
                           json.dumps(body).encode(), headers)
        response = connection.getresponse()
        data = response.read()
        return response.status, json.loads(data) if data else None
    finally:
        connection.close()


def structure(servo_pieces="2"):
    return {
        "sku": "NM-PACKER", "name": "Packaging station",
        "drawing_number": "DRW-1000", "cad_revision": "C.2", "net_weight_kg": "85.5",
        "components": [
            {"sku": "NM-FRAME", "name": "Machine frame", "quantity": "1", "unit": "EA",
             "cad_revision": "B", "drawing_number": "DRW-1100", "components": [
                 {"sku": "NM-BOLT-M8", "name": "Hex bolt M8x30", "quantity": "4", "unit": "EA",
                  "purchase_price": {"amount": "0.18", "currency": "EUR"}, "net_weight_kg": "0.020",
                  "supplier": {"code": "S-SCREWS", "lead_time_days": 3}},
                 {"sku": "NM-BOLT-M8", "name": "Hex bolt M8x30", "quantity": "4.0", "unit": "EA"},
             ]},
            {"sku": "NM-SERVO", "name": "Servo motor 0.4 kW", "quantity": servo_pieces, "unit": "EA",
             "purchase_price": {"amount": "99", "currency": "EUR"}},
        ],
    }


def checks(port, md, call):
    md.ok(201, "POST", "/v1/partners:register",
          {"code": "S-SCREWS", "name": "Synthetic Screws", "roles": ["supplier"]}, subject="synthetic-writer")
    servo = register(md, "NM-SERVO", "Servo 0.4 kW")

    # A dry run reports everything and writes nothing.
    status, dry = send(port, structure(), dry_run=True)
    assert status == 200 and dry["dry_run"] and "import_id" not in dry, (status, dry)
    assert sorted(a["sku"] for a in dry["articles"]["created"]) == ["NM-BOLT-M8", "NM-FRAME", "NM-PACKER"], dry
    assert [c["field"] for c in dry["conflicts"] if c["sku"] == "NM-SERVO"] == ["name"], dry
    assert [r["outcome"] for r in dry["revisions"]] == ["created", "created"], dry
    assert dry["plausibility"]["subject"]["identifier"] == "NM-PACKER/draft", dry
    assert call("GET", f"{BOMS}/NM-PACKER/draft", subject=AUTHOR)[0] == 404
    assert md("GET", "/v1/articles:find-by-sku?sku=NM-BOLT-M8")[0] == 404

    # The import creates the Articles and the drafts, subassemblies first.
    status, report = send(port, structure(), key="cad-run-1")
    assert status == 201, (status, report)
    assert report["actor_name"] == IMPORTER_NAME and report["key"] == "cad-run-1"
    assert [r["identifier"] for r in report["revisions"]] == ["NM-FRAME/draft", "NM-PACKER/draft"], report
    assert report["draft"] == {**report["revisions"][1], "status": "draft"}, report
    bolt = next(a for a in report["articles"]["created"] if a["sku"] == "NM-BOLT-M8")
    assert bolt["filled"] == ["kind", "purchase_price", "preferred_supplier", "net_weight_kg"], report
    # A weight alone does not decide what kind of article it is.
    assert [c["field"] for c in report["conflicts"] if c["sku"] == "NM-PACKER"] == ["net_weight_kg"], report
    assert {"sku": "NM-SERVO", "name": "Servo 0.4 kW", "filled": ["kind", "purchase_price"]} in \
        report["articles"]["updated"], report
    assert report["plausibility"]["basis"] == "deterministic", report
    assert {"sku": "NM-FRAME", "drawing_number": "DRW-1100", "cad_revision": "B"} in report["drawings"]

    # The same request again answers the recorded report; another body with the key is refused.
    assert send(port, structure(), key="cad-run-1") == (200, report)
    status, problem = send(port, structure("3"), key="cad-run-1")
    assert (status, problem["code"]) == (409, "idempotency_conflict"), problem
    # The same structure without a key finds what exists and creates nothing new.
    status, again = send(port, structure())
    assert status == 201 and [r["outcome"] for r in again["revisions"]] == ["unchanged", "unchanged"], again
    assert again["articles"]["created"] == [], again

    # Articles were registered once and only empty facts were filled.
    found = md.ok(200, "GET", "/v1/articles:find-by-sku?sku=NM-BOLT-M8", subject="synthetic-writer")
    assert found["commercial"]["purchase_price"]["amount"] == "0.18", found
    assert found["commercial"]["preferred_supplier"]["lead_time_days"] == 3, found
    assert found["commercial"]["net_weight_kg"] == "0.02", found
    kept = md.ok(200, "GET", "/v1/articles:find-by-sku?sku=NM-SERVO")
    assert kept["id"] == servo["id"] and kept["name"] == "Servo 0.4 kW", kept

    # Without the right to purchase prices the import works and says which prices it left out.
    unpriced = structure()
    unpriced.update(sku="NM-PACKER-2")
    unpriced["components"][1]["purchase_price"]["amount"] = "98"
    status, dry = send(port, unpriced, dry_run=True)
    assert [c["stored"] for c in dry["conflicts"] if c["field"] == "purchase_price"] == ["99 EUR / 1 EA"], dry
    status, partial = send(port, unpriced, subject=UNPRICED, key="cad-run-2")
    assert status == 201, partial
    left_out = [c for c in partial["conflicts"] if c["field"] == "purchase_price"]
    assert {c["sku"] for c in left_out} == {"NM-BOLT-M8", "NM-SERVO"}, partial
    assert all("master-data.purchase-price.read" in c["detail"] and "stored" not in c for c in left_out), partial
    assert partial["plausibility"]["costs_withheld"] is True, partial
    kept = md.ok(200, "GET", "/v1/articles:find-by-sku?sku=NM-SERVO", subject="synthetic-writer")
    assert kept["commercial"]["purchase_price"]["amount"] == "99", kept
    # A report recorded with prices shows none to someone who may not see them.
    unseen = call.ok(200, "GET", f"{BOMS}/NM-PACKER/draft", subject=AUTHOR)["origin"]["report"]
    assert "plausibility" not in unseen and '"stored": "99' not in json.dumps(unseen), unseen

    # The draft shows where it came from and the report.
    detail = call.ok(200, "GET", f"{BOMS}/NM-PACKER/draft", subject=AUTHOR)
    origin = detail["origin"]
    assert (origin["kind"], origin["actor_name"], origin["cad_revision"], origin["drawing_number"]) == (
        "import", IMPORTER_NAME, "C.2", "DRW-1000"), origin
    assert origin["report"]["import_id"] == report["import_id"], origin
    assert [(line["sku"], line["pieces"], line.get("revision")) for line in detail["lines"]] == [
        ("NM-FRAME", 1, "draft"), ("NM-SERVO", 2, None)], detail
    frame = call.ok(200, "GET", f"{BOMS}/NM-FRAME/draft", subject=AUTHOR)
    assert [(line["sku"], line["pieces"]) for line in frame["lines"]] == [("NM-BOLT-M8", 8)], frame
    exploded = call.ok(200, "GET", "/v1/manufacturing/explosions?sku=NM-PACKER&revision=draft&quantity=1",
                       subject=AUTHOR)
    assert [(m["sku"], m["quantity"]) for m in exploded["materials"]] == [
        ("NM-BOLT-M8", "8"), ("NM-SERVO", "2")], exploded

    # People release it: subassemblies first.
    status, _, blocked = call("POST", f"{BOMS}/NM-PACKER/draft/release", {"expected_version": 1}, subject=RELEASER)
    assert status == 422 and "missing_assembly" in [i["code"] for i in blocked["issues"]], blocked
    call.ok(200, "POST", f"{BOMS}/NM-FRAME/draft/release", {"expected_version": 1}, subject=RELEASER)
    # The release gives the frame its version, also in the draft that uses it.
    released = call.ok(200, "POST", f"{BOMS}/NM-PACKER/draft/release", {"expected_version": 2}, subject=RELEASER)
    assert (released["status"], released["revision"]) == ("released", "v1.0"), released
    assert [(line["sku"], line.get("revision")) for line in released["lines"]] == [
        ("NM-FRAME", "v1.0"), ("NM-SERVO", None)], released

    # The next design state is the next draft; as long as nobody edited it, a newer import replaces
    # it, and afterwards people decide.
    status, changed = send(port, structure("3"))
    assert status == 201 and [(r["identifier"], r["outcome"]) for r in changed["revisions"]] == [
        ("NM-FRAME/v1.0", "unchanged"), ("NM-PACKER/draft", "created")], changed
    status, changed = send(port, structure("4"))
    assert status == 201 and changed["revisions"][1]["outcome"] == "created", changed
    draft = call.ok(200, "GET", f"{BOMS}/NM-PACKER/draft", subject=AUTHOR)
    assert [(line["sku"], line["pieces"]) for line in draft["lines"]] == [("NM-FRAME", 1), ("NM-SERVO", 4)], draft
    call.ok(200, "PUT", f"{BOMS}/NM-PACKER/draft/lines/NM-SERVO",
            {"expected_version": draft["version"], "pieces": 5}, subject=AUTHOR)
    status, problem = send(port, structure("6"))
    assert (status, problem["code"]) == (409, "draft_exists"), problem

    # Bad structures are refused as a whole; without the draft grant nothing happens.
    bad = structure()
    bad["components"][1]["unit"] = "KG"
    status, problem = send(port, bad)
    assert status == 422 and problem["code"] == "invalid_import", problem
    assert [i["code"] for i in problem["issues"]] == ["unsupported_unit"], problem
    assert send(port, structure(), subject=READER)[0] == 403


def main():
    with TemporaryDirectory() as directory, fixture_replica_databases(
        {"master": "master_data", "manufacturing": "manufacturing"}
    ) as (uris, _mongo, _internal):
        identity.DIRECTORY = Path(directory) / "identity"
        identity.KEY = identity.DIRECTORY / "issuer-test.key"
        identity.initialize()
        policy = grant_importer()
        (Path(directory) / "manufacturing-policy.json").write_text(policy.read_text())
        with master_data(uris["master"], directory, None) as md_port:
            md = Client(md_port)
            with manufacturing(uris["manufacturing"], md_port, directory) as port:
                checks(port, md, Client(port))
    print("Manufacturing BOM import integration passed")


if __name__ == "__main__":
    main()
