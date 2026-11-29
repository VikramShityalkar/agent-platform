# Agent Platform

**Run AI agents as real identities.** Every agent gets its own Keycloak identity and short-lived, scoped tokens. Every tool call is authorized against that identity, and against the user when the agent acts on someone's behalf. Every run is traced and scored in Langfuse.

API-first, written in Rust, runs fully locally with [Ollama](https://ollama.com). No cloud LLM is required.

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

---

## Why

Today most AI agents are anonymous scripts holding someone's API keys. Nobody can say:

- **Who** called this API? Which agent, which version, and on whose behalf?
- **What** is this agent allowed to do, and can we revoke that right now?
- **Is version 7 better than version 6?**

Agent Platform answers all three. Agents are principals with their own credentials, tools are permissions, revoking an agent is one API call, and quality is measured with scores and dataset evaluations.

## What you get

| | |
|---|---|
| 🪪 **Agent identities** | Creating an agent creates a Keycloak client `agent-<id>`. Each run gets a ≤ 5-minute token carrying **only** the tool scopes of that agent version. Rotate credentials, or disable the agent everywhere with one call. |
| 👤 **On-behalf-of-user runs** | In `delegated` mode the platform exchanges the user's token (RFC 8693). A tool call must be allowed for **both** the agent and the user. |
| 🛡️ **Tool gateway** | The only place tools execute. It runs 10 authorization checks and writes an audit row on every call. Built-in tools: `calculator`, `get_current_time`, `http_fetch` (SSRF-hardened) and `echo`, plus HTTP tools that admins register. |
| 🔁 **Agent runtime** | Versioned agents (draft → published → retired) and a durable Postgres job queue. Supports parallel tool calls, multi-turn threads, limits (turns, tokens, tool calls, time, cost), cancellation, and live events over SSE. |
| 🧠 **Pluggable LLMs** | **Ollama** by default; Claude is planned as an optional provider. Provider and model are chosen per agent version. |
| 📊 **Evaluation** | One Langfuse trace per run, plus automatic scores, LLM-as-judge scores and user feedback. Dataset evaluations compare two versions, and a version can be required to pass thresholds before it is published. |
| 🧰 **Dev experience** | One `docker compose` brings up Postgres, Redis, Keycloak and Langfuse. `platformctl` configures them, and an end-to-end smoke test proves the stack works. |

## How it works

```mermaid
flowchart LR
    U["User / CI<br/>(Keycloak token)"] -->|REST| API[platform-api]
    API -->|runs + jobs| PG[(Postgres)]
    API -->|provision agent-* clients,<br/>token exchange| KC[Keycloak]
    W[platform-worker] -->|claim jobs| PG
    W -->|client credentials<br/>per run| KC
    W -->|chat + tools| LLM["Ollama<br/>(or Claude)"]
    W -->|"tool call<br/>(agent token [+ user token])"| GW[tool-gateway]
    GW -->|verify JWT,<br/>10 checks, audit| PG
    GW --> T[Tools]
    W -->|traces, scores| LF[Langfuse]
    API <-->|events, cancel| R[(Redis)]
    W <--> R
```

1. You **create an agent** over the API. The platform creates a Keycloak client for it whose optional scopes are the agent's tools (`tool:calculator`, …).
2. You **start a run**. The API queues it, and a worker picks it up and gets a token for exactly the scopes that version needs.
3. The worker runs the **agent loop** against the model. Every tool call goes to the **tool gateway** with the agent's token, and the gateway verifies it, checks the scope, the run and the agent's status, executes the tool and audits the call.
4. Everything is **traced to Langfuse**, with the agent's identity on each trace, and scored automatically.

## Project status

| Milestone | | Status |
|---|---|---|
| M0 | Workspace and infrastructure | ✅ |
| M1 | Auth foundation and Keycloak identity | ✅ |
| M2 | Agents, versions, identity provisioning | ✅ |
| M3 | Tool gateway and built-in tools | ✅ |
| M4 | Runtime: queue, agent loop, Ollama, streaming | ✅ |
| M5 | Langfuse tracing | ✅ |
| M6 | Scores, feedback, datasets, evaluations | ✅ |
| M7 | Claude provider | ⏸ deferred |
| M8 | Delegated (on-behalf-of-user) mode | ✅ |
| M9 | Hardening and docs | ⏳ next |

Details are in [docs/09-implementation-plan.md](docs/09-implementation-plan.md).

---

## Quickstart

### Prerequisites

- **Docker** (Docker Desktop, or Docker Engine with Compose v2).
- **[Ollama](https://ollama.com/download)** running on your machine (port 11434).
- **Rust** stable via [rustup](https://rustup.rs). This is *optional*: without it, see [No Rust toolchain?](#no-rust-toolchain).
- Roughly 8 GB of free RAM for the stack, plus what your model needs.

> **Windows:** the `cargo` and `docker` commands work in PowerShell. Run the `.sh` scripts from **Git Bash**.

### 1. Clone and generate local secrets

```bash
git clone https://github.com/VikramShityalkar/agent-platform.git
cd agent-platform
cargo run -p platformctl -- dev-secrets      # writes .env with generated passwords and keys
```

`.env` is git-ignored. Never commit it.

### 2. Start the infrastructure

```bash
docker compose -f infra/docker-compose.yml --env-file .env --profile infra up -d
```

This starts Postgres, Redis (Valkey), Keycloak, and Langfuse with ClickHouse and MinIO. The first start takes a minute or two.

### 3. Pull a model

```bash
ollama pull qwen3:8b          # the default: tool-capable, comfortable on an 8 GB GPU
```

On a machine with less memory, use a smaller model: `ollama pull qwen2.5:3b`, then set `OLLAMA_DEFAULT_MODEL=qwen2.5:3b` in `.env`. Tool calling is less reliable with small models.

### 4. Bootstrap

```bash
cargo run -p platformctl -- bootstrap
```

Bootstrap is idempotent. It waits for the services, applies the database migrations, configures the Keycloak realm (scopes, system clients, token exchange, dev users) and Langfuse (score configs, smoke dataset), and checks Ollama.

### 5. Run the platform

In three terminals:

```bash
cargo run -p platform-api        # http://localhost:8080
cargo run -p tool-gateway        # http://localhost:8081
cargo run -p platform-worker
```

### 6. Prove it works

```bash
cargo run -p platformctl -- smoke --provider ollama
```

The smoke test creates an agent, runs it against your real model with the calculator and `http_fetch`, checks the Langfuse trace and scores, makes a **delegated** run as another user, disables the agent's identity, and checks the next run is rejected. It ends with `Smoke test passed.`

### No Rust toolchain?

Everything can run inside Docker using the `rust:1` image, with cached volumes:

```bash
./dev.sh cargo run -p platformctl -- dev-secrets                     # step 1
docker compose -f infra/docker-compose.yml --env-file .env --profile infra up -d
ollama pull qwen2.5:3b
scripts/in-network.sh cargo run -p platformctl -- bootstrap          # step 4, on the compose network
scripts/smoke-stack.sh --model qwen2.5:3b                            # builds and starts api + gateway + worker, runs the smoke
```

The first build takes a while. Later builds reuse the cache.

---

## Your first agent with `curl`

With the API, gateway and worker running:

```bash
# A token for the dev user who builds agents (prints only the access token).
TOKEN=$(cargo run -q -p platformctl -- login dev-developer)

# 1. Create and publish an agent that can use the calculator.
curl -s http://localhost:8080/v1/agents \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{
    "name": "Math helper",
    "publish": true,
    "config": {
      "model": { "provider": "ollama", "name": "qwen3:8b" },
      "system_prompt": "You are precise. Always use the calculator tool for arithmetic.",
      "tools": [ { "name": "calculator" } ]
    }
  }'
# → {"id":"agt_…", "identity":{"client_id":"agent-agt_…", …}, …}

# 2. Run it, waiting up to 60 s for the result.
curl -s http://localhost:8080/v1/runs \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{ "agent_id": "agt_…", "input": { "type": "text", "text": "What is 1234 * 5678?" }, "wait_seconds": 60 }'
# → {"id":"run_…", "status":"succeeded", "output":{"text":"…7006652…"}, "trace":{"url":"http://localhost:3000/…"}, …}

# 3. See what happened: steps, and the live event stream (SSE).
curl -s http://localhost:8080/v1/runs/run_…/steps  -H "Authorization: Bearer $TOKEN"
curl -N http://localhost:8080/v1/runs/run_…/events -H "Authorization: Bearer $TOKEN"

# 4. Kill switch: the agent's identity is disabled everywhere.
curl -s -X POST http://localhost:8080/v1/agents/agt_…/identity/disable \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" -d '{"reason":"demo"}'
```

A **delegated** run is the same request with `"mode": "delegated"`, sent with the token of the user the agent acts for:

```bash
OP=$(cargo run -q -p platformctl -- login dev-operator)
curl -s http://localhost:8080/v1/runs -H "Authorization: Bearer $OP" -H "Content-Type: application/json" \
  -d '{ "agent_id": "agt_…", "input": { "type": "text", "text": "What is 21 * 2?" }, "mode": "delegated", "wait_seconds": 60 }'
```

The full API is in [docs/04-api-spec.md](docs/04-api-spec.md).

## Local URLs and accounts

| What | URL | Login |
|---|---|---|
| Platform API | http://localhost:8080 | Bearer token from `platformctl login <user>` |
| Tool gateway | http://localhost:8081 | Agent tokens only |
| Keycloak admin console | http://localhost:8180/admin | `admin` / `KEYCLOAK_ADMIN_PASSWORD` from `.env` |
| Langfuse | http://localhost:3000 | `admin@example.com` / `LANGFUSE_INIT_USER_PASSWORD` from `.env` |
| MinIO console (Langfuse blob store) | http://localhost:9091 | `minio` / `LANGFUSE_MINIO_PASSWORD` from `.env` |

Dev users, all with password `DEV_USER_PASSWORD` from `.env`. Each role includes the ones below it:

| User | Role | Can |
|---|---|---|
| `dev-admin` | `platform-admin` | Everything, including registering tools and managing any agent |
| `dev-developer` | `agent-developer` | Create and change their own agents and versions, run evaluations |
| `dev-operator` | `agent-operator` | Run published agents, give feedback, cancel their own runs |
| `dev-viewer` | `viewer` | Read only |

---

## Repository layout

```
apps/
  api/            platform-api: REST API (axum)
  worker/         platform-worker: job queue consumer, agent loop, scoring, evaluations
  tool-gateway/   the only place tools execute; authorizes every call
  platformctl/    dev/ops CLI: dev-secrets, bootstrap, migrate, login, smoke, models, langfuse
crates/
  core/           config, IDs, errors (RFC 9457), DTOs, crypto (no internal dependencies)
  auth/           JWT verification, principals, the single can() policy, token clients
  db/             Postgres access (sqlx, compile-time checked) and migrations
  queue/          Postgres job queue (SKIP LOCKED)
  keycloak-admin/ thin Keycloak Admin API client and agent provisioner
  llm/            provider-neutral LLM types and the LlmProvider trait
  llm-ollama/     Ollama adapter
  tools/          built-in tools, HTTP tools, SSRF protection
  observability/  Langfuse OTLP exporter, run traces, redaction, REST client
  eval/           scorers, LLM judges, aggregation
infra/            docker-compose stack, Keycloak realm import, Postgres init
docs/             design documents (the contract), spikes, runbooks
scripts/          in-network.sh, smoke-stack.sh
.sqlx/            offline query cache (commit it whenever queries change)
```

## Development

```bash
cargo test --workspace                                        # unit tests, no services needed
cargo fmt --check && cargo clippy --all-targets -- -D warnings

# Live integration tests against the running compose stack (Keycloak, Postgres, Redis):
scripts/in-network.sh cargo test --workspace -- --ignored --test-threads=1

# After changing any SQL query (needs a migrated database):
scripts/in-network.sh cargo sqlx prepare --workspace -- --all-targets
```

Ground rules:
- **CI never calls a real model.** Tests use `FakeProvider` and `wiremock` fixtures.
- **Secrets stay out of everything.** Tokens and secrets never reach the LLM context, logs, Langfuse or API responses.
- **One authorization policy.** All authorization goes through `can()` in `crates/auth`.
- **Docs first.** The design docs are the contract: update them when behavior changes.

See [CLAUDE.md](CLAUDE.md) for the full conventions.

## Documentation

| Doc | Topic |
|---|---|
| [00 Overview](docs/00-overview.md) | Problem, goals, scope, glossary |
| [01 Architecture](docs/01-architecture.md) | Components, data flow, dependencies |
| [02 Agent identity](docs/02-agent-identity-keycloak.md) | Realm design, agent-as-client, scopes, delegation |
| [03 Agent runtime](docs/03-agent-runtime.md) | Run lifecycle, agent loop, providers, tool gateway |
| [04 API spec](docs/04-api-spec.md) | Endpoints, schemas, error codes, permissions |
| [05 Data model](docs/05-data-model.md) | Postgres tables, Redis keys |
| [06 Evaluation](docs/06-evaluation-langfuse.md) | Tracing, scores, datasets, evaluations |
| [07 Security](docs/07-security.md) | Threat model, controls, security tests |
| [08 Local dev and deployment](docs/08-local-dev-deployment.md) | Compose stack, configuration, production notes |
| [09 Implementation plan](docs/09-implementation-plan.md) | Milestones and acceptance criteria |
| [10 Decisions](docs/10-decisions-and-open-questions.md) | ADRs, open questions, implementation findings |

**Using the platform:** the [User Guide](docs/guide/README.md) walks through agents, runs, threads, delegated runs, tools, evaluations and identity operations; [Use cases](docs/guide/use-cases.md) shows eleven scenarios with ready-to-adapt configs. **Operating it:** [runbooks](docs/runbooks/) for secret rotation, the kill switch, compromised agents, Ollama capacity, retention, monitoring and Langfuse.

How Keycloak, Ollama and Langfuse actually behave, as verified against the real services, is recorded in [docs/spikes](docs/spikes).

## Troubleshooting

| Symptom | Fix |
|---|---|
| `bootstrap` says the default model is not pulled | `ollama pull qwen3:8b`, or set `OLLAMA_DEFAULT_MODEL` to a model you have |
| Token rejected with an issuer mismatch | Keep `KEYCLOAK_ISSUER=http://localhost:8180/realms/agents`. Containers reach Keycloak internally, but tokens keep that issuer (see doc 08 §4) |
| `.sh` scripts fail on Windows | Run them from Git Bash, and make sure they have LF line endings (`.gitattributes` enforces this) |
| Want a clean slate | `docker compose -f infra/docker-compose.yml --env-file .env --profile infra down -v`, then repeat from step 2 |

## License

[MIT](LICENSE) © 2026 Vikram Shityalkar
