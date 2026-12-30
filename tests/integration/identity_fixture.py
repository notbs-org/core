"""Synthetic issuer for local HTTP tests only. Never deploy or share its keys."""

import base64
import json
import os
from pathlib import Path
import subprocess
import sys
import time
from uuid import UUID, uuid5


DIRECTORY = Path(os.getenv("NABS_TEST_IDENTITY_DIR", ".dev-auth"))
KEY = DIRECTORY / "issuer-test.key"
ISSUER = "https://issuer.nabs.test/realms/synthetic"
AUDIENCE = "nabs-master-data"
TENANT = "ddcae139-c1e8-47d2-8b48-349cb6f30ce5"
OTHER_TENANT = "a260610d-ebcf-4bb7-b871-9d221ace30a8"
# A second company in the same installation: its own tenant, deliberately the same organization ID.
SECOND_TENANT = "7c4e1f92-3a5b-4d68-9e0f-b1a2c3d4e5f6"
ORGANIZATION = "3e793fb5-75a7-45f6-8f66-45a58fcec674"
OTHER_ORGANIZATION = "8af68084-19d6-4e31-8203-f9f4708b9bee"
EXTERNAL_ORGANIZATION = "2886c61e-85d8-4688-813a-b59c6641f9f8"
ACTOR = "242a290f-4bbc-438e-aefe-e3697a8bcd16"
MANUAL_PREVIEW_BUYER = "b07a7669-54a2-4caa-a63e-8ee2efb10e90"
PARTNER_STEWARD = "85a5f228-751d-40c5-b316-f06e537f1868"
PURCHASE_READ = "procurement.purchase-order.read"
PURCHASE_ISSUE = "procurement.purchase-order.issue"
# Issuing prints the order with the supplier's address and the company letterhead.
PRINT_READS = ("master-data.partner.read", "master-data.company-profile.read")
# Purchase prices, internal cost rates and everything rolled up from them.
PURCHASE_PRICE = "master-data.purchase-price.read"
PURCHASE_DRAFT_WRITE = "procurement.purchase-order.draft.write"
CONFIRMATION_WRITE = "procurement.purchase-order.confirmation.write"
MANUAL_DRAFT_READ = "procurement.manual-draft.read"
MANUAL_DRAFT_WRITE = "procurement.manual-draft.write"
PACK_READ = "master-data.article-pack-rule.read"
PACK_WRITE = "master-data.article-pack-rule.write"
UNIT_ROLES_READ = "master-data.article-unit-roles.read"
UNIT_ROLES_WRITE = "master-data.article-unit-roles.write"
CLASSIFICATION_READ = "master-data.classification.read"
CLASSIFICATION_DEFINE = "master-data.classification.define"
CLASSIFICATION_ASSIGN = "master-data.classification.assign"
ARTICLE_STEWARD_ACTOR = "6f1d6f0e-5a93-4f15-9d0c-3d3a2c0b8a11"
ARTICLE_STEWARD_PERMISSIONS = [
    "master-data.article.read", "master-data.article.register", "master-data.article.rename",
    "master-data.article-lifecycle.write", "master-data.article-policy.write",
    "master-data.article-version.confirm",
    "master-data.article-substitution.read", "master-data.article-substitution.write",
    "master-data.article-image.read", "master-data.article-image.write",
    "master-data.article.merge",
    CLASSIFICATION_READ,
]
QUOTE_PERMISSIONS = ["procurement.supplier-quote-draft.read", "procurement.supplier-quote-draft.write",
                     PACK_READ, "master-data.partner.read"]
CATALOG_PERMISSIONS = ["master-data.supplier-catalog.import", "master-data.supplier-catalog.read"]
SCOPED_DEMO_SUBJECT = "synthetic-alpha3-demo"
# tools/seed/seed_master_data.py: one seeding principal per tenant, so isolation is checked with each one's own token.
SEED_PERMISSIONS = [f"master-data.{resource}.{action}" for resource in ("unit", "partner", "article")
                    for action in ("read", "register")] + [
    "master-data.partner.roles.assign", "master-data.article-commercial.write", PURCHASE_PRICE,
    "master-data.company-profile.read", "master-data.company-profile.write",
    "master-data.tag.read", "master-data.tag.define", "master-data.tag.assign"]
SEED_PRINCIPALS = {"synthetic-seed-machine-builder": ("5b0c1e6a-0d47-4f0e-9c3a-61f2d8a4b701", TENANT, ORGANIZATION),
                   "synthetic-seed-small-shop": ("5b0c1e6a-0d47-4f0e-9c3a-61f2d8a4b702", OTHER_TENANT, ORGANIZATION),
                   "synthetic-seed-second-builder": ("5b0c1e6a-0d47-4f0e-9c3a-61f2d8a4b703", SECOND_TENANT,
                                                     ORGANIZATION)}
