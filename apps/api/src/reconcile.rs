//! Identity reconciler (doc 02 §4.1). Runs inside the API on an interval,
//! leader-elected with a Postgres advisory lock so only one replica reconciles.
//! It stays in the API on purpose (M9 decision, doc 10): only the API holds the
//! provisioner credentials, and moving it would hand them to the worker too.
//!
//! - client missing → identity `drifted`
//! - client enabled but platform says disabled → re-disable
//! - client disabled but platform says active → `drifted`
//! - optional scopes ≠ ceiling → re-sync (and clear `drifted` if that was the only issue)
//! - orphan `agent-*` clients → warning only (never auto-deleted)
//!
//! Plus the FGAP fallback alert (doc 02 §9, M9): security-relevant fields of the
//! system clients (`platform-api`, `tool-gateway`, `platform-provisioner`) are
//! fingerprinted on the first pass; any later change logs an `ERROR` and bumps
//! `keycloak_system_client_changes_total`.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use platform_core::metrics;

use platform_db::{identities, versions as db_versions};
use serde_json::json;

use crate::AppState;

pub const INTERVAL: Duration = Duration::from_secs(300);
/// Advisory-lock key: one reconciling API replica at a time.
pub const RECONCILE_LOCK: i64 = 0x5245_434f_4e43; // arbitrary, stable

/// Client fields whose change matters for security. `optionalClientScopes` is
/// reduced to its non-`tool:*` members: registering a delegable tool legitimately
/// adds `tool:*` scopes to `platform-api` (M8).
const SECURITY_FIELDS: [&str; 15] = [
    "enabled",
    "publicClient",
    "bearerOnly",
    "clientAuthenticatorType",
    "serviceAccountsEnabled",
    "directAccessGrantsEnabled",
    "standardFlowEnabled",
    "implicitFlowEnabled",
    "fullScopeAllowed",
    "redirectUris",
    "webOrigins",
    "attributes",
    "defaultClientScopes",
    "optionalClientScopes",
    "protocolMappers",
];

/// The security-relevant view of a client representation (never the secret).
#[must_use]
pub fn security_fields(rep: &serde_json::Value) -> BTreeMap<String, serde_json::Value> {
    let mut out = BTreeMap::new();
    for f in SECURITY_FIELDS {
        let mut v = rep.get(f).cloned().unwrap_or(serde_json::Value::Null);
        if let serde_json::Value::Array(items) = &mut v {
            if f == "optionalClientScopes" {
                items.retain(|i| !i.as_str().is_some_and(|s| s.starts_with("tool:")));
            }
            if f == "protocolMappers" {
                // Mapper ids are stable; compare names + config only.
                for m in items.iter_mut() {
                    if let Some(o) = m.as_object_mut() {
                        o.remove("id");
                    }
                }
            }
            items.sort_by_key(ToString::to_string);
        }
        out.insert(f.to_owned(), v);
    }
    out
}

/// Names of the fields that differ between two [`security_fields`] views.
#[must_use]
pub fn changed_fields(
    before: &BTreeMap<String, serde_json::Value>,
    after: &BTreeMap<String, serde_json::Value>,
) -> Vec<String> {
    SECURITY_FIELDS
        .iter()
        .filter(|f| before.get(**f) != after.get(**f))
        .map(|f| (*f).to_owned())
        .collect()
}

/// Baseline of system-client fingerprints, kept for the life of the process.
pub type SystemBaseline = HashMap<String, BTreeMap<String, serde_json::Value>>;

