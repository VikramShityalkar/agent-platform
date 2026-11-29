# Runbook: Ollama capacity

Ollama is the default provider and usually the platform's bottleneck: one GPU (or CPU) serves every run and every LLM judge. Design: [doc 03 §5.4](../03-agent-runtime.md), [doc 08 §2.1](../08-local-dev-deployment.md).

## Symptoms → cause

| Symptom | Likely cause | Look at |
|---------|--------------|---------|
| Runs sit in `queued` | Worker or provider concurrency saturated | `jobs_ready{queue="runs"}` (worker `/metrics`); `GET /v1/runs?status=queued` |
| Runs fail `llm_unavailable` | Ollama down/unreachable, or overloaded past retries | `curl $OLLAMA_BASE_URL/api/tags`; API `/readyz` → `ollama` check |
| Runs fail `timed_out` with few turns | Model too slow for `timeout_seconds` (CPU, model too big, swapping) | Turn latency in Langfuse generations; `ollama ps` |
| Runs fail `llm_context_overflow` / `thread_too_long` | Prompt + history beyond `num_ctx` | Raise `model.params.num_ctx` in a new version (costs VRAM) or start a new thread |
| `llm_model_not_found` | Model removed or not pulled on this Ollama host | `platformctl models list` |
| First run after idle is slow | Model unloaded (`keep_alive`) and loading from disk | `model.params.keep_alive` (e.g. `"30m"`) |
| Evaluations crawl | Judges share the same Ollama | `JUDGE_PROVIDER`/`JUDGE_MODEL`, evaluation `concurrency` |

## The knobs (from Ollama outward)

1. **Ollama server**: `OLLAMA_NUM_PARALLEL` (requests per loaded model), `OLLAMA_MAX_LOADED_MODELS`, `OLLAMA_KEEP_ALIVE`. Each parallel slot reserves context memory: VRAM ≈ weights + `NUM_PARALLEL × num_ctx × per-token KV size`. If it doesn't fit, Ollama silently falls back to CPU layers, which is very slow.
2. **Platform → Ollama**: `OLLAMA_MAX_CONCURRENCY` (per worker process, default 2). Set **workers × OLLAMA_MAX_CONCURRENCY ≤ OLLAMA_NUM_PARALLEL**. More just queues inside Ollama, where timeouts still tick.
3. **Worker**: `WORKER_CONCURRENCY` (claimed runs per process, default 8). Runs above the provider limit wait for a permit while holding a claim, so keep it modest on Ollama-only deployments.
4. **Per agent**: `max_concurrency` on the agent (default 10) stops one agent from starving the others.
5. **Per run**: `limits.timeout_seconds`, `max_turns`, `max_output_tokens_per_turn`, and `model.params.num_ctx` (default 32 768; smaller contexts are faster and lighter).
6. **Per caller**: `RATE_LIMIT_RUNS_PER_MIN` (default 60/min per principal, `429` with `Retry-After`).

## Model choice

- Use a **tool-capable** model of at least 7–8B for real agents (`qwen3:8b` default). The M4 spike saw a 3B model mistype numbers it had just been given.
- Restrict what developers can pick with `OLLAMA_ALLOWED_MODELS` so nobody publishes an agent on a 70B model the GPU can't hold.
- Pre-pull models on every Ollama host (`platformctl models pull qwen3:8b`, or an init job in Kubernetes). Agent creation validates that the model is present and tool-capable (`422 model_not_available`), but a host replaced later may not have it.

## Scaling out

- **More GPUs, one endpoint**: put several Ollama hosts behind a load balancer with sticky routing per model, and point `OLLAMA_BASE_URL` at it. Each host must have the same models.
- **Separate judges**: point judges at a different, cheaper model (`JUDGE_MODEL`) so evaluations don't compete with production runs. Evaluation runs are already queued at lower priority (200) than interactive runs (100).
- **Hybrid**: move quality-critical agents to Claude by creating a new version with `provider: anthropic` (requires `ANTHROPIC_API_KEY`; M7). Evaluate the two versions against each other first.

## Security reminders

Ollama has no authentication. Bind it to an internal interface, never publish its port, and if it must cross a network, front it with an authenticating proxy and set `OLLAMA_AUTH_HEADER` (doc 07 T15). The platform never calls Ollama's mutating endpoints (`/api/pull`, `/api/delete`) outside `platformctl`.
