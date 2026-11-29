# 09 — Implementation Plan

Milestones are sequential; each ends with green CI and a short demo. Each is sized for one focused implementation session (or a small PR series). **Do not start a milestone until the previous one's acceptance criteria pass.**

Legend: **AC** = acceptance criteria (all must be true), **T** = required tests.

---

## M0 — Workspace scaffold & infrastructure

**Scope**
- Cargo workspace per doc 01 §4; `rust-toolchain.toml`; workspace-level dependency versions and lints (`[workspace.lints]`: `unsafe_code = "forbid"`, clippy pedantic subset); `deny.toml`.
- `crates/core`: typed config loader (doc 08 §5), TypeID helpers, `ApiError` → problem+json (`IntoResponse`), `tracing` subscriber setup.
- `infra/docker-compose.yml` (doc 08 §2) incl. `ollama` profile; Postgres init SQL (DBs + roles); Keycloak realm import `agents-realm.json` (realm settings, roles, system clients; scopes, secrets and dev users are applied by `platformctl bootstrap`); Langfuse headless init.
- `apps/platformctl` with `dev-secrets`, `login`, `bootstrap` (steps that exist so far), `models list|pull`.
- Skeleton binaries `platform-api`, `tool-gateway` (axum, `/healthz`, `/readyz`) and `platform-worker` (starts, health endpoint on an admin port).
- `Dockerfile` (cargo-chef, `BIN` arg); `.env.example`.

**AC**
- From a clean clone: `platformctl dev-secrets`, `docker compose -f infra/docker-compose.yml --env-file .env --profile infra up -d`, `platformctl bootstrap` succeed (on Windows and Linux).
- `platformctl login dev-developer` prints a token with `aud ∋ platform-api` and `iss == KEYCLOAK_ISSUER`.
- `platformctl models list` shows the local Ollama models.
- Langfuse UI reachable at :3000; a test span sent by a tiny `platformctl langfuse check` appears as a trace (proves the OTLP endpoint + auth early).
- `cargo clippy -- -D warnings` and `cargo deny check` clean.

**T** config loader unit tests; health route tests.

---

## M1 — Auth foundation + Keycloak identity spike

