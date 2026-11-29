//! Minimal process-wide metrics in the Prometheus text exposition format (M9).
//!
//! Deliberately tiny (counters and gauges, no histograms): the platform's
//! interesting latencies already live in Langfuse traces, and this keeps the
//! dependency tree free of a metrics stack. Label values must come from bounded
//! sets (status codes, decision codes, registered tool names) — never ids.
//!
//! ```
//! platform_core::metrics::inc("runs_finished_total", &[("status", "succeeded")]);
//! assert!(platform_core::metrics::render().contains("runs_finished_total{status=\"succeeded\"}"));
//! ```

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{Mutex, OnceLock},
    time::Instant,
};

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{HeaderValue, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Counter,
    Gauge,
}

type Key = (String, Vec<(String, String)>);

#[derive(Default)]
struct Registry {
    values: BTreeMap<Key, (Kind, f64)>,
}

fn registry() -> &'static Mutex<Registry> {
    static REG: OnceLock<Mutex<Registry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(Registry::default()))
}

fn with_registry<T>(f: impl FnOnce(&mut Registry) -> T) -> T {
    // A panic while holding the lock leaves plain numbers behind: keep using them.
    let mut guard = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(&mut guard)
}

fn key(name: &str, labels: &[(&str, &str)]) -> Key {
    let mut l: Vec<(String, String)> = labels
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    l.sort();
    (name.to_owned(), l)
}

/// Add `v` to a counter.
pub fn add(name: &str, labels: &[(&str, &str)], v: f64) {
    with_registry(|r| {
        r.values
            .entry(key(name, labels))
            .or_insert((Kind::Counter, 0.0))
            .1 += v;
    });
}

/// Increment a counter by one.
pub fn inc(name: &str, labels: &[(&str, &str)]) {
    add(name, labels, 1.0);
}

/// Set a gauge.
pub fn set_gauge(name: &str, labels: &[(&str, &str)], v: f64) {
    with_registry(|r| {
        r.values.insert(key(name, labels), (Kind::Gauge, v));
    });
}

/// Help text for the metrics the platform emits (unknown names get a generic line).
fn help(name: &str) -> &'static str {
    match name {
        "http_requests_total" => "HTTP requests served, by service, method and status code.",
        "http_request_duration_seconds_sum" => "Total seconds spent serving HTTP requests.",
        "http_request_duration_seconds_count" => "HTTP requests timed.",
        "runs_finished_total" => "Runs that reached a terminal status, by status and error code.",
        "llm_tokens_total" => "LLM tokens used by runs, by provider and direction.",
        "tool_calls_total" => "Tool-gateway decisions, by tool, decision and deny code.",
        "identity_reconcile_total" => "Identity reconciler findings, by kind.",
        "keycloak_system_client_changes_total" => {
            "Security-relevant changes detected on Keycloak system clients (FGAP fallback alert)."
        }
        "housekeeping_deleted_total" => "Rows deleted by the worker's housekeeping, by table.",
        "jobs_ready" => "Ready (unlocked) jobs per queue.",
        "jobs_dead" => "Dead-lettered jobs.",
        _ => "Agent Platform metric.",
    }
}

fn escape(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Render everything in the Prometheus text format (version 0.0.4).
#[must_use]
pub fn render() -> String {
    with_registry(|r| {
        let mut out = String::new();
        let mut last = "";
        for ((name, labels), (kind, v)) in &r.values {
            if name != last {
                let t = match kind {
                    Kind::Counter => "counter",
                    Kind::Gauge => "gauge",
                };
                let _ = writeln!(out, "# HELP {name} {}", help(name));
                let _ = writeln!(out, "# TYPE {name} {t}");
                last = name;
            }
            out.push_str(name);
            if !labels.is_empty() {
                out.push('{');
                for (i, (k, val)) in labels.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    let _ = write!(out, "{k}=\"{}\"", escape(val));
                }
                out.push('}');
            }
            let _ = writeln!(out, " {v}");
        }
        out
    })
}

async fn metrics_handler() -> Response {
    let mut res = render().into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    res
}

/// `GET /metrics`.
pub fn router() -> Router {
    Router::new().route("/metrics", get(metrics_handler))
}

/// Count and time every request as `http_requests_total{service,method,status}`.
/// Paths are not labels (unbounded); per-route detail lives in the request log.
pub fn http_layer(router: Router, service: &'static str) -> Router {
    router.layer(middleware::from_fn(
        move |req: Request<Body>, next: Next| async move {
            let method = req.method().as_str().to_owned();
            let started = Instant::now();
            let res = next.run(req).await;
            let status = res.status().as_u16().to_string();
            inc(
                "http_requests_total",
                &[
                    ("service", service),
                    ("method", &method),
                    ("status", &status),
                ],
            );
            add(
                "http_request_duration_seconds_sum",
                &[("service", service)],
                started.elapsed().as_secs_f64(),
            );
            inc(
                "http_request_duration_seconds_count",
                &[("service", service)],
            );
            res
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use tower::ServiceExt;

    #[test]
    fn renders_counters_and_gauges_with_sorted_escaped_labels() {
        inc("test_m_total", &[("b", "2"), ("a", "1")]);
        inc("test_m_total", &[("a", "1"), ("b", "2")]);
        set_gauge("test_g", &[("q", "x\"y")], 3.5);
        set_gauge("test_g", &[("q", "x\"y")], 4.0);
        let text = render();
        assert!(text.contains("test_m_total{a=\"1\",b=\"2\"} 2"), "{text}");
        assert!(text.contains("# TYPE test_m_total counter"));
        assert!(text.contains("test_g{q=\"x\\\"y\"} 4"), "{text}");
        assert!(text.contains("# TYPE test_g gauge"));
        assert_eq!(text.matches("# TYPE test_m_total").count(), 1);
    }

    #[tokio::test]
    async fn http_layer_counts_requests_and_endpoint_serves_text() {
        let app = http_layer(router().route("/ok", get(|| async { "ok" })), "test-svc");
        let res = app
            .clone()
            .oneshot(Request::builder().uri("/ok").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            res.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/plain")
        );
        let body = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            text.contains(
                "http_requests_total{method=\"GET\",service=\"test-svc\",status=\"200\"} 1"
            ),
            "{text}"
        );
    }
}
