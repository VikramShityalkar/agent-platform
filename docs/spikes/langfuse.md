# Spike: Langfuse OTLP ingestion (M5)

**Date:** 2026-11-28 · **Langfuse:** 4.88.0 (self-hosted compose, events_only mode) · **Method:** hand-built OTLP/HTTP **JSON** batches POSTed to `/api/public/otel/v1/traces` (Basic auth + `x-langfuse-ingestion-version: 4`), read back with `GET /api/public/v2/observations?traceId=…&fields=core,basic,io,usage,model,metadata`.

| # | Question (doc 06 `⚠ VERIFY`) | Result | Design impact |
|---|------------------------------|--------|---------------|
| 1 | Endpoint + auth | `200` with Basic `public:secret` and `x-langfuse-ingestion-version: 4`. | As designed (verified at M0 too). |
| 2 | Caller-chosen trace id | The OTLP `traceId` we send (32 hex) **is** the Langfuse trace id. | Deterministic trace id = the run id's UUID as 32 hex (already on `runs.langfuse_trace_id`, M4). No remote-parent trick needed. |
| 3 | `langfuse.observation.type` | `agent`, `generation`, `tool`, `event` → `AGENT`, `GENERATION`, `TOOL`, `EVENT`. Without a type, a model attribute infers `GENERATION`. | As designed. |
| 4 | Generation fields | `langfuse.observation.model.name` → `model`; `…model.parameters` (JSON string) → `modelParameters`; `…usage_details` (JSON string `{input, output}`) → `usageDetails` (+ `total` computed); `…cost_details` (JSON string) → `costDetails`/`totalCost`. `gen_ai.request.model`, `gen_ai.usage.input_tokens`/`output_tokens` (ints) and `gen_ai.usage.cost` also work. | Use the `langfuse.observation.*` names (single place: `attributes.rs`). |
| 5 | `langfuse.observation.completion_start_time` | **Not mapped** — ISO string, ISO with offset and JSON-quoted ISO all left `completionStartTime`/`timeToFirstToken` null. | First-token latency goes into observation metadata (`first_token_ms`). Revisit on Langfuse upgrades. |
| 6 | Input / output | `langfuse.observation.input` / `.output` (JSON strings) → `input`/`output`. | As designed. Root observation carries the run input/output (`langfuse.trace.input/output` are deprecated in v4). |
| 7 | Level / status | `langfuse.observation.level` = `ERROR`, `…status_message` → mapped. | As designed. |
| 8 | Metadata | `langfuse.observation.metadata.<key>` and `langfuse.trace.metadata.<key>` → `metadata.<key>`. Unknown attributes also land in metadata as `attributes.<name>`. | Keep attribute names exact; never put secrets in *any* attribute. |
| 9 | userId / sessionId / environment / version | Set on a span → mapped **for that span**. Spans without them got `environment: "default"`, empty user/session. | Trace-level attributes (user, session, tags, version, release, environment, trace metadata) are put on **every** span, as Langfuse's docs recommend for filtering. |
| 10 | Read API | Field groups must be requested (`fields=core,basic,io,usage,model,metadata`); without them input/usage/model read back as null. Legacy `/api/public/traces*` → disabled (events_only); `/api/public/v2/traces*` → 404. | Read back via v2 observations only (smoke, tests). |

## Decision: OTLP/JSON with a small in-house exporter

Doc 06/ADR-010 planned the Rust OpenTelemetry SDK. Given that (a) Langfuse accepts OTLP/HTTP **JSON** (verified), (b) we need caller-chosen trace ids, an in-memory test sink and a non-blocking drop-oldest queue, and (c) the OTel Rust crates change APIs frequently, `crates/observability` implements a ~200-line batch exporter that POSTs OTLP/JSON. It keeps the separation ADR-010 asked for (infra `tracing` never reaches Langfuse) and the `RunTrace` facade. Recorded in doc 10 (M5).

# Spike: Langfuse REST (M6)

**Date:** 2026-11-28 · **Langfuse:** 4.88.0 (events_only) · **Method:** a script posting to `/api/public/*` with Basic auth, then reading back through the API and through ClickHouse (`default.scores`).

| # | Question (doc 06 `⚠ VERIFY`) | Result | Design impact |
|---|------------------------------|--------|---------------|
| 11 | Score configs | `POST /api/public/score-configs` works for `NUMERIC` (min/max), `BOOLEAN` and `CATEGORICAL` (`categories:[{label,value}]`); `GET ?limit=100` lists them. | `platformctl langfuse bootstrap` creates the configs and skips names that already exist. |
| 12 | Scores | `POST /api/public/scores` works with `traceId`, `name`, `value` (number, or a string for `CATEGORICAL`), `dataType`, `comment`, `metadata`. | As designed. |
| 13 | Idempotent score ids | A client-supplied `id` is an **upsert**: posting the same id again replaces the earlier value (verified: `user_feedback` 1 → −1, comment updated). | The outbox sends deterministic ids (`<run_id>-<score name>`, or `<feedback id>`), so retries never create duplicates. |
| 14 | Score read-back | `GET /api/public/scores` and `/api/public/v2/scores` → **404** in events_only mode. | Tests and the smoke check verify scores in ClickHouse (`default.scores`). Our DB (`evaluation_items.scores`, `feedback`) is the source of truth for API reads. |
| 15 | Datasets / items | `POST /api/public/datasets` (and `/v2/datasets`), `GET /api/public/v2/datasets/{name}`, `POST /api/public/dataset-items` (with `sourceTraceId`, `metadata`), `GET /api/public/dataset-items?datasetName=` and `/dataset-items/{id}` all work. | Dataset endpoints proxy to Langfuse, which stays the source of truth for datasets. |
| 16 | Dataset runs | `POST /api/public/dataset-run-items` (`runName`, `runDescription`, `metadata`, `datasetItemId`, `traceId`) works and creates the run implicitly. `GET /api/public/datasets/{name}/runs[/{run}]` → **404** in events_only. | `GET /v1/evaluations/{id}/compare` is computed from our DB, never from Langfuse dataset-run reads. |
| 17 | Models | `POST /api/public/models` (`modelName`, `matchPattern`, `unit: TOKENS`, `inputPrice`, `outputPrice`) works. | Bootstrap registers Ollama models at zero cost so Langfuse doesn't guess prices. |
