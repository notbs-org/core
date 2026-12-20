# Exact planned purchasing and fixed receipts (draft)

Draft contract for buying exactly the net shortage of a material plan in any unit (not only whole
`EA`), with fixed purchase-to-stock conversions, and posting receipts into Inventory. Not enabled in
the default runtime; parts run in test builds and rehearsals only. Value rules follow
[ADR 0009](../../docs/adr/0009-business-value-vocabulary.md).

Schemas: [Inventory v2](inventory-exact-planned-draft-v2.json),
[Procurement v3](procurement-exact-planned-draft-v3.json); synthetic cases in
[examples/exact-planned-purchasing.json](examples/exact-planned-purchasing.json), checked by
`tests/contracts/exact_planned_purchasing.py` (run via `tests/contracts/check.py`).

## Ownership and flow

1. **Inventory** saves the plan. Each net shortage (after reservations) has a stable `demandId` in
   the stock unit. Sourcing allocations (make or buy) each have an ID; their sum never exceeds the
   net shortage.
2. **Procurement** saves a draft for chosen buy allocations. Each allocation backs at most one draft
   and one issued line. The price is frozen from a selected supplier offer tier; callers never
   supply prices or totals. Terms edits create a new revision and invalidate approvals.
3. Approval uses the organization's staged budget policy in the document currency (no FX). The
   issuer must differ from the editor and every approver.
4. **Inventory** receives against the issued line: it fetches the `receiptSource` from Procurement,
   records an actor-bound lot in the frozen purchase unit, converts exactly to stock, and commits
   lot, movement, allocation, stock and outbox in one transaction. Received stock goes to the
   waiting demand, not to free stock.

## Proposed bindings

| Route | Grant |
|---|---|
| `/v1/inventory/reservations/{order_id}/{line_id}/material-plan` (+ `/procurement-handoff`) | `inventory.material-plan.send` / plan read |
| `.../demands/{demand_id}/buy-allocations` (POST), `/v1/inventory/.../allocations/{allocation_id}` (GET) | `inventory.material-plan.allocate-buy` |
| `/v3/procurement/plans/{plan_id}/purchase-drafts` (+ `/{draft_id}/terms`, `/approval`, `/issue`) | proposal terms / `procurement.approval.<stage_key>` / `procurement.purchase-order.issue` |
| `/v3/procurement/purchase-orders/{purchase_order_id}` (+ `/receipt-source`) | `procurement.purchase-order.read` / `.receipt-source.read` |
| `.../purchase-orders/{purchase_order_id}/lines/{purchase_line_id}/receipts/intent`, `/receipts` | `inventory.purchase-receipt.post` |

Status codes: `201` create, `200` edit/read/identical replay (original result), `409` stale
revision or changed intent.

Events on `NABS_BUSINESS_EVENTS_V2` (Inventory publishes, Procurement consumes; protocol `1.0.0`,
schema `2.0.0`, ≤ 7 KiB):

- `v1.business.<tenant>.inventory.event.material-plan.netted.v2` – registers demand evidence only.
- `v1.business.<tenant>.inventory.event.purchase-receipt.posted.v2` – posted receipt per issued line
  with a contiguous sequence.

Workers: `inventory relay-exact-plans`, `procurement consume-exact-plans` (durable
`procurement-material-plans-v2`). Consumers deduplicate by message ID and business key, apply only
contiguous receipt sequences and ack after the local commit.

## Adoption rules

- Readers first: decode unmarked historical records as legacy (`legacy-v1`); an exact plan
  (`exact-v2`) is invisible to legacy readers (`404`, never zero).
- The planning path is chosen once per Sales line and never forked.
- Rollback stops new exact plans; admitted exact work keeps running on compatible binaries.
