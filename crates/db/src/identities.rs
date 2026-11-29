//! `platform.agent_identities`. Secrets are stored only as AES-GCM ciphertext.

use platform_core::dto;
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;

use crate::DbError;

#[derive(Debug, Clone)]
pub struct IdentityRecord {
    pub agent_id: String,
    pub client_id: String,
    pub keycloak_client_uuid: Option<String>,
    pub service_account_sub: Option<String>,
    pub status: String,
    pub credential_type: String,
    pub secret_ciphertext: Option<Vec<u8>>,
    pub kek_id: Option<String>,
    pub credential_rotated_at: Option<OffsetDateTime>,
    pub allowed_scopes: Vec<String>,
    pub last_synced_at: Option<OffsetDateTime>,
    pub last_token_issued_at: Option<OffsetDateTime>,
    pub disabled_reason: Option<String>,
    pub drift_details: Option<serde_json::Value>,
}

impl IdentityRecord {
    #[must_use]
    pub fn to_dto(&self) -> dto::AgentIdentity {
        dto::AgentIdentity {
            summary: dto::AgentIdentitySummary {
                client_id: self.client_id.clone(),
                status: self.status.clone(),
                allowed_scopes: self.allowed_scopes.clone(),
                credential_type: self.credential_type.clone(),
                credential_rotated_at: self.credential_rotated_at,
            },
            keycloak_client_uuid: self.keycloak_client_uuid.clone(),
            service_account_sub: self.service_account_sub.clone(),
            last_token_issued_at: self.last_token_issued_at,
            last_synced_at: self.last_synced_at,
            disabled_reason: self.disabled_reason.clone(),
            drift: self.drift_details.clone(),
        }
    }
}

/// # Errors
/// Database errors.
pub async fn insert(
    conn: &mut PgConnection,
    agent_id: &str,
    client_id: &str,
) -> Result<(), DbError> {
    sqlx::query!(
        "INSERT INTO platform.agent_identities (agent_id, client_id, status) VALUES ($1, $2, 'provisioning')",
        agent_id,
        client_id
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// # Errors
/// Database errors.
pub async fn get(pool: &PgPool, agent_id: &str) -> Result<Option<IdentityRecord>, DbError> {
    Ok(sqlx::query_as!(
        IdentityRecord,
        r#"SELECT agent_id, client_id, keycloak_client_uuid, service_account_sub, status, credential_type,
                  secret_ciphertext, kek_id, credential_rotated_at, allowed_scopes, last_synced_at,
                  last_token_issued_at, disabled_reason, drift_details
           FROM platform.agent_identities WHERE agent_id = $1"#,
        agent_id
    )
    .fetch_optional(pool)
    .await?)
}

/// All identities (reconciler).
///
/// # Errors
/// Database errors.
pub async fn list_all(pool: &PgPool) -> Result<Vec<IdentityRecord>, DbError> {
    Ok(sqlx::query_as!(
        IdentityRecord,
        r#"SELECT agent_id, client_id, keycloak_client_uuid, service_account_sub, status, credential_type,
                  secret_ciphertext, kek_id, credential_rotated_at, allowed_scopes, last_synced_at,
                  last_token_issued_at, disabled_reason, drift_details
           FROM platform.agent_identities ORDER BY agent_id"#
    )
    .fetch_all(pool)
    .await?)
}

pub struct Provisioned<'a> {
    pub keycloak_client_uuid: &'a str,
    pub service_account_sub: &'a str,
    pub secret_ciphertext: &'a [u8],
    pub kek_id: &'a str,
    pub allowed_scopes: &'a [String],
}

/// Record a successful provisioning: status `active`, encrypted secret, synced ceiling.
///
/// # Errors
/// Database errors.
pub async fn mark_provisioned(
    conn: &mut PgConnection,
    agent_id: &str,
    p: &Provisioned<'_>,
) -> Result<(), DbError> {
    sqlx::query!(
        r#"UPDATE platform.agent_identities SET
               keycloak_client_uuid = $2, service_account_sub = $3, secret_ciphertext = $4, kek_id = $5,
               allowed_scopes = $6, status = 'active', credential_rotated_at = now(), last_synced_at = now(),
               disabled_reason = NULL, drift_details = NULL, row_version = row_version + 1, updated_at = now()
           WHERE agent_id = $1"#,
        agent_id,
        p.keycloak_client_uuid,
        p.service_account_sub,
        p.secret_ciphertext,
        p.kek_id,
        p.allowed_scopes
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// # Errors
/// Database errors.
pub async fn set_status(
    conn: &mut PgConnection,
    agent_id: &str,
    status: &str,
    disabled_reason: Option<&str>,
    drift_details: Option<&serde_json::Value>,
) -> Result<(), DbError> {
    sqlx::query!(
        r#"UPDATE platform.agent_identities SET status = $2, disabled_reason = $3, drift_details = $4,
               row_version = row_version + 1, updated_at = now()
           WHERE agent_id = $1"#,
        agent_id,
        status,
        disabled_reason,
        drift_details
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// # Errors
/// Database errors.
pub async fn set_secret(
    conn: &mut PgConnection,
    agent_id: &str,
    ciphertext: &[u8],
    kek_id: &str,
) -> Result<(), DbError> {
    sqlx::query!(
        r#"UPDATE platform.agent_identities SET secret_ciphertext = $2, kek_id = $3, credential_rotated_at = now(),
               row_version = row_version + 1, updated_at = now()
           WHERE agent_id = $1"#,
        agent_id,
        ciphertext,
        kek_id
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// # Errors
/// Database errors.
pub async fn set_allowed_scopes(
    conn: &mut PgConnection,
    agent_id: &str,
    scopes: &[String],
) -> Result<(), DbError> {
    sqlx::query!(
        r#"UPDATE platform.agent_identities SET allowed_scopes = $2, last_synced_at = now(),
               row_version = row_version + 1, updated_at = now()
           WHERE agent_id = $1"#,
        agent_id,
        scopes
    )
    .execute(conn)
    .await?;
    Ok(())
}
