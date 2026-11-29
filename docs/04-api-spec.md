# 04 — API Specification

The OpenAPI 3.1 document is **generated** from the Rust DTOs and handlers (`utoipa`, `#[derive(ToSchema)]` / `#[utoipa::path]`) and served at `GET /openapi.json`, with Swagger UI at `/docs`. This document is the human contract that the generated spec must match.

> **Status (M9):** OpenAPI generation is **not implemented yet**: `/openapi.json` and `/docs` return 404 and the DTOs don't derive `ToSchema`. Until it lands, this document plus the [User Guide](guide/README.md) are the contract. Tracked in doc 10 §3 (M9).

## 1. Conventions

- Base path: `/v1`. JSON only (`application/json; charset=utf-8`), except SSE (`text/event-stream`).
- Field naming: `snake_case` in JSON.
- IDs: prefixed TypeIDs — `agt_` agent, `run_` run, `thr_` thread, `tool_` tool, `evl_` evaluation, `stp_` step.
- Timestamps: ISO-8601 UTC strings.
- Auth: `Authorization: Bearer <access token>` issued by Keycloak realm `agents` with `aud ∋ platform-api`. Missing/invalid → `401`.

### 1.1 Pagination

Cursor-based on list endpoints: `?limit=1..100 (default 25)&cursor=<opaque>`. Response:

```json
{ "data": [ … ], "next_cursor": "eyJ…" | null }
```

Ordering: newest first (by id, UUIDv7 time-ordered) unless documented.

### 1.2 Idempotency

`POST /v1/agents`, `POST /v1/runs`, `POST /v1/evaluations` accept `Idempotency-Key` (≤ 255 chars). Same key + same principal + same body hash within 24 h → original response replayed (status + body). Same key, different body → `409 idempotency_conflict`.

### 1.3 Concurrency control

Mutable resources return `etag` (`W/"<version>"`). `PATCH` accepts `If-Match`; mismatch → `412 precondition_failed`.

## 2. Errors

### 2.1 Format (RFC 9457)

```json
{
  "type": "https://agent-platform.dev/errors/scope_denied",
  "title": "Forbidden",
  "status": 403,
  "code": "scope_denied",
  "detail": "Agent lacks scope tool:http_fetch",
  "instance": "/v1/runs/run_01jd…",
  "request_id": "req_01jd…",
  "errors": [ { "path": "config.tools[0].name", "message": "Unknown tool" } ]
}
```

### 2.2 Status usage

`400` malformed · `401` unauthenticated · `403` forbidden · `404` not found (also used when the principal may not know the resource exists) · `409` conflict/state · `412` etag · `422` validation · `429` rate limit · `502` upstream (Keycloak/Langfuse/LLM provider) failure · `503` not ready.

### 2.3 Error codes (stable)

`validation_failed`, `unauthenticated`, `forbidden`, `not_found`, `idempotency_conflict`, `precondition_failed`, `rate_limited`, `agent_not_runnable`, `version_not_runnable`, `identity_disabled`, `identity_provisioning_failed`, `identity_drifted`, `tool_not_found`, `tool_in_use`, `provider_unavailable`, `model_not_available`, `thread_busy`, `thread_too_long`, `thread_provider_mismatch`, `run_not_cancellable`, `delegation_not_allowed`, `dataset_not_found`, `langfuse_unavailable`, `keycloak_unavailable`, `not_ready` (503 from `/readyz`), `internal_error`.

Tool gateway codes (doc 03 §6.2): `token_invalid` (401), `not_an_agent`, `agent_disabled`, `run_mismatch`, `scope_denied`, `delegation_denied`, `side_effects_blocked` (403), `tool_not_found` (404), `input_invalid` (422).

## 3. Schemas (shared)

Shapes below use a compact TypeScript-like notation for readability; they are implemented as `serde` structs in `crates/core::dto`.

