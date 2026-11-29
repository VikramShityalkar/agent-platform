//! Ollama adapter (doc 03 §5.4) — the default provider. Wire format verified in
//! `docs/spikes/ollama.md` (Ollama 0.40): `POST /api/chat` streaming NDJSON,
//! parallel tool calls arrive one per chunk with ids, tool results are
//! `{role:"tool", tool_call_id, tool_name, content}`, prompts beyond `num_ctx`
//! are silently truncated (hence the pre-check), unknown model → 404.

use std::time::{Duration, Instant};

use platform_core::Secret;
use platform_llm::{
    BoxFuture, DeltaSink, LlmError, LlmProvider, Message, Part, ProviderRaw, Role, Stop, ToolSpec,
    TurnRequest, TurnResult, Usage,
};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

pub const PROVIDER: &str = "ollama";
const MAX_RETRIES: u32 = 2;

#[derive(Clone)]
pub struct OllamaProvider {
    http: reqwest::Client,
    base_url: String,
    auth_header: Option<Secret>,
    idle_timeout: Duration,
    retry_base: Duration,
}

impl OllamaProvider {
    /// # Errors
    /// If the HTTP client cannot be built.
    pub fn new(
        base_url: &str,
        auth_header: Option<Secret>,
        idle_timeout: Duration,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .build()?,
            base_url: base_url.trim_end_matches('/').to_owned(),
            auth_header,
            idle_timeout,
            retry_base: Duration::from_millis(250),
        })
    }

    #[must_use]
    pub fn with_retry_base(mut self, d: Duration) -> Self {
        self.retry_base = d;
        self
    }
}

/// Render canonical history into Ollama `messages` (system first).
#[must_use]
pub fn render_messages(system: &str, messages: &[Message]) -> Vec<Value> {
    let mut out = vec![json!({ "role": "system", "content": system })];
    for m in messages {
        match m.role {
            Role::User => {
                let images: Vec<&str> = m
                    .parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Image { data_base64, .. } => Some(data_base64.as_str()),
                        _ => None,
                    })
                    .collect();
                let mut msg = json!({ "role": "user", "content": m.text() });
                if !images.is_empty() {
                    msg["images"] = json!(images);
                }
                out.push(msg);
            }
            Role::Assistant => {
                // Verbatim replay to the same provider (doc 03 §5.1).
                if let Some(raw) = m.provider_raw.as_ref().filter(|r| r.provider == PROVIDER) {
                    out.push(raw.payload.clone());
                    continue;
                }
                let calls: Vec<Value> = m
                    .tool_calls()
                    .into_iter()
                    .enumerate()
                    .map(|(i, (id, name, args))| json!({ "id": id, "function": { "index": i, "name": name, "arguments": args } }))
                    .collect();
                let mut msg = json!({ "role": "assistant", "content": m.text() });
                if !calls.is_empty() {
                    msg["tool_calls"] = json!(calls);
                }
                out.push(msg);
            }
            Role::Tool => {
                // One `tool` message per result, in call order (doc 03 §5.4 rule 7).
                for p in &m.parts {
                    if let Part::ToolResult {
                        call_id,
                        name,
                        content,
                        ..
                    } = p
                    {
                        out.push(json!({ "role": "tool", "tool_call_id": call_id, "tool_name": name, "content": content }));
                    }
                }
            }
        }
    }
    out
}

fn render_tools(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| json!({ "type": "function", "function": { "name": t.name, "description": t.description, "parameters": t.input_schema } }))
        .collect()
}

/// Build the `/api/chat` body. With `output_schema`, `format` is set and tools are omitted
/// (the "format turn", doc 03 §5.4 rule 9).
///
/// # Errors
/// [`LlmError::BadRequest`] if the agent's params are not Ollama params.
pub fn build_request(req: &TurnRequest<'_>) -> Result<Value, LlmError> {
    let p = req
        .ollama_params()
        .ok_or_else(|| LlmError::BadRequest("agent model params are not ollama params".into()))?;
    let mut options = Map::new();
    options.insert("num_ctx".into(), json!(p.num_ctx)); // always (rule 3)
    options.insert("num_predict".into(), json!(req.max_output_tokens)); // rule 4
    if let Some(t) = p.temperature {
        options.insert("temperature".into(), json!(t));
    }
    if let Some(t) = p.top_p {
        options.insert("top_p".into(), json!(t));
    }
    let mut body = json!({
        "model": req.model.name,
        "stream": true,
        "messages": render_messages(req.system, req.messages),
        "options": options,
    });
    if let Some(schema) = req.output_schema {
        body["format"] = schema.clone();
    } else if !req.tools.is_empty() {
        body["tools"] = json!(render_tools(req.tools));
    }
    if let Some(think) = p.think {
        body["think"] = json!(think);
    }
    if let Some(k) = &p.keep_alive {
        body["keep_alive"] = json!(k);
    }
    Ok(body)
}

