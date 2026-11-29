//! Typed configuration loaded from environment variables (doc 08 §5).
//!
//! [`Config::from_env`] reads every variable once at startup. Each binary then
//! calls [`Config::require`] for its own needs; all problems are reported
//! together so a misconfigured deployment fails fast with one clear message.

use std::{collections::HashMap, fmt, net::SocketAddr, str::FromStr};

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use url::Url;

use crate::secret::Secret;

/// Deployment environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformEnv {
    Dev,
    Test,
    Prod,
}

/// Log output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Json,
    Pretty,
}

/// LLM provider identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderId {
    Ollama,
    Anthropic,
}

impl ProviderId {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::Anthropic => "anthropic",
        }
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which binary is asking; decides which variables are mandatory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    Api,
    Worker,
    Gateway,
    /// `platformctl`: only checks what each subcommand needs, so nothing extra.
    Cli,
}

/// Keycloak settings (doc 08 §4: issuer and internal URL are separate).
#[derive(Debug, Clone)]
pub struct KeycloakConfig {
    /// Expected `iss` claim, e.g. `http://localhost:8180/realms/agents`.
    pub issuer: Url,
    /// Base URL used for JWKS, token and Admin API calls, e.g. `http://keycloak:8080`.
    pub internal_url: Url,
    pub realm: String,
    pub api_audience: String,
    pub gateway_audience: String,
    pub provisioner_client_id: String,
    pub provisioner_client_secret: Option<Secret>,
    pub platform_api_client_secret: Option<Secret>,
}

impl KeycloakConfig {
    /// `{internal}/realms/{realm}` — base for OIDC endpoints.
    #[must_use]
    pub fn realm_url(&self) -> String {
        format!(
            "{}/realms/{}",
            self.internal_url.as_str().trim_end_matches('/'),
            self.realm
        )
    }

    /// JWKS endpoint. Never derived from a token's `iss`.
    #[must_use]
    pub fn jwks_url(&self) -> String {
        format!("{}/protocol/openid-connect/certs", self.realm_url())
    }

    #[must_use]
    pub fn token_url(&self) -> String {
        format!("{}/protocol/openid-connect/token", self.realm_url())
    }
}

/// Ollama provider settings (always configured; it is the default provider).
#[derive(Debug, Clone)]
pub struct OllamaConfig {
    pub base_url: Url,
    pub default_model: String,
    /// Empty means every local model is allowed.
    pub allowed_models: Vec<String>,
    pub max_concurrency: u32,
    pub auth_header: Option<Secret>,
    pub cost_per_mtok_input: Option<f64>,
    pub cost_per_mtok_output: Option<f64>,
}

/// Claude provider settings. Present only when `ANTHROPIC_API_KEY` is set.
#[derive(Debug, Clone)]
pub struct AnthropicConfig {
    pub api_key: Secret,
    pub default_model: String,
    pub allowed_models: Vec<String>,
    pub max_concurrency: u32,
}

/// Langfuse settings (doc 06 §7).
#[derive(Debug, Clone)]
pub struct LangfuseConfig {
    pub enabled: bool,
    pub base_url: Url,
    pub public_key: Option<String>,
    pub secret_key: Option<Secret>,
    pub ui_url: Url,
    pub export_batch_size: u32,
    pub export_interval_ms: u64,
    pub outbox_max_attempts: u32,
    /// For trace links in API responses (`{ui}/project/{id}/traces/{trace}`).
    pub project_id: Option<String>,
    /// `langfuse.release` on traces (git SHA in CI builds).
    pub release: String,
}

