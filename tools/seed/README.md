# Synthetic seed

`seed_master_data.py` loads an invented company through the services' public APIs; `nabsctl demo-data`
runs it. Every name, address and mailbox is made up. The same profile gives the same data on every run;
dates count from the day of the run.

## The demo installation: two companies

`machine-builder-de` is the German company (Musterwerk Maschinenbau GmbH): German article names,
services, warehouse, bins and texts, mostly German-speaking partners. `machine-builder` is the English one
(Example Machine Works GmbH). Both tell the same story; `DEMO_COMPANIES` names them in the order the
platform loads them, the German one into the installation's own company.

## The bookstore

`bookstore` is a third, smaller company (Buchhandlung am Beispielplatz), loaded by
[`bookstore.py`](bookstore.py): two suppliers (a wholesaler for books and stationery, a card maker),
six customers, eight books, four stationery articles and a gift card, all of the kind `goods`. Books
belong to the class "Buch" with ISBN, author and publisher; stationery to "Schreibwaren" with colour
and brand; the gift card to no class. The one warehouse ("Laden") has five shelves (sales floor and
back room) and the opening stock lies on them. Every article has a minimum stock; a few are below it.
Its sales prices include VAT (`prices_include_vat` in the company profile), purchase prices are net; the
machine builders' prices are all net. One customer's order waits at the counter. With `--manufacturing-url` own assembly is switched off.

With Sales, Inventory and Procurement as well, a short history through the same helpers as the machine
builders' (`demo_history.py`):

- **Sales:** three customers' orders handed over from the shelves and invoiced at 7 % VAT: the reading
  club's paid, one partly paid, one open; an open quotation for a book on order.
- **Purchasing at the wholesaler:** a restock of books and stationery received onto the shelves on time;
  one received three days after its confirmed date (delivery reliability 1 of 2); the books below their
  minimum ordered and confirmed; one overdue (confirmed five days ago); one partly received.
- **Supplier invoices:** the wholesaler's e-invoices for the two received orders, books at 7 % and
  stationery at 19 %: the restock matched and paid, the late one with a book dearer than ordered, to check.

So the customer file shows revenue, open items and a timeline, and the wholesaler's file an overdue
purchase order. As for the machine builders, records carry the day of the run; only the dates the commands
take (confirmed delivery dates, payment and due dates) lie in the past or future, so no customer
invoice is overdue yet.

## The IT service provider

`it-services` is a fourth, small company (Falkenwerk IT Services), loaded by [`it_services.py`](it_services.py):
seven services, sold by the hour (`H`) or at a flat rate (`LS`), net prices, six customers and a hosting provider.
It has no goods, no stock and no bills of materials. With `--manufacturing-url` own assembly is switched off, with
`--registry-url` working time and the bank statement are switched on and the warehouse off. Its short history:

- **Fixed price:** a website sold through a quotation with its calculation (16 hours planned), in work, with 18.5
  hours recorded, so the order's costs show the difference.
- **By the hour:** consulting done, recorded and not billed yet; the development on the same order goes on.
- **Invoices:** a workshop done and paid; remote support due on the day of the run, so overdue from the next day
  (customer invoices cannot be back-dated); the hosting provider's invoice, approved and ten days overdue.
- **Recurring invoices:** managed hosting, billed for this month, and website care, due.
- **Its own project:** an internal order for a customer portal, with hours and never billed.
- **Quotations:** one open.

## What each machine-builder company contains

With Master Data only: the company profile, 56 customers, 26 suppliers and 4 partners that are both,
40 machines, 160 spare parts, 400 bought-in parts and 3 services, each with sales and purchase price and,
for parts, a preferred supplier; six spare parts also have quantity breaks on both prices. With Inventory:
opening stock in one warehouse. With Sales: two open quotations.

With Procurement as well (`demo_history.py`):

