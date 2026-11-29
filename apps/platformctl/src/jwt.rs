//! Decode (not verify) a JWT payload for display and sanity checks.
//! Verification lives in `crates/auth` (M1); this is only for the CLI.

use anyhow::{Context, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;

pub fn decode_claims(token: &str) -> anyhow::Result<Value> {
    let mut parts = token.split('.');
    let (Some(_header), Some(payload), Some(_sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        bail!("not a JWT (expected three dot-separated parts)");
    };
    let bytes = URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .context("JWT payload is not base64url")?;
    serde_json::from_slice(&bytes).context("JWT payload is not JSON")
}

/// True if `aud` (string or array) contains `audience`.
pub fn has_audience(claims: &Value, audience: &str) -> bool {
    match &claims["aud"] {
        Value::String(s) => s == audience,
        Value::Array(a) => a.iter().any(|v| v.as_str() == Some(audience)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn token(claims: &Value) -> String {
        format!(
            "e30.{}.sig",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap())
        )
    }

    #[test]
    fn decodes_payload() {
        let c = decode_claims(&token(&json!({"iss": "x", "aud": ["a", "b"]}))).unwrap();
        assert_eq!(c["iss"], "x");
        assert!(has_audience(&c, "b"));
        assert!(!has_audience(&c, "c"));
    }

    #[test]
    fn audience_may_be_a_string() {
        assert!(has_audience(
            &json!({"aud": "platform-api"}),
            "platform-api"
        ));
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode_claims("abc").is_err());
        assert!(decode_claims("a.!!!.c").is_err());
    }
}
