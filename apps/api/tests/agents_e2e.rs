//! M2 end-to-end: real Keycloak + Postgres (compose, after `platformctl bootstrap`),
//! Ollama mocked with wiremock (CI never calls a real model). Each test uses a fresh
//! database and deletes the Keycloak clients it created.
//!
//! ```text
//! scripts/in-network.sh cargo test -p platform-api --test agents_e2e -- --ignored --test-threads=1
//! ```

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::needless_pass_by_value
)] // integration-test helpers

use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

use axum::{
    Router,
    body::Body,
    http::{Method, Request},
};
use keycloak_admin::{AdminAuth, KeycloakAdmin};
use platform_api::{AppState, app, reconcile, tools};
use platform_auth::{Verifier, jwks::JwksCache};
use platform_core::{Secret, config::Config, health::Readiness};
use serde_json::{Value, json};
use sqlx::{Connection, Executor, PgConnection, PgPool};
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path, query_param},
};

static DB_SEQ: AtomicU32 = AtomicU32::new(0);

struct Env {
    config: Config,
    http: reqwest::Client,
    pool: PgPool,
    state: AppState,
    app: Router,
    kc: KeycloakAdmin,
    _ollama: MockServer,
}

async fn fresh_db() -> PgPool {
    let admin_url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL (superuser)");
    let name = format!(
        "m2test_{}_{}",
        std::process::id(),
        DB_SEQ.fetch_add(1, Ordering::SeqCst)
    );
    let mut conn = PgConnection::connect(&admin_url).await.unwrap();
    // Sweep databases left by earlier runs (other processes).
    let stale: Vec<String> = sqlx::query_scalar(
        "SELECT datname FROM pg_database WHERE datname LIKE 'm2test\\_%' AND datname NOT LIKE $1",
    )
    .bind(format!("m2test\\_{}\\_%", std::process::id()))
    .fetch_all(&mut conn)
    .await
    .unwrap();
    for db in stale {
        let _ = conn
            .execute(format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)").as_str())
            .await;
    }
    conn.execute(format!("DROP DATABASE IF EXISTS {name}").as_str())
        .await
        .unwrap();
    conn.execute(format!("CREATE DATABASE {name}").as_str())
        .await
        .unwrap();
    let url = format!("{}/{name}", admin_url.rsplit_once('/').unwrap().0);
    let pool = PgPool::connect(&url).await.unwrap();
    platform_db::MIGRATOR.run(&pool).await.unwrap();
    pool
}

async fn mock_ollama() -> MockServer {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/tags"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "models": [
            { "name": "qwen3:8b", "details": { "context_length": 40960 }, "capabilities": ["completion", "tools", "thinking"] },
            { "name": "gemma:2b", "details": {}, "capabilities": ["completion"] }
        ] })))
        .mount(&s)
        .await;
    s
}

fn master_admin(config: &Config, http: &reqwest::Client) -> KeycloakAdmin {
    KeycloakAdmin::new(
        http.clone(),
        config.keycloak.internal_url.as_str(),
        &config.keycloak.realm,
        AdminAuth::MasterAdmin {
            username: "admin".into(),
            password: Secret::new(std::env::var("KEYCLOAK_ADMIN_PASSWORD").unwrap()),
        },
    )
}

async fn env_with(config_override: impl Fn(&str) -> Option<String>) -> Env {
    let ollama = mock_ollama().await;
    let ollama_url = ollama.uri();
    let config = Config::from_lookup(&|k| {
        config_override(k).or_else(|| {
            if k == "OLLAMA_BASE_URL" {
                Some(ollama_url.clone())
            } else {
                std::env::var(k).ok()
            }
        })
    })
    .unwrap();
    let http = reqwest::Client::new();
    let pool = fresh_db().await;
    let jwks = Arc::new(JwksCache::new(http.clone(), config.keycloak.jwks_url()));
    let verifier = Arc::new(Verifier::new(
        jwks,
        config.keycloak.issuer.as_str().trim_end_matches('/'),
        &config.keycloak.api_audience,
    ));
    let state = AppState::build(&config, http.clone(), pool.clone(), verifier).unwrap();
    tools::upsert_builtins(&pool, &state.provisioner)
        .await
        .unwrap();
    let app = app(Readiness::new("platform-api"), state.clone());
    let kc = master_admin(&config, &http);
    Env {
        config,
        http,
        pool,
        state,
        app,
        kc,
        _ollama: ollama,
    }
}

