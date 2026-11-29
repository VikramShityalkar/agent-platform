//! `RunTrace` facade (doc 06 §3): the worker's only tracing API. One trace per
//! run (trace id = the run's 32-hex id), a root `agent` observation, one
//! `generation` per LLM turn, one `tool` per call, and an `identity` event.
//! Trace-level attributes go on **every** span (Langfuse maps them per span —
//! spike #9). Every input/output passes through [`redact`]; `metadata_only`
//! agents export placeholders instead of content.

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use rand::RngCore;
use serde_json::{Value, json};

use crate::{
    attributes as a,
    export::{AttrValue, SpanData, SpanSink},
    redact::{metadata_only, redact},
};

/// Tool outputs are capped in the trace (doc 06 §3.1).
pub const TOOL_OUTPUT_CAP: usize = 10 * 1024;

/// What the trace needs to know about the run (doc 06 §3.1 mapping).
#[derive(Debug, Clone)]
pub struct TraceContext {
    pub trace_id: String,
    pub run_id: String,
    pub agent_id: String,
    pub agent_slug: String,
    pub agent_version: i32,
    pub agent_client_id: String,
    pub agent_owner: String,
    pub provider: String,
    pub model: String,
    pub model_params: Value,
    pub config_hash: String,
    pub user_id: String,
    pub session_id: String,
    pub mode: String,
    /// `sub` of the user a delegated run acts for (doc 06 §3.1); `None` when autonomous.
    pub delegated_user_sub: Option<String>,
    pub source: String,
    pub run_tags: Vec<String>,
    pub environment: String,
    pub release: String,
    /// `tracing.content = full`; otherwise inputs/outputs are placeholders.
    pub content_full: bool,
    pub input: Value,
}

#[must_use]
pub fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

fn span_id() -> String {
    let mut b = [0u8; 8];
    rand::rng().fill_bytes(&mut b);
    hex::encode(b)
}

/// Generation details for one LLM turn.
#[derive(Debug, Clone)]
pub struct Generation {
    pub turn: u32,
    pub model: String,
    pub params: Value,
    /// Messages new this turn (not the whole history — doc 06 §3.1).
    pub input: Value,
    pub output: Value,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cost_usd: f64,
    pub stop: String,
    pub first_token_ms: Option<u64>,
    pub error: Option<String>,
    pub start_ns: u128,
    pub end_ns: u128,
}

/// One tool call.
#[derive(Debug, Clone)]
pub struct ToolSpan {
    pub name: String,
    pub tool_call_id: String,
    pub input: Value,
    pub output: String,
    pub error_code: Option<String>,
    pub gateway_ms: u64,
    pub start_ns: u128,
    pub end_ns: u128,
}

pub struct RunTrace {
    sink: Arc<dyn SpanSink>,
    ctx: TraceContext,
    root_id: String,
    start_ns: u128,
}

impl RunTrace {
    #[must_use]
    pub fn start(sink: Arc<dyn SpanSink>, ctx: TraceContext) -> Self {
        Self {
            sink,
            ctx,
            root_id: span_id(),
            start_ns: now_ns(),
        }
    }

    #[must_use]
    pub fn trace_id(&self) -> &str {
        &self.ctx.trace_id
    }

    fn content(&self, v: &Value) -> String {
        let v = if self.ctx.content_full {
            redact(v)
        } else {
            metadata_only(v)
        };
        v.to_string()
    }

    /// Trace-level attributes repeated on every span.
    fn common(&self) -> Vec<(String, AttrValue)> {
        let c = &self.ctx;
        let mut tags = vec![
            format!("agent:{}", c.agent_slug),
            format!("v{}", c.agent_version),
            format!("mode:{}", c.mode),
            format!("source:{}", c.source),
        ];
        tags.extend(c.run_tags.iter().cloned());
        let s = |v: &str| AttrValue::Str(v.to_owned());
        let mut attrs = vec![
            (a::TRACE_NAME.into(), s(&format!("agent:{}", c.agent_slug))),
            (a::USER_ID.into(), s(&c.user_id)),
            (a::SESSION_ID.into(), s(&c.session_id)),
            (a::TRACE_TAGS.into(), AttrValue::StrArray(tags)),
            (a::VERSION.into(), s(&format!("v{}", c.agent_version))),
            (a::RELEASE.into(), s(&c.release)),
            (a::ENVIRONMENT.into(), s(&c.environment)),
        ];
        for (k, v) in [
            ("run_id", c.run_id.as_str()),
            ("agent_id", &c.agent_id),
            ("agent_version", &c.agent_version.to_string()),
            ("agent_client_id", &c.agent_client_id),
            ("agent_owner", &c.agent_owner),
            ("provider", &c.provider),
            ("model", &c.model),
            ("config_hash", &c.config_hash),
        ] {
            attrs.push((format!("{}{k}", a::TRACE_METADATA_PREFIX), s(v)));
        }
        attrs.push((
            format!("{}model_params", a::TRACE_METADATA_PREFIX),
            s(&redact(&c.model_params).to_string()),
        ));
        if let Some(user) = &c.delegated_user_sub {
            attrs.push((
                format!("{}delegated_user_sub", a::TRACE_METADATA_PREFIX),
                s(user),
            ));
        }
        attrs
    }

