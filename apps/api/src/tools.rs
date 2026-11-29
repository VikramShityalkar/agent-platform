//! Tools (doc 04 §5): read endpoints, admin registration of HTTP tools (with
//! their `tool:<name>` Keycloak scope), and the built-in upsert at boot (doc 05 §2).

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use keycloak_admin::provisioner::Provisioner;
use platform_auth::{Action, Principal, Role, can};
use platform_core::{
    ApiError, ErrorCode,
    agent_config::{is_valid_tool_name, tool_scope},
    dto,
    ids::ToolId,
};
use platform_tools::{
    exec::{HttpToolConfig, url_allowlisted},
    net::{NetPolicy, vet},
};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;

use crate::{
    AppState,
    agents::record_audit,
    db_err,
    extract::{ApiJson, ReqId},
    forbidden,
};

/// Upsert the built-in tools. Their Keycloak scopes are created by `platformctl
/// bootstrap`; a missing scope is logged (runs needing it would fail at token time).
///
/// # Errors
/// Database errors.
pub async fn upsert_builtins(
    pool: &PgPool,
    provisioner: &Provisioner,
) -> Result<(), platform_db::DbError> {
    let mut conn = pool.acquire().await?;
    for b in platform_tools::builtins() {
        let scope = tool_scope(b.name);
        let scope_id = match provisioner.tool_scope_id(&scope).await {
            Ok(Some(id)) => Some(id),
            Ok(None) => {
                tracing::warn!(%scope, "Keycloak client scope missing; run `platformctl bootstrap`");
                None
            }
            Err(e) => {
                tracing::warn!(%scope, error = %e, "cannot look up Keycloak client scope");
                None
            }
        };
        let id = ToolId::new().to_string();
        platform_db::tools::upsert_builtin(
            &mut conn,
            &platform_db::tools::BuiltinTool {
                id: &id,
                name: b.name,
                description: b.description,
                input_schema: &b.input_schema,
                config_schema: b.config_schema.as_ref(),
                side_effects: b.side_effects,
                timeout_ms: b.timeout_ms,
                keycloak_scope_id: scope_id.as_deref(),
            },
        )
        .await?;
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub enabled: Option<bool>,
    pub kind: Option<String>,
}

/// `GET /v1/tools`.
///
/// # Errors
/// 403.
pub async fn list(
    State(state): State<AppState>,
    principal: Principal,
    Query(q): Query<ListQuery>,
) -> Result<Json<dto::Page<dto::Tool>>, ApiError> {
    if !can(&principal, Action::ReadCatalog, None) {
        return Err(forbidden());
    }
    let rows = platform_db::tools::list(&state.pool, q.enabled, q.kind.as_deref())
        .await
        .map_err(db_err)?;
    Ok(Json(dto::Page {
        data: rows
            .iter()
            .map(platform_db::tools::ToolRecord::to_dto)
            .collect(),
        next_cursor: None,
    }))
}

/// `GET /v1/tools/{name}`.
///
/// # Errors
/// 403 / 404.
pub async fn get_one(
    State(state): State<AppState>,
    principal: Principal,
    Path(name): Path<String>,
) -> Result<Json<dto::Tool>, ApiError> {
    if !can(&principal, Action::ReadCatalog, None) {
        return Err(forbidden());
    }
    platform_db::tools::get_by_name(&state.pool, &name)
        .await
        .map_err(db_err)?
        .map(|t| Json(t.to_dto()))
        .ok_or_else(ApiError::not_found)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateTool {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub http: HttpToolConfig,
    #[serde(default)]
    pub delegation: Option<dto::ToolDelegation>,
    pub side_effects: String,
}

fn bad(field: &str, msg: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::ValidationFailed).with_field(field, msg)
}

/// Strict-compatible input schema: a valid JSON Schema for a closed object.
fn check_input_schema(schema: &serde_json::Value) -> Result<(), ApiError> {
    if schema["type"] != "object" || schema["additionalProperties"] != false {
        return Err(bad(
            "input_schema",
            "must be `type: object` with `additionalProperties: false`",
        ));
    }
    match platform_tools::validate_json(schema, &json!({})) {
        Err(errs) if errs.iter().any(|e| e.starts_with("invalid schema")) => {
            Err(bad("input_schema", errs.join("; ")))
        }
        // An empty object merely failing `required` is fine.
        _ => Ok(()),
    }
}

/// URL allowlist + the same SSRF vetting as `http_fetch` (doc 03 §6.4).
async fn check_http(state: &AppState, http: &HttpToolConfig) -> Result<(), ApiError> {
    if !matches!(
        http.method.as_str(),
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE"
    ) {
        return Err(bad("http.method", "GET, POST, PUT, PATCH or DELETE"));
    }
    if !(100..=60_000).contains(&http.timeout_ms) {
        return Err(bad("http.timeout_ms", "must be 100..=60000"));
    }
    if !url_allowlisted(&http.url, &state.tool_http_url_allowlist) {
        return Err(bad("http.url", "not covered by TOOL_HTTP_URL_ALLOWLIST"));
    }
    let url = url::Url::parse(&http.url).map_err(|_| bad("http.url", "invalid URL"))?;
    vet(&url, None, &NetPolicy::new(state.allow_http_tools))
        .await
        .map_err(|e| bad("http.url", e.to_string()))?;
    Ok(())
}

async fn load_tool(
    state: &AppState,
    name: &str,
) -> Result<platform_db::tools::ToolRecord, ApiError> {
    platform_db::tools::get_by_name(&state.pool, name)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)
}

