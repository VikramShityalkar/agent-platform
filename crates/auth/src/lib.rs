//! Authentication and authorization (doc 02 §5–6).
//!
//! - [`jwks`]: cached Keycloak signing keys (refresh on unknown `kid`, cooldown, background refresh).
//! - [`verify`]: JWT verification pinned to RS256, issuer, audience, 30 s leeway.
//! - [`principal`]: who is calling (user, service, agent) + the axum extractor.
//! - [`policy`]: the single `can()` authorization function. Handlers never check roles directly.
//! - [`token_client`]: client-credentials tokens for agents, cached per (client, scope set).
//! - [`token_exchange`]: delegated tokens via RFC 8693 token exchange (doc 02 §7, M8).

pub mod error;
pub mod jwks;
pub mod policy;
pub mod principal;
pub mod token_client;
pub mod token_exchange;
pub mod verify;

pub use error::AuthError;
pub use policy::{Action, ResourceRef, can};
pub use principal::{Principal, Role};
pub use verify::Verifier;
