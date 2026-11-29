//! Delegated tokens via Standard Token Exchange (RFC 8693, doc 02 §7.1).
//!
//! `platform-api` (the requester) swaps a user's access token (`aud ∋ platform-api`)
//! for a downscoped token with `aud = tool-gateway`. The result is never cached here:
//! the API encrypts it into Redis for the worker (doc 05 §3), and nothing else keeps it.
//!
//! Keycloak behavior and error shapes: `docs/spikes/keycloak-token-exchange.md`.

use std::collections::BTreeSet;

use platform_core::Secret;
use serde::Deserialize;

pub const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
pub const ACCESS_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExchangeError {
    /// The user's token was not accepted (expired, revoked, wrong audience, user disabled).
    #[error("subject token rejected ({0})")]
    SubjectRejected(String),
    /// Keycloak refused the requested audience or scopes.
    #[error("requested audience or scopes not permitted ({0})")]
    NotPermitted(String),
    /// `platform-api` itself was rejected (secret wrong, token exchange disabled).
    #[error("token exchange misconfigured ({0})")]
    Misconfigured(String),
    /// Network failure or 5xx.
    #[error("keycloak unavailable: {0}")]
    Unavailable(String),
    #[error("unexpected token response: {0}")]
    Protocol(String),
}

/// An exchanged token. `Debug` never shows the token.
#[derive(Debug, Clone)]
pub struct DelegatedToken {
    pub access_token: Secret,
    /// Granted scopes (space-separated `scope` of the response).
    pub scopes: Vec<String>,
    /// Lifetime in seconds as reported by Keycloak.
    pub expires_in: u64,
}

#[derive(Deserialize)]
struct ExchangeOk {
    access_token: String,
    expires_in: u64,
    #[serde(default)]
    scope: String,
}

#[derive(Deserialize, Default)]
struct ExchangeErr {
    #[serde(default)]
    error: String,
    #[serde(default)]
    error_description: String,
}

pub struct TokenExchanger {
    http: reqwest::Client,
    token_url: String,
    client_id: String,
    client_secret: Secret,
}

impl TokenExchanger {
    #[must_use]
    pub fn new(
        http: reqwest::Client,
        token_url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: Secret,
    ) -> Self {
        Self {
            http,
            token_url: token_url.into(),
            client_id: client_id.into(),
            client_secret,
        }
    }

    /// Exchange `subject` (a user access token) for a token valid at `audience`
    /// carrying exactly `scopes`.
    ///
    /// # Errors
    /// See [`ExchangeError`]. A scope Keycloak silently dropped is [`ExchangeError::NotPermitted`].
    pub async fn exchange(
        &self,
        subject: &Secret,
        audience: &str,
        scopes: &[String],
    ) -> Result<DelegatedToken, ExchangeError> {
        let wanted: BTreeSet<&str> = scopes.iter().map(String::as_str).collect();
        let scope = wanted.iter().copied().collect::<Vec<_>>().join(" ");
        let mut form = vec![
            ("grant_type", GRANT_TYPE),
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.expose()),
            ("subject_token", subject.expose()),
            ("subject_token_type", ACCESS_TOKEN_TYPE),
            ("requested_token_type", ACCESS_TOKEN_TYPE),
            ("audience", audience),
        ];
        // An empty `scope=` is rejected as invalid_scope (same as client credentials).
        if !scope.is_empty() {
            form.push(("scope", scope.as_str()));
        }
        let res = self
            .http
            .post(&self.token_url)
            .form(&form)
            .send()
            .await
            .map_err(|e| ExchangeError::Unavailable(e.without_url().to_string()))?;
        let status = res.status();
        if status.is_server_error() {
            return Err(ExchangeError::Unavailable(format!("status {status}")));
        }
        if !status.is_success() {
            let err: ExchangeErr = res.json().await.unwrap_or_default();
            // `error_description` is Keycloak's own text; it never echoes the token.
            let what = format!("{} {}", err.error, err.error_description)
                .trim()
                .to_owned();
            // Keycloak 26.8 (spike): a bad, expired, logged-out or disabled user's token is
            // `400 invalid_request "Invalid token"`; a subject whose `aud` lacks the requester
            // is `403 access_denied`; an unassigned scope is `400 invalid_scope`; exchange
            // disabled / audience unavailable are other `invalid_request`s; a bad secret is
            // `401 unauthorized_client`, an unknown audience `400 invalid_client`.
            return Err(match err.error.as_str() {
                "invalid_request" if err.error_description.starts_with("Invalid token") => {
                    ExchangeError::SubjectRejected(what)
                }
                "invalid_token" | "invalid_grant" | "access_denied" => {
                    ExchangeError::SubjectRejected(what)
                }
                "invalid_scope" | "invalid_target" => ExchangeError::NotPermitted(what),
                "invalid_client" | "unauthorized_client" | "invalid_request" => {
                    ExchangeError::Misconfigured(what)
                }
                _ => ExchangeError::Protocol(format!("{status} {what}")),
            });
        }
        let ok: ExchangeOk = res
            .json()
            .await
            .map_err(|_| ExchangeError::Protocol("unparseable token response".to_owned()))?;
        let granted: BTreeSet<String> = ok.scope.split_whitespace().map(str::to_owned).collect();
        let missing: Vec<&str> = wanted
            .iter()
            .copied()
            .filter(|s| !granted.contains(*s))
            .collect();
        if !missing.is_empty() {
            return Err(ExchangeError::NotPermitted(format!(
                "scopes not granted: {}",
                missing.join(" ")
            )));
        }
        Ok(DelegatedToken {
            access_token: Secret::new(ok.access_token),
            scopes: granted.into_iter().collect(),
            expires_in: ok.expires_in,
        })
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