# The demo company of tools/seed with its months of history: its own tenant and one principal that
# holds the grants of everyone whose work the history replays.
DEMO_TENANT = "4d2a8c61-9e35-4b17-a0f8-6c1e5b7d9a24"
DEMO_SEED_SUBJECT = "synthetic-seed-demo"
DEMO_SEED_PERMISSIONS = SEED_PERMISSIONS + [
    "master-data.article-lifecycle.write", "master-data.article-version.confirm",
    "master-data.partner.details.write",
    *(f"inventory.{grant}" for grant in (
        "stock-correction.write", "warehouse.read", "warehouse.write", "warehouse-stock.place",
        "warehouse-stock.read", "warehouse-stock.directory.read", "warehouse-stock.journal.read",
        "kanban.read", "kanban.setup", "kanban.signal", "kanban.fulfill",
        "reservation.read", "purchase-receipt.write", "shipment.write", "instance.read", "instance.change")),
    *(f"sales.{grant}" for grant in (
        "quotation.read", "quotation.draft.write", "quotation.issue", "quotation.record-decision",
        "quotation.convert", "calculation.read", "calculation.write",
        "order.read", "order.draft.create", "order.confirm", "order.service-done",
        "invoice.issue", "invoice.read", "payment.record")),
    *(f"procurement.purchase-order.{grant}" for grant in ("read", "draft.write", "issue", "confirmation.write")),
    *(f"procurement.supplier-invoice.{grant}" for grant in ("read", "receive", "approve", "export")),
    "sales.invoice.export",
    *(f"master-data.{grant}" for grant in (
        "classification.read", "classification.define", "classification.assign", "article-unit-roles.read",
        "article-unit-roles.write", "article-pack-rule.read", "article-pack-rule.write",
        "article-substitution.read", "article-substitution.write", "article-image.read", "article-image.write")),
    *(f"manufacturing.bom-revision.{grant}" for grant in ("create", "draft", "release")),
    *(f"manufacturing.assembly-order.{grant}" for grant in ("read", "create", "complete")),
    "manufacturing.settings.write", "manufacturing.workload.read", "manufacturing.workload.write", "manufacturing.workload.report",
    "manufacturing.plan.read",
    "sales.calculation.read", "sales.calculation.write",
    "sales.tag.assign", "procurement.tag.assign", "manufacturing.tag.assign", "documents.tag.assign",
    "registry.functions.manage", "registry.working-time.record",
]
# The bookstore (tools/seed/bookstore.py, tests/integration/bookstore.py): its own tenant, loaded by
# the demo seed principal, and its two people: the sales floor and the back room.
BOOKSTORE_TENANT = "b0c5f7a2-6d18-4e39-8a41-2f7c9e1d3b65"
BOOKSELLER = "synthetic-bookseller"
BACK_ROOM = "synthetic-back-room"
BOOKSTORE_PEOPLE = {
    BOOKSELLER: ("b0c5f7a2-0001-4e39-8a41-2f7c9e1d3b65", [
        "master-data.article.read", "master-data.partner.read", "master-data.classification.read",
        "master-data.company-profile.read", "sales.quotation.read", "sales.quotation.draft.write",
        "sales.quotation.issue", "sales.quotation.record-decision", "sales.quotation.convert", "sales.order.read",
        "sales.order.draft.create", "sales.order.confirm", "sales.invoice.issue", "sales.invoice.read",
        "sales.payment.record",
        "inventory.reservation.read", "inventory.shipment.write", "inventory.warehouse.read",
        "inventory.warehouse-stock.read", "inventory.warehouse-stock.place"]),
    BACK_ROOM: ("b0c5f7a2-0002-4e39-8a41-2f7c9e1d3b65", [
        "master-data.article.read", "master-data.partner.read", "master-data.classification.read",
        "master-data.classification.assign", "master-data.article-commercial.write", PURCHASE_PRICE,
        "master-data.article.register",
        "master-data.company-profile.read", "inventory.reservation.read", "inventory.purchase-receipt.write",
        "inventory.warehouse.read", "inventory.warehouse-stock.read", "inventory.warehouse-stock.place",
        "inventory.warehouse-stock.journal.read",
        "procurement.purchase-order.read", "procurement.purchase-order.draft.write",
        "procurement.purchase-order.issue", "manufacturing.assembly-order.read"]),
}
# The machine builder's people (tests/integration/machine_builder.py), again in the second tenant.
MACHINE_BUILDER_SUBJECTS = ("synthetic-mb-steward", "synthetic-mb-sales", "synthetic-order-buyer",
                            "synthetic-goods-receiver", "synthetic-shipper")


def second_tenant(subject):
    """The same person's job in the second tenant: an own principal with only that tenant's grant."""
    return f"{subject}-second-tenant"

DIRECTORY_READ = "master-data.identity-directory.read"
DOCUMENT_WRITE_PERMISSIONS = [
    "documents.upload", "documents.document.read", "documents.version.read",
    "documents.metadata.write", "documents.link.write", "documents.category.manage",
]


