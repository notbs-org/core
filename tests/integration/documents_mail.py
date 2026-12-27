"""Receive and send company mail through Documents against a real IMAP/SMTP test server.

GreenMail (digest pinned) plays the company mailbox with one synthetic account. Synthetic
supplier messages arrive by SMTP; Documents polls the inbox, stores each message once and
marks it read; the intake filter keeps a PDF and skips a renamed program and an archive with
reasons. Sending goes through the same server with a document attached. A third company
sets its mailbox in Administration: a save logs in first, and the poller and sender pick it up
without a restart. Usage, from
the repository root:

    cargo build -p documents -p master-data && python3 tests/integration/documents_mail.py
"""

from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import threading
from email.message import EmailMessage
from email import message_from_bytes, policy
import imaplib
import json
import os
from pathlib import Path
import smtplib
import subprocess
from tempfile import TemporaryDirectory
from uuid import uuid4

import article_pim
from article_pim import Client, eventually, register
import documents as doc
import identity_fixture as identity
from fixture_mongo import fixture_replica_databases
from fixture_s3 import fixture_s3, free_port

IMAGE = "greenmail/standalone@sha256:d556b8c7df01ba04a0e0f67dacab2c5f75a61207a51774e0654c179b83a671e1"
USER, PASSWORD, ADDRESS = "buyer", "synthetic-mail-pass", "buyer@example.test"
# The assistant's own account and the one person allowed to write to it.
ASSISTANT, ASSISTANT_PASSWORD = "assistant", "synthetic-assistant-pass"
BOSS, BOSS_PASSWORD = "boss", "synthetic-boss-pass"
SUPPLIER = "Orders@Supplier.example"
SCOPE_A = (doc.TENANT, doc.COMPANY_A)
SCOPE_B = (doc.TENANT, doc.COMPANY_B)
NO_MAILBOX = (doc.OTHER_TENANT, doc.COMPANY_A)
MAIL_PERMISSIONS = ["documents.mail.read", "documents.mail.send", "documents.mailbox.manage",
                    "documents.mail.configure", "documents.mail.process",
                    "registry.users.manage"]


@contextmanager
def greenmail():
    ports = {name: free_port() for name in ("smtp", "imap", "imaps")}
    container = subprocess.check_output([
        "docker", "run", "-d", "--rm",
        "-p", f"127.0.0.1:{ports['smtp']}:3025", "-p", f"127.0.0.1:{ports['imap']}:3143",
        "-p", f"127.0.0.1:{ports['imaps']}:3993",
        "-e", "GREENMAIL_OPTS=-Dgreenmail.setup.test.all -Dgreenmail.hostname=0.0.0.0 "
              f"-Dgreenmail.users={USER}:{PASSWORD}@example.test,"
              f"{ASSISTANT}:{ASSISTANT_PASSWORD}@example.test,{BOSS}:{BOSS_PASSWORD}@example.test "
              "-Dgreenmail.verbose=false",
        IMAGE,
    ], text=True, timeout=180).strip()
    try:
        def ready():
            try:
                with imaplib.IMAP4("127.0.0.1", ports["imap"], timeout=2) as imap:
                    imap.login(USER, PASSWORD)
                return True
            except (OSError, imaplib.IMAP4.error):
                return False
        eventually(ready, "GreenMail", seconds=90)
        yield ports
    finally:
        subprocess.run(["docker", "stop", "-t", "1", container], capture_output=True, timeout=60)


QUOTATION = str(uuid4())
QUOTATION_PDF = doc.pdf("SQ-00000012")
PURCHASE_ORDER = str(uuid4())
PURCHASE_ORDER_PDF = doc.pdf("PO-00000007")
INTAKE_PATH = "/internal/v1/procurement/supplier-invoices/from-mail"
INVOICES = {"first.xml": str(uuid4()), "second.xml": str(uuid4())}
# What was handed to the supplier invoice check, and what the first answer waits for.
HANDED_OVER, MAY_ANSWER = [], threading.Event()


@contextmanager
def quotation_owner():
    """Stand-ins for the printable quotation and purchase order, `{path}/pdf` of one record each, and
    for the supplier invoice check."""
    printable = {
        f"/v1/sales/quotations/{QUOTATION}/pdf": ("SQ-00000012.pdf", QUOTATION_PDF),
        f"/v1/procurement/order-purchase-orders/{PURCHASE_ORDER}/pdf": ("PO-00000007.pdf", PURCHASE_ORDER_PDF),
    }

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path in printable and self.headers.get("Authorization"):
                name, body = printable[self.path]
                self.send_response(200)
                self.send_header("Content-Type", "application/pdf")
                self.send_header("Content-Disposition", f'inline; filename="{name}"')
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            else:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()

        def do_POST(self):
            command = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert self.path == INTAKE_PATH, self.path
            HANDED_OVER.append(command["file_name"])
            MAY_ANSWER.wait(20)
            body = json.dumps({"id": INVOICES[command["file_name"]]}).encode()
            self.send_response(201)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        port = server.server_address[1]
        yield {"sales-quotation": {"host": "127.0.0.1", "port": port, "path": "/v1/sales/quotations/{id}"},
               "order-purchase-order": {"host": "127.0.0.1", "port": port,
                                        "path": "/v1/procurement/order-purchase-orders/{id}"}}
    finally:
        server.shutdown()


def deliver(ports, subject, message_id, body):
    message = EmailMessage()
    message["From"] = f"Synthetic Supplier <{SUPPLIER}>"
    message["To"] = ADDRESS
    message["Subject"] = subject
    message["Message-ID"] = message_id
    message.set_content(body)
    with smtplib.SMTP("127.0.0.1", ports["smtp"], timeout=10) as smtp:
        smtp.send_message(message)


