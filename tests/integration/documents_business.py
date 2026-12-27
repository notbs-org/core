"""Exercise Documents against real Sales, Procurement and Master Data reads.

Preload synthetic Sales snapshots so this proof can run
without Compose DNS or a broker. The partner, purchase issuance, document links
and versions go through the running owners' public operations.
"""

from contextlib import contextmanager
import json
import os
from pathlib import Path
from struct import pack
import subprocess
from tempfile import TemporaryDirectory
from uuid import uuid4

import article_pim
from article_pim import Client, eventually
import documents as doc
from fixture_mongo import fixture_replica_databases
from fixture_s3 import fixture_s3, free_port
import identity_fixture as identity


ROOT = Path(os.getenv("CARGO_TARGET_DIR", "target")).resolve() / "debug"
SCOPE = (identity.TENANT, identity.ORGANIZATION)
DATE = "2026-12-14T10:00:00Z"
AUTHOR = doc.WHO["author"]
READER = doc.WHO["reader"]
BLIND_TO_PURCHASE = "synthetic-doc-without-purchase-read"
# Reads the purchase order and books goods receipts, but orders nothing.
RECEIVER = "synthetic-doc-goods-receiver"
OWNER_ROUTES = {
    "sales-quotation": ("sales", "/v1/sales/quotations/{id}", ""),
    "sales-order": ("sales", "/v1/sales/orders/{id}", ""),
    "order-purchase-order": ("procurement", "/v1/procurement/order-purchase-orders/{id}", ""),
    "partner": ("master-data", "/v1/partners/{id}", ""),
    "company-profile": ("master-data", "/v1/company-profile/{id}", ""),
}
OWNER_READS = (
    "sales.quotation.read", "sales.order.read",
    "master-data.partner.read", "master-data.company-profile.read",
)


def fixture_policy():
    path = identity.DIRECTORY / "identity-policy.json"
    policy = json.loads(path.read_text())
    principals = policy["principals"]
    for grant in principals[AUTHOR]["grants"]:
        grant["permissions"] += [
            *OWNER_READS, identity.PURCHASE_READ, identity.PURCHASE_DRAFT_WRITE, identity.PURCHASE_ISSUE,
            "sales.quotation.draft.write", "sales.order.draft.create",
            "master-data.partner.details.write",
            "master-data.company-profile.write",
        ]
    reader = principals[READER]["grants"][0]
    reader["permissions"] += [*OWNER_READS, identity.PURCHASE_READ, "documents.upload"]
    principals[BLIND_TO_PURCHASE] = {
        "actor_id": str(uuid4()),
        "grants": [{
            **reader,
            "permissions": [grant for grant in reader["permissions"] if grant != identity.PURCHASE_READ],
        }],
    }
    # Who receives goods files the delivery note at the purchase order.
    principals[RECEIVER] = {"actor_id": str(uuid4()), "grants": [{
        **reader, "permissions": [*reader["permissions"], "inventory.purchase-receipt.write"]}]}
    path.write_text(json.dumps(policy))


@contextmanager
def owner(name, directory, variables, *args):
    port = free_port()
    env = {
        "PATH": os.environ["PATH"], **variables, "NABS_BIND": f"127.0.0.1:{port}",
        "NABS_IDENTITY_POLICY": str(identity.DIRECTORY / "identity-policy.json"),
        "NABS_ISSUER_JWKS": str(identity.DIRECTORY / "issuer-jwks.json"),
    }
    log = Path(directory) / f"{name}.log"
    client = Client(port)
    with log.open("wb") as stream, subprocess.Popen(
        [ROOT / name, *args], env=env, stdout=stream, stderr=stream,
    ) as proc:
        def ready():
            assert proc.poll() is None, f"{name} exited during startup: {log.read_text()}"
            try:
                return client("GET", "/health/ready", scope=None, bearer=False)[0] == 204
            except ConnectionError:
                return False
        try:
            eventually(ready, f"{name} readiness")
            yield port
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)


