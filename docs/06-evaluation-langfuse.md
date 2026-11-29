# 06 — Evaluation & Observability with Langfuse

Target: **Langfuse v4** (self-hosted in compose, image tag `4`; Langfuse Cloud via config). *Revised at M0: the docs originally said v3; the upstream compose file now ships v4.* There is no official Langfuse Rust SDK: traces are sent as **OTLP/HTTP JSON** to Langfuse's **OTLP endpoint** by a small in-house batch exporter (*revised at M5*, was the Rust OpenTelemetry SDK — see [`docs/spikes/langfuse.md`](spikes/langfuse.md)), and scores/datasets use Langfuse's **public REST API** (ADR-010). Endpoint, auth and attribute mapping were verified at M5 against Langfuse 4.88.

## 1. What Langfuse is used for (and not)

| Used for | Not used for (MVP) |
|----------|--------------------|
| Traces of every run (turns, tool calls, identity metadata) | Source of truth for agent config / prompts (Postgres is — ADR-005) |
| Cost & latency analytics per agent / version / model | Run status (Postgres is) |
| Scores: automatic, human feedback, LLM-as-judge, dataset scorers | Auth decisions |
| Datasets & dataset runs (experiments) for version comparison | |
| Optional: Langfuse-managed LLM evaluators configured in its UI | |

Langfuse outages MUST NOT fail or slow runs: tracing is async/batched; scores go through the Postgres outbox (doc 05).

## 2. Setup

- One Langfuse **project** per environment (`agent-platform-dev`, `-staging`, `-prod`). Keys: `LANGFUSE_PUBLIC_KEY`, `LANGFUSE_SECRET_KEY`, `LANGFUSE_BASE_URL`.
- Compose bootstraps an org, project and API keys headlessly via `LANGFUSE_INIT_*` env vars (verified at M0: `LANGFUSE_INIT_ORG_ID`, `_ORG_NAME`, `_PROJECT_ID`, `_PROJECT_NAME`, `_PROJECT_PUBLIC_KEY`, `_PROJECT_SECRET_KEY`, `_USER_EMAIL`, `_USER_NAME`, `_USER_PASSWORD`; values must not be double-quoted in compose).
- Langfuse UI SSO via Keycloak client `langfuse` (`AUTH_KEYCLOAK_CLIENT_ID`, `AUTH_KEYCLOAK_CLIENT_SECRET`, `AUTH_KEYCLOAK_ISSUER`; `⚠ VERIFY`). Password login disabled outside dev.
- `platformctl langfuse bootstrap` (idempotent, run on deploy):
  - create **score configs** (§4) so score names/types are enforced;
  - register **model definitions**: Claude model IDs with prices (so Langfuse cost matches our pricing table) and Ollama model names with zero (or chargeback) prices, so Langfuse doesn't guess;
  - create the `platform-smoke` dataset used by CI.

## 3. Trace model

### 3.1 Mapping

