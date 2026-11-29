//! `platform.evaluations`, `platform.evaluation_items` and `platform.feedback` (doc 05).

use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;

use crate::{DbError, decode_cursor};

#[derive(Debug, Clone)]
pub struct EvaluationRecord {
    pub id: String,
    pub agent_id: String,
    pub agent_version: i32,
    pub dataset_name: String,
    pub name: Option<String>,
    pub status: String,
    pub scorers: Value,
    pub thresholds: Value,
    pub concurrency: i32,
    pub repetitions: i32,
    pub allow_side_effects: bool,
    pub progress: Value,
    pub aggregates: Value,
    pub threshold_results: Value,
    pub passed: Option<bool>,
    pub langfuse_dataset_run_name: String,
    pub cost_usd: f64,
    pub tokens: i64,
    pub error: Option<Value>,
    pub created_by: String,
    pub created_at: OffsetDateTime,
    pub finished_at: Option<OffsetDateTime>,
}

impl EvaluationRecord {
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(self.status.as_str(), "succeeded" | "failed" | "cancelled")
    }
}

pub struct NewEvaluation<'a> {
    pub id: &'a str,
    pub agent_id: &'a str,
    pub agent_version: i32,
    pub dataset_name: &'a str,
    pub name: Option<&'a str>,
    pub scorers: &'a Value,
    pub thresholds: &'a Value,
    pub concurrency: i32,
    pub repetitions: i32,
    pub allow_side_effects: bool,
    pub langfuse_dataset_run_name: &'a str,
    pub created_by: &'a str,
}

