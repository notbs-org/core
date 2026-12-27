# Architecture

```mermaid
flowchart LR
  U[Person] --> UI[Angular workspace]
  UI -->|question| A[Assistant<br/>registry service]
  UI -->|commands| S
  AG[External agent] -->|same APIs| S
  A -->|scoped reads, proposals| S[Business services]
  A -.->|optional| M[Language model<br/>local or remote]
  S --> DB[(MongoDB<br/>one database per service)]
  S <-->|events| N[NATS JetStream]
  IDP[OIDC provider<br/>Keycloak] -.->|tokens| UI
```

## Services

| Service | Owns |
|---|---|
| master-data | Articles and versions, units, partners, company profile and imports |
| sales | Calculations, quotations and their versions, orders, order confirmation, dispatch, invoices |
| procurement | Purchase proposals, supplier quotes, purchase orders, supplier invoices |
| inventory | Warehouse, stock ledger, reservations, goods receipt, shipments |
| documents | Files and versions, the inbox of files not yet filed, private downloads and company mail |
| registry | Assistant: questions in natural language, proposals and notifications; users and roles |
| diagnostics | Health and logs; previews and confirmation of host agent actions |
| article-delivery | Article event relay and receipt consumer |
| manufacturing | Bills of material and production runs (not needed for the current focus) |

## The assistant

The assistant is the main way to use Not Another Business System. It turns a question ("What is missing for order 42?",
"Which purchase orders are late?") into scoped, read-only calls to the owning services and answers
with the facts it used. For changes it prepares a command; nothing is written until a permitted
person confirms it. The operator chooses a local or remote language model, or none:

- **With a model** every sentence goes to the model. It calls the tools it needs and words the
  answer; there are no phrase rules before it. It remembers what it looked up in the last turns
  and what became of the changes it prepared, so one request may take several changes: after each
  confirmation it prepares the next. The registry keeps what a model cannot be trusted with: the
  person's rights, figures (one that is in no result is named as such) and changes (only prepared).
- **Without one** a fixed set of questions, commands and searches is answered at once. This way
  also steps in, and says so, when the model is away or answered without looking anything up.

Both use the same checks and lists, so they give the same facts. Improve the assistant with better
tools and descriptions, not with more phrases.

People can also read with an AI program of their own over MCP, with their own rights. If the
company allows that too, the program prepares changes the person confirms in the Workspace. Both
are off until an administrator allows them
([ADR 0010](adr/0010-mcp-read-access.md)).

## Documents and the inbox

A document is readable to whoever may read every record it is filed to; Documents asks each
record's owner with the caller's own token. A file that belongs to no record yet (uploaded on its
own, given to the assistant in the chat, or attached to a mail to the assistant) waits in the
**inbox** of the person it came from (`GET /v1/documents/inbox`). Only that person and whoever has
`documents.inbox.manage` see it, file it to a record (the first reference moves it out) or delete
it. Its text is indexed like any other document, so the assistant can prepare an article or
partner from it; confirming files the document at the new record.

## Issued documents

What a company issues never changes: quotation versions, order confirmations, delivery notes,
invoices with their e-invoice, purchase orders and their cancellations. Sales and Procurement
store the bytes with a SHA-256 checksum in their own database (`issued_documents`), in the same
transaction that issues the record, so nothing is issued without its document and a retry finds the
one that exists. Every read, download, export and mail gets those bytes. Documents issued before
this existed were rendered once more by the first version that stores them and have been fixed
since that day. `nabsctl backup` covers them with the databases.

## Record files

Every record (customer order, purchase order, quotation, later complaints, service orders,
articles) can have a **file**: its timeline and the records linked to it. The shape is one generic
contract, [`record-timeline-v1`](../contracts/schemas/record-timeline-v1.json), served by each
owner for its own records at `GET /v1/{service}/timeline/{kind}/{id}` and read from what the
records already keep, never written twice. Entries carry their source (person, mail, supplier
confirmation, system, ...), the actor, a translatable title and links to other records. A file
that spans owners is merged by the owner of the hub record with the caller's own token (the Sales
order file reads Procurement's purchase orders, Inventory's goods receipts and Documents' mail
and linked documents); a part the caller may not read is reported
as incomplete, never guessed.

Boards use the second building block, [`record-stage-v1`](../contracts/schemas/record-stage-v1.json):
the owner places each record in a stage of the company's process (`GET /v1/{service}/board/{kind}`,
`GET /v1/{service}/stage/{kind}/{id}`) with a severity (ok, at risk, blocked) and its reasons, a
due date, progress, who took the step over and a deterministic `next_step` hint grounded in the
same facts (which part to order, which purchase order to chase). Columns come from the owner,
so adding an area means a stage list and a derivation, no new UI components.

Work for people uses the third, [`work-item-v1`](../contracts/schemas/work-item-v1.json): Registry
derives open steps (new mail, quotations to issue, orders to confirm or blocked, purchase orders
to confirm or receive, invoices to check) from the owners' lists with the caller's token
(`GET /v1/workspace/tasks`). The area (a role) owns an item; a person may take it over and absent
people's items are open again. Items are never stored: doing the step closes them.
`GET /v1/workspace/today` shows the same items from one role's viewpoint (management sees only
the exceptions, purchasing its purchase orders and confirmations, the warehouse what comes in and
goes out today), sorted by business impact; the default view follows the person's roles.

The Workspace inbox (`GET /v1/workspace/notifications`) is derived the same way: a
take-over in your area, an absent colleague's item back in the area, an order newly blocked or at
risk (Sales derives since when from the facts: the confirmation, the passed date), new
high-priority mail, your finished tax-advisor export. Each occurrence has a stable id; Registry
stores only who read or finished it. Each person switches kinds on or off (`/v1/workspace/notifications/settings`); that choice is all Registry keeps besides the read state.

## Rules

- Each service owns its invariants, database, indexes and migrations; others use only its published
  API or events.
- Tenant and organization come from the verified access token and are part of every query, unique
  index and event. Service and agent calls get the same checks as people.
- Writes and their events are committed together (transactional outbox); consumers deduplicate.
  Delivery is at least once, never assumed exactly once. No distributed transactions.
- Quantities have a unit, money has an ISO 4217 currency, both are exact decimals. Sales and purchase orders use commercial rounding (half-up);
  issued records retain their saved amounts. Business dates
  are separate from UTC timestamps.
- Wire formats: OpenAPI 3.1 and JSON Schema in [`contracts/`](../contracts), NATS subjects and
  envelope per [nats-messaging](specifications/nats-messaging.md).

Decisions are recorded in [`adr/`](adr); security assumptions in the
[threat model](architecture/threat-model.md).