def seed(mongo, uri, collection, record, dates=()):
    database = "sales" if collection in ("orders", "quotations") else "procurement"
    conversions = " ".join(f"row.{field} = new Date(row.{field});" for field in dates)
    mongo(f"const db = new Mongo({json.dumps(uri)}).getDB({json.dumps(database)}); "
          f"const row = {json.dumps(record)}; {conversions} "
          f"if (!db.getCollection({json.dumps(collection)}).insertOne(row).acknowledged) throw Error('seed failed');")


EACH = dict(value="1", unit="EA")
EUR25 = dict(amount="25.00", currency="EUR")


def seed_sales(mongo, uri, partner):
    scope = dict(tenant_id=SCOPE[0], organization_id=SCOPE[1])
    address = dict(street="Fixture Road 1", postal_code="12345", city="Example", country="DE")
    offer = dict(
        customer=dict(**partner, revision=1, profile=dict(
            contact="Fixture buyer", address=address, delivery_address=address,
            payment_days=30, currency="EUR", language="en",
        )),
        lines=[dict(id=str(uuid4()), sku="MOTOR", product_revision="A", name="Motor",
                    quantity=EACH, unit_price=dict(amount="25", currency="EUR", per=EACH), net=EUR25)],
        currency="EUR", subtotal=EUR25, total=EUR25,
    )
    line = dict(sku="MOTOR", product_revision="A", quantity=EACH)
    order, quote = str(uuid4()), str(uuid4())
    base = dict(**scope, schema_version=2, created_by=identity.ACTOR)
    seed(mongo, uri, "orders", dict(
        **base, input=dict(id=order, customer_id=partner["id"], **line),
        draft=dict(id=order, status="draft", revision=1, created_at=DATE, **offer),
    ))
    seed(mongo, uri, "quotations", dict(
        **base, id=quote, revision=1, created_at=DATE, updated_at=DATE,
        original_input=dict(customer_id=partner["id"], lines=[line]), original_offer=offer, offer=offer,
    ))
    return order, quote


def issue_purchase(call, supplier):
    """A stated purchase order of one text line, issued through Procurement's public operations."""
    path = "/v1/procurement/order-purchase-orders"
    draft = call.ok(201, "POST", path, {
        "command_id": str(uuid4()), "supplier_id": supplier["id"], "lines": [{
            "text": "End plate", "quantity": {"value": "2", "unit": "EA"},
            "unit_price": {"amount": "5", "currency": "EUR", "per": {"value": "1", "unit": "EA"}},
        }],
    }, subject=AUTHOR)
    return call.ok(200, "POST", f"{path}/{draft['purchase_order_id']}/issue",
                   {"command_id": str(uuid4()), "expected_revision": draft["revision"]}, subject=AUTHOR)


def msg_fixture():
    """Minimal synthetic MS-CFB v3 message, with two mini-streams in one sector."""
    free, end, fat_id = 0xFFFFFFFF, 0xFFFFFFFE, 0xFFFFFFFD
    signature = bytes.fromhex("D0CF11E0A1B11AE1")
    header = signature + bytes(16) + pack("<5H", 0x3E, 3, 0xFFFE, 9, 6) + bytes(6)
    header += pack("<10I", 0, 1, 1, 0, 4096, 2, 1, end, 0, 0) + pack("<108I", *[free] * 108)
    fat = pack("<128I", fat_id, end, end, end, *[free] * 124)
    mini_fat = pack("<128I", end, end, *[free] * 126)

    def entry(name, object_type, color, left, child, sector, size):
        encoded = (name + "\0").encode("utf-16le")
        return (encoded.ljust(64, b"\0") + pack("<HBB3I", len(encoded), object_type, color, left, free, child)
                + bytes(36) + pack("<IQ", sector, size))

    message_class = ("IPM.Note\0").encode("utf-16le")
    properties = bytes(32) + pack("<4I", 0x001A001F, 2, len(message_class), 0)
    directory = (
        entry("Root Entry", 5, 1, free, 1, 3, 128)
        + entry("__properties_version1.0", 2, 1, 2, free, 0, len(properties))
        + entry("__substg1.0_001A001F", 2, 0, free, free, 1, len(message_class))
    )
    # CFB sorts siblings by UTF-16 name length before name. The shorter
    # class stream is a red left child of the black properties stream.
    empty_entry = bytes(67) + b"\x01" + pack("<3I", free, free, free) + bytes(48)
    stream = properties.ljust(64, b"\0") + message_class.ljust(64, b"\0")
    return header + fat + directory + empty_entry + mini_fat + stream.ljust(512, b"\0")


