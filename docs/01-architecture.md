# 01 — Architecture

## 1. System context

```mermaid
flowchart LR
  subgraph Clients
    DEV[Developer / CI<br/>curl, platformctl]
    SYS[External system<br/>service account]
  end

  subgraph Platform
    API[platform-api<br/>axum REST + SSE]
    WRK[run-worker<br/>agent loop]
    GW[tool-gateway<br/>scope enforcement]
    PG[(Postgres<br/>platform DB + job queue)]
    RD[(Redis<br/>events, cancel, rate limits)]
  end

  KC[Keycloak<br/>realm: agents]
  LF[Langfuse v4<br/>traces, scores, datasets]
  subgraph LLM providers
    OL[Ollama<br/>default, local]
    CL[Claude API<br/>optional]
  end
  EXT[External HTTP APIs]

  DEV -- Bearer user token --> API
  SYS -- Bearer client token --> API
  API -- verify JWT via JWKS --> KC
  API -- provision / rotate / disable agent clients<br/>(Admin REST) --> KC
  API -- runs + jobs (same transaction) --> PG
  API -- subscribe events --> RD
  WRK -- claim jobs (SKIP LOCKED) --> PG
  WRK -- publish events --> RD
  WRK -- client_credentials per run --> KC
  WRK -- /api/chat --> OL
  WRK -. /v1/messages, if enabled .-> CL
  WRK -- Bearer agent token --> GW
  GW -- verify JWT via JWKS --> KC
  GW --> EXT
  WRK -- OTLP spans --> LF
  API -- scores, datasets (REST) --> LF
  WRK -- scores (REST) --> LF
```

## 2. Components

| Component | Responsibility | Scales |
|-----------|----------------|--------|
| **platform-api** (`apps/api`) | REST API, authN/authZ of humans & systems, agent/version/tool CRUD, agent identity provisioning via the Keycloak Admin API, provider/model discovery, run submission, SSE fan-out, feedback, datasets, evaluation submission. Stateless. | Horizontally |
| **run-worker** (`apps/worker`) | Claims run jobs from Postgres. Acquires the agent's token, drives the agent loop through the configured **LLM provider adapter** (Ollama by default, Claude optional), calls tools through the gateway, persists steps, publishes events, emits Langfuse traces, runs scorers, drives evaluations, runs maintenance jobs (reconciler, sweeper, outbox). | Horizontally (tokio tasks, `WORKER_CONCURRENCY` per process) |
| **tool-gateway** (`apps/tool-gateway`) | Single choke point for side effects. Verifies the agent token (issuer, audience, expiry, `principal_type=agent`, agent enabled), checks the `tool:<name>` scope (and delegated-user constraints), validates input against the tool schema, executes with timeout/size limits, writes an audit record. | Horizontally |
| **platformctl** (`apps/platformctl`) | Cross-platform operator/dev CLI: `bootstrap`, `login`, `smoke`, `models pull`, `dev-secrets`. Replaces shell scripts (works the same on Windows, macOS, Linux). | — |
| **Keycloak** | Identity provider for humans, systems and agents. Issues all tokens. Source of truth for "is this agent enabled" and "which scopes may it ever have". | HA cluster in prod |
| **Langfuse** | Trace store and evaluation backend: traces/observations, scores, score configs, datasets, dataset runs. Its own UI (SSO via Keycloak). | Its own stack |
| **Ollama** | Default LLM provider. Runs open-weight models locally or on a GPU host. No API key needed. | GPU host(s) |
| **Claude API** | Optional LLM provider, enabled when `ANTHROPIC_API_KEY` is set. | Anthropic-hosted |
| **Postgres** | Platform source of truth (agents, versions, identities, tools, runs, steps, messages, evaluations, audit) **and the job queue**. | Managed in prod |
| **Redis** | Run event streams + pub/sub for SSE, cancel signals, gateway cache busting, rate-limit counters, delegated-token cache. Nothing durable. | Managed in prod |

> The tool gateway is a separate service (not a module in the worker) so that the agent token genuinely crosses a trust boundary and the enforcement point is independent of the LLM loop. See ADR-006.

## 3. Technology stack

