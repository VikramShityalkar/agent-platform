# Runbook: compromised agent, or a system-client alert

Two triggers:

- **A.** An agent's secret or token may be exposed, or an agent was prompt-injected into harmful tool use.
- **B.** The alert `keycloak_system_client_changes_total` fired, or the API logged `security-relevant change on a Keycloak system client`.

Work in this order: contain, then scope, then eradicate, then recover. Keep a timeline.

## A. Compromised agent

### 1. Contain (minutes)

1. Kill switch: `POST /v1/agents/{id}/identity/disable` with an incident reason ([disable-agent.md](disable-agent.md)). Stolen tokens are rejected at the gateway at once (≤ 30 s without Redis); the stolen secret can no longer mint tokens.
2. Cancel the agent's running and queued runs.
3. Rotate the secret even though the client is disabled, so re-enabling cannot revive the leaked one: `POST …/identity/rotate-credentials`.

### 2. Scope (what did it do?)

Every gateway decision is audited, allowed or denied. Raw tool input is never stored, only its hash:

```sql
SELECT ts, run_id, tool_name, decision, deny_code, outcome, delegated_user_sub, token_jti
  FROM platform.tool_call_audit
 WHERE agent_id = 'agt_…' AND ts > now() - interval '7 days'
 ORDER BY ts;
```

- `token_jti` values you don't find on the agent's own runs point to a token used outside the platform. Search Keycloak's events for that client (admin console → Events).
- Run content (owner/admin): `GET /v1/runs/{id}/messages`, and the run's Langfuse trace (`trace.url` on the run). Check what the model was told, including fetched pages: that is where injections come from.
- Delegated runs: `delegated_user_sub` names the users whose rights were used. Tell them.
- Admin changes: `SELECT * FROM platform.audit_log WHERE resource_id = 'agt_…' ORDER BY ts;`

### 3. Eradicate

- Prompt injection through `http_fetch`: tighten `allowed_domains` in a new version, drop tools the task doesn't need, and add an output schema or a `tool_not_called` evaluation scorer for the abused tool.
- Leaked secret: find where it leaked from. Secrets are only ever decrypted inside the worker. They never reach logs, the API, Langfuse or Redis, so check worker hosts and memory dumps.
- Retire the affected version(s).

### 4. Recover

Publish a fixed version, run an evaluation (with `tool_not_called` scorers for the abused path), publish with `require_evaluation_id`, then `POST …/identity/enable`.

## B. System-client alert (FGAP fallback)

Keycloak's `manage-clients` role lets `platform-provisioner` modify **any** client, including `platform-api` (doc 02 §9). The fine-grained restriction (FGAP v2) is not in place (doc 10, M9). As compensating controls:

- the provisioner code refuses to touch clients that aren't `agent-*` + `platform.managed=true`, with two narrow exceptions: attaching `tool:*` scopes to `platform-api` for delegable tools (M8), and nothing else;
- every API replica fingerprints the security-relevant settings of `platform-api`, `tool-gateway` and `platform-provisioner` every 5 min and alerts on change. Watched: flows, public/confidential, redirect URIs, web origins, attributes, default scopes, protocol mappers, and non-`tool:*` optional scopes. The log names the changed **fields** only, never values.

When it fires:

1. Was it a planned change? Secret rotation (attribute `client.secret.creation.time`), a realm-as-code deployment, or (in dev) a `platformctl bootstrap` re-run are expected causes. Check your change log.
2. If not planned: Keycloak admin console → Realm settings → Events → Admin events (enable *Save events* and *Include representation* if they are off). Find who changed the client.
3. If the actor is `service-account-platform-provisioner`, treat the provisioner secret as compromised. Rotate it ([secret-rotation.md §2](secret-rotation.md)), restore the client settings from your realm-as-code source (doc 08 §7; in dev, `platformctl bootstrap` re-applies them), and review all `agent-*` clients through the reconciler report in the API logs (`identity reconcile`).
4. A **missing** system client (`kind="missing"`) breaks authentication platform-wide. Restore it from realm-as-code or your Keycloak backup (dev: `platformctl bootstrap`).

The baseline resets when the API restarts. A change made while every replica was down is not detected, so keep Keycloak admin events on in production.
