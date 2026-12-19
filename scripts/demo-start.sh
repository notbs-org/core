#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
if [ "${NABS_PREVIEW_BUDGET_APPROVALS:-0}" = "1" ]; then
    : "${NABS_PROCUREMENT_BUDGET_POLICY_FILE:?Select an approved preview budget policy file}"
    if [ ! -f "$NABS_PROCUREMENT_BUDGET_POLICY_FILE" ] || [ ! -r "$NABS_PROCUREMENT_BUDGET_POLICY_FILE" ]; then
        printf '%s\n' 'Cannot read the selected preview budget policy file.' >&2
        exit 1
    fi
fi
python3 scripts/preview-identity.py prepare
export NABS_IDENTITY_DIR=./.nabs-preview
export NABS_ENV_FILE="$PWD/.nabs-preview/compose.env"
export COMPOSE_PROJECT_NAME=nabs-preview
if [ ! -f "$NABS_ENV_FILE" ]; then sh scripts/init-dev.sh; fi
for key in DEV_NATS_DIAGNOSTICS_PASSWORD DEV_SALES_MONGO_PASSWORD DEV_NATS_SALES_RELAY_PASSWORD \
    DEV_INVENTORY_MONGO_PASSWORD DEV_NATS_INVENTORY_PASSWORD DEV_NATS_INVENTORY_PLAN_PASSWORD \
    DEV_PROCUREMENT_MONGO_PASSWORD DEV_NATS_PROCUREMENT_PASSWORD DEV_NATS_PROCUREMENT_RELAY_PASSWORD \
    DEV_NATS_INVENTORY_RELAY_PASSWORD DEV_NATS_SALES_INVENTORY_PASSWORD; do
    if ! grep -q "^${key}=" "$NABS_ENV_FILE"; then
        password=$(openssl rand -hex 32)
        printf '%s=%s\n' "$key" "$password" >> "$NABS_ENV_FILE"
        unset password
    fi
done
COMPOSE="docker compose -p nabs-preview --env-file .nabs-preview/compose.env \
    -f compose.yaml -f compose.delivery.yaml -f compose.manufacturing.yaml \
    -f compose.preview-identity.yaml -f compose.diagnostics.yaml -f compose.sales.yaml \
    -f compose.sales-events.yaml -f compose.inventory.yaml -f compose.procurement.yaml"
if [ "${NABS_PREVIEW_BUDGET_APPROVALS:-0}" = "1" ]; then
    COMPOSE="$COMPOSE -f compose.procurement-approvals.yaml"
fi
compose() {
    # shellcheck disable=SC2086 # The Compose command is split into words on purpose.
    $COMPOSE "$@"
}
compose up --build -d preview-identity
python3 scripts/preview-identity.py configure
compose up --build -d master-data manufacturing sales sales-relay diagnostics article-relay article-receipts inventory procurement
compose up --no-build -d inventory-worker inventory-plan-relay procurement-worker \
    inventory-purchase-worker inventory-purchase-relay procurement-relay procurement-purchase-receipts \
    sales-shipments
# Identity policy is loaded only at process startup. Recreate consumers of
# the preview-generated file so a repeated launch applies any policy change.
compose up --no-build --no-deps --force-recreate -d master-data manufacturing diagnostics sales inventory procurement
NABS_SEED_TOKEN=$(python3 scripts/preview-identity.py seed-token) python3 tools/seed/novamotion.py \
    --tenant ddcae139-c1e8-47d2-8b48-349cb6f30ce5 --organization 3e793fb5-75a7-45f6-8f66-45a58fcec674 \
    --master-data-url "http://127.0.0.1:${NABS_PORT:-8080}" --compose "$COMPOSE" \
    --manufacturing --warehouse 49e7372b-0b8d-4363-b610-99ce38348825
printf '%s\n' 'Preview API, broker and provider started. Run the workspace from https://github.com/notbs-org/ui' \
    'with .nabs-preview/demo-oidc.json as its public/demo-oidc.json.' \
    'Demo credentials are in .nabs-preview/credentials.json (local, private).'