def inbox(ports):
    """(unseen count, raw messages) of the synthetic account, without changing flags."""
    with imaplib.IMAP4("127.0.0.1", ports["imap"], timeout=5) as imap:
        imap.login(USER, PASSWORD)
        imap.select("INBOX", readonly=True)
        unseen = imap.search(None, "UNSEEN")[1][0].split()
        found = imap.search(None, "ALL")[1][0].split()
        # The poller may set flags meanwhile; such unsolicited FETCH lines are not messages.
        raw = [next(part[1] for part in imap.fetch(number, "(BODY.PEEK[])")[1] if isinstance(part, tuple))
               for number in found]
    return len(unseen), raw


def mail_file(directory, ports):
    def box(scope, password, folder="INBOX"):
        return {
            "tenant_id": scope[0], "organization_id": scope[1],
            "imap": {"host": "127.0.0.1", "port": ports["imap"], "tls": "none", "user": USER,
                     "password": password, "folder": folder},
            "smtp": {"host": "127.0.0.1", "port": ports["smtp"], "tls": "none", "user": USER,
                     "password": password, "from": ADDRESS},
        }
    path = Path(directory) / "mail.json"
    # The second company has a wrong password: the poll and the test name the error.
    path.write_text(json.dumps([box(SCOPE_A, PASSWORD), box(SCOPE_B, "wrong-synthetic-pass")]))
    return path


def grant_mail(directory):
    path = identity.DIRECTORY / "identity-policy.json"
    policy = json.loads(path.read_text())
    for grant in policy["principals"][doc.WHO["author"]]["grants"]:
        grant["permissions"] += MAIL_PERMISSIONS
    path.write_text(json.dumps(policy))


def exercise_inbound(call, ports):
    deliver(ports, "Auftragsbestätigung 4711", "<confirm-4711@supplier.example>", "Wir bestätigen Ihre Bestellung.")
    deliver(ports, "Angebot 815", "<quote-815@supplier.example>", "Anbei unser Angebot.")
    # The same message delivered twice is stored once.
    deliver(ports, "Auftragsbestätigung 4711", "<confirm-4711@supplier.example>", "Wir bestätigen Ihre Bestellung.")

    def received():
        items = call.ok(200, "GET", "/v1/documents/mail?direction=inbound")["items"]
        return len(items) == 2 and inbox(ports)[0] == 0
    eventually(received, "inbound mail stored and marked read", seconds=60)
    items = call.ok(200, "GET", "/v1/documents/mail?direction=inbound")["items"]
    assert sorted(item["message_id"] for item in items) == ["confirm-4711@supplier.example", "quote-815@supplier.example"]
    assert all(item["state"] == "received" and item["from"] == SUPPLIER.lower() for item in items)
    confirm = next(item for item in items if item["message_id"].startswith("confirm"))
    assert confirm["subject"] == "Auftragsbestätigung 4711" and confirm["to"] == [ADDRESS]
    detail = call.ok(200, "GET", f"/v1/documents/mail/{confirm['id']}")
    assert detail["text"].strip() == "Wir bestätigen Ihre Bestellung.", detail
    partner_mail = call.ok(200, "GET", f"/v1/documents/mail?address={SUPPLIER}")["items"]
    assert len(partner_mail) == 2
    assert call.ok(200, "GET", "/v1/documents/mail?address=nobody@example.test")["items"] == []

    status = call.ok(200, "GET", "/v1/documents/mailbox")
    assert status["configured"] and status["last_error"] is None and status["last_success_at"]
    assert status["imap"] == {"host": "127.0.0.1", "port": ports["imap"], "tls": "none", "user": USER,
                              "folder": "INBOX"}
    assert PASSWORD not in json.dumps(status)

    # The intake filter keeps the PDF and skips a renamed program and an archive, with reasons.
    offer = doc.pdf("Angebot 816")
    message = EmailMessage()
    message["From"], message["To"], message["Subject"] = SUPPLIER, ADDRESS, "Angebot 816"
    message["Message-ID"] = "<quote-816@supplier.example>"
    message.set_content("Anbei.")
    message.add_alternative("<p>Anbei.<script>alert(1)</script></p>", subtype="html")
    message.add_attachment(offer, maintype="application", subtype="pdf", filename="Angebot 816.pdf")
    message.add_attachment(b"MZ\x90\x00synthetic", maintype="application", subtype="pdf", filename="setup.pdf")
    message.add_attachment(b"PK\x05\x06" + bytes(18), maintype="application", subtype="zip", filename="more.zip")
    with smtplib.SMTP("127.0.0.1", ports["smtp"], timeout=10) as smtp:
        smtp.send_message(message)
    def filtered():
        items = call.ok(200, "GET", "/v1/documents/mail?direction=inbound")["items"]
        return next((item for item in items if item["message_id"] == "quote-816@supplier.example"), None)
    eventually(filtered, "the filtered mail")
    mail = filtered()
    assert [(a["file_name"], a["status"], a.get("kind"), a.get("reason")) for a in mail["attachments"]] == [
        ("Angebot 816.pdf", "accepted", "pdf", None),
        ("setup.pdf", "skipped", None, "programs and scripts are not processed"),
        ("more.zip", "skipped", None, "archives are not processed"),
    ], mail
    status, headers, body = call("GET", f"/v1/documents/mail/{mail['id']}/attachments/0")
    assert status == 200 and body == offer and headers["x-content-type-options"] == "nosniff"
    call.fails(404, "GET", f"/v1/documents/mail/{mail['id']}/attachments/1")
    assert "alert" not in call.ok(200, "GET", f"/v1/documents/mail/{mail['id']}")["text"]

    # Scope and permission: other companies see nothing, readers without the grant are refused.
    assert call.ok(200, "GET", "/v1/documents/mail", scope=SCOPE_B)["items"] == []
    call.fails(404, "GET", f"/v1/documents/mail/{confirm['id']}", scope=SCOPE_B)
    call.fails(403, "GET", "/v1/documents/mail", who="reader")
    call.fails(422, "GET", "/v1/documents/mail?direction=sideways")


