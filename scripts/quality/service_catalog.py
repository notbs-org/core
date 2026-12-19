"""Validate the service inventory and generate CI matrices from one catalog."""
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def read_catalog(root=ROOT):
    entries = json.loads((root / "services/catalog.json").read_text())
    if not isinstance(entries, list) or not entries:
        raise ValueError("Expected a nonempty service catalog")
    names = set()
    for entry in entries:
        name = entry["service"]
        if not re.fullmatch(r"[a-z0-9]+(?:-[a-z0-9]+)*", name) or name in names:
            raise ValueError(f"Invalid or duplicate service: {name}")
        names.add(name)
        arch = entry["architectures"]
        if arch not in (["amd64"], ["amd64", "arm64"]):
            raise ValueError(f"Unsupported architectures: {name}")
        if "optional" in entry and (entry["optional"] is not True or arch != ["amd64"]):
            raise ValueError(f"Optional runtime must be amd64 only: {name}")
    actual = {p.parent.name for p in (root / "services").glob("*/Dockerfile")}
    if names != actual:
        raise ValueError(f"Service catalog mismatch: missing={sorted(actual - names)}, extra={sorted(names - actual)}")
    if not any("arm64" in e["architectures"] for e in entries):
        raise ValueError("Expected at least one ARM runtime")
    return entries


def main():
    entries = [entry for entry in read_catalog() if not entry.get("optional")]
    if sys.argv[1:] == ["names"]:
        print("\n".join(e["service"] for e in entries))
    elif not sys.argv[1:]:
        runtime = [{"service": e["service"], "image": e["service"]} for e in entries]
        print("compose=" + json.dumps({"include": runtime}, separators=(",", ":")))
        core = [entry for entry in runtime if entry["service"] in {"master-data", "article-delivery"}]
        print("core=" + json.dumps({"include": core}, separators=(",", ":")))
        print("arm=" + json.dumps({"include": [
            {"service": e["service"], "arch": "arm64", "runner": "ubuntu-24.04-arm"}
            for e in entries if "arm64" in e["architectures"]
        ]}, separators=(",", ":")))
    else:
        raise ValueError("Use no arguments for matrices or 'names' for services")


if __name__ == "__main__":
    main()