| Concern | Choice | Notes |
|---------|--------|-------|
| Language | Rust stable (edition 2024), MSRV pinned in `rust-toolchain.toml` | |
| Async runtime | `tokio` | |
| HTTP server | `axum` 0.8 + `tower-http` (trace, request-id, timeout, CORS, compression) | |
| OpenAPI | `utoipa` + `utoipa-swagger-ui` | Spec generated from Rust types/handlers |
| Serialization | `serde`, `serde_json` | |
| JSON Schema | `schemars` (generate), `jsonschema` (validate tool inputs, output schemas, agent config) | |
| Request validation | `garde` (or `validator`) on DTOs | |
| DB | PostgreSQL 17, `sqlx` (compile-time checked queries, offline `.sqlx/` data committed), `sqlx migrate` | |
| Job queue | Own Postgres queue (`jobs` table, `FOR UPDATE SKIP LOCKED`) in `crates/queue` | ADR-007. Enqueue is transactional with the run insert |
| Redis | `fred` (or `redis` crate with tokio) | Streams, pub/sub |
| HTTP client | `reqwest` (rustls) | Ollama, Claude, Keycloak, Langfuse, HTTP tools |
| Streaming parse | `eventsource-stream` (Claude SSE); line-delimited JSON reader (Ollama NDJSON) | |
| JWT | `jsonwebtoken` + own JWKS cache (refetch on unknown `kid`, cooldown) | |
| Keycloak admin | Own thin typed client over the Admin REST API (`crates/keycloak-admin`) | Only ~12 endpoints needed; avoids community-crate version churn |
| Crypto | `aes-gcm`, `rand`, `sha2` (RustCrypto) | |
| LLM | `crates/llm` trait + `llm-ollama` (default) + `llm-anthropic` (optional) over `reqwest` | No official Rust SDK for either; ADR-002 |
| Tracing → Langfuse | In-house OTLP/HTTP **JSON** batch exporter (`crates/observability`) to Langfuse's OTLP endpoint; Langfuse REST for scores/datasets | ADR-010 (revised at M5; `docs/spikes/langfuse.md`) |
| Logging | `tracing`, `tracing-subscriber` (JSON) | |
| Errors | `thiserror` in libraries, `anyhow` only in binaries | |
| IDs | TypeID-style prefixed UUIDv7 (`agt_…`, `run_…`), small module in `crates/core` over `uuid` v7 | |
| Testing | `cargo test`/`cargo nextest`, `testcontainers` (Postgres, Redis, Keycloak), `wiremock` (Ollama, Claude, Langfuse fakes), `insta` snapshots | |
| Quality | `cargo fmt`, `cargo clippy -- -D warnings`, `cargo deny` (licenses + advisories) | |

## 4. Repository layout (Cargo workspace)

```
/
├─ Cargo.toml                      # [workspace], shared dependency versions
├─ rust-toolchain.toml
├─ CLAUDE.md                       # implementer rules
├─ docs/                           # these design docs
├─ apps/
│  ├─ api/                         # platform-api (axum)        → binary `platform-api`
│  ├─ worker/                      # run-worker                 → binary `platform-worker`
│  ├─ tool-gateway/                # tool-gateway (axum)        → binary `tool-gateway`
│  └─ platformctl/                 # dev/ops CLI (clap)         → binary `platformctl`
├─ crates/
│  ├─ core/                        # config, ids, error types + problem+json, domain types, DTOs
│  ├─ db/                          # sqlx repositories; migrations/ lives here
│  ├─ queue/                       # Postgres job queue (enqueue in tx, claim, heartbeat, retry, delay)
│  ├─ auth/                        # JWKS/JWT verification, Principal, RBAC policy, Keycloak token client
│  ├─ keycloak-admin/              # agent identity provisioner (Admin REST)
│  ├─ llm/                         # LlmProvider trait, canonical conversation types, provider registry
│  ├─ llm-ollama/                  # Ollama adapter (default)
│  ├─ llm-anthropic/               # Claude adapter (optional, feature-gated)
│  ├─ tools/                       # tool definitions + built-in executors, SSRF-safe fetch
│  ├─ observability/               # OTel→Langfuse pipeline, RunTrace facade, redaction, Langfuse REST client
│  └─ eval/                        # Scorer trait, deterministic scorers, LLM judges
├─ infra/
│  ├─ docker-compose.yml
│  ├─ keycloak/agents-realm.json   # realm import (Keycloak needs <realm>-realm.json)
│  ├─ langfuse/                    # env for headless init
│  └─ postgres/init.sql            # creates platform, keycloak, langfuse DBs + roles
├─ Dockerfile                      # multi-stage (cargo-chef), one image per binary via build arg
└─ dev.sh                          # runs cargo inside the rust:1 image (no local toolchain needed)
```

