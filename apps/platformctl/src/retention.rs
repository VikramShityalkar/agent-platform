//! `platformctl retention`: data retention per doc 05 §5 (M9).
//!
//! Runs as `platform_migrator` (`DATABASE_MIGRATOR_URL`) because the tables it
//! prunes — `run_messages`, `audit_log`, `tool_call_audit` — are append-only for
//! the application role. Schedule it daily (cron / Kubernetes `CronJob`); see
//! `docs/runbooks/retention.md`.
//!
//! 1. **Content**: `run_messages` and `run_steps` of runs finished more than
//!    `content_days` ago (run rows keep status, usage and cost).
//! 2. **Audit**: `audit_log` and `tool_call_audit` rows older than `audit_days`.
//! 3. **Archived agents**: Keycloak clients of agents archived more than
//!    `archived_agent_days` ago are deleted, and the encrypted secret is wiped.

use anyhow::{Context, bail};
use keycloak_admin::{
    KcError, KeycloakAdmin, provisioner::ProvisionError, provisioner::Provisioner,
};
use platform_core::config::Config;
use sqlx::{Connection, PgConnection, Row};

/// Retention windows. Floors stop a typo from wiping recent data.
#[derive(Debug, Clone, Copy)]
pub struct Windows {
    pub content_days: u32,
    pub audit_days: u32,
    pub archived_agent_days: u32,
}

pub const MIN_CONTENT_DAYS: u32 = 1;
pub const MIN_AUDIT_DAYS: u32 = 30;
pub const MIN_ARCHIVED_AGENT_DAYS: u32 = 1;

impl Windows {
    /// # Errors
    /// A window below its floor.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.content_days < MIN_CONTENT_DAYS {
            bail!("--content-days must be at least {MIN_CONTENT_DAYS}");
        }
        if self.audit_days < MIN_AUDIT_DAYS {
            bail!("--audit-days must be at least {MIN_AUDIT_DAYS}");
        }
        if self.archived_agent_days < MIN_ARCHIVED_AGENT_DAYS {
            bail!("--archived-agent-days must be at least {MIN_ARCHIVED_AGENT_DAYS}");
        }
        Ok(())
    }
}

const CONTENT_RUNS: &str = "SELECT id FROM platform.runs
     WHERE finished_at < now() - make_interval(days => $1)";

pub async fn run(
    config: &Config,
    http: &reqwest::Client,
    w: Windows,
    dry_run: bool,
) -> anyhow::Result<()> {
    w.validate()?;
    let url = std::env::var("DATABASE_MIGRATOR_URL")
        .context("DATABASE_MIGRATOR_URL is not set (retention runs as platform_migrator)")?;
    let mut conn = PgConnection::connect(&url)
        .await
        .context("connecting as migrator")?;
    let verb = if dry_run { "would delete" } else { "deleted" };
    let days = |d: u32| i32::try_from(d).unwrap_or(i32::MAX);

    // 1. Content.
    for table in ["run_messages", "run_steps"] {
        let n = if dry_run {
            let q =
                format!("SELECT count(*) FROM platform.{table} WHERE run_id IN ({CONTENT_RUNS})");
            sqlx::query_scalar::<_, i64>(&q)
                .bind(days(w.content_days))
                .fetch_one(&mut conn)
                .await?
                .cast_unsigned()
        } else {
            let q = format!("DELETE FROM platform.{table} WHERE run_id IN ({CONTENT_RUNS})");
            sqlx::query(&q)
                .bind(days(w.content_days))
                .execute(&mut conn)
                .await?
                .rows_affected()
        };
        println!(
            "  ✓ {table}: {verb} {n} rows (runs finished > {} days ago)",
            w.content_days
        );
    }

    // 2. Audit.
    for table in ["audit_log", "tool_call_audit"] {
        let n = if dry_run {
            let q = format!(
                "SELECT count(*) FROM platform.{table} WHERE ts < now() - make_interval(days => $1)"
            );
            sqlx::query_scalar::<_, i64>(&q)
                .bind(days(w.audit_days))
                .fetch_one(&mut conn)
                .await?
                .cast_unsigned()
        } else {
            let q = format!(
                "DELETE FROM platform.{table} WHERE ts < now() - make_interval(days => $1)"
            );
            sqlx::query(&q)
                .bind(days(w.audit_days))
                .execute(&mut conn)
                .await?
                .rows_affected()
        };
        println!(
            "  ✓ {table}: {verb} {n} rows (older than {} days)",
            w.audit_days
        );
    }

    // 3. Archived agents' Keycloak clients.
    let rows = sqlx::query(
        "SELECT i.agent_id, i.keycloak_client_uuid FROM platform.agent_identities i
           JOIN platform.agents a ON a.id = i.agent_id
          WHERE a.status = 'archived' AND i.keycloak_client_uuid IS NOT NULL
            AND a.archived_at < now() - make_interval(days => $1)",
    )
    .bind(days(w.archived_agent_days))
    .fetch_all(&mut conn)
    .await?;
    if rows.is_empty() {
        println!(
            "  ✓ archived agents: none past {} days",
            w.archived_agent_days
        );
        return Ok(());
    }
    if dry_run {
        println!(
            "  ✓ archived agents: {verb} {} Keycloak clients (archived > {} days ago)",
            rows.len(),
            w.archived_agent_days
        );
        return Ok(());
    }
    let secret = config.keycloak.provisioner_client_secret.clone().context(
        "KEYCLOAK_PROVISIONER_CLIENT_SECRET is required to delete archived agents' clients",
    )?;
    let provisioner = Provisioner::new(KeycloakAdmin::new(
        http.clone(),
        config.keycloak.internal_url.as_str(),
        &config.keycloak.realm,
        keycloak_admin::AdminAuth::ClientCredentials {
            client_id: config.keycloak.provisioner_client_id.clone(),
            secret,
        },
    ));
    let mut deleted = 0usize;
    for row in rows {
        let agent_id: String = row.get(0);
        let uuid: String = row.get(1);
        match provisioner.delete(&uuid).await {
            Ok(()) | Err(ProvisionError::Keycloak(KcError::NotFound(_))) => {}
            Err(e) => {
                // The guard refusing (not an agent client) lands here too: never forced.
                eprintln!("  ✗ {agent_id}: Keycloak delete failed: {e}");
                continue;
            }
        }
        let mut tx = conn.begin().await?;
        sqlx::query(
            "UPDATE platform.agent_identities
                SET keycloak_client_uuid = NULL, secret_ciphertext = NULL, kek_id = NULL,
                    disabled_reason = 'agent archived; Keycloak client deleted by retention',
                    row_version = row_version + 1, updated_at = now()
              WHERE agent_id = $1",
        )
        .bind(&agent_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO platform.audit_log (actor_type, actor_sub, action, resource_type, resource_id, details)
             VALUES ('system', 'platformctl-retention', 'identity.delete', 'agent', $1, $2)",
        )
        .bind(&agent_id)
        .bind(serde_json::json!({ "reason": "retention", "archived_agent_days": w.archived_agent_days }))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        deleted += 1;
    }
    println!("  ✓ archived agents: deleted {deleted} Keycloak clients");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floors_are_enforced() {
        let ok = Windows {
            content_days: 90,
            audit_days: 365,
            archived_agent_days: 30,
        };
        assert!(ok.validate().is_ok());
        for bad in [
            Windows {
                content_days: 0,
                ..ok
            },
            Windows {
                audit_days: 29,
                ..ok
            },
            Windows {
                archived_agent_days: 0,
                ..ok
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }
}
