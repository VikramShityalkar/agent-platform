//! LLM provider layer: the canonical conversation model and `LlmProvider` trait
//! ([`types`]), the `FakeProvider` for tests ([`testing`]), and the provider
//! registry used for model validation and `GET /v1/providers` (below). Adapters
//! live in `llm-ollama` (M4) and `llm-anthropic` (M7).
//!
//! Ollama facts verified against Ollama 0.40 (M0): `/api/tags` returns per-model
//! `capabilities` and `details.context_length`; older servers need `/api/show`.

pub mod testing;
pub mod types;

pub use types::*;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use platform_core::{
    config::{AnthropicConfig, Config, OllamaConfig, ProviderId},
    dto::{Provider, ProviderModel},
};
use serde::Deserialize;
use tokio::sync::Mutex;

/// How long a provider listing is cached (doc 04 §9: "Cached 30 s").
pub const CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelError {
    /// Provider not configured (Claude without key) or unreachable (Ollama down).
    #[error("{0}")]
    ProviderUnavailable(String),
    /// Model missing, not allowlisted, or lacking a needed capability. Includes a hint.
    #[error("{0}")]
    ModelNotAvailable(String),
}

#[derive(Deserialize)]
struct Tags {
    models: Vec<TagModel>,
}

#[derive(Deserialize)]
struct TagModel {
    name: String,
    #[serde(default)]
    details: TagDetails,
    #[serde(default)]
    capabilities: Option<Vec<String>>,
}

#[derive(Deserialize, Default)]
struct TagDetails {
    #[serde(default)]
    context_length: Option<u64>,
}

#[derive(Deserialize)]
struct Show {
    #[serde(default)]
    capabilities: Vec<String>,
}

/// Map Ollama capability names to the platform's (doc 04 §3 `Provider.models`).
fn map_ollama_caps(raw: &[String]) -> Vec<String> {
    let mut caps = Vec::new();
    for c in raw {
        match c.as_str() {
            "tools" => caps.push("tools"),
            "vision" => caps.push("vision"),
            "thinking" => caps.push("reasoning"),
            _ => {}
        }
    }
    // Ollama's `format` parameter gives structured output for any chat model.
    caps.push("structured_output");
    caps.sort_unstable();
    caps.dedup();
    caps.into_iter().map(str::to_owned).collect()
}

struct Cached {
    at: Instant,
    providers: Vec<Provider>,
}

/// Lists providers/models and validates `(provider, model)` pairs.
pub struct ProviderRegistry {
    http: reqwest::Client,
    default_provider: ProviderId,
    ollama: OllamaConfig,
    anthropic: Option<AnthropicConfig>,
    cache: Arc<Mutex<Option<Cached>>>,
}

impl ProviderRegistry {
    #[must_use]
    pub fn new(http: reqwest::Client, config: &Config) -> Self {
        Self {
            http,
            default_provider: config.default_provider,
            ollama: config.ollama.clone(),
            anthropic: config.anthropic.clone(),
            cache: Arc::new(Mutex::new(None)),
        }
    }

    fn ollama_url(&self, path: &str) -> String {
        format!(
            "{}{path}",
            self.ollama.base_url.as_str().trim_end_matches('/')
        )
    }

