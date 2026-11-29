//! Runs (doc 04 §6) and threads (§7). Submitting a run inserts the `runs` row
//! **and** its job in one transaction (ADR-007); the worker does the rest.

use std::time::{Duration, Instant};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use platform_auth::{
    Action, Principal, ResourceRef, Role, can,
    token_exchange::{DelegatedToken, ExchangeError},
};
use platform_core::{
    ApiError, ErrorCode, Secret,
    agent_config::{AgentConfig, tool_scope},
    delegation, dto, events,
    ids::{RunId, ThreadId},
};
use platform_db::{
    agents as db_agents, conversation, idempotency, identities, runs as db_runs, tools as db_tools,
    versions as db_versions,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    AppState, db_err,
    extract::{ApiJson, BearerToken, IdempotencyKey},
    forbidden,
};

const CREATE_ENDPOINT: &str = "POST /v1/runs";

/// Deterministic 32-hex Langfuse trace id from the run id (doc 06 §3.2).
#[must_use]
pub fn trace_id(run: &RunId) -> String {
    run.uuid().simple().to_string()
}

fn run_ref(r: &db_runs::RunRecord) -> ResourceRef {
    ResourceRef {
        agent_owner: Some(r.agent_owner_sub.clone()),
        initiated_by: Some(r.initiated_by_sub.clone()),
        version_published: None,
        required_role: None,
    }
}

/// DTO; content hidden unless the caller may read it (doc 04 §10).
pub(crate) fn run_dto(state: &AppState, r: &db_runs::RunRecord, principal: &Principal) -> dto::Run {
    let content = can(principal, Action::ReadRunContent, Some(&run_ref(r)));
    let duration_ms = r
        .started_at
        .zip(r.finished_at)
        .map(|(s, f)| (f - s).whole_milliseconds() as i64);
    dto::Run {
        id: r.id.clone(),
        agent_id: r.agent_id.clone(),
        agent_version: r.agent_version,
        thread_id: r.thread_id.clone(),
        provider: r.provider.clone(),
        model: r.model.clone(),
        mode: r.mode.clone(),
        source: r.source.clone(),
        status: r.status.clone(),
        initiated_by: dto::Initiator {
            kind: r.initiated_by_type.clone(),
            sub: r.initiated_by_sub.clone(),
            username: r.initiated_by_username.clone(),
        },
        input: content.then(|| r.input.clone()),
        output: if content { r.output.clone() } else { None },
        error: r.error.clone(),
        usage: r.usage.clone(),
        timings: dto::RunTimings {
            queued_at: r.queued_at,
            started_at: r.started_at,
            finished_at: r.finished_at,
            duration_ms,
        },
        trace: dto::RunTrace {
            langfuse_trace_id: r.langfuse_trace_id.clone(),
            url: platform_observability::trace_url(
                &state.langfuse_ui_url,
                state.langfuse_project_id.as_deref(),
                &r.langfuse_trace_id,
            ),
        },
        metadata: r.metadata.clone(),
        tags: r.tags.clone(),
        created_at: r.created_at,
    }
}

