//! `platform-api` router and handlers (doc 04). Split from `main.rs` so
//! integration tests can build the real router.

pub mod agents;
pub mod datasets;
pub mod evaluations;
pub mod extract;
pub mod identity;
pub mod me;
pub mod providers;
pub mod reconcile;
pub mod runs;
pub mod sse;
pub mod tools;
pub mod validate;
pub mod versions;

use std::sync::Arc;

use axum::{
    Router,
    extract::FromRef,
    routing::{get, post},
};
use keycloak_admin::provisioner::Provisioner;
use platform_auth::{Verifier, token_client::AgentTokenClient, token_exchange::TokenExchanger};
use platform_core::{
    ApiError, ErrorCode,
    agent_config::ModelDefaults,
    crypto::SecretBox,
    health::{self, Readiness},
    server,
};
use platform_db::DbError;
use platform_llm::ProviderRegistry;
use sqlx::PgPool;

/// Shared state for `/v1` handlers.
#[derive(Clone)]
pub struct AppState {
    pub verifier: Arc<Verifier>,
    pub pool: PgPool,
    pub provisioner: Provisioner,
    pub registry: Arc<ProviderRegistry>,
    pub secrets: SecretBox,
    pub tokens: Arc<AgentTokenClient>,
    pub model_defaults: ModelDefaults,
    /// Redis for `agent-status` publishes (gateway cache bust). Best effort.
    pub events: Option<redis::Client>,
    pub tool_http_url_allowlist: Vec<String>,
    /// Plain HTTP for tool URLs only in dev (doc 03 §6.3).
    pub allow_http_tools: bool,
    pub rate_limit_runs_per_min: u32,
    pub langfuse_ui_url: String,
    pub langfuse_project_id: Option<String>,
    /// Serve `/metrics` (`API_METRICS_ENABLED`; off in prod by default).
    pub metrics_enabled: bool,
    /// Langfuse REST (datasets; doc 06 §5). `None` when Langfuse is disabled.
    pub langfuse: Option<platform_observability::LangfuseApi>,
    /// Delegated runs (doc 02 §7, M8). `None` without `KEYCLOAK_PLATFORM_API_CLIENT_SECRET`.
    pub exchanger: Option<Arc<TokenExchanger>>,
    /// Audience of delegated tokens (`tool-gateway`).
    pub gateway_audience: String,
    /// Keycloak system clients watched by the FGAP fallback alert (`reconcile`).
    pub system_clients: Vec<String>,
}

impl AppState {
    /// Tell the gateway to drop its cached status for `agent_id` (doc 03 §6.2 check 3).
    /// Failure is logged: the gateway's 30 s TTL still bounds staleness.
    pub async fn publish_agent_status(&self, agent_id: &str) {
        let Some(client) = &self.events else { return };
        let send = async {
            let mut con = client.get_multiplexed_async_connection().await?;
            redis::cmd("PUBLISH")
                .arg("agent-status")
                .arg(agent_id)
                .query_async::<i64>(&mut con)
                .await
        };
        match tokio::time::timeout(std::time::Duration::from_secs(2), send).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!(%agent_id, error = %e, "agent-status publish failed"),
            Err(_) => tracing::warn!(%agent_id, "agent-status publish timed out"),
        }
    }
}

impl FromRef<AppState> for Arc<Verifier> {
    fn from_ref(state: &AppState) -> Self {
        state.verifier.clone()
    }
}

impl AppState {
    /// Wire the shared services from configuration. Nothing here does I/O.
    ///
    /// # Errors
    /// Missing or invalid KEK / provisioner secret.
    pub fn build(
        config: &platform_core::config::Config,
        http: reqwest::Client,
        pool: PgPool,
        verifier: Arc<Verifier>,
    ) -> Result<Self, String> {
        let kek = config
            .agent_secret_kek
            .as_ref()
            .ok_or("AGENT_SECRET_KEK is not set")?;
        let secrets =
            SecretBox::new(&config.agent_secret_kek_id, kek).map_err(|e| e.to_string())?;
        let provisioner_secret = config
            .keycloak
            .provisioner_client_secret
            .clone()
            .ok_or("KEYCLOAK_PROVISIONER_CLIENT_SECRET is not set")?;
        let kc = keycloak_admin::KeycloakAdmin::new(
            http.clone(),
            config.keycloak.internal_url.as_str(),
            &config.keycloak.realm,
            keycloak_admin::AdminAuth::ClientCredentials {
                client_id: config.keycloak.provisioner_client_id.clone(),
                secret: provisioner_secret,
            },
        );
        Ok(Self {
            verifier,
            pool,
            provisioner: Provisioner::new(kc)
                .with_delegation_requester(config.keycloak.api_audience.clone()),
            registry: Arc::new(ProviderRegistry::new(http.clone(), config)),
            secrets,
            exchanger: config.keycloak.platform_api_client_secret.clone().map(|s| {
                Arc::new(TokenExchanger::new(
                    http.clone(),
                    config.keycloak.token_url(),
                    config.keycloak.api_audience.clone(),
                    s,
                ))
            }),
            gateway_audience: config.keycloak.gateway_audience.clone(),
            system_clients: vec![
                config.keycloak.api_audience.clone(),
                config.keycloak.gateway_audience.clone(),
                config.keycloak.provisioner_client_id.clone(),
            ],
            tokens: Arc::new(AgentTokenClient::new(http, config.keycloak.token_url())),
            model_defaults: ModelDefaults {
                default_provider: config.default_provider,
                ollama_default_model: config.ollama.default_model.clone(),
                anthropic_default_model: config
                    .anthropic
                    .as_ref()
                    .map_or_else(|| "claude-opus-5-5".to_owned(), |a| a.default_model.clone()),
            },
            events: config
                .redis_url
                .as_ref()
                .and_then(|u| redis::Client::open(u.expose()).ok()),
            tool_http_url_allowlist: config.tool_http_url_allowlist.clone(),
            allow_http_tools: config.env == platform_core::config::PlatformEnv::Dev,
            rate_limit_runs_per_min: config.rate_limit_runs_per_min,
            langfuse_ui_url: config.langfuse.ui_url.as_str().to_owned(),
            langfuse_project_id: config.langfuse.project_id.clone(),
            metrics_enabled: config.api_metrics_enabled,
            langfuse: match (&config.langfuse.public_key, &config.langfuse.secret_key) {
                (Some(pk), Some(sk)) if config.langfuse.enabled => Some(
                    platform_observability::LangfuseApi::new(
                        &platform_observability::LangfuseApiConfig {
                            base_url: config.langfuse.base_url.as_str().to_owned(),
                            public_key: pk.clone(),
                            secret_key: sk.clone(),
                            timeout: std::time::Duration::from_secs(15),
                        },
                    )
                    .map_err(|e| e.to_string())?,
                ),
                _ => None,
            },
        })
    }
}