async fn env() -> Env {
    env_with(|_| None).await
}

impl Env {
    async fn token(&self, user: &str) -> String {
        let pw = std::env::var("DEV_USER_PASSWORD").unwrap();
        let res: Value = self
            .http
            .post(self.config.keycloak.token_url())
            .form(&[
                ("grant_type", "password"),
                ("client_id", "platform-cli-dev"),
                ("username", user),
                ("password", &pw),
                ("scope", "openid"),
            ])
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        res["access_token"].as_str().unwrap().to_owned()
    }

    async fn call(
        &self,
        user: &str,
        m: Method,
        uri: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> (u16, Value) {
        call(&self.app, &self.token(user).await, m, uri, body, headers).await
    }

    /// Keycloak client representation for an agent, plus its optional scope names.
    async fn kc_client(&self, agent_id: &str) -> Option<(Value, Vec<String>, Vec<String>)> {
        let c = self
            .kc
            .find_client(&format!("agent-{agent_id}"))
            .await
            .unwrap()?;
        let rep = self.kc.client_rep(&c.id).await.unwrap();
        let mut optional: Vec<String> = self
            .kc
            .optional_client_scopes(&c.id)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        optional.sort();
        let default: Vec<Value> = self
            .http
            .get(format!(
                "{}/admin/realms/agents/clients/{}/default-client-scopes",
                self.config
                    .keycloak
                    .internal_url
                    .as_str()
                    .trim_end_matches('/'),
                c.id
            ))
            .bearer_auth(self.admin_token().await)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let mut default: Vec<String> = default
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_owned())
            .collect();
        default.sort();
        Some((rep, optional, default))
    }

    async fn admin_token(&self) -> String {
        let res: Value = self
            .http
            .post(format!(
                "{}/realms/master/protocol/openid-connect/token",
                self.config
                    .keycloak
                    .internal_url
                    .as_str()
                    .trim_end_matches('/')
            ))
            .form(&[
                ("grant_type", "password"),
                ("client_id", "admin-cli"),
                ("username", "admin"),
                (
                    "password",
                    &std::env::var("KEYCLOAK_ADMIN_PASSWORD").unwrap(),
                ),
            ])
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        res["access_token"].as_str().unwrap().to_owned()
    }

    async fn cleanup(&self, agent_ids: &[&str]) {
        for id in agent_ids {
            if let Some(c) = self.kc.find_client(&format!("agent-{id}")).await.unwrap() {
                self.kc.delete_client(&c.id).await.unwrap();
            }
        }
    }

    /// Client-credentials token request straight to Keycloak.
    async fn kc_token(&self, client_id: &str, secret: &str) -> (u16, Value) {
        let res = self
            .http
            .post(self.config.keycloak.token_url())
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", client_id),
                ("client_secret", secret),
            ])
            .send()
            .await
            .unwrap();
        (
            res.status().as_u16(),
            res.json().await.unwrap_or(Value::Null),
        )
    }

    async fn stored_secret(&self, agent_id: &str) -> String {
        let ident = platform_db::identities::get(&self.pool, agent_id)
            .await
            .unwrap()
            .unwrap();
        self.state
            .secrets
            .decrypt(
                ident.kek_id.as_deref().unwrap(),
                ident.secret_ciphertext.as_deref().unwrap(),
                agent_id,
            )
            .unwrap()
            .expose()
            .to_owned()
    }
}

