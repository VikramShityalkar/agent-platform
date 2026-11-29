//! `platform-api` binary: config, dependencies, serve. Routes live in `lib.rs`.

use std::{sync::Arc, time::Duration};

use anyhow::Context;
use platform_api::{AppState, app, reconcile, tools};
use platform_auth::{
    Verifier,
    jwks::{DEFAULT_REFRESH_EVERY, JwksCache},
};
use platform_core::{
    config::{Config, Service},
    health::{Check, Readiness},
    server, telemetry,
};

fn readiness(
    config: &Config,
    pool: sqlx::PgPool,
    http: reqwest::Client,
) -> anyhow::Result<Readiness> {
    let redis_url = config.redis_url.clone().context("REDIS_URL")?;
    let jwks = config.keycloak.jwks_url();
    let ollama_tags = format!(
        "{}/api/tags",
        config.ollama.base_url.as_str().trim_end_matches('/')
    );
    let http_ollama = http.clone();
    Ok(Readiness::new("platform-api")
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
            async move { get_ok(&http, &url).await }
        }))
        // doc 04 §9: providers are reported but never fail API readiness.
        .with(Check::informational("ollama", move || {
            let (http, url) = (http_ollama.clone(), ollama_tags.clone());
            async move { get_ok(&http, &url).await }
        })))
}

async fn get_ok(http: &reqwest::Client, url: &str) -> Result<(), String> {
    match http.get(url).send().await {
        Ok(r) if r.status().is_success() => Ok(()),
        Ok(r) => Err(format!("status {}", r.status())),
        Err(e) => Err(if e.is_timeout() {
            "timeout".into()
        } else {
            "unreachable".into()
        }),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    let config = Config::from_env()?;
    telemetry::init_tracing(config.log_format);
    config.require(Service::Api)?;

    let db_url = config.database_url.clone().context("DATABASE_URL")?;
    let pool = platform_db::lazy_pool(db_url.expose(), 10).context("DATABASE_URL")?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let jwks = Arc::new(JwksCache::new(http.clone(), config.keycloak.jwks_url()));
    if let Err(e) = jwks.refresh().await {
        tracing::warn!(error = %e, "initial JWKS fetch failed; will retry on first request");
    }
    jwks.spawn_background_refresh(DEFAULT_REFRESH_EVERY);
    let verifier = Arc::new(Verifier::new(
        jwks,
        config.keycloak.issuer.as_str().trim_end_matches('/'),
        &config.keycloak.api_audience,
    ));

    let state = AppState::build(&config, http.clone(), pool.clone(), verifier)
        .map_err(anyhow::Error::msg)?;
    if let Err(e) = tools::upsert_builtins(&state.pool, &state.provisioner).await {
        tracing::warn!(error = %e, "built-in tool upsert failed (are migrations applied?)");
    }
    reconcile::spawn(state.clone());

    let router = app(readiness(&config, pool, http)?, state);
    server::serve(router, config.api_bind, "platform-api").await?;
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

    fn config() -> Config {
        Config::from_lookup(&|k| match k {
            "DATABASE_URL" => Some("postgres://u:p@127.0.0.1:1/db".into()),
            "REDIS_URL" => Some("redis://127.0.0.1:1/0".into()),
            "KEYCLOAK_INTERNAL_URL" | "OLLAMA_BASE_URL" => Some("http://127.0.0.1:1".into()),
            "AGENT_SECRET_KEK" => Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into()),
            "KEYCLOAK_PROVISIONER_CLIENT_SECRET" => Some("x".into()),
            _ => None,
        })
        .unwrap()
    }

    fn pool() -> sqlx::PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(300))
            .connect_lazy("postgres://u:p@127.0.0.1:1/db")
            .unwrap()
    }

    fn test_state() -> AppState {
        let jwks = Arc::new(JwksCache::new(
            reqwest::Client::new(),
            "http://127.0.0.1:1/certs",
        ));
        let verifier = Arc::new(Verifier::new(jwks, "http://iss", "platform-api"));
        AppState::build(&config(), reqwest::Client::new(), pool(), verifier).unwrap()
    }

    #[tokio::test]
    async fn healthz_ok_and_unknown_route_is_problem_json() {
        let app = app(Readiness::new("platform-api"), test_state());
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/v1/nope")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(res.headers()["content-type"], "application/problem+json");
    }

    #[tokio::test]
    async fn readyz_fails_when_dependencies_are_down() {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(300))
            .build()
            .unwrap();
        let app = app(readiness(&config(), pool(), http).unwrap(), test_state());
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let names: Vec<&str> = json["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["postgres", "redis", "keycloak_jwks", "ollama"]);
        assert_eq!(json["checks"][3]["critical"], false);
        assert!(
            !json.to_string().contains("u:p@"),
            "readiness must not leak credentials"
        );
    }
}
