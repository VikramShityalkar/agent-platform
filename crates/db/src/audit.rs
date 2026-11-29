//! Append-only `platform.audit_log` (doc 05 §2). `details` must never contain secrets.

use sqlx::{PgConnection, PgPool};

use crate::DbError;

pub struct AuditEntry<'a> {
    pub actor_type: &'a str,
    pub actor_sub: &'a str,
    pub action: &'a str,
    pub resource_type: &'a str,
    pub resource_id: &'a str,
    pub request_id: Option<&'a str>,
    pub details: serde_json::Value,
}

/// # Errors
/// Database errors.
pub async fn record(conn: &mut PgConnection, e: &AuditEntry<'_>) -> Result<(), DbError> {
    sqlx::query!(
        r#"INSERT INTO platform.audit_log (actor_type, actor_sub, action, resource_type, resource_id, request_id, details)
           VALUES ($1, $2, $3, $4, $5, $6, $7)"#,
        e.actor_type,
        e.actor_sub,
        e.action,
        e.resource_type,
        e.resource_id,
        e.request_id,
        e.details
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Actions recorded for a resource, oldest first (tests and ops).
///
/// # Errors
/// Database errors.
pub async fn actions_for(
    pool: &PgPool,
    resource_type: &str,
    resource_id: &str,
) -> Result<Vec<String>, DbError> {
    Ok(sqlx::query_scalar!(
        "SELECT action FROM platform.audit_log WHERE resource_type = $1 AND resource_id = $2 ORDER BY id",
        resource_type,
        resource_id
    )
    .fetch_all(pool)
    .await?)
}
