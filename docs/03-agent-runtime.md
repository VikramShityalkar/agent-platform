# 03 — Agent Runtime (Setup & Execution)

## 1. Agent configuration (versioned)

An agent version's `config` is immutable once created. Rust type in `crates/core::agent_config` (serde, JSON on the wire):

```rust
pub struct AgentConfig {
    pub model: ModelRef,                      // provider + model name
    pub system_prompt: String,                // 1..=100_000 chars
    pub tools: Vec<ToolBinding>,              // ≤ 64
    pub output_schema: Option<serde_json::Value>, // JSON Schema for structured final output
    pub limits: Limits,
    pub tracing: TracingConfig,
    pub judges: Vec<String>,                  // online judge ids, e.g. "llm_judge:helpfulness"
    pub metadata: BTreeMap<String, String>,
}

pub struct ModelRef {
    pub provider: ProviderId,                 // "ollama" (default) | "anthropic"
    pub name: String,                         // e.g. "qwen3:8b" or "claude-opus-5-5"
    #[serde(default)]
    pub params: ModelParams,                  // provider-specific, validated per provider (§5.4, §5.5)
}

pub enum ModelParams {                        // serde: untagged per provider, validated against provider
    Ollama { num_ctx: u32 /*default 32768*/, temperature: Option<f32>, top_p: Option<f32>,
             think: Option<bool>, keep_alive: Option<String> },
    Anthropic { effort: Effort /*default high*/ },
}

pub struct ToolBinding { pub name: String, pub config: Option<serde_json::Value> }

pub struct Limits {                           // defaults in parentheses
    pub max_turns: u32,                       // (20)  1..=100
    pub max_output_tokens_per_turn: u32,      // (8192 ollama / 16000 anthropic)  256..=128000
    pub max_total_tokens: u64,                // (500_000) input+output across the run
    pub max_tool_calls: u32,                  // (50)
    pub timeout_seconds: u32,                 // (300) 10..=3600
    pub max_cost_usd: Option<f64>,            // only meaningful for priced providers
}

pub struct TracingConfig {
    pub content: TraceContent,                // full (default) | metadata_only
    pub judge_sample_rate: f32,               // (0.0) fraction of prod runs LLM-judged
}
```

If `model` is omitted on create, the API fills `{provider: PLATFORM_DEFAULT_PROVIDER, name: <that provider's default model>}` — `ollama` / `OLLAMA_DEFAULT_MODEL` out of the box.

Validation on create/new version:
- provider is **enabled** in this deployment (Ollama reachable / Anthropic key configured) → else `422 provider_unavailable`;
- model is in the provider's allowlist and, for Ollama, present locally and **tool-capable** when `tools` is non-empty (`/api/show` capabilities) → else `422 model_not_available` with a hint (`platformctl models pull <name>`);
- every tool exists and is enabled; tool `config` passes the tool's `config_schema`;
- `params` variant matches the provider; `output_schema` is a valid JSON Schema object (objects need `additionalProperties:false` and `required`).

### 1.1 Versions

- `POST /v1/agents/{id}/versions` creates version `n+1` in `draft`.
- `POST …/versions/{n}/publish` makes it the agent's `published_version` (previous published → `superseded`, still runnable when pinned explicitly).
- `POST …/versions/{n}/retire` → `retired` (not runnable; scopes removed from the ceiling if no other active version uses them).
- Runs default to the published version; `agent_version` may pin any non-retired version (developers can run drafts; operators only published).
- Changing provider/model is just a new version — this is how you A/B an Ollama model against Claude with an evaluation.

## 2. Run lifecycle

```mermaid
stateDiagram-v2
  [*] --> queued: POST /v1/runs
  queued --> running: worker claims job
  queued --> cancelled: cancel
  running --> succeeded: end of turn (+ output valid)
  running --> failed: error / refusal / identity / max tokens
  running --> timed_out: timeout_seconds exceeded
  running --> cancelling: cancel requested
  cancelling --> cancelled: loop observes token / stream aborted
  succeeded --> [*]
  failed --> [*]
  timed_out --> [*]
  cancelled --> [*]
```

