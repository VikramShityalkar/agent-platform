//! Provider-neutral conversation model (doc 03 §5.1) and the provider trait (§5.2).

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use platform_core::agent_config::{ModelParams, ModelRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    Tool,
}

impl Role {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        data_base64: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    ToolResult {
        call_id: String,
        name: String,
        content: String,
        is_error: bool,
    },
    /// Display/trace only; never re-sent from canonical form.
    Reasoning {
        text: Option<String>,
    },
}

/// Exact provider-native assistant message, for verbatim replay to the same provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderRaw {
    pub provider: String,
    pub model: String,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_raw: Option<ProviderRaw>,
}

impl Message {
    #[must_use]
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            parts: vec![Part::Text { text: text.into() }],
            provider_raw: None,
        }
    }

    #[must_use]
    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            parts: vec![Part::Text { text: text.into() }],
            provider_raw: None,
        }
    }

    /// One tool-role message carrying all results, in call order.
    #[must_use]
    pub fn tool_results(results: Vec<Part>) -> Self {
        Self {
            role: Role::Tool,
            parts: results,
            provider_raw: None,
        }
    }

    /// Concatenated text parts.
    #[must_use]
    pub fn text(&self) -> String {
        self.parts
            .iter()
            .filter_map(|p| match p {
                Part::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    /// `(id, name, arguments)` of every tool call, in order.
    #[must_use]
    pub fn tool_calls(&self) -> Vec<(&str, &str, &Value)> {
        self.parts
            .iter()
            .filter_map(|p| match p {
                Part::ToolCall {
                    id,
                    name,
                    arguments,
                } => Some((id.as_str(), name.as_str(), arguments)),
                _ => None,
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusalDetails {
    pub category: Option<String>,
    pub explanation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Stop {
    EndTurn,
    ToolUse,
    MaxTokens,
    Paused,
    Refusal(RefusalDetails),
}

impl Stop {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::ToolUse => "tool_use",
            Self::MaxTokens => "max_tokens",
            Self::Paused => "paused",
            Self::Refusal(_) => "refusal",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, o: Self) {
        self.input_tokens += o.input_tokens;
        self.output_tokens += o.output_tokens;
        self.cache_read_input_tokens += o.cache_read_input_tokens;
        self.cache_creation_input_tokens += o.cache_creation_input_tokens;
    }
}

impl Usage {
    #[must_use]
    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }
}

/// A tool offered to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// One model call.
#[derive(Debug, Clone)]
pub struct TurnRequest<'a> {
    pub turn: u32,
    pub model: &'a ModelRef,
    pub system: &'a str,
    pub tools: &'a [ToolSpec],
    pub messages: &'a [Message],
    pub max_output_tokens: u32,
    /// Ask for JSON matching this schema (Ollama `format`; doc 03 §5.4 rule 9).
    pub output_schema: Option<&'a Value>,
}

impl TurnRequest<'_> {
    #[must_use]
    pub fn ollama_params(&self) -> Option<&platform_core::agent_config::OllamaParams> {
        match &self.model.params {
            ModelParams::Ollama(p) => Some(p),
            ModelParams::Anthropic(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnResult {
    pub message: Message,
    pub stop: Stop,
    pub usage: Usage,
    pub model: String,
    pub latency_ms: u64,
    pub first_token_ms: Option<u64>,
    pub provider_request_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LlmError {
    #[error("provider unavailable: {0}")]
    Unavailable(String),
    #[error("model not found: {0}")]
    ModelNotFound(String),
    #[error("prompt (~{estimated} tokens) exceeds the context window ({limit})")]
    ContextOverflow { estimated: u64, limit: u64 },
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("rate limited")]
    RateLimited { retry_after: Option<Duration> },
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("cancelled")]
    Cancelled,
}

/// Receives text deltas as they stream (for `llm.delta` events).
pub type DeltaSink = Arc<dyn Fn(&str) + Send + Sync>;

/// A no-op delta sink.
#[must_use]
pub fn no_deltas() -> DeltaSink {
    Arc::new(|_| {})
}

/// The only interface the agent loop uses to talk to a model.
pub trait LlmProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn turn<'a>(
        &'a self,
        req: TurnRequest<'a>,
        deltas: DeltaSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TurnResult, LlmError>>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parts_serialize_tagged() {
        let m = Message {
            role: Role::Assistant,
            parts: vec![
                Part::Text { text: "hi".into() },
                Part::ToolCall {
                    id: "call_1_0".into(),
                    name: "echo".into(),
                    arguments: json!({ "text": "x" }),
                },
            ],
            provider_raw: None,
        };
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["parts"][1]["type"], "tool_call");
        assert_eq!(serde_json::from_value::<Message>(v).unwrap(), m);
        assert_eq!(m.tool_calls()[0].1, "echo");
        assert_eq!(m.text(), "hi");
    }
}
