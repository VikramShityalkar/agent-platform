//! Evaluation job (doc 06 §5.2): dataset items × repetitions → evaluation runs that
//! execute exactly like production runs (same identity, gateway, tracing) → scorers
//! and judges → Langfuse dataset-run items and scores (outbox) → aggregates and
//! thresholds.
//!
//! The job is resumable: items are inserted idempotently and each tick re-reads state
//! from the DB, so a re-claimed job (worker died) carries on where it stopped.

use std::time::Duration;

use platform_core::{agent_config::AgentConfig, ids::RunId, scores::Score};
use platform_db::{
    DbError,
    evaluations::{self as evals, EvaluationRecord, ItemRecord, NewItem, Outcome},
    outbox,
    runs::{self as db_runs, RunRecord},
    versions,
};
use platform_eval::{ScorerSpec, aggregate, judges, scorers};
use platform_observability::langfuse_api::dataset_run_item_body;
use platform_queue as queue;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::scoring::{self, Scoring};

/// How often the job re-reads item/run state.
pub const TICK: Duration = Duration::from_millis(500);

/// Hard cap on items × repetitions per evaluation.
pub const MAX_ITEMS: usize = 2000;

#[derive(Debug)]
pub struct EvalError {
    pub code: &'static str,
    pub message: String,
}

impl From<DbError> for EvalError {
    fn from(e: DbError) -> Self {
        Self {
            code: "internal_error",
            message: e.to_string(),
        }
    }
}

fn q(e: &queue::QueueError) -> EvalError {
    EvalError {
        code: "internal_error",
        message: e.to_string(),
    }
}

/// Run (or resume) an evaluation to completion. Infrastructure errors propagate so the
/// job is retried; evaluation-level failures are stored on the evaluation.
///
/// # Errors
/// Database errors.
pub async fn run(
    pool: &PgPool,
    scoring: &Scoring,
    evaluation_id: &str,
    stop: &CancellationToken,
) -> Result<(), DbError> {
    let Some(e) = evals::get(pool, evaluation_id).await? else {
        return Ok(());
    };
    if e.is_terminal() {
        if e.status == "cancelled" {
            finish(pool, &e, "cancelled", None).await?;
        }
        return Ok(());
    }
    evals::start(pool, evaluation_id).await?;
    match execute(pool, scoring, &e, stop).await {
        Ok(true) => finish(pool, &e, "succeeded", None).await,
        Ok(false) => {
            if evals::status(pool, evaluation_id).await?.as_deref() == Some("cancelled") {
                finish(pool, &e, "cancelled", None).await?;
            }
            Ok(()) // otherwise stopping (worker shutdown): the job will be re-claimed
        }
        Err(err) if err.code == "internal_error" => {
            Err(DbError::Sqlx(sqlx::Error::Protocol(err.message)))
        }
        Err(err) => {
            tracing::warn!(%evaluation_id, code = err.code, error = %err.message, "evaluation failed");
            finish(
                pool,
                &e,
                "failed",
                Some(&json!({ "code": err.code, "message": err.message })),
            )
            .await
        }
    }
}

/// Aggregate scored items, evaluate thresholds, store the outcome.
async fn finish(
    pool: &PgPool,
    e: &EvaluationRecord,
    status: &str,
    error: Option<&Value>,
) -> Result<(), DbError> {
    let items = evals::items(pool, &e.id).await?;
    let done: Vec<&Value> = items
        .iter()
        .filter(|i| matches!(i.status.as_str(), "scored" | "failed"))
        .map(|i| &i.scores)
        .collect();
    let aggregates = aggregate::aggregate(done.iter().copied());
    let (threshold_results, passed) = aggregate::thresholds(&aggregates, &e.thresholds);
    let passed = (status == "succeeded").then_some(passed);
    evals::finish(
        pool,
        &e.id,
        &Outcome {
            status,
            aggregates: &aggregates,
            threshold_results: &threshold_results,
            passed,
            error,
        },
    )
    .await?;
    tracing::info!(evaluation_id = %e.id, status, ?passed, items = done.len(), "evaluation finished");
    Ok(())
}

