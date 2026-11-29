//! Versioned agent configuration (doc 03 §1).
//!
//! The wire format is JSON. [`AgentConfigInput`] is what clients send (most
//! fields optional); [`AgentConfigInput::normalize`] validates everything that
//! needs no external state and fills defaults, producing an immutable
//! [`AgentConfig`]. Checks that need the tool catalog or a provider (tool
//! existence, model availability) happen in the API.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::{config::ProviderId, error::FieldError};

pub const MAX_SYSTEM_PROMPT_CHARS: usize = 100_000;
pub const MAX_TOOLS: usize = 64;
pub const DEFAULT_NUM_CTX: u32 = 32_768;

/// Tool names (and therefore scopes `tool:<name>`) follow doc 02 §2.3.
#[must_use]
pub fn is_valid_tool_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (2..=63).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

/// Scope string for a tool.
#[must_use]
pub fn tool_scope(name: &str) -> String {
    format!("tool:{name}")
}

// --- input (as sent by clients) ------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfigInput {
    #[serde(default)]
    pub model: Option<ModelRefInput>,
    pub system_prompt: String,
    #[serde(default)]
    pub tools: Vec<ToolBinding>,
    #[serde(default)]
    pub output_schema: Option<Value>,
    #[serde(default)]
    pub limits: LimitsInput,
    #[serde(default)]
    pub tracing: TracingInput,
    #[serde(default)]
    pub judges: Vec<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRefInput {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub params: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsInput {
    pub max_turns: Option<u32>,
    pub max_output_tokens_per_turn: Option<u32>,
    pub max_total_tokens: Option<u64>,
    pub max_tool_calls: Option<u32>,
    pub timeout_seconds: Option<u32>,
    pub max_cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TracingInput {
    pub content: Option<TraceContent>,
    pub judge_sample_rate: Option<f32>,
}

// --- normalized (stored, immutable) ---------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentConfig {
    pub model: ModelRef,
    pub system_prompt: String,
    pub tools: Vec<ToolBinding>,
    pub output_schema: Option<Value>,
    pub limits: Limits,
    pub tracing: TracingConfig,
    pub judges: Vec<String>,
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider: String,
    pub name: String,
    pub params: ModelParams,
}

/// Provider-specific parameters (doc 03 §5.4, §5.5). Serialized flat.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ModelParams {
    Ollama(OllamaParams),
    Anthropic(AnthropicParams),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OllamaParams {
    #[serde(default = "default_num_ctx")]
    pub num_ctx: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub think: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_alive: Option<String>,
}

fn default_num_ctx() -> u32 {
    DEFAULT_NUM_CTX
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    #[default]
    High,
    Max,
}

/// Claude params: effort only. `temperature`/`top_p`/`top_k` are rejected (doc 03 §5.5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnthropicParams {
    #[serde(default)]
    pub effort: Effort,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolBinding {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub max_turns: u32,
    pub max_output_tokens_per_turn: u32,
    pub max_total_tokens: u64,
    pub max_tool_calls: u32,
    pub timeout_seconds: u32,
    pub max_cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TraceContent {
    #[default]
    Full,
    MetadataOnly,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TracingConfig {
    pub content: TraceContent,
    pub judge_sample_rate: f32,
}

/// Defaults the API supplies when `model` (or parts of it) is omitted.
#[derive(Debug, Clone)]
pub struct ModelDefaults {
    pub default_provider: ProviderId,
    pub ollama_default_model: String,
    pub anthropic_default_model: String,
}

impl AgentConfigInput {
    /// Validate everything local and fill defaults.
    ///
    /// # Errors
    /// All field problems found, with JSON-ish paths (`config.limits.max_turns`).
    pub fn normalize(self, defaults: &ModelDefaults) -> Result<AgentConfig, Vec<FieldError>> {
        let mut errs = Vec::new();
        let mut err = |path: &str, msg: &str| {
            errs.push(FieldError {
                path: format!("config.{path}"),
                message: msg.to_owned(),
            });
        };

        // model
        let input = self.model.unwrap_or(ModelRefInput {
            provider: None,
            name: None,
            params: Map::new(),
        });
        let provider = match input.provider.as_deref() {
            None => defaults.default_provider,
            Some("ollama") => ProviderId::Ollama,
            Some("anthropic") => ProviderId::Anthropic,
            Some(_) => {
                err("model.provider", "must be `ollama` or `anthropic`");
                defaults.default_provider
            }
        };
        let name = input.name.unwrap_or_else(|| match provider {
            ProviderId::Ollama => defaults.ollama_default_model.clone(),
            ProviderId::Anthropic => defaults.anthropic_default_model.clone(),
        });
        if name.trim().is_empty() || name.len() > 200 {
            err("model.name", "must be 1..=200 characters");
        }
        let params_value = Value::Object(input.params);
        let params = match provider {
            ProviderId::Ollama => match serde_json::from_value::<OllamaParams>(params_value) {
                Ok(p) => {
                    if !(2048..=1_048_576).contains(&p.num_ctx) {
                        err("model.params.num_ctx", "must be 2048..=1048576");
                    }
                    if p.temperature.is_some_and(|t| !(0.0..=2.0).contains(&t)) {
                        err("model.params.temperature", "must be 0..=2");
                    }
                    if p.top_p.is_some_and(|t| !(0.0..=1.0).contains(&t)) {
                        err("model.params.top_p", "must be 0..=1");
                    }
                    ModelParams::Ollama(p)
                }
                Err(e) => {
                    err("model.params", &format!("invalid ollama params: {e}"));
                    ModelParams::Ollama(OllamaParams {
                        num_ctx: DEFAULT_NUM_CTX,
                        temperature: None,
                        top_p: None,
                        think: None,
                        keep_alive: None,
                    })
                }
            },
            ProviderId::Anthropic => {
                match serde_json::from_value::<AnthropicParams>(params_value) {
                    Ok(p) => ModelParams::Anthropic(p),
                    Err(e) => {
                        err(
                            "model.params",
                            &format!("invalid anthropic params (only `effort` is allowed): {e}"),
                        );
                        ModelParams::Anthropic(AnthropicParams {
                            effort: Effort::High,
                        })
                    }
                }
            }
        };

        // prompt
        let prompt_chars = self.system_prompt.chars().count();
        if prompt_chars == 0 || prompt_chars > MAX_SYSTEM_PROMPT_CHARS {
            err("system_prompt", "must be 1..=100000 characters");
        }

        // tools
        if self.tools.len() > MAX_TOOLS {
            err("tools", "at most 64 tools");
        }
        let mut seen = std::collections::BTreeSet::new();
        for (i, t) in self.tools.iter().enumerate() {
            if !is_valid_tool_name(&t.name) {
                err(
                    &format!("tools[{i}].name"),
                    "must match ^[a-z][a-z0-9_]{1,62}$",
                );
            }
            if !seen.insert(t.name.clone()) {
                err(&format!("tools[{i}].name"), "duplicate tool");
            }
            if t.config.as_ref().is_some_and(|c| !c.is_object()) {
                err(&format!("tools[{i}].config"), "must be an object");
            }
        }

        // output schema
        if let Some(schema) = &self.output_schema {
            validate_output_schema(schema, "output_schema", &mut err);
        }

        // limits
        let l = &self.limits;
        let default_out = match provider {
            ProviderId::Ollama => 8192,
            ProviderId::Anthropic => 16000,
        };
        let limits = Limits {
            max_turns: l.max_turns.unwrap_or(20),
            max_output_tokens_per_turn: l.max_output_tokens_per_turn.unwrap_or(default_out),
            max_total_tokens: l.max_total_tokens.unwrap_or(500_000),
            max_tool_calls: l.max_tool_calls.unwrap_or(50),
            timeout_seconds: l.timeout_seconds.unwrap_or(300),
            max_cost_usd: l.max_cost_usd,
        };
        if !(1..=100).contains(&limits.max_turns) {
            err("limits.max_turns", "must be 1..=100");
        }
        if !(256..=128_000).contains(&limits.max_output_tokens_per_turn) {
            err("limits.max_output_tokens_per_turn", "must be 256..=128000");
        }
        if !(1_000..=10_000_000).contains(&limits.max_total_tokens) {
            err("limits.max_total_tokens", "must be 1000..=10000000");
        }
        if !(0..=500).contains(&limits.max_tool_calls) {
            err("limits.max_tool_calls", "must be 0..=500");
        }
        if !(10..=3600).contains(&limits.timeout_seconds) {
            err("limits.timeout_seconds", "must be 10..=3600");
        }
        if limits
            .max_cost_usd
            .is_some_and(|c| !(c > 0.0 && c.is_finite()))
        {
            err("limits.max_cost_usd", "must be a positive number");
        }

        // tracing
        let tracing = TracingConfig {
            content: self.tracing.content.unwrap_or_default(),
            judge_sample_rate: self.tracing.judge_sample_rate.unwrap_or(0.0),
        };
        if !(0.0..=1.0).contains(&tracing.judge_sample_rate) {
            err("tracing.judge_sample_rate", "must be 0..=1");
        }

        // metadata / judges
        if self.metadata.len() > 20
            || self
                .metadata
                .iter()
                .any(|(k, v)| k.len() > 64 || v.len() > 256)
        {
            err("metadata", "at most 20 keys; keys ≤ 64, values ≤ 256 chars");
        }
        if self.judges.len() > 10 {
            err("judges", "at most 10");
        }

        if !errs.is_empty() {
            return Err(errs);
        }
        Ok(AgentConfig {
            model: ModelRef {
                provider: provider.as_str().to_owned(),
                name,
                params,
            },
            system_prompt: self.system_prompt,
            tools: self.tools,
            output_schema: self.output_schema,
            limits,
            tracing,
            judges: self.judges,
            metadata: self.metadata,
        })
    }
}

/// Structured outputs need closed objects (doc 03 §1): every object has
/// `additionalProperties: false` and lists `required`.
fn validate_output_schema(schema: &Value, path: &str, err: &mut impl FnMut(&str, &str)) {
    let Some(obj) = schema.as_object() else {
        err(path, "must be a JSON Schema object");
        return;
    };
    let is_object = obj.get("type").and_then(Value::as_str) == Some("object");
    if path == "output_schema" && !is_object {
        err(path, "top-level type must be `object`");
    }
    if is_object {
        if obj.get("additionalProperties") != Some(&Value::Bool(false)) {
            err(path, "objects need `additionalProperties: false`");
        }
        if !obj.get("required").is_some_and(Value::is_array) {
            err(path, "objects need a `required` array");
        }
        if let Some(props) = obj.get("properties").and_then(Value::as_object) {
            for (k, v) in props {
                validate_output_schema(v, &format!("{path}.properties.{k}"), err);
            }
        }
    }
    if let Some(items) = obj.get("items") {
        validate_output_schema(items, &format!("{path}.items"), err);
    }
}

impl AgentConfig {
    #[must_use]
    pub fn provider(&self) -> ProviderId {
        if self.model.provider == "anthropic" {
            ProviderId::Anthropic
        } else {
            ProviderId::Ollama
        }
    }

    /// `tool:<name>` scopes this version needs (sorted, unique).
    #[must_use]
    pub fn tool_scopes(&self) -> Vec<String> {
        let set: std::collections::BTreeSet<String> =
            self.tools.iter().map(|t| tool_scope(&t.name)).collect();
        set.into_iter().collect()
    }

    /// sha256 of the canonical JSON (object keys sorted — serde_json's default map is ordered).
    #[must_use]
    pub fn config_hash(&self) -> String {
        let canonical = serde_json::to_value(self)
            .and_then(|v| serde_json::to_vec(&v))
            .unwrap_or_default();
        format!("sha256:{}", hex::encode(Sha256::digest(&canonical)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn defaults() -> ModelDefaults {
        ModelDefaults {
            default_provider: ProviderId::Ollama,
            ollama_default_model: "qwen3:8b".into(),
            anthropic_default_model: "claude-opus-5-5".into(),
        }
    }

    fn parse(v: Value) -> Result<AgentConfig, Vec<FieldError>> {
        serde_json::from_value::<AgentConfigInput>(v)
            .unwrap()
            .normalize(&defaults())
    }

    fn paths(errs: &[FieldError]) -> Vec<&str> {
        errs.iter().map(|e| e.path.as_str()).collect()
    }

    #[test]
    fn minimal_config_defaults_to_ollama() {
        let c = parse(json!({ "system_prompt": "hi" })).unwrap();
        assert_eq!(c.model.provider, "ollama");
        assert_eq!(c.model.name, "qwen3:8b");
        assert_eq!(
            c.model.params,
            ModelParams::Ollama(OllamaParams {
                num_ctx: 32768,
                temperature: None,
                top_p: None,
                think: None,
                keep_alive: None
            })
        );
        assert_eq!(c.limits.max_turns, 20);
        assert_eq!(c.limits.max_output_tokens_per_turn, 8192);
        assert_eq!(c.tracing.content, TraceContent::Full);
    }

    #[test]
    fn anthropic_defaults_and_param_rules() {
        let c =
            parse(json!({ "system_prompt": "x", "model": { "provider": "anthropic" } })).unwrap();
        assert_eq!(c.model.name, "claude-opus-5-5");
        assert_eq!(c.limits.max_output_tokens_per_turn, 16000);
        assert_eq!(
            c.model.params,
            ModelParams::Anthropic(AnthropicParams {
                effort: Effort::High
            })
        );
        let errs = parse(json!({ "system_prompt": "x",
            "model": { "provider": "anthropic", "params": { "temperature": 0.2 } } }))
        .unwrap_err();
        assert_eq!(paths(&errs), ["config.model.params"]);
    }

    #[test]
    fn rejects_ollama_params_out_of_range() {
        let errs = parse(json!({ "system_prompt": "x",
            "model": { "provider": "ollama", "name": "m", "params": { "num_ctx": 512, "temperature": 3 } } }))
        .unwrap_err();
        assert_eq!(
            paths(&errs),
            [
                "config.model.params.num_ctx",
                "config.model.params.temperature"
            ]
        );
    }

    #[test]
    fn tool_rules() {
        let errs = parse(json!({ "system_prompt": "x", "tools": [
            { "name": "echo" }, { "name": "echo" }, { "name": "Bad-Name" }, { "name": "calculator", "config": 3 }
        ] }))
        .unwrap_err();
        assert_eq!(
            paths(&errs),
            [
                "config.tools[1].name",
                "config.tools[2].name",
                "config.tools[3].config"
            ]
        );
        assert!(is_valid_tool_name("http_fetch"));
        assert!(!is_valid_tool_name("a"));
        assert!(!is_valid_tool_name("_x"));
    }

    #[test]
    fn limit_bounds() {
        let errs = parse(json!({ "system_prompt": "x",
            "limits": { "max_turns": 0, "timeout_seconds": 5, "max_cost_usd": -1 } }))
        .unwrap_err();
        assert_eq!(
            paths(&errs),
            [
                "config.limits.max_turns",
                "config.limits.timeout_seconds",
                "config.limits.max_cost_usd"
            ]
        );
    }

    #[test]
    fn output_schema_must_be_closed() {
        let ok = json!({ "type": "object", "additionalProperties": false, "required": ["a"],
            "properties": { "a": { "type": "string" } } });
        assert!(parse(json!({ "system_prompt": "x", "output_schema": ok })).is_ok());
        let open = json!({ "type": "object", "required": [], "properties": {
            "inner": { "type": "object", "properties": {} } } });
        let errs = parse(json!({ "system_prompt": "x", "output_schema": open })).unwrap_err();
        assert_eq!(
            paths(&errs),
            [
                "config.output_schema",
                "config.output_schema.properties.inner",
                "config.output_schema.properties.inner"
            ]
        );
    }

    #[test]
    fn rejects_unknown_fields_and_empty_prompt() {
        assert!(
            serde_json::from_value::<AgentConfigInput>(
                json!({ "system_prompt": "x", "temprature": 1 })
            )
            .is_err()
        );
        let errs = parse(json!({ "system_prompt": "" })).unwrap_err();
        assert_eq!(paths(&errs), ["config.system_prompt"]);
    }

    #[test]
    fn hash_is_stable_and_order_independent() {
        let a = parse(
            json!({ "system_prompt": "x", "metadata": { "b": "2", "a": "1" },
            "tools": [{ "name": "echo" }] }),
        )
        .unwrap();
        let b = parse(
            json!({ "tools": [{ "name": "echo" }], "metadata": { "a": "1", "b": "2" },
            "system_prompt": "x" }),
        )
        .unwrap();
        assert_eq!(a.config_hash(), b.config_hash());
        assert!(a.config_hash().starts_with("sha256:"));
        let c = parse(json!({ "system_prompt": "y" })).unwrap();
        assert_ne!(a.config_hash(), c.config_hash());
    }

    #[test]
    fn scopes_sorted_unique() {
        let c = parse(json!({ "system_prompt": "x", "tools": [{ "name": "http_fetch" }, { "name": "calculator" }] })).unwrap();
        assert_eq!(c.tool_scopes(), ["tool:calculator", "tool:http_fetch"]);
    }

    #[test]
    fn stored_config_round_trips() {
        let c = parse(json!({ "system_prompt": "x", "model": { "provider": "anthropic", "params": { "effort": "low" } } })).unwrap();
        let back: AgentConfig = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        assert_eq!(back, c);
        let o = parse(json!({ "system_prompt": "x" })).unwrap();
        let back: AgentConfig = serde_json::from_value(serde_json::to_value(&o).unwrap()).unwrap();
        assert_eq!(back, o);
    }
}
