//! Data persistence layer — database queries and migrations.

pub mod models;
pub mod repository;

pub use models::ContractEvent;
pub use repository::{
    check_composite_index_usage, EventFilters, EventRepository, QueryPhaseTracker,
    QueryTimeoutError, Redecoded, SyncCheckpoint,
};
