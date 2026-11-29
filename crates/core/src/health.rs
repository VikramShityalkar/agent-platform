//! `/healthz` (liveness) and `/readyz` (readiness) routes shared by the binaries.
//!
//! Readiness runs every registered check concurrently with a timeout and
//! reports each one. `critical` checks fail readiness (503); informational
//! ones (e.g. LLM providers on the API, doc 04 §9) are reported only.

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use axum::{Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::get};
use serde::Serialize;

type CheckFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
type CheckFn = Arc<dyn Fn() -> CheckFuture + Send + Sync>;

/// A named dependency probe.
#[derive(Clone)]
pub struct Check {
    name: &'static str,
    critical: bool,
    run: CheckFn,
}

impl Check {
    /// A check that fails readiness when it fails.
    pub fn critical<F, Fut>(name: &'static str, f: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        Self {
            name,
            critical: true,
            run: Arc::new(move || Box::pin(f())),
        }
    }

    /// A check that is reported but never fails readiness.
    pub fn informational<F, Fut>(name: &'static str, f: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        Self {
            critical: false,
            ..Self::critical(name, f)
        }
    }
}

/// Set of readiness checks for one service.
#[derive(Clone)]
pub struct Readiness {
    service: &'static str,
    checks: Vec<Check>,
    timeout: Duration,
}

impl Readiness {
    #[must_use]
    pub fn new(service: &'static str) -> Self {
        Self {
            service,
            checks: Vec::new(),
            timeout: Duration::from_secs(2),
        }
    }

    #[must_use]
    pub fn with(mut self, check: Check) -> Self {
        self.checks.push(check);
        self
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Run all checks concurrently, each bounded by the timeout.
    pub async fn evaluate(&self) -> ReadinessReport {
        let mut set = tokio::task::JoinSet::new();
        for (index, check) in self.checks.iter().enumerate() {
            let fut = (check.run)();
            let timeout = self.timeout;
            let (name, critical) = (check.name, check.critical);
            set.spawn(async move {
                let result = tokio::time::timeout(timeout, fut)
                    .await
                    .unwrap_or_else(|_| Err(format!("timed out after {}ms", timeout.as_millis())));
                (
                    index,
                    CheckResult {
                        name,
                        critical,
                        ok: result.is_ok(),
                        error: result.err(),
                    },
                )
            });
        }
        let mut results = Vec::with_capacity(self.checks.len());
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(pair) => results.push(pair),
                Err(e) => tracing::warn!(error = %e, "readiness check task failed"),
            }
        }
        results.sort_by_key(|(index, _)| *index);
        let checks: Vec<CheckResult> = results.into_iter().map(|(_, r)| r).collect();
        let ready = checks.len() == self.checks.len() && checks.iter().all(|c| c.ok || !c.critical);
        ReadinessReport {
            service: self.service,
            status: if ready { "ready" } else { "not_ready" },
            checks,
        }
    }
}

/// Body of `/readyz`.
#[derive(Debug, Serialize)]
pub struct ReadinessReport {
    pub service: &'static str,
    pub status: &'static str,
    pub checks: Vec<CheckResult>,
}

impl ReadinessReport {
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.status == "ready"
    }
}

/// One check's outcome. `error` is a short reason, never a secret.
#[derive(Debug, Serialize)]
pub struct CheckResult {
    pub name: &'static str,
    pub critical: bool,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Router with `GET /healthz` and `GET /readyz` (no auth).
pub fn router(readiness: Readiness) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .with_state(Arc::new(readiness))
}

async fn healthz() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok" }))
}

async fn readyz(State(readiness): State<Arc<Readiness>>) -> impl IntoResponse {
    let report = readiness.evaluate().await;
    let status = if report.is_ready() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    async fn call(app: Router, path: &str) -> (StatusCode, serde_json::Value) {
        let response = app
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn healthz_is_always_ok() {
        let app = router(
            Readiness::new("api").with(Check::critical("db", || async { Err("down".into()) })),
        );
        let (status, body) = call(app, "/healthz").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ok");
    }

    #[tokio::test]
    async fn readyz_ok_when_all_critical_pass() {
        let app = router(
            Readiness::new("api")
                .with(Check::critical("db", || async { Ok(()) }))
                .with(Check::informational("ollama", || async {
                    Err("unreachable".into())
                })),
        );
        let (status, body) = call(app, "/readyz").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ready");
        assert_eq!(body["checks"][0]["name"], "db");
        assert_eq!(body["checks"][1]["ok"], false);
        assert_eq!(body["checks"][1]["error"], "unreachable");
    }

    #[tokio::test]
    async fn readyz_503_when_a_critical_check_fails() {
        let app = router(
            Readiness::new("api")
                .with(Check::critical("db", || async { Ok(()) }))
                .with(Check::critical("redis", || async { Err("refused".into()) })),
        );
        let (status, body) = call(app, "/readyz").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "not_ready");
    }

    #[tokio::test]
    async fn slow_checks_time_out() {
        let readiness = Readiness::new("api")
            .with_timeout(Duration::from_millis(20))
            .with(Check::critical("slow", || async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(())
            }));
        let report = readiness.evaluate().await;
        assert!(!report.is_ready());
        assert!(
            report.checks[0]
                .error
                .as_deref()
                .unwrap()
                .contains("timed out")
        );
    }
}
