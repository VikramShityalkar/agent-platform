//! API errors rendered as RFC 9457 `application/problem+json` (doc 04 §2).
//!
//! Handlers return `Result<_, ApiError>`. [`ApiError`] renders a complete
//! problem body on its own; the [`problem_layer`] middleware additionally fills
//! `instance` (request path) and `request_id` when it is installed.

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Serialize;

/// Base of the `type` URI in problem bodies.
pub const ERROR_TYPE_BASE: &str = "https://agent-platform.dev/errors/";

/// Header carrying the request id (set by `tower-http`'s request-id layer).
pub const REQUEST_ID_HEADER: &str = "x-request-id";

/// Stable error codes (doc 04 §2.3). Clients may match on these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    ValidationFailed,
    Unauthenticated,
    Forbidden,
    NotFound,
    IdempotencyConflict,
    PreconditionFailed,
    RateLimited,
    AgentNotRunnable,
    VersionNotRunnable,
    IdentityDisabled,
    IdentityProvisioningFailed,
    IdentityDrifted,
    ToolNotFound,
    ToolInUse,
    ProviderUnavailable,
    ModelNotAvailable,
    ThreadBusy,
    ThreadTooLong,
    ThreadProviderMismatch,
    RunNotCancellable,
    DelegationNotAllowed,
    DatasetNotFound,
    LangfuseUnavailable,
    KeycloakUnavailable,
    NotReady,
    InternalError,
    // Tool gateway (doc 03 §6.2)
    TokenInvalid,
    NotAnAgent,
    AgentDisabled,
    RunMismatch,
    ScopeDenied,
    DelegationDenied,
    SideEffectsBlocked,
    InputInvalid,
}

impl ErrorCode {
    /// Wire form, e.g. `validation_failed`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ValidationFailed => "validation_failed",
            Self::Unauthenticated => "unauthenticated",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::PreconditionFailed => "precondition_failed",
            Self::RateLimited => "rate_limited",
            Self::AgentNotRunnable => "agent_not_runnable",
            Self::VersionNotRunnable => "version_not_runnable",
            Self::IdentityDisabled => "identity_disabled",
            Self::IdentityProvisioningFailed => "identity_provisioning_failed",
            Self::IdentityDrifted => "identity_drifted",
            Self::ToolNotFound => "tool_not_found",
            Self::ToolInUse => "tool_in_use",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::ModelNotAvailable => "model_not_available",
            Self::ThreadBusy => "thread_busy",
            Self::ThreadTooLong => "thread_too_long",
            Self::ThreadProviderMismatch => "thread_provider_mismatch",
            Self::RunNotCancellable => "run_not_cancellable",
            Self::DelegationNotAllowed => "delegation_not_allowed",
            Self::DatasetNotFound => "dataset_not_found",
            Self::LangfuseUnavailable => "langfuse_unavailable",
            Self::KeycloakUnavailable => "keycloak_unavailable",
            Self::NotReady => "not_ready",
            Self::InternalError => "internal_error",
            Self::TokenInvalid => "token_invalid",
            Self::NotAnAgent => "not_an_agent",
            Self::AgentDisabled => "agent_disabled",
            Self::RunMismatch => "run_mismatch",
            Self::ScopeDenied => "scope_denied",
            Self::DelegationDenied => "delegation_denied",
            Self::SideEffectsBlocked => "side_effects_blocked",
            Self::InputInvalid => "input_invalid",
        }
    }

    /// Default HTTP status (doc 04 §2.2). Some codes are used with another
    /// status in specific endpoints; use [`ApiError::with_status`] for those.
    #[must_use]
    pub fn default_status(self) -> StatusCode {
        match self {
            Self::ValidationFailed
            | Self::DelegationNotAllowed
            | Self::ModelNotAvailable
            | Self::InputInvalid => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Unauthenticated | Self::TokenInvalid => StatusCode::UNAUTHORIZED,
            Self::Forbidden
            | Self::NotAnAgent
            | Self::AgentDisabled
            | Self::RunMismatch
            | Self::ScopeDenied
            | Self::DelegationDenied
            | Self::SideEffectsBlocked => StatusCode::FORBIDDEN,
            Self::NotFound | Self::ToolNotFound | Self::DatasetNotFound => StatusCode::NOT_FOUND,
            Self::PreconditionFailed => StatusCode::PRECONDITION_FAILED,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::IdempotencyConflict
            | Self::AgentNotRunnable
            | Self::VersionNotRunnable
            | Self::IdentityDisabled
            | Self::IdentityDrifted
            | Self::ToolInUse
            | Self::ProviderUnavailable
            | Self::ThreadBusy
            | Self::ThreadTooLong
            | Self::ThreadProviderMismatch
            | Self::RunNotCancellable => StatusCode::CONFLICT,
            Self::IdentityProvisioningFailed
            | Self::LangfuseUnavailable
            | Self::KeycloakUnavailable => StatusCode::BAD_GATEWAY,
            Self::NotReady => StatusCode::SERVICE_UNAVAILABLE,
            Self::InternalError => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// One field-level validation problem (`errors[]` in the problem body).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldError {
    pub path: String,
    pub message: String,
}

/// An error returned to API clients.
///
/// `detail` must never contain secrets or tokens; internal causes are logged,
/// not returned (see [`ApiError::internal`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub code: ErrorCode,
    pub status: StatusCode,
    pub detail: Option<String>,
    pub errors: Vec<FieldError>,
}

