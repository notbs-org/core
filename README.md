<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://notbs.org/brand/horizontal-dark.svg">
  <img src="https://notbs.org/brand/horizontal-light.svg" alt="Not Another Business System" width="420">
</picture>

# Not Another Business System

Not Another Business System is a self-hosted, open-source ERP for small businesses. Our first use case
is a machine builder tracking orders from quotation to shipment. This repository
contains the Rust services behind the workspace. Ask the assistant what is missing
for an order, inspect the facts and confirm the next action. Each service checks
permissions and owns its data.

Early development: synthetic data only.

## Install

To run the whole Workspace, use the [installation guide](https://notbs.org/docs/install/).
The installer, `nabsctl` and the production Compose stack live in
[notbs-org/platform](https://github.com/notbs-org/platform); the browser workspace lives in
[notbs-org/ui](https://github.com/notbs-org/ui).

[Website](https://notbs.org/) · [Deutsch](https://notbs.org/de/) · [Workspace demos](https://notbs.org/demos/)

## Run the backend for development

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

## Develop

```sh
cargo build --workspace --locked
cargo test --workspace --locked
```

See [AGENTS.md](AGENTS.md) for the rules and checks, [docs/architecture.md](docs/architecture.md)
for the service boundaries and [`contracts/`](contracts) for the APIs and events.

See [Contributing](CONTRIBUTING.md) and the [roadmap](ROADMAP.md). Licensed under
[Apache-2.0](LICENSE): free to use and self-host, also for businesses, with no paid enterprise edition.
