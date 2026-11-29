//! Tool executors (doc 03 §6.3–6.4). Run only inside the tool gateway.

use std::time::Duration;

use platform_core::Secret;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{calc, html, net};

/// Everything an executor may use. Tokens are only forwarded when an HTTP tool's
/// `auth` asks for it; they are never logged or returned.
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// Per-agent binding config from the run's agent version.
    pub tool_config: Option<Value>,
    pub agent_token: Secret,
    pub delegated_token: Option<Secret>,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    pub net: net::NetPolicy,
    /// `TOOL_HTTP_URL_ALLOWLIST` prefixes for registered HTTP tools.
    pub http_url_allowlist: Vec<String>,
}

/// Tool-level failure: returned to the model as `ok: false` (HTTP 200), not an authZ error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
}

impl ToolError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<net::NetError> for ToolError {
    fn from(e: net::NetError) -> Self {
        let code = match e {
            net::NetError::Timeout => "timeout",
            net::NetError::Upstream(_)
            | net::NetError::TooManyRedirects
            | net::NetError::Dns(_) => "upstream_error",
            _ => "blocked",
        };
        Self::new(code, e.to_string())
    }
}

/// `http.auth` of a registered HTTP tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpAuth {
    None,
    ForwardAgentToken,
    ForwardDelegatedToken,
}

/// `http` block of a registered tool (doc 03 §6.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpToolConfig {
    pub method: String,
    pub url: String,
    pub auth: HttpAuth,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u32,
}

fn default_timeout_ms() -> u32 {
    15_000
}

/// True if `url` starts with one of the allowlisted prefixes.
#[must_use]
pub fn url_allowlisted(url: &str, prefixes: &[String]) -> bool {
    prefixes
        .iter()
        .any(|p| !p.is_empty() && url.starts_with(p.as_str()))
}

/// Which executor a tool uses.
#[derive(Debug, Clone)]
pub enum ToolSpec {
    Builtin(String),
    Http(HttpToolConfig),
}

/// Run a tool. Input has already been validated against the tool's `input_schema`.
///
/// # Errors
/// [`ToolError`] for tool-level failures.
pub async fn execute(
    spec: &ToolSpec,
    input: &Value,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    match tokio::time::timeout(ctx.timeout, run(spec, input, ctx)).await {
        Ok(r) => r,
        Err(_) => Err(ToolError::new(
            "timeout",
            format!("tool exceeded {} ms", ctx.timeout.as_millis()),
        )),
    }
}

async fn run(spec: &ToolSpec, input: &Value, ctx: &ToolContext) -> Result<Value, ToolError> {
    match spec {
        ToolSpec::Builtin(name) => match name.as_str() {
            "calculator" => calculator(input),
            "get_current_time" => current_time(input),
            "echo" => Ok(json!({ "text": input["text"] })),
            "http_fetch" => http_fetch(input, ctx).await,
            other => Err(ToolError::new(
                "not_implemented",
                format!("no executor for built-in `{other}`"),
            )),
        },
        ToolSpec::Http(cfg) => http_tool(cfg, input, ctx).await,
    }
}

fn calculator(input: &Value) -> Result<Value, ToolError> {
    let expr = input["expression"].as_str().unwrap_or_default();
    calc::eval(expr)
        .map(|v| json!({ "result": v }))
        .map_err(|e| ToolError::new("invalid_input", e.0))
}

fn current_time(input: &Value) -> Result<Value, ToolError> {
    let tz = input["timezone"].as_str().unwrap_or("UTC");
    let now = jiff::Timestamp::now()
        .in_tz(tz)
        .map_err(|_| ToolError::new("invalid_input", format!("unknown time zone `{tz}`")))?;
    Ok(json!({
        "timezone": tz,
        "iso8601": now.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
        "weekday": now.strftime("%A").to_string(),
        "unix": now.timestamp().as_second(),
    }))
}