/// `POST /v1/tools` (admin): register an HTTP tool and create `tool:<name>`.
///
/// # Errors
/// 403 / 409 (name taken) / 422 / 502.
pub async fn create(
    State(state): State<AppState>,
    principal: Principal,
    req: ReqId,
    body: ApiJson<CreateTool>,
) -> Result<Response, ApiError> {
    if !can(&principal, Action::ManageTools, None) {
        return Err(forbidden());
    }
    let t = body.value;
    if !is_valid_tool_name(&t.name) {
        return Err(bad("name", "must match ^[a-z][a-z0-9_]{1,62}$"));
    }
    if t.description.trim().is_empty() || t.description.chars().count() > 2000 {
        return Err(bad("description", "must be 1..=2000 characters"));
    }
    if !matches!(t.side_effects.as_str(), "none" | "read" | "write") {
        return Err(bad("side_effects", "none, read or write"));
    }
    let delegation = t.delegation.unwrap_or(dto::ToolDelegation {
        allowed: false,
        required_role: None,
    });
    if delegation
        .required_role
        .as_deref()
        .is_some_and(|r| Role::from_name(r).is_none())
    {
        return Err(bad("delegation.required_role", "unknown role"));
    }
    check_input_schema(&t.input_schema)?;
    check_http(&state, &t.http).await?;
    if platform_db::tools::get_by_name(&state.pool, &t.name)
        .await
        .map_err(db_err)?
        .is_some()
    {
        return Err(bad("name", "a tool with this name exists").with_status(StatusCode::CONFLICT));
    }

    let scope = tool_scope(&t.name);
    let scope_id = state
        .provisioner
        .ensure_tool_scope(&scope, &t.description)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "tool scope creation failed");
            ApiError::new(ErrorCode::KeycloakUnavailable)
        })?;
    // Delegable tools need their scope on the token-exchange requester (doc 02 §7.2).
    if delegation.allowed
        && let Err(e) = state.provisioner.allow_delegation(&scope, &scope_id).await
    {
        tracing::warn!(error = %e, "cannot make the tool scope delegable");
        let _ = state.provisioner.delete_tool_scope(&scope).await;
        return Err(ApiError::new(ErrorCode::KeycloakUnavailable));
    }
    let id = ToolId::new().to_string();
    let http_config = serde_json::to_value(&t.http).map_err(|e| ApiError::internal(&e))?;
    let mut conn = state.pool.acquire().await.map_err(|e| db_err(e.into()))?;
    let inserted = platform_db::tools::insert_http(
        &mut conn,
        &platform_db::tools::NewHttpTool {
            id: &id,
            name: &t.name,
            description: t.description.trim(),
            input_schema: &t.input_schema,
            http_config: &http_config,
            side_effects: &t.side_effects,
            delegation: &delegation,
            timeout_ms: i32::try_from(t.http.timeout_ms).unwrap_or(15_000),
            keycloak_scope_id: &scope_id,
        },
    )
    .await;
    drop(conn);
    if let Err(e) = inserted {
        // Compensate: no scope without a tool.
        let _ = state.provisioner.delete_tool_scope(&scope).await;
        return Err(db_err(e));
    }
    record_audit(
        &state,
        &principal,
        "tool.create",
        "tool",
        &t.name,
        &req,
        json!({ "url": t.http.url, "auth": t.http.auth }),
    )
    .await?;
    let tool = load_tool(&state, &t.name).await?;
    Ok((StatusCode::CREATED, Json(tool.to_dto())).into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchTool {
    pub description: Option<String>,
    pub input_schema: Option<serde_json::Value>,
    pub http: Option<HttpToolConfig>,
    pub enabled: Option<bool>,
}

/// `PATCH /v1/tools/{name}` (admin). Built-ins only accept `enabled`.
///
/// # Errors
/// 403 / 404 / 422.
pub async fn patch(
    State(state): State<AppState>,
    principal: Principal,
    Path(name): Path<String>,
    req: ReqId,
    body: ApiJson<PatchTool>,
) -> Result<Json<dto::Tool>, ApiError> {
    if !can(&principal, Action::ManageTools, None) {
        return Err(forbidden());
    }
    let existing = load_tool(&state, &name).await?;
    let p = body.value;
    if existing.kind == "builtin"
        && (p.description.is_some() || p.input_schema.is_some() || p.http.is_some())
    {
        return Err(bad("body", "built-in tools only accept `enabled`"));
    }
    if let Some(d) = &p.description
        && (d.trim().is_empty() || d.chars().count() > 2000)
    {
        return Err(bad("description", "must be 1..=2000 characters"));
    }
    if let Some(s) = &p.input_schema {
        check_input_schema(s)?;
    }
    if let Some(h) = &p.http {
        check_http(&state, h).await?;
    }
    let http_config = p
        .http
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|e| ApiError::internal(&e))?;
    let mut conn = state.pool.acquire().await.map_err(|e| db_err(e.into()))?;
    platform_db::tools::update(
        &mut conn,
        &name,
        &platform_db::tools::ToolPatch {
            description: p.description.as_deref().map(str::trim),
            input_schema: p.input_schema.as_ref(),
            http_config: http_config.as_ref(),
            timeout_ms: p
                .http
                .as_ref()
                .map(|h| i32::try_from(h.timeout_ms).unwrap_or(15_000)),
            enabled: p.enabled,
        },
    )
    .await
    .map_err(db_err)?;
    drop(conn);
    if p.input_schema.is_some() {
        tracing::warn!(tool = %name, "input_schema changed; running agents see the new schema");
    }
    record_audit(
        &state,
        &principal,
        "tool.update",
        "tool",
        &name,
        &req,
        json!({ "enabled": p.enabled }),
    )
    .await?;
    Ok(Json(load_tool(&state, &name).await?.to_dto()))
}

