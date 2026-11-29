//! The agent loop (doc 03 §4), provider-neutral and I/O-free: it talks to a
//! `dyn LlmProvider`, a [`ToolRunner`] (the gateway) and a [`Recorder`]
//! (persistence + events), so every stop reason and limit is unit-testable
//! with `FakeProvider`.

use std::time::Instant;

use futures_util::future::join_all;
use platform_core::agent_config::AgentConfig;
use platform_llm::{
    BoxFuture, DeltaSink, LlmError, LlmProvider, Message, Part, Stop, ToolSpec, TurnRequest, Usage,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// Max bytes of one tool result sent back to the model (doc 03 §4.1).
pub const TOOL_RESULT_CAP: usize = 100 * 1024;

/// Terminal error of a run (`run.error`, doc 03 §2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunError {
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
}

impl RunError {
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        let retryable = matches!(
            code,
            "llm_unavailable" | "worker_shutdown" | "internal_error"
        );
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }
}

impl From<LlmError> for RunError {
    fn from(e: LlmError) -> Self {
        let code = match &e {
            LlmError::Unavailable(_) | LlmError::RateLimited { .. } => "llm_unavailable",
            LlmError::ModelNotFound(_) => "llm_model_not_found",
            LlmError::ContextOverflow { .. } => "llm_context_overflow",
            LlmError::BadRequest(_) => "llm_bad_request",
            LlmError::Protocol(_) => "llm_protocol_error",
            LlmError::Cancelled => "cancelled",
        };
        Self::new(code, e.to_string())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunOutput {
    pub text: String,
    pub structured: Option<Value>,
}

/// Counters reported on the run (`run.usage`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RunCounters {
    pub turns: u32,
    pub tool_calls: u32,
    pub usage: Usage,
    pub cost_usd: f64,
}

/// What the gateway said about one tool call (doc 03 §4.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolOutcome {
    Ok {
        content: String,
        duration_ms: u64,
    },
    /// Tool-level failure or authZ denial that the model may recover from.
    Error {
        code: String,
        message: String,
        duration_ms: u64,
    },
    /// Abort the run (token invalid / agent disabled).
    Fatal {
        code: &'static str,
        message: String,
    },
}

pub trait ToolRunner: Send + Sync {
    fn call<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
        args: &'a Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ToolOutcome>;
}

/// One persisted step (`run_steps`).
#[derive(Debug, Clone)]
pub enum Step {
    Llm {
        turn: u32,
        model: String,
        stop: String,
        usage: Usage,
        latency_ms: u64,
        first_token_ms: Option<u64>,
        ok: bool,
        error: Option<String>,
    },
    Tool {
        tool_call_id: String,
        tool_name: String,
        input: Value,
        ok: bool,
        output_preview: String,
        error: Option<String>,
        duration_ms: u64,
    },
}

/// Persistence + events. Implementations must not fail the run on event errors.
pub trait Recorder: Send + Sync {
    /// Append a conversation message (`run_messages`).
    fn message<'a>(&'a self, m: &'a Message) -> BoxFuture<'a, Result<(), String>>;
    fn step(&self, s: Step, started: Instant) -> BoxFuture<'_, Result<(), String>>;
    fn event(&self, kind: &'static str, data: Value) -> BoxFuture<'_, ()>;
    fn deltas(&self, turn: u32) -> DeltaSink;
}

/// Static inputs of one run.
pub struct LoopInput<'a> {
    pub config: &'a AgentConfig,
    pub tools: Vec<ToolSpec>,
    pub history: Vec<Message>,
    pub input: Message,
    /// USD per million (input, output) tokens; `None` = free (local models).
    pub pricing: Option<(f64, f64)>,
}

fn cap(content: String) -> String {
    if content.len() <= TOOL_RESULT_CAP {
        return content;
    }
    let mut end = TOOL_RESULT_CAP;
    while !content.is_char_boundary(end) {
        end -= 1;
    }
    let omitted = content.len() - end;
    format!("{}[truncated: {omitted} bytes omitted]", &content[..end])
}

