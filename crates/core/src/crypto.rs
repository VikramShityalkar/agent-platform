//! Agent secret encryption at rest (doc 02 §8, ADR-009): AES-256-GCM with a
//! key-encryption key (KEK) from config. Stored form: `nonce(12) ‖ ciphertext ‖ tag(16)`.
//! The agent id is bound as associated data, so a ciphertext copied to another
//! agent's row does not decrypt.

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, Generate, KeyInit, Payload},
};
use base64::{Engine, engine::general_purpose::STANDARD};

use crate::Secret;

const NONCE_LEN: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CryptoError {
    #[error("KEK must be 32 bytes of standard base64")]
    BadKey,
    #[error("ciphertext was encrypted with KEK `{0}`, which is not configured")]
    UnknownKek(String),
    #[error("ciphertext is malformed or was tampered with")]
    Decrypt,
}

/// Encrypts/decrypts agent secrets with the configured KEK.
#[derive(Clone)]
pub struct SecretBox {
    kek_id: String,
    cipher: Aes256Gcm,
}

impl std::fmt::Debug for SecretBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SecretBox(kek_id={})", self.kek_id)
    }
}

impl SecretBox {
    /// # Errors
    /// [`CryptoError::BadKey`] if `kek_b64` is not 32 bytes of base64.
    pub fn new(kek_id: &str, kek_b64: &Secret) -> Result<Self, CryptoError> {
        let bytes = STANDARD
            .decode(kek_b64.expose())
            .map_err(|_| CryptoError::BadKey)?;
        if bytes.len() != 32 {
            return Err(CryptoError::BadKey);
        }
        let cipher = Aes256Gcm::new_from_slice(&bytes).map_err(|_| CryptoError::BadKey)?;
        Ok(Self {
            kek_id: kek_id.to_owned(),
            cipher,
        })
    }

    #[must_use]
    pub fn kek_id(&self) -> &str {
        &self.kek_id
    }

    /// Encrypt `plaintext`, binding `aad` (the agent id).
    ///
    /// # Errors
    /// Only if the AEAD implementation fails (not expected).
    pub fn encrypt(&self, plaintext: &Secret, aad: &str) -> Result<Vec<u8>, CryptoError> {
        let nonce = Nonce::generate();
        let ct = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext.expose().as_bytes(),
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| CryptoError::Decrypt)?;
        let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
        out.extend_from_slice(nonce.as_slice());
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// Decrypt a value produced by [`Self::encrypt`] with the same KEK and `aad`.
    ///
    /// # Errors
    /// [`CryptoError::UnknownKek`] if `kek_id` differs; [`CryptoError::Decrypt`] if
    /// the data is malformed, tampered with, or bound to another `aad`.
    pub fn decrypt(&self, kek_id: &str, data: &[u8], aad: &str) -> Result<Secret, CryptoError> {
        if kek_id != self.kek_id {
            return Err(CryptoError::UnknownKek(kek_id.to_owned()));
        }
        if data.len() < NONCE_LEN + 16 {
            return Err(CryptoError::Decrypt);
        }
        let (nonce, ct) = data.split_at(NONCE_LEN);
        let nonce = Nonce::try_from(nonce).map_err(|_| CryptoError::Decrypt)?;
        let pt = self
            .cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: ct,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| CryptoError::Decrypt)?;
        String::from_utf8(pt)
            .map(Secret::new)
            .map_err(|_| CryptoError::Decrypt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sb() -> SecretBox {
        SecretBox::new("k1", &Secret::new(STANDARD.encode([7u8; 32]))).unwrap()
    }

    #[test]
    fn round_trip() {
        let b = sb();
        let ct = b.encrypt(&Secret::new("s3cret"), "agt_1").unwrap();
        assert!(!ct.windows(6).any(|w| w == b"s3cret"));
        assert_eq!(b.decrypt("k1", &ct, "agt_1").unwrap().expose(), "s3cret");
    }

    #[test]
    fn nonces_differ() {
        let b = sb();
        let s = Secret::new("x");
        assert_ne!(b.encrypt(&s, "a").unwrap(), b.encrypt(&s, "a").unwrap());
    }

    #[test]
    fn bound_to_agent_id() {
        let b = sb();
        let ct = b.encrypt(&Secret::new("x"), "agt_1").unwrap();
        assert_eq!(b.decrypt("k1", &ct, "agt_2"), Err(CryptoError::Decrypt));
    }

    #[test]
    fn detects_tampering_and_wrong_kek() {
        let b = sb();
        let mut ct = b.encrypt(&Secret::new("x"), "a").unwrap();
        let last = ct.len() - 1;
        ct[last] ^= 1;
        assert_eq!(b.decrypt("k1", &ct, "a"), Err(CryptoError::Decrypt));
        assert_eq!(
            b.decrypt("k2", &ct, "a"),
            Err(CryptoError::UnknownKek("k2".into()))
        );
        assert_eq!(b.decrypt("k1", &[1, 2, 3], "a"), Err(CryptoError::Decrypt));
        let other = SecretBox::new("k1", &Secret::new(STANDARD.encode([8u8; 32]))).unwrap();
        let ct = b.encrypt(&Secret::new("x"), "a").unwrap();
        assert_eq!(other.decrypt("k1", &ct, "a"), Err(CryptoError::Decrypt));
    }

    #[test]
    fn rejects_bad_keys() {
        assert!(SecretBox::new("k", &Secret::new("short")).is_err());
        assert!(SecretBox::new("k", &Secret::new(STANDARD.encode([0u8; 16]))).is_err());
        assert!(!format!("{:?}", sb()).contains("7"));
    }
}
