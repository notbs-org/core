# Sales quotation v1

A seller drafts an offer with up to 50 lines in EUR, by hand or from an internal calculation, issues it, prints it as PDF, records the
customer's decision and converts an accepted offer into a confirmed Sales order with all its lines. An issued offer changes through a new version. Other currencies and partial acceptance are not supported;
unsupported input is rejected.

## HTTP

Under `/v1/sales/quotations` ([openapi/sales-v1.yaml](openapi/sales-v1.yaml)):

| Operation | Grant | Body → result |
|---|---|---|
| `POST` (collection) | `sales.quotation.draft.write` | `{id, offer}` → `201`; exact retry → `200` |
| `GET`, `GET /{id}` | `sales.quotation.read` | page (`limit` 1–50, `after`) or quotation |
| `PUT /{id}` | `sales.quotation.draft.write` | `{expected_revision, offer}` → `200` |
| `PUT /{id}/heading` | `sales.quotation.draft.write` | `{expected_revision, customer_id?, subject?}` → `200`; everything else in the draft stays |
| `POST /{id}/issue` | `sales.quotation.issue` | `{expected_revision, valid_until}` → `200` |
| `POST /{id}/accept`, `/decline` | `sales.quotation.record-decision` | `{expected_revision}` → `200`; same decision retried → `200` |
| `GET /v1/sales/quotation-line-texts?sku=` | `sales.quotation.read` | the last texts lines of this article had, at most 10 |
| `GET /{id}/pdf` | `sales.quotation.read` | `application/pdf` of an issued quotation |
| `GET /{id}/versions`, `/versions/{n}`, `/versions/{n}/pdf` | `sales.quotation.read` | every version, one with what it changed for the customer, its document |
| `POST /{id}/versions`, `/draft-version/discard` | `sales.quotation.draft.write` | `{expected_revision}` → the next version as a copy (`201`), or without it (`200`) |
| `GET /v1/sales/calculations` | `sales.calculation.read` | the calculations with price, margin and status; `offset`, `limit`, `text`, `status`, `without_customer`, `sort` |
| `POST /v1/sales/calculations` | `sales.calculation.read` + `.write` + `sales.quotation.draft.write` | a calculation with its new quotation, also without a customer |
| `POST /v1/sales/calculations/{id}/discard` | `sales.calculation.read` + `.write` + `sales.quotation.draft.write` | deletes both while never issued → `204` |
| `GET /{id}/calculation` and `/price-changes`, `/changes`, `/suggestions`, `/pdf` | `sales.calculation.read` | the internal calculation; see below |
| `PUT /{id}/calculation`, `POST /{id}/calculation/recalculate` | `sales.calculation.write` | computed and saved |
| `POST /{id}/calculation/offer` | `sales.calculation.read` + `sales.quotation.draft.write` | writes packages, texts and prices into the draft |
| `POST /{id}/calculation/copy` | `sales.calculation.read` + `.write` + `sales.quotation.draft.write` | a new quotation with a copy of the calculation |
| `POST /{id}/conversion` | `sales.quotation.convert` + `sales.order.draft.create` + `sales.order.confirm` | `{expected_revision, command_id, order_id?, delivery_date?}` → `201`; exact retry → `200` |

`offer` is `customer_id`, `lines` (up to 50; at least one to issue it), an optional document `discount_percent`
and an optional `subject`. A draft may leave `customer_id` out until it is issued; then the `subject` is
required and names it, and `customer` is absent from every response. A customer
may also be new, with a name and a number only; issuing needs the address
(`422` `sales-customer-address-missing`). Each line has:

- `sku` and, for a Manufacturing product, `product_revision`; without one it names a Master Data
  article.
- `title`, optional: replaces the article's name. A free line has no `sku`, but a `title`, its own
  `unit_price` and `H` or `LS`; it is delivered and billed like a service article.
- `quantity`: whole `EA` from 1 to 1000000 for goods (`{"value": "3", "unit": "EA"}`); for a service
  article hours (`H`, up to 1000 with at most two decimals, e.g. `"1.5"`) or whole flat rates (`LS`).
- `unit_price`, optional: EUR per whole `EA`, `H` or `LS`, e.g. per 100 EA. Omitted, the catalog
  price is used; an article without a sales price needs it (`422` `sales-line-price-missing`).
- `discount_percent`, optional: `"0"`–`"100"`, at most two fractional digits.
- `text`, optional: what the line covers, up to 2000 characters of a small Markdown subset
  (paragraphs, bold, italic, lists; no HTML, links or images). Copied to the order and its
  invoices and printed under the article name. Pages of quotations leave the texts out.

