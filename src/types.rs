//! Shared type definitions for events, ledgers, and API responses.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawEvent {
    /// The RPC's unique event id (`getEvents` `id`), used to store each event once.
    pub event_id: String,
    pub ledger_seq: u64,
    /// Ledger close time as returned by the RPC (RFC 3339).
    pub ledger_closed_at: String,
    pub tx_hash: String,
    pub contract_id: String,
    pub xdr_payload: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecodedEvent {
    pub ledger_seq: u64,
    pub tx_hash: String,
    pub contract_id: String,
    pub event_type: String,
    pub data: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub database: String,
    pub ingestion: String,
    pub latest_ledger: Option<u64>,
    /// RFC 3339 UTC timestamp of the last successful ingestion checkpoint.
    /// Null until an ingestion checkpoint is available.
    pub last_refreshed_at: Option<String>,
}
