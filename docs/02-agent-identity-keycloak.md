# 02 — Agent Identity with Keycloak

Target: **Keycloak 26.x** (compose pins `26.8`; 26.8.2 was current at M0). Everything marked `⚠ VERIFY` must be proven by the M1 identity spike tests before later milestones depend on it.

## 1. Principles

1. **An agent is a principal, not a feature of a user.** It has its own credentials and its own token `sub` (its service-account user).
2. **Keycloak is the ceiling; the platform requests the floor.** Keycloak decides which scopes an agent may *ever* receive (client scope assignments). The runtime requests, per run, only the scopes needed by that run's agent version.
3. **Short-lived, audience-restricted tokens.** Agent access tokens live ≤ 5 minutes and are only valid at the tool gateway (and platform API for Phase 2 agent-to-agent).
4. **One kill switch.** Disabling the Keycloak client (or the agent via API, which disables the client) stops new tokens immediately; the gateway additionally checks the platform's agent status so already-issued tokens stop working within the gateway's cache TTL (≤ 30 s).
5. **Tokens never enter the LLM context, logs, or Langfuse.** Only claim summaries (client_id, scopes, exp) are recorded.

## 2. Realm design

Single realm **`agents`** (name configurable) holding humans, system clients, and agent clients.

### 2.1 Clients

