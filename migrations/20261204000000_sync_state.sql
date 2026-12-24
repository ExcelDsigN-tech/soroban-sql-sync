-- Migration: Store the listener's sync checkpoint in its own table
-- Description: Until now the listener saved progress as fake rows in `ledgers`
-- (hash `ledger-<sequence>`, timestamp NOW(), tx_count 0). Those rows would
-- collide with real ledger data, so the checkpoint moves to `sync_state`.

-- Single-row table: `id` is always 1.
CREATE TABLE IF NOT EXISTS sync_state (
    id SMALLINT PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    -- Opaque RPC paging cursor; unused until the listener pages with it.
    cursor TEXT,
    last_ledger BIGINT NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- Carry over the checkpoint an existing deployment already has.
INSERT INTO sync_state (id, last_ledger)
SELECT 1, MAX(sequence)
FROM ledgers
WHERE hash = 'ledger-' || sequence
HAVING MAX(sequence) IS NOT NULL
ON CONFLICT (id) DO NOTHING;

-- Remove the fake checkpoint rows. Rows with events attached are kept, so this
-- can never cascade-delete event data.
DELETE FROM ledgers l
WHERE l.hash = 'ledger-' || l.sequence
  AND NOT EXISTS (SELECT 1 FROM contract_events e WHERE e.ledger_seq = l.sequence)
  AND NOT EXISTS (SELECT 1 FROM transaction_meta t WHERE t.ledger_seq = l.sequence);
