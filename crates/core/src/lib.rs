//! Shared foundation for every platform binary: configuration, prefixed IDs,
//! RFC 9457 problem responses, health endpoints and logging setup.
//!
//! This crate depends on no other internal crate (doc 01 §4).

pub mod agent_config;
pub mod config;
pub mod crypto;
pub mod delegation;
pub mod dto;
pub mod error;
pub mod events;
pub mod health;
pub mod ids;
pub mod metrics;
pub mod scores;
pub mod secret;
pub mod server;
pub mod telemetry;

pub use error::{ApiError, ErrorCode, FieldError};
pub use secret::Secret;
