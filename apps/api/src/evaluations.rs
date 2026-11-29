//! Scorers and evaluations (doc 04 §8, doc 06 §5). The API validates and enqueues;
//! the worker's evaluation job runs items, scores them and aggregates.

use std::time::Duration;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use platform_auth::{Action, Principal, ResourceRef, can};
use platform_core::{ApiError, ErrorCode, dto, ids::EvaluationId};
use platform_db::{
    agents as db_agents, evaluations as evals, idempotency, versions as db_versions,
};
use platform_eval::{ScorerSpec, aggregate, automatic, scorers};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    AppState, datasets, db_err,
    extract::{ApiJson, IdempotencyKey},
    forbidden, runs,
};

const CREATE_ENDPOINT: &str = "POST /v1/evaluations";

fn bad(field: &str, msg: &str) -> ApiError {
    ApiError::new(ErrorCode::ValidationFailed).with_field(field, msg)
}

/// `GET /v1/scorers`.
///
/// # Errors
/// 403.
pub async fn list_scorers(principal: Principal) -> Result<Json<Value>, ApiError> {
    if !can(&principal, Action::ReadEvaluations, None) {
        return Err(forbidden());
    }
    Ok(Json(json!({ "data": scorers::catalog() })))
}

pub(crate) fn evaluation_dto(e: &evals::EvaluationRecord) -> dto::Evaluation {
    let thresholds = if e
        .threshold_results
        .as_object()
        .is_some_and(|m| !m.is_empty())
    {
        e.threshold_results.clone()
    } else {
        // Before results exist: the requested rules with `passed: null`.
        let mut t = e.thresholds.clone();
        if let Some(m) = t.as_object_mut() {
            for v in m.values_mut() {
                v["passed"] = Value::Null;
            }
        }
        t
    };
    dto::Evaluation {
        id: e.id.clone(),
        agent_id: e.agent_id.clone(),
        agent_version: e.agent_version,
        dataset_name: e.dataset_name.clone(),
        name: e.name.clone(),
        status: e.status.clone(),
        scorers: e.scorers.clone(),
        concurrency: e.concurrency,
        repetitions: e.repetitions,
        allow_side_effects: e.allow_side_effects,
        progress: e.progress.clone(),
        aggregates: e.aggregates.clone(),
        thresholds,
        passed: e.passed,
        error: e.error.clone(),
        langfuse: dto::EvaluationLangfuse {
            dataset_run_name: e.langfuse_dataset_run_name.clone(),
            // Dataset-run links need Langfuse's internal dataset id; see the run name instead.
            url: None,
        },
        usage: dto::EvaluationUsage {
            cost_usd: e.cost_usd,
            tokens: e.tokens,
        },
        created_by: e.created_by.clone(),
        created_at: e.created_at,
        finished_at: e.finished_at,
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateEvaluation {
    pub agent_id: String,
    pub agent_version: i32,
    pub dataset_name: String,
    pub scorers: Vec<ScorerSpec>,
    #[serde(default)]
    pub thresholds: Option<Value>,
    #[serde(default)]
    pub concurrency: Option<i32>,
    #[serde(default)]
    pub repetitions: Option<i32>,
    #[serde(default)]
    pub allow_side_effects: Option<bool>,
    #[serde(default)]
    pub name: Option<String>,
}

/// `POST /v1/evaluations` → `202 Evaluation` (supports `Idempotency-Key`).
///
/// # Errors
/// 403 / 404 / 409 / 422 / 502.
pub async fn create(
    State(state): State<AppState>,
    principal: Principal,
    key: IdempotencyKey,
    body: ApiJson<CreateEvaluation>,
) -> Result<Response, ApiError> {
    let sub = principal.sub().to_owned();
    if let Some(k) = &key.0 {
        match idempotency::begin(&state.pool, &sub, CREATE_ENDPOINT, k, &body.body_hash)
            .await
            .map_err(db_err)?
        {
            idempotency::Begin::Proceed => {}
            idempotency::Begin::Replay { status, body } => {
                return Ok((
                    StatusCode::from_u16(status).unwrap_or(StatusCode::ACCEPTED),
                    Json(body),
                )
                    .into_response());
            }
            idempotency::Begin::Conflict { in_flight } => {
                return Err(ApiError::new(ErrorCode::IdempotencyConflict).with_detail(
                    if in_flight {
                        "request in progress"
                    } else {
                        "key reused with a different body"
                    },
                ));
            }
        }
    }
    let result = create_inner(&state, &principal, body.value).await;
    if let Some(k) = &key.0 {
        match &result {
            Ok(e) => {
                let _ = idempotency::finish(
                    &state.pool,
                    &sub,
                    CREATE_ENDPOINT,
                    k,
                    202,
                    &serde_json::to_value(e).unwrap_or_default(),
                )
                .await;
            }
            Err(_) => {
                let _ = idempotency::abandon(&state.pool, &sub, CREATE_ENDPOINT, k).await;
            }
        }
    }
    Ok((StatusCode::ACCEPTED, Json(result?)).into_response())
}

async fn create_inner(
    state: &AppState,
    principal: &Principal,
    b: CreateEvaluation,
) -> Result<dto::Evaluation, ApiError> {
    let agent = db_agents::get(&state.pool, &b.agent_id)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    if !can(
        principal,
        Action::ManageEvaluation,
        Some(&ResourceRef::agent_owned_by(&agent.owner_sub)),
    ) {
        return Err(forbidden());
    }
    let allow_side_effects = b.allow_side_effects.unwrap_or(false);
    if allow_side_effects && !can(principal, Action::AllowEvalSideEffects, None) {
        return Err(ApiError::new(ErrorCode::Forbidden)
            .with_detail("allow_side_effects requires platform-admin"));
    }
    // Validation.
    let mut errs: Vec<(String, String)> = scorers::validate_specs(&b.scorers);
    let thresholds = b.thresholds.clone().unwrap_or_else(|| json!({}));
    errs.extend(aggregate::validate_thresholds(&thresholds));
    let mut produced: Vec<String> = automatic::NAMES.iter().map(|s| (*s).to_owned()).collect();
    produced.extend(b.scorers.iter().filter_map(scorers::spec_score_name));
    if let Some(t) = thresholds.as_object() {
        for name in t.keys() {
            if !produced.contains(name) {
                errs.push((
                    format!("thresholds.{name}"),
                    "no scorer produces this score".into(),
                ));
            }
        }
    }
    let concurrency = b.concurrency.unwrap_or(4);
    if !(1..=16).contains(&concurrency) {
        errs.push(("concurrency".into(), "1..=16".into()));
    }
    let repetitions = b.repetitions.unwrap_or(1);
    if !(1..=5).contains(&repetitions) {
        errs.push(("repetitions".into(), "1..=5".into()));
    }
    if b.name.as_ref().is_some_and(|n| n.chars().count() > 200) {
        errs.push(("name".into(), "at most 200 characters".into()));
    }
    if !errs.is_empty() {
        let mut e = ApiError::new(ErrorCode::ValidationFailed);
        for (f, m) in errs {
            e = e.with_field(&f, &m);
        }
        return Err(e);
    }
    if agent.status != "active" {
        return Err(ApiError::new(ErrorCode::AgentNotRunnable)
            .with_detail(format!("agent is {}", agent.status)));
    }
    let version = db_versions::get(&state.pool, &agent.id, b.agent_version)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    if version.status == "retired" {
        return Err(ApiError::new(ErrorCode::VersionNotRunnable).with_detail("version is retired"));
    }
    // The dataset must exist (Langfuse is the source of truth for datasets).
    datasets::api(state)?
        .get_dataset(&b.dataset_name)
        .await
        .map_err(datasets::lf_err)?;

    let id = EvaluationId::new().to_string();
    let run_name = format!("{id} · {} v{}", agent.slug, b.agent_version);
    let scorers_json = serde_json::to_value(&b.scorers).map_err(|e| ApiError::internal(&e))?;
    let mut tx = state.pool.begin().await.map_err(|e| db_err(e.into()))?;
    evals::insert(
        &mut tx,
        &evals::NewEvaluation {
            id: &id,
            agent_id: &agent.id,
            agent_version: b.agent_version,
            dataset_name: &b.dataset_name,
            name: b.name.as_deref(),
            scorers: &scorers_json,
            thresholds: &thresholds,
            concurrency,
            repetitions,
            allow_side_effects,
            langfuse_dataset_run_name: &run_name,
            created_by: principal.sub(),
        },
    )
    .await
    .map_err(db_err)?;
    platform_queue::enqueue(
        &mut tx,
        &platform_queue::NewJob {
            queue: "evaluations",
            kind: "evaluation",
            payload: json!({ "evaluation_id": id }),
            dedup_key: Some(&format!("evaluation:{id}")),
            priority: 100,
            max_attempts: 10,
            delay: Duration::ZERO,
        },
    )
    .await
    .map_err(|e| ApiError::internal(&e))?;
    tx.commit().await.map_err(|e| db_err(e.into()))?;
    tracing::info!(evaluation_id = %id, agent_id = %agent.id, version = b.agent_version, "evaluation queued");
    let e = load(state, &id).await?;
    Ok(evaluation_dto(&e))
}

async fn load(state: &AppState, id: &str) -> Result<evals::EvaluationRecord, ApiError> {
    evals::get(&state.pool, id)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// `GET /v1/evaluations`.
///
/// # Errors
/// 403 / 422.
pub async fn list(
    State(state): State<AppState>,
    principal: Principal,
    Query(q): Query<ListQuery>,
) -> Result<Json<dto::Page<dto::Evaluation>>, ApiError> {
    if !can(&principal, Action::ReadEvaluations, None) {
        return Err(forbidden());
    }
    let limit = platform_db::clamp_limit(q.limit);
    let rows = evals::list(
        &state.pool,
        q.agent_id.as_deref(),
        q.status.as_deref(),
        q.cursor.as_deref(),
        limit,
    )
    .await
    .map_err(db_err)?;
    let (rows, next_cursor) = platform_db::page(rows, limit, |r| &r.id);
    Ok(Json(dto::Page {
        data: rows.iter().map(evaluation_dto).collect(),
        next_cursor,
    }))
}

/// `GET /v1/evaluations/{id}`.
///
/// # Errors
/// 403 / 404.
pub async fn get_one(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> Result<Json<dto::Evaluation>, ApiError> {
    if !can(&principal, Action::ReadEvaluations, None) {
        return Err(forbidden());
    }
    Ok(Json(evaluation_dto(&load(&state, &id).await?)))
}

/// `GET /v1/evaluations/{id}/items`.
///
/// # Errors
/// 403 / 404.
pub async fn items(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !can(&principal, Action::ReadEvaluations, None) {
        return Err(forbidden());
    }
    load(&state, &id).await?;
    let items = evals::items(&state.pool, &id).await.map_err(db_err)?;
    let data: Vec<dto::EvaluationItem> = items
        .into_iter()
        .map(|i| dto::EvaluationItem {
            dataset_item_id: i.dataset_item_id,
            repetition: i.repetition,
            run_id: i.run_id,
            status: i.status,
            scores: i.scores,
            error: i.error,
        })
        .collect();
    Ok(Json(json!({ "data": data })))
}

/// `POST /v1/evaluations/{id}/cancel` — remaining items are cancelled, in-flight runs too.
///
/// # Errors
/// 403 / 404 / 409.
pub async fn cancel(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let e = load(&state, &id).await?;
    let agent = db_agents::get(&state.pool, &e.agent_id)
        .await
        .map_err(db_err)?
        .ok_or_else(ApiError::not_found)?;
    if !can(
        &principal,
        Action::ManageEvaluation,
        Some(&ResourceRef::agent_owned_by(&agent.owner_sub)),
    ) {
        return Err(forbidden());
    }
    let Some(in_flight) = evals::cancel(&state.pool, &id).await.map_err(db_err)? else {
        return Err(runs::conflict(
            ErrorCode::PreconditionFailed,
            format!("evaluation is {}", e.status),
        ));
    };
    for run_id in in_flight {
        if let Ok(run) = runs::load_run(&state, &run_id).await
            && !run.is_terminal()
        {
            let _ = runs::cancel_run(&state, &run).await;
        }
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(evaluation_dto(&load(&state, &id).await?)),
    )
        .into_response())
}

#[derive(Debug, Deserialize)]
pub struct CompareQuery {
    pub ids: String,
}

/// `GET /v1/evaluations/compare?ids=evl_a,evl_b` — aggregate and per-item deltas
/// (`b − a`), computed from our DB (Langfuse dataset-run reads are disabled, spike #16).
///
/// # Errors
/// 403 / 404 / 422.
pub async fn compare(
    State(state): State<AppState>,
    principal: Principal,
    Query(q): Query<CompareQuery>,
) -> Result<Json<Value>, ApiError> {
    if !can(&principal, Action::ReadEvaluations, None) {
        return Err(forbidden());
    }
    let ids: Vec<&str> = q
        .ids
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if ids.len() != 2 {
        return Err(bad("ids", "exactly two evaluation ids"));
    }
    let (a, b) = (load(&state, ids[0]).await?, load(&state, ids[1]).await?);
    if a.dataset_name != b.dataset_name {
        return Err(bad("ids", "evaluations must use the same dataset"));
    }
    let (ia, ib) = (
        evals::items(&state.pool, &a.id).await.map_err(db_err)?,
        evals::items(&state.pool, &b.id).await.map_err(db_err)?,
    );
    let pick = |items: &[evals::ItemRecord]| -> Vec<(String, Value)> {
        items
            .iter()
            .filter(|i| matches!(i.status.as_str(), "scored" | "failed"))
            .map(|i| (i.dataset_item_id.clone(), i.scores.clone()))
            .collect()
    };
    let (pa, pb) = (pick(&ia), pick(&ib));
    let ra: Vec<(&str, &Value)> = pa.iter().map(|(k, v)| (k.as_str(), v)).collect();
    let rb: Vec<(&str, &Value)> = pb.iter().map(|(k, v)| (k.as_str(), v)).collect();
    let mut deltas = Map::new();
    let names: std::collections::BTreeSet<&String> = a
        .aggregates
        .as_object()
        .into_iter()
        .flatten()
        .chain(b.aggregates.as_object().into_iter().flatten())
        .map(|(k, _)| k)
        .collect();
    for n in names {
        let (x, y) = (
            a.aggregates[n]["mean"].as_f64(),
            b.aggregates[n]["mean"].as_f64(),
        );
        deltas.insert(
            n.clone(),
            json!({ "a": x, "b": y, "delta": x.zip(y).map(|(x, y)| ((y - x) * 1e6).round() / 1e6) }),
        );
    }
    let summary = |e: &evals::EvaluationRecord| {
        json!({ "id": e.id, "agent_id": e.agent_id, "agent_version": e.agent_version, "status": e.status,
                "passed": e.passed, "aggregates": e.aggregates, "dataset_run_name": e.langfuse_dataset_run_name })
    };
    Ok(Json(json!({
        "dataset_name": a.dataset_name,
        "a": summary(&a),
        "b": summary(&b),
        "aggregate_deltas": deltas,
        "items": aggregate::compare_items(&ra, &rb),
    })))
}
