//! M1 identity spike: proves every `⚠ VERIFY` in doc 02 §3–4 against a real Keycloak.
//!
//! Needs a Keycloak with the `agents` realm configured by `platformctl bootstrap`
//! (the compose stack). Run with:
//!
//! ```text
//! KEYCLOAK_INTERNAL_URL=http://keycloak:8080 KEYCLOAK_ADMIN_PASSWORD=… \
//!   cargo test -p keycloak-admin --test keycloak_spike -- --ignored --nocapture
//! ```
//!
//! Each test creates its own throwaway `agent-spike-*` client and deletes it.
//! Findings are recorded in `docs/spikes/keycloak.md`.

#![allow(clippy::unwrap_used, clippy::expect_used)] // integration-test helpers

use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use keycloak_admin::{AdminAuth, KeycloakAdmin, hardcoded_claim_mapper};
use platform_core::Secret;
use serde_json::{Value, json};

struct Env {
    kc: KeycloakAdmin,
    base: String,
    realm: String,
    http: reqwest::Client,
}

fn env() -> Env {
    let base = std::env::var("KEYCLOAK_INTERNAL_URL").expect("KEYCLOAK_INTERNAL_URL");
    let realm = std::env::var("KEYCLOAK_REALM").unwrap_or_else(|_| "agents".into());
    let http = reqwest::Client::new();
    let kc = KeycloakAdmin::new(
        http.clone(),
        &base,
        &realm,
        AdminAuth::MasterAdmin {
            username: std::env::var("KEYCLOAK_ADMIN_USERNAME").unwrap_or_else(|_| "admin".into()),
            password: Secret::new(
                std::env::var("KEYCLOAK_ADMIN_PASSWORD").expect("KEYCLOAK_ADMIN_PASSWORD"),
            ),
        },
    );
    Env {
        kc,
        base,
        realm,
        http,
    }
}

/// An agent client as doc 02 §3.1 describes it (revised at M1: no per-client
/// protocol mappers — Keycloak 26.8 forbids them for a manage-clients-only admin —
/// so claims come from the shared `agent-principal` scope and `agent_id` from `azp`).
fn agent_client_rep(client_id: &str, agent_id: &str, optional: &[&str]) -> Value {
    json!({
        "clientId": client_id,
        "name": "Agent: spike",
        "description": "Managed by agent-platform. Do not edit manually.",
        "enabled": true,
        "protocol": "openid-connect",
        "publicClient": false,
        "clientAuthenticatorType": "client-secret",
        "serviceAccountsEnabled": true,
        "standardFlowEnabled": false,
        "implicitFlowEnabled": false,
        "directAccessGrantsEnabled": false,
        "frontchannelLogout": false,
        "attributes": {
            "access.token.lifespan": "300",
            "client_credentials.use_refresh_token": "false",
            "platform.managed": "true",
            "platform.agent_id": agent_id,
            "platform.owner": "spike-owner-sub"
        },
        "defaultClientScopes": ["platform-principal", "tool-gateway-audience", "agent-principal"],
        "optionalClientScopes": optional
    })
}

/// A client with a protocol mapper, to test what the provisioner may create.
fn client_with_mapper(client_id: &str) -> Value {
    json!({
        "clientId": client_id,
        "publicClient": false,
        "serviceAccountsEnabled": true,
        "protocolMappers": [hardcoded_claim_mapper("probe", "probe", "x")]
    })
}

struct TokenResult {
    status: u16,
    body: Value,
}

async fn client_credentials(
    e: &Env,
    client_id: &str,
    secret: &Secret,
    scope: Option<&str>,
) -> TokenResult {
    let mut form = vec![
        ("grant_type", "client_credentials".to_owned()),
        ("client_id", client_id.to_owned()),
        ("client_secret", secret.expose().to_owned()),
    ];
    if let Some(s) = scope {
        form.push(("scope", s.to_owned()));
    }
    let res = e
        .http
        .post(format!(
            "{}/realms/{}/protocol/openid-connect/token",
            e.base, e.realm
        ))
        .form(&form)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let body = res.json().await.unwrap_or(Value::Null);
    TokenResult { status, body }
}

fn claims(token_body: &Value) -> Value {
    let token = token_body["access_token"].as_str().expect("access_token");
    let payload = token.split('.').nth(1).unwrap();
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap()
}

fn scopes(c: &Value) -> Vec<String> {
    c["scope"]
        .as_str()
        .unwrap_or_default()
        .split(' ')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn unique(prefix: &str) -> String {
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}-{n}")
}

/// Creates a spike client and deletes it when dropped (best effort).
struct SpikeClient {
    env: Env,
    id: String,
    client_id: String,
    agent_id: String,
}

impl SpikeClient {
    async fn create(optional: &[&str]) -> Self {
        let env = env();
        let agent_id = unique("agt_spike");
        let client_id = format!("agent-{agent_id}");
        let id = env
            .kc
            .create_client(&agent_client_rep(&client_id, &agent_id, optional))
            .await
            .expect("create agent client");
        Self {
            env,
            id,
            client_id,
            agent_id,
        }
    }

