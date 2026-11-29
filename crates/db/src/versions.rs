//! `platform.agent_versions`.

use platform_core::{agent_config::AgentConfig, dto};
use sqlx::{PgConnection, PgPool, types::Json};
use time::OffsetDateTime;

use crate::DbError;

#[derive(Debug, Clone)]
pub struct VersionRecord {
    pub agent_id: String,
    pub version: i32,
    pub status: String,
    pub config: Json<AgentConfig>,
    pub config_hash: String,
    pub tool_scopes: Vec<String>,
    pub notes: Option<String>,
    pub created_by: String,
    pub created_at: OffsetDateTime,
    pub published_at: Option<OffsetDateTime>,
}

impl VersionRecord {
    #[must_use]
    pub fn to_dto(&self) -> dto::AgentVersion {
        dto::AgentVersion {
            agent_id: self.agent_id.clone(),
            version: self.version,
            status: self.status.clone(),
            config: self.config.0.clone(),
            config_hash: self.config_hash.clone(),
            created_by: self.created_by.clone(),
            created_at: self.created_at,
            published_at: self.published_at,
            notes: self.notes.clone(),
        }
    }
}

/// Insert the next version (`latest_version + 1`) as `draft`. Returns its number.
///
/// # Errors
/// Database errors.
pub async fn insert_next(
    conn: &mut PgConnection,
    agent_id: &str,
    config: &AgentConfig,
    notes: Option<&str>,
    created_by: &str,
) -> Result<i32, DbError> {
    let version = sqlx::query_scalar!(
        r#"UPDATE platform.agents SET latest_version = latest_version + 1, row_version = row_version + 1,
               updated_at = now()
           WHERE id = $1 RETURNING latest_version"#,
        agent_id
    )
    .fetch_one(&mut *conn)
    .await?;
    let scopes = config.tool_scopes();
    sqlx::query!(
        r#"INSERT INTO platform.agent_versions (agent_id, version, status, config, config_hash, tool_scopes, notes, created_by)
           VALUES ($1, $2, 'draft', $3, $4, $5, $6, $7)"#,
        agent_id,
        version,
        Json(config) as _,
        config.config_hash(),
        &scopes,
        notes,
        created_by
    )
    .execute(conn)
    .await?;
    Ok(version)
}

/// # Errors
/// Database errors.
pub async fn get(
    pool: &PgPool,
    agent_id: &str,
    version: i32,
) -> Result<Option<VersionRecord>, DbError> {
    Ok(sqlx::query_as!(
        VersionRecord,
        r#"SELECT agent_id, version, status, config AS "config: Json<AgentConfig>", config_hash,
                  tool_scopes, notes, created_by, created_at, published_at
           FROM platform.agent_versions WHERE agent_id = $1 AND version = $2"#,
        agent_id,
        version
    )
    .fetch_optional(pool)
    .await?)
}

/// Newest first, `limit + 1` rows; `before` is an exclusive upper bound on `version`.
///
/// # Errors
/// Database errors.
pub async fn list(
    pool: &PgPool,
    agent_id: &str,
    before: Option<i32>,
    limit: i64,
) -> Result<Vec<VersionRecord>, DbError> {
    Ok(sqlx::query_as!(
        VersionRecord,
        r#"SELECT agent_id, version, status, config AS "config: Json<AgentConfig>", config_hash,
                  tool_scopes, notes, created_by, created_at, published_at
           FROM platform.agent_versions
           WHERE agent_id = $1 AND ($2::int IS NULL OR version < $2)
           ORDER BY version DESC LIMIT $3"#,
        agent_id,
        before,
        limit + 1
    )
    .fetch_all(pool)
    .await?)
}

/// Publish `version`: the previous published version becomes `superseded`.
/// Caller holds the agent row lock.
///
/// # Errors
/// Database errors.
pub async fn publish(conn: &mut PgConnection, agent_id: &str, version: i32) -> Result<(), DbError> {
    sqlx::query!(
        r#"UPDATE platform.agent_versions SET status = 'superseded'
           WHERE agent_id = $1 AND status = 'published' AND version <> $2"#,
        agent_id,
        version
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        r#"UPDATE platform.agent_versions SET status = 'published', published_at = now()
           WHERE agent_id = $1 AND version = $2"#,
        agent_id,
        version
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        r#"UPDATE platform.agents SET published_version = $2, row_version = row_version + 1, updated_at = now()
           WHERE id = $1"#,
        agent_id,
        version
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// # Errors
/// Database errors.
pub async fn retire(conn: &mut PgConnection, agent_id: &str, version: i32) -> Result<(), DbError> {
    sqlx::query!(
        r#"UPDATE platform.agent_versions SET status = 'retired', retired_at = now()
           WHERE agent_id = $1 AND version = $2"#,
        agent_id,
        version
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// The agent's scope ceiling: union of `tool_scopes` over all **non-retired**
/// versions (draft, published, superseded — superseded versions stay runnable
/// when pinned; doc 02 §3.3 as revised at M2). Sorted, unique.
///
/// # Errors
/// Database errors.
pub async fn ceiling(conn: &mut PgConnection, agent_id: &str) -> Result<Vec<String>, DbError> {
    Ok(sqlx::query_scalar!(
        r#"SELECT DISTINCT s AS "s!" FROM platform.agent_versions, unnest(tool_scopes) AS s
           WHERE agent_id = $1 AND status <> 'retired' ORDER BY 1"#,
        agent_id
    )
    .fetch_all(conn)
    .await?)
}

/// Non-retired versions that bind `tool_name` (for `409 tool_in_use`).
///
/// # Errors
/// Database errors.
pub async fn count_using_scope(pool: &PgPool, scope: &str) -> Result<i64, DbError> {
    Ok(sqlx::query_scalar!(
        r#"SELECT count(*) AS "n!" FROM platform.agent_versions
           WHERE status <> 'retired' AND $1 = ANY (tool_scopes)"#,
        scope
    )
    .fetch_one(pool)
    .await?)
}
