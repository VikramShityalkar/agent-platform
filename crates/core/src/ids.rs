//! Prefixed, sortable IDs in the TypeID format: `<prefix>_<26 chars>`, where the
//! suffix is a UUIDv7 encoded in lowercase Crockford base32 (doc 04 §1).
//!
//! Example: `agt_01jd8x3k4m5n6p7q8r9s0t1v2w`.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
const SUFFIX_LEN: usize = 26;

/// Why a string is not a valid ID.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdError {
    #[error("expected prefix `{expected}_`")]
    WrongPrefix { expected: &'static str },
    #[error("suffix must be 26 base32 characters")]
    BadLength,
    #[error("suffix contains a character outside the base32 alphabet")]
    BadCharacter,
    #[error("suffix overflows 128 bits (first character must be 0-7)")]
    Overflow,
}

/// Encode 128 bits as 26 base32 characters (2 padding bits at the front).
#[must_use]
pub fn encode_suffix(uuid: Uuid) -> String {
    let mut value = uuid.as_u128();
    let mut out = [0u8; SUFFIX_LEN];
    for slot in out.iter_mut().rev() {
        *slot = ALPHABET[(value & 0x1f) as usize];
        value >>= 5;
    }
    // Every byte comes from ALPHABET, which is ASCII.
    out.iter().map(|&b| char::from(b)).collect()
}

/// Decode a 26-character base32 suffix back into a UUID.
///
/// # Errors
/// Returns [`IdError`] when the length, characters or range are invalid.
pub fn decode_suffix(suffix: &str) -> Result<Uuid, IdError> {
    if suffix.len() != SUFFIX_LEN {
        return Err(IdError::BadLength);
    }
    let bytes = suffix.as_bytes();
    if bytes[0] > b'7' {
        return Err(IdError::Overflow);
    }
    let mut value: u128 = 0;
    for &b in bytes {
        let digit = ALPHABET
            .iter()
            .position(|&a| a == b)
            .ok_or(IdError::BadCharacter)?;
        value = (value << 5) | digit as u128;
    }
    Ok(Uuid::from_u128(value))
}

/// Defines a typed ID with a fixed prefix.
macro_rules! typed_id {
    ($(#[$meta:meta])* $name:ident, $prefix:literal) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Uuid);

        impl $name {
            pub const PREFIX: &'static str = $prefix;

            /// A new, time-ordered ID.
            #[must_use]
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            #[must_use]
            pub fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            #[must_use]
            pub fn uuid(&self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}_{}", $prefix, encode_suffix(self.0))
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, f)
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                let suffix = s
                    .strip_prefix($prefix)
                    .and_then(|rest| rest.strip_prefix('_'))
                    .ok_or(IdError::WrongPrefix { expected: $prefix })?;
                decode_suffix(suffix).map(Self)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

typed_id!(
    /// Agent (`agt_`).
    AgentId,
    "agt"
);
typed_id!(
    /// Run (`run_`).
    RunId,
    "run"
);
typed_id!(
    /// Thread (`thr_`).
    ThreadId,
    "thr"
);
typed_id!(
    /// Tool (`tool_`).
    ToolId,
    "tool"
);
typed_id!(
    /// Evaluation (`evl_`).
    EvaluationId,
    "evl"
);
typed_id!(
    /// Human feedback (`fb_`).
    FeedbackId,
    "fb"
);
typed_id!(
    /// Run step (`stp_`).
    StepId,
    "stp"
);
typed_id!(
    /// HTTP request (`req_`).
    RequestId,
    "req"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_string() {
        let id = AgentId::new();
        let s = id.to_string();
        assert!(s.starts_with("agt_"));
        assert_eq!(s.len(), 4 + SUFFIX_LEN);
        assert_eq!(s.parse::<AgentId>(), Ok(id));
    }

    #[test]
    fn known_vector_matches_typeid_spec() {
        // From the TypeID spec test vectors.
        let uuid = Uuid::parse_str("01890a5d-ac96-774b-bcce-b302099a8057").unwrap();
        assert_eq!(encode_suffix(uuid), "01h455vb4pex5vsknk084sn02q");
        assert_eq!(decode_suffix("01h455vb4pex5vsknk084sn02q"), Ok(uuid));
    }

    #[test]
    fn nil_and_max() {
        assert_eq!(encode_suffix(Uuid::nil()), "00000000000000000000000000");
        assert_eq!(encode_suffix(Uuid::max()), "7zzzzzzzzzzzzzzzzzzzzzzzzz");
    }

    #[test]
    fn rejects_wrong_prefix() {
        let run = RunId::new().to_string();
        assert_eq!(
            run.parse::<AgentId>(),
            Err(IdError::WrongPrefix { expected: "agt" })
        );
        assert!("agt01h455vb4pex5vsknk084sn02q".parse::<AgentId>().is_err());
    }

    #[test]
    fn rejects_bad_suffixes() {
        assert_eq!("agt_abc".parse::<AgentId>(), Err(IdError::BadLength));
        assert_eq!(
            "agt_8zzzzzzzzzzzzzzzzzzzzzzzzz".parse::<AgentId>(),
            Err(IdError::Overflow)
        );
        assert_eq!(
            "agt_0000000000000000000000000u".parse::<AgentId>(),
            Err(IdError::BadCharacter)
        );
        assert_eq!(
            "agt_0000000000000000000000000U".parse::<AgentId>(),
            Err(IdError::BadCharacter)
        );
    }

    #[test]
    fn ids_sort_by_creation_time() {
        let a = RunId::new();
        let b = RunId::new();
        assert!(a.to_string() < b.to_string());
    }

    #[test]
    fn serde_uses_string_form() {
        let id = ThreadId::new();
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, format!("\"{id}\""));
        let back: ThreadId = serde_json::from_str(&json).unwrap();
        assert_eq!(back, id);
        assert!(serde_json::from_str::<AgentId>(&json).is_err());
    }
}
