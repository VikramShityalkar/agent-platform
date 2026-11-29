//! Agent access tokens via client credentials (doc 02 §3.4), cached in memory per
//! (client, scope set) until 60 s before expiry. Never written to Redis or Postgres.
//!
//! Error mapping verified by the M1 spike (docs/spikes/keycloak.md):
//! `invalid_client` / `unauthorized_client` → identity disabled or secret rotated;
//! `invalid_scope` (whole request rejected) → scope mismatch.

use std::{
    collections::{BTreeSet, HashMap},
    time::{Duration, Instant},
};

use platform_core::Secret;
use serde::Deserialize;
use tokio::sync::Mutex;

/// Refresh this long before `exp`.
pub const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    /// Client disabled, deleted or secret rotated (`invalid_client`, `unauthorized_client`).
    #[error("agent identity rejected by Keycloak ({0})")]
    IdentityDisabled(String),
    /// Requested scopes not within the agent's ceiling.
    #[error("requested scopes not granted: {0}")]
    ScopeMismatch(String),
    /// Network failure or 5xx.
    #[error("keycloak unavailable: {0}")]
    Unavailable(String),
    #[error("unexpected token response: {0}")]
    Protocol(String),
}

/// A cached access token. `Debug` never shows the token.
#[derive(Debug, Clone)]
pub struct AgentToken {
    pub access_token: Secret,
    pub scopes: Vec<String>,
    pub expires_at: Instant,
}

#[derive(Deserialize)]
struct TokenOk {
    access_token: String,
    expires_in: u64,
    #[serde(default)]
    scope: String,
}

#[derive(Deserialize)]
struct TokenErr {
    #[serde(default)]
    error: String,
}

type CacheKey = (String, BTreeSet<String>);

pub struct AgentTokenClient {
    http: reqwest::Client,
    token_url: String,
    cache: Mutex<HashMap<CacheKey, AgentToken>>,
}