pub(crate) async fn load_run(state: &AppState, id: &str) -> Result<db_runs::RunRecord, ApiError> {
    db_runs::get(&state.pool, id)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRun {
    pub agent_id: String,
    #[serde(default)]
    pub agent_version: Option<i32>,
    pub input: Value,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub wait_seconds: Option<u64>,
    #[serde(default)]
    pub limits: Option<Map<String, Value>>,
    #[serde(default)]
    pub metadata: Option<Map<String, Value>>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

fn bad(path: &str, msg: &str) -> ApiError {
    ApiError::new(ErrorCode::ValidationFailed).with_field(path, msg)
}

pub(crate) fn conflict(code: ErrorCode, detail: impl Into<String>) -> ApiError {
    ApiError::new(code)
        .with_status(StatusCode::CONFLICT)
        .with_detail(detail)
}

/// `RunInput` shape (doc 04 §3).
pub(crate) fn validate_input(input: &Value) -> Result<(), ApiError> {
    match input["type"].as_str() {
        Some("text") => match input["text"].as_str() {
            Some(t) if !t.trim().is_empty() && t.chars().count() <= 100_000 => Ok(()),
            _ => Err(bad("input.text", "1..=100000 characters")),
        },
        Some("messages") => {
            let msgs = input["messages"]
                .as_array()
                .filter(|m| !m.is_empty() && m.len() <= 50)
                .ok_or_else(|| bad("input.messages", "1..=50 messages"))?;
            for (i, m) in msgs.iter().enumerate() {
                if m["role"] != "user" {
                    return Err(bad(&format!("input.messages[{i}].role"), "only `user`"));
                }
                let ok = match &m["content"] {
                    Value::String(s) => !s.is_empty(),
                    Value::Array(parts) => {
                        !parts.is_empty()
                            && parts
                                .iter()
                                .all(|p| matches!(p["type"].as_str(), Some("text" | "image")))
                    }
                    _ => false,
                };
                if !ok {
                    return Err(bad(
                        &format!("input.messages[{i}].content"),
                        "a string or text/image parts",
                    ));
                }
            }
            Ok(())
        }
        _ => Err(bad("input.type", "`text` or `messages`")),
    }
}

/// Overrides may only tighten the version's limits (doc 04 §6).
fn effective_limits(
    version: &platform_core::agent_config::Limits,
    overrides: Option<&Map<String, Value>>,
) -> Result<Value, ApiError> {
    let mut eff = serde_json::to_value(version).map_err(|e| ApiError::internal(&e))?;
    for (k, v) in overrides.into_iter().flatten() {
        let current = eff
            .get(k)
            .ok_or_else(|| bad(&format!("limits.{k}"), "unknown limit"))?;
        let (Some(new), cur) = (v.as_f64(), current.as_f64()) else {
            return Err(bad(&format!("limits.{k}"), "must be a number"));
        };
        if new <= 0.0 || cur.is_some_and(|c| new > c) {
            return Err(bad(
                &format!("limits.{k}"),
                "may only tighten the version's limit",
            ));
        }
        eff[k] = v.clone();
    }
    Ok(eff)
}

/// Per-principal submission rate limit (Redis fixed window, doc 03 §10).
async fn rate_limit(state: &AppState, sub: &str) -> Result<(), ApiError> {
    let Some(client) = &state.events else {
        return Ok(());
    };
    let key = format!("rl:{sub}:runs");
    let res: redis::RedisResult<(i64, i64)> = async {
        let mut con = client.get_multiplexed_async_connection().await?;
        redis::pipe()
            .cmd("INCR")
            .arg(&key)
            .cmd("EXPIRE")
            .arg(&key)
            .arg(60)
            .arg("NX")
            .ignore()
            .cmd("TTL")
            .arg(&key)
            .query_async(&mut con)
            .await
    }
    .await;
    match res {
        Ok((n, ttl)) if n > i64::from(state.rate_limit_runs_per_min) => {
            let mut e = ApiError::new(ErrorCode::RateLimited).with_detail(format!(
                "more than {} runs per minute",
                state.rate_limit_runs_per_min
            ));
            e.status = StatusCode::TOO_MANY_REQUESTS;
            let _ = ttl;
            Err(e)
        }
        Ok(_) => Ok(()),
        // Fail open: Redis is ephemeral infrastructure; the platform keeps working.
        Err(e) => {
            tracing::warn!(error = %e, "rate limiter unavailable");
            Ok(())
        }
    }
}

/// `POST /v1/runs`.
///
/// # Errors
/// See doc 04 §6 (409 agent_not_runnable / identity_disabled / version_not_runnable /
/// provider_unavailable / thread_*, 422, 429).
pub async fn create(
    State(state): State<AppState>,
    principal: Principal,
    key: IdempotencyKey,
    bearer: BearerToken,
    body: ApiJson<CreateRun>,
) -> Result<Response, ApiError> {
    let sub = principal.sub().to_owned();
    if let Some(k) = &key.0 {
        match idempotency::begin(&state.pool, &sub, CREATE_ENDPOINT, k, &body.body_hash)
            .await
            .map_err(db_err)?
        {
            idempotency::Begin::Proceed => {}
            idempotency::Begin::Replay { status, body } => {
                return Ok((
                    StatusCode::from_u16(status).unwrap_or(StatusCode::ACCEPTED),
                    Json(body),
                )
                    .into_response());
            }
            idempotency::Begin::Conflict { in_flight } => {
                return Err(ApiError::new(ErrorCode::IdempotencyConflict).with_detail(
                    if in_flight {
                        "request in progress"
                    } else {
                        "key reused with a different body"
                    },
                ));
            }
        }
    }
    let result = create_inner(&state, &principal, bearer.0.as_ref(), body.value).await;
    if let Some(k) = &key.0 {
        match &result {
            Ok((status, run)) => {
                let _ = idempotency::finish(
                    &state.pool,
                    &sub,
                    CREATE_ENDPOINT,
                    k,
                    status.as_u16(),
                    &serde_json::to_value(run).unwrap_or_default(),
                )
                .await;
            }
            Err(_) => {
                let _ = idempotency::abandon(&state.pool, &sub, CREATE_ENDPOINT, k).await;
            }
        }
    }
    let (status, run) = result?;
    let mut res = (status, Json(&run)).into_response();
    if let Ok(v) = HeaderValue::from_str(&format!("/v1/runs/{}", run.id)) {
        res.headers_mut().insert(header::LOCATION, v);
    }
    Ok(res)
}

async fn create_inner(
    state: &AppState,
    principal: &Principal,
    bearer: Option<&Secret>,
    b: CreateRun,
) -> Result<(StatusCode, dto::Run), ApiError> {
    if matches!(principal, Principal::Agent { .. }) {
        return Err(forbidden());
    }
    let delegated = match b.mode.as_deref() {
        None | Some("autonomous") => false,
        Some("delegated") => true,
        Some(_) => return Err(bad("mode", "`autonomous` or `delegated`")),
    };
    if b.wait_seconds.is_some_and(|w| w > 60) {
        return Err(bad("wait_seconds", "0..=60"));
    }
    let metadata = b.metadata.unwrap_or_default();
    if metadata.len() > 20
        || metadata
            .iter()
            .any(|(k, v)| k.len() > 64 || v.as_str().is_none_or(|s| s.len() > 256))
    {
        return Err(bad("metadata", "≤ 20 string values of ≤ 256 chars"));
    }
    let tags = b.tags.unwrap_or_default();
    if tags.len() > 20 || tags.iter().any(|t| t.is_empty() || t.len() > 64) {
        return Err(bad("tags", "≤ 20 tags of 1..=64 chars"));
    }
    validate_input(&b.input)?;

    let agent = db_agents::get(&state.pool, &b.agent_id)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    let version_no = match b.agent_version.or(agent.published_version) {
        Some(v) => v,
        None => {
            return Err(conflict(
                ErrorCode::VersionNotRunnable,
                "agent has no published version; pass agent_version",
            ));
        }
    };
    let version = db_versions::get(&state.pool, &agent.id, version_no)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    let resource = ResourceRef {
        agent_owner: Some(agent.owner_sub.clone()),
        initiated_by: None,
        version_published: Some(version.status == "published"),
        required_role: None,
    };
    if !can(principal, Action::RunAgent, Some(&resource)) {
        return Err(forbidden());
    }
    if version.status == "retired" {
        return Err(conflict(
            ErrorCode::VersionNotRunnable,
            "version is retired",
        ));
    }
    if agent.status != "active" {
        return Err(conflict(
            ErrorCode::AgentNotRunnable,
            format!("agent is {}", agent.status),
        ));
    }
    let ident = identities::get(&state.pool, &agent.id)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    match ident.status.as_str() {
        "active" => {}
        "disabled" => {
            return Err(conflict(
                ErrorCode::IdentityDisabled,
                "agent identity is disabled",
            ));
        }
        "drifted" => {
            return Err(conflict(
                ErrorCode::IdentityDrifted,
                "agent identity drifted",
            ));
        }
        other => {
            return Err(conflict(
                ErrorCode::AgentNotRunnable,
                format!("identity is {other}"),
            ));
        }
    }
    let config = &version.config.0;
    let provider = config.model.provider.clone();
    if !state
        .registry
        .providers()
        .await
        .iter()
        .any(|p| p.id == provider && p.enabled)
    {
        return Err(conflict(
            ErrorCode::ProviderUnavailable,
            format!("provider `{provider}` is not enabled"),
        ));
    }
    let mut limits = effective_limits(&config.limits, b.limits.as_ref())?;

    if let Some(tid) = &b.thread_id {
        let t = conversation::get_thread(&state.pool, tid)
            .await
            .map_err(db_err)?
            .filter(|t| t.deleted_at.is_none())
            .ok_or_else(ApiError::not_found)?;
        if !can(
            principal,
            Action::UseThread,
            Some(&ResourceRef::initiated_by(&t.owner_sub)),
        ) {
            return Err(forbidden());
        }
        if t.agent_id != agent.id {
            return Err(bad("thread_id", "thread belongs to another agent"));
        }
        if t.provider.as_deref().is_some_and(|p| p != provider) {
            return Err(conflict(
                ErrorCode::ThreadProviderMismatch,
                format!("thread is pinned to `{}`", t.provider.unwrap_or_default()),
            ));
        }
    }
    rate_limit(state, principal.sub()).await?;

    let run_id = RunId::new();
    let id = run_id.to_string();
    // Delegated (doc 02 §7.1): exchange the caller's token, clamp the timeout to its
    // lifetime, and seal it into Redis before the run (and its job) become visible.
    if delegated {
        let requested = limits["timeout_seconds"]
            .as_u64()
            .unwrap_or(u64::from(config.limits.timeout_seconds));
        let token = delegate(state, principal, bearer, config).await?;
        let timeout = delegation::clamp_timeout(requested, token.expires_in).ok_or_else(|| {
            ApiError::new(ErrorCode::DelegationNotAllowed).with_detail(format!(
                "the delegated token lives {} s; too short to run",
                token.expires_in
            ))
        })?;
        limits["timeout_seconds"] = json!(timeout);
        store_delegated_token(state, &id, &token).await?;
    }
    let username = match principal {
        Principal::User { username, .. } => Some(username.as_str()),
        _ => None,
    };
    let mut tx = state.pool.begin().await.map_err(|e| db_err(e.into()))?;
    db_runs::insert(
        &mut tx,
        &db_runs::NewRun {
            id: &id,
            agent_id: &agent.id,
            agent_version: version_no,
            thread_id: b.thread_id.as_deref(),
            provider: &provider,
            model: &config.model.name,
            mode: if delegated { "delegated" } else { "autonomous" },
            source: "api",
            evaluation_id: None,
            allow_side_effects: false,
            status: "queued",
            initiated_by_type: principal.kind(),
            initiated_by_sub: principal.sub(),
            initiated_by_username: username,
            input: &b.input,
            effective_limits: &limits,
            langfuse_trace_id: &trace_id(&run_id),
            metadata: &Value::Object(metadata),
            tags: &tags,
        },
    )
    .await
    .map_err(|e| {
        if e.is_unique_violation() {
            conflict(
                ErrorCode::ThreadBusy,
                "the thread already has an active run",
            )
        } else {
            db_err(e)
        }
    })?;
    if let Some(tid) = &b.thread_id {
        conversation::attach_run(&mut tx, tid, &id, &provider)
            .await
            .map_err(db_err)?;
    }
    platform_queue::enqueue(
        &mut tx,
        &platform_queue::NewJob {
            queue: "runs",
            kind: "run",
            payload: json!({ "run_id": id }),
            dedup_key: Some(&format!("run:{id}")),
            priority: 100,
            max_attempts: 1,
            delay: Duration::ZERO,
        },
    )
    .await
    .map_err(|e| ApiError::internal(&e))?;
    tx.commit().await.map_err(|e| db_err(e.into()))?;

    // Optional long-poll (doc 04 §6).
    let wait = Duration::from_secs(b.wait_seconds.unwrap_or(0));
    let started = Instant::now();
    loop {
        let r = load_run(state, &id).await?;
        if r.is_terminal() {
            return Ok((StatusCode::OK, run_dto(state, &r, principal)));
        }
        if started.elapsed() >= wait {
            return Ok((StatusCode::ACCEPTED, run_dto(state, &r, principal)));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Exchange the caller's token for a delegated `tool-gateway` token (doc 02 §7.1–7.2).
///
/// Every tool of the version must allow delegation (`422 delegation_not_allowed`).
/// The requested scopes are the version's tool scopes the user may delegate, decided
/// by `can(DelegateTool)`: a tool whose `required_role` the user lacks is left out, so
/// its calls fail at the gateway with `403 delegation_denied` (an `is_error` tool result).
async fn delegate(
    state: &AppState,
    principal: &Principal,
    bearer: Option<&Secret>,
    config: &AgentConfig,
) -> Result<DelegatedToken, ApiError> {
    let not_allowed =
        |detail: String| ApiError::new(ErrorCode::DelegationNotAllowed).with_detail(detail);
    if !can(principal, Action::DelegateTool, None) {
        return Err(not_allowed(
            "delegated runs act for a signed-in user with agent-operator or higher".into(),
        ));
    }
    let exchanger = state
        .exchanger
        .as_ref()
        .ok_or_else(|| not_allowed("delegated runs are not configured on this platform".into()))?;
    let bearer = bearer.ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated))?;
    let names: Vec<String> = config.tools.iter().map(|t| t.name.clone()).collect();
    let tools = db_tools::by_names(&state.pool, &names)
        .await
        .map_err(db_err)?;
    let mut scopes = Vec::new();
    for t in &tools {
        let policy = &t.delegation.0;
        if !policy.allowed {
            return Err(not_allowed(format!(
                "tool `{}` does not allow delegated use",
                t.name
            )));
        }
        // An unknown role name fails closed: nobody may delegate that tool.
        let required = match policy.required_role.as_deref() {
            None => Some(None),
            Some(r) => Role::from_name(r).map(Some),
        };
        if let Some(required) = required
            && can(
                principal,
                Action::DelegateTool,
                Some(&ResourceRef::tool_requiring(required)),
            )
        {
            scopes.push(tool_scope(&t.name));
        }
    }
    exchanger
        .exchange(bearer, &state.gateway_audience, &scopes)
        .await
        .map_err(|e| match e {
            ExchangeError::SubjectRejected(d) => {
                tracing::info!(detail = %d, "token exchange rejected the caller's token");
                ApiError::new(ErrorCode::Unauthenticated)
                    .with_detail("Keycloak rejected your token for delegation; sign in again")
            }
            ExchangeError::NotPermitted(d) => not_allowed(format!("Keycloak refused: {d}")),
            ExchangeError::Misconfigured(d) | ExchangeError::Protocol(d) => {
                tracing::error!(detail = %d, "token exchange misconfigured");
                ApiError::new(ErrorCode::KeycloakUnavailable)
                    .with_detail("token exchange failed; see platform-api logs")
            }
            ExchangeError::Unavailable(d) => {
                tracing::warn!(detail = %d, "token exchange unavailable");
                ApiError::new(ErrorCode::KeycloakUnavailable)
            }
        })
}

/// Seal the delegated token into `run:{id}:delegated` with TTL = its lifetime (doc 05 §3).
/// Unlike events, this is required: without it the worker cannot act for the user.
async fn store_delegated_token(
    state: &AppState,
    run_id: &str,
    token: &DelegatedToken,
) -> Result<(), ApiError> {
    let unavailable = || {
        ApiError::new(ErrorCode::InternalError)
            .with_detail("cannot store the delegated token (Redis unavailable)")
    };
    let sealed = delegation::seal(&state.secrets, &token.access_token, run_id).map_err(|e| {
        tracing::error!(error = %e, "cannot seal delegated token");
        unavailable()
    })?;
    let client = state.events.as_ref().ok_or_else(unavailable)?;
    let res: redis::RedisResult<()> = async {
        let mut con = client.get_multiplexed_async_connection().await?;
        redis::cmd("SET")
            .arg(delegation::redis_key(run_id))
            .arg(sealed)
            .arg("EX")
            .arg(token.expires_in.max(1))
            .query_async(&mut con)
            .await
    }
    .await;
    res.map_err(|e| {
        tracing::warn!(%run_id, error = %e, "cannot store delegated token");
        unavailable()
    })
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub agent_id: Option<String>,
    pub status: Option<String>,
    pub source: Option<String>,
    pub initiated_by: Option<String>,
    pub thread_id: Option<String>,
    pub tag: Option<String>,
    pub created_after: Option<String>,
    pub created_before: Option<String>,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

fn ts(field: &str, v: Option<&str>) -> Result<Option<time::OffsetDateTime>, ApiError> {
    v.map(|s| {
        time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
            .map_err(|_| bad(field, "RFC 3339 timestamp"))
    })
    .transpose()
}

/// `GET /v1/runs`.
///
/// # Errors
/// 403 / 422.
pub async fn list(
    State(state): State<AppState>,
    principal: Principal,
    Query(q): Query<ListQuery>,
) -> Result<Json<dto::Page<dto::Run>>, ApiError> {
    if !can(&principal, Action::ReadRun, None) {
        return Err(forbidden());
    }
    let initiated_by = match q.initiated_by.as_deref() {
        None => None,
        Some("me") => Some(principal.sub().to_owned()),
        Some(_) => return Err(bad("initiated_by", "only `me`")),
    };
    let limit = platform_db::clamp_limit(q.limit);
    let rows = db_runs::list(
        &state.pool,
        &db_runs::ListFilter {
            agent_id: q.agent_id,
            status: q.status,
            source: q.source,
            initiated_by,
            thread_id: q.thread_id,
            tag: q.tag,
            created_after: ts("created_after", q.created_after.as_deref())?,
            created_before: ts("created_before", q.created_before.as_deref())?,
            cursor: q.cursor,
        },
        limit,
    )
    .await
    .map_err(db_err)?;
    let (rows, next_cursor) = platform_db::page(rows, limit, |r| &r.id);
    Ok(Json(dto::Page {
        data: rows
            .iter()
            .map(|r| run_dto(&state, r, &principal))
            .collect(),
        next_cursor,
    }))
}

/// `GET /v1/runs/{id}`.
///
/// # Errors
/// 403 / 404.
pub async fn get_one(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> Result<Json<dto::Run>, ApiError> {
    if !can(&principal, Action::ReadRun, None) {
        return Err(forbidden());
    }
    Ok(Json(run_dto(
        &state,
        &load_run(&state, &id).await?,
        &principal,
    )))
}

/// `GET /v1/runs/{id}/steps` (tool inputs/outputs only for content readers).
///
/// # Errors
/// 403 / 404.
pub async fn steps(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> Result<Json<dto::Page<Value>>, ApiError> {
    if !can(&principal, Action::ReadRun, None) {
        return Err(forbidden());
    }
    let run = load_run(&state, &id).await?;
    let content = can(&principal, Action::ReadRunContent, Some(&run_ref(&run)));
    let rows = conversation::steps_of_run(&state.pool, &id)
        .await
        .map_err(db_err)?;
    let fmt = |t: time::OffsetDateTime| {
        t.format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default()
    };
    let data = rows
        .into_iter()
        .map(|s| {
            let mut tool = s.tool;
            if !content && let Some(t) = tool.as_mut() {
                t["input"] = Value::Null;
                t["output_preview"] = Value::Null;
            }
            json!({ "id": s.id, "run_id": s.run_id, "seq": s.seq, "type": s.r#type, "status": s.status,
                    "started_at": fmt(s.started_at), "finished_at": fmt(s.finished_at), "duration_ms": s.duration_ms,
                    "llm": s.llm, "tool": tool })
        })
        .collect();
    Ok(Json(dto::Page {
        data,
        next_cursor: None,
    }))
}

/// `GET /v1/runs/{id}/messages` (owner/admin only).
///
/// # Errors
/// 403 / 404.
pub async fn messages(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let run = load_run(&state, &id).await?;
    if !can(&principal, Action::ReadRunContent, Some(&run_ref(&run))) {
        return Err(forbidden());
    }
    let rows = conversation::messages_of_run(&state.pool, &id)
        .await
        .map_err(db_err)?;
    Ok(Json(
        json!({ "messages": rows.into_iter().map(|m| json!({ "seq": m.seq, "role": m.role, "parts": m.parts })).collect::<Vec<_>>() }),
    ))
}

/// `POST /v1/runs/{id}/cancel`.
///
/// # Errors
/// 403 / 404 / 409 run_not_cancellable.
pub async fn cancel(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let run = load_run(&state, &id).await?;
    if !can(&principal, Action::ManageRun, Some(&run_ref(&run))) {
        return Err(forbidden());
    }
    cancel_run(&state, &run).await?;
    let run = load_run(&state, &id).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(run_dto(&state, &run, &principal)),
    )
        .into_response())
}

/// Cancel a run (no authorization check): queued → cancelled, running → cancelling.
///
/// # Errors
/// `409 run_not_cancellable` for terminal runs; DB errors.
pub(crate) async fn cancel_run(state: &AppState, run: &db_runs::RunRecord) -> Result<(), ApiError> {
    let id = run.id.as_str();
    match run.status.as_str() {
        "queued" => {
            // Delete the job and cancel in one transaction (doc 03 §8).
            let mut tx = state.pool.begin().await.map_err(|e| db_err(e.into()))?;
            platform_queue::delete_unclaimed(&mut tx, &format!("run:{id}"))
                .await
                .map_err(|e| ApiError::internal(&e))?;
            tx.commit().await.map_err(|e| db_err(e.into()))?;
            let err = json!({ "code": "cancelled", "message": "cancelled before start", "retryable": false });
            if !db_runs::finish(
                &state.pool,
                id,
                &["queued"],
                "cancelled",
                None,
                Some(&err),
                &json!({}),
                0.0,
            )
            .await
            .map_err(db_err)?
            {
                // Claimed meanwhile: cancel it as a running run.
                db_runs::request_cancel(&state.pool, id)
                    .await
                    .map_err(db_err)?;
                publish_cancel(state, id).await;
            }
        }
        "running" => {
            db_runs::request_cancel(&state.pool, id)
                .await
                .map_err(db_err)?;
            publish_cancel(state, id).await;
        }
        "cancelling" => publish_cancel(state, id).await,
        _ => {
            return Err(conflict(
                ErrorCode::RunNotCancellable,
                format!("run is {}", run.status),
            ));
        }
    }
    Ok(())
}

async fn publish_cancel(state: &AppState, run_id: &str) {
    let Some(client) = &state.events else { return };
    let res: redis::RedisResult<i64> = async {
        let mut con = client.get_multiplexed_async_connection().await?;
        redis::cmd("PUBLISH")
            .arg(events::control_channel(run_id))
            .arg("cancel")
            .query_async(&mut con)
            .await
    }
    .await;
    if let Err(e) = res {
        tracing::warn!(%run_id, error = %e, "cancel publish failed; worker polls the DB");
    }
}

// --- threads ----------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateThread {
    pub agent_id: String,
    #[serde(default)]
    pub metadata: Option<Map<String, Value>>,
}

fn thread_dto(t: &conversation::ThreadRecord) -> dto::Thread {
    dto::Thread {
        id: t.id.clone(),
        agent_id: t.agent_id.clone(),
        provider: t.provider.clone(),
        metadata: t.metadata.clone(),
        run_count: t.run_count,
        last_run_id: t.last_run_id.clone(),
        created_at: t.created_at,
    }
}

async fn load_thread(
    state: &AppState,
    principal: &Principal,
    id: &str,
) -> Result<conversation::ThreadRecord, ApiError> {
    let t = conversation::get_thread(&state.pool, id)
        .await
        .map_err(db_err)?
        .filter(|t| t.deleted_at.is_none())
        .ok_or_else(ApiError::not_found)?;
    if !can(
        principal,
        Action::UseThread,
        Some(&ResourceRef::initiated_by(&t.owner_sub)),
    ) {
        return Err(ApiError::not_found()); // don't reveal other people's threads
    }
    Ok(t)
}

/// `POST /v1/threads`.
///
/// # Errors
/// 403 / 404 / 422.
pub async fn create_thread(
    State(state): State<AppState>,
    principal: Principal,
    body: ApiJson<CreateThread>,
) -> Result<Response, ApiError> {
    if !can(&principal, Action::UseThread, None) {
        return Err(forbidden());
    }
    db_agents::get(&state.pool, &body.value.agent_id)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    let id = ThreadId::new().to_string();
    let metadata = Value::Object(body.value.metadata.unwrap_or_default());
    conversation::insert_thread(
        &state.pool,
        &id,
        &body.value.agent_id,
        principal.sub(),
        &metadata,
    )
    .await
    .map_err(db_err)?;
    let t = load_thread(&state, &principal, &id).await?;
    Ok((StatusCode::CREATED, Json(thread_dto(&t))).into_response())
}

/// `GET /v1/threads/{id}`.
///
/// # Errors
/// 404.
pub async fn get_thread(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> Result<Json<dto::Thread>, ApiError> {
    Ok(Json(thread_dto(
        &load_thread(&state, &principal, &id).await?,
    )))
}

/// `GET /v1/threads/{id}/messages`.
///
/// # Errors
/// 404.
pub async fn thread_messages(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    load_thread(&state, &principal, &id).await?;
    let rows = conversation::messages_of_thread(&state.pool, &id, None)
        .await
        .map_err(db_err)?;
    Ok(Json(
        json!({ "messages": rows.into_iter().map(|m| json!({ "run_id": m.run_id, "seq": m.seq, "role": m.role, "parts": m.parts })).collect::<Vec<_>>() }),
    ))
}

/// `DELETE /v1/threads/{id}` (soft delete).
///
/// # Errors
/// 404.
pub async fn delete_thread(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    load_thread(&state, &principal, &id).await?;
    conversation::delete_thread(&state.pool, &id)
        .await
        .map_err(db_err)?;
    Ok(StatusCode::NO_CONTENT)
}

// --- feedback (doc 04 §6, doc 06 §4.2) -------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedbackBody {
    pub name: String,
    pub value: Value,
    #[serde(default)]
    pub comment: Option<String>,
}

/// `POST /v1/runs/{id}/feedback` → local `feedback` row + outbox → Langfuse score on
/// the run's trace (comment, `metadata.author_sub`).
///
/// # Errors
/// 403 / 404 / 422.
pub async fn feedback(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
    body: ApiJson<FeedbackBody>,
) -> Result<Response, ApiError> {
    let run = load_run(&state, &id).await?;
    if !can(&principal, Action::ManageRun, Some(&run_ref(&run))) {
        return Err(forbidden());
    }
    let b = body.value;
    let value = platform_core::scores::feedback_value(&b.name, &b.value).map_err(|m| {
        bad(
            if b.name.starts_with("user_") {
                "value"
            } else {
                "name"
            },
            &m,
        )
    })?;
    if b.comment.as_ref().is_some_and(|c| c.chars().count() > 2000) {
        return Err(bad("comment", "at most 2000 characters"));
    }
    let fid = platform_core::ids::FeedbackId::new().to_string();
    let author = principal.sub().to_owned();
    let mut score = platform_core::scores::Score::new(b.name.clone(), value.clone())
        .with_metadata(json!({ "author_sub": author, "feedback_id": fid }));
    if let Some(c) = &b.comment {
        score = score.with_comment(c.clone());
    }
    let payload =
        platform_observability::langfuse_api::score_body(&fid, &run.langfuse_trace_id, &score);
    let mut tx = state.pool.begin().await.map_err(|e| db_err(e.into()))?;
    let created_at = platform_db::evaluations::insert_feedback(
        &mut tx,
        &platform_db::evaluations::NewFeedback {
            id: &fid,
            run_id: &run.id,
            name: &b.name,
            value: &value.to_json(),
            comment: b.comment.as_deref(),
            author_sub: &author,
        },
    )
    .await
    .map_err(db_err)?;
    platform_db::outbox::enqueue(
        &mut tx,
        platform_db::outbox::KIND_SCORE,
        &payload,
        Some(&format!("score:{fid}")),
    )
    .await
    .map_err(db_err)?;
    tx.commit().await.map_err(|e| db_err(e.into()))?;
    let dto = dto::Feedback {
        id: fid,
        run_id: run.id,
        name: b.name,
        value: value.to_json(),
        comment: b.comment,
        author_sub: author,
        created_at,
    };
    Ok((StatusCode::CREATED, Json(dto)).into_response())
}
