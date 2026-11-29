//! `run_messages` (append-only canonical conversation), `run_steps`, `threads`.

use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;

use crate::DbError;

#[derive(Debug, Clone)]
pub struct MessageRow {
    pub run_id: String,
    pub seq: i32,
    pub role: String,
    pub parts: Value,
    pub provider_raw: Option<Value>,
    pub created_at: OffsetDateTime,
}

/// # Errors
/// Database errors.
pub async fn insert_message(
    pool: &PgPool,
    run_id: &str,
    thread_id: Option<&str>,
    seq: i32,
    role: &str,
    parts: &Value,
    provider_raw: Option<&Value>,
) -> Result<(), DbError> {
    sqlx::query!(
        "INSERT INTO platform.run_messages (run_id, thread_id, seq, role, parts, provider_raw) VALUES ($1, $2, $3, $4, $5, $6)",
        run_id,
        thread_id,
        seq,
        role,
        parts,
        provider_raw
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Messages of one run, in order.
///
/// # Errors
/// Database errors.
pub async fn messages_of_run(pool: &PgPool, run_id: &str) -> Result<Vec<MessageRow>, DbError> {
    Ok(sqlx::query_as!(
        MessageRow,
        "SELECT run_id, seq, role, parts, provider_raw, created_at FROM platform.run_messages WHERE run_id = $1 ORDER BY seq",
        run_id
    )
    .fetch_all(pool)
    .await?)
}

/// A thread's conversation (runs are serialized per thread), optionally excluding one run.
///
/// # Errors
/// Database errors.
pub async fn messages_of_thread(
    pool: &PgPool,
    thread_id: &str,
    exclude_run: Option<&str>,
) -> Result<Vec<MessageRow>, DbError> {
    Ok(sqlx::query_as!(
        MessageRow,
        r#"SELECT m.run_id, m.seq, m.role, m.parts, m.provider_raw, m.created_at
           FROM platform.run_messages m JOIN platform.runs r ON r.id = m.run_id
           WHERE m.thread_id = $1 AND ($2::text IS NULL OR m.run_id <> $2)
           ORDER BY r.created_at, m.run_id, m.seq"#,
        thread_id,
        exclude_run
    )
    .fetch_all(pool)
    .await?)
}

#[derive(Debug, Clone)]
pub struct StepRow {
    pub id: String,
    pub run_id: String,
    pub seq: i32,
    pub r#type: String,
    pub status: String,
    pub started_at: OffsetDateTime,
    pub finished_at: OffsetDateTime,
    pub duration_ms: i32,
    pub llm: Option<Value>,
    pub tool: Option<Value>,
}

/// # Errors
/// Database errors.
pub async fn insert_step(pool: &PgPool, s: &StepRow) -> Result<(), DbError> {
    sqlx::query!(
        r#"INSERT INTO platform.run_steps (id, run_id, seq, type, status, started_at, finished_at, duration_ms, llm, tool)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"#,
        s.id,
        s.run_id,
        s.seq,
        s.r#type,
        s.status,
        s.started_at,
        s.finished_at,
        s.duration_ms,
        s.llm,
        s.tool
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// # Errors
/// Database errors.
pub async fn steps_of_run(pool: &PgPool, run_id: &str) -> Result<Vec<StepRow>, DbError> {
    Ok(sqlx::query_as!(
        StepRow,
        r#"SELECT id, run_id, seq, type AS "type", status, started_at, finished_at, duration_ms, llm, tool
           FROM platform.run_steps WHERE run_id = $1 ORDER BY seq"#,
        run_id
    )
    .fetch_all(pool)
    .await?)
}

#[derive(Debug, Clone)]
pub struct ThreadRecord {
    pub id: String,
    pub agent_id: String,
    pub owner_sub: String,
    pub provider: Option<String>,
    pub metadata: Value,
    pub last_run_id: Option<String>,
    pub run_count: i32,
    pub deleted_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
}

/// # Errors
/// Database errors.
pub async fn insert_thread(
    pool: &PgPool,
    id: &str,
    agent_id: &str,
    owner_sub: &str,
    metadata: &Value,
) -> Result<(), DbError> {
    sqlx::query!(
        "INSERT INTO platform.threads (id, agent_id, owner_sub, metadata) VALUES ($1, $2, $3, $4)",
        id,
        agent_id,
        owner_sub,
        metadata
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// # Errors
/// Database errors.
pub async fn get_thread(pool: &PgPool, id: &str) -> Result<Option<ThreadRecord>, DbError> {
    Ok(sqlx::query_as!(
        ThreadRecord,
        "SELECT id, agent_id, owner_sub, provider, metadata, last_run_id, run_count, deleted_at, created_at FROM platform.threads WHERE id = $1",
        id
    )
    .fetch_optional(pool)
    .await?)
}

/// Pin the provider (first run) and record the run. Returns the pinned provider.
///
/// # Errors
/// Database errors.
pub async fn attach_run(
    conn: &mut PgConnection,
    thread_id: &str,
    run_id: &str,
    provider: &str,
) -> Result<String, DbError> {
    Ok(sqlx::query_scalar!(
        r#"UPDATE platform.threads SET provider = COALESCE(provider, $3), last_run_id = $2,
               run_count = run_count + 1, updated_at = now()
           WHERE id = $1 RETURNING provider AS "provider!""#,
        thread_id,
        run_id,
        provider
    )
    .fetch_one(conn)
    .await?)
}

/// # Errors
/// Database errors.
pub async fn delete_thread(pool: &PgPool, id: &str) -> Result<(), DbError> {
    sqlx::query!(
        "UPDATE platform.threads SET deleted_at = now() WHERE id = $1 AND deleted_at IS NULL",
        id
    )
    .execute(pool)
    .await?;
    Ok(())
}
