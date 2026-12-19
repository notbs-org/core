"""Provision real, local-only Keycloak login for the manufacturing preview."""
import json
import os
from pathlib import Path
import secrets
import ssl
import subprocess
import sys
import time
from urllib.error import URLError
from urllib.parse import urlencode
from urllib.request import HTTPSHandler, ProxyHandler, build_opener


ROOT = Path(__file__).resolve().parents[1]
DEMO = ROOT / ".nabs-preview"
ISSUER = "https://127.0.0.1:9443/realms/nabs-preview"
ORIGIN = "http://127.0.0.1:4200"
EXECUTION_REALM = "nabs-execution"
EXECUTION_ISSUER = f"https://127.0.0.1:19443/realms/{EXECUTION_REALM}"
EXECUTION_ORIGIN = "http://127.0.0.1:14200"
SCOPED_DEMO_REALM = "nabs-alpha3-demo"
SCOPED_DEMO_ISSUER = f"https://127.0.0.1:9443/realms/{SCOPED_DEMO_REALM}"
SCOPED_DEMO_PROFILE = ROOT / "contracts/examples/identity/alpha3-scoped-demo-principal.json"
CLIENT = "nabs-workspace"
# tools/seed/novamotion.py signs in with password grant through this client only.
SEED_CLIENT = "nabs-seed"
AUDIENCE = "nabs-master-data"
NOVA = ("ddcae139-c1e8-47d2-8b48-349cb6f30ce5", "3e793fb5-75a7-45f6-8f66-45a58fcec674")
OTHER = ("a260610d-ebcf-4bb7-b871-9d221ace30a8", "2886c61e-85d8-4688-813a-b59c6641f9f8")
USERS = {"production": "142a290f-4bbc-438e-aefe-e3697a8bcd16", "auditor": "154474cf-c105-473e-9843-38dd023d8a39",
         "platform-monitor": "163494cf-c105-473e-9843-38dd023d8a39",
         "seed": "1b6f3c0e-4a52-4d7e-9c1f-8e2d5a7b3c94"}
APPROVERS = {
    "department-approver": ("f54dff7f-ac9b-4551-b7f1-c60b58dcb360", "department"),
    "budget-approver": ("0c875371-a771-4f09-b781-e040d251ab2a", "budget"),
}
BUDGET_PREVIEW = os.getenv("NABS_PREVIEW_BUDGET_APPROVALS") == "1"
ISSUANCE_PREVIEW = os.getenv("NABS_PREVIEW_PURCHASE_ISSUANCE") == "1"
RECEIVING_PREVIEW = os.getenv("NABS_PREVIEW_RECEIVING") == "1"
SUPPLIER_QUOTE_PROOF = os.getenv("NABS_PREVIEW_SUPPLIER_QUOTE_PROOF") == "1"
MATERIAL_EVIDENCE_PROOF = os.getenv("NABS_PREVIEW_MATERIAL_EVIDENCE_PROOF") == "1"
PURCHASE_READ = "procurement.purchase-order.read"
PURCHASE_ISSUE = "procurement.purchase-order.issue"
PACK_READ = "master-data.article-pack-rule.read"
PACK_WRITE = "master-data.article-pack-rule.write"
QUOTE_READ = "procurement.supplier-quote-draft.read"
QUOTE_WRITE = "procurement.supplier-quote-draft.write"
CATALOG_STEWARD = ("catalog-steward", "bcd39949-bac3-4fdb-ae0c-18af79e2b9d1")
EXECUTION_ROLES = {
    "manufacturing-releaser": ("a14f4575-645d-464d-b761-e934a411ce34", [
        "sales.order.read", "inventory.material-plan.read", "inventory.production-readiness.read",
        "manufacturing.production-run.read", "manufacturing.production-run.release",
    ]),
    "manufacturing-completer": ("77fdd437-656f-4696-9dbb-fc948592ee30", [
        "sales.order.read", "manufacturing.production-run.read", "manufacturing.production-run.complete",
    ]),
    "sales-dispatcher": ("e10bb4e1-669c-46c9-94c9-a5b00b6d6851", [
        "sales.order.read", "inventory.reservation.read", "sales.order.dispatch",
    ]),
}
MATERIAL_EVIDENCE_ROLE = {
    "material-evidence-planner": ("1d227475-9d43-46db-af55-58a20d8b15ce", [
        "inventory.material-plan.read",
        "manufacturing.plan.read",
        "inventory.production-readiness.read",
    ]),
}
if BUDGET_PREVIEW:
    USERS.update({name: subject for name, (subject, _) in APPROVERS.items()})
