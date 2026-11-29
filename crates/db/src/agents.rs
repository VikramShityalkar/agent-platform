//! `platform.agents` (+ identity summary join for API responses).

use platform_core::dto;
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;

use crate::{DbError, decode_cursor};

/// An agent joined with its identity summary.
#[derive(Debug, Clone)]
pub struct AgentRecord {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub description: Option<String>,
    pub status: String,
    pub owner_sub: String,
    pub owner_username: Option<String>,
    pub published_version: Option<i32>,
    pub latest_version: i32,
    pub max_concurrency: i32,
    pub row_version: i32,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub client_id: String,
    pub identity_status: String,
    pub allowed_scopes: Vec<String>,
    pub credential_type: String,
    pub credential_rotated_at: Option<OffsetDateTime>,
}

impl AgentRecord {
    #[must_use]
    pub fn etag(&self) -> String {
        format!("W/\"{}\"", self.row_version)
    }

    #[must_use]
    pub fn to_dto(&self) -> dto::Agent {
        dto::Agent {
            id: self.id.clone(),
            name: self.name.clone(),
            slug: self.slug.clone(),
            description: self.description.clone(),
            status: self.status.clone(),
            owner: dto::Owner {
                sub: self.owner_sub.clone(),
                username: self.owner_username.clone(),
            },
            published_version: self.published_version,
            latest_version: self.latest_version,
            max_concurrency: self.max_concurrency,
            identity: dto::AgentIdentitySummary {
                client_id: self.client_id.clone(),
                status: self.identity_status.clone(),
                allowed_scopes: self.allowed_scopes.clone(),
                credential_type: self.credential_type.clone(),
                credential_rotated_at: self.credential_rotated_at,
            },
            created_at: self.created_at,
            updated_at: self.updated_at,
            etag: self.etag(),
        }
    }
}

pub struct NewAgent<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub slug: &'a str,
    pub description: Option<&'a str>,
    pub owner_sub: &'a str,
    pub owner_username: Option<&'a str>,
    pub max_concurrency: i32,
}

/// Insert in status `provisioning`.
///
/// # Errors
/// Unique violations on `slug` or `(owner_sub, name)` surface as [`DbError::Sqlx`].
pub async fn insert(conn: &mut PgConnection, a: &NewAgent<'_>) -> Result<(), DbError> {
    sqlx::query!(
        r#"INSERT INTO platform.agents (id, name, slug, description, status, owner_sub, owner_username, max_concurrency)
           VALUES ($1, $2, $3, $4, 'provisioning', $5, $6, $7)"#,
        a.id,
        a.name,
        a.slug,
        a.description,
        a.owner_sub,
        a.owner_username,
        a.max_concurrency
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// # Errors
/// Database errors.
pub async fn get(pool: &PgPool, id: &str) -> Result<Option<AgentRecord>, DbError> {
    Ok(sqlx::query_as!(
        AgentRecord,
        r#"SELECT a.id, a.name, a.slug, a.description, a.status, a.owner_sub, a.owner_username,
                  a.published_version, a.latest_version, a.max_concurrency, a.row_version,
                  a.created_at, a.updated_at,
                  i.client_id, i.status AS identity_status, i.allowed_scopes,
                  i.credential_type, i.credential_rotated_at
           FROM platform.agents a JOIN platform.agent_identities i ON i.agent_id = a.id
           WHERE a.id = $1"#,
        id
    )
    .fetch_optional(pool)
    .await?)
}

/// Lock the agent row for the rest of the transaction.
///
/// # Errors
/// Database errors.
pub async fn lock(conn: &mut PgConnection, id: &str) -> Result<Option<i32>, DbError> {
    let row = sqlx::query!(
        "SELECT row_version FROM platform.agents WHERE id = $1 FOR UPDATE",
        id
    )
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|r| r.row_version))
}

#[derive(Debug, Default)]
pub struct ListFilter {
    pub status: Option<String>,
    pub owner_sub: Option<String>,
    /// Name prefix (case-insensitive).
    pub q: Option<String>,
    pub cursor: Option<String>,
}

/// Newest first; fetches `limit + 1` rows so the caller can build a page.
///
/// # Errors
/// Database errors or a bad cursor.
pub async fn list(pool: &PgPool, f: &ListFilter, limit: i64) -> Result<Vec<AgentRecord>, DbError> {
    let before = f.cursor.as_deref().map(decode_cursor).transpose()?;
    let prefix = f.q.as_ref().map(|q| {
        let escaped = q
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        format!("{escaped}%")
    });
    Ok(sqlx::query_as!(
        AgentRecord,
        r#"SELECT a.id, a.name, a.slug, a.description, a.status, a.owner_sub, a.owner_username,
                  a.published_version, a.latest_version, a.max_concurrency, a.row_version,
                  a.created_at, a.updated_at,
                  i.client_id, i.status AS identity_status, i.allowed_scopes,
                  i.credential_type, i.credential_rotated_at
           FROM platform.agents a JOIN platform.agent_identities i ON i.agent_id = a.id
           WHERE ($1::text IS NULL OR a.status = $1)
             AND ($2::text IS NULL OR a.owner_sub = $2)
             AND ($3::text IS NULL OR a.name ILIKE $3)
             AND ($4::text IS NULL OR a.id < $4)
           ORDER BY a.id DESC
           LIMIT $5"#,
        f.status,
        f.owner_sub,
        prefix,
        before,
        limit + 1
    )
    .fetch_all(pool)
    .await?)
}

pub struct AgentPatch<'a> {
    pub name: Option<&'a str>,
    pub description: Option<Option<&'a str>>,
    pub max_concurrency: Option<i32>,
}

/// Apply a patch if `expected_row_version` matches (or is `None`).
///
/// # Errors
/// [`DbError::Conflict`] on a version mismatch or missing row.
pub async fn update(
    conn: &mut PgConnection,
    id: &str,
    patch: &AgentPatch<'_>,
    expected_row_version: Option<i32>,
) -> Result<(), DbError> {
    let set_description = patch.description.is_some();
    let description = patch.description.flatten();
    let res = sqlx::query!(
        r#"UPDATE platform.agents SET
               name = COALESCE($2, name),
               description = CASE WHEN $3 THEN $4 ELSE description END,
               max_concurrency = COALESCE($5, max_concurrency),
               row_version = row_version + 1,
               updated_at = now()
           WHERE id = $1 AND ($6::int IS NULL OR row_version = $6)"#,
        id,
        patch.name,
        set_description,
        description,
        patch.max_concurrency,
        expected_row_version
    )
    .execute(conn)
    .await?;
    if res.rows_affected() == 1 {
        Ok(())
    } else {
        Err(DbError::Conflict)
    }
}

/// # Errors
/// Database errors.
pub async fn set_status(conn: &mut PgConnection, id: &str, status: &str) -> Result<(), DbError> {
    sqlx::query!(
        r#"UPDATE platform.agents SET status = $2, row_version = row_version + 1, updated_at = now(),
               archived_at = CASE WHEN $2 = 'archived' THEN now() ELSE archived_at END
           WHERE id = $1"#,
        id,
        status
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// # Errors
/// Database errors.
pub async fn slug_taken(pool: &PgPool, slug: &str) -> Result<bool, DbError> {
    Ok(sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM platform.agents WHERE slug = $1) AS "exists!""#,
        slug
    )
    .fetch_one(pool)
    .await?)
}
