# Spike: Ollama native API (M4)

**Date:** 2026-11-27 · **Ollama:** 0.40.17 (host) · **Model:** `qwen2.5:3b` (`qwen3:8b` was not pulled on the dev machine; the wire format is model-independent) · **Fixtures:** `crates/llm-ollama/tests/fixtures/*.ndjson` (recorded verbatim)

Every `⚠ VERIFY` in doc 03 §5.4, checked with `curl` against the real server:

| # | Question | Result | Design impact |
|---|----------|--------|---------------|
| 1 | `POST /api/chat` with `stream: true` returns NDJSON? | Yes, one JSON object per line. Text arrives as `message.content` deltas; the last line has `done: true`, `done_reason`, `prompt_eval_count`, `eval_count`, `prompt_eval_cached_count` (new), durations in ns. | As designed. |
| 2 | Tool-call shape | `message.tool_calls[] = { id, function: { index, name, arguments } }`. **Each parallel call arrives in its own chunk** (not all in the final one). `arguments` is a JSON object. | Accumulate calls across chunks. Ids **are** supplied by 0.40 (`call_xxxxxxxx`); synthesis (`call_<turn>_<index>`) stays as a fallback for older servers / missing ids. Still accept `arguments` as a JSON string. |
| 3 | `done_reason` with tool calls | `"stop"` (same as a plain answer). | Stop mapping per §5.4 rule 8: `stop` + calls → `ToolUse`. |
| 4 | `done_reason` when `num_predict` is hit | `"length"`. | → `MaxTokens` / `llm_max_tokens`. |
| 5 | Tool-result message fields | `{ "role": "tool", "tool_call_id": "<id>", "tool_name": "<name>", "content": "<string>" }` accepted; the model used the result (`after_tool_result.ndjson`). | Send both `tool_call_id` and `tool_name`, one message per result, in call order. |
| 6 | Assistant replay with tool calls | Sending back `{ role: "assistant", content: "", tool_calls: [...] }` exactly as received works. | Store the native assistant message in `provider_raw` and replay it verbatim. |
| 7 | Prompt longer than `num_ctx` | **Silently truncated** — `num_ctx: 2048` with a ~3000-word prompt gave `prompt_eval_count: 1026`, no error. | Confirms §5.4 rule 3: always send `num_ctx` and pre-check the prompt size; fail with `llm_context_overflow` rather than run on a truncated prompt. Estimate = chars / 3 (conservative for English; tokenizers vary). |
| 8 | Structured output | `format: <JSON Schema>` returns schema-conforming JSON (`structured_output.ndjson`). | As designed (§5.4 rule 9). |
| 9 | Unknown model | HTTP **404**, body `{"error":"model 'nope:1b' not found"}`. | → `ModelNotFound` / `llm_model_not_found`. |
| 10 | Capabilities | `/api/show` → `capabilities: ["completion","tools"]`; `/api/tags` lists them too (M0). Context size in `model_info["<arch>.context_length"]`. | As designed. |
| 11 | Connection refused | TCP refusal before any byte (no HTTP status). | → `Unavailable` / `llm_unavailable`, retried ≤ 2 times. |

Not verifiable on this machine (no thinking-capable model pulled): `think: true` and `message.thinking`. The adapter implements them per doc 03 §5.4 rule 10; re-check when a reasoning model (e.g. `qwen3:8b`) is pulled — it's an `⚠ VERIFY` that remains open.
