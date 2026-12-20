"""Exercise Documents against real Sales, Procurement and Master Data reads.

Preload synthetic Sales and supplier quotation snapshots so this proof can run
without Compose DNS or a broker. The partner, purchase issuance, document links
and versions go through the running owners' public operations.
"""

from base64 import encodebytes
from contextlib import contextmanager
import json
import os
from pathlib import Path
from struct import pack
import subprocess
from tempfile import TemporaryDirectory
from uuid import uuid4
from zlib import compress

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
BLIND_TO_DOCUMENT = "synthetic-buyer-without-version-read"
BLIND_TO_SALES = "synthetic-buyer-without-sales-order-read"
CONFIRM_WRITE = "procurement.purchase-order.confirmation.write"
OWNER_ROUTES = {
    "sales-quotation": ("sales", "/v1/sales/quotations/{id}", ""),
    "sales-order": ("sales", "/v1/sales/orders/{id}", ""),
    "supplier-quotation": (
        "procurement", "/v1/procurement/supplier-quote-drafts/{id}", "/policy-versioned",
    ),
    "configured-supplier-quotation": (
        "procurement", "/v1/procurement/supplier-quote-drafts/{id}/configured-units", "",
    ),
    "purchase-order": ("procurement", "/v1/procurement/purchase-orders/{id}", ""),
    "partner": ("master-data", "/v1/partners/{id}", ""),
    "company-profile": ("master-data", "/v1/company-profile/{id}", ""),
}
OWNER_READS = (
    "sales.quotation.read", "sales.order.read", "procurement.supplier-quote-draft.read",
    "master-data.partner.read", "master-data.company-profile.read",
)


