# Runbook: data retention and housekeeping

Policy: [doc 05 §5](../05-data-model.md). Two mechanisms, split by database privilege.

## 1. Automatic housekeeping (worker, hourly)

Runs on the sweeper leader (one worker, Postgres advisory lock) with the application role:

| Table | Rule |
|-------|------|
| `idempotency_keys` | older than 24 h (the replay window) |
| `jobs_dead` | dead-lettered more than 30 days ago |
| `outbox` | delivered more than 7 days ago (scoring drainer) |

Deleted rows are counted in `housekeeping_deleted_total{table}` on the worker's `/metrics`.

## 2. `platformctl retention` (operator, daily)

The tables holding conversation content and audit trails are **append-only for the application role** (`UPDATE`/`DELETE` revoked). A compromised API or worker therefore cannot erase its tracks. Retention runs as `platform_migrator` instead:

```bash
platformctl retention --dry-run                      # counts only
platformctl retention                                # defaults: --content-days 90 --audit-days 365 --archived-agent-days 30
```

| Step | Deletes | Default |
|------|---------|---------|
| Content | `run_messages`, `run_steps` of runs **finished** more than N days ago. The `runs` row stays (status, usage, cost, input, output). | 90 days |
| Audit | `audit_log`, `tool_call_audit` older than N days (minimum 30) | 365 days |
| Archived agents | Keycloak client of agents archived more than N days ago (provisioner guard applies); the identity's encrypted secret is wiped; an `identity.delete` audit row is written | 30 days |

Needs `DATABASE_MIGRATOR_URL`, and `KEYCLOAK_PROVISIONER_CLIENT_SECRET` if any archived agent is due.

Schedule it, for example as a Kubernetes `CronJob` running the `platformctl` image daily, or a cron entry on an ops host. It is idempotent; a failed run simply catches up next time. A Keycloak failure on one archived agent is reported and skipped, never forced.

## 3. Outside the platform database

- **Langfuse** keeps its own copy of trace content: set its data-retention setting to match `--content-days` (doc 06).
- **Redis** run event streams expire after 24 h; delegated tokens are deleted when the run ends and expire by TTL anyway.
- **Keycloak** login and admin events: set the realm's event expiration to match your audit policy.
- **Backups** contain everything above: align backup retention, or deleted data lives on in them.

## Not covered yet

- `runs.input`/`runs.output`, `evaluation_items.input`/`expected_output` and `feedback.comment` are kept with the run row. If they may hold personal data beyond 90 days, extend the content step before relying on it for compliance.
- Threads whose runs are past the content window lose their history (later runs in the thread no longer see it).