| Client ID | Type | Purpose | Key settings |
|-----------|------|---------|--------------|
| `platform-api` | confidential, **no flows except token-exchange** | Resource server (audience) for the REST API. Also the *requester* for delegated token exchange (§7). | Standard flow OFF, direct access OFF, service account OFF, *Standard token exchange* ON |
| `tool-gateway` | bearer-only equivalent (confidential, all flows OFF) | Audience for agent tokens | All flows OFF |
| `platform-provisioner` | confidential, service account ON | Used by platform-api to call the Admin REST API to manage `agent-*` clients | SA roles: `realm-management` → `manage-clients`, `view-clients`, `query-clients` (see §9 hardening); default scope **`kc-admin-api`** (Keycloak 26.8 built-in; without it the Admin API answers 401 — spike #13) |
| `platform-cli` | public, device-authorization grant + PKCE auth code | How humans get tokens for `curl` (device flow) and Swagger UI | Default scopes include `platform-api` audience mapper |
| `langfuse` | confidential, standard flow | SSO into the Langfuse UI | redirect `http://localhost:3000/api/auth/callback/keycloak` |
| `agent-<agent_id>` | confidential, **service account ON, all other flows OFF** | One per agent (created by the platform) | See §3 |
| `svc-<name>` | confidential, service account ON | External systems that trigger runs | SA realm role `agent-operator` |

### 2.2 Realm roles (humans & system clients)

`platform-admin`, `agent-developer`, `agent-operator`, `viewer`. Composite: `platform-admin` ⊃ `agent-developer` ⊃ `agent-operator` ⊃ `viewer`.

Agent service accounts get **no realm roles** in MVP. (Phase 2: `agent-invoker` for agent-to-agent.)

### 2.3 Client scopes

| Client scope | Type | Mappers | Assigned to |
|--------------|------|---------|-------------|
| `platform-principal` | realm **default** scope | realm roles → flat `roles` claim | all clients |
| `platform-api-audience` | default | Audience mapper → `platform-api`; hardcoded `principal_type=user` | `platform-cli`, `platform-cli-dev`, `svc-*` (never agents) |
| `tool-gateway-audience` | (assigned as default on agent clients) | Audience mapper → `tool-gateway` | `agent-*` |
| `agent-principal` | (assigned as default on agent clients) | hardcoded `principal_type=agent` | `agent-*` |

*Revised at M1 (docs/spikes/keycloak.md #2, #3):* a realm-default `principal_type=user` mapper overrode a client-level `agent` mapper, and the provisioner may not create protocol mappers at all. So `principal_type` is set by scopes that agents and humans never share, and agent clients carry **no per-client mappers**.
| `tool:<tool_name>` | **optional**, one per registered tool, `include.in.token.scope=true` | none (the scope string is the permission) | `agent-*` as optional scopes, per agent config |

The platform creates/deletes `tool:<name>` client scopes when tools are registered/removed (doc 03 §6.4). Built-in tools' scopes, and all scopes above, are upserted by `platformctl bootstrap` (the realm import holds only realm settings, roles and system clients — doc 08 §3).

Scope naming rule: `tool:` + tool name matching `^[a-z][a-z0-9_]{1,62}$`.

### 2.4 Realm settings

- Access token lifespan: 5 min (realm default); agent clients override to **300 s**.
- Client-credentials refresh tokens: OFF (Keycloak default "Use refresh tokens for client credentials grant" = off). Worker re-requests instead.
- Revoke refresh token: ON. SSO session idle: 30 min (humans).
- Brute force detection ON. Event logging (login + admin events, with representation) ON — this is the identity audit trail.
- `frontendUrl`/hostname: see doc 08 §3 (issuer vs internal URL).

## 3. The agent identity model

### 3.1 Agent client representation

Created by `crates/keycloak-admin` on `POST /v1/agents`:

```jsonc
{
  "clientId": "agent-agt_01jd8x…",          // deterministic from agent id
  "name": "Agent: <agent name>",
  "description": "Managed by agent-platform. Do not edit manually.",
  "enabled": true,
  "protocol": "openid-connect",
  "publicClient": false,
  "clientAuthenticatorType": "client-secret",    // MVP; private_key_jwt later (ADR-009)
  "serviceAccountsEnabled": true,
  "standardFlowEnabled": false,
  "implicitFlowEnabled": false,
  "directAccessGrantsEnabled": false,
  "frontchannelLogout": false,
  "attributes": {
    "access.token.lifespan": "300",
    "client_credentials.use_refresh_token": "false",
    "platform.managed": "true",
    "platform.agent_id": "agt_01jd8x…",
    "platform.owner": "<owner sub>"
  },
  "fullScopeAllowed": false,                      // agents need no role mappings (spike note)
  "defaultClientScopes": ["platform-principal", "tool-gateway-audience", "agent-principal"],
  "optionalClientScopes": ["tool:http_fetch", "tool:calculator"]    // ceiling
}
```

Verified (spike #1, #7, #8): `access.token.lifespan` sets `exp − iat`; `client_credentials.use_refresh_token=false` yields no refresh token. No `protocolMappers`: the provisioner gets 403 for them (spike #2).

### 3.2 Agent token claims

| Claim | Source | Purpose |
|-------|--------|---------|
| `principal_type` = `agent` | shared `agent-principal` scope | Distinguishes agents from humans/services |
| `azp` = `client_id` = `agent-<agent_id>` | Keycloak (the authenticated client) | **The agent id is derived from `azp`** by stripping `agent-`; Keycloak sets it, so it can't be forged. The gateway then looks up status and owner in Postgres |
| `scope` | requested optional scopes | Tool permissions (the floor) |

*Revised at M1:* the earlier per-client `agent_id` / `agent_owner` claims are gone (the provisioner cannot create mappers). The owner is platform state, read from Postgres.

Resulting access token (decoded, illustrative):

```json
{
  "iss": "http://localhost:8180/realms/agents",
  "aud": "tool-gateway",
  "sub": "<service-account user uuid>",
  "azp": "agent-agt_01jd8x…",
  "exp": 1764230700, "iat": 1764230400,
  "scope": "tool:http_fetch tool:calculator",
  "principal_type": "agent",
  "client_id": "agent-agt_01jd8x…",
  "roles": ["offline_access", "uma_authorization", "default-roles-agents"]
}
```

Note: the agent's version and run id are **not** token claims (tokens are per run but Keycloak can't know the run). The worker sends `x-run-id`, and the gateway records it; the gateway cross-checks that `run_id` belongs to the agent id derived from `azp` (doc 03 §6.2). `aud` is a plain string when there is one audience; verifiers accept string or array.

### 3.3 Ceiling management (which optional scopes an agent client has)

`allowed_scopes(agent) = ⋃ tool scopes of all versions of the agent whose status ≠ retired` (draft, published **and superseded** — *revised at M2*: superseded versions stay runnable when pinned, doc 03 §1.1, so their scopes must stay in the ceiling)

Recomputed and synced to Keycloak (add/remove optional client scopes) whenever a version is created or retired. Retiring a version therefore can *shrink* the ceiling. Sync is idempotent (`Provisioner::sync_scopes` diffs desired vs actual, touching only `tool:*` scopes). If the Keycloak call fails, the version is still created, the identity is marked `drifted` (`drift_details.reason = "ceiling sync failed"`) and the reconciler retries.

### 3.4 Per-run token acquisition (the floor)

Worker, at run start (and on refresh before expiry):

```
POST {KC_INTERNAL_URL}/realms/agents/protocol/openid-connect/token
Content-Type: application/x-www-form-urlencoded
grant_type=client_credentials
client_id=agent-<agent_id>
client_secret=<decrypted secret>
scope=tool:http_fetch tool:calculator        # tools of THIS version only
```

- `400 invalid_scope` → fail run with `identity_scope_mismatch` (ceiling out of sync; operator action). Verified: Keycloak **rejects the whole request** when any requested scope is not an assigned optional scope (spike #6). The worker also fails the run if a successful response ever lacks a requested scope (defensive).
- Always send `scope`: with no `scope` parameter Keycloak returns none of the optional scopes (spike #5).
- Tokens are cached in worker memory per `(agent_id, scope-set)` until `exp − 60 s`. Never written to Redis/Postgres. Implemented in `crates/auth::token_client`.
- `401 invalid_client` (client disabled) or `401 unauthorized_client` (secret rotated) → fail run with `identity_disabled` (non-retryable). Verified (spike #9, #10).

## 4. Identity lifecycle

| Event | Platform action | Keycloak action |
|-------|-----------------|-----------------|
| Agent created | insert `agent_identities` | create client, mappers, optional scopes; fetch secret |
| Version created/retired | recompute ceiling | add/remove optional client scopes |
| Credential rotation (`POST …/identity/rotate-credentials`) | store new encrypted secret, `credential_rotated_at` | `POST /clients/{uuid}/client-secret` (regenerate). Old secret invalid immediately → in-flight runs re-auth on next refresh using the new secret (worker always reads the latest secret on token acquisition). |
| Identity disabled (`POST …/identity/disable`) | `agent_identities.status=disabled`; publish `agent.disabled` to Redis (gateway cache bust) | `enabled=false` on client |
| Agent archived (`DELETE /v1/agents/{id}`) | status `archived`; cancel queued runs | disable client (not delete — keeps audit history). Hard delete after retention (doc 05 §5). |
| Drift detected (reconciler) | log + metric + mark identity `drifted` | — |

### 4.1 Reconciler

A periodic job (every 5 min, worker) lists clients with attribute `platform.managed=true` and compares with `agent_identities`:

- client missing → identity `drifted`, runs blocked with `identity_drifted`;
- client enabled but platform says disabled → re-disable (Keycloak is forced to match platform intent for disable);
- optional scopes ≠ desired ceiling → re-sync;
- orphan client (no platform record) → log warning only (never auto-delete).

### 4.2 Failure handling during provisioning

Provisioning is a saga: DB insert (status `provisioning`) → KC create → KC scopes/mappers → read secret → DB commit (status `active`). On failure after KC create, delete the KC client (compensation) and mark agent `provisioning_failed`; API returns `502 identity_provisioning_failed`. A `POST /v1/agents/{id}/identity/reprovision` endpoint retries for `provisioning_failed`/`drifted` identities.

## 5. Human & system authentication (API)

- Humans: device authorization grant via `platform-cli` (`platformctl login` prints a token), or auth-code+PKCE from Swagger UI.
- Systems: client credentials on `svc-*` clients with realm role `agent-operator`.
- The API accepts tokens where `aud` contains `platform-api`, `iss` = configured issuer, signature valid via JWKS, `exp/nbf` valid with 30 s clock tolerance. Verification uses the `jsonwebtoken` crate with `Validation` pinned to `RS256` (or the realm's configured algorithm), issuer and audience; keys come from a JWKS cache in `crates/auth` (fetched from the internal Keycloak URL, refreshed on unknown `kid` with a 30 s cooldown, background refresh every 10 min).

### 5.1 Principal model (crates/auth)

```rust
pub enum Principal {
    User    { sub: String, username: String, roles: Vec<Role>, token_scopes: Vec<String> },
    Service { sub: String, client_id: String, roles: Vec<Role> },
    Agent   { sub: String, client_id: String, agent_id: AgentId, scopes: Vec<String> },
}
```

Exposed to handlers via an axum extractor (`Principal: FromRequestParts`) that returns `401` problem+json on failure.

Derivation (revised at M1): `principal_type=agent` → agent (agent id from `azp`, which must be `agent-<valid agt_ id>`); else a `client_id` claim (present on client-credentials tokens) → service; else user. Service-account tokens have **no** `preferred_username` unless the `profile` scope applies (spike #12), so it is not used. Roles from the flat `roles` claim and `realm_access.roles`, with the composite chain expanded (admin ⊃ developer ⊃ operator ⊃ viewer).

## 6. Authorization (RBAC + ownership)

Policy function in `crates/auth/src/policy.rs`, unit-tested exhaustively:

```rust
pub fn can(principal: &Principal, action: Action, resource: Option<&ResourceRef>) -> bool
```

- `platform-admin`: all actions.
- `agent-developer`: create agents; update/version/publish/run/evaluate **agents they own** (`agent.owner_sub === principal.sub`) or agents shared to them (Phase 2 — `agent_grants` table reserved).
- `agent-operator`: run any `published` agent; read runs they initiated; cancel and give feedback on runs they initiated.
- `viewer`: read agents, versions, runs (metadata + output), evaluations.
- `agent` principals: no REST API access in MVP (403) except Phase 2 agent-to-agent.

Full matrix per endpoint in doc 04 §10.

## 7. Delegated mode (on-behalf-of user) — milestone M8

Goal: when a user runs an agent in `delegated` mode, tool calls are authorized by **both** the agent's scopes **and** the user's permissions, and downstream systems can see the user.

### 7.1 Mechanism (dual-token)

1. User calls `POST /v1/runs {mode:"delegated"}` with their token (aud `platform-api`).
2. platform-api, as requester client `platform-api`, performs **Standard Token Exchange (RFC 8693)**:
   ```
   grant_type=urn:ietf:params:oauth:grant-type:token-exchange
   client_id=platform-api&client_secret=…
   subject_token=<user access token>
   subject_token_type=urn:ietf:params:oauth:token-type:access_token
   requested_token_type=urn:ietf:params:oauth:token-type:access_token
   audience=tool-gateway
   scope=<intersection of version tool scopes and scopes the user may delegate>
   ```
   Result: a token with `sub=user`, `aud=tool-gateway`, downscoped.
3. The delegated token is encrypted and cached in Redis under `run:{id}:delegated` with TTL = its `exp` (never Postgres).
4. Worker sends **both**: `Authorization: Bearer <agent token>` and `X-Delegated-Token: <user token>`.
5. Gateway authorizes iff: agent token valid with `tool:<name>` **and** delegated token valid, `aud ∋ tool-gateway`, contains `tool:<name>` in its scope, and the tool's `delegation` policy allows it. Audit row records both `agent_id` and `user_sub`.

### 7.2 Which tool scopes may a user delegate?

`tool:*` client scopes are also assigned as **optional** scopes on `platform-api`; a user may delegate a tool scope if they hold realm role `agent-operator`+ and (optionally, per tool) a tool-specific role `tool-user:<name>` (tool `delegation.required_role`). The exchange `scope` param is computed by the API accordingly.

### 7.3 Lifetime constraint

Delegated runs MUST finish within the delegated token lifetime (default 5 min; configurable realm-level for `platform-api` exchanged tokens, recommend ≤ 15 min). `limits.timeout_seconds` is clamped to `exp − now − 30 s` at submission. Long-running delegated runs (refresh via exchanged refresh tokens) are out of scope (open question Q6).

Verified at M8 ([`docs/spikes/keycloak-token-exchange.md`](spikes/keycloak-token-exchange.md)):
- Standard token exchange is a per-client switch (attribute `standard.token.exchange.enabled=true`; off by default). A subject token whose `aud` lacks `platform-api` → `403 access_denied`; a bad, logged-out or disabled user's token → `400 invalid_request "Invalid token"`.
- `audience=tool-gateway` needs the `tool-gateway-audience` scope on `platform-api`; bootstrap adds it as a **default** scope (as optional it must also be requested). The result has `aud = "tool-gateway"`, `azp = platform-api`, `sub` = the user, lifetime 300 s, no refresh token.
- Downscoping works for `tool:*` scopes that are **optional scopes of `platform-api`**; any other requested scope rejects the whole exchange (`invalid_scope`). Keycloak does **not** gate these scopes by the user's roles, so §7.2 is enforced by the platform.

### 7.4 As implemented (M8)

- **Realm (bootstrap):** on `platform-api`: standard token exchange on; default scopes `platform-principal` (flat `roles` claim) and `tool-gateway-audience`; built-in `tool:*` scopes as optional scopes. Registering a tool with `delegation.allowed` attaches its scope to `platform-api` through `Provisioner::allow_delegation`, the provisioner's one exception to the `agent-*` guard (§9): `tool:*` scopes only, and only on the configured requester, which must be a `platform.system` client.
- **API (`POST /v1/runs {mode:"delegated"}`):** users only (`can(DelegateTool)`: never services or agents, `agent-operator`+). Every tool of the version must allow delegation (`422 delegation_not_allowed`). The requested scopes are the tools whose `required_role` the user holds (an unknown role name fails closed); a tool left out fails at the gateway with `403 delegation_denied`, which the model sees as an `is_error` tool result. `timeout_seconds` is clamped to `expires_in − 30 s` (< 10 s left → `422`). The token is sealed (AES-256-GCM, agent-secret KEK, AAD `delegated:<run_id>`) into `run:{id}:delegated` with TTL = `expires_in`, before the run row and job are committed.
- **Worker:** opens the sealed token at run start (missing → run fails `delegation_expired`), sends it as `X-Delegated-Token` on every tool call, and deletes the key when the run ends.
- **Gateway check 7** additionally requires: `principal_type ≠ agent`, `azp = platform-api` (minted by the platform's exchange), `run.mode = delegated` and `sub = run.initiated_by_sub` (a delegated token only works on its own user's run). Audit records `delegated_user_sub` with `agent_id`.
- **Built-in tools** are delegable (`{allowed: true, required_role: null}`): none acts on user data, and the user's delegated scope is still required.

## 8. Credential custody

- MVP: client secret, AES-256-GCM encrypted in `agent_identities.secret_ciphertext` with a key-encryption key from env `AGENT_SECRET_KEK` (32-byte base64). Key id stored alongside to support KEK rotation (`kek_id`).
- Decryption only in the worker, at token acquisition; plaintext never logged, never returned by any API.
- API never returns the agent secret (agents never run outside the platform in MVP). An "export credentials" capability for externally hosted agents is Phase 2 and must be admin-only with an audit event.
- Phase 2 (ADR-009): `private_key_jwt` with per-agent keys in a KMS/Vault transit engine so the platform signs client assertions without ever holding raw secrets.

## 9. Hardening notes

- `manage-clients` lets the provisioner modify *any* client in the realm (including `platform-api`). Mitigations, in order of preference:
  1. Keycloak **Fine-Grained Admin Permissions v2** to restrict `platform-provisioner` to clients matching the managed set (`⚠ VERIFY` FGAP v2 client-resource scoping capability in target version);
  2. otherwise a dedicated realm for agents with cross-realm token validation (heavier; rejected for MVP);
  3. at minimum: the provisioner code refuses to touch any client whose `clientId` doesn't start with `agent-` and lacks `platform.managed=true`, and Keycloak admin events are alerted on for non-`agent-*` client changes by `platform-provisioner`.

  Confirmed at M1 (spike #15): with `manage-clients` the provisioner **can** modify `platform-api`. Mitigation 3 is mandatory from M2.

  **M9 status:** FGAP v2 was not adopted (not yet spiked against Keycloak 26.8; it must keep the one cross-client permission M8 needs, attaching `tool:*` scopes to `platform-api`). The fallback is mitigation 3 in full: the code guard, plus an alert implemented in the API reconciler instead of an admin-event consumer. Every API replica fingerprints the security-relevant settings of `platform-api`, `tool-gateway` and `platform-provisioner` every 5 min (flows, client type, redirect URIs, web origins, attributes, default scopes, protocol mappers, non-`tool:*` optional scopes; never the secret) and logs `ERROR` + increments `keycloak_system_client_changes_total` on any change. Production must also keep Keycloak admin events on. Runbook: [compromised-agent.md](runbooks/compromised-agent.md).
- The provisioner cannot create protocol mappers (spike #2); this is a useful restriction, not a gap — keep agent claims in shared scopes.
- Verified at M3: the provisioner **can** create and delete plain client scopes (enough for `tool:<name>`), but gets 403 for scopes with protocol mappers. The code only creates/deletes scopes named `tool:*` (guard), so system scopes like `platform-principal` can't be touched through it.
- Rotate `platform-provisioner` and `platform-api` secrets via ops runbook; never commit real secrets (realm import uses dev-only placeholders).
- DPoP / mTLS-bound tokens for agent tokens are a Phase 2 hardening (`⚠ VERIFY` Keycloak DPoP support level).