fn preview(s: &str) -> String {
    s.chars().take(2000).collect()
}

/// Run the loop to a terminal result. `counters` is updated as it goes so the
/// caller can persist usage even on failure.
///
/// # Errors
/// A [`RunError`] with a doc 03 §2.1 code (`cancelled` when the token fires).
pub async fn run(
    provider: &dyn LlmProvider,
    tools: &dyn ToolRunner,
    rec: &dyn Recorder,
    input: LoopInput<'_>,
    cancel: CancellationToken,
    counters: &mut RunCounters,
) -> Result<RunOutput, RunError> {
    let cfg = input.config;
    let limits = &cfg.limits;
    let mut convo = input.history;
    rec.message(&input.input)
        .await
        .map_err(|e| RunError::new("internal_error", e))?;
    convo.push(input.input);
    let tool_names: Vec<&str> = input.tools.iter().map(|t| t.name.as_str()).collect();
    // Agents without tools can get structured output on every turn; with tools,
    // `format` is reserved for the extra format turn (doc 03 §5.4 rule 9).
    let schema_each_turn = cfg
        .output_schema
        .as_ref()
        .filter(|_| input.tools.is_empty());
    let mut protocol_strikes = 0u32;

    for turn in 1.. {
        if cancel.is_cancelled() {
            return Err(RunError::new("cancelled", "cancelled"));
        }
        if turn > limits.max_turns {
            return Err(RunError::new(
                "limit_turns",
                format!("exceeded max_turns ({})", limits.max_turns),
            ));
        }
        if counters.usage.total() >= limits.max_total_tokens {
            return Err(RunError::new(
                "limit_tokens",
                format!("exceeded max_total_tokens ({})", limits.max_total_tokens),
            ));
        }
        if limits.max_cost_usd.is_some_and(|m| counters.cost_usd >= m) {
            return Err(RunError::new("limit_cost", "exceeded max_cost_usd"));
        }

        rec.event("turn.started", json!({ "turn": turn })).await;
        let started = Instant::now();
        let res = provider
            .turn(
                TurnRequest {
                    turn,
                    model: &cfg.model,
                    system: &cfg.system_prompt,
                    tools: &input.tools,
                    messages: &convo,
                    max_output_tokens: limits.max_output_tokens_per_turn,
                    output_schema: schema_each_turn,
                },
                rec.deltas(turn),
                cancel.clone(),
            )
            .await;
        let res = match res {
            Ok(r) => r,
            Err(e) => {
                let err = RunError::from(e);
                let _ = rec
                    .step(
                        Step::Llm {
                            turn,
                            model: cfg.model.name.clone(),
                            stop: "error".into(),
                            usage: Usage::default(),
                            latency_ms: 0,
                            first_token_ms: None,
                            ok: false,
                            error: Some(err.code.into()),
                        },
                        started,
                    )
                    .await;
                return Err(err);
            }
        };
        counters.turns = turn;
        counters.usage += res.usage;
        if let Some((pin, pout)) = input.pricing {
            #[allow(clippy::cast_precision_loss)]
            {
                counters.cost_usd += res.usage.input_tokens as f64 / 1e6 * pin
                    + res.usage.output_tokens as f64 / 1e6 * pout;
            }
        }
        rec.message(&res.message)
            .await
            .map_err(|e| RunError::new("internal_error", e))?;
        rec.step(
            Step::Llm {
                turn,
                model: res.model.clone(),
                stop: res.stop.as_str().into(),
                usage: res.usage,
                latency_ms: res.latency_ms,
                first_token_ms: res.first_token_ms,
                ok: true,
                error: None,
            },
            started,
        )
        .await
        .map_err(|e| RunError::new("internal_error", e))?;
        rec.event("turn.completed", json!({ "turn": turn, "stop": res.stop.as_str(), "usage": res.usage, "model": res.model })).await;
        let assistant = res.message.clone();
        convo.push(res.message);

        match res.stop {
            Stop::EndTurn => {
                return finish(
                    provider,
                    rec,
                    &input.tools,
                    cfg,
                    &mut convo,
                    assistant.text(),
                    turn,
                    cancel,
                    counters,
                )
                .await;
            }
            Stop::Paused => {}
            Stop::MaxTokens => {
                return Err(RunError::new(
                    "llm_max_tokens",
                    format!(
                        "turn hit max_output_tokens_per_turn ({})",
                        limits.max_output_tokens_per_turn
                    ),
                ));
            }
            Stop::Refusal(d) => {
                return Err(RunError::new(
                    "llm_refusal",
                    d.explanation.unwrap_or_else(|| "the model refused".into()),
                ));
            }
            Stop::ToolUse => {
                let calls = assistant.tool_calls();
                let n = u32::try_from(calls.len()).unwrap_or(u32::MAX);
                if counters.tool_calls + n > limits.max_tool_calls {
                    return Err(RunError::new(
                        "limit_tool_calls",
                        format!("exceeded max_tool_calls ({})", limits.max_tool_calls),
                    ));
                }
                counters.tool_calls += n;

                // Validate names/arguments; invalid calls get a repair hint (doc 03 §5.4 rule 6).
                let mut any_invalid = false;
                let futures = calls.iter().map(|(id, name, args)| {
                    let invalid = if !tool_names.contains(name) {
                        Some(format!(
                            "unknown tool `{name}`; valid tools: {}",
                            tool_names.join(", ")
                        ))
                    } else if !args.is_object() {
                        Some(
                            "arguments must be a JSON object matching the tool's input schema"
                                .to_owned(),
                        )
                    } else {
                        None
                    };
                    any_invalid |= invalid.is_some();
                    let cancel = cancel.clone();
                    async move {
                        let started = Instant::now();
                        rec.event(
                            "tool.call.started",
                            json!({ "tool_call_id": id, "tool_name": name, "input": args }),
                        )
                        .await;
                        let outcome = match invalid {
                            Some(msg) => ToolOutcome::Error {
                                code: "invalid_tool_call".into(),
                                message: msg,
                                duration_ms: 0,
                            },
                            None => tools.call(id, name, args, cancel).await,
                        };
                        (*id, *name, *args, outcome, started)
                    }
                });
                let results = join_all(futures).await;
                protocol_strikes = if any_invalid { protocol_strikes + 1 } else { 0 };

                let mut parts = Vec::with_capacity(results.len());
                for (id, name, args, outcome, started) in results {
                    let (content, is_error, ok, err, duration_ms) = match outcome {
                        ToolOutcome::Fatal { code, message } => {
                            return Err(RunError::new(code, message));
                        }
                        ToolOutcome::Ok {
                            content,
                            duration_ms,
                        } => (cap(content), false, true, None, duration_ms),
                        ToolOutcome::Error {
                            code,
                            message,
                            duration_ms,
                        } => (
                            format!("{code}: {message}"),
                            true,
                            false,
                            Some(code),
                            duration_ms,
                        ),
                    };
                    rec.event("tool.call.completed", json!({ "tool_call_id": id, "tool_name": name, "ok": ok, "duration_ms": duration_ms, "output_preview": preview(&content) })).await;
                    rec.step(
                        Step::Tool {
                            tool_call_id: id.into(),
                            tool_name: name.into(),
                            input: args.clone(),
                            ok,
                            output_preview: preview(&content),
                            error: err,
                            duration_ms,
                        },
                        started,
                    )
                    .await
                    .map_err(|e| RunError::new("internal_error", e))?;
                    parts.push(Part::ToolResult {
                        call_id: id.into(),
                        name: name.into(),
                        content,
                        is_error,
                    });
                }
                // ONE canonical tool message with all results, in call order.
                let msg = Message::tool_results(parts);
                rec.message(&msg)
                    .await
                    .map_err(|e| RunError::new("internal_error", e))?;
                convo.push(msg);
                if protocol_strikes >= 2 {
                    return Err(RunError::new(
                        "llm_protocol_error",
                        "the model produced invalid tool calls twice in a row",
                    ));
                }
            }
        }
    }
    unreachable!("the loop only exits by returning")
}