/// The whole platform configuration.
#[derive(Debug, Clone)]
pub struct Config {
    pub env: PlatformEnv,
    pub log_format: LogFormat,
    pub database_url: Option<Secret>,
    pub redis_url: Option<Secret>,
    pub keycloak: KeycloakConfig,
    /// 32-byte key-encryption key for agent secrets.
    pub agent_secret_kek: Option<Secret>,
    pub agent_secret_kek_id: String,
    pub default_provider: ProviderId,
    pub ollama: OllamaConfig,
    pub anthropic: Option<AnthropicConfig>,
    pub llm_idle_timeout_s: u64,
    pub tool_gateway_url: Url,
    pub tool_http_url_allowlist: Vec<String>,
    pub tool_output_max_bytes: usize,
    pub worker_concurrency: u32,
    pub worker_shutdown_grace_ms: u64,
    pub thread_max_input_tokens: u64,
    pub rate_limit_runs_per_min: u32,
    pub langfuse: LangfuseConfig,
    pub judge_provider: ProviderId,
    pub judge_model: Option<String>,
    pub public_base_url: Url,
    pub enable_swagger_ui: bool,
    /// Serve `/metrics` on the public API port (default: not in prod — scrape the
    /// gateway and worker admin ports, which are internal, or enable behind ingress rules).
    pub api_metrics_enabled: bool,
    pub api_bind: SocketAddr,
    pub gateway_bind: SocketAddr,
    pub worker_admin_bind: SocketAddr,
}

/// All configuration problems found, one per line.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid configuration:\n  - {}", .problems.join("\n  - "))]
pub struct ConfigError {
    pub problems: Vec<String>,
}

/// Reads raw values and records problems instead of stopping at the first.
struct Reader<'a> {
    lookup: &'a dyn Fn(&str) -> Option<String>,
    problems: Vec<String>,
}

impl Reader<'_> {
    fn raw(&self, key: &str) -> Option<String> {
        (self.lookup)(key)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    }

    fn string(&self, key: &str, default: &str) -> String {
        self.raw(key).unwrap_or_else(|| default.to_owned())
    }

    fn secret(&self, key: &str) -> Option<Secret> {
        self.raw(key).map(Secret::new)
    }

    fn parse<T: FromStr>(&mut self, key: &str, default: T) -> T
    where
        T::Err: fmt::Display,
    {
        match self.raw(key) {
            None => default,
            Some(v) => v.parse().unwrap_or_else(|e| {
                self.problems
                    .push(format!("{key}: cannot parse `{v}`: {e}"));
                default
            }),
        }
    }

    fn opt_parse<T: FromStr>(&mut self, key: &str) -> Option<T>
    where
        T::Err: fmt::Display,
    {
        let v = self.raw(key)?;
        match v.parse() {
            Ok(x) => Some(x),
            Err(e) => {
                self.problems
                    .push(format!("{key}: cannot parse `{v}`: {e}"));
                None
            }
        }
    }

    fn url(&mut self, key: &str, default: &str) -> Url {
        let v = self.string(key, default);
        match Url::parse(&v) {
            Ok(u) if matches!(u.scheme(), "http" | "https") => u,
            Ok(_) => {
                self.problems
                    .push(format!("{key}: `{v}` must be an http(s) URL"));
                fallback_url()
            }
            Err(e) => {
                self.problems
                    .push(format!("{key}: `{v}` is not a URL: {e}"));
                fallback_url()
            }
        }
    }

    fn list(&self, key: &str, default: &str) -> Vec<String> {
        self.string(key, default)
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }

    fn bool(&mut self, key: &str, default: bool) -> bool {
        match self.raw(key).map(|v| v.to_ascii_lowercase()) {
            None => default,
            Some(v) if matches!(v.as_str(), "true" | "1" | "yes" | "on") => true,
            Some(v) if matches!(v.as_str(), "false" | "0" | "no" | "off") => false,
            Some(v) => {
                self.problems
                    .push(format!("{key}: `{v}` is not a boolean (true/false)"));
                default
            }
        }
    }

    fn provider(&mut self, key: &str, default: ProviderId) -> ProviderId {
        match self.raw(key).as_deref() {
            None => default,
            Some("ollama") => ProviderId::Ollama,
            Some("anthropic") => ProviderId::Anthropic,
            Some(v) => {
                self.problems.push(format!(
                    "{key}: unknown provider `{v}` (ollama | anthropic)"
                ));
                default
            }
        }
    }
}