def exercise_test_and_errors(call, ports):
    good = call.ok(200, "POST", "/v1/documents/mailbox/test")
    assert good == {"imap": {"ok": True, "error": None}, "smtp": {"ok": True, "error": None}}, good
    bad = call.ok(200, "POST", "/v1/documents/mailbox/test", scope=SCOPE_B)
    assert bad["imap"] == {"ok": False, "error": "The server rejected the user name or password"}, bad
    eventually(lambda: call.ok(200, "GET", "/v1/documents/mailbox", scope=SCOPE_B)["last_error"]
               == "The server rejected the user name or password", "the failed poll in the status")
    none = call.ok(200, "GET", "/v1/documents/mailbox", scope=NO_MAILBOX)
    assert none["configured"] is False
    call.fails(409, "POST", "/v1/documents/mailbox/test", scope=NO_MAILBOX)
    call.fails(403, "POST", "/v1/documents/mailbox/test", who="reader")


def invited(ports, token, sender=ADDRESS):
    """Whether the invitation with this token reached the mailbox from this sender."""
    mails = [message_from_bytes(raw, policy=policy.default) for raw in inbox(ports)[1]]
    return any(sender in mail["From"] and f"/invitation#{token}" in mail.get_body(("plain",)).get_content()
               for mail in mails if "Dein Zugang" in str(mail["Subject"]))


def exercise_outbound(call, md, ports):
    article = register(md, "MAIL-QUOTE-01", "Synthetic quotation article")
    data = doc.pdf("Angebot SQ-1001")
    _, finalized = call.upload(data, name="Angebot SQ-1001.pdf", document={
        "title": "Angebot SQ-1001", "references": [doc.reference(article)]})
    document_id = finalized["document"]["document_id"]
    command = uuid4().hex
    request = {
        "command_id": command, "to": ["kunde@example.test"], "subject": "Angebot SQ-1001",
        "text": "Guten Tag,\nanbei unser Angebot SQ-1001.\n",
        "attachments": [{"document_id": document_id, "version": 1}],
        "about": {"kind": "article", "id": article["id"]},
    }
    sent = call.ok(201, "POST", "/v1/documents/mail/outbound", request)
    assert sent["state"] == "sent" and sent["attempts"] == 1 and sent["error"] is None, sent
    assert sent["attachments"][0]["file_name"] == "Angebot SQ-1001.pdf"
    # A replay returns the sent mail and does not send again.
    again = call.ok(200, "POST", "/v1/documents/mail/outbound", request)
    assert again["id"] == sent["id"] and again["attempts"] == 1
    call.fails(409, "POST", "/v1/documents/mail/outbound", {**request, "subject": "Other"})
    listed = call.ok(200, "GET", f"/v1/documents/mail?about=article:{article['id']}")["items"]
    assert [item["id"] for item in listed] == [sent["id"]]

    # GreenMail delivers locally addressed mail to its users only; read what reached the server
    # through the stored copy, which is exactly what was handed to SMTP.
    stored = call.ok(200, "GET", f"/v1/documents/mail/{sent['id']}")
    assert stored["text"].replace("\r\n", "\n") == request["text"], stored

    # A failed send is shown and a retry sends it; the wrong password fails first.
    failing = {**request, "command_id": uuid4().hex, "about": None, "attachments": []}
    failed = call.ok(201, "POST", "/v1/documents/mail/outbound", failing, scope=SCOPE_B)
    assert failed["state"] == "failed" and failed["error"] == "The server rejected the user name or password"
    retried = call.ok(200, "POST", "/v1/documents/mail/outbound", failing, scope=SCOPE_B)
    assert retried["state"] == "failed" and retried["attempts"] == 2, retried

    # An invitation is mailed with its link and not kept among the sent mail.
    invitation = {"to": ADDRESS, "token": "ab" * 32}
    call.ok(204, "POST", "/v1/documents/mail/invitation", invitation)
    eventually(lambda: invited(ports, invitation["token"]), "the invitation in the mailbox")
    call.fails(422, "POST", "/v1/documents/mail/invitation", {**invitation, "token": "short"})
    sent_subjects = [mail["subject"] for mail in call.ok(200, "GET", "/v1/documents/mail")["items"]
                     if mail["direction"] == "outbound"]
    assert sent_subjects and not any("Dein Zugang" in subject for subject in sent_subjects), sent_subjects

    # Mail to the company's own account arrives in the inbox: the sent bytes are the stored ones.
    own = {**request, "command_id": uuid4().hex, "to": [ADDRESS], "about": None}
    own_sent = call.ok(201, "POST", "/v1/documents/mail/outbound", own)
    assert own_sent["state"] == "sent"
    def arrived():
        return any(message_from_bytes(raw)["Message-ID"] == f"<{own_sent['message_id']}>" for raw in inbox(ports)[1])
    eventually(arrived, "the sent mail in the mailbox")
    raw = next(raw for raw in inbox(ports)[1] if message_from_bytes(raw)["Message-ID"] == f"<{own_sent['message_id']}>")
    attachment = next(message_from_bytes(raw, policy=policy.default).iter_attachments())
    assert attachment.get_filename() == "Angebot SQ-1001.pdf" and attachment.get_payload(decode=True) == data

    # The printable quotation from its owner, as the assistant's "send quotation" proposal sends it.
    printable = {**own, "command_id": uuid4().hex, "subject": "Angebot SQ-00000012",
                 "attachments": [{"kind": "sales-quotation", "id": QUOTATION}],
                 "about": {"kind": "sales-quotation", "id": QUOTATION}}
    quoted = call.ok(201, "POST", "/v1/documents/mail/outbound", printable)
    assert quoted["state"] == "sent" and quoted["attachments"][0]["file_name"] == "SQ-00000012.pdf", quoted
    def quote_arrived():
        return any(message_from_bytes(raw)["Message-ID"] == f"<{quoted['message_id']}>" for raw in inbox(ports)[1])
    eventually(quote_arrived, "the quotation mail in the mailbox")
    raw = next(raw for raw in inbox(ports)[1] if message_from_bytes(raw)["Message-ID"] == f"<{quoted['message_id']}>")
    attachment = next(message_from_bytes(raw, policy=policy.default).iter_attachments())
    assert attachment.get_filename() == "SQ-00000012.pdf" and attachment.get_payload(decode=True) == QUOTATION_PDF
    unknown = {**printable, "command_id": uuid4().hex, "attachments": [{"kind": "sales-quotation", "id": str(uuid4())}]}
    call.fails(404, "POST", "/v1/documents/mail/outbound", unknown)
    unconfigured = {**printable, "command_id": uuid4().hex, "attachments": [{"kind": "sales-order", "id": QUOTATION}]}
    call.fails(422, "POST", "/v1/documents/mail/outbound", unconfigured)

    call.fails(409, "POST", "/v1/documents/mail/outbound", {**request, "command_id": uuid4().hex}, scope=NO_MAILBOX)
    call.fails(422, "POST", "/v1/documents/mail/outbound", {**request, "command_id": uuid4().hex, "to": ["not mail"]})
    call.fails(403, "POST", "/v1/documents/mail/outbound", {**request, "command_id": uuid4().hex}, who="reader")


