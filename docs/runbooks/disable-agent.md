# Runbook: disabling an agent (kill switch)

Use when an agent misbehaves: unexpected tool calls, runaway cost, a bad version shipped, or an owner asks. Disabling is instant and fully reversible. For a suspected **credential compromise** follow [compromised-agent.md](compromised-agent.md) instead (it starts with these steps).

## 1. Disable

```bash
curl -s -X POST "$API/v1/agents/$AGENT/identity/disable" \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"reason":"INC-123: unexpected http_fetch volume"}'
```

Allowed for the agent's owner (`agent-developer`) and `platform-admin`. What happens, in order:

1. The Keycloak client `agent-<id>` is disabled: no new agent tokens (`401 invalid_client`).
2. The API publishes on Redis `agent-status`; every gateway drops its cached status, so tokens that are still valid get `403 agent_disabled` on their next tool call. Without Redis the gateway cache expires within **30 s**.
3. New runs are refused with `409 identity_disabled`. Running runs fail on their next token fetch or tool call.
4. An `audit_log` row `identity.disable` records who, when and the reason.

## 2. Stop what is already running

```bash
# Running and queued runs of the agent
curl -s "$API/v1/runs?agent_id=$AGENT&status=running" -H "Authorization: Bearer $TOKEN" | jq -r '.data[].id'
curl -s "$API/v1/runs?agent_id=$AGENT&status=queued"  -H "Authorization: Bearer $TOKEN" | jq -r '.data[].id'
# Cancel each
curl -s -X POST "$API/v1/runs/$RUN/cancel" -H "Authorization: Bearer $TOKEN"
```

## 3. Verify

```bash
curl -s "$API/v1/agents/$AGENT/identity" -H "Authorization: Bearer $TOKEN" | jq '.status'   # "disabled"
```

```sql
-- Gateway decisions for the agent since the disable (expect only denials)
SELECT ts, tool_name, decision, deny_code FROM platform.tool_call_audit
 WHERE agent_id = 'agt_…' AND ts > now() - interval '15 minutes' ORDER BY ts DESC;
```

The tool-gateway metric `tool_calls_total{decision="denied",code="agent_disabled"}` rises while stale tokens are rejected.

## 4. Fix and re-enable

- Bad version: create a fixed version (`POST /v1/agents/{id}/versions`), evaluate it, publish it, retire the bad one (`…/versions/{n}/retire`, which also removes scopes only it used from the agent's Keycloak ceiling).
- Then:

```bash
curl -s -X POST "$API/v1/agents/$AGENT/identity/enable" -H "Authorization: Bearer $TOKEN"
```

## Permanently retiring an agent

`DELETE /v1/agents/{id}` archives it: queued runs are cancelled and the identity is disabled. `platformctl retention` deletes the Keycloak client and wipes the stored secret 30 days later ([retention.md](retention.md)).

## If the identity shows `drifted`

Someone changed the client in Keycloak by hand, or a scope sync failed. The reconciler (every 5 min) re-syncs scopes and re-disables clients that should be disabled. A client re-enabled in Keycloak while the platform says *disabled* is disabled again automatically. For a missing client: `POST /v1/agents/{id}/identity/reprovision`.
