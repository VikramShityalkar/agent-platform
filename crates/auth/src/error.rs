//! Authentication failures and their problem+json mapping.

use axum::{
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
};
use platform_core::{ApiError, ErrorCode};

/// Why a bearer token was not accepted. Messages are safe to return: they never
/// include the token or key material.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("missing bearer token")]
    MissingToken,
    #[error("malformed token")]
    Malformed,
    #[error("token signed with an unknown key")]
    UnknownKey,
    #[error("token expired")]
    Expired,
    #[error("invalid token: {0}")]
    Invalid(&'static str),
    #[error("signing keys unavailable")]
    KeysUnavailable,
}

impl AuthError {
    /// Problem response: 401 with `WWW-Authenticate`, or 502 when Keycloak is unreachable.
    #[must_use]
    pub fn to_api_error(&self) -> ApiError {
        match self {
            Self::KeysUnavailable => ApiError::new(ErrorCode::KeycloakUnavailable)
                .with_detail("cannot fetch signing keys"),
            other => ApiError::new(ErrorCode::Unauthenticated).with_detail(other.to_string()),
        }
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let unauthenticated = !matches!(self, Self::KeysUnavailable);
        let mut response = self.to_api_error().into_response();
        if unauthenticated {
            let value = match self {
                Self::MissingToken => "Bearer",
                _ => "Bearer error=\"invalid_token\"",
            };
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static(value));
        }
        response
    }
}
