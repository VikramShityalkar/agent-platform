# Runbook: monitoring and alerts

Three signal sources:

| Source | Answers |
|--------|---------|
| Prometheus `/metrics` (this page) | Is the platform healthy? Queues, error rates, denials, drift |
| Langfuse ([langfuse.md](langfuse.md)) | Is the agent good? Per-run traces, cost, latency, scores |
| Postgres audit tables | Who did what? `audit_log`, `tool_call_audit` |

## Endpoints

| Service | URL | Exposure |
|---------|-----|----------|
| tool-gateway | `http://<gateway>:8081/metrics` | always (gateway is internal-only) |
| worker | `http://<worker>:8082/metrics` (`WORKER_ADMIN_BIND`) | always (admin port, internal) |
| platform-api | `http://<api>:8080/metrics` | only when `API_METRICS_ENABLED=true` (default: on in dev, **off in prod** because the API port is public) |

All are unauthenticated: scrape them over the internal network only. `/healthz` (liveness) and `/readyz` (readiness, per-dependency JSON) are on the same ports.

## Metrics

| Metric | Type | Labels | Emitted by |
|--------|------|--------|-----------|
| `http_requests_total` | counter | `service`, `method`, `status` | api, gateway |
| `http_request_duration_seconds_sum` / `_count` | counter | `service` | api, gateway |
| `runs_finished_total` | counter | `status`, `code` (error code, empty on success) | worker |
| `llm_tokens_total` | counter | `direction` (`input`/`output`) | worker |
| `jobs_ready` | gauge | `queue` (`runs`, `evaluations`, `scoring`, `maintenance`) | worker (sweeper leader) |
| `jobs_dead` | gauge | — | worker (sweeper leader) |
| `housekeeping_deleted_total` | counter | `table` | worker (sweeper leader) |
| `tool_calls_total` | counter | `tool` (allowed calls only, else `-`), `decision`, `code` | gateway |
| `identity_reconcile_total` | counter | `kind` (`drifted`, `redisabled`, `resynced`, `orphan`, `error`) | api (reconcile leader) |
| `keycloak_system_client_changes_total` | counter | `client`, `kind` (`changed`, `missing`) | api (every replica) |

Labels never carry ids, tokens or user names, only small fixed sets. The gauges from the sweeper leader come from one worker at a time; aggregate with `max()` across workers.

## Suggested alerts

| Alert | Expression (PromQL sketch) | Severity | Runbook |
|-------|---------------------------|----------|---------|
| System client changed | `increase(keycloak_system_client_changes_total[10m]) > 0` | page | [compromised-agent.md §B](compromised-agent.md) |
| Run queue backing up | `max(jobs_ready{queue="runs"}) > 50` for 10 m | warn | [ollama-capacity.md](ollama-capacity.md) |
| Provider failing | `sum(rate(runs_finished_total{code="llm_unavailable"}[5m])) > 0.1` | warn | [ollama-capacity.md](ollama-capacity.md) |
| Dead jobs | `max(jobs_dead) > 0` | warn | inspect `platform.jobs_dead` |
| Gateway denial spike | `sum(rate(tool_calls_total{decision="denied",code!~"agent_disabled"}[5m])) > 1` | warn | [compromised-agent.md](compromised-agent.md) (scope_denied / run_mismatch bursts suggest token misuse or prompt injection) |
| Identity drift | `increase(identity_reconcile_total{kind=~"drifted\|orphan"}[1h]) > 0` | info | [disable-agent.md](disable-agent.md) §drifted |
| API 5xx | `sum(rate(http_requests_total{service="platform-api",status=~"5.."}[5m])) > 0.5` | warn | API logs by `request_id` |
| Outbox dead letters | SQL in [langfuse.md](langfuse.md) | warn | langfuse.md |

## Logs

JSON in prod (`LOG_FORMAT=json`), with `request_id` on every HTTP span (also returned in the `x-request-id` header and in every problem+json body), and `run_id` in worker spans. Secrets and tokens are wrapped in a redacting type and never logged.