def exercise(call, s3, ids):
    refs = [{"kind": kind, "id": entity_id} for kind, entity_id in ids.items()]
    eml = (b"From: buyer@example.invalid\r\nDate: Mon, 14 Dec 2026 10:00:00 +0000\r\n"
           b"Content-Type: text/html\r\nSubject: Quote confirmation\r\n\r\n"
           b"<img src=\"https://example.invalid/untrusted\">")
    document = {"title": "Original correspondence", "references": refs}
    declaration = dict(command_id=uuid4().hex, file_name="quote.eml", media_type="message/rfc822",
                       size_bytes=len(eml), sha256=doc.digest(eml), document=document)
    call.fails(404, "POST", "/v1/documents/uploads", declaration, who="reader")
    foreign = (identity.TENANT, identity.OTHER_ORGANIZATION)
    call.fails(404, "POST", "/v1/documents/uploads", declaration, scope=foreign)
    missing = {**refs[0], "id": str(uuid4())}
    call.fails(404, "POST", "/v1/documents/uploads",
               {**declaration, "document": {**document, "references": [*refs[1:], missing]}})
    before = set(s3.keys())
    for media, name, invalid in (
        ("message/rfc822", "empty.eml", b"From: buyer@example.invalid\r\n\r\n"),
        ("application/vnd.ms-outlook", "fake.msg", bytes.fromhex("D0CF11E0A1B11AE1")),
    ):
        staged, _ = call.upload(invalid, document=document, media=media, name=name, put=False, finalize=False)
        call.fails(422, "PUT", staged["content_path"], invalid, content_type=media)
        call.fails(409, "POST", f"/v1/documents/uploads/{staged['upload_id']}/finalize")
    assert set(s3.keys()) == before

    staged, released = call.upload(eml, document=document, media="message/rfc822", name="quote.eml")
    doc_id = released["document"]["document_id"]
    replay = call.ok(200, "POST", f"/v1/documents/uploads/{staged['upload_id']}/finalize")
    assert replay == released
    msg = msg_fixture()
    call.upload(msg, document_id=doc_id, expected_version=1,
                media="application/vnd.ms-outlook", name="quote.msg")
    assert len(set(s3.keys()) - before) == 2
    for version, (data, media) in enumerate(((eml, "message/rfc822"), (msg, "application/vnd.ms-outlook")), 1):
        _, status, headers, body = call.download(doc_id, version, who="reader")
        assert (status, body, headers["content-type"]) == (200, data, media)
        assert headers["x-document-sha256"] == doc.digest(data)
        assert headers["content-disposition"].startswith("attachment; ")
        assert headers["x-content-type-options"] == "nosniff" and headers["cache-control"] == "no-store"
    for ref in refs:
        query = f"/v1/documents?entity_kind={ref['kind']}&entity_id={ref['id']}"
        assert [row["document_id"] for row in call.ok(200, "GET", query, who="reader")["items"]] == [doc_id]
    path = f"/v1/documents/{doc_id}"
    call.fails(404, "GET", path, who=BLIND_TO_PURCHASE)
    call.fails(404, "POST", path + "/versions/1/download-grants", who=BLIND_TO_PURCHASE)
    quote = ids["sales-quotation"]
    query = f"/v1/documents?entity_kind=sales-quotation&entity_id={quote}"
    assert call.ok(200, "GET", query, who=BLIND_TO_PURCHASE)["items"] == []