/// Returns `Ok(true)` when every item is finished, `Ok(false)` when stopping early
/// (shutdown) or cancelled.
async fn execute(
    pool: &PgPool,
    scoring: &Scoring,
    e: &EvaluationRecord,
    stop: &CancellationToken,
) -> Result<bool, EvalError> {
    let version = versions::get(pool, &e.agent_id, e.agent_version)
        .await?
        .ok_or_else(|| EvalError {
            code: "version_not_runnable",
            message: "agent version missing".into(),
        })?;
    let config: AgentConfig = version.config.0.clone();
    let specs: Vec<ScorerSpec> =
        serde_json::from_value(e.scorers.clone()).map_err(|err| EvalError {
            code: "validation_failed",
            message: format!("bad scorers: {err}"),
        })?;

    if evals::items(pool, &e.id).await?.is_empty() {
        load_items(pool, scoring, e).await?;
    }
    let run_meta = json!({
        "evaluation_id": e.id, "agent_id": e.agent_id, "agent_version": e.agent_version,
        "config_hash": version.config_hash, "scorers": e.scorers,
    });
    let (mut cost, mut tokens) = (e.cost_usd, e.tokens);
    loop {
        if stop.is_cancelled() {
            return Ok(false);
        }
        if evals::status(pool, &e.id).await?.as_deref() == Some("cancelled") {
            return Ok(false);
        }
        let items = evals::items(pool, &e.id).await?;
        let mut running = 0usize;
        for item in items.iter().filter(|i| i.status == "running") {
            let Some(run_id) = &item.run_id else { continue };
            let Some(run) = db_runs::get(pool, run_id).await? else {
                continue;
            };
            if !run.is_terminal() {
                running += 1;
                continue;
            }
            let (c, t) =
                score_item(pool, scoring, e, &config, &specs, item, &run, &run_meta).await?;
            cost += c;
            tokens += t;
        }
        let pending: Vec<&ItemRecord> = items.iter().filter(|i| i.status == "pending").collect();
        let slots = usize::try_from(e.concurrency)
            .unwrap_or(1)
            .max(1)
            .saturating_sub(running);
        for item in pending.iter().take(slots) {
            start_item_run(pool, e, &config, item).await?;
        }
        let fresh = evals::items(pool, &e.id).await?;
        let count = |s: &str| fresh.iter().filter(|i| i.status == s).count();
        let (scored, failed) = (count("scored"), count("failed"));
        evals::set_progress(
            pool,
            &e.id,
            &json!({ "total": fresh.len(), "completed": scored + failed, "failed": failed }),
            cost,
            tokens,
        )
        .await?;
        if count("pending") == 0 && count("running") == 0 {
            return Ok(true);
        }
        tokio::select! {
            () = stop.cancelled() => return Ok(false),
            () = tokio::time::sleep(TICK) => {}
        }
    }
}

/// Fetch dataset items from Langfuse and insert item × repetition rows.
async fn load_items(
    pool: &PgPool,
    scoring: &Scoring,
    e: &EvaluationRecord,
) -> Result<(), EvalError> {
    let api = scoring.langfuse.as_ref().ok_or_else(|| EvalError {
        code: "langfuse_unavailable",
        message: "Langfuse is not configured".into(),
    })?;
    let raw = api
        .all_dataset_items(&e.dataset_name, MAX_ITEMS)
        .await
        .map_err(|err| match err {
            platform_observability::LangfuseError::NotFound => EvalError {
                code: "dataset_not_found",
                message: format!("dataset `{}` not found", e.dataset_name),
            },
            other => EvalError {
                code: "langfuse_unavailable",
                message: other.to_string(),
            },
        })?;
    let active: Vec<&Value> = raw
        .iter()
        .filter(|i| i["status"].as_str().is_none_or(|s| s == "ACTIVE"))
        .collect();
    if active.is_empty() {
        return Err(EvalError {
            code: "validation_failed",
            message: "the dataset has no active items".into(),
        });
    }
    let reps = usize::try_from(e.repetitions).unwrap_or(1).max(1);
    if active.len() * reps > MAX_ITEMS {
        return Err(EvalError {
            code: "validation_failed",
            message: format!("items × repetitions exceeds {MAX_ITEMS}"),
        });
    }
    let mut new = Vec::with_capacity(active.len() * reps);
    for item in active {
        let Some(id) = item["id"].as_str() else {
            continue;
        };
        let input = normalize_input(&item["input"]);
        for rep in 1..=reps {
            new.push(NewItem {
                dataset_item_id: id.to_owned(),
                repetition: i32::try_from(rep).unwrap_or(1),
                input: input.clone(),
                expected_output: Some(item["expectedOutput"].clone()).filter(|v| !v.is_null()),
            });
        }
    }
    evals::insert_items(pool, &e.id, &new).await?;
    Ok(())
}

