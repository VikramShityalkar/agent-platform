//! Append-only `platform.tool_call_audit` (doc 05 §2): one row per gateway request.

use sqlx::PgPool;

use crate::DbError;

#[derive(Debug, Default, Clone)]
pub struct ToolCallAudit {
    pub run_id: Option<String>,
    pub agent_id: Option<String>,
    pub agent_client_id: Option<String>,
    pub delegated_user_sub: Option<String>,
    pub tool_name: Option<String>,
    pub tool_call_id: Option<String>,
    /// `allowed` | `denied`.
    pub decision: &'static str,
    pub deny_code: Option<&'static str>,
    /// `ok` | `error` | `timeout` (allowed calls only).
    pub outcome: Option<&'static str>,
    pub duration_ms: i32,
    /// sha256 of the raw input; the input itself is never stored here.
    pub input_hash: Option<String>,
    pub token_jti: Option<String>,
    pub request_id: Option<String>,
}

/// # Errors
/// Database errors.
pub async fn record(pool: &PgPool, a: &ToolCallAudit) -> Result<(), DbError> {
    sqlx::query!(
        r#"INSERT INTO platform.tool_call_audit (run_id, agent_id, agent_client_id, delegated_user_sub, tool_name,
               tool_call_id, decision, deny_code, outcome, duration_ms, input_hash, token_jti, request_id)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)"#,
        a.run_id,
        a.agent_id,
        a.agent_client_id,
        a.delegated_user_sub,
        a.tool_name,
        a.tool_call_id,
        a.decision,
        a.deny_code,
        a.outcome,
        a.duration_ms,
        a.input_hash,
        a.token_jti,
        a.request_id
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Audit rows for a request id (tests and ops).
#[derive(Debug, Clone)]
pub struct AuditRow {
    pub decision: String,
    pub deny_code: Option<String>,
    pub outcome: Option<String>,
    pub tool_name: Option<String>,
    pub agent_id: Option<String>,
    pub input_hash: Option<String>,
}

/// # Errors
/// Database errors.
pub async fn by_request_id(pool: &PgPool, request_id: &str) -> Result<Vec<AuditRow>, DbError> {
    Ok(sqlx::query_as!(
        AuditRow,
        "SELECT decision, deny_code, outcome, tool_name, agent_id, input_hash FROM platform.tool_call_audit
         WHERE request_id = $1 ORDER BY id",
        request_id
    )
    .fetch_all(pool)
    .await?)
}