COMPANY = {
    "legal_name": "Fixture Maschinenbau GmbH",
    "address": {"street": "Fixture Road 2", "postal_code": "12345", "city": "Example", "country": "DE"},
    "contact_lines": ["info@example.com"],
    "bank": {"bank_name": "Fixture Bank", "iban": "DE89 3704 0044 0532 0130 00"},
}


def exercise_company_logo(call, md, profile):
    """A logo is read once from Documents as the person who sets it, and printed from Master Data."""
    logo = article_pim.png(40, 20)
    refs = [{"kind": "company-profile", "id": profile["id"]}]
    _, release = call.upload(logo, document={"title": "Logo", "references": refs},
                             media="image/png", name="logo.png")
    document = release["document"]["document_id"]
    _, text = call.upload(b"Not a logo", document={"title": "Notes", "references": refs},
                          media="text/plain", name="notes.txt")
    body = {**COMPANY, "expected_revision": profile["revision"],
            "logo": {"document_id": text["document"]["document_id"], "version": 1}}
    md.ok(422, "PUT", "/v1/company-profile", body, subject=AUTHOR)
    md.ok(422, "PUT", "/v1/company-profile",
          {**body, "logo": {"document_id": str(uuid4()), "version": 1}}, subject=AUTHOR)
    body["logo"] = {"document_id": document, "version": 1}
    md.ok(403, "PUT", "/v1/company-profile", body, subject=READER)
    saved = md.ok(200, "PUT", "/v1/company-profile", body, subject=AUTHOR)
    assert saved["revision"] == profile["revision"] + 1
    assert saved["logo"]["document_id"] == document and (saved["logo"]["width"], saved["logo"]["height"]) == (40, 20)
    assert md.ok(200, "GET", "/v1/company-profile", subject=READER) == saved
    status, headers, png = md("GET", f"/v1/company-profile/logo?revision={saved['revision']}", subject=READER)
    assert (status, headers["content-type"], headers["cache-control"]) == (200, "image/png", "no-store")
    assert png.startswith(b"\x89PNG")
    md.ok(409, "GET", f"/v1/company-profile/logo?revision={profile['revision']}", subject=READER)
    md.ok(409, "PUT", "/v1/company-profile", body, subject=AUTHOR)
    # The same reference keeps the stored logo without reading Documents again.
    again = md.ok(200, "PUT", "/v1/company-profile", {**body, "expected_revision": saved["revision"]},
                  subject=AUTHOR)
    assert again["logo"] == saved["logo"]

    # An SVG is drawn as a PNG as large as the print box; one with live text would lose it.
    def svg(name, inner):
        data = f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 40 20">{inner}</svg>'.encode()
        _, stored = call.upload(data, document={"title": name, "references": refs},
                                media="image/svg+xml", name=f"{name}.svg")
        return {"document_id": stored["document"]["document_id"], "version": 1}

    shape = '<rect width="40" height="20" fill="#0b5cad"/>'
    body["expected_revision"] = again["revision"]
    refused = md.ok(422, "PUT", "/v1/company-profile",
                    {**body, "logo": svg("text", shape + "<text>Muster</text>")}, subject=AUTHOR)
    assert "convert text to outlines" in refused["detail"], refused
    drawn = md.ok(200, "PUT", "/v1/company-profile", {**body, "logo": svg("drawing", shape)}, subject=AUTHOR)
    assert (drawn["logo"]["media_type"], drawn["logo"]["width"], drawn["logo"]["height"]) == ("image/png", 960, 480)