def exercise_panel(call, ports):
    path = "/v1/documents/mailbox/settings"
    from_file = call.ok(200, "GET", path)
    assert from_file["source"] == "file" and not from_file["editable"], from_file
    assert from_file["imap"]["password_set"] and PASSWORD not in json.dumps(from_file)
    call.fails(409, "PUT", path, {})
    call.fails(409, "DELETE", path)
    call.fails(403, "GET", path, who="reader")

    assert call.ok(200, "GET", path, scope=NO_MAILBOX) == {
        "source": "none", "editable": True, "imap": None, "smtp": None, "updated_at": None}
    settings = {
        "imap": {"host": "127.0.0.1", "port": ports["imap"], "tls": "none", "user": USER},
        "smtp": {"host": "127.0.0.1", "port": ports["smtp"], "tls": "none", "user": USER, "from": ADDRESS},
    }
    call.fails(422, "PUT", path, settings, scope=NO_MAILBOX)  # no password yet
    wrong = {side: {**value, "password": "wrong-synthetic-pass"} for side, value in settings.items()}
    refused = call.fails(422, "PUT", path, wrong, scope=NO_MAILBOX)
    assert refused["imap"] == {"ok": False, "error": "The server rejected the user name or password"}, refused
    assert refused["smtp"]["ok"] is False and "wrong-synthetic-pass" not in json.dumps(refused)
    assert call.ok(200, "GET", path, scope=NO_MAILBOX)["source"] == "none"

    good = {side: {**value, "password": PASSWORD} for side, value in settings.items()}
    saved = call.ok(200, "PUT", path, good, scope=NO_MAILBOX)
    assert saved["source"] == "panel" and saved["imap"]["folder"] == "INBOX", saved
    assert saved["imap"]["password_set"] and saved["smtp"]["password_set"]
    assert PASSWORD not in json.dumps(saved)
    # Without a password the stored one is kept and tested again.
    kept = call.ok(200, "PUT", path, {**settings, "imap": {**settings["imap"], "folder": "INBOX"}},
                   scope=NO_MAILBOX)
    assert kept["smtp"]["from"] == ADDRESS

    # Used at once: the poller reads it on its next tick, the sender on the next mail.
    eventually(lambda: call.ok(200, "GET", "/v1/documents/mailbox", scope=NO_MAILBOX)["last_success_at"],
               "a poll of the mailbox from Administration")
    assert call.ok(200, "POST", "/v1/documents/mailbox/test", scope=NO_MAILBOX)["smtp"]["ok"]
    request = {"command_id": uuid4().hex, "to": ["kunde@example.test"], "subject": "Hallo",
               "text": "Synthetic.", "attachments": []}
    assert call.ok(201, "POST", "/v1/documents/mail/outbound", request, scope=NO_MAILBOX)["state"] == "sent"

    call.ok(204, "DELETE", path, scope=NO_MAILBOX)
    assert call.ok(200, "GET", path, scope=NO_MAILBOX)["source"] == "none"
    assert call.ok(200, "GET", "/v1/documents/mailbox", scope=NO_MAILBOX)["configured"] is False
    call.fails(409, "POST", "/v1/documents/mail/outbound", {**request, "command_id": uuid4().hex},
               scope=NO_MAILBOX)