    async fn secret(&self) -> Secret {
        self.env.kc.client_secret(&self.id).await.unwrap()
    }

    async fn cleanup(self) {
        self.env.kc.delete_client(&self.id).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs a live Keycloak (see file docs)"]
async fn spike_agent_token_has_requested_scopes_and_claims() {
    let c = SpikeClient::create(&["tool:calculator", "tool:echo"]).await;
    let secret = c.secret().await;

    // Optional scopes as created (ceiling).
    let mut ceiling: Vec<String> = c
        .env
        .kc
        .optional_client_scopes(&c.id)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    ceiling.sort();
    println!("FINDING ceiling after create: {ceiling:?}");

    // Floor: request only one of the two optional scopes.
    let r = client_credentials(&c.env, &c.client_id, &secret, Some("tool:calculator")).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let cl = claims(&r.body);
    println!(
        "FINDING agent token claims: {}",
        serde_json::to_string_pretty(&cl).unwrap()
    );
    println!(
        "FINDING refresh_token present: {}",
        r.body.get("refresh_token").is_some()
    );

    let sc = scopes(&cl);
    assert!(sc.contains(&"tool:calculator".to_owned()), "scope: {sc:?}");
    assert!(
        !sc.contains(&"tool:echo".to_owned()),
        "unrequested optional scope leaked: {sc:?}"
    );
    let aud = &cl["aud"];
    let has_gw = aud == "tool-gateway"
        || aud
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "tool-gateway"));
    assert!(has_gw, "aud: {aud}");
    assert_eq!(
        cl["principal_type"], "agent",
        "from the shared agent-principal scope"
    );
    assert_eq!(cl["azp"], c.client_id.as_str());
    assert_eq!(
        cl["azp"].as_str().unwrap().strip_prefix("agent-"),
        Some(c.agent_id.as_str()),
        "agent_id is derivable from azp"
    );
    assert!(cl.get("agent_id").is_none());
    assert!(
        cl["roles"]
            .as_array()
            .is_none_or(|r| r.iter().all(|v| !matches!(
                v.as_str(),
                Some("viewer" | "agent-operator" | "agent-developer" | "platform-admin")
            ))),
        "agent service accounts must carry no platform roles: {}",
        cl["roles"]
    );
    println!(
        "FINDING client_id claim: {} / azp: {}",
        cl["client_id"], cl["azp"]
    );
    println!("FINDING preferred_username: {}", cl["preferred_username"]);
    let lifespan = cl["exp"].as_i64().unwrap() - cl["iat"].as_i64().unwrap();
    println!("FINDING exp-iat with access.token.lifespan=300: {lifespan}");
    assert_eq!(lifespan, 300);

    // No scope parameter at all: which optional scopes come back?
    let r = client_credentials(&c.env, &c.client_id, &secret, None).await;
    assert_eq!(r.status, 200);
    println!(
        "FINDING scopes with no scope param: {:?}",
        scopes(&claims(&r.body))
    );

