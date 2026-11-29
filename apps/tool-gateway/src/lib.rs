//! `tool-gateway`: the single enforcement point for tool calls (doc 03 §6.2, ADR-006).
//! It authorizes **only** from presented tokens and platform state, runs the
//! 10 checks in order (first failure wins) and writes one audit row per request.

pub mod status;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use platform_auth::{AuthError, Principal, Verifier, principal::effective_roles, verify::Claims};
use platform_core::{
    ApiError, ErrorCode, Secret,
    agent_config::tool_scope,
    error::REQUEST_ID_HEADER,
    health::{self, Readiness},
    server,
};
use platform_db::{runs, tool_audit, tools as db_tools, versions};
use platform_tools::{
    exec::{self, HttpToolConfig, ToolContext, ToolSpec},
    net::NetPolicy,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::status::StatusCache;

pub const RUN_ID_HEADER: &str = "x-run-id";
pub const DELEGATED_TOKEN_HEADER: &str = "x-delegated-token";

#[derive(Clone)]
pub struct GatewayState {
    pub verifier: Arc<Verifier>,
    pub pool: PgPool,
    pub status: Arc<StatusCache>,
    pub max_output_bytes: usize,
    pub net: NetPolicy,
    pub http_url_allowlist: Vec<String>,
    /// `azp` every delegated token must carry: the token-exchange requester
    /// (`platform-api`, doc 02 §7.1). Anything else was not minted by the platform.
    pub delegation_requester: String,
}

pub fn app(readiness: Readiness, state: GatewayState) -> Router {
    let v1 = Router::new()
        .route("/tool-calls", post(tool_call))
        .with_state(state);
    // The gateway is internal-only (doc 07 §5), so `/metrics` is always served.
    let root = health::router(readiness)
        .nest("/v1", v1)
        .merge(platform_core::metrics::router());
    server::with_standard_layers(platform_core::metrics::http_layer(root, "tool-gateway"))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCallRequest {
    pub tool_name: String,
    pub tool_call_id: String,
    pub input: Value,
    pub agent_version: i32,
}

/// A denial: problem response + audit deny code.
struct Deny {
    code: ErrorCode,
    detail: String,
    errors: Vec<(String, String)>,
}

impl Deny {
    fn new(code: ErrorCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
            errors: Vec::new(),
        }
    }

    fn into_response(self) -> Response {
        let mut e = ApiError::new(self.code).with_detail(self.detail);
        for (p, m) in self.errors {
            e = e.with_field(p, m);
        }
        let mut res = e.into_response();
        if self.code == ErrorCode::TokenInvalid {
            res.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer error=\"invalid_token\""),
            );
        }
        res
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// `POST /v1/tool-calls`.
pub async fn tool_call(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let started = Instant::now();
    let mut audit = tool_audit::ToolCallAudit {
        decision: "denied",
        request_id: header_str(&headers, REQUEST_ID_HEADER).map(str::to_owned),
        run_id: header_str(&headers, RUN_ID_HEADER).map(str::to_owned),
        input_hash: Some(hex::encode(Sha256::digest(&body))),
        ..Default::default()
    };
    let result = handle(&state, &headers, &body, &mut audit).await;
    audit.duration_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
    let response = match result {
        Ok(ok) => {
            audit.decision = "allowed";
            (StatusCode::OK, Json(ok)).into_response()
        }
        Err(deny) => {
            audit.deny_code = Some(deny.code.as_str());
            deny.into_response()
        }
    };
    platform_core::metrics::inc(
        "tool_calls_total",
        &[
            // Tool names come from the request body: only label allowed calls (known
            // tools) so unauthenticated callers cannot inflate label cardinality.
            (
                "tool",
                if audit.decision == "allowed" {
                    audit.tool_name.as_deref().unwrap_or("unknown")
                } else {
                    "-"
                },
            ),
            ("decision", audit.decision),
            ("code", audit.deny_code.unwrap_or("")),
        ],
    );
    if let Err(e) = tool_audit::record(&state.pool, &audit).await {
        // Audit is mandatory: never return success without it.
        tracing::error!(error = %e, "tool_call_audit write failed");
        return ApiError::new(ErrorCode::InternalError).into_response();
    }
    response
}

async fn handle(
    state: &GatewayState,
    headers: &HeaderMap,
    body: &[u8],
    audit: &mut tool_audit::ToolCallAudit,
) -> Result<Value, Deny> {
    let req: Option<ToolCallRequest> = serde_json::from_slice(body).ok();
    if let Some(r) = &req {
        audit.tool_name = Some(r.tool_name.clone());
        audit.tool_call_id = Some(r.tool_call_id.clone());
    }

    // 1. JWT valid (RS256, iss, aud ∋ tool-gateway, exp/nbf).
    let token = bearer(headers)
        .ok_or_else(|| Deny::new(ErrorCode::TokenInvalid, "missing bearer token"))?;
    let claims = state.verifier.verify(token).await.map_err(|e| match e {
        AuthError::KeysUnavailable => {
            Deny::new(ErrorCode::KeycloakUnavailable, "cannot fetch signing keys")
        }
        other => Deny::new(ErrorCode::TokenInvalid, other.to_string()),
    })?;
    audit.token_jti.clone_from(&claims.jti);

    // 2. An agent: principal_type=agent and azp = agent-<agt_ id>.
    let (agent_id, client_id, scopes) = match Principal::from_claims(&claims) {
        Ok(Principal::Agent {
            agent_id,
            client_id,
            scopes,
            ..
        }) => (agent_id.to_string(), client_id, scopes),
        _ => {
            return Err(Deny::new(
                ErrorCode::NotAnAgent,
                "token is not an agent token",
            ));
        }
    };
    audit.agent_id = Some(agent_id.clone());
    audit.agent_client_id = Some(client_id);

    // 3. Agent + identity active (cached 30 s, busted via Redis).
    let active = state.status.is_active(&agent_id).await.map_err(|e| {
        tracing::error!(error = %e, "status lookup failed");
        Deny::new(ErrorCode::AgentDisabled, "agent status unavailable")
    })?;
    if !active {
        return Err(Deny::new(
            ErrorCode::AgentDisabled,
            "agent or its identity is not active",
        ));
    }

    // Body shape is only meaningful for an authenticated agent.
    let req = req.ok_or_else(|| {
        Deny::new(
            ErrorCode::InputInvalid,
            "body must be {tool_name, tool_call_id, input, agent_version}",
        )
    })?;

    // 4. Run exists, belongs to this agent, is running.
    let run_id = audit
        .run_id
        .clone()
        .ok_or_else(|| Deny::new(ErrorCode::RunMismatch, "missing X-Run-Id"))?;
    let run = runs::for_gateway(&state.pool, &run_id)
        .await
        .map_err(|_| Deny::new(ErrorCode::RunMismatch, "run lookup failed"))?
        .filter(|r| r.agent_id == agent_id)
        .ok_or_else(|| Deny::new(ErrorCode::RunMismatch, "run does not belong to this agent"))?;
    if run.status != "running" {
        return Err(Deny::new(
            ErrorCode::RunMismatch,
            format!("run is {}", run.status),
        ));
    }

    // 5. Tool exists and is enabled.
    let tool = db_tools::get_by_name(&state.pool, &req.tool_name)
        .await
        .map_err(|_| Deny::new(ErrorCode::ToolNotFound, "tool lookup failed"))?
        .filter(|t| t.enabled)
        .ok_or_else(|| {
            Deny::new(
                ErrorCode::ToolNotFound,
                format!("no enabled tool `{}`", req.tool_name),
            )
        })?;

    // 6. Token scope contains tool:<name>.
    let scope = tool_scope(&tool.name);
    if !scopes.contains(&scope) {
        return Err(Deny::new(
            ErrorCode::ScopeDenied,
            format!("agent token lacks scope {scope}"),
        ));
    }

    // 7. Delegated: a user token from the platform's token exchange, for the user who
    //    started this run, with the same scope; and the tool allows delegation (doc 02 §7).
    let delegated_header = header_str(headers, DELEGATED_TOKEN_HEADER);
    let mut delegated_token = None;
    if delegated_header.is_some() || run.mode == "delegated" {
        let dt = delegated_header.ok_or_else(|| {
            Deny::new(
                ErrorCode::DelegationDenied,
                "delegated run without X-Delegated-Token",
            )
        })?;
        let dclaims: Claims =
            state.verifier.verify(dt).await.map_err(|e| {
                Deny::new(ErrorCode::DelegationDenied, format!("delegated token: {e}"))
            })?;
        audit.delegated_user_sub = Some(dclaims.sub.clone());
        if dclaims.principal_type.as_deref() == Some("agent") {
            return Err(Deny::new(
                ErrorCode::DelegationDenied,
                "delegated token is an agent token",
            ));
        }
        if dclaims.azp.as_deref() != Some(state.delegation_requester.as_str()) {
            return Err(Deny::new(
                ErrorCode::DelegationDenied,
                "delegated token was not issued by the platform's token exchange",
            ));
        }
        if run.mode != "delegated" || dclaims.sub != run.initiated_by_sub {
            return Err(Deny::new(
                ErrorCode::DelegationDenied,
                "delegated token does not belong to this run's user",
            ));
        }
        if !dclaims.scopes().contains(&scope) {
            return Err(Deny::new(
                ErrorCode::DelegationDenied,
                format!("delegated token lacks scope {scope}"),
            ));
        }
        if !tool.delegation.0.allowed {
            return Err(Deny::new(
                ErrorCode::DelegationDenied,
                "tool does not allow delegated use",
            ));
        }
        if let Some(required) = &tool.delegation.0.required_role
            && !effective_roles(&dclaims)
                .iter()
                .any(|r| r.as_str() == required)
        {
            return Err(Deny::new(
                ErrorCode::DelegationDenied,
                format!("user lacks role {required}"),
            ));
        }
        delegated_token = Some(Secret::new(dt));
    }

    // 8. Evaluation runs may not cause write side effects unless allowed.
    if run.source == "evaluation" && tool.side_effects == "write" && !run.allow_side_effects {
        return Err(Deny::new(
            ErrorCode::SideEffectsBlocked,
            "write tools are blocked in evaluation runs",
        ));
    }

    // 9. Input matches input_schema.
    if let Err(errors) = platform_tools::validate_json(&tool.input_schema, &req.input) {
        let mut d = Deny::new(
            ErrorCode::InputInvalid,
            "input does not match the tool's input_schema",
        );
        d.errors = errors
            .into_iter()
            .map(|e| ("input".to_owned(), e))
            .collect();
        return Err(d);
    }

    // 10. Per-agent config from the run's version; execute with timeout and output cap.
    if req.agent_version != run.agent_version {
        return Err(Deny::new(
            ErrorCode::RunMismatch,
            "agent_version differs from the run's version",
        ));
    }
    let version = versions::get(&state.pool, &agent_id, run.agent_version)
        .await
        .ok()
        .flatten()
        .ok_or_else(|| Deny::new(ErrorCode::RunMismatch, "run version not found"))?;
    let binding = version
        .config
        .0
        .tools
        .iter()
        .find(|b| b.name == tool.name)
        .cloned();
    let Some(binding) = binding else {
        return Err(Deny::new(
            ErrorCode::ScopeDenied,
            "tool is not bound in this agent version",
        ));
    };
    let spec = match tool.kind.as_str() {
        "http" => match tool
            .http_config
            .clone()
            .and_then(|v| serde_json::from_value::<HttpToolConfig>(v).ok())
        {
            Some(cfg) => ToolSpec::Http(cfg),
            None => {
                return Ok(tool_failure(
                    "misconfigured",
                    "tool has no valid http config",
                    Duration::ZERO,
                ));
            }
        },
        _ => ToolSpec::Builtin(tool.name.clone()),
    };
    let ctx = ToolContext {
        tool_config: binding.config,
        agent_token: Secret::new(token),
        delegated_token,
        timeout: Duration::from_millis(u64::try_from(tool.timeout_ms).unwrap_or(15_000)),
        max_output_bytes: state.max_output_bytes,
        net: state.net.clone(),
        http_url_allowlist: state.http_url_allowlist.clone(),
    };
    let started = Instant::now();
    let result = exec::execute(&spec, &req.input, &ctx).await;
    let elapsed = started.elapsed();
    Ok(match result {
        Ok(output) => {
            audit.outcome = Some("ok");
            let (output, truncated) = cap_output(output, state.max_output_bytes);
            json!({ "ok": true, "output": output, "duration_ms": elapsed.as_millis(), "truncated": truncated })
        }
        Err(e) => {
            audit.outcome = Some(if e.code == "timeout" {
                "timeout"
            } else {
                "error"
            });
            tool_failure(e.code, &e.message, elapsed)
        }
    })
}

/// Tool-level failures are `200 {ok:false}` (doc 03 §6.2).
fn tool_failure(code: &str, message: &str, elapsed: Duration) -> Value {
    json!({ "ok": false, "error": { "code": code, "message": message }, "duration_ms": elapsed.as_millis() })
}

/// Enforce `TOOL_OUTPUT_MAX_BYTES` on the serialized output.
fn cap_output(output: Value, max: usize) -> (Value, bool) {
    let text = output.to_string();
    if text.len() <= max {
        return (output, false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (Value::String(text[..end].to_owned()), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_cap() {
        let (v, t) = cap_output(json!({ "a": "x".repeat(100) }), 20);
        assert!(t);
        assert_eq!(v.as_str().unwrap().len(), 20);
        let (v, t) = cap_output(json!({ "a": 1 }), 100);
        assert!(!t);
        assert_eq!(v, json!({ "a": 1 }));
    }
}