/// Dataset items should hold a `RunInput`; a bare string becomes a text input.
fn normalize_input(v: &Value) -> Value {
    match v {
        Value::String(s) => json!({ "type": "text", "text": s }),
        Value::Object(o) if o.contains_key("type") => v.clone(),
        Value::Object(o) if o.get("text").is_some_and(Value::is_string) => {
            json!({ "type": "text", "text": o["text"] })
        }
        other => json!({ "type": "text", "text": other.to_string() }),
    }
}

/// Create the evaluation run for a pending item (run + job + item link in one tx).
async fn start_item_run(
    pool: &PgPool,
    e: &EvaluationRecord,
    config: &AgentConfig,
    item: &ItemRecord,
) -> Result<(), EvalError> {
    let run_id = RunId::new();
    let id = run_id.to_string();
    let limits = serde_json::to_value(&config.limits).unwrap_or_else(|_| json!({}));
    let tags = vec![format!("eval:{}", e.id)];
    let metadata = json!({ "evaluation_id": e.id, "dataset_item_id": item.dataset_item_id, "repetition": item.repetition.to_string() });
    let mut tx = pool.begin().await.map_err(DbError::from)?;
    db_runs::insert(
        &mut tx,
        &db_runs::NewRun {
            id: &id,
            agent_id: &e.agent_id,
            agent_version: e.agent_version,
            thread_id: None,
            provider: &config.model.provider,
            model: &config.model.name,
            mode: "autonomous",
            source: "evaluation",
            evaluation_id: Some(&e.id),
            allow_side_effects: e.allow_side_effects,
            status: "queued",
            initiated_by_type: "evaluation",
            initiated_by_sub: &e.created_by,
            initiated_by_username: None,
            input: &item.input,
            effective_limits: &limits,
            langfuse_trace_id: &run_id.uuid().simple().to_string(),
            metadata: &metadata,
            tags: &tags,
        },
    )
    .await?;
    if !evals::set_item_run(&mut tx, item.id, &id).await? {
        return Ok(()); // cancelled meanwhile: the transaction rolls back
    }
    queue::enqueue(
        &mut tx,
        &queue::NewJob {
            queue: "runs",
            kind: "run",
            payload: json!({ "run_id": id }),
            dedup_key: Some(&format!("run:{id}")),
            priority: 200, // behind interactive runs
            max_attempts: 1,
            delay: Duration::ZERO,
        },
    )
    .await
    .map_err(|e| q(&e))?;
    tx.commit().await.map_err(DbError::from)?;
    Ok(())
}

