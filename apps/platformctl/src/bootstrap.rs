//! `platformctl bootstrap` (doc 08 §3). Idempotent: safe to run repeatedly.
//!
//! Steps that exist at M0: wait for dependencies, configure the Keycloak realm
//! (client scopes and mappers, system client secrets, provisioner rights, dev
//! client and users), Langfuse score configs / models / smoke dataset (M6),
//! check LLM providers.

use std::time::Duration;

use anyhow::Context;
use keycloak_admin::{
    AdminAuth, KeycloakAdmin, audience_mapper, hardcoded_claim_mapper, realm_roles_mapper,
    tool_scope_rep,
};
use platform_core::{
    Secret,
    config::{Config, PlatformEnv},
};
use serde_json::json;

use crate::{login::DEV_CLI_CLIENT, models, probe};

/// Built-in tools and their scopes (doc 03 §6.3).
pub const BUILTIN_TOOLS: &[(&str, &str)] = &[
    ("calculator", "Evaluate arithmetic expressions"),
    ("get_current_time", "Current time in a time zone"),
    ("http_fetch", "Fetch an allowlisted URL"),
    ("echo", "Echo input (testing)"),
];

/// Dev users and their realm role (doc 08 §3).
pub const DEV_USERS: &[(&str, &str)] = &[
    ("dev-admin", "platform-admin"),
    ("dev-developer", "agent-developer"),
    ("dev-operator", "agent-operator"),
    ("dev-viewer", "viewer"),
];

const PROVISIONER_ROLES: &[&str] = &["manage-clients", "view-clients", "query-clients"];

fn env_secret(key: &str) -> anyhow::Result<Secret> {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(Secret::new)
        .with_context(|| format!("{key} is not set (run `platformctl dev-secrets`)"))
}

pub async fn run(config: &Config, http: &reqwest::Client, wait_secs: u64) -> anyhow::Result<()> {
    let wait = Duration::from_secs(wait_secs);

    println!("1. Waiting for dependencies");
    let db = config
        .database_url
        .clone()
        .context("DATABASE_URL is not set")?;
    probe::wait_for("postgres", wait, || probe::postgres(db.expose())).await?;
    let redis = config.redis_url.clone().context("REDIS_URL is not set")?;
    probe::wait_for("redis", wait, || async {
        platform_core::server::redis_ping(redis.expose())
            .await
            .map_err(anyhow::Error::msg)
    })
    .await?;
    let discovery = format!(
        "{}/.well-known/openid-configuration",
        config.keycloak.realm_url()
    );
    probe::wait_for("keycloak (realm agents)", wait, || {
        probe::http_ok(http, &discovery)
    })
    .await?;
    let lf_health = format!(
        "{}/api/public/health",
        config.langfuse.base_url.as_str().trim_end_matches('/')
    );
    if config.langfuse.enabled {
        probe::wait_for("langfuse", wait, || probe::http_ok(http, &lf_health)).await?;
    }

    println!("2. Database migrations");
    crate::migrate::run().await?;

    println!("3. Keycloak realm `{}`", config.keycloak.realm);
    if config.env == PlatformEnv::Dev {
        configure_realm(config, http).await?;
    } else {
        println!("  - skipped outside dev: realm config is managed as code (doc 08 §7)");
    }

    println!("4. Langfuse");
    if config.langfuse.enabled {
        crate::langfuse::bootstrap(config).await?;
        println!("  ✓ run `platformctl langfuse check` to verify OTLP ingestion");
    } else {
        println!("  - disabled (LANGFUSE_ENABLED=false)");
    }

    println!("5. LLM providers");
    check_providers(config, http).await;

    println!("\nReady.");
    println!("  API            {}", config.public_base_url);
    println!(
        "  Keycloak       {}  (admin console: /admin, user admin)",
        config.keycloak.issuer
    );
    println!("  Langfuse       {}", config.langfuse.ui_url);
    println!("  Get a token    platformctl login dev-developer");
    Ok(())
}