| Platform concept | Langfuse concept | Fields |
|------------------|------------------|--------|
| Run | **Trace** | `id` = deterministic 32-hex from run id (the run id's UUIDv7 as 32 hex, stored on `runs.langfuse_trace_id`; *revised at M5*), `name` = `agent:<slug>`, `userId` = `initiated_by.sub`, `sessionId` = `thread_id ?? run_id`, `release` = platform git SHA, `version` = `v<agent_version>`, `environment` = `PLATFORM_ENV`, `tags` = `["agent:<slug>", "v<version>", "mode:<mode>", "source:<source>", ...run.tags]`, `input` = run input, `output` = run output |
| Trace metadata | metadata | `run_id`, `agent_id`, `agent_version`, `agent_client_id`, `agent_owner`, `provider`, `model`, `model_params`, `config_hash`, `delegated_user_sub?`, `evaluation_id?`, `dataset_item_id?` |
| Whole run | root observation type **agent** (fallback: span) `run` | status, limits, final usage |
| Identity acquisition | **event** `identity.token_acquired` | `{client_id, scopes_granted, expires_in}` — never the token |
| LLM turn | **generation** `llm.turn.<n>` | `model` (model actually used, from the provider response), `modelParameters` (provider params: `num_ctx`/`temperature` for Ollama, `effort` for Claude; plus `max_tokens`), `input` (messages *new this turn* + reference to system prompt hash, to avoid quadratic trace size), `output` (canonical parts; reasoning text included only when `tracing.content=full`), `usageDetails` `{input, output, cache_read_input_tokens, cache_creation_input_tokens}`, `costDetails` (0 for Ollama unless chargeback configured), `metadata` `{provider, stop, turn, first_token_ms}` — `completionStartTime` is **not mapped** by Langfuse 4.88 (spike #5), so first-token latency is metadata |
| Tool call | **tool** observation (fallback: span) `tool.<name>` | `input`, `output` (the step's 2 000-character preview; capped 10 KB in the facade), `level` = `ERROR` on failure + `statusMessage`, `metadata` `{tool_call_id, gateway_duration_ms, decision}` |
| Run failure | trace/root `level=ERROR`, `statusMessage=<error code>` | |

### 3.2 Implementation

```
crates/observability/src/
  langfuse_otel.rs   // dedicated TracerProvider: BatchSpanProcessor → OTLP/HTTP (protobuf) exporter → Langfuse
  run_trace.rs       // RunTrace facade: start_run_trace(run, version) → generation(), tool(), event(), end()
  attributes.rs      // the ONE place that maps our fields to Langfuse OTel attribute names
  redact.rs          // redaction applied to every input/output before export
  langfuse_api.rs    // thin REST client: scores, score configs, datasets, dataset items, dataset run items, models
  outbox.rs          // enqueue_score() → outbox; drainer calls langfuse_api
```

- **OTLP export** (endpoint and auth verified against Langfuse docs at M0 and exercised by `platformctl langfuse check`; attribute mapping still `⚠ VERIFY` at M5): endpoint `${LANGFUSE_BASE_URL}/api/public/otel/v1/traces`, HTTP/protobuf or HTTP/JSON (no gRPC), `Authorization: Basic base64(public_key:secret_key)` **and** header `x-langfuse-ingestion-version: 4`. **Note (M0):** self-hosted v4 runs in *events_only* mode, where the legacy trace/observation read endpoints are disabled; read traces back via `GET /api/public/v2/observations?traceId=…` and re-verify every other read endpoint this doc uses at M5/M6 (doc 10 §3). Langfuse maps OTel attributes to its model — e.g. `langfuse.observation.type` (`generation`/`tool`/`agent`/`event`), `langfuse.trace.name`, `langfuse.user.id`, `langfuse.session.id`, `langfuse.trace.tags`, `langfuse.trace.metadata.*`, `langfuse.observation.input` / `.output`, `langfuse.observation.model.name`, `langfuse.observation.usage_details`, `langfuse.observation.cost_details`, plus `gen_ai.*` semantic-convention attributes. Keep all names in `attributes.rs` and cover them with a test that asserts the exported span attributes.
- **Dedicated pipeline**: the Langfuse exporter is separate from the app's infra tracing (`tracing` logs), so HTTP/SQL spans never reach Langfuse.
- **Trace-level attributes on every span**: Langfuse 4.88 maps `userId`, `sessionId`, tags, version, release, environment and trace metadata per span (spike #9), so the facade repeats them on every observation.
- **Implemented (M5)**: `crates/observability` = `attributes.rs`, `redact.rs`, `export.rs` (OTLP/JSON encoding, `LangfuseExporter` with a bounded drop-oldest queue and background batching, `InMemorySink`, `NoopSink`), `run_trace.rs` (`RunTrace`). `langfuse_api.rs` and `outbox.rs` arrive with M6.
- **Deterministic trace id**: the OTLP `traceId` we send *is* the Langfuse trace id (verified, spike #2).
- **REST**: `langfuse_api.rs` hand-writes only the endpoints used (`POST /api/public/scores`, score configs, datasets, dataset items, dataset run items, models), with Basic auth. Optionally generate types from Langfuse's published OpenAPI spec.
- The worker MUST use the `RunTrace` facade only — no direct OTel/Langfuse calls scattered through the loop (testable with an in-memory exporter).
- Export is batched in the background; `force_flush()` + `shutdown()` on graceful shutdown.
- `tracing.content = metadata_only` → inputs/outputs replaced with `{redacted: true, bytes: n, sha256}`.

### 3.3 Redaction (always on)

Before export, recursively scrub: values of keys matching `/authorization|token|secret|password|api[_-]?key|cookie/i`; strings matching JWT pattern (`eyJ…\.…\.…`), `sk-ant-…`, generic high-entropy bearer patterns; `X-Delegated-Token`. Unit-tested with fixtures.

## 4. Scores

All score names are registered as Langfuse score configs at bootstrap.

### 4.1 Automatic (every run, worker `scoring` queue, on terminal status)

| Name | Data type | Value |
|------|-----------|-------|
| `run_success` | BOOLEAN | status == succeeded |
| `terminal_status` | CATEGORICAL | succeeded/failed/timed_out/cancelled |
| `error_code` | CATEGORICAL | error code or `none` |
| `tool_error_rate` | NUMERIC 0..1 | failed tool calls / tool calls (omitted if 0 calls) |
| `turns` | NUMERIC | number of LLM turns |
| `limit_hit` | CATEGORICAL | `none` / `turns` / `tokens` / `tool_calls` / `cost` / `timeout` |
| `output_schema_valid` | BOOLEAN | only when `output_schema` set |

(Latency, tokens and cost are native trace metrics in Langfuse; not duplicated as scores.)

### 4.2 Human feedback (API)

`POST /v1/runs/{id}/feedback` → local `feedback` row → outbox → Langfuse score (id = the feedback id) with `comment` and `metadata {author_sub, feedback_id}`. Verified at M6: scores posted through the public API are stored with `source = API` without sending the field (spike #12–14).

| Name | Data type | Values |
|------|-----------|--------|
| `user_feedback` | NUMERIC | `1` (👍) / `-1` (👎) |
| `user_rating` | NUMERIC | 1..5 |
| `user_correction` | CATEGORICAL | `correct` / `partially_correct` / `incorrect` |

Langfuse **annotation queues** (UI) can additionally be used by reviewers; those scores live only in Langfuse.

### 4.3 LLM-as-judge (online sampling + evaluations)

Two complementary options:

1. **Platform judges (default, versioned in code)** — `crates/eval/src/judges/*`. Executed by the worker:
   - online: for production runs with `random() < tracing.judge_sample_rate` and judges listed in `config.judges`;
   - offline: inside evaluations.
2. **Langfuse-managed evaluators** — configured in the Langfuse UI against trace filters (e.g. tag `agent:web-summariser`). Allowed and encouraged for ad-hoc exploration; not required by the platform.

Platform judge contract:

```rust
pub trait Judge: Send + Sync {
    fn id(&self) -> &str;                    // "llm_judge:correctness"
    fn score_name(&self) -> &str;            // "correctness"
    fn data_type(&self) -> ScoreDataType;    // Numeric | Categorical | Boolean
    fn needs_expected_output(&self) -> bool;
    fn rubric_version(&self) -> &str;        // bump when the prompt changes; recorded in score metadata
    fn build_prompt(&self, ctx: &JudgeContext) -> String;   // input, output, expected?, tool trace?
}
```

Judge execution:
- Runs through the same `LlmProvider` registry as agents: `JUDGE_PROVIDER` (default `ollama`) and `JUDGE_MODEL` (default: that provider's default model). When Claude is available, `JUDGE_PROVIDER=anthropic`, `JUDGE_MODEL=claude-sonnet-5-5` (or `claude-opus-5-5`) gives markedly more reliable judging (Q7).
- Requests a JSON verdict `{score, reasoning}` using the provider's structured output (Ollama `format` schema; Claude `output_config.format`), validated with `jsonschema`; one retry on invalid JSON, then the score is recorded as missing with an error comment (never a guessed value).
- Small local judges are noisy: before trusting a judge on a dataset, compare it with ~30 human-labelled items (`user_correction` scores) and record agreement in the runbook.
- Judge calls are themselves traced (separate trace, name `judge:<id>`, tag `judge`, linked via `metadata.target_trace_id`) so judge cost is visible and doesn't pollute agent cost.
- The resulting score attached to the **agent run's trace** with `comment = reasoning` and `metadata {judge_id, rubric_version, judge_provider, judge_model, judge_trace_id}`.

MVP rubrics:

| Judge | Needs expected | Scale |
|-------|----------------|-------|
| `correctness` | yes | 0..1 (0, 0.5, 1) vs expected output |
| `helpfulness` | no | 1..5 normalized to 0..1 |
| `groundedness` | no | 0..1 — claims supported by tool outputs in the trace |
| `instruction_following` | no | 0..1 — follows the agent system prompt |

### 4.4 Deterministic scorers (`crates/eval/src/scorers/*`)

| Id | Score name | Params |
|----|-----------|--------|
| `exact_match` | `exact_match` (BOOLEAN) | `normalize` (trim, lowercase, collapse whitespace) |
| `contains` | `contains` (BOOLEAN) | `substrings[]`, `mode: all\|any` |
| `regex` | `regex_match` (BOOLEAN) | `pattern` |
| `json_schema` | `json_schema_valid` (BOOLEAN) | `schema` |
| `json_field_match` | `json_field_match` (NUMERIC fraction) | `fields[]` compared with expected JSON |
| `tool_called` | `tool_called:<name>` (BOOLEAN) | `tool_name`, `min_times` |
| `tool_not_called` | `tool_not_called:<name>` (BOOLEAN) | `tool_name` (safety checks) |
| `max_turns` | `within_turns` (BOOLEAN) | `max` |

Scorer interface:

```rust
#[async_trait::async_trait]
pub trait Scorer: Send + Sync {
    fn id(&self) -> &str;
    fn params_schema(&self) -> serde_json::Value;          // JSON Schema (schemars) for params validation
    async fn score(&self, ctx: &ScoreContext, params: &serde_json::Value)
        -> Result<Vec<ScoreResult>, ScoreError>;           // may emit multiple scores
}
pub struct ScoreContext { pub run: Run, pub steps: Vec<RunStep>,
                          pub expected_output: Option<serde_json::Value>, pub dataset_item_id: Option<String> }
pub struct ScoreResult { pub name: String, pub value: ScoreValue /* Numeric(f64) | Categorical(String) | Boolean(bool) */,
                         pub comment: Option<String>, pub metadata: serde_json::Value }
```

## 5. Datasets & evaluations (experiments)

### 5.1 Datasets

- Stored in Langfuse (`POST /v1/datasets` proxies Langfuse's create-dataset endpoint; items via its create-dataset-item endpoint). Item `input` = `RunInput`; `expectedOutput` = string or JSON; `metadata` free-form (e.g. `{category: "billing"}`).
- `POST /v1/datasets/{name}/items/from-run` copies a production run's input (and optionally the corrected expected output) — the main loop for growing regression sets from real traffic; `sourceTraceId` set to the run's trace (verified at M6, spike #15).

### 5.2 Evaluation job

```mermaid
sequenceDiagram
  autonumber
  participant API
  participant EQ as evaluations queue
  participant W as worker (evaluation)
  participant LF as Langfuse
  participant RQ as runs queue
  API->>EQ: enqueue evl_x
  W->>LF: fetch dataset items (paginated)
  W->>W: insert evaluation_items (item × repetition), status=running
  loop concurrency-limited (evaluation.concurrency)
    W->>RQ: create run (source=evaluation, evaluation_id, tags=[eval:evl_x])
    Note over W,RQ: run executes exactly like production (same identity, gateway, tracing)
    W->>W: on run terminal: execute scorers (+ automatic scores)
    W->>LF: dataset run item: link trace ↔ item under run name "evl_x · <agent-slug> v<n>"
    W->>LF: scores (via outbox)
  end
  W->>W: aggregate (mean/p50/count/distribution) per score → evaluations.aggregates
  W->>W: evaluate thresholds → passed
```

- Dataset run name: `evl_<id> · <agent-slug> v<version>`; dataset run metadata: `{evaluation_id, agent_id, agent_version, config_hash, scorers}`. Comparing versions = comparing dataset runs in the Langfuse UI, or `GET /v1/evaluations/compare`.
- Evaluation runs use the agent's real identity and tools. **Write-side-effect tools** (`side_effects: write`) are blocked in evaluation runs unless the evaluation request sets `allow_side_effects: true` (admin only) — the gateway receives `X-Run-Source: evaluation` and rejects with `side_effects_blocked`, giving the model an `is_error` result.
- Item failures (run failed) still get automatic scores; aggregates count them (a failed run scores 0 on judge/match scorers; documented so averages aren't silently inflated).
- Repetitions >1 enable variance estimates (`aggregates[*].stddev`).

### 5.3 Publish gate (optional)

`POST …/versions/{n}/publish {require_evaluation_id}` succeeds only if that evaluation is for this agent+version, `succeeded`, and `passed == true`. Lets CI enforce "no publish without passing eval".

**Implementation notes (M6):** see doc 10 §3 (M6). Briefly:
- Every score is delivered through `platform.outbox` with a deterministic id (`<run_id>-<name>`), so retries upsert.
- Langfuse score and dataset-run *reads* are disabled in events_only mode. The API serves scores and comparisons from our DB (`evaluation_items.scores`).
- `Scorer` is synchronous. Judges run through `platform_eval::judges::JudgeRunner`.
- A judge that returns an invalid verdict twice yields a *missing* score (`null`, counted in `aggregates.<name>.missing`).
- Operations, dashboards and judge calibration: [`runbooks/langfuse.md`](runbooks/langfuse.md).

## 6. Dashboards (Langfuse)

Document in `docs/runbooks/langfuse.md` (M6) the saved views:
- Per agent: runs/day, success rate (`run_success`), p50/p95 latency, cost/run, `tool_error_rate`, mean judge scores — filtered by tag `agent:<slug>`, grouped by `version`.
- Per provider/model: tokens, latency and time-to-first-token (Ollama vs Claude), cost, cache hit ratio (Claude: cache_read / input).
- Provider comparison: the same agent's Ollama and Claude versions side by side via dataset runs (doc 06 §5).
- Failures: traces with `level=ERROR` grouped by `error_code` score.

## 7. Config & failure behavior

| Env | Default | Meaning |
|-----|---------|---------|
| `LANGFUSE_ENABLED` | `true` | Off → no-op trace facade (tests) |
| `LANGFUSE_BASE_URL` | `http://langfuse-web:3000` | |
| `LANGFUSE_PUBLIC_KEY` / `LANGFUSE_SECRET_KEY` | — | |
| `LANGFUSE_UI_URL` | `http://localhost:3000` | for building trace URLs in API responses |
| `LANGFUSE_PROJECT_ID` | `agent-platform-dev` | trace URL = `{UI}/project/{id}/traces/{trace_id}`; unset → `trace.url` is null |
| `PLATFORM_RELEASE` | crate version | `langfuse.release` on traces (set to the git SHA in CI builds) |
| `LANGFUSE_EXPORT_BATCH_SIZE` / `LANGFUSE_EXPORT_INTERVAL_MS` | 256 / 5000 | OTel batch span processor |
| `JUDGE_PROVIDER` | `ollama` | `ollama` or `anthropic` |
| `JUDGE_MODEL` | provider default | e.g. `qwen3:8b`, `claude-sonnet-5-5` |
| `OUTBOX_MAX_ATTEMPTS` | 20 | then dead-letter + alert log |

- Exporter queue full → drop oldest spans, increment `langfuse_spans_dropped_total` metric, warn log (rate-limited).
- Score delivery failure → outbox retry with backoff (1 s → 10 min cap).
- Dataset API unavailable during evaluation → evaluation `failed` with `langfuse_unavailable` (it can't proceed without items).
