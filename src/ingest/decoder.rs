use crate::types::{DecodedEvent, RawEvent};
use anyhow::Result;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use stellar_xdr::{
    ContractEvent, ContractEventBody, ContractExecutable, Int128Parts, Limits, ReadXdr,
    ScContractInstance, ScError, ScErrorCode, ScMap, ScVal, UInt128Parts,
};
use thiserror::Error;
use tracing::warn;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DecodeError {
    #[error("empty XDR payload")]
    EmptyPayload,
    #[error("malformed XDR payload: {0}")]
    MalformedXdr(String),
}

#[derive(Debug, Deserialize)]
struct EnvelopePayload {
    #[serde(default)]
    topic: Vec<String>,
    value: String,
}

pub struct XdrDecoder;

impl XdrDecoder {
    pub fn new() -> Self {
        Self
    }

    pub fn decode(&self, raw: &RawEvent) -> Result<DecodedEvent> {
        let (event_type, data) = self.decode_payload(&raw.xdr_payload)?;

        Ok(DecodedEvent {
            ledger_seq: raw.ledger_seq,
            tx_hash: raw.tx_hash.clone(),
            contract_id: raw.contract_id.clone(),
            event_type,
            data,
        })
    }

    pub fn decode_non_fatal(&self, raw: &RawEvent) -> DecodedEvent {
        match self.decode(raw) {
            Ok(decoded) => decoded,
            Err(err) => {
                crate::metrics::METRICS.decode_error();
                warn!(
                    ledger_seq = raw.ledger_seq,
                    tx_hash = %raw.tx_hash,
                    contract_id = %raw.contract_id,
                    error = %err,
                    "Non-fatal XDR decode error; returning fallback DecodedEvent"
                );
                DecodedEvent {
                    ledger_seq: raw.ledger_seq,
                    tx_hash: raw.tx_hash.clone(),
                    contract_id: raw.contract_id.clone(),
                    event_type: "decode_error".to_string(),
                    data: json!({
                        "error": err.to_string(),
                        "raw_payload": raw.xdr_payload,
                    }),
                }
            }
        }
    }

    /// Decodes a [`RawEvent::xdr_payload`] into its event type and data.
    pub fn decode_payload(&self, payload: &str) -> Result<(String, Value), DecodeError> {
        let payload = payload.trim();
        if payload.is_empty() {
            return Err(DecodeError::EmptyPayload);
        }

        if payload.starts_with('{') {
            let env: EnvelopePayload = serde_json::from_str(payload)
                .map_err(|e| DecodeError::MalformedXdr(e.to_string()))?;
            let mut decoded_topics = Vec::with_capacity(env.topic.len());
            for topic_xdr in &env.topic {
                let sc_val = ScVal::from_xdr_base64(topic_xdr.trim(), Limits::none())
                    .map_err(|e| DecodeError::MalformedXdr(e.to_string()))?;
                decoded_topics.push(scval_to_json(&sc_val)?);
            }
            let value_sc = ScVal::from_xdr_base64(env.value.trim(), Limits::none())
                .map_err(|e| DecodeError::MalformedXdr(e.to_string()))?;
            let decoded_value = scval_to_json(&value_sc)?;
            let event_type = extract_event_type(&decoded_topics);
            return Ok((
                event_type,
                json!({
                    "topics": decoded_topics,
                    "value": decoded_value,
                }),
            ));
        }

        if let Ok(contract_ev) = ContractEvent::from_xdr_base64(payload, Limits::none()) {
            let ContractEventBody::V0(v0) = contract_ev.body;
            let mut decoded_topics = Vec::with_capacity(v0.topics.len());
            for topic_sc in v0.topics.iter() {
                decoded_topics.push(scval_to_json(topic_sc)?);
            }
            let decoded_value = scval_to_json(&v0.data)?;
            let event_type = extract_event_type(&decoded_topics);
            return Ok((
                event_type,
                json!({
                    "topics": decoded_topics,
                    "value": decoded_value,
                }),
            ));
        }

        let sc_val = ScVal::from_xdr_base64(payload, Limits::none())
            .map_err(|e| DecodeError::MalformedXdr(e.to_string()))?;
        let json_val = scval_to_json(&sc_val)?;
        let event_type = match &sc_val {
            ScVal::Symbol(sym) => sym.to_utf8_string_lossy(),
            _ => "scval".to_string(),
        };
        Ok((event_type, json_val))
    }
}

