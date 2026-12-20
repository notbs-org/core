# Sales order numbers and directory

## Numbers

Sales assigns `SO-00000001`, `SO-00000002`, ... when an order is confirmed: one series per tenant
and organization, shared by single-line and partial-delivery orders. At least eight digits, never
reset or reused; gaps are allowed (not a fiscal series). The counter, confirmation and outbox entry
commit together. Drafts and orders confirmed before numbering existed have `order_number: null`.
Single-line confirmation returns the number in the `Sales-Order-Number` header (also on replay).
The UUID remains the identity for commands and events.

## Directory

`GET /v1/sales/order-directory/combined` ([openapi/sales-v1.yaml](openapi/sales-v1.yaml),
`searchCombinedSalesOrderDirectory`), grant `sales.order.read`:

- `?order_number=SO-00000042` – exact match; 0 or 1 rows, `409 ambiguous_order_number` if several.
- Otherwise list with at most one filter (`order_id`, `customer_id`, `customer_code`, `sku`),
  `limit` 1–50 (default 25), and `after` = the previous `next_after` (opaque cursor).
- Late orders come first on every list: confirmed, past their delivery date and goods still to
  ship (`late: true`), earliest delivery date first; then all other orders by ID. Paging keeps
  that order.
- Rows have `kind` (`legacy` or `partial-delivery`), `order_number`, `order` and `late`. A legacy
  `order` carries `billed_shipment_ids`, so invoicing needs no further read. Use `(kind, order.id)`
  as identity; open them by number at `/v1/sales/orders/by-number/{number}` and
  `/v1/sales/partial-orders/by-number/{number}`.

The directory searches Sales' own snapshots only and says nothing about stock or delivery.
Back up the counter collection together with orders and the outbox.
