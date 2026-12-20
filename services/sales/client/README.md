# nabs-sales

Transport-independent client for the Sales HTTP v1 API: orders (draft, confirm, read), the order
directory, quotations (create, issue, decide, convert into a confirmed order) and partial-delivery
orders. Pieces and EUR amounts stay exact wire strings.

```rust
use nabs_sales::{AsyncClient, AsyncScopedTransport};

let sales = AsyncClient::with_transport(AsyncScopedTransport::new(
    scope,
    |scope, request, cap| peer.send(&bearer, scope, request, cap, &[200, 409]),
));
let order = sales.order(order_id).await?;
```

The blocking `Client::new(scope, send)` covers drafts, confirmation, the original directory and
quotations. No feature flags.

## Behavior

- Each call invokes the adapter once; there are no automatic retries. Writes take caller-generated
  IDs so an uncertain result can be replayed deliberately with the identical command.
- After a timeout or unusable write response, read the current state before acting again.
- `409` responses are typed: `Error::AmbiguousOrderNumber` or a revision conflict on quotations
  (reload and show current owner data).
- Responses are size-capped (`ORDER_READ_MAX_BYTES`); async routes require `application/json` and `Cache-Control: no-store`.
- `Sales-Order-Number` header occurrences are kept in `SalesResponse::order_number_headers`.
- Scope headers grant nothing; Sales authorizes every call. Directory pages are live.
