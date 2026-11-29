//! `platformctl langfuse check`: send one span over OTLP/HTTP (JSON) and poll
//! the public API until it shows up as a trace. Proves endpoint + auth early (M0 AC).
//!
//! Verified against Langfuse docs (2026-11): endpoint `/api/public/otel/v1/traces`,
//! Basic auth `public:secret`, header `x-langfuse-ingestion-version: 4`, HTTP/JSON or
//! HTTP/protobuf (no gRPC).

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use platform_core::config::{Config, LangfuseConfig};
use rand::RngCore;
use serde_json::{Value, json};

pub const OTLP_TRACES_PATH: &str = "/api/public/otel/v1/traces";
pub const INGESTION_VERSION_HEADER: &str = "x-langfuse-ingestion-version";

pub fn basic_auth(cfg: &LangfuseConfig) -> anyhow::Result<String> {
    let pk = cfg
        .public_key
        .as_deref()
        .context("LANGFUSE_PUBLIC_KEY is not set")?;
    let sk = cfg
        .secret_key
        .as_ref()
        .context("LANGFUSE_SECRET_KEY is not set")?;
    Ok(format!(
        "Basic {}",
        STANDARD.encode(format!("{pk}:{}", sk.expose()))
    ))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// OTLP/JSON payload with one span. IDs are hex per the OTLP/JSON spec.
pub fn test_span(trace_id: &str, span_id: &str, now_ns: u128) -> Value {
    let attr = |k: &str, v: &str| json!({ "key": k, "value": { "stringValue": v } });
    json!({
        "resourceSpans": [{
            "resource": { "attributes": [attr("service.name", "platformctl")] },
            "scopeSpans": [{
                "scope": { "name": "platformctl" },
                "spans": [{
                    "traceId": trace_id,
                    "spanId": span_id,
                    "name": "langfuse-check",
                    "kind": 1,
                    "startTimeUnixNano": (now_ns - 1_000_000).to_string(),
                    "endTimeUnixNano": now_ns.to_string(),
                    "attributes": [
                        attr("langfuse.trace.name", "platformctl langfuse check"),
                        attr("langfuse.observation.type", "event"),
                        attr("langfuse.trace.tags", "platformctl")
                    ]
                }]
            }]
        }]
    })
}

pub async fn check(config: &Config, http: &reqwest::Client, wait_secs: u64) -> anyhow::Result<()> {
    let cfg = &config.langfuse;
    let auth = basic_auth(cfg)?;
    let base = cfg.base_url.as_str().trim_end_matches('/');

    let mut rng = rand::rng();
    let mut trace = [0u8; 16];
    let mut span = [0u8; 8];
    rng.fill_bytes(&mut trace);
    rng.fill_bytes(&mut span);
    let trace_id = hex(&trace);
    let now_ns = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();

    let res = http
        .post(format!("{base}{OTLP_TRACES_PATH}"))
        .header(reqwest::header::AUTHORIZATION, &auth)
        .header(INGESTION_VERSION_HEADER, "4")
        .json(&test_span(&trace_id, &hex(&span), now_ns))
        .send()
        .await
        .with_context(|| format!("Langfuse unreachable at {base}"))?;
    let status = res.status();
    if !status.is_success() {
        let body = res.text().await.unwrap_or_default();
        bail!("OTLP export rejected ({status}): {body}");
    }
    println!("  ✓ OTLP export accepted (trace {trace_id})");

    // Langfuse v4 runs in "events_only" mode: the legacy /api/public/traces and
    // /api/public/observations read endpoints are disabled; v2 observations is the read path.
    let start = Instant::now();
    loop {
        let res = http
            .get(format!(
                "{base}{OBSERVATIONS_V2_PATH}?traceId={trace_id}&limit=1"
            ))
            .header(reqwest::header::AUTHORIZATION, &auth)
            .send()
            .await?;
        let status = res.status();
        if status.is_success() {
            let body: Value = res.json().await.unwrap_or_default();
            if body["data"].as_array().is_some_and(|d| !d.is_empty()) {
                println!(
                    "  ✓ trace visible: {}/project/agent-platform-dev/traces/{trace_id}",
                    cfg.ui_url.as_str().trim_end_matches('/')
                );
                return Ok(());
            }
        }
        if start.elapsed() > Duration::from_secs(wait_secs) {
            bail!("trace {trace_id} not visible after {wait_secs}s (last status {status})");
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

pub const OBSERVATIONS_V2_PATH: &str = "/api/public/v2/observations";

// --- bootstrap (M6) --------------------------------------------------------------------------

/// Score configs registered at bootstrap (doc 06 §4). Descriptive only: we never send
/// `configId`, so scores are not rejected for values outside these categories.
#[must_use]
pub fn score_configs() -> Vec<Value> {
    let boolean = |n: &str, d: &str| json!({ "name": n, "dataType": "BOOLEAN", "description": d });
    let numeric = |n: &str, lo: f64, hi: Option<f64>, d: &str| {
        let mut v = json!({ "name": n, "dataType": "NUMERIC", "minValue": lo, "description": d });
        if let Some(h) = hi {
            v["maxValue"] = json!(h);
        }
        v
    };
    let categorical = |n: &str, cats: &[&str], d: &str| {
        json!({ "name": n, "dataType": "CATEGORICAL", "description": d,
                "categories": cats.iter().enumerate().map(|(i, c)| json!({ "label": c, "value": i })).collect::<Vec<_>>() })
    };
    vec![
        // automatic (doc 06 §4.1)
        boolean("run_success", "Run finished with status succeeded"),
        categorical(
            "terminal_status",
            &["succeeded", "failed", "timed_out", "cancelled"],
            "Terminal run status",
        ),
        categorical(
            "error_code",
            &[
                "none",
                "limit_turns",
                "limit_tokens",
                "limit_tool_calls",
                "limit_cost",
                "timeout",
                "cancelled",
                "output_invalid",
                "llm_unavailable",
                "llm_context_overflow",
                "llm_refused",
                "tool_fatal",
                "identity_unavailable",
                "worker_shutdown",
                "internal_error",
            ],
            "Run error code (none when succeeded)",
        ),
        numeric(
            "tool_error_rate",
            0.0,
            Some(1.0),
            "Failed tool calls / tool calls",
        ),
        numeric("turns", 0.0, None, "LLM turns in the run"),
        categorical(
            "limit_hit",
            &["none", "turns", "tokens", "tool_calls", "cost", "timeout"],
            "Limit that ended the run",
        ),
        boolean("output_schema_valid", "Final answer matched output_schema"),
        // human (doc 06 §4.2)
        numeric(
            "user_feedback",
            -1.0,
            Some(1.0),
            "Thumbs up (1) / down (-1)",
        ),
        numeric("user_rating", 1.0, Some(5.0), "User rating 1..5"),
        categorical(
            "user_correction",
            &["correct", "partially_correct", "incorrect"],
            "Reviewer correctness label",
        ),
        // judges (doc 06 §4.3)
        numeric(
            "correctness",
            0.0,
            Some(1.0),
            "LLM judge: answer vs expected output",
        ),
        numeric(
            "helpfulness",
            0.0,
            Some(1.0),
            "LLM judge: helpfulness (1..5 normalized)",
        ),
        numeric(
            "groundedness",
            0.0,
            Some(1.0),
            "LLM judge: claims supported by tool outputs",
        ),
        numeric(
            "instruction_following",
            0.0,
            Some(1.0),
            "LLM judge: follows the system prompt",
        ),
        // deterministic scorers (doc 06 §4.4)
        boolean("exact_match", "Output equals expected output"),
        boolean("contains", "Output contains the required substrings"),
        boolean("regex_match", "Output matches the pattern"),
        boolean("json_schema_valid", "Output is valid against the schema"),
        numeric(
            "json_field_match",
            0.0,
            Some(1.0),
            "Fraction of matching JSON fields",
        ),
        boolean("within_turns", "Finished within the turn budget"),
    ]
}

/// Model definitions: local Ollama models cost nothing, so Langfuse must not infer a
/// price from similarly named hosted models. Anthropic models use Langfuse's built-in
/// definitions (maintained by Langfuse), so none are added here.
#[must_use]
pub fn model_definitions() -> Vec<Value> {
    vec![json!({
        "modelName": "ollama-local",
        "matchPattern": "(?i)^(qwen|llama|mistral|gemma|phi|deepseek|granite|smollm|olmo)[\\w.\\-]*(:[\\w.\\-]+)?$",
        "unit": "TOKENS",
        "inputPrice": 0.0,
        "outputPrice": 0.0
    })]
}

pub const SMOKE_DATASET: &str = "platform-smoke";

/// The smoke dataset: calculator questions with exact answers (stable ids, so re-runs upsert).
#[must_use]
pub fn smoke_items() -> Vec<(String, Value, Value)> {
    [
        (
            "What is 17 * 23? Use the calculator tool and answer with just the number.",
            "391",
        ),
        (
            "What is (2 + 3) * 4? Use the calculator tool and answer with just the number.",
            "20",
        ),
        (
            "What is 144 / 12? Use the calculator tool and answer with just the number.",
            "12",
        ),
    ]
    .iter()
    .enumerate()
    .map(|(i, (q, a))| {
        (
            format!("{SMOKE_DATASET}-{}", i + 1),
            json!({ "type": "text", "text": q }),
            json!(a),
        )
    })
    .collect()
}

/// `platformctl langfuse bootstrap` (idempotent).
pub async fn bootstrap(config: &Config) -> anyhow::Result<()> {
    use platform_observability::{
        LangfuseApi, LangfuseApiConfig, LangfuseError, langfuse_api::NewDatasetItem,
    };
    let cfg = &config.langfuse;
    let api = LangfuseApi::new(&LangfuseApiConfig {
        base_url: cfg.base_url.as_str().to_owned(),
        public_key: cfg
            .public_key
            .clone()
            .context("LANGFUSE_PUBLIC_KEY is not set")?,
        secret_key: cfg
            .secret_key
            .clone()
            .context("LANGFUSE_SECRET_KEY is not set")?,
        timeout: Duration::from_secs(15),
    })?;

    let existing: Vec<String> = api
        .score_configs()
        .await?
        .iter()
        .filter_map(|c| c["name"].as_str().map(str::to_owned))
        .collect();
    let (mut created, mut skipped) = (0, 0);
    for c in score_configs() {
        if existing
            .iter()
            .any(|n| Some(n.as_str()) == c["name"].as_str())
        {
            skipped += 1;
            continue;
        }
        api.create_score_config(&c).await?;
        created += 1;
    }
    println!("  ✓ score configs: {created} created, {skipped} already present");

    let models: Vec<String> = api
        .list_models()
        .await?
        .iter()
        .filter_map(|m| m["modelName"].as_str().map(str::to_owned))
        .collect();
    for m in model_definitions() {
        let name = m["modelName"].as_str().unwrap_or_default();
        if models.iter().any(|n| n == name) {
            println!("  ✓ model {name}: already present");
        } else {
            // The model list is paginated behind Langfuse's built-in definitions; a
            // duplicate name is reported as 400 "already exists".
            match api.create_model(&m).await {
                Ok(_) => println!("  ✓ model {name}: created (zero cost)"),
                Err(LangfuseError::Rejected { status: 400, body })
                    if body.contains("already exists") =>
                {
                    println!("  ✓ model {name}: already present");
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    match api.get_dataset(SMOKE_DATASET).await {
        Ok(_) => {}
        Err(LangfuseError::NotFound) => {
            api.create_dataset(
                SMOKE_DATASET,
                Some("Platform smoke: calculator questions with exact answers"),
                None,
            )
            .await?;
        }
        Err(e) => return Err(e.into()),
    }
    let items = smoke_items();
    for (id, input, expected) in &items {
        api.create_dataset_item(
            SMOKE_DATASET,
            &NewDatasetItem {
                id: Some(id.clone()),
                input: input.clone(),
                expected_output: Some(expected.clone()),
                metadata: Some(json!({ "category": "math" })),
                source_trace_id: None,
            },
        )
        .await?;
    }
    println!("  ✓ dataset {SMOKE_DATASET}: {} items", items.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use platform_core::Secret;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path},
    };

    fn lf_config(base: &str) -> Config {
        Config::from_lookup(&|k| match k {
            "LANGFUSE_BASE_URL" | "LANGFUSE_UI_URL" => Some(base.to_owned()),
            "LANGFUSE_PUBLIC_KEY" => Some("pk-lf-1".into()),
            "LANGFUSE_SECRET_KEY" => Some("sk-lf-2".into()),
            _ => None,
        })
        .unwrap()
    }

    #[test]
    fn span_payload_shape() {
        let v = test_span(
            "0af7651916cd43dd8448eb211c80319c",
            "b7ad6b7169203331",
            2_000_000,
        );
        let span = &v["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["traceId"], "0af7651916cd43dd8448eb211c80319c");
        assert_eq!(span["startTimeUnixNano"], "1000000");
        assert_eq!(span["attributes"][0]["key"], "langfuse.trace.name");
    }

    #[test]
    fn basic_auth_encodes_keys() {
        let mut cfg = lf_config("http://x").langfuse;
        assert_eq!(
            basic_auth(&cfg).unwrap(),
            format!("Basic {}", STANDARD.encode("pk-lf-1:sk-lf-2"))
        );
        cfg.secret_key = None;
        assert!(basic_auth(&cfg).is_err());
        cfg.secret_key = Some(Secret::new("s"));
        cfg.public_key = None;
        assert!(basic_auth(&cfg).is_err());
    }

    #[tokio::test]
    async fn check_sends_headers_and_polls_trace() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(OTLP_TRACES_PATH))
            .and(header(INGESTION_VERSION_HEADER, "4"))
            .and(header(
                "authorization",
                format!("Basic {}", STANDARD.encode("pk-lf-1:sk-lf-2")).as_str(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(OBSERVATIONS_V2_PATH))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"data": [{"id": "s", "type": "EVENT"}]})),
            )
            .mount(&server)
            .await;
        let cfg = lf_config(&server.uri());
        check(&cfg, &reqwest::Client::new(), 5).await.unwrap();
    }

    #[tokio::test]
    async fn check_times_out_when_trace_never_appears() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .mount(&server)
            .await;
        let err = check(&lf_config(&server.uri()), &reqwest::Client::new(), 0)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not visible"), "{err}");
    }

    #[tokio::test]
    async fn check_reports_rejected_export() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401).set_body_string("bad key"))
            .mount(&server)
            .await;
        let err = check(&lf_config(&server.uri()), &reqwest::Client::new(), 1)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("401"));
    }
}
