//! M3 end-to-end: one test per gateway check (doc 03 §6.2) with **real agent tokens**
//! from Keycloak, a fresh Postgres database and the compose Redis for cache busting.
//!
//! ```text
//! scripts/in-network.sh cargo test -p tool-gateway --test gateway_e2e -- --ignored --test-threads=1
//! ```

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::needless_pass_by_value
)] // test helpers

use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    http::{Method, Request},
};
use keycloak_admin::{AdminAuth, KeycloakAdmin};
use platform_api::AppState;
use platform_auth::{Verifier, jwks::JwksCache};
use platform_core::{Secret, config::Config, health::Readiness, ids::RunId};
use platform_tools::net::NetPolicy;
use serde_json::{Value, json};
use sqlx::{Connection, Executor, PgConnection, PgPool};
use tool_gateway::{GatewayState, status::StatusCache};
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Env {
    config: Config,
    http: reqwest::Client,
    pool: PgPool,
    api_state: AppState,
    api: Router,
    gateway: Router,
    cache: Arc<StatusCache>,
    kc: KeycloakAdmin,
    _ollama: MockServer,
    cleanup_clients: std::sync::Mutex<Vec<String>>,
}

async fn fresh_db() -> PgPool {
    let admin_url = std::env::var("TEST_DATABASE_URL").unwrap();
    let name = format!(
        "m3test_{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    );
    let mut c = PgConnection::connect(&admin_url).await.unwrap();
    let stale: Vec<String> = sqlx::query_scalar(
        "SELECT datname FROM pg_database WHERE datname LIKE 'm3test\\_%' AND datname NOT LIKE $1",
    )
    .bind(format!("m3test\\_{}\\_%", std::process::id()))
    .fetch_all(&mut c)
    .await
    .unwrap();
    for db in stale {
        let _ = c
            .execute(format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)").as_str())
            .await;
    }
    c.execute(format!("CREATE DATABASE {name}").as_str())
        .await
        .unwrap();
    let pool = PgPool::connect(&format!("{}/{name}", admin_url.rsplit_once('/').unwrap().0))
        .await
        .unwrap();
    platform_db::MIGRATOR.run(&pool).await.unwrap();
    pool
}

async fn env_with_ttl(ttl: Duration) -> Env {
    let ollama = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/tags"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "models": [
            { "name": "qwen3:8b", "details": {}, "capabilities": ["completion", "tools"] }
        ] })))
        .mount(&ollama)
        .await;
    let ollama_url = ollama.uri();
    let config = Config::from_lookup(&|k| match k {
        "OLLAMA_BASE_URL" => Some(ollama_url.clone()),
        "TOOL_HTTP_URL_ALLOWLIST" => Some("https://example.com/hooks/".into()),
        _ => std::env::var(k).ok(),
    })
    .unwrap();
    let http = reqwest::Client::new();
    let pool = fresh_db().await;
    let issuer = config
        .keycloak
        .issuer
        .as_str()
        .trim_end_matches('/')
        .to_owned();
    let jwks = Arc::new(JwksCache::new(http.clone(), config.keycloak.jwks_url()));
    let api_state = AppState::build(
        &config,
        http.clone(),
        pool.clone(),
        Arc::new(Verifier::new(jwks.clone(), &issuer, "platform-api")),
    )
    .unwrap();
    platform_api::tools::upsert_builtins(&pool, &api_state.provisioner)
        .await
        .unwrap();
    let api = platform_api::app(Readiness::new("api"), api_state.clone());

    let cache = Arc::new(StatusCache::new(pool.clone(), ttl));
    tool_gateway::status::spawn_subscriber(
        config.redis_url.as_ref().unwrap().expose().to_owned(),
        cache.clone(),
    );
    tokio::time::sleep(Duration::from_millis(300)).await; // let the subscription start
    let gateway = tool_gateway::app(
        Readiness::new("gw"),
        GatewayState {
            verifier: Arc::new(Verifier::new(jwks, &issuer, "tool-gateway")),
            pool: pool.clone(),
            status: cache.clone(),
            max_output_bytes: 2000,
            net: NetPolicy::new(false),
            http_url_allowlist: config.tool_http_url_allowlist.clone(),
            delegation_requester: config.keycloak.api_audience.clone(),
        },
    );
    let kc = KeycloakAdmin::new(
        http.clone(),
        config.keycloak.internal_url.as_str(),
        &config.keycloak.realm,
        AdminAuth::MasterAdmin {
            username: "admin".into(),
            password: Secret::new(std::env::var("KEYCLOAK_ADMIN_PASSWORD").unwrap()),
        },
    );
    Env {
        config,
        http,
        pool,
        api_state,
        api,
        gateway,
        cache,
        kc,
        _ollama: ollama,
        cleanup_clients: std::sync::Mutex::new(vec![]),
    }
}

