# Purchase intent parser

`procurement::purchase_intent` turns a short buyer sentence into a quantity and an article name,
without AI. It backs `POST /v1/procurement/manual-draft-preview`.

Accepted forms (optional final period):

- `Order <quantity> new <Article name> for the machine`
- `Bestelle <quantity> neue <Article name> für die Maschine`
- `Bestell mir bitte <quantity> neue <Article name> für die Maschine`

Quantity is an integer 1–1,000,000, or `twenty` / `zwanzig`. The name goes verbatim to the exact
Master Data lookup (`findArticlesByName`, or `findArticleBySku` for structured input); several or
truncated matches require clarification. The parser does not resolve pronouns, derive quantities
from demand, or choose a machine or supplier.

Tests: `cargo test --locked -p procurement`.
