//! Delegated-token custody (doc 02 §7.1 step 3, doc 05 §3): the API seals the
//! exchanged token into Redis under [`redis_key`] with TTL = token lifetime; only the
//! worker opens it. Never Postgres, logs or Langfuse.
//!
//! Sealed form: `<kek_id>:<base64(nonce ‖ ciphertext ‖ tag)>`, AES-256-GCM with the
//! agent-secret KEK and associated data `delegated:<run_id>`, so a value copied to
//! another run's key (or mistaken for an agent secret) does not decrypt.

use base64::{Engine, engine::general_purpose::STANDARD};

use crate::{
    Secret,
    crypto::{CryptoError, SecretBox},
};

/// Delegated runs must keep this much token lifetime in reserve (doc 02 §7.3):
/// `limits.timeout_seconds` is clamped to `expires_in − DELEGATION_MARGIN_SECS`.
pub const DELEGATION_MARGIN_SECS: u64 = 30;

/// Shortest clamped timeout worth starting a delegated run with.
pub const MIN_DELEGATED_TIMEOUT_SECS: u64 = 10;

#[must_use]
pub fn redis_key(run_id: &str) -> String {
    format!("run:{run_id}:delegated")
}

fn aad(run_id: &str) -> String {
    format!("delegated:{run_id}")
}

/// Encrypt `token` for `run_id`.
///
/// # Errors
/// Only if the AEAD implementation fails (not expected).
pub fn seal(sb: &SecretBox, token: &Secret, run_id: &str) -> Result<String, CryptoError> {
    let ct = sb.encrypt(token, &aad(run_id))?;
    Ok(format!("{}:{}", sb.kek_id(), STANDARD.encode(ct)))
}

/// Decrypt a value produced by [`seal`] for the same `run_id`.
///
/// # Errors
/// [`CryptoError::Decrypt`] if malformed, tampered with or sealed for another run;
/// [`CryptoError::UnknownKek`] if sealed with a KEK that is not configured.
pub fn open(sb: &SecretBox, sealed: &str, run_id: &str) -> Result<Secret, CryptoError> {
    let (kek_id, b64) = sealed.split_once(':').ok_or(CryptoError::Decrypt)?;
    let ct = STANDARD.decode(b64).map_err(|_| CryptoError::Decrypt)?;
    sb.decrypt(kek_id, &ct, &aad(run_id))
}

/// `limits.timeout_seconds` for a delegated run: never past the token's lifetime
/// minus the margin. `None` if too little lifetime is left to start the run.
#[must_use]
pub fn clamp_timeout(requested_secs: u64, token_expires_in: u64) -> Option<u64> {
    let ceiling = token_expires_in.saturating_sub(DELEGATION_MARGIN_SECS);
    let t = requested_secs.min(ceiling);
    (t >= MIN_DELEGATED_TIMEOUT_SECS).then_some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sb() -> SecretBox {
        SecretBox::new("k1", &Secret::new(STANDARD.encode([9u8; 32]))).unwrap()
    }

    #[test]
    fn seal_round_trip_bound_to_run() {
        let b = sb();
        let sealed = seal(&b, &Secret::new("eyJ.tok.sig"), "run_1").unwrap();
        assert!(sealed.starts_with("k1:"));
        assert!(!sealed.contains("eyJ"));
        assert_eq!(open(&b, &sealed, "run_1").unwrap().expose(), "eyJ.tok.sig");
        assert_eq!(open(&b, &sealed, "run_2"), Err(CryptoError::Decrypt));
        assert_eq!(open(&b, "garbage", "run_1"), Err(CryptoError::Decrypt));
        assert_eq!(open(&b, "k1:!!!", "run_1"), Err(CryptoError::Decrypt));
    }

    #[test]
    fn agent_secret_ciphertext_does_not_open_as_delegated() {
        let b = sb();
        // Agent secrets bind the agent id; delegated tokens bind `delegated:<run>`.
        let ct = b.encrypt(&Secret::new("x"), "run_1").unwrap();
        let forged = format!("k1:{}", STANDARD.encode(ct));
        assert_eq!(open(&b, &forged, "run_1"), Err(CryptoError::Decrypt));
    }

    #[test]
    fn timeout_is_clamped_to_token_lifetime() {
        assert_eq!(clamp_timeout(120, 300), Some(120));
        assert_eq!(clamp_timeout(600, 300), Some(270));
        assert_eq!(clamp_timeout(600, 39), None);
        assert_eq!(clamp_timeout(600, 40), Some(10));
        assert_eq!(clamp_timeout(5, 300), None);
        assert_eq!(redis_key("run_1"), "run:run_1:delegated");
    }
}
