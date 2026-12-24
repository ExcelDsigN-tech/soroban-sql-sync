//! REST API endpoints for health and event queries.

pub mod errors;
pub mod handlers;

pub use handlers::create_router;
