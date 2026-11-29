//! JWT verification, including the negative cases from doc 07 §6, against a
//! wiremock JWKS. Keys in `tests/fixtures` are test-only, generated for this suite.

#![allow(clippy::unwrap_used, clippy::expect_used)] // integration-test helpers

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{Router, body::Body, extract::FromRef, http::Request, routing::get};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode, jwk::Jwk};
use platform_auth::{AuthError, Principal, Verifier, jwks::JwksCache};
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

const KEY_A: &[u8] = include_bytes!("fixtures/test-rsa-a.pem");
const KEY_B: &[u8] = include_bytes!("fixtures/test-rsa-b.pem");
const ISS: &str = "http://localhost:8180/realms/agents";
const AUD: &str = "platform-api";

fn now() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

fn jwk(pem: &[u8], kid: &str) -> Value {
    let key = EncodingKey::from_rsa_pem(pem).unwrap();
    let mut jwk = Jwk::from_encoding_key(&key, Algorithm::RS256).unwrap();
    jwk.common.key_id = Some(kid.to_owned());
    serde_json::to_value(jwk).unwrap()
}

fn sign(pem: &[u8], kid: Option<&str>, claims: &Value) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = kid.map(str::to_owned);
    encode(&header, claims, &EncodingKey::from_rsa_pem(pem).unwrap()).unwrap()
}

fn user_claims() -> Value {
    json!({
        "iss": ISS, "aud": [AUD, "account"], "sub": "user-1",
        "exp": now() + 300, "iat": now(),
        "preferred_username": "dev-developer", "principal_type": "user",
        "roles": ["agent-developer", "offline_access"]
    })
}

struct Fixture {
    server: MockServer,
    verifier: Verifier,
}

async fn fixture() -> Fixture {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "keys": [jwk(KEY_A, "kid-a")] })),
        )
        .mount(&server)
        .await;
    let jwks = Arc::new(JwksCache::new(
        reqwest::Client::new(),
        format!("{}/certs", server.uri()),
    ));
    Fixture {
        verifier: Verifier::new(jwks, ISS, AUD),
        server,
    }
}

#[tokio::test]
async fn accepts_valid_user_token() {
    let f = fixture().await;
    let claims = f
        .verifier
        .verify(&sign(KEY_A, Some("kid-a"), &user_claims()))
        .await
        .unwrap();
    let p = Principal::from_claims(&claims).unwrap();
    assert_eq!(p.kind(), "user");
    assert_eq!(p.sub(), "user-1");
}