/// Maps an `ScVal` to the JSON documented in docs/event-schema.md ("Value Encoding").
///
/// The match has no catch-all arm on purpose: a variant added by a future
/// protocol must be given a shape here before the crate compiles.
pub fn scval_to_json(val: &ScVal) -> Result<Value, DecodeError> {
    match val {
        ScVal::Void => Ok(Value::Null),
        ScVal::Bool(b) => Ok(Value::Bool(*b)),
        ScVal::U32(n) => Ok(json!(*n)),
        ScVal::I32(n) => Ok(json!(*n)),
        // 64-bit integers are decimal strings: JSON numbers lose precision
        // above 2^53 in JavaScript and similar parsers.
        ScVal::U64(n) => Ok(Value::String(n.to_string())),
        ScVal::I64(n) => Ok(Value::String(n.to_string())),
        ScVal::Timepoint(tp) => Ok(Value::String(tp.0.to_string())),
        ScVal::Duration(dur) => Ok(Value::String(dur.0.to_string())),
        ScVal::U128(parts) => Ok(Value::String(u128_from_parts(parts).to_string())),
        ScVal::I128(parts) => Ok(Value::String(i128_from_parts(parts).to_string())),
        // stellar-xdr prints the 256-bit parts as exact decimal integers.
        ScVal::U256(parts) => Ok(Value::String(parts.to_string())),
        ScVal::I256(parts) => Ok(Value::String(parts.to_string())),
        ScVal::Symbol(sym) => Ok(Value::String(sym.to_utf8_string_lossy())),
        ScVal::String(s) => Ok(Value::String(s.to_utf8_string_lossy())),
        ScVal::Bytes(bytes) => Ok(Value::String(bytes_to_hex(bytes.as_slice()))),
        ScVal::Address(addr) => Ok(Value::String(addr.to_string())),
        ScVal::Vec(opt_vec) => {
            let Some(vec_m) = opt_vec else {
                return Ok(Value::Array(Vec::new()));
            };
            let mut items = Vec::with_capacity(vec_m.len());
            for item in vec_m.iter() {
                items.push(scval_to_json(item)?);
            }
            Ok(Value::Array(items))
        }
        ScVal::Map(opt_map) => {
            let Some(map_m) = opt_map else {
                return Ok(Value::Object(Map::new()));
            };
            scmap_to_json(map_m)
        }
        ScVal::Error(error) => Ok(scerror_to_json(error)),
        ScVal::ContractInstance(instance) => contract_instance_to_json(instance),
        ScVal::LedgerKeyContractInstance => Ok(json!({ "type": "ledger_key_contract_instance" })),
        ScVal::LedgerKeyNonce(key) => Ok(json!({
            "type": "ledger_key_nonce",
            // Encoded like any other i64.
            "nonce": scval_to_json(&ScVal::I64(key.nonce))?,
        })),
        ScVal::ExecutableTag(tag) => Ok(json!({
            "type": "executable_tag",
            "tag": tag.to_utf8_string_lossy(),
        })),
    }
}

fn scmap_to_json(map: &ScMap) -> Result<Value, DecodeError> {
    let mut obj = Map::new();
    for entry in map.iter() {
        let key_json = scval_to_json(&entry.key)?;
        let key_str = match key_json {
            Value::String(s) => s,
            other => other.to_string(),
        };
        let val_json = scval_to_json(&entry.val)?;
        obj.insert(key_str, val_json);
    }
    Ok(Value::Object(obj))
}