Reserved for Phase 2: `requires_action` (human approval of a tool call). Terminal statuses are final; transitions use conditional updates (`UPDATE runs SET status=$new WHERE id=$id AND status = ANY($allowed)`), and a zero-row update means another actor won.

### 2.1 Failure codes (`run.error.code`)

| Code | Retryable* | Meaning |
|------|-----------|---------|
| `identity_disabled` | no | Agent client disabled / invalid credentials |
| `identity_scope_mismatch` | no | Keycloak didn't grant a required tool scope |
| `identity_drifted` | no | Reconciler marked identity drifted |
| `delegation_expired` | yes | Delegated run whose sealed user token was gone from Redis when the worker started it (expired or lost); submit again (M8) |
| `llm_unavailable` | yes | Provider unreachable (Ollama down, connection refused) or overloaded after retries |
| `llm_model_not_found` | no | Model not present at the provider (e.g. not pulled in Ollama) |
| `llm_refusal` | no | Provider refused (Claude `stop_reason: refusal`) |
| `llm_max_tokens` | no | Turn hit `max_output_tokens_per_turn` |
| `llm_context_overflow` | no | Prompt exceeds the model context (`num_ctx` for Ollama) |
| `llm_bad_request` | no | Other provider 4xx (bug/config) |
| `llm_protocol_error` | no | Unparseable stream / malformed tool call from the model after one repair attempt (§5.4) |
| `limit_turns` / `limit_tokens` / `limit_tool_calls` / `limit_cost` | no | Run limit exceeded |
| `output_invalid` | no | Final output failed `output_schema` validation |
| `worker_shutdown` | yes | Worker terminated mid-run |
| `internal_error` | yes | Unexpected |

\*Retryable means a client may re-submit; the platform does **not** auto-retry runs (side effects may have happened).

## 3. Execution architecture

- API inserts the `runs` row (`queued`) **and** a `jobs` row (`kind=run`, `payload={run_id}`) in one transaction, then `NOTIFY jobs`.
- Worker: N claim loops (`WORKER_CONCURRENCY`, default 8). Claim = `UPDATE jobs SET locked_by, locked_until=now()+lease … WHERE id = (SELECT id FROM jobs WHERE queue=$q AND run_after<=now() AND locked_until IS NULL OR locked_until<now() ORDER BY priority, run_after FOR UPDATE SKIP LOCKED LIMIT 1) RETURNING *`. Idle loops wait on `LISTEN jobs` with a 5 s poll fallback.
- Lease 30 s, heartbeat every 10 s; job deleted when the run reaches a terminal state. Expired lease ⇒ the leader-elected sweeper (every 15 s, `pg_try_advisory_lock`) marks the run `failed/worker_shutdown` (runs are **not** re-executed — max attempts 1 for `run` jobs). Worst case ≈ 45 s after the worker died — provided another worker (or a restart) is running the sweeper.
- Queues: `runs`, `evaluations`, `scoring`, `maintenance` (reconciler, sweeper, outbox drain, retention).
- Per-agent concurrency: at claim time, skip/delay (2 s) a run job if `count(running runs of agent) >= agents.max_concurrency`. Per-provider concurrency: in-process semaphore per provider (`OLLAMA_MAX_CONCURRENCY`, default 2 — Ollama serves few parallel requests per model; `ANTHROPIC_MAX_CONCURRENCY`, default 16).

## 4. The agent loop

`apps/worker/src/runner/executor.rs` (illustrative):

