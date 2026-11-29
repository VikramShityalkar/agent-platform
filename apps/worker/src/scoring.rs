//! Scores (doc 06 §4): automatic scores after every terminal run, online judge
//! sampling (`scoring` queue), and the Langfuse outbox drainer.
//!
//! Every score goes to Langfuse through `platform.outbox` with a deterministic id
//! (`<run_id>-<score name>`), so retries upsert instead of duplicating (spike #13).

use std::time::Duration;

use platform_core::{agent_config::AgentConfig, scores::Score};
use platform_db::{DbError, conversation, outbox, runs::RunRecord, versions};
use platform_eval::{RunFacts, ScoreContext, ToolCallFact, automatic, judges::JudgeRunner};
use platform_observability::{LangfuseApi, langfuse_api::score_body};
use platform_queue as queue;
use rand::Rng;
use serde_json::json;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

/// Scoring services shared by the executor, scoring and evaluation jobs.
#[derive(Clone, Default)]
pub struct Scoring {
    /// `None` → judges are recorded as missing ("judge not configured").
    pub judge: Option<JudgeRunner>,
    /// `None` → Langfuse disabled: the outbox is not drained and evaluations fail
    /// with `langfuse_unavailable`.
    pub langfuse: Option<LangfuseApi>,
    pub outbox_max_attempts: i32,
}

/// Langfuse score id for a run's score (stable across retries).
#[must_use]
pub fn score_id(run_id: &str, name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{run_id}-{safe}")
}