/// Score a finished item run. Returns `(cost_usd, tokens)` spent (run + judges).
#[allow(clippy::too_many_arguments)]
async fn score_item(
    pool: &PgPool,
    scoring: &Scoring,
    e: &EvaluationRecord,
    config: &AgentConfig,
    specs: &[ScorerSpec],
    item: &ItemRecord,
    run: &RunRecord,
    run_meta: &Value,
) -> Result<(f64, i64), EvalError> {
    let ctx = scoring::context(
        pool,
        run,
        config,
        item.expected_output.clone(),
        Some(item.dataset_item_id.clone()),
    )
    .await?;
    let mut local = Map::new();
    let mut errors = Map::new();
    let mut to_langfuse: Vec<Score> = Vec::new();
    for s in platform_eval::automatic::scores(&ctx.facts) {
        local.insert(s.name.clone(), s.value.to_json()); // sent by after_run already
    }
    let mut judge_cost = 0.0;
    let mut judge_tokens = 0u64;
    for spec in specs {
        if spec.id == judges::LLM_JUDGE {
            let Some(j) = spec.params["rubric"].as_str().and_then(judges::find) else {
                continue;
            };
            let name = j.score_name().to_owned();
            let Some(runner) = &scoring.judge else {
                local.insert(name.clone(), Value::Null);
                errors.insert(name, json!("judge provider not configured"));
                continue;
            };
            let o = runner
                .judge(j, &ctx, &run.langfuse_trace_id, CancellationToken::new())
                .await;
            judge_cost += o.cost_usd;
            judge_tokens += o.usage.input_tokens + o.usage.output_tokens;
            match o.score {
                Some(s) => {
                    local.insert(name, s.value.to_json());
                    to_langfuse.push(s);
                }
                None => {
                    local.insert(name.clone(), Value::Null);
                    errors.insert(name, json!(o.error));
                }
            }
            continue;
        }
        let Some(scorer) = scorers::find(&spec.id) else {
            continue;
        };
        let params = if spec.params.is_null() {
            json!({})
        } else {
            spec.params.clone()
        };
        match scorer.score(&ctx, &params) {
            Ok(scores) => {
                for s in scores {
                    local.insert(s.name.clone(), s.value.to_json());
                    to_langfuse
                        .push(s.with_metadata(json!({ "evaluation_id": e.id, "scorer": spec.id })));
                }
            }
            Err(err) => {
                let name = scorer.score_name(&params);
                local.insert(name.clone(), Value::Null);
                errors.insert(name, json!(err.to_string()));
            }
        }
    }
    scoring::enqueue_scores(pool, run, &to_langfuse).await?;
    let mut tx = pool.begin().await.map_err(DbError::from)?;
    outbox::enqueue(
        &mut tx,
        outbox::KIND_DATASET_RUN_ITEM,
        &dataset_run_item_body(
            &e.langfuse_dataset_run_name,
            e.name.as_deref().unwrap_or(""),
            run_meta,
            &item.dataset_item_id,
            &run.langfuse_trace_id,
        ),
        Some(&format!("dri:{}:{}", e.id, run.id)),
    )
    .await?;
    tx.commit().await.map_err(DbError::from)?;

    let (status, error) = if run.status == "succeeded" {
        ("scored", None)
    } else {
        (
            "failed",
            Some(json!({ "run_status": run.status, "run_error": run.error })),
        )
    };
    let error = match (error, errors.is_empty()) {
        (Some(mut e), false) => {
            e["scorer_errors"] = Value::Object(errors);
            Some(e)
        }
        (None, false) => Some(json!({ "scorer_errors": errors })),
        (e, true) => e,
    };
    evals::finish_item(pool, item.id, status, &Value::Object(local), error.as_ref()).await?;
    let run_tokens = run.usage["input_tokens"].as_i64().unwrap_or(0)
        + run.usage["output_tokens"].as_i64().unwrap_or(0);
    Ok((
        run.cost_usd + judge_cost,
        run_tokens + i64::try_from(judge_tokens).unwrap_or(0),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dataset_inputs_become_run_inputs() {
        assert_eq!(
            normalize_input(&json!("2+2?")),
            json!({ "type": "text", "text": "2+2?" })
        );
        let ri = json!({ "type": "text", "text": "x" });
        assert_eq!(normalize_input(&ri), ri);
        assert_eq!(
            normalize_input(&json!({ "text": "y" })),
            json!({ "type": "text", "text": "y" })
        );
        assert_eq!(
            normalize_input(&json!(4)),
            json!({ "type": "text", "text": "4" })
        );
    }
}
