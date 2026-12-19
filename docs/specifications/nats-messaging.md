# NATS messaging protocol of Not Another Business System

## Subjects and versioning

`v<protocol-major>.<layer>.<scope>.<domain>.<kind>.<resource>.<action>.v<schema-major>` is mandatory on application topics. Broker system subjects, JetStream API subjects and native reply inboxes are exempt. Majors are positive canonical base-ten integers (no leading zeroes; at most `u64`). Domain, resource and action use `[a-z][a-z0-9-]{0,62}`. Scope is `system` or a nonzero canonical lowercase hyphenated UUID assigned by the platform. No paths, PII, secrets, or wildcards in published subjects. Organization belongs in the envelope, not the subject. Events are facts, commands request actions and queries never mutate business state.

`v1.business.<tenant-uuid>.master-data.event.article.registered.v1` and suffix `v2` can coexist without changing the protocol. Prefix `v2` is a separate protocol generation. `Route::all_scopes` only wildcards scope; use it only with a grant spanning the intended scopes. Any subscription across majors must dispatch to explicit implementations or reject the message. Deploy separate stream/consumer definitions and grants for new majors, and migrate readers before retiring writers. A breaking metadata or semantics change requires a new protocol major; a breaking payload or behavior change requires a new schema major. Minor changes are additive and optional to existing readers; patches correct a compatible contract. Every consumer advertises tested bounds, not implicit major-only support; the initial Article consumer accepts exactly `1.0.0` for both axes. Producers only send their declared schema version. Test rolling upgrades, retain old fixtures, publish a deprecation deadline and coordinate drain, archival and grant removal. Do not silently convert stored broker messages during replay.

## Envelope and headers

