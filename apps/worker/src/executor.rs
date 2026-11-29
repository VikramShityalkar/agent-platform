//! Run executor: wires the agent loop to Keycloak (agent token), the tool
//! gateway, Postgres (messages, steps, run state) and Redis (events, cancel).

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI32, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use platform_auth::token_client::{AgentTokenClient, TokenError};
use platform_core::{
    Secret, agent_config::AgentConfig, crypto::SecretBox, delegation, events, ids::StepId,
};
use platform_db::{agents, conversation, identities, runs, tools as db_tools, versions};
use platform_llm::{BoxFuture, DeltaSink, LlmProvider, Message, Part, Role, ToolSpec};
use platform_observability::{
    Generation, RunTrace, SpanSink, ToolSpan, TraceContext, run_trace::now_ns,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::agent_loop::{
    self, LoopInput, Recorder, RunCounters, RunError, Step, ToolOutcome, ToolRunner,
};

/// Why a run's token was cancelled.
pub const REASON_NONE: u8 = 0;
pub const REASON_USER: u8 = 1;
pub const REASON_TIMEOUT: u8 = 2;
pub const REASON_SHUTDOWN: u8 = 3;

/// Cancellation handle of one in-flight run.
#[derive(Clone)]
pub struct RunCancel {
    pub token: CancellationToken,
    pub reason: Arc<AtomicU8>,
}

impl RunCancel {
    pub fn cancel(&self, reason: u8) {
        let _ =
            self.reason
                .compare_exchange(REASON_NONE, reason, Ordering::SeqCst, Ordering::SeqCst);
        self.token.cancel();
    }
}

/// In-flight runs of this worker, for control messages and shutdown.
#[derive(Clone, Default)]
pub struct Inflight(pub Arc<Mutex<HashMap<String, RunCancel>>>);

impl Inflight {
    pub fn cancel(&self, run_id: &str, reason: u8) -> bool {
        let map = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(run_id).map(|c| c.cancel(reason)).is_some()
    }

    pub fn cancel_all(&self, reason: u8) {
        for c in self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
        {
            c.cancel(reason);
        }
    }

    fn insert(&self, run_id: &str, c: RunCancel) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(run_id.to_owned(), c);
    }

    fn remove(&self, run_id: &str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(run_id);
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

/// Provider wrapper enforcing per-provider concurrency (doc 03 §3).
pub struct Limited {
    pub inner: Arc<dyn LlmProvider>,
    pub permits: Arc<Semaphore>,
}

impl LlmProvider for Limited {
    fn id(&self) -> &'static str {
        self.inner.id()
    }
    fn turn<'a>(
        &'a self,
        req: platform_llm::TurnRequest<'a>,
        deltas: DeltaSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<platform_llm::TurnResult, platform_llm::LlmError>> {
        Box::pin(async move {
            let _permit = tokio::select! {
                () = cancel.cancelled() => return Err(platform_llm::LlmError::Cancelled),
                p = self.permits.acquire() => p.map_err(|_| platform_llm::LlmError::Unavailable("shutting down".into()))?,
            };
            self.inner.turn(req, deltas, cancel).await
        })
    }
}

/// Shared services for all runs.
#[derive(Clone)]
pub struct Executor {
    pub pool: PgPool,
    pub redis: Option<redis::Client>,
    pub providers: Arc<HashMap<String, Arc<dyn LlmProvider>>>,
    pub tokens: Arc<AgentTokenClient>,
    pub secrets: SecretBox,
    pub gateway_url: String,
    pub http: reqwest::Client,
    pub worker_id: String,
    pub inflight: Inflight,
    pub ollama_pricing: Option<(f64, f64)>,
    pub cancel_poll: Duration,
    /// Langfuse span sink (exporter, no-op, or in-memory in tests).
    pub traces: Arc<dyn SpanSink>,
    pub environment: String,
    pub release: String,
    /// Judges, Langfuse REST client and outbox settings (M6).
    pub scoring: crate::scoring::Scoring,
}

// --- events ----------------------------------------------------------------------------

/// Appends to the run's Redis stream and publishes live. Event failures are logged only.
#[derive(Clone)]
pub struct Events {
    redis: Option<redis::Client>,
    run_id: String,
    seq: Arc<AtomicI32>,
}

impl Events {
    #[must_use]
    pub fn new(redis: Option<redis::Client>, run_id: &str) -> Self {
        Self {
            redis,
            run_id: run_id.to_owned(),
            seq: Arc::new(AtomicI32::new(0)),
        }
    }

    pub async fn emit(&self, kind: &str, data: Value) {
        let Some(client) = &self.redis else { return };
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let ts = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        let body =
            json!({ "type": kind, "run_id": self.run_id, "seq": seq, "ts": ts, "data": data });
        let result: redis::RedisResult<()> = async {
            let mut con = client.get_multiplexed_async_connection().await?;
            let key = events::stream_key(&self.run_id);
            let id: String = redis::cmd("XADD")
                .arg(&key)
                .arg("MAXLEN")
                .arg("~")
                .arg(events::STREAM_MAXLEN)
                .arg("*")
                .arg("event")
                .arg(body.to_string())
                .query_async(&mut con)
                .await?;
            let mut live = body.clone();
            live["id"] = json!(id);
            redis::pipe()
                .cmd("EXPIRE")
                .arg(&key)
                .arg(events::STREAM_TTL_SECS)
                .ignore()
                .cmd("PUBLISH")
                .arg(events::events_channel(&self.run_id))
                .arg(live.to_string())
                .ignore()
                .query_async::<()>(&mut con)
                .await
        }
        .await;
        if let Err(e) = result {
            tracing::warn!(run_id = %self.run_id, error = %e, "event publish failed");
        }
    }
}

// --- recorder ---------------------------------------------------------------------------

struct DbRecorder {
    pool: PgPool,
    run_id: String,
    thread_id: Option<String>,
    msg_seq: AtomicI32,
    step_seq: AtomicI32,
    events: Events,
    redact_inputs: bool,
    trace: Arc<RunTrace>,
    /// Messages recorded since the last generation (its trace input).
    pending: Mutex<Vec<Value>>,
    pricing: Option<(f64, f64)>,
    model_params: Value,
}

fn span_start(started: Instant) -> (u128, u128) {
    let end = now_ns();
    (end.saturating_sub(started.elapsed().as_nanos()), end)
}

impl DbRecorder {
    /// Emit the Langfuse observation for a step (doc 06 §3.1).
    fn trace_step(&self, s: &Step, started: Instant) {
        let (start_ns, end_ns) = span_start(started);
        match s {
            Step::Llm {
                turn,
                model,
                stop,
                usage,
                first_token_ms,
                ok,
                error,
                ..
            } => {
                let mut pending = std::mem::take(
                    &mut *self
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                // On success the last recorded message is this turn's assistant output.
                let output = if *ok {
                    pending.pop().unwrap_or(Value::Null)
                } else {
                    Value::Null
                };
                #[allow(clippy::cast_precision_loss)]
                let cost_usd = self.pricing.map_or(0.0, |(i, o)| {
                    usage.input_tokens as f64 / 1e6 * i + usage.output_tokens as f64 / 1e6 * o
                });
                self.trace.generation(&Generation {
                    turn: *turn,
                    model: model.clone(),
                    params: self.model_params.clone(),
                    input: Value::Array(pending),
                    output,
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cache_read_tokens: usage.cache_read_input_tokens,
                    cache_creation_tokens: usage.cache_creation_input_tokens,
                    cost_usd,
                    stop: stop.clone(),
                    first_token_ms: *first_token_ms,
                    error: error.clone(),
                    start_ns,
                    end_ns,
                });
            }
            Step::Tool {
                tool_call_id,
                tool_name,
                input,
                output_preview,
                error,
                duration_ms,
                ..
            } => {
                self.trace.tool(&ToolSpan {
                    name: tool_name.clone(),
                    tool_call_id: tool_call_id.clone(),
                    input: input.clone(),
                    output: output_preview.clone(),
                    error_code: error.clone(),
                    gateway_ms: *duration_ms,
                    start_ns,
                    end_ns,
                });
            }
        }
    }
}

impl Recorder for DbRecorder {
    fn message<'a>(&'a self, m: &'a Message) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let seq = self.msg_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let parts = serde_json::to_value(&m.parts).map_err(|e| e.to_string())?;
            self.pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(json!({ "role": m.role.as_str(), "parts": parts }));
            let raw = m
                .provider_raw
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|e| e.to_string())?;
            conversation::insert_message(
                &self.pool,
                &self.run_id,
                self.thread_id.as_deref(),
                seq,
                m.role.as_str(),
                &parts,
                raw.as_ref(),
            )
            .await
            .map_err(|e| e.to_string())
        })
    }

    fn step(&self, s: Step, started: Instant) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let seq = self.step_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let elapsed = started.elapsed();
            let finished_at = time::OffsetDateTime::now_utc();
            let started_at = finished_at - elapsed;
            let duration_ms = i32::try_from(elapsed.as_millis()).unwrap_or(i32::MAX);
            self.trace_step(&s, started);
            let row = match s {
                Step::Llm {
                    turn,
                    model,
                    stop,
                    usage,
                    latency_ms,
                    first_token_ms,
                    ok,
                    error,
                } => conversation::StepRow {
                    id: StepId::new().to_string(),
                    run_id: self.run_id.clone(),
                    seq,
                    r#type: "llm_turn".into(),
                    status: if ok { "succeeded" } else { "failed" }.into(),
                    started_at,
                    finished_at,
                    duration_ms,
                    llm: Some(
                        json!({ "turn": turn, "model": model, "stop": stop, "usage": usage, "latency_ms": latency_ms, "first_token_ms": first_token_ms, "error": error }),
                    ),
                    tool: None,
                },
                Step::Tool {
                    tool_call_id,
                    tool_name,
                    input,
                    ok,
                    output_preview,
                    error,
                    duration_ms: tool_ms,
                } => conversation::StepRow {
                    id: StepId::new().to_string(),
                    run_id: self.run_id.clone(),
                    seq,
                    r#type: "tool_call".into(),
                    status: if ok { "succeeded" } else { "failed" }.into(),
                    started_at,
                    finished_at,
                    duration_ms,
                    llm: None,
                    tool: Some(
                        json!({ "tool_call_id": tool_call_id, "tool_name": tool_name,
                        "input": if self.redact_inputs { json!("[redacted]") } else { input },
                        "ok": ok, "output_preview": output_preview, "error": error, "gateway_ms": tool_ms }),
                    ),
                },
            };
            conversation::insert_step(&self.pool, &row)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn event(&self, kind: &'static str, mut data: Value) -> BoxFuture<'_, ()> {
        if self.redact_inputs && kind == "tool.call.started" {
            data["input"] = json!("[redacted]");
        }
        Box::pin(async move { self.events.emit(kind, data).await })
    }

    fn deltas(&self, turn: u32) -> DeltaSink {
        let events = self.events.clone();
        Arc::new(move |text: &str| {
            let events = events.clone();
            let text = text.to_owned();
            tokio::spawn(async move {
                events
                    .emit("llm.delta", json!({ "turn": turn, "text": text }))
                    .await;
            });
        })
    }
}

