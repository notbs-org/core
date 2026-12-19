# Inventory

Owns stock, movements, reservations, receipts and shipments. Receiving against a purchase
order can fill waiting reservations. Shipment uses reserved stock and records required serial numbers.
Each shipped unit keeps the versions and parts it was delivered with; later service changes
are appended to its history.

From the repository root:

```sh
cargo build --locked -p inventory
cargo test --locked -p inventory
```

See the [local setup](../../README.md#run-the-backend-for-development) and [service configuration](../../compose.inventory.yaml).
The [Inventory API](../../contracts/openapi/inventory-v1.yaml) and
[inventory-v2](../../contracts/openapi/inventory-v2.yaml) define the operations.
See [service boundaries](../../docs/architecture.md) and [events](../../docs/specifications/nats-messaging.md).
