//! Span data, OTLP/HTTP JSON encoding and sinks.
//!
//! [`LangfuseExporter`] never blocks the caller: spans go into a bounded queue
//! (oldest dropped when full) drained by a background task that POSTs batches.
//! Export failures are counted and logged (rate-limited), never propagated —
//! Langfuse outages must not fail or slow runs (doc 06 §7).

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::sync::Notify;

/// An attribute value (the OTLP types we use).
#[derive(Debug, Clone, PartialEq)]
pub enum AttrValue {
    Str(String),
    Int(i64),
    StrArray(Vec<String>),
}

impl AttrValue {
    fn to_otlp(&self) -> Value {
        match self {
            Self::Str(s) => json!({ "stringValue": s }),
            Self::Int(i) => json!({ "intValue": i.to_string() }),
            Self::StrArray(a) => {
                json!({ "arrayValue": { "values": a.iter().map(|s| json!({ "stringValue": s })).collect::<Vec<_>>() } })
            }
        }
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }
}

/// One finished span.
#[derive(Debug, Clone, PartialEq)]
pub struct SpanData {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub name: String,
    pub start_ns: u128,
    pub end_ns: u128,
    pub attributes: Vec<(String, AttrValue)>,
}

impl SpanData {
    #[must_use]
    pub fn attr(&self, key: &str) -> Option<&AttrValue> {
        self.attributes
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    #[must_use]
    pub fn attr_str(&self, key: &str) -> Option<&str> {
        self.attr(key).and_then(AttrValue::as_str)
    }
}

/// OTLP/JSON `ExportTraceServiceRequest` body.
#[must_use]
pub fn to_otlp_json(service: &str, spans: &[SpanData]) -> Value {
    let spans: Vec<Value> = spans
        .iter()
        .map(|s| {
            let mut span = json!({
                "traceId": s.trace_id, "spanId": s.span_id, "name": s.name, "kind": 1,
                "startTimeUnixNano": s.start_ns.to_string(), "endTimeUnixNano": s.end_ns.to_string(),
                "attributes": s.attributes.iter().map(|(k, v)| json!({ "key": k, "value": v.to_otlp() })).collect::<Vec<_>>(),
            });
            if let Some(p) = &s.parent_span_id {
                span["parentSpanId"] = json!(p);
            }
            span
        })
        .collect();
    json!({ "resourceSpans": [{
        "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": service } }] },
        "scopeSpans": [{ "scope": { "name": "agent-platform" }, "spans": spans }]
    }] })
}

/// Where finished spans go.
pub trait SpanSink: Send + Sync {
    /// Must not block or fail.
    fn export(&self, span: SpanData);
}

/// Drops everything (Langfuse disabled).
pub struct NoopSink;

impl SpanSink for NoopSink {
    fn export(&self, _: SpanData) {}
}

/// Collects spans for assertions.
#[derive(Default, Clone)]
pub struct InMemorySink {
    pub spans: Arc<Mutex<Vec<SpanData>>>,
}

impl InMemorySink {
    #[must_use]
    pub fn take(&self) -> Vec<SpanData> {
        std::mem::take(
            &mut *self
                .spans
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

impl SpanSink for InMemorySink {
    fn export(&self, span: SpanData) {
        self.spans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(span);
    }
}

/// Exporter settings.
#[derive(Debug, Clone)]
pub struct ExporterConfig {
    pub base_url: String,
    pub public_key: String,
    pub secret_key: platform_core::Secret,
    pub service: String,
    pub batch_size: usize,
    pub interval: Duration,
    pub queue_capacity: usize,
    pub timeout: Duration,
}

struct Shared {
    queue: Mutex<VecDeque<SpanData>>,
    notify: Notify,
    dropped: AtomicU64,
    exported: AtomicU64,
    failed_batches: AtomicU64,
    capacity: usize,
}

/// Batching OTLP/JSON exporter to Langfuse (`/api/public/otel/v1/traces`).
#[derive(Clone)]
pub struct LangfuseExporter {
    shared: Arc<Shared>,
}

impl LangfuseExporter {
    /// Spawn the background sender. Requires a Tokio runtime.
    #[must_use]
    pub fn start(cfg: ExporterConfig) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
            dropped: AtomicU64::new(0),
            exported: AtomicU64::new(0),
            failed_batches: AtomicU64::new(0),
            capacity: cfg.queue_capacity.max(1),
        });
        let s2 = shared.clone();
        tokio::spawn(async move { sender(cfg, s2).await });
        Self { shared }
    }

    /// Spans dropped because the queue was full.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn exported(&self) -> u64 {
        self.shared.exported.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn failed_batches(&self) -> u64 {
        self.shared.failed_batches.load(Ordering::Relaxed)
    }

