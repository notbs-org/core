"""Generate ephemeral ACLs for a disposable exact-plan test broker."""

from contextlib import contextmanager
import json
from pathlib import Path
import secrets
from tempfile import TemporaryDirectory

from fixture_nats import restartable_jetstream


@contextmanager
def restartable_exact_plan_broker(tenant):
    subject = f"v1.business.{tenant}.inventory.event.material-plan.netted.v2"
    receipt = f"v1.business.{tenant}.inventory.event.purchase-receipt.posted.v2"
    stream = "NABS_BUSINESS_EVENTS_V2"
    durable = "procurement-material-plans-v2"
    identifier = f"{stream}.{durable}"
    receipt_identifier = f"{stream}.procurement-purchase-receipts-v2"
    grants = {
        "provisioner": [
            f"$JS.API.STREAM.CREATE.{stream}",
            f"$JS.API.STREAM.INFO.{stream}",
            f"$JS.API.STREAM.MSG.GET.{stream}",
            f"$JS.API.CONSUMER.CREATE.{identifier}.{subject}",
            f"$JS.API.CONSUMER.DURABLE.CREATE.{identifier}",
            f"$JS.API.CONSUMER.INFO.{identifier}",
            f"$JS.API.CONSUMER.CREATE.{receipt_identifier}.{receipt}",
            f"$JS.API.CONSUMER.DURABLE.CREATE.{receipt_identifier}",
        ],
        "inventory_exact_plan_relay": [subject],
        "inventory_exact_receipt_relay": [receipt],
        "procurement_exact_inventory": [
            f"$JS.API.CONSUMER.INFO.{identifier}",
            f"$JS.API.CONSUMER.MSG.NEXT.{identifier}",
            f"$JS.ACK.{identifier}.>",
        ],
        "procurement_exact_receipts": [
            f"$JS.API.CONSUMER.INFO.{receipt_identifier}",
            f"$JS.API.CONSUMER.MSG.NEXT.{receipt_identifier}",
            f"$JS.ACK.{receipt_identifier}.>",
        ],
    }
    passwords = {role: secrets.token_hex(24) for role in grants}
    users = [
        {"user": role, "password": passwords[role],
         "permissions": {"publish": subjects, "subscribe": [f"_INBOX.{role}.>"]}}
        for role, subjects in grants.items()
    ]
    with TemporaryDirectory(prefix="nabs-exact-plan-broker-") as directory:
        config = Path(directory, "nats.conf")
        config.write_text(
            'max_payload: 8192\njetstream { store_dir: "/tmp/nabs-exact-jetstream" }\n'
            "authorization {\nusers: " + json.dumps(users) + "\n}\n"
        )
        config.chmod(0o444)
        with restartable_jetstream(config) as (port, restart):
            yield {"port": port, "passwords": passwords}, restart
