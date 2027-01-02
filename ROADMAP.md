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
| 0. Foundation | Exact quantities and money, consistent errors and service boundaries; no demo code in services | done | [#633](https://github.com/notbs-org/core/issues/633) [#634](https://github.com/notbs-org/core/issues/634) |
| 1. Master data | Customers, suppliers, articles with unit and price, sold from Master Data | done | [#636](https://github.com/notbs-org/core/issues/636) [#671](https://github.com/notbs-org/core/issues/671) |
| 2. Quotation | Quotation with several lines, price basis per N units | done | [#637](https://github.com/notbs-org/core/issues/637) [#673](https://github.com/notbs-org/core/issues/673) |
| 3. Order | Convert the quotation into an order and confirm it | done | [#638](https://github.com/notbs-org/core/issues/638) |
| 4. Purchase | See what is missing for an order, create purchase orders to suppliers | done | [#639](https://github.com/notbs-org/core/issues/639) |
| 5. Goods receipt | Book incoming goods and allocate them to waiting orders | done | [#640](https://github.com/notbs-org/core/issues/640) |
| 6. Shipment | Ship complete or partial orders with serial numbers where required and a delivery note | done | [#641](https://github.com/notbs-org/core/issues/641) |
| 7. Assistant | Ask about any step and let it prepare the next action; answers from documents | done | [#642](https://github.com/notbs-org/core/issues/642) [#643](https://github.com/notbs-org/core/issues/643) [#675](https://github.com/notbs-org/core/issues/675) |
| 8. Install | Self-host the whole stack with a few commands | done, including confirmed updates | [Platform #262](https://github.com/notbs-org/platform/issues/262) |

The [Workspace](https://github.com/notbs-org/ui) covers the business process.
See [Using Not Another Business System](https://notbs.org/docs/using-nabs/) for current screens.

### Remaining work

Nothing essential is left. Invoices, also in advance, their credit notes, cash discounts and cancellation, incoming payments, supplier invoices including
received e-invoices, open items, the export to the tax advisor and proposals prepared from forwarded mail
are done. Every Goal 1 action also works without a language model. A company can switch on reading its bank
statements (CAMT.053): Sales finds the invoice of each incoming payment, and a person confirms it.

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
| 06 | Manufacturing, BOM and production | Goal 2 (done) |
| 07 | Fulfillment, shipping and delivery | ● |
| 08 | Resources, capacity and planning | Goal 7 |
| 09 | Costing, actuals and forecasting | Calculation (done), actuals: Goal 5 (done) |
| 10 | Projects, services and workforce | Goal 4 |
| 11 | Finance and controlling | |
| 12 | Quality and traceability | |
| 13 | Assets, rental and maintenance | Goal 4 |
| 14 | Documents, PLM and external integrations | BOM import, own AI programs (done) |
| 15 | Regulatory intelligence and compliance | |
| 16 | Solution designer and industry adaptation | Goal 3 (done) |

| Area | Scope | Goal 1 |
|---|---|---|
| X01 | SDK and architecture | ● |
| X02 | Platform, delivery and operations | ● |
| X03 | Workspace, UX and the assistant | ● |
| X04 | Documentation and community | |

## Next goals

The order from here:

1. **Now:** the assistant gets more reliable, and the company's own tools and test equipment get a
   simple home.
2. **Next:** goal 6, connections, with a parcel service.
3. **Beside it:** service reports on the phone, the open part of goal 4
   ([#971](https://github.com/notbs-org/core/issues/971)), and a real contract manufacturer who tries
   goal 7.

Beside this, what is there keeps getting more stable: the way from a quotation to the invoice, own
assembly, the assistant and the handbook. Fixes and simplifications always help.

Each goal is again a vertical cut a real business can use end to end, kept small and assistant-first.
New capabilities start as a published contract (API first); the UI and the assistant use the same API.

1. **Goal 2: Own assembly to order** (stages 06, 03, 08) — **done**
   ([core#854](https://github.com/notbs-org/core/pull/854), [#856](https://github.com/notbs-org/core/pull/856), [#857](https://github.com/notbs-org/core/pull/857)): the machine builder assembles machines for
   customer orders from purchased parts. Order → BOM revision → missing parts bought → goods receipt →
   **assembly order → completion** (components consumed, finished machine with serial number) →
   shipment → invoice. One end-to-end test with fixed stock numbers, partial deliveries and repeated
   submissions. When a supplier confirms a part two days late, the affected assembly and customer
   orders show one exception on Today with the reason and the next steps, with and without the
   assistant. The process bar shows two variants of the same company: trading goods and own assembly.
   Assembly is switched on per company; without BOMs nothing of it shows.
2. **Goal 3: A small bookstore** (stages 03, 16) — **done**
   ([end-to-end test](tests/integration/bookstore.py)): the test that the system is industry-neutral. Two
   people, sales floor and back room with shelves, books by ISBN with author and publisher as article
   attributes, receive, shelve, reserve for a customer, move between shelves, hand over, reorder below a
   threshold. Physical, reserved and available stock stay correct at every step. Nothing of
   manufacturing is needed or shown, and no bookstore-specific code is added to the services.
3. **Goal 5: Actual costs per order** (stage 09) — **done**: planned against actual cost and margin
   on the order. The calculation of the quotation supplies the plan; what was bought, billed and
   taken from stock for the order and the working time recorded on it and its assembly orders supply
   the rest. Nobody types anything twice, a cost that is not known is named instead of counted as
   zero, and only who may see purchase prices sees it. Working time is recorded ("I am working on
   this now", until the person says something else) where the company switches it on.
4. **Goal 4: Service and maintenance of delivered machines** (stages 10, 13) — **mostly
   done**: every delivered product has its file by serial number, which starts with its assembly, with its
   history and service cases from the report to the finished work, the hours spent on it and the spare
   parts ordered for it. Today reminds of the next maintenance, and contracts are billed with recurring
   invoices. Open: service reports on the phone.
5. **Goal 6: Connections in both directions** (stage 14): a connection is a small program of its own
   beside the system, with its own API access and only the rights it is given; no plugin code in the
   services and no store. A parcel service comes first: a booked shipment is announced, the label and
   the tracking number come back. Then design software: it brings bills of materials, which works today,
   and shows prices, costs, stock and delivery times while someone designs.
6. **Goal 7: Planning for a contract manufacturer** (stages 06, 08): where does it get tight, what
   comes next, and can we take this enquiry by that date, and who would wait for it?
   - **Done:** bills of materials take metres and kilograms, not only pieces, from purchasing and stock
     to assembly: bars and sheets are what such a company works with.
   - **Done:** the workload, with its own switch; without it nothing shows. Machine groups have hours
     per day, the hours of a job come from the calculation, and the page shows which week is too full
     and which order will not be done in time. There are no routings to maintain. On the shop floor
     the only entry is "Done".
   - **Done:** the dates know the queue. Every machine group takes first what is due first, so an order
     that waits behind others shows as too late. Nothing is stored or moved.
   - **Done:** a machine that stands still is reported with one entry; its hours are missing until it runs.
   - **Done:** trying out: move orders and quotations between the weeks, add hours, compare three ways
     and take one over. Nothing is saved before.
   - **Done:** "Can we do this?" on a quotation shows three ways: at the end of the queue, by the wished date
     with the orders that would then be late, or with overtime. An enquiry kept in view blocks
     nothing and expires by itself.
   - **Done:** public holidays and company holidays are set once for the whole company.
   - **Done:** a company names its shifts once and a machine group says on which days it works in which.
     Its hours follow from that, a standstill at night costs nothing, and trying out offers the next shift.
   - Left out: plans to the minute, charts over all machines, who works in which shift, plans per person
     and an optimiser.

**Requested: tools and test equipment** (stage 13). A company sees where a drill, a torque wrench or a
fixture is, who has it and when it has to be inspected next. A tool is an article with a serial number,
so its product file, photos, certificates and scanning are there already. What is missing is small: hand it
out and take it back in one step, and a reminder on Today before the inspection is due, the same one a
delivered machine gets for its maintenance. What wears out, such as inserts and drill bits, stays a normal
article with a minimum stock. Left out: tool life, presetting data, NC programs and booking a tool for a job.

Later, when a real business needs it: quality and complaints (stage 12), batches and recalls (stages
03, 12), customs clearance (stage 07), Machinery Regulation hints in the
assistant (stage 15, possibly earlier as a small slice because the regulation applies from 2027-01-20),
and further integrations and localisation (stage 14); larger manufacturing with routings
(stages 06, 08).

## How we decide

The goal above decides priority. Propose changes in
[discussions](https://github.com/notbs-org/core/discussions) or as an issue.
