//! `platformctl migrate`: apply embedded migrations as `platform_migrator` (doc 05 §6).

use anyhow::Context;
use sqlx::{Connection, PgConnection};

pub async fn run() -> anyhow::Result<()> {
    let url = std::env::var("DATABASE_MIGRATOR_URL")
        .context("DATABASE_MIGRATOR_URL is not set (run `platformctl dev-secrets`)")?;
    let mut conn = PgConnection::connect(&url)
        .await
        .context("connecting as migrator")?;
    let before = applied(&mut conn).await;
    platform_db::MIGRATOR
        .run(&mut conn)
        .await
        .context("applying migrations")?;
    let after = applied(&mut conn).await;
    println!(
        "  ✓ migrations: {after} applied ({} new)",
        after.saturating_sub(before)
    );
    Ok(())
}

async fn applied(conn: &mut PgConnection) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM _sqlx_migrations WHERE success")
        .fetch_one(conn)
        .await
        .unwrap_or(0)
}
