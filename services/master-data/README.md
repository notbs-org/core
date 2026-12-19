# Master Data

Owns articles, their released versions, units, business partners, company profiles and imports.

From the repository root:

```sh
cargo build --locked -p master-data
cargo test --locked -p master-data
```

See the [local setup](../../README.md#run-the-backend-for-development) and [service configuration](../../compose.yaml).
The [Master Data API](../../contracts/openapi/master-data-v1.yaml) and
[master-data-identity-directory-v1](../../contracts/openapi/master-data-identity-directory-v1.yaml) define the operations.
See [service boundaries](../../docs/architecture.md) and [events](../../docs/specifications/nats-messaging.md).
