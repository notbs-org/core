<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://notbs.org/brand/horizontal-dark.svg">
  <img src="https://notbs.org/brand/horizontal-light.svg" alt="Not Another Business System" width="420">
</picture>

[**Live demo**](https://demo.notbs.org) · [Watch videos](https://notbs.org/en/demos/#videos) ·
[Self-host](https://notbs.org/en/docs/install/) ·
[⭐ Star on GitHub](https://github.com/notbs-org/core) · [Deutsch](https://notbs.org/)

[![A calculation becomes an offer: changing the markup changes price and margin, and the customer sees only packages, texts and prices.](https://notbs.org/readme/calculate-and-quote.gif)](https://notbs.org/en/demos/#videos)

# Not Another Business System

Not Another Business System is free, open-source business software that you run yourself.
It keeps quotations, orders, purchasing, stock, shipping and invoices together, so everyone
sees the same facts.

**For whom:** small firms in trade and manufacturing, for example a machine builder or a
wholesaler with its own warehouse.

**What it does better:**

- **One place per order.** Quotation, purchase, goods receipt, shipment and invoice of an order
  are on one page, with who did what and when.
- **One search for everything.** Type a customer, an article or an order number into one box
  and go straight to it.
- **Calculate, then quote.** Work out a price from material, hours and markup. The customer sees
  only packages, texts and prices, and changes become a new version under the same number.
- **An assistant that prepares, you decide.** Ask what is missing for an order. The assistant
  shows the facts and suggests the next step; nothing changes until a permitted person confirms.

Early development: try it with the sample data, not with your real business data yet.

Free to use and self-host, also for businesses, with no paid enterprise edition
([Apache-2.0](LICENSE)). More on the [website](https://notbs.org/en/).

| Every order on one board, with what holds it up | One page per order, with the next step |
| --- | --- |
| [![Order flow board with columns from procurement to payment](https://notbs.org/readme/order-flow.webp)](https://notbs.org/en/demos/) | [![Order file with its timeline, linked records and a date at risk](https://notbs.org/readme/order-file.webp)](https://notbs.org/en/demos/) |

## Join in

You do not need to code. Tell us how orders, stock and deliveries work in your firm, test the
demo, improve the guides or pick a first task. Start on the [join-in page](https://notbs.org/en/contribute/)
or read [Contributing](CONTRIBUTING.md) and the [roadmap](ROADMAP.md).

## For developers

This repository contains the Rust services behind the workspace. Each service checks
permissions and owns its data. The installer, `nabsctl` and the production Compose stack live in
[notbs-org/platform](https://github.com/notbs-org/platform); the browser workspace lives in
[notbs-org/ui](https://github.com/notbs-org/ui). To run the whole Workspace, use the
[installation guide](https://notbs.org/docs/install/).

### Run the backend for development

Needs Docker with Compose v2, `openssl` and Python 3. The Compose files in this repository
start the services from source for development and integration tests only.

```sh
sh scripts/init-dev.sh                    # generates .env with local secrets
python3 tests/integration/identity_fixture.py   # local test signing key and grants
docker compose up --build -d
python3 tests/integration/smoke.py --restart
```

This starts the local backend on `127.0.0.1:8080`. `docker compose down` stops it.
See the [integration scenario](tests/integration/machine_builder.py) for the
quotation-to-shipment workflow.

### Build and test

```sh
cargo build --workspace --locked
cargo test --workspace --locked
```

See [AGENTS.md](AGENTS.md) for the rules and checks, [docs/architecture.md](docs/architecture.md)
for the service boundaries and [`contracts/`](contracts) for the APIs and events.

See [Contributing](CONTRIBUTING.md) and the [roadmap](ROADMAP.md). Licensed under
[Apache-2.0](LICENSE).
