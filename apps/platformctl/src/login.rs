//! `platformctl login <user>`: dev-only password grant on `platform-cli-dev`.
//! Prints the access token on stdout (so `TOKEN=$(platformctl login dev-developer)` works).

use anyhow::{Context, bail};
use platform_core::config::{Config, PlatformEnv};
use serde::Deserialize;

use crate::jwt;

pub const DEV_CLI_CLIENT: &str = "platform-cli-dev";

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
}

pub async fn run(
    config: &Config,
    http: &reqwest::Client,
    username: &str,
    show_claims: bool,
) -> anyhow::Result<()> {
    if config.env != PlatformEnv::Dev {
        bail!("password login is dev-only; device flow (`--device`) arrives with M1");
    }
    let password = std::env::var("DEV_USER_PASSWORD")
        .context("DEV_USER_PASSWORD is not set (run `platformctl dev-secrets`)")?;
    let res = http
        .post(config.keycloak.token_url())
        .form(&[
            ("grant_type", "password"),
            ("client_id", DEV_CLI_CLIENT),
            ("username", username),
            ("password", password.as_str()),
            ("scope", "openid"),
        ])
        .send()
        .await
        .context("Keycloak unreachable")?;
    if !res.status().is_success() {
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        bail!("login failed ({status}): {body}\nHas `platformctl bootstrap` run?");
    }
    let token = res.json::<TokenResponse>().await?.access_token;
    let claims = jwt::decode_claims(&token)?;

    let issuer = config.keycloak.issuer.as_str().trim_end_matches('/');
    if claims["iss"].as_str() != Some(issuer) {
        eprintln!(
            "warning: token iss {} != KEYCLOAK_ISSUER {issuer} (see doc 08 §4)",
            claims["iss"]
        );
    }
    if !jwt::has_audience(&claims, &config.keycloak.api_audience) {
        eprintln!(
            "warning: token aud {} lacks {}",
            claims["aud"], config.keycloak.api_audience
        );
    }

    if show_claims {
        println!("{}", serde_json::to_string_pretty(&claims)?);
    } else {
        println!("{token}");
    }
    Ok(())
}
