# 10 — Decisions (ADRs) & Open Questions

Format: context → decision → consequences. Status of all: **Proposed** (pending review) unless noted.

## 1. Architecture Decision Records

### ADR-001 — Rust (Cargo workspace) — *revised 2026-11-27: was TypeScript*
- **Context:** Reviewer decision to build in Rust. Workload is I/O-bound (waiting on LLMs), so the gains are safety, small static binaries, low memory, and strong typing at security boundaries (gateway, token handling) rather than raw speed.
- **Decision:** Rust stable, edition 2024, tokio + axum + sqlx; one Cargo workspace with three service binaries and a CLI.
- **Consequences:** No official Rust SDKs for Ollama, Anthropic, Langfuse or the Keycloak admin API, so we write thin typed HTTP clients for each (scoped to the endpoints we use, tested with `wiremock`). Slower iteration than TS; compile-time-checked SQL and types offset some of that. The repo was renamed from `ts-agent-identity` to `agent-platform` (Q14).

### ADR-002 — Own agent loop behind a provider-neutral `LlmProvider` trait; Ollama default, Claude optional — *revised*
- **Context:** Claude may not be available to every deployment (no API key, data-residency, cost). Ollama runs open-weight models locally with no key.
- **Decision:** The platform owns the agent loop. LLM access goes through `trait LlmProvider` with a canonical conversation model. Ship two adapters: **`ollama` (default provider)** and **`anthropic` (enabled only when `ANTHROPIC_API_KEY` is set)**. Each agent version names its provider + model.
- **Consequences:** Loop logic is provider-neutral and testable with a fake provider. Adapters handle wire-format differences (tool-call ids, tool-result grouping, reasoning blocks, stop reasons). Local models are weaker at multi-step tool use than frontier models — agent quality depends on the model chosen; evaluations make that visible. Hosted agent services (e.g. Claude Managed Agents) are out of scope because every tool call must pass through our gateway.

### ADR-003 — Manual loop (no framework)
- **Decision:** A ~200-line loop in `apps/worker/src/runner` with explicit per-turn persistence, cancellation (`tokio_util::sync::CancellationToken`), limit checks, gateway calls, and tracing. No agent framework crate.
- **Consequences:** Full control and testability; we own correctness of stop-reason and tool-result handling per provider (doc 03 §5).

### ADR-004 — One Keycloak confidential client per agent
- **Alternatives:** (a) one shared "agents" client with an `agent_id` claim — can't scope/revoke per agent in Keycloak; (b) agents as Keycloak *users* — wrong grant type, mixes humans and machines; (c) **one client per agent with service account** — native client-credentials, per-agent scopes, per-agent disable, per-agent Keycloak audit events.
- **Decision:** (c).
- **Consequences:** #clients = #agents (fine into the thousands; `⚠ VERIFY` behavior at 10k+). Needs a provisioner with client-management rights (hardening in doc 02 §9).

### ADR-005 — Postgres is the source of truth for agent definitions
- **Decision:** Agent versions (incl. system prompts, provider, model) live in Postgres, immutable and hashed. Langfuse gets `config_hash`/version as trace metadata.
- **Consequences:** One source of truth tied to identity/scope sync. Optional later: mirror prompts into Langfuse prompt management.

### ADR-006 — Separate tool-gateway service as the enforcement point
- **Decision:** Tools execute only in `tool-gateway`, which authorizes purely from presented tokens + platform state.
- **Consequences:** One extra hop per tool call; a buggy loop or a prompt-injected model still can't exceed agent scopes; reusable by externally hosted agents later.

### ADR-007 — Postgres job queue (`SKIP LOCKED`) — *revised: was BullMQ*
- **Alternatives:** `apalis` crate; Redis streams; Temporal.
- **Decision:** Own small queue in `crates/queue` over a `jobs` table: enqueue in the same transaction as the run insert, claim with `FOR UPDATE SKIP LOCKED`, lease + heartbeat, delayed retry, `LISTEN/NOTIFY` to wake idle workers.
- **Consequences:** Atomic "run created ⇔ job exists", no extra infra, easy to inspect with SQL. Throughput is ample for agent workloads (hundreds of jobs/s). Redis stays only for ephemeral data (events, cancel, rate limits). Temporal remains the path if resumable long-running agents become a requirement.

