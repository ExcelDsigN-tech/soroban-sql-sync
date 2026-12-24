-- Issue #129: the hottest query against contract_events filters by
-- contract_id and orders by ledger_seq descending (the API's
-- "latest N events for contract X" path). Today the planner picks
-- idx_contract_events_contract_id, matches all the rows, and then
-- sorts them in memory by ledger_seq. On a hot contract that sort
-- becomes the dominant cost.
--
-- A composite index on (contract_id, ledger_seq DESC, id DESC) lets the
-- plan satisfy the predicate and the full ORDER BY with a single B-tree
-- range scan: positioning at the contract, then walking the leaf pages
-- in order and stopping at LIMIT.
--
-- The single-column idx_contract_events_contract_id is left in
-- place: it still answers "all rows for contract X" without the
-- ledger_seq ordering, and dropping it in the same migration risks
-- a replan hiccup on busy clusters. Prune it in a follow-up once
-- pg_stat_user_indexes confirms no scans use it.

CREATE INDEX IF NOT EXISTS idx_contract_events_contract_id_ledger_seq
    ON contract_events (contract_id, ledger_seq DESC, id DESC);