```ts
Agent = {
  id: string; name: string; slug: string; description: string | null;
  status: 'provisioning' | 'active' | 'provisioning_failed' | 'archived';
  owner: { sub: string; username: string | null };
  published_version: number | null; latest_version: number;
  max_concurrency: number;
  identity: AgentIdentitySummary;
  created_at: string; updated_at: string; etag: string;
}

AgentIdentitySummary = {
  client_id: string;                       // "agent-agt_…"
  status: 'active' | 'disabled' | 'drifted' | 'provisioning_failed';
  allowed_scopes: string[];                // Keycloak ceiling
  credential_type: 'client_secret' | 'private_key_jwt';
  credential_rotated_at: string;
}

AgentVersion = {
  agent_id: string; version: number;
  status: 'draft' | 'published' | 'superseded' | 'retired';
  config: AgentConfig;                     // doc 03 §1
  config_hash: string;                     // sha256 of canonical JSON
  created_by: string; created_at: string; published_at: string | null;
  notes: string | null;
}

Tool = {
  id: string; name: string; description: string; kind: 'builtin' | 'http';
  scope: string;                           // "tool:<name>"
  input_schema: object; config_schema: object | null;
  side_effects: 'none' | 'read' | 'write';
  delegation: { allowed: boolean; required_role: string | null };
  http?: { method: string; url: string; auth: string; timeout_ms: number };
  enabled: boolean; created_at: string;
}

RunInput =
  | { type: 'text'; text: string }
  | { type: 'messages'; messages: Array<{ role: 'user'; content: string | InputPart[] }> }
InputPart = { type: 'text'; text: string } | { type: 'image'; media_type: string; data_base64: string }  // image needs a vision-capable model

Provider = {
  id: 'ollama' | 'anthropic'; enabled: boolean; is_default: boolean;
  health: 'ok' | 'unreachable'; default_model: string;
  models: Array<{ name: string; capabilities: Array<'tools' | 'vision' | 'structured_output' | 'reasoning'>;
                  context_window: number | null; local: boolean }>;
}

Run = {
  id: string; agent_id: string; agent_version: number; thread_id: string | null;
  provider: 'ollama' | 'anthropic'; model: string;          // copied from the version at submission
  mode: 'autonomous' | 'delegated';
  source: 'api' | 'evaluation';
  status: 'queued' | 'running' | 'cancelling' | 'succeeded' | 'failed' | 'cancelled' | 'timed_out';
  initiated_by: { type: 'user' | 'service'; sub: string; username: string | null };
  input: RunInput;
  output: { text: string; structured: unknown | null } | null;
  error: { code: string; message: string; retryable: boolean } | null;
  usage: { turns: number; tool_calls: number; input_tokens: number; output_tokens: number;
           cache_read_input_tokens: number; cache_creation_input_tokens: number; cost_usd: number };
  timings: { queued_at: string; started_at: string | null; finished_at: string | null; duration_ms: number | null };
  trace: { langfuse_trace_id: string; url: string | null };
  metadata: Record<string, string>; tags: string[];
  created_at: string;
}

RunStep = {
  id: string; run_id: string; seq: number; type: 'llm_turn' | 'tool_call';
  status: 'succeeded' | 'failed';
  started_at: string; finished_at: string; duration_ms: number;
  llm?: { turn: number; model: string; stop_reason: string; usage: Usage };
  tool?: { tool_call_id: string; tool_name: string; input: unknown; ok: boolean; output_preview: string; error: object | null };
}
```

## 4. Agents

| Method & path | Description | Success |
|---------------|-------------|---------|
| `POST /v1/agents` | Create agent + version 1 (draft) + Keycloak identity. Body: `{name, description?, config: AgentConfig, publish?: boolean, max_concurrency?}` | `201 Agent` |
| `GET /v1/agents` | List. Filters: `status`, `owner=me`, `q` (name prefix) | `200 Page<Agent>` |
| `GET /v1/agents/{agent_id}` | Get | `200 Agent` |
| `PATCH /v1/agents/{agent_id}` | Update `name`, `description`, `max_concurrency` (`If-Match`) | `200 Agent` |
| `DELETE /v1/agents/{agent_id}` | Archive: cancel queued runs, disable identity | `202 Agent` |

