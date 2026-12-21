# ADR 0009: Canonical business values and owner adoption

**Status:** accepted for WP1 ([#354]) by the [maintainer on 2026-12-08][approval].
This record preserves the original decision and its amendment.

**Amendment:** [#367] records the [maintainer's 2026-12-08 direction][amendment-input].
The [amendment below](#amendment--versioned-rounding-and-invoice-tax-evidence)
supersedes the original default for new calculations and refines unit,
business-date and tax evidence. The original decision and its examples are
retained for historical interpretation.

## Context

A buyer, receiver or seller needs to tell what was agreed, what was measured,
and what was posted, and get the same answer after a retry or rule change.
[#345] §8 already calls for exact decimal quantities with explicit units in
the next affected majors. The decisions below apply to [#42]
and [#56]; they build on [SDK #99], the [merged SDK PR #100]
and its [pinned decision brief].

### Implementation

The backend [pins](../../Cargo.toml) the [shared values library](https://github.com/notbs-org/sdk/tree/main/crates/nabs-values).
New [Sales amounts](../../services/sales/src/domain/offer.rs) and
[purchase order lines](../../services/procurement/src/order_purchasing.rs) use
commercial rounding (half-up). Saved amounts are not recalculated.
The original decision below explains older records.

## Decision

- **Quantity** `{value, unit}` uses a plain base-10 string and an explicit
  configurable unit code resolved in the owner's verified scope. Allow at
  most 18 integer and 6 fractional digits, with stricter contextual limits
  by unit and operation (e.g. `EA` 0, `KG` up to 3). Use canonical quantities
  (e.g. `0.125`, `1`, `0`), dropping insignificant zeros and disallowing
  negative zero; preserve raw measurement precision separately. Reject JSON
  numbers, exponents, locale separators, excess scale and overflow. Orders,
  receipts and price bases require positive quantities; zero can express an
  empty balance, and signed deltas are allowed only by a contract that
  defines them. A uniform scale alone cannot distinguish discrete counts
  from measurements.
- **Unit roles and evidence.** For stocked Articles, Master Data owns the
  revisioned stock unit, allowed purchase/sales units and contextual fixed
  ratios; default both trade units to the stock unit unless configured.
  Sales and Procurement freeze the agreed quantity/unit and applicable fixed
  ratio (direction, operands, rule ID and revision) at confirmation/issue.
  Inventory owns the accepted stock quantity and freezes the conversion
  evidence with the posting. A measured receipt retains ordered or nominal
  quantity as a separate fact, actual source and accepted stock quantities,
  observation source/time and applicable method or rule revision. It does
  not silently change the agreed purchase quantity or price basis. A single
  Article unit would work for all-`EA` lines but lose pack or measurement
  evidence. Require exact representation at the stock scale initially;
  missing, incompatible or nonrepresentable conversions block posting.
  Before enabling quantization, document the residual rule and how the
  applied rule and residual are recorded.
- **Money and UnitPrice.** `Money {amount, currency}` is an exact decimal
  string at the supported ISO 4217 currency's minor-unit scale. Use one
  currency per document; the initial operational set for adoption is EUR,
  USD, CHF, GBP and CNY (all 2 places). Use `123` JPY (0 places) and `1.234`
  KWD (3) as conformance examples. Reject mixed currencies; FX and accounting
  are out of scope. `UnitPrice {amount, currency, per: Quantity}` has an
  independent scale of up to 6 fractional digits. The basis can be any
  representable positive quantity in a compatible unit (e.g. `100 EA` or
  `0.5 KG`). The same 18 integer digit ceiling applies to monetary amounts
  and prices, with checked calculations and tighter owner limits where
  needed. An implicit per-one basis or minor-unit-only prices would lose
  valid supplier terms.
- **Rounding.** Convert into the price unit using the frozen terms, then
  compute `quantity × price amount / basis value` exactly (use a ratio if
  division does not terminate). Round once per priced net line at currency
  scale using a configurable, versioned owner policy; originally default to half-even
  for both charges and credits. Sum those posted amounts with no second
  rounding. Freeze the operands, applied policy and version, and result.
  Document-level rounding would retain more aggregate precision, but would
  need an explicit rule for allocating the difference to lines.
- **BusinessDate** `{date, timeZone}` is an ISO calendar date plus the
  posting organization's applicable IANA business zone. The owner derives
  the default from the posting instant in that zone and freezes the pair
  alongside separate UTC `recordedAt`. A physical acceptance instant and
  requested delivery date remain separate where captured. Permit backdating
  only under an explicit owner policy, with authorization and a known open
  period. Deny when permission or period status is unknown. Legacy unknowns
  remain unknown. An instant plus today's zone would let a settings change
  move an old posting to another day.
- **Tax extension.** In future priced documents, retain the calculated line
  net amount and allow an opaque extension-owned tax category reference and
  optional tax rate and amount. A supplied rate or category alone does not
  establish a determined tax amount.
  Document net, tax and gross totals must distinguish undetermined tax/gross
  (explicit null where offered) from determined zero. Freeze determined
  results with their inputs when issued. Deferring all tax inputs would
  leave less evidence on immutable documents; this extension implies no tax
  engine, jurisdictional rules, invoicing or accounting.

### Review cases (synthetic)

- **Manufacturing:** a BOM calls for `0.125 KG` per `EA`; a run of `8 EA`
  needs exactly `1 KG`. `0.5 EA` for a discrete part fails.
- **Trade:** `2 CASE` at the issued `12 EA / CASE` posts `24 EA`. Changing
  the pack to 10 only affects future terms. No other Article inherits that
  ratio. EUR `0.0045 / EA` equals EUR `0.45 / 100 EA`: two lines of `3 EA`
  post EUR `0.02` with line rounding versus `0.03` on the exact document
  sum. At a midpoint, `±0.025` rounds to `±0.02` EUR with half-even.
- **Timber:** `820.5 KG` at receiving may yield `1.375 M3` accepted on one
  lot and `1.260 M3` on another. Keep the lot's measurement and moisture
  evidence; neither a global mass-to-volume factor nor a fresh lookup on
  replay establishes what was accepted. In food trade, two nominal `10 KG`
  cases might weigh `19.8 KG` net for stock; preserve both the ordered cases
  and the accepted weight.
- **Services:** bill `2.5 H` at EUR `120.00 / H` for EUR `300.00` net.
  Services need no stock unit or warehouse. With unresolved tax, gross
  remains undetermined.
  A New York posting at `2026-03-01T00:30:00Z` is February 28 there, even
  after a later zone change to Berlin.

## Ownership

Services own policy, conversion, validation and stored history. Sharing decimal
arithmetic does not give one service authority to change another's records.

## Amendment — versioned rounding and invoice tax evidence

### Exact values and new calculations

- Keep up to six fractional digits for internal quantities and unit prices.
  Keep intermediate arithmetic exact, including nonterminating ratios.
  Use one transaction currency per document, default EUR, and retain EUR,
  USD, CHF, GBP and CNY support. Accounting-currency reporting and FX are
  outside this slice.
- Validate configurable unit increments in the owner's scope (for example
  `EA` = `1`, `KG`/`M`/`M3` = `0.001`, `H` = `0.01`). Start with
  Article-specific, revisioned fixed ratios; purchase and sales units
  default to the stock unit. Require an exact representable result in the
  applicable stock increment. Catch weight is later and opt-in per
  Article: distinguish count and valuation units, nominal weight and
  tolerances, and measured receipt weight used for billing. Timber keeps
  lot-specific measurement evidence; there is no global mass-to-volume
  factor. A service line does not require a stock unit or warehouse.
- For new calculations on an adopting contract, default to exact decimal
  **half-up (ties away from zero)**. Round the exact simple line net once to
  the transaction currency's minor-unit scale, then sum the posted nets
  without further rounding. Half-even remains an explicit versioned policy.
  Freeze the operands, exact result, applied policy ID, revision, mode and
  scale, and posted amount. A default change never rewrites saved values;
  reads and authorized retries return the saved snapshot. If reconstruction
  is needed, use the frozen evidence and its original policy.
- Derive the default `BusinessDate` in the posting site's configured IANA
  zone, or the posting organization's zone when no site applies. Freeze
  the date and zone with the separate UTC recording instant. Backdating
  requires an explicit grant and a known open period; deny if either is
  unknown. Keep finalized records immutable. Correct through a linked
  reversal or correction, retaining the original and the audit trail.

### Supplier quote policies

The [Procurement API][procurement] distinguishes original supplier quotes
(revision 1, half-even) from policy-versioned operations. Preserve the recorded
policy on read and check the preview when saving. See [policy selection](../../services/procurement/src/query/supplier_quote_http.rs).

### Invoice tax and export evidence

These are design constraints, not an available invoicing workflow.

An applicable invoice records the EN 16931 / UNCL5305 VAT category and
applicable rate, with exemption reason or other evidence when required by
the category and target profile. Start with the extensible category subset
`S`, `Z`, `E`, `AE`, `K`, `G`, `O`. Quote and order tax evidence is optional;
unknown tax and gross remain distinct from a determined zero. A category
or rate alone does not determine tax.

Group the invoice taxable bases by **category and rate**. The category
taxable base (BT-116) includes applicable line net amounts and document
charges and allowances assigned to that group. Apply the rate to that
base and round the category VAT amount (BT-117) according to the applicable
invoice profile and recorded policy. Sum category VAT amounts for the
document VAT total. Freeze the category/rate, base, applicable reason,
profile version, rounding evidence and results at issuance. For example,
Peppol [BR-CO-17][peppol-category-vat] requires two decimals for BT-117.

At export, map `UnitPrice.per` to the item price base quantity (BT-149).
Price precision of currency decimals plus two and quantity precision of
four decimals are export defaults only where the target profile permits.
Validate the target profile, preserve exact values where representable and
reject lossy export. For Peppol line calculations account for separately
rounded line charges and allowances under the [profile rules][peppol].
This defines invoice evidence, not a tax engine, jurisdictional rules or a
blanket compliance claim.

### Review cases (synthetic)

| Case | Expected evidence |
| --- | --- |
| EUR ties at two places | Half-up: `+1.005 → +1.01`, `−1.005 → −1.01`, `+0.025 → +0.03`, `−0.025 → −0.03`. Half-even: `±1.005 → ±1.00` and `±0.025 → ±0.02`. |
| Saved draft after policy and pack rule changes | A revision `1` draft saved at exact EUR `1.005` still reads and replays as EUR `1.00`, even if a fresh calculation with the same exact net on the adopting path gives EUR `1.01`. A saved `2 CASE × 12 EA/CASE` at EUR `0.45 / 100 EA` retains `24 EA`, exact EUR `0.108` and posted EUR `0.11` after the ratio changes to 10. |
| Standard-rate invoice | Two EUR `0.03` net lines in category `S` at `19%` give a taxable base of EUR `0.06`. The exact VAT is EUR `0.0114`, rounded to EUR `0.01` for the category, rather than EUR `0.02` from adding separately rounded line VAT. |

For planned invoicing work, see the [roadmap](../../ROADMAP.md#next-goals).

The [published APIs](../../contracts/openapi/) determine supported operations.

[#42]: https://github.com/notbs-org/core/issues/42
[#56]: https://github.com/notbs-org/core/issues/56
[#345]: https://github.com/notbs-org/core/issues/345
[#354]: https://github.com/notbs-org/core/issues/354
[#367]: https://github.com/notbs-org/core/issues/367
[approval]: https://github.com/notbs-org/core/issues/354#issuecomment-7520124079
[amendment-input]: https://github.com/notbs-org/core/issues/345#issuecomment-7528050248
[SDK #99]: https://github.com/notbs-org/sdk/issues/99
[merged SDK PR #100]: https://github.com/notbs-org/sdk/pull/100
[peppol]: https://docs.peppol.eu/poacc/billing/3.0/bis/
[peppol-category-vat]: https://docs.peppol.eu/poacc/billing/3.0/2026-Q4/rules/ubl-tc434/BR-CO-17/
[pinned decision brief]: https://github.com/notbs-org/sdk/blob/51f914f8c81d83e7eac7f96a1993a9105c1e1d11/docs/compatibility/value-vocabulary-decision-brief.md
[procurement]: ../../contracts/openapi/procurement-v1.yaml
