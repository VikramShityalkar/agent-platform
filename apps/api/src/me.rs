//! `GET /v1/me` (doc 04 §9): the resolved principal, its roles and effective permissions.

use axum::Json;
use platform_auth::{Action, Principal, Role, can, policy::own_permissions};
use platform_core::{ApiError, ErrorCode};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Me {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub sub: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    pub roles: Vec<Role>,
    /// Actions allowed on the caller's own resources (and on published agents).
    pub permissions: Vec<Action>,
}

/// # Errors
/// 401 from the extractor; 403 for agent principals (no REST access in MVP).
pub async fn get_me(principal: Principal) -> Result<Json<Me>, ApiError> {
    if !can(&principal, Action::ReadSelf, None) {
        return Err(ApiError::new(ErrorCode::Forbidden)
            .with_detail("agent principals have no REST API access"));
    }
    let (username, client_id) = match &principal {
        Principal::User { username, .. } => (Some(username.clone()), None),
        Principal::Service { client_id, .. } | Principal::Agent { client_id, .. } => {
            (None, Some(client_id.clone()))
        }
    };
    Ok(Json(Me {
        kind: principal.kind(),
        sub: principal.sub().to_owned(),
        username,
        client_id,
        roles: principal.roles().to_vec(),
        permissions: own_permissions(&principal),
    }))
}