### ADR-008 — Delegation via platform-api token exchange + dual-token gateway check
- **Context:** Keycloak standard token exchange requires the subject token's audience to include the requester; user tokens target `platform-api`.
- **Decision:** `platform-api` exchanges the user token for a downscoped `tool-gateway` token; the worker presents agent token + delegated token; the gateway checks both.
- **Consequences:** No per-agent audience mappers on user tokens; delegated runs limited by exchanged-token lifetime (Q6).

### ADR-009 — Client secret (encrypted) for MVP, `private_key_jwt` later
- **Decision:** MVP uses Keycloak-generated client secrets, AES-256-GCM encrypted with an env KEK. Phase 2: `private_key_jwt` with keys in KMS/Vault transit.

### ADR-010 — Langfuse via OpenTelemetry (OTLP) + REST — *revised (M5: in-house OTLP/JSON exporter instead of the OTel SDK)*
- **Decision:** Agent-level spans go through a **dedicated** OTel `TracerProvider` exporting OTLP/HTTP to Langfuse's OTel endpoint, behind a `RunTrace` facade. Infra tracing (HTTP/SQL spans) uses a separate pipeline and never goes to Langfuse. Scores, score configs, datasets and dataset-run links use Langfuse's public REST API via a thin client, through an outbox.
- **Consequences:** No dependency on a Langfuse Rust SDK; Langfuse outages don't affect runs. We depend on Langfuse's OTel attribute mapping, which must be verified at M5.

### ADR-011 — Cross-platform `platformctl` instead of shell scripts — *new*
- **Decision:** Bootstrap, login, smoke tests, model pulls and dev-secret generation are subcommands of a Rust CLI.
- **Consequences:** Identical dev experience on Windows/macOS/Linux; one more binary to maintain.

## 2. Open questions

Defaults shown are what the docs currently assume. Please answer or accept.

| # | Question | Default assumed |
|---|----------|-----------------|
| Q1 | ~~Implementation language~~ | **Decided: Rust** |
| Q2 | ~~Is delegated (on-behalf-of-user) mode required in MVP?~~ | **Decided: yes**, implemented as M8 (2026-11-29) |
| Q3 | Single-tenant MVP OK? (Multi-tenant later via Keycloak Organizations + `tenant_id`.) | Single-tenant; `owner_sub` per agent |
| Q4 | Will agents ever run **outside** the platform and need exported credentials? | Not in MVP |
| Q5 | Which external systems should the first registered HTTP tools target? | None; built-ins only |
| Q6 | Max duration for delegated runs (token lifetime)? | 5 min default, ≤ 15 min; no refresh |
| Q7 | Judge model for LLM-as-judge? | `JUDGE_PROVIDER=ollama`, `JUDGE_MODEL` = Ollama default model; switch to Claude when available for higher-fidelity judging |
| Q8 | Langfuse self-hosted vs Langfuse Cloud outside dev? | Self-hosted in compose; either works by config |
| Q9 | Production target and secret manager? | K8s + KMS assumed (doc 08 §5); not built in MVP |
| Q10 | Minimal web UI later, or API + Swagger + Keycloak/Langfuse UIs only? | API-only |
| Q11 | Retention requirements? | 90 days content, 1 year audit |
| Q12 | Human approval for write-side-effect tools in Phase 2? | Yes |
| Q13 | ~~Other LLM providers~~ | **Decided: Ollama default, Claude as second adapter.** More providers (e.g. OpenAI-compatible endpoints) can be added as adapters later |
| Q14 | ~~Rename the repo~~ | **Decided: `agent-platform`** (revised 2026-11-29; was `agent-identity-platform`). Docs, CLI and the Compose project use "Agent Platform" / `agent-platform` |
| Q15 | ~~Default Ollama model~~ | **Decided: `OLLAMA_DEFAULT_MODEL=qwen3:8b`** (tool-capable; slow on CPU, comfortable on an 8 GB GPU). The M4 spike still confirms tool calling works with it |
| Q16 | ~~Where Ollama runs~~ | **Decided: on the host** (`OLLAMA_BASE_URL=http://localhost:11434` for binaries on the host, `http://host.docker.internal:11434` from containers). The compose `ollama` profile stays as an option for CI/Linux |