if BUDGET_PREVIEW and ISSUANCE_PREVIEW:
    USERS["purchase-issuer"] = "12f3837a-0083-4994-9177-1e8c368d5817"
    if RECEIVING_PREVIEW:
        USERS["purchase-receiver"] = "cfae7a34-3603-44de-8c78-0e83fb4666e8"


def save(path, value, mode=0o600):
    pending = path.with_suffix(".new")
    pending.write_text(json.dumps(value, indent=2) + "\n")
    pending.chmod(mode)
    pending.replace(path)


def grant(scope, permissions):
    return {"tenant_id": scope[0], "organization_id": scope[1], "permissions": permissions}


def execution_roles(issuer):
    if issuer == EXECUTION_ISSUER and MATERIAL_EVIDENCE_PROOF:
        return EXECUTION_ROLES | MATERIAL_EVIDENCE_ROLE
    return EXECUTION_ROLES


def identity_policy(issuer=ISSUER, *, execution=False):
    principals = {
        USERS["production"]: {"actor_id": USERS["production"], "grants": [grant(NOVA, [
            "manufacturing.plan.read", "master-data.article.read", "master-data.article.register",
            "master-data.partner.read", "master-data.unit.read", "sales.order.read", "sales.order.draft.create",
            "sales.order.confirm", "sales.order.change", "sales.order.cancel", "inventory.reservation.read",
            "master-data.company-profile.read", "inventory.material-plan.read", "inventory.material-plan.create",
            "inventory.material-plan.send", "procurement.proposal.read",
            "procurement.proposal.terms.write",
        ])]},
        USERS["auditor"]: {"actor_id": USERS["auditor"], "grants": [grant(OTHER, ["master-data.article.read"])]},
        USERS["platform-monitor"]: {"actor_id": USERS["platform-monitor"], "grants": [],
                                    "platform_permissions": ["platform.health.read", "platform.nats.read"]},
        USERS["seed"]: {"actor_id": USERS["seed"], "grants": [grant(NOVA, [
            "master-data.article.register", "master-data.partner.register",
        ])]},
    }
    for username, (subject, stage) in APPROVERS.items():
        if username in USERS:
            principals[subject] = {"actor_id": subject, "grants": [grant(NOVA, [
                "sales.order.read", "inventory.reservation.read", "inventory.material-plan.read",
                "procurement.proposal.read", f"procurement.approval.{stage}",
            ])]}
    if "purchase-issuer" in USERS:
        buyer = principals[USERS["production"]]["grants"][0]
        buyer["permissions"].append(PURCHASE_READ)
        issuer_subject = USERS["purchase-issuer"]
        principals[issuer_subject] = {"actor_id": issuer_subject, "grants": [grant(NOVA, [
            "sales.order.read", "inventory.reservation.read", "inventory.material-plan.read",
            "procurement.proposal.read", PURCHASE_READ, PURCHASE_ISSUE,
            "master-data.partner.read", "master-data.company-profile.read",
        ])]}
    if "purchase-receiver" in USERS:
        receiver = USERS["purchase-receiver"]
        principals[receiver] = {"actor_id": receiver, "grants": [grant(NOVA, [
            "sales.order.read", "inventory.reservation.read", "inventory.material-plan.read",
            "procurement.purchase-order.receipt-source.read",
            "inventory.purchase-receipt.read", "inventory.purchase-receipt.post",
        ])]}
    if issuer == ISSUER and not execution and SUPPLIER_QUOTE_PROOF:
        principals[USERS["production"]]["grants"][0]["permissions"].extend([
            PACK_READ, QUOTE_READ, QUOTE_WRITE,
        ])
        _, steward = CATALOG_STEWARD
        principals[steward] = {"actor_id": steward, "grants": [grant(NOVA, [
            PACK_READ, PACK_WRITE, "master-data.unit.register",
        ])]}
    if execution:
        for subject, permissions in execution_roles(issuer).values():
            principals[subject] = {"actor_id": subject, "grants": [grant(NOVA, permissions)]}
    return {"issuer": issuer, "audience": AUDIENCE, "principals": principals}


