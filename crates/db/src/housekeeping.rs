//! Routine cleanup the application role may do itself (M9, doc 05 §5).
//!
//! Content and audit retention touch append-only tables (`run_messages`,
//! `audit_log`, `tool_call_audit`) whose `DELETE` is revoked from `platform_app`;
//! that runs as `platform_migrator` via `platformctl retention`, never here.

use std::time::Duration;

use sqlx::PgPool;

use crate::DbError;

/// Delete idempotency keys older than `age` (doc 05: purge > 24 h).
///
/// # Errors
/// Database errors.
pub async fn purge_idempotency_keys(pool: &PgPool, age: Duration) -> Result<u64, DbError> {
    let s = age.as_secs_f64();
    Ok(sqlx::query!(
        "DELETE FROM platform.idempotency_keys WHERE created_at < now() - make_interval(secs => $1)",
        s
    )
    .execute(pool)
    .await?
    .rows_affected())
}

/// Delete dead-lettered jobs older than `age` (kept meanwhile for inspection).
///
/// # Errors
/// Database errors.
pub async fn purge_dead_jobs(pool: &PgPool, age: Duration) -> Result<u64, DbError> {
    let s = age.as_secs_f64();
    Ok(sqlx::query!(
        "DELETE FROM platform.jobs_dead WHERE died_at < now() - make_interval(secs => $1)",
        s
    )
    .execute(pool)
    .await?
    .rows_affected())
}

/// Ready (unlocked, due) jobs per queue, and the dead-letter count.
///
/// # Errors
/// Database errors.
pub async fn queue_depths(pool: &PgPool) -> Result<(Vec<(String, i64)>, i64), DbError> {
    let ready = sqlx::query!(
        r#"SELECT queue, count(*) AS "n!" FROM platform.jobs
           WHERE locked_until IS NULL AND run_after <= now() GROUP BY queue"#
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| (r.queue, r.n))
    .collect();
    let dead = sqlx::query_scalar!(r#"SELECT count(*) AS "n!" FROM platform.jobs_dead"#)
        .fetch_one(pool)
        .await?;
    Ok((ready, dead))
}
