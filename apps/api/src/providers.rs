//! `GET /v1/providers` and `/v1/providers/{provider}/models` (doc 04 §9).

use axum::{
    Json,
    extract::{Path, State},
};
use platform_auth::{Action, Principal, can};
use platform_core::{ApiError, dto};

use crate::{AppState, forbidden};

/// # Errors
/// 403.
pub async fn list(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Vec<dto::Provider>>, ApiError> {
    if !can(&principal, Action::ReadCatalog, None) {
        return Err(forbidden());
    }
    Ok(Json(state.registry.providers().await))
}

/// # Errors
/// 403 / 404.
pub async fn models(
    State(state): State<AppState>,
    principal: Principal,
    Path(provider): Path<String>,
) -> Result<Json<Vec<dto::ProviderModel>>, ApiError> {
    if !can(&principal, Action::ReadCatalog, None) {
        return Err(forbidden());
    }
    state
        .registry
        .providers()
        .await
        .into_iter()
        .find(|p| p.id == provider)
        .map(|p| Json(p.models))
        .ok_or_else(ApiError::not_found)
}
