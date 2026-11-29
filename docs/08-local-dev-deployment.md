# 08 — Local Development & Deployment

## 1. Prerequisites

- Rust stable (via `rustup`; version pinned in `rust-toolchain.toml`), `cargo-nextest` (optional), `sqlx-cli` (`cargo install sqlx-cli --no-default-features --features rustls,postgres`).
- Docker Desktop / Docker Engine with Compose v2.
- **Ollama** — recommended on the host (native app on Windows/macOS/Linux) for GPU access. Alternatively the compose `ollama` profile (NVIDIA GPU passthrough on Linux/WSL2, CPU otherwise).
- Optional: an `ANTHROPIC_API_KEY` to enable the Claude provider.

## 2. Compose stack (`infra/docker-compose.yml`)

| Service | Image (pin exact tags at M0) | Host port | Notes |
|---------|------------------------------|-----------|-------|
| `postgres` | `postgres:17` | 5432 | One instance, DBs: `platform`, `keycloak`, `langfuse` (via `infra/postgres/init.sql`) |
| `redis` | `valkey/valkey:8` | 6379 | Platform ephemeral data (events, cancel, rate limits) |
| `keycloak` | `quay.io/keycloak/keycloak:26.8` | 8180 | `start-dev --import-realm`, `infra/keycloak/agents-realm.json` mounted to `/opt/keycloak/data/import` (file must be named `<realm>-realm.json`; import is skipped if the realm exists) |
| `langfuse-web` | `docker.langfuse.com/langfuse/langfuse:4` | 3000 | headless init via `LANGFUSE_INIT_*` |
| `langfuse-worker` | `docker.langfuse.com/langfuse/langfuse-worker:4` | — | |
| `clickhouse` | `clickhouse/clickhouse-server:26.3.62.3` (as in Langfuse's compose) | — | Langfuse analytics store |
| `minio` | `minio/minio` | 9090 (console) | Langfuse blob storage; bucket created by an init container |
| `langfuse-redis` | `valkey/valkey:8` | — | Separate from platform Redis |
| `ollama` *(profile `ollama`)* | `ollama/ollama` | 11434 (dev only) | Volume `ollama-models`; GPU via `deploy.resources.reservations.devices` (NVIDIA) |
| `ollama-init` *(profile `ollama`)* | `ollama/ollama` | — | One-shot: `ollama pull $OLLAMA_DEFAULT_MODEL` against the `ollama` service |
| `api` *(profile `app`)* | built from `Dockerfile` (`--build-arg BIN=platform-api`) | 8080 | |
| `worker` *(profile `app`)* | `BIN=platform-worker` | — | |
| `tool-gateway` *(profile `app`)* | `BIN=tool-gateway` | 8081 (dev only) | |

Profiles: `infra` (third-party services), `ollama` (containerized Ollama), `app` (the three platform binaries). Typical dev loop:

```
cargo run -p platformctl -- dev-secrets  # writes .env (compose reads it via --env-file)
docker compose -f infra/docker-compose.yml --env-file .env --profile infra up -d
ollama pull qwen3:8b                      # or: platformctl models pull qwen3:8b
cargo run -p platformctl -- bootstrap
cargo run -p platform-api                 # :8080   (or `cargo watch -x 'run -p platform-api'`)
cargo run -p tool-gateway                 # :8081
cargo run -p platform-worker
```

Langfuse services and env are adapted from Langfuse's reference compose (`langfuse/langfuse` repo, `docker-compose.yml`, checked at M0); the optional `langfuse-ai-gateway` service is left out. Re-check it when bumping `LANGFUSE_IMAGE_TAG`.

No local Rust toolchain? `./dev.sh cargo test --workspace` runs any command inside the `rust:1` image with cached registry/target volumes.

### 2.1 Where Ollama runs

| Setup | `OLLAMA_BASE_URL` (as seen by the worker) |
|-------|-------------------------------------------|
| Worker on host (`cargo run`), Ollama on host | `http://localhost:11434` |
| Worker in compose, Ollama on host (Windows/macOS) | `http://host.docker.internal:11434` (Linux: add `extra_hosts: ["host.docker.internal:host-gateway"]`) |
| Both in compose (`--profile ollama`) | `http://ollama:11434` |
| Remote GPU box | `http://gpu-host.internal:11434` (internal network only, doc 07 T15) |

Ollama server settings worth setting on the host: `OLLAMA_NUM_PARALLEL` (concurrent requests per model; match `OLLAMA_MAX_CONCURRENCY` in the worker), `OLLAMA_KEEP_ALIVE` (keep the default model loaded, e.g. `30m`), `OLLAMA_CONTEXT_LENGTH` is irrelevant because the platform always sends `num_ctx`.

## 3. Bootstrapping (`platformctl bootstrap`, idempotent)

1. Wait for Postgres, Redis, Keycloak, Langfuse health.
2. Apply DB migrations (embedded `sqlx::migrate!`).
3. Keycloak (dev only, via the master admin): verify realm `agents` was imported, then upsert what the realm file deliberately leaves out — client scopes `platform-principal` (realm default; `principal_type` + `roles` mappers), `platform-api-audience`, `tool-gateway-audience`, built-in `tool:*` scopes; set the `platform-provisioner`/`platform-api` client secrets from `.env`; grant the provisioner `manage-clients`/`view-clients`/`query-clients`; create the dev-only `platform-cli-dev` client; create dev users `dev-admin`, `dev-developer`, `dev-operator`, `dev-viewer` (password `DEV_USER_PASSWORD`). Keeping scopes out of the realm file means Keycloak still creates its built-in scopes (e.g. `basic`, which carries `sub`).
4. Built-in tool rows in Postgres (M3).
5. Langfuse bootstrap (score configs, model definitions, smoke dataset) — `platformctl langfuse bootstrap`.
6. Check providers: Ollama reachable and `OLLAMA_DEFAULT_MODEL` present and tool-capable (prints the `ollama pull` command if not); Claude enabled/disabled.
7. Print URLs and how to get a token.

Other subcommands:
- `platformctl login <user>` — **dev only**: direct grant on a `platform-cli-dev` client (absent from the prod realm config) and prints an access token. Prod: `platformctl login --device`.
- `platformctl dev-secrets` — writes a fresh `.env` from `.env.example` with generated KEK and dev passwords.
- `platformctl models list|pull <name>` — wraps Ollama `/api/tags` and `/api/pull` with progress.
- `platformctl smoke [--provider ollama|anthropic]` — end-to-end: create agent (echo + calculator), run, stream events, assert succeeded, assert Langfuse trace exists, a delegated run by `dev-operator` whose calculator call passes the dual-token gateway check (M8), disable identity, assert next run rejected.

## 4. Keycloak issuer vs internal URL (common pitfall)

Tokens must carry one stable `iss`, but containers reach Keycloak at `http://keycloak:8080` while the host uses `http://localhost:8180`.

- Keycloak: `KC_HOSTNAME=http://localhost:8180`, `KC_HOSTNAME_BACKCHANNEL_DYNAMIC=true` (names verified in the 26.x hostname docs; backchannel-dynamic requires `KC_HOSTNAME` to be a full URL). Health: `KC_HEALTH_ENABLED=true`, served on the management port 9000.
- Platform config separates:
  - `KEYCLOAK_ISSUER=http://localhost:8180/realms/agents` — expected `iss` claim;
  - `KEYCLOAK_INTERNAL_URL=http://keycloak:8080` (or `http://localhost:8180` when running binaries on the host) — base for JWKS, token endpoint and Admin API calls.
- JWKS URL = `${KEYCLOAK_INTERNAL_URL}/realms/agents/protocol/openid-connect/certs`; never derived from the token's `iss`.

## 5. Configuration (env vars)

Loaded into a typed `Config` in `crates/core::config`; invalid config aborts startup with a clear message.

| Var | Example | Used by |
|-----|---------|---------|
| `PLATFORM_ENV` | `dev` | all |
| `RUST_LOG` | `info,platform=debug` | all |
| `LOG_FORMAT` | `json` / `pretty` | all |
| `DATABASE_URL` | `postgres://platform_app:…@localhost:5432/platform` | all |
| `REDIS_URL` | `redis://localhost:6379/0` | all |
| `KEYCLOAK_ISSUER` | `http://localhost:8180/realms/agents` | all |
| `KEYCLOAK_INTERNAL_URL` | `http://keycloak:8080` | all |
| `KEYCLOAK_REALM` | `agents` | all |
| `KEYCLOAK_API_AUDIENCE` | `platform-api` | api |
| `KEYCLOAK_GATEWAY_AUDIENCE` | `tool-gateway` | gateway, worker |
| `KEYCLOAK_PROVISIONER_CLIENT_ID` / `_SECRET` | `platform-provisioner` | api, worker (reconciler) |
| `KEYCLOAK_PLATFORM_API_CLIENT_SECRET` | | api (token exchange, M8) |
| `AGENT_SECRET_KEK` / `AGENT_SECRET_KEK_ID` | base64 32 bytes / `k1` | api, worker |
| `PLATFORM_DEFAULT_PROVIDER` | `ollama` | api |
| `OLLAMA_BASE_URL` | `http://localhost:11434` | api (model checks), worker |
| `OLLAMA_DEFAULT_MODEL` | `qwen3:8b` | api |
| `OLLAMA_ALLOWED_MODELS` | `qwen3:8b,gpt-oss:20b` (empty = all local models) | api, worker |
| `OLLAMA_MAX_CONCURRENCY` | `2` | worker |
| `OLLAMA_AUTH_HEADER` | — (optional, for an auth proxy) | api, worker |
| `OLLAMA_COST_PER_MTOK_INPUT` / `_OUTPUT` | — (optional chargeback) | worker |
| `ANTHROPIC_API_KEY` | — (unset = Claude provider disabled) | api, worker |
| `ANTHROPIC_DEFAULT_MODEL` | `claude-opus-5-5` | api |
| `ANTHROPIC_ALLOWED_MODELS` | `claude-opus-5-5,claude-sonnet-5-5,claude-haiku-5-5` | api, worker |
| `ANTHROPIC_MAX_CONCURRENCY` | `16` | worker |
| `LLM_IDLE_TIMEOUT_S` | `120` | worker |
| `TOOL_GATEWAY_URL` | `http://localhost:8081` | worker |
| `TOOL_HTTP_URL_ALLOWLIST` | `https://api.example.com/` | api, gateway |
| `TOOL_OUTPUT_MAX_BYTES` | `102400` | gateway |
| `WORKER_CONCURRENCY` | `8` | worker |
| `WORKER_SHUTDOWN_GRACE_MS` | `30000` | worker |
| `THREAD_MAX_INPUT_TOKENS` | `400000` | worker |
| `RATE_LIMIT_RUNS_PER_MIN` | `60` | api |
| `LANGFUSE_*`, `JUDGE_PROVIDER`, `JUDGE_MODEL` | see doc 06 §7 | api, worker |
| `PUBLIC_BASE_URL` | `http://localhost:8080` | api |
| `API_BIND` / `GATEWAY_BIND` / `WORKER_ADMIN_BIND` | `0.0.0.0:8080` / `0.0.0.0:8081` / `0.0.0.0:8082` | api / gateway / worker (health on the admin port) |
| `DATABASE_MIGRATOR_URL` | `postgres://platform_migrator:…@localhost:5432/platform` | platformctl (migrations) |
| `DEV_USER_PASSWORD`, `KEYCLOAK_ADMIN_PASSWORD` | generated | platformctl bootstrap/login (dev only) |
| `ENABLE_SWAGGER_UI` | `true` | api |
| `API_METRICS_ENABLED` | `true` (dev) / `false` (prod) | api (`/metrics` on the public port; gateway and worker admin ports always serve it) |

## 6. Build & container images

- One multi-stage `Dockerfile` using `cargo-chef` for dependency caching; `--build-arg BIN=<binary>` selects the binary; final stage `gcr.io/distroless/cc` (or `debian:stable-slim`), non-root user.
- `SQLX_OFFLINE=true` in image builds (uses committed `.sqlx/`).
- Release profile: `lto = "thin"`, `codegen-units = 1`, `strip = true`.

## 7. Production deployment notes (not built in MVP, but must not be precluded)

- Kubernetes: three Deployments (api, worker, gateway) with HPA (api on CPU/RPS; worker on queue depth — `SELECT count(*) FROM jobs WHERE queue='runs' AND locked_until IS NULL` exposed as a metric for KEDA); gateway as internal ClusterIP; NetworkPolicies per doc 07 §5.
- Ollama: dedicated GPU node pool / GPU VM, internal Service only; size `OLLAMA_NUM_PARALLEL` and `OLLAMA_MAX_CONCURRENCY` to GPU memory; pre-pull models in an init job.
- Migrations as a pre-deploy Job (`platformctl migrate`) using `platform_migrator`.
- Keycloak: Keycloak Operator, HA with external Postgres; realm config as code (realm import for bootstrap + `keycloak-config-cli` or Terraform `keycloak` provider for ongoing changes, excluding `platform.managed` agent clients).
- Langfuse: official Helm chart, or Langfuse Cloud (set `LANGFUSE_BASE_URL`; nothing else changes).
- Platform metrics (M9): Prometheus text format from a small in-house registry (`crates/core::metrics`, no metrics crates) on `/metrics`: HTTP requests by status, runs finished by status/error code, tokens, queue depth (`jobs_ready`, `jobs_dead`; use `jobs_ready{queue="runs"}` for KEDA), gateway decisions by code, reconciler findings, system-client changes, housekeeping deletes. Not yet: per-provider/model labels, time-to-first-token (in Langfuse), Keycloak token latency, Langfuse export drops. Catalogue and alerts: [runbooks/monitoring.md](runbooks/monitoring.md).
- Retention: schedule `platformctl retention` daily as a `CronJob` with `DATABASE_MIGRATOR_URL` ([runbooks/retention.md](runbooks/retention.md)).
- Backups: Postgres PITR (includes the job queue); Keycloak DB (contains agent clients); Langfuse per its docs.

## 8. CI

- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo deny check`, `cargo nextest run` on every PR.
- Integration tests use Testcontainers (Postgres, Redis, Keycloak). LLM providers are replaced by `FakeProvider`, and adapter tests use `wiremock` with recorded Ollama NDJSON and Claude SSE fixtures — CI never calls a real model.
- Nightly: `platformctl smoke --provider ollama` on a runner with Ollama and a small model; `--provider anthropic` with a budget-capped key if configured.
- Optional evaluation gate: after an agent config change, CI calls `POST /v1/evaluations` then publishes with `require_evaluation_id`.