/// Compare the system clients against `baseline` (filled on first sight).
/// Returns `(client_id, changed fields)` for every change; each one is logged at
/// `ERROR` and counted. Field values are never logged.
pub async fn check_system_clients(
    state: &AppState,
    baseline: &mut SystemBaseline,
) -> Vec<(String, Vec<String>)> {
    let mut changes = Vec::new();
    let kc = state.provisioner.admin();
    for client_id in &state.system_clients {
        let rep = match kc.find_client(client_id).await {
            Ok(Some(c)) => kc.client_rep(&c.id).await,
            Ok(None) => {
                tracing::error!(%client_id, "Keycloak system client is missing");
                metrics::inc(
                    "keycloak_system_client_changes_total",
                    &[("client", client_id), ("kind", "missing")],
                );
                changes.push((client_id.clone(), vec!["<missing>".to_owned()]));
                continue;
            }
            Err(e) => Err(e),
        };
        let rep = match rep {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(%client_id, error = %e, "cannot read Keycloak system client");
                continue;
            }
        };
        let now = security_fields(&rep);
        match baseline.get(client_id) {
            None => {
                baseline.insert(client_id.clone(), now);
            }
            Some(before) => {
                let diff = changed_fields(before, &now);
                if !diff.is_empty() {
                    tracing::error!(
                        %client_id,
                        fields = ?diff,
                        "security-relevant change on a Keycloak system client (runbook: docs/runbooks/compromised-agent.md)"
                    );
                    metrics::inc(
                        "keycloak_system_client_changes_total",
                        &[("client", client_id), ("kind", "changed")],
                    );
                    changes.push((client_id.clone(), diff));
                    baseline.insert(client_id.clone(), now);
                }
            }
        }
    }
    changes
}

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

/// Run every [`INTERVAL`] (first pass after 30 s) on whichever replica holds
/// [`RECONCILE_LOCK`]. The system-client check runs on every replica: it only
/// reads, and each replica keeps its own baseline.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let mut tick = tokio::time::interval(INTERVAL);
        let mut baseline = SystemBaseline::new();
        loop {
            tick.tick().await;
            check_system_clients(&state, &mut baseline).await;
            let Ok(mut conn) = state.pool.acquire().await else {
                tracing::warn!("identity reconcile skipped: no database connection");
                continue;
            };
            let leader: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
                .bind(RECONCILE_LOCK)
                .fetch_one(&mut *conn)
                .await
                .unwrap_or(false);
            if !leader {
                tracing::debug!("identity reconcile: another replica holds the lock");
                continue;
            }
            match run_once(&state).await {
                Ok(r) => {
                    for (kind, n) in [
                        ("drifted", r.marked_drifted.len()),
                        ("redisabled", r.redisabled.len()),
                        ("resynced", r.resynced.len()),
                        ("orphan", r.orphans.len()),
                        ("error", r.errors),
                    ] {
                        #[allow(clippy::cast_precision_loss)]
                        metrics::add("identity_reconcile_total", &[("kind", kind)], n as f64);
                    }
                    tracing::info!(
                        checked = r.checked,
                        drifted = r.marked_drifted.len(),
                        resynced = r.resynced.len(),
                        orphans = r.orphans.len(),
                        errors = r.errors,
                        "identity reconcile"
                    );
                }
                Err(e) => tracing::warn!(error = %e, "identity reconcile failed"),
            }
            let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
                .bind(RECONCILE_LOCK)
                .execute(&mut *conn)
                .await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rep() -> serde_json::Value {
        json!({
            "id": "uuid-1",
            "clientId": "platform-api",
            "secret": "must-never-matter",
            "enabled": true,
            "publicClient": false,
            "redirectUris": ["b", "a"],
            "attributes": { "standard.token.exchange.enabled": "true" },
            "optionalClientScopes": ["tool:echo", "offline_access"],
            "protocolMappers": [{ "id": "m1", "name": "aud", "config": {} }],
        })
    }

    #[test]
    fn ignores_secret_ids_order_and_tool_scopes() {
        let before = security_fields(&rep());
        assert!(!before.contains_key("secret"));
        let mut r = rep();
        r["secret"] = json!("rotated");
        r["redirectUris"] = json!(["a", "b"]);
        r["optionalClientScopes"] = json!(["offline_access", "tool:echo", "tool:new"]);
        r["protocolMappers"][0]["id"] = json!("m2");
        assert!(changed_fields(&before, &security_fields(&r)).is_empty());
    }

    #[test]
    fn detects_security_relevant_changes() {
        let before = security_fields(&rep());
        let mut r = rep();
        r["publicClient"] = json!(true);
        r["attributes"]["standard.token.exchange.enabled"] = json!("false");
        r["optionalClientScopes"] = json!(["tool:echo", "offline_access", "roles"]);
        assert_eq!(
            changed_fields(&before, &security_fields(&r)),
            ["publicClient", "attributes", "optionalClientScopes"]
        );
    }
}