/// A contract's own error has the number the contract chose as its `code`;
/// every other error type has a host error code, given by name.
fn scerror_to_json(error: &ScError) -> Value {
    let (error_type, code) = match error {
        ScError::Contract(code) => ("contract", json!(*code)),
        ScError::WasmVm(code) => ("wasm_vm", json!(error_code_name(*code))),
        ScError::Context(code) => ("context", json!(error_code_name(*code))),
        ScError::Storage(code) => ("storage", json!(error_code_name(*code))),
        ScError::Object(code) => ("object", json!(error_code_name(*code))),
        ScError::Crypto(code) => ("crypto", json!(error_code_name(*code))),
        ScError::Events(code) => ("events", json!(error_code_name(*code))),
        ScError::Budget(code) => ("budget", json!(error_code_name(*code))),
        ScError::Value(code) => ("value", json!(error_code_name(*code))),
        ScError::Auth(code) => ("auth", json!(error_code_name(*code))),
    };
    json!({ "type": "error", "error_type": error_type, "code": code })
}

/// Host error code names, spelled as in Stellar's XDR-JSON (SEP-51).
fn error_code_name(code: ScErrorCode) -> &'static str {
    match code {
        ScErrorCode::ArithDomain => "arith_domain",
        ScErrorCode::IndexBounds => "index_bounds",
        ScErrorCode::InvalidInput => "invalid_input",
        ScErrorCode::MissingValue => "missing_value",
        ScErrorCode::ExistingValue => "existing_value",
        ScErrorCode::ExceededLimit => "exceeded_limit",
        ScErrorCode::InvalidAction => "invalid_action",
        ScErrorCode::InternalError => "internal_error",
        ScErrorCode::UnexpectedType => "unexpected_type",
        ScErrorCode::UnexpectedSize => "unexpected_size",
    }
}

fn contract_instance_to_json(instance: &ScContractInstance) -> Result<Value, DecodeError> {
    let executable = match &instance.executable {
        ContractExecutable::Wasm(hash) => {
            json!({ "type": "wasm", "hash": bytes_to_hex(&hash.0) })
        }
        ContractExecutable::StellarAsset => json!({ "type": "stellar_asset" }),
        ContractExecutable::ExternalRef(external) => json!({
            "type": "external_ref",
            "owner": external.executable_owner.to_string(),
            "tag": external.tag.to_utf8_string_lossy(),
        }),
    };
    // Null when the contract has no instance storage, {} when it is empty.
    let storage = instance.storage.as_ref().map(scmap_to_json).transpose()?;
    Ok(json!({ "type": "contract_instance", "executable": executable, "storage": storage }))
}

fn u128_from_parts(parts: &UInt128Parts) -> u128 {
    (u128::from(parts.hi) << 64) | u128::from(parts.lo)
}

