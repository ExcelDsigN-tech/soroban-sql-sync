# Soroban SQL Sync

[![CI](https://github.com/ExcelDsigN-tech/soroban-sql-sync/actions/workflows/ci.yml/badge.svg)](https://github.com/ExcelDsigN-tech/soroban-sql-sync/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-green.svg)](./LICENSE)

A small, self-hosted Soroban event indexer written in Rust.
Point it at a Soroban RPC endpoint and a list of contract IDs, and it writes those contracts' events into your own PostgreSQL database, where you can query them with plain SQL.

> **Status: early development.** The pipeline runs end to end: the listener reads events from the RPC, decodes them, stores them in PostgreSQL without duplicates, and the REST API serves them.
> Events an older version stored as `decode_error` can be decoded again with [`redecode`](#re-decoding-stored-events). See [ROADMAP.md](./ROADMAP.md).

## Why

Soroban RPC only keeps recent history. The public testnet RPC, for example, retains 120,960 ledgers (about 7 days), and `getEvents` cannot return anything older.
A dApp that needs event history, analytics or a dashboard has to store events itself as they happen.

Soroban SQL Sync aims to do that one job with as little setup as possible:

- **Self-hosted.** Runs next to your own Postgres. No hosted service, no API keys beyond your RPC provider.
- **Plain SQL.** Events land in ordinary tables (`ledgers` and `contract_events`; `transaction_meta` is reserved and currently unused), so any SQL client, BI tool or backend can read them.
- **Configured by environment.** A database URL, an RPC URL and a list of contract IDs.

### When to use something else

| You want | Consider |
|----------|----------|
| A managed, hosted indexer | [Mercury](https://mercurydata.app), [SubQuery](https://subquery.network) |
| Full network history for analytics | SDF's [Hubble](https://developers.stellar.org/docs/data/analytics/hubble) dataset |
| Custom pipelines over full ledger history | SDF's [Composable Data Platform](https://developers.stellar.org/docs/data/indexers/build-your-own/ingest-sdk) |
| Your own contracts' events in your own Postgres, starting now | This project |

Soroban SQL Sync indexes from the moment it starts. Older events can be replayed
from Galexie ledger-close metadata with the backfill command below.

## Backfilling retained ledger data

Backfill reads ledger-close metadata straight from a
[Galexie](https://developers.stellar.org/docs/data/indexers/build-your-own/galexie)
data store, in the [SEP-54](https://github.com/stellar/stellar-protocol/blob/master/ecosystem/sep-0054.md)
layout Galexie writes. No conversion step is needed.

### Where to point `GALEXIE_DIR`

Set `GALEXIE_DIR` to the root of the store: the directory Galexie was
configured to export into, which holds `.config.json` and the partition
directories. Backfill reads from the local filesystem, so copy a store kept in
GCS or S3 down first, for example:

```bash
gcloud storage rsync --recursive gs://my-bucket/ledgers /data/galexie
# or
aws s3 sync s3://my-bucket/ledgers /data/galexie
```

Only the partitions covering the range you want to replay need to be present.

### Expected layout

```text
/data/galexie/                         <- GALEXIE_DIR
├── .config.json                       <- store manifest written by Galexie
├── FFFFFFFF--0-63999/                 <- partition: ledgers 0 to 63999
│   ├── FFFFFFFF--0.xdr.zst
│   ├── FFFFFFFE--1.xdr.zst
│   └── ...
└── FFF929FF--448000-511999/           <- partition: ledgers 448000 to 511999
    ├── FFF85EDF--500000.xdr.zst       <- ledger 500000
    └── ...
```

- Each partition directory and file name starts with `0xFFFFFFFF` minus its
  first ledger, as 8 uppercase hex digits, so newer ledgers sort first. The
  decimal ledger range follows the `--`.
- Each `.xdr.zst` file is a zstd-compressed XDR `LedgerCloseMetaBatch`. When
  Galexie is set to write more than one ledger per file, the file name carries
  the batch range, as in `FFF85EDF--500000-500063.xdr.zst`.
- The ledgers per file and files per partition are whatever the Galexie export
  used; backfill does not require particular values.

### Running it

With the same `DATABASE_URL` and `CONTRACT_IDS` used by the service, plus `GALEXIE_DIR`, run (`SOROBAN_RPC_URL`, `API_ADDR` and `CORS_ALLOWED_ORIGINS` are not needed):

```bash
GALEXIE_DIR=/data/galexie cargo run -- backfill --from 500000 --to 500100
```

`--from` and `--to` are inclusive ledger sequence numbers.

Backfill uses the same `EventRepository::store_events` path as live ingestion,
so repeating a range is safe: existing event IDs are ignored. It never writes
`sync_state`, allowing the live listener to continue from its own checkpoint.

Backfill streams the range: it decodes one Galexie file, stores its events and
moves on, so memory use does not grow with the range, apart from one file name per
partition. Each pass surveys file names once up front; if files are appended at
the tail of the range while a run is in progress, backfill automatically
resurveys the remaining `next_ledger..=to` range until no new tail files appear.
Files added behind `next_ledger` to fill an earlier gap are not picked up
retroactively—rerun `backfill --from <gap_start> --to <gap_end>` for those. Each file is
logged as it completes (`backfilled file`, with `decode_errors` and `next_ledger`). Corrupted
or unreadable `.xdr.zst` files are logged and skipped so remaining files still process, and
the final `backfill finished` summary reports total `failed_files`, total `decode_errors`, and
a per-file breakdown for any files that contained `decode_error` rows (the command fails only
if every file failed to read or a database write fails). Ledgers the
store does not have are logged as ranges. If a run stops part way, the error
names the ledger to resume at, for example `resume with --from 500064 --to
500100`. Rerun with that range. Since stored event IDs are ignored, an overlap
does no harm.

Backfilled events get the same IDs `getEvents` gives them. This covers
protocol 23 fee and refund events (`BeforeAllTxs`, `AfterTx` and `AfterAllTxs`)
and events from pre-protocol-23 `TransactionMeta` V3 ledgers.

## Re-decoding stored events

An event the decoder cannot read is stored with `event_type = 'decode_error'`,
and its original payload is kept in `data.raw_payload`. After an upgrade that
teaches the decoder new types, decode those rows again:

```bash
cargo run -- redecode                         # from source
docker compose run --rm app redecode          # with Docker Compose
```

It needs the same environment as the service (`DATABASE_URL`, `SOROBAN_RPC_URL`
and `CONTRACT_IDS`), applies pending migrations, and covers every contract in the
database. The RPC is not contacted.

The command reads the rows in batches of 500. Rows that now decode get the
`event_type`, `topics` and `data` they would have had at ingestion. Rows that
still fail are left as they are, and each one is logged with its `id` and the
reason. It ends with a count of both:

```text
redecode finished: 42 fixed, 3 still failing
```

Each batch is saved before the next is read, so an interrupted run can simply be
started again. Running it twice changes nothing the second time, and it is safe
while the service is running.

## Stack

- Rust with the [Tokio](https://tokio.rs) async runtime
- [sqlx](https://github.com/transact-rs/sqlx) for PostgreSQL access and migrations
- [axum](https://github.com/tokio-rs/axum) for the REST API

## Docker quickstart

With Docker and Docker Compose, you need neither Rust nor PostgreSQL:

```bash
git clone https://github.com/ExcelDsigN-tech/soroban-sql-sync.git
cd soroban-sql-sync

cp .env.example .env
# Edit .env: set CONTRACT_IDS to your contracts

docker compose up --build
curl http://127.0.0.1:3000/health
```

This starts PostgreSQL 17 and the indexer, which applies the migrations. The first build compiles every dependency and takes several minutes.

Published images are available from GHCR after a `v*` release tag:

```bash
docker run --rm -p 3000:3000 \
  -e DATABASE_URL=postgres://postgres:password@host.docker.internal:5432/soroban_sql_sync \
  -e SOROBAN_RPC_URL=https://soroban-testnet.stellar.org \
  -e CONTRACT_IDS=CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC \
  ghcr.io/exceldsign-tech/soroban-sql-sync:latest
```

The app reads `.env`, except for `DATABASE_URL` and `API_ADDR`, which Compose sets itself. Compose also reads these optional settings from `.env`:

| Variable | Default | Description |
|----------|---------|-------------|
| `API_PORT` | `3000` | Port on your machine for the REST API |
| `POSTGRES_PORT` | `5432` | Port on your machine for PostgreSQL; change it if 5432 is taken |
| `POSTGRES_PASSWORD` | `password` | Database password. Use only letters and digits, because it becomes part of a URL. It is applied when the database volume is first created |

Both ports are only reachable from your machine. `docker compose down` stops everything and keeps the data; `docker compose down --volumes` also deletes the database.

## Getting started

### Prerequisites

- Rust (latest stable)
- PostgreSQL 14+
- A Soroban RPC endpoint. `.env.example` uses SDF's public testnet RPC. For mainnet, pick a
  [provider](https://developers.stellar.org/docs/data/apis/rpc/providers).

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

### Configuration

Every setting is read from the environment by `src/config.rs`. [`.env.example`](./.env.example) is a ready-to-copy template; the table below says which values are required and what each one has to look like.

| Variable | Required | Default | Format | Example |
|----------|----------|---------|--------|---------|
| `DATABASE_URL` | Yes | — | PostgreSQL connection URL | `postgres://postgres:password@localhost:5432/soroban_sql_sync` |
| `SOROBAN_RPC_URL` | Yes, for the service (not for `backfill`) | — | Soroban RPC endpoint URL | `https://soroban-testnet.stellar.org` |
| `CONTRACT_IDS` | Yes | — | Comma-separated `C...` contract strkeys; whitespace is trimmed and empty entries are dropped | `CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC` |
| `API_ADDR` | No | `127.0.0.1:3000` | Socket address, `host:port` | `0.0.0.0:3000` |
| `CORS_ALLOWED_ORIGINS` | No | empty (no CORS headers) | Comma-separated browser origins, each `scheme://host[:port]` without a path, trailing slash or wildcard | `http://localhost:5173,https://dashboard.example.com` |
| `GALEXIE_DIR` | No | — | Root of a SEP-54 Galexie store (`.xdr.zst` files) | `/data/ledger-meta-store/data` |
| `POLL_INTERVAL_MS` | No | `5000` | Listener poll interval in milliseconds; must be at least 1 | `1500` |
| `RPC_BATCH_LIMIT` | No | `100` | `getEvents` page size, 1 to 10000 | `250` |
| `DATABASE_MAX_CONNECTIONS` | No | `10` | PostgreSQL pool size; must be at least 2 | `4` |
| `EVENTS_QUERY_TIMEOUT_MS` | No | `30000` | How long one `GET /events` request may wait for the database, in milliseconds, 1 to 600000. Covers its count and page queries together; when it runs out the API answers `503` with `code: "timeout"` | `5000` |
| `RUST_LOG` | No | `info` | `tracing` filter level | `info` |

A missing `DATABASE_URL`, `SOROBAN_RPC_URL` or `CONTRACT_IDS` stops start-up with an error that names the variable, and `CONTRACT_IDS` must contain at least one ID; a list of only commas is rejected. Each contract ID must be a `C...` strkey, or start-up fails with a message that names the bad value. `API_ADDR` must parse as a socket address and every entry in `CORS_ALLOWED_ORIGINS` must be an origin, or start-up fails.

Soroban RPC allows at most five contract IDs in each `getEvents` filter. The listener automatically splits larger `CONTRACT_IDS` lists into multiple requests and merges their results while paging with a shared event cursor.

`RUST_LOG` is active. When it is unset, logs default to the `info` level.

### Checks

Run the same checks CI runs:

```bash
./scripts/ci-local.sh all    # check, fmt, clippy, test
./scripts/ci-local.sh full   # all + migrations (needs PostgreSQL and sqlx-cli)
./scripts/ci-local.sh fix    # apply cargo fmt and clippy fixes
```

## Load testing

`scripts/load-test.sh` seeds PostgreSQL with synthetic events for 10, 100 and
1000 contracts, then reports ingest throughput and `GET /events` p50/p95
latency for each tier. It is a manual benchmark and is **not** run in CI.

Prerequisites: `psql` and `curl` on `PATH`, a migrated PostgreSQL database
(`DATABASE_URL`) and a running API (`API_URL`, default `http://127.0.0.1:3000`).

```bash
DATABASE_URL=postgres://postgres:password@localhost:5432/soroban_sql_sync \
API_URL=http://127.0.0.1:3000 \
./scripts/load-test.sh
```

Tunables (environment variables): `CONTRACT_COUNTS` (default `10 100 1000`),
`EVENTS_PER_CONTRACT` (100), `SAMPLE_REQUESTS` (50), `BATCH_SIZE` (500) and
`LEDGER_START` (3900000000). Rows it creates use `CLOADTEST*` contract IDs and
are removed afterwards. See [docs/load-test-results.md](./docs/load-test-results.md)
for the results table and known limits.

## REST API

`cargo run` runs migrations, then starts two tasks in one process:

- the **event listener**, which polls `SOROBAN_RPC_URL` every 5 seconds for events from `CONTRACT_IDS` and saves its progress in the `sync_state` table, so a restart resumes where it stopped;
- the **REST API**, an Axum server on `API_ADDR` (`127.0.0.1:3000` by default).

SIGINT (Ctrl+C) and SIGTERM (what Docker and Kubernetes send) stop both cleanly. If either task fails, the process logs the error and exits with a non-zero code.

The machine-readable description of both routes is in [`docs/openapi.yaml`](docs/openapi.yaml) (OpenAPI 3.1).

### `GET /health`

Reports the real state of the database and the event listener.

| Field | Values |
|-------|--------|
| `status` | `ok`; `degraded` when ingestion is stalled or stopped; `unavailable` when the database is |
| `database` | `connected`, or `unavailable` when it does not answer within 2 seconds |
| `ingestion` | `running`; `stalled` when the listener has not saved a checkpoint for 60 seconds, for example because the RPC is failing; `stopped` when the listener is not running |
| `latest_ledger` | Highest ledger with stored events, or `null` when there is none or the database is unavailable |
| `last_refreshed_at` | RFC 3339 UTC time of the last ingestion checkpoint, or `null` before the first checkpoint and when the database is slow or unavailable |

The response is `503 Service Unavailable` when the database is unavailable and `200 OK` otherwise, because stored events can still be read while ingestion is stalled. To alert on ingestion, check the `ingestion` field.

Example response:

```json
{
  "status": "ok",
  "database": "connected",
  "ingestion": "running",
  "latest_ledger": 123456,
  "last_refreshed_at": "2026-01-01T00:00:05Z"
}
```

### `GET /events/:contract_id`

Returns indexed contract events from PostgreSQL, ordered by newest ledger first with ties broken by descending `id`.

Query parameters:

- `page` - 1-based page number, defaults to `1`
- `page_size` - items per page, defaults to `50`, maximum `500`
- `from_ledger` - optional lower ledger bound
- `to_ledger` - optional upper ledger bound
- `event_type` - optional event type filter, such as `transfer`, `mint`, `swap`, or `approve`

Example request:

```bash
curl "http://127.0.0.1:3000/events/CCONTRACT...?from_ledger=100&page=1&page_size=50&event_type=transfer"
```

Example response:

```json
{
  "contract_id": "CCONTRACT...",
  "total": 1,
  "page": 1,
  "page_size": 50,
  "events": [
    {
      "id": 1,
      "event_id": "0000000123456-0000000001",
      "ledger_seq": 123456,
      "tx_hash": "abc123",
      "contract_id": "CCONTRACT...",
      "event_type": "transfer",
      "topics": "[\"transfer\"]",
      "data": { "amount": "10000000" },
      "ledger_closed_at": "2026-01-01T00:00:00Z",
      "created_at": "2026-01-01T00:00:05Z"
    }
  ]
}
```

`total` is the number of events matching the current filters (including `from_ledger`, `to_ledger`, and `event_type`), not the total across all filters or contracts.

### `GET /metrics`

Prometheus text format (`text/plain; version=0.0.4`), for scraping. The endpoint has no authentication, like the rest of the API; expose it only to your monitoring network.

| Metric | Type | Meaning |
|--------|------|---------|
| `soroban_sync_latest_indexed_ledger` | gauge | Latest ledger the listener has indexed. Absent until the first poll succeeds |
| `soroban_sync_rpc_latest_ledger` | gauge | Latest ledger the Soroban RPC reported. Absent until the RPC has answered |
| `soroban_sync_ingestion_lag_ledgers` | gauge | `rpc_latest_ledger` minus `latest_indexed_ledger`, never below 0. Absent while either is unknown |
| `soroban_sync_events_ingested_total` | counter | Contract events stored |
| `soroban_sync_decode_errors_total` | counter | Events whose XDR payload could not be decoded (they are still stored as `decode_error` rows) |
| `soroban_sync_rpc_errors_total` | counter | Failed Soroban RPC calls |
| `soroban_sync_http_requests_total{method,route,status}` | counter | HTTP requests per route pattern, such as `/events/{contract_id}` |
| `soroban_sync_http_request_duration_seconds{route}` | histogram | HTTP request latency, with buckets from 5 ms to 5 s |

Requests that match no route (a 404) are not counted. Counters start at zero when the process starts. A lag that keeps growing, or `soroban_sync_rpc_errors_total` rising while `soroban_sync_events_ingested_total` is flat, means ingestion is stuck.

### Errors

Error responses use a consistent JSON shape:

```json
{
  "error": "page must be greater than or equal to 1",
  "code": "bad_request"
}
```

Unknown routes return the same JSON shape with `code: "not_found"` and status `404`.

| Status | `code` | When |
|--------|--------|------|
| `400` | `bad_request` | A query parameter is out of range |
| `500` | `internal_error` | A database error or a bug in the handler. The cause is logged, not returned |
| `503` | `timeout` | The database did not answer a `GET /events` request within `EVENTS_QUERY_TIMEOUT_MS`. Narrow the filters or try again later |

`GET /health` also answers `503` when the database is unavailable, with its usual health body instead of this shape.

Every response carries an `x-correlation-id` header. Send your own value in that header to trace a request through the logs. The value is accepted only when it is 1 to 128 characters of `[A-Za-z0-9._-]`; any other value is ignored and a new id is generated.

### Calling the API from a browser

A browser app on another origin can only read the API if that origin is listed in `CORS_ALLOWED_ORIGINS`. Listed origins may send `GET` requests and read the `x-correlation-id` response header; other origins get no CORS headers. The list is empty by default. Clients that are not browsers are not affected.

## Project layout

```
src/
  main.rs        startup: config, database pool, migrations, then listener and API
  config.rs      environment configuration
  types.rs       shared event and API types
  ingest/        RPC listener and XDR decoder
  storage/       database models and queries
  api/           REST API
dashboard/       web dashboard (Vite, React, TypeScript, Tailwind); see dashboard/README.md
contracts/
  event-emitter/ sample Soroban contract that emits the canonical events
                 (its own workspace crate; see docs/event-schema.md to build it)
migrations/      SQL migrations
Dockerfile, docker-compose.yml
                 container image and local setup with PostgreSQL
docs/            event schema spec (event-schema.md), API description, query plans
fixtures/        sample event fixtures
scripts/         ci-local.sh, runs the CI checks locally
```

How the listener, decoder, database and API fit together is described in [ARCHITECTURE.md](./ARCHITECTURE.md).

Contracts that want their events indexed cleanly should follow the [event schema](./docs/event-schema.md).

## Contributing

Contributions are welcome.

1. Pick an open [issue](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues) and ask to be assigned before you start. If you found the issue through [Drips Wave](https://www.drips.network/wave), apply there and wait for assignment.
2. Read [CONTRIBUTING.md](./CONTRIBUTING.md) for the branch, commit and PR conventions.
3. Open a PR that references the issue with `Closes #N` and make sure CI passes.

## License

[MIT](./LICENSE)
