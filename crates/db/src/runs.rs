//! `platform.runs`: creation (API), lifecycle transitions (worker), reads.
//! Transitions are conditional (`WHERE status = ANY(from)`); zero rows = another actor won.

use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;

use crate::{DbError, decode_cursor};

pub const TERMINAL: [&str; 4] = ["succeeded", "failed", "cancelled", "timed_out"];

/// The run facts the tool gateway checks (doc 03 §6.2, checks 4, 7, 8, 10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunForGateway {
    pub id: String,
    pub agent_id: String,
    pub agent_version: i32,
    pub status: String,
    pub mode: String,
    pub source: String,
    pub allow_side_effects: bool,
    /// Check 7: a delegated token must belong to the user who started the run.
    pub initiated_by_sub: String,
}

/// # Errors
/// Database errors.
pub async fn for_gateway(pool: &PgPool, run_id: &str) -> Result<Option<RunForGateway>, DbError> {
    Ok(sqlx::query_as!(
        RunForGateway,
        "SELECT id, agent_id, agent_version, status, mode, source, allow_side_effects, initiated_by_sub
         FROM platform.runs WHERE id = $1",
        run_id
    )
    .fetch_optional(pool)
    .await?)
}

#[derive(Debug, Clone)]
pub struct RunRecord {
    pub id: String,
    pub agent_id: String,
    pub agent_version: i32,
    pub thread_id: Option<String>,
    pub provider: String,
    pub model: String,
    pub mode: String,
    pub source: String,
    pub status: String,
    pub initiated_by_type: String,
    pub initiated_by_sub: String,
    pub initiated_by_username: Option<String>,
    pub input: Value,
    pub output: Option<Value>,
    pub error: Option<Value>,
    pub effective_limits: Value,
    pub usage: Value,
    pub cost_usd: f64,
    pub langfuse_trace_id: String,
    pub metadata: Value,
    pub tags: Vec<String>,
    pub queued_at: OffsetDateTime,
    pub started_at: Option<OffsetDateTime>,
    pub finished_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub agent_owner_sub: String,
}

impl RunRecord {
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        TERMINAL.contains(&self.status.as_str())
    }
}

/// Everything the API knows when a run is submitted.
pub struct NewRun<'a> {
    pub id: &'a str,
    pub agent_id: &'a str,
    pub agent_version: i32,
    pub thread_id: Option<&'a str>,
    pub provider: &'a str,
    pub model: &'a str,
    pub mode: &'a str,
    pub source: &'a str,
    pub evaluation_id: Option<&'a str>,
    pub allow_side_effects: bool,
    pub status: &'a str,
    pub initiated_by_type: &'a str,
    pub initiated_by_sub: &'a str,
    pub initiated_by_username: Option<&'a str>,
    pub input: &'a Value,
    pub effective_limits: &'a Value,
    pub langfuse_trace_id: &'a str,
    pub metadata: &'a Value,
    pub tags: &'a [String],
}

/// # Errors
/// Database errors (incl. the one-active-run-per-thread unique index).
pub async fn insert(conn: &mut PgConnection, r: &NewRun<'_>) -> Result<(), DbError> {
    sqlx::query!(
        r#"INSERT INTO platform.runs (id, agent_id, agent_version, thread_id, provider, model, mode, source, evaluation_id,
               allow_side_effects, status, initiated_by_type, initiated_by_sub, initiated_by_username, input,
               effective_limits, langfuse_trace_id, metadata, tags)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19)"#,
        r.id,
        r.agent_id,
        r.agent_version,
        r.thread_id,
        r.provider,
        r.model,
        r.mode,
        r.source,
        r.evaluation_id,
        r.allow_side_effects,
        r.status,
        r.initiated_by_type,
        r.initiated_by_sub,
        r.initiated_by_username,
        r.input,
        r.effective_limits,
        r.langfuse_trace_id,
        r.metadata,
        r.tags
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// # Errors
/// Database errors.
pub async fn get(pool: &PgPool, id: &str) -> Result<Option<RunRecord>, DbError> {
    Ok(sqlx::query_as!(
        RunRecord,
        r#"SELECT r.id, r.agent_id, r.agent_version, r.thread_id, r.provider, r.model, r.mode, r.source, r.status,
                  r.initiated_by_type, r.initiated_by_sub, r.initiated_by_username, r.input, r.output, r.error,
                  r.effective_limits, r.usage, r.cost_usd::float8 AS "cost_usd!", r.langfuse_trace_id, r.metadata, r.tags,
                  r.queued_at, r.started_at, r.finished_at, r.created_at, a.owner_sub AS agent_owner_sub
           FROM platform.runs r JOIN platform.agents a ON a.id = r.agent_id WHERE r.id = $1"#,
        id
    )
    .fetch_optional(pool)
    .await?)
}

#[derive(Debug, Default)]
pub struct ListFilter {
    pub agent_id: Option<String>,
    pub status: Option<String>,
    pub source: Option<String>,
    pub initiated_by: Option<String>,
    pub thread_id: Option<String>,
    pub tag: Option<String>,
    pub created_after: Option<OffsetDateTime>,
    pub created_before: Option<OffsetDateTime>,
    pub cursor: Option<String>,
}

