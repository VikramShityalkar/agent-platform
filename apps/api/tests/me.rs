//! `GET /v1/me` through the real router with locally signed tokens (M1 AC).

#![allow(clippy::unwrap_used, clippy::expect_used)] // integration-test helpers

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{body::Body, http::Request};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode, jwk::Jwk};
use platform_api::{AppState, app};
use platform_auth::{Verifier, jwks::JwksCache};
use platform_core::{health::Readiness, ids::AgentId};
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

const KEY: &[u8] = include_bytes!("../../../crates/auth/tests/fixtures/test-rsa-a.pem");
const ISS: &str = "http://localhost:8180/realms/agents";

fn now() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

fn sign(claims: &Value) -> String {
    let mut h = Header::new(Algorithm::RS256);
    h.kid = Some("k1".into());
    encode(&h, claims, &EncodingKey::from_rsa_pem(KEY).unwrap()).unwrap()
}

async fn router() -> (axum::Router, MockServer) {
    let server = MockServer::start().await;
    let mut jwk =
        Jwk::from_encoding_key(&EncodingKey::from_rsa_pem(KEY).unwrap(), Algorithm::RS256).unwrap();
    jwk.common.key_id = Some("k1".into());
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "keys": [jwk] })))
        .mount(&server)
        .await;
    let jwks = Arc::new(JwksCache::new(
        reqwest::Client::new(),
        format!("{}/certs", server.uri()),
    ));
    let config = platform_core::config::Config::from_lookup(&|k| match k {
        "AGENT_SECRET_KEK" => Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into()),
        "KEYCLOAK_PROVISIONER_CLIENT_SECRET" => Some("x".into()),
        _ => None,
    })
    .unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://u:p@127.0.0.1:1/db")
        .unwrap();
    let verifier = Arc::new(Verifier::new(jwks, ISS, "platform-api"));
    let state = AppState::build(&config, reqwest::Client::new(), pool, verifier).unwrap();
    (app(Readiness::new("platform-api"), state), server)
}

async fn get_me(app: &axum::Router, token: Option<&str>) -> (u16, Value) {
    let mut req = Request::builder().uri("/v1/me");
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn base(aud: &str) -> Value {
    json!({ "iss": ISS, "aud": aud, "sub": "sub-1", "exp": now() + 300, "iat": now() })
}

#[tokio::test]
async fn user_token_returns_user_principal() {
    let (app, _s) = router().await;
    let mut c = base("platform-api");
    c["preferred_username"] = json!("dev-developer");
    c["principal_type"] = json!("user");
    c["roles"] = json!(["agent-developer", "offline_access", "default-roles-agents"]);
    let (status, body) = get_me(&app, Some(&sign(&c))).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["type"], "user");
    assert_eq!(body["username"], "dev-developer");
    assert_eq!(
        body["roles"],
        json!(["viewer", "agent-operator", "agent-developer"])
    );
    let perms: Vec<&str> = body["permissions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(perms.contains(&"create_agent"));
    assert!(!perms.contains(&"manage_tools"));
}

#[tokio::test]
async fn service_token_returns_service_principal() {
    let (app, _s) = router().await;
    let mut c = base("platform-api");
    c["client_id"] = json!("svc-ci");
    c["azp"] = json!("svc-ci");
    c["principal_type"] = json!("user"); // platform-api-audience scope sets this on svc-* too
    c["roles"] = json!(["agent-operator"]);
    let (status, body) = get_me(&app, Some(&sign(&c))).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["type"], "service");
    assert_eq!(body["client_id"], "svc-ci");
    assert_eq!(body["roles"], json!(["viewer", "agent-operator"]));
}

#[tokio::test]
async fn agent_token_is_forbidden() {
    let (app, _s) = router().await;
    let mut c = base("platform-api");
    let id = AgentId::new();
    c["principal_type"] = json!("agent");
    c["azp"] = json!(format!("agent-{id}"));
    c["client_id"] = c["azp"].clone();
    let (status, body) = get_me(&app, Some(&sign(&c))).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["code"], "forbidden");
}

#[tokio::test]
async fn agent_token_for_gateway_is_unauthenticated_at_api() {
    let (app, _s) = router().await;
    let mut c = base("tool-gateway");
    c["principal_type"] = json!("agent");
    c["azp"] = json!(format!("agent-{}", AgentId::new()));
    let (status, body) = get_me(&app, Some(&sign(&c))).await;
    assert_eq!(status, 401);
    assert_eq!(body["code"], "unauthenticated");
    assert_eq!(body["instance"], "/v1/me");
    assert!(body["request_id"].as_str().unwrap().starts_with("req_"));
}

#[tokio::test]
async fn missing_token_is_401() {
    let (app, _s) = router().await;
    let (status, body) = get_me(&app, None).await;
    assert_eq!(status, 401);
    assert_eq!(body["code"], "unauthenticated");
}

#[tokio::test]
async fn health_needs_no_token() {
    let (app, _s) = router().await;
    let res = app
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
}
