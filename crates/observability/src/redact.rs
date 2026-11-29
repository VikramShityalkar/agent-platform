//! Redaction applied to every value before export (doc 06 §3.3) — always on.
//!
//! - Values of keys matching `authorization|token|secret|password|api[_-]?key|cookie`
//!   (case-insensitive) are replaced.
//! - Strings are scrubbed of JWTs (`eyJ….….…`), Anthropic keys (`sk-ant-…`),
//!   Langfuse secret keys (`sk-lf-…`) and `Bearer <token>` values.
//! - `metadata_only` agents export `{redacted, bytes, sha256}` instead of content.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub const REDACTED: &str = "[REDACTED]";

fn sensitive_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    [
        "authorization",
        "token",
        "secret",
        "password",
        "apikey",
        "api_key",
        "api-key",
        "cookie",
        "x-delegated-token",
    ]
    .iter()
    .any(|s| k.contains(s))
}

fn is_b64url(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '='
}

/// Replace secret-looking substrings in free text.
#[must_use]
pub fn scrub_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let rest: String = chars[i..chars.len().min(i + 8)].iter().collect();
        // JWT: eyJ<b64url>.<b64url>.<b64url>
        if rest.starts_with("eyJ") {
            let mut j = i;
            let mut dots = 0;
            while j < chars.len() && (is_b64url(chars[j]) || (chars[j] == '.' && dots < 2)) {
                if chars[j] == '.' {
                    dots += 1;
                }
                j += 1;
            }
            if dots == 2 && j - i > 20 {
                out.push_str(REDACTED);
                i = j;
                continue;
            }
        }
        // Provider / Langfuse secret keys.
        if rest.starts_with("sk-ant-") || rest.starts_with("sk-lf-") {
            let mut j = i;
            while j < chars.len() && (is_b64url(chars[j]) || chars[j] == '-') {
                j += 1;
            }
            out.push_str(REDACTED);
            i = j;
            continue;
        }
        // "Bearer <token>"
        if rest.starts_with("Bearer ") || rest.starts_with("bearer ") {
            let mut j = i + 7;
            while j < chars.len() && !chars[j].is_whitespace() && chars[j] != '"' {
                j += 1;
            }
            if j > i + 7 {
                out.push_str("Bearer ");
                out.push_str(REDACTED);
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Recursively redact a JSON value.
#[must_use]
pub fn redact(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(scrub_str(s)),
        Value::Array(a) => Value::Array(a.iter().map(redact).collect()),
        Value::Object(o) => {
            let mut m = Map::with_capacity(o.len());
            for (k, val) in o {
                if sensitive_key(k) && !val.is_null() {
                    m.insert(k.clone(), Value::String(REDACTED.into()));
                } else {
                    m.insert(k.clone(), redact(val));
                }
            }
            Value::Object(m)
        }
        other => other.clone(),
    }
}

/// Content placeholder for `tracing.content = metadata_only` (doc 06 §3.2).
#[must_use]
pub fn metadata_only(v: &Value) -> Value {
    let bytes = v.to_string();
    json!({ "redacted": true, "bytes": bytes.len(), "sha256": hex::encode(Sha256::digest(bytes.as_bytes())) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const JWT: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.c2lnbmF0dXJlLXZhbHVlLWhlcmU";

    #[test]
    fn scrubs_secrets_in_text() {
        let s = format!(
            "token {JWT} key sk-ant-api03-abcDEF_123 lf sk-lf-0011aabb and Bearer abc.def-ghi ok"
        );
        let out = scrub_str(&s);
        assert!(!out.contains("eyJhbGci"), "{out}");
        assert!(!out.contains("sk-ant-api03"), "{out}");
        assert!(!out.contains("sk-lf-0011"), "{out}");
        assert!(!out.contains("abc.def-ghi"), "{out}");
        assert!(out.ends_with(" ok"));
        assert_eq!(
            scrub_str("plain eyJ text and sk- words"),
            "plain eyJ text and sk- words"
        );
    }

    #[test]
    fn redacts_sensitive_keys_recursively() {
        let v = json!({
            "Authorization": "Bearer x",
            "nested": { "client_secret": "s3", "apiKey": "k", "list": [{ "password": "p" }, JWT] },
            "X-Delegated-Token": "t",
            "text": "fine", "count": 3, "token_count": null
        });
        let r = redact(&v);
        assert_eq!(r["Authorization"], REDACTED);
        assert_eq!(r["nested"]["client_secret"], REDACTED);
        assert_eq!(r["nested"]["apiKey"], REDACTED);
        assert_eq!(r["nested"]["list"][0]["password"], REDACTED);
        assert_eq!(r["nested"]["list"][1], REDACTED);
        assert_eq!(r["X-Delegated-Token"], REDACTED);
        assert_eq!(
            (r["text"].as_str(), r["count"].as_i64()),
            (Some("fine"), Some(3))
        );
        assert!(r["token_count"].is_null());
    }

    #[test]
    fn metadata_only_hides_content() {
        let m = metadata_only(&json!({ "text": "private" }));
        assert_eq!(m["redacted"], true);
        assert_eq!(m["sha256"].as_str().unwrap().len(), 64);
        assert!(!m.to_string().contains("private"));
    }
}
