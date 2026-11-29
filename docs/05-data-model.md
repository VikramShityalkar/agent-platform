# 05 — Data Model

Postgres 17, schema `platform`. Access via `sqlx` in `crates/db` (compile-time checked queries; `cargo sqlx prepare` output in `.sqlx/` committed so builds work offline); migrations are plain SQL files in `crates/db/migrations/`, applied with `sqlx migrate run` (also embedded via `sqlx::migrate!` for `platformctl bootstrap`). All ids are `text` TypeIDs (prefix + UUIDv7). All tables have `created_at timestamptz not null default now()`; mutable tables have `updated_at` and `row_version int` (for etags/optimistic locking).

## 1. Entity relationships

```mermaid
erDiagram
  agents ||--|| agent_identities : has
  agents ||--o{ agent_versions : has
  agents ||--o{ runs : executes
  agent_versions ||--o{ runs : "pinned by"
  threads ||--o{ runs : groups
  agents ||--o{ threads : owns
  runs ||--o{ run_steps : contains
  runs ||--o{ run_messages : contains
  runs ||--o{ tool_call_audit : "audited by"
  tools ||--o{ tool_call_audit : invoked
  evaluations ||--o{ evaluation_items : contains
  evaluation_items ||--o| runs : "executes as"
  agents ||--o{ evaluations : evaluated
```

## 2. Tables

### agents
| Column | Type | Notes |
|--------|------|-------|
| id | text PK | `agt_…` |
| name | text not null | |
| slug | text not null unique | |
| description | text | |
| status | text not null | `provisioning`, `active`, `provisioning_failed`, `archived` |
| owner_sub | text not null | Keycloak `sub` |
| owner_username | text | denormalized for display |
| published_version | int | FK-ish to agent_versions(version) |
| latest_version | int not null default 0 | |
| max_concurrency | int not null default 10 | |
| archived_at | timestamptz | |
| unique | (owner_sub, name) | |

### agent_versions
| Column | Type | Notes |
|--------|------|-------|
| agent_id | text FK agents | PK part |
| version | int | PK part |
| status | text not null | `draft`, `published`, `superseded`, `retired` |
| config | jsonb not null | AgentConfig |
| config_hash | text not null | sha256 canonical JSON |
| tool_scopes | text[] not null | derived, for ceiling computation |
| notes | text | |
| created_by | text not null | |
| published_at | timestamptz | |
| retired_at | timestamptz | |

Partial unique index: one `published` per agent.

