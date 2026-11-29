//! Datasets (doc 04 §8): proxied to Langfuse, which is the source of truth for
//! datasets and items (doc 06 §5.1).

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use platform_auth::{Action, Principal, ResourceRef, can};
use platform_core::{ApiError, ErrorCode};
use platform_observability::{LangfuseApi, LangfuseError, langfuse_api::NewDatasetItem};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{AppState, extract::ApiJson, forbidden, runs};

/// Map Langfuse failures to API errors (never echo upstream bodies verbatim).
pub(crate) fn lf_err(e: LangfuseError) -> ApiError {
    match e {
        LangfuseError::NotFound => ApiError::new(ErrorCode::DatasetNotFound),
        LangfuseError::Rejected { status, .. } if (400..500).contains(&status) && status != 429 => {
            ApiError::new(ErrorCode::ValidationFailed)
                .with_detail(format!("Langfuse rejected the request ({status})"))
        }
        other => {
            tracing::warn!(error = %other, "langfuse call failed");
            ApiError::new(ErrorCode::LangfuseUnavailable)
        }
    }
}

pub(crate) fn api(state: &AppState) -> Result<&LangfuseApi, ApiError> {
    state.langfuse.as_ref().ok_or_else(|| {
        ApiError::new(ErrorCode::LangfuseUnavailable).with_detail("Langfuse is not configured")
    })
}

fn bad(field: &str, msg: &str) -> ApiError {
    ApiError::new(ErrorCode::ValidationFailed).with_field(field, msg)
}

fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 200
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn dataset_dto(v: &Value, item_count: Option<u64>) -> Value {
    let mut d = json!({
        "id": v["id"], "name": v["name"], "description": v["description"], "metadata": v["metadata"],
        "created_at": v["createdAt"], "updated_at": v["updatedAt"],
    });
    if let Some(n) = item_count {
        d["item_count"] = json!(n);
    }
    d
}

fn item_dto(v: &Value) -> Value {
    json!({
        "id": v["id"], "input": v["input"], "expected_output": v["expectedOutput"], "metadata": v["metadata"],
        "source_trace_id": v["sourceTraceId"], "status": v["status"], "created_at": v["createdAt"],
    })
}

#[derive(Debug, Deserialize)]
pub struct PageQuery {
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub limit: Option<u32>,
}

