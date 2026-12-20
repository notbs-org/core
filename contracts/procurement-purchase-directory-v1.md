# Purchase order numbers and directory

## Numbers

Issuing a purchase batch assigns `PO-00000001`, `PO-00000002`, ... (one per supplier order) per
tenant and organization: at least eight digits, never reset or reused, not a fiscal series. The
counter and batch commit together; an exact retry of the issue command returns the same numbers.
Issue responses include `Purchase-Order-Numbers`, comma-separated in the order of the
`purchase_orders` array. Orders issued before numbering existed have `purchase_order_number: null`.
Bodies, events and receipt sources keep using UUIDs.

## Directory

`GET /v1/procurement/purchase-orders` and `GET /v1/procurement/purchase-orders/{id}`
([openapi/procurement-v1.yaml](openapi/procurement-v1.yaml)), grant
`procurement.purchase-order.read`.

- Exact filters (combinable): `purchase_order_number`, `purchase_order_id`, `supplier_id`,
  `supplier_code`, `sku`. `limit` 1–25 (default 10); pass `next_cursor` as `after` and restart when
  filters change.
- Only issued orders are listed; proposals and manual drafts are not.
- Rows show the frozen supplier, quantities and EUR prices, and `plan_id` /
  `purchase_order_id` / `purchase_line_id` for the batch, supplier confirmation and receipt routes.
- Each row has `expected_date` (the latest date the lines ask for), `confirmed_date` (the latest
  date the supplier confirmed, once every line is confirmed; `null` while a confirmation is
  awaited) and `overdue` (the confirmed, else expected, date has passed), so a list can put
  exceptions first.
- Receipt facts are reported with their sequence and timestamp, or `unknown`. Do not derive
  remaining quantity or completeness from them.

Back up the issued batches and `purchase_order_sequences` together. If a number collides, issuance
fails without side effects; never reset counters to continue.
