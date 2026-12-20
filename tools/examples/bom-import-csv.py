#!/usr/bin/env python3
"""Import a bill of materials from a CSV file with an API access (client credentials).

The CSV has the columns level,sku,name,qty,unit; optional columns revision, drawing_number and
cad_revision are passed on. Level 0 is the top article (one row), level 1 its parts, level 2 the
parts of the level 1 row above, and so on. An assembly without a revision gets --revision.

    NABS_URL=https://erp.example.com NABS_TOKEN_URL=https://erp.example.com/realms/nabs/protocol/openid-connect/token \\
    NABS_CLIENT_ID=api-0f3c9a2b NABS_CLIENT_SECRET=... \\
    NABS_TENANT=<tenant id> NABS_ORGANIZATION=<organization id> \\
    python3 tools/examples/bom-import-csv.py packer.csv --revision C --dry-run

The script prints the import report. The drafts are released by a person in the Workspace.
"""

import argparse
import csv
import hashlib
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request

OPTIONAL = ("revision", "drawing_number", "cad_revision")


def structure(rows, revision):
    """The nested import body from level-ordered rows."""
    stack = []
    top = None
    for number, row in enumerate(rows, start=2):
        level = int(row["level"])
        node = {"sku": row["sku"].strip(), "name": row["name"].strip(),
                "quantity": row["qty"].strip().replace(",", "."), "unit": row["unit"].strip() or "EA"}
        node.update({key: row[key].strip() for key in OPTIONAL if (row.get(key) or "").strip()})
        if level == 0:
            if top is not None:
                sys.exit(f"line {number}: only one row may have level 0")
            top = node
            stack = [top]
            continue
        if top is None or level > len(stack):
            sys.exit(f"line {number}: level {level} has no parent row above it")
        del stack[level:]
        stack[-1].setdefault("components", []).append(node)
        stack.append(node)
    if top is None:
        sys.exit("the file has no row with level 0")

    def finish(node):
        if node.get("components") and "revision" not in node and "cad_revision" not in node:
            node["revision"] = revision
        for child in node.get("components", []):
            finish(child)

    finish(top)
    top.pop("quantity", None)
    top.pop("unit", None)
    return top


def post(url, data, headers):
    request = urllib.request.Request(url, data=data, headers=headers, method="POST")
    try:
        with urllib.request.urlopen(request, timeout=90) as response:
            return response.status, json.loads(response.read() or b"null")
    except urllib.error.HTTPError as error:
        return error.code, json.loads(error.read() or b"null")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("csv", help="CSV file with level,sku,name,qty,unit")
    parser.add_argument("--revision", default="A", help="BOM revision of assemblies without one")
    parser.add_argument("--dry-run", action="store_true", help="report only, write nothing")
    args = parser.parse_args()
    env = {key: os.environ.get(key, "") for key in (
        "NABS_URL", "NABS_TOKEN_URL", "NABS_CLIENT_ID", "NABS_CLIENT_SECRET", "NABS_TENANT", "NABS_ORGANIZATION")}
    missing = [key for key, value in env.items() if not value]
    if missing:
        sys.exit("set " + ", ".join(missing))

    with open(args.csv, newline="", encoding="utf-8-sig") as file:
        text = file.read()
    sample = text[:2048]
    dialect = csv.Sniffer().sniff(sample, delimiters=",;\t") if sample else csv.excel
    body = structure(list(csv.DictReader(text.splitlines(), dialect=dialect)), args.revision)

    status, token = post(env["NABS_TOKEN_URL"], urllib.parse.urlencode({
        "grant_type": "client_credentials", "client_id": env["NABS_CLIENT_ID"],
        "client_secret": env["NABS_CLIENT_SECRET"],
    }).encode(), {"Content-Type": "application/x-www-form-urlencoded"})
    if status != 200:
        sys.exit(f"token request refused ({status})")

    data = json.dumps(body).encode()
    url = env["NABS_URL"].rstrip("/") + "/v1/manufacturing/boms:import"
    status, report = post(url + ("?dry_run=true" if args.dry_run else ""), data, {
        "Authorization": "Bearer " + token["access_token"],
        "X-Nabs-Tenant": env["NABS_TENANT"], "X-Nabs-Organization": env["NABS_ORGANIZATION"],
        "Content-Type": "application/json",
        # The same file imports once; sending it again answers the recorded report.
        "Idempotency-Key": "csv-" + hashlib.sha256(data).hexdigest()[:32],
    })
    print(json.dumps(report, indent=2, ensure_ascii=False))
    sys.exit(0 if status in (200, 201) else 1)


if __name__ == "__main__":
    main()