impl AgentTokenClient {
    #[must_use]
    pub fn new(http: reqwest::Client, token_url: impl Into<String>) -> Self {
        Self {
            http,
            token_url: token_url.into(),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// A token for `client_id` carrying exactly `scopes` (the version's floor).
    ///
    /// # Errors
    /// See [`TokenError`].
    pub async fn token(
        &self,
        client_id: &str,
        secret: &Secret,
        scopes: &[String],
    ) -> Result<AgentToken, TokenError> {
        let wanted: BTreeSet<String> = scopes.iter().cloned().collect();
        let key = (client_id.to_owned(), wanted.clone());
        if let Some(t) = self.cache.lock().await.get(&key)
            && t.expires_at > Instant::now() + EXPIRY_MARGIN
        {
            return Ok(t.clone());
        }

        let scope = wanted.iter().cloned().collect::<Vec<_>>().join(" ");
        let mut form = vec![
            ("grant_type", "client_credentials"),
            ("client_id", client_id),
            ("client_secret", secret.expose()),
        ];
        // An empty `scope=` is rejected as invalid_scope (agents without tools).
        if !scope.is_empty() {
            form.push(("scope", scope.as_str()));
        }
        let res = self
            .http
            .post(&self.token_url)
            .form(&form)
            .send()
            .await
            .map_err(|e| TokenError::Unavailable(e.without_url().to_string()))?;

        let status = res.status();
        if status.is_server_error() {
            return Err(TokenError::Unavailable(format!("status {status}")));
        }
        if !status.is_success() {
            let err: TokenErr = res.json().await.unwrap_or(TokenErr {
                error: String::new(),
            });
            return Err(match err.error.as_str() {
                "invalid_client" | "unauthorized_client" => TokenError::IdentityDisabled(err.error),
                "invalid_scope" => TokenError::ScopeMismatch(scope),
                other => TokenError::Protocol(format!("{status} {other}")),
            });
        }
        let ok: TokenOk = res
            .json()
            .await
            .map_err(|_| TokenError::Protocol("unparseable token response".to_owned()))?;
        let granted: BTreeSet<String> = ok.scope.split_whitespace().map(str::to_owned).collect();
        // Defensive: if Keycloak ever drops a scope silently instead of rejecting.
        let missing: Vec<&String> = wanted.difference(&granted).collect();
        if !missing.is_empty() {
            return Err(TokenError::ScopeMismatch(
                missing.into_iter().cloned().collect::<Vec<_>>().join(" "),
            ));
        }
        let token = AgentToken {
            access_token: Secret::new(ok.access_token),
            scopes: granted.into_iter().collect(),
            expires_at: Instant::now() + Duration::from_secs(ok.expires_in),
        };
        self.cache.lock().await.insert(key, token.clone());
        Ok(token)
    }

    /// Drop cached tokens for a client (after disable or secret rotation).
    pub async fn invalidate(&self, client_id: &str) {
        self.cache.lock().await.retain(|(c, _), _| c != client_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_string_contains, method},
    };

    fn scopes(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| (*x).to_owned()).collect()
    }

    async fn client(server: &MockServer) -> AgentTokenClient {
        AgentTokenClient::new(reqwest::Client::new(), format!("{}/token", server.uri()))
    }

    #[tokio::test]
    async fn caches_per_client_and_scope_set() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("scope=tool%3Acalculator+tool%3Aecho"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "t1", "expires_in": 300, "scope": "tool:echo tool:calculator"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let c = client(&server).await;
        let s = Secret::new("x");
        let a = c
            .token("agent-a", &s, &scopes(&["tool:echo", "tool:calculator"]))
            .await
            .unwrap();
        // Same set, different order: served from cache.
        let b = c
            .token("agent-a", &s, &scopes(&["tool:calculator", "tool:echo"]))
            .await
            .unwrap();
        assert_eq!(a.access_token.expose(), "t1");
        assert_eq!(b.access_token.expose(), "t1");
        assert_eq!(a.scopes, ["tool:calculator", "tool:echo"]);
        assert!(!format!("{a:?}").contains("t1"));
    }

    #[tokio::test]
    async fn short_lived_tokens_are_refetched() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "t", "expires_in": 30, "scope": ""
            })))
            .expect(2)
            .mount(&server)
            .await;
        let c = client(&server).await;
        let s = Secret::new("x");
        c.token("agent-a", &s, &[]).await.unwrap();
        c.token("agent-a", &s, &[]).await.unwrap();
    }

    #[tokio::test]
    async fn maps_keycloak_errors() {
        for (status, error, expect) in [
            (401, "invalid_client", "identity"),
            (401, "unauthorized_client", "identity"),
            (400, "invalid_scope", "scope"),
            (400, "invalid_request", "protocol"),
            (503, "", "unavailable"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(status).set_body_json(json!({ "error": error })),
                )
                .mount(&server)
                .await;
            let err = client(&server)
                .await
                .token("agent-a", &Secret::new("x"), &scopes(&["tool:echo"]))
                .await
                .unwrap_err();
            let kind = match err {
                TokenError::IdentityDisabled(_) => "identity",
                TokenError::ScopeMismatch(_) => "scope",
                TokenError::Protocol(_) => "protocol",
                TokenError::Unavailable(_) => "unavailable",
            };
            assert_eq!(kind, expect, "{status} {error}");
        }
    }

    #[tokio::test]
    async fn silently_dropped_scope_is_a_mismatch() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "t", "expires_in": 300, "scope": "tool:echo"
            })))
            .mount(&server)
            .await;
        let err = client(&server)
            .await
            .token(
                "agent-a",
                &Secret::new("x"),
                &scopes(&["tool:echo", "tool:http_fetch"]),
            )
            .await
            .unwrap_err();
        assert_eq!(err, TokenError::ScopeMismatch("tool:http_fetch".into()));
    }

    #[tokio::test]
    async fn invalidate_forces_refetch() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "t", "expires_in": 300, "scope": ""
            })))
            .expect(2)
            .mount(&server)
            .await;
        let c = client(&server).await;
        let s = Secret::new("x");
        c.token("agent-a", &s, &[]).await.unwrap();
        c.invalidate("agent-a").await;
        c.token("agent-a", &s, &[]).await.unwrap();
    }
}