def preview_accounts(execution):
    users = dict(USERS)
    if execution:
        users.update((name, subject) for name, (subject, _) in execution_roles(EXECUTION_ISSUER).items())
    elif SUPPLIER_QUOTE_PROOF:
        username, subject = CATALOG_STEWARD
        users[username] = subject
    return users


def seed_client(users):
    if "seed" not in users:
        return []
    return [{"clientId": SEED_CLIENT, "protocol": "openid-connect", "publicClient": True,
             "standardFlowEnabled": False, "implicitFlowEnabled": False, "directAccessGrantsEnabled": True,
             "protocolMappers": [{"name": "NABS resource audience", "protocol": "openid-connect",
                                  "protocolMapper": "oidc-audience-mapper", "config": {
                                      "included.custom.audience": AUDIENCE,
                                      "access.token.claim": "true", "id.token.claim": "false",
                                  }}]}]


def prepare(demo=DEMO, *, execution=False, scoped_demo=False):
    if scoped_demo:
        realm, origin = SCOPED_DEMO_REALM, ORIGIN
        principal = json.loads(SCOPED_DEMO_PROFILE.read_text())
        subject = principal["actor_id"]
        users = {"demo": subject}
        policy = {"issuer": SCOPED_DEMO_ISSUER, "audience": AUDIENCE, "principals": {subject: principal}}
    else:
        if RECEIVING_PREVIEW and not (BUDGET_PREVIEW and ISSUANCE_PREVIEW):
            raise SystemExit("The receiving test realm requires both the budget and purchase issuance preview options")
        if ISSUANCE_PREVIEW and not BUDGET_PREVIEW:
            raise SystemExit("The purchase issuance preview requires NABS_PREVIEW_BUDGET_APPROVALS=1")
        if execution and not RECEIVING_PREVIEW:
            raise SystemExit("The isolated execution realm requires the receiving proof")
        issuer = EXECUTION_ISSUER if execution else ISSUER
        origin = EXECUTION_ORIGIN if execution else ORIGIN
        realm = EXECUTION_REALM if execution else "nabs-preview"
        users = preview_accounts(execution)
        policy = identity_policy(issuer, execution=execution)
    if demo.exists():
        if execution or scoped_demo:
            raise SystemExit("The isolated realm must start in a fresh directory")
        if not (demo / "credentials.json").is_file():
            raise SystemExit("Incomplete preview identity directory; inspect it before retrying")
        if set(json.loads((demo / "credentials.json").read_text())) != users.keys():
            raise SystemExit("Preview accounts differ; use the original options to preserve the existing preview")
        save(demo / "identity-policy.json", policy, 0o644)
        return
    demo.mkdir(mode=0o700)
    for name in ("provider", "realm"):
        directory = demo / name
        directory.mkdir()
        directory.chmod(0o755)
    certificate = demo / "provider/localhost.crt"
    key = demo / "provider/localhost.key"
    subprocess.run([
        "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "30",
        "-subj", "/CN=nabs local preview", "-addext", "subjectAltName=IP:127.0.0.1",
        "-out", str(certificate), "-keyout", str(key),
    ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    # Docker mounts only the provider/realm subdirectories. Their 0700 parent
    # prevents local host users other than the operator from reading these files.
    certificate.chmod(0o644)
    key.chmod(0o644)
    credentials = {user: secrets.token_urlsafe(24) for user in users}
    save(demo / f"realm/{realm}-realm.json", {
        "realm": realm, "enabled": True, "registrationAllowed": False,
        "accessTokenLifespan": 900,
        "clients": [{"clientId": CLIENT, "protocol": "openid-connect", "publicClient": True,
                     "standardFlowEnabled": True, "implicitFlowEnabled": False,
                     "directAccessGrantsEnabled": False,
                     "redirectUris": [origin + "/auth/callback"], "webOrigins": [origin],
                     "attributes": {"pkce.code.challenge.method": "S256",
                                     "post.logout.redirect.uris": origin + "/local-access"},
                     "protocolMappers": [{"name": "NABS resource audience", "protocol": "openid-connect",
                                          "protocolMapper": "oidc-audience-mapper", "config": {
                                              "included.custom.audience": AUDIENCE,
                                              "access.token.claim": "true", "id.token.claim": "false",
                                          }}]}] + seed_client(users),
        "users": [{"id": subject, "username": username, "enabled": True,
                   "firstName": "Demo", "lastName": username.title(),
                   "email": f"{username}@example.invalid", "emailVerified": True,
                   "credentials": [{"type": "password", "value": credentials[username], "temporary": False}]}
                   for username, subject in users.items()],
    }, 0o644)
    save(demo / "identity-policy.json", policy, 0o644)
    save(demo / "credentials.json", credentials)


def opener(demo):
    context = ssl.create_default_context(cafile=demo / "provider/localhost.crt")
    return build_opener(ProxyHandler({}), HTTPSHandler(context=context))


def seed_token(demo=DEMO):
    """An access token of the seed account, for tools/seed/novamotion.py."""
    password = json.loads((demo / "credentials.json").read_text())["seed"]
    form = urlencode({"grant_type": "password", "client_id": SEED_CLIENT, "username": "seed",
                      "password": password}).encode()
    with opener(demo).open(ISSUER + "/protocol/openid-connect/token", data=form, timeout=10) as response:
        return json.load(response)["access_token"]


def configure(demo=DEMO, *, execution=False, scoped_demo=False):
    issuer = EXECUTION_ISSUER if execution else ISSUER
    if scoped_demo:
        issuer = SCOPED_DEMO_ISSUER
    if json.loads((demo / "identity-policy.json").read_text())["issuer"] != issuer:
        raise SystemExit("The identity directory belongs to another preview")
    provider = opener(demo)
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        try:
            with provider.open(issuer + "/protocol/openid-connect/certs", timeout=3) as response:
                data = json.load(response)
            if any(key.get("alg") == "RS256" and key.get("use") == "sig" for key in data["keys"]):
                save(demo / "issuer-jwks.json", data, 0o644)
                config = {"issuer": issuer, "clientId": CLIENT}
                if scoped_demo:
                    save(demo / "demo-oidc.json", config)
                elif execution:
                    save(demo / "demo-oidc.json", dict(config, executionPreview=True))
                else:
                    save(demo / "demo-oidc.json", config, 0o644)
                return
        except (URLError, TimeoutError):
            time.sleep(1)
    raise SystemExit("Local preview identity provider did not become ready")


if __name__ == "__main__":
    os.umask(0o077)
    if sys.argv[1:] == ["prepare"]:
        prepare()
    elif sys.argv[1:] == ["configure"]:
        configure()
    elif sys.argv[1:] == ["seed-token"]:
        print(seed_token())
    elif len(sys.argv) == 3 and sys.argv[1] in (
        "prepare-execution", "configure-execution", "prepare-scoped-demo", "configure-scoped-demo",
    ):
        command = sys.argv[1]
        directory = Path(sys.argv[2]).resolve()
        if (directory.is_relative_to(DEMO.resolve()) or not directory.parent.is_dir()
                or directory.parent.stat().st_mode & 0o077):
            raise SystemExit("Use a separate identity directory under a private temporary directory")
        action = prepare if command.startswith("prepare-") else configure
        action(directory, execution=command.endswith("-execution"),
               scoped_demo=command.endswith("-scoped-demo"))
    else:
        raise SystemExit("Usage: preview-identity.py prepare|configure|seed-token|{prepare,configure}-{execution,scoped-demo} DIR")
