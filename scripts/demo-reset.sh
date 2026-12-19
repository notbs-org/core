#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
if [ "$#" -ne 1 ] || [ "$1" != "--discard-preview-data" ]; then
    printf '%s\n' 'This deletes only the nabs-preview Compose project volumes.' \
        'Run with --discard-preview-data to confirm.' >&2
    exit 2
fi
if [ -L .nabs-preview ] || [ ! -f .nabs-preview/compose.env ] || [ ! -f .nabs-preview/credentials.json ]; then
    printf '%s\n' 'No recognized local nabs-preview initialization to reset.' >&2
    exit 2
fi
export NABS_IDENTITY_DIR=./.nabs-preview
export COMPOSE_PROJECT_NAME=nabs-preview
# Older previews lack this value. Compose only interpolates it to stop the
# project; it is never installed or used to authenticate.
export DEV_NATS_DIAGNOSTICS_PASSWORD DEV_SALES_MONGO_PASSWORD DEV_NATS_SALES_RELAY_PASSWORD
export DEV_INVENTORY_MONGO_PASSWORD DEV_NATS_INVENTORY_PASSWORD
export DEV_NATS_INVENTORY_PLAN_PASSWORD DEV_PROCUREMENT_MONGO_PASSWORD DEV_NATS_PROCUREMENT_PASSWORD
export DEV_NATS_PROCUREMENT_RELAY_PASSWORD DEV_NATS_INVENTORY_RELAY_PASSWORD DEV_NATS_SALES_INVENTORY_PASSWORD
DEV_NATS_DIAGNOSTICS_PASSWORD=$(openssl rand -hex 32)
DEV_SALES_MONGO_PASSWORD=$(openssl rand -hex 32)
DEV_NATS_SALES_RELAY_PASSWORD=$(openssl rand -hex 32)
DEV_INVENTORY_MONGO_PASSWORD=$(openssl rand -hex 32)
DEV_NATS_INVENTORY_PASSWORD=$(openssl rand -hex 32)
DEV_NATS_INVENTORY_PLAN_PASSWORD=$(openssl rand -hex 32)
DEV_PROCUREMENT_MONGO_PASSWORD=$(openssl rand -hex 32)
DEV_NATS_PROCUREMENT_PASSWORD=$(openssl rand -hex 32)
DEV_NATS_PROCUREMENT_RELAY_PASSWORD=$(openssl rand -hex 32)
DEV_NATS_INVENTORY_RELAY_PASSWORD=$(openssl rand -hex 32)
DEV_NATS_SALES_INVENTORY_PASSWORD=$(openssl rand -hex 32)
docker compose --project-name nabs-preview --env-file .nabs-preview/compose.env \
    -f compose.yaml -f compose.delivery.yaml -f compose.manufacturing.yaml \
    -f compose.preview-identity.yaml -f compose.diagnostics.yaml -f compose.sales.yaml \
    -f compose.sales-events.yaml -f compose.inventory.yaml -f compose.procurement.yaml down --volumes
archive=$(mktemp -d .nabs-preview-archive-XXXXXX)
mv .nabs-preview "$archive/identity"
printf '%s\n' 'Only the isolated preview project was reset. Run sh scripts/demo-start.sh to reseed it.'
