//! Judge calls get their own trace (`judge:<id>`, tag `judge`) so judge cost never
//! pollutes agent cost; linked to the judged run via `metadata.target_trace_id`
//! (doc 06 §4.3).

use std::sync::Arc;

use rand::RngCore;
use serde_json::{Value, json};

use crate::{
    attributes as a,
    export::{AttrValue, SpanData, SpanSink},
    redact::redact,
};

/// One judge LLM call (one attempt).
#[derive(Debug, Clone)]
pub struct JudgeCall {
    pub judge_id: String,
    pub rubric_version: String,
    pub target_trace_id: String,
    pub provider: String,
    pub model: String,
    pub attempt: u32,
    pub prompt: String,
    pub output: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub error: Option<String>,
    pub start_ns: u128,
    pub end_ns: u128,
    pub environment: String,
    pub release: String,
}

/// A fresh random 32-hex trace id.
#[must_use]
pub fn new_trace_id() -> String {
    let mut b = [0u8; 16];
    rand::rng().fill_bytes(&mut b);
    hex::encode(b)
}

/// Emit one `generation` observation per attempt into `trace_id`.
pub fn emit_judge_call(sink: &Arc<dyn SpanSink>, trace_id: &str, c: &JudgeCall) {
    let s = |v: &str| AttrValue::Str(v.to_owned());
    let mut span_id = [0u8; 8];
    rand::rng().fill_bytes(&mut span_id);
    let mut attributes = vec![
        (a::TRACE_NAME.into(), s(&format!("judge:{}", c.judge_id))),
        (
            a::TRACE_TAGS.into(),
            AttrValue::StrArray(vec!["judge".into()]),
        ),
        (a::RELEASE.into(), s(&c.release)),
        (a::ENVIRONMENT.into(), s(&c.environment)),
        (a::OBS_TYPE.into(), s(a::TYPE_GENERATION)),
        (a::OBS_MODEL.into(), s(&c.model)),
        (
            a::OBS_USAGE.into(),
            s(&json!({ "input": c.input_tokens, "output": c.output_tokens }).to_string()),
        ),
        (
            a::OBS_COST.into(),
            s(&json!({ "total": c.cost_usd }).to_string()),
        ),
        (
            a::OBS_INPUT.into(),
            s(&redact(&Value::String(c.prompt.clone())).to_string()),
        ),
        (
            a::OBS_OUTPUT.into(),
            s(&redact(&Value::String(c.output.clone())).to_string()),
        ),
    ];
    for (k, v) in [
        ("judge_id", c.judge_id.as_str()),
        ("rubric_version", &c.rubric_version),
        ("target_trace_id", &c.target_trace_id),
        ("provider", &c.provider),
    ] {
        attributes.push((format!("{}{k}", a::TRACE_METADATA_PREFIX), s(v)));
    }
    attributes.push((
        format!("{}attempt", a::OBS_METADATA_PREFIX),
        s(&c.attempt.to_string()),
    ));
    if let Some(e) = &c.error {
        attributes.push((a::OBS_LEVEL.into(), s(a::LEVEL_ERROR)));
        attributes.push((a::OBS_STATUS.into(), s(&crate::redact::scrub_str(e))));
    }
    sink.export(SpanData {
        trace_id: trace_id.to_owned(),
        span_id: hex::encode(span_id),
        parent_span_id: None,
        name: format!("judge.{}.attempt.{}", c.judge_id, c.attempt),
        start_ns: c.start_ns,
        end_ns: c.end_ns.max(c.start_ns),
        attributes,
    });
}
