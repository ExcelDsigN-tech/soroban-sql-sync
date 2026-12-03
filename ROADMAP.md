# Roadmap

Soroban SQL Sync is built in phases. Each item links to its GitHub issue. Open issues are available to contributors; ask to be assigned before starting.

## Phase 1: Foundation (done)

- [x] Core project architecture and dependency setup ([#6](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/6))
- [x] PostgreSQL schema and migrations ([#1](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/1))
- [x] CI: build, format, lint, tests and a migration check against Postgres
- [ ] Contract event schema and sample emitter contract ([#5](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/5))

## Phase 2: Ingestion (in progress)

Goal: index live events from a Soroban RPC endpoint into PostgreSQL.

- [ ] Soroban RPC event listener with checkpointing and retry ([#2](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/2))
- [ ] XDR decoding into JSON-friendly structures ([#3](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/3))
- [ ] Write decoded events to the database idempotently, so restarts do not create duplicates

## Phase 3: Access (planned)

Goal: make indexed data easy to read.

- [ ] REST API: `GET /health` and `GET /events/:contract_id` with pagination and filters ([#4](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/4))
- [ ] Web dashboard showing sync status and recent events

## Phase 4: Production readiness (planned)

- [ ] Ledger rollback handling
- [ ] Backfill of history older than the RPC retention window
- [ ] Metrics and health monitoring
- [ ] Docker Compose setup for local development
- [ ] Load testing with many contracts

Items without an issue link do not have an issue yet. They will be opened as the earlier phases land.
