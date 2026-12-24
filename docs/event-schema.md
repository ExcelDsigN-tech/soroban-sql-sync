# Soroban Event Schema

This document defines the canonical event contract between sample Soroban
contracts and the `soroban-sql-sync` decoder layer. Contracts should emit one
of the event families below and keep topic order stable so indexed rows can be
normalized into the same `DecodedEvent.event_type` values.

## Topic Rules

- Topic 0 is always the event family: `transfer`, `mint`, `swap`, or `approve`.
- Asset identifiers use canonical Stellar asset codes when available.
- Account identifiers are contract addresses serialized by the Soroban runtime.
- Amounts are signed 128-bit integer token units.
- Integer `ScVal`s of 64 bits or more (`U64`, `I64`, `Timepoint`, `Duration`,
  `U128`, `I128`) are encoded as exact decimal strings, because JSON numbers
  lose precision above 2^53 in common parsers. 32-bit integers stay JSON
  numbers.
- `ScAddress` values are rendered as their strkey form: accounts (`G...`),
  contracts (`C...`), muxed accounts (`M...`), claimable balances (`B...`),
  and liquidity pools (`L...`).
- Slippage and prices are represented in basis points or integer token units;
  contracts must not emit floating point values.

## Value Encoding

`scval_to_json` in `src/ingest/decoder.rs` maps every `ScVal` type to JSON:

- `U128`, `I128`, `U256` and `I256` are exact decimal strings, for example
  `"-57896044618658097711785492504343953926634992332820282019728792003956564819968"`
  for the smallest `I256`.
- `Bytes` is a lowercase hex string.
- The types below are objects with a `type` tag. Names are spelled as in
  Stellar's XDR-JSON.

| `ScVal` | JSON |
|---|---|
| `Error`, raised by a contract | `{"type": "error", "error_type": "contract", "code": 7}` |
| `Error`, raised by the host | `{"type": "error", "error_type": "budget", "code": "exceeded_limit"}` |
| `ContractInstance` | `{"type": "contract_instance", "executable": {...}, "storage": {...}}` |
| `LedgerKeyContractInstance` | `{"type": "ledger_key_contract_instance"}` |
| `LedgerKeyNonce` | `{"type": "ledger_key_nonce", "nonce": ...}`, with the nonce encoded like an `I64` |
| `ExecutableTag` | `{"type": "executable_tag", "tag": "<string>"}` |

- `error_type` is `contract`, `wasm_vm`, `context`, `storage`, `object`,
  `crypto`, `events`, `budget`, `value` or `auth`.
- `code` is the contract's own error number for `contract`, and otherwise
  `arith_domain`, `index_bounds`, `invalid_input`, `missing_value`,
  `existing_value`, `exceeded_limit`, `invalid_action`, `internal_error`,
  `unexpected_type` or `unexpected_size`.
- `executable` is `{"type": "wasm", "hash": "<hex>"}`, `{"type": "stellar_asset"}`
  or `{"type": "external_ref", "owner": "<strkey>", "tag": "<string>"}`.
- `storage` is encoded like any other map, or `null` if the contract has no
  instance storage.

## Events

The decoder's `data` holds the decoded `topics` and the payload as `value`. When
an event is stored, `topics` goes to the `topics` column and `value` to the
`data` column, so `data` in the database and the REST API is the payload alone.

`topics` is `null` for rows that did not come from an envelope payload: stored
`decode_error` rows and decoded bare ScVal payloads without envelope wrapping.
API consumers must treat `topics: null` as valid.