fn i128_from_parts(parts: &Int128Parts) -> i128 {
    ((i128::from(parts.hi)) << 64) | (i128::from(parts.lo) & 0xFFFF_FFFF_FFFF_FFFF)
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn extract_event_type(topics: &[Value]) -> String {
    topics
        .first()
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("contract_event")
        .to_string()
}

impl Default for XdrDecoder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stellar_xdr::{
        ClaimableBalanceId, ContractExecutableExternalRef, ContractId, Hash, Int256Parts,
        MuxedEd25519Account, PoolId, ScAddress, ScBytes, ScNonceKey, ScString, ScSymbol, ScVec,
        UInt256Parts, Uint256, VecM, WriteXdr,
    };

    #[test]
    fn sixty_four_bit_integers_encode_as_decimal_strings() {
        use stellar_xdr::{Duration as ScDuration, TimePoint};

        // 2^53 + 1 cannot be represented exactly as an f64 JSON number.
        let beyond_2_53: u64 = (1 << 53) + 1;
        assert_eq!(
            scval_to_json(&ScVal::U64(beyond_2_53)).unwrap(),
            json!("9007199254740993")
        );
        assert_eq!(scval_to_json(&ScVal::U64(0)).unwrap(), json!("0"));
        assert_eq!(
            scval_to_json(&ScVal::U64(u64::MAX)).unwrap(),
            json!("18446744073709551615")
        );
        assert_eq!(
            scval_to_json(&ScVal::I64(i64::MIN)).unwrap(),
            json!("-9223372036854775808")
        );
        assert_eq!(
            scval_to_json(&ScVal::I64(i64::MAX)).unwrap(),
            json!("9223372036854775807")
        );
        assert_eq!(
            scval_to_json(&ScVal::I64(-((1 << 53) + 1))).unwrap(),
            json!("-9007199254740993")
        );
        assert_eq!(
            scval_to_json(&ScVal::Timepoint(TimePoint(u64::MAX))).unwrap(),
            json!("18446744073709551615")
        );
        assert_eq!(
            scval_to_json(&ScVal::Duration(ScDuration(beyond_2_53))).unwrap(),
            json!("9007199254740993")
        );
    }

    #[test]
    fn thirty_two_bit_integers_and_128_bit_integers_keep_their_encoding() {
        assert_eq!(
            scval_to_json(&ScVal::U32(u32::MAX)).unwrap(),
            json!(4_294_967_295_u32)
        );
        assert_eq!(
            scval_to_json(&ScVal::I32(i32::MIN)).unwrap(),
            json!(-2_147_483_648_i32)
        );
        assert_eq!(
            scval_to_json(&ScVal::U128(UInt128Parts { hi: 0, lo: 5 })).unwrap(),
            json!("5")
        );
        assert_eq!(
            scval_to_json(&ScVal::I128(Int128Parts {
                hi: -1,
                lo: u64::MAX
            }))
            .unwrap(),
            json!("-1")
        );
    }

    #[test]
    fn test_decode_symbol_address_integers_bytes_and_vec() {
        let decoder = XdrDecoder::new();

        let topic_sym = ScVal::Symbol(ScSymbol::try_from("transfer").unwrap())
            .to_xdr_base64(Limits::none())
            .unwrap();
        let addr_val = ScVal::Address(ScAddress::Contract(ContractId(Hash([7_u8; 32]))))
            .to_xdr_base64(Limits::none())
            .unwrap();

        let vec_items: VecM<ScVal> = vec![
            ScVal::I128(Int128Parts { hi: 0, lo: 500_000 }),
            ScVal::U128(UInt128Parts { hi: 0, lo: 999_999 }),
            ScVal::Bytes(ScBytes::try_from(vec![0xde, 0xad, 0xbe, 0xef]).unwrap()),
        ]
        .try_into()
        .unwrap();
        let value_xdr = ScVal::Vec(Some(ScVec(vec_items)))
            .to_xdr_base64(Limits::none())
            .unwrap();

        let raw = RawEvent {
            event_id: "0000000042-0000000001".to_string(),
            ledger_seq: 42,
            ledger_closed_at: "2026-04-17T00:00:00Z".to_string(),
            tx_hash: "tx-abc".to_string(),
            contract_id: "CCONTRACT".to_string(),
            xdr_payload: json!({
                "topic": [topic_sym, addr_val],
                "value": value_xdr,
            })
            .to_string(),
        };

        let decoded = decoder
            .decode(&raw)
            .expect("valid XDR envelope should decode");
        assert_eq!(decoded.event_type, "transfer");
        assert_eq!(decoded.ledger_seq, 42);
        assert_eq!(decoded.data["value"][0], json!("500000"));
        assert_eq!(decoded.data["value"][1], json!("999999"));
        assert_eq!(decoded.data["value"][2], json!("deadbeef"));
    }

    #[test]
    fn test_decode_all_legacy_sc_address_strkeys() {
        let hash = Hash([7_u8; 32]);
        let addresses = [
            ScAddress::MuxedAccount(MuxedEd25519Account {
                id: 1,
                ed25519: Uint256([7_u8; 32]),
            }),
            ScAddress::ClaimableBalance(ClaimableBalanceId::ClaimableBalanceIdTypeV0(hash.clone())),
            ScAddress::LiquidityPool(PoolId(hash)),
        ];
        for address in addresses {
            let value = scval_to_json(&ScVal::Address(address)).unwrap();
            assert!(matches!(value, Value::String(ref value) if value.len() > 1));
        }
    }

    #[test]
    fn muxed_account_address_renders_exact_strkey() {
        let address = ScAddress::MuxedAccount(MuxedEd25519Account {
            id: 42,
            ed25519: Uint256([3_u8; 32]),
        });
        let value = scval_to_json(&ScVal::Address(address)).unwrap();
        assert_eq!(
            value,
            Value::String(
                "MABQGAYDAMBQGAYDAMBQGAYDAMBQGAYDAMBQGAYDAMBQGAYDAMBQGAAAAAAAAAAAFI7A6".to_string()
            )
        );
    }

    #[test]
    fn claimable_balance_address_renders_exact_strkey() {
        let address = ScAddress::ClaimableBalance(ClaimableBalanceId::ClaimableBalanceIdTypeV0(
            Hash([4_u8; 32]),
        ));
        let value = scval_to_json(&ScVal::Address(address)).unwrap();
        assert_eq!(
            value,
            Value::String("BAAAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBCQVM".to_string())
        );
    }

    #[test]
    fn liquidity_pool_address_renders_exact_strkey() {
        let address = ScAddress::LiquidityPool(PoolId(Hash([5_u8; 32])));
        let value = scval_to_json(&ScVal::Address(address)).unwrap();
        assert_eq!(
            value,
            Value::String("LACQKBIFAUCQKBIFAUCQKBIFAUCQKBIFAUCQKBIFAUCQKBIFAUCQL3QZ".to_string())
        );
    }

    #[test]
    fn real_testnet_getevents_fixture_decodes_without_error() {
        let decoder = XdrDecoder::new();
        let fixture = include_str!("../../fixtures/backfill/testnet-ledger-6321027/getEvents.json");
        let value: serde_json::Value = serde_json::from_str(fixture).unwrap();
        let events = value["events"].as_array().unwrap();
        assert!(!events.is_empty());

        for ev in events {
            let payload = serde_json::json!({
                "topic": ev["topic"].clone(),
                "value": ev["value"].clone(),
            })
            .to_string();
            let raw = RawEvent {
                event_id: ev["id"].as_str().unwrap().to_string(),
                ledger_seq: ev["ledger"].as_u64().unwrap(),
                ledger_closed_at: ev["ledgerClosedAt"].as_str().unwrap().to_string(),
                tx_hash: ev["txHash"].as_str().unwrap().to_string(),
                contract_id: ev["contractId"].as_str().unwrap().to_string(),
                xdr_payload: payload,
            };

            let decoded = decoder.decode(&raw).unwrap_or_else(|err| {
                panic!("fixture event {} should decode: {err}", raw.event_id)
            });
            assert!(!decoded.event_type.is_empty());
        }
    }

    #[test]
    fn test_decode_non_fatal_handles_malformed_xdr_gracefully() {
        let decoder = XdrDecoder::new();
        let bad_raw = RawEvent {
            event_id: "0000000099-0000000001".to_string(),
            ledger_seq: 99,
            ledger_closed_at: "2026-04-17T00:00:00Z".to_string(),
            tx_hash: "tx-bad".to_string(),
            contract_id: "CCONTRACT".to_string(),
            xdr_payload: "!!!not-valid-base64-xdr!!!".to_string(),
        };

        assert!(decoder.decode(&bad_raw).is_err());
        let fallback = decoder.decode_non_fatal(&bad_raw);
        assert_eq!(fallback.event_type, "decode_error");
        assert_eq!(fallback.ledger_seq, 99);
        assert!(fallback.data["error"].as_str().is_some());
    }

    #[test]
    fn test_scval_address_renders_every_address_variant_as_strkey() {
        use stellar_xdr::{ClaimableBalanceId, MuxedEd25519Account, PoolId, PublicKey, Uint256};
        let cases = [
            (
                ScAddress::Account(stellar_xdr::AccountId(PublicKey::PublicKeyTypeEd25519(
                    Uint256([1; 32]),
                ))),
                'G',
            ),
            (ScAddress::Contract(ContractId(Hash([2; 32]))), 'C'),
            (
                ScAddress::MuxedAccount(MuxedEd25519Account {
                    id: 42,
                    ed25519: Uint256([3; 32]),
                }),
                'M',
            ),
            (
                ScAddress::ClaimableBalance(ClaimableBalanceId::ClaimableBalanceIdTypeV0(Hash(
                    [4; 32],
                ))),
                'B',
            ),
            (ScAddress::LiquidityPool(PoolId(Hash([5; 32]))), 'L'),
        ];
        for (addr, prefix) in cases {
            // Round-trip through base64 XDR, as the listener delivers it.
            let b64 = ScVal::Address(addr).to_xdr_base64(Limits::none()).unwrap();
            let val = ScVal::from_xdr_base64(&b64, Limits::none()).unwrap();
            let json = scval_to_json(&val).unwrap();
            let s = json.as_str().unwrap();
            assert!(s.starts_with(prefix), "{s} should start with {prefix}");
        }
    }

    #[test]
    fn an_undecodable_event_is_counted_but_still_returned() {
        let decoder = XdrDecoder::new();
        let raw = RawEvent {
            event_id: "0000000042-0000000001".to_string(),
            ledger_seq: 42,
            ledger_closed_at: "2026-04-17T00:00:00Z".to_string(),
            tx_hash: "tx-bad".to_string(),
            contract_id: "CCONTRACT".to_string(),
            xdr_payload: "not json".to_string(),
        };
        let before = crate::metrics::METRICS.decode_errors();
        let decoded = decoder.decode_non_fatal(&raw);
        assert_eq!(decoded.ledger_seq, 42);
        // other tests decode in parallel, so check the counter moved rather than by how much
        assert!(crate::metrics::METRICS.decode_errors() > before);
    }

    /// Decodes a value after a round trip through base64 XDR, as the listener delivers it.
    fn decode_over_xdr(value: ScVal) -> Value {
        let b64 = value.to_xdr_base64(Limits::none()).unwrap();
        scval_to_json(&ScVal::from_xdr_base64(&b64, Limits::none()).unwrap()).unwrap()
    }

    #[test]
    fn u256_decodes_to_an_exact_decimal_string() {
        const MAX: u64 = u64::MAX;
        // (hi_hi, hi_lo, lo_hi, lo_lo); expected values computed independently.
        let cases = [
            ((0, 0, 0, 0), "0"),
            ((0, 0, 0, 1), "1"),
            ((0, 0, 0, MAX), "18446744073709551615"), // 2^64 - 1
            ((0, 0, 1, 0), "18446744073709551616"),   // 2^64
            ((0, 0, MAX, MAX), "340282366920938463463374607431768211455"),
            ((0, 1, 0, 0), "340282366920938463463374607431768211456"),
            (
                (0, MAX, MAX, MAX),
                "6277101735386680763835789423207666416102355444464034512895",
            ),
            (
                (1, 0, 0, 0),
                "6277101735386680763835789423207666416102355444464034512896",
            ),
            (
                (1, 2, 3, 4),
                "6277101735386680764516354157049543343084444891548699590660",
            ),
            (
                (MAX, MAX, MAX, MAX),
                "115792089237316195423570985008687907853269984665640564039457584007913129639935",
            ),
        ];
        for ((hi_hi, hi_lo, lo_hi, lo_lo), expected) in cases {
            let value = ScVal::U256(UInt256Parts {
                hi_hi,
                hi_lo,
                lo_hi,
                lo_lo,
            });
            assert_eq!(decode_over_xdr(value), json!(expected));
        }
    }

    #[test]
    fn i256_decodes_to_an_exact_decimal_string() {
        const MAX: u64 = u64::MAX;
        let cases = [
            ((0, 0, 0, 0), "0"),
            ((0, 0, 0, 1), "1"),
            ((-1, MAX, MAX, MAX), "-1"),
            ((0, 0, 0, MAX), "18446744073709551615"), // 2^64 - 1
            ((0, 0, 1, 0), "18446744073709551616"),   // 2^64
            ((-1, MAX, MAX, 0), "-18446744073709551616"), // -2^64
            ((-1, MAX, MAX - 1, MAX), "-18446744073709551617"), // -2^64 - 1
            ((0, 0, MAX, MAX), "340282366920938463463374607431768211455"),
            ((0, 1, 0, 0), "340282366920938463463374607431768211456"),
            ((-1, MAX, 0, 0), "-340282366920938463463374607431768211456"),
            (
                (-1, MAX - 1, MAX, MAX),
                "-340282366920938463463374607431768211457",
            ),
            (
                (0, MAX, MAX, MAX),
                "6277101735386680763835789423207666416102355444464034512895",
            ),
            (
                (1, 0, 0, 0),
                "6277101735386680763835789423207666416102355444464034512896",
            ),
            (
                (-1, 0, 0, 0),
                "-6277101735386680763835789423207666416102355444464034512896",
            ),
            (
                (-2, MAX, MAX, MAX),
                "-6277101735386680763835789423207666416102355444464034512897",
            ),
            (
                (i64::MAX, MAX, MAX, MAX),
                "57896044618658097711785492504343953926634992332820282019728792003956564819967",
            ),
            (
                (i64::MIN, 0, 0, 0),
                "-57896044618658097711785492504343953926634992332820282019728792003956564819968",
            ),
        ];
        for ((hi_hi, hi_lo, lo_hi, lo_lo), expected) in cases {
            let value = ScVal::I256(Int256Parts {
                hi_hi,
                hi_lo,
                lo_hi,
                lo_lo,
            });
            assert_eq!(decode_over_xdr(value), json!(expected));
        }
    }

    #[test]
    fn every_error_type_decodes_with_its_type_and_code() {
        let code = ScErrorCode::InvalidInput;
        let cases = [
            (ScError::WasmVm(code), "wasm_vm"),
            (ScError::Context(code), "context"),
            (ScError::Storage(code), "storage"),
            (ScError::Object(code), "object"),
            (ScError::Crypto(code), "crypto"),
            (ScError::Events(code), "events"),
            (ScError::Budget(code), "budget"),
            (ScError::Value(code), "value"),
            (ScError::Auth(code), "auth"),
        ];
        // One case per XDR variant, plus `Contract` below.
        assert_eq!(cases.len() + 1, ScError::VARIANTS.len());
        for (error, error_type) in cases {
            assert_eq!(
                decode_over_xdr(ScVal::Error(error)),
                json!({ "type": "error", "error_type": error_type, "code": "invalid_input" })
            );
        }
        for code in [0, 10, u32::MAX] {
            assert_eq!(
                decode_over_xdr(ScVal::Error(ScError::Contract(code))),
                json!({ "type": "error", "error_type": "contract", "code": code })
            );
        }
    }

    #[test]
    fn every_host_error_code_decodes_to_its_name() {
        let names = ScErrorCode::VARIANTS
            .map(|code| decode_over_xdr(ScVal::Error(ScError::Auth(code)))["code"].clone());
        assert_eq!(
            json!(names),
            json!([
                "arith_domain",
                "index_bounds",
                "invalid_input",
                "missing_value",
                "existing_value",
                "exceeded_limit",
                "invalid_action",
                "internal_error",
                "unexpected_type",
                "unexpected_size",
            ])
        );
    }

    #[test]
    fn contract_instances_decode_for_every_executable_with_and_without_storage() {
        let symbol = |text: &str| ScVal::Symbol(ScSymbol::try_from(text).unwrap());
        let owner = ScAddress::Contract(ContractId(Hash([0; 32])));
        let executables = [
            (
                ContractExecutable::Wasm(Hash([0xab; 32])),
                json!({ "type": "wasm", "hash": "ab".repeat(32) }),
            ),
            (
                ContractExecutable::StellarAsset,
                json!({ "type": "stellar_asset" }),
            ),
            (
                ContractExecutable::ExternalRef(ContractExecutableExternalRef {
                    executable_owner: owner,
                    tag: ScString("v2".try_into().unwrap()),
                }),
                json!({
                    "type": "external_ref",
                    "owner": "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4",
                    "tag": "v2",
                }),
            ),
        ];
        assert_eq!(executables.len(), ContractExecutable::VARIANTS.len());
        let entries: ScMap = ScMap::sorted_from([
            (symbol("admin"), ScVal::Bool(true)),
            // A value inside storage is decoded like any other.
            (symbol("last"), ScVal::Error(ScError::Contract(3))),
        ])
        .unwrap();
        let storages = [
            (None, Value::Null),
            (Some(ScMap::default()), json!({})),
            (
                Some(entries),
                json!({
                    "admin": true,
                    "last": { "type": "error", "error_type": "contract", "code": 3 },
                }),
            ),
        ];
        for (executable, executable_json) in &executables {
            for (storage, storage_json) in &storages {
                assert_eq!(
                    decode_over_xdr(ScVal::ContractInstance(ScContractInstance {
                        executable: executable.clone(),
                        storage: storage.clone(),
                    })),
                    json!({
                        "type": "contract_instance",
                        "executable": executable_json,
                        "storage": storage_json,
                    })
                );
            }
        }
    }

    #[test]
    fn ledger_keys_decode_as_tagged_objects() {
        assert_eq!(
            decode_over_xdr(ScVal::LedgerKeyContractInstance),
            json!({ "type": "ledger_key_contract_instance" })
        );
        for nonce in [i64::MIN, -1, 0, i64::MAX] {
            // The nonce is encoded exactly as a plain I64 is.
            let encoded = decode_over_xdr(ScVal::I64(nonce));
            let text = encoded.to_string();
            assert_eq!(text.trim_matches('"'), nonce.to_string());
            assert_eq!(
                decode_over_xdr(ScVal::LedgerKeyNonce(ScNonceKey { nonce })),
                json!({ "type": "ledger_key_nonce", "nonce": encoded })
            );
        }
    }

    #[test]
    fn executable_tags_decode_as_tagged_objects() {
        assert_eq!(
            decode_over_xdr(ScVal::ExecutableTag(ScString("v2".try_into().unwrap()))),
            json!({ "type": "executable_tag", "tag": "v2" })
        );
    }

    /// An event whose value used to be stored as `decode_error` now decodes.
    #[test]
    fn an_event_carrying_an_error_value_is_not_a_decode_error() {
        let b64 = |value: ScVal| value.to_xdr_base64(Limits::none()).unwrap();
        let raw = RawEvent {
            event_id: "0000000042-0000000001".to_string(),
            ledger_seq: 42,
            ledger_closed_at: "2026-04-17T00:00:00Z".to_string(),
            tx_hash: "tx".to_string(),
            contract_id: "CCONTRACT".to_string(),
            xdr_payload: json!({
                "topic": [b64(ScVal::Symbol(ScSymbol::try_from("failed").unwrap()))],
                "value": b64(ScVal::Error(ScError::Contract(7))),
            })
            .to_string(),
        };
        let decoded = XdrDecoder::new().decode_non_fatal(&raw);
        assert_eq!(decoded.event_type, "failed");
        assert_eq!(
            decoded.data["value"],
            json!({ "type": "error", "error_type": "contract", "code": 7 })
        );
    }

    /// The JSON blocks under "Decoder output:" in docs/event-schema.md.
    fn documented_outputs() -> Vec<Value> {
        include_str!("../../docs/event-schema.md")
            .split("Decoder output:\n\n```json\n")
            .skip(1)
            .map(|rest| serde_json::from_str(rest.split("```").next().unwrap()).unwrap())
            .collect()
    }

    /// The fixtures are events the sample contract emitted; its own tests check
    /// that they still match. See docs/event-schema.md ("XDR fixtures").
    #[test]
    fn sample_contract_events_decode_to_the_documented_output() {
        let samples: Vec<Value> = serde_json::from_str(include_str!(
            "../../fixtures/event-schema/sample-events.json"
        ))
        .unwrap();
        let mut decoded = Vec::new();
        for sample in &samples {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(sample["xdr_payload"].as_str().unwrap());
            let xdr_payload = std::fs::read_to_string(&path).unwrap();
            // `decode` also accepts a bare ScVal; these must be whole events.
            ContractEvent::from_xdr_base64(xdr_payload.trim(), Limits::none()).unwrap();
            let event = XdrDecoder::new()
                .decode(&RawEvent {
                    event_id: "0000000042-0000000001".to_string(),
                    ledger_seq: 42,
                    ledger_closed_at: "2026-04-17T00:00:00Z".to_string(),
                    tx_hash: "tx".to_string(),
                    contract_id: "CCONTRACT".to_string(),
                    xdr_payload,
                })
                .unwrap();
            assert_eq!(json!(event.event_type), sample["event_type"]);
            assert_eq!(event.data, sample["data"], "{}", event.event_type);
            decoded.push(json!({ "event_type": event.event_type, "data": event.data }));
        }
        let families: Vec<&Value> = decoded.iter().map(|event| &event["event_type"]).collect();
        assert_eq!(families, ["transfer", "mint", "swap", "approve"]);
        assert_eq!(decoded, documented_outputs());
    }
}