`slug` derives from name (unique, kebab-case); `name` unique per owner.

### 4.1 Versions

| Method & path | Description | Success |
|---------------|-------------|---------|
| `POST /v1/agents/{agent_id}/versions` | Create draft `{config, notes?}`; syncs identity ceiling | `201 AgentVersion` |
| `GET /v1/agents/{agent_id}/versions` | List | `200 Page<AgentVersion>` |
| `GET /v1/agents/{agent_id}/versions/{version}` | Get | `200 AgentVersion` |
| `POST /v1/agents/{agent_id}/versions/{version}/publish` | Publish (previous → superseded). Optional `{require_evaluation_id}`: publish only if that evaluation (of this version) passed its thresholds | `200 AgentVersion` |
| `POST /v1/agents/{agent_id}/versions/{version}/retire` | Retire; syncs ceiling. Cannot retire the published version (`409 precondition_failed`) | `200 AgentVersion` |

### 4.2 Identity

| Method & path | Description | Success |
|---------------|-------------|---------|
| `GET /v1/agents/{agent_id}/identity` | Identity detail: summary + `keycloak_client_uuid`, `last_token_issued_at` (from worker), `drift` info | `200` |
| `POST /v1/agents/{agent_id}/identity/rotate-credentials` | Regenerate secret in Keycloak, store encrypted | `200 AgentIdentitySummary` |
| `POST /v1/agents/{agent_id}/identity/disable` | Disable (kill switch). Body `{reason}` | `200` |
| `POST /v1/agents/{agent_id}/identity/enable` | Re-enable | `200` |
| `POST /v1/agents/{agent_id}/identity/reprovision` | Retry provisioning for `provisioning_failed` / `drifted` identities (others → `409 precondition_failed`). Deletes any leftover `agent-<id>` client (guarded), then provisions with the current ceiling | `200 AgentIdentity` |
| `POST /v1/agents/{agent_id}/identity/token-preview` | **Admin/owner debug**: acquire a token for `{version}` (default: published, else latest) and return **decoded claims only** (never the token) | `200 {version, claims}`; `409 identity_disabled`; `409 identity_drifted` if Keycloak refuses the scopes |

## 5. Tools

| Method & path | Description | Role | Success |
|---------------|-------------|------|---------|
| `GET /v1/tools` | List (`enabled`, `kind` filters) | viewer | `200 Page<Tool>` |
| `GET /v1/tools/{name}` | Get | viewer | `200 Tool` |
| `POST /v1/tools` | Register HTTP tool; creates Keycloak scope `tool:<name>`. `input_schema` must be a valid closed object schema (`type: object`, `additionalProperties: false`); `http.url` must match `TOOL_HTTP_URL_ALLOWLIST` and pass SSRF vetting (DNS resolved; private/metadata addresses rejected); `http.method` ∈ GET/POST/PUT/PATCH/DELETE; `timeout_ms` 100..=60000. Name taken → `409` | admin | `201 Tool` |
| `PATCH /v1/tools/{name}` | Update description, http config, enabled. Built-ins accept only `enabled`. `input_schema` changes apply immediately (logged warning: affects running agents; schema revisions are Phase 2) | admin | `200 Tool` |
| `DELETE /v1/tools/{name}` | Disable; `409 tool_in_use` if referenced by non-retired versions unless `?force=true` | admin | `204` |

## 6. Runs

