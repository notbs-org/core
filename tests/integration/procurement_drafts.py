"""Exercise manual purchase drafts, the manual preview and supplier quote drafts on Procurement."""
import os
import subprocess

from sales_inventory import COMPOSE as INVENTORY_COMPOSE
from smoke import wait_until_ready
from procurement_manual_drafts import exercise as exercise_manual_drafts
from procurement_manual_preview import exercise as exercise_manual_preview
from procurement_supplier_quotes import exercise as exercise_supplier_quotes


COMPOSE = [*INVENTORY_COMPOSE, "-f", "compose.procurement.yaml"]
PROCUREMENT = f"http://127.0.0.1:{os.getenv('NABS_PROCUREMENT_PORT', '8094')}"


def manage(*args):
    subprocess.run([*COMPOSE, *args], check=True, timeout=45)


def main():
    if os.getenv("COMPOSE_PROJECT_NAME") in (None, "", "nabs", "nabs-preview"):
        raise RuntimeError("Run purchase draft tests in a fresh disposable project")
    wait_until_ready(PROCUREMENT)
    exercise_manual_drafts(PROCUREMENT, manage)
    exercise_manual_preview(PROCUREMENT, manage)
    exercise_supplier_quotes(PROCUREMENT, manage)


if __name__ == "__main__":
    main()