    c.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live Keycloak (see file docs)"]
async fn spike_unassigned_scope_request() {
    let c = SpikeClient::create(&["tool:calculator"]).await;
    let secret = c.secret().await;
    let r = client_credentials(
        &c.env,
        &c.client_id,
        &secret,
        Some("tool:calculator tool:http_fetch"),
    )
    .await;
    if r.status == 200 {
        let sc = scopes(&claims(&r.body));
        println!("FINDING unassigned scope silently dropped: scopes={sc:?}");
        assert!(!sc.contains(&"tool:http_fetch".to_owned()));
    } else {
        println!(
            "FINDING unassigned scope rejected: status={} body={}",
            r.status, r.body
        );
    }
    c.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live Keycloak (see file docs)"]
async fn spike_per_client_lifespan() {
    let c = SpikeClient::create(&[]).await;
    c.env
        .kc
        .patch_client(
            &c.id,
            &json!({ "attributes": { "access.token.lifespan": "120" } }),
        )
        .await
        .unwrap();
    let r = client_credentials(&c.env, &c.client_id, &c.secret().await, None).await;
    assert_eq!(r.status, 200);
    let cl = claims(&r.body);
    let lifespan = cl["exp"].as_i64().unwrap() - cl["iat"].as_i64().unwrap();
    println!(
        "FINDING exp-iat with access.token.lifespan=120: {lifespan}; expires_in={}",
        r.body["expires_in"]
    );
    assert_eq!(lifespan, 120);
    c.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live Keycloak (see file docs)"]
async fn spike_disable_blocks_new_tokens() {
    let c = SpikeClient::create(&["tool:echo"]).await;
    let secret = c.secret().await;
    assert_eq!(
        client_credentials(&c.env, &c.client_id, &secret, None)
            .await
            .status,
        200
    );
    c.env.kc.set_client_enabled(&c.id, false).await.unwrap();
    let r = client_credentials(&c.env, &c.client_id, &secret, None).await;
    println!(
        "FINDING disabled client token request: status={} error={} desc={}",
        r.status, r.body["error"], r.body["error_description"]
    );
    assert_ne!(r.status, 200);
    let err = r.body["error"].as_str().unwrap_or_default();
    assert!(
        matches!(err, "invalid_client" | "unauthorized_client"),
        "error={err}"
    );
    c.env.kc.set_client_enabled(&c.id, true).await.unwrap();
    assert_eq!(
        client_credentials(&c.env, &c.client_id, &secret, None)
            .await
            .status,
        200
    );
    c.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live Keycloak (see file docs)"]
async fn spike_secret_rotation_invalidates_old_secret() {
    let c = SpikeClient::create(&[]).await;
    let old = c.secret().await;
    let new = c.env.kc.regenerate_client_secret(&c.id).await.unwrap();
    assert_ne!(old.expose(), new.expose());
    let r_old = client_credentials(&c.env, &c.client_id, &old, None).await;
    println!(
        "FINDING old secret after rotation: status={} error={}",
        r_old.status, r_old.body["error"]
    );
    assert_ne!(r_old.status, 200);
    assert_eq!(
        client_credentials(&c.env, &c.client_id, &new, None)
            .await
            .status,
        200
    );
    c.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live Keycloak (see file docs)"]
async fn spike_ceiling_shrinks_when_optional_scope_removed() {
    let c = SpikeClient::create(&["tool:calculator", "tool:echo"]).await;
    let echo = c
        .env
        .kc
        .client_scopes()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.name == "tool:echo")
        .unwrap();
    c.env
        .kc
        .remove_optional_client_scope(&c.id, &echo.id)
        .await
        .unwrap();
    let r = client_credentials(&c.env, &c.client_id, &c.secret().await, Some("tool:echo")).await;
    let outcome = if r.status == 200 {
        format!("200 scopes={:?}", scopes(&claims(&r.body)))
    } else {
        format!("{} {}", r.status, r.body["error"])
    };
    println!("FINDING request for removed optional scope: {outcome}");
    if r.status == 200 {
        assert!(!scopes(&claims(&r.body)).contains(&"tool:echo".to_owned()));
    }
    c.cleanup().await;
}

#[tokio::test]
#[ignore = "needs a live Keycloak (see file docs)"]
async fn spike_provisioner_can_manage_clients() {
    // The provisioner (client credentials in the agents realm) must manage agent clients.
    let e = env();
    let secret = Secret::new(
        std::env::var("KEYCLOAK_PROVISIONER_CLIENT_SECRET")
            .expect("KEYCLOAK_PROVISIONER_CLIENT_SECRET"),
    );
    let prov = KeycloakAdmin::new(
        e.http.clone(),
        &e.base,
        &e.realm,
        AdminAuth::ClientCredentials {
            client_id: "platform-provisioner".into(),
            secret,
        },
    );
    let agent_id = unique("agt_spike");
    let client_id = format!("agent-{agent_id}");
    let id = prov
        .create_client(&agent_client_rep(&client_id, &agent_id, &["tool:echo"]))
        .await
        .expect("provisioner creates client");
    let secret = prov
        .client_secret(&id)
        .await
        .expect("provisioner reads secret");
    assert!(!secret.expose().is_empty());

    // Ceiling sync after creation: attach and detach optional scopes.
    let scopes = prov
        .client_scopes()
        .await
        .expect("provisioner lists client scopes");
    let calc = scopes.iter().find(|s| s.name == "tool:calculator").unwrap();
    prov.add_optional_client_scope(&id, &calc.id)
        .await
        .expect("provisioner adds optional scope");
    prov.remove_optional_client_scope(&id, &calc.id)
        .await
        .expect("provisioner removes optional scope");
    let rotated = prov
        .regenerate_client_secret(&id)
        .await
        .expect("provisioner rotates secret");
    assert_ne!(rotated.expose(), secret.expose());
    prov.set_client_enabled(&id, false)
        .await
        .expect("provisioner disables");
    prov.delete_client(&id).await.expect("provisioner deletes");

    // Protocol mappers are not allowed for a manage-clients-only admin (KC 26.8).
    let probe_id = unique("agent-probe");
    let r = prov.create_client(&client_with_mapper(&probe_id)).await;
    println!(
        "FINDING provisioner may create client with protocol mapper: {}",
        r.is_ok()
    );
    if let Ok(pid) = r {
        prov.delete_client(&pid).await.unwrap();
    } else if let Some(c) = e.kc.find_client(&probe_id).await.unwrap() {
        e.kc.delete_client(&c.id).await.unwrap();
    }
    // Can the provisioner touch a system client? (doc 02 §9 hardening question)
    let api = prov.require_client("platform-api").await.unwrap();
    let r = prov
        .patch_client(&api.id, &json!({ "description": "spike probe" }))
        .await;
    println!(
        "FINDING provisioner can modify system client platform-api: {}",
        r.is_ok()
    );
    if r.is_ok() {
        prov.patch_client(&api.id, &json!({ "description": "" }))
            .await
            .unwrap();
    }
}