- **Structure** (`demo_structure.py`): articles kept in metres, kilograms and litres, and screws bought in
  boxes of 100; nine classes (motors, sensors, cylinders, valves, gearboxes, linear guides, screws, cables,
  power supplies) with power, voltage, size, length and the like filled in; a valve
  phased out with its preferred successor, a blocked contactor, the first machine version kept only for
  spare parts. With `--manufacturing-url`: the first machine's four-level bill of materials (frame, drive
  unit with drive module and gearbox unit, control cabinet, safety guard, bought parts; screws and a
  sensor in several assemblies; frame, drive unit, cabinet and guard also have a preferred supplier, so
  an assembly order of the machine can buy them), revision B with the valve replaced and the frame changed, marked as
  reference, a draft revision C of the machine that the plausibility check flags (control cable missing,
  screws doubled, another valve at a different price), and a draft revision C of the frame. Two more
  families, a pick-and-place cell (MCH-1901) and a palletizer (MCH-1902), with 34 and 37 positions on four
  levels and revision A as reference; they share the control cabinet, drive module, gearbox unit, a gripper
  unit and a safety package, so where-used shows several parents. A pneumatic hose has no preferred
  supplier; the touch panel, the light curtain, the conveyor chain and a signal tower are not in stock.
  Draft B of the cell forgets the touch panel and adds the signal tower; draft B of the palletizer has
  600 screws instead of 60 and a power supply three times as dear. Draft C of the palletizer comes through
  `boms:import` with CAD revision C.1, drawing ZN-1902-000 and a new conveyor revision whose reinforced
  chain the import registers.
- **Prices:** six parts bought four times each at rising or falling prices; five articles with a changed
  sales price.
- **Stock:** six bins with stock put away; ten articles with a minimum stock, five of them below it, so the
  reorder proposal is not empty; one stock count with a difference; one spare part in stock as v1.0 and
  v1.1; one machine released as v1.1.
- **Quotations:** open (one with several lines and a price agreed by hand), two expiring within a week,
  two lost, one draft, sixteen accepted, one of them not yet turned into an order.
- **Sales orders**, twelve across the stages: just confirmed; waiting for an unconfirmed purchase; at risk
  (the supplier confirmed after the order's delivery date); waiting for an overdue purchase; blocked (a
  part without supplier); all goods received; partly shipped; shipped; invoiced in part; invoiced to
  another EU country without VAT; invoiced and partly paid; invoiced and paid. Two more for open work:
  one whose purchase order is still a draft, and one whose two machines arrive in two deliveries (the
  first received). An order from a quotation is confirmed at once. The order board suggests each next
  step this allows: order a part, send the drafted purchase order, ask the supplier to deliver earlier, chase an overdue
  purchase order, wait for goods, ship, invoice, wait for payment.
- **Purchase orders:** draft, issued and unconfirmed, confirmed, overdue, partly received (due within
  two days, so the warehouse expects it) and received; goods receipts for orders' purchase orders,
  complete and partial, show in the order files.
- **Shipments:** delivery notes; machines with serial numbers PS-<year>-0001 to 0003 as delivered units.
  The first has a retrofit entry; the other two contain a numbered drive cabinet with a numbered drive
  inside, and the second has an inspection and a drive replacement.
- **Invoices:** final and partial, 19 % and 0 % VAT; paid, partly paid (a down payment and an
  instalment) and open, due on different days (payment terms of 30 and 7 days, and due at once); one
  export run of the month's invoices. A progress invoice over 30 % of an order whose machine is not
  delivered yet, a credit note over a part of an invoice, and a shipped order of a customer with a cash
  discount (2 % within 10 days) that is ready to be billed. One invoice over remote support without an
  order, a yearly maintenance contract whose invoice is due, and a monthly software licence billed once.
- **Supplier invoices:** six synthetic e-invoices (CII and UBL) for received purchase orders: matched, with
  a higher price (a deviation), approved, disputed, paid, and approved but overdue; one export run.
- **Documents** (with `--documents-url`): drawings, an operating manual, data sheets, a catalogue of
  drives and a supplier quotation as PDFs, in the company's language; five customers' purchase orders and
  two customer drawings linked to their sales orders, so the order files show them.
