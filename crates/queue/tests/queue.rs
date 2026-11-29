//! Queue tests against a fresh Postgres database (compose; needs TEST_DATABASE_URL).
//! `scripts/in-network.sh cargo test -p platform-queue -- --ignored`

#![allow(clippy::unwrap_used, clippy::expect_used)] // test helpers

use std::{collections::HashSet, sync::Arc, time::Duration};

use platform_queue::{NewJob, Waker, claim, complete, delay, enqueue, expired, fail, heartbeat};
use serde_json::json;
use sqlx::{Connection, Executor, PgConnection, PgPool};

async fn fresh(tag: &str) -> PgPool {
    let admin = std::env::var("TEST_DATABASE_URL").unwrap();
    let name = format!("qtest_{tag}_{}", std::process::id());
    let mut c = PgConnection::connect(&admin).await.unwrap();
    c.execute(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)").as_str())
        .await
        .unwrap();
    c.execute(format!("CREATE DATABASE {name}").as_str())
        .await
        .unwrap();
    let pool = PgPool::connect(&format!("{}/{name}", admin.rsplit_once('/').unwrap().0))
        .await
        .unwrap();
    platform_db::MIGRATOR.run(&pool).await.unwrap();
    pool
}

fn job(i: usize) -> NewJob<'static> {
    NewJob {
        queue: "runs",
        kind: "run",
        payload: json!({ "n": i }),
        dedup_key: None,
        priority: 100,
        max_attempts: 1,
        delay: Duration::ZERO,
    }
}

#[tokio::test]
#[ignore = "needs Postgres"]
async fn n_workers_never_double_claim() {
    let pool = fresh("claim").await;
    let mut c = pool.acquire().await.unwrap();
    for i in 0..200 {
        enqueue(&mut c, &job(i)).await.unwrap();
    }
    drop(c);
    let seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let mut tasks = Vec::new();
    for w in 0..8 {
        let (pool, seen) = (pool.clone(), seen.clone());
        tasks.push(tokio::spawn(async move {
            while let Some(j) = claim(&pool, "runs", &format!("w{w}"), Duration::from_secs(30))
                .await
                .unwrap()
            {
                seen.lock().await.push(j.id);
                complete(&pool, j.id).await.unwrap();
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let seen = seen.lock().await;
    let unique: HashSet<_> = seen.iter().collect();
    assert_eq!(
        (seen.len(), unique.len()),
        (200, 200),
        "every job exactly once"
    );
}

#[tokio::test]
#[ignore = "needs Postgres"]
async fn dedup_lease_delay_and_dead_letter() {
    let pool = fresh("life").await;
    let mut c = pool.acquire().await.unwrap();
    let mut j = job(1);
    j.dedup_key = Some("run:1");
    assert!(enqueue(&mut c, &j).await.unwrap().is_some());
    assert!(enqueue(&mut c, &j).await.unwrap().is_none(), "dedup");
    drop(c);

    let a = claim(&pool, "runs", "w1", Duration::from_secs(1))
        .await
        .unwrap()
        .unwrap();
    assert!(
        claim(&pool, "runs", "w2", Duration::from_secs(1))
            .await
            .unwrap()
            .is_none(),
        "leased"
    );
    assert!(
        heartbeat(&pool, a.id, "w1", Duration::from_millis(200))
            .await
            .unwrap()
    );
    assert!(
        !heartbeat(&pool, a.id, "w2", Duration::from_secs(1))
            .await
            .unwrap(),
        "only the owner"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        expired(&pool, "runs", "run").await.unwrap().len(),
        1,
        "lease expired"
    );

    // Delay releases without consuming an attempt.
    let again = claim(&pool, "runs", "w2", Duration::from_secs(5))
        .await
        .unwrap()
        .unwrap();
    delay(&pool, again.id, Duration::from_millis(300))
        .await
        .unwrap();
    assert!(
        claim(&pool, "runs", "w2", Duration::from_secs(5))
            .await
            .unwrap()
            .is_none(),
        "delayed"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    let third = claim(&pool, "runs", "w2", Duration::from_secs(5))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(third.id, a.id);

    // max_attempts = 1 → dead letter on failure.
    assert!(fail(&pool, third.id, "boom", Duration::ZERO).await.unwrap());
    let dead: i64 = sqlx::query_scalar("SELECT count(*) FROM platform.jobs_dead")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(dead, 1);

    // Retryable job comes back after the delay.
    let mut c = pool.acquire().await.unwrap();
    let mut r = job(2);
    r.queue = "maintenance";
    r.max_attempts = 3;
    enqueue(&mut c, &r).await.unwrap();
    drop(c);
    let m = claim(&pool, "maintenance", "w", Duration::from_secs(5))
        .await
        .unwrap()
        .unwrap();
    assert!(
        !fail(&pool, m.id, "transient", Duration::ZERO)
            .await
            .unwrap()
    );
    assert_eq!(
        claim(&pool, "maintenance", "w", Duration::from_secs(5))
            .await
            .unwrap()
            .unwrap()
            .attempts,
        2
    );
}

#[tokio::test]
#[ignore = "needs Postgres"]
async fn notify_wakes_waiters_on_commit_only() {
    let pool = fresh("notify").await;
    let mut waker = Waker::connect(&pool, Duration::from_secs(10))
        .await
        .unwrap();
    let p2 = pool.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut tx = p2.begin().await.unwrap();
        enqueue(&mut tx, &job(1)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await; // not visible before commit
        tx.commit().await.unwrap();
    });
    let start = std::time::Instant::now();
    waker.wait("runs").await;
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_millis(450) && waited < Duration::from_secs(5),
        "{waited:?}"
    );
    assert!(
        claim(&pool, "runs", "w", Duration::from_secs(5))
            .await
            .unwrap()
            .is_some()
    );
}