## 3. Implementation findings

### M0 (2026-11-27)

| Finding | Effect on the design |
|---------|----------------------|
| Langfuse's reference self-hosting compose now ships **v4** (`docker.langfuse.com/langfuse/langfuse:4`), not v3. | Compose uses v4; docs 01, 06, 08 and README updated. |
| Direct OTLP ingestion needs header `x-langfuse-ingestion-version: 4` in addition to Basic auth; path `/api/public/otel/v1/traces`; HTTP/JSON or HTTP/protobuf, no gRPC. | Doc 06 §3 updated; `platformctl langfuse check` sends it. M5 exporter must add the header. |
| Keycloak imports realm files only when named `<realm>-realm.json`, and skips the import if the realm already exists. | File renamed to `infra/keycloak/agents-realm.json`. Realm changes after first start go through `platformctl bootstrap` (idempotent Admin API calls), not by editing the import file. |
| Defining `clientScopes` in a realm import risks losing Keycloak's built-in scopes (e.g. `basic`, which adds `sub`). | Realm file holds realm settings, roles and system clients only; bootstrap upserts the platform's scopes, mappers, secrets and dev users. |
| Keycloak 26.x: `KC_BOOTSTRAP_ADMIN_USERNAME/PASSWORD`, `KC_HOSTNAME` (full URL) + `KC_HOSTNAME_BACKCHANNEL_DYNAMIC=true`, health on management port 9000. | Compose follows this; doc 08 §4 updated. |
| Ollama 0.40 `/api/tags` already returns per-model `capabilities` and `details.context_length`. | `platformctl models list` and bootstrap use it, falling back to `/api/show` for older servers. M4's capability check can do the same. |
| Compose reads `.env` from the compose file's directory, not the repo root. | Commands pass `--env-file .env`. |
| Langfuse v4 self-hosted runs in **events_only** mode: `GET /api/public/traces`, `/api/public/traces/{id}` and `/api/public/observations` return an error telling clients to use OTLP. Spans land in ClickHouse `events_core`/`events_full`; the read path is `GET /api/public/v2/observations?traceId=…`. `POST /api/public/scores` still works. | `platformctl langfuse check` polls v2 observations. **M5/M6 must re-check** every Langfuse read endpoint doc 06 relies on (trace lookups, dataset-run links, score queries) against v4 before building on it. |
| Bootstrap re-run hit `409 Conflict` when a scope was already a realm default. | Treated as success; bootstrap verified idempotent on a second run. |
| New stable error code `not_ready` for `/readyz` 503s. | Added to doc 04 §2.3. |
| New settings `API_BIND`, `GATEWAY_BIND`, `WORKER_ADMIN_BIND`, `DATABASE_MIGRATOR_URL`, `DEV_USER_PASSWORD`, `KEYCLOAK_ADMIN_PASSWORD`. | Added to doc 08 §5. |
| The dev machine had no Rust toolchain or C++ build tools. | Added `dev.sh`, which runs cargo inside the `rust:1` image. |

### M1 (2026-11-27)

Full results: [`docs/spikes/keycloak.md`](spikes/keycloak.md).