    fn emit(
        &self,
        name: String,
        parent: Option<String>,
        id: String,
        start_ns: u128,
        end_ns: u128,
        extra: Vec<(String, AttrValue)>,
    ) {
        let mut attributes = self.common();
        attributes.extend(extra);
        self.sink.export(SpanData {
            trace_id: self.ctx.trace_id.clone(),
            span_id: id,
            parent_span_id: parent,
            name,
            start_ns,
            end_ns: end_ns.max(start_ns),
            attributes,
        });
    }

    fn meta(k: &str, v: impl Into<String>) -> (String, AttrValue) {
        (
            format!("{}{k}", a::OBS_METADATA_PREFIX),
            AttrValue::Str(v.into()),
        )
    }

    /// `identity.token_acquired` event — never the token itself.
    pub fn identity(&self, client_id: &str, scopes: &[String], expires_in_s: u64) {
        let t = now_ns();
        self.emit(
            "identity.token_acquired".into(),
            Some(self.root_id.clone()),
            span_id(),
            t,
            t,
            vec![
                (a::OBS_TYPE.into(), AttrValue::Str(a::TYPE_EVENT.into())),
                Self::meta("client_id", client_id),
                Self::meta("scopes_granted", scopes.join(" ")),
                Self::meta("expires_in", expires_in_s.to_string()),
            ],
        );
    }

    pub fn generation(&self, g: &Generation) {
        let mut params = g.params.clone();
        if let Some(o) = params.as_object_mut() {
            o.remove("provider");
        }
        let mut extra = vec![
            (a::OBS_TYPE.into(), AttrValue::Str(a::TYPE_GENERATION.into())),
            (a::OBS_MODEL.into(), AttrValue::Str(g.model.clone())),
            (a::OBS_MODEL_PARAMS.into(), AttrValue::Str(redact(&params).to_string())),
            (a::OBS_USAGE.into(), AttrValue::Str(json!({
                "input": g.input_tokens, "output": g.output_tokens,
                "cache_read_input_tokens": g.cache_read_tokens, "cache_creation_input_tokens": g.cache_creation_tokens,
            }).to_string())),
            (a::OBS_COST.into(), AttrValue::Str(json!({ "total": g.cost_usd }).to_string())),
            (a::OBS_INPUT.into(), AttrValue::Str(self.content(&g.input))),
            (a::OBS_OUTPUT.into(), AttrValue::Str(self.content(&g.output))),
            Self::meta("provider", self.ctx.provider.clone()),
            Self::meta("stop", g.stop.clone()),
            Self::meta("turn", g.turn.to_string()),
        ];
        if let Some(ms) = g.first_token_ms {
            // completion_start_time is not mapped by Langfuse 4.88 (spike #5).
            extra.push(Self::meta("first_token_ms", ms.to_string()));
        }
        if let Some(e) = &g.error {
            extra.push((a::OBS_LEVEL.into(), AttrValue::Str(a::LEVEL_ERROR.into())));
            extra.push((a::OBS_STATUS.into(), AttrValue::Str(e.clone())));
        }
        self.emit(
            format!("llm.turn.{}", g.turn),
            Some(self.root_id.clone()),
            span_id(),
            g.start_ns,
            g.end_ns,
            extra,
        );
    }

