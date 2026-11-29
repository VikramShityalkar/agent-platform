//! M4 end-to-end with `FakeProvider` (CI never calls a real model): real API, gateway
//! (on a TCP port), executor + claim loops, Keycloak, Postgres and Redis.
//!
//! ```text
//! scripts/in-network.sh cargo test -p platform-worker --test runtime_e2e -- --ignored --test-threads=1
//! ```

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::needless_pass_by_value
)] // test helpers

use std::{
    collections::HashMap,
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
use platform_api::AppState;
use platform_auth::{Verifier, jwks::JwksCache, token_client::AgentTokenClient};
use platform_core::{config::Config, health::Readiness};
use platform_llm::{
    LlmProvider, Role,
    testing::{FakeProvider, Scripted},
};
use platform_observability::{
    InMemorySink, LangfuseExporter, SpanSink, attributes as la, export::ExporterConfig,
};
use platform_tools::net::NetPolicy;
use platform_worker::{
    executor::{Executor, Inflight},
    service,
};
use serde_json::{Value, json};
use sqlx::{Connection, Executor as _, PgConnection, PgPool};
use tokio_util::sync::CancellationToken;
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
    api: Router,
    api_state: AppState,
    fake: FakeProvider,
    exec: Executor,
    stop: CancellationToken,
    clients: std::sync::Mutex<Vec<String>>,
    spans: InMemorySink,
    _ollama: MockServer,
}

