//! Agent status cache for gateway check 3 (doc 03 §6.2): cached 30 s, busted
//! instantly by messages on the Redis `agent-status` channel (payload: agent id,
//! or `*` to drop everything).

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::StreamExt;
use sqlx::PgPool;
use tokio::sync::RwLock;

pub const TTL: Duration = Duration::from_secs(30);
pub const CHANNEL: &str = "agent-status";

pub struct StatusCache {
    pool: PgPool,
    ttl: Duration,
    entries: RwLock<HashMap<String, (bool, Instant)>>,
}

impl StatusCache {
    #[must_use]
    pub fn new(pool: PgPool, ttl: Duration) -> Self {
        Self {
            pool,
            ttl,
            entries: RwLock::new(HashMap::new()),
        }
    }

    /// True iff the agent and its identity are both `active` in the platform DB.
    ///
    /// # Errors
    /// Database errors (the gateway then fails closed).
    pub async fn is_active(&self, agent_id: &str) -> Result<bool, sqlx::Error> {
        if let Some((active, at)) = self.entries.read().await.get(agent_id)
            && at.elapsed() < self.ttl
        {
            return Ok(*active);
        }
        let active = sqlx::query_scalar::<_, bool>(
            "SELECT a.status = 'active' AND i.status = 'active'
             FROM platform.agents a JOIN platform.agent_identities i ON i.agent_id = a.id
             WHERE a.id = $1",
        )
        .bind(agent_id)
        .fetch_optional(&self.pool)
        .await?
        .unwrap_or(false);
        self.entries
            .write()
            .await
            .insert(agent_id.to_owned(), (active, Instant::now()));
        Ok(active)
    }

    pub async fn bust(&self, agent_id: &str) {
        let mut e = self.entries.write().await;
        if agent_id == "*" {
            e.clear();
        } else {
            e.remove(agent_id);
        }
    }
}

/// Subscribe to `agent-status` and bust the cache on every message. Reconnects
/// with backoff; while disconnected the 30 s TTL still bounds staleness.
pub fn spawn_subscriber(redis_url: String, cache: Arc<StatusCache>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            match subscribe_once(&redis_url, &cache).await {
                Ok(()) => tracing::warn!("agent-status subscription ended; reconnecting"),
                Err(e) => tracing::warn!(error = %e, "agent-status subscription failed; retrying"),
            }
            // Anything may have changed while disconnected.
            cache.bust("*").await;
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    })
}

async fn subscribe_once(redis_url: &str, cache: &StatusCache) -> redis::RedisResult<()> {
    let client = redis::Client::open(redis_url)?;
    let mut pubsub = client.get_async_pubsub().await?;
    pubsub.subscribe(CHANNEL).await?;
    tracing::info!(channel = CHANNEL, "subscribed");
    let mut stream = pubsub.on_message();
    while let Some(msg) = stream.next().await {
        if let Ok(agent_id) = msg.get_payload::<String>() {
            tracing::debug!(%agent_id, "agent status cache bust");
            cache.bust(&agent_id).await;
        }
    }
    Ok(())
}