// --- gateway client ---------------------------------------------------------------------

struct Gateway {
    http: reqwest::Client,
    url: String,
    run_id: String,
    source: String,
    agent_version: i32,
    client_id: String,
    secret: Secret,
    scopes: Vec<String>,
    tokens: Arc<AgentTokenClient>,
    /// Delegated runs only: the exchanged user token (doc 02 §7.1 step 4).
    delegated: Option<Secret>,
}

impl ToolRunner for Gateway {
    fn call<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
        args: &'a Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            // Cached until 60 s before expiry; refreshed transparently (doc 02 §3.4).
            let token = match self
                .tokens
                .token(&self.client_id, &self.secret, &self.scopes)
                .await
            {
                Ok(t) => t,
                Err(e) => return token_fatal(&e),
            };
            let mut req = self
                .http
                .post(format!("{}/v1/tool-calls", self.url))
                .bearer_auth(token.access_token.expose())
                .header("x-run-id", &self.run_id)
                .header("x-run-source", &self.source);
            if let Some(d) = &self.delegated {
                req = req.header("x-delegated-token", d.expose());
            }
            let req = req.json(&json!({ "tool_name": name, "tool_call_id": id, "input": args, "agent_version": self.agent_version }));
            let started = Instant::now();
            let res = tokio::select! {
                () = cancel.cancelled() => return ToolOutcome::Error { code: "cancelled".into(), message: "run cancelled".into(), duration_ms: 0 },
                r = req.send() => r,
            };
            let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let res = match res {
                Ok(r) => r,
                Err(e) => {
                    return ToolOutcome::Error {
                        code: "gateway_unavailable".into(),
                        message: e.without_url().to_string(),
                        duration_ms: ms,
                    };
                }
            };
            let status = res.status().as_u16();
            let body: Value = res.json().await.unwrap_or(Value::Null);
            match status {
                200 if body["ok"] == true => {
                    let content = match &body["output"] {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    ToolOutcome::Ok {
                        content,
                        duration_ms: ms,
                    }
                }
                200 => ToolOutcome::Error {
                    code: body["error"]["code"]
                        .as_str()
                        .unwrap_or("tool_error")
                        .to_owned(),
                    message: body["error"]["message"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    duration_ms: ms,
                },
                // Identity problems end the run (doc 03 §4.1).
                401 => ToolOutcome::Fatal {
                    code: "identity_disabled",
                    message: "gateway rejected the agent token".into(),
                },
                403 if body["code"] == "agent_disabled" => ToolOutcome::Fatal {
                    code: "identity_disabled",
                    message: "agent is disabled".into(),
                },
                _ => ToolOutcome::Error {
                    code: body["code"].as_str().unwrap_or("gateway_error").to_owned(),
                    message: body["detail"]
                        .as_str()
                        .map_or_else(|| format!("gateway returned {status}"), str::to_owned)
                        + &body["errors"]
                            .as_array()
                            .map(|e| format!(" {}", Value::Array(e.clone())))
                            .unwrap_or_default(),
                    duration_ms: ms,
                },
            }
        })
    }
}

