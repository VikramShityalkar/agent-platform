# Agent Platform — User Guide

How to **use** the platform: define agents, run them, watch them, evaluate them, and operate their identities. For the design rationale, read the [design docs](../README.md). For concrete scenarios with ready-to-adapt configs, see **[Use cases](use-cases.md)**.

- [1. Mental model](#1-mental-model)
- [2. Who can do what](#2-who-can-do-what)
- [3. Getting a token](#3-getting-a-token)
- [4. Define an agent](#4-define-an-agent)
- [5. Run an agent](#5-run-an-agent)
- [6. Observe a run](#6-observe-a-run)
- [7. Conversations (threads)](#7-conversations-threads)
- [8. Acting on behalf of a user (delegated runs)](#8-acting-on-behalf-of-a-user-delegated-runs)
- [9. Tools](#9-tools)
- [10. Change an agent safely (versions, evaluations, publish gate)](#10-change-an-agent-safely)
- [11. Identity operations](#11-identity-operations)
- [12. Integrating from other systems](#12-integrating-from-other-systems)
- [13. Errors and limits](#13-errors-and-limits)
- [14. Cheat sheet](#14-cheat-sheet)

---

## 1. Mental model

| Concept | What it is | Where it lives |
|---------|-----------|----------------|
| **Agent** | A named, owned unit of work ("Support triage", "Invoice extractor") | Postgres `agents` |
| **Version** | An immutable config: model + system prompt + tools + limits + tracing. Drafts, one published, superseded, retired | Postgres `agent_versions` |
| **Identity** | The agent's own Keycloak client `agent-<id>`. Its optional scopes (the *ceiling*) are the tools of all non-retired versions | Keycloak + `agent_identities` |
| **Run** | One asynchronous execution of a version on an input | `runs`, `run_steps`, `run_messages` |
| **Tool** | A capability the model may call (`calculator`, `http_fetch`, your HTTP APIs), guarded by scope `tool:<name>` | `tools` + Keycloak scope |
| **Thread** | A conversation: runs that share history | `threads` |
| **Dataset / Evaluation** | Test cases, and a scored batch run of one version over them | Langfuse datasets + `evaluations` |

What happens on every run:

```
you ── POST /v1/runs ──► platform-api ──(job)──► worker
                                                 │ 1. gets a 5-min token for agent-<id>, scoped to THIS version's tools
                                                 │ 2. agent loop with the LLM (Ollama by default)
                                                 │ 3. every tool call ──► tool-gateway (verifies token + run + scope + policy, audits)
                                                 │ 4. trace ──► Langfuse; automatic scores ──► Langfuse
you ◄── status / SSE events / output ────────────┘
```

The model never sees a token or secret. A model that is prompt-injected into calling an unlisted tool is refused at the gateway, because the run's token doesn't carry that scope.

## 2. Who can do what

Roles are Keycloak realm roles. Each includes the roles below it:

| Role | Typical person | Can |
|------|---------------|-----|
| `viewer` | Stakeholder, auditor | Read agents, tools, evaluations, run metadata (not content) |
| `agent-operator` | Support agent, business user, service account | Run **published** versions, read their own runs, give feedback, use threads, start delegated runs |
| `agent-developer` | Agent builder | Create and change **their own** agents, run drafts, manage their agents' identities, datasets, evaluations |
| `platform-admin` | Platform team | Everything, plus register tools and manage any agent |

Ownership matters: a developer cannot modify another developer's agent. Resources you may not see return `404`, not `403`. `GET /v1/me` returns your principal and the actions you are allowed to take.

## 3. Getting a token

All API calls carry `Authorization: Bearer <access token>` from the Keycloak realm `agents`, with audience `platform-api`.

| Situation | How |
|-----------|-----|
| Local dev | `TOKEN=$(cargo run -q -p platformctl -- login dev-developer)` (dev users: `dev-admin`, `dev-developer`, `dev-operator`, `dev-viewer`, password `DEV_USER_PASSWORD` from `.env`) |
| Humans elsewhere | Device or authorization-code flow on the public client `platform-cli` |
| Other systems | A `svc-<name>` service-account client, see [§12](#12-integrating-from-other-systems) |

The examples below use bash and `curl`. In PowerShell, use `curl.exe` with the same arguments, or `Invoke-RestMethod`:

```powershell
$TOKEN = cargo run -q -p platformctl -- login dev-developer
Invoke-RestMethod http://localhost:8080/v1/me -Headers @{ Authorization = "Bearer $TOKEN" }
```

```bash
API=http://localhost:8080
H=(-H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json")
```

## 4. Define an agent

### 4.1 Pick a model

```bash
curl -s $API/v1/providers "${H[@]}"
```

Lists enabled providers, their health and default model, and the usable models with capabilities (`tools`, `vision`, `structured_output`, `reasoning`) and context window. Agents with tools need a model with the `tools` capability. Ollama is always available; Claude appears only when the operator set `ANTHROPIC_API_KEY`.

### 4.2 Create

```bash
curl -s $API/v1/agents "${H[@]}" -d '{
  "name": "Web summariser",
  "description": "Summarises allowlisted web pages",
  "publish": true,
  "max_concurrency": 5,
  "config": {
    "model": { "provider": "ollama", "name": "qwen3:8b", "params": { "num_ctx": 16384 } },
    "system_prompt": "You summarise web pages accurately and concisely. Cite the URL you read.",
    "tools": [ { "name": "http_fetch", "config": { "allowed_domains": ["example.com", "docs.rs"] } } ],
    "limits": { "max_turns": 8, "timeout_seconds": 180, "max_tool_calls": 10 },
    "tracing": { "content": "full" },
    "metadata": { "team": "docs" }
  }
}'
```

The response includes the agent `id` (`agt_…`) and its identity (`client_id: agent-agt_…`, `allowed_scopes: ["tool:http_fetch"]`). The Keycloak client exists by the time you get `201`. If Keycloak failed, you get `502 identity_provisioning_failed` and can retry with `POST …/identity/reprovision`.

Omit `"publish": true` to create version 1 as a **draft**: only developers can run drafts, by pinning `agent_version`.

### 4.3 The config, field by field

| Field | Notes |
|-------|-------|
| `model.provider` / `model.name` | Omit `model` to use the deployment default (`ollama` / `OLLAMA_DEFAULT_MODEL`). The model must be pulled, allowlisted and tool-capable if you list tools (`422 model_not_available` with a hint otherwise) |
| `model.params` (Ollama) | `num_ctx` (default 32768, always sent), `temperature`, `top_p`, `think`, `keep_alive` |
| `model.params` (Claude, once the adapter ships, M7) | `effort` (`low`, `medium`, `high` default, `max`). No temperature or sampling knobs |
| `system_prompt` | 1–100 000 chars |
| `tools[]` | `{name, config?}`, at most 64. `config` is validated against the tool's `config_schema` (e.g. `http_fetch` needs `allowed_domains`) |
| `output_schema` | JSON Schema for a structured final answer, returned in `output.structured`. Objects need `additionalProperties: false` and `required`. A non-conforming answer fails the run with `output_invalid` |
| `limits` | `max_turns` (20), `max_output_tokens_per_turn`, `max_total_tokens` (500k), `max_tool_calls` (50), `timeout_seconds` (300, 10–3600), `max_cost_usd` |
| `tracing.content` | `full` (default) or `metadata_only`: Langfuse gets timings, usage and tool names, but no prompts, inputs or outputs |
| `tracing.judge_sample_rate` | 0–1: fraction of production runs scored online by the `judges` |
| `judges` | Online LLM judges, e.g. `["helpfulness", "groundedness"]` (`llm_judge:helpfulness` also accepted) |
| `metadata` | String map, copied to traces |

## 5. Run an agent

```bash
curl -s $API/v1/runs "${H[@]}" -d '{
  "agent_id": "agt_…",
  "input": { "type": "text", "text": "Summarise https://example.com" },
  "wait_seconds": 60,
  "metadata": { "ticket": "DOC-42" },
  "tags": ["docs"]
}'
```

- **Async by default**: you get `202` with `status: queued`. Then poll `GET /v1/runs/{id}` or stream events. With `wait_seconds` (≤ 60) the call long-polls and returns `200` if the run finished in time.
- **Which version**: the published one. Pin with `"agent_version": 3`; developers can pin drafts.
- **Tighter limits per run**: `"limits": { "timeout_seconds": 30 }`. You can tighten limits per run but never loosen them.
- **Multi-part input**: `{"type":"messages","messages":[{"role":"user","content":[{"type":"text","text":"…"},{"type":"image","media_type":"image/png","data_base64":"…"}]}]}` (images need a vision model).
- **Retries without duplicates**: send `Idempotency-Key: <uuid>`. The same key and body within 24 h returns the original run; the same key with a different body returns `409 idempotency_conflict`.
- **Cancel**: `POST /v1/runs/{id}/cancel` works for queued and running runs.

Run statuses: `queued → running → succeeded | failed | timed_out | cancelled` (via `cancelling`). A failed run's `error.code` tells you why ([§13](#13-errors-and-limits)). The platform never retries a run automatically, because side effects may already have happened. `error.retryable` tells you whether resubmitting makes sense.

## 6. Observe a run

| Want | Call |
|------|------|
| Status, output, usage, cost, trace link | `GET /v1/runs/{id}` |
| Turn-by-turn steps (LLM turns, tool calls with previews) | `GET /v1/runs/{id}/steps` |
| Full conversation (owner/admin only) | `GET /v1/runs/{id}/messages` |
| Live events | `curl -N $API/v1/runs/{id}/events "${H[@]}"` (add `?include=deltas` for token streaming) |
| Search | `GET /v1/runs?agent_id=…&status=failed&tag=docs&created_after=…` |
| Deep trace | `run.trace.url`: the Langfuse trace with every generation, tool call, tokens, cost |

SSE events: `run.status`, `turn.started`, `llm.delta`, `turn.completed`, `tool.call.started`, `tool.call.completed`, and one terminal event (`run.completed` / `run.failed` / `run.cancelled` / `run.timed_out`). Reconnect with `Last-Event-ID` to resume without gaps. Streams are kept for 24 h; later subscribers still get the terminal event.

**Feedback** from your users turns into Langfuse scores:

```bash
curl -s $API/v1/runs/run_…/feedback "${H[@]}" -d '{ "name": "user_feedback", "value": 1, "comment": "spot on" }'
# names: user_feedback (1 / -1), user_rating (1..5), user_correction (correct | partially_correct | incorrect)
```

Every terminal run also gets automatic scores (`run_success`, `terminal_status`, `error_code`, `tool_error_rate`, `turns`, `limit_hit`, `output_schema_valid`).

## 7. Conversations (threads)

```bash
THREAD=$(curl -s $API/v1/threads "${H[@]}" -d '{"agent_id":"agt_…"}' | jq -r .id)
curl -s $API/v1/runs "${H[@]}" -d "{\"agent_id\":\"agt_…\",\"thread_id\":\"$THREAD\",\"input\":{\"type\":\"text\",\"text\":\"My name is Ada.\"},\"wait_seconds\":60}"
curl -s $API/v1/runs "${H[@]}" -d "{\"agent_id\":\"agt_…\",\"thread_id\":\"$THREAD\",\"input\":{\"type\":\"text\",\"text\":\"What is my name?\"},\"wait_seconds\":60}"
curl -s $API/v1/threads/$THREAD/messages "${H[@]}"
```

- One run at a time per thread (`409 thread_busy`). Wait for the previous run to finish.
- The provider is pinned by the first run. A version on another provider gets `409 thread_provider_mismatch`.
- History counts against the context window. Once it no longer fits, you get `409 thread_too_long`; start a new thread (summarisation is Phase 2).
- `DELETE /v1/threads/{id}` stops new runs on it.

## 8. Acting on behalf of a user (delegated runs)

By default a run is **autonomous**: the agent acts with its own rights. A **delegated** run acts *for the calling user*. Every tool call must then satisfy the agent's scope **and** the user's rights:

```bash
OP=$(cargo run -q -p platformctl -- login dev-operator)
curl -s $API/v1/runs -H "Authorization: Bearer $OP" -H "Content-Type: application/json" \
  -d '{ "agent_id": "agt_…", "input": { "type": "text", "text": "Look up my open tickets" }, "mode": "delegated", "wait_seconds": 60 }'
```

- Only **users** with `agent-operator` or higher can delegate. Service accounts and agents cannot.
- Every tool of the version must allow delegation (`delegation.allowed`). A tool may require a role (`delegation.required_role`); calls by users without that role become `delegation_denied` tool errors the model sees.
- The platform exchanges your token for a short-lived, downscoped gateway token. It is stored encrypted only for the run's duration and never written to Postgres, logs or traces.
- Delegated runs are capped by that token's lifetime (≈ 5 min): `timeout_seconds` is clamped to it.
- HTTP tools with `auth: forward_delegated_token` receive the user's delegated token, so your downstream API can apply its own per-user checks.

The gateway audit row records both the agent and the user (`delegated_user_sub`).

## 9. Tools

### 9.1 Built-in

| Tool | Side effects | Config |
|------|-------------|--------|
| `calculator` | none | — (arithmetic only: no variables, no functions) |
| `get_current_time` | none | — (IANA time zone input) |
| `http_fetch` | read | `allowed_domains` (required), `max_bytes` (1 KiB–100 KiB). HTTPS only; private and metadata IPs are blocked, including through DNS tricks and redirects |
| `echo` | none | — (testing) |

### 9.2 Your own HTTP APIs (admins)

Expose an internal API as a tool:

```bash
curl -s $API/v1/tools -H "Authorization: Bearer $ADMIN" -H "Content-Type: application/json" -d '{
  "name": "crm_lookup_customer",
  "description": "Look up a customer by email in the CRM. Returns plan, status and open tickets.",
  "input_schema": {
    "type": "object",
    "properties": { "email": { "type": "string", "format": "email" } },
    "required": ["email"], "additionalProperties": false
  },
  "http": { "method": "POST", "url": "https://crm.internal.example.com/api/lookup", "auth": "forward_agent_token", "timeout_ms": 10000 },
  "side_effects": "read",
  "delegation": { "allowed": true, "required_role": "support-agent" }
}'
```

- The URL must match the operator's `TOOL_HTTP_URL_ALLOWLIST` (prefixes) and pass the SSRF checks.
- The platform creates the Keycloak scope `tool:crm_lookup_customer`. Agents get it only by listing the tool in a version.
- `http.auth`: `none`, `forward_agent_token` (your API sees which agent calls it, `aud=tool-gateway`), or `forward_delegated_token`.
- `side_effects: write` tools are **blocked during evaluations** unless an admin explicitly allows them.
- Write a precise `description` and a tight `input_schema`. The model chooses tools from the description, and the gateway rejects inputs that don't match the schema (`input_invalid`).
- Disable with `DELETE /v1/tools/{name}`. While non-retired versions still use the tool you get `409 tool_in_use`; `?force=true` overrides that.

## 10. Change an agent safely

1. **New version** (draft): `POST /v1/agents/{id}/versions` with `{config, notes}`. Changing provider or model is just a new version.
2. **Try it**: run with `"agent_version": N` (developers).
3. **Dataset**: create one and add cases, or promote real runs:

   ```bash
   curl -s $API/v1/datasets "${H[@]}" -d '{"name":"summariser-golden","description":"Known-good summaries"}'
   curl -s $API/v1/datasets/summariser-golden/items "${H[@]}" -d '[
     {"input":{"type":"text","text":"Summarise https://example.com"},"expected_output":"Example Domain is reserved for documentation."}
   ]'
   curl -s $API/v1/datasets/summariser-golden/items/from-run "${H[@]}" -d '{"run_id":"run_…"}'
   ```

4. **Evaluate** the candidate (and the current version, for comparison):

   ```bash
   curl -s $API/v1/evaluations "${H[@]}" -d '{
     "agent_id": "agt_…", "agent_version": 2, "dataset_name": "summariser-golden",
     "scorers": [
       { "id": "contains", "params": { "substrings": ["documentation"], "mode": "all" } },
       { "id": "tool_called", "params": { "tool_name": "http_fetch" } },
       { "id": "llm_judge", "params": { "rubric": "correctness" } }
     ],
     "thresholds": { "run_success": { "min_mean": 0.95 }, "correctness": { "min_mean": 0.8 } },
     "concurrency": 2
   }'
   curl -s "$API/v1/evaluations/compare?ids=evl_old,evl_new" "${H[@]}"
   ```

   Scorers: `exact_match`, `contains`, `regex`, `json_schema`, `json_field_match`, `tool_called`, `tool_not_called`, `max_turns`, and `llm_judge` with rubric `correctness` / `helpfulness` / `groundedness` / `instruction_following` (`GET /v1/scorers` lists them with their parameter schemas). A judge that can't produce a valid verdict records the score as *missing*, never a guess.

5. **Publish behind the gate**: `POST /v1/agents/{id}/versions/2/publish` with `{"require_evaluation_id":"evl_new"}` succeeds only if that evaluation of that version passed its thresholds (`409` otherwise).
6. **Retire** old versions you no longer need (`…/retire`). Their exclusive tool scopes are removed from the agent's Keycloak ceiling.

## 11. Identity operations

| Action | Call | Effect |
|--------|------|--------|
| Inspect | `GET /v1/agents/{id}/identity` | Status, ceiling scopes, last token issued, drift details |
| Preview a token | `POST …/identity/token-preview` `{"version":2}` | Decoded claims of a real token for that version (never the token itself) |
| Kill switch | `POST …/identity/disable` `{"reason":"…"}` | No new tokens; outstanding tokens rejected at the gateway at once (≤ 30 s worst case) |
| Re-enable | `POST …/identity/enable` | |
| Rotate secret | `POST …/identity/rotate-credentials` | Old secret dead immediately |
| Repair | `POST …/identity/reprovision` | For `provisioning_failed` / `drifted` |
| Archive agent | `DELETE /v1/agents/{id}` | Cancels queued runs, disables the identity; the Keycloak client is deleted 30 days later by retention |

Each of these writes an `audit_log` row. Ops procedures: [runbooks](../runbooks/).

## 12. Integrating from other systems

**Service accounts.** For a backend, ticketing system or scheduler that triggers runs, create a confidential client `svc-<name>` in realm `agents` (Keycloak admin console). Bootstrap does not automate this today.

1. Client authentication **on**, *Service accounts roles* **on**, every other flow **off**.
2. Client scopes → add **default** scopes `platform-principal` and `platform-api-audience`.
3. Service account roles → assign realm role `agent-operator` (or `agent-developer` if it must manage agents).
4. The system gets tokens with the client-credentials grant:

   ```bash
   curl -s -X POST "$KEYCLOAK/realms/agents/protocol/openid-connect/token" \
     -d grant_type=client_credentials -d client_id=svc-ticketing -d client_secret="$SECRET" | jq -r .access_token
   ```

Service principals can run published agents but cannot start delegated runs (they are not users).

**Patterns.**

- *Fire and forget + webhook-less polling*: `POST /v1/runs` with an `Idempotency-Key` derived from your business key (e.g. the ticket id), then poll `GET /v1/runs/{id}` with backoff.
- *Interactive UI*: `POST /v1/runs`, then stream `GET /v1/runs/{id}/events?include=deltas` to the browser through your backend. Never hand platform tokens to browsers you don't control.
- *Batch*: submit many runs with tags (`"tags":["batch-2026-11-29"]`) and list them with `?tag=`. Mind `RATE_LIMIT_RUNS_PER_MIN` (`429` + `Retry-After`) and the agent's `max_concurrency`.
- *CI gate for prompt changes*: in your pipeline, create a version, start an evaluation, poll it, publish with `require_evaluation_id`.

## 13. Errors and limits

Every error is RFC 9457 `application/problem+json` with a stable `code` and the `request_id` (also in the `x-request-id` header). Quote that id when asking for help.

| HTTP / `code` | Meaning | Do |
|---------------|---------|----|
| `401 unauthenticated` | Missing, expired or foreign token | Get a fresh token |
| `404 not_found` | Doesn't exist **or** you may not see it | Check id and ownership |
| `409 agent_not_runnable` / `identity_disabled` | Agent archived or kill-switched | Ask the owner |
| `409 version_not_runnable` | Retired, or a draft and you aren't a developer | Use the published version |
| `409 thread_busy` / `thread_too_long` / `thread_provider_mismatch` | Thread rules (§7) | Wait / new thread |
| `413 validation_failed` | Request body over 1 MiB | Send less (images: resize) |
| `422 validation_failed` | Field errors listed in `errors[]` | Fix the request |
| `422 model_not_available` / `provider_unavailable` | Model not pulled or not allowed; provider not configured | `platformctl models pull …`, or choose another model |
| `422 delegation_not_allowed` | Delegated run not possible (§8) | |
| `429 rate_limited` | Too many runs per minute | Honour `Retry-After` |
| `502 keycloak_unavailable` / `langfuse_unavailable` | Upstream down | Retry later |

Run failures (`run.error.code`): `llm_unavailable`, `llm_model_not_found`, `llm_context_overflow`, `llm_max_tokens`, `llm_protocol_error`, `llm_refusal`, `limit_turns`, `limit_tokens`, `limit_tool_calls`, `limit_cost`, `timeout`, `output_invalid`, `identity_disabled`, `identity_scope_mismatch`, `delegation_expired`, `worker_shutdown`, `cancelled`. Tool-level denials (`scope_denied`, `delegation_denied`, `side_effects_blocked`, `input_invalid`) don't fail the run. The model receives them as tool errors and can recover.

## 14. Cheat sheet

```text
GET    /v1/me                                   who am I, what may I do
GET    /v1/providers                            models I can use
POST   /v1/agents                               create (+ identity)          GET /v1/agents[/{id}]
POST   /v1/agents/{id}/versions                 new draft                    GET …/versions[/{n}]
POST   /v1/agents/{id}/versions/{n}/publish     {require_evaluation_id?}     …/retire
POST   /v1/agents/{id}/identity/disable         kill switch                  …/enable  …/rotate-credentials  …/token-preview
POST   /v1/runs                                 start (Idempotency-Key, wait_seconds, thread_id, mode)
GET    /v1/runs/{id}  …/steps  …/messages  …/events (SSE)                    POST …/cancel  …/feedback
POST   /v1/threads                              GET …/{id}/messages          DELETE …/{id}
POST   /v1/datasets  …/{name}/items  …/{name}/items/from-run
POST   /v1/evaluations                          GET …/{id}  …/{id}/items  …/compare?ids=a,b
GET    /v1/tools                                POST/PATCH/DELETE (admin)
```

Full contract: [doc 04 — API specification](../04-api-spec.md).