```rust
pub async fn execute(&self, run_id: RunId) -> Result<()> {
    let Some(run) = self.runs.transition(run_id, &[Queued], Running).await? else { return Ok(()) };
    let version = self.versions.get(run.agent_id, run.agent_version).await?;
    let provider = self.providers.get(&version.config.model.provider)?;   // Arc<dyn LlmProvider>
    let trace = self.obs.start_run_trace(&run, &version);
    let cancel = self.cancel_watch.token_for(run_id);                      // Redis pub/sub + DB flag
    let _timeout = arm_timeout(cancel.clone(), version.config.limits.timeout_seconds);

    let result: Result<RunOutput, RunError> = async {
        let token = self.identity.agent_token(run.agent_id, &version.tool_scopes()).await?;   // doc 02 §3.4
        let delegated = self.delegation.get(&run).await?;                                     // M8
        let tools = self.tool_registry.specs_for(&version.config.tools);                      // sorted by name
        let mut convo = self.messages.load_thread(run.thread_id).await?;                      // canonical + provider_raw
        convo.push_and_persist(Message::user(run.input.clone()), &self.messages).await?;

        for turn in 1.. {
            self.limits.check_before_turn(turn, &usage)?;
            let res = provider.turn(TurnRequest {
                model: &version.config.model, system: &version.config.system_prompt,
                tools: &tools, messages: &convo, max_output_tokens, output_schema,
            }, self.events.delta_sink(run_id, turn), cancel.clone()).await?;
            usage += res.usage; trace.generation(turn, &res);
            convo.push_and_persist(res.message.clone(), &self.messages).await?;   // keeps provider_raw verbatim

            match res.stop {
                Stop::EndTurn   => return finish(&res.message, &version.config.output_schema),
                Stop::Paused    => continue,                                       // provider asked to resume as-is
                Stop::MaxTokens => return Err(RunError::LlmMaxTokens),
                Stop::Refusal(d)=> return Err(RunError::LlmRefusal(d)),
                Stop::ToolUse   => {
                    let calls = res.message.tool_calls();
                    self.limits.check_tool_calls(calls.len())?;
                    let token = self.identity.refresh_if_needed(token).await?;
                    let results = join_all(calls.iter().map(|c|
                        self.gateway.call(c, &token, delegated.as_ref(), &run, cancel.clone()))).await;
                    for r in &results { trace.tool(r); }
                    // ONE canonical tool-role message carrying ALL results, in call order
                    convo.push_and_persist(Message::tool_results(results), &self.messages).await?;
                }
            }
        }
        unreachable!()
    }.await;

    self.finalize(run_id, result, &usage).await?;      // terminal status, events, job done
    trace.end(); self.scoring.enqueue_automatic(run_id).await?;
    Ok(())
}
```

### 4.1 Tool result mapping

