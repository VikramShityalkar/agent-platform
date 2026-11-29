# 07 — Security

## 1. Assets

| Asset | Why it matters |
|-------|----------------|
| Agent client secrets | Possession = ability to act as the agent |
| `platform-provisioner` & `platform-api` secrets | Can create/modify clients; can exchange user tokens |
| User access tokens (delegated mode) | Act as the user |
| Anthropic API key (if Claude enabled) | Cost, data exposure |
| Ollama endpoint | Unauthenticated by design — anyone who reaches it can use the GPU and pulled models |
| Langfuse keys & trace content | Contains prompts, inputs, outputs (may include PII) |
| Tool side effects (HTTP tools) | Real-world actions |
| Audit trails | Accountability, incident response |

## 2. Trust boundaries

1. Client ↔ platform-api (internet/edge): user/service tokens.
2. Worker ↔ LLM provider: with **Ollama** (default) prompts and tool outputs stay on infrastructure you control; with **Claude** they leave the platform to Anthropic. Agents handling data that must not leave should be pinned to Ollama (operators can enforce this by not configuring `ANTHROPIC_API_KEY`, or with `ANTHROPIC_ALLOWED_AGENT_TAGS` in Phase 2).
3. **Worker (LLM loop) ↔ tool-gateway**: the LLM's choices are *untrusted*; the gateway is the enforcement point.
4. Tool-gateway ↔ external APIs.
5. Platform ↔ Keycloak Admin API.
6. Platform ↔ Langfuse.

## 3. Threat model (STRIDE-lite)

| # | Threat | Control |
|---|--------|---------|
| T1 | **Prompt injection** (via user input or fetched web content) makes the agent call tools it shouldn't or exfiltrate data | Tools limited to version's scopes (token floor) and agent ceiling (Keycloak); gateway enforces independently of the LLM; `http_fetch` domain allowlist per agent; no tool can read platform secrets; tool outputs treated as data; write-side-effect tools blocked in evals; Phase 2 human approval for `side_effects: write` |
| T2 | **Token theft from the worker** | Agent tokens 5-min, audience `tool-gateway` only, kept in memory only; never in LLM context, logs, Redis, Postgres or Langfuse (redaction tests); Phase 2 DPoP sender-constraint |
| T3 | **Agent secret leak** | AES-256-GCM at rest with KEK from env/KMS; decrypt only in worker; never returned by API; rotation endpoint; Keycloak admin events monitored |
| T4 | **Disabled agent keeps acting** | Keycloak client disabled (no new tokens) + gateway status check with ≤30 s cache + pub/sub bust → effective revocation ≤ 30 s, typically instant |
| T5 | **Confused deputy** in delegated mode (agent uses user's broader rights) | Dual-token check: agent scope **and** delegated token scope **and** tool delegation policy; delegated token downscoped at exchange |
| T6 | **Provisioner over-privilege** (`manage-clients` can modify `platform-api`) | FGAP v2 restriction if supported; code-level guard (`agent-` prefix + `platform.managed`); alert on admin events touching non-agent clients (doc 02 §9) |
| T7 | **SSRF** via `http_fetch` / HTTP tools | HTTPS only, domain allowlist, DNS resolution + private-range block (incl. 169.254.169.254, ::1, fc00::/7), redirect re-validation, response size/time caps; registered HTTP tool URLs restricted by `TOOL_HTTP_URL_ALLOWLIST` |
| T8 | **Cost / resource DoS** | Per-run limits (turns, tokens, tool calls, time, cost); per-agent concurrency; per-principal submission rate limits; evaluation concurrency caps |
| T9 | **Horizontal privilege escalation** (operator reading others' runs) | Central `can()` policy, ownership checks, 404-on-forbidden for owned resources; exhaustive policy unit tests |
| T10 | **Forged tool calls** (calling gateway directly with a stolen agent token for another run) | Gateway checks `X-Run-Id` belongs to token's `agent_id` and is `running`; gateway not exposed outside the internal network |
| T11 | **PII in traces** | `tracing.content=metadata_only` per agent; redaction pipeline; Langfuse retention; Langfuse access via Keycloak SSO roles |
| T12 | **Repudiation** | `audit_log` (admin actions), `tool_call_audit` (every tool decision), Keycloak admin & login events; append-only DB grants |
| T15 | **Unauthenticated Ollama abused** (GPU theft, model tampering via `/api/pull`/`/api/delete`) | Ollama bound to an internal network/host interface only, never published to the internet; in compose, no host port unless dev; optional authenticating reverse proxy (`OLLAMA_AUTH_HEADER`); platform never calls Ollama's mutating endpoints outside `platformctl` |
| T16 | **Model output parsing abuse** (malformed tool calls/JSON from local models) | Strict parsing with size limits, unknown tool names rejected, arguments validated against schema at the gateway; repeated protocol errors end the run (`llm_protocol_error`) |
| T13 | **JWT validation flaws** | `jsonwebtoken` with `Validation` pinned to `RS256` (or the realm's algorithm), issuer & audience pinned, clock tolerance 30 s, JWKS cooldown; reject `alg:none`/HS*; tests with forged tokens |
| T14 | **Tool input injection** (e.g. calculator eval) | Strict JSON Schema validation at gateway; no `eval`/`Function`; safe expression parser |

## 4. Secrets management

| Secret | Dev (compose) | Prod |
|--------|---------------|------|
| `ANTHROPIC_API_KEY` (optional) | `.env` (git-ignored); unset = Claude disabled | Secret manager → env |
| `AGENT_SECRET_KEK` | generated by `platformctl dev-secrets` into `.env` | KMS-managed; Phase 2 envelope encryption via KMS/Vault transit |
| `KEYCLOAK_PROVISIONER_SECRET`, `KEYCLOAK_PLATFORM_API_SECRET` | realm import placeholders `dev-…` | rotated, secret manager |
| Langfuse keys | `LANGFUSE_INIT_*` | secret manager |

Rules: `.env` and `*.local.*` in `.gitignore`; `.env.example` with placeholders only; startup fails if `PLATFORM_ENV=prod` and any secret starts with `dev-`.

## 5. Network

- Only platform-api (and Keycloak/Langfuse UIs) exposed publicly. tool-gateway, worker, Redis, Postgres internal-only.
- Worker egress: Ollama (internal), Claude API (only if enabled), Keycloak, tool-gateway, Langfuse. Gateway egress: allowlisted external hosts.
- TLS everywhere outside the local compose network.

## 6. Security testing requirements (part of DoD)

- Policy matrix tests for every endpoint × role (generated table-driven test from doc 04 §10).
- Gateway: tests for each of the 10 checks (doc 03 §6.2) including expired token, wrong audience, wrong issuer, missing scope, disabled agent, run mismatch, forged signature, delegated-token missing scope. M8 (`check7_delegated_tokens`): header missing on a delegated run, garbage, un-exchanged user token, agent token, another user's token, missing scope, delegated token on an autonomous run, `required_role`, tool not delegable; plus an e2e check that no JWT-shaped value reaches Postgres, Redis (after the run) or the trace.
- Redaction: fixtures containing JWTs/secrets never appear in exported spans (use an in-memory span exporter).
- SSRF: test matrix of hostnames resolving to private ranges, redirects to private ranges, IPv6 literals, decimal IP encodings.
- Identity E2E (compose Keycloak after bootstrap; see doc 09 M1): create agent → token has only expected scopes → disable → token request fails and gateway rejects cached token within 30 s.
