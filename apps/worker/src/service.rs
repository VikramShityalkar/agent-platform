//! Queue-facing loops: claim → execute, cancel listener, leader-elected sweeper.

use std::time::Duration;

use futures_util::StreamExt;
use platform_core::events;
use platform_queue as queue;
use serde_json::json;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::executor::{Events, Executor, Inflight, REASON_USER};

/// Job lease; heartbeats renew it every [`HEARTBEAT`]. A dead worker's runs are
/// failed by the sweeper within `LEASE + SWEEP_EVERY` (≤ 60 s, doc 09 M4).
pub const LEASE: Duration = Duration::from_secs(30);
pub const HEARTBEAT: Duration = Duration::from_secs(10);
pub const SWEEP_EVERY: Duration = Duration::from_secs(15);
pub const SWEEPER_LOCK: i64 = 0x5157_4545_5052; // arbitrary, stable advisory-lock key
/// Housekeeping cadence on the sweeper leader (M9).
pub const HOUSEKEEPING_EVERY: Duration = Duration::from_secs(3600);
/// Idempotency keys are replayable for 24 h (doc 04 §2.4, doc 05).
pub const IDEMPOTENCY_TTL: Duration = Duration::from_secs(24 * 3600);
/// Dead-lettered jobs stay inspectable for 30 days.
pub const DEAD_JOB_TTL: Duration = Duration::from_secs(30 * 86_400);

/// One claim loop: claim → (per-agent concurrency) → execute with heartbeats → complete.
pub async fn claim_loop(exec: Executor, stop: CancellationToken, root: CancellationToken) {
    let mut waker = match queue::Waker::connect(&exec.pool, Duration::from_secs(5)).await {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!(error = %e, "LISTEN unavailable; polling every 5 s");
            queue::Waker::polling(Duration::from_secs(5))
        }
    };
    while !stop.is_cancelled() {
        let job = match queue::claim(&exec.pool, "runs", &exec.worker_id, LEASE).await {
            Ok(j) => j,
            Err(e) => {
                tracing::warn!(error = %e, "claim failed");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let Some(job) = job else {
            tokio::select! {
                () = stop.cancelled() => break,
                () = waker.wait("runs") => {}
            }
            continue;
        };
        let Some(run_id) = job.payload["run_id"].as_str().map(str::to_owned) else {
            let _ = queue::fail(&exec.pool, job.id, "payload without run_id", Duration::ZERO).await;
            continue;
        };
        // Per-agent concurrency at claim time (doc 03 §3).
        if let Ok(Some(run)) = platform_db::runs::get(&exec.pool, &run_id).await
            && run.status == "queued"
            && let Ok(Some(agent)) = platform_db::agents::get(&exec.pool, &run.agent_id).await
            && platform_db::runs::active_count(&exec.pool, &run.agent_id)
                .await
                .unwrap_or(0)
                >= i64::from(agent.max_concurrency)
        {
            let _ = queue::delay(&exec.pool, job.id, Duration::from_secs(2)).await;
            continue;
        }
        let beat = {
            let (pool, worker, id, run_id) = (
                exec.pool.clone(),
                exec.worker_id.clone(),
                job.id,
                run_id.clone(),
            );
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(HEARTBEAT).await;
                    let _ = queue::heartbeat(&pool, id, &worker, LEASE).await;
                    let _ = platform_db::runs::heartbeat(&pool, &run_id).await;
                }
            })
        };
        let span = tracing::info_span!("run", run_id = %run_id, job_id = job.id);
        tracing::Instrument::instrument(exec.execute(&run_id, &root), span).await;
        beat.abort();
        if let Err(e) = queue::complete(&exec.pool, job.id).await {
            tracing::warn!(error = %e, "job completion failed");
        }
    }
}

/// Cancel signals from the API (`run:{id}:control`). Reconnects with backoff; the
/// executor's DB poll covers gaps.
pub fn spawn_control_listener(redis_url: String, inflight: Inflight) {
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            let res: redis::RedisResult<()> = async {
                let client = redis::Client::open(redis_url.as_str())?;
                let mut pubsub = client.get_async_pubsub().await?;
                pubsub.psubscribe(events::CONTROL_PATTERN).await?;
                let mut stream = pubsub.on_message();
                while let Some(msg) = stream.next().await {
                    if let Some(run_id) = events::run_id_from_control(msg.get_channel_name()) {
                        inflight.cancel(run_id, REASON_USER);
                    }
                }
                Ok(())
            }
            .await;
            if let Err(e) = res {
                tracing::warn!(error = %e, "control subscription failed; retrying");
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    });
}

/// Leader-elected sweeper: runs whose job lease expired (worker died) are failed
/// with `worker_shutdown` — never re-executed (doc 03 §3).
pub fn spawn_sweeper(pool: PgPool, redis: Option<redis::Client>, stop: CancellationToken) {
    tokio::spawn(async move {
        let mut last_housekeeping: Option<std::time::Instant> = None;
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(SWEEP_EVERY) => {}
            }
            let Ok(mut conn) = pool.acquire().await else {
                continue;
            };
            let leader: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
                .bind(SWEEPER_LOCK)
                .fetch_one(&mut *conn)
                .await
                .unwrap_or(false);
            if !leader {
                continue;
            }
            sweep_once(&pool, redis.as_ref()).await;
            queue_gauges(&pool).await;
            if last_housekeeping.is_none_or(|t| t.elapsed() >= HOUSEKEEPING_EVERY) {
                housekeeping(&pool).await;
                last_housekeeping = Some(std::time::Instant::now());
            }
            let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
                .bind(SWEEPER_LOCK)
                .execute(&mut *conn)
                .await;
        }
    });
}