| Gateway outcome | Canonical `ToolResult` part |
|-----------------|-----------------------------|
| `ok` | `content` = string output, or compact JSON string; `is_error=false` |
| tool-level error (validation, execution, timeout, upstream) | `is_error=true`, `content = "<code>: <safe message>"` — the loop continues so the model can recover |
| `401 token_invalid` / `403 agent_disabled` | abort the run with `identity_disabled` (don't let the model keep trying) |
| `403 scope_denied` / `delegation_denied` / `side_effects_blocked` | `is_error=true` result, loop continues |

Tool output cap: 100 KB per result (configurable); truncated outputs end with `"[truncated: N bytes omitted]"`.

## 5. LLM providers

### 5.1 Canonical conversation model (`crates/llm`)

Provider-neutral types the loop, storage and tracing use:

```rust
pub enum Role { User, Assistant, Tool }

pub struct Message {
    pub role: Role,
    pub parts: Vec<Part>,
    /// Exact provider-native assistant message, stored for verbatim replay to the SAME provider.
    pub provider_raw: Option<ProviderRaw>,
}

pub enum Part {
    Text { text: String },
    Image { media_type: String, data_base64: String },
    ToolCall { id: String, name: String, arguments: serde_json::Value },
    ToolResult { call_id: String, name: String, content: String, is_error: bool },
    Reasoning { text: Option<String> },   // display/trace only; never re-sent from canonical form
}

pub struct ProviderRaw { pub provider: ProviderId, pub model: String, pub payload: serde_json::Value }

pub enum Stop { EndTurn, ToolUse, MaxTokens, Paused, Refusal(RefusalDetails) }

pub struct Usage { pub input_tokens: u64, pub output_tokens: u64,
                   pub cache_read_input_tokens: u64, pub cache_creation_input_tokens: u64 }
```

Rules:
- **Tool-call ids are platform-guaranteed.** If a provider doesn't supply ids, the adapter synthesizes `call_<turn>_<index>` and keeps them stable in the stored message.
- **Replay rule:** when rendering history for a provider, an assistant message whose `provider_raw.provider` equals this provider is sent **verbatim from `provider_raw.payload`** (required for Claude thinking blocks). Otherwise it is rendered from canonical `parts`.
- **A thread is pinned to one provider** (the provider of its first run). A run on that thread with an agent version using another provider → `409 thread_provider_mismatch`. (Avoids lossy cross-provider replay in MVP.)
- **Tool results**: canonical form is one `Tool`-role message with all results; adapters regroup for their wire format (Claude: one `user` message of `tool_result` blocks; Ollama: one `tool` message per result, in call order).

### 5.2 Provider trait

```rust
#[async_trait::async_trait]
pub trait LlmProvider: Send + Sync {
    fn id(&self) -> ProviderId;
    /// Models usable by agents: provider listing ∩ allowlist, with capabilities.
    async fn list_models(&self) -> Result<Vec<ModelInfo>, LlmError>;
    /// Validate that a model exists and supports what the agent needs (tools, structured output, images).
    async fn check_model(&self, model: &ModelRef, needs: ModelNeeds) -> Result<ModelInfo, LlmError>;
    /// One model call, streamed internally. Text deltas go to `deltas`; returns the full assistant message.
    async fn turn(&self, req: TurnRequest<'_>, deltas: DeltaSink, cancel: CancellationToken)
        -> Result<TurnResult, LlmError>;
    async fn health(&self) -> Result<(), LlmError>;
}

pub struct TurnResult { pub message: Message, pub stop: Stop, pub usage: Usage,
                        pub model: String, pub latency_ms: u64, pub first_token_ms: Option<u64>,
                        pub provider_request_id: Option<String> }

pub enum LlmError { Unavailable{..}, ModelNotFound{..}, ContextOverflow{..}, BadRequest{..},
                    RateLimited{retry_after: Option<Duration>}, Protocol{..}, Cancelled }
```

A `ProviderRegistry` (built at startup from config) holds enabled providers. `FakeProvider` (scripted turns) lives in `crates/llm::testing` for unit/integration tests.

### 5.3 Shared adapter requirements

- HTTP via `reqwest` with connect timeout 5 s; per-turn idle-read timeout (no bytes for `LLM_IDLE_TIMEOUT_S`, default 120 s for Ollama because model loading is slow, 60 s for Claude); overall bounded by run cancellation.
- Retries inside the adapter only for connection errors / 429 / 5xx **before any byte of the response is received**: max 2, exponential backoff with jitter, honor `retry-after`. Never retry mid-stream.
- `cancel` aborts the request immediately (drop the response stream).
- Adapters never log request bodies at info level; debug logging passes through the redaction filter.

### 5.4 Ollama adapter (`crates/llm-ollama`) — **default provider**

Target: Ollama native REST API (`OLLAMA_BASE_URL`, default `http://localhost:11434`). Verified against Ollama 0.40 at M4 — see [`docs/spikes/ollama.md`](spikes/ollama.md); only `think`/`message.thinking` remain `⚠ VERIFY` (no reasoning model was available).

1. **Endpoint**: `POST /api/chat` with `stream: true`; response is NDJSON (one JSON object per line). Accumulate `message.content`, `message.thinking` and `message.tool_calls` across chunks; the final chunk has `done: true`, `done_reason`, `prompt_eval_count`, `eval_count`, durations (ns).
2. **Request**: `{ model, messages, tools, stream: true, format?, think?, keep_alive?, options: { num_ctx, num_predict, temperature?, top_p? } }`. System prompt as the first message with `role: "system"`.
3. **`num_ctx` MUST always be sent** (agent `params.num_ctx`, default 32768). Verified: a prompt longer than `num_ctx` is **silently truncated** (no error). Before each turn the adapter estimates the prompt as (serialized messages + tools) / 3 characters; if that reaches `num_ctx`, the turn fails with `llm_context_overflow` and nothing is sent.
4. **`num_predict`** = `limits.max_output_tokens_per_turn`.
5. **Tools**: `{"type":"function","function":{"name","description","parameters": <input_schema>}}`.
6. **Tool calls**: `message.tool_calls[] = {id, function: {index, name, arguments}}`; **parallel calls arrive one per chunk**, so accumulate across chunks. `arguments` is a JSON object (a JSON string is parsed too). Ollama 0.40 supplies ids; synthesize `call_<turn>_<index>` only when missing (§5.1). Validate `name` is one of the offered tools; an unknown name or unparseable arguments becomes an `is_error` tool result telling the model the valid tool names (one repair attempt per turn; a second consecutive protocol failure → `llm_protocol_error`).
7. **Tool results**: one message per result `{ "role": "tool", "tool_call_id": <id>, "tool_name": <name>, "content": <string> }` in call order (verified).
8. **Stop mapping**: `done_reason == "stop"` with tool calls → `ToolUse`; `"stop"` without → `EndTurn`; `"length"` → `MaxTokens`; anything else → `Protocol` error. Ollama has no refusal signal.
9. **Structured output**: if `output_schema` is set, send `format: <JSON Schema>` **only on turns where no tools are offered or on the final answer turn**. Strategy: when an agent has both tools and an output schema, run the tool loop without `format`; when the model ends its turn, if the text fails schema validation, do one extra "format turn" with `format` set and tools omitted, asking for the final answer as JSON. Validate with `jsonschema`; failure → `output_invalid`.
10. **Reasoning models**: if `params.think == Some(true)`, send `think: true`; store `message.thinking` as a `Reasoning` part (traced, shown in steps) — not re-sent to the model.
11. **Model checks**: `check_model` calls `POST /api/show {model}`; requires `capabilities` to include `"tools"` when the agent has tools (and `"vision"` for image inputs) (`⚠ VERIFY` field). `list_models` = `GET /api/tags` ∩ `OLLAMA_ALLOWED_MODELS` (empty allowlist = all local models). The API never pulls models in the request path; `platformctl models pull` does that.
12. **Usage**: `input_tokens = prompt_eval_count`, `output_tokens = eval_count` (missing → 0, flagged in trace metadata). Cost = 0 unless `OLLAMA_COST_PER_MTOK_INPUT/OUTPUT` are set for internal chargeback.
13. **Errors**: connection refused/timeout → `Unavailable` (`llm_unavailable`); HTTP 404 / "model not found" → `ModelNotFound`; other 4xx → `BadRequest`; 5xx → retry rules then `Unavailable`.
14. **Auth**: Ollama has no authentication. It MUST only be reachable on an internal network (doc 07). Optional `OLLAMA_AUTH_HEADER` for deployments behind an authenticating reverse proxy.

Recommended local models (default `qwen3:8b`, Q15): pick tool-calling-capable models; small models (< 7B) are unreliable at multi-step tool use. Evaluations (doc 06) are the way to decide.

### 5.5 Anthropic adapter (`crates/llm-anthropic`) — **optional provider**

Enabled only if `ANTHROPIC_API_KEY` is set (cargo feature `anthropic`, on by default). There is **no official Anthropic Rust SDK**, so the adapter calls the Messages API over HTTP. The implementer MUST read the current Messages API, streaming and tool-use docs (cURL/HTTP reference) before coding; these rules capture current API behavior at design time:

1. **Endpoint**: `POST https://api.anthropic.com/v1/messages` with headers `x-api-key`, `anthropic-version` (pin the current version — `⚠ VERIFY`), `content-type: application/json`; `anthropic-beta` only for the beta features below.
2. **Streaming**: always `stream: true`. Parse SSE events `message_start`, `content_block_start`, `content_block_delta` (`text_delta`, `input_json_delta`, `thinking_delta`, `signature_delta`), `content_block_stop`, `message_delta` (stop reason, usage), `message_stop`, `ping`, `error`. Reassemble the complete content blocks, including thinking blocks **with their signatures**, and store the assembled message as `provider_raw.payload`.
3. **Models**: allowlist `ANTHROPIC_ALLOWED_MODELS` (default `claude-opus-5-5,claude-sonnet-5-5,claude-haiku-5-5`); default `ANTHROPIC_DEFAULT_MODEL=claude-opus-5-5`. Exact IDs, never date suffixes.
4. **Thinking**: send `thinking: {"type":"adaptive"}`. Never send `budget_tokens` or `{"type":"disabled"}` — rejected (400) on current models. Depth via `output_config: {"effort": <params.effort>}`; always send effort explicitly (Opus 5.5 defaults to `medium` when unset).
5. **No sampling params**: never send `temperature`, `top_p`, `top_k` (rejected on current models/API version). The `ModelParams::Anthropic` variant has no such fields.
6. **No forced tool choice**: `tool_choice` `any`/`tool` returns 400 on current models; omit `tool_choice` (auto).
7. **Tools**: `{name, description, input_schema, strict: true}`; schemas need `additionalProperties: false` and `required`. Set `eager_input_streaming: true`; the assembled tool input may be truncated or invalid — parse defensively and let the gateway's schema validation produce an `is_error` result.
8. **Parallel tool calls**: return **all** `tool_result` blocks for one assistant message in **one** `user` message; failed ones with `is_error: true`.
9. **Append-only history**: replay assistant messages verbatim from `provider_raw` (thinking blocks included). Never edit, reorder or strip earlier blocks — current models bind thinking blocks to the conversation.
10. **Stop reasons**: `end_turn` → `EndTurn`; `tool_use` → `ToolUse`; `max_tokens` → `MaxTokens`; `pause_turn` → `Paused` (resend the conversation as-is); `refusal` → `Refusal` with `stop_details` (category, explanation). Check `stop_reason` before reading content.
11. **Refusal fallback**: send `anthropic-beta: server-side-fallback-2026-07-01` with `"fallbacks": "default"` (`⚠ VERIFY` exact shape); record the actually-used `model` from the response.
12. **Structured output**: `output_config: {"format": {"type": "json_schema", "schema": …}}` (`⚠ VERIFY`); validate the final text with `jsonschema`.
13. **Prompt caching**: top-level `cache_control: {"type":"ephemeral"}`; keep the prefix stable (tools sorted by name, system prompt frozen per version, no timestamps/run ids in it). Record cache read/creation tokens.
14. **Errors**: 429 / 529 overloaded / 5xx → retry rules (§5.3), respecting `retry-after` and `x-should-retry`; then `llm_unavailable`. 400 → `llm_bad_request` (or `llm_context_overflow` when the error says the prompt is too long). Branch on HTTP status and the error `type` field, not message text.
15. **Usage & cost**: per-turn `input_tokens`, `output_tokens`, `cache_read_input_tokens`, `cache_creation_input_tokens`; cost from `crates/llm-anthropic/src/pricing.rs` (config-overridable) and sent to Langfuse as cost details.

### 5.6 Provider discovery API

`GET /v1/providers` lists enabled providers, health and models (doc 04 §9). Agents may only reference enabled provider/model pairs; disabling a provider later makes runs fail with `llm_unavailable` (agents are not mutated).

## 6. Tools

### 6.1 Tool definition (`crates/tools`)

```rust
pub struct ToolDefinition {
    pub name: String,                     // ^[a-z][a-z0-9_]{1,62}$ ; scope = format!("tool:{name}")
    pub description: String,              // shown to the model
    pub input_schema: serde_json::Value,  // strict-compatible JSON Schema
    pub config_schema: Option<serde_json::Value>,
    pub kind: ToolKind,                   // Builtin | Http
    pub timeout: Duration,                // default 15 s
    pub delegation: DelegationPolicy,     // { allowed, required_role }
    pub side_effects: SideEffects,        // None | Read | Write
}

#[async_trait::async_trait]
pub trait ToolExecutor: Send + Sync {
    async fn execute(&self, input: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError>;
}
```

### 6.2 Tool gateway contract

```
POST /v1/tool-calls
Authorization: Bearer <agent access token>
X-Delegated-Token: <user token>        (delegated runs only)
X-Run-Id: run_…
X-Run-Source: api | evaluation
Content-Type: application/json

{ "tool_name": "http_fetch", "tool_call_id": "call_3_0", "input": { … }, "agent_version": 3 }
```

Gateway checks, in order (first failure wins):

1. JWT valid: signature (JWKS, `RS256` only), `iss`, `aud ∋ tool-gateway`, `exp`/`nbf` → else `401 token_invalid`.
2. `principal_type == "agent"` and `azp` = `agent-<valid agt_ id>` (the agent id) → else `403 not_an_agent`.
3. Agent and identity `active` in platform DB (cached 30 s; busted via Redis `agent-status` pub/sub) → else `403 agent_disabled`.
4. Run check: `X-Run-Id` exists, belongs to the agent id derived from `azp`, status `running` → else `403 run_mismatch`.
5. Tool exists & enabled → else `404 tool_not_found`.
6. Token `scope` contains `tool:<name>` → else `403 scope_denied`.
7. Delegated (header present or run.mode=delegated): delegated token valid, `aud ∋ tool-gateway`, scope contains `tool:<name>`, tool allows delegation → else `403 delegation_denied`.
8. Evaluation runs: tool with `side_effects = Write` and the evaluation didn't set `allow_side_effects` → `403 side_effects_blocked`.
9. Input valid vs `input_schema` (`jsonschema`) → else `422 input_invalid`.
10. Resolve per-agent tool config from the run's agent version (`agent_version` must equal the run's version); execute with timeout and output cap.

