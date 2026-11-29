//! Evaluation building blocks (doc 06 §4): automatic run scores, deterministic
//! scorers, LLM judges and evaluation aggregates.
//!
//! Provider-neutral and DB-free: callers build a [`ScoreContext`] from whatever store
//! they use. Never depends on `platform-db` (doc 01 §4).

pub mod aggregate;
pub mod automatic;
pub mod judges;
pub mod scorers;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use platform_core::scores::{Score, ScoreDataType, ScoreValue};

/// One tool call of a run, as recorded in its steps.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallFact {
    pub name: String,
    pub ok: bool,
    pub output_preview: Option<String>,
}

/// What a run did (from `runs` + `run_steps`).
#[derive(Debug, Clone, PartialEq)]
pub struct RunFacts {
    pub status: String,
    pub error_code: Option<String>,
    pub turns: u32,
    pub tool_calls: Vec<ToolCallFact>,
    pub has_output_schema: bool,
}

/// Everything a scorer or judge may look at.
#[derive(Debug, Clone)]
pub struct ScoreContext {
    /// The run input (`RunInput`).
    pub input: Value,
    pub output_text: Option<String>,
    pub output_structured: Option<Value>,
    pub expected_output: Option<Value>,
    pub dataset_item_id: Option<String>,
    /// The agent's system prompt (for `instruction_following`).
    pub system_prompt: String,
    pub facts: RunFacts,
}

impl ScoreContext {
    /// The run input as plain text (text input or the text parts of a message list).
    #[must_use]
    pub fn input_text(&self) -> String {
        input_text(&self.input)
    }

    /// The expected output as text (strings as is, other JSON serialized).
    #[must_use]
    pub fn expected_text(&self) -> Option<String> {
        self.expected_output.as_ref().map(value_text)
    }

    #[must_use]
    pub fn succeeded(&self) -> bool {
        self.facts.status == "succeeded"
    }
}

/// Text of a `RunInput` (`{type:text,text}` or `{type:messages,messages:[…]}`) or a bare string.
#[must_use]
pub fn input_text(input: &Value) -> String {
    if let Some(s) = input.as_str() {
        return s.to_owned();
    }
    if let Some(t) = input["text"].as_str() {
        return t.to_owned();
    }
    if let Some(ms) = input["messages"].as_array() {
        let mut out = Vec::new();
        for m in ms {
            if let Some(c) = m["content"].as_str() {
                out.push(c.to_owned());
            } else if let Some(parts) = m["content"].as_array() {
                out.extend(
                    parts
                        .iter()
                        .filter_map(|p| p["text"].as_str().map(str::to_owned)),
                );
            }
        }
        return out.join("\n");
    }
    input.to_string()
}

/// Strings as is, other JSON serialized.
#[must_use]
pub fn value_text(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}

/// A scorer reference in an evaluation request: `{id, params}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScorerSpec {
    pub id: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScoreError {
    #[error("invalid params: {0}")]
    Params(String),
    #[error("{0}")]
    Failed(String),
}

/// Validate `value` against a JSON Schema; returns the error messages.
pub(crate) fn schema_errors(schema: &Value, value: &Value) -> Vec<String> {
    match jsonschema::validator_for(schema) {
        Ok(v) => v
            .iter_errors(value)
            .take(10)
            .map(|e| e.to_string())
            .collect(),
        Err(e) => vec![format!("invalid schema: {e}")],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn input_text_forms() {
        assert_eq!(input_text(&json!({ "type": "text", "text": "hi" })), "hi");
        assert_eq!(input_text(&json!("plain")), "plain");
        assert_eq!(
            input_text(&json!({ "type": "messages", "messages": [
                { "role": "user", "content": "a" },
                { "role": "user", "content": [{ "type": "text", "text": "b" }] }
            ] })),
            "a\nb"
        );
        assert_eq!(value_text(&json!({ "n": 1 })), r#"{"n":1}"#);
    }
}
