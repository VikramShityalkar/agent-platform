//! Request extractors that reject with problem+json (axum's defaults return text).

use axum::{
    body::Bytes,
    extract::{FromRequest, FromRequestParts, Request},
    http::{HeaderMap, request::Parts},
};
use platform_core::{ApiError, ErrorCode, Secret, ids::RequestId};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

/// JSON body; malformed or invalid JSON → `422 validation_failed` (`400` if not JSON at all).
/// Also exposes the body hash for idempotency.
pub struct ApiJson<T> {
    pub value: T,
    pub body_hash: String,
}

const MAX_BODY: usize = 1 << 20;

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let is_json = req
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/json"));
        let bytes = Bytes::from_request(req, state).await.map_err(|e| {
            if e.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
                // The server-wide limit (platform_core::server::MAX_BODY_BYTES) tripped.
                ApiError::new(ErrorCode::ValidationFailed)
                    .with_status(axum::http::StatusCode::PAYLOAD_TOO_LARGE)
                    .with_detail("request body exceeds 1 MiB")
            } else {
                ApiError::new(ErrorCode::ValidationFailed).with_detail("cannot read request body")
            }
        })?;
        if bytes.len() > MAX_BODY {
            return Err(ApiError::new(ErrorCode::ValidationFailed).with_detail("body too large"));
        }
        let body = if bytes.is_empty() {
            &b"{}"[..]
        } else {
            &bytes[..]
        };
        if !is_json && !bytes.is_empty() {
            return Err(ApiError::new(ErrorCode::ValidationFailed)
                .with_status(axum::http::StatusCode::BAD_REQUEST)
                .with_detail("content-type must be application/json"));
        }
        let value = serde_json::from_slice(body).map_err(|e| {
            let path = if e.line() > 0 { "body" } else { "" };
            ApiError::new(ErrorCode::ValidationFailed).with_field(path, e.to_string())
        })?;
        Ok(Self {
            value,
            body_hash: hex::encode(Sha256::digest(body)),
        })
    }
}

/// Optional `Idempotency-Key` header (≤ 255 chars).
pub struct IdempotencyKey(pub Option<String>);

impl<S: Send + Sync> FromRequestParts<S> for IdempotencyKey {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        match parts.headers.get("idempotency-key") {
            None => Ok(Self(None)),
            Some(v) => {
                let s = v
                    .to_str()
                    .ok()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 255);
                s.map(|s| Self(Some(s.to_owned()))).ok_or_else(|| {
                    ApiError::new(ErrorCode::ValidationFailed)
                        .with_field("Idempotency-Key", "1..=255 visible characters")
                })
            }
        }
    }
}

/// Optional `If-Match: W/"<row_version>"`.
pub struct IfMatch(pub Option<i32>);

impl<S: Send + Sync> FromRequestParts<S> for IfMatch {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parse_if_match(&parts.headers).map(Self)
    }
}

fn parse_if_match(headers: &HeaderMap) -> Result<Option<i32>, ApiError> {
    let Some(v) = headers.get("if-match") else {
        return Ok(None);
    };
    v.to_str()
        .ok()
        .map(str::trim)
        .map(|s| s.trim_start_matches("W/").trim_matches('"'))
        .and_then(|s| s.parse().ok())
        .map(Some)
        .ok_or_else(|| {
            ApiError::new(ErrorCode::PreconditionFailed).with_detail("malformed If-Match")
        })
}

/// The caller's raw bearer token, for token exchange only (delegated runs, doc 02 §7.1).
/// Authentication itself is the [`platform_auth::Principal`] extractor's job; this never
/// logs or stores the value.
pub struct BearerToken(pub Option<Secret>);

impl<S: Send + Sync> FromRequestParts<S> for BearerToken {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(Secret::new),
        ))
    }
}

/// The request id set by the request-id layer (for audit rows).
pub struct ReqId(pub Option<String>);

impl<S: Send + Sync> FromRequestParts<S> for ReqId {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .headers
                .get(platform_core::error::REQUEST_ID_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
                .or_else(|| Some(RequestId::new().to_string())),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn if_match_forms() {
        let mut h = HeaderMap::new();
        assert_eq!(parse_if_match(&h).unwrap(), None);
        h.insert("if-match", "W/\"7\"".parse().unwrap());
        assert_eq!(parse_if_match(&h).unwrap(), Some(7));
        h.insert("if-match", "\"8\"".parse().unwrap());
        assert_eq!(parse_if_match(&h).unwrap(), Some(8));
        h.insert("if-match", "*".parse().unwrap());
        assert!(parse_if_match(&h).is_err());
    }

    #[tokio::test]
    async fn oversized_body_is_413_problem_json() {
        use axum::{Router, body::Body, routing::post};
        use tower::ServiceExt;
        let app = platform_core::server::with_standard_layers(Router::new().route(
            "/x",
            post(|b: ApiJson<serde_json::Value>| async move { b.body_hash }),
        ));
        let big = format!(
            "{{\"a\":\"{}\"}}",
            "x".repeat(platform_core::server::MAX_BODY_BYTES)
        );
        let res = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/x")
                    .header("content-type", "application/json")
                    .body(Body::from(big))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(res.headers()["content-type"], "application/problem+json");
    }
}