| Finding | Effect on the design |
|---------|----------------------|
| A realm-default `principal_type=user` mapper **overrides** a client-level `principal_type=agent` mapper. | `principal_type=user` moved to `platform-api-audience` (humans/services only); new shared scope `agent-principal` sets `agent` (doc 02 §2.3). |
| The provisioner (`manage-clients`) gets **403** creating protocol mappers. | Agent clients have no per-client mappers. `agent_id` is derived from `azp` = `agent-<id>`; the `agent_id`/`agent_owner` claims are dropped; owner comes from Postgres (doc 02 §3.2, doc 03 §6.2). |
| Keycloak 26.8 Admin API requires audience `<host>/admin/realms/<realm>`; built-in scope `kc-admin-api` provides it. | Bootstrap attaches `kc-admin-api` to `platform-provisioner`. |
| Unassigned/removed optional scope → whole token request fails with `400 invalid_scope`. No `scope` param → no optional scopes. | Worker always sends the version's scopes and maps `invalid_scope` → `identity_scope_mismatch`. |
| Disabled client → `401 invalid_client`; rotated secret → `401 unauthorized_client`. | Both map to `identity_disabled`. |
| Service-account tokens carry `client_id` but no `preferred_username`. | Principal derivation uses the `client_id` claim (doc 02 §5.1). |
| `aud` is a plain string when there is one audience. | Verifier accepts string or array (jsonwebtoken does). |
| The provisioner can modify system clients such as `platform-api`. | The code guard (doc 02 §9, mitigation 3) is mandatory from M2. |
| Spike runs against the compose Keycloak, not Testcontainers. | Deviation recorded in doc 09 M1; CI must start the compose `infra` profile + bootstrap. |
| `jsonwebtoken` 12 needs an explicit crypto backend. | `rust_crypto` feature (pure Rust; no C toolchain). |
| New error code: none. New action names for `/v1/me` `permissions`: `read_self`, `read_catalog`, `create_agent`, `manage_agent`, `manage_identity`, `manage_tools`, `run_agent`, `read_run`, `read_run_content`, `manage_run`, `use_thread`, `read_datasets`, `write_datasets`, `manage_evaluation`, `read_evaluations`. | Listed here; doc 04 §9 `/v1/me` refers to them. |

### M2 (2026-11-27)

| Finding / decision | Effect |
|--------------------|--------|
| Superseded versions stay runnable when pinned, but doc 02 §3.3 excluded them from the ceiling — their runs would have failed with `invalid_scope`. | Ceiling = scopes of all **non-retired** versions (doc 02 §3.3 revised). |
| Identity rows exist before Keycloak is called. | New identity status `provisioning` (doc 05). |
| A Keycloak failure while syncing the ceiling after `POST …/versions` or `…/retire`. | The version change is kept; the identity becomes `drifted` and the reconciler re-syncs (doc 02 §3.3). |
| Provisioning saga. | DB insert (`provisioning`) → Keycloak create → read secret/service account → encrypt + DB commit (`active`). Failure after create deletes the client; a DB failure after Keycloak success deletes the client too. Agent and identity end `provisioning_failed`; API returns `502 identity_provisioning_failed`. |
| Guard (doc 02 §9 mitigation 3) implemented in `keycloak_admin::provisioner`: every operation on an existing client checks `clientId` starts with `agent-` and `platform.managed=true`. | Tested with wiremock (rotation of `platform-api` refused). |
| Secrets: AES-256-GCM, `nonce ‖ ciphertext ‖ tag`, **agent id bound as associated data**, so a ciphertext copied to another row will not decrypt. | `crates/core::crypto`. |
| Tool `config` validation is a minimal schema check (required keys, unknown keys, basic types/ranges). | Full JSON Schema validation arrives with the gateway (M3). |
| `require_evaluation_id` on publish returns `422` until evaluations exist (M6). | — |
| The gateway cache bust on disable (Redis `agent.disabled`) needs the gateway. | Deferred to M3; disable already blocks new tokens at Keycloak. |
| Built-in tools' Keycloak scopes are created by `platformctl bootstrap`, not by the provisioner. Whether `manage-clients` may **create client scopes** is untested. | **M3 must verify** before registering HTTP tools via the API (may need `manage-realm`, or a bootstrap-time/admin-only path). |
| OpenAPI (`utoipa`, `ToSchema` on DTOs) is not generated yet. | Deferred: add with M3's gateway contract or at M9 at the latest. `CLAUDE.md` convention not yet met for DTOs. |
| Idempotent replay of *error* responses stores `{code, detail}` only, not the full problem body. | Acceptable for MVP; revisit if clients rely on replayed error details. |
| Crate versions: `sqlx` stays on 0.8 (0.9 exists); `aes-gcm` 0.11, `sha2` 0.11. | `.sqlx/` committed; `./dev.sh` builds with `SQLX_OFFLINE=true`. |
| Migrations run as `platform_migrator` via `platformctl migrate` (also bootstrap step 2). The append-only rule on `audit_log` is enforced by grants and tested. | — |

