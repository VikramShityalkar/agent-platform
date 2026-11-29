//! `platform-worker` library: the agent loop, the run executor and the queue
//! service loops, split from `main.rs` so integration tests can drive them.

pub mod agent_loop;
pub mod evaluation;
pub mod executor;
pub mod scoring;
pub mod service;
