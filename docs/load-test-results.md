# Load test results

This document records the first baseline run of `scripts/load-test.sh` and
explains how to reproduce it.

## How to run

```bash
# 1. Start PostgreSQL and the indexer (migrations must have run).
docker compose up -d

# 2. Set connection details.
export DATABASE_URL="postgres://postgres:password@localhost:5432/soroban_sql_sync"
export API_URL="http://127.0.0.1:3000"

# 3. Run the script. Optional tunables:
#    CONTRACT_COUNTS="10 100 1000" contract-count tiers (default)
#    EVENTS_PER_CONTRACT=100  number of events seeded per contract (default 100)
#    SAMPLE_REQUESTS=50       number of GET /events calls per tier (default 50)
./scripts/load-test.sh
```

The script is **not** run in normal CI. It requires a live PostgreSQL instance
and the REST API to be running.

## Parameters

| Parameter | Value |
|-----------|-------|
| Events per contract | 100 |
| Sample requests per tier | 50 |
| `page_size` | 50 |
| PostgreSQL | 17 (Docker, local) |
| Hardware | to be recorded on first run |

## Baseline results

> **Note:** No live baseline has been recorded yet. Run the script and fill in
> the table below with your numbers.

| Contracts | Total events | Ingest time | Ingest throughput | p50 GET /events | p95 GET /events |
|----------:|-------------:|------------:|------------------:|----------------:|----------------:|
| 10        | 1 000        | —           | —                 | —               | —               |
| 100       | 10 000       | —           | —                 | —               | —               |
| 1 000     | 100 000      | —           | —                 | —               | —               |

## Known limits

- The `GET /events` route uses a `QueryBuilder` with optional filters and an
  `ORDER BY ledger_seq DESC, id DESC` clause. Without an index on
  `(contract_id, ledger_seq, id)` this becomes a full-table sort at scale.
  Issue [#33](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/33)
  tracked the first sign of this with more than 5 contract IDs.
- The seed step inserts all events in a single `INSERT … VALUES (…, …)`. Very
  large tiers (10 000+ contracts) may hit the PostgreSQL max-parameters limit
  and need batching.