def exercise_thread(call, ports):
    """One round of mail as a process: we send PO-00000007 to the supplier, the supplier answers
    in the thread with a confirmation PDF, and the answer is matched to the purchase order by its
    In-Reply-To header, before any number or sender."""
    reference = {"kind": "order-purchase-order", "id": PURCHASE_ORDER}
    sent = call.ok(201, "POST", "/v1/documents/mail/outbound", {
        "command_id": uuid4().hex, "to": [SUPPLIER], "subject": "Bestellung PO-00000007",
        "text": "Guten Tag,\nanbei unsere Bestellung.\n", "attachments": [reference], "about": reference,
    })
    assert sent["state"] == "sent" and sent["mailbox_id"] == "default", sent
    assert sent["references"] == [{**reference, "number": "PO-00000007", "source": "sent", "confidence": "high"}], sent

    confirmation = doc.pdf("AB 4711")
    answer = EmailMessage()
    answer["From"], answer["To"] = f"Synthetic Supplier <{SUPPLIER}>", ADDRESS
    answer["Subject"] = "AW: Bestellung"  # the mail program dropped the number
    answer["Message-ID"] = "<ab-4711@supplier.example>"
    answer["In-Reply-To"] = f"<{sent['message_id']}>"
    answer["References"] = f"<{sent['message_id']}>"
    answer.set_content("Wir bestätigen Ihre Bestellung, Lieferung KW 3.")
    answer.add_attachment(confirmation, maintype="application", subtype="pdf", filename="AB 4711.pdf")
    with smtplib.SMTP("127.0.0.1", ports["smtp"], timeout=10) as smtp:
        smtp.send_message(answer)

    conversation = f"/v1/documents/mail?reference=order-purchase-order:{PURCHASE_ORDER}"
    eventually(lambda: len(call.ok(200, "GET", conversation)["items"]) == 2, "the answer in the PO conversation")
    received, ours = call.ok(200, "GET", conversation)["items"]
    assert ours["id"] == sent["id"] and received["direction"] == "inbound", received
    assert received["in_reply_to"] == sent["message_id"]
    assert received["references"] == [{**reference, "number": "PO-00000007", "source": "thread",
                                       "confidence": "high"}], received
    assert received["work"] == {"state": "new", "priority": "normal", "purpose": "purchasing",
                                "role": "purchasing"}, received
    assert received["mailbox_id"] == "default" and received["sender_known"] is True
    assert received["attachments"][0]["kind"] == "pdf"
    assert [entry["action"] for entry in received["history"]] == ["received", "matched"]
    # A record and the record it came from read as one conversation.
    together = f"{conversation},sales-order:{uuid4()}"
    assert [item["id"] for item in call.ok(200, "GET", together)["items"]] == [received["id"], ours["id"]]
    six = ",".join([f"sales-order:{uuid4()}"] * 6)
    call.fails(422, "GET", f"/v1/documents/mail?reference={six}")
    analysis = received["analysis"]
    assert (analysis["type"], analysis["step"], analysis["role"], analysis["source"], analysis["model_state"]) == (
        "supplier_confirmation", "purchase-orders", "purchasing", "rules", "disabled"), analysis
    # The number finds the same conversation.
    by_number = call.ok(200, "GET", "/v1/documents/mail?number=PO-00000007")["items"]
    assert {item["id"] for item in by_number} == {sent["id"], received["id"]}

    # A reply goes out from the mailbox it came in on, in the same thread, with the records.
    reply = call.ok(201, "POST", "/v1/documents/mail/outbound", {
        "command_id": uuid4().hex, "to": [SUPPLIER], "subject": "Bestellung", "text": "Danke.",
        "reply_to": received["id"],
    })
    assert reply["subject"] == "Re: Bestellung" and reply["reply_to_mail"] == received["id"], reply
    assert reply["in_reply_to"] == "ab-4711@supplier.example" and reply["mailbox_id"] == "default"
    assert reply["references"][0]["id"] == PURCHASE_ORDER
    stored = call.ok(200, "GET", f"/v1/documents/mail/{reply['id']}")
    assert stored["state"] == "sent"

    # A mail naming a number we never sent is only a candidate; nothing is attached.
    deliver(ports, "Anfrage zu SO-00000099", "<ask-99@stranger.example>", "Wo bleibt SO-00000099?")
    def asked():
        items = call.ok(200, "GET", "/v1/documents/mail?number=SO-00000099")["items"]
        return items[0] if items else None
    eventually(asked, "the mail with an unknown number")
    item = asked()
    assert item["analysis"]["type"] == "customer_request" and item["work"]["purpose"] == "general", item
    assert item["references"] == [] and item["candidates"] == [
        {"kind": "sales-order", "id": None, "number": "SO-00000099", "source": "number", "confidence": "low"}], item


def exercise_work(call, ports):
    """Received mail as work: the purchasing list, priority, assignment, done and delete."""
    work = call.ok(200, "GET", "/v1/documents/mail/work?role=purchasing")
    answer = next(item for item in work["items"] if item["message_id"] == "ab-4711@supplier.example")
    assert any(count["purpose"] == "purchasing" and count["new"] >= 1 for count in work["counts"]), work
    asked = call.ok(200, "GET", "/v1/documents/mail?number=SO-00000099")["items"][0]
    assert asked["work"]["purpose"] == "general", asked  # a candidate alone does not route it
    assert call.ok(200, "POST", f"/v1/documents/mail/{asked['id']}/priority", {"priority": "high"})["work"]["priority"] == "high"
    assert call.ok(200, "GET", "/v1/documents/mail/work?role=administrator")["items"][0]["id"] == asked["id"]
    order = str(uuid4())
    assigned = call.ok(200, "POST", f"/v1/documents/mail/{asked['id']}/assign", {
        "references": [{"kind": "sales-order", "id": order, "number": "SO-00000099"}]})
    assert assigned["work"]["state"] == "assigned" and assigned["candidates"] == [], assigned
    assert assigned["references"] == [{"kind": "sales-order", "id": order, "number": "SO-00000099",
                                       "source": "person", "confidence": "high"}], assigned
    # The sender is tied to the partner; the partner's learned address and its domain find them,
    # and the quotation the mail is tied to finds the mail though its text never names it.
    partner, quotation = str(uuid4()), str(uuid4())
    call.ok(200, "POST", f"/v1/documents/mail/{asked['id']}/assign", {
        "partner": partner, "references": [{"kind": "sales-quotation", "id": quotation, "number": "SQ-00000123"}]})
    [learned] = call.ok(200, "GET", f"/v1/documents/mail/senders?partner_id={partner}")["items"]
    assert learned["address"] == asked["from"].lower() and learned["learned_at"], learned
    by_domain = call.ok(200, "GET", f"/v1/documents/mail/senders?q={learned['domain']}")["items"]
    assert learned in by_domain, by_domain
    assert call.ok(200, "GET", "/v1/documents/mail/senders?q=nobody.invalid")["items"] == []
    call.fails(422, "GET", "/v1/documents/mail/senders")
    found = call.ok(200, "POST", "/v1/documents/search", {"query": "SQ-00000123"})
    assert asked["id"] in {hit["mail_id"] for hit in found["mails"]}, found
    done = call.ok(200, "POST", f"/v1/documents/mail/{asked['id']}/done")
    assert done["work"]["state"] == "done" and done["history"][-1]["action"] == "done", done
    assert asked["id"] not in {item["id"] for item in call.ok(200, "GET", "/v1/documents/mail/work")["items"]}

    # Delete hides the answer, removes its stored PDF and moves it to the trash folder.
    call.ok(200, "GET", f"/v1/documents/mail/{answer['id']}/attachments/0")
    deleted = call.ok(200, "DELETE", f"/v1/documents/mail/{answer['id']}")
    assert deleted["work"]["state"] == "deleted" and deleted["trash"]["state"] == "pending", deleted
    call.fails(404, "GET", f"/v1/documents/mail/{answer['id']}/attachments/0")
    conversation = f"/v1/documents/mail?reference=order-purchase-order:{PURCHASE_ORDER}"
    assert answer["id"] not in {item["id"] for item in call.ok(200, "GET", conversation)["items"]}
    eventually(lambda: call.ok(200, "GET", f"/v1/documents/mail/{answer['id']}")["trash"]["state"] == "moved",
               "the deleted mail in the trash folder")
    assert not any(b"ab-4711@supplier.example" in raw for raw in inbox(ports)[1])