impl ApiError {
    #[must_use]
    pub fn new(code: ErrorCode) -> Self {
        Self {
            code,
            status: code.default_status(),
            detail: None,
            errors: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    #[must_use]
    pub fn with_status(mut self, status: StatusCode) -> Self {
        self.status = status;
        self
    }

    #[must_use]
    pub fn with_field(mut self, path: impl Into<String>, message: impl Into<String>) -> Self {
        self.errors.push(FieldError {
            path: path.into(),
            message: message.into(),
        });
        self
    }

    #[must_use]
    pub fn not_found() -> Self {
        Self::new(ErrorCode::NotFound)
    }

    /// Log the cause server-side and return a generic 500 without details.
    pub fn internal(cause: &dyn std::error::Error) -> Self {
        tracing::error!(error = %cause, "internal error");
        Self::new(ErrorCode::InternalError)
    }

    fn problem(&self, instance: Option<String>, request_id: Option<String>) -> ProblemDetails {
        ProblemDetails {
            type_uri: format!("{ERROR_TYPE_BASE}{}", self.code.as_str()),
            title: self.status.canonical_reason().unwrap_or("Error").to_owned(),
            status: self.status.as_u16(),
            code: self.code,
            detail: self.detail.clone(),
            instance,
            request_id,
            errors: self.errors.clone(),
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.detail {
            Some(d) => write!(f, "{}: {d}", self.code.as_str()),
            None => f.write_str(self.code.as_str()),
        }
    }
}

impl std::error::Error for ApiError {}

/// Serialized RFC 9457 body.
#[derive(Debug, Clone, Serialize)]
pub struct ProblemDetails {
    #[serde(rename = "type")]
    pub type_uri: String,
    pub title: String,
    pub status: u16,
    pub code: ErrorCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<FieldError>,
}

fn render(status: StatusCode, problem: &ProblemDetails) -> Response {
    let body = serde_json::to_vec(problem).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/problem+json"),
    );
    response
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = render(self.status, &self.problem(None, None));
        // Lets `problem_layer` re-render with request context.
        response.extensions_mut().insert(self);
        response
    }
}

/// Middleware that adds `instance` and `request_id` to problem responses.
/// Install it inside (after) the request-id layer.
pub async fn problem_layer(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    let request_id = request
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let response = next.run(request).await;
    match response.extensions().get::<ApiError>() {
        Some(err) => {
            let mut enriched = render(err.status, &err.problem(Some(path), request_id));
            // Keep headers set elsewhere (e.g. Retry-After, WWW-Authenticate).
            for (name, value) in response.headers() {
                if name != header::CONTENT_TYPE && name != header::CONTENT_LENGTH {
                    enriched.headers_mut().insert(name.clone(), value.clone());
                }
            }
            enriched
        }
        None => response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, middleware, routing::get};
    use tower::ServiceExt;

    async fn body_json(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn renders_problem_json() {
        let err = ApiError::new(ErrorCode::ValidationFailed)
            .with_detail("bad input")
            .with_field("config.tools[0].name", "Unknown tool");
        let response = err.into_response();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
        let json = body_json(response).await;
        assert_eq!(
            json["type"],
            "https://agent-platform.dev/errors/validation_failed"
        );
        assert_eq!(json["title"], "Unprocessable Entity");
        assert_eq!(json["status"], 422);
        assert_eq!(json["code"], "validation_failed");
        assert_eq!(json["detail"], "bad input");
        assert_eq!(json["errors"][0]["path"], "config.tools[0].name");
        assert!(json.get("instance").is_none());
    }

    #[tokio::test]
    async fn layer_adds_instance_and_request_id() {
        let app = Router::new()
            .route(
                "/v1/things/{id}",
                get(|| async { Err::<(), _>(ApiError::not_found()) }),
            )
            .layer(middleware::from_fn(problem_layer));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/things/abc")
                    .header(REQUEST_ID_HEADER, "req_123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let json = body_json(response).await;
        assert_eq!(json["instance"], "/v1/things/abc");
        assert_eq!(json["request_id"], "req_123");
        assert_eq!(json["code"], "not_found");
    }

    #[test]
    fn every_code_serializes_to_its_wire_name() {
        for code in [
            ErrorCode::ValidationFailed,
            ErrorCode::ThreadProviderMismatch,
            ErrorCode::IdentityProvisioningFailed,
            ErrorCode::InternalError,
        ] {
            let json = serde_json::to_value(code).unwrap();
            assert_eq!(json, code.as_str());
        }
    }

    #[test]
    fn statuses_follow_doc_04() {
        assert_eq!(ErrorCode::Unauthenticated.default_status(), 401);
        assert_eq!(ErrorCode::RunNotCancellable.default_status(), 409);
        assert_eq!(ErrorCode::KeycloakUnavailable.default_status(), 502);
        assert_eq!(ErrorCode::PreconditionFailed.default_status(), 412);
    }
}
