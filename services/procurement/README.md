# Procurement

Owns proposals, supplier quotes, approvals, purchase orders, supplier confirmations and the check of
supplier invoices against order and receipt (invoice verification only; no ledger or postings).
An order proposal groups shortages by supplier. Creating drafts and issuing orders are separate commands.

From the repository root:

```sh
cargo build --locked -p procurement
cargo test --locked -p procurement
```

See the [local setup](../../README.md#run-the-backend-for-development) and [service configuration](../../compose.procurement.yaml).
The [Procurement API](../../contracts/openapi/procurement-v1.yaml) and
[procurement-v2](../../contracts/openapi/procurement-v2.yaml) define the operations.
See [service boundaries](../../docs/architecture.md) and [events](../../docs/specifications/nats-messaging.md).
