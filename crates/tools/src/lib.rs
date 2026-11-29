//! Tools (doc 03 §6): built-in definitions (upserted into `platform.tools` at API
//! boot), JSON Schema validation, and executors run by the tool gateway.

pub mod calc;
pub mod exec;
pub mod html;
pub mod net;

use serde_json::{Value, json};

/// A built-in tool as the platform advertises it.
#[derive(Debug, Clone)]
pub struct BuiltinDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub config_schema: Option<Value>,
    /// `none` | `read` | `write`.
    pub side_effects: &'static str,
    pub timeout_ms: i32,
}

/// The MVP built-ins (doc 03 §6.3). Code is the source of truth (doc 05 §2).
#[must_use]
pub fn builtins() -> Vec<BuiltinDefinition> {
    vec![
        BuiltinDefinition {
            name: "calculator",
            description: "Evaluate an arithmetic expression, e.g. \"(2 + 3) * 4 / 5\". Supports + - * / ^ % and parentheses.",
            input_schema: json!({
                "type": "object",
                "properties": { "expression": { "type": "string", "maxLength": 1000 } },
                "required": ["expression"],
                "additionalProperties": false
            }),
            config_schema: None,
            side_effects: "none",
            timeout_ms: 2_000,
        },
        BuiltinDefinition {
            name: "get_current_time",
            description: "Get the current date and time in an IANA time zone such as \"Europe/Berlin\" (default UTC).",
            input_schema: json!({
                "type": "object",
                "properties": { "timezone": { "type": "string", "maxLength": 64 } },
                "required": [],
                "additionalProperties": false
            }),
            config_schema: None,
            side_effects: "none",
            timeout_ms: 2_000,
        },
        BuiltinDefinition {
            name: "http_fetch",
            description: "Fetch a web page by URL (GET) and return its status, content type and text. Only allowlisted domains.",
            input_schema: json!({
                "type": "object",
                "properties": { "url": { "type": "string", "format": "uri", "maxLength": 2048 } },
                "required": ["url"],
                "additionalProperties": false
            }),
            config_schema: Some(json!({
                "type": "object",
                "properties": {
                    "allowed_domains": {
                        "type": "array", "minItems": 1, "maxItems": 50,
                        "items": { "type": "string", "minLength": 1, "maxLength": 253 }
                    },
                    "max_bytes": { "type": "integer", "minimum": 1024, "maximum": 102400 }
                },
                "required": ["allowed_domains"],
                "additionalProperties": false
            })),
            side_effects: "read",
            timeout_ms: 10_000,
        },
        BuiltinDefinition {
            name: "echo",
            description: "Return the given text unchanged. For testing.",
            input_schema: json!({
                "type": "object",
                "properties": { "text": { "type": "string", "maxLength": 10000 } },
                "required": ["text"],
                "additionalProperties": false
            }),
            config_schema: None,
            side_effects: "none",
            timeout_ms: 1_000,
        },
    ]
}

/// Validate `value` against a JSON Schema (draft 2020-12 by default; remote `$ref`s
/// are not resolved — the crate is built without network/file resolvers).
///
/// # Errors
/// Human-readable problems, each prefixed with the instance path.
pub fn validate_json(schema: &Value, value: &Value) -> Result<(), Vec<String>> {
    let validator =
        jsonschema::validator_for(schema).map_err(|e| vec![format!("invalid schema: {e}")])?;
    let errors: Vec<String> = validator
        .iter_errors(value)
        .take(20)
        .map(|e| {
            let path = e.instance_path().to_string();
            if path.is_empty() {
                e.to_string()
            } else {
                format!("{path}: {e}")
            }
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Check a tool binding's `config` against the tool's `config_schema`.
///
/// # Errors
/// A human-readable reason.
pub fn check_config(config_schema: Option<&Value>, config: Option<&Value>) -> Result<(), String> {
    match config_schema {
        None => match config {
            None => Ok(()),
            Some(c) if c.as_object().is_some_and(serde_json::Map::is_empty) => Ok(()),
            Some(_) => Err("this tool takes no config".to_owned()),
        },
        Some(schema) => {
            let empty = Value::Object(serde_json::Map::new());
            validate_json(schema, config.unwrap_or(&empty)).map_err(|e| e.join("; "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(name: &str) -> Option<Value> {
        builtins()
            .into_iter()
            .find(|b| b.name == name)
            .unwrap()
            .config_schema
    }

    #[test]
    fn four_builtins_with_valid_names() {
        let names: Vec<_> = builtins().iter().map(|b| b.name).collect();
        assert_eq!(
            names,
            ["calculator", "get_current_time", "http_fetch", "echo"]
        );
        for b in builtins() {
            assert_eq!(b.input_schema["additionalProperties"], false, "{}", b.name);
        }
    }

    #[test]
    fn http_fetch_config_rules() {
        let s = schema("http_fetch");
        assert!(
            check_config(
                s.as_ref(),
                Some(&json!({ "allowed_domains": ["example.com"] }))
            )
            .is_ok()
        );
        assert!(
            check_config(s.as_ref(), None)
                .unwrap_err()
                .contains("allowed_domains")
        );
        assert!(check_config(s.as_ref(), Some(&json!({ "allowed_domains": [] }))).is_err());
        assert!(
            check_config(
                s.as_ref(),
                Some(&json!({ "allowed_domains": ["a"], "x": 1 }))
            )
            .is_err()
        );
        assert!(
            check_config(
                s.as_ref(),
                Some(&json!({ "allowed_domains": ["a"], "max_bytes": 10 }))
            )
            .is_err()
        );
    }

    #[test]
    fn configless_tools_reject_config() {
        assert!(check_config(None, None).is_ok());
        assert!(check_config(None, Some(&json!({}))).is_ok());
        assert!(check_config(None, Some(&json!({ "a": 1 }))).is_err());
    }
}
