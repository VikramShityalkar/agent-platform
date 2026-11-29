//! Agent versions (doc 04 §4.1, doc 03 §1.1) and ceiling sync (doc 02 §3.3).

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use platform_auth::{Action, Principal, can};
use platform_core::{ApiError, ErrorCode, agent_config::AgentConfigInput, dto};
use platform_db::{identities, versions as db_versions};
use serde::Deserialize;
use serde_json::json;

use crate::{
    AppState,
    agents::{load, owner_ref, record_audit},
    db_err,
    extract::{ApiJson, ReqId},
    forbidden, validate,
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateVersion {
    pub config: AgentConfigInput,
    #[serde(default)]
    pub notes: Option<String>,
}

async fn load_version(
    state: &AppState,
    agent_id: &str,
    version: i32,
) -> Result<db_versions::VersionRecord, ApiError> {
    db_versions::get(&state.pool, agent_id, version)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)
}

/// Recompute the ceiling and push it to Keycloak. A Keycloak failure marks the
/// identity `drifted` (the reconciler retries) instead of failing the request.
pub(crate) async fn sync_ceiling(
    state: &AppState,
    agent_id: &str,
) -> Result<Vec<String>, ApiError> {
    let mut conn = state.pool.acquire().await.map_err(|e| db_err(e.into()))?;
    let ceiling = db_versions::ceiling(&mut conn, agent_id)
        .await
        .map_err(db_err)?;
    let ident = identities::get(&state.pool, agent_id)
        .await
        .map_err(db_err)?;
    let Some(uuid) = ident.as_ref().and_then(|i| i.keycloak_client_uuid.clone()) else {
        return Ok(ceiling); // not provisioned yet; reprovision uses the current ceiling
    };
    match state.provisioner.sync_scopes(&uuid, &ceiling).await {
        Ok((added, removed)) => {
            identities::set_allowed_scopes(&mut conn, agent_id, &ceiling)
                .await
                .map_err(db_err)?;
            if !added.is_empty() || !removed.is_empty() {
                tracing::info!(%agent_id, ?added, ?removed, "agent ceiling synced");
            }
        }
        Err(e) => {
            tracing::warn!(%agent_id, error = %e, "ceiling sync failed; identity marked drifted");
            identities::set_status(
                &mut conn,
                agent_id,
                "drifted",
                None,
                Some(&json!({ "reason": "ceiling sync failed", "desired_scopes": ceiling })),
            )
            .await
            .map_err(db_err)?;
        }
    }
    Ok(ceiling)
}

/// `POST /v1/agents/{id}/versions`.
///
/// # Errors
/// 403 / 404 / 409 (archived) / 422.
pub async fn create(
    State(state): State<AppState>,
    principal: Principal,
    Path(agent_id): Path<String>,
    req: ReqId,
    body: ApiJson<CreateVersion>,
) -> Result<Response, ApiError> {
    let agent = load(&state, &agent_id).await?;
    if !can(&principal, Action::ManageAgent, Some(&owner_ref(&agent))) {
        return Err(forbidden());
    }
    if agent.status == "archived" {
        return Err(ApiError::new(ErrorCode::AgentNotRunnable).with_detail("agent is archived"));
    }
    if body
        .value
        .notes
        .as_ref()
        .is_some_and(|n| n.chars().count() > 2000)
    {
        return Err(ApiError::new(ErrorCode::ValidationFailed)
            .with_field("notes", "at most 2000 characters"));
    }
    let config = validate::agent_config(&state, body.value.config).await?;
    let mut tx = state.pool.begin().await.map_err(|e| db_err(e.into()))?;
    platform_db::agents::lock(&mut tx, &agent_id)
        .await
        .map_err(db_err)?;
    let version = db_versions::insert_next(
        &mut tx,
        &agent_id,
        &config,
        body.value.notes.as_deref(),
        principal.sub(),
    )
    .await
    .map_err(db_err)?;
    tx.commit().await.map_err(|e| db_err(e.into()))?;
    sync_ceiling(&state, &agent_id).await?;
    record_audit(
        &state,
        &principal,
        "version.create",
        "agent",
        &agent_id,
        &req,
        json!({ "version": version, "config_hash": config.config_hash() }),
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(load_version(&state, &agent_id, version).await?.to_dto()),
    )
        .into_response())
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

/// `GET /v1/agents/{id}/versions` (newest first; cursor = last version number).
///
/// # Errors
/// 403 / 404 / 422.
pub async fn list(
    State(state): State<AppState>,
    principal: Principal,
    Path(agent_id): Path<String>,
    Query(q): Query<ListQuery>,
) -> Result<Json<dto::Page<dto::AgentVersion>>, ApiError> {
    if !can(&principal, Action::ReadCatalog, None) {
        return Err(forbidden());
    }
    load(&state, &agent_id).await?;
    let before = match q.cursor.as_deref() {
        None => None,
        Some(c) => Some(
            platform_db::decode_cursor(c)
                .ok()
                .and_then(|s| s.parse::<i32>().ok())
                .ok_or_else(|| {
                    ApiError::new(ErrorCode::ValidationFailed)
                        .with_field("cursor", "invalid cursor")
                })?,
        ),
    };
    let limit = platform_db::clamp_limit(q.limit);
    let rows = db_versions::list(&state.pool, &agent_id, before, limit)
        .await
        .map_err(db_err)?;
    let limit_usize = usize::try_from(limit).unwrap_or(25);
    let next_cursor = (rows.len() > limit_usize)
        .then(|| {
            rows.get(limit_usize - 1)
                .map(|r| platform_db::encode_cursor(&r.version.to_string()))
        })
        .flatten();
    Ok(Json(dto::Page {
        data: rows
            .iter()
            .take(limit_usize)
            .map(db_versions::VersionRecord::to_dto)
            .collect(),
        next_cursor,
    }))
}

