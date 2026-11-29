//! `FakeProvider`: scripted turns for unit/integration tests (CI never calls a real model).

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::types::{
    BoxFuture, DeltaSink, LlmError, LlmProvider, Message, Part, Role, Stop, TurnRequest,
    TurnResult, Usage,
};

/// One scripted model response.
#[derive(Debug, Clone)]
pub enum Scripted {
    Text(String),
    /// Tool calls `(name, arguments)`; ids are `call_<turn>_<index>`.
    ToolCalls(Vec<(String, Value)>),
    MaxTokens,
    Refusal,
    Paused,
    Error(LlmError),
    /// Wait (honouring cancellation), then answer.
    Slow(Duration, Box<Scripted>),
}

/// What the fake saw on each call.
#[derive(Debug, Clone)]
pub struct SeenRequest {
    pub turn: u32,
    pub messages: Vec<Message>,
    pub tool_names: Vec<String>,
    pub output_schema: Option<Value>,
}

#[derive(Clone, Default)]
pub struct FakeProvider {
    script: Arc<Mutex<VecDeque<Scripted>>>,
    pub seen: Arc<Mutex<Vec<SeenRequest>>>,
    usage_per_turn: Usage,
}

impl FakeProvider {
    #[must_use]
    pub fn new(script: Vec<Scripted>) -> Self {
        Self {
            script: Arc::new(Mutex::new(script.into())),
            seen: Arc::default(),
            usage_per_turn: Usage {
                input_tokens: 100,
                output_tokens: 20,
                ..Usage::default()
            },
        }
    }

    #[must_use]
    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage_per_turn = usage;
        self
    }

    fn respond(&self, s: Scripted, turn: u32) -> Result<TurnResult, LlmError> {
        let (message, stop) = match s {
            Scripted::Text(t) => (Message::assistant_text(t), Stop::EndTurn),
            Scripted::ToolCalls(calls) => (
                Message {
                    role: Role::Assistant,
                    parts: calls
                        .into_iter()
                        .enumerate()
                        .map(|(i, (name, arguments))| Part::ToolCall {
                            id: format!("call_{turn}_{i}"),
                            name,
                            arguments,
                        })
                        .collect(),
                    provider_raw: None,
                },
                Stop::ToolUse,
            ),
            Scripted::MaxTokens => (Message::assistant_text("…"), Stop::MaxTokens),
            Scripted::Refusal => (
                Message::assistant_text(""),
                Stop::Refusal(crate::types::RefusalDetails {
                    category: Some("test".into()),
                    explanation: None,
                }),
            ),
            Scripted::Paused => (Message::assistant_text(""), Stop::Paused),
            Scripted::Error(e) => return Err(e),
            Scripted::Slow(..) => return Err(LlmError::Protocol("nested Slow".into())),
        };
        Ok(TurnResult {
            message,
            stop,
            usage: self.usage_per_turn,
            model: "fake-model".into(),
            latency_ms: 1,
            first_token_ms: Some(1),
            provider_request_id: None,
        })
    }
}

impl LlmProvider for FakeProvider {
    fn id(&self) -> &'static str {
        "fake"
    }

    fn turn<'a>(
        &'a self,
        req: TurnRequest<'a>,
        deltas: DeltaSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TurnResult, LlmError>> {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(SeenRequest {
                turn: req.turn,
                messages: req.messages.to_vec(),
                tool_names: req.tools.iter().map(|t| t.name.clone()).collect(),
                output_schema: req.output_schema.cloned(),
            });
        let next = self
            .script
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .unwrap_or(Scripted::Error(LlmError::Protocol(
                "script exhausted".into(),
            )));
        let turn = req.turn;
        Box::pin(async move {
            let next = match next {
                Scripted::Slow(d, inner) => {
                    tokio::select! {
                        () = cancel.cancelled() => return Err(LlmError::Cancelled),
                        () = tokio::time::sleep(d) => *inner,
                    }
                }
                other => other,
            };
            if cancel.is_cancelled() {
                return Err(LlmError::Cancelled);
            }
            if let Scripted::Text(t) = &next {
                for chunk in t.split_inclusive(' ') {
                    deltas(chunk);
                }
            }
            self.respond(next, turn)
        })
    }
}