The decoder outputs below are those of the [XDR fixtures](#xdr-fixtures), and a
test compares them.

### `transfer`

Emitted when value moves from one account to another.

| Topic Position | Value | Description |
|---|---|---|
| 0 | `transfer` | Event family |
| 1 | `from` | Sender address |
| 2 | `to` | Recipient address |

Payload:

```json
{
  "asset": "USDC",
  "amount": "10000000"
}
```

Decoder output:

```json
{
  "event_type": "transfer",
  "data": {
    "topics": [
      "transfer",
      "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAFCT4",
      "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAHK3M"
    ],
    "value": {
      "asset": "USDC",
      "amount": "10000000"
    }
  }
}
```

### `mint`

Emitted when new units are issued.

| Topic Position | Value | Description |
|---|---|---|
| 0 | `mint` | Event family |
| 1 | `to` | Recipient address |

Payload:

```json
{
  "asset": "USDC",
  "amount": "50000000"
}
```

Decoder output:

```json
{
  "event_type": "mint",
  "data": {
    "topics": [
      "mint",
      "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAFCT4"
    ],
    "value": {
      "asset": "USDC",
      "amount": "50000000"
    }
  }
}
```

### `swap`

Emitted when one asset is exchanged for another.

| Topic Position | Value | Description |
|---|---|---|
| 0 | `swap` | Event family |
| 1 | `trader` | Address executing the swap |
| 2 | `asset_in` | Input asset code |
| 3 | `asset_out` | Output asset code |

Payload:

```json
{
  "amount_in": "10000000",
  "amount_out": "9960000",
  "max_slippage_bps": 50
}
```

Decoder output:

```json
{
  "event_type": "swap",
  "data": {
    "topics": [
      "swap",
      "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAFCT4",
      "USDC",
      "XLM"
    ],
    "value": {
      "amount_in": "10000000",
      "amount_out": "9960000",
      "max_slippage_bps": 50
    }
  }
}
```

### `approve`

Emitted when an owner approves a spender.

| Topic Position | Value | Description |
|---|---|---|
| 0 | `approve` | Event family |
| 1 | `owner` | Owner address |
| 2 | `spender` | Spender address |

Payload:

```json
{
  "asset": "USDC",
  "amount": "25000000",
  "expires_at_ledger": 1234567
}
```

Decoder output:

```json
{
  "event_type": "approve",
  "data": {
    "topics": [
      "approve",
      "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAFCT4",
      "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAHK3M"
    ],
    "value": {
      "asset": "USDC",
      "amount": "25000000",
      "expires_at_ledger": 1234567
    }
  }
}
```

## Fixture Contract

The sample emitter in `contracts/event-emitter/` emits each canonical event
family with the topic and payload layout above. It is its own crate in the
Cargo workspace, so the indexer binary does not compile it.

### XDR fixtures

`fixtures/event-schema/<event>.b64` is the `ContractEvent` the contract emits in
its own test, as base64 XDR. `fixtures/event-schema/sample-events.json` lists
each fixture with its expected decoder output. Two sets of tests keep the
contract, the fixtures, the decoder and this document in step:

- The contract tests fail if an emitted event differs from its fixture.
- The decoder test runs each fixture through `XdrDecoder::decode` and fails if
  the result differs from `sample-events.json` or from the "Decoder output"
  blocks above.

After changing an event in the contract, regenerate the fixtures from the
repository root and commit the result:

```bash
UPDATE_FIXTURES=1 cargo test -p event-emitter
```

Then update `sample-events.json` and the blocks above until
`cargo test -p soroban-sql-sync sample_contract` passes. Do not edit the `.b64`
files by hand. The output is deterministic, so regenerating without a contract
change leaves them untouched.

### Build and test

The contract builds with the [Stellar CLI](https://developers.stellar.org/docs/tools/cli/install-cli)
and the `wasm32v1-none` target (`rustup target add wasm32v1-none`). From the
repository root:

```bash
cargo test -p event-emitter                     # the four snapshot and fixture tests
stellar contract build --package event-emitter  # writes target/wasm32v1-none/release/event_emitter.wasm
```

### Deploy to testnet and emit events

Deploying the emitter gives the indexer a contract that produces real events to
index:

```bash
# A funded testnet identity to deploy and invoke with.
stellar keys generate emitter-dev --network testnet --fund

stellar contract deploy \
  --wasm target/wasm32v1-none/release/event_emitter.wasm \
  --source-account emitter-dev \
  --network testnet \
  --alias event_emitter

# Emit a `mint` event.
stellar contract invoke --id event_emitter --source-account emitter-dev --network testnet \
  -- emit_mint --to "$(stellar keys address emitter-dev)" --asset USDC --amount 50000000
```

`stellar contract deploy` prints the contract ID (`C...`). Add it to
`CONTRACT_IDS` and the indexer picks the events up on its next poll.
