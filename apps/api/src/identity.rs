//! Agent identity endpoints (doc 04 §4.2, doc 02 §4).

use axum::{
    Json,
    extract::{Path, State},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use platform_auth::{Action, Principal, can, token_client::TokenError};
use platform_core::{ApiError, ErrorCode, dto};
use platform_db::{agents as db_agents, identities, versions as db_versions};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    AppState,
    agents::{decrypt_secret, load, owner_ref, provision, record_audit, version_config},
    db_err,
    extract::{ApiJson, ReqId},
    forbidden,
};

async fn load_identity(
    state: &AppState,
    agent_id: &str,
) -> Result<identities::IdentityRecord, ApiError> {
    identities::get(&state.pool, agent_id)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)
}

fn kc_unavailable(e: &impl std::fmt::Display) -> ApiError {
    tracing::warn!(error = %e, "keycloak operation failed");
    ApiError::new(ErrorCode::KeycloakUnavailable)
}

fn require_uuid(ident: &identities::IdentityRecord) -> Result<String, ApiError> {
    ident.keycloak_client_uuid.clone().ok_or_else(|| {
        ApiError::new(ErrorCode::IdentityProvisioningFailed)
            .with_detail("identity is not provisioned; use identity/reprovision")
    })
}

/// Load agent + identity and check `ManageIdentity`.
async fn manage(
    state: &AppState,
    principal: &Principal,
    agent_id: &str,
) -> Result<(db_agents::AgentRecord, identities::IdentityRecord), ApiError> {
    let agent = load(state, agent_id).await?;
    if !can(principal, Action::ManageIdentity, Some(&owner_ref(&agent))) {
        return Err(forbidden());
    }
    Ok((agent, load_identity(state, agent_id).await?))
}

/// `GET /v1/agents/{id}/identity`.
///
/// # Errors
/// 403 / 404.
pub async fn get_one(
    State(state): State<AppState>,
    principal: Principal,
    Path(agent_id): Path<String>,
) -> Result<Json<dto::AgentIdentity>, ApiError> {
    if !can(&principal, Action::ReadCatalog, None) {
        return Err(forbidden());
    }
    Ok(Json(load_identity(&state, &agent_id).await?.to_dto()))
}

