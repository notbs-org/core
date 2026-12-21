"""Load the NovaMotion fixture company (fixtures/demo/novamotion) into a local stack.

    NABS_SEED_TOKEN=... python3 tools/seed/novamotion.py --tenant T --organization O \\
        [--master-data-url URL] [--compose "docker compose -f ..." [--manufacturing] [--warehouse W]]

Each option loads one owner, so a stack can be filled as its services start:

- --master-data-url: the articles and partners through Master Data's API
  (master-data.article.register, master-data.partner.register);
- --manufacturing: Manufacturing's price catalog, which has no API that writes it, and the
  released structures as seeded, read-only BOM revisions;
- --warehouse: the opening stock of Inventory's configured one-company warehouse
  (INVENTORY_WAREHOUSE_ID), which no API books into.

The last two are written with mongosh in the `mongo` container of the Compose project that
--compose names. Every step is safe to repeat: existing articles and partners stay as they are,
and the catalog, each structure and each stock row are written only once, so a repeat never restocks.
"""

import argparse
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import time
from urllib.error import URLError
from urllib.request import urlopen

sys.path.insert(0, str(Path(__file__).resolve().parent))
from seed_master_data import Client, SeedError  # noqa: E402

FIXTURES = Path(__file__).resolve().parents[2] / "fixtures/demo/novamotion"


def fixture(name):
    return json.loads((FIXTURES / name).read_text(encoding="utf-8"))


def ready(url):
    deadline = time.monotonic() + 90
    while True:
        try:
            with urlopen(url.rstrip("/") + "/health/ready", timeout=3) as response:
                if response.status == 204:
                    return
        except (URLError, TimeoutError, ConnectionError):
            pass
        if time.monotonic() > deadline:
            raise SeedError(f"{url} did not become ready")
        time.sleep(1)


def master_data(client):
    for article in fixture("articles.json"):
        client.call("POST", "/v1/articles:register", article, expect=(201, 409))
    for partner in fixture("partners.json"):
        client.call("POST", "/v1/partners:register", partner, expect=(201, 409))


def exact(value):
    """Whole numbers as 32-bit integers: the owners read no doubles, which mongosh would store."""
    if isinstance(value, bool) or value is None or isinstance(value, str):
        return value
    if isinstance(value, int):
        return {"$numberInt": str(value)}
    if isinstance(value, list):
        return [exact(item) for item in value]
    return {key: exact(item) for key, item in value.items()}


def mongosh(compose, database, script):
    subprocess.run([
        *compose, "exec", "-T", "mongo", "sh", "-ec",
        'exec mongosh --quiet --norc --username "$MONGO_INITDB_ROOT_USERNAME" '
        '--password "$MONGO_INITDB_ROOT_PASSWORD" --authenticationDatabase admin '
        f'"mongodb://mongo:27017/{database}?replicaSet=nabs" --eval "$1"', "seed", script,
    ], check=True, stdout=subprocess.DEVNULL, timeout=60)


def ejson(value):
    return f"EJSON.parse({json.dumps(json.dumps(exact(value)))})"


def manufacturing(compose, tenant, organization):
    """The price catalog and the released structures, as seeded BOM revisions."""
    data = fixture("manufacturing.json")
    scope = {"_id": {"tenant": tenant, "organization": organization}}
    record = {"catalog": {"products": data["products"]}, "schemaVersion": 1}
    statements = [
        f"db.catalogs.updateOne({ejson(scope)}, {{$setOnInsert: {ejson(record)}}}, {{upsert: true}})"]
    names = {product["sku"]: product["name"] for product in data["products"]}
    for recipe in data["recipes"]:
        for component in recipe["components"]:
            names.setdefault(component["sku"], component["name"])
    for recipe in data["recipes"]:
        pin = {"tenant": tenant, "organization": organization,
               "sku": recipe["sku"], "revision": recipe["revision"]}
        lines = [{"position": position, "sku": component["sku"], "name": component["name"],
                  "pieces": component["pieces"], "unit": "EA",
                  **({"revision": component["revision"]} if component["revision"] else {})}
                 for position, component in enumerate(recipe["components"], start=1)]
        bom = {**pin, "name": names[recipe["sku"]], "status": "released", "source": "seeded",
               "version": 0, "line_count": len(lines), "lines": lines}
        # The pin claim and the revision, as Manufacturing's own first write stores them.
        statements.append(
            f"if (db.bom_pin_claims.countDocuments({ejson(pin)}) === 0) {{"
            f" db.bom_pin_claims.insertOne({ejson(pin)}); db.bom_revisions.insertOne({ejson(bom)}); }}")
    mongosh(compose, "manufacturing", "\n".join(statements))


def inventory(compose, tenant, organization, warehouse):
    statements = []
    for row in fixture("opening-stock.json"):
        # The field order is part of Inventory's stock key.
        key = {"tenantId": tenant, "organizationId": organization, "warehouseId": warehouse,
               "catalogSku": row["sku"], "productRevision": row["product_revision"], "unit": "EA"}
        balance = {"_id": key, "available": row["quantity"], "expected": 0, "schemaVersion": 1}
        # Inventory's stock journal lists this movement kind as opening stock.
        movement = {"_id": {"stock": key, "kind": "preview-opening"}, "quantity": row["quantity"],
                    "actor": "novamotion-seed", "schemaVersion": 1}
        statements.append(
            f"if (db.balances.countDocuments({{_id: {ejson(key)}}}) === 0) {{"
            # Claim the key for whole-EA balances, as Inventory's own first write does.
            f" db.stock_admissions.updateOne({{_id: {ejson(key)}}},"
            f" {{$setOnInsert: {{representation: 'legacy-whole-ea'}}}}, {{upsert: true}});"
            f" db.balances.insertOne({ejson(balance)});"
            + (f" db.stock_movements.insertOne(Object.assign({ejson(movement)}, {{createdAt: new Date()}}));"
               if row["quantity"] else "")
            + " }")
    mongosh(compose, "inventory", "\n".join(statements))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--tenant", required=True)
    parser.add_argument("--organization", required=True)
    parser.add_argument("--master-data-url")
    parser.add_argument("--compose", help="the Compose command of the stack, for the next two")
    parser.add_argument("--manufacturing", action="store_true", help="the Manufacturing catalog and structures")
    parser.add_argument("--warehouse", help="the opening stock of this Inventory warehouse")
    args = parser.parse_args(argv)
    token = os.environ.get("NABS_SEED_TOKEN", "")
    if args.master_data_url and not token:
        parser.error("NABS_SEED_TOKEN must hold a bearer token")
    if (args.manufacturing or args.warehouse) and not args.compose:
        parser.error("--manufacturing and --warehouse need --compose")
    try:
        if args.master_data_url:
            ready(args.master_data_url)
            master_data(Client(args.master_data_url, args.tenant, args.organization, token))
        compose = shlex.split(args.compose or "")
        if args.manufacturing:
            manufacturing(compose, args.tenant, args.organization)
        if args.warehouse:
            inventory(compose, args.tenant, args.organization, args.warehouse)
    except SeedError as error:
        sys.exit(f"novamotion: {error}")


if __name__ == "__main__":
    main()
