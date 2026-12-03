# Soroban SQL Sync

[![CI](https://github.com/ExcelDsigN-tech/soroban-sql-sync/actions/workflows/ci.yml/badge.svg)](https://github.com/ExcelDsigN-tech/soroban-sql-sync/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-green.svg)](./LICENSE)

A small, self-hosted Soroban event indexer written in Rust. Point it at a Soroban RPC endpoint and a list of contract IDs, and it writes those contracts' events into your own PostgreSQL database, where you can query them with plain SQL.

> **Status: early development.** The project structure, configuration, database schema and CI are in place. Live ingestion (RPC listener and XDR decoder) is being built in [#2](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/2) and [#3](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/3), so the binary does not index events yet. See [ROADMAP.md](./ROADMAP.md).

## Why

Soroban RPC only keeps recent history. The public testnet RPC, for example, retains 120,960 ledgers (about 7 days), and `getEvents` cannot return anything older. A dApp that needs event history, analytics or a dashboard has to store events itself as they happen.

Soroban SQL Sync aims to do that one job with as little setup as possible:

- **Self-hosted.** Runs next to your own Postgres. No hosted service, no API keys beyond your RPC provider.
- **Plain SQL.** Events land in ordinary tables (`ledgers`, `contract_events`, `transaction_meta`), so any SQL client, BI tool or backend can read them.
- **Configured by environment.** A database URL, an RPC URL and a list of contract IDs.

### When to use something else

| You want | Consider |
|----------|----------|
| A managed, hosted indexer | [Mercury](https://mercurydata.app), [SubQuery](https://subquery.network) |
| Full network history for analytics | SDF's [Hubble](https://developers.stellar.org/docs/data/analytics/hubble) dataset |
| Custom pipelines over full ledger history | SDF's [Composable Data Platform](https://developers.stellar.org/docs/data/indexers/build-your-own/ingest-sdk) |
| Your own contracts' events in your own Postgres, starting now | This project |

Soroban SQL Sync indexes from the moment it starts. Backfilling events older than the RPC retention window is not supported yet.

## Stack

- Rust with the [Tokio](https://tokio.rs) async runtime
- [sqlx](https://github.com/transact-rs/sqlx) for PostgreSQL access and migrations
- [axum](https://github.com/tokio-rs/axum) for the HTTP API (planned, see [ROADMAP.md](./ROADMAP.md))

## Getting started

### Prerequisites

- Rust (latest stable)
- PostgreSQL 14+
- A Soroban RPC endpoint. `.env.example` uses SDF's public testnet RPC. For mainnet, pick a [provider](https://developers.stellar.org/docs/data/apis/rpc/providers).

### Setup

```bash
git clone https://github.com/ExcelDsigN-tech/soroban-sql-sync.git
cd soroban-sql-sync

cp .env.example .env
# Edit .env: DATABASE_URL, SOROBAN_RPC_URL, CONTRACT_IDS

createdb soroban_sql_sync
cargo run
```

`cargo run` connects to the database and applies the migrations in [`migrations/`](./migrations) automatically. To manage migrations by hand, install `sqlx-cli`:

```bash
cargo install sqlx-cli --no-default-features --features rustls,postgres
sqlx migrate run
```

The schema is documented in [migrations/README.md](./migrations/README.md).

### Checks

These are the same checks CI runs:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

## Project layout

```
src/
  main.rs        startup: config, database pool, migrations
  config.rs      environment configuration
  types.rs       shared event and API types
  ingest/        RPC listener and XDR decoder (in progress)
  storage/       database models and queries
  api/           HTTP API (in progress)
  contracts/     sample Soroban contract that emits the canonical events
migrations/      SQL migrations
docs/            event schema spec (event-schema.md)
fixtures/        sample event fixtures
```

Contracts that want their events indexed cleanly should follow the [event schema](./docs/event-schema.md).

## Contributing

Contributions are welcome.

1. Pick an open [issue](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues) and ask to be assigned before you start. If you found the issue through [Drips Wave](https://www.drips.network/wave), apply there and wait for assignment.
2. Read [CONTRIBUTING.md](./CONTRIBUTING.md) for the branch, commit and PR conventions.
3. Open a PR that references the issue with `Closes #N` and make sure CI passes.

## License

[MIT](./LICENSE)