    pub fn tool(&self, t: &ToolSpan) {
        let mut out = t.output.clone();
        if out.len() > TOOL_OUTPUT_CAP {
            let mut end = TOOL_OUTPUT_CAP;
            while !out.is_char_boundary(end) {
                end -= 1;
            }
            out.truncate(end);
        }
        let mut extra = vec![
            (a::OBS_TYPE.into(), AttrValue::Str(a::TYPE_TOOL.into())),
            (a::OBS_INPUT.into(), AttrValue::Str(self.content(&t.input))),
            (
                a::OBS_OUTPUT.into(),
                AttrValue::Str(self.content(&Value::String(out))),
            ),
            Self::meta("tool_call_id", t.tool_call_id.clone()),
            Self::meta("gateway_duration_ms", t.gateway_ms.to_string()),
            Self::meta(
                "decision",
                if t.error_code.is_some() {
                    "error"
                } else {
                    "ok"
                },
            ),
        ];
        if let Some(code) = &t.error_code {
            extra.push((a::OBS_LEVEL.into(), AttrValue::Str(a::LEVEL_ERROR.into())));
            extra.push((a::OBS_STATUS.into(), AttrValue::Str(code.clone())));
        }
        self.emit(
            format!("tool.{}", t.name),
            Some(self.root_id.clone()),
            span_id(),
            t.start_ns,
            t.end_ns,
            extra,
        );
    }