def exercise_invoices(call, ports):
    """Two e-invoices of one mail are handed over; what a person did meanwhile stays."""
    message = EmailMessage()
    message["From"], message["To"], message["Subject"] = SUPPLIER, ADDRESS, "Rechnungen"
    message["Message-ID"] = "<invoices@supplier.example>"
    message.set_content("Anbei zwei Rechnungen.")
    for name in INVOICES:
        xml = f'<Invoice xmlns="urn:oasis:names:specification:ubl:schema:xsd:Invoice-2"><!-- {name} --></Invoice>'
        message.add_attachment(xml.encode(), maintype="application", subtype="xml", filename=name)
    with smtplib.SMTP("127.0.0.1", ports["smtp"], timeout=10) as smtp:
        smtp.send_message(message)
    eventually(lambda: HANDED_OVER, "the first e-invoice handed over")
    mail = next(item for item in call.ok(200, "GET", "/v1/documents/mail?direction=inbound")["items"]
                if item["message_id"] == "invoices@supplier.example")
    call.ok(200, "POST", f"/v1/documents/mail/{mail['id']}/done")
    MAY_ANSWER.set()

    def taken():
        found = call.ok(200, "GET", f"/v1/documents/mail/{mail['id']}")
        return found if len(HANDED_OVER) >= 2 and all(h["state"] == "done" for h in found["handoffs"]) else None
    eventually(taken, "both e-invoices taken over")
    found = taken()
    assert HANDED_OVER == list(INVOICES), HANDED_OVER
    assert found["work"]["state"] == "done", found["work"]
    done = call.ok(200, "GET", "/v1/documents/mail/work?state=done")["items"]
    assert len(done) > 1 and done[0]["id"] == mail["id"], done  # the last change first
    assert {r["id"] for r in found["references"] if r["kind"] == "supplier-invoice"} == set(INVOICES.values()), found


