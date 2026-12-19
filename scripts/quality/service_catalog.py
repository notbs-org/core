"""Check that services/catalog.json lists every service Dockerfile; print the Compose services."""
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def read_catalog(root=ROOT):
    entries = json.loads((root / "services/catalog.json").read_text())
    names = [entry["service"] for entry in entries]
    if len(set(names)) != len(names) or not all(re.fullmatch(r"[a-z0-9]+(?:-[a-z0-9]+)*", n) for n in names):
        raise ValueError(f"Invalid or duplicate service names: {names}")
    actual = {p.parent.name for p in (root / "services").glob("*/Dockerfile")}
    if set(names) != actual:
        raise ValueError(f"Service catalog mismatch: missing={sorted(actual - set(names))}, extra={sorted(set(names) - actual)}")
    return entries


def main():
    entries = read_catalog()
    if sys.argv[1:] == ["names"]:
        print("\n".join(e["service"] for e in entries if not e.get("optional")))
    elif sys.argv[1:]:
        raise SystemExit("Usage: service_catalog.py [names]")


if __name__ == "__main__":
    main()