fn fallback_url() -> Url {
    // A constant that always parses; only used after a problem was recorded.
    Url::parse("http://invalid.invalid/").unwrap_or_else(|_| unreachable!())
}

/// Why `value` is unacceptable as a production secret, if it is.
fn weak_secret(value: &str) -> Option<&'static str> {
    if value.starts_with("dev-") || value.contains("__GENERATE") || value == "changeme" {
        Some("is a development placeholder")
    } else if value.len() < 16 {
        Some("is shorter than 16 characters")
    } else {
        None
    }
}

impl Config {
    /// Load from the process environment.
    ///
    /// # Errors
    /// Returns every parse/validation problem found.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(&|k| std::env::var(k).ok())
    }

    /// Load from a map (tests).
    ///
    /// # Errors
    /// Returns every parse/validation problem found.
    pub fn from_map(map: &HashMap<String, String>) -> Result<Self, ConfigError> {
        Self::from_lookup(&|k| map.get(k).cloned())
    }

    /// Load using an arbitrary lookup function.
    ///
    /// # Errors
    /// Returns every parse/validation problem found.
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let mut r = Reader {
            lookup,
            problems: Vec::new(),
        };

        let env = match r.string("PLATFORM_ENV", "dev").as_str() {
            "dev" => PlatformEnv::Dev,
            "test" => PlatformEnv::Test,
            "prod" => PlatformEnv::Prod,
            other => {
                r.problems
                    .push(format!("PLATFORM_ENV: `{other}` must be dev, test or prod"));
                PlatformEnv::Dev
            }
        };
        let log_format = match r
            .string(
                "LOG_FORMAT",
                if env == PlatformEnv::Prod {
                    "json"
                } else {
                    "pretty"
                },
            )
            .as_str()
        {
            "json" => LogFormat::Json,
            "pretty" => LogFormat::Pretty,
            other => {
                r.problems
                    .push(format!("LOG_FORMAT: `{other}` must be json or pretty"));
                LogFormat::Pretty
            }
        };

        let keycloak = KeycloakConfig {
            issuer: r.url("KEYCLOAK_ISSUER", "http://localhost:8180/realms/agents"),
            internal_url: r.url("KEYCLOAK_INTERNAL_URL", "http://localhost:8180"),
            realm: r.string("KEYCLOAK_REALM", "agents"),
            api_audience: r.string("KEYCLOAK_API_AUDIENCE", "platform-api"),
            gateway_audience: r.string("KEYCLOAK_GATEWAY_AUDIENCE", "tool-gateway"),
            provisioner_client_id: r
                .string("KEYCLOAK_PROVISIONER_CLIENT_ID", "platform-provisioner"),
            provisioner_client_secret: r.secret("KEYCLOAK_PROVISIONER_CLIENT_SECRET"),
            platform_api_client_secret: r.secret("KEYCLOAK_PLATFORM_API_CLIENT_SECRET"),
        };

        let agent_secret_kek = r.secret("AGENT_SECRET_KEK");
        if let Some(kek) = &agent_secret_kek {
            match BASE64.decode(kek.expose()) {
                Ok(bytes) if bytes.len() == 32 => {}
                Ok(bytes) => r.problems.push(format!(
                    "AGENT_SECRET_KEK: must decode to 32 bytes, got {}",
                    bytes.len()
                )),
                Err(_) => r
                    .problems
                    .push("AGENT_SECRET_KEK: must be standard base64".to_owned()),
            }
        }

        let ollama = OllamaConfig {
            base_url: r.url("OLLAMA_BASE_URL", "http://localhost:11434"),
            default_model: r.string("OLLAMA_DEFAULT_MODEL", "qwen3:8b"),
            allowed_models: r.list("OLLAMA_ALLOWED_MODELS", ""),
            max_concurrency: r.parse("OLLAMA_MAX_CONCURRENCY", 2),
            auth_header: r.secret("OLLAMA_AUTH_HEADER"),
            cost_per_mtok_input: r.opt_parse("OLLAMA_COST_PER_MTOK_INPUT"),
            cost_per_mtok_output: r.opt_parse("OLLAMA_COST_PER_MTOK_OUTPUT"),
        };

        let anthropic = r
            .secret("ANTHROPIC_API_KEY")
            .map(|api_key| AnthropicConfig {
                api_key,
                default_model: r.string("ANTHROPIC_DEFAULT_MODEL", "claude-opus-5-5"),
                allowed_models: r.list(
                    "ANTHROPIC_ALLOWED_MODELS",
                    "claude-opus-5-5,claude-sonnet-5-5,claude-haiku-5-5",
                ),
                max_concurrency: r.parse("ANTHROPIC_MAX_CONCURRENCY", 16),
            });

        let default_provider = r.provider("PLATFORM_DEFAULT_PROVIDER", ProviderId::Ollama);
        let judge_provider = r.provider("JUDGE_PROVIDER", ProviderId::Ollama);

        let langfuse = LangfuseConfig {
            enabled: r.bool("LANGFUSE_ENABLED", true),
            base_url: r.url("LANGFUSE_BASE_URL", "http://localhost:3000"),
            public_key: r.raw("LANGFUSE_PUBLIC_KEY"),
            secret_key: r.secret("LANGFUSE_SECRET_KEY"),
            ui_url: r.url("LANGFUSE_UI_URL", "http://localhost:3000"),
            export_batch_size: r.parse("LANGFUSE_EXPORT_BATCH_SIZE", 256),
            export_interval_ms: r.parse("LANGFUSE_EXPORT_INTERVAL_MS", 5000),
            outbox_max_attempts: r.parse("OUTBOX_MAX_ATTEMPTS", 20),
            project_id: r.raw("LANGFUSE_PROJECT_ID"),
            release: r.string("PLATFORM_RELEASE", env!("CARGO_PKG_VERSION")),
        };

        let config = Config {
            env,
            log_format,
            database_url: r.secret("DATABASE_URL"),
            redis_url: r.secret("REDIS_URL"),
            keycloak,
            agent_secret_kek,
            agent_secret_kek_id: r.string("AGENT_SECRET_KEK_ID", "k1"),
            default_provider,
            ollama,
            anthropic,
            llm_idle_timeout_s: r.parse("LLM_IDLE_TIMEOUT_S", 120),
            tool_gateway_url: r.url("TOOL_GATEWAY_URL", "http://localhost:8081"),
            tool_http_url_allowlist: r.list("TOOL_HTTP_URL_ALLOWLIST", ""),
            tool_output_max_bytes: r.parse("TOOL_OUTPUT_MAX_BYTES", 102_400),
            worker_concurrency: r.parse("WORKER_CONCURRENCY", 8),
            worker_shutdown_grace_ms: r.parse("WORKER_SHUTDOWN_GRACE_MS", 30_000),
            thread_max_input_tokens: r.parse("THREAD_MAX_INPUT_TOKENS", 400_000),
            rate_limit_runs_per_min: r.parse("RATE_LIMIT_RUNS_PER_MIN", 60),
            langfuse,
            judge_provider,
            judge_model: r.raw("JUDGE_MODEL"),
            public_base_url: r.url("PUBLIC_BASE_URL", "http://localhost:8080"),
            enable_swagger_ui: r.bool("ENABLE_SWAGGER_UI", env != PlatformEnv::Prod),
            api_metrics_enabled: r.bool("API_METRICS_ENABLED", env != PlatformEnv::Prod),
            api_bind: r.parse("API_BIND", SocketAddr::from(([0, 0, 0, 0], 8080))),
            gateway_bind: r.parse("GATEWAY_BIND", SocketAddr::from(([0, 0, 0, 0], 8081))),
            worker_admin_bind: r.parse("WORKER_ADMIN_BIND", SocketAddr::from(([0, 0, 0, 0], 8082))),
        };

        r.problems.extend(config.cross_field_problems());
        if r.problems.is_empty() {
            Ok(config)
        } else {
            Err(ConfigError {
                problems: r.problems,
            })
        }
    }

    fn cross_field_problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if self.default_provider == ProviderId::Anthropic && self.anthropic.is_none() {
            p.push(
                "PLATFORM_DEFAULT_PROVIDER=anthropic requires ANTHROPIC_API_KEY (Claude is optional; use ollama)"
                    .to_owned(),
            );
        }
        if self.judge_provider == ProviderId::Anthropic && self.anthropic.is_none() {
            p.push("JUDGE_PROVIDER=anthropic requires ANTHROPIC_API_KEY".to_owned());
        }
        if !self.ollama.allowed_models.is_empty()
            && !self
                .ollama
                .allowed_models
                .contains(&self.ollama.default_model)
        {
            p.push(format!(
                "OLLAMA_DEFAULT_MODEL `{}` is not in OLLAMA_ALLOWED_MODELS",
                self.ollama.default_model
            ));
        }
        if let Some(a) = &self.anthropic
            && !a.allowed_models.is_empty()
            && !a.allowed_models.contains(&a.default_model)
        {
            p.push(format!(
                "ANTHROPIC_DEFAULT_MODEL `{}` is not in ANTHROPIC_ALLOWED_MODELS",
                a.default_model
            ));
        }
        if self.ollama.max_concurrency == 0 || self.worker_concurrency == 0 {
            p.push("OLLAMA_MAX_CONCURRENCY and WORKER_CONCURRENCY must be at least 1".to_owned());
        }
        if self.env == PlatformEnv::Prod {
            p.extend(self.prod_problems());
        }
        p
    }

    /// Production guard rails (doc 07 §4, M9): no dev placeholders or weak secrets,
    /// TLS on public URLs, no developer conveniences.
    fn prod_problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if self.enable_swagger_ui {
            p.push("ENABLE_SWAGGER_UI must be false in prod".to_owned());
        }
        let secrets: [(&str, Option<&Secret>); 4] = [
            (
                "KEYCLOAK_PROVISIONER_CLIENT_SECRET",
                self.keycloak.provisioner_client_secret.as_ref(),
            ),
            (
                "KEYCLOAK_PLATFORM_API_CLIENT_SECRET",
                self.keycloak.platform_api_client_secret.as_ref(),
            ),
            ("LANGFUSE_SECRET_KEY", self.langfuse.secret_key.as_ref()),
            ("OLLAMA_AUTH_HEADER", self.ollama.auth_header.as_ref()),
        ];
        for (key, value) in secrets {
            if let Some(reason) = value.and_then(|v| weak_secret(v.expose())) {
                p.push(format!("{key} {reason} (PLATFORM_ENV=prod)"));
            }
        }
        for (key, url) in [
            ("DATABASE_URL", self.database_url.as_ref()),
            ("REDIS_URL", self.redis_url.as_ref()),
        ] {
            let pw = url
                .and_then(|u| Url::parse(u.expose()).ok())
                .and_then(|u| u.password().map(str::to_owned));
            if let Some(reason) = pw.as_deref().and_then(weak_secret) {
                p.push(format!("{key}: password {reason} (PLATFORM_ENV=prod)"));
            }
        }
        if let Some(kek) = &self.agent_secret_kek
            && let Ok(bytes) = BASE64.decode(kek.expose())
            && bytes.windows(2).all(|w| w[0] == w[1])
        {
            p.push("AGENT_SECRET_KEK is a constant byte pattern (PLATFORM_ENV=prod)".to_owned());
        }
        for (key, url) in [
            ("KEYCLOAK_ISSUER", &self.keycloak.issuer),
            ("PUBLIC_BASE_URL", &self.public_base_url),
        ] {
            if url.scheme() != "https" {
                p.push(format!("{key} must use https in prod"));
            }
        }
        p
    }

    /// Check that everything `service` needs is present.
    ///
    /// # Errors
    /// Lists every missing variable.
    pub fn require(&self, service: Service) -> Result<(), ConfigError> {
        let mut missing = Vec::new();
        let mut need = |present: bool, key: &str| {
            if !present {
                missing.push(format!("{key} is required for {service:?}"));
            }
        };
        match service {
            Service::Api => {
                need(self.database_url.is_some(), "DATABASE_URL");
                need(self.redis_url.is_some(), "REDIS_URL");
                need(self.agent_secret_kek.is_some(), "AGENT_SECRET_KEK");
                need(
                    self.keycloak.provisioner_client_secret.is_some(),
                    "KEYCLOAK_PROVISIONER_CLIENT_SECRET",
                );
            }
            Service::Worker => {
                need(self.database_url.is_some(), "DATABASE_URL");
                need(self.redis_url.is_some(), "REDIS_URL");
                need(self.agent_secret_kek.is_some(), "AGENT_SECRET_KEK");
            }
            Service::Gateway => {
                need(self.database_url.is_some(), "DATABASE_URL");
                need(self.redis_url.is_some(), "REDIS_URL");
            }
            Service::Cli => {}
        }
        if matches!(service, Service::Api | Service::Worker) && self.langfuse.enabled {
            need(self.langfuse.public_key.is_some(), "LANGFUSE_PUBLIC_KEY");
            need(self.langfuse.secret_key.is_some(), "LANGFUSE_SECRET_KEY");
        }
        if missing.is_empty() {
            Ok(())
        } else {
            Err(ConfigError { problems: missing })
        }
    }

    /// Providers usable in this deployment, default first.
    #[must_use]
    pub fn enabled_providers(&self) -> Vec<ProviderId> {
        let mut v = vec![ProviderId::Ollama];
        if self.anthropic.is_some() {
            v.push(ProviderId::Anthropic);
        }
        v.sort_by_key(|p| *p != self.default_provider);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    const KEK: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    #[test]
    fn defaults_are_ollama_first_and_valid() {
        let cfg = Config::from_map(&map(&[])).unwrap();
        assert_eq!(cfg.env, PlatformEnv::Dev);
        assert_eq!(cfg.default_provider, ProviderId::Ollama);
        assert_eq!(cfg.ollama.default_model, "qwen3:8b");
        assert_eq!(cfg.ollama.base_url.as_str(), "http://localhost:11434/");
        assert!(cfg.anthropic.is_none(), "Claude must be off without a key");
        assert_eq!(cfg.enabled_providers(), vec![ProviderId::Ollama]);
        assert_eq!(cfg.judge_provider, ProviderId::Ollama);
        assert!(cfg.enable_swagger_ui);
        assert_eq!(cfg.api_bind.port(), 8080);
    }

    #[test]
    fn anthropic_enabled_only_with_key() {
        let cfg = Config::from_map(&map(&[("ANTHROPIC_API_KEY", "sk-test")])).unwrap();
        let a = cfg.anthropic.as_ref().unwrap();
        assert_eq!(a.default_model, "claude-opus-5-5");
        assert_eq!(a.api_key.expose(), "sk-test");
        assert_eq!(
            cfg.enabled_providers(),
            vec![ProviderId::Ollama, ProviderId::Anthropic]
        );
    }

    #[test]
    fn default_provider_anthropic_without_key_is_rejected() {
        let err =
            Config::from_map(&map(&[("PLATFORM_DEFAULT_PROVIDER", "anthropic")])).unwrap_err();
        assert!(err.problems[0].contains("requires ANTHROPIC_API_KEY"));
    }

    #[test]
    fn default_provider_order() {
        let cfg = Config::from_map(&map(&[
            ("ANTHROPIC_API_KEY", "k"),
            ("PLATFORM_DEFAULT_PROVIDER", "anthropic"),
        ]))
        .unwrap();
        assert_eq!(
            cfg.enabled_providers(),
            vec![ProviderId::Anthropic, ProviderId::Ollama]
        );
    }

    #[test]
    fn collects_all_problems_at_once() {
        let err = Config::from_map(&map(&[
            ("PLATFORM_ENV", "staging"),
            ("WORKER_CONCURRENCY", "lots"),
            ("OLLAMA_BASE_URL", "not a url"),
            ("LANGFUSE_ENABLED", "maybe"),
            ("PLATFORM_DEFAULT_PROVIDER", "openai"),
        ]))
        .unwrap_err();
        assert_eq!(err.problems.len(), 5, "{err}");
        let text = err.to_string();
        assert!(text.contains("PLATFORM_ENV"));
        assert!(text.contains("WORKER_CONCURRENCY"));
        assert!(text.contains("OLLAMA_BASE_URL"));
        assert!(text.contains("LANGFUSE_ENABLED"));
        assert!(text.contains("unknown provider `openai`"));
    }

    #[test]
    fn kek_must_be_32_bytes_base64() {
        assert!(Config::from_map(&map(&[("AGENT_SECRET_KEK", KEK)])).is_ok());
        let short = Config::from_map(&map(&[("AGENT_SECRET_KEK", "AAAA")])).unwrap_err();
        assert!(short.problems[0].contains("32 bytes"));
        let junk = Config::from_map(&map(&[("AGENT_SECRET_KEK", "!!!")])).unwrap_err();
        assert!(junk.problems[0].contains("base64"));
    }

    #[test]
    fn default_model_must_be_allowlisted() {
        let err = Config::from_map(&map(&[(
            "OLLAMA_ALLOWED_MODELS",
            "llama3.1:8b, gpt-oss:20b",
        )]))
        .unwrap_err();
        assert!(err.problems[0].contains("not in OLLAMA_ALLOWED_MODELS"));
        let ok =
            Config::from_map(&map(&[("OLLAMA_ALLOWED_MODELS", "qwen3:8b, gpt-oss:20b")])).unwrap();
        assert_eq!(ok.ollama.allowed_models, vec!["qwen3:8b", "gpt-oss:20b"]);
    }

    #[test]
    fn require_lists_missing_vars_per_service() {
        let cfg = Config::from_map(&map(&[])).unwrap();
        let err = cfg.require(Service::Api).unwrap_err();
        let text = err.to_string();
        for key in [
            "DATABASE_URL",
            "REDIS_URL",
            "AGENT_SECRET_KEK",
            "KEYCLOAK_PROVISIONER_CLIENT_SECRET",
            "LANGFUSE_PUBLIC_KEY",
        ] {
            assert!(text.contains(key), "missing {key} in {text}");
        }
        assert!(cfg.require(Service::Cli).is_ok());

        let gw = Config::from_map(&map(&[
            ("DATABASE_URL", "postgres://x"),
            ("REDIS_URL", "redis://x"),
        ]))
        .unwrap();
        assert!(gw.require(Service::Gateway).is_ok());
    }

    #[test]
    fn langfuse_keys_not_required_when_disabled() {
        let cfg = Config::from_map(&map(&[
            ("DATABASE_URL", "postgres://x"),
            ("REDIS_URL", "redis://x"),
            ("AGENT_SECRET_KEK", KEK),
            ("LANGFUSE_ENABLED", "false"),
        ]))
        .unwrap();
        assert!(cfg.require(Service::Worker).is_ok());
    }

    const PROD_URLS: [(&str, &str); 3] = [
        ("PLATFORM_ENV", "prod"),
        ("KEYCLOAK_ISSUER", "https://id.example.com/realms/agents"),
        ("PUBLIC_BASE_URL", "https://agents.example.com"),
    ];

    fn prod(extra: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let mut all = PROD_URLS.to_vec();
        all.extend_from_slice(extra);
        Config::from_map(&map(&all))
    }

    #[test]
    fn prod_defaults_and_swagger_rule() {
        let cfg = prod(&[]).unwrap();
        assert_eq!(cfg.log_format, LogFormat::Json);
        assert!(!cfg.enable_swagger_ui);
        let err = prod(&[("ENABLE_SWAGGER_UI", "true")]).unwrap_err();
        assert!(
            err.problems.iter().any(|p| p.contains("ENABLE_SWAGGER_UI")),
            "{err}"
        );
    }

    #[test]
    fn prod_rejects_plain_http_public_urls() {
        let err = Config::from_map(&map(&[("PLATFORM_ENV", "prod")])).unwrap_err();
        assert!(
            err.problems
                .iter()
                .any(|p| p.contains("KEYCLOAK_ISSUER must use https"))
        );
        assert!(
            err.problems
                .iter()
                .any(|p| p.contains("PUBLIC_BASE_URL must use https"))
        );
        // dev keeps working on localhost.
        assert!(Config::from_map(&map(&[])).is_ok());
    }

    #[test]
    fn prod_rejects_dev_and_weak_secrets_without_echoing_them() {
        let err = prod(&[
            (
                "KEYCLOAK_PROVISIONER_CLIENT_SECRET",
                "dev-provisioner-secret",
            ),
            ("KEYCLOAK_PLATFORM_API_CLIENT_SECRET", "short"),
            (
                "DATABASE_URL",
                "postgres://app:dev-db-password-xyz@db/platform",
            ),
            ("AGENT_SECRET_KEK", KEK),
        ])
        .unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("KEYCLOAK_PROVISIONER_CLIENT_SECRET is a development placeholder"),
            "{text}"
        );
        assert!(
            text.contains("KEYCLOAK_PLATFORM_API_CLIENT_SECRET is shorter than 16"),
            "{text}"
        );
        assert!(
            text.contains("DATABASE_URL: password is a development placeholder"),
            "{text}"
        );
        assert!(!text.contains("dev-provisioner-secret") && !text.contains("dev-db-password"));
        // The same values are fine outside prod.
        assert!(
            Config::from_map(&map(&[
                (
                    "KEYCLOAK_PROVISIONER_CLIENT_SECRET",
                    "dev-provisioner-secret"
                ),
                (
                    "DATABASE_URL",
                    "postgres://app:dev-db-password-xyz@db/platform"
                ),
            ]))
            .is_ok()
        );
        // Strong values pass in prod.
        assert!(
            prod(&[
                ("KEYCLOAK_PROVISIONER_CLIENT_SECRET", "q8V3n2Lr7Xc9Tz1Bw5Mk"),
                (
                    "DATABASE_URL",
                    "postgres://app:Zt4pQ9wL2vR8xN6c@db/platform"
                ),
            ])
            .is_ok()
        );
    }

    #[test]
    fn keycloak_urls_use_internal_base_not_issuer() {
        let cfg = Config::from_map(&map(&[
            ("KEYCLOAK_ISSUER", "http://localhost:8180/realms/agents"),
            ("KEYCLOAK_INTERNAL_URL", "http://keycloak:8080/"),
        ]))
        .unwrap();
        assert_eq!(
            cfg.keycloak.jwks_url(),
            "http://keycloak:8080/realms/agents/protocol/openid-connect/certs"
        );
        assert_eq!(
            cfg.keycloak.token_url(),
            "http://keycloak:8080/realms/agents/protocol/openid-connect/token"
        );
    }

    #[test]
    fn secrets_do_not_appear_in_debug_output() {
        let cfg = Config::from_map(&map(&[
            ("ANTHROPIC_API_KEY", "sk-ant-very-secret"),
            ("DATABASE_URL", "postgres://u:pw-secret@h/db"),
            ("LANGFUSE_SECRET_KEY", "sk-lf-secret"),
        ]))
        .unwrap();
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("very-secret"));
        assert!(!dbg.contains("pw-secret"));
        assert!(!dbg.contains("sk-lf-secret"));
    }

    #[test]
    fn blank_values_count_as_unset() {
        let cfg = Config::from_map(&map(&[("ANTHROPIC_API_KEY", "  ")])).unwrap();
        assert!(cfg.anthropic.is_none());
    }
}