Drafting also needs read access
to that customer and the products. Responses carry `customer`, `lines` (with `net` each),
`currency`, `subtotal`, an optional `discount {percent, amount}` and `total`; the rounding rule is in
the OpenAPI `QuotationOffer` description. See
[examples/sales/quotation-multi-line-v1.json](examples/sales/quotation-multi-line-v1.json).
Quotations saved with one line before this shape read as a one-line offer.

## Prices incl. VAT

A company sells net or, like a shop, at prices incl. VAT (`prices_include_vat` in the Master Data
company profile). A quotation or an order without one takes the switch when it is created and keeps it;
the order keeps its quotation's. With `prices_include_vat` on the offer every price, line amount,
discount and total includes VAT by the same arithmetic, and `net_total` is the total without VAT for
figures. The invoice takes the VAT out once per rate, so the customer pays exactly the sum of the line
amounts: one book at 14.90 with 7 % is 13.93 net, 0.97 VAT, 14.90 in total.

- Creating a quotation or an order needs `master-data.company-profile.read`.
- A line without its own price is refused when the company switched after the document was created
  (`422` `sales-line-price-basis`).
- A calculation is net; writing it into a quotation with prices incl. VAT is refused (`422`
  `sales-calculation-gross-prices`).

## Lifecycle

- A draft can be estimated before its customer is settled. Issuing it without one is refused
  (`422` `sales-quotation-customer-missing`); the next version of an issued quotation keeps its customer.
- `draft` (editable, fresh snapshots on each edit) → `issued` (frozen; gets a `SQ-00000001`-style
  number from its own series and records issuer and time) → `accepted` or `declined` (terminal).
- An undecided issued offer reads as `expired` from `valid_until` on (exclusive; computed on read,
  no background job). Expired and declined offers cannot be converted.
- To change an issued offer, start its next version: a copy that is edited while the issued one stays
  valid. Issuing it keeps the number, freezes it with its calculation and replaces the version before,
  which stays readable with its PDF. Only the version issued last can be accepted and converted;
  accepting it drops an unissued next version.
- An offer is valid through a whole day, `valid_through`, which the PDF and every screen show.
  `valid_until` is the moment that day ends in the time zone of the company. A moment given at issue
  is extended to the end of the day it falls on, never shortened.
- The PDF is stored when a version is issued and those bytes are served from then on; drafts have
  none. It is not stored in Documents.
- Accept and decline after `valid_until` are rejected with `422`.
- Conversion creates the confirmed Sales order from the accepted snapshot (every line with
  quantity, price, line discount, text and net, the document discount and the totals; lines get
  new IDs), an optional `delivery_date` (`YYYY-MM-DD`, not in the past, else `422`) and
  `source_quotation {id, quotation_number, accepted_revision}`, in one transaction with the
  quotation update. The order gets its number and publishes its confirmation event, which lists
  the goods lines only. It can be changed or cancelled until something ships or a service is
  invoiced (see the OpenAPI order operations and
  [examples/sales/order-change-v1.json](examples/sales/order-change-v1.json)).
- Service lines need no stock, purchase or delivery note. Someone marks them done on the order; from
  then on an invoice can bill them, alone or together with delivery notes.

## Calculation

Internal, with grants of its own. No other read, event, document or assistant tool shows it or says that
it exists, and issuing a version freezes its calculation with it. Packages (the customer's lines) hold
cost lines: `material` (an article or a bill of materials, released or draft), `labour` (a service
article: purchase price = cost rate, sales price = charge rate) and `other` (an amount). Prices are taken
when a line is saved; every rate can be overridden. Changed prices are only a notice until somebody
recalculates. All amounts are exact cents:

1. Line = quantity × rate, rounded once, half-up; material at cost, labour at its charge rate.
2. Material markup = percent of all material, split over the packages by material.
3. `shared` costs of the whole project (with their markup) are split by the hours in the packages, or by
   value. Without any hours the value decides; without any value every package gets the same.
4. Reserve = percent of the subtotal, split by the subtotals.
5. Each package price is rounded to the nearest `rounding_step` (half-up, at least one step; 0 keeps the cents).

Splits use the largest remainder, so parts always add up to their total. A line without a cost hides the
margin; a line without a price or quantity keeps the offer from being written (`gaps`). See
[examples/sales/calculation-v1.json](examples/sales/calculation-v1.json).

A calculation always belongs to one quotation. Started on its own or as a copy, the quotation is
`calculation_only` until an offer is written from it (or lines are saved): quotation lists leave it out,
and to a caller without `sales.calculation.read` it does not exist (`404`).

## Errors

`400` malformed, `401` identity, `403` grant, `404` not in scope, `409` stale revision, wrong state
or reused ID, `413`/`415` body (128 KiB), `422` invalid offer or `valid_until`, expired offer, or a
delivery date in the past, `503` dependency unavailable. All errors are
`application/problem+json`.
After an uncertain response, reload before acting again (or retry a conversion with the same
command).