The [pinned SDK JSON envelope](https://github.com/notbs-org/sdk/blob/b9d199c90e54e9912615c04dd6e3227b2cea4e38/contracts/schemas/nats-envelope-v1.json) defines the shared wire metadata. The [backend copy](../../contracts/schemas/nats-envelope-v1.json) is retained byte-for-byte for offline relative references and checked against the SDK bundle. Services still own their payload schemas and examples; the SDK's Article compatibility fixtures are copies of Master Data's contract.

`messageType` is the full subject, `timestamp` is RFC 3339, and `actor` is `{id, kind}` (`user`, `service`, or `agent`), required for tenant messages. Payload is a contract-specific JSON object. A new root starts a correlation with its message UUID; a derived message has a fresh UUID, propagates the same correlation ID and records the triggering ID as causation. Replay retains the original identities. The [Article fixture](../../contracts/examples/nats/article-registered-v1.json) is consumed by both Rust and JSON Schema contract tests.

| Header (case-insensitive name) | Representation and rule |
| --- | --- |
| `Nabs-Protocol-Version`, `Nabs-Schema-Version` | Required release SemVer `X.Y.Z`; canonical, no prerelease/build, equals envelope and subject major; must be in range. |
| `Nabs-Service-Version` | Required canonical SemVer; equals envelope; informative, does not imply wire compatibility. |
| `Nabs-Message-Id`, `Nabs-Correlation-Id` | Required nonzero UUID, lowercase hyphenated; equal envelope. |
| `Nabs-Causation-Id` | Same UUID form; present exactly when envelope has causation ID. |
| `Nabs-Source` | Required dotted service identifier (same token rules, total max 127), equals envelope. Not proof of identity. |
| `Nabs-Tenant-Id` | Required for tenants, forbidden for `system`; same UUID form and value as scope and envelope. |
| `Nabs-Organization-Id` | Same UUID form; required for organization-scoped contracts, forbidden for system messages; equals envelope. |
| `Content-Type` | Required literal `application/json`; no media type parameters in v1. |
| `traceparent` | Optional W3C v00, lowercase hex and nonzero trace/span IDs; matches envelope. |
| `tracestate` | Optional W3C trace state, only with `traceparent`; identical to envelope, max 512 bytes and 32 entries, no repeated keys. |
| `Nats-Msg-Id` | Required for JetStream sends: message UUID normally, `replay-<positive-original-stream-sequence>-<original-message-uuid>` for operator replay. Deduplication only, never authorization. |

Reject missing required fields, multiple values of a known header, inconsistencies and unsupported versions before business handling. Consumers quarantine permanent invalid durable messages before terminating delivery; never copy sensitive bodies to logs. Unknown additive fields are allowed but never authorize behavior. JSON Schema validates shape, not cross-field equality or broker authorization. Trace metadata is for propagation; no exporter or instrumentation backend is required.

## Tenants

One installation can serve several companies. The tenant is the scope token of every business subject; the organization is in the envelope. Each publishing principal may publish its own event types for every tenant (`v1.business.*.<domain>.event.<resource>.<action>.vN`) and nothing else; relays read the outbox of every tenant and publish each event on its own tenant's subject. Durables filter with a wildcard at the tenant token (`Route::all_scopes`); provisioning widens an existing single-tenant durable in place, keeping its position. A consumer takes the scope from the decoded message (subject tenant = envelope tenant = header, organization from envelope and header) and applies it only to records of that scope: an order, purchase order or warehouse of another company is not found, and the message is quarantined. Inbox and idempotency keys include tenant and organization. Inventory books a company's stock in its one warehouse: the configured default for a one-company install, otherwise the company's one active warehouse from its warehouse directory; a company without one is not served. A durable is shared by all tenants and processes one message at a time, so a message that is retried delays the others until it is acknowledged or quarantined.

## Delivery and error handling

| Layer | Core | JetStream |
| --- | --- | --- |
| `business` | Read-only queries | Domain events and async commands, separate streams |
| `config` | Scoped settings reads, explicit authorized update requests where a contract defines them | Change notifications |
| `diagnostics` | Heartbeats and ephemeral status | Explicit `critical` event actions only |

Transport and the stream are part of the contract; Core publication is not a delivery acknowledgement. Core query replies go only to the native inbox and use JSON `{"result": ...}` or `{"error":{"code":"forbidden","retryable":false,"correlationId":"<uuid>"}}`, exactly one member; define stable codes and result shapes per query (e.g. `invalid_request`, `forbidden`, `not_found`, `unavailable`). No-responder and timeout are transport outcomes, not body errors. The initial crate returns the native reply for contract-specific validation. Never retry mutation requests blindly.

```mermaid
flowchart LR
    Service -->|typed contract| Rust[nabs-messaging]
    Rust --> Broker
    subgraph Broker[One broker per deployment]
        Core[Core NATS]
        Business[Business events and commands]
        Config[Configuration events]
        Diagnostics[Critical diagnostics]
    end
    Core -->|query to responder| Owner[Authorized owner]
    Owner -->|reply on requester inbox| Core
    Business -->|explicit ACK or NAK| Worker[Independent durable]
```

JetStream is at least once, not exactly once. Ack after the local effect and inbox commit; keep the inbox across replay. Retry network or database outages with bounded work, backoff and (for general competing workers) jitter. Treat invalid encoding, scope, versions and denied permissions as permanent until corrected. Broker timeouts and store exhaustion must never mark an outbox row published. The single local Article relay polls with a fixed delay; the consumer attempts receipt persistence up to four deliveries and keeps retrying quarantine persistence if unavailable. Local logs remain available when NATS is unavailable.

Sales order events are tenant- and organization-scoped commercial facts retained by `NABS_BUSINESS_EVENTS_V1`. Each carries the order ID, the order revision and every order line (line ID, catalog article number, article revision and an exact whole-`EA` `quantity`); customer details, addresses and prices stay in Sales. [Order confirmed v2](../../contracts/schemas/nats-sales-order-confirmed-v2.json) (`sales.event.order.confirmed.v2`) is published when an order is confirmed, [order changed v1](../../contracts/schemas/nats-sales-order-changed-v1.json) (`sales.event.order.changed.v1`) when a confirmed order's lines or delivery date change before shipment, and [order cancelled v1](../../contracts/schemas/nats-sales-order-cancelled-v1.json) (`sales.event.order.cancelled.v1`, with the lines the order had and the reason) when it is cancelled. A consumer applies the highest revision it has seen for an order and ignores older or repeated ones; Inventory's consumer reconciles reservations to the event's line set. Partial-delivery orders still publish the per-line [order confirmed v1](../../contracts/schemas/nats-sales-order-confirmed-v1.json) (`sales.event.order.confirmed.v1`) with the committed revision and `pieces`. Each event and its order write commit in one Sales-owned document write; the relay publishes confirmations first, then change and cancellation events of an order in order, sends the persisted message ID and advances the outbox only after a broker acknowledgement. One relay publishes the outbox of every tenant, each event on its own tenant's subject, with protocol `1.0.0`; the relay does not assume exactly-once transport. An order of 50 lines needs more than 8 KiB, so the broker accepts payloads up to 64 KiB. Wire examples ([v2](../../contracts/examples/nats/sales-order-confirmed-v2.json), [changed](../../contracts/examples/nats/sales-order-changed-v1.json), [cancelled](../../contracts/examples/nats/sales-order-cancelled-v1.json), [v1](../../contracts/examples/nats/sales-order-confirmed-v1.json)) are checked independently of the Rust publisher.

The Inventory consumer reads every tenant, checks the Sales source in the envelope and resolves the article number/revision in the warehouse of the event's company (see [Tenants](#tenants)). Sales does not select the warehouse. Stock decrement, reservation outcome and inbox record commit in one Inventory transaction before acknowledgement. Repeating the same message or confirmed line cannot allocate stock twice. Unknown stock mappings or temporary database failures retry; invalid inputs and exhausted retries require a durable quarantine reference before terminal acknowledgement. Quarantine retains broker/stream identity and reason, not the payload. The [reservation query](../../contracts/openapi/inventory-v1.yaml) is scoped and does not imply downstream manufacturing or purchasing.

[Inventory material plan netted v1](../../contracts/schemas/nats-inventory-material-plan-netted-v1.json) is a fact about the positive uncovered leaf quantities in an immutable plan. Subject: `v1.business.<tenant-uuid>.inventory.event.material-plan.netted.v1`; stream: `NABS_BUSINESS_EVENTS_V1`; exact protocol/schema `1.0.0`. An explicitly authorized handoff writes the pending envelope to the saved plan once. It carries the original order/line IDs and BOM pin, propagates Sales correlation, uses the Sales confirmation as causation, and contains 1–32 unique buy rows in canonical article number/revision order. It does not contain supplier, price or approval instructions. The encoded body is capped at 7 KiB to allow headers within the broker's 8 KiB bound; a larger handoff is rejected in full. Fully covered or make-only plans produce no message. Procurement owns its draft and its deduplication state; neither handoff nor delivery commits spend. See the [wire example](../../contracts/examples/nats/inventory-material-plan-netted-v1.json).

Purchase orders raised for Sales orders and their goods receipts travel as three tenant-scoped facts on `NABS_BUSINESS_EVENTS_V1`, exact protocol/schema `1.0.0`. Procurement publishes [purchase order issued v1](../../contracts/schemas/nats-procurement-purchase-order-issued-v1.json) (`procurement.event.purchase-order.issued.v1`: number, revision, Sales order, supplier, expected date and 1–50 lines with article number, article revision and whole-`EA` quantity) and [purchase order cancelled v1](../../contracts/schemas/nats-procurement-purchase-order-cancelled-v1.json) (`procurement.event.purchase-order.cancelled.v1`, with the reason). Each event is appended to the order's own outbox in the same document write as the change; the relay publishes an order's events in order with the persisted message ID and marks one sent only after the broker acknowledgement. Inventory's durable `inventory-purchase-orders-v1` records the expected lines once per purchase order (a cancellation that arrives first leaves a tombstone), checks the Procurement source, tenant and organization, retries storage failures and quarantines invalid messages. Inventory publishes [purchase receipt recorded v1](../../contracts/schemas/nats-inventory-purchase-receipt-recorded-v1.json) (`inventory.event.purchase-receipt.recorded.v1`) from the purchase order's outbox, written in the receipt transaction; each line carries the received quantity and the line's running `receivedTotal`. Procurement's durable `procurement-purchase-receipts-v1` keeps the highest total per line, so a repeated or late message changes nothing and no inbox is needed. A 50-line event stays well below 16 KiB. Wire examples: [issued](../../contracts/examples/nats/procurement-purchase-order-issued-v1.json), [cancelled](../../contracts/examples/nats/procurement-purchase-order-cancelled-v1.json), [recorded](../../contracts/examples/nats/inventory-purchase-receipt-recorded-v1.json).

Shipments of Sales orders travel as one tenant-scoped fact on `NABS_BUSINESS_EVENTS_V1`, exact protocol/schema `1.0.0`. Inventory publishes [shipment recorded v1](../../contracts/schemas/nats-inventory-shipment-recorded-v1.json) (`inventory.event.shipment.recorded.v1`: shipment ID, delivery note number `DN-…`, Sales order, shipping time and 1–50 lines with article number, article revision, the shipped whole-`EA` quantity and the line's running `shippedTotal`) from the shipment record, written in the transaction that books the stock out; the purchase receipt relay publishes it with the persisted message ID. Sales' durable `sales-shipments-v1` (user `sales_inventory`) checks the Inventory source, tenant and organization and keeps each shipment on its order once by shipment ID, so a repeated message changes nothing and no inbox is needed; storage failures are retried, unknown orders and conflicting content are quarantined. Wire example: [recorded](../../contracts/examples/nats/inventory-shipment-recorded-v1.json).

```mermaid
sequenceDiagram
    participant HTTP as Master Data HTTP
    participant DB as Article and outbox
    participant R as Relay and messaging crate
    participant JS as JetStream
    participant C as Receipt consumer
    HTTP->>DB: Commit business record and outbox
    R->>DB: Read pending event
    R->>JS: Validate and publish with stable ID
    JS-->>R: Broker ACK
    R->>DB: Mark published
    JS->>C: Deliver
    alt validated and persisted
        C-->>JS: Confirm ACK after receipt/inbox write
    else transient
        C-->>JS: Delayed NAK
    else invalid or exhausted
        C->>C: Persist quarantine reference
        C-->>JS: Terminate delivery
    end
```

Sales publishes [invoice issuance](../../contracts/schemas/nats-sales-invoice-issued-v1.json)
before [payments](../../contracts/schemas/nats-sales-payment-recorded-v1.json) for the same
invoice. The outbox uses the original actor, timestamp and message ID on retries. Consumers
deduplicate by message ID. The payment ID is the recording command ID. Amounts, references
and customer details stay behind the Sales read permission.

## Configuration and diagnostics

Deployment values live in deployment infrastructure; secrets stay in secret stores and are never sent in `config`. Runtime queries must name the settings owner and scope; `system` is only for explicitly authorized platform/service configuration. Organization settings use tenant scope plus organization ID, which the owner authorizes independently. For a new setting contract, define input validation, version, effective scope, stable revision, compare-and-set update semantics and authorization/audit rules. Notifications carry a revision and safe identifiers, never secrets; the owner commits configuration, audit and outbox together. On startup or revision gaps, fetch an authorized snapshot, apply only newer revisions, and tolerate duplicates. NATS KV may suit ephemeral technical watches/caches; it is not the authoritative ERP configuration store.

The local Article Relay owns one [system configuration contract](../../contracts/schemas/nats-relay-heartbeat-config-v1.json). A Core query on `v1.config.system.article-delivery.query.heartbeat.get.v1` returns `{revision, heartbeatSeconds}` under `result`. A JetStream event on `v1.config.system.article-delivery.event.heartbeat.changed.v1` carries just the revision; authorized readers obtain the value via the query. Request and event use exact `1.0.0` protocol/schema versions. Malformed queries are dropped and logged; valid queries return `unavailable` if persistence fails. A consumer that caches this setting should reconcile periodically even when no event arrives. This is technical system configuration, not a source of tenant or organization policy.

Diagnostic contracts identify the service, instance, versions, timestamp and uptime. Report health/readiness and relevant dependency states only when measured; health vocabulary is `starting`, `healthy`, `degraded`, `unhealthy`, `stopping`. Optional signals include backlog and sanitized diagnostic codes. The [relay heartbeat](../../contracts/schemas/nats-relay-heartbeat-v1.json) reports presence and NATS connection only, not readiness or a database check. Default interval is 15 seconds (`NABS_HEARTBEAT_SECONDS`, `0` disables); monitor by service and instance, flag absence after three configured intervals from local receipt time, and allow for initial grace. Existing HTTP liveness/readiness do not depend on this signal. No business data, secrets or payload dumps in diagnostics.

The [Compose configuration test](../../tests/integration/config.py) builds a Core request from the published JSON example using Python, without the Rust client library. It checks that exact versions work, unsupported versions and tenant claims on the system route receive no reply, and JetStream stores the revision notification with matching envelope and headers. The retained event is inspected with the test provisioner; the read-only query identity has no raw stream retrieval grant.

## Trust

TLS and broker authentication prove the connection's operational principal, not the actor in the JSON. Broker ACLs constrain publication, subscription and JetStream API access; they do not validate authorization of tenant, organization or actor. Relay principals are trusted for every tenant of the installation, but only for their own event types; they publish only what the owner committed under a verified scope. Use exact per-tenant grants or segregated accounts and audited imports/exports where stronger isolation is required; split credentials by purpose, verify delegation and use narrow inbox grants (prefer dedicated inbox prefixes or bounded response permissions). Never bridge an external integration, UI or agent straight onto the internal broker. HTTP/gateway identities and service-side policy must authorize each business operation regardless of human or automated origin. Manifest declarations never provision permissions.

```mermaid
flowchart LR
    Client[User, service or agent] --> HTTP[Verify credentials and business scope]
    HTTP --> Outbox[Local database transaction]
    Outbox --> Principal[Authenticated relay role]
    Principal -->|own event types, any tenant| TenantA[Tenant subject]
    Principal -. denied .-> Other[Other event types]
    TenantA --> Consumer[Validate metadata and enforce receiving service policy]
```

The following contracts describe the event boundaries. They do not imply that
the corresponding relays and consumers run in the default installation.

## Inventory purchase receipt posted v1

The [schema](../../contracts/schemas/nats-inventory-purchase-receipt-posted-v1.json) and [wire example](../../contracts/examples/nats/inventory-purchase-receipt-posted-v1.json) describe material-plan receipts. This is separate from the order receipt event above. The durable JetStream subject and exact per-tenant filter are `v1.business.<tenant-uuid>.inventory.event.purchase-receipt.posted.v1` on `NABS_BUSINESS_EVENTS_V1`. Inventory publishes and Procurement consumes with both protocol and schema compatibility ranges `[1.0.0, 1.0.0]` (inclusive); only the scope token varies between authorized tenants. Use the required protocol headers with matching envelope values, exact owner domain/source `inventory`/`nabs.inventory` and verified tenant/organization authorization. Organization is not a subject token. A source string, actor ID or broker deduplication key is not authority; trust the scoped Inventory publication principal and independently enforce the allowed organization and exact issued-line ownership on consumption.

One fact attests to committed physical receipt **and full allocation** to the linked waiting plan row. The transaction assigns a contiguous per-line `receiptSequence` starting at 1 (plan and both purchase IDs in the verified scope) and persists a fresh `messageId` distinct from the command's `receiptId`. This explicit HTTP receipt starts a new root: `correlationId` equals `messageId` and no `causationId` or causation header is set. Link to the plan and immutable order/line via payload IDs, not by inventing a parent event. Timestamp is the Inventory posting instant in UTC; actor is the verified receiver. Payload is the allowlisted IDs, pinned article number/revision, `EA`, positive whole pieces and line sequence only. No price, supplier, approval details, approval IDs, warehouse, Sales IDs, balances or internal audit. Keep the body within 7 KiB for the broker's 8 KiB message bound. Relay only a committed outbox entry; retry the same message ID as `Nats-Msg-Id` and mark publication only on broker acknowledgement. Operator replay preserves the original subject, envelope, scope and identities; only the broker deduplication key changes to the protocol's `replay-<positive-original-stream-sequence>-<uuid>` form.

The Procurement consumer verifies the wire contract and loads the scoped issued batch by `planId`, then checks the exact nested order/line pair, article number/revision, unit and ordered limit. Atomically persist a scoped inbox with the projection effect or durably stage a valid out-of-order fact before ACK; advance only a contiguous prefix. A repeat of the same scoped message and content is a no-op, including replay outside the broker deduplication window. Independently enforce uniqueness by scoped receipt ID and by scoped plan/purchase order/line/sequence. Changed content under an existing message ID, reuse of a receipt ID or sequence under a new message ID, or facts exceeding the line limit must not advance the balance. Persist a minimal quarantine reference before terminal delivery handling; retry transient failures with bounded backoff. A known gap or unresolved conflict on a verified line makes its projected status unknown until an authorized reconciliation; invalid or foreign messages must not change legitimate projections. Broker delivery or an ACK is not evidence of a new stock movement.

## Manufacturing production run completion recorded v1

The [schema](../../contracts/schemas/nats-manufacturing-production-run-completion-recorded-v1.json) and [wire example](../../contracts/examples/nats/manufacturing-production-run-completion-recorded-v1.json) describe the production completion event: `v1.business.<tenant-uuid>.manufacturing.event.production-run.completion-recorded.v1` on `NABS_BUSINESS_EVENTS_V1`. Manufacturing and Inventory exchange this fact using exact protocol and schema `[1.0.0, 1.0.0]` and the matching header and envelope values. Enforce the exact tenant filter and expected organization. The event is an authorized owner's attestation of accepted actuals, **not** authorization from a source string, browser or actor field. Runtime activation needs review of the exact publishing principal/subject and consuming grant; no broker roles are provisioned by this contract.

Manufacturing must save the command outcome and outbox envelope atomically. Assign a fresh `messageId` distinct from `completionId` and `runId`, start a new correlation with that message ID, and omit causation because no release fact is emitted. Link the run, plan and exact Sales line using payload IDs. The UTC timestamp is when the measurements were recorded; `actor` is the verified completing actor. The allowlisted payload carries the run pin, whole positive measured quantities and 1–32 unique direct inputs in canonical article number/revision order. No prices, warehouse selection, free balances, operator overrides or claims of posting. The body limit is 7 KiB. Only publish persisted bytes with the original message ID; advance the outbox after acknowledgment. Replay preserves the original subject, envelope, actor and IDs.

Before any physical movement, Inventory independently checks the scoped saved order/line, plan, run pin, exact local input requirements and held inputs, and derives the output destination itself. Missing or unverified holds must not produce stock. The inbox, bounded ledger writes and parent or Sales allocation must commit atomically before ACK. Check both the scoped message identity and the business keys (completion ID and scoped plan/run); exact replays do not move stock twice, and changed or contradictory facts must not advance any hold. Handle transient unavailable evidence with bounded retries, record safe quarantine references for definite invalid/conflicting input, and preserve original posting and diagnostics records. No Inventory result or completion of physical posting is inferred from delivery.

## Inventory production run stock posted v1

The [schema](../../contracts/schemas/nats-inventory-production-run-stock-posted-v1.json) and [wire example](../../contracts/examples/nats/inventory-production-run-stock-posted-v1.json) provide separate committed stock evidence for the synthetic run. Use `v1.business.<tenant-uuid>.inventory.event.production-run.stock-posted.v1` on `NABS_BUSINESS_EVENTS_V1` with exact protocol and schema `[1.0.0, 1.0.0]`. Validate the matching headers, scope and exact `nabs.inventory` source, and require a reviewed Inventory publisher principal restricted to the authorized tenant subject. This contract does not provision broker grants or activate a consumer.

Assign a fresh message ID and a distinct Inventory `postingId` in the same commit as the inbox, ledger and output allocation. Propagate the accepted completion's correlation ID and use its message ID, not a business ID, as causation. Use Inventory's UTC posting instant; carry the verified completing actor only for attribution, not as the publisher identity or a grant. The output pin, `EA`, positive output pieces and scope-bound plan/order/line/run/completion IDs match the committed posting. Inventory derives one destination: the pinned `parent-run` assembly in the same plan, or the exact `sales-line` for final output. All pieces are held for that destination; there is no free-stock, ship or customer acknowledgment branch. Keep the body within 7 KiB. No warehouse ID, internal ledger shape, pricing, unrelated holds or mutable balance appears in the fact.

The Inventory outbox advances only after broker acknowledgment of the original immutable bytes. An authorized consumer must match the exact scope, owner, causal completion and pinned posting boundaries before advancing its observation. Deduplicate the original message and scoped posting/run keys; replay preserves the proof of the original allocation rather than claiming it is still held. Changed facts or mismatched parents do not advance downstream state. Unavailable or missing evidence does not establish posting failure or zero stock, and cannot authorize dispatch. There is no terminal rejection, reallocation or repair command in this contract.