    /// Wait (bounded) until the queue is empty — on graceful shutdown.
    pub async fn flush(&self, max_wait: Duration) {
        let deadline = tokio::time::Instant::now() + max_wait;
        self.shared.notify.notify_one();
        while tokio::time::Instant::now() < deadline {
            if self
                .shared
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
            {
                // Give an in-flight batch a moment to land.
                tokio::time::sleep(Duration::from_millis(200)).await;
                return;
            }
            self.shared.notify.notify_one();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl SpanSink for LangfuseExporter {
    fn export(&self, span: SpanData) {
        let mut q = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if q.len() >= self.shared.capacity {
            q.pop_front();
            let n = self.shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::warn!(dropped = n, "langfuse span queue full; dropping oldest");
            }
        }
        q.push_back(span);
    }
}

async fn sender(cfg: ExporterConfig, shared: Arc<Shared>) {
    let http = match reqwest::Client::builder().timeout(cfg.timeout).build() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "langfuse exporter disabled: cannot build HTTP client");
            return;
        }
    };
    let url = format!(
        "{}/api/public/otel/v1/traces",
        cfg.base_url.trim_end_matches('/')
    );
    let auth = format!(
        "Basic {}",
        STANDARD.encode(format!("{}:{}", cfg.public_key, cfg.secret_key.expose()))
    );
    loop {
        tokio::select! {
            () = shared.notify.notified() => {}
            () = tokio::time::sleep(cfg.interval) => {}
        }
        loop {
            let batch: Vec<SpanData> = {
                let mut q = shared
                    .queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let n = q.len().min(cfg.batch_size);
                q.drain(..n).collect()
            };
            if batch.is_empty() {
                break;
            }
            let body = to_otlp_json(&cfg.service, &batch);
            let res = http
                .post(&url)
                .header(reqwest::header::AUTHORIZATION, &auth)
                .header("x-langfuse-ingestion-version", "4")
                .json(&body)
                .send()
                .await;
            match res {
                Ok(r) if r.status().is_success() => {
                    shared
                        .exported
                        .fetch_add(batch.len() as u64, Ordering::Relaxed);
                }
                Ok(r) => fail(&shared, &format!("status {}", r.status())),
                Err(e) => fail(&shared, &e.without_url().to_string()),
            }
        }
    }
}

fn fail(shared: &Shared, why: &str) {
    let n = shared.failed_batches.fetch_add(1, Ordering::Relaxed) + 1;
    if n.is_power_of_two() {
        tracing::warn!(failed_batches = n, reason = %why, "langfuse export failed; spans dropped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path},
    };

    fn span(n: u32) -> SpanData {
        SpanData {
            trace_id: "0".repeat(32),
            span_id: format!("{n:016x}"),
            parent_span_id: None,
            name: format!("s{n}"),
            start_ns: 1,
            end_ns: 2,
            attributes: vec![
                ("k".into(), AttrValue::Str("v".into())),
                ("tags".into(), AttrValue::StrArray(vec!["a".into()])),
                ("i".into(), AttrValue::Int(3)),
            ],
        }
    }

    fn cfg(url: &str) -> ExporterConfig {
        ExporterConfig {
            base_url: url.into(),
            public_key: "pk-lf-1".into(),
            secret_key: platform_core::Secret::new("sk-lf-2"),
            service: "test".into(),
            batch_size: 2,
            interval: Duration::from_millis(50),
            queue_capacity: 3,
            timeout: Duration::from_millis(500),
        }
    }

    #[test]
    fn otlp_json_shape() {
        let v = to_otlp_json("svc", &[span(1)]);
        let s = &v["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(s["spanId"], "0000000000000001");
        assert_eq!(
            s["attributes"][1]["value"]["arrayValue"]["values"][0]["stringValue"],
            "a"
        );
        assert_eq!(s["attributes"][2]["value"]["intValue"], "3");
        assert!(s.get("parentSpanId").is_none());
    }

    #[tokio::test]
    async fn batches_with_auth_and_ingestion_header() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/public/otel/v1/traces"))
            .and(header("x-langfuse-ingestion-version", "4"))
            .and(header("authorization", "Basic cGstbGYtMTpzay1sZi0y"))
            .respond_with(ResponseTemplate::new(200))
            .expect(2) // 3 spans, batch size 2
            .mount(&server)
            .await;
        let mut c = cfg(&server.uri());
        c.queue_capacity = 10;
        let ex = LangfuseExporter::start(c);
        for i in 0..3 {
            ex.export(span(i));
        }
        ex.flush(Duration::from_secs(2)).await;
        assert_eq!(ex.exported(), 3);
    }

    #[tokio::test]
    async fn langfuse_down_never_blocks_and_drops_oldest() {
        let ex = LangfuseExporter::start(cfg("http://127.0.0.1:1"));
        let started = std::time::Instant::now();
        for i in 0..1000 {
            ex.export(span(i));
        }
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "export must be non-blocking"
        );
        assert!(
            ex.dropped() >= 990,
            "bounded queue drops oldest: {}",
            ex.dropped()
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(ex.failed_batches() >= 1);
        assert_eq!(ex.exported(), 0);
    }
}
