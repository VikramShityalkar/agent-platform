//! Agent config validation needing platform state (doc 03 §1): tools exist and
//! are enabled, tool configs fit their schema, and the provider/model is usable.

use axum::http::StatusCode;
use platform_core::{
    ApiError, ErrorCode,
    agent_config::{AgentConfig, AgentConfigInput},
};
use platform_llm::ModelError;

use crate::{AppState, db_err};

/// Normalize and fully validate a config.
///
/// # Errors
/// `422 validation_failed` with field errors, `422 provider_unavailable`,
/// `422 model_not_available`.
pub async fn agent_config(
    state: &AppState,
    input: AgentConfigInput,
) -> Result<AgentConfig, ApiError> {
    let config = input.normalize(&state.model_defaults).map_err(|errors| {
        let mut e = ApiError::new(ErrorCode::ValidationFailed).with_detail("invalid agent config");
        e.errors = errors;
        e
    })?;

    let names: Vec<String> = config.tools.iter().map(|t| t.name.clone()).collect();
    let known = platform_db::tools::by_names(&state.pool, &names)
        .await
        .map_err(db_err)?;
    let mut err = ApiError::new(ErrorCode::ValidationFailed).with_detail("invalid agent config");
    for (i, binding) in config.tools.iter().enumerate() {
        match known.iter().find(|t| t.name == binding.name) {
            None => err = err.with_field(format!("config.tools[{i}].name"), "unknown tool"),
            Some(t) if !t.enabled => {
                err = err.with_field(format!("config.tools[{i}].name"), "tool is disabled");
            }
            Some(t) => {
                if let Err(reason) =
                    platform_tools::check_config(t.config_schema.as_ref(), binding.config.as_ref())
                {
                    err = err.with_field(format!("config.tools[{i}].config"), reason);
                }
            }
        }
    }
    if !err.errors.is_empty() {
        return Err(err);
    }

    state
        .registry
        .check_model(
            config.provider(),
            &config.model.name,
            !config.tools.is_empty(),
        )
        .await
        .map_err(|e| match e {
            ModelError::ProviderUnavailable(m) => ApiError::new(ErrorCode::ProviderUnavailable)
                .with_status(StatusCode::UNPROCESSABLE_ENTITY)
                .with_detail(m),
            ModelError::ModelNotAvailable(m) => {
                ApiError::new(ErrorCode::ModelNotAvailable).with_detail(m)
            }
        })?;
    Ok(config)
}

/// `name` → kebab-case slug (ASCII letters/digits, max 48 chars).
#[must_use]
pub fn slugify(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() {
        "agent".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slugify("Web summariser"), "web-summariser");
        assert_eq!(slugify("  Hello,   World!! "), "hello-world");
        assert_eq!(slugify("日本"), "agent");
        assert_eq!(slugify(&"x".repeat(100)).len(), 48);
    }
}
