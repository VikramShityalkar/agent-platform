# Agent Platform — Design Documents

**Status:** DRAFT for review (rev 2: Rust, Ollama-first) · **Date:** 2026-11-27 · **Implementer:** Claude Sonnet (after review sign-off)

An API-first platform to **define, identify, run, and evaluate AI agents**, written in **Rust**:

- **Agent setup** — versioned agent definitions (provider, model, prompt, tools, limits) managed over a REST API.
- **Agent identity** — every agent is a first-class principal in **Keycloak** (its own OAuth2 client + service account). Every tool call an agent makes carries a short-lived, least-privilege token.
- **Execution** — asynchronous, observable runs driven by the platform's own agent loop over pluggable LLM providers: **Ollama by default** (local, no API key) and **Claude as an optional adapter**.
- **Evaluation** — every run is traced to **Langfuse**; automatic, human, and LLM-as-judge scores; dataset-based regression evaluations per agent version.

## Reading order

| # | Document | What it decides |
|---|----------|-----------------|
| 00 | [Overview & scope](00-overview.md) | Goals, non-goals, personas, glossary, MVP boundary |
| 01 | [Architecture](01-architecture.md) | Components, Rust stack, workspace layout, key flows |
| 02 | [Agent identity (Keycloak)](02-agent-identity-keycloak.md) | Realm design, agent-as-client model, scopes, tokens, delegation |
| 03 | [Agent runtime](03-agent-runtime.md) | Run lifecycle, agent loop, LLM provider adapters (Ollama, Claude), tools, gateway, limits, streaming |
| 04 | [API specification](04-api-spec.md) | Every endpoint, schemas, errors, RBAC |
| 05 | [Data model](05-data-model.md) | Postgres schema incl. job queue, Redis keys, retention |
| 06 | [Evaluation (Langfuse)](06-evaluation-langfuse.md) | Tracing model, scores, datasets, evaluation jobs |
| 07 | [Security](07-security.md) | Threat model, controls, secrets, audit |
| 08 | [Local dev & deployment](08-local-dev-deployment.md) | Docker Compose stack, Ollama setup, config, prod notes |
| 09 | [Implementation plan](09-implementation-plan.md) | Milestones, acceptance criteria, test strategy |
| 10 | [Decisions & open questions](10-decisions-and-open-questions.md) | ADRs and items that need a reviewer's answer |

The implementer's working rules live in [`/CLAUDE.md`](../CLAUDE.md).

## Using and operating the platform

| Document | For |
|----------|-----|
| [User Guide](guide/README.md) | Developers and integrators: agents, versions, runs, threads, delegated runs, tools, evaluations, identity operations, errors |
| [Use cases](guide/use-cases.md) | Scenarios with ready-to-adapt configs, and when not to use the platform |
| [Runbooks](runbooks/) | Operators: [secret rotation](runbooks/secret-rotation.md), [disable an agent](runbooks/disable-agent.md), [compromised agent / system-client alert](runbooks/compromised-agent.md), [Ollama capacity](runbooks/ollama-capacity.md), [retention](runbooks/retention.md), [monitoring](runbooks/monitoring.md), [Langfuse](runbooks/langfuse.md) |

## Review checklist

Reviewers, please confirm or amend in particular:

1. **Stack** — Rust: axum, sqlx, Postgres job queue, thin typed HTTP clients for Ollama/Claude/Keycloak/Langfuse (ADR-001, ADR-007).
2. **LLM providers** — Ollama default, Claude optional via `ANTHROPIC_API_KEY`; provider chosen per agent version (ADR-002). Default Ollama model `qwen3:8b`, running on the host (Q15, Q16 — decided).
3. **MVP scope** — *delegated (on-behalf-of-user) runs* are in MVP (M8, implemented; Q2 — decided).
4. **Tenancy** — single-tenant with per-agent ownership in MVP.
5. **Agent credential type** — client secret encrypted at rest for MVP, `private_key_jwt` later (ADR-009).
6. **Langfuse** — self-hosted v4 in compose; Langfuse Cloud is a config switch.
7. Open questions in [doc 10 §2](10-decisions-and-open-questions.md#2-open-questions).

## Conventions in these docs

- **MUST / SHOULD / MAY** follow RFC 2119.
- `⚠ VERIFY` marks a third-party behavior (Keycloak, Langfuse, Ollama, Anthropic API) the implementer must confirm against current docs during the milestone's spike before relying on it.
- Code blocks are **illustrative contracts**, not final code. JSON shapes in doc 04 use a TypeScript-like *notation* for brevity; the implementation is Rust (`serde` structs).
