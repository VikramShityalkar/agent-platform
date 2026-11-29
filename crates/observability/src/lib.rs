//! Langfuse observability (doc 06 §3): a dedicated OTLP/JSON pipeline to Langfuse,
//! separate from infra `tracing`. The worker uses only the [`RunTrace`] facade.
//! Design decision and verified attribute mapping: `docs/spikes/langfuse.md`.

pub mod attributes;
pub mod export;
pub mod judge_trace;
pub mod langfuse_api;
pub mod redact;
pub mod run_trace;

pub use export::{InMemorySink, LangfuseExporter, NoopSink, SpanSink};
pub use langfuse_api::{LangfuseApi, LangfuseApiConfig, LangfuseError};
pub use run_trace::{Generation, RunTrace, ToolSpan, TraceContext};

/// Langfuse UI link for a trace, when the project id is known.
#[must_use]
pub fn trace_url(ui_base: &str, project_id: Option<&str>, trace_id: &str) -> Option<String> {
    project_id.map(|p| {
        format!(
            "{}/project/{p}/traces/{trace_id}",
            ui_base.trim_end_matches('/')
        )
    })
}
