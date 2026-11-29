//! `GET /v1/me` with **real** Keycloak tokens (M1 AC). Needs the compose stack after
//! `platformctl bootstrap`; run with `scripts/in-network.sh cargo test -p platform-api
//! --test me_keycloak -- --ignored`.

#![allow(clippy::unwrap_used, clippy::expect_used)] // integration-test helpers

use std::sync::Arc;

use axum::{body::Body, http::Request};
use keycloak_admin::{AdminAuth, KeycloakAdmin};
use platform_api::{AppState, app};
use platform_auth::{Verifier, jwks::JwksCache};
use platform_core::{Secret, config::Config, health::Readiness};
use serde_json::{Value, json};
use tower::ServiceExt;

struct Ctx {
    config: Config,
    http: reqwest::Client,
    app: axum::Router,
}

fn ctx() -> Ctx {
    let config = Config::from_env().unwrap();
    let http = reqwest::Client::new();
    let jwks = Arc::new(JwksCache::new(http.clone(), config.keycloak.jwks_url()));
    let verifier = Arc::new(Verifier::new(
        jwks,
        config.keycloak.issuer.as_str().trim_end_matches('/'),
        &config.keycloak.api_audience,
    ));
    let pool = platform_db::lazy_pool(config.database_url.as_ref().unwrap().expose(), 2).unwrap();
    let state = AppState::build(&config, http.clone(), pool, verifier).unwrap();
    let app = app(Readiness::new("platform-api"), state);
    Ctx { config, http, app }
}

async fn token(c: &Ctx, form: &[(&str, &str)]) -> String {
    let res: Value = c
        .http
        .post(c.config.keycloak.token_url())
        .form(form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    res["access_token"]
        .as_str()
        .unwrap_or_else(|| panic!("{res}"))
        .to_owned()
}

async fn me(c: &Ctx, token: &str) -> (u16, Value) {
    let res = c
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/me")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn admin(c: &Ctx) -> KeycloakAdmin {
    KeycloakAdmin::new(
        c.http.clone(),
        c.config.keycloak.internal_url.as_str(),
        &c.config.keycloak.realm,
        AdminAuth::MasterAdmin {
            username: "admin".into(),
            password: Secret::new(std::env::var("KEYCLOAK_ADMIN_PASSWORD").unwrap()),
        },
    )
}

#[tokio::test]
#[ignore = "needs a live Keycloak"]
async fn real_user_token() {
    let c = ctx();
    let pw = std::env::var("DEV_USER_PASSWORD").unwrap();
    for (user, top) in [
        ("dev-viewer", "viewer"),
        ("dev-operator", "agent-operator"),
        ("dev-developer", "agent-developer"),
        ("dev-admin", "platform-admin"),
    ] {
        let t = token(
            &c,
            &[
                ("grant_type", "password"),
                ("client_id", "platform-cli-dev"),
                ("username", user),
                ("password", &pw),
                ("scope", "openid"),
            ],
        )
        .await;
        let (status, body) = me(&c, &t).await;
        assert_eq!(status, 200, "{user}: {body}");
        assert_eq!(body["type"], "user");
        assert_eq!(body["username"], user);
        let roles = body["roles"].as_array().unwrap();
        assert_eq!(roles.last().unwrap(), top, "{user}: {body}");
        println!(
            "{user}: roles={} permissions={}",
            body["roles"], body["permissions"]
        );
    }
}

#[tokio::test]
#[ignore = "needs a live Keycloak"]
async fn real_service_and_agent_tokens() {
    let c = ctx();
    let kc = admin(&c);
    let scopes = kc.client_scopes().await.unwrap();
    let scope_id = |name: &str| scopes.iter().find(|s| s.name == name).unwrap().id.clone();
    let suffix = std::process::id();

    // svc-* client: service account with realm role agent-operator (doc 02 §5).
    let svc_client_id = format!("svc-spike-{suffix}");
    let svc = kc
        .create_client(&json!({
            "clientId": svc_client_id, "publicClient": false, "serviceAccountsEnabled": true,
            "standardFlowEnabled": false, "directAccessGrantsEnabled": false
        }))
        .await
        .unwrap();
    kc.add_default_client_scope(&svc, &scope_id("platform-api-audience"))
        .await
        .unwrap();
    kc.add_default_client_scope(&svc, &scope_id("platform-principal"))
        .await
        .unwrap();
    let sa = kc.service_account_user(&svc).await.unwrap();
    kc.grant_realm_roles(&sa.id, &[kc.realm_role("agent-operator").await.unwrap()])
        .await
        .unwrap();
    let secret = kc.client_secret(&svc).await.unwrap();
    let t = token(
        &c,
        &[
            ("grant_type", "client_credentials"),
            ("client_id", &svc_client_id),
            ("client_secret", secret.expose()),
        ],
    )
    .await;
    let (status, body) = me(&c, &t).await;
    kc.delete_client(&svc).await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["type"], "service");
    assert_eq!(body["client_id"], svc_client_id.as_str());
    assert_eq!(body["roles"], json!(["viewer", "agent-operator"]));

    // Agent client (doc 02 §3.1 as revised): its token targets the gateway, so the API rejects it.
    let agent_client_id = format!("agent-{}", platform_core::ids::AgentId::new());
    let agent = kc
        .create_client(&json!({
            "clientId": agent_client_id, "publicClient": false, "serviceAccountsEnabled": true,
            "standardFlowEnabled": false, "directAccessGrantsEnabled": false,
            "defaultClientScopes": ["platform-principal", "tool-gateway-audience", "agent-principal"]
        }))
        .await
        .unwrap();
    let secret = kc.client_secret(&agent).await.unwrap();
    let t = token(
        &c,
        &[
            ("grant_type", "client_credentials"),
            ("client_id", &agent_client_id),
            ("client_secret", secret.expose()),
        ],
    )
    .await;
    let (status, body) = me(&c, &t).await;
    kc.delete_client(&agent).await.unwrap();
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["detail"], "invalid token: wrong audience");
}