def fixture_policy():
    path = identity.DIRECTORY / "identity-policy.json"
    policy = json.loads(path.read_text())
    principals = policy["principals"]
    for grant in principals[AUTHOR]["grants"]:
        grant["permissions"] += [
            *OWNER_READS, identity.PURCHASE_READ, identity.PURCHASE_ISSUE, CONFIRM_WRITE,
            "sales.quotation.draft.write", "sales.order.draft.create",
            "procurement.supplier-quote-draft.write", "master-data.partner.details.write",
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
    principals[BLIND_TO_DOCUMENT] = {
        "actor_id": str(uuid4()),
        "grants": [{**reader, "permissions": [identity.PURCHASE_READ, CONFIRM_WRITE]}],
    }
    principals[BLIND_TO_SALES] = {
        "actor_id": str(uuid4()),
        "grants": [{
            **reader,
            "permissions": [grant for grant in reader["permissions"] if grant != "sales.order.read"],
        }],
    }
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


def seed_sales(mongo, uri, partner):
    scope = dict(tenant_id=SCOPE[0], organization_id=SCOPE[1])
    address = dict(street="Fixture Road 1", postal_code="12345", city="Example", country="DE")
    offer = dict(
        customer=dict(**partner, revision=1, profile=dict(
            contact="Fixture buyer", address=address, delivery_address=address,
            payment_days=30, currency="EUR", language="en",
        )),
        line=dict(id=str(uuid4()), sku="MOTOR", product_revision="A", name="Motor",
                  unit="EA", pieces="1", unit_price="25.00"),
        currency="EUR", total="25.00",
    )
    fields = dict(customer_id=partner["id"], sku="MOTOR", product_revision="A", pieces="1")
    order, quote = str(uuid4()), str(uuid4())
    base = dict(**scope, schema_version=1, created_by=identity.ACTOR)
    seed(mongo, uri, "orders", dict(
        **base, input=dict(id=order, **fields),
        draft=dict(id=order, status="draft", revision=1, created_at=DATE, **offer),
    ))
    seed(mongo, uri, "quotations", dict(
        **base, id=quote, revision=1, created_at=DATE, updated_at=DATE,
        original_input=fields, original_offer=offer, offer=offer,
    ))
    return order, quote


def seed_supplier_quotes(mongo, uri):
    examples = Path("contracts/examples/procurement")
    legacy = json.loads((examples / "supplier-quote-draft-v1.json").read_text())["saved_draft"]
    configured = json.loads((examples / "supplier-quote-configured-units.json").read_text())
    # The examples intentionally share an ID. The owner endpoints must resolve
    # each namespace independently, even in the same scope.
    for collection, draft in (
        ("supplier_quote_drafts", legacy), ("configured_supplier_quote_drafts", configured),
    ):
        seed(mongo, uri, collection, dict(
            tenant_id=SCOPE[0], organization_id=SCOPE[1], actor_id=identity.ACTOR,
            recorded_at=DATE, schema_version=1, draft=draft,
        ), ("recorded_at",))
    return legacy["draft_id"]


def issue_purchase(call, mongo, uri, order, supplier):
    plan, proposal, line = (str(uuid4()) for _ in range(3))
    scope = dict(tenantId=SCOPE[0], organizationId=SCOPE[1])
    row = dict(sku="END-PLATE", revision=None, unit="EA", pieces="2")
    seed(mongo, uri, "material_plan_drafts", dict(
        _id=dict(**scope, planId=plan), proposalId=proposal, status="draft",
        plan=dict(planId=plan, orderId=order, lineId=line, bom=dict(sku="MOTOR", revision="A"), buyRows=[row]),
        sourceEventId=str(uuid4()), origin=dict(
            actorId=identity.ACTOR, actorKind="user", correlationId=str(uuid4()),
            causationId=str(uuid4()), timestamp=DATE, serviceVersion="0.1.0",
        ), createdAt=DATE, schemaVersion=1,
    ), ("createdAt",))
    seed(mongo, uri, "purchase_terms_revisions", dict(
        **scope, commandId=str(uuid4()), expectedRevision=0, actorId=identity.ACTOR,
        savedAt=DATE, schemaVersion=1, terms=dict(
            plan_id=plan, proposal_id=proposal, revision=1, status="draft", currency="EUR", total="10.00",
            lines=[dict(**row, supplier=supplier, unit_price="5.00", line_total="10.00")],
        ),
    ), ("savedAt",))
    root = f"/v1/procurement/proposals/by-plan/{plan}"
    pending = call.ok(200, "GET", root + "/approval", subject="synthetic-writer")
    intent = {key: pending[key] for key in ("terms_revision", "policy_id", "policy_revision")}
    call.ok(201, "POST", root + "/approval",
            {**intent, "command_id": str(uuid4()), "stage_key": "department"},
            subject="synthetic-department-approver")
    batch = call.ok(201, "POST", root + "/purchase-orders",
                    {**intent, "command_id": str(uuid4())}, subject=AUTHOR)
    return batch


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


def exercise_mail_confirmation(call, procurement, batch, ids):
    order = batch["purchase_orders"][0]
    line = order["lines"][0]
    po = order["purchase_order_id"]
    base = f"/v1/procurement/proposals/by-plan/{batch['plan_id']}/purchase-orders"
    confirmation = f"{base}/{po}/lines/{line['purchase_line_id']}/supplier-confirmation"
    header = b"From: supplier@example.invalid\r\nDate: Mon, 14 Dec 2026 10:00:00 +0000\r\n"
    text = (f"Supplier: {order['supplier']['code']}\r\nPurchase order: {po}\r\n"
            f"Line: {line['purchase_line_id']}\r\nQuantity: {line['pieces']} EA\r\n"
            "Delivery date: 2027-03-17")
    plain = b"Content-Type: text/plain; charset=utf-8\r\n"
    alternative = b"MIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=alt\r\n\r\n"
    first_part = b"--alt\r\n" + plain + b"Content-Transfer-Encoding: base64\r\n\r\n"
    first_part += encodebytes(text.encode()).replace(b"\n", b"\r\n")
    eml = (header + alternative + first_part
           + b"--alt\r\nContent-Type: text/html\r\n\r\n"
             b"<img src='https://example.invalid/ignore'>Delivery date: 2027-04-01\r\n--alt--\r\n")
    references = [{"kind": kind, "id": ids[kind]} for kind in ("purchase-order", "sales-order")]
    _, release = call.upload(eml, document={"title": "Supplier confirmation", "references": references},
                             media="message/rfc822", name="confirmation.eml")
    document = release["document"]["document_id"]

    def evidence_path(version, purchase=po):
        return f"/v1/documents/{document}/versions/{version}/purchase-orders/{purchase}/mail-evidence"

    def state():
        return procurement.ok(200, "GET", confirmation, subject=READER)

    def read_evidence(version):
        status, headers, body = call("GET", evidence_path(version), who="reader")
        assert status == 200 and headers["cache-control"] == "no-store"
        return body

    # Even a complete extraction and typed preview leave all owner state intact.
    initial = state()
    assert initial["revision"] == 0 and initial["confirmed_delivery_date"] is None
    expected = dict(document_id=document, version=1, purchase_order_id=po,
                    sha256=doc.digest(eml), media_type="message/rfc822",
                    status="text_available", mime_part=2, text=text)
    assert read_evidence(1) == read_evidence(1) == expected
    for who, error in ((BLIND_TO_PURCHASE, 404), (BLIND_TO_DOCUMENT, 403)):
        call.fails(error, "GET", evidence_path(1), who=who)
    call.fails(401, "GET", evidence_path(1), who="reader", bearer=False)
    call.fails(404, "GET", evidence_path(1, str(uuid4())), who="reader")
    call.fails(404, "GET", evidence_path(99), who="reader")
    for foreign in ((SCOPE[0], identity.OTHER_ORGANIZATION), (identity.OTHER_TENANT, SCOPE[1])):
        call.fails(404, "GET", evidence_path(1), scope=foreign)

    preview = base + "/confirmation-preview"
    outcome = procurement.ok(200, "POST", preview, {"text": expected["text"]}, subject=READER)
    match = outcome["review"]["resolution"]
    fields = outcome["review"]["extracted"]
    checked = outcome["current_confirmation"]
    assert match["status"] == "matched" and match["quantity_differs"] is False
    assert match["line"]["purchase_order_id"] == po
    assert fields["proposed_delivery_date"] == {
        "status": "extracted", "value": "2027-03-17", "source_lines": [5],
    }
    assert checked == {"revision": 0, "requested_delivery": None, "confirmed_delivery_date": None}

    for version, (source, media, name, reason) in enumerate((
        (header + alternative + first_part + b"--alt\r\n" + plain + b"\r\nOther date\r\n--alt--\r\n",
         "message/rfc822", "ambiguous.eml", "ambiguous_plain_text"),
        (header + alternative + first_part, "message/rfc822", "truncated.eml", "malformed_mail"),
        (header + plain + b"Content-Transfer-Encoding: base64\r\n\r\n???",
         "message/rfc822", "invalid-base64.eml", "malformed_mail"),
        (header + plain + b"\r\n\x00", "message/rfc822", "binary.eml", "binary_text"),
        (header + b"Content-Type: text/html\r\n\r\n<b>Untrusted</b>",
         "message/rfc822", "html.eml", "no_plain_text"),
        (header + b"\r\n" + b"x" * 4097, "message/rfc822", "large-text.eml", "text_too_large"),
        (header + b"\r\n" + b"x" * (256 * 1024), "message/rfc822", "large-mail.eml", "mail_too_large"),
        (msg_fixture(), "application/vnd.ms-outlook", "mail.msg", "unsupported_msg"),
        (doc.pdf("Supplier file"), "application/pdf", "file.pdf", "unsupported_media_type"),
    ), 2):
        call.upload(source, document_id=document, expected_version=version - 1, media=media, name=name)
        assert read_evidence(version) == {
            "document_id": document, "version": version, "purchase_order_id": po,
            "sha256": doc.digest(source), "media_type": media, "status": reason,
        }

    assert read_evidence(1) == expected
    _, status, _, original_bytes = call.download(document, 1, who="reader")
    assert (status, original_bytes) == (200, eml)
    command = dict(
        command_id=str(uuid4()), expected_revision=checked["revision"],
        supplier_id=match["line"]["supplier"]["id"], supplier_code=fields["supplier_code"]["value"],
        confirmed_pieces=fields["proposed_pieces"]["value"], confirmed_delivery_date="2027-03-17",
        source_excerpt=expected["text"],
        mail_source={key: expected[key] for key in ("document_id", "version", "sha256", "mime_part")},
    )
    procurement.ok(403, "POST", confirmation, command, subject=READER)
    procurement.ok(403, "POST", confirmation, command, subject=BLIND_TO_DOCUMENT)
    for foreign in ((SCOPE[0], identity.OTHER_ORGANIZATION), (identity.OTHER_TENANT, SCOPE[1])):
        procurement.ok(404, "POST", confirmation, command, subject=AUTHOR, scope=foreign)
    for altered in ({"sha256": "0" * 64}, {"mime_part": 1}, {"version": 2}):
        procurement.ok(409, "POST", confirmation,
                       {**command, "mail_source": {**command["mail_source"], **altered}}, subject=AUTHOR)
    procurement.ok(409, "POST", confirmation, {**command, "source_excerpt": text + "\r\n"}, subject=AUTHOR)
    assert state() == initial

    applied = procurement.ok(201, "POST", confirmation, command, subject=AUTHOR)
    assert applied["confirmed_delivery_date"] == "2027-03-17" and applied["revision"] == 1
    assert applied["mail_source"] == command["mail_source"]
    assert procurement.ok(200, "POST", confirmation, command, subject=AUTHOR) == applied
    procurement.ok(409, "POST", confirmation, {**command, "command_id": str(uuid4())}, subject=AUTHOR)
    assert state() == {**initial, "revision": 1, "confirmed_delivery_date": "2027-03-17"}

    # The existing typed manual workflow still works, with no EML provenance claimed.
    manual = {key: value for key, value in command.items() if key != "mail_source"}
    procurement.ok(409, "POST", confirmation, manual, subject=AUTHOR)
    manual.update(command_id=str(uuid4()), expected_revision=1, confirmed_delivery_date="2027-03-18",
                  source_excerpt=text.replace("2027-03-17", "2027-03-18"))
    corrected = procurement.ok(201, "POST", confirmation, manual, subject=AUTHOR)
    assert corrected["previous_confirmed_delivery_date"] == "2027-03-17"
    assert corrected["revision"] == 2 and "mail_source" not in corrected
    assert procurement.ok(200, "POST", confirmation, command, subject=AUTHOR) == applied
    latest = procurement.ok(200, "GET", confirmation, subject=READER)
    assert latest == {"revision": 2, "requested_delivery": None, "confirmed_delivery_date": "2027-03-18"}

    # A removed link invalidates even reuse of previously visible evidence.
    record = call.ok(200, "GET", f"/v1/documents/{document}")
    call.ok(200, "DELETE", f"/v1/documents/{document}/links/purchase-order/{po}"
            f"?expected_revision={record['revision']}")
    call.fails(404, "GET", evidence_path(1), who="reader")
    procurement.ok(404, "POST", confirmation, command, subject=AUTHOR)


def evidence_pdf(*streams):
    """Build a synthetic PDF with an exact xref and real page tree."""
    page_ids = " ".join(f"{page} 0 R" for page in range(5, 5 + len(streams) * 2, 2))
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        f"<< /Type /Pages /Count {len(streams)} /Kids [{page_ids}] >>".encode(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        (b"<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray "
         b"/BitsPerComponent 8 /Length 1 >>\nstream\n\xff\nendstream"),
    ]
    for data, filter_name in streams:
        content_id = len(objects) + 2
        objects.extend((
            (b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
             b"/Resources << /Font << /F1 3 0 R >> /XObject << /Scan 4 0 R >> >> "
             + f"/Contents {content_id} 0 R >>".encode()),
            f"<< /Length {len(data)} {filter_name} >>\nstream\n".encode() + data + b"\nendstream",
        ))
    pdf = bytearray(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")
    offsets = []
    for number, body in enumerate(objects, 1):
        offsets.append(len(pdf))
        pdf += f"{number} 0 obj\n".encode() + body + b"\nendobj\n"
    xref = len(pdf)
    pdf += f"xref\n0 {len(objects) + 1}\n0000000000 65535 f \n".encode()
    pdf += "".join(f"{offset:010d} 00000 n \n" for offset in offsets).encode()
    return bytes(pdf) + (f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\n"
                         f"startxref\n{xref}\n%%EOF\n").encode()


def exercise_pdf_confirmation(call, procurement, batch, ids):
    order = batch["purchase_orders"][0]
    line = order["lines"][0]
    po = order["purchase_order_id"]
    base = f"/v1/procurement/proposals/by-plan/{batch['plan_id']}/purchase-orders"
    confirmation = f"{base}/{po}/lines/{line['purchase_line_id']}/supplier-confirmation"
    text = (f"Supplier: {order['supplier']['code']}\nPurchase order: {po}\n"
            f"Line: {line['purchase_line_id']}\nQuantity: {line['pieces']} EA\n"
            "Delivery date: 2027-03-19")
    operators = b"BT /F1 12 Tf 40 700 Td 18 TL\n"
    operators += b"\nT*\n".join(f"({row}) Tj".encode() for row in text.splitlines()) + b"\nET"
    plain = (operators, "")
    blank = (b"", "")
    original = evidence_pdf(blank, (compress(operators), "/Filter /FlateDecode"))
    refs = [{"kind": kind, "id": ids[kind]} for kind in ("purchase-order", "sales-order")]
    _, release = call.upload(original, document={"title": "Supplier PDF", "references": refs},
                             media="application/pdf", name="confirmation.pdf")
    document = release["document"]["document_id"]

    def path(version, order_id=po):
        return f"/v1/documents/{document}/versions/{version}/purchase-orders/{order_id}/pdf-evidence"

    def state():
        return procurement.ok(200, "GET", confirmation, subject=READER)

    initial = state()
    expected = dict(document_id=document, version=1, purchase_order_id=po, sha256=doc.digest(original),
                    media_type="application/pdf", status="text_available", page=2, text=text)
    status, headers, body = call("GET", path(1), who="reader")
    assert (status, headers["cache-control"], body) == (200, "no-store", expected)
    for who, error in ((BLIND_TO_PURCHASE, 404), (BLIND_TO_SALES, 404), (BLIND_TO_DOCUMENT, 403)):
        call.fails(error, "GET", path(1), who=who)
    call.fails(404, "GET", path(1, str(uuid4())), who="reader")
    for foreign in ((SCOPE[0], identity.OTHER_ORGANIZATION), (identity.OTHER_TENANT, SCOPE[1])):
        call.fails(404, "GET", path(1), scope=foreign)

    scan = (b"q 50 0 0 50 10 10 cm /Scan Do Q", "")
    for version, (source, media, name, outcome) in enumerate((
        (evidence_pdf(plain, plain), "application/pdf", "competing.pdf", "ambiguous_text"),
        (evidence_pdf(scan), "application/pdf", "scan.pdf", "scan_or_no_text"),
        (evidence_pdf(scan, plain), "application/pdf", "mixed.pdf", "ambiguous_text"),
        (evidence_pdf((operators.replace(b"12 Tf", b"12 Tf 3 Tr"), "")),
         "application/pdf", "unsupported.pdf", "unsupported_pdf"),
        (doc.pdf("Missing page tree"), "application/pdf", "malformed.pdf", "malformed_pdf"),
        (doc.pdf("Too large", pad=512 * 1024), "application/pdf", "large.pdf", "pdf_limit_exceeded"),
        (evidence_pdf((compress(b" " * (128 * 1024 + 1)), "/Filter /FlateDecode")),
         "application/pdf", "large-stream.pdf", "pdf_limit_exceeded"),
        (b"Text", "text/plain", "notes.txt", "unsupported_media_type"),
    ), 2):
        call.upload(source, document_id=document, expected_version=version - 1, media=media, name=name)
        assert call.ok(200, "GET", path(version), who="reader") == {
            "document_id": document, "version": version, "purchase_order_id": po,
            "sha256": doc.digest(source), "media_type": media, "status": outcome,
        }
    # The worker protocol must allow JSON escape bytes in a maximum-sized excerpt.
    quotes = '"' * 4096
    quoted = evidence_pdf((f"BT /F1 12 Tf 40 700 Td 18 TL ({quotes}) Tj ET".encode(), ""))
    call.upload(quoted, document_id=document, expected_version=version,
                media="application/pdf", name="quoted.pdf")
    assert call.ok(200, "GET", path(version + 1), who="reader")["text"] == quotes
    assert call.ok(200, "GET", path(1), who="reader") == expected
    _, status, _, downloaded = call.download(document, 1, who="reader")
    assert (status, downloaded) == (200, original)

    preview = base + "/confirmation-preview"
    review = procurement.ok(200, "POST", preview, {"text": text}, subject=READER)
    matched = review["review"]["resolution"]
    assert matched["status"] == "matched" and matched["quantity_differs"] is False
    assert matched["line"]["purchase_order_id"] == po
    assert review["review"]["extracted"]["proposed_delivery_date"]["source_lines"] == [5]
    assert state() == initial
    source = {key: expected[key] for key in ("document_id", "version", "sha256", "page")}
    command = dict(command_id=str(uuid4()), expected_revision=initial["revision"],
                   supplier_id=order["supplier"]["id"], supplier_code=order["supplier"]["code"],
                   confirmed_pieces=line["pieces"], confirmed_delivery_date="2027-03-19",
                   source_excerpt=text, pdf_source=source)
    for denied in (READER, BLIND_TO_DOCUMENT):
        procurement.ok(403, "POST", confirmation, command, subject=denied)
    for altered in ({"page": 1}, {"sha256": "0" * 64}, {"version": 2}):
        procurement.ok(409, "POST", confirmation,
                       {**command, "pdf_source": {**source, **altered}}, subject=AUTHOR)
    procurement.ok(409, "POST", confirmation, {**command, "source_excerpt": text + "\n"}, subject=AUTHOR)
    mail = {**{key: source[key] for key in ("document_id", "version", "sha256")}, "mime_part": 1}
    procurement.ok(400, "POST", confirmation, {**command, "mail_source": mail}, subject=AUTHOR)
    assert state() == initial
    applied = procurement.ok(201, "POST", confirmation, command, subject=AUTHOR)
    assert applied["confirmed_delivery_date"] == "2027-03-19"
    assert applied["revision"] == initial["revision"] + 1 and applied["pdf_source"] == source
    assert procurement.ok(200, "POST", confirmation, command, subject=AUTHOR) == applied
    procurement.ok(409, "POST", confirmation, {**command, "command_id": str(uuid4())}, subject=AUTHOR)
    procurement.ok(409, "POST", confirmation, {**command, "pdf_source": None}, subject=AUTHOR)

    record = call.ok(200, "GET", f"/v1/documents/{document}")
    call.ok(200, "DELETE", f"/v1/documents/{document}/links/purchase-order/{po}"
            f"?expected_revision={record['revision']}")
    call.fails(404, "GET", path(1), who="reader")
    procurement.ok(404, "POST", confirmation, command, subject=AUTHOR)
    assert state()["revision"] == applied["revision"]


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
        policy = Path("contracts/examples/procurement/budget-policy-v1.json").resolve()
        documents_port = free_port()
        with article_pim.master_data(uris["master_data"], directory, environment={
                    "MASTER_DATA_DOCUMENTS_AUTHORITY": f"127.0.0.1:{documents_port}"}) as md_port, \
                owner("sales", directory, {"SALES_MONGODB_URI": uris["sales"]}) as sales, \
                owner("procurement", directory, {
                    "PROCUREMENT_MONGO_URI": uris["procurement"], "NABS_PROCUREMENT_BUDGET_POLICY": str(policy),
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
            supplier_quote = seed_supplier_quotes(mongo, internal["procurement"])
            batch = issue_purchase(Client(buying), mongo, internal["procurement"], order, partner_key)
            purchase = batch["purchase_orders"][0]["purchase_order_id"]
            ids = dict(zip(OWNER_ROUTES, (quote, order, supplier_quote, supplier_quote, purchase, partner["id"],
                                       profile["id"]), strict=True))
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
                if kind == "purchase-order":
                    assert record["order"]["purchase_order_id"] == purchase
                    assert record["order"]["total"] == "10.00" and record["state"] == "issued"
                status, headers, body = client("GET", check, subject=AUTHOR)
                assert (status, headers["cache-control"], body) == (204, "no-store", b"")
                client.ok(403, "GET", check, subject=READER)
                for foreign in ((SCOPE[0], identity.OTHER_ORGANIZATION), (identity.OTHER_TENANT, SCOPE[1])):
                    client.ok(404, "GET", read, subject=AUTHOR, scope=foreign)
                    client.ok(404, "GET", check, subject=AUTHOR, scope=foreign)
            with doc.documents(uris["documents"], directory, s3, config,
                               log="documents-business.log", port=documents_port) as port:
                exercise(doc.Docs(port), s3, ids)
                exercise_company_logo(doc.Docs(port), md, profile)
                exercise_mail_confirmation(doc.Docs(port), Client(buying), batch, ids)
                exercise_pdf_confirmation(doc.Docs(port), Client(buying), batch, ids)
    print("Sales, Procurement, partner, native mail, PDF and supplier confirmation integration passed")


if __name__ == "__main__":
    main()