/// Publish `jobs_ready{queue}` and `jobs_dead` (cheap counts on the leader only).
async fn queue_gauges(pool: &PgPool) {
    use platform_core::metrics;
    match platform_db::housekeeping::queue_depths(pool).await {
        Ok((ready, dead)) => {
            for q in ["runs", "evaluations", "scoring", "maintenance"] {
                let n = ready
                    .iter()
                    .find(|(name, _)| name == q)
                    .map_or(0, |(_, n)| *n);
                #[allow(clippy::cast_precision_loss)]
                metrics::set_gauge("jobs_ready", &[("queue", q)], n as f64);
            }
            #[allow(clippy::cast_precision_loss)]
            metrics::set_gauge("jobs_dead", &[], dead as f64);
        }
        Err(e) => tracing::debug!(error = %e, "queue depth query failed"),
    }
}

/// Hourly cleanup the app role is allowed to do (M9). Content and audit retention
/// run as the migrator via `platformctl retention` (append-only tables).
pub async fn housekeeping(pool: &PgPool) {
    use platform_core::metrics;
    use platform_db::housekeeping as hk;
    for (table, res) in [
        (
            "idempotency_keys",
            hk::purge_idempotency_keys(pool, IDEMPOTENCY_TTL).await,
        ),
        ("jobs_dead", hk::purge_dead_jobs(pool, DEAD_JOB_TTL).await),
    ] {
        match res {
            Ok(n) => {
                #[allow(clippy::cast_precision_loss)]
                metrics::add("housekeeping_deleted_total", &[("table", table)], n as f64);
                if n > 0 {
                    tracing::info!(table, deleted = n, "housekeeping");
                }
            }
            Err(e) => tracing::warn!(table, error = %e, "housekeeping failed"),
        }
    }
}

/// One sweep: fail runs whose job lease expired and delete their jobs. Returns the run ids.
pub async fn sweep_once(pool: &PgPool, redis: Option<&redis::Client>) -> Vec<String> {
    let mut swept = Vec::new();
    match queue::expired(pool, "runs", "run").await {
        Ok(jobs) => {
            for (job_id, payload) in jobs {
                if let Some(run_id) = payload["run_id"].as_str() {
                    let err = json!({ "code": "worker_shutdown", "message": "worker terminated mid-run", "retryable": true });
                    if let Ok(true) = platform_db::runs::finish(
                        pool,
                        run_id,
                        &["queued", "running", "cancelling"],
                        "failed",
                        None,
                        Some(&err),
                        &json!({}),
                        0.0,
                    )
                    .await
                    {
                        tracing::warn!(%run_id, "swept run of a dead worker");
                        Events::new(redis.cloned(), run_id)
                            .emit("run.failed", json!({ "status": "failed", "error": err }))
                            .await;
                        crate::scoring::after_run(pool, run_id).await;
                        swept.push(run_id.to_owned());
                    }
                }
                let _ = queue::complete(pool, job_id).await;
            }
        }
        Err(e) => tracing::warn!(error = %e, "sweep failed"),
    }
    swept
}

/// Claim loop for the `evaluations` and `scoring` queues (doc 05 jobs). Jobs are
/// heartbeated; an evaluation whose worker died is re-claimed after its lease and
/// resumes (the evaluation job is idempotent).
pub async fn background_loop(exec: Executor, queue_name: &'static str, stop: CancellationToken) {
    let mut waker = match queue::Waker::connect(&exec.pool, Duration::from_secs(5)).await {
        Ok(w) => w,
        Err(_) => queue::Waker::polling(Duration::from_secs(5)),
    };
    while !stop.is_cancelled() {
        let job = match queue::claim(&exec.pool, queue_name, &exec.worker_id, LEASE).await {
            Ok(Some(j)) => j,
            Ok(None) => {
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = waker.wait(queue_name) => {}
                }
                continue;
            }
            Err(e) => {
                tracing::warn!(error = %e, queue = queue_name, "claim failed");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let beat = {
            let (pool, worker, id) = (exec.pool.clone(), exec.worker_id.clone(), job.id);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(HEARTBEAT).await;
                    let _ = queue::heartbeat(&pool, id, &worker, LEASE).await;
                }
            })
        };
        let res = match (
            job.kind.as_str(),
            job.payload["evaluation_id"].as_str(),
            job.payload["run_id"].as_str(),
        ) {
            ("evaluation", Some(id), _) => {
                let span = tracing::info_span!("evaluation", evaluation_id = %id, job_id = job.id);
                tracing::Instrument::instrument(
                    crate::evaluation::run(&exec.pool, &exec.scoring, id, &stop),
                    span,
                )
                .await
            }
            ("judge_run", _, Some(run_id)) => {
                crate::scoring::judge_run(&exec.pool, &exec.scoring, run_id, stop.child_token())
                    .await
            }
            (kind, ..) => {
                tracing::warn!(kind, queue = queue_name, "unknown job kind; dropping");
                Ok(())
            }
        };
        beat.abort();
        let outcome = match res {
            // Shutdown mid-evaluation: release the lease so another worker resumes it.
            Ok(()) if stop.is_cancelled() && job.kind == "evaluation" => {
                queue::fail(&exec.pool, job.id, "worker shutdown", Duration::ZERO)
                    .await
                    .map(drop)
            }
            Ok(()) => queue::complete(&exec.pool, job.id).await,
            Err(e) => {
                tracing::warn!(error = %e, kind = %job.kind, "job failed; will retry");
                queue::fail(&exec.pool, job.id, &e.to_string(), Duration::from_secs(10))
                    .await
                    .map(drop)
            }
        };
        if let Err(e) = outcome {
            tracing::warn!(error = %e, "job bookkeeping failed");
        }
    }
}