def exercise_mailboxes(call, ports):
    """Several mailboxes with purposes for a company set up in Administration."""
    path = "/v1/documents/mailboxes"
    assert call.ok(200, "GET", path)["source"] == "file"
    call.fails(409, "POST", path, {})  # the mail file wins for this company
    empty = call.ok(200, "GET", path, scope=NO_MAILBOX)
    assert empty["items"] == [] and "general" in empty["fallback_purposes"], empty
    box = {
        "name": "Einkauf", "purposes": ["purchasing", "invoices_in"],
        "imap": {"host": "127.0.0.1", "port": ports["imap"], "tls": "none", "user": USER,
                 "password": PASSWORD, "trash_folder": "Trash"},
        "smtp": {"host": "127.0.0.1", "port": ports["smtp"], "tls": "none", "user": USER,
                 "password": PASSWORD, "from": ADDRESS},
    }
    created = call.ok(201, "POST", path, box, scope=NO_MAILBOX)
    assert created["purposes"] == ["purchasing", "invoices_in"] and created["enabled"], created
    listed = call.ok(200, "GET", path, scope=NO_MAILBOX)
    assert [item["id"] for item in listed["items"]] == [created["id"]]
    assert "purchasing" not in listed["fallback_purposes"] and "sales" in listed["fallback_purposes"]
    assert call.ok(200, "POST", f"{path}/{created['id']}/test", scope=NO_MAILBOX)["imap"]["ok"]
    assert call.ok(200, "POST", f"{path}/{created['id']}/disable", scope=NO_MAILBOX)["enabled"] is False
    status = call.ok(200, "GET", "/v1/documents/mailbox", scope=NO_MAILBOX)
    assert status["mailboxes"][0]["enabled"] is False, status
    call.fails(409, "POST", "/v1/documents/mail/outbound", {
        "command_id": uuid4().hex, "to": ["kunde@example.test"], "subject": "Hallo", "text": "x"},
        scope=NO_MAILBOX)
    # A quotation does not leave from purchasing, and no purpose has two mailboxes.
    call.ok(200, "POST", f"{path}/{created['id']}/enable", scope=NO_MAILBOX)
    call.fails(409, "POST", "/v1/documents/mail/outbound", {
        "command_id": uuid4().hex, "to": ["kunde@example.test"], "subject": "Hallo", "text": "x",
        "purpose": "sales"}, scope=NO_MAILBOX)
    call.fails(409, "POST", path, box, scope=NO_MAILBOX)  # the first would have none left
    second = call.ok(201, "POST", path, {**box, "purposes": ["purchasing"]}, scope=NO_MAILBOX)
    listed = {item["id"]: item["purposes"] for item in call.ok(200, "GET", path, scope=NO_MAILBOX)["items"]}
    assert listed == {created["id"]: ["invoices_in"], second["id"]: ["purchasing"]}, listed
    call.ok(204, "DELETE", f"{path}/{second['id']}", scope=NO_MAILBOX)
    call.ok(200, "POST", f"{path}/{created['id']}/disable", scope=NO_MAILBOX)
    # The system account only sends, and it sends the invitations; company mail never uses it.
    system = {"purposes": ["system"], "smtp": {**box["smtp"], "from": "noreply@example.test"}}
    call.fails(422, "POST", path, {**system, "purposes": ["system", "sales"]}, scope=NO_MAILBOX)
    call.fails(422, "POST", path, {**system, "purposes": ["sales"]}, scope=NO_MAILBOX)
    sender = call.ok(201, "POST", path, system, scope=NO_MAILBOX)
    assert sender["imap"] is None, sender
    tested = call.ok(200, "POST", f"{path}/{sender['id']}/test", scope=NO_MAILBOX)
    assert tested["imap"] is None and tested["smtp"]["ok"], tested
    token = "cd" * 32
    call.ok(204, "POST", "/v1/documents/mail/invitation", {"to": ADDRESS, "token": token}, scope=NO_MAILBOX)
    eventually(lambda: invited(ports, token, "noreply@example.test"), "the invitation from the system account")
    call.fails(409, "POST", "/v1/documents/mail/outbound", {
        "command_id": uuid4().hex, "to": ["kunde@example.test"], "subject": "Hallo", "text": "x"},
        scope=NO_MAILBOX)
    call.ok(204, "DELETE", f"{path}/{sender['id']}", scope=NO_MAILBOX)
    call.ok(204, "DELETE", f"{path}/{created['id']}", scope=NO_MAILBOX)
    assert call.ok(200, "GET", path, scope=NO_MAILBOX)["items"] == []


