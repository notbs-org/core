# Working in Not Another Business System

Not Another Business System is a free, self-hostable ERP for small businesses. Instead of menus and tables, an assistant
answers questions and prepares actions; people confirm. Read [ROADMAP.md](ROADMAP.md) for the
current goal and [docs/architecture.md](docs/architecture.md) for the boundaries.

## Current focus

Goal 1 (quotation → order → purchase → goods receipt → shipment → invoice) and Goal 2 (own assembly
to order, switched on per company) work end to end. Next is **Goal 3: a small bookstore** in
[ROADMAP.md](ROADMAP.md): the test that the system is industry-neutral. Shelves, books by ISBN with
author and publisher as article attributes, reserve, hand over, reorder below a threshold. Nothing of
manufacturing shows, and no bookstore-specific code goes into the services.

## Rules that matter

- **API first.** Every capability starts as a published contract in `contracts/` and an HTTP
  endpoint of the owning service. The UI, the assistant, nabsctl and integrations are clients of
  that same API. Nothing works only in the UI or only for the assistant.
- **Keep it simple.** Before adding a check, flag, script, test lane, field or approval, ask whether
  it can be left out. Code that is not shipped gets deleted, not hidden behind a flag.
- **Services own their data.** Each service has its own database and talks to others only through
  its published HTTP API or NATS events. No cross-service DB access.
- **Scope comes from the verified token.** Tenant, organization and actor are taken from verified
  credentials, never from client input. Deny by default. Agents and the assistant go through the
  same APIs and checks as people.
- **Reads never write.** The assistant may answer and propose; any change is an explicit command
  that a permitted person confirms.
- **Exact numbers.** Quantities carry a unit, money carries a currency, both use exact decimals.
- **Durable events** use the transactional outbox; consumers are idempotent. No exactly-once assumptions.
- **No panics in request paths.** Typed errors, `problem+json` responses.
- Shared *technical* code lives in [sdk](https://github.com/notbs-org/sdk), pinned by
  Git revision in `Cargo.toml`. Business rules stay in the owning service.
- Never commit secrets or real business data. Test data is synthetic.

## Settled

These parts stay as they are. Fix and extend them, but rebuild them only when the maintainer asks for it:

- the way from quotation to invoice, for goods and own assembly
- the order file
- one version, major.minor, for an article and its bill of materials
- navigation, header and the page layout with key figures

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
python3 tests/contracts/check.py   # after changing contracts/
```

CI ([`ci.yml`](.github/workflows/ci.yml)) runs these on every pull request, plus the service
binaries against test databases and brokers, the order flow from quotation to invoice in Docker
Compose (`tests/integration`), and `cargo audit`/`cargo deny`.

## Pull requests

Small and focused. Say what changed and how you checked it. User-visible changes get one line
`Changelog: <one plain sentence>` in the PR body; the platform's release notes collect these lines.
Do not add process documents, evidence files, run logs or per-issue docs to the repository — put
that in the PR description.
Keep READMEs short; code and tests are the documentation of behavior.

## Product principles

From our [manifesto](https://github.com/notbs-org/.github/blob/main/MANIFESTO.en.md) ([Deutsch](https://github.com/notbs-org/.github/blob/main/MANIFESTO.md)):

1. **The product comes first.** What gets better for the customer if we add this step?
2. **Keep it simple.** Before automating a step, check whether it can go away.
3. **People decide.** The assistant explains its proposal; a permitted person confirms the change.
4. **Capture once, use everywhere.** A changed delivery date belongs to the purchase order and shows up where people need it.
5. **Hand over routine.** The software matches dates; people handle the exception.
6. **Ask instead of search.** Answers are traceable, and every record is reachable without AI.
7. **Start simple, grow naturally.** Three colleagues need no departments to work together.
8. **Your data is yours.** Self-host it and take it with you.

Before adding a field or approval, trace the order from quotation to shipment. Can the owning service supply the fact once so purchasing and sales do not re-enter it? Preserve authorization, audit evidence and explicit confirmation.