async fn env() -> Env {
    env_with_ttl(tool_gateway::status::TTL).await
}

async fn send(
    app: &Router,
    m: Method,
    uri: &str,
    headers: &[(&str, String)],
    body: Option<Value>,
) -> (u16, Value, Option<String>) {
    let mut req = Request::builder().method(m).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, v);
    }
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = app.clone().oneshot(req).await.unwrap();
    let rid = res
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 22)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        rid,
    )
}

/// An agent created through the real API, with a running run and a real agent token.
struct Agent {
    id: String,
    run_id: String,
    token: String,
}

impl Env {
    async fn user_token(&self, user: &str) -> String {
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

    async fn api(&self, user: &str, m: Method, uri: &str, body: Option<Value>) -> (u16, Value) {
        let t = self.user_token(user).await;
        let (s, b, _) = send(
            &self.api,
            m,
            uri,
            &[("authorization", format!("Bearer {t}"))],
            body,
        )
        .await;
        (s, b)
    }

    async fn agent(&self, tools: Value) -> Agent {
        let name = format!(
            "gw agent {}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        );
        let (s, a) = self.api("dev-developer", Method::POST, "/v1/agents", Some(json!({
            "name": name, "publish": true,
            "config": { "model": { "provider": "ollama", "name": "qwen3:8b" }, "system_prompt": "t", "tools": tools }
        }))).await;
        assert_eq!(s, 201, "{a}");
        let id = a["id"].as_str().unwrap().to_owned();
        self.cleanup_clients
            .lock()
            .unwrap()
            .push(format!("agent-{id}"));
        let run_id = self.run(&id, 1, "running", "api", false).await;
        let token = self.agent_token(&id, 1).await;
        Agent { id, run_id, token }
    }

    async fn run(
        &self,
        agent_id: &str,
        version: i32,
        status: &str,
        source: &str,
        allow_side_effects: bool,
    ) -> String {
        let run_id = RunId::new().to_string();
        platform_db::runs::insert_test(
            &self.pool,
            &platform_db::runs::NewTestRun {
                id: &run_id,
                agent_id,
                agent_version: version,
                provider: "ollama",
                model: "qwen3:8b",
                mode: "autonomous",
                source,
                allow_side_effects,
                status,
                initiated_by_sub: "tester",
                langfuse_trace_id: "0".repeat(32).as_str(),
            },
        )
        .await
        .unwrap();
        run_id
    }

    /// The token the worker would get: client credentials with the version's scopes.
    async fn agent_token(&self, agent_id: &str, version: i32) -> String {
        let ident = platform_db::identities::get(&self.pool, agent_id)
            .await
            .unwrap()
            .unwrap();
        let secret = self
            .api_state
            .secrets
            .decrypt(
                ident.kek_id.as_deref().unwrap(),
                ident.secret_ciphertext.as_deref().unwrap(),
                agent_id,
            )
            .unwrap();
        let v = platform_db::versions::get(&self.pool, agent_id, version)
            .await
            .unwrap()
            .unwrap();
        self.api_state.tokens.invalidate(&ident.client_id).await;
        let t = self
            .api_state
            .tokens
            .token(&ident.client_id, &secret, &v.config.0.tool_scopes())
            .await
            .unwrap();
        t.access_token.expose().to_owned()
    }

    async fn call(
        &self,
        token: &str,
        run_id: &str,
        tool: &str,
        input: Value,
        version: i32,
        extra: &[(&str, String)],
    ) -> (u16, Value, String) {
        let mut h = vec![
            ("authorization", format!("Bearer {token}")),
            ("x-run-id", run_id.to_owned()),
        ];
        h.extend(extra.iter().cloned());
        let (s, b, rid) = send(&self.gateway, Method::POST, "/v1/tool-calls", &h,
            Some(json!({ "tool_name": tool, "tool_call_id": "call_0_0", "input": input, "agent_version": version }))).await;
        (s, b, rid.unwrap())
    }

    async fn audit(&self, rid: &str) -> Vec<platform_db::tool_audit::AuditRow> {
        platform_db::tool_audit::by_request_id(&self.pool, rid)
            .await
            .unwrap()
    }

    async fn cleanup(&self) {
        let clients = self.cleanup_clients.lock().unwrap().clone();
        for c in clients {
            if let Some(found) = self.kc.find_client(&c).await.unwrap() {
                self.kc.delete_client(&found.id).await.unwrap();
            }
        }
    }
}

fn denied(code: &str, s: u16, b: &Value, want_status: u16) {
    assert_eq!((s, b["code"].as_str()), (want_status, Some(code)), "{b}");
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn allowed_call_executes_and_is_audited() {
    let e = env().await;
    let a = e
        .agent(json!([{ "name": "echo" }, { "name": "calculator" }]))
        .await;
    let (s, b, rid) = e
        .call(
            &a.token,
            &a.run_id,
            "echo",
            json!({ "text": "hello" }),
            1,
            &[],
        )
        .await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(
        (b["ok"].as_bool(), b["output"]["text"].as_str()),
        (Some(true), Some("hello"))
    );
    let rows = e.audit(&rid).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0].decision.as_str(),
            rows[0].outcome.as_deref(),
            rows[0].agent_id.as_deref()
        ),
        ("allowed", Some("ok"), Some(a.id.as_str()))
    );
    assert!(
        rows[0].input_hash.as_ref().unwrap().len() == 64,
        "input hash, never the input"
    );