Implementation notes (M3):
- Checks 3–10 use platform state only: the run's `mode`, `source` and `allow_side_effects` come from the `runs` row, never from headers (`X-Run-Source` is informational).
- Check 7 also enforces the tool's `delegation.required_role` against the delegated user's roles.
- Check 7 (M8) also requires the delegated token to be a user token (`principal_type ≠ agent`) minted by the platform's token exchange (`azp = platform-api`), on a `delegated` run started by that same user (`sub = runs.initiated_by_sub`). A delegated token on an autonomous run is denied. See doc 02 §7.4.
- Check 10: `agent_version ≠ run.agent_version` → `403 run_mismatch`; a tool not bound in the run's version → `403 scope_denied` (defence in depth; the token's scopes already come from that version).
- If the output exceeds `TOOL_OUTPUT_MAX_BYTES`, `output` becomes the truncated serialized JSON string and `truncated: true`.
- The audit row is mandatory: if it cannot be written the gateway answers `500` instead of the tool result.
- Status cache: 30 s TTL; Redis `agent-status` messages (payload = agent id, `*` = all) drop entries; the API publishes after disable, enable and archive (after the DB commit). Verified: denial within < 1 s via pub/sub, and within the TTL without it.

Response `200`: `{ "ok": true, "output": …, "duration_ms": 123, "truncated": false }` or `{ "ok": false, "error": { "code": "upstream_error", "message": "…" }, "duration_ms": … }` (tool-level failures are 200 with `ok:false`; 4xx are reserved for authZ/validation). Every call writes `tool_call_audit` (doc 05) regardless of outcome.

