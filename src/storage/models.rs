use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct ContractEvent {
    pub id: i64,
    /// The RPC event id, when known. Older rows stored before this field
    /// existed may not have one.
    pub event_id: Option<String>,
    pub ledger_seq: i64,
    pub tx_hash: String,
    pub contract_id: String,
    pub event_type: Option<String>,
    pub topics: Option<String>,
    pub data: Option<serde_json::Value>,
    /// When the ledger closed (from `ledgers.timestamp`), when known.
    #[serde(with = "crate::timestamps::option")]
    pub ledger_closed_at: Option<OffsetDateTime>,
    /// When this row was inserted by the indexer.
    #[serde(with = "crate::timestamps")]
    pub created_at: OffsetDateTime,
}
