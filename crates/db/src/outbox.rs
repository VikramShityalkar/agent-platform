//! `platform.outbox`: durable Langfuse deliveries (scores, dataset-run items) so a
//! Langfuse outage never loses a score and never fails a run (doc 06 §7).
//!
//! Producers insert in their own transaction; the worker's drainer claims due rows
//! (`FOR UPDATE SKIP LOCKED`, pushing `next_attempt_at` forward as a lease), delivers
//! them and marks them delivered or reschedules with exponential backoff
//! (1 s → 10 min). After `max_attempts` a row is dead-lettered
//! (`next_attempt_at = 'infinity'`) with an error log.

use std::time::Duration;

use serde_json::Value;
use sqlx::{PgConnection, PgPool};

use crate::DbError;

pub const KIND_SCORE: &str = "score";
pub const KIND_DATASET_RUN_ITEM: &str = "dataset_run_item";

#[derive(Debug, Clone)]
pub struct OutboxRow {
    pub id: i64,
    pub kind: String,
    pub payload: Value,
    pub attempts: i32,
}

/// Insert a delivery. Rows with the same `dedup_key` are inserted once (later producers
/// replace the payload of an undelivered row, so the newest value wins).
///
/// # Errors
/// Database errors.
pub async fn enqueue(
    conn: &mut PgConnection,
    kind: &str,
    payload: &Value,
    dedup_key: Option<&str>,
) -> Result<(), DbError> {
    sqlx::query!(
        r#"INSERT INTO platform.outbox (kind, payload, dedup_key) VALUES ($1, $2, $3)
           ON CONFLICT (dedup_key) DO UPDATE SET payload = EXCLUDED.payload, attempts = 0,
               next_attempt_at = now(), delivered_at = NULL, last_error = NULL"#,
        kind,
        payload,
        dedup_key
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Claim up to `limit` due rows, leasing them for `lease`.
///
/// # Errors
/// Database errors.
pub async fn claim_due(
    pool: &PgPool,
    limit: i64,
    lease: Duration,
) -> Result<Vec<OutboxRow>, DbError> {
    let lease_s = lease.as_secs_f64();
    Ok(sqlx::query_as!(
        OutboxRow,
        r#"UPDATE platform.outbox o SET next_attempt_at = now() + make_interval(secs => $2)
           FROM (SELECT id FROM platform.outbox
                 WHERE delivered_at IS NULL AND next_attempt_at <= now()
                 ORDER BY next_attempt_at LIMIT $1 FOR UPDATE SKIP LOCKED) due
           WHERE o.id = due.id
           RETURNING o.id, o.kind, o.payload, o.attempts"#,
        limit,
        lease_s
    )
    .fetch_all(pool)
    .await?)
}

/// # Errors
/// Database errors.
pub async fn mark_delivered(pool: &PgPool, id: i64) -> Result<(), DbError> {
    sqlx::query!(
        "UPDATE platform.outbox SET delivered_at = now(), attempts = attempts + 1, last_error = NULL WHERE id = $1",
        id
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Backoff after `attempts` failures: 1 s doubling, capped at 10 min.
#[must_use]
pub fn backoff(attempts: i32) -> Duration {
    let exp = u32::try_from(attempts.clamp(0, 20)).unwrap_or(20);
    Duration::from_secs(2u64.saturating_pow(exp).min(600))
}

/// Record a failed attempt. Returns true if the row was dead-lettered.
///
/// # Errors
/// Database errors.
pub async fn mark_failed(
    pool: &PgPool,
    row: &OutboxRow,
    error: &str,
    permanent: bool,
    max_attempts: i32,
) -> Result<bool, DbError> {
    let attempts = row.attempts + 1;
    let dead = permanent || attempts >= max_attempts;
    let delay = backoff(row.attempts).as_secs_f64();
    sqlx::query!(
        r#"UPDATE platform.outbox SET attempts = $2, last_error = $3,
               next_attempt_at = CASE WHEN $4 THEN 'infinity'::timestamptz ELSE now() + make_interval(secs => $5) END
           WHERE id = $1"#,
        row.id,
        attempts,
        error,
        dead,
        delay
    )
    .execute(pool)
    .await?;
    Ok(dead)
}

/// Undelivered rows still eligible for delivery (metrics / tests).
///
/// # Errors
/// Database errors.
pub async fn pending(pool: &PgPool) -> Result<i64, DbError> {
    Ok(sqlx::query_scalar!(
        r#"SELECT count(*) AS "n!" FROM platform.outbox WHERE delivered_at IS NULL AND next_attempt_at < 'infinity'"#
    )
    .fetch_one(pool)
    .await?)
}

/// Delete delivered rows older than `age`.
///
/// # Errors
/// Database errors.
pub async fn purge_delivered(pool: &PgPool, age: Duration) -> Result<u64, DbError> {
    let s = age.as_secs_f64();
    Ok(sqlx::query!(
        "DELETE FROM platform.outbox WHERE delivered_at < now() - make_interval(secs => $1)",
        s
    )
    .execute(pool)
    .await?
    .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff(0), Duration::from_secs(1));
        assert_eq!(backoff(3), Duration::from_secs(8));
        assert_eq!(backoff(10), Duration::from_secs(600));
        assert_eq!(backoff(-1), Duration::from_secs(1));
    }
}
