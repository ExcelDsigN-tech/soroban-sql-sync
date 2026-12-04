# Database Migrations

All schema migrations are managed with [sqlx-cli](https://github.com/launchbadge/sqlx).

## Setup

```bash
# Install sqlx-cli
cargo install sqlx-cli --no-default-features --features rustls,postgres

# Copy env template and fill in your credentials
cp .env.example .env

# Create the database
createdb soroban_sql_sync

# Apply all migrations
sqlx migrate run
```

## Schema

Defined in `20260417000000_init_schema.sql`, plus `sync_state` from `20261204000000_sync_state.sql`.

### `ledgers`
One row per synced Stellar ledger.

| Column | Type | Notes |
|--------|------|-------|
| `id` | `BIGSERIAL` | Primary key |
| `sequence` | `BIGINT` | Ledger sequence (unique) |
| `hash` | `VARCHAR(255)` | Ledger hash (unique) |
| `timestamp` | `TIMESTAMPTZ` | Ledger close time |
| `tx_count` | `INT` | Defaults to 0 |
| `created_at` | `TIMESTAMPTZ` | Row insert time |

Indexes: `sequence`, `timestamp`

### `contract_events`
One row per Soroban contract event.

| Column | Type | Notes |
|--------|------|-------|
| `id` | `BIGSERIAL` | Primary key |
| `ledger_seq` | `BIGINT` | FK to `ledgers.sequence`, cascades on delete |
| `tx_hash` | `VARCHAR(255)` | Parent transaction |
| `contract_id` | `VARCHAR(255)` | Soroban contract address |
| `event_type` | `VARCHAR(255)` | Nullable |
| `topics` | `TEXT` | Nullable |
| `data` | `JSONB` | Decoded event payload, nullable |
| `created_at` | `TIMESTAMPTZ` | Row insert time |

Indexes: `contract_id`, `ledger_seq`, `created_at`, `event_type`

### `transaction_meta`
Metadata for transactions that contain contract events.

| Column | Type | Notes |
|--------|------|-------|
| `id` | `BIGSERIAL` | Primary key |
| `tx_hash` | `VARCHAR(255)` | Unique |
| `ledger_seq` | `BIGINT` | FK to `ledgers.sequence`, cascades on delete |
| `fee` | `BIGINT` | Stroops, nullable |
| `status` | `VARCHAR(50)` | Nullable |
| `raw_meta` | `TEXT` | Nullable |
| `created_at` | `TIMESTAMPTZ` | Row insert time |

Indexes: `tx_hash`, `ledger_seq`, `status`

### `sync_state`
The listener's checkpoint. Always a single row (`id = 1`).

| Column | Type | Notes |
|--------|------|-------|
| `id` | `SMALLINT` | Primary key, always 1 |
| `cursor` | `TEXT` | RPC paging cursor, nullable; not used yet |
| `last_ledger` | `BIGINT` | Highest ledger the listener has processed |
| `updated_at` | `TIMESTAMPTZ` | Last checkpoint write |

## Adding a New Migration

```bash
sqlx migrate add <descriptive_name>
# Edit the generated file in migrations/
sqlx migrate run
```

## CI

The GitHub Actions `migrate` job spins up a Postgres 17 service container and runs `sqlx migrate run` on every push and PR — ensuring migrations are always verified against a clean database.