/// Conservative prompt-size estimate: characters / 3 (doc 03 §5.4 rule 3).
#[must_use]
pub fn estimate_prompt_tokens(body: &Value) -> u64 {
    let chars =
        body["messages"].to_string().len() + body.get("tools").map_or(0, |t| t.to_string().len());
    (chars as u64).div_ceil(3)
}

/// Accumulates a streamed response.
#[derive(Default)]
struct Acc {
    content: String,
    thinking: String,
    calls: Vec<Value>,
    done_reason: Option<String>,
    usage: Usage,
    first_token_ms: Option<u64>,
}

impl Acc {
    fn line(
        &mut self,
        line: &[u8],
        deltas: &DeltaSink,
        started: Instant,
    ) -> Result<bool, LlmError> {
        let v: Value = serde_json::from_slice(line)
            .map_err(|_| LlmError::Protocol("unparseable NDJSON line".into()))?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            return Err(LlmError::Protocol(format!("ollama: {e}")));
        }
        let msg = &v["message"];
        if let Some(c) = msg["content"].as_str().filter(|c| !c.is_empty()) {
            self.first_token_ms.get_or_insert_with(|| {
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
            });
            deltas(c);
            self.content.push_str(c);
        }
        if let Some(t) = msg["thinking"].as_str() {
            self.thinking.push_str(t);
        }
        if let Some(calls) = msg["tool_calls"].as_array() {
            self.calls.extend(calls.iter().cloned());
        }
        if v["done"] == true {
            self.done_reason = Some(v["done_reason"].as_str().unwrap_or("").to_owned());
            self.usage.input_tokens = v["prompt_eval_count"].as_u64().unwrap_or(0);
            self.usage.output_tokens = v["eval_count"].as_u64().unwrap_or(0);
            return Ok(true);
        }
        Ok(false)
    }

    /// Canonical message + verbatim native payload (with synthesized ids filled in).
    fn finish(
        self,
        turn: u32,
        model: &str,
    ) -> Result<(Message, Stop, Usage, Option<u64>), LlmError> {
        let mut parts = Vec::new();
        if !self.thinking.is_empty() {
            parts.push(Part::Reasoning {
                text: Some(self.thinking.clone()),
            });
        }
        if !self.content.is_empty() {
            parts.push(Part::Text {
                text: self.content.clone(),
            });
        }
        let mut native_calls = Vec::new();
        for (i, c) in self.calls.into_iter().enumerate() {
            let f = &c["function"];
            let name = f["name"].as_str().unwrap_or_default().to_owned();
            // Ids are platform-guaranteed: synthesize when missing (doc 03 §5.1).
            let id = c["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map_or_else(|| format!("call_{turn}_{i}"), str::to_owned);
            // Arguments: an object; a JSON string is parsed; anything else is kept raw so
            // the loop can return a repair hint (doc 03 §5.4 rule 6).
            let arguments = match &f["arguments"] {
                Value::String(s) => serde_json::from_str::<Value>(s)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| Value::String(s.clone())),
                Value::Null => json!({}),
                other => other.clone(),
            };
            native_calls.push(json!({ "id": id, "function": { "index": i, "name": name, "arguments": arguments } }));
            parts.push(Part::ToolCall {
                id,
                name,
                arguments,
            });
        }
        let has_calls = !native_calls.is_empty();
        let stop = match self.done_reason.as_deref() {
            Some("stop") if has_calls => Stop::ToolUse,
            Some("stop") => Stop::EndTurn,
            Some("length") => Stop::MaxTokens,
            Some(other) => {
                return Err(LlmError::Protocol(format!(
                    "unexpected done_reason `{other}`"
                )));
            }
            None => return Err(LlmError::Protocol("stream ended without done".into())),
        };
        let mut payload = json!({ "role": "assistant", "content": self.content });
        if has_calls {
            payload["tool_calls"] = json!(native_calls);
        }
        if !self.thinking.is_empty() {
            payload["thinking"] = json!(self.thinking);
        }
        let message = Message {
            role: Role::Assistant,
            parts,
            provider_raw: Some(ProviderRaw {
                provider: PROVIDER.into(),
                model: model.to_owned(),
                payload,
            }),
        };
        Ok((message, stop, self.usage, self.first_token_ms))
    }
}