#[tokio::test]
async fn accepts_string_audience() {
    // Keycloak emits a plain string when there is a single audience (spike #11).
    let f = fixture().await;
    let mut c = user_claims();
    c["aud"] = json!(AUD);
    assert!(
        f.verifier
            .verify(&sign(KEY_A, Some("kid-a"), &c))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn rejects_expired() {
    let f = fixture().await;
    let mut c = user_claims();
    c["exp"] = json!(now() - 31 - 5);
    assert_eq!(
        f.verifier
            .verify(&sign(KEY_A, Some("kid-a"), &c))
            .await
            .unwrap_err(),
        AuthError::Expired
    );
}

#[tokio::test]
async fn allows_30s_clock_skew() {
    let f = fixture().await;
    let mut c = user_claims();
    c["exp"] = json!(now() - 10);
    assert!(
        f.verifier
            .verify(&sign(KEY_A, Some("kid-a"), &c))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn rejects_not_yet_valid() {
    let f = fixture().await;
    let mut c = user_claims();
    c["nbf"] = json!(now() + 120);
    assert!(matches!(
        f.verifier.verify(&sign(KEY_A, Some("kid-a"), &c)).await,
        Err(AuthError::Invalid(_))
    ));
}

#[tokio::test]
async fn rejects_wrong_audience() {
    // e.g. an agent token (aud tool-gateway) presented to the API.
    let f = fixture().await;
    let mut c = user_claims();
    c["aud"] = json!("tool-gateway");
    assert_eq!(
        f.verifier
            .verify(&sign(KEY_A, Some("kid-a"), &c))
            .await
            .unwrap_err(),
        AuthError::Invalid("wrong audience")
    );
}

#[tokio::test]
async fn rejects_wrong_issuer() {
    let f = fixture().await;
    let mut c = user_claims();
    c["iss"] = json!("http://evil.example/realms/agents");
    assert_eq!(
        f.verifier
            .verify(&sign(KEY_A, Some("kid-a"), &c))
            .await
            .unwrap_err(),
        AuthError::Invalid("wrong issuer")
    );
}

#[tokio::test]
async fn rejects_forged_signature() {
    // Signed with key B but claiming key A's kid.
    let f = fixture().await;
    assert_eq!(
        f.verifier
            .verify(&sign(KEY_B, Some("kid-a"), &user_claims()))
            .await
            .unwrap_err(),
        AuthError::Invalid("bad signature")
    );
}

#[tokio::test]
async fn rejects_tampered_payload() {
    let f = fixture().await;
    let token = sign(KEY_A, Some("kid-a"), &user_claims());
    let mut parts: Vec<String> = token.split('.').map(str::to_owned).collect();
    let mut c = user_claims();
    c["roles"] = json!(["platform-admin"]);
    parts[1] = base64_url(&serde_json::to_vec(&c).unwrap());
    let forged = parts.join(".");
    assert!(f.verifier.verify(&forged).await.is_err());
}

#[tokio::test]
async fn rejects_hs256_and_none() {
    let f = fixture().await;
    let hs = encode(
        &Header::new(Algorithm::HS256),
        &user_claims(),
        &EncodingKey::from_secret(b"guessable").unwrap(),
    )
    .unwrap();
    assert_eq!(
        f.verifier.verify(&hs).await.unwrap_err(),
        AuthError::Invalid("algorithm not allowed")
    );
    let none = format!(
        "{}.{}.",
        base64_url(br#"{"alg":"none","typ":"JWT"}"#),
        base64_url(&serde_json::to_vec(&user_claims()).unwrap())
    );
    assert!(f.verifier.verify(&none).await.is_err());
}

#[tokio::test]
async fn rejects_missing_kid_and_unknown_kid() {
    let f = fixture().await;
    assert_eq!(
        f.verifier
            .verify(&sign(KEY_A, None, &user_claims()))
            .await
            .unwrap_err(),
        AuthError::Invalid("missing kid")
    );
    assert_eq!(
        f.verifier
            .verify(&sign(KEY_B, Some("kid-b"), &user_claims()))
            .await
            .unwrap_err(),
        AuthError::UnknownKey
    );
}

#[tokio::test]
async fn rejects_missing_sub() {
    let f = fixture().await;
    let mut c = user_claims();
    c.as_object_mut().unwrap().remove("sub");
    assert!(
        f.verifier
            .verify(&sign(KEY_A, Some("kid-a"), &c))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn rejects_garbage() {
    let f = fixture().await;
    for t in ["", "abc", "a.b.c", "eyJhbGciOiJSUzI1NiJ9.e30"] {
        assert!(f.verifier.verify(t).await.is_err(), "{t}");
    }
}

#[tokio::test]
async fn unknown_kid_refetch_respects_cooldown() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "keys": [jwk(KEY_A, "kid-a")] })),
        )
        .expect(1)
        .mount(&server)
        .await;
    let jwks = Arc::new(JwksCache::with_cooldown(
        reqwest::Client::new(),
        format!("{}/certs", server.uri()),
        Duration::from_secs(30),
    ));
    let v = Verifier::new(jwks, ISS, AUD);
    // First unknown kid triggers one fetch; a flood of forged kids does not.
    for i in 0..20 {
        let _ = v
            .verify(&sign(KEY_B, Some(&format!("forged-{i}")), &user_claims()))
            .await;
    }
    assert!(
        v.verify(&sign(KEY_A, Some("kid-a"), &user_claims()))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn key_rotation_picked_up_on_unknown_kid() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "keys": [jwk(KEY_A, "kid-a")] })),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "keys": [jwk(KEY_A, "kid-a"), jwk(KEY_B, "kid-b")] })),
        )
        .mount(&server)
        .await;
    let jwks = Arc::new(JwksCache::with_cooldown(
        reqwest::Client::new(),
        format!("{}/certs", server.uri()),
        Duration::ZERO,
    ));
    let v = Verifier::new(jwks, ISS, AUD);
    assert!(
        v.verify(&sign(KEY_A, Some("kid-a"), &user_claims()))
            .await
            .is_ok()
    );
    assert!(
        v.verify(&sign(KEY_B, Some("kid-b"), &user_claims()))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn keycloak_down_is_reported_as_unavailable() {
    let jwks = Arc::new(JwksCache::new(
        reqwest::Client::new(),
        "http://127.0.0.1:1/certs",
    ));
    let v = Verifier::new(jwks, ISS, AUD);
    assert_eq!(
        v.verify(&sign(KEY_A, Some("kid-a"), &user_claims()))
            .await
            .unwrap_err(),
        AuthError::KeysUnavailable
    );
}

#[tokio::test]
async fn skips_encryption_keys_in_jwks() {
    let server = MockServer::start().await;
    let mut enc = jwk(KEY_B, "kid-enc");
    enc["use"] = json!("enc");
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "keys": [jwk(KEY_A, "kid-a"), enc] })),
        )
        .mount(&server)
        .await;
    let jwks = Arc::new(JwksCache::new(
        reqwest::Client::new(),
        format!("{}/certs", server.uri()),
    ));
    let v = Verifier::new(jwks, ISS, AUD);
    assert_eq!(
        v.verify(&sign(KEY_B, Some("kid-enc"), &user_claims()))
            .await
            .unwrap_err(),
        AuthError::UnknownKey
    );
}

// --- extractor ------------------------------------------------------------------------

#[derive(Clone)]
struct AppState {
    verifier: Arc<Verifier>,
}

impl FromRef<AppState> for Arc<Verifier> {
    fn from_ref(s: &AppState) -> Self {
        s.verifier.clone()
    }
}

async fn whoami(p: Principal) -> String {
    p.kind().to_owned()
}

#[tokio::test]
async fn extractor_returns_401_problem_with_www_authenticate() {
    let f = fixture().await;
    let app = Router::new()
        .route("/me", get(whoami))
        .with_state(AppState {
            verifier: Arc::new(f.verifier),
        });

    let ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/me")
                .header(
                    "authorization",
                    format!("Bearer {}", sign(KEY_A, Some("kid-a"), &user_claims())),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);

    for header in [
        None,
        Some("Basic abc"),
        Some("Bearer "),
        Some("Bearer not.a.jwt"),
    ] {
        let mut req = Request::builder().uri("/me");
        if let Some(h) = header {
            req = req.header("authorization", h);
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), 401, "{header:?}");
        assert!(res.headers().contains_key("www-authenticate"));
        assert_eq!(res.headers()["content-type"], "application/problem+json");
    }
    drop(f.server);
}

fn base64_url(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..=chunk.len() {
            out.push(char::from(A[((n >> (18 - 6 * i)) & 63) as usize]));
        }
    }
    out
}
