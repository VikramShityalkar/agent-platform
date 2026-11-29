//! Dependency probes with wait/retry, shared by `bootstrap`.

use std::{
    future::Future,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use sqlx::{Connection, PgConnection};

/// Retry `probe` every 2 s until it succeeds or `wait` elapses.
pub async fn wait_for<F, Fut>(name: &str, wait: Duration, mut probe: F) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let start = Instant::now();
    let mut last_err;
    loop {
        match probe().await {
            Ok(()) => {
                println!("  ✓ {name}");
                return Ok(());
            }
            Err(e) => last_err = e,
        }
        if start.elapsed() >= wait {
            bail!("{name} not ready after {}s: {last_err:#}", wait.as_secs());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub async fn postgres(url: &str) -> anyhow::Result<()> {
    let mut conn = PgConnection::connect(url).await.context("connect")?;
    sqlx::query("SELECT 1").execute(&mut conn).await?;
    conn.close().await?;
    Ok(())
}

/// GET `url` and require a 2xx.
pub async fn http_ok(http: &reqwest::Client, url: &str) -> anyhow::Result<()> {
    let res = http.get(url).send().await?;
    if res.status().is_success() {
        Ok(())
    } else {
        bail!("{url} returned {}", res.status())
    }
}