def scoped_demo_principal():
    # The standalone Registry driver imports this module without a source tree.
    profile = Path(__file__).resolve().parents[2] / "contracts/examples/identity/alpha3-scoped-demo-principal.json"
    return json.loads(profile.read_text(encoding="utf-8"))


def company_catalog():
    # The standalone Registry driver imports this module without a source tree.
    catalog = Path(__file__).resolve().parents[2] / "tests/integration/fixtures/novamotion/companies.json"
    return json.loads(catalog.read_text(encoding="utf-8"))


def b64(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=")


def token(*, subject="synthetic-writer", header_type="at+jwt", key=None, **overrides):
    now = int(time.time())
    header = {"alg": "RS256", "kid": "synthetic-rsa", "typ": header_type}
    claims = {"sub": subject, "iss": ISSUER, "aud": AUDIENCE, "iat": now,
              "exp": now + 300, **overrides}
    data = b".".join(b64(json.dumps(part).encode()) for part in (header, claims))
    signature = subprocess.check_output(
        ["openssl", "dgst", "-sha256", "-sign", KEY if key is None else key], input=data
    )
    return (data + b"." + b64(signature)).decode()


def grant(tenant, organization, *actions):
    return {"tenant_id": tenant, "organization_id": organization,
            "permissions": [f"master-data.article.{action}" for action in actions]}


def create_issuer(key):
    subprocess.run(["openssl", "genpkey", "-quiet", "-algorithm", "RSA", "-pkeyopt",
                    "rsa_keygen_bits:2048", "-pkeyopt", "rsa_keygen_pubexp:65537",
                    "-out", key], check=True)
    modulus = subprocess.check_output(["openssl", "rsa", "-in", key, "-noout", "-modulus"])
    return {"keys": [{"kty": "RSA", "alg": "RS256", "use": "sig", "kid": "synthetic-rsa",
                      "n": b64(bytes.fromhex(modulus.decode().split("=")[1])).decode(),
                      "e": "AQAB"}]}


def initialize():
    os.umask(0o077)
    DIRECTORY.mkdir()
    jwks = create_issuer(KEY)
    # Issuing reads the company profile for the letterhead.
    quote_permissions = ["sales.quotation.read", "sales.quotation.draft.write",
                         "sales.quotation.issue", "sales.quotation.record-decision",
                         "sales.quotation.convert", "master-data.company-profile.read"]
    policy = {"issuer": ISSUER, "audience": AUDIENCE, "principals": {
        "synthetic-writer": {"actor_id": ACTOR, "grants": [
            {
                **grant(TENANT, ORGANIZATION, "read", "register"),
                "permissions": [f"master-data.{resource}.{action}"
                                for resource in ("article", "unit", "partner")
                                for action in ("read", "register")] + [
                    "master-data.article.rename", "master-data.article-commercial.write", PURCHASE_PRICE,
                    *CATALOG_PERMISSIONS,
                    "master-data.partner.merge",
                    "master-data.partner.addresses.write", "master-data.partner.roles.assign",
                    "master-data.partner.details.write", "master-data.company-profile.write",
                    "master-data.import.check", "master-data.import.apply",
                    "manufacturing.plan.read", "manufacturing.settings.write", "sales.order.read",
                    "sales.order.draft.create", *quote_permissions,
                    "sales.calculation.read", "sales.calculation.write",
                    "sales.order.confirm", "sales.order.change", "sales.order.cancel",
                    "inventory.reservation.read",
                    PURCHASE_READ, MANUAL_DRAFT_READ, MANUAL_DRAFT_WRITE,
                    "procurement.supplier-quote-draft.read", "procurement.supplier-quote-draft.write",
                    PACK_READ, PACK_WRITE, UNIT_ROLES_READ, UNIT_ROLES_WRITE,
                ],
            },
            grant(TENANT, OTHER_ORGANIZATION, "read"),
            grant(OTHER_TENANT, ORGANIZATION, "read"),
            {"tenant_id": OTHER_TENANT, "organization_id": EXTERNAL_ORGANIZATION,
             "permissions": ["master-data.article.read", "sales.order.read", "inventory.reservation.read"]},
        ]},
        # Buys what a Sales order is missing: reads the order's stock, articles and suppliers,
        # creates and issues purchase orders.
        "synthetic-order-buyer": {"actor_id": "6f1d8a52-3c47-4b9e-9a0d-5e2b7c41f803", "grants": [
            {"tenant_id": TENANT, "organization_id": ORGANIZATION, "permissions": [
                "inventory.reservation.read", "master-data.article.read", "master-data.partner.read",
                "master-data.company-profile.read",
                PURCHASE_READ, PURCHASE_DRAFT_WRITE, PURCHASE_ISSUE, CONFIRMATION_WRITE, PURCHASE_PRICE,
            ]},
        ]},
        # Runs the workshop alone: sees what a build needs and orders it.
        "synthetic-workshop": {"actor_id": "b7e0c1d4-52f3-4a68-9b1d-7c3e5f8a2d16", "grants": [
            {"tenant_id": TENANT, "organization_id": ORGANIZATION, "permissions": [
                "inventory.reservation.read", "master-data.article.read", "master-data.partner.read",
                "manufacturing.plan.read", "manufacturing.assembly-order.read",
                PURCHASE_READ, PURCHASE_DRAFT_WRITE, PURCHASE_PRICE,
            ]},
        ]},
        # Books goods received against issued purchase orders and sees where they went.
        "synthetic-goods-receiver": {"actor_id": "3c9e4f1a-7b25-4d08-8e6a-92f1b0d4c5e7", "grants": [
            {"tenant_id": TENANT, "organization_id": ORGANIZATION, "permissions": [
                "inventory.reservation.read", "inventory.purchase-receipt.write", "master-data.article.read",
            ]},
        ]},
        "synthetic-service-technician": {"actor_id": "67ca92f0-6987-4e2c-8a7a-f903c0321123", "grants": [
            {"tenant_id": TENANT, "organization_id": ORGANIZATION, "permissions": [
                "inventory.instance.read", "inventory.instance.change", "master-data.article.read",
            ]},
        ]},
        # Ships confirmed orders and reads which articles need serial numbers.
        "synthetic-shipper": {"actor_id": "4d8e2f6a-1c3b-4e5d-9a7f-0b2c4d6e8f10", "grants": [
            {"tenant_id": TENANT, "organization_id": ORGANIZATION, "permissions": [
                "inventory.reservation.read", "inventory.shipment.write", "sales.order.read",
                "master-data.article.read", "inventory.instance.read",
            ]},
        ]},
        # Keeps the bills of materials, assembles machines to order and reports them finished.
        "synthetic-assembler": {"actor_id": "7a3c5e91-2b4d-4f86-a0c1-9e8d7b6a5f42", "grants": [
            {"tenant_id": TENANT, "organization_id": ORGANIZATION, "permissions": [
                "manufacturing.plan.read", "manufacturing.bom-revision.draft", "manufacturing.bom-revision.release",
                "manufacturing.assembly-order.read", "manufacturing.assembly-order.create",
                "manufacturing.assembly-order.complete", "master-data.article.read", "inventory.reservation.read",
                "master-data.article-lifecycle.write", "master-data.article-version.confirm",
                # The assembly order names the Sales order by its number.
                "sales.order.read",
            ]},
        ]},
        # The machine builder's office: keeps article prices and suppliers, quotes and takes orders.
        "synthetic-mb-steward": {"actor_id": "1e7c4a90-5b2d-4f63-8a1e-7d9c0b3f5a21", "grants": [
            {"tenant_id": TENANT, "organization_id": ORGANIZATION, "permissions": [
                "master-data.article.read", "master-data.article-commercial.write", PURCHASE_PRICE,
                "master-data.partner.read",
            ]},
        ]},
        "synthetic-mb-sales": {"actor_id": "2f8d5b01-6c3e-4a74-9b2f-8e0d1c4a6b32", "grants": [
            {"tenant_id": TENANT, "organization_id": ORGANIZATION, "permissions": [
                *quote_permissions, "sales.order.read", "sales.order.draft.create", "sales.order.confirm",
                "sales.order.cancel", "sales.order.change",
                "sales.invoice.issue", "sales.invoice.read", "sales.payment.record", "sales.invoice.export",
                "sales.order.service-done", "master-data.partner.read", "master-data.article.read",
                # What holds an order up: its purchase orders, reservations and assembly orders.
                PURCHASE_READ, "inventory.reservation.read", "manufacturing.assembly-order.read",
            ]},
        ]},
        "synthetic-reader": {"actor_id": "254474cf-c105-473e-9843-38dd023d8a39",
                             "grants": [grant(TENANT, ORGANIZATION, "read")]},
        # Keeps articles without seeing what they are bought for, and imports them.
        "synthetic-article-clerk": {"actor_id": "254474cf-c105-473e-9843-38dd023d8a40", "grants": [
            {"tenant_id": TENANT, "organization_id": ORGANIZATION, "permissions": [
                "master-data.article.read", "master-data.article.register", "master-data.article.rename",
                "master-data.article-commercial.write", "master-data.partner.read",
                "master-data.import.check", "master-data.import.apply",
            ]},
        ]},
        # The same, and describes them with class, attributes and tags.
        "synthetic-article-describer": {"actor_id": "254474cf-c105-473e-9843-38dd023d8a42", "grants": [
            {"tenant_id": TENANT, "organization_id": ORGANIZATION, "permissions": [
                "master-data.article.read", "master-data.article.register",
                "master-data.article-commercial.write", "master-data.import.check", "master-data.import.apply",
                CLASSIFICATION_READ, CLASSIFICATION_ASSIGN, "master-data.tag.read", "master-data.tag.assign",
            ]},
        ]},
        # Calculates, but may not see purchase prices: a role a company put together itself.
        "synthetic-calculator-without-prices": {"actor_id": "254474cf-c105-473e-9843-38dd023d8a41", "grants": [
            {"tenant_id": TENANT, "organization_id": ORGANIZATION, "permissions": [
                "sales.quotation.read", "sales.quotation.draft.write", "sales.calculation.read",
                "sales.calculation.write", "master-data.article.read", "manufacturing.plan.read",
                "master-data.company-profile.read",
            ]},
        ]},
        "synthetic-directory-reader": {
            "actor_id": "b16a09d8-6cdc-43e4-8a4c-a057854ab23f",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization, "permissions": [DIRECTORY_READ]}
                for tenant, organization in ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION),
                                             (OTHER_TENANT, ORGANIZATION))
            ] + [grant(TENANT, EXTERNAL_ORGANIZATION, "read")],
        },
        "synthetic-admission-operator": {
            "actor_id": "2e9fd52c-ece3-4f5c-b605-ad659bbd4ed7",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization, "permissions": [
                    "sales.order.read", "inventory.reservation.read", "inventory.warehouse.read",
                    "inventory.warehouse.write", "inventory.warehouse-stock.read",
                    "inventory.warehouse-stock.place", "inventory.warehouse-stock.reserve",
                    "inventory.warehouse-stock.settle", "inventory.warehouse-stock.transfer",
                    "inventory.warehouse-stock.journal.read",
                ]}
                for tenant, organization in ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION),
                                             (OTHER_TENANT, ORGANIZATION))
            ],
        },
        "synthetic-version-preparer": {
            "actor_id": "aa730647-4660-4951-8f0d-e8cd5eb32d1d",
            "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                        "permissions": ["master-data.article-lifecycle.write"]}],
        },
        "synthetic-article-steward": {
            "actor_id": ARTICLE_STEWARD_ACTOR,
            "grants": [
                {"tenant_id": TENANT, "organization_id": organization,
                 "permissions": ARTICLE_STEWARD_PERMISSIONS}
                for organization in (ORGANIZATION, OTHER_ORGANIZATION)
            ],
        },
        "synthetic-article-image-reader": {
            "actor_id": "0b8c7a52-9a1f-4a3e-8d57-1c9e5f7a2d34",
            "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                        "permissions": ["master-data.article-image.read"]}],
        },
        "synthetic-article-catalog-reader": {
            "actor_id": "c2a7e1d4-33b0-4e0b-9f6a-71c4d8a5b6e2",
            "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                        "permissions": ["master-data.article.read"]}],
        },
        "synthetic-order-settlement-operator": {
            "actor_id": "678c5499-ffd0-42dd-9ace-cfd5330a1886",
            "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                        "permissions": ["inventory.warehouse-stock.settle"]}],
        },
        "synthetic-classification-reader": {
            "actor_id": "ad4009d3-a482-4849-b1fb-818678297f72",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization,
                 "permissions": [CLASSIFICATION_READ]}
                for tenant, organization in ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION),
                                             (OTHER_TENANT, ORGANIZATION))
            ],
        },
        "synthetic-class-author": {
            "actor_id": "5d6a4c1e-6a0c-4b5e-9d0e-0b6b7f0f3c11",
            "grants": [{"tenant_id": TENANT, "organization_id": OTHER_ORGANIZATION,
                        "permissions": [CLASSIFICATION_DEFINE, CLASSIFICATION_READ]}],
        },
        "synthetic-classification-steward": {
            "actor_id": "1e55aa6b-db32-4fb9-896e-a6fad9055221",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization,
                 "permissions": [CLASSIFICATION_DEFINE, "master-data.unit.register"]}
                for tenant, organization in ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION),
                                             (OTHER_TENANT, ORGANIZATION))
            ],
        },
        "synthetic-classified-catalog-reader": {
            "actor_id": "411a7e4c-934e-4e8d-ae2e-86db9beb7f38",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization,
                 "permissions": [CLASSIFICATION_READ, "master-data.article.read"]}
                for tenant, organization in ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION),
                                             (OTHER_TENANT, ORGANIZATION))
            ],
        },
        "synthetic-classification-assigner": {
            "actor_id": "bd7224af-7e55-4870-96ae-5d07739330dd",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization,
                 "permissions": [CLASSIFICATION_ASSIGN]}
                for tenant, organization in ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION),
                                             (OTHER_TENANT, ORGANIZATION))
            ],
        },
        "synthetic-saved-quote-reader": {
            "actor_id": "8696017a-75ff-4cd7-8fa9-ae80140099d4",
            "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                        "permissions": ["procurement.supplier-quote-draft.read",
                                        "master-data.article.read"]}],
        },
        "synthetic-unit-role-reader": {
            "actor_id": "b73d10bc-c10b-492a-95af-65248aa4d09e",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization, "permissions": [UNIT_ROLES_READ]}
                for tenant, organization in ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION),
                                             (OTHER_TENANT, EXTERNAL_ORGANIZATION))
            ],
        },
        "synthetic-foreign-unit-steward": {
            "actor_id": "bfb35bcd-23d2-48ba-8d0d-2eb090acabf5",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization,
                 "permissions": ["master-data.unit.register", UNIT_ROLES_WRITE]}
                for tenant, organization in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION))
            ],
        },
        "synthetic-editor": {"actor_id": "e5bcb9d0-9865-4333-be75-d0a76a099af1",
                             "grants": [grant(TENANT, ORGANIZATION, "read", "rename"),
                                        grant(TENANT, OTHER_ORGANIZATION, "rename"),
                                        grant(OTHER_TENANT, EXTERNAL_ORGANIZATION, "rename")]},
        "synthetic-catalog-steward": {
            "actor_id": "bcd39949-bac3-4fdb-ae0c-18af79e2b9d1",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization, "permissions": CATALOG_PERMISSIONS}
                for tenant, organization in ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION),
                                             (OTHER_TENANT, EXTERNAL_ORGANIZATION))
            ],
        },
        "synthetic-sales-observer": {"actor_id": "9c8188df-9a86-4359-84a8-fd9df8eb0966",
                                     "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                                                 "permissions": ["sales.order.read"]}]},
        "synthetic-sales-without-partner-read": {
            "actor_id": "6f3f0d44-3910-4679-8aa4-145792f78dc2",
            "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                        "permissions": ["sales.order.draft.create", "manufacturing.plan.read"]}],
        },
        "synthetic-sales-without-plan-read": {
            "actor_id": "34d942c4-ee0d-405d-bd1f-3e892810df97",
            "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                        "permissions": ["sales.order.draft.create", "master-data.partner.read"]}],
        },
        "synthetic-quotation-observer": {
            "actor_id": "471eb82f-06b0-4b14-a2e4-af0eeeb6786d",
            "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                        "permissions": ["sales.quotation.read", "sales.quotation.convert"]}],
        },
        "synthetic-quotation-operator": {
            "actor_id": "37bdb3b5-31a4-4e07-9c20-54a479e86145",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization,
                 "permissions": [*quote_permissions, "sales.order.read", "sales.order.draft.create",
                                 "sales.order.confirm"]}
                for tenant, organization in ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION),
                                             (OTHER_TENANT, ORGANIZATION))
            ],
        },
        "synthetic-planning-reader": {
            "actor_id": "55842668-c776-45ae-8387-5418cb0306a4",
            "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                        "permissions": ["inventory.reservation.read"]}],
        },
        "synthetic-planning-no-bom": {
            "actor_id": "f07092b6-bdca-473f-bb14-4b76cc6f60d6",
            "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                        "permissions": ["inventory.reservation.read"]}],
        },
        "synthetic-bom-planner": {
            "actor_id": "62c1824d-40c1-499c-8550-d16c80816146",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization, "permissions": [
                    "manufacturing.plan.read", "master-data.article.read",
                ]}
                for tenant, organization in ((TENANT, ORGANIZATION), (OTHER_TENANT, EXTERNAL_ORGANIZATION))
            ],
        },
        **{
            subject: {
                "actor_id": actor,
                "grants": [
                    {"tenant_id": TENANT, "organization_id": organization, "permissions": permissions}
                    for organization in (ORGANIZATION, OTHER_ORGANIZATION)
                ],
            }
            for subject, actor, permissions in (
                ("synthetic-bom-reader", "6f1d0e62-3b6c-4a55-9b0e-4d0a8a1c7e01",
                 ["manufacturing.plan.read"]),
                ("synthetic-bom-author", "6f1d0e62-3b6c-4a55-9b0e-4d0a8a1c7e02",
                 ["manufacturing.plan.read", "manufacturing.bom-revision.draft", "master-data.article.read"]),
                ("synthetic-bom-releaser", "6f1d0e62-3b6c-4a55-9b0e-4d0a8a1c7e03",
                 ["manufacturing.plan.read", "manufacturing.bom-revision.draft",
                  "manufacturing.bom-revision.release", "master-data.article.read", PURCHASE_PRICE,
                  "master-data.article-lifecycle.write", "master-data.article-version.confirm"]),
            )
        },
        "synthetic-procurement-observer": {
            "actor_id": "280fd531-8e7a-4dea-a555-a12636f56c0b",
            "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                        "permissions": [PURCHASE_READ]}],
        },
        "synthetic-manual-buyer": {
            "actor_id": "049ae76b-e839-48b0-8d55-efd1b94c6c3e",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization,
                 "permissions": [MANUAL_DRAFT_READ, MANUAL_DRAFT_WRITE]}
                for tenant, organization in ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION),
                                             (OTHER_TENANT, EXTERNAL_ORGANIZATION))
            ],
        },
        "synthetic-manual-preview-buyer": {
            "actor_id": MANUAL_PREVIEW_BUYER,
            "grants": [
                {"tenant_id": tenant, "organization_id": organization,
                 "permissions": [MANUAL_DRAFT_READ, MANUAL_DRAFT_WRITE, "master-data.article.read"]}
                for tenant, organization in ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION),
                                             (OTHER_TENANT, EXTERNAL_ORGANIZATION))
            ],
        },
        "synthetic-quote-buyer": {
            "actor_id": "d24c1d9a-f386-41c5-aeea-624e0b2404ea",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization, "permissions": QUOTE_PERMISSIONS}
                for tenant, organization in ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION),
                                             (OTHER_TENANT, EXTERNAL_ORGANIZATION))
            ],
        },
        "synthetic-configured-quote-buyer": {
            "actor_id": "d98eab4d-6a17-4d19-8f52-38d918adb335",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization,
                 "permissions": [permission for permission in QUOTE_PERMISSIONS if permission != PACK_READ]
                 + [UNIT_ROLES_READ, "master-data.article.read"]}
                for tenant, organization in ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION),
                                             (OTHER_TENANT, EXTERNAL_ORGANIZATION))
            ],
        },
        "synthetic-foreign-supplier-writer": {
            "actor_id": "9d588e80-4f8e-4e59-b10c-25fbd9feb4e7",
            "grants": [{"tenant_id": TENANT, "organization_id": OTHER_ORGANIZATION,
                        "permissions": ["master-data.partner.read", "master-data.partner.register"]}],
        },
        "synthetic-foreign-master-data-steward": {
            "actor_id": "bcab6a94-6af2-4c12-89b7-27262e56c6aa",
            "grants": [
                {"tenant_id": tenant, "organization_id": organization,
                 "permissions": ["master-data.partner.read", "master-data.partner.register",
                                 "master-data.partner.addresses.write", "master-data.partner.roles.assign",
                                 "master-data.partner.details.write",
                                 "master-data.unit.read", "master-data.unit.register"]}
                for tenant, organization in ((TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION))
            ],
        },
        "synthetic-foreign-article-merchant": {
            "actor_id": "0b8f3c55-2e4d-4c3a-9a6e-5d1f7e2c8b41",
            "grants": [{"tenant_id": TENANT, "organization_id": OTHER_ORGANIZATION,
                        "permissions": ["master-data.article.read", "master-data.article.register",
                                        "master-data.article-commercial.write", PURCHASE_PRICE,
                                        "master-data.partner.read", "master-data.partner.register"]}],
        },
        "synthetic-partner-steward": {
            "actor_id": PARTNER_STEWARD,
            "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                        "permissions": ["master-data.partner.addresses.write", "master-data.partner.roles.assign"]}],
        },
        **{
            subject: {
                "actor_id": actor,
                "grants": [
                    {"tenant_id": tenant, "organization_id": organization, "permissions": permissions}
                    for tenant, organization in scopes
                ],
            }
            for subject, actor, scopes, permissions in (
                ("synthetic-doc-author", "7a1c2b3d-4e5f-4a60-8b71-92a3b4c5d601",
                 ((TENANT, ORGANIZATION), (TENANT, OTHER_ORGANIZATION), (OTHER_TENANT, ORGANIZATION)),
                 [*DOCUMENT_WRITE_PERMISSIONS, "master-data.article.read", "master-data.article.rename"]),
                ("synthetic-doc-reader", "7a1c2b3d-4e5f-4a60-8b71-92a3b4c5d602",
                 ((TENANT, ORGANIZATION),),
                 ["documents.document.read", "documents.version.read", "master-data.article.read"]),
                ("synthetic-doc-blind", "7a1c2b3d-4e5f-4a60-8b71-92a3b4c5d603",
                 ((TENANT, ORGANIZATION),), DOCUMENT_WRITE_PERMISSIONS),
                ("synthetic-doc-auditor", "7a1c2b3d-4e5f-4a60-8b71-92a3b4c5d604",
                 ((TENANT, ORGANIZATION),),
                 ["documents.audit.read", "documents.document.read", "documents.directory.read",
                  "master-data.article.read"]),
                ("synthetic-doc-outsider", "7a1c2b3d-4e5f-4a60-8b71-92a3b4c5d605",
                 ((TENANT, ORGANIZATION),), ["master-data.article.read"]),
                ("synthetic-doc-clerk", "7a1c2b3d-4e5f-4a60-8b71-92a3b4c5d606",
                 ((TENANT, ORGANIZATION),),
                 [*DOCUMENT_WRITE_PERMISSIONS, "documents.inbox.manage", "master-data.article.read",
                  "master-data.article.rename"]),
            )
        },
        **{subject: {"actor_id": actor, "grants": [
            {"tenant_id": tenant, "organization_id": organization, "permissions": SEED_PERMISSIONS}]}
           for subject, (actor, tenant, organization) in SEED_PRINCIPALS.items()},
        DEMO_SEED_SUBJECT: {"actor_id": "5b0c1e6a-0d47-4f0e-9c3a-61f2d8a4b704", "grants": [
            {"tenant_id": DEMO_TENANT, "organization_id": ORGANIZATION, "permissions": DEMO_SEED_PERMISSIONS},
            {"tenant_id": DEMO_TENANT, "organization_id": OTHER_ORGANIZATION, "permissions": DEMO_SEED_PERMISSIONS},
            {"tenant_id": DEMO_TENANT, "organization_id": EXTERNAL_ORGANIZATION, "permissions": DEMO_SEED_PERMISSIONS},
            {"tenant_id": BOOKSTORE_TENANT, "organization_id": ORGANIZATION, "permissions": DEMO_SEED_PERMISSIONS}]},
        **{subject: {"actor_id": actor, "grants": [
            {"tenant_id": BOOKSTORE_TENANT, "organization_id": ORGANIZATION, "permissions": permissions}]}
           for subject, (actor, permissions) in BOOKSTORE_PEOPLE.items()},
        "synthetic-platform": {"actor_id": "263494cf-c105-473e-9843-38dd023d8a39",
                               "grants": [], "platform_permissions": ["platform.health.read"]},
        "synthetic-nats-operator": {"actor_id": "384d104a-f2cd-4ac7-a2d5-0d8e162da57c",
                                    "grants": [], "platform_permissions": ["platform.nats.read"]},
        "synthetic-service-operator": {"actor_id": "a32470d5-771b-4183-b15b-1c85ba7ba60b",
                                      "grants": [], "platform_permissions": ["platform.services.read"]},
        "synthetic-runtime-operator": {
            "actor_id": "9ef0de39-6735-4e1b-8efa-e4bdcf322706", "grants": [],
            "platform_permissions": ["platform.services.read", "platform.runtime.read"],
        },
        "synthetic-logs-operator": {
            "actor_id": "66cd4659-d305-439b-8184-5c0eda3c85ba", "grants": [],
            "platform_permissions": ["platform.logs.read"],
        },
        "synthetic-database-operator": {"actor_id": "7833e780-d075-4c54-9a65-75ca41f244a2",
                                       "grants": [], "platform_permissions": ["platform.database.read"]},
        "synthetic-tenant-admin": {
            "actor_id": "b9e32693-3d5a-45fb-8d75-fbfeee48bf28",
            "grants": [{"tenant_id": TENANT, "organization_id": ORGANIZATION,
                        "permissions": ["documents.category.manage", "platform.nats.read",
                                        "platform.services.read", "platform.database.read",
                                        "platform.runtime.read", "platform.logs.read"]}],
        },
        "synthetic-registration": {"actor_id": "935c486c-37bc-4408-9629-7857100ba57c",
                                   "grants": [grant(TENANT, OTHER_ORGANIZATION, "register"),
                                              grant(OTHER_TENANT, EXTERNAL_ORGANIZATION, "register"),
                                              grant(OTHER_TENANT, ORGANIZATION, "register")]},
    }}
    for subject in MACHINE_BUILDER_SUBJECTS:
        [own] = policy["principals"][subject]["grants"]
        policy["principals"][second_tenant(subject)] = {
            "actor_id": str(uuid5(UUID(SECOND_TENANT), subject)),
            "grants": [{**own, "tenant_id": SECOND_TENANT}],
        }
    # Sets up the second company's one warehouse.
    policy["principals"][second_tenant("synthetic-warehouse-admin")] = {
        "actor_id": str(uuid5(UUID(SECOND_TENANT), "synthetic-warehouse-admin")),
        "grants": [{"tenant_id": SECOND_TENANT, "organization_id": ORGANIZATION,
                    "permissions": ["inventory.warehouse.read", "inventory.warehouse.write"]}],
    }

    policy["principals"][SCOPED_DEMO_SUBJECT] = scoped_demo_principal()

    for filename, contents in (("issuer-jwks.json", jwks), ("identity-policy.json", policy)):
        path = DIRECTORY / filename
        path.write_text(json.dumps(contents, indent=2) + "\n")
        # Compose mounts only these two non-secret files; the service runs as UID 10001.
        path.chmod(0o644)


if __name__ == "__main__":
    if sys.argv[1:2] == ["token"] and len(sys.argv) <= 3:
        print(token(subject=sys.argv[2]) if len(sys.argv) == 3 else token())
    elif not sys.argv[1:]:
        initialize()
    else:
        sys.exit("Usage: identity_fixture.py [token [subject]]")
