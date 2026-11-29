//! Keycloak JWKS cache (doc 02 §5).
//!
//! Keys are fetched from the **internal** Keycloak URL, never from a token's `iss`.
//! An unknown `kid` triggers a refetch, at most once per cooldown (30 s), so a flood
//! of forged `kid`s cannot hammer Keycloak. A background task refreshes every 10 min.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use jsonwebtoken::{
    DecodingKey,
    jwk::{JwkSet, PublicKeyUse},
};
use tokio::sync::{Mutex, RwLock};

use crate::AuthError;

pub const DEFAULT_COOLDOWN: Duration = Duration::from_secs(30);
pub const DEFAULT_REFRESH_EVERY: Duration = Duration::from_secs(600);

pub struct JwksCache {
    http: reqwest::Client,
    url: String,
    cooldown: Duration,
    keys: RwLock<HashMap<String, Arc<DecodingKey>>>,
    last_fetch: Mutex<Option<Instant>>,
}

impl JwksCache {
    #[must_use]
    pub fn new(http: reqwest::Client, url: impl Into<String>) -> Self {
        Self::with_cooldown(http, url, DEFAULT_COOLDOWN)
    }

    #[must_use]
    pub fn with_cooldown(
        http: reqwest::Client,
        url: impl Into<String>,
        cooldown: Duration,
    ) -> Self {
        Self {
            http,
            url: url.into(),
            cooldown,
            keys: RwLock::new(HashMap::new()),
            last_fetch: Mutex::new(None),
        }
    }

    /// The key for `kid`, refetching the JWKS once (subject to cooldown) if unknown.
    ///
    /// # Errors
    /// [`AuthError::UnknownKey`] if still unknown; [`AuthError::KeysUnavailable`] if
    /// Keycloak cannot be reached and no keys are cached at all.
    pub async fn key(&self, kid: &str) -> Result<Arc<DecodingKey>, AuthError> {
        if let Some(k) = self.keys.read().await.get(kid) {
            return Ok(k.clone());
        }
        match self.refresh_if_allowed().await {
            Ok(_) => {}
            Err(e) if self.keys.read().await.is_empty() => return Err(e),
            Err(_) => {}
        }
        self.keys
            .read()
            .await
            .get(kid)
            .cloned()
            .ok_or(AuthError::UnknownKey)
    }

    /// Refetch unless the last fetch was within the cooldown. Returns whether it fetched.
    async fn refresh_if_allowed(&self) -> Result<bool, AuthError> {
        let mut last = self.last_fetch.lock().await;
        if last.is_some_and(|t| t.elapsed() < self.cooldown) {
            return Ok(false);
        }
        *last = Some(Instant::now());
        drop(last);
        self.refresh().await.map(|()| true)
    }

    /// Fetch the JWKS now and replace the cached keys.
    ///
    /// # Errors
    /// [`AuthError::KeysUnavailable`] on network/HTTP/parse failure (cache kept).
    pub async fn refresh(&self) -> Result<(), AuthError> {
        let set: JwkSet = async {
            let res = self.http.get(&self.url).send().await?.error_for_status()?;
            res.json::<JwkSet>().await
        }
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "JWKS fetch failed");
            AuthError::KeysUnavailable
        })?;

        let mut keys = HashMap::new();
        for jwk in &set.keys {
            // Keycloak also publishes an encryption key (use=enc); only signing keys count.
            if matches!(jwk.common.public_key_use, Some(PublicKeyUse::Encryption)) {
                continue;
            }
            let Some(kid) = jwk.common.key_id.clone() else {
                continue;
            };
            match DecodingKey::from_jwk(jwk) {
                Ok(k) => {
                    keys.insert(kid, Arc::new(k));
                }
                Err(e) => tracing::debug!(%kid, error = %e, "skipping unusable JWK"),
            }
        }
        tracing::debug!(count = keys.len(), "JWKS refreshed");
        *self.keys.write().await = keys;
        Ok(())
    }

    /// Refresh periodically in the background. Failures are logged; the cache is kept.
    pub fn spawn_background_refresh(
        self: &Arc<Self>,
        every: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            loop {
                tick.tick().await;
                let _ = this.refresh().await;
            }
        })
    }
}