impl PageQuery {
    fn get(&self) -> (u32, u32) {
        (
            self.page.unwrap_or(1).max(1),
            self.limit.unwrap_or(50).clamp(1, 100),
        )
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateDataset {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

/// `POST /v1/datasets`.
///
/// # Errors
/// 403 / 422 / 502.
pub async fn create(
    State(state): State<AppState>,
    principal: Principal,
    body: ApiJson<CreateDataset>,
) -> Result<Response, ApiError> {
    if !can(&principal, Action::WriteDatasets, None) {
        return Err(forbidden());
    }
    let b = body.value;
    if !valid_name(&b.name) {
        return Err(bad(
            "name",
            "1..=200 chars of letters, digits, '-', '_', '.'",
        ));
    }
    if b.metadata.as_ref().is_some_and(|m| !m.is_object()) {
        return Err(bad("metadata", "must be an object"));
    }
    let v = api(&state)?
        .create_dataset(&b.name, b.description.as_deref(), b.metadata.as_ref())
        .await
        .map_err(lf_err)?;
    Ok((StatusCode::CREATED, Json(dataset_dto(&v, Some(0)))).into_response())
}

/// `GET /v1/datasets`.
///
/// # Errors
/// 403 / 502.
pub async fn list(
    State(state): State<AppState>,
    principal: Principal,
    Query(q): Query<PageQuery>,
) -> Result<Json<Value>, ApiError> {
    if !can(&principal, Action::ReadDatasets, None) {
        return Err(forbidden());
    }
    let (page, limit) = q.get();
    let v = api(&state)?
        .list_datasets(page, limit)
        .await
        .map_err(lf_err)?;
    let data: Vec<Value> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| dataset_dto(d, None))
        .collect();
    Ok(Json(
        json!({ "data": data, "page": page, "total_pages": v["meta"]["totalPages"] }),
    ))
}

/// `GET /v1/datasets/{name}` (with item count).
///
/// # Errors
/// 403 / 404 / 502.
pub async fn get_one(
    State(state): State<AppState>,
    principal: Principal,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !can(&principal, Action::ReadDatasets, None) {
        return Err(forbidden());
    }
    let lf = api(&state)?;
    let d = lf.get_dataset(&name).await.map_err(lf_err)?;
    let items = lf.list_dataset_items(&name, 1, 1).await.map_err(lf_err)?;
    let count = items["meta"]["totalItems"].as_u64();
    Ok(Json(dataset_dto(&d, count)))
}

/// `GET /v1/datasets/{name}/items`.
///
/// # Errors
/// 403 / 404 / 502.
pub async fn items(
    State(state): State<AppState>,
    principal: Principal,
    Path(name): Path<String>,
    Query(q): Query<PageQuery>,
) -> Result<Json<Value>, ApiError> {
    if !can(&principal, Action::ReadDatasets, None) {
        return Err(forbidden());
    }
    let lf = api(&state)?;
    lf.get_dataset(&name).await.map_err(lf_err)?;
    let (page, limit) = q.get();
    let v = lf
        .list_dataset_items(&name, page, limit)
        .await
        .map_err(lf_err)?;
    let data: Vec<Value> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(item_dto)
        .collect();
    Ok(Json(
        json!({ "data": data, "page": page, "total_pages": v["meta"]["totalPages"] }),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewItem {
    pub input: Value,
    #[serde(default)]
    pub expected_output: Option<Value>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

/// `POST /v1/datasets/{name}/items` — batch of ≤ 500 items.
///
/// # Errors
/// 403 / 404 / 422 / 502.
pub async fn add_items(
    State(state): State<AppState>,
    principal: Principal,
    Path(name): Path<String>,
    body: ApiJson<Vec<NewItem>>,
) -> Result<Response, ApiError> {
    if !can(&principal, Action::WriteDatasets, None) {
        return Err(forbidden());
    }
    let items = body.value;
    if items.is_empty() || items.len() > 500 {
        return Err(bad("items", "1..=500 items per request"));
    }
    for (i, it) in items.iter().enumerate() {
        runs::validate_input(&it.input)
            .map_err(|_| bad(&format!("[{i}].input"), "must be a valid RunInput"))?;
        if it.metadata.as_ref().is_some_and(|m| !m.is_object()) {
            return Err(bad(&format!("[{i}].metadata"), "must be an object"));
        }
    }
    let lf = api(&state)?;
    lf.get_dataset(&name).await.map_err(lf_err)?;
    let mut created = Vec::with_capacity(items.len());
    for it in items {
        let v = lf
            .create_dataset_item(
                &name,
                &NewDatasetItem {
                    input: it.input,
                    expected_output: it.expected_output,
                    metadata: it.metadata,
                    ..NewDatasetItem::default()
                },
            )
            .await
            .map_err(lf_err)?;
        created.push(item_dto(&v));
    }
    Ok((StatusCode::CREATED, Json(json!({ "data": created }))).into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FromRun {
    pub run_id: String,
    #[serde(default)]
    pub expected_output: Option<Value>,
}

/// `POST /v1/datasets/{name}/items/from-run` — promote a run's input (and an optional
/// corrected expected output) into a dataset item linked to the run's trace.
///
/// # Errors
/// 403 / 404 / 502.
pub async fn from_run(
    State(state): State<AppState>,
    principal: Principal,
    Path(name): Path<String>,
    body: ApiJson<FromRun>,
) -> Result<Response, ApiError> {
    let b = body.value;
    let run = runs::load_run(&state, &b.run_id).await?;
    let rr = ResourceRef {
        agent_owner: Some(run.agent_owner_sub.clone()),
        initiated_by: Some(run.initiated_by_sub.clone()),
        version_published: None,
        required_role: None,
    };
    // Copying input content needs content access as well as dataset write.
    if !can(&principal, Action::WriteDatasets, None)
        || !can(&principal, Action::ReadRunContent, Some(&rr))
    {
        return Err(forbidden());
    }
    let lf = api(&state)?;
    lf.get_dataset(&name).await.map_err(lf_err)?;
    let v = lf
        .create_dataset_item(
            &name,
            &NewDatasetItem {
                id: None,
                input: run.input.clone(),
                expected_output: b.expected_output,
                metadata: Some(json!({ "source_run_id": run.id, "agent_id": run.agent_id, "agent_version": run.agent_version })),
                source_trace_id: Some(run.langfuse_trace_id.clone()),
            },
        )
        .await
        .map_err(lf_err)?;
    Ok((StatusCode::CREATED, Json(item_dto(&v))).into_response())
}