async fn call(
    app: &Router,
    token: &str,
    m: Method,
    uri: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> (u16, Value) {
    let mut req = Request::builder()
        .method(m)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 22)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn agent_body(name: &str, tools: Value) -> Value {
    json!({
        "name": name,
        "publish": true,
        "config": {
            "model": { "provider": "ollama", "name": "qwen3:8b" },
            "system_prompt": "You are a test agent.",
            "tools": tools
        }
    })
}

fn unique(name: &str) -> String {
    format!(
        "{name} {}-{}",
        std::process::id(),
        DB_SEQ.fetch_add(1, Ordering::SeqCst)
    )
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn create_agent_provisions_exactly_one_client() {
    let e = env().await;
    let (s, a) = e
        .call(
            "dev-developer",
            Method::POST,
            "/v1/agents",
            Some(agent_body(
                &unique("Prov"),
                json!([{ "name": "echo" }, { "name": "calculator" }]),
            )),
            &[],
        )
        .await;
    assert_eq!(s, 201, "{a}");
    let id = a["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("agt_"));
    assert_eq!(a["status"], "active");
    assert_eq!(a["published_version"], 1);
    assert_eq!(a["identity"]["status"], "active");
    assert_eq!(a["identity"]["client_id"], format!("agent-{id}"));
    assert_eq!(
        a["identity"]["allowed_scopes"],
        json!(["tool:calculator", "tool:echo"])
    );

    let (rep, optional, default) = e.kc_client(&id).await.expect("client exists");
    assert_eq!(optional, ["tool:calculator", "tool:echo"]);
    for s in [
        "agent-principal",
        "platform-principal",
        "tool-gateway-audience",
    ] {
        assert!(
            default.contains(&s.to_owned()),
            "{s} missing from {default:?}"
        );
    }
    assert!(!default.contains(&"platform-api-audience".to_owned()));
    assert_eq!(rep["fullScopeAllowed"], false);
    assert!(
        rep["protocolMappers"].as_array().is_none_or(Vec::is_empty),
        "no per-client mappers: {}",
        rep["protocolMappers"]
    );
    assert_eq!(rep["attributes"]["platform.managed"], "true");
    assert_eq!(
        e.kc.clients_with_prefix(&format!("agent-{id}"))
            .await
            .unwrap()
            .len(),
        1
    );

    // Secret encrypted at rest and valid at Keycloak.
    let ident = platform_db::identities::get(&e.pool, &id)
        .await
        .unwrap()
        .unwrap();
    let secret = e.stored_secret(&id).await;
    assert!(
        !ident
            .secret_ciphertext
            .unwrap()
            .windows(secret.len())
            .any(|w| w == secret.as_bytes())
    );
    assert_eq!(e.kc_token(&format!("agent-{id}"), &secret).await.0, 200);

    // token-preview: claims only.
    let (s, p) = e
        .call(
            "dev-developer",
            Method::POST,
            &format!("/v1/agents/{id}/identity/token-preview"),
            Some(json!({})),
            &[],
        )
        .await;
    assert_eq!(s, 200, "{p}");
    assert_eq!(p["claims"]["principal_type"], "agent");
    assert_eq!(p["claims"]["azp"], format!("agent-{id}"));
    let mut scopes: Vec<&str> = p["claims"]["scope"].as_str().unwrap().split(' ').collect();
    scopes.sort_unstable(); // Keycloak does not order them
    assert_eq!(scopes, ["tool:calculator", "tool:echo"]);
    assert_eq!(p["claims"]["aud"], "tool-gateway");
    assert!(
        p.get("access_token").is_none() && !p.to_string().contains("eyJ"),
        "token leaked: {p}"
    );

    let actions = platform_db::audit::actions_for(&e.pool, "agent", &id)
        .await
        .unwrap();
    assert_eq!(
        actions,
        [
            "agent.create",
            "version.publish",
            "identity.provision",
            "identity.token_preview"
        ]
    );
    e.cleanup(&[&id]).await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn versions_grow_and_shrink_the_ceiling() {
    let e = env().await;
    let (_, a) = e
        .call(
            "dev-developer",
            Method::POST,
            "/v1/agents",
            Some(agent_body(&unique("Ceil"), json!([{ "name": "echo" }]))),
            &[],
        )
        .await;
    let id = a["id"].as_str().unwrap().to_owned();

    let v2 = json!({ "config": { "system_prompt": "v2", "tools": [{ "name": "echo" }, { "name": "http_fetch", "config": { "allowed_domains": ["example.com"] } }] }, "notes": "adds fetch" });
    let (s, v) = e
        .call(
            "dev-developer",
            Method::POST,
            &format!("/v1/agents/{id}/versions"),
            Some(v2),
            &[],
        )
        .await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["version"], 2);
    assert_eq!(v["status"], "draft");
    assert!(v["config_hash"].as_str().unwrap().starts_with("sha256:"));
    assert_eq!(
        e.kc_client(&id).await.unwrap().1,
        ["tool:echo", "tool:http_fetch"]
    );

    // Retiring the published version is refused; retiring v2 removes its extra scope.
    let (s, err) = e
        .call(
            "dev-developer",
            Method::POST,
            &format!("/v1/agents/{id}/versions/1/retire"),
            None,
            &[],
        )
        .await;
    assert_eq!(s, 409, "{err}");
    let (s, _) = e
        .call(
            "dev-developer",
            Method::POST,
            &format!("/v1/agents/{id}/versions/2/retire"),
            None,
            &[],
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(e.kc_client(&id).await.unwrap().1, ["tool:echo"]);
    let (_, ident) = e
        .call(
            "dev-developer",
            Method::GET,
            &format!("/v1/agents/{id}/identity"),
            None,
            &[],
        )
        .await;
    assert_eq!(ident["allowed_scopes"], json!(["tool:echo"]));

    // Publishing v3 supersedes v1; v1 keeps its scopes (still runnable when pinned).
    let v3 = json!({ "config": { "system_prompt": "v3", "tools": [{ "name": "calculator" }] } });
    e.call(
        "dev-developer",
        Method::POST,
        &format!("/v1/agents/{id}/versions"),
        Some(v3),
        &[],
    )
    .await;
    let (s, p) = e
        .call(
            "dev-developer",
            Method::POST,
            &format!("/v1/agents/{id}/versions/3/publish"),
            Some(json!({})),
            &[],
        )
        .await;
    assert_eq!((s, p["status"].as_str()), (200, Some("published")));
    let (_, list) = e
        .call(
            "dev-viewer",
            Method::GET,
            &format!("/v1/agents/{id}/versions?limit=2"),
            None,
            &[],
        )
        .await;
    let statuses: Vec<_> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                v["version"].as_i64().unwrap(),
                v["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(statuses, [(3, "published".into()), (2, "retired".into())]);
    let (_, page2) = e
        .call(
            "dev-viewer",
            Method::GET,
            &format!(
                "/v1/agents/{id}/versions?limit=2&cursor={}",
                list["next_cursor"].as_str().unwrap()
            ),
            None,
            &[],
        )
        .await;
    assert_eq!(page2["data"][0]["status"], "superseded");
    assert_eq!(
        e.kc_client(&id).await.unwrap().1,
        ["tool:calculator", "tool:echo"]
    );
    e.cleanup(&[&id]).await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn rotate_and_disable() {
    let e = env().await;
    let (_, a) = e
        .call(
            "dev-developer",
            Method::POST,
            "/v1/agents",
            Some(agent_body(&unique("Rot"), json!([{ "name": "echo" }]))),
            &[],
        )
        .await;
    let id = a["id"].as_str().unwrap().to_owned();
    let client = format!("agent-{id}");
    let old = e.stored_secret(&id).await;

    let (s, r) = e
        .call(
            "dev-developer",
            Method::POST,
            &format!("/v1/agents/{id}/identity/rotate-credentials"),
            None,
            &[],
        )
        .await;
    assert_eq!(s, 200, "{r}");
    assert!(r.get("secret").is_none() && !r.to_string().contains(&old));
    let new = e.stored_secret(&id).await;
    assert_ne!(old, new);
    let (s, body) = e.kc_token(&client, &old).await;
    assert_eq!(
        (s, body["error"].as_str()),
        (401, Some("unauthorized_client")),
        "old secret must fail"
    );
    assert_eq!(e.kc_token(&client, &new).await.0, 200, "new secret works");

    let (s, d) = e
        .call(
            "dev-developer",
            Method::POST,
            &format!("/v1/agents/{id}/identity/disable"),
            Some(json!({ "reason": "test kill switch" })),
            &[],
        )
        .await;
    assert_eq!(
        (s, d["status"].as_str(), d["disabled_reason"].as_str()),
        (200, Some("disabled"), Some("test kill switch"))
    );
    let (s, body) = e.kc_token(&client, &new).await;
    assert_eq!(
        (s, body["error"].as_str()),
        (401, Some("invalid_client")),
        "disabled client gets no tokens"
    );
    let (s, p) = e
        .call(
            "dev-developer",
            Method::POST,
            &format!("/v1/agents/{id}/identity/token-preview"),
            Some(json!({})),
            &[],
        )
        .await;
    assert_eq!((s, p["code"].as_str()), (409, Some("identity_disabled")));

    let (s, _) = e
        .call(
            "dev-developer",
            Method::POST,
            &format!("/v1/agents/{id}/identity/enable"),
            None,
            &[],
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(e.kc_token(&client, &new).await.0, 200);

    // Archive disables the identity (client kept for audit history).
    let (s, ar) = e
        .call(
            "dev-developer",
            Method::DELETE,
            &format!("/v1/agents/{id}"),
            None,
            &[],
        )
        .await;
    assert_eq!(
        (s, ar["status"].as_str(), ar["identity"]["status"].as_str()),
        (202, Some("archived"), Some("disabled"))
    );
    assert_eq!(e.kc_token(&client, &new).await.0, 401);
    assert!(e.kc_client(&id).await.is_some());
    e.cleanup(&[&id]).await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn keycloak_500_mid_provisioning_then_reprovision() {
    // Keycloak that creates the client, then fails reading its secret; the provisioner
    // must delete the client (no orphan) and the agent ends up provisioning_failed.
    let kc_fake = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/realms/agents/protocol/openid-connect/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "access_token": "t" })))
        .mount(&kc_fake)
        .await;
    Mock::given(method("POST"))
        .and(path("/admin/realms/agents/clients"))
        .respond_with(ResponseTemplate::new(201))
        .mount(&kc_fake)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/realms/agents/clients"))
        .and(query_param("first", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&kc_fake)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/realms/agents/clients"))
        .respond_with(|req: &wiremock::Request| {
            let client_id = req
                .url
                .query_pairs()
                .find(|(k, _)| k == "clientId")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default();
            ResponseTemplate::new(200)
                .set_body_json(json!([{ "id": "fake-uuid", "clientId": client_id }]))
        })
        .mount(&kc_fake)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/realms/agents/client-scopes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&kc_fake)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/realms/agents/clients/fake-uuid/client-secret"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&kc_fake)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/admin/realms/agents/clients/fake-uuid"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&kc_fake)
        .await;

    // App A: provisioner → fake Keycloak (user tokens still verified by the real one).
    let real = env().await;
    let fake_url = kc_fake.uri();
    let mut cfg_a = Config::from_lookup(&|k| match k {
        "KEYCLOAK_INTERNAL_URL" => Some(fake_url.clone()),
        "OLLAMA_BASE_URL" => Some(real._ollama.uri()),
        _ => std::env::var(k).ok(),
    })
    .unwrap();
    cfg_a.keycloak.issuer = real.config.keycloak.issuer.clone();
    let mut state_a = AppState::build(
        &cfg_a,
        real.http.clone(),
        real.pool.clone(),
        real.state.verifier.clone(),
    )
    .unwrap();
    state_a.registry = real.state.registry.clone();
    let app_a = app(Readiness::new("platform-api"), state_a);

    let token = real.token("dev-developer").await;
    let name = unique("Fail");
    let (s, err) = call(
        &app_a,
        &token,
        Method::POST,
        "/v1/agents",
        Some(agent_body(&name, json!([{ "name": "echo" }]))),
        &[],
    )
    .await;
    assert_eq!(
        (s, err["code"].as_str()),
        (502, Some("identity_provisioning_failed")),
        "{err}"
    );
    kc_fake.verify().await; // the compensating DELETE happened exactly once

    let (_, list) = real
        .call(
            "dev-developer",
            Method::GET,
            &format!("/v1/agents?owner=me&q={}", urlenc(&name)),
            None,
            &[],
        )
        .await;
    let agent = &list["data"][0];
    let id = agent["id"].as_str().unwrap().to_owned();
    assert_eq!(
        (
            agent["status"].as_str(),
            agent["identity"]["status"].as_str()
        ),
        (Some("provisioning_failed"), Some("provisioning_failed"))
    );
    assert!(
        real.kc_client(&id).await.is_none(),
        "no orphan client in the real Keycloak"
    );

    // Reprovision with the real Keycloak fixes it.
    let (s, ident) = real
        .call(
            "dev-developer",
            Method::POST,
            &format!("/v1/agents/{id}/identity/reprovision"),
            None,
            &[],
        )
        .await;
    assert_eq!(
        (s, ident["status"].as_str()),
        (200, Some("active")),
        "{ident}"
    );
    assert_eq!(real.kc_client(&id).await.unwrap().1, ["tool:echo"]);
    let (_, a) = real
        .call(
            "dev-developer",
            Method::GET,
            &format!("/v1/agents/{id}"),
            None,
            &[],
        )
        .await;
    assert_eq!(a["status"], "active");
    // Reprovisioning an active identity is refused.
    let (s, _) = real
        .call(
            "dev-developer",
            Method::POST,
            &format!("/v1/agents/{id}/identity/reprovision"),
            None,
            &[],
        )
        .await;
    assert_eq!(s, 409);
    real.cleanup(&[&id]).await;
}

fn urlenc(s: &str) -> String {
    s.replace(' ', "%20")
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn provider_and_model_validation() {
    let e = env().await;
    let mut body = agent_body(&unique("Model"), json!([{ "name": "echo" }]));
    body["config"]["model"]["name"] = json!("llama9:70b");
    let (s, err) = e
        .call(
            "dev-developer",
            Method::POST,
            "/v1/agents",
            Some(body.clone()),
            &[],
        )
        .await;
    assert_eq!(
        (s, err["code"].as_str()),
        (422, Some("model_not_available")),
        "{err}"
    );
    assert!(
        err["detail"]
            .as_str()
            .unwrap()
            .contains("platformctl models pull llama9:70b")
    );

    body["config"]["model"]["name"] = json!("gemma:2b");
    let (s, err) = e
        .call(
            "dev-developer",
            Method::POST,
            "/v1/agents",
            Some(body.clone()),
            &[],
        )
        .await;
    assert_eq!(
        (s, err["code"].as_str()),
        (422, Some("model_not_available"))
    );
    assert!(err["detail"].as_str().unwrap().contains("tool calling"));

    body["config"]["model"] = json!({ "provider": "anthropic", "name": "claude-opus-5-5" });
    let (s, err) = e
        .call(
            "dev-developer",
            Method::POST,
            "/v1/agents",
            Some(body.clone()),
            &[],
        )
        .await;
    assert_eq!(
        (s, err["code"].as_str()),
        (422, Some("provider_unavailable")),
        "{err}"
    );

    body["config"]["model"] = json!({ "provider": "ollama", "name": "qwen3:8b" });
    body["config"]["tools"] = json!([{ "name": "nope_tool" }, { "name": "http_fetch" }]);
    let (s, err) = e
        .call("dev-developer", Method::POST, "/v1/agents", Some(body), &[])
        .await;
    assert_eq!((s, err["code"].as_str()), (422, Some("validation_failed")));
    let paths: Vec<&str> = err["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["config.tools[0].name", "config.tools[1].config"]);

    let (s, p) = e
        .call("dev-viewer", Method::GET, "/v1/providers", None, &[])
        .await;
    assert_eq!(s, 200);
    assert_eq!(
        (p[0]["id"].as_str(), p[0]["is_default"].as_bool()),
        (Some("ollama"), Some(true))
    );
    assert_eq!(p[0]["models"][0]["name"], "qwen3:8b");
    assert_eq!(p[1]["enabled"], false);
    let (s, _) = e
        .call(
            "dev-viewer",
            Method::GET,
            "/v1/providers/nope/models",
            None,
            &[],
        )
        .await;
    assert_eq!(s, 404);
    assert_eq!(
        platform_db::agents::list(&e.pool, &Default::default(), 10)
            .await
            .unwrap()
            .len(),
        0,
        "nothing created"
    );
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn rbac_and_idempotency() {
    let e = env().await;
    let body = agent_body(&unique("Idem"), json!([{ "name": "echo" }]));
    for user in ["dev-viewer", "dev-operator"] {
        let (s, err) = e
            .call(user, Method::POST, "/v1/agents", Some(body.clone()), &[])
            .await;
        assert_eq!(
            (s, err["code"].as_str()),
            (403, Some("forbidden")),
            "{user}"
        );
    }

    let key = [("idempotency-key", "create-once-1")];
    let (s1, a1) = e
        .call(
            "dev-developer",
            Method::POST,
            "/v1/agents",
            Some(body.clone()),
            &key,
        )
        .await;
    let (s2, a2) = e
        .call(
            "dev-developer",
            Method::POST,
            "/v1/agents",
            Some(body.clone()),
            &key,
        )
        .await;
    assert_eq!((s1, s2), (201, 201));
    assert_eq!(a1["id"], a2["id"], "replayed, not created twice");
    let mut other = body.clone();
    other["description"] = json!("different");
    let (s, err) = e
        .call(
            "dev-developer",
            Method::POST,
            "/v1/agents",
            Some(other),
            &key,
        )
        .await;
    assert_eq!(
        (s, err["code"].as_str()),
        (409, Some("idempotency_conflict"))
    );
    let id = a1["id"].as_str().unwrap().to_owned();
    assert_eq!(
        e.kc.clients_with_prefix(&format!("agent-{id}"))
            .await
            .unwrap()
            .len(),
        1
    );

    // Reads: viewer yes; changes: owner or admin only.
    let (s, _) = e
        .call(
            "dev-viewer",
            Method::GET,
            &format!("/v1/agents/{id}"),
            None,
            &[],
        )
        .await;
    assert_eq!(s, 200);
    for (user, path, m, b) in [
        (
            "dev-operator",
            format!("/v1/agents/{id}"),
            Method::PATCH,
            Some(json!({ "description": "x" })),
        ),
        (
            "dev-viewer",
            format!("/v1/agents/{id}/identity/rotate-credentials"),
            Method::POST,
            None,
        ),
        (
            "dev-operator",
            format!("/v1/agents/{id}/versions"),
            Method::POST,
            Some(json!({ "config": { "system_prompt": "x" } })),
        ),
    ] {
        let (s, _) = e.call(user, m, &path, b, &[]).await;
        assert_eq!(s, 403, "{user} {path}");
    }

    // ETag / If-Match on PATCH.
    let (_, a) = e
        .call(
            "dev-admin",
            Method::GET,
            &format!("/v1/agents/{id}"),
            None,
            &[],
        )
        .await;
    let etag = a["etag"].as_str().unwrap().to_owned();
    let (s, p) = e
        .call(
            "dev-admin",
            Method::PATCH,
            &format!("/v1/agents/{id}"),
            Some(json!({ "description": "by admin" })),
            &[("if-match", &etag)],
        )
        .await;
    assert_eq!((s, p["description"].as_str()), (200, Some("by admin")));
    let (s, err) = e
        .call(
            "dev-developer",
            Method::PATCH,
            &format!("/v1/agents/{id}"),
            Some(json!({ "description": "stale" })),
            &[("if-match", &etag)],
        )
        .await;
    assert_eq!(
        (s, err["code"].as_str()),
        (412, Some("precondition_failed"))
    );
    let (s, p) = e
        .call(
            "dev-developer",
            Method::PATCH,
            &format!("/v1/agents/{id}"),
            Some(json!({ "description": null })),
            &[],
        )
        .await;
    assert_eq!((s, p["description"].clone()), (200, Value::Null));

    // Tools catalog.
    let (s, t) = e
        .call("dev-viewer", Method::GET, "/v1/tools", None, &[])
        .await;
    assert_eq!(s, 200);
    let names: Vec<&str> = t["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["calculator", "echo", "get_current_time", "http_fetch"]
    );
    let (s, t) = e
        .call("dev-viewer", Method::GET, "/v1/tools/http_fetch", None, &[])
        .await;
    assert_eq!(
        (s, t["scope"].as_str(), t["side_effects"].as_str()),
        (200, Some("tool:http_fetch"), Some("read"))
    );
    e.cleanup(&[&id]).await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn reconciler_fixes_drift() {
    let e = env().await;
    let (_, a) = e
        .call(
            "dev-developer",
            Method::POST,
            "/v1/agents",
            Some(agent_body(
                &unique("Rec"),
                json!([{ "name": "echo" }, { "name": "calculator" }]),
            )),
            &[],
        )
        .await;
    let id = a["id"].as_str().unwrap().to_owned();
    let uuid =
        e.kc.find_client(&format!("agent-{id}"))
            .await
            .unwrap()
            .unwrap()
            .id;

    // Someone removes a scope by hand → reconciler re-syncs.
    let echo =
        e.kc.client_scopes()
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.name == "tool:echo")
            .unwrap();
    e.kc.remove_optional_client_scope(&uuid, &echo.id)
        .await
        .unwrap();
    let r = reconcile::run_once(&e.state).await.unwrap();
    assert!(r.resynced.contains(&id), "{r:?}");
    assert_eq!(
        e.kc_client(&id).await.unwrap().1,
        ["tool:calculator", "tool:echo"]
    );

    // Someone disables the client by hand while the platform says active → drifted.
    e.kc.set_client_enabled(&uuid, false).await.unwrap();
    let r = reconcile::run_once(&e.state).await.unwrap();
    assert!(r.marked_drifted.contains(&id), "{r:?}");
    let ident = platform_db::identities::get(&e.pool, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ident.status, "drifted");

    // Platform says disabled but someone re-enabled it → re-disabled.
    let (s, _) = e
        .call(
            "dev-developer",
            Method::POST,
            &format!("/v1/agents/{id}/identity/disable"),
            Some(json!({ "reason": "r" })),
            &[],
        )
        .await;
    assert_eq!(s, 200);
    e.kc.set_client_enabled(&uuid, true).await.unwrap();
    let r = reconcile::run_once(&e.state).await.unwrap();
    assert!(r.redisabled.contains(&id), "{r:?}");
    assert_eq!(e.kc.client_rep(&uuid).await.unwrap()["enabled"], false);
    e.cleanup(&[&id]).await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn system_client_alert_baselines_without_false_positives() {
    // FGAP fallback (doc 02 §9, M9): the provisioner can read all three system
    // clients, and an unchanged realm reports no change on the second pass.
    let e = env().await;
    let mut baseline = reconcile::SystemBaseline::new();
    assert!(
        reconcile::check_system_clients(&e.state, &mut baseline)
            .await
            .is_empty()
    );
    assert_eq!(baseline.len(), 3, "{:?}", baseline.keys());
    for fields in baseline.values() {
        assert!(!fields.contains_key("secret"));
        assert_eq!(fields["enabled"], true);
    }
    assert!(
        reconcile::check_system_clients(&e.state, &mut baseline)
            .await
            .is_empty()
    );
}