#[derive(Debug, Deserialize)]
pub struct DeleteQuery {
    #[serde(default)]
    pub force: bool,
}

/// `DELETE /v1/tools/{name}` (admin): disable; remove the Keycloak scope once no
/// non-retired version uses it. In use without `?force=true` → `409 tool_in_use`.
///
/// # Errors
/// 403 / 404 / 409 / 502.
pub async fn delete(
    State(state): State<AppState>,
    principal: Principal,
    Path(name): Path<String>,
    Query(q): Query<DeleteQuery>,
    req: ReqId,
) -> Result<StatusCode, ApiError> {
    if !can(&principal, Action::ManageTools, None) {
        return Err(forbidden());
    }
    let tool = load_tool(&state, &name).await?;
    let scope = tool_scope(&name);
    let in_use = platform_db::versions::count_using_scope(&state.pool, &scope)
        .await
        .map_err(db_err)?;
    if in_use > 0 && !q.force {
        return Err(ApiError::new(ErrorCode::ToolInUse).with_detail(format!(
            "{in_use} non-retired agent version(s) use this tool; pass ?force=true to disable anyway"
        )));
    }
    let mut conn = state.pool.acquire().await.map_err(|e| db_err(e.into()))?;
    platform_db::tools::update(
        &mut conn,
        &name,
        &platform_db::tools::ToolPatch {
            description: None,
            input_schema: None,
            http_config: None,
            timeout_ms: None,
            enabled: Some(false),
        },
    )
    .await
    .map_err(db_err)?;
    // Built-in scopes belong to bootstrap; registered tools lose theirs once unused.
    if tool.kind == "http" && in_use == 0 {
        state
            .provisioner
            .delete_tool_scope(&scope)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "tool scope deletion failed");
                ApiError::new(ErrorCode::KeycloakUnavailable)
            })?;
        platform_db::tools::clear_scope_id(&mut conn, &name)
            .await
            .map_err(db_err)?;
    }
    drop(conn);
    record_audit(
        &state,
        &principal,
        "tool.disable",
        "tool",
        &name,
        &req,
        json!({ "forced": q.force, "in_use": in_use }),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
