# Open Business Service Protocol and semantic model

Status: `1.0-draft`, language-neutral, not a compatibility guarantee. The [manifest schema](../../contracts/schemas/service-manifest-v1.json), [semantic descriptor schema](../../contracts/schemas/semantic-entity-v1.json) and [Master Data manifest](../../contracts/manifests/master-data-v1.json) are the executable reference fixtures. The Rust service implements the referenced HTTP operations but no registration API.

## Service manifests

The manifest identifies a service by a publisher-controlled dotted name and a numeric major/minor/patch version. `publisher` is descriptive, not proof of identity. `license` uses an SPDX expression or the pending sentinel `NOASSERTION`, which cannot be activated in a production registry. `platformCompatibility` lists supported protocol versions; `dependencies` maps service IDs to exact versions in this draft. `capabilities` are stable discovery IDs. A manifest links an OpenAPI document, entity descriptors, and service-relative liveness/readiness routes. Bundle-relative references resolve against the document containing the reference; runtime registration MUST use vetted, immutable bundles and must reject traversal, external reference fetching, and unresolved or invalid references. Relative `../` is valid only when the resolved file stays in the bundle root.

Optional `messaging` entries describe subjects, versions, delivery semantics and
permissions. They grant no access. Never route a service endpoint from an unverified manifest.
The [observer API](../../contracts/openapi/registry-v1.yaml) covers one approved
bundle, not general deployment or registration.

## Semantic entity descriptor

An entity links its representation schema and translation key, and maps names of operations to a `command` or `query`, an OpenAPI `operationId`, a required permission identifier and a UI localization key. The [Article descriptor](../../contracts/entities/article-v1.json) demonstrates `register` and `get` over the [Master Data API](../../contracts/openapi/master-data-v1.yaml). Article number uniqueness is enforced by the service's scoped database index. The service enforces the two permission IDs against a trusted policy; metadata itself provides no authority. State changes go through deterministic service commands.

Breaking payload or behavioral changes introduce a new major contract; compatible response additions must be optional for readers, and servers must not add mandatory request inputs to an existing version. Validate shipped fixtures and references in CI. The draft itself can change before the protocol is stabilized; keep producer and consumer examples in sync.

The [Article v1 reader fixture](../../tests/contracts/fixtures/article-reader-v1.json)
freezes the required operations and example data. Run `python3 tests/contracts/check.py`
to check compatibility against the [contract tests](../../tests/contracts/).

## Messaging transport

Use the [NATS wire specification](nats-messaging.md) for versioned application messaging. This transport protocol version is independent of the manifest format's `1.0-draft`.