| Method & path | Description | Success |
|---------------|-------------|---------|
| `POST /v1/runs` | Start run (body below) | `202 Run` (or `200 Run` if `wait` and terminal) |
| `GET /v1/runs` | List. Filters: `agent_id`, `status`, `source`, `initiated_by=me`, `thread_id`, `created_after`, `created_before`, `tag` | `200 Page<Run>` |
| `GET /v1/runs/{run_id}` | Get | `200 Run` |
| `GET /v1/runs/{run_id}/steps` | Steps in order (`seq` asc) | `200 Page<RunStep>` |
| `GET /v1/runs/{run_id}/messages` | Raw conversation (content blocks) — owner/admin only | `200 {messages}` |
| `GET /v1/runs/{run_id}/events` | SSE stream (doc 03 §7). Supports `Last-Event-ID`, `?include=deltas` | `200 text/event-stream` |
| `POST /v1/runs/{run_id}/cancel` | Cancel (`409 run_not_cancellable` if terminal) | `202 Run` |
| `POST /v1/runs/{run_id}/feedback` | Human feedback → Langfuse score (doc 06 §4.2) | `201 Feedback` |

`POST /v1/runs` body:

```json
{
  "agent_id": "agt_01jd…",
  "agent_version": 3,                 // optional; default published
  "input": { "type": "text", "text": "Summarise https://example.com/pricing" },
  "thread_id": "thr_…",               // optional
  "mode": "autonomous",               // or "delegated" (M8)
  "wait_seconds": 0,                  // 0..60: long-poll for completion
  "limits": { "timeout_seconds": 120 }, // optional overrides — may only TIGHTEN version limits
  "metadata": { "ticket": "SUP-123" },  // ≤ 20 keys, string values ≤ 256 chars
  "tags": ["smoke"]
}
```

