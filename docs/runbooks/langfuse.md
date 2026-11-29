# Runbook: Langfuse (scores, dashboards, judge calibration)

Applies to Langfuse 4.88 (self-hosted, events_only mode). Design: [doc 06](../06-evaluation-langfuse.md); verified API behaviour: [spikes/langfuse.md](../spikes/langfuse.md).

## 1. First-time setup

```powershell
cargo run -p platformctl -- langfuse check       # OTLP ingestion + auth
cargo run -p platformctl -- langfuse bootstrap   # score configs, ollama-local model, platform-smoke dataset (idempotent)
```

Bootstrap registers every platform score name as a score config (doc 06 §4). It also registers a zero-cost `ollama-local` model pattern, so Langfuse doesn't price local models like hosted ones, and the `platform-smoke` dataset (3 calculator questions with exact answers).

## 2. Where scores come from

| Source | Names | Path |
|--------|-------|------|
| Every terminal run | `run_success`, `terminal_status`, `error_code`, `tool_error_rate`, `turns`, `limit_hit`, `output_schema_valid` | worker → `platform.outbox` → `POST /api/public/scores` |
| Human feedback | `user_feedback`, `user_rating`, `user_correction` | `POST /v1/runs/{id}/feedback` → outbox |
| Evaluations | deterministic scorers + `llm_judge` rubrics | evaluation job → outbox |
| Online judges | rubrics listed in the agent's `judges`, sampled by `tracing.judge_sample_rate` | `scoring` queue (`judge_run`) → outbox |

All scores carry deterministic ids, so redelivery is an upsert.

**Outbox health:**

```sql
-- pending (should drain within seconds while Langfuse is up)
SELECT count(*) FROM platform.outbox WHERE delivered_at IS NULL AND next_attempt_at < 'infinity';
-- dead-lettered after OUTBOX_MAX_ATTEMPTS (alert on > 0)
SELECT id, kind, attempts, last_error FROM platform.outbox WHERE next_attempt_at = 'infinity';
-- replay dead letters after fixing the cause
UPDATE platform.outbox SET attempts = 0, next_attempt_at = now() WHERE next_attempt_at = 'infinity';
```

Langfuse's score read API is disabled in events_only mode. To check that scores arrived, query ClickHouse:

```sql
SELECT name, value, string_value, comment FROM default.scores WHERE trace_id = '<32-hex trace id>' ORDER BY timestamp;
```

## 3. Dashboards (saved views)

Create these in the Langfuse UI (Dashboards → New dashboard). Filters use the trace tags and metadata the platform sets on every span (doc 06 §3).

| Dashboard | Widgets | Filter / group by |
|-----------|---------|-------------------|
| **Agent health** (one per agent) | Traces per day; mean `run_success`; p50/p95 latency; cost per trace; mean `tool_error_rate`; mean judge scores (`correctness`, `helpfulness`, …) | tag `agent:<slug>`, group by `version` |
| **Providers & models** | Tokens (input/output), latency, `metadata.first_token_ms`, cost; Claude cache ratio = `cache_read_input_tokens / input` | observation type GENERATION, group by model |
| **Provider comparison** | Same agent, Ollama version vs Claude version | dataset runs of one dataset (`evl_<id> · <slug> v<n>`), or `GET /v1/evaluations/compare` |
| **Failures** | Traces with `level = ERROR`; distribution of `error_code`; `limit_hit ≠ none` | score `run_success = 0`, group by `error_code` |
| **Judges** | Judge cost and latency; invalid-verdict rate (attempt 2 present) | trace name `judge:*`, tag `judge` |

Judge traces are separate from agent traces (`judge:<id>`, tag `judge`, `metadata.target_trace_id`), so agent cost excludes judge cost.

## 4. Judge calibration (before trusting a judge on a dataset)

Small local judges are noisy. Calibrate each rubric against human labels before you gate publishes on it.

1. **Pick ~30 runs** of the agent: a mix of good and bad answers, from production or an evaluation.
2. **Label them**: a reviewer posts `user_correction` (`correct` / `partially_correct` / `incorrect`) per run via `POST /v1/runs/{id}/feedback`, or uses a Langfuse annotation queue.
3. **Judge them**: promote the runs into a dataset with `POST /v1/datasets/{name}/items/from-run`, passing `expected_output` = the reviewer's corrected answer. Then evaluate with `{id: "llm_judge", params: {rubric: "correctness"}}`.
4. **Compare**: map labels to 1 / 0.5 / 0 and compute agreement from `GET /v1/evaluations/{id}/items` (judge score vs label).
   - Exact agreement **≥ 80 %**, and
   - no `incorrect` item scored 1.

   Also look at `aggregates.correctness.missing`: missing verdicts mean the judge model struggles with the JSON format.
5. **Record** the result in the table below. Re-calibrate when `JUDGE_MODEL` or a rubric version changes. The rubric version is in every judge score's metadata.

| Date | Rubric (version) | Judge provider / model | Items | Agreement | Missing | Decision |
|------|------------------|------------------------|-------|-----------|---------|----------|
| — | correctness (1) | ollama / qwen3:8b | — | — | — | not yet calibrated |

For gating decisions, prefer `JUDGE_PROVIDER=anthropic` with `JUDGE_MODEL=claude-sonnet-5-5` (or `claude-opus-5-5`) when it is configured. It is markedly more reliable than small local models.

## 5. Failure modes

| Symptom | Cause | Action |
|---------|-------|--------|
| Outbox pending grows | Langfuse down or keys wrong | Check `platformctl langfuse check`; rows retry with backoff 1 s → 10 min, then dead-letter |
| Evaluation `failed` with `langfuse_unavailable` | Dataset items could not be fetched | Fix Langfuse, then start a new evaluation |
| Evaluation `failed` with `dataset_not_found` | Dataset renamed/deleted | Recreate or point to the right dataset |
| Judge scores mostly `missing` | Judge model can't produce the JSON verdict | Use a larger judge model or Claude; see §4 |
| Spans dropped (`langfuse span queue full` warnings) | Export slower than span production | Raise `LANGFUSE_EXPORT_BATCH_SIZE`, check Langfuse latency |
