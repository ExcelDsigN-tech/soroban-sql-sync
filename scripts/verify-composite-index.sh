#!/usr/bin/env bash
# Verify that the composite index `idx_contract_events_contract_id_ledger_seq`
# (created in migrations/20261219000000_events_by_contract_composite.sql) exists,
# is tracked in `pg_stat_user_indexes`, and is preferred by the PostgreSQL query
# planner for the hot `WHERE contract_id = ... ORDER BY ledger_seq DESC, id DESC LIMIT 50`
# query.
#
# Usage:
#   DATABASE_URL=postgres://postgres:postgres@localhost:5432/soroban_sql_sync \
#   ./scripts/verify-composite-index.sh [CONTRACT_ID]

set -euo pipefail

if [ -z "${DATABASE_URL:-}" ]; then
  echo "Usage: DATABASE_URL=<postgres-url> $0 [CONTRACT_ID]" >&2
  exit 2
fi

command -v psql >/dev/null || {
  echo "psql not found on PATH" >&2
  exit 1
}

INDEX_NAME="idx_contract_events_contract_id_ledger_seq"
CONTRACT_ID="${1:-}"

echo "==> Checking pg_indexes for ${INDEX_NAME}"
INDEX_DEF="$(psql "$DATABASE_URL" --no-psqlrc --tuples-only --no-align -v ON_ERROR_STOP=1 -c "
SELECT indexdef
FROM pg_indexes
WHERE schemaname = 'public'
  AND tablename = 'contract_events'
  AND indexname = '${INDEX_NAME}';
")"

if [ -z "$INDEX_DEF" ]; then
  echo "FAIL: ${INDEX_NAME} not found on public.contract_events" >&2
  exit 1
fi
echo "Found: ${INDEX_DEF}"

echo ""
echo "==> pg_stat_user_indexes for contract_events"
psql "$DATABASE_URL" --no-psqlrc -v ON_ERROR_STOP=1 -c "
SELECT indexrelname,
       idx_scan,
       idx_tup_read,
       idx_tup_fetch,
       idx_scan > 0 AS used
FROM pg_stat_user_indexes
WHERE relname = 'contract_events'
ORDER BY idx_scan DESC, indexrelname;
"

if [ -z "$CONTRACT_ID" ]; then
  CONTRACT_ID="$(psql "$DATABASE_URL" --no-psqlrc --tuples-only --no-align -v ON_ERROR_STOP=1 -c "
SELECT contract_id
FROM contract_events
LIMIT 1;
")"
fi

if [ -z "$CONTRACT_ID" ]; then
  echo "==> Table contract_events is empty; skipping EXPLAIN check."
  exit 0
fi

echo "==> EXPLAIN plan for hot page query (contract_id=${CONTRACT_ID})"
PLAN="$(psql "$DATABASE_URL" --no-psqlrc --tuples-only --no-align -v ON_ERROR_STOP=1 -v cid="$CONTRACT_ID" <<'SQL'
EXPLAIN (FORMAT TEXT)
SELECT e.id, e.event_id, e.ledger_seq, e.tx_hash, e.contract_id, e.event_type,
       e.topics, e.data, l.timestamp AS ledger_closed_at, e.created_at
FROM contract_events e
LEFT JOIN ledgers l ON l.sequence = e.ledger_seq
WHERE e.contract_id = :'cid'
ORDER BY e.ledger_seq DESC, e.id DESC
LIMIT 50 OFFSET 0;
SQL
)"
printf '%s\n' "$PLAN"

if printf '%s\n' "$PLAN" | grep -q "$INDEX_NAME"; then
  echo ""
  echo "OK: planner selected ${INDEX_NAME}"
else
  echo ""
  echo "NOTE: planner did not select ${INDEX_NAME} for this contract (see docs/events-index-plans.md for hot-contract and small-table cases)."
fi
