# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `Dockerfile` and `docker-compose.yml` to run the indexer and PostgreSQL 17 locally; CI builds the image and checks that the containers become healthy (#38).
- `CORS_ALLOWED_ORIGINS` lets browser apps on the listed origins call the REST API (#36).
- Web dashboard app in `dashboard/` with an indexer health widget (#72).
- CI builds the sample contract with `stellar contract build`, and runs check, clippy and test across the whole workspace (#68).
- Dashboard events table: pick a contract (suggestions from `VITE_CONTRACT_IDS`), page through its events and choose the page size, with loading, empty and error states (#109).
- Backfill extracts protocol 23 transaction-level events (fee and refund events staged `BeforeAllTxs`, `AfterTx` and `AfterAllTxs`) with stellar-rpc's stage cursors, so their ids match `getEvents` (#143).
- Query plans for `GET /events` before and after the composite index, with the decision to keep `idx_contract_events_contract_id` (#209).
- `redecode` command that decodes stored `decode_error` rows again with the current decoder (#213).
- `GET /events` answers `503` with `code: "timeout"` when the database does not answer within `EVENTS_QUERY_TIMEOUT_MS` (#210).
- Tests for backfill extraction from `TransactionMeta` V3 (#142), and a committed testnet ledger fixture whose extracted events must equal the RPC `getEvents` response (#141).
- Base64 XDR fixtures of the sample contract's events. Contract tests check them against what the contract emits, and a decoder test checks them against the documented output (#214).
- `I256` and `U256` values decode to exact decimal strings instead of landing as `decode_error` (#215).
- `Error`, `ContractInstance`, `LedgerKeyContractInstance`, `LedgerKeyNonce` and `ExecutableTag` values decode to objects with a `type` tag instead of landing as `decode_error`. The shapes are in `docs/event-schema.md` (#216).
- `GET /events` returns each event's `event_id` and `ledger_closed_at`, and unknown routes answer a JSON 404 with `code: "not_found"` (#226).
- A database test checks that looking up an event by its RPC id uses the unique `idx_contract_events_event_id` index (#263).
- The dashboard shows when health was last refreshed, using `last_refreshed_at` from `/health` when present and otherwise the time of the last check (#263).
- `scripts/verify-composite-index.sh` and a startup check report whether the composite `contract_events` index is used (#260).
- Backfill logs decode errors per Galexie file and reports `failed_files` and `files_with_decode_errors` in its final summary (#260).
- Config tests check that invalid environment variables are named in the error message (#272).
- `.env.example` lists `GALEXIE_DIR`, the last variable read in `src/config.rs` that was missing (#275).

### Changed

- `/health` `last_refreshed_at` is now the time of the last ingestion checkpoint, or `null` when none is available, instead of the time the response was generated. The dashboard shows "Unavailable" in that case. `GET /events` timeouts say whether the count or the page query was slow, and `CORS_ALLOWED_ORIGINS` names embedded credentials in its error. `./scripts/ci-local.sh load-test` runs the load test when `DATABASE_URL` is set (#250, #256, #257, #248).
- The release profile is tuned for a server (`opt-level = 3`, unwinding panics), and a panic in a request handler returns a 500 instead of stopping the process (#35).
- The sample event emitter is its own workspace crate, `contracts/event-emitter`, and the indexer no longer depends on `soroban-sdk` (#67, #69).
- Update serde, chrono and the GitHub Actions dependency group (#82, #84, #85).
- Timestamps use `time` instead of the unmaintained `chrono`, and the `RUSTSEC-2026-0543` exception is gone from `deny.toml`. Column types and the API's RFC 3339 output are unchanged. `serde-aux` is patched to `vendor/serde-aux`, the published crate without its default `chrono` feature (#212).
- Backfill streams the range one Galexie file at a time, logs progress per file, and on failure names the `--from` ledger to resume at, so memory use no longer grows with the range (#144).
- Backfill surveys the Galexie store once and then lists only the directory it is reading, instead of walking the whole store for every file (#217).
- The backfill config no longer needs `SOROBAN_RPC_URL`, and the RPC URL is redacted from `Debug` output and logs (#224).
- `GET /events` timeouts say whether the count or the page query ran out of time, and PostgreSQL cancels the query when the deadline passes (#238, #239).
- Backfill picks up Galexie files added during a run, and skips corrupted files with a warning instead of stopping (#239, #260).
- Backfill no longer calls the database for Galexie files that have no watched events (#270).
- CI installs stellar-cli 30.1.0 (#274).

### Fixed

- **Breaking output change:** 64-bit integer `ScVal`s (`U64`, `I64`, `Timepoint`, `Duration`) are stored in `data` as decimal strings instead of JSON numbers, so values above 2^53 are not rounded by JSON parsers (#204).
- `GET /events/{contract_id}` reads `total` and the page in one read-only `REPEATABLE READ` transaction, so they always agree (#189).
- README no longer says events are stored in `transaction_meta` (#199).
- `GET /health` checks the database and the listener instead of returning fixed values, and answers 503 when the database is unavailable (#23).
- The listener pages `getEvents` with the RPC cursor, so a ledger with more events than one page is read completely, including across restarts (#65).
- The first `startLedger` is clamped to the RPC's ledger range. An empty poll no longer fails the next one, and a checkpoint older than the retention window resumes from the oldest ledger with a warning (#66).
- Docs that no longer matched the code: the CONTRIBUTING commit format and the `RUST_LOG` note in `.env.example` (#83).
- Link the split sub-issues from ROADMAP and ARCHITECTURE (#80).
- The Galexie reader handles Galexie's default one-ledger-per-file names (`FFF85EDF--500000.xdr.zst`) and logs `.zst` files whose names are not SEP-54 ledger files instead of skipping them silently (#107).
- Non-numeric `page`, `page_size`, `from_ledger` or `to_ledger` answer a JSON 400 instead of plain text (#224).
- The dashboard clamps to the last page when the total shrinks, and keeps the last health reading when a background refresh fails (#224, #239).
- The poll failure message no longer assumes the RPC is the source, and `CORS_ALLOWED_ORIGINS` rejects origins with a non-numeric port (#259).
- `GET /health` answers 200 with `status: "degraded"` on a transient database timeout, and 503 for other database errors (#259, #262).
- `total` in `GET /events` is documented as the count matching the active filters (#262, #263).
- `ARCHITECTURE.md` no longer lists closed issues as known problems or as places to start, and points to `ROADMAP.md` and open issues instead (#270).

## [0.1.0] - 2026-12-15

First release: the indexer reads contract events from a Soroban RPC, decodes them and stores them in PostgreSQL, and serves them through a REST API.

### Added

- Decode ingested events and store them idempotently, keyed on the RPC event id (#54).
- Run the event listener alongside the API, with clean shutdown on SIGINT and SIGTERM (#53).
- Store the sync checkpoint in its own `sync_state` table (#52).
- Nightly CI run and a nightly testnet smoke run (#56).
- CodeQL and gitleaks security scans (#50).
- `ARCHITECTURE.md` and a configuration reference table in the README (#49, #47).
- Soroban RPC event listener with checkpointing and backoff (#13).
- Soroban XDR event decoder and JSON transformation layer (#14).
- REST API for indexed event retrieval (#11).
- Canonical Soroban event schema and sample emitter contract (#10).
- PostgreSQL schema, migrations and the CI pipeline (#9, #8).
- `CHANGELOG.md`, an issue creation playbook, a private security report link and an automatic contributing footer on new issues (#59, #62, #64).

### Changed

- Limit CI token permissions and pin the rust-toolchain action (#51).
- Upgrade axum to 0.8, sqlx to 0.9 and thiserror to 2 (#29, #30, #31).
- Update GitHub Actions dependencies (#25, #26, #27, #58).
- Update thiserror and serde_json patch versions (#55, #63).

### Fixed

- Docs that no longer matched the code (#57, #60, #61).

[Unreleased]: https://github.com/ExcelDsigN-tech/soroban-sql-sync/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/ExcelDsigN-tech/soroban-sql-sync/releases/tag/v0.1.0