**Scope**
- `crates/auth`: JWKS cache, JWT verification (`jsonwebtoken`), `Principal` extractor, `can()` policy + matrix, `GET /v1/me`.
- Keycloak token client (client credentials, in-memory cache keyed by agent + scope set).
- **Identity spike tests** (against the compose Keycloak after `platformctl bootstrap`, `#[ignore]`d by default; CI starts the compose `infra` profile — deviation from Testcontainers: the realm needs bootstrap's Admin-API setup, which a bare container lacks) proving every `⚠ VERIFY` in doc 02 §3–4: create agent-style client via Admin REST with mappers & optional scopes; client-credentials with a requested subset of scopes; behavior when requesting an unassigned scope; per-client token lifespan attribute; disable → `invalid_client`/`unauthorized_client`; secret regeneration. Record findings in `docs/spikes/keycloak.md`; update doc 02 if reality differs.

**AC**
- `/v1/me` returns the right principal for user and service tokens; agent tokens get 403.
- Policy matrix test generated from doc 04 §10 passes.
- Spike suite green; notes committed.

**T** JWT negative cases (doc 07 §6); policy matrix; spike integration tests.

---

## M2 — Agents, versions, identity provisioning

**Scope**
- `crates/db`: migrations + repositories for agents, agent_versions, agent_identities, tools, audit_log, idempotency_keys.
- `crates/keycloak-admin`: `provision_agent`, `sync_agent_scopes`, `rotate_secret`, `set_enabled`, `delete_client`, `ensure_tool_scope`; guard (only `agent-*` + `platform.managed`). Admin token via `platform-provisioner` client credentials.
- AES-256-GCM secret encryption with KEK id.
- Endpoints: doc 04 §4, §4.1, §4.2 (incl. token-preview), §5 read endpoints; built-in tool upsert at boot; idempotency middleware; audit log writes.
- `crates/llm` provider registry with **model validation only** (Ollama `/api/tags`, `/api/show`; Anthropic allowlist) so agent create/version validate provider + model; `GET /v1/providers`.
- Reconciler (temporary API-side interval until the worker queue exists in M4).

*Status (2026-11-27): done.* Notes and deviations are in doc 10 §3 (M2). Repository and end-to-end tests run against the compose stack (`#[ignore]`d by default): `scripts/in-network.sh cargo test -p platform-db -p platform-api -- --ignored --test-threads=1`.

**AC**
- Creating an agent creates exactly one Keycloak client with expected mappers, default scopes and optional scopes = its tools.
- Creating v2 with an extra tool adds the scope; retiring it removes the scope.
- Rotate → old secret fails at Keycloak, new works. Disable → token acquisition fails.
- Simulated Keycloak 500 mid-provisioning leaves no orphan client; agent `provisioning_failed`; reprovision fixes it.
- Creating an agent with a non-pulled or non-tool-capable Ollama model → `422 model_not_available`; with `provider: anthropic` and no key → `422 provider_unavailable`.
- `token-preview` returns claims (`principal_type=agent`, `azp`/derived agent id, scopes), never the token.
- Agent clients are created exactly as doc 02 §3.1 (revised): shared `agent-principal` scope, no protocol mappers, `fullScopeAllowed=false`; the provisioner refuses non-`agent-*` clients (doc 02 §9).

**T** repository tests (Postgres container); provisioner integration tests (Keycloak container); API tests incl. RBAC and idempotency; provider validation with `wiremock`.

---

## M3 — Tool gateway & built-in tools

**Scope**
- `crates/tools`: `ToolDefinition`, registry, built-ins (doc 03 §6.3), SSRF-safe fetch with IP pinning.
- `apps/tool-gateway`: `POST /v1/tool-calls` with the 10 checks (doc 03 §6.2), agent-status cache + Redis bust, `tool_call_audit`.
- Admin tool registration (doc 04 §5 write) incl. Keycloak scope creation; HTTP tool executor.
- DB: `runs` (minimal, for the run check), `tool_call_audit`.

**AC**
- With a real agent token from M2: allowed tool → 200; missing scope → 403 `scope_denied`; disabled agent → 403 (instant via pub/sub, ≤ 30 s without).
- SSRF matrix all blocked (incl. DNS rebinding test via a fake resolver); calculator rejects non-math input.
- Every request produces an audit row.

**T** one test per gateway check; SSRF matrix; tool unit tests.

*Status (2026-11-27): done.* `apps/tool-gateway/tests/gateway_e2e.rs` (10 live tests), `crates/tools` unit tests (SSRF matrix, DNS rebinding, redirects, calculator). Notes in doc 10 §3 (M3).

---

## M4 — Runtime: queue, agent loop, Ollama adapter, streaming

**Scope**
- `crates/queue`: Postgres job queue (doc 05 `jobs`, ADR-007) — transactional enqueue, SKIP LOCKED claim, lease/heartbeat, delayed retry, LISTEN/NOTIFY wake-up, dead-letter, leader-elected maintenance tick.
- `crates/llm`: canonical types, `LlmProvider` trait, `FakeProvider`.
- **Ollama spike first**: against a real local Ollama, confirm every `⚠ VERIFY` in doc 03 §5.4 (NDJSON fields, tool-call shape and ids, tool-result message fields, `done_reason` values, `/api/show` capabilities, `format` behavior). Record in `docs/spikes/ollama.md` and save recorded fixtures for tests.
- `crates/llm-ollama`: full adapter per doc 03 §5.4.
- `apps/worker`: run executor (doc 03 §4), limits, timeout, cancel, heartbeat + sweeper, graceful shutdown, per-agent and per-provider concurrency; move reconciler to maintenance queue.
- DB: runs (full), run_steps, run_messages, threads.
- API: doc 04 §6 (except feedback), §7; SSE via Redis streams; rate limiting.

**AC**
- With `FakeProvider`: multi-turn run with parallel tool calls → all results in one canonical tool message; history persisted; `succeeded`; events stream in order and replay with `Last-Event-ID`.
- Ollama adapter tests (wiremock + recorded NDJSON) cover: text answer, single and parallel tool calls, missing call ids, malformed tool arguments → repair → protocol error, `length` → `llm_max_tokens`, context overflow pre-check, connection refused → `llm_unavailable`, model not found.
- Each limit triggers the right error code; cancel works for queued and running runs; timeout aborts the in-flight stream.
- Killing the worker mid-run → `failed/worker_shutdown` within 60 s; run never executes twice.
- Real Ollama (manual/nightly): `platformctl smoke --provider ollama` succeeds using `calculator` and `http_fetch` against an allowlisted domain.
- Threads: second run sees the first run's history; concurrent run → 409; provider mismatch → 409.

**T** queue tests (concurrency: N workers, no double-claim); executor tests for every `Stop` variant; adapter tests; API integration tests; SSE test.

*Status (2026-11-27): done.* Ollama spike in `docs/spikes/ollama.md`; real smoke via `scripts/smoke-stack.sh --model qwen2.5:3b` passed. Deviations in doc 10 §3 (M4) — notably the reconciler still runs in the API.

---

## M5 — Langfuse tracing

**Scope**
- `crates/observability`: dedicated OTel `TracerProvider` + OTLP/HTTP exporter to Langfuse, `RunTrace` facade, `attributes.rs`, redaction, trace URL builder, no-op mode.
- Spike first: confirm Langfuse OTLP endpoint/auth, attribute mapping, deterministic trace id (doc 06 §3.2) — `docs/spikes/langfuse.md`.
- Instrument executor per doc 06 §3.1; trace id on the run and in API responses.

**AC**
- A run produces one Langfuse trace with root agent observation, one generation per turn (provider, model, usage, cost), one tool observation per call, identity event, correct tags/metadata/userId/sessionId.
- Stopping Langfuse does not fail or noticeably slow runs.
- Redaction test: seeded secrets never exported. `metadata_only` agents export no content.

**T** in-memory span exporter assertions; redaction fixtures; chaos test (Langfuse down).

*Status (2026-11-28): done.* Spike in `docs/spikes/langfuse.md`; `platformctl smoke` now also asserts the Langfuse trace. Deviations in doc 10 §3 (M5).

---

## M6 — Scores, feedback, datasets, evaluations

**Scope**
- Langfuse REST client (`langfuse_api.rs`), outbox + drainer, `platformctl langfuse bootstrap` (score configs, model definitions, smoke dataset).
- Automatic scores (doc 06 §4.1); feedback endpoint (§4.2).
- `crates/eval`: `Scorer` trait, deterministic scorers, LLM judges via the provider registry (`JUDGE_PROVIDER`/`JUDGE_MODEL`), judge tracing, online judge sampling.
- Dataset endpoints, evaluation job (doc 06 §5), compare endpoint, publish gate, side-effect blocking in eval runs.
- `docs/runbooks/langfuse.md` dashboards + judge calibration procedure.

**AC**
- Every terminal run gets automatic scores in Langfuse (integration test against compose, or a wiremock Langfuse in CI).
- Feedback appears as a Langfuse score with comment.
- Evaluation over the smoke dataset for two versions produces two dataset runs, aggregates in API, thresholds evaluated, compare shows per-item deltas.
- Invalid judge JSON → retry once → score recorded as missing (never fabricated).
- Publish with failing `require_evaluation_id` → 409.

**T** scorer unit tests; judge prompt snapshot (`insta`) + parse tests with `FakeProvider`; evaluation job integration test with fake provider and wiremock Langfuse.

*Status (2026-11-28): done.* REST spike in `docs/spikes/langfuse.md` (#11–17); `apps/worker/tests/runtime_e2e.rs` covers two-version evaluation, compare, publish gate, feedback, automatic scores, judge retry/missing, cancel and outbox backoff (wiremock Langfuse, `FakeProvider`). Runbook: `docs/runbooks/langfuse.md`. Deviations in doc 10 §3 (M6).

---

## M7 — Claude adapter (optional provider)

**Scope**
- `crates/llm-anthropic` (cargo feature `anthropic`): full adapter per doc 03 §5.5 over raw HTTP + SSE; pricing table; enabled only when `ANTHROPIC_API_KEY` is set.
- Verify against the current Anthropic Messages API docs (HTTP reference) before coding: headers/version, SSE event types, thinking + signature reassembly, `output_config`, refusal fallback shape.

**AC**
- Adapter tests (wiremock + recorded SSE): text, parallel tool calls, thinking blocks replayed verbatim on the next turn, `pause_turn`, `refusal`, `max_tokens`, 429/529 retry before first byte, 400 prompt-too-long → `llm_context_overflow`.
- No request ever contains `temperature`/`top_p`/`top_k`, `budget_tokens`, `thinking.type=disabled`, or forced `tool_choice` (asserted in tests).
- `platformctl smoke --provider anthropic` passes with a real key (manual/nightly).
- With no key: provider listed as disabled; everything else unaffected.
- An evaluation comparing an Ollama version and a Claude version of the same agent works end to end.

*Status (2026-11-29): deferred.* Skipped until an Anthropic API key is available (the real-key smoke AC cannot be met without one); M8 was implemented first. Resume M7 before M9.

---

## M8 — Delegated mode (cuttable)

**Scope**
- Spike: prove doc 02 §7 `⚠ VERIFY` items; `docs/spikes/keycloak-token-exchange.md`.
- Realm changes (standard token exchange on `platform-api`, `tool:*` optional scopes on `platform-api`), exchange in API, encrypted Redis cache, dual-token headers, gateway check 7, timeout clamping, audit `delegated_user_sub`, Langfuse metadata.

**AC**
- Delegated run where the user lacks the tool's required role → `403 delegation_denied` surfaced as an `is_error` tool result.
- Delegated token never in Postgres/logs/Langfuse.
- Gateway audit row shows both agent and user.

*Status (2026-11-29): done.* Spike in `docs/spikes/keycloak-token-exchange.md`. Live tests: `check7_delegated_tokens` and `delegable_tool_registration_attaches_scope_to_requester` (`apps/tool-gateway/tests/gateway_e2e.rs`), `delegated_run_dual_token_required_role_and_custody` and `delegated_run_without_token_fails_expired` (`apps/worker/tests/runtime_e2e.rs`). `platformctl smoke` includes a delegated run (step 4a); passed with real Ollama via `scripts/smoke-stack.sh --model qwen2.5:3b`. Deviations in doc 10 §3 (M8). Implemented before M7, which is deferred.

---

## M9 — Hardening & docs

**Scope**
- FGAP v2 restriction (or documented fallback guard + alert), prod secret checks, metrics, OpenAPI review vs doc 04, README quickstart (Windows + Linux), runbooks (rotate secrets, disable agent, compromised agent, Ollama capacity), retention jobs.

**AC**
- `platformctl smoke` green; OpenAPI diff against doc 04 reviewed; security tests (doc 07 §6) all present and green; a new dev reaches a successful Ollama-backed run in < 15 min from the README.

*Status (2026-11-29): partially done* (M7 is still deferred, so M9 ran before it). Done: prod secret/TLS checks, HTTP body limit and security headers, Prometheus metrics, leader-elected reconciler + system-client alert (FGAP fallback), worker housekeeping, `platformctl retention`, runbooks (secret rotation, disable agent, compromised agent, Ollama capacity, retention, monitoring), User Guide and Use cases. `platformctl smoke` passed on the hardened build (`scripts/smoke-stack.sh --model qwen2.5:3b`). Open: OpenAPI generation (so no diff against doc 04 yet) and the FGAP v2 spike. Details in doc 10 §3 (M9).

---

## Test strategy summary

| Layer | Tooling | Network |
|-------|---------|---------|
| Unit | `cargo test` / nextest | none |
| Integration | Testcontainers (Postgres, Redis, Keycloak) + `axum` in-process (`tower::ServiceExt::oneshot`) | local containers only |
| LLM adapters | `wiremock` with recorded Ollama NDJSON / Claude SSE fixtures | none |
| Loop | `FakeProvider` scripted turns | none |
| E2E smoke | `platformctl smoke` against compose + real Ollama (and Claude if configured) | nightly / manual |

Coverage target (`cargo llvm-cov`): ≥ 80 % lines on `crates/auth`, `crates/tools`, `crates/queue`, `crates/llm-*`, `apps/tool-gateway`, `apps/worker/src/runner`.

## Definition of done (every milestone)

- AC met; tests under **T** exist and pass; `fmt`, `clippy -D warnings`, `deny` clean.
- Docs updated where implementation diverged (note in doc 10 if a decision changed).
- No secrets in code, logs or fixtures (recorded fixtures scrubbed); `.env.example` updated for new vars.
- No `unwrap()`/`expect()` in non-test code paths except at startup with a clear message.
