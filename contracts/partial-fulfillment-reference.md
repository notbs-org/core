# Partial fulfillment

A Sales operator confirms an order with partial delivery allowed; Inventory shows per line what has
shipped, what is held and what is waiting for stock. Quantities are whole `EA`, prices EUR.

## Owners

- **Sales** – `/v1/sales/partial-orders` ([openapi/sales-v1.yaml](openapi/sales-v1.yaml)).
  Confirmation freezes 2–8 lines, assigns a number from the normal Sales order series and emits one
  `sales.event.order.confirmed.v1` per line. `GET /v1/sales/partial-orders/by-number/{SO-…}` reads a
  confirmed one by its number.
- **Inventory** – `/v1/inventory/order-admissions/{order_id}/{line_id}/fulfillment`
  ([openapi/inventory-v1.yaml](openapi/inventory-v1.yaml)). Admission verifies the line with Sales
  using the caller's bearer. An explicit allocation adds free stock up to the remaining demand; an
  explicit dispatch consumes only that line's held stock.
- **Replenishment** – an Inventory stock transfer or receipt. Receiving does not assign stock to a
  waiting line; the operator allocates and then dispatches.

## Rules

- Per line, always: `ordered = shipped + held + backordered`.
- Bin changes, the updated line and the command journal commit in one Inventory transaction.
  Commands carry a command ID, the expected fulfillment revision and the warehouse revision. An
  exact replay by the same actor returns the saved outcome (within seven days); a changed intent
  conflicts.
- A line claimed by the legacy reservation worker or a terminal settlement cannot be fulfilled here,
  so keep the automatic reservation worker off this scope.
- Each dispatch is an immutable posting. Cancellation, returns and ship-complete are out of scope.

## Test

`tests/integration/partial_fulfillment.py` (Compose, with
`tests/integration/compose.order-admission.yaml`): 6 + 3 EA in stock, dispatch 6, receive 4,
allocate and dispatch the rest; checks balances, replays, restarts and scope denials.