    let (s, b, _) = e
        .call(
            &a.token,
            &a.run_id,
            "calculator",
            json!({ "expression": "(2+3)*4" }),
            1,
            &[],
        )
        .await;
    assert_eq!((s, b["output"]["result"].as_f64()), (200, Some(20.0)));
    // Tool-level failure is 200 ok:false and still audited as allowed/error.
    let (s, b, rid) = e
        .call(
            &a.token,
            &a.run_id,
            "calculator",
            json!({ "expression": "import os" }),
            1,
            &[],
        )
        .await;
    assert_eq!(
        (s, b["ok"].as_bool(), b["error"]["code"].as_str()),
        (200, Some(false), Some("invalid_input"))
    );
    assert_eq!(e.audit(&rid).await[0].outcome.as_deref(), Some("error"));
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn check1_token_invalid() {
    let e = env().await;
    let a = e.agent(json!([{ "name": "echo" }])).await;
    for (label, auth) in [
        ("none", None),
        ("garbage", Some("Bearer abc.def.ghi".to_owned())),
        (
            "user token (aud platform-api)",
            Some(format!("Bearer {}", e.user_token("dev-admin").await)),
        ),
    ] {
        let mut h = vec![("x-run-id", a.run_id.clone())];
        if let Some(v) = auth {
            h.push(("authorization", v));
        }
        let (s, b, rid) = send(&e.gateway, Method::POST, "/v1/tool-calls", &h, Some(json!({ "tool_name": "echo", "tool_call_id": "c", "input": { "text": "x" }, "agent_version": 1 }))).await;
        denied("token_invalid", s, &b, 401);
        let rows = e.audit(rid.as_deref().unwrap()).await;
        assert_eq!(
            (rows.len(), rows[0].deny_code.as_deref()),
            (1, Some("token_invalid")),
            "{label}"
        );
    }
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn check2_not_an_agent() {
    // A client whose token targets the gateway but isn't an agent (no agent-principal scope).
    let e = env().await;
    let client_id = format!("svc-notagent-{}", std::process::id());
    let uuid = e.kc.create_client(&json!({ "clientId": client_id, "publicClient": false, "serviceAccountsEnabled": true, "standardFlowEnabled": false })).await.unwrap();
    e.cleanup_clients.lock().unwrap().push(client_id.clone());
    let gw_scope =
        e.kc.client_scopes()
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.name == "tool-gateway-audience")
            .unwrap();
    e.kc.add_default_client_scope(&uuid, &gw_scope.id)
        .await
        .unwrap();
    let secret = e.kc.client_secret(&uuid).await.unwrap();
    let res: Value = e
        .http
        .post(e.config.keycloak.token_url())
        .form(&[
            ("grant_type", "client_credentials"),
            ("client_id", client_id.as_str()),
            ("client_secret", secret.expose()),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (s, b, _) = e
        .call(
            res["access_token"].as_str().unwrap(),
            "run_x",
            "echo",
            json!({ "text": "x" }),
            1,
            &[],
        )
        .await;
    denied("not_an_agent", s, &b, 403);
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn check3_agent_disabled_instantly_via_pubsub() {
    let e = env().await;
    let a = e.agent(json!([{ "name": "echo" }])).await;
    let (s, _, _) = e
        .call(&a.token, &a.run_id, "echo", json!({ "text": "x" }), 1, &[])
        .await;
    assert_eq!(s, 200, "warms the 30 s cache with `active`");
    let (s, _) = e
        .api(
            "dev-developer",
            Method::POST,
            &format!("/v1/agents/{}/identity/disable", a.id),
            Some(json!({ "reason": "kill" })),
        )
        .await;
    assert_eq!(s, 200);
    // The cached token is still cryptographically valid; the gateway must refuse it anyway.
    let mut denied_after = None;
    for i in 0..20 {
        let (s, b, _) = e
            .call(&a.token, &a.run_id, "echo", json!({ "text": "x" }), 1, &[])
            .await;
        if s == 403 {
            denied("agent_disabled", s, &b, 403);
            denied_after = Some(i * 50);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let ms = denied_after.expect("disabled agent still allowed after 1 s: pub/sub bust failed");
    assert!(ms < 1000, "took {ms} ms");
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn check3_agent_disabled_within_ttl_without_pubsub() {
    // No publish (status changed straight in the DB): the TTL bounds staleness.
    let e = env_with_ttl(Duration::from_secs(1)).await;
    let a = e.agent(json!([{ "name": "echo" }])).await;
    assert_eq!(
        e.call(&a.token, &a.run_id, "echo", json!({ "text": "x" }), 1, &[])
            .await
            .0,
        200
    );
    let mut c = e.pool.acquire().await.unwrap();
    platform_db::identities::set_status(&mut c, &a.id, "disabled", Some("db only"), None)
        .await
        .unwrap();
    drop(c);
    assert_eq!(
        e.call(&a.token, &a.run_id, "echo", json!({ "text": "x" }), 1, &[])
            .await
            .0,
        200,
        "still cached"
    );
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let (s, b, _) = e
        .call(&a.token, &a.run_id, "echo", json!({ "text": "x" }), 1, &[])
        .await;
    denied("agent_disabled", s, &b, 403);
    let _ = &e.cache;
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn check4_run_mismatch() {
    let e = env().await;
    let a = e.agent(json!([{ "name": "echo" }])).await;
    let b_agent = e.agent(json!([{ "name": "echo" }])).await;
    let done = e.run(&a.id, 1, "succeeded", "api", false).await;
    for (label, run) in [
        ("other agent's run", b_agent.run_id.as_str()),
        ("finished run", done.as_str()),
        ("unknown run", "run_00000000000000000000000000"),
    ] {
        let (s, b, _) = e
            .call(&a.token, run, "echo", json!({ "text": "x" }), 1, &[])
            .await;
        assert_eq!(
            (s, b["code"].as_str()),
            (403, Some("run_mismatch")),
            "{label}: {b}"
        );
    }
    let (s, b, _) = send(&e.gateway, Method::POST, "/v1/tool-calls", &[("authorization", format!("Bearer {}", a.token))],
        Some(json!({ "tool_name": "echo", "tool_call_id": "c", "input": { "text": "x" }, "agent_version": 1 }))).await;
    denied("run_mismatch", s, &b, 403);
    let (s, b, _) = e
        .call(&a.token, &a.run_id, "echo", json!({ "text": "x" }), 2, &[])
        .await;
    denied("run_mismatch", s, &b, 403);
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn check5_tool_not_found_and_check6_scope_denied() {
    let e = env().await;
    let a = e.agent(json!([{ "name": "echo" }])).await;
    let (s, b, _) = e
        .call(&a.token, &a.run_id, "no_such_tool", json!({}), 1, &[])
        .await;
    denied("tool_not_found", s, &b, 404);
    // calculator exists and is enabled, but this agent's token has only tool:echo.
    let (s, b, rid) = e
        .call(
            &a.token,
            &a.run_id,
            "calculator",
            json!({ "expression": "1+1" }),
            1,
            &[],
        )
        .await;
    denied("scope_denied", s, &b, 403);
    assert_eq!(
        e.audit(&rid).await[0].deny_code.as_deref(),
        Some("scope_denied")
    );
    // A disabled tool is not found.
    let (s, _) = e
        .api(
            "dev-admin",
            Method::PATCH,
            "/v1/tools/echo",
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(s, 200);
    let (s, b, _) = e
        .call(&a.token, &a.run_id, "echo", json!({ "text": "x" }), 1, &[])
        .await;
    denied("tool_not_found", s, &b, 404);
    e.cleanup().await;
}

/// Check 7 with real tokens from Keycloak's standard token exchange (M8, doc 02 §7).
#[tokio::test]
#[ignore = "needs the compose stack"]
async fn check7_delegated_tokens() {
    let e = env().await;
    let a = e.agent(json!([{ "name": "echo" }])).await;
    let exchanger = e
        .api_state
        .exchanger
        .clone()
        .expect("token exchange configured");
    let op_user = e.user_token("dev-operator").await;
    let dev_user = e.user_token("dev-developer").await;
    let op_sub = e.api_state.verifier.verify(&op_user).await.unwrap().sub;
    let dev_sub = e.api_state.verifier.verify(&dev_user).await.unwrap().sub;
    let echo = vec!["tool:echo".to_owned()];
    let exchange = |user: String, scopes: Vec<String>| {
        let x = exchanger.clone();
        async move {
            x.exchange(&Secret::new(user), "tool-gateway", &scopes)
                .await
                .unwrap()
                .access_token
                .expose()
                .to_owned()
        }
    };
    let op_dt = exchange(op_user.clone(), echo.clone()).await;
    let dev_dt = exchange(dev_user.clone(), echo.clone()).await;
    let op_no_scope = exchange(op_user.clone(), vec![]).await;
    let delegated_run = |sub: String| {
        let (pool, agent) = (e.pool.clone(), a.id.clone());
        async move {
            let run_id = RunId::new().to_string();
            platform_db::runs::insert_test(
                &pool,
                &platform_db::runs::NewTestRun {
                    id: &run_id,
                    agent_id: &agent,
                    agent_version: 1,
                    provider: "ollama",
                    model: "qwen3:8b",
                    mode: "delegated",
                    source: "api",
                    allow_side_effects: false,
                    status: "running",
                    initiated_by_sub: &sub,
                    langfuse_trace_id: "0".repeat(32).as_str(),
                },
            )
            .await
            .unwrap();
            run_id
        }
    };
    let op_run = delegated_run(op_sub.clone()).await;
    let dev_run = delegated_run(dev_sub.clone()).await;
    let call = |run: String, dt: Option<String>| {
        let (e, token) = (&e, a.token.clone());
        async move {
            let extra: Vec<(&str, String)> =
                dt.map(|d| ("x-delegated-token", d)).into_iter().collect();
            e.call(&token, &run, "echo", json!({ "text": "x" }), 1, &extra)
                .await
        }
    };

    // Allowed: the run's own user, exchanged by platform-api, with tool:echo.
    let (s, b, rid) = call(op_run.clone(), Some(op_dt.clone())).await;
    assert_eq!((s, b["ok"].as_bool()), (200, Some(true)), "{b}");
    let audited: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT decision, agent_id, delegated_user_sub FROM platform.tool_call_audit WHERE request_id = $1",
    )
    .bind(&rid)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(
        audited,
        ("allowed".into(), Some(a.id.clone()), Some(op_sub.clone())),
        "audit shows both the agent and the user"
    );

    // Denials, each `403 delegation_denied`.
    let raw_user = op_user.clone(); // aud platform-api, not tool-gateway
    for (why, run, dt) in [
        ("delegated run without the header", op_run.clone(), None),
        ("garbage", op_run.clone(), Some("garbage".to_owned())),
        ("un-exchanged user token", op_run.clone(), Some(raw_user)),
        ("an agent token", op_run.clone(), Some(a.token.clone())),
        ("another user's token", op_run.clone(), Some(dev_dt.clone())),
        (
            "no tool:echo in the delegated scope",
            op_run.clone(),
            Some(op_no_scope),
        ),
        (
            "delegated token on an autonomous run",
            a.run_id.clone(),
            Some(op_dt.clone()),
        ),
    ] {
        let (s, b, rid) = call(run, dt).await;
        assert_eq!(
            (s, b["code"].as_str()),
            (403, Some("delegation_denied")),
            "{why}: {b}"
        );
        assert_eq!(
            e.audit(&rid).await[0].deny_code.as_deref(),
            Some("delegation_denied"),
            "{why}"
        );
    }

    // The tool's delegation policy: required role, then not delegable at all.
    sqlx::query("UPDATE platform.tools SET delegation = '{\"allowed\": true, \"required_role\": \"agent-developer\"}' WHERE name = 'echo'")
        .execute(&e.pool)
        .await
        .unwrap();
    let (s, b, _) = call(op_run.clone(), Some(op_dt.clone())).await;
    denied("delegation_denied", s, &b, 403);
    assert!(
        b["detail"].as_str().unwrap().contains("agent-developer"),
        "{b}"
    );
    let (s, b, _) = call(dev_run.clone(), Some(dev_dt.clone())).await;
    assert_eq!(
        (s, b["ok"].as_bool()),
        (200, Some(true)),
        "developer holds the role: {b}"
    );
    sqlx::query("UPDATE platform.tools SET delegation = '{\"allowed\": false, \"required_role\": null}' WHERE name = 'echo'")
        .execute(&e.pool)
        .await
        .unwrap();
    let (s, b, _) = call(dev_run, Some(dev_dt)).await;
    denied("delegation_denied", s, &b, 403);
    e.cleanup().await;
}

/// M8: registering a delegable tool attaches its scope to the token-exchange requester
/// (`platform-api`) through the provisioner's guarded exception, so users can delegate it.
#[tokio::test]
#[ignore = "needs the compose stack"]
async fn delegable_tool_registration_attaches_scope_to_requester() {
    let e = env().await;
    let name = format!("crm_read_{}", std::process::id());
    let scope = format!("tool:{name}");
    let (s, t) = e
        .api("dev-admin", Method::POST, "/v1/tools", Some(json!({
            "name": name,
            "description": "Reads from the CRM on behalf of the user",
            "input_schema": { "type": "object", "properties": {}, "additionalProperties": false },
            "http": { "method": "GET", "url": "https://example.com/hooks/read", "auth": "forward_delegated_token", "timeout_ms": 5000 },
            "delegation": { "allowed": true, "required_role": "agent-operator" },
            "side_effects": "read"
        })))
        .await;
    assert_eq!(s, 201, "{t}");
    let api_client = e.kc.require_client("platform-api").await.unwrap();
    let requester_scopes = || async {
        e.kc.optional_client_scopes(&api_client.id)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect::<Vec<_>>()
    };
    assert!(
        requester_scopes().await.contains(&scope),
        "scope on platform-api"
    );
    let user = e.user_token("dev-operator").await;
    let dt = e
        .api_state
        .exchanger
        .clone()
        .unwrap()
        .exchange(
            &Secret::new(user),
            "tool-gateway",
            std::slice::from_ref(&scope),
        )
        .await
        .unwrap();
    assert!(dt.scopes.contains(&scope), "delegable via token exchange");

    // Unused → deleted with its scope, which Keycloak also detaches from platform-api.
    let (s, _) = e
        .api(
            "dev-admin",
            Method::DELETE,
            &format!("/v1/tools/{name}"),
            None,
        )
        .await;
    assert_eq!(s, 204);
    assert!(
        !requester_scopes().await.contains(&scope),
        "detached on delete"
    );
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn check8_side_effects_blocked_and_tool_registration() {
    let e = env().await;
    // Registration validation.
    let base = json!({
        "name": format!("crm_write_{}", std::process::id()),
        "description": "Writes to the CRM",
        "input_schema": { "type": "object", "properties": { "note": { "type": "string" } }, "required": ["note"], "additionalProperties": false },
        "http": { "method": "POST", "url": "https://example.com/hooks/note", "auth": "forward_agent_token", "timeout_ms": 5000 },
        "side_effects": "write"
    });
    let name = base["name"].as_str().unwrap().to_owned();
    let (s, _) = e
        .api(
            "dev-developer",
            Method::POST,
            "/v1/tools",
            Some(base.clone()),
        )
        .await;
    assert_eq!(s, 403, "only admins register tools");
    for (field, value) in [
        (
            "http",
            json!({ "method": "POST", "url": "https://evil.example.net/x", "auth": "none", "timeout_ms": 5000 }),
        ),
        (
            "http",
            json!({ "method": "POST", "url": "https://169.254.169.254/latest", "auth": "none", "timeout_ms": 5000 }),
        ),
        ("input_schema", json!({ "type": "object" })),
    ] {
        let mut bad = base.clone();
        bad[field] = value;
        let (s, b) = e
            .api("dev-admin", Method::POST, "/v1/tools", Some(bad))
            .await;
        assert_eq!(
            (s, b["code"].as_str()),
            (422, Some("validation_failed")),
            "{b}"
        );
    }
    let (s, t) = e
        .api("dev-admin", Method::POST, "/v1/tools", Some(base))
        .await;
    assert_eq!(s, 201, "{t}");
    assert_eq!(
        (t["kind"].as_str(), t["scope"].as_str()),
        (Some("http"), Some(format!("tool:{name}").as_str()))
    );
    assert!(
        e.api_state
            .provisioner
            .tool_scope_id(&format!("tool:{name}"))
            .await
            .unwrap()
            .is_some(),
        "Keycloak scope created"
    );

    // Evaluation run of an agent using the write tool → blocked before execution.
    let a = e.agent(json!([{ "name": name }])).await;
    let eval_run = e.run(&a.id, 1, "running", "evaluation", false).await;
    let (s, b, _) = e
        .call(&a.token, &eval_run, &name, json!({ "note": "x" }), 1, &[])
        .await;
    denied("side_effects_blocked", s, &b, 403);

    // In use → 409; after retire+force it can be disabled; unused tools lose their scope.
    let (s, b) = e
        .api(
            "dev-admin",
            Method::DELETE,
            &format!("/v1/tools/{name}"),
            None,
        )
        .await;
    assert_eq!((s, b["code"].as_str()), (409, Some("tool_in_use")));
    let (s, _) = e
        .api(
            "dev-admin",
            Method::DELETE,
            &format!("/v1/agents/{}", a.id),
            None,
        )
        .await;
    assert_eq!(s, 202);
    let mut c = e.pool.acquire().await.unwrap();
    platform_db::versions::retire(&mut c, &a.id, 1)
        .await
        .unwrap();
    drop(c);
    let (s, _) = e
        .api(
            "dev-admin",
            Method::DELETE,
            &format!("/v1/tools/{name}"),
            None,
        )
        .await;
    assert_eq!(s, 204);
    assert!(
        e.api_state
            .provisioner
            .tool_scope_id(&format!("tool:{name}"))
            .await
            .unwrap()
            .is_none(),
        "scope removed"
    );
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn check9_input_invalid_and_check10_config() {
    let e = env().await;
    let a = e.agent(json!([{ "name": "echo" }, { "name": "http_fetch", "config": { "allowed_domains": ["example.com"] } }])).await;
    let (s, b, rid) = e
        .call(
            &a.token,
            &a.run_id,
            "echo",
            json!({ "text": 5, "extra": true }),
            1,
            &[],
        )
        .await;
    denied("input_invalid", s, &b, 422);
    assert!(!b["errors"].as_array().unwrap().is_empty());
    assert_eq!(
        e.audit(&rid).await[0].deny_code.as_deref(),
        Some("input_invalid")
    );
    // Check 10 uses the agent's binding config: a domain outside allowed_domains is a tool-level block.
    let (s, b, _) = e
        .call(
            &a.token,
            &a.run_id,
            "http_fetch",
            json!({ "url": "https://169.254.169.254/latest/meta-data" }),
            1,
            &[],
        )
        .await;
    assert_eq!(
        (s, b["ok"].as_bool(), b["error"]["code"].as_str()),
        (200, Some(false), Some("blocked")),
        "{b}"
    );
    let (s, b, _) = e
        .call(
            &a.token,
            &a.run_id,
            "http_fetch",
            json!({ "url": "https://evil.example.net/" }),
            1,
            &[],
        )
        .await;
    assert_eq!(
        (s, b["error"]["code"].as_str()),
        (200, Some("blocked")),
        "{b}"
    );
    // Output cap (2000 bytes in this env).
    let (s, b, _) = e
        .call(
            &a.token,
            &a.run_id,
            "echo",
            json!({ "text": "y".repeat(5000) }),
            1,
            &[],
        )
        .await;
    assert_eq!((s, b["truncated"].as_bool()), (200, Some(true)));
    e.cleanup().await;
}