    /// Close the root `agent` observation (`run`). Call exactly once.
    pub fn end(
        &self,
        status: &str,
        output: Option<&Value>,
        error: Option<(&str, &str)>,
        usage: &Value,
    ) {
        let mut extra = vec![
            (a::OBS_TYPE.into(), AttrValue::Str(a::TYPE_AGENT.into())),
            (
                a::OBS_INPUT.into(),
                AttrValue::Str(self.content(&self.ctx.input)),
            ),
            Self::meta("status", status),
            Self::meta("usage", usage.to_string()),
        ];
        if let Some(o) = output {
            extra.push((a::OBS_OUTPUT.into(), AttrValue::Str(self.content(o))));
        }
        if let Some((code, msg)) = error {
            extra.push((a::OBS_LEVEL.into(), AttrValue::Str(a::LEVEL_ERROR.into())));
            extra.push((a::OBS_STATUS.into(), AttrValue::Str(code.into())));
            extra.push(Self::meta("error_message", crate::redact::scrub_str(msg)));
        }
        self.emit(
            "run".into(),
            None,
            self.root_id.clone(),
            self.start_ns,
            now_ns(),
            extra,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::InMemorySink;

    const JWT: &str = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJhZ2VudCJ9.c2lnbmF0dXJlLXNpZ25hdHVyZQ";

    fn ctx(full: bool) -> TraceContext {
        TraceContext {
            trace_id: "a".repeat(32),
            run_id: "run_1".into(),
            agent_id: "agt_1".into(),
            agent_slug: "summariser".into(),
            agent_version: 3,
            agent_client_id: "agent-agt_1".into(),
            agent_owner: "owner".into(),
            provider: "ollama".into(),
            model: "qwen3:8b".into(),
            model_params: json!({ "num_ctx": 8192, "api_key": "nope" }),
            config_hash: "sha256:x".into(),
            user_id: "user-1".into(),
            session_id: "thr_1".into(),
            mode: "autonomous".into(),
            delegated_user_sub: None,
            source: "api".into(),
            run_tags: vec!["smoke".into()],
            environment: "dev".into(),
            release: "dev".into(),
            content_full: full,
            input: json!({ "type": "text", "text": format!("my token is {JWT}") }),
        }
    }

    fn run(full: bool) -> Vec<SpanData> {
        let sink = InMemorySink::default();
        let t = RunTrace::start(Arc::new(sink.clone()), ctx(full));
        t.identity("agent-agt_1", &["tool:echo".into()], 300);
        t.generation(&Generation {
            turn: 1,
            model: "qwen3:8b".into(),
            params: json!({ "num_ctx": 8192, "max_tokens": 256 }),
            input: json!([{ "role": "user", "content": "hi", "authorization": "Bearer abc" }]),
            output: json!({ "text": "secret sk-ant-api03-xyz" }),
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            cost_usd: 0.0,
            stop: "tool_use".into(),
            first_token_ms: Some(42),
            error: None,
            start_ns: 1,
            end_ns: 2,
        });
        t.tool(&ToolSpan {
            name: "echo".into(),
            tool_call_id: "call_1_0".into(),
            input: json!({ "text": "x" }),
            output: "y".repeat(20_000),
            error_code: Some("upstream_error".into()),
            gateway_ms: 7,
            start_ns: 3,
            end_ns: 4,
        });
        t.end(
            "succeeded",
            Some(&json!({ "text": "done" })),
            None,
            &json!({ "turns": 1 }),
        );
        sink.take()
    }

    #[test]
    fn maps_run_to_langfuse_observations() {
        let spans = run(true);
        let by = |n: &str| spans.iter().find(|s| s.name == n).unwrap();
        let root = by("run");
        assert_eq!(root.attr_str(a::OBS_TYPE), Some("agent"));
        assert!(root.parent_span_id.is_none());
        for s in &spans {
            assert_eq!(s.trace_id, "a".repeat(32));
            assert_eq!(s.attr_str(a::USER_ID), Some("user-1"), "{}", s.name);
            assert_eq!(s.attr_str(a::SESSION_ID), Some("thr_1"));
            assert_eq!(s.attr_str(a::ENVIRONMENT), Some("dev"));
            assert_eq!(s.attr_str(a::VERSION), Some("v3"));
            assert_eq!(s.attr_str(a::TRACE_NAME), Some("agent:summariser"));
            assert_eq!(
                s.attr(a::TRACE_TAGS),
                Some(&AttrValue::StrArray(vec![
                    "agent:summariser".into(),
                    "v3".into(),
                    "mode:autonomous".into(),
                    "source:api".into(),
                    "smoke".into()
                ]))
            );
            assert_eq!(
                s.attr_str("langfuse.trace.metadata.agent_client_id"),
                Some("agent-agt_1")
            );
            if s.name != "run" {
                assert_eq!(s.parent_span_id.as_deref(), Some(root.span_id.as_str()));
            }
            assert_eq!(
                s.attr_str("langfuse.trace.metadata.delegated_user_sub"),
                None
            );
        }
        let g = by("llm.turn.1");
        assert_eq!(g.attr_str(a::OBS_TYPE), Some("generation"));
        assert_eq!(g.attr_str(a::OBS_MODEL), Some("qwen3:8b"));
        let usage: Value = serde_json::from_str(g.attr_str(a::OBS_USAGE).unwrap()).unwrap();
        assert_eq!(
            (usage["input"].as_u64(), usage["output"].as_u64()),
            (Some(10), Some(5))
        );
        assert_eq!(
            g.attr_str("langfuse.observation.metadata.first_token_ms"),
            Some("42")
        );
        let tool = by("tool.echo");
        assert_eq!(tool.attr_str(a::OBS_TYPE), Some("tool"));
        assert_eq!(tool.attr_str(a::OBS_LEVEL), Some("ERROR"));
        assert_eq!(tool.attr_str(a::OBS_STATUS), Some("upstream_error"));
        assert!(
            tool.attr_str(a::OBS_OUTPUT).unwrap().len() <= TOOL_OUTPUT_CAP + 2,
            "tool output capped"
        );
        assert_eq!(
            by("identity.token_acquired").attr_str(a::OBS_TYPE),
            Some("event")
        );
    }

    #[test]
    fn delegated_runs_carry_the_user_sub() {
        let sink = InMemorySink::default();
        let mut c = ctx(true);
        c.mode = "delegated".into();
        c.delegated_user_sub = Some("user-1".into());
        RunTrace::start(Arc::new(sink.clone()), c).end("succeeded", None, None, &json!({}));
        let spans = sink.take();
        let root = spans.iter().find(|s| s.name == "run").unwrap();
        assert_eq!(
            root.attr_str("langfuse.trace.metadata.delegated_user_sub"),
            Some("user-1")
        );
        match root.attr(a::TRACE_TAGS) {
            Some(AttrValue::StrArray(tags)) => assert!(tags.contains(&"mode:delegated".into())),
            other => panic!("tags: {other:?}"),
        }
    }

    #[test]
    fn seeded_secrets_are_never_exported() {
        let all = format!("{:?}", run(true));
        for secret in [
            "eyJhbGciOiJSUzI1NiJ9",
            "sk-ant-api03-xyz",
            "Bearer abc",
            "\"nope\"",
        ] {
            assert!(!all.contains(secret), "leaked {secret}");
        }
    }

    #[test]
    fn metadata_only_exports_no_content() {
        let spans = run(false);
        let all = format!("{spans:?}");
        assert!(!all.contains("\\\"hi\\\""), "user content leaked");
        assert!(!all.contains("done"), "output leaked");
        assert!(!all.contains("my token is"), "run input leaked");
        for s in &spans {
            for key in [a::OBS_INPUT, a::OBS_OUTPUT] {
                if let Some(v) = s.attr_str(key) {
                    let parsed: Value = serde_json::from_str(v).unwrap();
                    assert_eq!(parsed["redacted"], true, "{} {key}", s.name);
                }
            }
        }
    }
}
