"""Load the NovaMotion fixture company into the Compose test stack with tools/seed/novamotion.py.

    python3 tests/integration/novamotion_seed.py [master-data] [manufacturing] [inventory]

loads the named owners (all three without arguments) into the synthetic company, as the
synthetic writer for Master Data.
"""

import os
from pathlib import Path
import shlex
import sys

from identity_fixture import ORGANIZATION, TENANT, token

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/seed"))
import novamotion  # noqa: E402

WAREHOUSE = "49e7372b-0b8d-4363-b610-99ce38348825"
OWNERS = ("master-data", "manufacturing", "inventory")


def seed(*owners):
    compose = ["docker", "compose", "-f", "compose.yaml"]
    if env_file := os.getenv("NABS_TEST_ENV_FILE"):
        compose += ["--env-file", env_file]
    options = ["--tenant", TENANT, "--organization", ORGANIZATION, "--compose", shlex.join(compose)]
    for owner in owners or OWNERS:
        if owner == "master-data":
            options += ["--master-data-url", f"http://127.0.0.1:{os.getenv('NABS_PORT', '8080')}"]
        elif owner == "manufacturing":
            options.append("--manufacturing")
        elif owner == "inventory":
            options += ["--warehouse", WAREHOUSE]
        else:
            sys.exit(f"Unknown owner {owner}; choose from {', '.join(OWNERS)}")
    os.environ["NABS_SEED_TOKEN"] = token()
    novamotion.main(options)


if __name__ == "__main__":
    seed(*sys.argv[1:])