async fn configure_realm(config: &Config, http: &reqwest::Client) -> anyhow::Result<()> {
    let kc = KeycloakAdmin::new(
        http.clone(),
        config.keycloak.internal_url.as_str(),
        &config.keycloak.realm,
        AdminAuth::MasterAdmin {
            username: std::env::var("KEYCLOAK_ADMIN_USERNAME").unwrap_or_else(|_| "admin".into()),
            password: env_secret("KEYCLOAK_ADMIN_PASSWORD")?,
        },
    );
    anyhow::ensure!(
        kc.realm_exists().await?,
        "realm `{}` missing: was infra/keycloak/agents-realm.json imported?",
        config.keycloak.realm
    );

    // Client scopes (doc 02 §2.3).
    // M1 spike: a realm-default `principal_type=user` mapper overrides the agent client's own
    // `principal_type=agent` mapper. So `platform-principal` (realm default, also on agents)
    // carries only the roles claim, and `principal_type=user` lives on
    // `platform-api-audience`, which agent clients never get.
    let principal_mappers = vec![realm_roles_mapper("roles", "roles")];
    let principal = json!({
        "name": "platform-principal",
        "description": "Flat roles claim",
        "protocol": "openid-connect",
        "attributes": { "include.in.token.scope": "false", "display.on.consent.screen": "false" },
        "protocolMappers": principal_mappers
    });
    let api_aud_mappers = vec![
        audience_mapper("platform-api audience", &config.keycloak.api_audience),
        hardcoded_claim_mapper("principal_type", "principal_type", "user"),
    ];
    let api_aud = json!({
        "name": "platform-api-audience",
        "description": "Audience platform-api and principal_type=user (humans and svc-* clients only)",
        "protocol": "openid-connect",
        "attributes": { "include.in.token.scope": "false", "display.on.consent.screen": "false" },
        "protocolMappers": api_aud_mappers
    });
    let gw_aud = json!({
        "name": "tool-gateway-audience",
        "protocol": "openid-connect",
        "attributes": { "include.in.token.scope": "false", "display.on.consent.screen": "false" },
        "protocolMappers": [audience_mapper("tool-gateway audience", &config.keycloak.gateway_audience)]
    });
    let (principal_id, created) = kc.ensure_client_scope(&principal).await?;
    report("client scope platform-principal", created);
    for change in kc
        .sync_scope_mappers(&principal_id, &principal_mappers)
        .await?
    {
        println!("    ~ platform-principal: {change}");
    }
    kc.add_realm_default_scope(&principal_id).await?;
    let (api_aud_id, created) = kc.ensure_client_scope(&api_aud).await?;
    report("client scope platform-api-audience", created);
    for change in kc.sync_scope_mappers(&api_aud_id, &api_aud_mappers).await? {
        println!("    ~ platform-api-audience: {change}");
    }
    let (gw_aud_id, created) = kc.ensure_client_scope(&gw_aud).await?;
    report("client scope tool-gateway-audience", created);
    // Shared by every agent client: Keycloak 26.8 does not let the provisioner add
    // per-client protocol mappers, so agent claims come from this scope and the
    // agent id from `azp` (`agent-<agent_id>`). See docs/spikes/keycloak.md.
    let agent_principal_mappers = vec![hardcoded_claim_mapper(
        "principal_type",
        "principal_type",
        "agent",
    )];
    let agent_principal = json!({
        "name": "agent-principal",
        "description": "principal_type=agent (agent-* clients only)",
        "protocol": "openid-connect",
        "attributes": { "include.in.token.scope": "false", "display.on.consent.screen": "false" },
        "protocolMappers": agent_principal_mappers
    });
    let (agent_principal_id, created) = kc.ensure_client_scope(&agent_principal).await?;
    report("client scope agent-principal", created);
    for change in kc
        .sync_scope_mappers(&agent_principal_id, &agent_principal_mappers)
        .await?
    {
        println!("    ~ agent-principal: {change}");
    }
    let mut builtin_scope_ids = std::collections::HashMap::new();
    for (tool, description) in BUILTIN_TOOLS {
        let name = format!("tool:{tool}");
        let (id, created) = kc
            .ensure_client_scope(&tool_scope_rep(&name, description))
            .await?;
        report(&format!("client scope {name}"), created);
        builtin_scope_ids.insert(*tool, id);
    }

    // System client secrets: set to the values in .env so binaries can authenticate.
    let provisioner = kc
        .require_client(&config.keycloak.provisioner_client_id)
        .await?;
    kc.set_client_secret(
        &provisioner.id,
        &env_secret("KEYCLOAK_PROVISIONER_CLIENT_SECRET")?,
    )
    .await?;
    let api = kc.require_client(&config.keycloak.api_audience).await?;
    kc.set_client_secret(&api.id, &env_secret("KEYCLOAK_PLATFORM_API_CLIENT_SECRET")?)
        .await?;
    println!("  ✓ system client secrets synced from .env");

    // Delegated runs (doc 02 §7, M8 spike docs/spikes/keycloak-token-exchange.md):
    // platform-api is the token-exchange requester. Standard token exchange is a
    // per-client switch; `audience=tool-gateway` needs the gateway audience scope on
    // the requester; every delegable `tool:*` scope must be an optional scope of the
    // requester; `platform-principal` gives the exchanged token the flat `roles` claim.
    kc.patch_client(
        &api.id,
        &json!({ "attributes": { "standard.token.exchange.enabled": "true" } }),
    )
    .await?;
    kc.add_default_client_scope(&api.id, &principal_id).await?;
    kc.add_default_client_scope(&api.id, &gw_aud_id).await?;
    for (tool, _) in BUILTIN_TOOLS {
        kc.add_optional_client_scope(&api.id, &builtin_scope_ids[*tool])
            .await?;
    }
    println!(
        "  ✓ {}: standard token exchange, default scopes platform-principal + tool-gateway-audience, built-in tool:* optional",
        config.keycloak.api_audience
    );

    // Provisioner may manage clients (doc 02 §2.1; hardening in §9 is M9).
    let realm_mgmt = kc.require_client("realm-management").await?;
    let mut roles = Vec::new();
    for role in PROVISIONER_ROLES {
        roles.push(kc.client_role(&realm_mgmt.id, role).await?);
    }
    let sa = kc.service_account_user(&provisioner.id).await?;
    kc.grant_client_roles(&sa.id, &realm_mgmt.id, &roles)
        .await?;
    // M1 spike: Keycloak 26.8 only accepts Admin API tokens whose audience includes
    // `<issuer host>/admin/realms/<realm>`; the built-in `kc-admin-api` scope adds it.
    let admin_api_scope = kc
        .client_scopes()
        .await?
        .into_iter()
        .find(|s| s.name == "kc-admin-api")
        .context("built-in client scope `kc-admin-api` not found (Keycloak < 26.8?)")?;
    kc.add_default_client_scope(&provisioner.id, &admin_api_scope.id)
        .await?;
    println!(
        "  ✓ platform-provisioner has {} + scope kc-admin-api",
        PROVISIONER_ROLES.join(", ")
    );

    // Human-facing clients get the principal + API audience scopes.
    let cli = kc.require_client("platform-cli").await?;
    let dev_cli = match kc.find_client(DEV_CLI_CLIENT).await? {
        Some(c) => c.id,
        None => {
            let id = kc
                .create_client(&json!({
                    "clientId": DEV_CLI_CLIENT,
                    "name": "Dev-only CLI login (password grant). Never in prod.",
                    "enabled": true,
                    "protocol": "openid-connect",
                    "publicClient": true,
                    "standardFlowEnabled": false,
                    "implicitFlowEnabled": false,
                    "directAccessGrantsEnabled": true,
                    "serviceAccountsEnabled": false,
                    "attributes": { "platform.system": "true", "platform.dev_only": "true" }
                }))
                .await?;
            report(&format!("client {DEV_CLI_CLIENT}"), true);
            id
        }
    };
    for client_uuid in [&cli.id, &dev_cli] {
        kc.add_default_client_scope(client_uuid, &principal_id)
            .await?;
        kc.add_default_client_scope(client_uuid, &api_aud_id)
            .await?;
    }
    println!(
        "  ✓ platform-cli, {DEV_CLI_CLIENT}: default scopes platform-principal, platform-api-audience"
    );

    // Dev users.
    let password = env_secret("DEV_USER_PASSWORD")?;
    for (username, role) in DEV_USERS {
        let id = match kc.find_user(username).await? {
            Some(u) => u.id,
            None => {
                let id = kc
                    .create_user(&json!({
                        "username": username,
                        "enabled": true,
                        "email": format!("{username}@example.com"),
                        "emailVerified": true,
                        "firstName": "Dev",
                        "lastName": username.trim_start_matches("dev-"),
                        "requiredActions": []
                    }))
                    .await?;
                report(&format!("user {username}"), true);
                id
            }
        };
        kc.reset_password(&id, &password).await?;
        let role = kc.realm_role(role).await?;
        kc.grant_realm_roles(&id, &[role]).await?;
    }
    println!(
        "  ✓ dev users {} (password: DEV_USER_PASSWORD)",
        DEV_USERS
            .iter()
            .map(|(u, _)| *u)
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}

fn report(what: &str, created: bool) {
    if created {
        println!("  + {what}");
    } else {
        println!("  ✓ {what}");
    }
}

async fn check_providers(config: &Config, http: &reqwest::Client) {
    let o = &config.ollama;
    match models::tags(o, http).await {
        Err(e) => println!(
            "  ! ollama: {e:#}\n    Start Ollama on the host (or `--profile ollama`), then re-run."
        ),
        Ok(tags) => match tags.models.iter().find(|m| m.name == o.default_model) {
            None => println!(
                "  ! ollama reachable at {}, but default model {} is not pulled.\n    Run: platformctl models pull {}",
                o.base_url, o.default_model, o.default_model
            ),
            Some(entry) => match models::capabilities(o, http, entry).await {
                Ok(caps) if caps.iter().any(|c| c == "tools") => {
                    println!("  ✓ ollama: {} (tools)", o.default_model);
                }
                Ok(caps) => println!(
                    "  ! ollama: {} lacks tool calling (capabilities: {}); pick a tool-capable model",
                    o.default_model,
                    caps.join(",")
                ),
                Err(e) => println!("  ! ollama: cannot read capabilities: {e:#}"),
            },
        },
    }
    match &config.anthropic {
        Some(a) => println!("  ✓ anthropic: enabled (default model {})", a.default_model),
        None => println!("  - anthropic: disabled (set ANTHROPIC_API_KEY to enable Claude)"),
    }
}
