//! Idempotency keys (doc 04 §1.2): same principal + endpoint + key within 24 h
//! replays the stored response; a different body is a conflict.

use sqlx::PgPool;

use crate::DbError;

#[derive(Debug, PartialEq, Eq)]
pub enum Begin {
    /// First time: the caller performs the request, then calls [`finish`] (or [`abandon`]).
    Proceed,
    /// Completed before with the same body: replay this.
    Replay {
        status: u16,
        body: serde_json::Value,
    },
    /// Same key with a different body, or the first request is still in flight.
    Conflict { in_flight: bool },
}

/// Claim the key, or report what happened before.
///
/// # Errors
/// Database errors.
pub async fn begin(
    pool: &PgPool,
    sub: &str,
    endpoint: &str,
    key: &str,
    body_hash: &str,
) -> Result<Begin, DbError> {
    // Expired keys don't count.
    sqlx::query!(
        "DELETE FROM platform.idempotency_keys WHERE principal_sub = $1 AND endpoint = $2 AND key = $3
         AND created_at < now() - interval '24 hours'",
        sub,
        endpoint,
        key
    )
    .execute(pool)
    .await?;
    let inserted = sqlx::query!(
        "INSERT INTO platform.idempotency_keys (principal_sub, endpoint, key, body_hash) VALUES ($1, $2, $3, $4)
         ON CONFLICT DO NOTHING",
        sub,
        endpoint,
        key,
        body_hash
    )
    .execute(pool)
    .await?
    .rows_affected();
    if inserted == 1 {
        return Ok(Begin::Proceed);
    }
    let row = sqlx::query!(
        "SELECT body_hash, response_status, response_body FROM platform.idempotency_keys
         WHERE principal_sub = $1 AND endpoint = $2 AND key = $3",
        sub,
        endpoint,
        key
    )
    .fetch_one(pool)
    .await?;
    if row.body_hash != body_hash {
        return Ok(Begin::Conflict { in_flight: false });
    }
    match (row.response_status, row.response_body) {
        (Some(status), Some(body)) => Ok(Begin::Replay {
            status: u16::try_from(status).unwrap_or(500),
            body,
        }),
        _ => Ok(Begin::Conflict { in_flight: true }),
    }
}

/// Store the response for replay.
///
/// # Errors
/// Database errors.
pub async fn finish(
    pool: &PgPool,
    sub: &str,
    endpoint: &str,
    key: &str,
    status: u16,
    body: &serde_json::Value,
) -> Result<(), DbError> {
    sqlx::query!(
        "UPDATE platform.idempotency_keys SET response_status = $4, response_body = $5
         WHERE principal_sub = $1 AND endpoint = $2 AND key = $3",
        sub,
        endpoint,
        key,
        i32::from(status),
        body
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Release a claimed key without a stored response (request failed before any side effect).
///
/// # Errors
/// Database errors.
pub async fn abandon(pool: &PgPool, sub: &str, endpoint: &str, key: &str) -> Result<(), DbError> {
    sqlx::query!(
        "DELETE FROM platform.idempotency_keys WHERE principal_sub = $1 AND endpoint = $2 AND key = $3
         AND response_status IS NULL",
        sub,
        endpoint,
        key
    )
    .execute(pool)
    .await?;
    Ok(())
}
