# Runbook: rotating secrets

Which secret does what: [doc 07 §1 and §4](../07-security.md). Never paste a secret into a ticket, chat, log or Langfuse.

| Secret | Blast radius if leaked | Rotation downtime |
|--------|------------------------|-------------------|
| One agent's client secret | Act as that agent (its tool scopes) | None |
| `KEYCLOAK_PROVISIONER_CLIENT_SECRET` | Create/modify/delete **any** client in the realm (doc 02 §9) | API only, seconds |
| `KEYCLOAK_PLATFORM_API_CLIENT_SECRET` | Exchange stolen user tokens for gateway tokens | Delegated runs only, seconds |
| `AGENT_SECRET_KEK` | Decrypt every stored agent secret (with a DB dump) | Workers paused for the window |
| Langfuse key pair | Read/write traces and scores | None (outbox buffers scores) |
| Postgres role passwords | Data access | Rolling restart |

## 1. One agent's credentials

```bash
curl -s -X POST "$API/v1/agents/$AGENT/identity/rotate-credentials" -H "Authorization: Bearer $TOKEN"
```

Keycloak regenerates the secret, the platform stores it encrypted, and the old secret stops working immediately (`401 unauthorized_client`). Tokens already issued stay valid until they expire (≤ 5 min, audience `tool-gateway` only). To cut those off too, disable the identity first ([disable-agent.md](disable-agent.md)), rotate, then enable.

## 2. `platform-provisioner` secret

1. Keycloak admin console → realm `agents` → Clients → `platform-provisioner` → Credentials → **Regenerate**.
2. Put the new value in `KEYCLOAK_PROVISIONER_CLIENT_SECRET` (secret manager) for **platform-api** and any host that runs `platformctl retention`.
3. Restart platform-api. Until then, agent create/rotate/disable calls return `502 keycloak_unavailable`; runs are unaffected.
4. Expect one `keycloak_system_client_changes_total{client="platform-provisioner"}` alert per API replica (the secret's creation time is a watched attribute). Acknowledge it: it is this rotation.

## 3. `platform-api` secret

Same steps on client `platform-api`, env `KEYCLOAK_PLATFORM_API_CLIENT_SECRET`. Between regeneration and restart, new **delegated** runs fail with `502 keycloak_unavailable`; autonomous runs are unaffected. Expect the system-client alert for `platform-api`.

## 4. `AGENT_SECRET_KEK` (key-encryption key)

The platform holds **one** KEK at a time (`AGENT_SECRET_KEK_ID` is stored next to each ciphertext; a ciphertext with another id fails with `UnknownKek`). Rotating the KEK means re-encrypting every agent secret, which in MVP is done by rotating every agent's credentials:

1. Announce a window; stop the workers (`WORKER_SHUTDOWN_GRACE_MS` lets running runs finish or fail with `worker_shutdown`).
2. Generate a new 32-byte key (`openssl rand -base64 32`) and a new id (`k2`). Set both on platform-api **and** workers.
3. Restart platform-api, then rotate every non-archived agent:

   ```bash
   for a in $(curl -s "$API/v1/agents?limit=100" -H "Authorization: Bearer $ADMIN" | jq -r '.data[] | select(.status=="active") | .id'); do
     curl -s -X POST "$API/v1/agents/$a/identity/rotate-credentials" -H "Authorization: Bearer $ADMIN" >/dev/null && echo "rotated $a"
   done
   ```

   (Page with `next_cursor` beyond 100 agents.) Check nothing is left on the old key:

   ```sql
   SELECT count(*) FROM platform.agent_identities WHERE secret_ciphertext IS NOT NULL AND kek_id <> 'k2';
   ```

4. Start the workers. Delegated tokens sealed under the old key (in Redis, ≤ 5 min) can no longer be opened: those queued delegated runs fail with `delegation_expired` and must be resubmitted.

Phase 2 replaces this with envelope encryption via KMS/Vault transit (ADR-009).

## 5. Langfuse keys

Langfuse UI → project settings → API keys → create a new pair; set `LANGFUSE_PUBLIC_KEY`/`LANGFUSE_SECRET_KEY` on api and worker; rolling restart; delete the old pair in Langfuse. Scores produced meanwhile wait in `platform.outbox` and are delivered after the restart (doc 05).

## 6. Postgres passwords

```sql
ALTER ROLE platform_app PASSWORD '<new>';        -- as a superuser
```

Update `DATABASE_URL` everywhere (api, gateway, worker) and roll the deployments. `platform_migrator` (`DATABASE_MIGRATOR_URL`) is used only by `platformctl migrate` and `platformctl retention`.

## After any rotation

- `PLATFORM_ENV=prod` refuses to start with secrets that look like dev placeholders (`dev-…`, `__GENERATE…`) or are shorter than 16 characters, so a half-finished rotation fails loudly at startup instead of running with a weak value.
- Record who rotated what and why in your change log; the platform's `audit_log` records agent credential rotations (`identity.rotate`) but not system-secret changes.
