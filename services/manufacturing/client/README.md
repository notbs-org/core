# nabs-manufacturing

Scoped client for the Manufacturing HTTP API: BOM directory, detail, explosion and where-used reads,
BOM draft authoring and release, standalone stock runs and measured KG runs
(including planned yield and gross requirement previews). Quantities are exact decimal strings
(`WholeEa`, `KgQuantity`).

```rust
use nabs_manufacturing::{AsyncClient, AsyncScopedTransport};

let transport = AsyncScopedTransport::with_requests(scope, |scope, request, max_bytes| {
    peer.send_scoped(&verified_bearer, scope, request, max_bytes, &[200, 201, 400, 409, 422])
});
let bom = AsyncClient::with_transport(transport);
let page = bom.directory(&filters, None).await?;
let draft = bom.create_draft(&command).await?;
let report = bom.validate_draft(&draft.summary.sku, &draft.summary.revision).await?;
```

The blocking `Client::new(scope, send)` covers BOM reads and authoring.

No feature flags. `Peer` comes from `nabs-owner-http` with `hyper-transport`.

## Behavior

- Scope headers are selectors only; Manufacturing checks grants on every call.
- Responses are capped (`MAX_RESPONSE_BYTES`; 32 KiB for measured previews) and successful JSON
  needs exactly one `application/json` header. Oversized cursors are rejected locally.
- Structured `400`/`409`/`422` problems keep the owner's `ProblemCode` and issues (e.g.
  `stale_revision`, `ambiguous_revision` with candidates). `Error` formatting omits transport detail.
- Draft edits, discard and release carry the expected version. Run writes take caller-generated
  IDs; `RunWriteOutcome` separates new from replayed replies.
- Transport failure, `503` or an unusable success reply is uncertain
  (`RunError::Uncertain`): read back before deciding. The client never retries or reads
  back automatically, and a `404` after an interrupted write does not prove it did not commit.
- Recording a run does not post stock; Inventory does that separately.