### M3 (2026-11-27)

| Finding / decision | Effect |
|--------------------|--------|
| Provisioner may create/delete plain client scopes (not ones with mappers). | Registered HTTP tools get their `tool:<name>` scope through the API (doc 02 §9 note; spike #16). |
| Calculator: own ~150-line recursive-descent parser (numbers, `+ - * / % ^`, parentheses, unary minus; `-2^2 = -4`) instead of `meval`/`evalexpr`. | No identifiers or functions exist at all, so nothing but math can be expressed; depth and length bounded. |
| SSRF: any DNS answer in a blocked range rejects the host (not just the first one); IPv6 forms embedding IPv4 (mapped, compatible, NAT64, 6to4) are checked against the IPv4 rules; Teredo is blocked; IP-literal URLs never match a domain allowlist. | `crates/tools::net`. One DNS lookup per hop, connection pinned to it; redirects re-vetted (max 3). |
| HTML → text uses a small built-in stripper (scripts/styles/comments removed, entities decoded), not `html2text`. | Fewer dependencies; enough for model consumption. |
| Tool config and input validation use `jsonschema` 0.63 **without default features**, so remote `$ref`s are never fetched. | Replaces M2's minimal config check. |
| Time zones via `jiff` 1.x with the bundled tz database. | Works the same on Windows and Linux images. |
| `runs` table created in full (doc 05 shape) now, plus `allow_side_effects`. | M4 adds no `runs` columns. |
| Gateway reads `mode`/`source`/`allow_side_effects` from the run row; headers are informational only. | Tokens + platform state are the only authorization inputs (CLAUDE.md). |
| Redis client: `redis` 1.x (`tokio-comp`, `aio`). | Used by the gateway (subscribe) and API (publish). |
| HTTP tools: `GET`/`DELETE` send scalar input as query parameters, other methods as a JSON body; no redirects followed. | doc 03 §6.4 left this open. |
| `cargo deny`: `MIT-0` (borrow-or-share) and `BSL-1.0` (xxhash-rust), both permissive and OSI-approved, arrive via `jsonschema`. | Added to `deny.toml` allow list. |

### M4 (2026-11-27)

| Finding / decision | Effect |
|--------------------|--------|
| Ollama 0.40 spike (`docs/spikes/ollama.md`): ids supplied, parallel calls one per chunk, `tool_call_id` + `tool_name` on results, `done_reason` `stop`/`length`, 404 for unknown models, **silent truncation beyond `num_ctx`**. | Adapter per doc 03 §5.4 (updated); recorded NDJSON fixtures drive the adapter tests. `think` remains `⚠ VERIFY`. |
| Real smoke with `qwen2.5:3b` passed (calculator via gateway, `http_fetch` of example.com, kill switch). The 3B model typed `1234 * 678` for `1234 * 5678`. | Smoke asserts platform behaviour (tool called, answer relays the tool result) and warns on model mistakes. Confirms Q15: use ≥ 7B tool models (`qwen3:8b`) for real agents. |
| The agent loop is provider-neutral and I/O-free (traits for provider, tool runner, recorder). | Every stop variant, limit, repair and cancel path is unit-tested with `FakeProvider`, no DB. |
| No `async_trait` crate: traits return boxed futures. | One less dependency; same ergonomics for `dyn` use. |
| **Deviation:** the identity reconciler still runs inside the API (interval task) instead of the worker's maintenance queue. | It needs the provisioner/Keycloak wiring that lives in the API; moving it is M9 hardening. The worker's leader-elected sweeper exists (`pg_try_advisory_lock`). |
| A dead worker's runs are swept only while some worker is alive. | ≤ ~45 s with ≥ 2 workers; with a single worker, on its restart. |
| One active run per thread enforced by a partial unique index (not only a check). | Race-free `409 thread_busy`. |
| Rate limiter fails open when Redis is down. | Redis stays non-critical (doc 05 §3). |
| SSE synthesizes the terminal event from the DB when the Redis stream has expired (24 h). | Late subscribers still get a terminal event. |
| `platformctl smoke` asserts no Langfuse trace yet. | Added with M5. |

### M5 (2026-11-28)

Full results: [`docs/spikes/langfuse.md`](spikes/langfuse.md).

| Finding / decision | Effect |
|--------------------|--------|
| Langfuse 4.88 accepts OTLP/HTTP **JSON** and keeps the caller's `traceId`. | **ADR-010 revised:** `crates/observability` ships its own ~200-line batch exporter (bounded drop-oldest queue, background POSTs) instead of the `opentelemetry*` crates. Same separation from infra tracing, same `RunTrace` facade; no OTel SDK API churn, trivial deterministic trace ids and an in-memory test sink. |
| Trace id = the run id's UUID as 32 hex (already stored at M4), not `sha256(run_id)[:32]`. | Doc 06 §3.1 updated. |
| `langfuse.observation.completion_start_time` is not mapped (any encoding). | First-token latency is generation metadata (`first_token_ms`). |
| Trace-level attributes are mapped per span. | Repeated on every span (also what Langfuse recommends for filtering). |
| Generation input = messages new since the previous turn; output = the assistant message. | No quadratic trace growth (verified in the e2e test). |
| Tool observation output is the step's 2 000-char preview (the facade caps at 10 KB). | Full tool output stays in `run_messages` (owner-only). |
| v2 read API needs explicit `fields=` groups. | Smoke and tests request `core,basic,io,usage,model,metadata`. |
| Chaos: Langfuse refusing connections, and a black-hole address, did not fail runs or add measurable latency. | Export is fire-and-forget into the queue; failures are counted and logged at powers of two. |
| New settings `LANGFUSE_PROJECT_ID` (trace URLs in API responses) and `PLATFORM_RELEASE`. | Doc 06 §7. |

### M6 (2026-11-28)

Full results: [`docs/spikes/langfuse.md`](spikes/langfuse.md) (#11–17).

| Finding / decision | Effect |
|--------------------|--------|
| A client-supplied score `id` is an upsert (last write wins). | Every score is sent with a deterministic id (`<run_id>-<score name>`, or the feedback id), so outbox retries never duplicate. |
| Score reads (`/api/public/scores`, `/v2/scores`) and dataset-run reads return 404 in events_only mode. | Our DB is the source of truth for API reads (`evaluation_items.scores`, `feedback`). `GET /v1/evaluations/compare` is computed locally. Live checks read ClickHouse `default.scores`. |
| Score configs are descriptive: scores are validated against a config only when `configId` is sent, and we never send one. | Bootstrap registers all 20 platform score names. `tool_called:<name>` names stay dynamic. |
| The model list is paginated behind Langfuse's built-in definitions, and a duplicate `modelName` returns 400 "already exists". | Bootstrap treats that 400 as "present". Only a zero-cost `ollama-local` pattern is registered; Anthropic prices come from Langfuse's built-in definitions, so we don't keep a second copy of them. |
| **Deviation:** automatic scores are queued directly into the outbox after `finalize` (and by the sweeper), not via a `scoring` job. | One less hop with the same durability: the outbox is the durable step. The `scoring` queue carries online judge jobs (`judge_run`, sampled by `tracing.judge_sample_rate`). |
| **Deviation:** `Scorer` is synchronous (deterministic scorers are pure). The LLM judge is a separate async `JudgeRunner`, referenced in specs as `{id: "llm_judge", params: {rubric}}`. | No `async_trait`; scorers are trivially unit-testable. |
| A judge with an invalid verdict twice is recorded as **missing**: `null` in `evaluation_items.scores` plus a `scorer_errors` entry, with no Langfuse score. Aggregates report `count` and `missing` separately. | Satisfies "never fabricated". A failed run scores 0 on judges without a model call (doc 06 §5.2). |
| Judge prompts wrap the graded material in `<data>` tags and say it is data, not instructions. | Mitigates prompt injection from agent output into the judge. Snapshot-tested (`insta`). |
| Evaluation runs are ordinary runs (`source=evaluation`, tag `eval:<id>`, priority 200 behind interactive runs, `initiated_by.type = "evaluation"` with the creator's `sub`). | The same identity, gateway and tracing as production. The gateway's existing check 8 blocks write tools unless `allow_side_effects`. That needs the new admin-only policy action `AllowEvalSideEffects`. |
| The evaluation job is resumable: idempotent item inserts, and every tick re-reads state. Shutdown releases the job, which is re-claimed after its lease. | No duplicate runs per item (item→run link set in the run's transaction). |
| `feedback` has no `langfuse_score_id`/`synced_at` columns: the Langfuse score id *is* the feedback id, and delivery state lives in the outbox row. | Doc 05 updated. |
| Bug fixed: agents without tools could not run. An empty `scope=` form field is rejected by Keycloak as `invalid_scope`. | `scope` is omitted when no tool scopes are requested (regression covered by the evaluation cancel e2e). |
| Evaluation `langfuse.url` is `null`. | Dataset-run links need Langfuse's internal dataset id. The dataset run name is returned instead. |

### M7 (deferred 2026-11-29)

M7 (Claude adapter) is postponed until an Anthropic API key is available: its acceptance criteria include a real-key `platformctl smoke --provider anthropic` and an Ollama-vs-Claude evaluation. M8 does not depend on it and was implemented first. Resume M7 before M9.

### M8 (2026-11-29)

Full results: [`docs/spikes/keycloak-token-exchange.md`](spikes/keycloak-token-exchange.md).

| Finding / decision | Effect |
|--------------------|--------|
| Standard token exchange is off by default (client attribute `standard.token.exchange.enabled`); `audience=tool-gateway` needs `tool-gateway-audience` on the requester; delegable `tool:*` scopes must be optional scopes of the requester. | `platformctl bootstrap` configures `platform-api` accordingly (doc 02 §7.4). |
| Keycloak does not gate optional scopes by user roles (a viewer can exchange for `tool:echo`). | Role rules live in `can(DelegateTool)` (new policy action: users only, `agent-operator`+, plus the tool's `required_role`) and in gateway check 7. |
| Exchanged tokens have `realm_access` but no flat `roles` and no `principal_type`. | `platform-principal` added as a default scope of `platform-api`; check 7 rejects `principal_type=agent`. |
| **Deviation (guard exception):** registering a delegable tool must attach its scope to `platform-api`, a system client the provisioner guard otherwise never touches. | `Provisioner::allow_delegation`: `tool:*` scopes only, configured requester only, which must carry `platform.system=true`. Verified live that `manage-clients` allows it; deleting the scope detaches it. FGAP v2 (M9) should keep this one permission. |
| **Deviation (check 7 stricter than doc 03 §6.2):** the delegated token must also have `azp = platform-api` and `sub = runs.initiated_by_sub`, and a delegated token on an autonomous run is denied. | A user's delegated token cannot be replayed on another user's run, and agent tokens or other clients' tokens never pass as delegated. `RunForGateway` gained `initiated_by_sub`. |
| **Deviation:** built-in tools are now delegable (`{allowed: true, required_role: null}`; were `allowed: false`, which made delegated runs with built-ins impossible). | Upsert at API boot updates existing rows. None of them acts on user data; the delegated scope is still required. |
| Lifetime: exchanged tokens live 300 s (realm default) and come without a refresh token. | `timeout_seconds` clamped to `expires_in − 30 s`; < 10 s left → `422 delegation_not_allowed`. Long delegated runs remain out of scope (Q6). |
| Custody: sealed with the agent-secret KEK (AAD `delegated:<run_id>`, so neither another run's key nor an agent-secret ciphertext opens), stored before the run row commits (no run without its token), deleted by the worker when the run ends. | New run error `delegation_expired` when the worker finds no token. Redis is required for delegated runs (`500` at submission without it), still optional for everything else. |
| Exchange error shapes (all `invalid_request` for a bad subject, `access_denied` for a wrong audience, `invalid_scope`, `unauthorized_client`, `invalid_client`). | Mapped in `crates/auth::token_exchange` to `401` / `422` / `502` (spike table). |
| Logs: the delegated token is held only as `Secret` (redacted `Debug`/`Display`), and Keycloak's `error_description` (logged on failure) never echoes it. | No log-scraping test; Postgres, Redis-after-run and trace absence are asserted by the e2e test. |

### M9 — hardening (2026-11-29, partial)

M7 is still deferred (no Anthropic key), so hardening ran before it.

| Finding / decision | Effect |
|--------------------|--------|
| **Prod config guard rails** | `PLATFORM_ENV=prod` rejects dev placeholders (`dev-…`, `__GENERATE…`), secrets under 16 chars (incl. DB/Redis URL passwords), a constant-pattern KEK, non-`https` `KEYCLOAK_ISSUER`/`PUBLIC_BASE_URL`, and Swagger UI. Messages name the variable, never the value (doc 07 §4). |
| **HTTP hardening** in `server::with_standard_layers` | 1 MiB body limit (`413`, problem+json through `ApiJson`), `nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, restrictive CSP, `Cache-Control: no-store` unless a handler set one (SSE). |
| **Metrics: in-house registry** (`crates/core::metrics`) instead of `metrics` + `metrics-exporter-prometheus` | Same reasoning as ADR-010's exporter: counters and gauges are about 150 lines; no new dependencies to vet. `/metrics` on the gateway and worker admin ports always; on the API only with `API_METRICS_ENABLED` (default off in prod, since the port is public). Label values come from bounded sets: the gateway labels `tool` only on allowed calls, because tool names in denied requests are caller-controlled. |
| **Reconciler stays in the API**, now leader-elected (`pg_try_advisory_lock`) | Reverses the M4 plan to move it to the worker: only the API holds `KEYCLOAK_PROVISIONER_CLIENT_SECRET`, and moving the reconciler would give the worker (which runs untrusted model output) client-management rights. With N API replicas only one reconciles. |
| **FGAP v2 not adopted; fallback alert implemented** | Every API replica fingerprints security-relevant fields of the three system clients and alerts on change (doc 02 §9). Limits: the baseline is per process (reset on restart), it polls every 5 min, and it doesn't say who made the change (use Keycloak admin events). FGAP v2 still needs a spike that keeps M8's `allow_delegation` permission. |
| **Retention split by DB privilege** | App-role housekeeping (idempotency keys 24 h, dead jobs 30 d) runs on the worker's sweeper leader. Content/audit/archived-agent retention is `platformctl retention`, which runs as `platform_migrator`, so the append-only grants on `run_messages`, `audit_log` and `tool_call_audit` stay intact (verified: migrator `DELETE` allowed, app role denied). Archived agents: Keycloak client deleted through the guarded provisioner, ciphertext wiped, `identity.delete` audit row. |
| **KEK rotation needs a window** | `SecretBox` holds one KEK, and ciphertexts with another `kek_id` fail. The runbook re-encrypts by rotating every agent's credentials with workers paused. Dual-KEK / KMS envelope encryption stays Phase 2 (ADR-009). |
| Bug fixed: online judges written as `llm_judge:<rubric>` (the form doc 03 §1 documents) were skipped as unknown | `judges::find` accepts both `helpfulness` and `llm_judge:helpfulness`. |
| `platformctl` help text: `login`'s description was attached to `migrate` | Fixed. |
| **Open: OpenAPI** | `utoipa` generation (deferred since M2) is still missing, so the "OpenAPI diff vs doc 04" AC can't be met. Doc 04 carries a status note; the User Guide documents the API as implemented. |
| Verification | Unit tests, clippy, every live suite (`--ignored` api, db, gateway, worker, queue against the compose stack) and `scripts/smoke-stack.sh --model qwen2.5:3b` (real Ollama: calculator, `http_fetch`, delegated run, Langfuse trace + scores, kill switch) pass on the hardened build. |
| Docs | New `docs/guide/` (User Guide, Use cases) and runbooks: secret rotation, disable agent, compromised agent/system-client alert, Ollama capacity, retention, monitoring. |

