//! `platform-worker` — runs agent jobs from the Postgres queue (doc 03 §3).

use std::{collections::HashMap, sync::Arc, time::Duration};

use anyhow::Context;
use axum::Router;
use platform_auth::token_client::AgentTokenClient;
use platform_core::agent_config::{ModelParams, ModelRef};
use platform_core::{
    config::{Config, Service},
    crypto::SecretBox,
    health::{self, Check, Readiness},
    ids::RequestId,
    server, telemetry,
};
use platform_eval::judges::JudgeRunner;
use platform_llm::LlmProvider;
use platform_llm_ollama::OllamaProvider;
use platform_observability::{
    LangfuseApi, LangfuseApiConfig, LangfuseExporter, NoopSink, SpanSink, export::ExporterConfig,
};
use sqlx::PgPool;
use tokio::{sync::Semaphore, task::JoinSet};
use tokio_util::sync::CancellationToken;

use platform_worker::{
    executor::{Executor, Inflight, Limited, REASON_SHUTDOWN},
    scoring::{Scoring, spawn_outbox_drainer},
    service::{background_loop, claim_loop, spawn_control_listener, spawn_sweeper},
};

fn admin_app(readiness: Readiness) -> Router {
    // Admin port (WORKER_ADMIN_BIND, internal): health + `/metrics`.
    server::with_standard_layers(health::router(readiness).merge(platform_core::metrics::router()))
}