Implementation notes (M4): `wait_seconds` polls every 250 ms and returns `200` if the run finished, else `202`; the per-principal rate limit (`RATE_LIMIT_RUNS_PER_MIN`, Redis fixed window) **fails open** if Redis is down; idempotent replays return the stored `Run`. `GET …/steps` hides tool `input`/`output_preview` and `GET …/messages` is refused for callers who may only read metadata. Implementation notes (M6): `POST …/feedback` returns `201 Feedback` (`{id fb_…, run_id, name, value, comment, author_sub, created_at}`); invalid name/value → `422`. Evaluations: `initiated_by.type` of evaluation runs is `evaluation` (the creator's `sub`); `allow_side_effects` needs platform-admin (`403` otherwise); unknown threshold score names → `422`; dataset missing → `404 dataset_not_found`; Langfuse down → `502 langfuse_unavailable`. `GET /v1/scorers` → `{data: [...]}` incl. the `llm_judge` rubrics; `compare` returns `{a, b, aggregate_deltas, items[{dataset_item_id, scores{name:{a,b,delta}}}]}` (deltas are `b − a`, repetitions averaged). Publish gate failures → `409 precondition_failed`. Dataset list/items pages are Langfuse's (`page`, `limit` ≤ 100, `total_pages`).

Rejections: agent not `active` or identity not `active` → `409 agent_not_runnable`/`identity_disabled`; version retired or draft for non-developer → `409 version_not_runnable`; delegated on tools that disallow delegation → `422 delegation_not_allowed`; version's provider not enabled → `409 provider_unavailable`; thread pinned to a different provider → `409 thread_provider_mismatch`.

Implementation notes (M8, doc 02 §7.4): `mode` is `autonomous` (default) or `delegated`; anything else → `422 validation_failed`. Delegated runs need a **user** token with `agent-operator`+ (services and agents → `422 delegation_not_allowed`), every tool of the version must allow delegation (`422 delegation_not_allowed`), and the platform must have `KEYCLOAK_PLATFORM_API_CLIENT_SECRET`. Keycloak rejecting the caller's token for exchange (logged out, disabled) → `401 unauthenticated`; Keycloak refusing the scopes → `422 delegation_not_allowed`; exchange misconfigured or Keycloak down → `502 keycloak_unavailable`; the sealed token cannot be stored in Redis → `500 internal_error` (no run is created). `limits.timeout_seconds` is clamped to the delegated token's lifetime minus 30 s. Tools whose `delegation.required_role` the user lacks are not delegated; their calls return `delegation_denied` tool errors. `GET /v1/me` `permissions` includes `delegate_tool` for users with `agent-operator`+.

`POST /v1/agents` and `POST …/versions` additionally return `422 provider_unavailable` or `422 model_not_available` (model missing locally, not allowlisted, or lacks tool/vision capability) — see doc 03 §1.

Feedback body: `{ "name": "user_feedback", "value": 1 | -1 | number | string, "comment"?: string }` — `name` must be a configured human score (doc 06 §4.2).

## 7. Threads

| Method & path | Description | Success |
|---------------|-------------|---------|
| `POST /v1/threads` | `{agent_id, metadata?}` | `201 Thread` |
| `GET /v1/threads/{thread_id}` | Get (incl. `run_count`, `last_run_id`) | `200` |
| `GET /v1/threads/{thread_id}/messages` | Conversation across runs | `200` |
| `DELETE /v1/threads/{thread_id}` | Soft-delete (no new runs) | `204` |

## 8. Evaluation

| Method & path | Description | Success |
|---------------|-------------|---------|
| `GET /v1/scorers` | Available scorers (id, type, score name, data type, params schema) | `200` |
| `POST /v1/datasets` | Create Langfuse dataset `{name, description?, metadata?}` | `201 Dataset` |
| `GET /v1/datasets` | List (proxied from Langfuse) | `200` |
| `GET /v1/datasets/{name}` | Get with item count | `200` |
| `POST /v1/datasets/{name}/items` | Add items (batch ≤ 500): `[{input: RunInput, expected_output?: unknown, metadata?}]` | `201` |
| `GET /v1/datasets/{name}/items` | List items | `200` |
| `POST /v1/datasets/{name}/items/from-run` | `{run_id, expected_output?}` — promote a production run into a dataset item | `201` |
| `POST /v1/evaluations` | Start evaluation (body below) | `202 Evaluation` |
| `GET /v1/evaluations` | List (`agent_id`, `status`) | `200` |
| `GET /v1/evaluations/{evaluation_id}` | Status, progress, aggregates, threshold results, Langfuse URL | `200 Evaluation` |
| `GET /v1/evaluations/{evaluation_id}/items` | Per item: dataset item id, run id, scores | `200` |
| `POST /v1/evaluations/{evaluation_id}/cancel` | Cancel remaining items | `202` |
| `GET /v1/evaluations/compare?ids=evl_a,evl_b` | Side-by-side aggregates and per-item deltas (same dataset required) | `200` |

`POST /v1/evaluations` body:

```json
{
  "agent_id": "agt_…",
  "agent_version": 4,
  "dataset_name": "support-faq-v1",
  "scorers": [
    { "id": "exact_match", "params": { "normalize": true } },
    { "id": "llm_judge", "params": { "rubric": "correctness" } },
    { "id": "tool_called", "params": { "tool_name": "http_fetch" } }
  ],
  "thresholds": { "correctness": { "min_mean": 0.8 }, "run_success": { "min_mean": 0.95 } },
  "concurrency": 4,
  "repetitions": 1,
  "allow_side_effects": false,        // admin only: let write-side-effect tools run during the eval (doc 06 §5.2)
  "name": "v4 vs FAQ baseline"
}
```

`Evaluation`:

```ts
{
  id; agent_id; agent_version; dataset_name; name;
  status: 'queued'|'running'|'succeeded'|'failed'|'cancelled';
  progress: { total: number; completed: number; failed: number };
  aggregates: Record<scoreName, { mean: number|null; p50?: number; count: number; distribution?: Record<string,number> }>;
  thresholds: Record<scoreName, { min_mean?: number; max_mean?: number; passed: boolean|null }>;
  passed: boolean | null;
  langfuse: { dataset_run_name: string; url: string | null };
  usage: { cost_usd: number; tokens: number };
  created_by; created_at; finished_at;
}
```

## 9. Misc

| Method & path | Description |
|---------------|-------------|
| `GET /v1/me` | Resolved principal: `{type: user|service, sub, username?, client_id?, roles, permissions}`; `permissions` = `crates/auth::policy::Action` names allowed on the caller's own resources (doc 10 §3, M1). Agent principals → `403` |
| `GET /v1/providers` | Enabled LLM providers, health, default model, usable models + capabilities (`Provider[]`). Any authenticated role. Cached 30 s |
| `GET /v1/providers/{provider}/models` | Models for one provider (same shape as `Provider.models`) |
| `GET /healthz` | Liveness (no auth) |
| `GET /readyz` | Readiness: DB, Redis, Keycloak JWKS (no auth). LLM providers are reported but don't fail readiness of the API |
| `GET /openapi.json`, `/docs` | Spec & Swagger UI (no auth; disable `/docs` in prod via env) |

## 10. Authorization matrix

`O` = only own resources (agent owner / run initiator). `A` = any. `—` = denied.

| Endpoint group | viewer | agent-operator | agent-developer | platform-admin |
|----------------|--------|----------------|-----------------|----------------|
| GET agents, versions, tools | A | A | A | A |
| POST/PATCH/DELETE agents, POST versions, publish, retire | — | — | O | A |
| Identity: GET | A | A | A | A |
| Identity: rotate/disable/enable/reprovision/token-preview | — | — | O | A |
| POST/PATCH/DELETE tools | — | — | — | A |
| POST runs (published version) | — | A | A | A |
| POST runs (draft / pinned non-published) | — | — | O | A |
| GET runs, steps | A (no `input`/`output` content unless owner) | O | O + runs of own agents | A |
| GET run messages | — | O | O + own agents | A |
| Cancel run, feedback | — | O | O + own agents | A |
| Threads | — | O | O | A |
| Datasets: read | A | A | A | A |
| Datasets: write | — | — | A | A |
| Evaluations: create/cancel | — | — | O (own agents) | A |
| Evaluations: read | A | A | A | A |

`agent` principals → `403` on all REST endpoints in MVP.

## 11. Example session

```bash
TOKEN=$(platformctl login dev-developer)              # dev-only direct grant in compose; device flow elsewhere

curl -s localhost:8080/v1/providers -H "Authorization: Bearer $TOKEN"
# → [{ "id": "ollama", "is_default": true, "default_model": "qwen3:8b", … }, { "id": "anthropic", "enabled": false, … }]

curl -s -X POST localhost:8080/v1/agents -H "Authorization: Bearer $TOKEN" -H 'content-type: application/json' -d '{
  "name": "Web summariser",
  "publish": true,
  "config": {
    "model": { "provider": "ollama", "name": "qwen3:8b", "params": { "num_ctx": 32768 } },
    "system_prompt": "You summarise web pages accurately and concisely.",
    "tools": [{ "name": "http_fetch", "config": { "allowed_domains": ["example.com"] } }],
    "limits": { "max_turns": 8, "timeout_seconds": 180 }
  }}'
# → 201 { "id": "agt_…", "identity": { "client_id": "agent-agt_…", "allowed_scopes": ["tool:http_fetch"] }, … }

# Same agent on Claude (only if ANTHROPIC_API_KEY is configured): create version 2 and evaluate both
curl -s -X POST localhost:8080/v1/agents/agt_…/versions -H "Authorization: Bearer $TOKEN" -H 'content-type: application/json' -d '{
  "config": { "model": { "provider": "anthropic", "name": "claude-opus-5-5", "params": { "effort": "medium" } },
              "system_prompt": "You summarise web pages accurately and concisely.",
              "tools": [{ "name": "http_fetch", "config": { "allowed_domains": ["example.com"] } }] } }'

curl -s -X POST localhost:8080/v1/runs -H "Authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"agent_id":"agt_…","input":{"type":"text","text":"Summarise https://example.com"}}'
# → 202 { "id": "run_…", "status": "queued", "trace": { "langfuse_trace_id": "…" } }

curl -N localhost:8080/v1/runs/run_…/events -H "Authorization: Bearer $TOKEN"
```