async fn fresh_db() -> PgPool {
    let admin_url = std::env::var("TEST_DATABASE_URL").unwrap();
    let name = format!(
        "m4test_{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    );
    let mut c = PgConnection::connect(&admin_url).await.unwrap();
    let stale: Vec<String> = sqlx::query_scalar(
        "SELECT datname FROM pg_database WHERE datname LIKE 'm4test\\_%' AND datname NOT LIKE $1",
    )
    .bind(format!("m4test\\_{}\\_%", std::process::id()))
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

async fn env(script: Vec<Scripted>, loops: usize) -> Env {
    let spans = InMemorySink::default();
    env_with_sink(script, loops, Arc::new(spans.clone()), spans).await
}

async fn env_with_sink(
    script: Vec<Scripted>,
    loops: usize,
    sink: Arc<dyn SpanSink>,
    spans: InMemorySink,
) -> Env {
    env_full(script, loops, sink, spans, None).await
}

/// `langfuse_url`: point the API's and the worker's Langfuse REST client at this URL
/// (a wiremock Langfuse) and enable judges on the fake provider (M6).
async fn env_full(
    script: Vec<Scripted>,
    loops: usize,
    sink: Arc<dyn SpanSink>,
    spans: InMemorySink,
    langfuse_url: Option<String>,
) -> Env {
    let ollama = MockServer::start().await;
    Mock::given(method("GET")).and(path("/api/tags"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "models": [{ "name": "qwen3:8b", "details": {}, "capabilities": ["completion", "tools"] }] })))
        .mount(&ollama).await;
    let ollama_url = ollama.uri();
    let config = Config::from_lookup(&|k| match k {
        "OLLAMA_BASE_URL" => Some(ollama_url.clone()),
        "LANGFUSE_BASE_URL" if langfuse_url.is_some() => langfuse_url.clone(),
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

    // Gateway on a real port (the executor talks HTTP to it).
    let cache = Arc::new(tool_gateway::status::StatusCache::new(
        pool.clone(),
        Duration::from_secs(30),
    ));
    let gateway = tool_gateway::app(
        Readiness::new("gw"),
        tool_gateway::GatewayState {
            verifier: Arc::new(Verifier::new(jwks, &issuer, "tool-gateway")),
            pool: pool.clone(),
            status: cache,
            max_output_bytes: 100_000,
            net: NetPolicy::new(false),
            http_url_allowlist: vec![],
            delegation_requester: "platform-api".into(),
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, gateway).await.unwrap() });

    let fake = FakeProvider::new(script);
    let mut providers: HashMap<String, Arc<dyn LlmProvider>> = HashMap::new();
    providers.insert("ollama".into(), Arc::new(fake.clone()));
    let redis = redis::Client::open(config.redis_url.as_ref().unwrap().expose()).ok();
    let inflight = Inflight::default();
    let exec = Executor {
        pool: pool.clone(),
        redis,
        providers: Arc::new(providers),
        tokens: Arc::new(AgentTokenClient::new(
            http.clone(),
            config.keycloak.token_url(),
        )),
        secrets: api_state.secrets.clone(),
        gateway_url: gw_url,
        http: http.clone(),
        worker_id: format!("test-worker-{}", SEQ.fetch_add(1, Ordering::SeqCst)),
        inflight: inflight.clone(),
        ollama_pricing: None,
        cancel_poll: Duration::from_millis(500),
        traces: sink.clone(),
        environment: "test".into(),
        release: "test-release".into(),
        scoring: match &langfuse_url {
            None => platform_worker::scoring::Scoring::default(),
            Some(_) => platform_worker::scoring::Scoring {
                judge: Some(platform_eval::judges::JudgeRunner {
                    provider: Arc::new(fake.clone()),
                    model: serde_json::from_value(
                        json!({ "provider": "ollama", "name": "qwen3:8b", "params": { "num_ctx": 8192 } }),
                    )
                    .unwrap(),
                    sink: sink.clone(),
                    environment: "test".into(),
                    release: "test-release".into(),
                    pricing: None,
                }),
                langfuse: api_state.langfuse.clone(),
                outbox_max_attempts: 3,
            },
        },
    };
    service::spawn_control_listener(
        config.redis_url.as_ref().unwrap().expose().to_owned(),
        inflight,
    );
    let stop = CancellationToken::new();
    let root = CancellationToken::new();
    for _ in 0..loops {
        tokio::spawn(service::claim_loop(
            exec.clone(),
            stop.clone(),
            root.clone(),
        ));
    }
    if langfuse_url.is_some() {
        tokio::spawn(service::background_loop(
            exec.clone(),
            "evaluations",
            stop.clone(),
        ));
        tokio::spawn(service::background_loop(
            exec.clone(),
            "scoring",
            stop.clone(),
        ));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    Env {
        config,
        http,
        pool,
        api,
        api_state,
        fake,
        exec,
        stop,
        clients: std::sync::Mutex::new(vec![]),
        spans,
        _ollama: ollama,
    }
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
        m: Method,
        uri: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> (u16, Value) {
        self.call_as("dev-developer", m, uri, body, headers).await
    }

    async fn call_as(
        &self,
        user: &str,
        m: Method,
        uri: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> (u16, Value) {
        let t = self.token(user).await;
        let mut req = Request::builder()
            .method(m)
            .uri(uri)
            .header("authorization", format!("Bearer {t}"));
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
        let res = self.api.clone().oneshot(req).await.unwrap();
        let s = res.status().as_u16();
        let bytes = tokio::time::timeout(
            Duration::from_secs(30),
            axum::body::to_bytes(res.into_body(), 1 << 22),
        )
        .await
        .expect("body timed out")
        .unwrap();
        (
            s,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())),
        )
    }

    async fn agent(&self, tools: Value) -> String {
        let name = format!(
            "rt agent {}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        );
        let (s, a) = self.call(Method::POST, "/v1/agents", Some(json!({ "name": name, "publish": true,
            "config": { "model": { "provider": "ollama", "name": "qwen3:8b" }, "system_prompt": "t", "tools": tools } })), &[]).await;
        assert_eq!(s, 201, "{a}");
        let id = a["id"].as_str().unwrap().to_owned();
        self.clients.lock().unwrap().push(format!("agent-{id}"));
        id
    }

    async fn submit(&self, body: Value) -> (u16, Value) {
        self.call(Method::POST, "/v1/runs", Some(body), &[]).await
    }

    async fn wait_terminal(&self, run_id: &str) -> Value {
        for _ in 0..200 {
            let (_, r) = self
                .call(Method::GET, &format!("/v1/runs/{run_id}"), None, &[])
                .await;
            if ["succeeded", "failed", "cancelled", "timed_out"]
                .contains(&r["status"].as_str().unwrap_or(""))
            {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("run {run_id} did not finish");
    }

    /// Collect an SSE response into (id, type) pairs.
    async fn sse(&self, run_id: &str, last_id: Option<&str>) -> Vec<(String, String)> {
        let headers: Vec<(&str, &str)> =
            last_id.map(|l| ("last-event-id", l)).into_iter().collect();
        let (_, body) = self
            .call(
                Method::GET,
                &format!("/v1/runs/{run_id}/events"),
                None,
                &headers,
            )
            .await;
        let text = body.as_str().unwrap_or_default().to_owned();
        text.split("\n\n")
            .filter_map(|block| {
                let id = block
                    .lines()
                    .find_map(|l| l.strip_prefix("id: ").or_else(|| l.strip_prefix("id:")))?;
                let kind = block.lines().find_map(|l| {
                    l.strip_prefix("event: ")
                        .or_else(|| l.strip_prefix("event:"))
                })?;
                Some((id.trim().to_owned(), kind.trim().to_owned()))
            })
            .collect()
    }

    async fn cleanup(&self) {
        self.stop.cancel();
        let kc = keycloak_admin::KeycloakAdmin::new(
            self.http.clone(),
            self.config.keycloak.internal_url.as_str(),
            &self.config.keycloak.realm,
            keycloak_admin::AdminAuth::MasterAdmin {
                username: "admin".into(),
                password: platform_core::Secret::new(
                    std::env::var("KEYCLOAK_ADMIN_PASSWORD").unwrap(),
                ),
            },
        );
        let clients = self.clients.lock().unwrap().clone();
        for c in clients {
            if let Some(found) = kc.find_client(&c).await.unwrap() {
                kc.delete_client(&found.id).await.unwrap();
            }
        }
    }
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn multi_turn_parallel_tools_events_and_replay() {
    let e = env(
        vec![
            Scripted::ToolCalls(vec![
                ("echo".into(), json!({ "text": "ping" })),
                ("calculator".into(), json!({ "expression": "6*7" })),
            ]),
            Scripted::Text("The answer is 42".into()),
        ],
        1,
    )
    .await;
    let agent = e
        .agent(json!([{ "name": "echo" }, { "name": "calculator" }]))
        .await;
    let (s, run) = e.submit(json!({ "agent_id": agent, "input": { "type": "text", "text": "go" }, "tags": ["e2e"] })).await;
    assert_eq!(s, 202, "{run}");
    assert_eq!(run["status"], "queued");
    assert_eq!(
        run["trace"]["langfuse_trace_id"].as_str().unwrap().len(),
        32
    );
    let id = run["id"].as_str().unwrap().to_owned();
    let done = e.wait_terminal(&id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["output"]["text"], "The answer is 42");
    assert_eq!(
        (
            done["usage"]["turns"].as_u64(),
            done["usage"]["tool_calls"].as_u64()
        ),
        (Some(2), Some(2))
    );

    // History persisted: user, assistant(tool calls), ONE tool message with both results, assistant.
    let (_, msgs) = e
        .call(Method::GET, &format!("/v1/runs/{id}/messages"), None, &[])
        .await;
    let roles: Vec<&str> = msgs["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "assistant", "tool", "assistant"]);
    let results = msgs["messages"][2]["parts"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["content"], "{\"text\":\"ping\"}");
    assert_eq!(results[1]["content"], "{\"result\":42.0}");
    // The model saw the tool results on turn 2.
    assert_eq!(e.fake.seen.lock().unwrap()[1].messages[2].role, Role::Tool);

    let (_, steps) = e
        .call(Method::GET, &format!("/v1/runs/{id}/steps"), None, &[])
        .await;
    let kinds: Vec<&str> = steps["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["llm_turn", "tool_call", "tool_call", "llm_turn"]);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM platform.tool_call_audit WHERE run_id = $1 AND decision = 'allowed'",
    )
    .bind(&id)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(audited, 2, "both calls went through the gateway");

    // Events in order, ending with run.completed; replay after the 3rd event.
    let all = e.sse(&id, None).await;
    let types: Vec<&str> = all.iter().map(|(_, t)| t.as_str()).collect();
    assert_eq!(types.first(), Some(&"run.status"));
    assert_eq!(types.last(), Some(&"run.completed"));
    for t in [
        "turn.started",
        "turn.completed",
        "tool.call.started",
        "tool.call.completed",
    ] {
        assert!(types.contains(&t), "{t} missing in {types:?}");
    }
    assert!(
        !types.contains(&"llm.delta"),
        "deltas only with ?include=deltas"
    );
    let rest = e.sse(&id, Some(&all[2].0)).await;
    assert_eq!(
        rest,
        all[3..].to_vec(),
        "Last-Event-ID replay resumes exactly after that event"
    );
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn cancel_queued_and_running_and_timeout() {
    // No claim loops: the queued run stays queued.
    let e = env(vec![], 0).await;
    let agent = e.agent(json!([{ "name": "echo" }])).await;
    let (_, run) = e
        .submit(json!({ "agent_id": agent, "input": { "type": "text", "text": "x" } }))
        .await;
    let id = run["id"].as_str().unwrap().to_owned();
    let (s, c) = e
        .call(Method::POST, &format!("/v1/runs/{id}/cancel"), None, &[])
        .await;
    assert_eq!((s, c["status"].as_str()), (202, Some("cancelled")));
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM platform.jobs")
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(jobs, 0, "job deleted with the cancel");
    let (s, err) = e
        .call(Method::POST, &format!("/v1/runs/{id}/cancel"), None, &[])
        .await;
    assert_eq!(
        (s, err["code"].as_str()),
        (409, Some("run_not_cancellable"))
    );
    e.cleanup().await;

    // Running: a slow model turn is aborted via the Redis control channel.
    let e = env(
        vec![Scripted::Slow(
            Duration::from_secs(60),
            Box::new(Scripted::Text("late".into())),
        )],
        1,
    )
    .await;
    let agent = e.agent(json!([{ "name": "echo" }])).await;
    let (_, run) = e
        .submit(json!({ "agent_id": agent, "input": { "type": "text", "text": "x" } }))
        .await;
    let id = run["id"].as_str().unwrap().to_owned();
    for _ in 0..50 {
        if e.call(Method::GET, &format!("/v1/runs/{id}"), None, &[])
            .await
            .1["status"]
            == "running"
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let started = std::time::Instant::now();
    let (s, _) = e
        .call(Method::POST, &format!("/v1/runs/{id}/cancel"), None, &[])
        .await;
    assert_eq!(s, 202);
    let done = e.wait_terminal(&id).await;
    assert_eq!(done["status"], "cancelled", "{done}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "cancel took {:?}",
        started.elapsed()
    );
    e.cleanup().await;

    // Timeout (tightened to 1 s) aborts the in-flight stream.
    let e = env(
        vec![Scripted::Slow(
            Duration::from_secs(60),
            Box::new(Scripted::Text("late".into())),
        )],
        1,
    )
    .await;
    let agent = e.agent(json!([{ "name": "echo" }])).await;
    let (_, run) = e.submit(json!({ "agent_id": agent, "input": { "type": "text", "text": "x" }, "limits": { "timeout_seconds": 1 } })).await;
    let done = e.wait_terminal(run["id"].as_str().unwrap()).await;
    assert_eq!(
        (done["status"].as_str(), done["error"]["code"].as_str()),
        (Some("timed_out"), Some("timeout"))
    );
    let (s, err) = e.submit(json!({ "agent_id": agent, "input": { "type": "text", "text": "x" }, "limits": { "timeout_seconds": 99999 } })).await;
    assert_eq!(
        (s, err["code"].as_str()),
        (422, Some("validation_failed")),
        "limits may only tighten"
    );
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn dead_worker_run_is_failed_not_rerun() {
    let e = env(vec![], 0).await;
    let agent = e.agent(json!([{ "name": "echo" }])).await;
    let (_, run) = e
        .submit(json!({ "agent_id": agent, "input": { "type": "text", "text": "x" } }))
        .await;
    let id = run["id"].as_str().unwrap().to_owned();
    // A worker claims and starts the run, then dies (no heartbeats).
    let job = platform_queue::claim(&e.pool, "runs", "doomed", Duration::from_millis(500))
        .await
        .unwrap()
        .unwrap();
    assert!(
        platform_db::runs::start(&e.pool, &id, "doomed")
            .await
            .unwrap()
    );
    tokio::time::sleep(Duration::from_millis(700)).await;
    let swept = service::sweep_once(&e.pool, e.exec.redis.as_ref()).await;
    assert_eq!(swept, vec![id.clone()]);
    let done = e.wait_terminal(&id).await;
    assert_eq!(
        (
            done["status"].as_str(),
            done["error"]["code"].as_str(),
            done["error"]["retryable"].as_bool()
        ),
        (Some("failed"), Some("worker_shutdown"), Some(true))
    );
    assert!(
        platform_queue::claim(&e.pool, "runs", "other", Duration::from_secs(5))
            .await
            .unwrap()
            .is_none(),
        "never executed twice"
    );
    let _ = job;
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn threads_history_busy_and_provider_pin() {
    let e = env(
        vec![
            Scripted::Text("first answer".into()),
            Scripted::Slow(
                Duration::from_secs(2),
                Box::new(Scripted::Text("second answer".into())),
            ),
        ],
        1,
    )
    .await;
    let agent = e.agent(json!([{ "name": "echo" }])).await;
    let (s, t) = e
        .call(
            Method::POST,
            "/v1/threads",
            Some(json!({ "agent_id": agent })),
            &[],
        )
        .await;
    assert_eq!(s, 201, "{t}");
    let tid = t["id"].as_str().unwrap().to_owned();
    let (_, r1) = e.submit(json!({ "agent_id": agent, "thread_id": tid, "input": { "type": "text", "text": "one" } })).await;
    assert_eq!(
        e.wait_terminal(r1["id"].as_str().unwrap()).await["status"],
        "succeeded"
    );
    let (_, r2) = e.submit(json!({ "agent_id": agent, "thread_id": tid, "input": { "type": "text", "text": "two" } })).await;
    // Second run on the busy thread → 409.
    let (s, busy) = e.submit(json!({ "agent_id": agent, "thread_id": tid, "input": { "type": "text", "text": "three" } })).await;
    assert_eq!(
        (s, busy["code"].as_str()),
        (409, Some("thread_busy")),
        "{busy}"
    );
    assert_eq!(
        e.wait_terminal(r2["id"].as_str().unwrap()).await["status"],
        "succeeded"
    );
    // Run 2 saw run 1's history: user, assistant, then its own input.
    let seen = e.fake.seen.lock().unwrap()[1].messages.clone();
    let texts: Vec<String> = seen.iter().map(platform_llm::Message::text).collect();
    assert_eq!(texts, ["one", "first answer", "two"]);
    let (_, msgs) = e
        .call(
            Method::GET,
            &format!("/v1/threads/{tid}/messages"),
            None,
            &[],
        )
        .await;
    assert_eq!(msgs["messages"].as_array().unwrap().len(), 4);
    let (_, t) = e
        .call(Method::GET, &format!("/v1/threads/{tid}"), None, &[])
        .await;
    assert_eq!(
        (t["provider"].as_str(), t["run_count"].as_i64()),
        (Some("ollama"), Some(2))
    );
    // Pinned to another provider → 409 thread_provider_mismatch.
    sqlx::query("UPDATE platform.threads SET provider = 'anthropic' WHERE id = $1")
        .bind(&tid)
        .execute(&e.pool)
        .await
        .unwrap();
    let (s, err) = e.submit(json!({ "agent_id": agent, "thread_id": tid, "input": { "type": "text", "text": "x" } })).await;
    assert_eq!(
        (s, err["code"].as_str()),
        (409, Some("thread_provider_mismatch"))
    );
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn submission_rules_and_failures() {
    let e = env(
        vec![Scripted::Error(platform_llm::LlmError::ModelNotFound(
            "model 'qwen3:8b' not found".into(),
        ))],
        1,
    )
    .await;
    let agent = e.agent(json!([{ "name": "echo" }])).await;
    // Model missing at run time → failed/llm_model_not_found.
    let (_, run) = e
        .submit(json!({ "agent_id": agent, "input": { "type": "text", "text": "x" } }))
        .await;
    let done = e.wait_terminal(run["id"].as_str().unwrap()).await;
    assert_eq!(
        (done["status"].as_str(), done["error"]["code"].as_str()),
        (Some("failed"), Some("llm_model_not_found"))
    );
    // Bad input.
    let (s, _) = e
        .submit(json!({ "agent_id": agent, "input": { "type": "text", "text": "" } }))
        .await;
    assert_eq!(s, 422);
    // Disabled identity → 409 identity_disabled at submission.
    let (s, _) = e
        .call(
            Method::POST,
            &format!("/v1/agents/{agent}/identity/disable"),
            Some(json!({ "reason": "t" })),
            &[],
        )
        .await;
    assert_eq!(s, 200);
    let (s, err) = e
        .submit(json!({ "agent_id": agent, "input": { "type": "text", "text": "x" } }))
        .await;
    assert_eq!((s, err["code"].as_str()), (409, Some("identity_disabled")));
    // Viewers cannot run agents.
    let t = e.token("dev-viewer").await;
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/runs")
        .header("authorization", format!("Bearer {t}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "agent_id": agent, "input": { "type": "text", "text": "x" } }).to_string(),
        ))
        .unwrap();
    assert_eq!(e.api.clone().oneshot(req).await.unwrap().status(), 403);
    let _ = &e.api_state;
    e.cleanup().await;
}

// --- M8: delegated mode ------------------------------------------------------------

async fn redis_con(e: &Env) -> redis::aio::MultiplexedConnection {
    redis::Client::open(e.config.redis_url.as_ref().unwrap().expose())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap()
}

/// Doc 09 M8 AC: a delegated run where the user lacks a tool's `required_role` gets
/// `403 delegation_denied` as an `is_error` tool result; the delegated token never
/// reaches Postgres or Langfuse; the gateway audit row shows agent and user.
#[tokio::test]
#[ignore = "needs the compose stack"]
async fn delegated_run_dual_token_required_role_and_custody() {
    let calls = || {
        Scripted::ToolCalls(vec![
            ("echo".into(), json!({ "text": "ping" })),
            ("calculator".into(), json!({ "expression": "6*7" })),
        ])
    };
    let e = env(
        vec![
            calls(),
            Scripted::Text("operator done".into()),
            calls(),
            Scripted::Text("developer done".into()),
        ],
        1,
    )
    .await;
    // In this test's own database: calculator needs agent-developer to be delegated;
    // get_current_time may not be delegated at all.
    sqlx::query(
        r#"UPDATE platform.tools SET delegation = '{"allowed": true, "required_role": "agent-developer"}' WHERE name = 'calculator'"#,
    )
    .execute(&e.pool)
    .await
    .unwrap();
    sqlx::query(
        r#"UPDATE platform.tools SET delegation = '{"allowed": false, "required_role": null}' WHERE name = 'get_current_time'"#,
    )
    .execute(&e.pool)
    .await
    .unwrap();
    let agent = e
        .agent(json!([{ "name": "echo" }, { "name": "calculator" }]))
        .await;
    let input = json!({ "type": "text", "text": "go" });
    let submit_as = |user: &'static str, body: Value| {
        let e = &e;
        async move {
            e.call_as(user, Method::POST, "/v1/runs", Some(body), &[])
                .await
        }
    };

    // Submission rules.
    let (s, err) = e
        .submit(json!({ "agent_id": agent, "input": input, "mode": "on_behalf" }))
        .await;
    assert_eq!((s, err["code"].as_str()), (422, Some("validation_failed")));
    let timeless = e.agent(json!([{ "name": "get_current_time" }])).await;
    let (s, err) = submit_as(
        "dev-operator",
        json!({ "agent_id": timeless, "input": input, "mode": "delegated" }),
    )
    .await;
    assert_eq!(
        (s, err["code"].as_str()),
        (422, Some("delegation_not_allowed")),
        "{err}"
    );

    // Operator: echo is delegated, calculator is not (lacks agent-developer).
    let (s, run) = submit_as(
        "dev-operator",
        json!({ "agent_id": agent, "input": input, "mode": "delegated", "limits": { "timeout_seconds": 100 } }),
    )
    .await;
    assert_eq!(s, 202, "{run}");
    assert_eq!(run["mode"], "delegated");
    let id = run["id"].as_str().unwrap().to_owned();
    let op_sub = run["initiated_by"]["sub"].as_str().unwrap().to_owned();
    let done = e.wait_terminal(&id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["output"]["text"], "operator done");
    let (_, msgs) = e
        .call_as(
            "dev-operator",
            Method::GET,
            &format!("/v1/runs/{id}/messages"),
            None,
            &[],
        )
        .await;
    let results = msgs["messages"][2]["parts"].as_array().unwrap().clone();
    assert_eq!(results[0]["content"], "{\"text\":\"ping\"}");
    assert_eq!(results[0]["is_error"], false);
    assert_eq!(results[1]["is_error"], true, "{results:?}");
    assert!(
        results[1]["content"]
            .as_str()
            .unwrap()
            .starts_with("delegation_denied"),
        "{results:?}"
    );
    type Row = (
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let audit: Vec<Row> = sqlx::query_as(
        "SELECT tool_name, decision, deny_code, agent_id, delegated_user_sub
         FROM platform.tool_call_audit WHERE run_id = $1 ORDER BY tool_name",
    )
    .bind(&id)
    .fetch_all(&e.pool)
    .await
    .unwrap();
    assert_eq!(
        audit,
        vec![
            (
                Some("calculator".into()),
                "denied".into(),
                Some("delegation_denied".into()),
                Some(agent.clone()),
                Some(op_sub.clone())
            ),
            (
                Some("echo".into()),
                "allowed".into(),
                None,
                Some(agent.clone()),
                Some(op_sub.clone())
            ),
        ]
    );
    let limits: Value =
        sqlx::query_scalar("SELECT effective_limits FROM platform.runs WHERE id = $1")
            .bind(&id)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(
        limits["timeout_seconds"], 100,
        "already within the lifetime"
    );

    // Custody: the sealed token is dropped from Redis once the run ends, and no
    // token-shaped string reached Postgres or the trace.
    let mut con = redis_con(&e).await;
    let left: Option<String> = redis::cmd("GET")
        .arg(platform_core::delegation::redis_key(&id))
        .query_async(&mut con)
        .await
        .unwrap();
    assert!(
        left.is_none(),
        "delegated token left in Redis after the run"
    );
    for table in [
        "runs",
        "run_steps",
        "run_messages",
        "tool_call_audit",
        "audit_log",
        "jobs",
        "outbox",
    ] {
        let leaked: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM platform.{table} t WHERE t::text LIKE '%eyJ%'"
        ))
        .fetch_one(&e.pool)
        .await
        .unwrap();
        assert_eq!(leaked, 0, "JWT-shaped value in platform.{table}");
    }
    let spans = format!("{:?}", e.spans.take());
    assert!(!spans.contains("eyJ"), "JWT-shaped value in the trace");
    assert!(spans.contains(&op_sub), "trace carries delegated_user_sub");

    // Developer: both tools are delegated; the timeout is clamped to the token.
    let (s, run) = submit_as(
        "dev-developer",
        json!({ "agent_id": agent, "input": input, "mode": "delegated" }),
    )
    .await;
    assert_eq!(s, 202, "{run}");
    let id = run["id"].as_str().unwrap().to_owned();
    let done = e.wait_terminal(&id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let allowed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM platform.tool_call_audit WHERE run_id = $1 AND decision = 'allowed'",
    )
    .bind(&id)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(allowed, 2);
    let limits: Value =
        sqlx::query_scalar("SELECT effective_limits FROM platform.runs WHERE id = $1")
            .bind(&id)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    let t = limits["timeout_seconds"].as_u64().unwrap();
    assert!(
        (10..=270).contains(&t),
        "timeout clamped to the 300 s token lifetime minus 30 s: {limits}"
    );
    e.cleanup().await;
}

/// A delegated run whose sealed token is gone by the time the worker starts fails
/// with `delegation_expired` instead of running without the user.
#[tokio::test]
#[ignore = "needs the compose stack"]
async fn delegated_run_without_token_fails_expired() {
    let e = env(vec![Scripted::Text("unreachable".into())], 0).await;
    let agent = e.agent(json!([{ "name": "echo" }])).await;
    let (s, run) = e
        .call_as(
            "dev-operator",
            Method::POST,
            "/v1/runs",
            Some(json!({ "agent_id": agent, "input": { "type": "text", "text": "go" }, "mode": "delegated" })),
            &[],
        )
        .await;
    assert_eq!(s, 202, "{run}");
    let id = run["id"].as_str().unwrap().to_owned();
    let key = platform_core::delegation::redis_key(&id);
    let mut con = redis_con(&e).await;
    let sealed: String = redis::cmd("GET")
        .arg(&key)
        .query_async(&mut con)
        .await
        .unwrap();
    assert!(!sealed.contains("eyJ"), "stored sealed, not plaintext");
    let ttl: i64 = redis::cmd("TTL")
        .arg(&key)
        .query_async(&mut con)
        .await
        .unwrap();
    assert!((1..=300).contains(&ttl), "TTL = token lifetime: {ttl}");
    let _: i64 = redis::cmd("DEL")
        .arg(&key)
        .query_async(&mut con)
        .await
        .unwrap();
    // Only now let a worker pick the run up.
    tokio::spawn(service::claim_loop(
        e.exec.clone(),
        e.stop.clone(),
        CancellationToken::new(),
    ));
    let done = e.wait_terminal(&id).await;
    assert_eq!(
        (done["status"].as_str(), done["error"]["code"].as_str()),
        (Some("failed"), Some("delegation_expired")),
        "{done}"
    );
    e.cleanup().await;
}

// --- M5: Langfuse tracing -----------------------------------------------------------

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn run_produces_one_langfuse_trace_with_expected_observations() {
    let e = env(
        vec![
            Scripted::ToolCalls(vec![
                ("echo".into(), json!({ "text": "ping" })),
                ("calculator".into(), json!({ "expression": "boom(" })),
            ]),
            Scripted::Text("done".into()),
        ],
        1,
    )
    .await;
    let agent = e
        .agent(json!([{ "name": "echo" }, { "name": "calculator" }]))
        .await;
    let (_, run) = e.submit(json!({ "agent_id": agent, "input": { "type": "text", "text": "go" }, "tags": ["e2e"] })).await;
    let id = run["id"].as_str().unwrap().to_owned();
    let trace_id = run["trace"]["langfuse_trace_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        run["trace"]["url"],
        format!("http://localhost:3000/project/agent-platform-dev/traces/{trace_id}")
    );
    assert_eq!(e.wait_terminal(&id).await["status"], "succeeded");

    let spans = e.spans.take();
    let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        spans.iter().filter(|s| s.trace_id == trace_id).count(),
        spans.len(),
        "one trace: {names:?}"
    );
    let ty = |n: &str| {
        spans
            .iter()
            .find(|s| s.name == n)
            .and_then(|s| s.attr_str(la::OBS_TYPE))
            .map(str::to_owned)
    };
    assert_eq!(ty("run").as_deref(), Some("agent"));
    assert_eq!(ty("identity.token_acquired").as_deref(), Some("event"));
    assert_eq!(ty("llm.turn.1").as_deref(), Some("generation"));
    assert_eq!(ty("llm.turn.2").as_deref(), Some("generation"));
    assert_eq!(ty("tool.echo").as_deref(), Some("tool"));
    assert_eq!(ty("tool.calculator").as_deref(), Some("tool"));
    assert_eq!(spans.len(), 6, "{names:?}");

    let root = spans.iter().find(|s| s.name == "run").unwrap();
    assert_eq!(
        root.attr_str(la::USER_ID).map(str::len),
        Some(36),
        "userId = initiator sub"
    );
    assert_eq!(
        root.attr_str(la::SESSION_ID),
        Some(id.as_str()),
        "sessionId = run id without a thread"
    );
    assert_eq!(root.attr_str(la::ENVIRONMENT), Some("test"));
    assert_eq!(root.attr_str(la::RELEASE), Some("test-release"));
    assert_eq!(
        root.attr_str("langfuse.trace.metadata.agent_client_id"),
        Some(format!("agent-{agent}").as_str())
    );
    assert_eq!(
        root.attr_str("langfuse.observation.metadata.status"),
        Some("succeeded")
    );
    let tags = format!("{:?}", root.attr(la::TRACE_TAGS).unwrap());
    for t in ["v1", "mode:autonomous", "source:api", "e2e"] {
        assert!(tags.contains(t), "{t} not in {tags}");
    }
    let gen1 = spans.iter().find(|s| s.name == "llm.turn.1").unwrap();
    assert_eq!(gen1.attr_str(la::OBS_MODEL), Some("fake-model"));
    let usage: Value = serde_json::from_str(gen1.attr_str(la::OBS_USAGE).unwrap()).unwrap();
    assert_eq!(
        (usage["input"].as_u64(), usage["output"].as_u64()),
        (Some(100), Some(20))
    );
    assert!(
        gen1.attr_str(la::OBS_MODEL_PARAMS)
            .unwrap()
            .contains("num_ctx")
    );
    assert!(
        gen1.attr_str(la::OBS_INPUT).unwrap().contains("go"),
        "turn 1 input = the new user message"
    );
    let gen2 = spans.iter().find(|s| s.name == "llm.turn.2").unwrap();
    assert!(
        gen2.attr_str(la::OBS_INPUT)
            .unwrap()
            .contains("tool_result"),
        "turn 2 input = tool results only"
    );
    assert!(
        !gen2.attr_str(la::OBS_INPUT).unwrap().contains("\"go\""),
        "no quadratic history in traces"
    );
    let calc = spans.iter().find(|s| s.name == "tool.calculator").unwrap();
    assert_eq!(
        calc.attr_str(la::OBS_LEVEL),
        Some("ERROR"),
        "failed tool call is an ERROR observation"
    );
    let ident = spans
        .iter()
        .find(|s| s.name == "identity.token_acquired")
        .unwrap();
    assert!(
        ident
            .attr_str("langfuse.observation.metadata.scopes_granted")
            .unwrap()
            .contains("tool:echo")
    );
    // The agent's access token never reaches the trace.
    assert!(
        !format!("{spans:?}").contains("eyJ"),
        "token leaked into spans"
    );
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn langfuse_down_does_not_fail_or_slow_runs() {
    let script = || {
        vec![
            Scripted::ToolCalls(vec![("echo".into(), json!({ "text": "x" }))]),
            Scripted::Text("ok".into()),
        ]
    };
    // Baseline with tracing to memory.
    let e = env(script(), 1).await;
    let agent = e.agent(json!([{ "name": "echo" }])).await;
    let t0 = std::time::Instant::now();
    let (_, run) = e
        .submit(json!({ "agent_id": agent, "input": { "type": "text", "text": "x" } }))
        .await;
    assert_eq!(
        e.wait_terminal(run["id"].as_str().unwrap()).await["status"],
        "succeeded"
    );
    let baseline = t0.elapsed();
    e.cleanup().await;

    // Langfuse unreachable (connection refused) and a black hole that never answers.
    for url in ["http://127.0.0.1:1", "http://10.255.255.1:3000"] {
        let exporter = LangfuseExporter::start(ExporterConfig {
            base_url: url.into(),
            public_key: "pk-lf-x".into(),
            secret_key: platform_core::Secret::new("sk-lf-x"),
            service: "test".into(),
            batch_size: 256,
            interval: Duration::from_millis(100),
            queue_capacity: 100,
            timeout: Duration::from_secs(10),
        });
        let e = env_with_sink(
            script(),
            1,
            Arc::new(exporter.clone()),
            InMemorySink::default(),
        )
        .await;
        let agent = e.agent(json!([{ "name": "echo" }])).await;
        let t0 = std::time::Instant::now();
        let (_, run) = e
            .submit(json!({ "agent_id": agent, "input": { "type": "text", "text": "x" } }))
            .await;
        let done = e.wait_terminal(run["id"].as_str().unwrap()).await;
        let took = t0.elapsed();
        assert_eq!(done["status"], "succeeded", "{url}: {done}");
        assert!(
            took < baseline + Duration::from_secs(2),
            "{url}: run took {took:?} vs baseline {baseline:?}"
        );
        assert_eq!(exporter.exported(), 0);
        e.cleanup().await;
    }
}

#[tokio::test]
#[ignore = "needs the compose stack incl. Langfuse"]
async fn trace_arrives_in_real_langfuse() {
    let cfg = Config::from_env().unwrap();
    let exporter = LangfuseExporter::start(ExporterConfig {
        base_url: cfg.langfuse.base_url.as_str().to_owned(),
        public_key: cfg.langfuse.public_key.clone().unwrap(),
        secret_key: cfg.langfuse.secret_key.clone().unwrap(),
        service: "platform-worker".into(),
        batch_size: 256,
        interval: Duration::from_millis(200),
        queue_capacity: 1000,
        timeout: Duration::from_secs(10),
    });
    let e = env_with_sink(
        vec![
            Scripted::ToolCalls(vec![("echo".into(), json!({ "text": "hello langfuse" }))]),
            Scripted::Text("done".into()),
        ],
        1,
        Arc::new(exporter.clone()),
        InMemorySink::default(),
    )
    .await;
    let agent = e.agent(json!([{ "name": "echo" }])).await;
    let (_, run) = e
        .submit(json!({ "agent_id": agent, "input": { "type": "text", "text": "x" } }))
        .await;
    let trace_id = run["trace"]["langfuse_trace_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        e.wait_terminal(run["id"].as_str().unwrap()).await["status"],
        "succeeded"
    );
    exporter.flush(Duration::from_secs(5)).await;
    assert!(exporter.exported() >= 5, "exported {}", exporter.exported());

    let auth = format!(
        "Basic {}",
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            format!(
                "{}:{}",
                cfg.langfuse.public_key.unwrap(),
                cfg.langfuse.secret_key.unwrap().expose()
            )
        )
    );
    let url = format!(
        "{}/api/public/v2/observations?traceId={trace_id}&fields=core,basic,io,usage,model,metadata&limit=50",
        cfg.langfuse.base_url.as_str().trim_end_matches('/')
    );
    let mut obs = Vec::new();
    for _ in 0..40 {
        let r: Value = e
            .http
            .get(&url)
            .header("authorization", &auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        obs = r["data"].as_array().cloned().unwrap_or_default();
        if obs.len() >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    let types: Vec<String> = obs
        .iter()
        .map(|o| {
            format!(
                "{}:{}",
                o["type"].as_str().unwrap_or(""),
                o["name"].as_str().unwrap_or("")
            )
        })
        .collect();
    for want in [
        "AGENT:run",
        "EVENT:identity.token_acquired",
        "GENERATION:llm.turn.1",
        "GENERATION:llm.turn.2",
        "TOOL:tool.echo",
    ] {
        assert!(
            types.iter().any(|t| t == want),
            "{want} missing in {types:?}"
        );
    }
    let generation = obs.iter().find(|o| o["name"] == "llm.turn.1").unwrap();
    assert_eq!(generation["model"], "fake-model");
    assert_eq!(generation["usageDetails"]["input"], 100);
    let root = obs.iter().find(|o| o["name"] == "run").unwrap();
    assert_eq!(root["environment"], "test");
    assert_eq!(root["version"], "v1");
    e.cleanup().await;
}

// --- M6: scores, feedback, evaluations ------------------------------------------------------

/// A wiremock Langfuse serving one dataset (`eval-ds`, 2 items) and accepting scores
/// and dataset-run items.
async fn langfuse_mock() -> MockServer {
    let lf = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/public/v2/datasets/eval-ds"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "id": "ds1", "name": "eval-ds" })),
        )
        .mount(&lf)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/public/v2/datasets/missing-ds"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&lf)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/public/dataset-items"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [
            { "id": "i1", "input": { "type": "text", "text": "2+2?" }, "expectedOutput": "4", "status": "ACTIVE" },
            { "id": "i2", "input": "3+3?", "expectedOutput": "6", "status": "ACTIVE" },
            { "id": "old", "input": "x", "expectedOutput": "y", "status": "ARCHIVED" }
        ], "meta": { "totalItems": 3 } })))
        .mount(&lf)
        .await;
    for p in ["/api/public/scores", "/api/public/dataset-run-items"] {
        Mock::given(method("POST"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "x" })))
            .mount(&lf)
            .await;
    }
    lf
}

/// Bodies POSTed to `path` on the mock.
async fn posted(lf: &MockServer, p: &str) -> Vec<Value> {
    lf.received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path() == p)
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

async fn drain_all(e: &Env) {
    let api = e.api_state.langfuse.clone().unwrap();
    for _ in 0..20 {
        platform_worker::scoring::drain_once(&e.pool, &api, 3).await;
        if platform_db::outbox::pending(&e.pool).await.unwrap() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("outbox did not drain");
}

impl Env {
    async fn wait_evaluation(&self, id: &str) -> Value {
        for _ in 0..300 {
            let (_, ev) = self
                .call(Method::GET, &format!("/v1/evaluations/{id}"), None, &[])
                .await;
            if ["succeeded", "failed", "cancelled"].contains(&ev["status"].as_str().unwrap_or("")) {
                return ev;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let (_, ev) = self
            .call(Method::GET, &format!("/v1/evaluations/{id}"), None, &[])
            .await;
        let (_, items) = self
            .call(
                Method::GET,
                &format!("/v1/evaluations/{id}/items"),
                None,
                &[],
            )
            .await;
        let jobs: Vec<(String, String, i32, Option<String>)> =
            sqlx::query_as("SELECT queue, kind, attempts, last_error FROM platform.jobs")
                .fetch_all(&self.pool)
                .await
                .unwrap();
        let dead: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT kind, last_error FROM platform.jobs_dead")
                .fetch_all(&self.pool)
                .await
                .unwrap();
        panic!(
            "evaluation {id} did not finish: {ev}
items {items}
jobs {jobs:?}
dead {dead:?}"
        );
    }
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn evaluation_two_versions_scores_compare_and_publish_gate() {
    let lf = langfuse_mock().await;
    let spans = InMemorySink::default();
    let correct = |s: f64| Scripted::Text(format!(r#"{{"score": {s}, "reasoning": "graded"}}"#));
    // Concurrency 1 → strict order: item run, its judge call, next item run, …
    let e = env_full(
        vec![
            // evaluation 1 (v1): i1 right, i2 wrong; i2's judge replies invalid twice → missing
            Scripted::Text("4".into()),
            correct(1.0),
            Scripted::Text("7".into()),
            Scripted::Text("looks fine to me".into()),
            Scripted::Text(r#"{"score": "high"}"#.into()),
            // evaluation 2 (v2): both right
            Scripted::Text("4".into()),
            correct(1.0),
            Scripted::Text(" 6 ".into()),
            correct(1.0),
        ],
        2,
        Arc::new(spans.clone()),
        spans.clone(),
        Some(lf.uri()),
    )
    .await;
    let agent = e.agent(json!([{ "name": "calculator" }])).await;
    let (s, v2) = e
        .call(Method::POST, &format!("/v1/agents/{agent}/versions"), Some(json!({ "config": {
            "model": { "provider": "ollama", "name": "qwen3:8b" }, "system_prompt": "t2", "tools": [{ "name": "calculator" }] } })), &[])
        .await;
    assert_eq!(s, 201, "{v2}");
    let body = |version: i32| {
        json!({ "agent_id": agent, "agent_version": version, "dataset_name": "eval-ds",
                "scorers": [{ "id": "exact_match" }, { "id": "llm_judge", "params": { "rubric": "correctness" } },
                            { "id": "tool_not_called", "params": { "tool_name": "http_fetch" } }],
                "thresholds": { "exact_match": { "min_mean": 0.9 }, "run_success": { "min_mean": 1.0 } },
                "concurrency": 1, "name": format!("v{version}") })
    };

    // Validation & authorization.
    let mut bad = body(1);
    bad["scorers"] = json!([{ "id": "nope" }]);
    bad["thresholds"] = json!({ "unknown_score": { "min_mean": 1 } });
    let (s, err) = e
        .call(Method::POST, "/v1/evaluations", Some(bad), &[])
        .await;
    assert_eq!(s, 422, "{err}");
    let mut missing = body(1);
    missing["dataset_name"] = json!("missing-ds");
    let (s, err) = e
        .call(Method::POST, "/v1/evaluations", Some(missing), &[])
        .await;
    assert_eq!(
        (s, err["code"].as_str()),
        (404, Some("dataset_not_found")),
        "{err}"
    );
    let mut side = body(1);
    side["allow_side_effects"] = json!(true);
    let (s, _) = e
        .call(Method::POST, "/v1/evaluations", Some(side), &[])
        .await;
    assert_eq!(s, 403, "allow_side_effects is admin only");

    // Evaluation 1 (v1).
    let (s, ev1) = e
        .call(
            Method::POST,
            "/v1/evaluations",
            Some(body(1)),
            &[("idempotency-key", "evl-k1")],
        )
        .await;
    assert_eq!(s, 202, "{ev1}");
    assert_eq!(ev1["status"], "queued");
    assert!(ev1["thresholds"]["exact_match"]["passed"].is_null());
    let id1 = ev1["id"].as_str().unwrap().to_owned();
    let (_, replay) = e
        .call(
            Method::POST,
            "/v1/evaluations",
            Some(body(1)),
            &[("idempotency-key", "evl-k1")],
        )
        .await;
    assert_eq!(replay["id"], id1.as_str(), "idempotent replay");
    let ev1 = e.wait_evaluation(&id1).await;
    assert_eq!(ev1["status"], "succeeded", "{ev1}");
    assert_eq!(
        ev1["progress"],
        json!({ "total": 2, "completed": 2, "failed": 0 })
    );
    assert_eq!(ev1["aggregates"]["exact_match"]["mean"], 0.5);
    assert_eq!(ev1["aggregates"]["run_success"]["mean"], 1.0);
    assert_eq!(ev1["aggregates"]["correctness"]["count"], 1);
    assert_eq!(
        ev1["aggregates"]["correctness"]["missing"], 1,
        "invalid verdict twice → missing, not fabricated"
    );
    assert_eq!(ev1["aggregates"]["tool_not_called:http_fetch"]["mean"], 1.0);
    assert_eq!(ev1["thresholds"]["exact_match"]["passed"], false);
    assert_eq!(ev1["passed"], false);
    assert!(
        ev1["langfuse"]["dataset_run_name"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{id1} · "))
    );

    let (_, items) = e
        .call(
            Method::GET,
            &format!("/v1/evaluations/{id1}/items"),
            None,
            &[],
        )
        .await;
    let items = items["data"].as_array().unwrap().clone();
    assert_eq!(items.len(), 2, "archived item skipped");
    let i2 = items.iter().find(|i| i["dataset_item_id"] == "i2").unwrap();
    assert_eq!(i2["scores"]["exact_match"], false);
    assert!(i2["scores"]["correctness"].is_null());
    assert!(
        i2["error"]["scorer_errors"]["correctness"]
            .as_str()
            .unwrap()
            .contains("invalid after retry")
    );
    let run_id = items[0]["run_id"].as_str().unwrap().to_owned();
    let (_, run) = e
        .call(Method::GET, &format!("/v1/runs/{run_id}"), None, &[])
        .await;
    assert_eq!(run["source"], "evaluation");
    assert!(
        run["tags"]
            .as_array()
            .unwrap()
            .contains(&json!(format!("eval:{id1}")))
    );

    // Evaluation 2 (v2) passes.
    let (s, ev2) = e
        .call(Method::POST, "/v1/evaluations", Some(body(2)), &[])
        .await;
    assert_eq!(s, 202, "{ev2}");
    let id2 = ev2["id"].as_str().unwrap().to_owned();
    let ev2 = e.wait_evaluation(&id2).await;
    assert_eq!(
        (ev2["status"].as_str(), ev2["passed"].as_bool()),
        (Some("succeeded"), Some(true)),
        "{ev2}"
    );
    assert_eq!(ev2["aggregates"]["exact_match"]["mean"], 1.0);

    // Compare: per-item deltas from our DB.
    let (s, cmp) = e
        .call(
            Method::GET,
            &format!("/v1/evaluations/compare?ids={id1},{id2}"),
            None,
            &[],
        )
        .await;
    assert_eq!(s, 200, "{cmp}");
    assert_eq!(cmp["aggregate_deltas"]["exact_match"]["delta"], 0.5);
    let d2 = cmp["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["dataset_item_id"] == "i2")
        .unwrap();
    assert_eq!(
        d2["scores"]["exact_match"],
        json!({ "a": 0.0, "b": 1.0, "delta": 1.0 })
    );
    let (s, _) = e
        .call(
            Method::GET,
            &format!("/v1/evaluations/compare?ids={id1}"),
            None,
            &[],
        )
        .await;
    assert_eq!(s, 422);
    let (_, list) = e
        .call(
            Method::GET,
            &format!("/v1/evaluations?agent_id={agent}"),
            None,
            &[],
        )
        .await;
    assert_eq!(list["data"].as_array().unwrap().len(), 2);

    // Publish gate.
    let publish = |evl: &str| json!({ "require_evaluation_id": evl });
    let (s, err) = e
        .call(
            Method::POST,
            &format!("/v1/agents/{agent}/versions/2/publish"),
            Some(publish(&id1)),
            &[],
        )
        .await;
    assert_eq!(s, 409, "evaluation of another version: {err}");
    let (s, err) = e
        .call(
            Method::POST,
            &format!("/v1/agents/{agent}/versions/1/publish"),
            Some(publish(&id1)),
            &[],
        )
        .await;
    assert_eq!(
        (s, err["code"].as_str()),
        (409, Some("precondition_failed")),
        "failed thresholds: {err}"
    );
    let (s, v) = e
        .call(
            Method::POST,
            &format!("/v1/agents/{agent}/versions/2/publish"),
            Some(publish(&id2)),
            &[],
        )
        .await;
    assert_eq!((s, v["status"].as_str()), (200, Some("published")), "{v}");

    // Feedback → outbox → Langfuse score with comment and author.
    let (s, fb) = e
        .call(
            Method::POST,
            &format!("/v1/runs/{run_id}/feedback"),
            Some(json!({ "name": "user_feedback", "value": -1, "comment": "wrong total" })),
            &[],
        )
        .await;
    assert_eq!(s, 201, "{fb}");
    assert!(fb["id"].as_str().unwrap().starts_with("fb_"));
    let (s, _) = e
        .call(
            Method::POST,
            &format!("/v1/runs/{run_id}/feedback"),
            Some(json!({ "name": "user_feedback", "value": 3 })),
            &[],
        )
        .await;
    assert_eq!(s, 422);
    let (s, _) = e
        .call(
            Method::POST,
            &format!("/v1/runs/{run_id}/feedback"),
            Some(json!({ "name": "vibes", "value": 1 })),
            &[],
        )
        .await;
    assert_eq!(s, 422);

    drain_all(&e).await;
    let scores = posted(&lf, "/api/public/scores").await;
    let fbs: Vec<&Value> = scores
        .iter()
        .filter(|s| s["name"] == "user_feedback")
        .collect();
    assert_eq!(fbs.len(), 1);
    assert_eq!(fbs[0]["comment"], "wrong total");
    assert_eq!(fbs[0]["value"], -1.0);
    assert!(fbs[0]["metadata"]["author_sub"].is_string());
    // Automatic scores for every terminal run (4 evaluation runs), deterministic ids.
    let run_success: Vec<&Value> = scores
        .iter()
        .filter(|s| s["name"] == "run_success")
        .collect();
    let ids: std::collections::HashSet<&str> = run_success
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 4, "{run_success:?}");
    assert!(
        run_success
            .iter()
            .all(|s| s["dataType"] == "BOOLEAN" && s["traceId"].as_str().unwrap().len() == 32)
    );
    for n in [
        "terminal_status",
        "error_code",
        "turns",
        "limit_hit",
        "exact_match",
        "correctness",
    ] {
        assert!(scores.iter().any(|s| s["name"] == n), "missing score {n}");
    }
    let judged = scores.iter().find(|s| s["name"] == "correctness").unwrap();
    assert_eq!(judged["comment"], "graded");
    assert_eq!(judged["metadata"]["rubric_version"], "1");
    // Dataset-run items link each evaluation run's trace to its item.
    let dris = posted(&lf, "/api/public/dataset-run-items").await;
    assert_eq!(dris.len(), 4);
    assert!(dris.iter().any(|d| d["runName"].as_str().unwrap().starts_with(&id1) && d["datasetItemId"] == "i2"));
    assert_eq!(dris[0]["metadata"]["agent_id"], agent.as_str());
    // Judge calls have their own traces.
    let judge_spans: Vec<_> = spans
        .take()
        .into_iter()
        .filter(|s| s.attr_str(la::TRACE_NAME) == Some("judge:llm_judge:correctness"))
        .collect();
    assert_eq!(judge_spans.len(), 5, "3 valid + 2 invalid attempts");
    e.cleanup().await;
}

#[tokio::test]
#[ignore = "needs the compose stack"]
async fn evaluation_cancel_and_outbox_backoff() {
    let lf = langfuse_mock().await;
    let spans = InMemorySink::default();
    let e = env_full(
        vec![Scripted::Slow(
            Duration::from_secs(20),
            Box::new(Scripted::Text("4".into())),
        )],
        1,
        Arc::new(spans.clone()),
        spans,
        Some(lf.uri()),
    )
    .await;
    let agent = e.agent(json!([])).await;
    let (s, ev) = e
        .call(
            Method::POST,
            "/v1/evaluations",
            Some(json!({ "agent_id": agent, "agent_version": 1,
            "dataset_name": "eval-ds", "scorers": [{ "id": "exact_match" }], "concurrency": 1 })),
            &[],
        )
        .await;
    assert_eq!(s, 202, "{ev}");
    let id = ev["id"].as_str().unwrap().to_owned();
    // Wait until the first item's run is in flight, then cancel.
    for _ in 0..100 {
        let (_, items) = e
            .call(
                Method::GET,
                &format!("/v1/evaluations/{id}/items"),
                None,
                &[],
            )
            .await;
        if items["data"]
            .as_array()
            .is_some_and(|a| a.iter().any(|i| i["status"] == "running"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (s, c) = e
        .call(
            Method::POST,
            &format!("/v1/evaluations/{id}/cancel"),
            None,
            &[],
        )
        .await;
    assert_eq!((s, c["status"].as_str()), (202, Some("cancelled")), "{c}");
    let (s, _) = e
        .call(
            Method::POST,
            &format!("/v1/evaluations/{id}/cancel"),
            None,
            &[],
        )
        .await;
    assert_eq!(s, 409);
    let ev = e.wait_evaluation(&id).await;
    assert_eq!(ev["status"], "cancelled");
    assert!(ev["passed"].is_null());
    let (_, items) = e
        .call(
            Method::GET,
            &format!("/v1/evaluations/{id}/items"),
            None,
            &[],
        )
        .await;
    let run_id = items["data"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|i| i["run_id"].as_str())
        .unwrap()
        .to_owned();
    let run = e.wait_terminal(&run_id).await;
    assert_eq!(
        run["status"], "cancelled",
        "in-flight evaluation run cancelled: {run}"
    );

    // Outbox: Langfuse down → retried with backoff, then dead-lettered; never lost silently.
    let down =
        platform_observability::LangfuseApi::new(&platform_observability::LangfuseApiConfig {
            base_url: "http://127.0.0.1:1".into(),
            public_key: "pk".into(),
            secret_key: platform_core::Secret::new("sk"),
            timeout: Duration::from_millis(500),
        })
        .unwrap();
    sqlx::query("UPDATE platform.outbox SET delivered_at = now()")
        .execute(&e.pool)
        .await
        .unwrap();
    let mut tx = e.pool.begin().await.unwrap();
    platform_db::outbox::enqueue(
        &mut tx,
        "score",
        &json!({ "id": "x", "traceId": "t", "name": "turns", "value": 1 }),
        Some("score:test"),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let (ok, failed) = platform_worker::scoring::drain_once(&e.pool, &down, 2).await;
    assert_eq!((ok, failed), (0, 1));
    let (attempts, future): (i32, bool) = sqlx::query_as(
        "SELECT attempts, next_attempt_at > now() FROM platform.outbox WHERE dedup_key = 'score:test'",
    )
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!((attempts, future), (1, true), "rescheduled with backoff");
    sqlx::query(
        "UPDATE platform.outbox SET next_attempt_at = now() WHERE dedup_key = 'score:test'",
    )
    .execute(&e.pool)
    .await
    .unwrap();
    platform_worker::scoring::drain_once(&e.pool, &down, 2).await;
    assert_eq!(
        platform_db::outbox::pending(&e.pool).await.unwrap(),
        0,
        "dead-lettered after max attempts"
    );
    let err: Option<String> =
        sqlx::query_scalar("SELECT last_error FROM platform.outbox WHERE dedup_key = 'score:test'")
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert!(err.unwrap().contains("unavailable"));
    e.cleanup().await;
}