impl OllamaProvider {
    async fn post(
        &self,
        body: &Value,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response, LlmError> {
        let mut attempt = 0;
        loop {
            let mut rb = self
                .http
                .post(format!("{}/api/chat", self.base_url))
                .json(body);
            if let Some(h) = &self.auth_header {
                rb = rb.header(reqwest::header::AUTHORIZATION, h.expose());
            }
            let sent = tokio::select! {
                () = cancel.cancelled() => return Err(LlmError::Cancelled),
                r = rb.send() => r,
            };
            let retry = match sent {
                Ok(res) if res.status().is_success() => return Ok(res),
                Ok(res) => {
                    let status = res.status();
                    if status.is_server_error() || status.as_u16() == 429 {
                        format!("status {status}")
                    } else {
                        let text = res.text().await.unwrap_or_default();
                        let msg = serde_json::from_str::<Value>(&text)
                            .ok()
                            .and_then(|v| v["error"].as_str().map(str::to_owned))
                            .unwrap_or(text);
                        return Err(if status.as_u16() == 404 || msg.contains("not found") {
                            LlmError::ModelNotFound(msg)
                        } else {
                            LlmError::BadRequest(format!("{status}: {msg}"))
                        });
                    }
                }
                // Only failures before any response byte are retried (doc 03 §5.3).
                Err(e) => e.without_url().to_string(),
            };
            if attempt >= MAX_RETRIES {
                return Err(LlmError::Unavailable(retry));
            }
            let backoff = self.retry_base * 2u32.pow(attempt)
                + Duration::from_millis(u64::from(attempt) * 37);
            tracing::debug!(attempt, %retry, "retrying ollama request");
            tokio::select! {
                () = cancel.cancelled() => return Err(LlmError::Cancelled),
                () = tokio::time::sleep(backoff) => {}
            }
            attempt += 1;
        }
    }
}

impl LlmProvider for OllamaProvider {
    fn id(&self) -> &'static str {
        PROVIDER
    }

    fn turn<'a>(
        &'a self,
        req: TurnRequest<'a>,
        deltas: DeltaSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TurnResult, LlmError>> {
        Box::pin(async move {
            let body = build_request(&req)?;
            let limit = u64::from(
                req.ollama_params()
                    .map_or(platform_core::agent_config::DEFAULT_NUM_CTX, |p| p.num_ctx),
            );
            let estimated = estimate_prompt_tokens(&body);
            if estimated >= limit {
                return Err(LlmError::ContextOverflow { estimated, limit });
            }
            let started = Instant::now();
            let mut res = self.post(&body, &cancel).await?;
            let mut acc = Acc::default();
            let mut buf: Vec<u8> = Vec::new();
            let mut done = false;
            while !done {
                let chunk = tokio::select! {
                    () = cancel.cancelled() => return Err(LlmError::Cancelled),
                    c = tokio::time::timeout(self.idle_timeout, res.chunk()) => match c {
                        Err(_) => return Err(LlmError::Unavailable(format!("no data for {} s", self.idle_timeout.as_secs()))),
                        Ok(Err(e)) => return Err(LlmError::Protocol(format!("stream error: {}", e.without_url()))),
                        Ok(Ok(c)) => c,
                    },
                };
                let Some(chunk) = chunk else { break };
                buf.extend_from_slice(&chunk);
                while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=pos).collect();
                    if line.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    if acc.line(&line, &deltas, started)? {
                        done = true;
                        break;
                    }
                }
            }
            if !done && !buf.iter().all(u8::is_ascii_whitespace) {
                acc.line(&buf, &deltas, started)?;
            }
            let (message, stop, usage, first_token_ms) = acc.finish(req.turn, &req.model.name)?;
            Ok(TurnResult {
                message,
                stop,
                usage,
                model: req.model.name.clone(),
                latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                first_token_ms,
                provider_request_id: None,
            })
        })
    }
}