- **Open work** for the task lists: sales (quotation to convert, orders at risk),
  purchasing (blocked order, unconfirmed and overdue purchase orders, supplier invoices to check or pay)
  and warehouse (goods expected within two days).

The services stamp their own times, so records carry the day of the run; only dates the commands take
(delivery dates, confirmations, payment dates, validity, the dates inside supplier e-invoices) lie in the
past or future. Customer invoices and delivery dates cannot be back-dated, so no customer invoice is
overdue and no order's delivery date has passed: the board's "remind of the invoice", "agree a new date"
and "ship late" steps and overdue customer items need real time to pass. Received mail comes only through
a mailbox (IMAP), so the seed has none.

## Something for every newer function

[`demo_functions.py`](demo_functions.py) adds to each machine builder and to the bookstore:

- **Articles:** one kept by the piece and bought in cartons (1 carton = 12 pieces), below its minimum stock, so
  the reorder proposal shows whole cartons; a service sold as a flat rate; sales texts.
- **Sales:** an open quotation and a draft with formatted line texts and a line without an article; an order
  taken without a quotation, with goods and a flat rate still to do; a calculation in each status (in work,
  offered, accepted, declined, expired; the history has an issued one), each with its own margin (a calculation is
  net, so the bookstore enters its prices incl. VAT on the quotation itself), the one in
  work without a customer and, at the machine builders, priced from a bill of materials.
- **Contacts and notes:** a customer with several contact persons and two notes, one with a reminder.
- **Possible duplicates:** an article and a customer entered twice.
- **Kanban:** a container refilled and one reported empty; at the machine builders also one reported empty at a
  point that is switched off, and a full one.
- **Document inbox** (with `--documents-url`): files not filed yet, among them an inquiry of a company that is no
  customer, for the assistant to turn into a quotation.
- **Bills of materials:** a machine (MCH-1950) with only a draft, which just the people who edit them see.

## People

The seed creates no accounts; `nabsctl demo-data --users FILE` does. For the views of different jobs:

```json
{"users": [
  {"email": "anna.admin@demo.example.com", "first_name": "Anna", "last_name": "Admin", "roles": ["administrator"], "password_file": "anna.pw"},
  {"email": "sven.vertrieb@demo.example.com", "first_name": "Sven", "last_name": "Vertrieb", "roles": ["sales"], "password_file": "sven.pw"},
  {"email": "klara.kalkulation@demo.example.com", "first_name": "Klara", "last_name": "Kalkulation", "roles": ["calculation"], "password_file": "klara.pw"},
  {"email": "petra.einkauf@demo.example.com", "first_name": "Petra", "last_name": "Einkauf", "roles": ["purchasing"], "password_file": "petra.pw"},
  {"email": "lars.lager@demo.example.com", "first_name": "Lars", "last_name": "Lager", "roles": ["warehouse"], "password_file": "lars.pw"}]}
```

Klara calculates and sees purchase prices; Sven sells and does not see them.

## Tags

Last, [`demo_tags.py`](demo_tags.py) gives each company a small tag vocabulary with colors and tags a few
records with it: the machine builders' spare parts ("Ersatzteil", "Sicherheitsteil", "Schnelldreher"),
key customers and framework suppliers, a quotation from a trade fair, urgent orders and purchase orders,
the series machines' bills of materials and a document; the bookstore's new releases, bestsellers, gift
ideas and its reading-club customers; the IT service provider's work by the hour,
at a fixed price and monthly, and its key customers.

## Pictures

Then [`demo_images.py`](demo_images.py) uploads pictures through the image API: each machine its family's
sketch, the demo assemblies and a few bought-in and spare parts of each common kind theirs, the books a cover
with title, author and publisher, and the stationery and gift card a sketch. [`draw_images.py`](draw_images.py)
draws all of them in [`images/`](images) from simple shapes and text, so they are free of photos, logos and
trademarks. Without image storage the seed goes on without pictures.