/// Newest first, `limit + 1` rows.
///
/// # Errors
/// Database errors or a bad cursor.
pub async fn list(pool: &PgPool, f: &ListFilter, limit: i64) -> Result<Vec<RunRecord>, DbError> {
    let before = f.cursor.as_deref().map(decode_cursor).transpose()?;
    Ok(sqlx::query_as!(
        RunRecord,
        r#"SELECT r.id, r.agent_id, r.agent_version, r.thread_id, r.provider, r.model, r.mode, r.source, r.status,
                  r.initiated_by_type, r.initiated_by_sub, r.initiated_by_username, r.input, r.output, r.error,
                  r.effective_limits, r.usage, r.cost_usd::float8 AS "cost_usd!", r.langfuse_trace_id, r.metadata, r.tags,
                  r.queued_at, r.started_at, r.finished_at, r.created_at, a.owner_sub AS agent_owner_sub
           FROM platform.runs r JOIN platform.agents a ON a.id = r.agent_id
           WHERE ($1::text IS NULL OR r.agent_id = $1)
             AND ($2::text IS NULL OR r.status = $2)
             AND ($3::text IS NULL OR r.source = $3)
             AND ($4::text IS NULL OR r.initiated_by_sub = $4)
             AND ($5::text IS NULL OR r.thread_id = $5)
             AND ($6::text IS NULL OR $6 = ANY (r.tags))
             AND ($7::timestamptz IS NULL OR r.created_at >= $7)
             AND ($8::timestamptz IS NULL OR r.created_at < $8)
             AND ($9::text IS NULL OR r.id < $9)
           ORDER BY r.id DESC LIMIT $10"#,
        f.agent_id,
        f.status,
        f.source,
        f.initiated_by,
        f.thread_id,
        f.tag,
        f.created_after,
        f.created_before,
        before,
        limit + 1
    )
    .fetch_all(pool)
    .await?)
}

/// `queued → running` for this worker. False if the run was not queued (cancelled, already taken).
///
/// # Errors
/// Database errors.
pub async fn start(pool: &PgPool, id: &str, worker_id: &str) -> Result<bool, DbError> {
    let res = sqlx::query!(
        r#"UPDATE platform.runs SET status = 'running', started_at = now(), heartbeat_at = now(), worker_id = $2
           WHERE id = $1 AND status = 'queued'"#,
        id,
        worker_id
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Move to a terminal status from one of `from`. Returns false if another actor won.
///
/// # Errors
/// Database errors.
#[allow(clippy::too_many_arguments)]
pub async fn finish(
    pool: &PgPool,
    id: &str,
    from: &[&str],
    status: &str,
    output: Option<&Value>,
    error: Option<&Value>,
    usage: &Value,
    cost_usd: f64,
) -> Result<bool, DbError> {
    let from: Vec<String> = from.iter().map(|s| (*s).to_owned()).collect();
    let res = sqlx::query!(
        r#"UPDATE platform.runs SET status = $3, output = $4, error = $5, usage = $6, cost_usd = $7::float8::numeric,
               finished_at = now()
           WHERE id = $1 AND status = ANY ($2)"#,
        id,
        &from,
        status,
        output,
        error,
        usage,
        cost_usd
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// `running → cancelling`. False if not running.
///
/// # Errors
/// Database errors.
pub async fn request_cancel(pool: &PgPool, id: &str) -> Result<bool, DbError> {
    let res = sqlx::query!(
        "UPDATE platform.runs SET status = 'cancelling' WHERE id = $1 AND status = 'running'",
        id
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Current status (cancel polling).
///
/// # Errors
/// Database errors.
pub async fn status(pool: &PgPool, id: &str) -> Result<Option<String>, DbError> {
    Ok(
        sqlx::query_scalar!("SELECT status FROM platform.runs WHERE id = $1", id)
            .fetch_optional(pool)
            .await?,
    )
}

/// # Errors
/// Database errors.
pub async fn heartbeat(pool: &PgPool, id: &str) -> Result<(), DbError> {
    sqlx::query!(
        "UPDATE platform.runs SET heartbeat_at = now() WHERE id = $1",
        id
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Running (or cancelling) runs of an agent — per-agent concurrency at claim time.
///
/// # Errors
/// Database errors.
pub async fn active_count(pool: &PgPool, agent_id: &str) -> Result<i64, DbError> {
    Ok(sqlx::query_scalar!(
        r#"SELECT count(*) AS "n!" FROM platform.runs WHERE agent_id = $1 AND status IN ('running', 'cancelling')"#,
        agent_id
    )
    .fetch_one(pool)
    .await?)
}

/// Test helper / simple insert used by gateway tests.
pub struct NewTestRun<'a> {
    pub id: &'a str,
    pub agent_id: &'a str,
    pub agent_version: i32,
    pub provider: &'a str,
    pub model: &'a str,
    pub mode: &'a str,
    pub source: &'a str,
    pub allow_side_effects: bool,
    pub status: &'a str,
    pub initiated_by_sub: &'a str,
    pub langfuse_trace_id: &'a str,
}

/// # Errors
/// Database errors.
pub async fn insert_test(pool: &PgPool, r: &NewTestRun<'_>) -> Result<(), DbError> {
    let mut conn = pool.acquire().await?;
    insert(
        &mut conn,
        &NewRun {
            id: r.id,
            agent_id: r.agent_id,
            agent_version: r.agent_version,
            thread_id: None,
            provider: r.provider,
            model: r.model,
            mode: r.mode,
            source: r.source,
            evaluation_id: None,
            allow_side_effects: r.allow_side_effects,
            status: r.status,
            initiated_by_type: "user",
            initiated_by_sub: r.initiated_by_sub,
            initiated_by_username: None,
            input: &serde_json::json!({ "type": "text", "text": "" }),
            effective_limits: &serde_json::json!({}),
            langfuse_trace_id: r.langfuse_trace_id,
            metadata: &serde_json::json!({}),
            tags: &[],
        },
    )
    .await
}

/// # Errors
/// Database errors.
pub async fn set_status(pool: &PgPool, run_id: &str, status: &str) -> Result<(), DbError> {
    sqlx::query!(
        "UPDATE platform.runs SET status = $2 WHERE id = $1",
        run_id,
        status
    )
    .execute(pool)
    .await?;
    Ok(())
}
