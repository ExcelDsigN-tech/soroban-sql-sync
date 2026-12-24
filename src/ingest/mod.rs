//! Event ingestion pipeline — RPC polling, XDR decoding, data transformation.

pub mod backfill;
pub mod decoder;
pub mod galexie;
pub mod listener;
pub mod redecode;

pub use listener::{EventListener, ListenerStatus};