### 6.3 Built-in tools (MVP)

| Name | Side effects | Description | Config |
|------|--------------|-------------|--------|
| `calculator` | none | Evaluate an arithmetic expression with a restricted math parser (e.g. `meval`/`evalexpr` with an empty context — no variables, no functions beyond math) | — |
| `get_current_time` | none | Current time in a given IANA timezone (`chrono-tz`/`jiff`) | — |
| `http_fetch` | read | GET a URL, return status, content-type and text (HTML → text via `html2text`, max 100 KB) | `allowed_domains: [string]` (required, non-empty), `max_bytes` |
| `echo` | none | Returns its input; for platform tests/evals | — |

`http_fetch` SSRF controls: HTTPS only (HTTP only when `PLATFORM_ENV=dev`); hostname must match `allowed_domains`; resolve DNS ourselves and reject private/loopback/link-local/CGNAT/metadata ranges (IPv4 + IPv6, incl. IPv4-mapped IPv6) using `ipnet`; **pin the vetted IP** for the connection (reqwest `resolve()`), defeating DNS rebinding; redirects followed manually (max 3), each re-validated; no cookies/credentials; 10 s timeout.

### 6.4 Registered HTTP tools

Admins can register `kind: http` tools via `POST /v1/tools`:

```json
{
  "name": "crm_lookup_customer",
  "description": "Look up a customer by email in the CRM.",
  "input_schema": { "type": "object", "properties": { "email": { "type": "string", "format": "email" } }, "required": ["email"], "additionalProperties": false },
  "http": { "method": "POST", "url": "https://crm.internal/api/lookup", "auth": "forward_agent_token", "timeout_ms": 10000 },
  "delegation": { "allowed": true },
  "side_effects": "read"
}
```

