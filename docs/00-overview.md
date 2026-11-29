# 00 — Overview & Scope

## 1. Problem

Teams want to stand up AI agents quickly, but each agent today is an anonymous script holding someone's API keys. There is no answer to:

- *Who* (which agent, which version, on whose behalf) called this API?
- *What is this agent allowed to do*, and can we revoke it instantly?
- *Is version 7 of this agent better or worse than version 6?*

## 2. Goals

| ID | Goal |
|----|------|
| G1 | **API-first.** Every capability is available over a documented REST API (OpenAPI 3.1). No UI is required for any workflow. |
| G2 | **Agents are identities.** Each agent gets a Keycloak identity on creation; it authenticates with its own credentials and receives scoped, short-lived tokens. Disabling the identity stops the agent everywhere. |
| G3 | **Least privilege per run.** A run's token carries only the scopes for the tools of the agent version being run — never more than the agent's ceiling. |
| G4 | **Reliable execution.** Runs are queued, resumable to the extent of being cleanly failed/retried, cancellable, bounded by limits (turns, tokens, time, tool calls), and stream progress. |
| G5 | **Full observability.** Every run, LLM turn and tool call is traced to Langfuse with agent identity metadata. |
| G6 | **Measurable quality.** Automatic scores on every run, human feedback via API, LLM-as-judge scoring, and dataset-based evaluations comparing agent versions. |
| G7 | **Local-first dev.** `docker compose up` brings up the entire stack, including Keycloak and Langfuse, pre-configured. |
| G8 | **No mandatory cloud LLM.** Works fully offline-capable with **Ollama** (default provider). **Claude** is an optional adapter, enabled by setting an API key; provider and model are chosen per agent version. |

## 3. Non-goals (MVP)

- A web UI (Swagger UI, the Keycloak admin console and the Langfuse UI cover operator needs).
- Arbitrary code execution / sandboxed shells for agents.
- Multi-tenant isolation (designed for, not built — see doc 10).
- Multi-agent orchestration beyond a single agent loop (an `invoke_agent` tool is Phase 2).
- Human-in-the-loop tool approval (Phase 2; the run state machine reserves `requires_action`).
- LLM providers beyond Ollama and Claude (the `LlmProvider` trait allows adding more, e.g. OpenAI-compatible endpoints).
- Pulling/managing Ollama models through the API (operators use `platformctl models pull` or `ollama pull`).
- Fine-tuning, RAG pipelines, vector stores.

## 4. Personas & roles

| Persona | Keycloak realm role | Can |
|---------|--------------------|-----|
| Platform admin | `platform-admin` | Everything, incl. registering tools, managing any agent's identity |
| Agent developer | `agent-developer` | Create/edit own agents & versions, run them, run evaluations, manage datasets |
| Agent operator | `agent-operator` | Run published agents, view runs, give feedback, cancel runs |
| Viewer | `viewer` | Read agents, runs, evaluations |
| Agent (machine) | — (client service account, `principal_type=agent`) | Call the tool gateway within its scopes; (Phase 2) invoke other agents |
| External system | client with `agent-operator` service-account role | Trigger runs via API (CI, backend services) |

## 5. Glossary

| Term | Meaning |
|------|---------|
| **Agent** | A named, owned, long-lived entity. Has many versions and exactly one identity. |
| **Agent version** | Immutable snapshot of config: provider + model, system prompt, tools, limits, output schema. Numbered 1..n. One version is `published` (the default for runs). |
| **LLM provider** | A backend that runs models behind the `LlmProvider` adapter: `ollama` (default) or `anthropic` (Claude, optional). |
| **Agent identity** | The Keycloak confidential client `agent-<agent_id>` with a service account, plus the platform's record of it. |
| **Tool** | A capability an agent can invoke (built-in or registered HTTP tool). Each tool maps to one Keycloak client scope `tool:<name>`. |
| **Tool gateway** | Service that executes tool calls. It trusts nothing but a valid agent token carrying the right scope. |
| **Run** | One execution of an agent version on an input. Has a status, steps, output, usage, and a Langfuse trace. |
| **Step** | One unit inside a run: an LLM turn or a tool call. |
| **Thread** | Ordered conversation history shared by successive runs (multi-turn chat with an agent). |
| **Run mode** | `autonomous` (agent acts as itself) or `delegated` (agent acts on behalf of the triggering user; both identities checked). |
| **Score** | A named value attached to a run's trace in Langfuse (numeric / boolean / categorical). |
| **Dataset** | A Langfuse dataset of `{input, expected_output}` items. |
| **Evaluation** | A job that runs one agent version over a dataset and scores every item. |
| **Scorer** | A function producing a score: deterministic (exact match, regex, JSON-schema, tool-called) or LLM-judge. |

## 6. MVP boundary (what "done" means)

A developer can, using only `curl` and a Keycloak token:

1. Create an agent → a Keycloak client `agent-<id>` appears with only the scopes of its tools.
2. Publish a version and start a run → the run executes asynchronously on a local **Ollama** model (no cloud key needed), streams events over SSE, calls tools through the gateway with the agent's token, and completes with output and usage.
3. Open the Langfuse trace for that run → see the turns, tool calls, identity metadata, and automatic scores.
4. Disable the agent identity → in-flight runs fail at their next tool call; new runs are rejected.
5. Create a dataset, run an evaluation of v1 and v2, and compare the aggregate scores via API and in Langfuse.
6. Post human feedback on a run → it appears as a Langfuse score.
7. If `ANTHROPIC_API_KEY` is configured: create a version of the same agent on Claude and compare it with the Ollama version in one evaluation. With no key, everything in 1–6 still works.

Delegated mode (M8) is in the plan but can be cut from MVP by reviewers without affecting 1–6.
