//! Agents (doc 04 §4): create (with identity provisioning saga), list, get, patch, archive.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use keycloak_admin::provisioner::agent_client_id;
use platform_auth::{Action, Principal, ResourceRef, can};
use platform_core::{
    ApiError, ErrorCode, Secret,
    agent_config::{AgentConfig, AgentConfigInput},
    dto,
    ids::AgentId,
};
use platform_db::{agents as db_agents, audit, idempotency, identities, versions as db_versions};
use serde::Deserialize;
use serde_json::json;

use crate::{
    AppState, db_err,
    extract::{ApiJson, IdempotencyKey, IfMatch, ReqId},
    forbidden, validate,
};

const CREATE_ENDPOINT: &str = "POST /v1/agents";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateAgent {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub config: AgentConfigInput,
    #[serde(default)]
    pub publish: bool,
    #[serde(default)]
    pub max_concurrency: Option<i32>,
}

/// Load an agent or 404.
pub(crate) async fn load(state: &AppState, id: &str) -> Result<db_agents::AgentRecord, ApiError> {
    db_agents::get(&state.pool, id)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)
}

pub(crate) fn owner_ref(a: &db_agents::AgentRecord) -> ResourceRef {
    ResourceRef::agent_owned_by(&a.owner_sub)
}

/// 200/201 with `ETag`.
pub(crate) fn agent_response(status: StatusCode, a: &db_agents::AgentRecord) -> Response {
    let mut res = (status, Json(a.to_dto())).into_response();
    if let Ok(v) = HeaderValue::from_str(&a.etag()) {
        res.headers_mut().insert(header::ETAG, v);
    }
    res
}

pub(crate) fn actor(p: &Principal) -> (&'static str, &str) {
    (p.kind(), p.sub())
}

pub(crate) async fn record_audit(
    state: &AppState,
    p: &Principal,
    action: &str,
    resource_type: &str,
    resource_id: &str,
    req: &ReqId,
    details: serde_json::Value,
) -> Result<(), ApiError> {
    let mut conn = state.pool.acquire().await.map_err(|e| db_err(e.into()))?;
    let (actor_type, actor_sub) = actor(p);
    audit::record(
        &mut conn,
        &audit::AuditEntry {
            actor_type,
            actor_sub,
            action,
            resource_type,
            resource_id,
            request_id: req.0.as_deref(),
            details,
        },
    )
    .await
    .map_err(db_err)
}

fn validate_basics(
    name: &str,
    description: Option<&str>,
    max_concurrency: Option<i32>,
) -> Result<(), ApiError> {
    let mut err = ApiError::new(ErrorCode::ValidationFailed);
    let n = name.trim().chars().count();
    if n == 0 || n > 100 {
        err = err.with_field("name", "must be 1..=100 characters");
    }
    if description.is_some_and(|d| d.chars().count() > 2000) {
        err = err.with_field("description", "at most 2000 characters");
    }
    if max_concurrency.is_some_and(|m| !(1..=1000).contains(&m)) {
        err = err.with_field("max_concurrency", "must be 1..=1000");
    }
    if err.errors.is_empty() {
        Ok(())
    } else {
        Err(err)
    }
}

