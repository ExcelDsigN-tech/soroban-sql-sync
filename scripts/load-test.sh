#!/usr/bin/env bash
# load-test.sh — seed PostgreSQL with events for many contracts and measure
# ingest throughput and GET /events latency at 10, 100, and 1000 contracts.
#
# Usage:
#   DATABASE_URL=postgres://... API_URL=http://127.0.0.1:3000 ./scripts/load-test.sh
#
# The script does NOT run as part of normal CI. See docs/load-test-results.md
# for recorded results and instructions on reproducing them.
#
# Prerequisites:
#   - psql on PATH (used to seed directly into the database)
#   - curl on PATH (used for GET /events requests)
#   - DATABASE_URL set to the target PostgreSQL instance (migrations already run)
#   - API_URL set to the running soroban-sql-sync REST API base URL
#
# Output:
#   For each contract-count tier (10, 100, 1000) the script prints:
#     - How many events were inserted and the wall-clock time (ingest throughput)
#     - p50 and p95 GET /events latency across SAMPLE_REQUESTS requests

set -euo pipefail

DATABASE_URL="${DATABASE_URL:?set DATABASE_URL}"
API_URL="${API_URL:-http://127.0.0.1:3000}"
EVENTS_PER_CONTRACT="${EVENTS_PER_CONTRACT:-100}"
SAMPLE_REQUESTS="${SAMPLE_REQUESTS:-50}"

# Contract IDs are deterministic so the script can be re-run cleanly.
contract_id() {
    # Pad to a 56-char uppercase alphanumeric string resembling a Stellar contract ID.
    printf 'CLOADTEST%047d' "$1"
}

# ── seed ─────────────────────────────────────────────────────────────────────

seed_contracts() {
    local n_contracts=$1
    local start_ms
    start_ms=$(date +%s%3N)

    # Build one large INSERT for all events to minimise round-trips.
    local sql="INSERT INTO contract_events (event_id, ledger_seq, tx_hash, contract_id, event_type, topics, data) VALUES "
    local rows=()
    local ledger=1000000
    for c in $(seq 1 "${n_contracts}"); do
        local cid
        cid=$(contract_id "${c}")
        for e in $(seq 1 "${EVENTS_PER_CONTRACT}"); do
            local eid
            eid=$(printf '%019d-%010d' "${ledger}" "${e}")
            rows+=("('${eid}', ${ledger}, 'tx-${ledger}-${e}', '${cid}', 'transfer', '[\"transfer\"]', '{\"amount\": ${e}}')")
            ledger=$(( ledger + 1 ))
        done
    done

    local joined
    joined=$(IFS=','; echo "${rows[*]}")
    psql "${DATABASE_URL}" -q -c "${sql}${joined} ON CONFLICT (event_id) DO NOTHING" 2>&1

    local end_ms
    end_ms=$(date +%s%3N)
    local elapsed=$(( end_ms - start_ms ))
    local total=$(( n_contracts * EVENTS_PER_CONTRACT ))
    local tps=$(( total * 1000 / (elapsed + 1) ))
    echo "  inserted ${total} events for ${n_contracts} contracts in ${elapsed}ms (~${tps} rows/s)"
}

# ── query latency ─────────────────────────────────────────────────────────────

measure_latency() {
    local n_contracts=$1
    local latencies=()

    for _ in $(seq 1 "${SAMPLE_REQUESTS}"); do
        local c=$(( (RANDOM % n_contracts) + 1 ))
        local cid
        cid=$(contract_id "${c}")
        local t_start t_end
        t_start=$(date +%s%3N)
        curl -sS -o /dev/null "${API_URL}/events/${cid}?page=1&page_size=50"
        t_end=$(date +%s%3N)
        latencies+=("$(( t_end - t_start ))")
    done

    # Sort and compute p50 and p95.
    IFS=$'\n' sorted=($(printf '%s\n' "${latencies[@]}" | sort -n))
    local count=${#sorted[@]}
    local p50_idx=$(( count * 50 / 100 ))
    local p95_idx=$(( count * 95 / 100 ))
    echo "  p50=${sorted[${p50_idx}]}ms  p95=${sorted[${p95_idx}]}ms  (${SAMPLE_REQUESTS} samples, ${n_contracts} contracts)"
}

# ── clean slate ───────────────────────────────────────────────────────────────

echo "Clearing load-test rows from previous runs..."
psql "${DATABASE_URL}" -q -c \
    "DELETE FROM contract_events WHERE contract_id LIKE 'CLOADTEST%';" 2>&1
psql "${DATABASE_URL}" -q -c \
    "DELETE FROM ledgers WHERE sequence >= 1000000;" 2>&1
echo "Done."
echo ""

# ── tiers ─────────────────────────────────────────────────────────────────────

for tier in 10 100 1000; do
    echo "=== ${tier} contracts (${EVENTS_PER_CONTRACT} events each) ==="
    echo "[ingest]"
    seed_contracts "${tier}"
    echo "[query  GET /events]"
    measure_latency "${tier}"
    echo ""

    # Clear between tiers so each is measured independently.
    psql "${DATABASE_URL}" -q -c \
        "DELETE FROM contract_events WHERE contract_id LIKE 'CLOADTEST%';" 2>&1
done

echo "Load test complete. See docs/load-test-results.md for baseline numbers."
