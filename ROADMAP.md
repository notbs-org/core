# Roadmap

## Goal 1: a machine builder runs their business with Not Another Business System

A small machine-building company sells machines and spare parts. It buys every part from suppliers
(no own production) and has at most one small warehouse. It can run the whole process in Not Another Business System,
mostly by talking to the assistant:

**quotation → order → purchase → goods receipt → shipment**

**No own accounting.** Not Another Business System issues invoices, checks supplier invoices against order and receipt,
and shows which invoices are open, due or paid. Bookkeeping stays with the company's tax advisor:
the system exports invoices in both directions with their documents in the advisor's import format.
It keeps no ledger, chart of accounts, postings or period close.

| Step | What the user can do | State | Issues |
|---|---|---|---|
| 0. Foundation | Exact quantities and money, consistent errors and service boundaries | in progress | [#633](https://github.com/notbs-org/core/issues/633) [#634](https://github.com/notbs-org/core/issues/634) |
| 1. Master data | Customers, suppliers, articles with unit and price, sold from Master Data | done | [#636](https://github.com/notbs-org/core/issues/636) [#671](https://github.com/notbs-org/core/issues/671) |
| 2. Quotation | Quotation with several lines, price basis per N units | done | [#637](https://github.com/notbs-org/core/issues/637) [#673](https://github.com/notbs-org/core/issues/673) |
| 3. Order | Convert the quotation into an order and confirm it | done | [#638](https://github.com/notbs-org/core/issues/638) |
| 4. Purchase | See what is missing for an order, create purchase orders to suppliers | done | [#639](https://github.com/notbs-org/core/issues/639) |
| 5. Goods receipt | Book incoming goods and allocate them to waiting orders | done | [#640](https://github.com/notbs-org/core/issues/640) |
| 6. Shipment | Ship complete or partial orders with serial numbers where required and a delivery note | done | [#641](https://github.com/notbs-org/core/issues/641) |
| 7. Assistant | Ask about any step and let it prepare the next action; answers from documents | done, documents in progress | [#642](https://github.com/notbs-org/core/issues/642) [#643](https://github.com/notbs-org/core/issues/643) [#675](https://github.com/notbs-org/core/issues/675) |
| 8. Install | Self-host the whole stack with a few commands | done, including confirmed updates | [Platform #262](https://github.com/notbs-org/platform/issues/262) |

The [Workspace](https://github.com/notbs-org/ui) covers the business process.
See [Using Not Another Business System](https://notbs.org/docs/using-nabs/) for current screens.

### Remaining work

- Invoices for delivered orders and incoming payments ([#768](https://github.com/notbs-org/core/issues/768)).
- Article versions through purchasing, stock and shipped units ([#753](https://github.com/notbs-org/core/issues/753)).
- Supplier order confirmations by mail and proposals from incoming mail ([#689](https://github.com/notbs-org/core/issues/689), [#652](https://github.com/notbs-org/core/issues/652)).
- Company profile changes prepared by the assistant ([#696](https://github.com/notbs-org/core/issues/696)).
- Every Goal 1 action without a language model ([#690](https://github.com/notbs-org/core/issues/690)).

The reference scenario for the whole goal is the end-to-end test
[tests/integration/machine_builder.py](tests/integration/machine_builder.py).
All work for this goal is in the milestone **Goal 1: Quotation to shipment** of each repository.

## Capability map

The long-term scope of Not Another Business System: 16 business stages and 4 cross-cutting areas. Each goal is a
vertical cut through this map that a real business can use end to end. Issues carry a `stage:NN`
or `area:X0N` label. ● = part of Goal 1.

| Stage | Scope | Goal 1 |
|---|---|---|
| 01 | Quantities, units, prices and currencies | ● |
| 02 | Master data, business partners, articles | ● |
| 03 | Inventory, stock and warehouse | ● |
| 04 | Sales, quotations and orders | ● |
| 05 | Procurement and suppliers | ● |
| 06 | Manufacturing, BOM and production | |
| 07 | Fulfillment, shipping and delivery | ● |
| 08 | Resources, capacity and planning | |
| 09 | Costing, actuals and forecasting | |
| 10 | Projects, services and workforce | |
| 11 | Finance and controlling | |
| 12 | Quality and traceability | |
| 13 | Assets, rental and maintenance | |
| 14 | Documents, PLM and external integrations | |
| 15 | Regulatory intelligence and compliance | |
| 16 | Solution designer and industry adaptation | |

| Area | Scope | Goal 1 |
|---|---|---|
| X01 | SDK and architecture | ● |
| X02 | Platform, delivery and operations | ● |
| X03 | Workspace, UX and the assistant | ● |
| X04 | Documentation and community | |

## Next goals

Each goal is again a vertical cut a real business can use end to end, kept small and assistant-first.

1. **Goal 2: Invoicing and incoming payments** (stages 11, 07): invoice from shipment and service lines,
   gapless numbers, cancellation as its own document, VAT per rate, open items, payments and bank
   statement import, supplier invoices checked against purchase order and receipt, export to the tax
   advisor. No own general ledger. German firms must be able to receive e-invoices since 2025.
2. **Goal 3: Own production** (stages 06, 08): one BOM with revisions, production order from sales order
   or stock, material issue, good quantity and scrap; measured quantities for a small sawmill.
3. **Goal 4: Service and maintenance of delivered machines** (stages 10, 13): installed base by serial
   number, service orders with hours and spare parts, maintenance reminders, billed through Goal 2.
4. **Goal 5: Actual costs per order** (stage 09): planned against actual cost and margin per order.

Later, when a customer needs it: quality and complaints (stage 12), Machinery Regulation hints in the
assistant (stage 15, possibly earlier as a small slice because the regulation applies from 2027-01-20),
and integrations, data export and localisation (stage 14).

## How we decide

The goal above decides priority. Propose changes in
[discussions](https://github.com/notbs-org/core/discussions) or as an issue.