/// `POST /v1/agents`.
///
/// # Errors
/// See doc 04 §4.
pub async fn create(
    State(state): State<AppState>,
    principal: Principal,
    key: IdempotencyKey,
    req: ReqId,
    body: ApiJson<CreateAgent>,
) -> Result<Response, ApiError> {
    if !can(&principal, Action::CreateAgent, None) {
        return Err(forbidden());
    }
    let sub = principal.sub().to_owned();
    if let Some(k) = &key.0 {
        match idempotency::begin(&state.pool, &sub, CREATE_ENDPOINT, k, &body.body_hash)
            .await
            .map_err(db_err)?
        {
            idempotency::Begin::Proceed => {}
            idempotency::Begin::Replay { status, body } => {
                let status = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
                return Ok((status, Json(body)).into_response());
            }
            idempotency::Begin::Conflict { in_flight } => {
                return Err(ApiError::new(ErrorCode::IdempotencyConflict).with_detail(
                    if in_flight {
                        "a request with this key is still in progress"
                    } else {
                        "key reused with a different body"
                    },
                ));
            }
        }
    }
    let result = create_inner(&state, &principal, &req, body.value).await;
    if let Some(k) = &key.0 {
        match &result {
            // Validation failures had no side effects: release the key.
            Err(e) if e.status.as_u16() == 422 || e.status.as_u16() == 403 => {
                let _ = idempotency::abandon(&state.pool, &sub, CREATE_ENDPOINT, k).await;
            }
            Err(e) => {
                let body = serde_json::to_value(json!({ "code": e.code, "detail": e.detail }))
                    .unwrap_or_default();
                let _ = idempotency::finish(
                    &state.pool,
                    &sub,
                    CREATE_ENDPOINT,
                    k,
                    e.status.as_u16(),
                    &body,
                )
                .await;
            }
            Ok((status, agent)) => {
                let body = serde_json::to_value(agent.to_dto()).unwrap_or_default();
                let _ = idempotency::finish(
                    &state.pool,
                    &sub,
                    CREATE_ENDPOINT,
                    k,
                    status.as_u16(),
                    &body,
                )
                .await;
            }
        }
    }
    let (status, agent) = result?;
    let mut res = agent_response(status, &agent);
    if let Ok(v) = HeaderValue::from_str(&format!("/v1/agents/{}", agent.id)) {
        res.headers_mut().insert(header::LOCATION, v);
    }
    Ok(res)
}

async fn create_inner(
    state: &AppState,
    principal: &Principal,
    req: &ReqId,
    body: CreateAgent,
) -> Result<(StatusCode, db_agents::AgentRecord), ApiError> {
    validate_basics(
        &body.name,
        body.description.as_deref(),
        body.max_concurrency,
    )?;
    let config = validate::agent_config(state, body.config).await?;

    let id = AgentId::new().to_string();
    let name = body.name.trim().to_owned();
    let mut slug = validate::slugify(&name);
    if db_agents::slug_taken(&state.pool, &slug)
        .await
        .map_err(db_err)?
    {
        let suffix = &id[id.len() - 6..];
        slug = format!("{slug}-{suffix}");
    }
    let username = match principal {
        Principal::User { username, .. } => Some(username.as_str()),
        _ => None,
    };

    // 1. DB: agent (provisioning) + identity row + version 1 (draft).
    let mut tx = state.pool.begin().await.map_err(|e| db_err(e.into()))?;
    db_agents::insert(
        &mut tx,
        &db_agents::NewAgent {
            id: &id,
            name: &name,
            slug: &slug,
            description: body.description.as_deref(),
            owner_sub: principal.sub(),
            owner_username: username,
            max_concurrency: body.max_concurrency.unwrap_or(10),
        },
    )
    .await
    .map_err(|e| {
        if e.is_unique_violation() {
            ApiError::new(ErrorCode::ValidationFailed)
                .with_field("name", "you already have an agent with this name")
        } else {
            db_err(e)
        }
    })?;
    identities::insert(&mut tx, &id, &agent_client_id(&id))
        .await
        .map_err(db_err)?;
    db_versions::insert_next(&mut tx, &id, &config, None, principal.sub())
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(|e| db_err(e.into()))?;
    record_audit(
        state,
        principal,
        "agent.create",
        "agent",
        &id,
        req,
        json!({ "name": name, "provider": config.model.provider, "model": config.model.name }),
    )
    .await?;

    // 2. Keycloak + 3. DB commit (saga, doc 02 §4.2).
    match provision(state, &id, &name, principal.sub(), &config.tool_scopes()).await {
        Ok(()) => {
            if body.publish {
                let mut tx = state.pool.begin().await.map_err(|e| db_err(e.into()))?;
                db_versions::publish(&mut tx, &id, 1)
                    .await
                    .map_err(db_err)?;
                tx.commit().await.map_err(|e| db_err(e.into()))?;
                record_audit(
                    state,
                    principal,
                    "version.publish",
                    "agent",
                    &id,
                    req,
                    json!({ "version": 1 }),
                )
                .await?;
            }
            record_audit(
                state,
                principal,
                "identity.provision",
                "agent",
                &id,
                req,
                json!({ "client_id": agent_client_id(&id) }),
            )
            .await?;
            Ok((StatusCode::CREATED, load(state, &id).await?))
        }
        Err(e) => {
            tracing::warn!(agent_id = %id, error = %e, "identity provisioning failed");
            mark_failed(state, &id).await?;
            record_audit(
                state,
                principal,
                "identity.provision_failed",
                "agent",
                &id,
                req,
                json!({}),
            )
            .await?;
            Err(ApiError::new(ErrorCode::IdentityProvisioningFailed)
                .with_detail(format!("agent {id} created but its identity could not be provisioned; retry with POST /v1/agents/{id}/identity/reprovision")))
        }
    }
}