async fn http_fetch(input: &Value, ctx: &ToolContext) -> Result<Value, ToolError> {
    let cfg = ctx.tool_config.clone().unwrap_or(Value::Null);
    let allowed: Vec<String> = cfg["allowed_domains"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if allowed.is_empty() {
        return Err(ToolError::new(
            "misconfigured",
            "http_fetch needs allowed_domains in the agent's tool config",
        ));
    }
    let max_bytes = cfg["max_bytes"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(102_400)
        .min(ctx.max_output_bytes);
    let url = input["url"].as_str().unwrap_or_default();
    let res = net::send(
        &net::Outbound {
            method: reqwest::Method::GET,
            url,
            allowed_domains: Some(&allowed),
            headers: vec![(
                "accept".into(),
                "text/html, text/plain, application/json;q=0.9, */*;q=0.5".into(),
            )],
            json_body: None,
            max_bytes,
            timeout: ctx.timeout,
            max_redirects: 3,
        },
        &ctx.net,
    )
    .await?;
    let raw = String::from_utf8_lossy(&res.body);
    let is_html = res
        .content_type
        .as_deref()
        .is_some_and(|c| c.contains("html"));
    Ok(json!({
        "status": res.status,
        "content_type": res.content_type,
        "url": res.final_url,
        "text": if is_html { html::to_text(&raw) } else { raw.into_owned() },
        "truncated": res.truncated,
    }))
}

async fn http_tool(
    cfg: &HttpToolConfig,
    input: &Value,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    if !url_allowlisted(&cfg.url, &ctx.http_url_allowlist) {
        return Err(ToolError::new(
            "blocked",
            "tool URL is not in TOOL_HTTP_URL_ALLOWLIST",
        ));
    }
    let method: reqwest::Method = cfg
        .method
        .parse()
        .map_err(|_| ToolError::new("misconfigured", "invalid HTTP method"))?;
    let mut headers = vec![("accept".to_owned(), "application/json".to_owned())];
    let bearer = match cfg.auth {
        HttpAuth::None => None,
        HttpAuth::ForwardAgentToken => Some(&ctx.agent_token),
        HttpAuth::ForwardDelegatedToken => Some(ctx.delegated_token.as_ref().ok_or_else(|| {
            ToolError::new(
                "misconfigured",
                "tool needs a delegated token but the run is autonomous",
            )
        })?),
    };
    if let Some(t) = bearer {
        headers.push(("authorization".to_owned(), format!("Bearer {}", t.expose())));
    }
    let mut url = cfg.url.clone();
    let body = if method == reqwest::Method::GET || method == reqwest::Method::DELETE {
        // Scalar inputs become query parameters.
        let mut u = url::Url::parse(&url)
            .map_err(|_| ToolError::new("misconfigured", "invalid tool URL"))?;
        if let Some(obj) = input.as_object() {
            let mut q = u.query_pairs_mut();
            for (k, v) in obj {
                let s = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                q.append_pair(k, &s);
            }
        }
        url = u.to_string();
        None
    } else {
        Some(input)
    };
    let res = net::send(
        &net::Outbound {
            method,
            url: &url,
            allowed_domains: None,
            headers,
            json_body: body,
            max_bytes: ctx.max_output_bytes,
            timeout: Duration::from_millis(u64::from(cfg.timeout_ms)).min(ctx.timeout),
            max_redirects: 0,
        },
        &ctx.net,
    )
    .await?;
    let body: Value = serde_json::from_slice(&res.body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&res.body).into_owned()));
    if res.status >= 400 {
        return Err(ToolError::new(
            "upstream_error",
            format!("upstream returned {}", res.status),
        ));
    }
    Ok(json!({ "status": res.status, "body": body, "truncated": res.truncated }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::IpAddr, sync::Arc};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path, query_param},
    };

    struct LocalResolver;
    impl net::Resolve for LocalResolver {
        fn resolve<'a>(
            &'a self,
            _: &'a str,
            _: u16,
        ) -> net::BoxFuture<'a, std::io::Result<Vec<IpAddr>>> {
            Box::pin(async { Ok(vec!["127.0.0.1".parse().unwrap()]) })
        }
    }

    fn ctx(config: Option<Value>) -> ToolContext {
        ToolContext {
            tool_config: config,
            agent_token: Secret::new("agent-tok"),
            delegated_token: None,
            timeout: Duration::from_secs(5),
            max_output_bytes: 10_000,
            net: net::NetPolicy {
                allow_http: true,
                resolver: Arc::new(LocalResolver),
                exempt: vec!["127.0.0.1".parse().unwrap()],
            },
            http_url_allowlist: vec!["http://tools.test:".into()],
        }
    }

    #[tokio::test]
    async fn builtins() {
        let c = ctx(None);
        let b = |n: &str| ToolSpec::Builtin(n.into());
        assert_eq!(
            execute(&b("calculator"), &json!({ "expression": "6*7" }), &c)
                .await
                .unwrap(),
            json!({ "result": 42.0 })
        );
        let err = execute(&b("calculator"), &json!({ "expression": "rm -rf /" }), &c)
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_input");
        assert_eq!(
            execute(&b("echo"), &json!({ "text": "hi" }), &c)
                .await
                .unwrap(),
            json!({ "text": "hi" })
        );
        let t = execute(
            &b("get_current_time"),
            &json!({ "timezone": "Asia/Kolkata" }),
            &c,
        )
        .await
        .unwrap();
        assert!(t["iso8601"].as_str().unwrap().ends_with("+05:30"), "{t}");
        assert_eq!(
            execute(
                &b("get_current_time"),
                &json!({ "timezone": "Mars/Base" }),
                &c
            )
            .await
            .unwrap_err()
            .code,
            "invalid_input"
        );
    }

    #[tokio::test]
    async fn http_fetch_needs_config_and_renders_html() {
        let server = MockServer::start().await;
        Mock::given(path("/page"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("<p>Hello <b>there</b></p>", "text/html"),
            )
            .mount(&server)
            .await;
        let url = format!("http://site.test:{}/page", server.address().port());
        let spec = ToolSpec::Builtin("http_fetch".into());
        assert_eq!(
            execute(&spec, &json!({ "url": url }), &ctx(None))
                .await
                .unwrap_err()
                .code,
            "misconfigured"
        );
        let out = execute(
            &spec,
            &json!({ "url": url }),
            &ctx(Some(json!({ "allowed_domains": ["site.test"] }))),
        )
        .await
        .unwrap();
        assert_eq!(out["text"], "Hello there");
        assert_eq!(out["status"], 200);
        let blocked = execute(
            &spec,
            &json!({ "url": url }),
            &ctx(Some(json!({ "allowed_domains": ["other.test"] }))),
        )
        .await
        .unwrap_err();
        assert_eq!(blocked.code, "blocked");
    }

    #[tokio::test]
    async fn http_tool_forwards_only_what_auth_says() {
        let server = MockServer::start().await;
        let port = server.address().port();
        Mock::given(method("POST"))
            .and(path("/lookup"))
            .and(header("authorization", "Bearer agent-tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "found": true })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .and(query_param("q", "x"))
            .respond_with(|req: &wiremock::Request| {
                assert!(
                    req.headers.get("authorization").is_none(),
                    "auth none must not send a token"
                );
                ResponseTemplate::new(200).set_body_string("plain")
            })
            .mount(&server)
            .await;
        let post = ToolSpec::Http(HttpToolConfig {
            method: "POST".into(),
            url: format!("http://tools.test:{port}/lookup"),
            auth: HttpAuth::ForwardAgentToken,
            timeout_ms: 2000,
        });
        assert_eq!(
            execute(&post, &json!({ "email": "a@b.c" }), &ctx(None))
                .await
                .unwrap()["body"],
            json!({ "found": true })
        );
        let get = ToolSpec::Http(HttpToolConfig {
            method: "GET".into(),
            url: format!("http://tools.test:{port}/search"),
            auth: HttpAuth::None,
            timeout_ms: 2000,
        });
        assert_eq!(
            execute(&get, &json!({ "q": "x" }), &ctx(None))
                .await
                .unwrap()["body"],
            "plain"
        );
        let delegated = ToolSpec::Http(HttpToolConfig {
            method: "POST".into(),
            url: format!("http://tools.test:{port}/lookup"),
            auth: HttpAuth::ForwardDelegatedToken,
            timeout_ms: 2000,
        });
        assert_eq!(
            execute(&delegated, &json!({}), &ctx(None))
                .await
                .unwrap_err()
                .code,
            "misconfigured"
        );
        let off_list = ToolSpec::Http(HttpToolConfig {
            method: "POST".into(),
            url: "https://elsewhere.test/x".into(),
            auth: HttpAuth::None,
            timeout_ms: 2000,
        });
        assert_eq!(
            execute(&off_list, &json!({}), &ctx(None))
                .await
                .unwrap_err()
                .code,
            "blocked"
        );
    }

    #[tokio::test]
    async fn timeouts_are_tool_errors() {
        let server = MockServer::start().await;
        Mock::given(path("/slow"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3)))
            .mount(&server)
            .await;
        let mut c = ctx(Some(json!({ "allowed_domains": ["site.test"] })));
        c.timeout = Duration::from_millis(200);
        let url = format!("http://site.test:{}/slow", server.address().port());
        let err = execute(
            &ToolSpec::Builtin("http_fetch".into()),
            &json!({ "url": url }),
            &c,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "timeout");
    }

    #[test]
    fn allowlist_prefixes() {
        let p = vec!["https://api.example.com/".to_owned()];
        assert!(url_allowlisted("https://api.example.com/v1/x", &p));
        assert!(!url_allowlisted("https://api.example.com.evil.net/", &p));
        assert!(!url_allowlisted("https://x", &[]));
    }
}
