# Backfill fixtures

## `testnet-ledger-6321027/`

One Stellar testnet ledger as the public testnet RPC
(`https://soroban-testnet.stellar.org`) served it, used by
`ingest::backfill::tests::testnet_ledger_event_ids_match_get_events` to check
that backfill builds the same event ids as `getEvents` (#141).

- `getLedgers-entry.json`: the ledger's entry from
  `getLedgers {"startLedger": 6321027, "pagination": {"limit": 1}, "xdrFormat": "base64"}`.
  `metadataXdr` is the base64 `LedgerCloseMeta`, the same record a Galexie
  file holds.
- `getEvents.json`: the result of
  `getEvents {"startLedger": 6321027, "endLedger": 6321028, "pagination": {"limit": 1000}}`,
  which is every event of the ledger.

The ledger has 7 transactions and 18 events. They cover:
- fee events before all transactions, at `(ledger, 0, 0)`;
- operation events, including five events in one operation;
- refund events after all transactions, at `(ledger, 1048575, 0)`.

To refresh it, choose a ledger inside the RPC retention window that has these
properties, then save both responses the same way.