fn readiness(config: &Config, pool: PgPool) -> anyhow::Result<Readiness> {
    let redis_url = config.redis_url.clone().context("REDIS_URL")?;
    Ok(Readiness::new("platform-worker")
        .with(Check::critical("postgres", move || {
            let pool = pool.clone();
            async move {
                sqlx::query("SELECT 1")
                    .execute(&pool)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
        }))
        .with(Check::critical("redis", move || {
            let url = redis_url.clone();
            async move { server::redis_ping(url.expose()).await }
        })))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    let config = Config::from_env()?;
    telemetry::init_tracing(config.log_format);
    config.require(Service::Worker)?;

    let db_url = config.database_url.clone().context("DATABASE_URL")?;
    let pool = platform_db::lazy_pool(db_url.expose(), config.worker_concurrency * 2 + 4)
        .context("DATABASE_URL")?;
    let redis_url = config.redis_url.clone().context("REDIS_URL")?;
    let redis = redis::Client::open(redis_url.expose()).ok();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()?;

    let mut providers: HashMap<String, Arc<dyn LlmProvider>> = HashMap::new();
    let ollama = OllamaProvider::new(
        config.ollama.base_url.as_str(),
        config.ollama.auth_header.clone(),
        Duration::from_secs(config.llm_idle_timeout_s),
    )?;
    providers.insert(
        "ollama".into(),
        Arc::new(Limited {
            inner: Arc::new(ollama),
            permits: Arc::new(Semaphore::new(config.ollama.max_concurrency as usize)),
        }),
    );
    // Claude adapter: M7.

    // Dedicated Langfuse pipeline (doc 06 §3.2); when disabled, spans go nowhere.
    let exporter = match (&config.langfuse.public_key, &config.langfuse.secret_key) {
        (Some(pk), Some(sk)) if config.langfuse.enabled => {
            Some(LangfuseExporter::start(ExporterConfig {
                base_url: config.langfuse.base_url.as_str().to_owned(),
                public_key: pk.clone(),
                secret_key: sk.clone(),
                service: "platform-worker".into(),
                batch_size: config.langfuse.export_batch_size as usize,
                interval: Duration::from_millis(config.langfuse.export_interval_ms),
                queue_capacity: 8192,
                timeout: Duration::from_secs(10),
            }))
        }
        _ => None,
    };
    let traces: Arc<dyn SpanSink> = match &exporter {
        Some(e) => Arc::new(e.clone()),
        None => Arc::new(NoopSink),
    };

    // Langfuse REST (scores via the outbox, datasets for evaluations; doc 06 §4–5).
    let langfuse_api = match (&config.langfuse.public_key, &config.langfuse.secret_key) {
        (Some(pk), Some(sk)) if config.langfuse.enabled => {
            Some(LangfuseApi::new(&LangfuseApiConfig {
                base_url: config.langfuse.base_url.as_str().to_owned(),
                public_key: pk.clone(),
                secret_key: sk.clone(),
                timeout: Duration::from_secs(15),
            })?)
        }
        _ => None,
    };
    // Judges run through the provider registry (JUDGE_PROVIDER / JUDGE_MODEL).
    let environment = format!("{:?}", config.env).to_lowercase();
    let judge_provider = config.judge_provider.as_str();
    let judge_params = ModelParams::Ollama(serde_json::from_value(serde_json::json!({}))?);
    let judge = providers.get(judge_provider).map(|p| JudgeRunner {
        provider: p.clone(),
        model: ModelRef {
            provider: judge_provider.to_owned(),
            name: config
                .judge_model
                .clone()
                .unwrap_or_else(|| config.ollama.default_model.clone()),
            params: judge_params.clone(),
        },
        sink: traces.clone(),
        environment: environment.clone(),
        release: config.langfuse.release.clone(),
        pricing: if judge_provider == "ollama" {
            config
                .ollama
                .cost_per_mtok_input
                .zip(config.ollama.cost_per_mtok_output)
        } else {
            None
        },
    });
    if judge.is_none() {
        tracing::warn!(
            provider = judge_provider,
            "judge provider not enabled; judge scores will be missing"
        );
    }
    let scoring = Scoring {
        judge,
        langfuse: langfuse_api.clone(),
        outbox_max_attempts: i32::try_from(config.langfuse.outbox_max_attempts).unwrap_or(20),
    };

    let kek = config
        .agent_secret_kek
        .as_ref()
        .context("AGENT_SECRET_KEK")?;
    let worker_id = format!("worker-{}", RequestId::new().uuid().simple());
    let inflight = Inflight::default();
    let exec = Executor {
        pool: pool.clone(),
        redis: redis.clone(),
        providers: Arc::new(providers),
        tokens: Arc::new(AgentTokenClient::new(
            http.clone(),
            config.keycloak.token_url(),
        )),
        secrets: SecretBox::new(&config.agent_secret_kek_id, kek).map_err(anyhow::Error::msg)?,
        gateway_url: config
            .tool_gateway_url
            .as_str()
            .trim_end_matches('/')
            .to_owned(),
        http,
        worker_id: worker_id.clone(),
        inflight: inflight.clone(),
        ollama_pricing: config
            .ollama
            .cost_per_mtok_input
            .zip(config.ollama.cost_per_mtok_output),
        cancel_poll: Duration::from_secs(5),
        traces: traces.clone(),
        environment,
        release: config.langfuse.release.clone(),
        scoring: scoring.clone(),
    };

    spawn_control_listener(redis_url.expose().to_owned(), inflight.clone());
    let stop = CancellationToken::new(); // stop claiming
    let root = CancellationToken::new(); // cancels in-flight runs
    spawn_sweeper(pool.clone(), redis, stop.clone());

    let mut loops = JoinSet::new();
    for _ in 0..config.worker_concurrency {
        loops.spawn(claim_loop(exec.clone(), stop.clone(), root.clone()));
    }
    loops.spawn(background_loop(exec.clone(), "evaluations", stop.clone()));
    loops.spawn(background_loop(exec.clone(), "scoring", stop.clone()));
    if let Some(api) = langfuse_api {
        spawn_outbox_drainer(pool.clone(), api, scoring.outbox_max_attempts, stop.clone());
    }
    tracing::info!(%worker_id, concurrency = config.worker_concurrency, "worker started");

    let admin = admin_app(readiness(&config, pool)?);
    // Serves until SIGTERM/Ctrl-C, then graceful shutdown (doc 03 §8).
    server::serve(admin, config.worker_admin_bind, "platform-worker").await?;

    tracing::info!(inflight = inflight.len(), "shutting down: no new claims");
    stop.cancel();
    let grace = Duration::from_millis(config.worker_shutdown_grace_ms);
    let drained =
        tokio::time::timeout(grace, async { while loops.join_next().await.is_some() {} }).await;
    if drained.is_err() {
        tracing::warn!(
            inflight = inflight.len(),
            "grace period over; cancelling runs with worker_shutdown"
        );
        inflight.cancel_all(REASON_SHUTDOWN);
        root.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while loops.join_next().await.is_some() {}
        })
        .await;
    }
    if let Some(e) = &exporter {
        e.flush(Duration::from_secs(5)).await;
        tracing::info!(
            exported = e.exported(),
            dropped = e.dropped(),
            failed_batches = e.failed_batches(),
            "langfuse export flushed"
        );
    }
    tracing::info!("worker stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn admin_healthz_ok() {
        let res = admin_app(Readiness::new("platform-worker"))
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
}