async fn mark_failed(state: &AppState, id: &str) -> Result<(), ApiError> {
    let mut tx = state.pool.begin().await.map_err(|e| db_err(e.into()))?;
    db_agents::set_status(&mut tx, id, "provisioning_failed")
        .await
        .map_err(db_err)?;
    identities::set_status(&mut tx, id, "provisioning_failed", None, None)
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(|e| db_err(e.into()))
}

/// Create the Keycloak client, encrypt its secret, record it. If the DB write
/// fails after Keycloak succeeded, the client is deleted (no orphans).
pub(crate) async fn provision(
    state: &AppState,
    agent_id: &str,
    name: &str,
    owner_sub: &str,
    ceiling: &[String],
) -> Result<(), String> {
    let created = state
        .provisioner
        .provision(agent_id, name, owner_sub, ceiling)
        .await
        .map_err(|e| e.to_string())?;
    let store = async {
        let ct = state
            .secrets
            .encrypt(&created.secret, agent_id)
            .map_err(|e| e.to_string())?;
        let mut tx = state.pool.begin().await.map_err(|e| e.to_string())?;
        identities::mark_provisioned(
            &mut tx,
            agent_id,
            &identities::Provisioned {
                keycloak_client_uuid: &created.keycloak_client_uuid,
                service_account_sub: &created.service_account_sub,
                secret_ciphertext: &ct,
                kek_id: state.secrets.kek_id(),
                allowed_scopes: ceiling,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        db_agents::set_status(&mut tx, agent_id, "active")
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())
    }
    .await;
    if let Err(e) = store {
        if let Err(cleanup) = state
            .provisioner
            .delete(&created.keycloak_client_uuid)
            .await
        {
            tracing::error!(%agent_id, error = %cleanup, "compensation failed: orphan agent client");
        }
        return Err(e);
    }
    Ok(())
}

/// Decrypt an agent's client secret (only for token acquisition; never returned).
pub(crate) fn decrypt_secret(
    state: &AppState,
    ident: &identities::IdentityRecord,
) -> Result<Secret, ApiError> {
    let (Some(ct), Some(kek)) = (&ident.secret_ciphertext, &ident.kek_id) else {
        return Err(ApiError::new(ErrorCode::IdentityProvisioningFailed)
            .with_detail("identity has no credential"));
    };
    state
        .secrets
        .decrypt(kek, ct, &ident.agent_id)
        .map_err(|e| ApiError::internal(&e))
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub status: Option<String>,
    pub owner: Option<String>,
    pub q: Option<String>,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

/// `GET /v1/agents`.
///
/// # Errors
/// 403 / 422 (bad cursor).
pub async fn list(
    State(state): State<AppState>,
    principal: Principal,
    Query(q): Query<ListQuery>,
) -> Result<Json<dto::Page<dto::Agent>>, ApiError> {
    if !can(&principal, Action::ReadCatalog, None) {
        return Err(forbidden());
    }
    let owner_sub = match q.owner.as_deref() {
        None => None,
        Some("me") => Some(principal.sub().to_owned()),
        Some(_) => {
            return Err(ApiError::new(ErrorCode::ValidationFailed)
                .with_field("owner", "only `me` is supported"));
        }
    };
    let limit = platform_db::clamp_limit(q.limit);
    let rows = db_agents::list(
        &state.pool,
        &db_agents::ListFilter {
            status: q.status,
            owner_sub,
            q: q.q,
            cursor: q.cursor,
        },
        limit,
    )
    .await
    .map_err(db_err)?;
    let (rows, next_cursor) = platform_db::page(rows, limit, |r| &r.id);
    Ok(Json(dto::Page {
        data: rows.iter().map(db_agents::AgentRecord::to_dto).collect(),
        next_cursor,
    }))
}

/// `GET /v1/agents/{id}`.
///
/// # Errors
/// 403 / 404.
pub async fn get_one(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    if !can(&principal, Action::ReadCatalog, None) {
        return Err(forbidden());
    }
    Ok(agent_response(StatusCode::OK, &load(&state, &id).await?))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchAgent {
    pub name: Option<String>,
    #[serde(default, with = "double_option")]
    pub description: Option<Option<String>>,
    pub max_concurrency: Option<i32>,
}

/// Distinguish "absent" from `null` for nullable PATCH fields.
mod double_option {
    use serde::{Deserialize, Deserializer};

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Option<String>>, D::Error> {
        Option::<String>::deserialize(d).map(Some)
    }
}

/// `PATCH /v1/agents/{id}` (honours `If-Match`).
///
/// # Errors
/// 403 / 404 / 412 / 422.
pub async fn patch(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
    IfMatch(if_match): IfMatch,
    req: ReqId,
    body: ApiJson<PatchAgent>,
) -> Result<Response, ApiError> {
    let agent = load(&state, &id).await?;
    if !can(&principal, Action::ManageAgent, Some(&owner_ref(&agent))) {
        return Err(forbidden());
    }
    let p = body.value;
    validate_basics(
        p.name.as_deref().unwrap_or(&agent.name),
        p.description.as_ref().and_then(Option::as_deref),
        p.max_concurrency,
    )?;
    let mut conn = state.pool.acquire().await.map_err(|e| db_err(e.into()))?;
    db_agents::update(
        &mut conn,
        &id,
        &db_agents::AgentPatch {
            name: p.name.as_deref().map(str::trim),
            description: p.description.as_ref().map(Option::as_deref),
            max_concurrency: p.max_concurrency,
        },
        if_match,
    )
    .await
    .map_err(|e| {
        if e.is_unique_violation() {
            ApiError::new(ErrorCode::ValidationFailed)
                .with_field("name", "you already have an agent with this name")
        } else {
            db_err(e)
        }
    })?;
    drop(conn);
    record_audit(
        &state,
        &principal,
        "agent.update",
        "agent",
        &id,
        &req,
        json!({}),
    )
    .await?;
    Ok(agent_response(StatusCode::OK, &load(&state, &id).await?))
}

/// `DELETE /v1/agents/{id}`: archive and disable the identity (kept for audit history).
///
/// # Errors
/// 403 / 404 / 502.
pub async fn archive(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
    req: ReqId,
) -> Result<Response, ApiError> {
    let agent = load(&state, &id).await?;
    if !can(&principal, Action::ManageAgent, Some(&owner_ref(&agent))) {
        return Err(forbidden());
    }
    if agent.status != "archived" {
        let ident = identities::get(&state.pool, &id).await.map_err(db_err)?;
        if let Some(uuid) = ident.as_ref().and_then(|i| i.keycloak_client_uuid.clone()) {
            state
                .provisioner
                .set_enabled(&uuid, false)
                .await
                .map_err(|e| {
                    tracing::warn!(error = %e, "disable on archive failed");
                    ApiError::new(ErrorCode::KeycloakUnavailable)
                })?;
            state.tokens.invalidate(&agent.client_id).await;
        }
        let mut tx = state.pool.begin().await.map_err(|e| db_err(e.into()))?;
        db_agents::set_status(&mut tx, &id, "archived")
            .await
            .map_err(db_err)?;
        identities::set_status(&mut tx, &id, "disabled", Some("agent archived"), None)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(|e| db_err(e.into()))?;
        // After commit, so the gateway can't reload the old status.
        state.publish_agent_status(&id).await;
        record_audit(
            &state,
            &principal,
            "agent.archive",
            "agent",
            &id,
            &req,
            json!({}),
        )
        .await?;
    }
    Ok(agent_response(
        StatusCode::ACCEPTED,
        &load(&state, &id).await?,
    ))
}

/// Shared by versions/identity: the agent config for a version.
pub(crate) async fn version_config(
    state: &AppState,
    agent_id: &str,
    version: i32,
) -> Result<AgentConfig, ApiError> {
    db_versions::get(&state.pool, agent_id, version)
        .await
        .map_err(db_err)?
        .map(|v| v.config.0)
        .ok_or_else(ApiError::not_found)
}