/// The full router: health endpoints (no auth) + `/v1` (bearer auth).
pub fn app(readiness: Readiness, state: AppState) -> Router {
    let v1 = Router::new()
        .route("/me", get(me::get_me))
        .route("/agents", post(agents::create).get(agents::list))
        .route(
            "/agents/{agent_id}",
            get(agents::get_one)
                .patch(agents::patch)
                .delete(agents::archive),
        )
        .route(
            "/agents/{agent_id}/versions",
            post(versions::create).get(versions::list),
        )
        .route(
            "/agents/{agent_id}/versions/{version}",
            get(versions::get_one),
        )
        .route(
            "/agents/{agent_id}/versions/{version}/publish",
            post(versions::publish),
        )
        .route(
            "/agents/{agent_id}/versions/{version}/retire",
            post(versions::retire),
        )
        .route("/agents/{agent_id}/identity", get(identity::get_one))
        .route(
            "/agents/{agent_id}/identity/rotate-credentials",
            post(identity::rotate),
        )
        .route(
            "/agents/{agent_id}/identity/disable",
            post(identity::disable),
        )
        .route("/agents/{agent_id}/identity/enable", post(identity::enable))
        .route(
            "/agents/{agent_id}/identity/reprovision",
            post(identity::reprovision),
        )
        .route(
            "/agents/{agent_id}/identity/token-preview",
            post(identity::token_preview),
        )
        .route("/tools", get(tools::list).post(tools::create))
        .route(
            "/tools/{name}",
            get(tools::get_one)
                .patch(tools::patch)
                .delete(tools::delete),
        )
        .route("/runs", post(runs::create).get(runs::list))
        .route("/runs/{run_id}", get(runs::get_one))
        .route("/runs/{run_id}/steps", get(runs::steps))
        .route("/runs/{run_id}/messages", get(runs::messages))
        .route("/runs/{run_id}/events", get(sse::events))
        .route("/runs/{run_id}/cancel", post(runs::cancel))
        .route("/runs/{run_id}/feedback", post(runs::feedback))
        .route("/scorers", get(evaluations::list_scorers))
        .route("/datasets", post(datasets::create).get(datasets::list))
        .route("/datasets/{name}", get(datasets::get_one))
        .route(
            "/datasets/{name}/items",
            get(datasets::items).post(datasets::add_items),
        )
        .route("/datasets/{name}/items/from-run", post(datasets::from_run))
        .route(
            "/evaluations",
            post(evaluations::create).get(evaluations::list),
        )
        .route("/evaluations/compare", get(evaluations::compare))
        .route("/evaluations/{evaluation_id}", get(evaluations::get_one))
        .route(
            "/evaluations/{evaluation_id}/items",
            get(evaluations::items),
        )
        .route(
            "/evaluations/{evaluation_id}/cancel",
            post(evaluations::cancel),
        )
        .route("/threads", post(runs::create_thread))
        .route(
            "/threads/{thread_id}",
            get(runs::get_thread).delete(runs::delete_thread),
        )
        .route("/threads/{thread_id}/messages", get(runs::thread_messages))
        .route("/providers", get(providers::list))
        .route("/providers/{provider}/models", get(providers::models));
    let metrics_enabled = state.metrics_enabled;
    let mut root = health::router(readiness).nest("/v1", v1.with_state(state));
    if metrics_enabled {
        root = root.merge(platform_core::metrics::router());
    }
    server::with_standard_layers(platform_core::metrics::http_layer(root, "platform-api"))
}

/// Map repository errors: unexpected ones are logged and become 500.
pub(crate) fn db_err(e: DbError) -> ApiError {
    match e {
        DbError::BadCursor => {
            ApiError::new(ErrorCode::ValidationFailed).with_field("cursor", "invalid cursor")
        }
        DbError::Conflict => ApiError::new(ErrorCode::PreconditionFailed)
            .with_detail("resource changed; fetch it again"),
        other => ApiError::internal(&other),
    }
}

pub(crate) fn forbidden() -> ApiError {
    ApiError::new(ErrorCode::Forbidden)
}
