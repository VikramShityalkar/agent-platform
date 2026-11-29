//! Repository tests against a fresh Postgres database (compose; needs TEST_DATABASE_URL
//! with a superuser). Run: `scripts/in-network.sh cargo test -p platform-db -- --ignored`.

#![allow(clippy::unwrap_used, clippy::expect_used)] // integration-test helpers

use platform_core::agent_config::{AgentConfigInput, ModelDefaults};
use platform_core::config::ProviderId;
use platform_db::{agents, audit, idempotency, identities, versions};
use serde_json::json;
use sqlx::{Connection, Executor, PgConnection, PgPool};

async fn fresh(tag: &str) -> (PgPool, String) {
    let admin = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let name = format!("repotest_{tag}_{}", std::process::id());
    let mut c = PgConnection::connect(&admin).await.unwrap();
    c.execute(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)").as_str())
        .await
        .unwrap();
    c.execute(format!("CREATE DATABASE {name}").as_str())
        .await
        .unwrap();
    let base = admin.rsplit_once('/').unwrap().0.to_owned();
    let pool = PgPool::connect(&format!("{base}/{name}")).await.unwrap();
    platform_db::MIGRATOR.run(&pool).await.unwrap();
    (pool, format!("{base}/{name}"))
}

async fn drop_db(url: &str) {
    let admin = std::env::var("TEST_DATABASE_URL").unwrap();
    let name = url.rsplit_once('/').unwrap().1;
    let mut c = PgConnection::connect(&admin).await.unwrap();
    let _ = c
        .execute(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)").as_str())
        .await;
}

fn config(tools: &[&str]) -> platform_core::agent_config::AgentConfig {
    let tools: Vec<_> = tools.iter().map(|t| json!({ "name": t })).collect();
    serde_json::from_value::<AgentConfigInput>(json!({ "system_prompt": "x", "tools": tools }))
        .unwrap()
        .normalize(&ModelDefaults {
            default_provider: ProviderId::Ollama,
            ollama_default_model: "qwen3:8b".into(),
            anthropic_default_model: "claude-opus-5-5".into(),
        })
        .unwrap()
}

async fn new_agent(pool: &PgPool, id: &str) {
    let mut tx = pool.begin().await.unwrap();
    agents::insert(
        &mut tx,
        &agents::NewAgent {
            id,
            name: id,
            slug: id,
            description: None,
            owner_sub: "o",
            owner_username: None,
            max_concurrency: 5,
        },
    )
    .await
    .unwrap();
    identities::insert(&mut tx, id, &format!("agent-{id}"))
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "needs Postgres"]
async fn versions_publish_and_ceiling() {
    let (pool, url) = fresh("ver").await;
    new_agent(&pool, "agt_a").await;
    let mut tx = pool.begin().await.unwrap();
    assert_eq!(
        versions::insert_next(&mut tx, "agt_a", &config(&["echo"]), None, "o")
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        versions::insert_next(
            &mut tx,
            "agt_a",
            &config(&["echo", "http_fetch"]),
            None,
            "o"
        )
        .await
        .unwrap(),
        2
    );
    assert_eq!(
        versions::insert_next(&mut tx, "agt_a", &config(&["calculator"]), None, "o")
            .await
            .unwrap(),
        3
    );
    versions::publish(&mut tx, "agt_a", 1).await.unwrap();
    versions::publish(&mut tx, "agt_a", 3).await.unwrap();
    versions::retire(&mut tx, "agt_a", 2).await.unwrap();
    // Ceiling: non-retired versions (1 superseded + 3 published).
    assert_eq!(
        versions::ceiling(&mut tx, "agt_a").await.unwrap(),
        ["tool:calculator", "tool:echo"]
    );
    tx.commit().await.unwrap();
    let statuses: Vec<_> = versions::list(&pool, "agt_a", None, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.status)
        .collect();
    assert_eq!(statuses, ["published", "retired", "superseded"]);
    let a = agents::get(&pool, "agt_a").await.unwrap().unwrap();
    assert_eq!((a.published_version, a.latest_version), (Some(3), 3));
    assert_eq!(
        versions::count_using_scope(&pool, "tool:http_fetch")
            .await
            .unwrap(),
        0
    );
    // At most one published version per agent (partial unique index).
    let dup = sqlx::query("UPDATE platform.agent_versions SET status = 'published' WHERE agent_id = 'agt_a' AND version = 1")
        .execute(&pool)
        .await;
    assert!(dup.is_err());
    drop_db(&url).await;
}

#[tokio::test]
#[ignore = "needs Postgres"]
async fn optimistic_locking_and_unique_names() {
    let (pool, url) = fresh("lock").await;
    new_agent(&pool, "agt_b").await;
    let mut c = pool.acquire().await.unwrap();
    let rv = agents::get(&pool, "agt_b")
        .await
        .unwrap()
        .unwrap()
        .row_version;
    let patch = agents::AgentPatch {
        name: None,
        description: Some(Some("d")),
        max_concurrency: None,
    };
    agents::update(&mut c, "agt_b", &patch, Some(rv))
        .await
        .unwrap();
    assert!(matches!(
        agents::update(&mut c, "agt_b", &patch, Some(rv)).await,
        Err(platform_db::DbError::Conflict)
    ));
    let mut tx = pool.begin().await.unwrap();
    let dup = agents::insert(
        &mut tx,
        &agents::NewAgent {
            id: "agt_c",
            name: "agt_b",
            slug: "other",
            description: None,
            owner_sub: "o",
            owner_username: None,
            max_concurrency: 5,
        },
    )
    .await
    .unwrap_err();
    assert!(dup.is_unique_violation());
    drop(tx);
    drop(c);
    drop_db(&url).await;
}

