# CLAUDE.md — Implementer guide

This repo (`agent-platform`) implements the **Agent Platform** specified in [`docs/`](docs/README.md), in **Rust**: API-first agent setup & execution, Keycloak agent identity, pluggable LLM providers (**Ollama default**, Claude optional), Langfuse evaluation. The design docs are the contract.

## How to work

1. Read `docs/README.md`, then the docs for the current milestone. Implement milestones **in order** from `docs/09-implementation-plan.md`, one at a time, meeting every acceptance criterion and writing the listed tests before moving on.
2. Anything marked `⚠ VERIFY` is an assumption about a third-party system (Keycloak, Langfuse, Ollama, Anthropic API). Prove it with a spike/integration test against the real component **before** building on it. If reality differs, update the design doc and note it in `docs/10-decisions-and-open-questions.md`.
3. Never guess third-party APIs. There are no official Rust SDKs for Ollama, Anthropic, Langfuse or the Keycloak admin API — read their current HTTP API docs and write thin typed clients covering only the endpoints the design uses. Check crate docs (docs.rs) for axum, sqlx, reqwest, opentelemetry, jsonwebtoken before use. Pin versions in `[workspace.dependencies]`.
4. Keep deviations minimal, document them in the relevant doc, and call them out in your summary.

## Non-negotiables

- **Security**: tokens and secrets never go into the LLM context, logs, Langfuse, Redis (except the encrypted delegated token with TTL) or API responses. Agent secrets are decrypted only in the worker. Tools execute only in the tool gateway, which authorizes from tokens + platform state only.
- **Providers**: the loop talks only to `dyn LlmProvider`. Ollama must work with no other provider configured; Claude is enabled only when `ANTHROPIC_API_KEY` is set. Follow the adapter rules in `docs/03-agent-runtime.md` §5.4 (Ollama: always send `num_ctx`, synthesize tool-call ids, validate tool calls) and §5.5 (Claude: streaming, adaptive thinking, explicit effort, no `temperature/top_p/top_k`, no forced `tool_choice`, strict tools, all parallel tool results in one message, verbatim history replay, handle every stop reason incl. `refusal` and `pause_turn`, exact model IDs such as `claude-opus-5-5`).
- **Langfuse** failures never fail a run (batched OTLP export + outbox for scores).
- **AuthZ** goes through the single `can()` policy in `crates/auth`; no ad-hoc role checks in handlers.
- Errors are RFC 9457 problem+json with stable `code`s from `docs/04-api-spec.md` §2.3.
- CI never calls a real model: use `FakeProvider` and `wiremock` fixtures.

## Conventions

- Rust stable, edition 2024, `unsafe_code = "forbid"`. `thiserror` in libraries, `anyhow` only in binaries. No `unwrap()`/`expect()` outside tests and startup.
- `snake_case` JSON over the wire (serde default for Rust field names). DTOs in `crates/core::dto` derive `Serialize`, `Deserialize`, `utoipa::ToSchema`.
- IDs are prefixed TypeIDs (`agt_`, `run_`, …) from `crates/core::ids`.
- Dependency direction: apps → crates; `core` imports nothing internal; `llm*`, `tools`, `eval` never depend on `db`.
- SQL via `sqlx::query!`/`query_as!` (compile-time checked); run `cargo sqlx prepare --workspace` and commit `.sqlx/` when queries change.
- Logging with `tracing`; include `run_id`/`request_id` span fields.

## Commands

No local Rust toolchain? Prefix cargo commands with `./dev.sh` (runs them in the `rust:1` image).

```
cargo run -p platformctl -- dev-secrets
docker compose -f infra/docker-compose.yml --env-file .env --profile infra up -d
ollama pull qwen3:8b
cargo run -p platformctl -- bootstrap   # also applies migrations (or: platformctl migrate)
cargo run -p platform-api          # :8080
cargo run -p tool-gateway          # :8081
cargo run -p platform-worker
cargo nextest run                  # or: cargo test --workspace
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo deny check
cargo sqlx prepare --workspace -- --all-targets   # after changing any query (needs a migrated DB)
scripts/in-network.sh cargo test --workspace -- --ignored --test-threads=1   # live Keycloak/Postgres tests
cargo run -p platformctl -- smoke --provider ollama   # needs api+gateway+worker running
scripts/smoke-stack.sh --model qwen2.5:3b [--eval]   # no local toolchain: starts all three in Docker and runs smoke (--eval: two-version evaluation)
cargo run -p platformctl -- langfuse bootstrap        # score configs, models, platform-smoke dataset (also part of `bootstrap`)
```
