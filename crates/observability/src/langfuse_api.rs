//! Thin typed client for the Langfuse public REST endpoints the platform uses
//! (doc 06 §4–5). Endpoint behaviour verified in `docs/spikes/langfuse.md` (#11–17).
//!
//! Score and dataset-run *reads* are disabled in Langfuse's events_only mode, so the
//! client only writes those; our DB is the source of truth for API reads.

use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use platform_core::scores::Score;
use serde_json::{Value, json};

use crate::redact::{redact, scrub_str};

#[derive(Debug, thiserror::Error)]
pub enum LangfuseError {
    #[error("langfuse unavailable: {0}")]
    Unavailable(String),
    #[error("not found")]
    NotFound,
    #[error("langfuse rejected the request ({status}): {body}")]
    Rejected { status: u16, body: String },
}

impl LangfuseError {
    /// Worth retrying later (network, 5xx, 429).
    #[must_use]
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Unavailable(_) => true,
            Self::Rejected { status, .. } => *status == 429 || *status >= 500,
            Self::NotFound => false,
        }
    }
}

/// Connection settings.
#[derive(Debug, Clone)]
pub struct LangfuseApiConfig {
    pub base_url: String,
    pub public_key: String,
    pub secret_key: platform_core::Secret,
    pub timeout: Duration,
}

#[derive(Clone)]
pub struct LangfuseApi {
    http: reqwest::Client,
    base: String,
    auth: String,
}

impl std::fmt::Debug for LangfuseApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LangfuseApi")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

/// A dataset item to create.
#[derive(Debug, Clone, Default)]
pub struct NewDatasetItem {
    pub id: Option<String>,
    pub input: Value,
    pub expected_output: Option<Value>,
    pub metadata: Option<Value>,
    pub source_trace_id: Option<String>,
}

/// Outbox payload for one score (`POST /api/public/scores`). The id is deterministic, so
/// retries upsert instead of duplicating (spike #13). Comments and metadata are redacted.
#[must_use]
pub fn score_body(id: &str, trace_id: &str, s: &Score) -> Value {
    let mut b = json!({
        "id": id,
        "traceId": trace_id,
        "name": s.name,
        "value": s.value.to_langfuse(),
        "dataType": s.value.data_type().as_str(),
    });
    if let Some(c) = &s.comment {
        b["comment"] = json!(scrub_str(c));
    }
    if !s.metadata.is_null() {
        b["metadata"] = redact(&s.metadata);
    }
    b
}

/// Outbox payload for linking a trace to a dataset item under a dataset run (spike #16).
#[must_use]
pub fn dataset_run_item_body(
    run_name: &str,
    run_description: &str,
    run_metadata: &Value,
    dataset_item_id: &str,
    trace_id: &str,
) -> Value {
    json!({
        "runName": run_name,
        "runDescription": run_description,
        "metadata": run_metadata,
        "datasetItemId": dataset_item_id,
        "traceId": trace_id,
    })
}

