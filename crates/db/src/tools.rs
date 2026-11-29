//! `platform.tools`.

use platform_core::{agent_config::tool_scope, dto};
use sqlx::{PgConnection, PgPool, types::Json};
use time::OffsetDateTime;

use crate::DbError;

#[derive(Debug, Clone)]
pub struct ToolRecord {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub config_schema: Option<serde_json::Value>,
    pub http_config: Option<serde_json::Value>,
    pub side_effects: String,
    pub delegation: Json<dto::ToolDelegation>,
    pub timeout_ms: i32,
    pub enabled: bool,
    pub keycloak_scope_id: Option<String>,
    pub created_at: OffsetDateTime,
}

impl ToolRecord {
    #[must_use]
    pub fn to_dto(&self) -> dto::Tool {
        dto::Tool {
            id: self.id.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            kind: self.kind.clone(),
            scope: tool_scope(&self.name),
            input_schema: self.input_schema.clone(),
            config_schema: self.config_schema.clone(),
            side_effects: self.side_effects.clone(),
            delegation: self.delegation.0.clone(),
            http: self.http_config.clone(),
            enabled: self.enabled,
            created_at: self.created_at,
        }
    }
}

pub struct BuiltinTool<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub description: &'a str,
    pub input_schema: &'a serde_json::Value,
    pub config_schema: Option<&'a serde_json::Value>,
    pub side_effects: &'a str,
    pub timeout_ms: i32,
    pub keycloak_scope_id: Option<&'a str>,
}

/// Insert or update a built-in tool (code is the source of truth, doc 05 §2).
/// Built-ins are delegable by anyone who may delegate at all (M8): none of them acts
/// on user data, and the gateway still requires the user's delegated scope.
///
/// # Errors
/// Database errors.
pub async fn upsert_builtin(conn: &mut PgConnection, t: &BuiltinTool<'_>) -> Result<(), DbError> {
    sqlx::query!(
        r#"INSERT INTO platform.tools (id, name, kind, description, input_schema, config_schema, side_effects,
                                       delegation, timeout_ms, enabled, keycloak_scope_id)
           VALUES ($1, $2, 'builtin', $3, $4, $5, $6, '{"allowed": true, "required_role": null}', $7, true, $8)
           ON CONFLICT (name) DO UPDATE SET
               description = EXCLUDED.description, input_schema = EXCLUDED.input_schema,
               config_schema = EXCLUDED.config_schema, side_effects = EXCLUDED.side_effects,
               timeout_ms = EXCLUDED.timeout_ms, delegation = EXCLUDED.delegation,
               keycloak_scope_id = COALESCE(EXCLUDED.keycloak_scope_id, platform.tools.keycloak_scope_id),
               row_version = platform.tools.row_version + 1, updated_at = now()
           WHERE platform.tools.kind = 'builtin'"#,
        t.id,
        t.name,
        t.description,
        t.input_schema,
        t.config_schema,
        t.side_effects,
        t.timeout_ms,
        t.keycloak_scope_id
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// # Errors
/// Database errors.
pub async fn list(
    pool: &PgPool,
    enabled: Option<bool>,
    kind: Option<&str>,
) -> Result<Vec<ToolRecord>, DbError> {
    Ok(sqlx::query_as!(
        ToolRecord,
        r#"SELECT id, name, kind, description, input_schema, config_schema, http_config, side_effects,
                  delegation AS "delegation: Json<dto::ToolDelegation>", timeout_ms, enabled,
                  keycloak_scope_id, created_at
           FROM platform.tools
           WHERE ($1::bool IS NULL OR enabled = $1) AND ($2::text IS NULL OR kind = $2)
           ORDER BY name"#,
        enabled,
        kind
    )
    .fetch_all(pool)
    .await?)
}

/// # Errors
/// Database errors.
pub async fn get_by_name(pool: &PgPool, name: &str) -> Result<Option<ToolRecord>, DbError> {
    Ok(sqlx::query_as!(
        ToolRecord,
        r#"SELECT id, name, kind, description, input_schema, config_schema, http_config, side_effects,
                  delegation AS "delegation: Json<dto::ToolDelegation>", timeout_ms, enabled,
                  keycloak_scope_id, created_at
           FROM platform.tools WHERE name = $1"#,
        name
    )
    .fetch_optional(pool)
    .await?)
}

/// Tools with any of `names` (for agent config validation).
///
/// # Errors
/// Database errors.
pub async fn by_names(pool: &PgPool, names: &[String]) -> Result<Vec<ToolRecord>, DbError> {
    Ok(sqlx::query_as!(
        ToolRecord,
        r#"SELECT id, name, kind, description, input_schema, config_schema, http_config, side_effects,
                  delegation AS "delegation: Json<dto::ToolDelegation>", timeout_ms, enabled,
                  keycloak_scope_id, created_at
           FROM platform.tools WHERE name = ANY ($1)"#,
        names
    )
    .fetch_all(pool)
    .await?)
}

pub struct NewHttpTool<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub description: &'a str,
    pub input_schema: &'a serde_json::Value,
    pub http_config: &'a serde_json::Value,
    pub side_effects: &'a str,
    pub delegation: &'a dto::ToolDelegation,
    pub timeout_ms: i32,
    pub keycloak_scope_id: &'a str,
}

/// Register an HTTP tool (doc 04 §5).
///
/// # Errors
/// Unique violation on `name`, or other database errors.
pub async fn insert_http(conn: &mut PgConnection, t: &NewHttpTool<'_>) -> Result<(), DbError> {
    sqlx::query!(
        r#"INSERT INTO platform.tools (id, name, kind, description, input_schema, http_config, side_effects,
                                       delegation, timeout_ms, enabled, keycloak_scope_id)
           VALUES ($1, $2, 'http', $3, $4, $5, $6, $7, $8, true, $9)"#,
        t.id,
        t.name,
        t.description,
        t.input_schema,
        t.http_config,
        t.side_effects,
        Json(t.delegation) as _,
        t.timeout_ms,
        t.keycloak_scope_id
    )
    .execute(conn)
    .await?;
    Ok(())
}

pub struct ToolPatch<'a> {
    pub description: Option<&'a str>,
    pub input_schema: Option<&'a serde_json::Value>,
    pub http_config: Option<&'a serde_json::Value>,
    pub timeout_ms: Option<i32>,
    pub enabled: Option<bool>,
}

/// # Errors
/// Database errors.
pub async fn update(
    conn: &mut PgConnection,
    name: &str,
    p: &ToolPatch<'_>,
) -> Result<bool, DbError> {
    let res = sqlx::query!(
        r#"UPDATE platform.tools SET
               description = COALESCE($2, description),
               input_schema = COALESCE($3, input_schema),
               http_config = COALESCE($4, http_config),
               timeout_ms = COALESCE($5, timeout_ms),
               enabled = COALESCE($6, enabled),
               row_version = row_version + 1, updated_at = now()
           WHERE name = $1"#,
        name,
        p.description,
        p.input_schema,
        p.http_config,
        p.timeout_ms,
        p.enabled
    )
    .execute(conn)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// # Errors
/// Database errors.
pub async fn clear_scope_id(conn: &mut PgConnection, name: &str) -> Result<(), DbError> {
    sqlx::query!(
        "UPDATE platform.tools SET keycloak_scope_id = NULL WHERE name = $1",
        name
    )
    .execute(conn)
    .await?;
    Ok(())
}