def exercise_assistant(call, ports):
    """The assistant's own mailbox: mail from a listed sender with a passed check becomes a
    request of that person, answered only to that address; everything else is logged."""
    path = "/v1/documents/mailboxes"
    box = {
        "name": "Assistent", "purposes": ["assistant", "sales"],
        "imap": {"host": "127.0.0.1", "port": ports["imap"], "tls": "none", "user": ASSISTANT,
                 "password": ASSISTANT_PASSWORD},
        "smtp": {"host": "127.0.0.1", "port": ports["smtp"], "tls": "none", "user": ASSISTANT,
                 "password": ASSISTANT_PASSWORD, "from": "assistant@example.test"},
    }
    call.fails(422, "POST", path, box, scope=NO_MAILBOX)  # a separate account
    created = call.ok(201, "POST", path, {**box, "purposes": ["assistant"]}, scope=NO_MAILBOX)
    person = "7a1c2b3d-4e5f-4a60-8b71-92a3b4c5d601"  # the author: requests become theirs
    senders = call.ok(200, "PUT", "/v1/documents/assistant/senders", {"items": [
        {"address": "Boss@Example.test", "user_id": person, "name": "Synthetic Boss"}]}, scope=NO_MAILBOX)
    assert senders["items"] == [{"address": "boss@example.test", "user_id": person, "name": "Synthetic Boss"}]
    call.fails(422, "PUT", "/v1/documents/assistant/senders", {"items": [
        {"address": "not mail", "user_id": person}]}, scope=NO_MAILBOX)
    call.fails(403, "GET", "/v1/documents/assistant/senders", who="reader")

    def send(sender, subject, results, reply_to=None, attachment=None):
        message = EmailMessage()
        message["From"], message["To"], message["Subject"] = sender, "assistant@example.test", subject
        message["Message-ID"] = f"<{uuid4().hex}@example.test>"
        if results:
            message["Authentication-Results"] = f"mx.example.test; {results}"
        if reply_to:
            message["Reply-To"] = reply_to
        message.set_content(f"{subject}\n\n-- \nSynthetic signature")
        if attachment:
            message.add_attachment(attachment, maintype="application", subtype="pdf",
                                   filename="datenblatt.pdf")
        with smtplib.SMTP("127.0.0.1", ports["smtp"], timeout=10) as smtp:
            smtp.send_message(message)

    sheet = doc.pdf("Servomotor SM-48 Datenblatt", pad=20)
    send("boss@example.test", "Angebot wie SQ-12", "spf=pass smtp.mailfrom=example.test; dkim=pass",
         reply_to=ADDRESS, attachment=sheet)
    send("boss@example.test", "Angebot wie SQ-13", "spf=fail smtp.mailfrom=example.test")
    send("stranger@example.test", "Angebot wie SQ-14", "spf=pass smtp.mailfrom=example.test")

    listing = "/v1/documents/assistant/requests"
    eventually(lambda: len(call.ok(200, "GET", listing, scope=NO_MAILBOX)["items"]) == 3,
               "the three assistant mails logged")
    items = {item["subject"]: item for item in call.ok(200, "GET", listing, scope=NO_MAILBOX)["items"]}
    accepted = items["Angebot wie SQ-12"]
    assert (accepted["state"], accepted["user_id"], accepted["reply"]) == ("accepted", person, "sent"), accepted
    assert items["Angebot wie SQ-13"]["state"] == "rejected" and items["Angebot wie SQ-13"]["reply"] is None
    assert items["Angebot wie SQ-14"]["state"] == "ignored" and items["Angebot wie SQ-14"]["user_id"] is None
    detail = call.ok(200, "GET", f"{listing}/{accepted['id']}", scope=NO_MAILBOX)
    assert detail["text"].startswith("Angebot wie SQ-12"), detail
    # The attachment waits as a document in the sender's person's inbox, with the real file.
    (kept,) = detail["attachments_text"]
    unfiled = call.ok(200, "GET", "/v1/documents/inbox", scope=NO_MAILBOX)["items"]
    (filed,) = [item for item in unfiled if item["document_id"] == kept["document_id"]]
    assert filed["references"] == [] and filed["received_from"] == "boss@example.test", filed
    assert filed["current"]["file_name"] == "datenblatt.pdf", filed
    assert filed["current"]["released_by"] == person and filed["current"]["released_by_name"] == "Synthetic Boss"
    _, status, _, body = call.download(kept["document_id"], 1, scope=NO_MAILBOX)
    assert status == 200 and body == sheet
    call.fails(404, "GET", f"{listing}/{items['Angebot wie SQ-14']['id']}", scope=SCOPE_A)

    # The answer goes to the listed address, never to Reply-To.
    def answered():
        with imaplib.IMAP4("127.0.0.1", ports["imap"], timeout=5) as imap:
            imap.login(BOSS, BOSS_PASSWORD)
            imap.select("INBOX", readonly=True)
            return len(imap.search(None, "ALL")[1][0].split()) == 1
    eventually(answered, "the assistant's answer to the listed sender")
    assert not any(b"Angebot wie SQ-12" in raw for raw in inbox(ports)[1])

    call.ok(204, "POST", f"{listing}/{accepted['id']}/done", scope=NO_MAILBOX)
    assert call.ok(200, "GET", f"{listing}/{accepted['id']}", scope=NO_MAILBOX)["done_at"]
    open_items = call.ok(200, "GET", f"{listing}?open=true", scope=NO_MAILBOX)["items"]
    assert accepted["id"] not in {item["id"] for item in open_items}

    # Deleted, a mail leaves the log for the trash folder; its file stays a document.
    call.ok(204, "DELETE", f"{listing}/{accepted['id']}", scope=NO_MAILBOX)
    call.fails(404, "GET", f"{listing}/{accepted['id']}", scope=NO_MAILBOX)
    call.fails(404, "DELETE", f"{listing}/{accepted['id']}", scope=NO_MAILBOX)

    def trashed():
        with imaplib.IMAP4("127.0.0.1", ports["imap"], timeout=5) as imap:
            imap.login(ASSISTANT, ASSISTANT_PASSWORD)
            if imap.select("Trash", readonly=True)[0] != "OK":
                return False
            return len(imap.search(None, "ALL")[1][0].split()) == 1
    eventually(trashed, "the deleted assistant mail in the trash folder")
    assert call.download(kept["document_id"], 1, scope=NO_MAILBOX)[1] == 200
    assert len(call.ok(200, "GET", listing, scope=NO_MAILBOX)["items"]) == 2
    call.ok(204, "DELETE", f"{path}/{created['id']}", scope=NO_MAILBOX)


def main():
    assert doc.BINARY.exists(), f"Build {doc.BINARY} first"
    with TemporaryDirectory() as directory, fixture_s3("documents") as s3, greenmail() as ports, \
            quotation_owner() as quotations, \
            fixture_replica_databases({"master_data": "master_data", "documents": "documents"}) as (uris, _, _):
        identity.DIRECTORY = Path(directory) / "identity"
        identity.KEY = identity.DIRECTORY / "issuer-test.key"
        identity.initialize()
        grant_mail(directory)
        article_pim.BINARY = Path(os.getenv("MASTER_DATA_BINARY", "target/debug/master-data")).resolve()
        with article_pim.master_data(uris["master_data"], directory, log="master-data.log") as md_port:
            key = Path(directory) / "mail.key"
            key.write_bytes(os.urandom(32))
            extra = {"NABS_DOCUMENTS_PUBLIC_URL": "https://nabs.example.test",
                     "NABS_DOCUMENTS_MAIL_FILE": str(mail_file(directory, ports)),
                     "NABS_DOCUMENTS_MAIL_KEY_FILE": str(key),
                     "DOCUMENTS_MAIL_POLL_SECONDS": "1",
                     "NABS_DOCUMENTS_PROCUREMENT_INTAKE": f"127.0.0.1:{quotations['sales-quotation']['port']}",
                     "NABS_DOCUMENTS_PROCUREMENT_INTAKE_KEY_FILE": str(key)}
            owners = doc.article_owner(md_port) | quotations
            with doc.documents(uris["documents"], directory, s3, owners,
                               log="documents-mail.log", extra_env=extra) as port:
                call = doc.Docs(port)
                exercise_inbound(call, ports)
                exercise_test_and_errors(call, ports)
                exercise_outbound(call, Client(md_port), ports)
                exercise_panel(call, ports)
                exercise_thread(call, ports)
                exercise_work(call, ports)
                exercise_invoices(call, ports)
                exercise_mailboxes(call, ports)
                exercise_assistant(call, ports)
            log = (Path(directory) / "documents-mail.log").read_text()
            assert PASSWORD not in log and "wrong-synthetic-pass" not in log, "a mail password reached the log"
            assert ASSISTANT_PASSWORD not in log, "the assistant's mail password reached the log"
    print("Documents mail: inbound once per Message-ID, connection test, idempotent sending, settings from Administration, threads, mail as work and handed-over e-invoices passed")


if __name__ == "__main__":
    main()