/// End of turn: validate structured output, with one format turn if needed.
#[allow(clippy::too_many_arguments)]
async fn finish(
    provider: &dyn LlmProvider,
    rec: &dyn Recorder,
    tools: &[ToolSpec],
    cfg: &AgentConfig,
    convo: &mut Vec<Message>,
    text: String,
    turn: u32,
    cancel: CancellationToken,
    counters: &mut RunCounters,
) -> Result<RunOutput, RunError> {
    let Some(schema) = &cfg.output_schema else {
        return Ok(RunOutput {
            text,
            structured: None,
        });
    };
    let parsed = |t: &str| {
        serde_json::from_str::<Value>(t.trim())
            .ok()
            .filter(|v| platform_tools::validate_json(schema, v).is_ok())
    };
    if let Some(v) = parsed(&text) {
        return Ok(RunOutput {
            text,
            structured: Some(v),
        });
    }
    if tools.is_empty() {
        return Err(RunError::new(
            "output_invalid",
            "final answer does not match output_schema",
        ));
    }
    // Extra "format turn": tools omitted, `format` set (doc 03 §5.4 rule 9).
    let ask = Message::user_text(
        "Return your final answer now as JSON matching the required schema. Output only the JSON.",
    );
    rec.message(&ask)
        .await
        .map_err(|e| RunError::new("internal_error", e))?;
    convo.push(ask);
    let started = Instant::now();
    let res = provider
        .turn(
            TurnRequest {
                turn: turn + 1,
                model: &cfg.model,
                system: &cfg.system_prompt,
                tools,
                messages: convo,
                max_output_tokens: cfg.limits.max_output_tokens_per_turn,
                output_schema: Some(schema),
            },
            rec.deltas(turn + 1),
            cancel,
        )
        .await
        .map_err(RunError::from)?;
    counters.turns = turn + 1;
    counters.usage += res.usage;
    rec.message(&res.message)
        .await
        .map_err(|e| RunError::new("internal_error", e))?;
    rec.step(
        Step::Llm {
            turn: turn + 1,
            model: res.model.clone(),
            stop: res.stop.as_str().into(),
            usage: res.usage,
            latency_ms: res.latency_ms,
            first_token_ms: res.first_token_ms,
            ok: true,
            error: None,
        },
        started,
    )
    .await
    .map_err(|e| RunError::new("internal_error", e))?;
    let text = res.message.text();
    match parsed(&text) {
        Some(v) => Ok(RunOutput {
            text,
            structured: Some(v),
        }),
        None => Err(RunError::new(
            "output_invalid",
            "final answer does not match output_schema",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use platform_core::agent_config::{AgentConfigInput, ModelDefaults};
    use platform_core::config::ProviderId;
    use platform_llm::testing::{FakeProvider, Scripted};
    use std::{sync::Mutex, time::Duration};

    #[derive(Default)]
    struct Rec {
        messages: Mutex<Vec<Message>>,
        events: Mutex<Vec<(String, Value)>>,
        steps: Mutex<Vec<Step>>,
    }
    impl Recorder for Rec {
        fn message<'a>(&'a self, m: &'a Message) -> BoxFuture<'a, Result<(), String>> {
            self.messages.lock().unwrap().push(m.clone());
            Box::pin(async { Ok(()) })
        }
        fn step(&self, s: Step, _: Instant) -> BoxFuture<'_, Result<(), String>> {
            self.steps.lock().unwrap().push(s);
            Box::pin(async { Ok(()) })
        }
        fn event(&self, kind: &'static str, data: Value) -> BoxFuture<'_, ()> {
            self.events.lock().unwrap().push((kind.into(), data));
            Box::pin(async {})
        }
        fn deltas(&self, _: u32) -> DeltaSink {
            platform_llm::no_deltas()
        }
    }

    /// Echoes inputs; `fail` names return errors; `fatal` names abort.
    struct Tools {
        fatal: Vec<&'static str>,
        delay: Duration,
    }
    impl ToolRunner for Tools {
        fn call<'a>(
            &'a self,
            _id: &'a str,
            name: &'a str,
            args: &'a Value,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, ToolOutcome> {
            Box::pin(async move {
                tokio::select! {
                    () = cancel.cancelled() => return ToolOutcome::Error { code: "cancelled".into(), message: String::new(), duration_ms: 0 },
                    () = tokio::time::sleep(self.delay) => {}
                }
                if self.fatal.contains(&name) {
                    return ToolOutcome::Fatal {
                        code: "identity_disabled",
                        message: "agent disabled".into(),
                    };
                }
                if name == "boom" {
                    return ToolOutcome::Error {
                        code: "upstream_error".into(),
                        message: "500".into(),
                        duration_ms: 1,
                    };
                }
                ToolOutcome::Ok {
                    content: format!("{name}:{args}"),
                    duration_ms: 1,
                }
            })
        }
    }

    #[allow(clippy::needless_pass_by_value)]
    fn config(extra: Value) -> AgentConfig {
        let mut base = json!({ "system_prompt": "s", "tools": [{ "name": "echo" }, { "name": "calculator" }, { "name": "boom" }] });
        for (k, v) in extra.as_object().unwrap() {
            base[k] = v.clone();
        }
        serde_json::from_value::<AgentConfigInput>(base)
            .unwrap()
            .normalize(&ModelDefaults {
                default_provider: ProviderId::Ollama,
                ollama_default_model: "m".into(),
                anthropic_default_model: "c".into(),
            })
            .unwrap()
    }

    fn specs(cfg: &AgentConfig) -> Vec<ToolSpec> {
        cfg.tools
            .iter()
            .map(|t| ToolSpec {
                name: t.name.clone(),
                description: String::new(),
                input_schema: json!({}),
            })
            .collect()
    }

    async fn go(
        script: Vec<Scripted>,
        cfg: &AgentConfig,
        tools: Tools,
    ) -> (Result<RunOutput, RunError>, Rec, FakeProvider, RunCounters) {
        let fake = FakeProvider::new(script);
        let rec = Rec::default();
        let mut counters = RunCounters::default();
        let r = run(
            &fake,
            &tools,
            &rec,
            LoopInput {
                config: cfg,
                tools: specs(cfg),
                history: vec![],
                input: Message::user_text("hi"),
                pricing: None,
            },
            CancellationToken::new(),
            &mut counters,
        )
        .await;
        (r, rec, fake, counters)
    }

    fn no_tools() -> Tools {
        Tools {
            fatal: vec![],
            delay: Duration::ZERO,
        }
    }

    #[tokio::test]
    async fn parallel_tool_calls_become_one_tool_message_then_answer() {
        let cfg = config(json!({}));
        let (r, rec, fake, counters) = go(
            vec![
                Scripted::ToolCalls(vec![
                    ("echo".into(), json!({ "text": "a" })),
                    ("calculator".into(), json!({ "expression": "1+1" })),
                ]),
                Scripted::Text("done".into()),
            ],
            &cfg,
            no_tools(),
        )
        .await;
        assert_eq!(
            r.unwrap(),
            RunOutput {
                text: "done".into(),
                structured: None
            }
        );
        let msgs = rec.messages.lock().unwrap();
        let roles: Vec<_> = msgs.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "assistant"]);
        let ids: Vec<_> = msgs[2]
            .parts
            .iter()
            .map(|p| match p {
                Part::ToolResult { call_id, .. } => call_id.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(
            ids,
            ["call_1_0", "call_1_1"],
            "all results in one message, in call order"
        );
        assert_eq!(
            fake.seen.lock().unwrap()[1].messages.len(),
            3,
            "turn 2 sees user+assistant+tool"
        );
        assert_eq!((counters.turns, counters.tool_calls), (2, 2));
        let kinds: Vec<_> = rec
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|(k, _)| k.clone())
            .collect();
        assert_eq!(
            kinds,
            [
                "turn.started",
                "turn.completed",
                "tool.call.started",
                "tool.call.started",
                "tool.call.completed",
                "tool.call.completed",
                "turn.started",
                "turn.completed"
            ]
        );
    }

    #[tokio::test]
    async fn tool_errors_feed_back_and_fatal_aborts() {
        let cfg = config(json!({}));
        let (r, rec, _, _) = go(
            vec![
                Scripted::ToolCalls(vec![("boom".into(), json!({}))]),
                Scripted::Text("recovered".into()),
            ],
            &cfg,
            no_tools(),
        )
        .await;
        assert_eq!(r.unwrap().text, "recovered");
        assert!(
            matches!(&rec.messages.lock().unwrap()[2].parts[0], Part::ToolResult { is_error: true, content, .. } if content.starts_with("upstream_error"))
        );
        let (r, _, _, _) = go(
            vec![Scripted::ToolCalls(vec![("echo".into(), json!({}))])],
            &cfg,
            Tools {
                fatal: vec!["echo"],
                delay: Duration::ZERO,
            },
        )
        .await;
        assert_eq!(r.unwrap_err().code, "identity_disabled");
    }

    #[tokio::test]
    async fn every_stop_variant() {
        let cfg = config(json!({}));
        assert_eq!(
            go(vec![Scripted::MaxTokens], &cfg, no_tools())
                .await
                .0
                .unwrap_err()
                .code,
            "llm_max_tokens"
        );
        assert_eq!(
            go(vec![Scripted::Refusal], &cfg, no_tools())
                .await
                .0
                .unwrap_err()
                .code,
            "llm_refusal"
        );
        let (r, _, _, c) = go(
            vec![Scripted::Paused, Scripted::Text("ok".into())],
            &cfg,
            no_tools(),
        )
        .await;
        assert_eq!(
            (r.unwrap().text.as_str(), c.turns),
            ("ok", 2),
            "paused continues as-is"
        );
        for (e, code) in [
            (LlmError::Unavailable("x".into()), "llm_unavailable"),
            (LlmError::ModelNotFound("x".into()), "llm_model_not_found"),
            (
                LlmError::ContextOverflow {
                    estimated: 9,
                    limit: 1,
                },
                "llm_context_overflow",
            ),
            (LlmError::BadRequest("x".into()), "llm_bad_request"),
            (LlmError::Protocol("x".into()), "llm_protocol_error"),
        ] {
            let err = go(vec![Scripted::Error(e)], &cfg, no_tools())
                .await
                .0
                .unwrap_err();
            assert_eq!(err.code, code);
            assert_eq!(err.retryable, code == "llm_unavailable");
        }
    }

    #[tokio::test]
    async fn limits() {
        let cfg = config(json!({ "limits": { "max_turns": 2 } }));
        let loops = vec![Scripted::ToolCalls(vec![("echo".into(), json!({}))]); 3];
        assert_eq!(
            go(loops, &cfg, no_tools()).await.0.unwrap_err().code,
            "limit_turns"
        );
        let cfg = config(json!({ "limits": { "max_tool_calls": 1 } }));
        let two = vec![Scripted::ToolCalls(vec![
            ("echo".into(), json!({})),
            ("echo".into(), json!({})),
        ])];
        assert_eq!(
            go(two, &cfg, no_tools()).await.0.unwrap_err().code,
            "limit_tool_calls"
        );
        let cfg = config(json!({ "limits": { "max_total_tokens": 1000 } }));
        let fake = FakeProvider::new(vec![
            Scripted::ToolCalls(vec![("echo".into(), json!({}))]),
            Scripted::Text("x".into()),
        ])
        .with_usage(Usage {
            input_tokens: 900,
            output_tokens: 200,
            ..Usage::default()
        });
        let mut c = RunCounters::default();
        let r = run(
            &fake,
            &no_tools(),
            &Rec::default(),
            LoopInput {
                config: &cfg,
                tools: specs(&cfg),
                history: vec![],
                input: Message::user_text("q"),
                pricing: None,
            },
            CancellationToken::new(),
            &mut c,
        )
        .await;
        assert_eq!(r.unwrap_err().code, "limit_tokens");
        let cfg = config(json!({ "limits": { "max_cost_usd": 0.001 } }));
        let fake = FakeProvider::new(vec![
            Scripted::ToolCalls(vec![("echo".into(), json!({}))]),
            Scripted::Text("x".into()),
        ]);
        let mut c = RunCounters::default();
        let r = run(
            &fake,
            &no_tools(),
            &Rec::default(),
            LoopInput {
                config: &cfg,
                tools: specs(&cfg),
                history: vec![],
                input: Message::user_text("q"),
                pricing: Some((10.0, 30.0)),
            },
            CancellationToken::new(),
            &mut c,
        )
        .await;
        assert_eq!(r.unwrap_err().code, "limit_cost");
    }

    #[tokio::test]
    async fn invalid_tool_calls_get_one_repair_then_protocol_error() {
        let cfg = config(json!({}));
        let (r, rec, fake, _) = go(
            vec![
                Scripted::ToolCalls(vec![("nope".into(), json!({}))]),
                Scripted::Text("fixed".into()),
            ],
            &cfg,
            no_tools(),
        )
        .await;
        assert_eq!(r.unwrap().text, "fixed");
        let hint = match &rec.messages.lock().unwrap()[2].parts[0] {
            Part::ToolResult { content, .. } => content.clone(),
            _ => String::new(),
        };
        assert!(
            hint.contains("valid tools: echo, calculator, boom"),
            "{hint}"
        );
        assert_eq!(fake.seen.lock().unwrap().len(), 2);
        let (r, _, _, _) = go(
            vec![
                Scripted::ToolCalls(vec![("nope".into(), json!({}))]),
                Scripted::ToolCalls(vec![("calculator".into(), json!("not an object"))]),
            ],
            &cfg,
            no_tools(),
        )
        .await;
        assert_eq!(r.unwrap_err().code, "llm_protocol_error");
    }

    #[tokio::test]
    async fn structured_output_with_format_turn() {
        let schema = json!({ "type": "object", "properties": { "n": { "type": "integer" } }, "required": ["n"], "additionalProperties": false });
        let cfg = config(json!({ "output_schema": schema }));
        let (r, _, fake, c) = go(
            vec![
                Scripted::Text("it's 4".into()),
                Scripted::Text("{\"n\":4}".into()),
            ],
            &cfg,
            no_tools(),
        )
        .await;
        assert_eq!(r.unwrap().structured, Some(json!({ "n": 4 })));
        {
            let seen = fake.seen.lock().unwrap();
            assert!(seen[0].output_schema.is_none(), "tools turn has no format");
            assert!(seen[1].output_schema.is_some(), "format turn");
        }
        assert_eq!(c.turns, 2);
        let (r, _, _, _) = go(
            vec![
                Scripted::Text("nope".into()),
                Scripted::Text("still nope".into()),
            ],
            &cfg,
            no_tools(),
        )
        .await;
        assert_eq!(r.unwrap_err().code, "output_invalid");
    }

    #[tokio::test]
    async fn cancellation_aborts_in_flight_turn() {
        let cfg = config(json!({}));
        let fake = FakeProvider::new(vec![Scripted::Slow(
            Duration::from_secs(30),
            Box::new(Scripted::Text("late".into())),
        )]);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            c2.cancel();
        });
        let mut c = RunCounters::default();
        let started = Instant::now();
        let r = run(
            &fake,
            &no_tools(),
            &Rec::default(),
            LoopInput {
                config: &cfg,
                tools: specs(&cfg),
                history: vec![],
                input: Message::user_text("q"),
                pricing: None,
            },
            cancel,
            &mut c,
        )
        .await;
        assert_eq!(r.unwrap_err().code, "cancelled");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn big_tool_results_are_capped() {
        let s = cap("x".repeat(TOOL_RESULT_CAP + 10));
        assert!(s.ends_with("[truncated: 10 bytes omitted]"));
    }
}
