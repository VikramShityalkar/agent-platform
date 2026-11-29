//! Wire DTOs shared by the API and tests (doc 04 §3). `snake_case` JSON.
//! (OpenAPI `ToSchema` derives arrive with the generated spec; see doc 10 §3, M2.)

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::agent_config::AgentConfig;

/// Cursor page (doc 04 §1.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Page<T> {
    pub data: Vec<T>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Owner {
    pub sub: String,
    pub username: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentIdentitySummary {
    pub client_id: String,
    pub status: String,
    pub allowed_scopes: Vec<String>,
    pub credential_type: String,
    #[serde(with = "time::serde::rfc3339::option")]
    pub credential_rotated_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub description: Option<String>,
    pub status: String,
    pub owner: Owner,
    pub published_version: Option<i32>,
    pub latest_version: i32,
    pub max_concurrency: i32,
    pub identity: AgentIdentitySummary,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    pub etag: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentVersion {
    pub agent_id: String,
    pub version: i32,
    pub status: String,
    pub config: AgentConfig,
    pub config_hash: String,
    pub created_by: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub published_at: Option<OffsetDateTime>,
    pub notes: Option<String>,
}

/// Identity detail (`GET /v1/agents/{id}/identity`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentIdentity {
    #[serde(flatten)]
    pub summary: AgentIdentitySummary,
    pub keycloak_client_uuid: Option<String>,
    pub service_account_sub: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_token_issued_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_synced_at: Option<OffsetDateTime>,
    pub disabled_reason: Option<String>,
    pub drift: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolDelegation {
    pub allowed: bool,
    pub required_role: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tool {
    pub id: String,
    pub name: String,
    pub description: String,
    pub kind: String,
    pub scope: String,
    pub input_schema: serde_json::Value,
    pub config_schema: Option<serde_json::Value>,
    pub side_effects: String,
    pub delegation: ToolDelegation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http: Option<serde_json::Value>,
    pub enabled: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// One model of a provider (doc 04 §3 `Provider.models`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderModel {
    pub name: String,
    pub capabilities: Vec<String>,
    pub context_window: Option<u64>,
    pub local: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Provider {
    pub id: String,
    pub enabled: bool,
    pub is_default: bool,
    pub health: String,
    pub default_model: String,
    pub models: Vec<ProviderModel>,
}

/// `initiated_by` of a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Initiator {
    #[serde(rename = "type")]
    pub kind: String,
    pub sub: String,
    pub username: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunTimings {
    #[serde(with = "time::serde::rfc3339")]
    pub queued_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub started_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub finished_at: Option<OffsetDateTime>,
    pub duration_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunTrace {
    pub langfuse_trace_id: String,
    pub url: Option<String>,
}

/// A run (doc 04 §3). `input`/`output` are `null` for callers who may see
/// metadata only (doc 04 §10).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub agent_id: String,
    pub agent_version: i32,
    pub thread_id: Option<String>,
    pub provider: String,
    pub model: String,
    pub mode: String,
    pub source: String,
    pub status: String,
    pub initiated_by: Initiator,
    pub input: Option<serde_json::Value>,
    pub output: Option<serde_json::Value>,
    pub error: Option<serde_json::Value>,
    pub usage: serde_json::Value,
    pub timings: RunTimings,
    pub trace: RunTrace,
    pub metadata: serde_json::Value,
    pub tags: Vec<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Thread {
    pub id: String,
    pub agent_id: String,
    pub provider: Option<String>,
    pub metadata: serde_json::Value,
    pub run_count: i32,
    pub last_run_id: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// Human feedback on a run (doc 04 §6, doc 06 §4.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Feedback {
    pub id: String,
    pub run_id: String,
    pub name: String,
    pub value: serde_json::Value,
    pub comment: Option<String>,
    pub author_sub: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationLangfuse {
    pub dataset_run_name: String,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationUsage {
    pub cost_usd: f64,
    pub tokens: i64,
}

/// An evaluation (doc 04 §8).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evaluation {
    pub id: String,
    pub agent_id: String,
    pub agent_version: i32,
    pub dataset_name: String,
    pub name: Option<String>,
    pub status: String,
    pub scorers: serde_json::Value,
    pub concurrency: i32,
    pub repetitions: i32,
    pub allow_side_effects: bool,
    pub progress: serde_json::Value,
    pub aggregates: serde_json::Value,
    /// Per threshold: `{min_mean?, max_mean?, mean, passed}` (requested rules before results exist).
    pub thresholds: serde_json::Value,
    pub passed: Option<bool>,
    pub error: Option<serde_json::Value>,
    pub langfuse: EvaluationLangfuse,
    pub usage: EvaluationUsage,
    pub created_by: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub finished_at: Option<OffsetDateTime>,
}

/// One evaluation item (dataset item × repetition).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationItem {
    pub dataset_item_id: String,
    pub repetition: i32,
    pub run_id: Option<String>,
    pub status: String,
    pub scores: serde_json::Value,
    pub error: Option<serde_json::Value>,
}