/// `GET /v1/agents/{id}/versions/{n}`.
///
/// # Errors
/// 403 / 404.
pub async fn get_one(
    State(state): State<AppState>,
    principal: Principal,
    Path((agent_id, version)): Path<(String, i32)>,
) -> Result<Json<dto::AgentVersion>, ApiError> {
    if !can(&principal, Action::ReadCatalog, None) {
        return Err(forbidden());
    }
    Ok(Json(
        load_version(&state, &agent_id, version).await?.to_dto(),
    ))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishBody {
    #[serde(default)]
    pub require_evaluation_id: Option<String>,
}

/// `POST /v1/agents/{id}/versions/{n}/publish`.
///
/// # Errors
/// 403 / 404 / 409 / 422.
pub async fn publish(
    State(state): State<AppState>,
    principal: Principal,
    Path((agent_id, version)): Path<(String, i32)>,
    req: ReqId,
    body: ApiJson<PublishBody>,
) -> Result<Json<dto::AgentVersion>, ApiError> {
    let agent = load(&state, &agent_id).await?;
    if !can(&principal, Action::ManageAgent, Some(&owner_ref(&agent))) {
        return Err(forbidden());
    }
    // Publish gate (doc 06 §5.3): the evaluation must be of this agent+version,
    // succeeded and passed its thresholds.
    if let Some(evl) = &body.value.require_evaluation_id {
        let ok = platform_db::evaluations::passed_for(&state.pool, evl, &agent_id, version)
            .await
            .map_err(db_err)?;
        let detail = match ok {
            Some(true) => None,
            Some(false) => Some("the evaluation has not succeeded with all thresholds passed"),
            None => Some("no such evaluation for this agent version"),
        };
        if let Some(d) = detail {
            return Err(ApiError::new(ErrorCode::PreconditionFailed)
                .with_status(axum::http::StatusCode::CONFLICT)
                .with_detail(d));
        }
    }
    if agent.status == "archived" {
        return Err(ApiError::new(ErrorCode::AgentNotRunnable).with_detail("agent is archived"));
    }
    let v = load_version(&state, &agent_id, version).await?;
    if v.status == "retired" {
        return Err(ApiError::new(ErrorCode::VersionNotRunnable)
            .with_detail("retired versions cannot be published"));
    }
    if v.status != "published" {
        let mut tx = state.pool.begin().await.map_err(|e| db_err(e.into()))?;
        platform_db::agents::lock(&mut tx, &agent_id)
            .await
            .map_err(db_err)?;
        db_versions::publish(&mut tx, &agent_id, version)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(|e| db_err(e.into()))?;
        record_audit(
            &state,
            &principal,
            "version.publish",
            "agent",
            &agent_id,
            &req,
            json!({ "version": version }),
        )
        .await?;
    }
    Ok(Json(
        load_version(&state, &agent_id, version).await?.to_dto(),
    ))
}

/// `POST /v1/agents/{id}/versions/{n}/retire` — shrinks the ceiling.
///
/// # Errors
/// 403 / 404 / 409 (published).
pub async fn retire(
    State(state): State<AppState>,
    principal: Principal,
    Path((agent_id, version)): Path<(String, i32)>,
    req: ReqId,
) -> Result<Json<dto::AgentVersion>, ApiError> {
    let agent = load(&state, &agent_id).await?;
    if !can(&principal, Action::ManageAgent, Some(&owner_ref(&agent))) {
        return Err(forbidden());
    }
    let v = load_version(&state, &agent_id, version).await?;
    if v.status == "published" {
        return Err(ApiError::new(ErrorCode::PreconditionFailed)
            .with_status(StatusCode::CONFLICT)
            .with_detail("cannot retire the published version; publish another version first"));
    }
    if v.status != "retired" {
        let mut tx = state.pool.begin().await.map_err(|e| db_err(e.into()))?;
        platform_db::agents::lock(&mut tx, &agent_id)
            .await
            .map_err(db_err)?;
        db_versions::retire(&mut tx, &agent_id, version)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(|e| db_err(e.into()))?;
        sync_ceiling(&state, &agent_id).await?;
        record_audit(
            &state,
            &principal,
            "version.retire",
            "agent",
            &agent_id,
            &req,
            json!({ "version": version }),
        )
        .await?;
    }
    Ok(Json(
        load_version(&state, &agent_id, version).await?.to_dto(),
    ))
}