/// # Errors
/// Database errors.
pub async fn insert(conn: &mut PgConnection, e: &NewEvaluation<'_>) -> Result<(), DbError> {
    sqlx::query!(
        r#"INSERT INTO platform.evaluations (id, agent_id, agent_version, dataset_name, name, status, scorers, thresholds,
               concurrency, repetitions, allow_side_effects, langfuse_dataset_run_name, created_by)
           VALUES ($1, $2, $3, $4, $5, 'queued', $6, $7, $8, $9, $10, $11, $12)"#,
        e.id,
        e.agent_id,
        e.agent_version,
        e.dataset_name,
        e.name,
        e.scorers,
        e.thresholds,
        e.concurrency,
        e.repetitions,
        e.allow_side_effects,
        e.langfuse_dataset_run_name,
        e.created_by
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// # Errors
/// Database errors.
pub async fn get(pool: &PgPool, id: &str) -> Result<Option<EvaluationRecord>, DbError> {
    Ok(sqlx::query_as!(
        EvaluationRecord,
        r#"SELECT id, agent_id, agent_version, dataset_name, name, status, scorers, thresholds, concurrency, repetitions,
                  allow_side_effects, progress, aggregates, threshold_results, passed, langfuse_dataset_run_name,
                  cost_usd::float8 AS "cost_usd!", tokens, error, created_by, created_at, finished_at
           FROM platform.evaluations WHERE id = $1"#,
        id
    )
    .fetch_optional(pool)
    .await?)
}

/// Newest first, `limit + 1` rows.
///
/// # Errors
/// Database errors or a bad cursor.
pub async fn list(
    pool: &PgPool,
    agent_id: Option<&str>,
    status: Option<&str>,
    cursor: Option<&str>,
    limit: i64,
) -> Result<Vec<EvaluationRecord>, DbError> {
    let before = cursor.map(decode_cursor).transpose()?;
    Ok(sqlx::query_as!(
        EvaluationRecord,
        r#"SELECT id, agent_id, agent_version, dataset_name, name, status, scorers, thresholds, concurrency, repetitions,
                  allow_side_effects, progress, aggregates, threshold_results, passed, langfuse_dataset_run_name,
                  cost_usd::float8 AS "cost_usd!", tokens, error, created_by, created_at, finished_at
           FROM platform.evaluations
           WHERE ($1::text IS NULL OR agent_id = $1) AND ($2::text IS NULL OR status = $2)
             AND ($3::text IS NULL OR id < $3)
           ORDER BY id DESC LIMIT $4"#,
        agent_id,
        status,
        before,
        limit + 1
    )
    .fetch_all(pool)
    .await?)
}

/// `queued → running`; true also if it was already running (a resumed job).
///
/// # Errors
/// Database errors.
pub async fn start(pool: &PgPool, id: &str) -> Result<bool, DbError> {
    let res = sqlx::query!(
        "UPDATE platform.evaluations SET status = 'running' WHERE id = $1 AND status IN ('queued', 'running')",
        id
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// # Errors
/// Database errors.
pub async fn status(pool: &PgPool, id: &str) -> Result<Option<String>, DbError> {
    Ok(
        sqlx::query_scalar!("SELECT status FROM platform.evaluations WHERE id = $1", id)
            .fetch_optional(pool)
            .await?,
    )
}

/// # Errors
/// Database errors.
pub async fn set_progress(
    pool: &PgPool,
    id: &str,
    progress: &Value,
    cost_usd: f64,
    tokens: i64,
) -> Result<(), DbError> {
    sqlx::query!(
        "UPDATE platform.evaluations SET progress = $2, cost_usd = $3::float8::numeric, tokens = $4 WHERE id = $1",
        id,
        progress,
        cost_usd,
        tokens
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub struct Outcome<'a> {
    pub status: &'a str,
    pub aggregates: &'a Value,
    pub threshold_results: &'a Value,
    pub passed: Option<bool>,
    pub error: Option<&'a Value>,
}

/// Finish from `queued`/`running`, or store results on an already-cancelled evaluation
/// (status stays `cancelled`). False if it was already finished.
///
/// # Errors
/// Database errors.
pub async fn finish(pool: &PgPool, id: &str, o: &Outcome<'_>) -> Result<bool, DbError> {
    let res = sqlx::query!(
        r#"UPDATE platform.evaluations
           SET status = CASE WHEN status = 'cancelled' THEN 'cancelled' ELSE $2::text END,
               aggregates = $3, threshold_results = $4,
               passed = CASE WHEN status = 'cancelled' THEN NULL ELSE $5::bool END,
               error = $6, finished_at = coalesce(finished_at, now())
           WHERE id = $1 AND (status IN ('queued', 'running') OR (status = 'cancelled' AND aggregates = '{}'::jsonb))"#,
        id,
        o.status,
        o.aggregates,
        o.threshold_results,
        o.passed,
        o.error
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Request cancellation: `queued|running → cancelled`, pending items cancelled.
/// Returns the run ids still in flight (to cancel), or `None` if not cancellable.
///
/// # Errors
/// Database errors.
pub async fn cancel(pool: &PgPool, id: &str) -> Result<Option<Vec<String>>, DbError> {
    let mut tx = pool.begin().await?;
    let res = sqlx::query!(
        "UPDATE platform.evaluations SET status = 'cancelled', finished_at = now() WHERE id = $1 AND status IN ('queued', 'running')",
        id
    )
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(None);
    }
    sqlx::query!(
        "UPDATE platform.evaluation_items SET status = 'cancelled' WHERE evaluation_id = $1 AND status = 'pending'",
        id
    )
    .execute(&mut *tx)
    .await?;
    let running = sqlx::query_scalar!(
        r#"SELECT run_id AS "run_id!" FROM platform.evaluation_items
           WHERE evaluation_id = $1 AND status = 'running' AND run_id IS NOT NULL"#,
        id
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(running))
}

/// The newest evaluation that passed for a version (publish gate helper / tests).
///
/// # Errors
/// Database errors.
pub async fn passed_for(
    pool: &PgPool,
    id: &str,
    agent_id: &str,
    version: i32,
) -> Result<Option<bool>, DbError> {
    Ok(sqlx::query_scalar!(
        r#"SELECT (status = 'succeeded' AND passed IS TRUE) AS "ok!" FROM platform.evaluations
           WHERE id = $1 AND agent_id = $2 AND agent_version = $3"#,
        id,
        agent_id,
        version
    )
    .fetch_optional(pool)
    .await?)
}

// --- items ---------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ItemRecord {
    pub id: i64,
    pub evaluation_id: String,
    pub dataset_item_id: String,
    pub repetition: i32,
    pub input: Value,
    pub expected_output: Option<Value>,
    pub run_id: Option<String>,
    pub status: String,
    pub scores: Value,
    pub error: Option<Value>,
}

pub struct NewItem {
    pub dataset_item_id: String,
    pub repetition: i32,
    pub input: Value,
    pub expected_output: Option<Value>,
}

/// Insert items (idempotent on `(evaluation_id, dataset_item_id, repetition)`).
///
/// # Errors
/// Database errors.
pub async fn insert_items(
    pool: &PgPool,
    evaluation_id: &str,
    items: &[NewItem],
) -> Result<(), DbError> {
    let mut tx = pool.begin().await?;
    for i in items {
        sqlx::query!(
            r#"INSERT INTO platform.evaluation_items (evaluation_id, dataset_item_id, repetition, input, expected_output, status)
               VALUES ($1, $2, $3, $4, $5, 'pending') ON CONFLICT DO NOTHING"#,
            evaluation_id,
            i.dataset_item_id,
            i.repetition,
            i.input,
            i.expected_output
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// # Errors
/// Database errors.
pub async fn items(pool: &PgPool, evaluation_id: &str) -> Result<Vec<ItemRecord>, DbError> {
    Ok(sqlx::query_as!(
        ItemRecord,
        r#"SELECT id, evaluation_id, dataset_item_id, repetition, input, expected_output, run_id, status, scores, error
           FROM platform.evaluation_items WHERE evaluation_id = $1 ORDER BY dataset_item_id, repetition"#,
        evaluation_id
    )
    .fetch_all(pool)
    .await?)
}

/// Attach the run created for a pending item (in the run's transaction).
///
/// # Errors
/// Database errors.
pub async fn set_item_run(
    conn: &mut PgConnection,
    item_id: i64,
    run_id: &str,
) -> Result<bool, DbError> {
    let res = sqlx::query!(
        "UPDATE platform.evaluation_items SET run_id = $2, status = 'running' WHERE id = $1 AND status = 'pending'",
        item_id,
        run_id
    )
    .execute(conn)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Store an item's scores (`scored`) or failure (`failed`).
///
/// # Errors
/// Database errors.
pub async fn finish_item(
    pool: &PgPool,
    item_id: i64,
    status: &str,
    scores: &Value,
    error: Option<&Value>,
) -> Result<(), DbError> {
    sqlx::query!(
        "UPDATE platform.evaluation_items SET status = $2, scores = $3, error = $4 WHERE id = $1",
        item_id,
        status,
        scores,
        error
    )
    .execute(pool)
    .await?;
    Ok(())
}

// --- feedback ------------------------------------------------------------------------------

pub struct NewFeedback<'a> {
    pub id: &'a str,
    pub run_id: &'a str,
    pub name: &'a str,
    pub value: &'a Value,
    pub comment: Option<&'a str>,
    pub author_sub: &'a str,
}

/// # Errors
/// Database errors.
pub async fn insert_feedback(
    conn: &mut PgConnection,
    f: &NewFeedback<'_>,
) -> Result<OffsetDateTime, DbError> {
    Ok(sqlx::query_scalar!(
        r#"INSERT INTO platform.feedback (id, run_id, name, value, comment, author_sub)
           VALUES ($1, $2, $3, $4, $5, $6) RETURNING created_at"#,
        f.id,
        f.run_id,
        f.name,
        f.value,
        f.comment,
        f.author_sub
    )
    .fetch_one(conn)
    .await?)
}
