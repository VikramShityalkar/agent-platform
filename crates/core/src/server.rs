//! Shared HTTP server plumbing: standard middleware, graceful shutdown,
//! and light dependency probes used by readiness checks.

use std::{net::SocketAddr, time::Duration};

use axum::{
    Router,
    body::Body,
    extract::{DefaultBodyLimit, Request},
    http::{HeaderName, HeaderValue, header},
    middleware::{self, Next},
    response::Response,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tower_http::{
    request_id::{
        MakeRequestId, PropagateRequestIdLayer, RequestId as TowerRequestId, SetRequestIdLayer,
    },
    trace::TraceLayer,
};

use crate::{
    ApiError,
    error::{REQUEST_ID_HEADER, problem_layer},
    ids::RequestId,
};

/// Generates `req_…` ids for requests that don't bring one.
#[derive(Clone, Copy, Default)]
struct MakeTypedRequestId;

impl MakeRequestId for MakeTypedRequestId {
    fn make_request_id<B>(&mut self, _request: &axum::http::Request<B>) -> Option<TowerRequestId> {
        RequestId::new()
            .to_string()
            .parse()
            .ok()
            .map(TowerRequestId::new)
    }
}

/// Largest accepted request body (M9 hardening). Every request DTO is far smaller;
/// bigger bodies get `413` before any handler parses them.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Defensive response headers for a JSON API (M9). Existing values win, so SSE's
/// `Cache-Control: no-cache` is kept.
async fn security_headers(req: Request<Body>, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, "no-store"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; frame-ancestors 'none'",
        ),
    ] {
        h.entry(name).or_insert(HeaderValue::from_static(value));
    }
    res
}

/// Add the standard layers: request id (set + propagate), tracing span with
/// `request_id`, problem+json enrichment, a problem+json 404 fallback, the body
/// size limit and security headers.
pub fn with_standard_layers(router: Router) -> Router {
    let header = HeaderName::from_static(REQUEST_ID_HEADER);
    router
        .fallback(|| async { ApiError::not_found() })
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn(problem_layer))
        .layer(middleware::from_fn(security_headers))
        .layer(
            TraceLayer::new_for_http().make_span_with(|req: &axum::http::Request<_>| {
                let request_id = req
                    .headers()
                    .get(REQUEST_ID_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-");
                tracing::info_span!(
                    "http",
                    method = %req.method(),
                    path = %req.uri().path(),
                    request_id = %request_id,
                )
            }),
        )
        .layer(PropagateRequestIdLayer::new(header.clone()))
        .layer(SetRequestIdLayer::new(header, MakeTypedRequestId))
}

/// Resolves on Ctrl-C or SIGTERM.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::warn!(error = %e, "cannot listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutdown signal received");
}

/// Bind and serve until a shutdown signal.
///
/// # Errors
/// Bind or serve failures.
pub async fn serve(router: Router, addr: SocketAddr, name: &str) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, service = name, "listening");
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
}

/// Minimal RESP `PING` (with optional `AUTH`) — no Redis client needed for readiness.
///
/// # Errors
/// A short reason suitable for `/readyz` (never contains the password).
pub async fn redis_ping(redis_url: &str) -> Result<(), String> {
    let parsed = url::Url::parse(redis_url).map_err(|_| "invalid REDIS_URL".to_owned())?;
    let host = parsed.host_str().ok_or("REDIS_URL has no host")?.to_owned();
    let port = parsed.port().unwrap_or(6379);
    let io = async {
        let mut stream = TcpStream::connect((host.as_str(), port)).await?;
        if let Some(pw) = parsed.password() {
            let user = if parsed.username().is_empty() {
                "default"
            } else {
                parsed.username()
            };
            let cmd = format!(
                "*3\r\n$4\r\nAUTH\r\n${}\r\n{user}\r\n${}\r\n{pw}\r\n",
                user.len(),
                pw.len()
            );
            stream.write_all(cmd.as_bytes()).await?;
            read_line(&mut stream).await?;
        }
        stream.write_all(b"*1\r\n$4\r\nPING\r\n").await?;
        read_line(&mut stream).await
    };
    match tokio::time::timeout(Duration::from_secs(2), io).await {
        Err(_) => Err("timeout".to_owned()),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(reply)) if reply.starts_with("+PONG") => Ok(()),
        Ok(Ok(reply)) => Err(format!("unexpected reply: {}", reply.trim())),
    }
}

async fn read_line(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut buf = [0u8; 256];
    let n = stream.read(&mut buf).await?;
    let s = String::from_utf8_lossy(&buf[..n]).into_owned();
    if s.starts_with('-') {
        return Err(std::io::Error::other(s.trim().to_owned()));
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request, http::StatusCode, routing::get};
    use tower::ServiceExt;

    #[tokio::test]
    async fn assigns_typed_request_id_and_problem_404() {
        let app = with_standard_layers(Router::new().route("/x", get(|| async { "ok" })));
        let res = app
            .oneshot(Request::builder().uri("/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let rid = res.headers()[REQUEST_ID_HEADER]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(rid.starts_with("req_"), "{rid}");
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["code"], "not_found");
        assert_eq!(json["instance"], "/nope");
        assert_eq!(json["request_id"], rid);
    }

    #[tokio::test]
    async fn sets_security_headers_but_keeps_existing_ones() {
        let app = with_standard_layers(Router::new().route("/x", get(|| async { "ok" })).route(
            "/sse",
            get(|| async { ([(header::CACHE_CONTROL, "no-cache")], "data") }),
        ));
        let res = app
            .clone()
            .oneshot(Request::builder().uri("/x").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let h = res.headers();
        assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(h[header::X_FRAME_OPTIONS], "DENY");
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        assert!(h.contains_key(header::CONTENT_SECURITY_POLICY));
        let res = app
            .oneshot(Request::builder().uri("/sse").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-cache");
    }

    #[tokio::test]
    async fn rejects_oversized_bodies_with_413() {
        let app = with_standard_layers(Router::new().route(
            "/echo",
            axum::routing::post(|body: axum::body::Bytes| async move { body.len().to_string() }),
        ));
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/echo")
                    .body(Body::from(vec![b'a'; 1024]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/echo")
                    .body(Body::from(vec![b'a'; MAX_BODY_BYTES + 1]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn keeps_caller_request_id() {
        let app = with_standard_layers(Router::new().route("/x", get(|| async { "ok" })));
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/x")
                    .header(REQUEST_ID_HEADER, "req_from_caller")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[REQUEST_ID_HEADER], "req_from_caller");
    }

    #[tokio::test]
    async fn redis_ping_reports_unreachable() {
        // Port 1 on localhost is essentially never open.
        let err = redis_ping("redis://127.0.0.1:1/0").await.unwrap_err();
        assert!(!err.is_empty());
        assert!(redis_ping("not a url").await.is_err());
    }

    #[tokio::test]
    async fn redis_ping_against_fake_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 64];
            let _ = s.read(&mut buf).await.unwrap();
            s.write_all(b"+PONG\r\n").await.unwrap();
        });
        redis_ping(&format!("redis://{addr}/0")).await.unwrap();
    }
}
