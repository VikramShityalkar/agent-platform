//! Postgres job queue (ADR-007, doc 05 `jobs`).
//!
//! - **Enqueue** inside the caller's transaction (so "run created ⇔ job exists"),
//!   with `NOTIFY jobs, '<queue>'` delivered on commit.
//! - **Claim** with `FOR UPDATE SKIP LOCKED` and a lease (`locked_until`).
//! - **Heartbeat** extends the lease; **complete** deletes the job; **fail**
//!   retries with a delay or moves the job to `jobs_dead` after `max_attempts`.
//! - **Delay** releases a claimed job untouched (e.g. per-agent concurrency).
//! - Expired leases are reclaimable; for `run` jobs (`max_attempts = 1`) the
//!   worker's sweeper fails the run instead of re-executing it.

use std::time::Duration;

use sqlx::{PgConnection, PgPool, postgres::PgListener};

pub const CHANNEL: &str = "jobs";

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: i64,
    pub queue: String,
    pub kind: String,
    pub payload: serde_json::Value,
    pub attempts: i32,
    pub max_attempts: i32,
}

pub struct NewJob<'a> {
    pub queue: &'a str,
    pub kind: &'a str,
    pub payload: serde_json::Value,
    pub dedup_key: Option<&'a str>,
    pub priority: i16,
    pub max_attempts: i32,
    pub delay: Duration,
}

fn interval(d: Duration) -> f64 {
    d.as_secs_f64()
}

/// Insert a job and notify listeners when the transaction commits. Returns
/// `None` if a job with the same `dedup_key` already exists.
///
/// # Errors
/// Database errors.
pub async fn enqueue(conn: &mut PgConnection, j: &NewJob<'_>) -> Result<Option<i64>, QueueError> {
    let id = sqlx::query_scalar!(
        r#"INSERT INTO platform.jobs (queue, kind, payload, dedup_key, priority, max_attempts, run_after)
           VALUES ($1, $2, $3, $4, $5, $6, now() + make_interval(secs => $7))
           ON CONFLICT (dedup_key) DO NOTHING
           RETURNING id"#,
        j.queue,
        j.kind,
        j.payload,
        j.dedup_key,
        j.priority,
        j.max_attempts,
        interval(j.delay)
    )
    .fetch_optional(&mut *conn)
    .await?;
    sqlx::query!("SELECT pg_notify($1, $2)", CHANNEL, j.queue)
        .execute(conn)
        .await?;
    Ok(id)
}

/// Claim the next ready job of `queue` for `worker` with a lease.
///
/// # Errors
/// Database errors.
pub async fn claim(
    pool: &PgPool,
    queue: &str,
    worker: &str,
    lease: Duration,
) -> Result<Option<Job>, QueueError> {
    Ok(sqlx::query_as!(
        Job,
        r#"UPDATE platform.jobs SET locked_by = $2, locked_until = now() + make_interval(secs => $3),
               attempts = attempts + 1
           WHERE id = (
               SELECT id FROM platform.jobs
               WHERE queue = $1 AND run_after <= now()
                 AND (locked_until IS NULL OR locked_until < now())
               ORDER BY priority, run_after, id
               FOR UPDATE SKIP LOCKED
               LIMIT 1)
           RETURNING id, queue, kind, payload, attempts, max_attempts"#,
        queue,
        worker,
        interval(lease)
    )
    .fetch_optional(pool)
    .await?)
}