- `http.auth`: `none` | `forward_agent_token` | `forward_delegated_token`. (Downstream must accept the token's audience; per-downstream token exchange is Phase 2.)
- Creating a tool creates the Keycloak client scope `tool:<name>`; deleting disables the tool and removes the scope once no non-retired version references it.
- URL must match `TOOL_HTTP_URL_ALLOWLIST` (prefix patterns) and pass the same SSRF checks as `http_fetch`.

## 7. Run events & streaming

Worker publishes events to Redis channel `run:{id}:events` and appends to a capped Redis Stream `run:{id}:stream` (MAXLEN ~1000, TTL 24 h) for replay. The API SSE endpoint (axum `Sse`):

1. Reads the stream from `Last-Event-ID` (or the start), then tails new entries (`XREAD BLOCK`).
2. Closes after a terminal `run.*` event is delivered. Keep-alive comment every 15 s.

Event envelope:

```json
{ "id": "1764230400123-0", "type": "tool.call.completed", "run_id": "run_…", "seq": 7, "ts": "2026-11-27T10:00:00.123Z", "data": { … } }
```

| Type | Data |
|------|------|
| `run.status` | `{status}` |
| `turn.started` | `{turn}` |
| `llm.delta` | `{turn, text}` (text deltas, only with `?include=deltas`) |
| `turn.completed` | `{turn, stop, usage, model}` |
| `tool.call.started` | `{tool_call_id, tool_name, input}` (input redacted if `tracing.content=metadata_only`) |
| `tool.call.completed` | `{tool_call_id, tool_name, ok, duration_ms, output_preview}` |
| `run.completed` | `{status:'succeeded', output, usage}` |
| `run.failed` / `run.cancelled` / `run.timed_out` | `{error}` |

## 8. Limits, cancellation, timeouts

- Checked **before** each turn and before executing tool calls: turns, cumulative tokens, tool calls, cost.
- Timeout: a task cancels the run's `CancellationToken` after the effective `timeout_seconds` → in-flight provider stream and gateway requests are dropped → `timed_out` with `error.code = timeout`. User cancels end `cancelled` with `error.code = cancelled`. Per-run overrides may tighten any limit, including below the version minimums (e.g. `timeout_seconds: 1`).
- Cancel: `POST /v1/runs/{id}/cancel` sets `runs.status=cancelling` and publishes on `run:{id}:control`; the worker's subscriber cancels the token (DB status polled every 5 s as fallback). Queued runs: job deleted, run set `cancelled` directly in one transaction.
- Shutdown: on SIGTERM the worker stops claiming, waits up to `WORKER_SHUTDOWN_GRACE_MS` (30 s), then cancels remaining runs with `worker_shutdown`.

## 9. Threads (multi-turn)

- `POST /v1/threads {agent_id}` creates a thread bound to one agent; the provider is pinned by its first run (§5.1).
- A run with `thread_id` loads previous `run_messages` of the thread in order and appends the new input. Only one non-terminal run per thread (`409 thread_busy`).
- History growth: reject runs whose replayed history would exceed the model's context (Ollama `num_ctx`; Claude `THREAD_MAX_INPUT_TOKENS`, default 400k) with `409 thread_too_long`. Compaction/summarization is Phase 2.

## 10. Quotas

- Per-agent max concurrent runs (`agents.max_concurrency`, default 10) enforced at claim time (§3).
- Per-provider concurrency semaphores in each worker (§3).
- Per-principal submission rate limit at the API: 60 runs/min (Redis counter), `429` with `Retry-After`.
