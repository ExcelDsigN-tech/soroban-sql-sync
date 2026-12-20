use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct ContractEvent {
    pub id: i64,
    pub ledger_seq: i64,
    pub tx_hash: String,
    pub contract_id: String,
    pub event_type: Option<String>,
    pub topics: Option<String>,
    pub data: Option<serde_json::Value>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}