    fn with_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.ollama.auth_header {
            Some(h) => req.header(reqwest::header::AUTHORIZATION, h.expose()),
            None => req,
        }
    }

    async fn ollama_models(&self) -> Result<Vec<ProviderModel>, String> {
        let res = self
            .with_auth(self.http.get(self.ollama_url("/api/tags")))
            .send()
            .await
            .map_err(|_| format!("Ollama unreachable at {}", self.ollama.base_url))?;
        if !res.status().is_success() {
            return Err(format!("Ollama /api/tags returned {}", res.status()));
        }
        let tags: Tags = res
            .json()
            .await
            .map_err(|_| "unexpected /api/tags response".to_owned())?;
        let mut out = Vec::new();
        for m in tags.models {
            let raw = match m.capabilities {
                Some(c) => c,
                None => self.show_capabilities(&m.name).await.unwrap_or_default(),
            };
            let allowed = self.ollama.allowed_models.is_empty()
                || self.ollama.allowed_models.contains(&m.name);
            if allowed {
                out.push(ProviderModel {
                    name: m.name,
                    capabilities: map_ollama_caps(&raw),
                    context_window: m.details.context_length,
                    local: true,
                });
            }
        }
        Ok(out)
    }

    async fn show_capabilities(&self, model: &str) -> Result<Vec<String>, String> {
        let res = self
            .with_auth(self.http.post(self.ollama_url("/api/show")))
            .json(&serde_json::json!({ "model": model }))
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let show: Show = res.json().await.map_err(|e| e.to_string())?;
        Ok(show.capabilities)
    }

    fn anthropic_models(a: &AnthropicConfig) -> Vec<ProviderModel> {
        a.allowed_models
            .iter()
            .map(|name| ProviderModel {
                name: name.clone(),
                capabilities: ["reasoning", "structured_output", "tools", "vision"]
                    .map(str::to_owned)
                    .to_vec(),
                context_window: None,
                local: false,
            })
            .collect()
    }

    /// All providers, health and models (cached 30 s).
    pub async fn providers(&self) -> Vec<Provider> {
        let mut cache = self.cache.lock().await;
        if let Some(c) = cache.as_ref()
            && c.at.elapsed() < CACHE_TTL
        {
            return c.providers.clone();
        }
        let (health, models) = match self.ollama_models().await {
            Ok(m) => ("ok", m),
            Err(e) => {
                tracing::warn!(error = %e, "ollama listing failed");
                ("unreachable", Vec::new())
            }
        };
        let mut providers = vec![Provider {
            id: "ollama".into(),
            enabled: true,
            is_default: self.default_provider == ProviderId::Ollama,
            health: health.into(),
            default_model: self.ollama.default_model.clone(),
            models,
        }];
        providers.push(match &self.anthropic {
            Some(a) => Provider {
                id: "anthropic".into(),
                enabled: true,
                is_default: self.default_provider == ProviderId::Anthropic,
                // M2 performs no Claude API call; "ok" means configured.
                health: "ok".into(),
                default_model: a.default_model.clone(),
                models: Self::anthropic_models(a),
            },
            None => Provider {
                id: "anthropic".into(),
                enabled: false,
                is_default: false,
                health: "unreachable".into(),
                default_model: String::new(),
                models: Vec::new(),
            },
        });
        *cache = Some(Cached {
            at: Instant::now(),
            providers: providers.clone(),
        });
        providers
    }

    /// Drop the cached listing (e.g. after `models pull`).
    pub async fn invalidate(&self) {
        *self.cache.lock().await = None;
    }

    /// Validate a model for an agent version (doc 03 §1).
    ///
    /// # Errors
    /// [`ModelError::ProviderUnavailable`] or [`ModelError::ModelNotAvailable`] with a hint.
    pub async fn check_model(
        &self,
        provider: ProviderId,
        name: &str,
        needs_tools: bool,
    ) -> Result<ProviderModel, ModelError> {
        match provider {
            ProviderId::Anthropic => {
                let a = self.anthropic.as_ref().ok_or_else(|| {
                    ModelError::ProviderUnavailable(
                        "provider `anthropic` is not enabled (set ANTHROPIC_API_KEY); use `ollama`"
                            .into(),
                    )
                })?;
                Self::anthropic_models(a)
                    .into_iter()
                    .find(|m| m.name == name)
                    .ok_or_else(|| {
                        ModelError::ModelNotAvailable(format!(
                            "model `{name}` is not in ANTHROPIC_ALLOWED_MODELS ({})",
                            a.allowed_models.join(", ")
                        ))
                    })
            }
            ProviderId::Ollama => {
                let providers = self.providers().await;
                let ollama = providers.iter().find(|p| p.id == "ollama");
                if ollama.is_some_and(|p| p.health != "ok") {
                    self.invalidate().await;
                    return Err(ModelError::ProviderUnavailable(format!(
                        "Ollama is unreachable at {}",
                        self.ollama.base_url
                    )));
                }
                if !self.ollama.allowed_models.is_empty()
                    && !self.ollama.allowed_models.iter().any(|m| m == name)
                {
                    return Err(ModelError::ModelNotAvailable(format!(
                        "model `{name}` is not in OLLAMA_ALLOWED_MODELS"
                    )));
                }
                let model = ollama
                    .and_then(|p| p.models.iter().find(|m| m.name == name || m.name == format!("{name}:latest")))
                    .cloned()
                    .ok_or_else(|| {
                        ModelError::ModelNotAvailable(format!(
                            "model `{name}` is not pulled in Ollama; run `platformctl models pull {name}`"
                        ))
                    })?;
                if needs_tools && !model.capabilities.iter().any(|c| c == "tools") {
                    return Err(ModelError::ModelNotAvailable(format!(
                        "model `{name}` does not support tool calling; pick a tool-capable model"
                    )));
                }
                Ok(model)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    fn config(ollama: &str, extra: &[(&str, &str)]) -> Config {
        let mut pairs: Vec<(String, String)> = vec![("OLLAMA_BASE_URL".into(), ollama.into())];
        pairs.extend(extra.iter().map(|(k, v)| ((*k).into(), (*v).into())));
        Config::from_lookup(&|k| pairs.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone()))
            .unwrap()
    }

    async fn ollama() -> MockServer {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "models": [
                { "name": "qwen3:8b", "details": { "context_length": 40960 }, "capabilities": ["completion", "tools", "thinking"] },
                { "name": "gemma:2b", "details": {}, "capabilities": ["completion"] },
                { "name": "old:1b", "details": {} }
            ] })))
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/show"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "capabilities": ["completion", "tools"] })),
            )
            .mount(&s)
            .await;
        s
    }

    #[tokio::test]
    async fn lists_ollama_models_with_capabilities() {
        let s = ollama().await;
        let r = ProviderRegistry::new(reqwest::Client::new(), &config(&s.uri(), &[]));
        let p = r.providers().await;
        assert_eq!(p[0].id, "ollama");
        assert!(p[0].is_default);
        assert_eq!(p[0].health, "ok");
        assert_eq!(
            p[0].models[0].capabilities,
            ["reasoning", "structured_output", "tools"]
        );
        assert_eq!(p[0].models[0].context_window, Some(40960));
        // Falls back to /api/show for servers without `capabilities`.
        assert!(p[0].models[2].capabilities.contains(&"tools".to_owned()));
        assert_eq!(p[1].id, "anthropic");
        assert!(!p[1].enabled);
    }

    #[tokio::test]
    async fn check_model_rules() {
        let s = ollama().await;
        let r = ProviderRegistry::new(reqwest::Client::new(), &config(&s.uri(), &[]));
        assert!(
            r.check_model(ProviderId::Ollama, "qwen3:8b", true)
                .await
                .is_ok()
        );
        let e = r
            .check_model(ProviderId::Ollama, "llama9:70b", false)
            .await
            .unwrap_err();
        assert!(
            matches!(e, ModelError::ModelNotAvailable(ref m) if m.contains("platformctl models pull llama9:70b"))
        );
        let e = r
            .check_model(ProviderId::Ollama, "gemma:2b", true)
            .await
            .unwrap_err();
        assert!(matches!(e, ModelError::ModelNotAvailable(ref m) if m.contains("tool calling")));
        assert!(
            r.check_model(ProviderId::Ollama, "gemma:2b", false)
                .await
                .is_ok()
        );
        let e = r
            .check_model(ProviderId::Anthropic, "claude-opus-5-5", true)
            .await
            .unwrap_err();
        assert!(matches!(e, ModelError::ProviderUnavailable(_)));
    }

    #[tokio::test]
    async fn anthropic_allowlist_when_key_set() {
        let s = ollama().await;
        let r = ProviderRegistry::new(
            reqwest::Client::new(),
            &config(&s.uri(), &[("ANTHROPIC_API_KEY", "k")]),
        );
        assert!(
            r.check_model(ProviderId::Anthropic, "claude-opus-5-5", true)
                .await
                .is_ok()
        );
        let e = r
            .check_model(ProviderId::Anthropic, "claude-3-opus", true)
            .await
            .unwrap_err();
        assert!(matches!(e, ModelError::ModelNotAvailable(_)));
        assert!(r.providers().await[1].enabled);
    }

    #[tokio::test]
    async fn ollama_down_is_provider_unavailable() {
        let r = ProviderRegistry::new(reqwest::Client::new(), &config("http://127.0.0.1:1", &[]));
        let e = r
            .check_model(ProviderId::Ollama, "qwen3:8b", false)
            .await
            .unwrap_err();
        assert!(matches!(e, ModelError::ProviderUnavailable(_)));
        assert_eq!(r.providers().await[0].health, "unreachable");
    }

    #[tokio::test]
    async fn allowlist_filters_models() {
        let s = ollama().await;
        let r = ProviderRegistry::new(
            reqwest::Client::new(),
            &config(
                &s.uri(),
                &[
                    ("OLLAMA_ALLOWED_MODELS", "qwen3:8b"),
                    ("OLLAMA_DEFAULT_MODEL", "qwen3:8b"),
                ],
            ),
        );
        assert_eq!(r.providers().await[0].models.len(), 1);
        assert!(matches!(
            r.check_model(ProviderId::Ollama, "gemma:2b", false).await,
            Err(ModelError::ModelNotAvailable(_))
        ));
    }
}