Dependency rules:
- `apps/*` → `crates/*`; no crate depends on an app.
- `core` depends on no internal crate.
- `llm`, `llm-*`, `tools`, `eval` do **not** depend on `db` (pure logic + HTTP; the worker wires them together).
- `llm-anthropic` is behind cargo feature `anthropic` (default on) so a build without it is possible.

## 5. Key flows

### 5.1 Create agent (identity provisioning)

```mermaid
sequenceDiagram
  autonumber
  actor Dev
  participant API as platform-api
  participant DB as Postgres
  participant LLM as Provider registry
  participant KC as Keycloak Admin API
  Dev->>API: POST /v1/agents {name, config}
  API->>API: authZ (agent-developer), validate config, resolve tools→scopes
  API->>LLM: model available + tool-capable? (Ollama /api/show)
  API->>DB: BEGIN; insert agent(status=provisioning), version 1 (draft)
  API->>KC: create client agent-<id> (confidential, service account, no other flows)
  API->>KC: attach optional client scopes tool:* ; add protocol mappers
  API->>KC: read generated client secret
  API->>DB: insert agent_identity(client_id, kc_uuid, secret_enc); agent.status=active; COMMIT
  API-->>Dev: 201 Agent {identity:{client_id, allowed_scopes}}
  Note over API,KC: On any KC failure: compensate (delete client), mark provisioning_failed, 502 identity_provisioning_failed
```

### 5.2 Execute run (autonomous)

```mermaid
sequenceDiagram
  autonumber
  actor Op as Operator
  participant API as platform-api
  participant DB as Postgres (runs + jobs)
  participant W as run-worker
  participant KC as Keycloak
  participant P as LLM provider (Ollama / Claude)
  participant GW as tool-gateway
  participant R as Redis
  participant LF as Langfuse
  Op->>API: POST /v1/runs {agent_id, input}
  API->>API: authZ, check agent+identity enabled, resolve version
  API->>DB: one tx: insert run(status=queued) + job(kind=run)
  API-->>Op: 202 Run {id, status: queued}
  Op->>API: GET /v1/runs/{id}/events (SSE, tails Redis stream)
  W->>DB: claim job (FOR UPDATE SKIP LOCKED)
  W->>KC: client_credentials (agent-<id>, scope = version's tool scopes)
  KC-->>W: access token (5 min, aud=tool-gateway, agent_id claim)
  loop until end of turn / limit / cancel
    W->>P: turn(system, tools, messages) — streamed
    P-->>W: assistant message (text / tool calls)
    W->>LF: generation span
    par each tool call
      W->>GW: POST /v1/tool-calls (Bearer agent token)
      GW->>GW: verify token, scope tool:<name>, validate input
      GW-->>W: result / error
      W->>LF: tool span
    end
    W->>R: publish step events
  end
  W->>DB: output, usage, status=succeeded; enqueue scoring job
  W->>LF: automatic scores (via outbox)
```

### 5.3 Evaluation

`POST /v1/evaluations` → `evaluation` job → worker loads Langfuse dataset items → for each item, creates a run (`source=evaluation`, concurrency-limited) → on run completion, links the trace to a Langfuse dataset run item and executes the configured scorers → aggregates written to the `evaluations` row → `GET /v1/evaluations/{id}` returns aggregates + Langfuse URL. Details in doc 06.

## 6. Cross-cutting concerns

- **Config**: 12-factor env vars, loaded once into a typed `Config` struct in `crates/core::config` (`envy`/`figment` + validation); boot fails fast on invalid config. See doc 08 §4.
- **Correlation**: `x-request-id` (generated if absent) on every API request; `run_id` and `trace_id` as `tracing` span fields on every worker log line and on gateway calls (`x-run-id` header).
- **Errors**: RFC 9457 problem+json from all HTTP services via one `ApiError` type implementing `IntoResponse`, with a stable machine `code` (doc 04 §2.3).
- **Time**: all timestamps UTC ISO-8601 in the API (`time` or `chrono` crate — pick one workspace-wide); `timestamptz` in DB.
- **Graceful shutdown**: SIGTERM/Ctrl-C → API stops accepting and drains (axum graceful shutdown); worker stops claiming jobs, lets in-flight turns finish up to 30 s, then cancels remaining runs via `CancellationToken` and marks them `failed/worker_shutdown` (doc 03 §8).
- **Health**: `/healthz` (process alive) and `/readyz` (DB, Redis, Keycloak JWKS reachable; worker also checks that at least one LLM provider is reachable) on every service.
