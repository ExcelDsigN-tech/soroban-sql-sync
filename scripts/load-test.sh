#!/usr/bin/env bash
# load-test.sh - seed PostgreSQL with events for many contracts and measure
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
# Optional tunables:
#   CONTRACT_COUNTS      space-separated contract tiers (default: 10 100 1000)
#   EVENTS_PER_CONTRACT  events seeded per contract (default: 100)
#   SAMPLE_REQUESTS      GET /events calls per tier (default: 50)
#   BATCH_SIZE           rows per INSERT batch (default: 500)
#   LEDGER_START         first synthetic ledger sequence (default: 3900000000)
#
# Output:
#   For each contract-count tier the script prints:
#     - How many events were inserted and the wall-clock time (ingest throughput)
#     - p50 and p95 GET /events latency across SAMPLE_REQUESTS requests

set -euo pipefail

DATABASE_URL="${DATABASE_URL:?set DATABASE_URL}"
API_URL="${API_URL:-http://127.0.0.1:3000}"
CONTRACT_COUNTS="${CONTRACT_COUNTS:-10 100 1000}"
EVENTS_PER_CONTRACT="${EVENTS_PER_CONTRACT:-100}"
SAMPLE_REQUESTS="${SAMPLE_REQUESTS:-50}"
BATCH_SIZE="${BATCH_SIZE:-500}"
LEDGER_START="${LEDGER_START:-3900000000}"

# ── preflight: required tools and tunables ───────────────────────────────────

command -v psql >/dev/null || {
    echo "ERROR: psql is required on PATH." >&2
    exit 1
}
command -v curl >/dev/null || {
    echo "ERROR: curl is required on PATH." >&2
    exit 1
}

for numeric_var in EVENTS_PER_CONTRACT SAMPLE_REQUESTS BATCH_SIZE LEDGER_START; do
    value="${!numeric_var}"
    if ! [[ "$value" =~ ^[0-9]+$ ]] || [ "$value" -le 0 ]; then
        echo "ERROR: ${numeric_var} must be a positive integer (got ${value})." >&2
        exit 1
    fi
done
read -r -a validate_tiers <<< "${CONTRACT_COUNTS}"
[ "${#validate_tiers[@]}" -gt 0 ] || {
    echo "ERROR: CONTRACT_COUNTS must contain at least one positive integer." >&2
    exit 1
}
for tier in "${validate_tiers[@]}"; do
    if ! [[ "$tier" =~ ^[0-9]+$ ]] || [ "$tier" -le 0 ]; then
        echo "ERROR: CONTRACT_COUNTS contains invalid tier '${tier}'." >&2
        exit 1
    fi
done

# Contract IDs are deterministic so the script can be re-run cleanly.
contract_id() {
    # Pad to a 56-char uppercase alphanumeric string resembling a Stellar contract ID.
    printf 'CLOADTEST%047d' "$1"
}

psql_run() {
    psql "${DATABASE_URL}" -q -v ON_ERROR_STOP=1 "$@"
}

# Remove only rows created by this script. Ledger rows carry a
# hash marker and are deleted only when no other events reference them.
cleanup_load_test() {
    psql_run -c \
        "DELETE FROM contract_events WHERE contract_id LIKE 'CLOADTEST%';
         DELETE FROM ledgers l
         WHERE l.hash LIKE 'loadtest-%'
           AND NOT EXISTS (
               SELECT 1 FROM contract_events e WHERE e.ledger_seq = l.sequence
           );" 2>&1
}

# Best-effort cleanup on every exit; it must not replace the load test's real
# exit status. Successful tiers also clean explicitly between tiers.
trap 'cleanup_load_test >/dev/null 2>&1 || true' EXIT

# ── seed ─────────────────────────────────────────────────────────────────────

seed_contracts() {
    local n_contracts=$1
    local total=$(( n_contracts * EVENTS_PER_CONTRACT ))
    local last_ledger=$(( LEDGER_START + total - 1 ))
    local start_ms
    start_ms=$(date +%s%3N)

    # contract_events.ledger_seq references ledgers(sequence). Seed the
    # matching ledger rows first and mark them so cleanup is scoped.
    if [ "${total}" -gt 0 ]; then
        psql_run -c "INSERT INTO ledgers (sequence, hash, timestamp)
            SELECT s, 'loadtest-' || s, TIMESTAMPTZ '2026-01-01 00:00:00+00'
            FROM generate_series(${LEDGER_START}::bigint, ${last_ledger}::bigint) AS s
            ON CONFLICT (sequence) DO NOTHING;"
    fi

    local sql="INSERT INTO contract_events (event_id, ledger_seq, tx_hash, contract_id, event_type, topics, data) VALUES "
    local batch=()
    local ledger=$LEDGER_START
    local inserted=0

    for c in $(seq 1 "${n_contracts}"); do
        local cid
        cid=$(contract_id "${c}")
        for e in $(seq 1 "${EVENTS_PER_CONTRACT}"); do
            local eid
            eid=$(printf '%019d-%010d' "${ledger}" "${e}")
            batch+=("('${eid}', ${ledger}, 'tx-${ledger}-${e}', '${cid}', 'transfer', '[\"transfer\"]', '{\"amount\": ${e}}')")
            inserted=$(( inserted + 1 ))
            ledger=$(( ledger + 1 ))

            if [ "${#batch[@]}" -ge "${BATCH_SIZE}" ]; then
                local joined
                joined=$(IFS=','; echo "${batch[*]}")
                printf '%s%s ON CONFLICT (event_id) DO NOTHING;\n' "${sql}" "${joined}" | psql_run
                batch=()
            fi
        done
    done

    if [ "${#batch[@]}" -gt 0 ]; then
        local joined
        joined=$(IFS=','; echo "${batch[*]}")
        printf '%s%s ON CONFLICT (event_id) DO NOTHING;\n' "${sql}" "${joined}" | psql_run
    fi

    local end_ms
    end_ms=$(date +%s%3N)
    local elapsed=$(( end_ms - start_ms ))
    local tps=$(( total * 1000 / (elapsed + 1) ))
    echo "  inserted ${inserted} events for ${n_contracts} contracts in ${elapsed}ms (~${tps} rows/s)"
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
        curl --fail --silent --show-error --output /dev/null \
            "${API_URL}/events/${cid}?page=1&page_size=50"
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
cleanup_load_test
echo "Done."
echo ""

# ── tiers ─────────────────────────────────────────────────────────────────────

read -r -a tiers <<< "${CONTRACT_COUNTS}"
for tier in "${tiers[@]}"; do
    echo "=== ${tier} contracts (${EVENTS_PER_CONTRACT} events each) ==="
    echo "[ingest]"
    seed_contracts "${tier}"
    echo "[query  GET /events]"
    measure_latency "${tier}"
    echo ""

    # Clear between tiers so each is measured independently.
    cleanup_load_test
done

echo "Load test complete. See docs/load-test-results.md for baseline numbers."