fn token_fatal(e: &TokenError) -> ToolOutcome {
    match e {
        TokenError::IdentityDisabled(_) => ToolOutcome::Fatal {
            code: "identity_disabled",
            message: e.to_string(),
        },
        TokenError::ScopeMismatch(_) => ToolOutcome::Fatal {
            code: "identity_scope_mismatch",
            message: e.to_string(),
        },
        TokenError::Unavailable(_) | TokenError::Protocol(_) => ToolOutcome::Fatal {
            code: "internal_error",
            message: format!("cannot get agent token: {e}"),
        },
    }
}

fn token_error(e: &TokenError) -> RunError {
    match token_fatal(e) {
        ToolOutcome::Fatal { code, message } => RunError::new(code, message),
        _ => RunError::new("internal_error", e.to_string()),
    }
}

// --- input conversion -----------------------------------------------------------------------

/// `RunInput` (doc 04 §3) → one user message.
#[must_use]
pub fn input_message(input: &Value) -> Message {
    if input["type"] == "text" {
        return Message::user_text(input["text"].as_str().unwrap_or_default());
    }
    let mut parts = Vec::new();
    for m in input["messages"].as_array().into_iter().flatten() {
        match &m["content"] {
            Value::String(s) => parts.push(Part::Text { text: s.clone() }),
            Value::Array(items) => {
                for p in items {
                    match p["type"].as_str() {
                        Some("text") => parts.push(Part::Text {
                            text: p["text"].as_str().unwrap_or_default().to_owned(),
                        }),
                        Some("image") => parts.push(Part::Image {
                            media_type: p["media_type"].as_str().unwrap_or_default().to_owned(),
                            data_base64: p["data_base64"].as_str().unwrap_or_default().to_owned(),
                        }),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Message {
        role: Role::User,
        parts,
        provider_raw: None,
    }
}

fn row_to_message(r: &conversation::MessageRow) -> Option<Message> {
    let role = match r.role.as_str() {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        _ => return None,
    };
    Some(Message {
        role,
        parts: serde_json::from_value(r.parts.clone()).ok()?,
        provider_raw: r
            .provider_raw
            .clone()
            .and_then(|v| serde_json::from_value(v).ok()),
    })
}

// --- execute ------------------------------------------------------------------------------------

impl Executor {
    /// Execute one run end to end. Returns once the run is terminal (or was not ours to run).
    pub async fn execute(&self, run_id: &str, root: &CancellationToken) {
        if !matches!(
            runs::start(&self.pool, run_id, &self.worker_id).await,
            Ok(true)
        ) {
            tracing::info!(%run_id, "run not queued any more; skipping");
            return;
        }
        let events = Events::new(self.redis.clone(), run_id);
        events
            .emit("run.status", json!({ "status": "running" }))
            .await;

        let cancel = RunCancel {
            token: root.child_token(),
            reason: Arc::new(AtomicU8::new(REASON_NONE)),
        };
        self.inflight.insert(run_id, cancel.clone());
        let watcher = self.spawn_cancel_poll(run_id, &cancel);
        let mut counters = RunCounters::default();
        let mut trace = None;
        let result = self
            .run_inner(run_id, &events, &cancel, &mut counters, &mut trace)
            .await;
        watcher.abort();
        self.inflight.remove(run_id);
        self.drop_delegated_token(run_id).await;
        self.finalize(
            run_id,
            result,
            &counters,
            &events,
            cancel.reason.load(Ordering::SeqCst),
            trace,
        )
        .await;
        crate::scoring::after_run(&self.pool, run_id).await;
    }

    fn spawn_cancel_poll(&self, run_id: &str, cancel: &RunCancel) -> tokio::task::JoinHandle<()> {
        // DB fallback for the Redis control message (doc 03 §8).
        let (pool, run_id, cancel, every) = (
            self.pool.clone(),
            run_id.to_owned(),
            cancel.clone(),
            self.cancel_poll,
        );
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                if let Ok(Some(s)) = runs::status(&pool, &run_id).await
                    && s == "cancelling"
                {
                    cancel.cancel(REASON_USER);
                    return;
                }
            }
        })
    }

    async fn run_inner(
        &self,
        run_id: &str,
        events: &Events,
        cancel: &RunCancel,
        counters: &mut RunCounters,
        trace_slot: &mut Option<Arc<RunTrace>>,
    ) -> Result<agent_loop::RunOutput, RunError> {
        let internal = |e: &dyn std::fmt::Display| RunError::new("internal_error", e.to_string());
        let run = runs::get(&self.pool, run_id)
            .await
            .map_err(|e| internal(&e))?
            .ok_or_else(|| RunError::new("internal_error", "run vanished"))?;
        let version = versions::get(&self.pool, &run.agent_id, run.agent_version)
            .await
            .map_err(|e| internal(&e))?
            .ok_or_else(|| RunError::new("internal_error", "agent version missing"))?;
        let config: AgentConfig = version.config.0;

        // Timeout: effective (possibly tightened) limit (doc 03 §8).
        let timeout_s = run.effective_limits["timeout_seconds"]
            .as_u64()
            .unwrap_or(u64::from(config.limits.timeout_seconds));
        let timer = {
            let c = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(timeout_s)).await;
                c.cancel(REASON_TIMEOUT);
            })
        };
        struct Abort(tokio::task::JoinHandle<()>);
        impl Drop for Abort {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _timer = Abort(timer);

        // Identity (doc 02 §3.4).
        let ident = identities::get(&self.pool, &run.agent_id)
            .await
            .map_err(|e| internal(&e))?
            .ok_or_else(|| RunError::new("identity_disabled", "no identity"))?;
        let agent = agents::get(&self.pool, &run.agent_id)
            .await
            .map_err(|e| internal(&e))?
            .ok_or_else(|| RunError::new("internal_error", "agent missing"))?;

        // One Langfuse trace per run (doc 06 §3.1), created before the identity checks
        // so that failures are traced too.
        let mut model_params = serde_json::to_value(&config.model.params).unwrap_or(Value::Null);
        if let Some(o) = model_params.as_object_mut() {
            o.insert(
                "max_tokens".into(),
                json!(config.limits.max_output_tokens_per_turn),
            );
        }
        let trace = Arc::new(RunTrace::start(
            self.traces.clone(),
            TraceContext {
                trace_id: run.langfuse_trace_id.clone(),
                run_id: run.id.clone(),
                agent_id: run.agent_id.clone(),
                agent_slug: agent.slug.clone(),
                agent_version: run.agent_version,
                agent_client_id: ident.client_id.clone(),
                agent_owner: agent.owner_sub.clone(),
                provider: config.model.provider.clone(),
                model: config.model.name.clone(),
                model_params: model_params.clone(),
                config_hash: version.config_hash.clone(),
                user_id: run.initiated_by_sub.clone(),
                session_id: run.thread_id.clone().unwrap_or_else(|| run.id.clone()),
                mode: run.mode.clone(),
                delegated_user_sub: (run.mode == "delegated").then(|| run.initiated_by_sub.clone()),
                source: run.source.clone(),
                run_tags: run.tags.clone(),
                environment: self.environment.clone(),
                release: self.release.clone(),
                content_full: config.tracing.content
                    == platform_core::agent_config::TraceContent::Full,
                input: run.input.clone(),
            },
        ));
        *trace_slot = Some(trace.clone());

        match ident.status.as_str() {
            "active" => {}
            "drifted" => {
                return Err(RunError::new(
                    "identity_drifted",
                    "identity drifted; reprovision or wait for the reconciler",
                ));
            }
            _ => {
                return Err(RunError::new(
                    "identity_disabled",
                    format!("identity is {}", ident.status),
                ));
            }
        }
        if agent.status != "active" {
            return Err(RunError::new(
                "identity_disabled",
                format!("agent is {}", agent.status),
            ));
        }
        let (Some(ct), Some(kek)) = (&ident.secret_ciphertext, &ident.kek_id) else {
            return Err(RunError::new(
                "identity_disabled",
                "identity has no credential",
            ));
        };
        let secret = self
            .secrets
            .decrypt(kek, ct, &run.agent_id)
            .map_err(|e| internal(&e))?;
        let scopes = config.tool_scopes();
        let token = self
            .tokens
            .token(&ident.client_id, &secret, &scopes)
            .await
            .map_err(|e| token_error(&e))?;
        trace.identity(
            &ident.client_id,
            &token.scopes,
            token
                .expires_at
                .saturating_duration_since(std::time::Instant::now())
                .as_secs(),
        );
        let delegated = if run.mode == "delegated" {
            Some(self.delegated_token(run_id).await?)
        } else {
            None
        };

        let provider = self
            .providers
            .get(&config.model.provider)
            .cloned()
            .ok_or_else(|| {
                RunError::new(
                    "llm_unavailable",
                    format!(
                        "provider `{}` is not enabled in this worker",
                        config.model.provider
                    ),
                )
            })?;

        let names: Vec<String> = config.tools.iter().map(|t| t.name.clone()).collect();
        let mut tool_specs: Vec<ToolSpec> = db_tools::by_names(&self.pool, &names)
            .await
            .map_err(|e| internal(&e))?
            .into_iter()
            .map(|t| ToolSpec {
                name: t.name,
                description: t.description,
                input_schema: t.input_schema,
            })
            .collect();
        tool_specs.sort_by(|a, b| a.name.cmp(&b.name));

        let history = match &run.thread_id {
            Some(t) => conversation::messages_of_thread(&self.pool, t, Some(run_id))
                .await
                .map_err(|e| internal(&e))?
                .iter()
                .filter_map(row_to_message)
                .collect(),
            None => Vec::new(),
        };

        let rec = DbRecorder {
            pool: self.pool.clone(),
            run_id: run_id.to_owned(),
            thread_id: run.thread_id.clone(),
            msg_seq: AtomicI32::new(0),
            step_seq: AtomicI32::new(0),
            events: events.clone(),
            redact_inputs: config.tracing.content
                == platform_core::agent_config::TraceContent::MetadataOnly,
            trace: trace.clone(),
            pending: Mutex::new(Vec::new()),
            pricing: if config.model.provider == "ollama" {
                self.ollama_pricing
            } else {
                None
            },
            model_params,
        };
        let gateway = Gateway {
            http: self.http.clone(),
            url: self.gateway_url.clone(),
            run_id: run_id.to_owned(),
            source: run.source.clone(),
            agent_version: run.agent_version,
            client_id: ident.client_id.clone(),
            secret,
            scopes,
            tokens: self.tokens.clone(),
            delegated,
        };
        let pricing = if config.model.provider == "ollama" {
            self.ollama_pricing
        } else {
            None
        };
        agent_loop::run(
            provider.as_ref(),
            &gateway,
            &rec,
            LoopInput {
                config: &config,
                tools: tool_specs,
                history,
                input: input_message(&run.input),
                pricing,
            },
            cancel.token.clone(),
            counters,
        )
        .await
    }

    /// Open the sealed delegated token the API stored for this run (doc 02 §7.1).
    /// Missing means it expired (or Redis lost it): the run cannot act for the user.
    async fn delegated_token(&self, run_id: &str) -> Result<Secret, RunError> {
        let expired = || {
            RunError::new(
                "delegation_expired",
                "the delegated user token is no longer available; submit the run again",
            )
        };
        let client = self.redis.as_ref().ok_or_else(expired)?;
        let sealed: Option<String> = async {
            let mut con = client.get_multiplexed_async_connection().await?;
            redis::cmd("GET")
                .arg(delegation::redis_key(run_id))
                .query_async(&mut con)
                .await
        }
        .await
        .map_err(|e: redis::RedisError| {
            tracing::warn!(%run_id, error = %e, "cannot read delegated token");
            expired()
        })?;
        let sealed = sealed.ok_or_else(expired)?;
        delegation::open(&self.secrets, &sealed, run_id).map_err(|e| {
            tracing::error!(%run_id, error = %e, "cannot open delegated token");
            RunError::new("internal_error", "cannot open the delegated token")
        })
    }

    /// The delegated token is useless once the run is terminal: drop it early
    /// instead of waiting for its TTL. Best effort.
    async fn drop_delegated_token(&self, run_id: &str) {
        let Some(client) = &self.redis else { return };
        let res: redis::RedisResult<i64> = async {
            let mut con = client.get_multiplexed_async_connection().await?;
            redis::cmd("DEL")
                .arg(delegation::redis_key(run_id))
                .query_async(&mut con)
                .await
        }
        .await;
        if let Err(e) = res {
            tracing::warn!(%run_id, error = %e, "cannot delete delegated token (expires by TTL)");
        }
    }

    async fn finalize(
        &self,
        run_id: &str,
        result: Result<agent_loop::RunOutput, RunError>,
        c: &RunCounters,
        events: &Events,
        reason: u8,
        trace: Option<Arc<RunTrace>>,
    ) {
        let usage = json!({
            "turns": c.turns, "tool_calls": c.tool_calls,
            "input_tokens": c.usage.input_tokens, "output_tokens": c.usage.output_tokens,
            "cache_read_input_tokens": c.usage.cache_read_input_tokens, "cache_creation_input_tokens": c.usage.cache_creation_input_tokens,
            "cost_usd": c.cost_usd,
        });
        let from = ["running", "cancelling"];
        let (status, output, error, event) = match result {
            Ok(out) => {
                let output = json!({ "text": out.text, "structured": out.structured });
                ("succeeded", Some(output), None, "run.completed")
            }
            Err(e) if e.code == "cancelled" || reason != REASON_NONE => match reason {
                REASON_TIMEOUT => (
                    "timed_out",
                    None,
                    Some(
                        json!({ "code": "timeout", "message": "run exceeded timeout_seconds", "retryable": false }),
                    ),
                    "run.timed_out",
                ),
                REASON_SHUTDOWN => (
                    "failed",
                    None,
                    Some(
                        json!({ "code": "worker_shutdown", "message": "worker terminated mid-run", "retryable": true }),
                    ),
                    "run.failed",
                ),
                _ => (
                    "cancelled",
                    None,
                    Some(
                        json!({ "code": "cancelled", "message": "cancelled by request", "retryable": false }),
                    ),
                    "run.cancelled",
                ),
            },
            Err(e) => (
                "failed",
                None,
                Some(json!({ "code": e.code, "message": e.message, "retryable": e.retryable })),
                "run.failed",
            ),
        };
        match runs::finish(
            &self.pool,
            run_id,
            &from,
            status,
            output.as_ref(),
            error.as_ref(),
            &usage,
            c.cost_usd,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => tracing::warn!(%run_id, "run already terminal (another actor won)"),
            Err(e) => tracing::error!(%run_id, error = %e, "cannot finalize run"),
        }
        tracing::info!(%run_id, status, turns = c.turns, tool_calls = c.tool_calls, "run finished");
        let code = error
            .as_ref()
            .and_then(|e| e["code"].as_str())
            .unwrap_or("");
        platform_core::metrics::inc("runs_finished_total", &[("status", status), ("code", code)]);
        #[allow(clippy::cast_precision_loss)]
        {
            platform_core::metrics::add(
                "llm_tokens_total",
                &[("direction", "input")],
                c.usage.input_tokens as f64,
            );
            platform_core::metrics::add(
                "llm_tokens_total",
                &[("direction", "output")],
                c.usage.output_tokens as f64,
            );
        }
        if let Some(t) = &trace {
            let err = error.as_ref().map(|e| {
                (
                    e["code"].as_str().unwrap_or("error"),
                    e["message"].as_str().unwrap_or(""),
                )
            });
            t.end(status, output.as_ref(), err, &usage);
        }
        let data = match status {
            "succeeded" => json!({ "status": status, "output": output, "usage": usage }),
            _ => json!({ "status": status, "error": error }),
        };
        events.emit(event, data).await;
    }
}