/// What the run did, from its record and steps.
///
/// # Errors
/// Database errors.
pub async fn facts(
    pool: &PgPool,
    run: &RunRecord,
    has_output_schema: bool,
) -> Result<RunFacts, DbError> {
    let steps = conversation::steps_of_run(pool, &run.id).await?;
    let tool_calls = steps
        .iter()
        .filter_map(|s| s.tool.as_ref())
        .map(|t| ToolCallFact {
            name: t["tool_name"].as_str().unwrap_or_default().to_owned(),
            ok: t["ok"].as_bool().unwrap_or(false),
            output_preview: t["output_preview"].as_str().map(str::to_owned),
        })
        .collect();
    let turns = run.usage["turns"].as_u64().map_or_else(
        || steps.iter().filter(|s| s.r#type == "llm_turn").count(),
        |t| usize::try_from(t).unwrap_or(usize::MAX),
    );
    Ok(RunFacts {
        status: run.status.clone(),
        error_code: run
            .error
            .as_ref()
            .and_then(|e| e["code"].as_str())
            .map(str::to_owned),
        turns: u32::try_from(turns).unwrap_or(u32::MAX),
        tool_calls,
        has_output_schema,
    })
}

/// A scorer context for a terminal run.
///
/// # Errors
/// Database errors.
pub async fn context(
    pool: &PgPool,
    run: &RunRecord,
    config: &AgentConfig,
    expected_output: Option<serde_json::Value>,
    dataset_item_id: Option<String>,
) -> Result<ScoreContext, DbError> {
    let facts = facts(pool, run, config.output_schema.is_some()).await?;
    let output = run.output.as_ref();
    Ok(ScoreContext {
        input: run.input.clone(),
        output_text: output
            .and_then(|o| o["text"].as_str())
            .filter(|t| !t.is_empty())
            .map(str::to_owned),
        output_structured: output
            .map(|o| o["structured"].clone())
            .filter(|s| !s.is_null()),
        expected_output,
        dataset_item_id,
        system_prompt: config.system_prompt.clone(),
        facts,
    })
}

/// Queue scores for a run's trace in one transaction.
///
/// # Errors
/// Database errors.
pub async fn enqueue_scores(
    pool: &PgPool,
    run: &RunRecord,
    scores: &[Score],
) -> Result<(), DbError> {
    let mut tx = pool.begin().await?;
    for s in scores {
        let id = score_id(&run.id, &s.name);
        let body = score_body(&id, &run.langfuse_trace_id, s);
        outbox::enqueue(
            &mut tx,
            outbox::KIND_SCORE,
            &body,
            Some(&format!("score:{id}")),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn load(pool: &PgPool, run_id: &str) -> Result<Option<(RunRecord, AgentConfig)>, DbError> {
    let Some(run) = platform_db::runs::get(pool, run_id).await? else {
        return Ok(None);
    };
    let Some(v) = versions::get(pool, &run.agent_id, run.agent_version).await? else {
        return Ok(None);
    };
    Ok(Some((run, v.config.0)))
}

/// After a run reached a terminal status: queue its automatic scores, and — for
/// production runs sampled by `tracing.judge_sample_rate` — a `judge_run` job.
/// Failures are logged only; scoring never affects the run.
pub async fn after_run(pool: &PgPool, run_id: &str) {
    let res: Result<(), DbError> = async {
        let Some((run, config)) = load(pool, run_id).await? else {
            return Ok(());
        };
        if !run.is_terminal() {
            return Ok(());
        }
        let f = facts(pool, &run, config.output_schema.is_some()).await?;
        enqueue_scores(pool, &run, &automatic::scores(&f)).await?;
        let rate = f64::from(config.tracing.judge_sample_rate);
        if run.source == "api"
            && !config.judges.is_empty()
            && rate > 0.0
            && rand::rng().random::<f64>() < rate
        {
            let mut conn = pool.acquire().await?;
            queue::enqueue(
                &mut conn,
                &queue::NewJob {
                    queue: "scoring",
                    kind: "judge_run",
                    payload: json!({ "run_id": run.id }),
                    dedup_key: Some(&format!("judge:{}", run.id)),
                    priority: 10,
                    max_attempts: 3,
                    delay: Duration::ZERO,
                },
            )
            .await
            .map_err(|e| match e {
                queue::QueueError::Db(e) => DbError::Sqlx(e),
            })?;
        }
        Ok(())
    }
    .await;
    if let Err(e) = res {
        tracing::warn!(%run_id, error = %e, "automatic scoring failed");
    }
}

/// `judge_run` job: run the agent's configured judges on a production run.
///
/// # Errors
/// Database errors (the job is retried).
pub async fn judge_run(
    pool: &PgPool,
    scoring: &Scoring,
    run_id: &str,
    cancel: CancellationToken,
) -> Result<(), DbError> {
    let Some((run, config)) = load(pool, run_id).await? else {
        return Ok(());
    };
    let Some(runner) = &scoring.judge else {
        tracing::warn!(%run_id, "judge sampled but no judge provider configured");
        return Ok(());
    };
    let ctx = context(pool, &run, &config, None, None).await?;
    let mut scores = Vec::new();
    for name in &config.judges {
        let Some(j) = platform_eval::judges::find(name) else {
            tracing::warn!(%run_id, judge = %name, "unknown judge in agent config");
            continue;
        };
        if j.needs_expected_output() {
            continue; // online runs have no expected output
        }
        let o = runner
            .judge(j, &ctx, &run.langfuse_trace_id, cancel.clone())
            .await;
        match o.score {
            Some(s) => scores.push(s),
            None => tracing::warn!(%run_id, judge = %name, error = ?o.error, "judge score missing"),
        }
    }
    enqueue_scores(pool, &run, &scores).await
}

// --- outbox drainer ----------------------------------------------------------------------------

/// Deliver due outbox rows once. Returns `(delivered, failed)`.
pub async fn drain_once(pool: &PgPool, api: &LangfuseApi, max_attempts: i32) -> (usize, usize) {
    let rows = match outbox::claim_due(pool, 50, Duration::from_secs(60)).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "outbox claim failed");
            return (0, 0);
        }
    };
    let (mut ok, mut failed) = (0, 0);
    for row in rows {
        let path = match row.kind.as_str() {
            outbox::KIND_SCORE => "scores",
            outbox::KIND_DATASET_RUN_ITEM => "dataset-run-items",
            other => {
                let _ = outbox::mark_failed(
                    pool,
                    &row,
                    &format!("unknown kind {other}"),
                    true,
                    max_attempts,
                )
                .await;
                failed += 1;
                continue;
            }
        };
        match api.post(path, &row.payload).await {
            Ok(_) => {
                ok += 1;
                if let Err(e) = outbox::mark_delivered(pool, row.id).await {
                    tracing::warn!(error = %e, "outbox mark_delivered failed");
                }
            }
            Err(e) => {
                failed += 1;
                let permanent = !e.is_transient();
                match outbox::mark_failed(pool, &row, &e.to_string(), permanent, max_attempts).await
                {
                    Ok(true) => {
                        tracing::error!(outbox_id = row.id, kind = %row.kind, error = %e, "langfuse delivery dead-lettered");
                    }
                    Ok(false) => {
                        tracing::debug!(outbox_id = row.id, error = %e, "langfuse delivery failed; will retry");
                    }
                    Err(db) => tracing::warn!(error = %db, "outbox mark_failed failed"),
                }
            }
        }
    }
    (ok, failed)
}

/// Background drainer: every second (sooner while there is backlog).
pub fn spawn_outbox_drainer(
    pool: PgPool,
    api: LangfuseApi,
    max_attempts: i32,
    stop: CancellationToken,
) {
    tokio::spawn(async move {
        let mut purge_tick = 0u32;
        loop {
            let (ok, failed) = drain_once(&pool, &api, max_attempts).await;
            purge_tick = purge_tick.wrapping_add(1);
            if purge_tick.is_multiple_of(3600) {
                let _ = outbox::purge_delivered(&pool, Duration::from_secs(7 * 86_400)).await;
            }
            let wait = if ok + failed >= 50 {
                Duration::from_millis(50)
            } else {
                Duration::from_secs(1)
            };
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
        }
    });
}