### agent_identities
| Column | Type | Notes |
|--------|------|-------|
| agent_id | text PK FK agents | |
| client_id | text not null unique | `agent-<agent_id>` |
| keycloak_client_uuid | text unique | internal KC id |
| service_account_sub | text | `sub` of agent tokens |
| status | text not null | `provisioning`, `active`, `disabled`, `drifted`, `provisioning_failed` (`provisioning` added at M2: the row exists before Keycloak is called) |
| credential_type | text not null | `client_secret` |
| secret_ciphertext | bytea | AES-256-GCM (iv ‖ ciphertext ‖ tag) |
| kek_id | text | which KEK encrypted it |
| credential_rotated_at | timestamptz | |
| allowed_scopes | text[] not null | last synced ceiling (non-retired versions' scopes) |
| last_synced_at | timestamptz | |
| last_token_issued_at | timestamptz | updated by worker (throttled 1/min) |
| disabled_reason | text | |
| drift_details | jsonb | |

### tools
| Column | Type | Notes |
|--------|------|-------|
| id | text PK | `tool_…` |
| name | text unique not null | |
| kind | text not null | `builtin`, `http` |
| description | text not null | |
| input_schema | jsonb not null | |
| config_schema | jsonb | |
| http_config | jsonb | for `http` kind |
| side_effects | text not null | |
| delegation | jsonb not null | `{allowed, required_role}` |
| timeout_ms | int not null | |
| enabled | bool not null default true | |
| keycloak_scope_id | text | KC client-scope uuid |

Built-in tools are upserted at API boot from `crates/tools` (code is source of truth for builtins).

### threads
`id thr_…`, `agent_id`, `owner_sub`, `provider` (pinned by the first run), `metadata jsonb`, `last_run_id`, `run_count`, `deleted_at`. A partial unique index on `runs(thread_id) WHERE status IN ('queued','running','cancelling')` enforces one active run per thread (→ `409 thread_busy`).

### runs
| Column | Type | Notes |
|--------|------|-------|
| id | text PK | `run_…` |
| agent_id | text FK | |
| agent_version | int | |
| thread_id | text FK null | |
| provider | text not null | `ollama`, `anthropic` — copied from version at submission |
| model | text not null | model name requested; actual model per turn is in run_steps |
| mode | text | `autonomous`, `delegated` |
| source | text | `api`, `evaluation` |
| evaluation_id | text null | |
| allow_side_effects | bool not null default false | copied from the evaluation at submission; read by gateway check 8 (added at M3) |
| status | text not null | see doc 03 §2 |
| initiated_by_type | text | `user`, `service` |
| initiated_by_sub | text not null | |
| initiated_by_username | text | |
| input | jsonb not null | RunInput |
| output | jsonb | `{text, structured}` |
| error | jsonb | `{code, message, retryable, details}` |
| effective_limits | jsonb not null | version limits merged with request overrides |
| usage | jsonb not null default '{}' | counters |
| cost_usd | numeric(12,6) not null default 0 | |
| langfuse_trace_id | text not null | 32 hex, derived from run id |
| metadata | jsonb | |
| tags | text[] | |
| queued_at / started_at / finished_at / heartbeat_at | timestamptz | |
| worker_id | text | |

Indexes: `(agent_id, created_at desc)`, `(status) where status in ('queued','running','cancelling')`, `(initiated_by_sub, created_at desc)`, `(thread_id, created_at)`, `(evaluation_id)`, GIN on `tags`.

### run_steps
`id stp_…`, `run_id`, `seq int` (unique with run_id), `type` (`llm_turn`/`tool_call`), `status`, `started_at`, `finished_at`, `duration_ms`, `llm jsonb` (turn, provider, model, stop, usage, latency_ms, first_token_ms, provider_request_id), `tool jsonb` (tool_call_id, tool_name, input, ok, output_preview ≤ 2 KB, error), `langfuse_observation_id`.

### run_messages
Append-only conversation storage in the canonical model (doc 03 §5.1), plus the provider-native assistant payload for verbatim replay.

| Column | Type | Notes |
|--------|------|-------|
| id | bigserial PK | |
| run_id | text FK | |
| thread_id | text null | denormalized for thread replay |
| seq | int | order within run |
| role | text | `user`, `assistant`, `tool` |
| parts | jsonb not null | canonical `Part[]` |
| provider_raw | jsonb null | `{provider, model, payload}` — exact native assistant message (required for Claude thinking blocks) |
| created_at | timestamptz | |

Never updated or deleted except by retention. Replay order for a thread: `ORDER BY created_at, run_id, seq` (runs within a thread are serialized).

### tool_call_audit (written by the gateway)
| Column | Type |
|--------|------|
| id | bigserial PK |
| ts | timestamptz |
| run_id | text |
| agent_id | text |
| agent_client_id | text |
| delegated_user_sub | text null |
| tool_name | text |
| tool_call_id | text |
| decision | text — `allowed`, `denied` |
| deny_code | text null |
| outcome | text null — `ok`, `error`, `timeout` |
| duration_ms | int |
| input_hash | text — sha256 (raw input NOT stored here) |
| token_jti | text null |
| request_id | text null — gateway request id (added at M3) |

All columns except `id`, `ts`, `decision` and `duration_ms` are nullable: denied requests (e.g. an invalid token) are audited with whatever is known. `UPDATE`/`DELETE` are revoked from `platform_app`.

### evaluations
`id evl_…`, `agent_id`, `agent_version`, `dataset_name`, `name`, `status`, `scorers jsonb`, `thresholds jsonb`, `concurrency`, `repetitions`, `progress jsonb`, `aggregates jsonb`, `threshold_results jsonb`, `passed bool`, `langfuse_dataset_run_name`, `cost_usd`, `tokens`, `allow_side_effects`, `error jsonb`, `created_by`, `created_at`, `finished_at`. Migration `20261128000004_evaluation.sql` also adds the `runs.evaluation_id` foreign key.

### evaluation_items
`id`, `evaluation_id`, `dataset_item_id` (Langfuse), `repetition int`, `input jsonb`, `expected_output jsonb`, `run_id`, `status` (`pending|running|scored|failed|cancelled`), `scores jsonb` (`{name: value | null}`; `null` = missing), `error jsonb` (`run_status`, `run_error`, `scorer_errors`). Unique `(evaluation_id, dataset_item_id, repetition)`.

### feedback
Local copy of human feedback (Langfuse is primary for analysis): `id fb_…`, `run_id`, `name`, `value jsonb`, `comment`, `author_sub`, `created_at`. The Langfuse score id is the feedback id; delivery state lives in the outbox row (M6).

### audit_log (platform admin actions)
`id bigserial`, `ts`, `actor_type`, `actor_sub`, `action` (e.g. `agent.create`, `identity.disable`, `identity.rotate`, `tool.create`, `version.publish`), `resource_type`, `resource_id`, `request_id`, `details jsonb` (no secrets). Append-only; the DB role used by apps has no `UPDATE/DELETE` on this table.

### idempotency_keys
`principal_sub`, `key`, `endpoint`, `body_hash`, `response_status`, `response_body jsonb`, `created_at`. PK `(principal_sub, endpoint, key)`; purge > 24 h.

### outbox (Langfuse score delivery)
`id`, `kind` (`score`, `dataset_run_item`), `payload jsonb` (the exact Langfuse request body, already redacted), `dedup_key` (unique; re-enqueue replaces an undelivered payload), `attempts`, `next_attempt_at`, `last_error`, `delivered_at`. Worker drains with exponential backoff (1 s → 10 min) so Langfuse outages never lose scores; after `OUTBOX_MAX_ATTEMPTS` (or a permanent 4xx) a row is dead-lettered with `next_attempt_at = 'infinity'`. Delivered rows are purged after 7 days.

### jobs (Postgres job queue — `crates/queue`, ADR-007)
| Column | Type | Notes |
|--------|------|-------|
| id | bigserial PK | |
| queue | text not null | `runs`, `evaluations`, `scoring`, `maintenance` |
| kind | text not null | e.g. `run`, `evaluation`, `score_run`, `reconcile_identities` |
| payload | jsonb not null | e.g. `{run_id}` |
| dedup_key | text null unique | e.g. `run:<run_id>` — prevents double enqueue |
| priority | smallint not null default 100 | lower runs first |
| run_after | timestamptz not null default now() | delay / backoff |
| attempts | int not null default 0 | |
| max_attempts | int not null | 1 for `run`, 5–20 for others |
| locked_by | text null | worker id |
| locked_until | timestamptz null | lease; heartbeat extends it |
| last_error | text null | |
| created_at | timestamptz | |

Index: `(queue, priority, run_after) WHERE locked_until IS NULL`. Finished jobs are deleted (history lives in `runs`/`evaluations`); jobs exceeding `max_attempts` move to `jobs_dead` for inspection. Enqueue issues `NOTIFY jobs, '<queue>'` in the same transaction. Recurring maintenance jobs are scheduled by a leader-elected tick (`pg_try_advisory_lock`) in the worker.

## 3. Redis keys

| Key | Type | TTL | Purpose |
|-----|------|-----|---------|
| `run:{id}:stream` | Stream (MAXLEN ~1000) | 24 h | Event replay for SSE |
| `run:{id}:events` | pub/sub channel | — | Live events |
| `run:{id}:control` | pub/sub channel | — | Cancel signal |
| `run:{id}:cancel` | string | 1 h | Cancel flag (poll fallback) |
| `run:{id}:delegated` | string (encrypted) | token exp | Delegated user token (M8): `<kek_id>:<base64(nonce‖ct‖tag)>`, AES-256-GCM with the agent-secret KEK and AAD `delegated:<run_id>`; written by the API before the run is committed, read by the worker, deleted when the run ends |
| `agent-status` | pub/sub channel | — | Gateway cache bust on disable |
| `rl:{sub}:runs` | string | 60 s | Rate limit bucket |

Redis holds nothing that can't be lost: queues and run state are in Postgres. Per-agent concurrency is computed from `runs` at claim time (doc 03 §3).

## 4. DB roles

- `platform_migrator` — DDL, used only by migration job.
- `platform_app` — DML on all tables except `UPDATE/DELETE` on `audit_log`, `tool_call_audit`, `run_messages`.
- Gateway connects as `platform_gateway` — `SELECT` on agents, agent_identities, runs, tools, agent_versions; `INSERT` on tool_call_audit.

## 5. Retention (configurable)

| Data | Default |
|------|---------|
| run_messages, run_steps (content) | 90 days, then purged (run row kept with usage/status) |
| tool_call_audit, audit_log | 1 year |
| archived agents | identity client deleted from Keycloak 30 days after archive |
| Redis streams | 24 h |
| Langfuse | governed by Langfuse retention setting (set to match 90 days) |
| idempotency_keys | 24 h |
| jobs_dead | 30 days |
| outbox (delivered) | 7 days |

Implemented at M9 ([runbooks/retention.md](runbooks/retention.md)): the worker's sweeper leader purges `idempotency_keys` and `jobs_dead` hourly as `platform_app`. Content, audit and archived-agent retention run as `platform_migrator` through `platformctl retention` (scheduled daily), because `run_messages`, `audit_log` and `tool_call_audit` are append-only for the application role. `runs.input`/`output` are kept with the run row.