def main():
    databases = {name: name for name in ("master_data", "documents", "sales", "procurement")}
    with TemporaryDirectory() as directory, fixture_s3("documents") as s3, \
            fixture_replica_databases(databases) as (uris, mongo, internal):
        identity.DIRECTORY = Path(directory) / "identity"
        identity.KEY = identity.DIRECTORY / "issuer-test.key"
        identity.initialize()
        fixture_policy()
        article_pim.BINARY = ROOT / "master-data"
        doc.BINARY = ROOT / "documents"
        documents_port = free_port()
        with article_pim.master_data(uris["master_data"], directory, environment={
                    "MASTER_DATA_DOCUMENTS_AUTHORITY": f"127.0.0.1:{documents_port}"}) as md_port, \
                owner("sales", directory, {"SALES_MONGODB_URI": uris["sales"]}) as sales, \
                owner("procurement", directory, {
                    "PROCUREMENT_MONGO_URI": uris["procurement"],
                    "NABS_PROCUREMENT_DOCUMENTS_AUTHORITY": f"127.0.0.1:{documents_port}",
                    "NABS_PROCUREMENT_MASTER_DATA_AUTHORITY": f"127.0.0.1:{md_port}",
                }, "serve") as buying:
            partner = Client(md_port).ok(201, "POST", "/v1/partners:register",
                {"code": "DOC-PARTNER", "name": "Fixture Partner", "roles": ["customer", "supplier"]},
                subject="synthetic-writer")
            partner_key = {key: partner[key] for key in ("id", "code", "name")}
            md = Client(md_port)
            md.ok(404, "GET", "/v1/company-profile", subject=READER)
            md.ok(409, "PUT", "/v1/company-profile", {**COMPANY, "expected_revision": 1}, subject=AUTHOR)
            md.ok(422, "PUT", "/v1/company-profile",
                  {**COMPANY, "expected_revision": 0, "vat_id": "123"}, subject=AUTHOR)
            profile = md.ok(200, "PUT", "/v1/company-profile", {**COMPANY, "expected_revision": 0},
                            subject=AUTHOR)
            assert profile["revision"] == 1 and profile["logo"] is None
            assert profile["bank"]["iban"] == "DE89370400440532013000"
            order, quote = seed_sales(mongo, internal["sales"], partner_key)
            purchase = issue_purchase(Client(buying), partner_key)["purchase_order_id"]
            ids = dict(zip(OWNER_ROUTES, (quote, order, purchase, partner["id"], profile["id"]), strict=True))
            ports = {"master-data": md_port, "sales": sales, "procurement": buying}
            config = {}
            for kind, (service, path, read_suffix) in OWNER_ROUTES.items():
                port = ports[service]
                config[kind] = {"host": "127.0.0.1", "port": port, "path": path + read_suffix,
                                "attach_path": path + "/document-attach-check"}
                client = Client(port)
                read = config[kind]["path"].replace("{id}", ids[kind])
                check = config[kind]["attach_path"].replace("{id}", ids[kind])
                record = client.ok(200, "GET", read, subject=READER)
                if kind == "order-purchase-order":
                    # Text lines are never stocked, so the order is received at issue.
                    assert record["purchase_order_id"] == purchase and record["state"] == "received", record
                    # The reader may read the order, not its prices.
                    assert record["prices_withheld"] is True and "total" not in record, record
                status, headers, body = client("GET", check, subject=AUTHOR)
                assert (status, headers["cache-control"], body) == (204, "no-store", b"")
                client.ok(403, "GET", check, subject=READER)
                receiver = client("GET", check, subject=RECEIVER)[0]
                assert receiver == (204 if kind == "order-purchase-order" else 403), (kind, receiver)
                for foreign in ((SCOPE[0], identity.OTHER_ORGANIZATION), (identity.OTHER_TENANT, SCOPE[1])):
                    client.ok(404, "GET", read, subject=AUTHOR, scope=foreign)
                    client.ok(404, "GET", check, subject=AUTHOR, scope=foreign)
            with doc.documents(uris["documents"], directory, s3, config,
                               log="documents-business.log", port=documents_port) as port:
                exercise(doc.Docs(port), s3, ids)
                exercise_company_logo(doc.Docs(port), md, profile)
    print("Documents linked to Sales, Procurement, partner and company profile records passed")


if __name__ == "__main__":
    main()