/// Extend the lease. Returns false if the job is gone or owned by someone else.
///
/// # Errors
/// Database errors.
pub async fn heartbeat(
    pool: &PgPool,
    id: i64,
    worker: &str,
    lease: Duration,
) -> Result<bool, QueueError> {
    let res = sqlx::query!(
        "UPDATE platform.jobs SET locked_until = now() + make_interval(secs => $3) WHERE id = $1 AND locked_by = $2",
        id,
        worker,
        interval(lease)
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Done: delete the job.
///
/// # Errors
/// Database errors.
pub async fn complete(pool: &PgPool, id: i64) -> Result<(), QueueError> {
    sqlx::query!("DELETE FROM platform.jobs WHERE id = $1", id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Release a claimed job without counting the attempt (e.g. agent at its concurrency limit).
///
/// # Errors
/// Database errors.
pub async fn delay(pool: &PgPool, id: i64, by: Duration) -> Result<(), QueueError> {
    sqlx::query!(
        r#"UPDATE platform.jobs SET locked_by = NULL, locked_until = NULL, attempts = GREATEST(attempts - 1, 0),
               run_after = now() + make_interval(secs => $2)
           WHERE id = $1"#,
        id,
        interval(by)
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Record a failure: retry after `retry_in`, or dead-letter after `max_attempts`.
/// Returns true if the job was dead-lettered.
///
/// # Errors
/// Database errors.
pub async fn fail(
    pool: &PgPool,
    id: i64,
    error: &str,
    retry_in: Duration,
) -> Result<bool, QueueError> {
    let mut tx = pool.begin().await?;
    let dead = sqlx::query_scalar!(
        r#"WITH gone AS (
               DELETE FROM platform.jobs WHERE id = $1 AND attempts >= max_attempts
               RETURNING id, queue, kind, payload, attempts, created_at)
           INSERT INTO platform.jobs_dead (id, queue, kind, payload, attempts, last_error, created_at)
           SELECT id, queue, kind, payload, attempts, $2, created_at FROM gone
           RETURNING id"#,
        id,
        error
    )
    .fetch_optional(&mut *tx)
    .await?
    .is_some();
    if !dead {
        sqlx::query!(
            r#"UPDATE platform.jobs SET locked_by = NULL, locked_until = NULL, last_error = $2,
                   run_after = now() + make_interval(secs => $3)
               WHERE id = $1"#,
            id,
            error,
            interval(retry_in)
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(dead)
}

/// Delete a job by dedup key if it is not currently claimed (cancel of a queued run).
/// Returns true if deleted.
///
/// # Errors
/// Database errors.
pub async fn delete_unclaimed(
    conn: &mut PgConnection,
    dedup_key: &str,
) -> Result<bool, QueueError> {
    let res = sqlx::query!(
        "DELETE FROM platform.jobs WHERE dedup_key = $1 AND (locked_until IS NULL OR locked_until < now())",
        dedup_key
    )
    .execute(conn)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// `run` jobs whose lease expired (their worker died). Returns `(job id, payload)`.
///
/// # Errors
/// Database errors.
pub async fn expired(
    pool: &PgPool,
    queue: &str,
    kind: &str,
) -> Result<Vec<(i64, serde_json::Value)>, QueueError> {
    let rows = sqlx::query!(
        "SELECT id, payload FROM platform.jobs WHERE queue = $1 AND kind = $2 AND locked_until IS NOT NULL AND locked_until < now()",
        queue,
        kind
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.id, r.payload)).collect())
}

/// Ready jobs in a queue (KEDA-style depth metric).
///
/// # Errors
/// Database errors.
pub async fn depth(pool: &PgPool, queue: &str) -> Result<i64, QueueError> {
    Ok(sqlx::query_scalar!(
        r#"SELECT count(*) AS "n!" FROM platform.jobs WHERE queue = $1 AND locked_until IS NULL"#,
        queue
    )
    .fetch_one(pool)
    .await?)
}

/// Wakes idle claim loops on `NOTIFY jobs`, with a poll fallback.
pub struct Waker {
    listener: Option<PgListener>,
    poll: Duration,
}

impl Waker {
    /// # Errors
    /// Database errors while connecting/listening (callers may fall back to polling).
    pub async fn connect(pool: &PgPool, poll: Duration) -> Result<Self, QueueError> {
        let mut listener = PgListener::connect_with(pool).await?;
        listener.listen(CHANNEL).await?;
        Ok(Self {
            listener: Some(listener),
            poll,
        })
    }

    #[must_use]
    pub fn polling(poll: Duration) -> Self {
        Self {
            listener: None,
            poll,
        }
    }

    /// Wait for a notification for `queue` or the poll interval, whichever comes first.
    pub async fn wait(&mut self, queue: &str) {
        let Some(l) = self.listener.as_mut() else {
            tokio::time::sleep(self.poll).await;
            return;
        };
        let deadline = tokio::time::sleep(self.poll);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                () = &mut deadline => return,
                n = l.recv() => match n {
                    Ok(n) if n.payload() == queue => return,
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!(error = %e, "LISTEN connection lost; polling");
                        self.listener = None;
                        return;
                    }
                },
            }
        }
    }
}
