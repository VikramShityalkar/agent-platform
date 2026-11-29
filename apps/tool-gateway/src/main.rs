//! `tool-gateway` binary: config, dependencies, serve. Logic lives in `lib.rs`.

use std::{sync::Arc, time::Duration};

use anyhow::Context;
use platform_auth::{
    Verifier,
    jwks::{DEFAULT_REFRESH_EVERY, JwksCache},
};
use platform_core::{
    config::{Config, PlatformEnv, Service},
    health::{Check, Readiness},
    server, telemetry,
};
use platform_tools::net::NetPolicy;
use tool_gateway::{GatewayState, app, status};

fn readiness(
    config: &Config,
    pool: sqlx::PgPool,
    http: reqwest::Client,
) -> anyhow::Result<Readiness> {
    let redis_url = config.redis_url.clone().context("REDIS_URL")?;
    let jwks = config.keycloak.jwks_url();
    Ok(Readiness::new("tool-gateway")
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
        }))
        .with(Check::critical("keycloak_jwks", move || {
            let (http, url) = (http.clone(), jwks.clone());
            async move {
                match http.get(&url).send().await {
                    Ok(r) if r.status().is_success() => Ok(()),
                    Ok(r) => Err(format!("status {}", r.status())),
                    Err(_) => Err("unreachable".to_owned()),
                }
            }
        })))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    let config = Config::from_env()?;
    telemetry::init_tracing(config.log_format);
    config.require(Service::Gateway)?;

    let db_url = config.database_url.clone().context("DATABASE_URL")?;
    let pool = platform_db::lazy_pool(db_url.expose(), 10).context("DATABASE_URL")?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;

    let jwks = Arc::new(JwksCache::new(http.clone(), config.keycloak.jwks_url()));
    if let Err(e) = jwks.refresh().await {
        tracing::warn!(error = %e, "initial JWKS fetch failed; will retry on first request");
    }
    jwks.spawn_background_refresh(DEFAULT_REFRESH_EVERY);
    let verifier = Arc::new(Verifier::new(
        jwks,
        config.keycloak.issuer.as_str().trim_end_matches('/'),
        &config.keycloak.gateway_audience,
    ));

    let cache = Arc::new(status::StatusCache::new(pool.clone(), status::TTL));
    let redis_url = config.redis_url.clone().context("REDIS_URL")?;
    status::spawn_subscriber(redis_url.expose().to_owned(), cache.clone());

    let state = GatewayState {
        verifier,
        pool: pool.clone(),
        status: cache,
        max_output_bytes: config.tool_output_max_bytes,
        // doc 03 §6.3: plain HTTP only in dev.
        net: NetPolicy::new(config.env == PlatformEnv::Dev),
        http_url_allowlist: config.tool_http_url_allowlist.clone(),
        delegation_requester: config.keycloak.api_audience.clone(),
    };
    let router = app(readiness(&config, pool, http)?, state);
    server::serve(router, config.gateway_bind, "tool-gateway").await?;
    Ok(())
}