#[tokio::test]
#[ignore = "needs Postgres"]
async fn idempotency_lifecycle() {
    let (pool, url) = fresh("idem").await;
    use idempotency::Begin;
    assert_eq!(
        idempotency::begin(&pool, "u", "POST /x", "k", "h1")
            .await
            .unwrap(),
        Begin::Proceed
    );
    assert_eq!(
        idempotency::begin(&pool, "u", "POST /x", "k", "h1")
            .await
            .unwrap(),
        Begin::Conflict { in_flight: true }
    );
    idempotency::finish(&pool, "u", "POST /x", "k", 201, &json!({ "id": 1 }))
        .await
        .unwrap();
    assert_eq!(
        idempotency::begin(&pool, "u", "POST /x", "k", "h1")
            .await
            .unwrap(),
        Begin::Replay {
            status: 201,
            body: json!({ "id": 1 })
        }
    );
    assert_eq!(
        idempotency::begin(&pool, "u", "POST /x", "k", "h2")
            .await
            .unwrap(),
        Begin::Conflict { in_flight: false }
    );
    // Scoped per principal; expired keys are forgotten.
    assert_eq!(
        idempotency::begin(&pool, "other", "POST /x", "k", "h2")
            .await
            .unwrap(),
        Begin::Proceed
    );
    sqlx::query("UPDATE platform.idempotency_keys SET created_at = now() - interval '25 hours'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        idempotency::begin(&pool, "u", "POST /x", "k", "h2")
            .await
            .unwrap(),
        Begin::Proceed
    );
    idempotency::abandon(&pool, "u", "POST /x", "k")
        .await
        .unwrap();
    assert_eq!(
        idempotency::begin(&pool, "u", "POST /x", "k", "h3")
            .await
            .unwrap(),
        Begin::Proceed
    );
    drop_db(&url).await;
}

#[tokio::test]
#[ignore = "needs Postgres"]
async fn audit_log_is_append_only_for_the_app_role() {
    let (pool, url) = fresh("audit").await;
    let mut c = pool.acquire().await.unwrap();
    audit::record(
        &mut c,
        &audit::AuditEntry {
            actor_type: "user",
            actor_sub: "u",
            action: "agent.create",
            resource_type: "agent",
            resource_id: "agt_x",
            request_id: None,
            details: json!({}),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        audit::actions_for(&pool, "agent", "agt_x").await.unwrap(),
        ["agent.create"]
    );
    drop(c);

    // Connect as platform_app (password from the env) to the same database.
    let app_pw = std::env::var("PLATFORM_APP_DB_PASSWORD").unwrap();
    let host_db = url.rsplit_once('@').unwrap().1;
    let mut app = PgConnection::connect(&format!("postgres://platform_app:{app_pw}@{host_db}"))
        .await
        .unwrap();
    let del = sqlx::query("DELETE FROM platform.audit_log")
        .execute(&mut app)
        .await;
    assert!(del.unwrap_err().to_string().contains("permission denied"));
    let upd = sqlx::query("UPDATE platform.audit_log SET action = 'x'")
        .execute(&mut app)
        .await;
    assert!(upd.is_err());
    sqlx::query("SELECT count(*) FROM platform.audit_log")
        .execute(&mut app)
        .await
        .unwrap();
    app.close().await.unwrap();
    drop_db(&url).await;
}

#[tokio::test]
#[ignore = "needs Postgres"]
async fn housekeeping_purges_only_expired_rows() {
    use platform_db::housekeeping as hk;
    use std::time::Duration;
    let (pool, url) = fresh("hk").await;
    pool.execute(
        "INSERT INTO platform.idempotency_keys (principal_sub, endpoint, key, body_hash, created_at)
         VALUES ('u', 'POST /v1/runs', 'old', 'h', now() - interval '25 hours'),
                ('u', 'POST /v1/runs', 'new', 'h', now());
         INSERT INTO platform.jobs_dead (id, queue, kind, payload, attempts, created_at, died_at)
         VALUES (1, 'scoring', 'judge_run', '{}', 5, now(), now() - interval '31 days'),
                (2, 'scoring', 'judge_run', '{}', 5, now(), now());
         INSERT INTO platform.jobs (queue, kind, payload, max_attempts)
         VALUES ('runs', 'run', '{}', 1), ('runs', 'run', '{}', 1), ('scoring', 'x', '{}', 1);",
    )
    .await
    .unwrap();
    let day = Duration::from_secs(86_400);
    assert_eq!(hk::purge_idempotency_keys(&pool, day).await.unwrap(), 1);
    assert_eq!(hk::purge_dead_jobs(&pool, 30 * day).await.unwrap(), 1);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM platform.idempotency_keys")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 1);
    let (ready, dead) = hk::queue_depths(&pool).await.unwrap();
    assert_eq!(dead, 1);
    let runs = ready.iter().find(|(q, _)| q == "runs").unwrap().1;
    assert_eq!(runs, 2);
    pool.close().await;
    drop_db(&url).await;
}
