//! Identity reconciler (doc 02 §4.1). Temporarily runs inside the API on an
//! interval; it moves to the worker's maintenance queue in M4.
//!
//! - client missing → identity `drifted`
//! - client enabled but platform says disabled → re-disable
//! - client disabled but platform says active → `drifted`
//! - optional scopes ≠ ceiling → re-sync (and clear `drifted` if that was the only issue)
//! - orphan `agent-*` clients → warning only (never auto-deleted)

use std::{collections::HashSet, time::Duration};

use platform_db::{identities, versions as db_versions};
use serde_json::json;

use crate::AppState;

pub const INTERVAL: Duration = Duration::from_secs(300);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub checked: usize,
    pub marked_drifted: Vec<String>,
    pub redisabled: Vec<String>,
    pub resynced: Vec<String>,
    pub orphans: Vec<String>,
    pub errors: usize,
}

/// One reconciliation pass.
///
/// # Errors
/// Only if the identity list cannot be read; per-agent failures are counted.
pub async fn run_once(state: &AppState) -> Result<Report, platform_db::DbError> {
    let mut report = Report::default();
    let all = identities::list_all(&state.pool).await?;
    let known: HashSet<String> = all.iter().map(|i| i.client_id.clone()).collect();

    for ident in &all {
        let Some(uuid) = &ident.keycloak_client_uuid else {
            continue;
        };
        if !matches!(ident.status.as_str(), "active" | "disabled" | "drifted") {
            continue;
        }
        report.checked += 1;
        if let Err(e) = reconcile_one(state, ident, uuid, &mut report).await {
            tracing::warn!(agent_id = %ident.agent_id, error = %e, "reconcile failed");
            report.errors += 1;
        }
    }

    match state
        .provisioner
        .admin()
        .clients_with_prefix("agent-")
        .await
    {
        Ok(clients) => {
            for c in clients {
                let id = c["clientId"].as_str().unwrap_or_default().to_owned();
                if c["attributes"]["platform.managed"] == "true" && !known.contains(&id) {
                    tracing::warn!(client_id = %id, "orphan agent client in Keycloak (not deleted)");
                    report.orphans.push(id);
                }
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "cannot list Keycloak clients");
            report.errors += 1;
        }
    }
    Ok(report)
}

async fn reconcile_one(
    state: &AppState,
    ident: &identities::IdentityRecord,
    uuid: &str,
    report: &mut Report,
) -> Result<(), String> {
    let mut conn = state.pool.acquire().await.map_err(|e| e.to_string())?;
    let agent_id = ident.agent_id.as_str();
    let drifted = |details: serde_json::Value| async move {
        let mut conn = state.pool.acquire().await.map_err(|e| e.to_string())?;
        identities::set_status(&mut conn, agent_id, "drifted", None, Some(&details))
            .await
            .map_err(|e| e.to_string())
    };

    let Some(enabled) = state
        .provisioner
        .client_state(uuid)
        .await
        .map_err(|e| e.to_string())?
    else {
        if ident.status != "drifted" {
            drifted(json!({ "reason": "client missing in Keycloak" })).await?;
            report.marked_drifted.push(agent_id.to_owned());
        }
        return Ok(());
    };
    if ident.status == "disabled" && enabled {
        state
            .provisioner
            .set_enabled(uuid, false)
            .await
            .map_err(|e| e.to_string())?;
        report.redisabled.push(agent_id.to_owned());
    }
    if ident.status == "active" && !enabled {
        drifted(json!({ "reason": "client disabled in Keycloak but active in the platform" }))
            .await?;
        report.marked_drifted.push(agent_id.to_owned());
        return Ok(());
    }

    let ceiling = db_versions::ceiling(&mut conn, agent_id)
        .await
        .map_err(|e| e.to_string())?;
    let current = state
        .provisioner
        .current_scopes(uuid)
        .await
        .map_err(|e| e.to_string())?;
    if current != ceiling {
        state
            .provisioner
            .sync_scopes(uuid, &ceiling)
            .await
            .map_err(|e| e.to_string())?;
        identities::set_allowed_scopes(&mut conn, agent_id, &ceiling)
            .await
            .map_err(|e| e.to_string())?;
        report.resynced.push(agent_id.to_owned());
    }
    let scope_only_drift = ident
        .drift_details
        .as_ref()
        .is_some_and(|d| d["reason"] == "ceiling sync failed");
    if ident.status == "drifted" && enabled && scope_only_drift {
        identities::set_status(&mut conn, agent_id, "active", None, None)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Run every [`INTERVAL`] (first pass after 30 s).
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let mut tick = tokio::time::interval(INTERVAL);
        loop {
            tick.tick().await;
            match run_once(&state).await {
                Ok(r) => tracing::info!(
                    checked = r.checked,
                    drifted = r.marked_drifted.len(),
                    resynced = r.resynced.len(),
                    orphans = r.orphans.len(),
                    errors = r.errors,
                    "identity reconcile"
                ),
                Err(e) => tracing::warn!(error = %e, "identity reconcile failed"),
            }
        }
    })
}
