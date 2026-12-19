# Working in Not Another Business System

Not Another Business System is a free, self-hostable ERP for small businesses. Instead of menus and tables, an assistant
answers questions and prepares actions; people confirm. Read [ROADMAP.md](ROADMAP.md) for the
current goal and [docs/architecture.md](docs/architecture.md) for the boundaries.

## Current focus

One process, end to end: a small machine-building company that **buys all parts** (no own
production) and keeps **at most one small warehouse**: quotation → order → purchase → goods
receipt → shipment. Prefer work that moves this process forward. Do not start new domains,
preview slices or demo-only code paths.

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

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
python3 tests/contracts/check.py   # after changing contracts/
```

## Pull requests

Small and focused. Say what changed and how you checked it. User-visible changes get one line
`Changelog: <one plain sentence>` in the PR body; the platform's release notes collect these lines.
Do not add process documents, evidence files, run logs or per-issue docs to the repository — put
that in the PR description.
Keep READMEs short; code and tests are the documentation of behavior.

## Product principles

[Manifest](https://github.com/notbs-org/.github/blob/main/MANIFESTO.md) · [Vision](https://github.com/notbs-org/.github/blob/main/VISION.md) · [English manifesto](https://github.com/notbs-org/.github/blob/main/MANIFESTO.en.md) · [English vision](https://github.com/notbs-org/.github/blob/main/VISION.en.md)

Before adding a field or approval, trace the order from quotation to shipment. Can the owning service supply the fact once so purchasing and sales do not re-enter it? Preserve authorization, audit evidence and explicit confirmation.
