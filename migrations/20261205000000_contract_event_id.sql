-- Migration: Store ingested events idempotently
-- Description: Adds the RPC event id to contract_events as a unique key, so a
-- batch replayed after a restart inserts each event once. Also lets ingestion
-- write ledger rows: getEvents returns a ledger's sequence and close time but
-- not its hash, so `ledgers.hash` becomes nullable.

ALTER TABLE contract_events ADD COLUMN IF NOT EXISTS event_id TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS idx_contract_events_event_id ON contract_events(event_id);

ALTER TABLE ledgers ALTER COLUMN hash DROP NOT NULL;
