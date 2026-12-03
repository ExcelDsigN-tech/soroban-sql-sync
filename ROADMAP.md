# Roadmap

Soroban SQL Sync is built in phases. Each item links to its GitHub issue. Open issues are available to contributors; ask to be assigned before starting.

## Phase 1: Foundation (done)

- [x] Core project architecture and dependency setup ([#6](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/6))
- [x] PostgreSQL schema and migrations ([#1](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/1))
- [x] CI: build, format, lint, tests and a migration check against Postgres
- [x] Contract event schema and sample emitter contract ([#5](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/5))

## Phase 2: Ingestion (in progress)

Goal: index live events from a Soroban RPC endpoint into PostgreSQL.

- [x] Soroban RPC event listener with checkpointing and retry ([#2](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/2))
- [x] XDR decoding into JSON-friendly structures ([#3](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/3))
- [ ] Write decoded events to the database idempotently, so restarts do not create duplicates ([#18](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/18))
- [ ] Page the listener with the RPC cursor and stay inside the RPC ledger range ([#20](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/20))
- [ ] Store the sync checkpoint in its own table ([#21](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/21))
- [ ] Start the listener from the binary and handle SIGTERM ([#22](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/22))
- [ ] Decode I256, U256 and the remaining value types ([#19](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/19))
- [ ] Decoder tests against real XDR fixtures from the sample contract ([#17](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/17))

## Phase 3: Access (in progress)

Goal: make indexed data easy to read.

- [x] REST API: `GET /health` and `GET /events/:contract_id` with pagination and filters ([#4](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/4))
- [ ] `/health` reports real database and ingestion status ([#23](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/23))
- [ ] Web dashboard showing sync status and recent events

## Phase 4: Production readiness (planned)

- [ ] Ledger rollback handling
- [ ] Backfill of history older than the RPC retention window
- [ ] Metrics and health monitoring
- [ ] Docker Compose setup for local development
- [ ] Load testing with many contracts
- [ ] Sample contract in its own crate ([#16](https://github.com/ExcelDsigN-tech/soroban-sql-sync/issues/16))

Items without an issue link do not have an issue yet. They will be opened as the earlier phases land.