    fn exchanger(server: &MockServer) -> TokenExchanger {
        TokenExchanger::new(
            reqwest::Client::new(),
            format!("{}/token", server.uri()),
            "platform-api",
            Secret::new("s3cret"),
        )
    }

    fn scopes(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| (*x).to_owned()).collect()
    }

    #[tokio::test]
    async fn sends_rfc8693_form_and_returns_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains(
                "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange",
            ))
            .and(body_string_contains("client_id=platform-api"))
            .and(body_string_contains("subject_token=user-tok"))
            .and(body_string_contains(
                "subject_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token",
            ))
            .and(body_string_contains("audience=tool-gateway"))
            .and(body_string_contains("scope=tool%3Acalculator+tool%3Aecho"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "delegated", "expires_in": 300,
                "scope": "profile tool:echo tool:calculator", "issued_token_type": ACCESS_TOKEN_TYPE
            })))
            .expect(1)
            .mount(&server)
            .await;
        let t = exchanger(&server)
            .exchange(
                &Secret::new("user-tok"),
                "tool-gateway",
                &scopes(&["tool:echo", "tool:calculator"]),
            )
            .await
            .unwrap();
        assert_eq!(t.access_token.expose(), "delegated");
        assert_eq!(t.expires_in, 300);
        assert!(t.scopes.contains(&"tool:echo".to_owned()));
        assert!(!format!("{t:?}").contains("delegated\""));
    }

    #[tokio::test]
    async fn no_scope_param_without_scopes() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "d", "expires_in": 300, "scope": ""
            })))
            .mount(&server)
            .await;
        exchanger(&server)
            .exchange(&Secret::new("u"), "tool-gateway", &[])
            .await
            .unwrap();
        let reqs = server.received_requests().await.unwrap();
        let body = String::from_utf8_lossy(&reqs[0].body);
        assert!(!body.contains("scope="), "{body}");
    }

    #[tokio::test]
    async fn dropped_scope_is_not_permitted() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "d", "expires_in": 300, "scope": "tool:echo"
            })))
            .mount(&server)
            .await;
        let err = exchanger(&server)
            .exchange(
                &Secret::new("u"),
                "tool-gateway",
                &scopes(&["tool:echo", "tool:http_fetch"]),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ExchangeError::NotPermitted(m) if m.contains("tool:http_fetch")));
    }

    #[tokio::test]
    async fn maps_keycloak_errors() {
        // Shapes recorded from Keycloak 26.8 (docs/spikes/keycloak-token-exchange.md).
        for (status, error, desc, expect) in [
            (400, "invalid_request", "Invalid token", "subject"),
            (
                403,
                "access_denied",
                "Client is not within the token audience",
                "subject",
            ),
            (
                400,
                "invalid_scope",
                "Invalid scopes: tool:echo",
                "not_permitted",
            ),
            (
                400,
                "invalid_request",
                "Standard token exchange is not enabled for the requested client",
                "misconfigured",
            ),
            (
                400,
                "invalid_request",
                "Requested audience not available: tool-gateway",
                "misconfigured",
            ),
            (
                401,
                "unauthorized_client",
                "Invalid client or Invalid client credentials",
                "misconfigured",
            ),
            (400, "invalid_client", "Audience not found", "misconfigured"),
            (400, "invalid_grant", "", "subject"),
            (400, "something_else", "", "protocol"),
            (502, "", "", "unavailable"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_json(json!({ "error": error, "error_description": desc })),
                )
                .mount(&server)
                .await;
            let err = exchanger(&server)
                .exchange(&Secret::new("u"), "tool-gateway", &scopes(&["tool:echo"]))
                .await
                .unwrap_err();
            let kind = match err {
                ExchangeError::SubjectRejected(_) => "subject",
                ExchangeError::NotPermitted(_) => "not_permitted",
                ExchangeError::Misconfigured(_) => "misconfigured",
                ExchangeError::Unavailable(_) => "unavailable",
                ExchangeError::Protocol(_) => "protocol",
            };
            assert_eq!(kind, expect, "{status} {error} {desc}");
        }
    }
}