/// `POST …/identity/rotate-credentials`.
///
/// # Errors
/// 403 / 404 / 502.
pub async fn rotate(
    State(state): State<AppState>,
    principal: Principal,
    Path(agent_id): Path<String>,
    req: ReqId,
) -> Result<Json<dto::AgentIdentitySummary>, ApiError> {
    let (agent, ident) = manage(&state, &principal, &agent_id).await?;
    let uuid = require_uuid(&ident)?;
    let secret = state
        .provisioner
        .rotate_secret(&uuid)
        .await
        .map_err(|e| kc_unavailable(&e))?;
    let ct = state
        .secrets
        .encrypt(&secret, &agent_id)
        .map_err(|e| ApiError::internal(&e))?;
    let mut conn = state.pool.acquire().await.map_err(|e| db_err(e.into()))?;
    identities::set_secret(&mut conn, &agent_id, &ct, state.secrets.kek_id())
        .await
        .map_err(db_err)?;
    drop(conn);
    state.tokens.invalidate(&agent.client_id).await;
    state.publish_agent_status(&agent.id).await;
    record_audit(
        &state,
        &principal,
        "identity.rotate",
        "agent",
        &agent_id,
        &req,
        json!({}),
    )
    .await?;
    Ok(Json(
        load_identity(&state, &agent_id).await?.to_dto().summary,
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisableBody {
    pub reason: String,
}

/// `POST …/identity/disable` — the kill switch.
///
/// # Errors
/// 403 / 404 / 422 / 502.
pub async fn disable(
    State(state): State<AppState>,
    principal: Principal,
    Path(agent_id): Path<String>,
    req: ReqId,
    body: ApiJson<DisableBody>,
) -> Result<Json<dto::AgentIdentity>, ApiError> {
    let reason = body.value.reason.trim().to_owned();
    if reason.is_empty() || reason.chars().count() > 500 {
        return Err(ApiError::new(ErrorCode::ValidationFailed)
            .with_field("reason", "must be 1..=500 characters"));
    }
    let (agent, ident) = manage(&state, &principal, &agent_id).await?;
    if let Some(uuid) = &ident.keycloak_client_uuid {
        state
            .provisioner
            .set_enabled(uuid, false)
            .await
            .map_err(|e| kc_unavailable(&e))?;
    }
    let mut conn = state.pool.acquire().await.map_err(|e| db_err(e.into()))?;
    identities::set_status(&mut conn, &agent_id, "disabled", Some(&reason), None)
        .await
        .map_err(db_err)?;
    drop(conn);
    state.tokens.invalidate(&agent.client_id).await;
    // Gateway cache bust (doc 03 §6.2 check 3): instant instead of ≤ 30 s.
    state.publish_agent_status(&agent.id).await;
    record_audit(
        &state,
        &principal,
        "identity.disable",
        "agent",
        &agent_id,
        &req,
        json!({ "reason": reason }),
    )
    .await?;
    Ok(Json(load_identity(&state, &agent_id).await?.to_dto()))
}

/// `POST …/identity/enable`.
///
/// # Errors
/// 403 / 404 / 409 (archived or not provisioned) / 502.
pub async fn enable(
    State(state): State<AppState>,
    principal: Principal,
    Path(agent_id): Path<String>,
    req: ReqId,
) -> Result<Json<dto::AgentIdentity>, ApiError> {
    let (agent, ident) = manage(&state, &principal, &agent_id).await?;
    if agent.status == "archived" {
        return Err(ApiError::new(ErrorCode::AgentNotRunnable).with_detail("agent is archived"));
    }
    let uuid = require_uuid(&ident)?;
    state
        .provisioner
        .set_enabled(&uuid, true)
        .await
        .map_err(|e| kc_unavailable(&e))?;
    let mut conn = state.pool.acquire().await.map_err(|e| db_err(e.into()))?;
    identities::set_status(&mut conn, &agent_id, "active", None, None)
        .await
        .map_err(db_err)?;
    drop(conn);
    state.publish_agent_status(&agent.id).await;
    record_audit(
        &state,
        &principal,
        "identity.enable",
        "agent",
        &agent_id,
        &req,
        json!({}),
    )
    .await?;
    Ok(Json(load_identity(&state, &agent_id).await?.to_dto()))
}

/// `POST …/identity/reprovision` — for `provisioning_failed` / `drifted` identities.
///
/// # Errors
/// 403 / 404 / 409 / 502.
pub async fn reprovision(
    State(state): State<AppState>,
    principal: Principal,
    Path(agent_id): Path<String>,
    req: ReqId,
) -> Result<Json<dto::AgentIdentity>, ApiError> {
    let (agent, ident) = manage(&state, &principal, &agent_id).await?;
    if !matches!(ident.status.as_str(), "provisioning_failed" | "drifted") {
        return Err(ApiError::new(ErrorCode::PreconditionFailed)
            .with_status(axum::http::StatusCode::CONFLICT)
            .with_detail(format!("identity is `{}`; only provisioning_failed or drifted identities can be reprovisioned", ident.status)));
    }
    if agent.status == "archived" {
        return Err(ApiError::new(ErrorCode::AgentNotRunnable).with_detail("agent is archived"));
    }
    state
        .provisioner
        .remove_existing(&agent_id)
        .await
        .map_err(|e| kc_unavailable(&e))?;
    let mut conn = state.pool.acquire().await.map_err(|e| db_err(e.into()))?;
    let ceiling = db_versions::ceiling(&mut conn, &agent_id)
        .await
        .map_err(db_err)?;
    drop(conn);
    provision(&state, &agent_id, &agent.name, &agent.owner_sub, &ceiling)
        .await
        .map_err(|e| {
            tracing::warn!(%agent_id, error = %e, "reprovision failed");
            ApiError::new(ErrorCode::IdentityProvisioningFailed)
        })?;
    state.tokens.invalidate(&agent.client_id).await;
    state.publish_agent_status(&agent.id).await;
    record_audit(
        &state,
        &principal,
        "identity.reprovision",
        "agent",
        &agent_id,
        &req,
        json!({ "scopes": ceiling }),
    )
    .await?;
    Ok(Json(load_identity(&state, &agent_id).await?.to_dto()))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewBody {
    #[serde(default)]
    pub version: Option<i32>,
}

/// `POST …/identity/token-preview` — acquire a token for a version and return
/// its **decoded claims only**. The token itself never leaves the API.
///
/// # Errors
/// 403 / 404 / 409 identity_disabled / 409 identity_drifted / 502.
pub async fn token_preview(
    State(state): State<AppState>,
    principal: Principal,
    Path(agent_id): Path<String>,
    req: ReqId,
    body: ApiJson<PreviewBody>,
) -> Result<Json<Value>, ApiError> {
    let (agent, ident) = manage(&state, &principal, &agent_id).await?;
    let version = body
        .value
        .version
        .or(agent.published_version)
        .unwrap_or(agent.latest_version);
    let config = version_config(&state, &agent_id, version).await?;
    let secret = decrypt_secret(&state, &ident)?;
    let token = state
        .tokens
        .token(&agent.client_id, &secret, &config.tool_scopes())
        .await
        .map_err(|e| match e {
            TokenError::IdentityDisabled(_) => ApiError::new(ErrorCode::IdentityDisabled),
            TokenError::ScopeMismatch(s) => ApiError::new(ErrorCode::IdentityDrifted)
                .with_detail(format!("Keycloak did not grant: {s}")),
            TokenError::Unavailable(_) | TokenError::Protocol(_) => {
                ApiError::new(ErrorCode::KeycloakUnavailable)
            }
        })?;
    let claims = token
        .access_token
        .expose()
        .split('.')
        .nth(1)
        .and_then(|p| URL_SAFE_NO_PAD.decode(p).ok())
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .ok_or_else(|| {
            ApiError::new(ErrorCode::KeycloakUnavailable).with_detail("unexpected token format")
        })?;
    record_audit(
        &state,
        &principal,
        "identity.token_preview",
        "agent",
        &agent_id,
        &req,
        json!({ "version": version }),
    )
    .await?;
    Ok(Json(json!({ "version": version, "claims": claims })))
}