impl LangfuseApi {
    /// # Errors
    /// The HTTP client cannot be built.
    pub fn new(cfg: &LangfuseApiConfig) -> Result<Self, LangfuseError> {
        let http = reqwest::Client::builder()
            .timeout(cfg.timeout)
            .build()
            .map_err(|e| LangfuseError::Unavailable(e.to_string()))?;
        Ok(Self {
            http,
            base: cfg.base_url.trim_end_matches('/').to_owned(),
            auth: format!(
                "Basic {}",
                STANDARD.encode(format!("{}:{}", cfg.public_key, cfg.secret_key.expose()))
            ),
        })
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Value, LangfuseError> {
        let res = req
            .header(reqwest::header::AUTHORIZATION, &self.auth)
            .send()
            .await
            .map_err(|e| LangfuseError::Unavailable(e.without_url().to_string()))?;
        let status = res.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(LangfuseError::NotFound);
        }
        let text = res
            .text()
            .await
            .map_err(|e| LangfuseError::Unavailable(e.without_url().to_string()))?;
        if !status.is_success() {
            return Err(LangfuseError::Rejected {
                status: status.as_u16(),
                body: text.chars().take(300).collect(),
            });
        }
        Ok(if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        })
    }

    /// POST a JSON body to a path under `/api/public` (outbox delivery).
    ///
    /// # Errors
    /// See [`LangfuseError`].
    pub async fn post(&self, path: &str, body: &Value) -> Result<Value, LangfuseError> {
        self.send(
            self.http
                .post(format!("{}/api/public/{}", self.base, path))
                .json(body),
        )
        .await
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value, LangfuseError> {
        self.send(
            self.http
                .get(format!("{}/api/public/{}", self.base, path))
                .query(query),
        )
        .await
    }

    // --- scores ------------------------------------------------------------------------

    /// # Errors
    /// See [`LangfuseError`].
    pub async fn create_score(
        &self,
        id: &str,
        trace_id: &str,
        s: &Score,
    ) -> Result<(), LangfuseError> {
        self.post("scores", &score_body(id, trace_id, s))
            .await
            .map(drop)
    }

    /// All score configs (`data`), first 100 per page.
    ///
    /// # Errors
    /// See [`LangfuseError`].
    pub async fn score_configs(&self) -> Result<Vec<Value>, LangfuseError> {
        let mut out = Vec::new();
        for page in 1..=20 {
            let v = self
                .get(
                    "score-configs",
                    &[("limit", "100".into()), ("page", page.to_string())],
                )
                .await?;
            let data = v["data"].as_array().cloned().unwrap_or_default();
            let done = data.len() < 100;
            out.extend(data);
            if done {
                break;
            }
        }
        Ok(out)
    }

    /// # Errors
    /// See [`LangfuseError`].
    pub async fn create_score_config(&self, body: &Value) -> Result<Value, LangfuseError> {
        self.post("score-configs", body).await
    }

    // --- datasets ----------------------------------------------------------------------

    /// # Errors
    /// See [`LangfuseError`].
    pub async fn create_dataset(
        &self,
        name: &str,
        description: Option<&str>,
        metadata: Option<&Value>,
    ) -> Result<Value, LangfuseError> {
        let mut b = json!({ "name": name });
        if let Some(d) = description {
            b["description"] = json!(d);
        }
        if let Some(m) = metadata {
            b["metadata"] = m.clone();
        }
        self.post("v2/datasets", &b).await
    }

    /// # Errors
    /// [`LangfuseError::NotFound`] if the dataset doesn't exist.
    pub async fn get_dataset(&self, name: &str) -> Result<Value, LangfuseError> {
        self.get(&format!("v2/datasets/{}", urlencode(name)), &[])
            .await
    }

    /// One page of datasets (`{data, meta}`).
    ///
    /// # Errors
    /// See [`LangfuseError`].
    pub async fn list_datasets(&self, page: u32, limit: u32) -> Result<Value, LangfuseError> {
        self.get(
            "v2/datasets",
            &[("page", page.to_string()), ("limit", limit.to_string())],
        )
        .await
    }

    /// # Errors
    /// See [`LangfuseError`].
    pub async fn create_dataset_item(
        &self,
        dataset: &str,
        item: &NewDatasetItem,
    ) -> Result<Value, LangfuseError> {
        let mut b = json!({ "datasetName": dataset, "input": item.input });
        if let Some(id) = &item.id {
            b["id"] = json!(id);
        }
        if let Some(e) = &item.expected_output {
            b["expectedOutput"] = e.clone();
        }
        if let Some(m) = &item.metadata {
            b["metadata"] = m.clone();
        }
        if let Some(t) = &item.source_trace_id {
            b["sourceTraceId"] = json!(t);
        }
        self.post("dataset-items", &b).await
    }

    /// One page of items (`{data, meta}`).
    ///
    /// # Errors
    /// See [`LangfuseError`].
    pub async fn list_dataset_items(
        &self,
        dataset: &str,
        page: u32,
        limit: u32,
    ) -> Result<Value, LangfuseError> {
        self.get(
            "dataset-items",
            &[
                ("datasetName", dataset.to_owned()),
                ("page", page.to_string()),
                ("limit", limit.to_string()),
            ],
        )
        .await
    }

    /// Every item of a dataset (paginated, capped at `max`).
    ///
    /// # Errors
    /// See [`LangfuseError`].
    pub async fn all_dataset_items(
        &self,
        dataset: &str,
        max: usize,
    ) -> Result<Vec<Value>, LangfuseError> {
        let mut out = Vec::new();
        for page in 1.. {
            let v = self.list_dataset_items(dataset, page, 100).await?;
            let data = v["data"].as_array().cloned().unwrap_or_default();
            let done = data.len() < 100;
            out.extend(data);
            if done || out.len() >= max {
                break;
            }
        }
        out.truncate(max);
        Ok(out)
    }

    // --- models ------------------------------------------------------------------------

    /// # Errors
    /// See [`LangfuseError`].
    pub async fn list_models(&self) -> Result<Vec<Value>, LangfuseError> {
        let v = self
            .get("models", &[("limit", "100".into()), ("page", "1".into())])
            .await?;
        Ok(v["data"].as_array().cloned().unwrap_or_default())
    }

    /// # Errors
    /// See [`LangfuseError`].
    pub async fn create_model(&self, body: &Value) -> Result<Value, LangfuseError> {
        self.post("models", body).await
    }
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_partial_json, header, method, path, query_param},
    };

    fn api(url: &str) -> LangfuseApi {
        LangfuseApi::new(&LangfuseApiConfig {
            base_url: url.into(),
            public_key: "pk-lf-1".into(),
            secret_key: platform_core::Secret::new("sk-lf-2"),
            timeout: Duration::from_secs(2),
        })
        .unwrap()
    }

    #[test]
    fn score_body_shape_and_redaction() {
        let s = Score::boolean("run_success", true)
            .with_comment("token eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJhIn0.c2lnbmF0dXJlLXg ok")
            .with_metadata(json!({ "judge_id": "x", "api_key": "k" }));
        let b = score_body("run_1-run_success", "abc", &s);
        assert_eq!(b["id"], "run_1-run_success");
        assert_eq!(b["value"], 1);
        assert_eq!(b["dataType"], "BOOLEAN");
        assert!(!b["comment"].as_str().unwrap().contains("eyJ"));
        assert_eq!(b["metadata"]["api_key"], "[REDACTED]");
        let b = score_body("i", "t", &Score::categorical("terminal_status", "failed"));
        assert_eq!(b["value"], "failed");
        assert!(b.get("comment").is_none() && b.get("metadata").is_none());
    }

    #[tokio::test]
    async fn create_score_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/public/scores"))
            .and(header("authorization", "Basic cGstbGYtMTpzay1sZi0y"))
            .and(body_partial_json(json!({ "name": "turns", "value": 3.0 })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "x" })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/public/v2/datasets/missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/public/models"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let a = api(&server.uri());
        a.create_score("i", "t", &Score::numeric("turns", 3.0))
            .await
            .unwrap();
        assert!(matches!(
            a.get_dataset("missing").await,
            Err(LangfuseError::NotFound)
        ));
        let e = a.create_model(&json!({})).await.unwrap_err();
        assert!(e.is_transient());
        let e = api("http://127.0.0.1:1")
            .get_dataset("x")
            .await
            .unwrap_err();
        assert!(e.is_transient());
    }

    #[tokio::test]
    async fn paginates_dataset_items() {
        let server = MockServer::start().await;
        let page1: Vec<Value> = (0..100).map(|i| json!({ "id": format!("i{i}") })).collect();
        Mock::given(method("GET"))
            .and(path("/api/public/dataset-items"))
            .and(query_param("page", "1"))
            .and(query_param("datasetName", "my ds"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": page1 })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/public/dataset-items"))
            .and(query_param("page", "2"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "data": [{ "id": "last" }] })),
            )
            .mount(&server)
            .await;
        let items = api(&server.uri())
            .all_dataset_items("my ds", 1000)
            .await
            .unwrap();
        assert_eq!(items.len(), 101);
        assert_eq!(items[100]["id"], "last");
    }
}
