# Spike: Keycloak agent identity (M1)

**Date:** 2026-11-27 · **Keycloak:** 26.8.2 (`quay.io/keycloak/keycloak:26.8`, compose) · **Suite:** `crates/keycloak-admin/tests/keycloak_spike.rs`

Runs against the compose Keycloak after `platformctl bootstrap`:

```
scripts/in-network.sh cargo test -p keycloak-admin --test keycloak_spike -- --ignored --nocapture --test-threads=1
```

Each test creates a throwaway `agent-agt_spike-*` client and deletes it. All 7 tests pass.

## Results

| # | Question (doc 02 `⚠ VERIFY`) | Result | Design impact |
|---|------------------------------|--------|---------------|
| 1 | Can an agent client be created via the Admin REST API with attributes, default + optional scopes? | **Yes** (`POST /clients` with `defaultClientScopes`, `optionalClientScopes`, `attributes`). | As designed. |
| 2 | Can the provisioner (manage-clients only) add **per-client protocol mappers**? | **No: 403**, both inline at create time and via `POST /clients/{id}/protocol-mappers/models`. | **Changed.** No per-client mappers. A shared client scope `agent-principal` (created by bootstrap) carries `principal_type=agent`. `agent_id` is derived from `azp` = `agent-<agent_id>`; the owner comes from Postgres. Claims `agent_id` and `agent_owner` are dropped. |
| 3 | Does a client-level `principal_type=agent` mapper override a realm-default `principal_type=user` mapper? | **No**: the realm-default value won (`"user"`). | **Changed.** `principal_type=user` moved from realm-default `platform-principal` to `platform-api-audience`, which agent clients never get. `platform-principal` now holds only the flat `roles` mapper. |
| 4 | Client-credentials with a subset of optional scopes. | Token `scope` = exactly the requested subset (`tool:calculator`); unrequested optional scopes are absent. | As designed (floor). |
| 5 | Client-credentials with **no** `scope` parameter. | No optional scopes in the token (`scope` empty). | Worker must always send the version's scopes. |
| 6 | Requesting a scope that is **not** assigned (or was removed from the ceiling). | **Whole request rejected**: `400 invalid_scope` ("Invalid scopes: …"). No silent drop. | Worker maps `invalid_scope` → run error `identity_scope_mismatch` (non-retryable). The "silently dropped" branch in doc 02 §3.4 is kept as a defensive check. |
| 7 | Per-client token lifespan attribute key. | `access.token.lifespan` works: `exp-iat` = 300 (and 120 after changing it); `expires_in` matches. | As designed. |
| 8 | Refresh tokens for client credentials. | Not issued (`client_credentials.use_refresh_token=false`). | As designed. |
| 9 | Disabled client. | `401 invalid_client` ("Invalid client or Invalid client credentials"). Re-enabling restores tokens. | Worker maps `invalid_client` → `identity_disabled`. |
| 10 | Secret regeneration. | New secret works immediately; old secret → `401 unauthorized_client`. | Worker maps `unauthorized_client` → `identity_disabled` (or re-read secret once, then fail). |
| 11 | Audience. | `aud = "tool-gateway"` (a **string**, not an array, when there is one audience). | Verifiers must accept string or array `aud` (jsonwebtoken does). |
| 12 | Agent token claims. | `iss` = `http://localhost:8180/realms/agents` from the container network too (hostname v2 works); `azp` = `client_id` = `agent-<id>`; `sub` = service-account user id; **no `preferred_username`**; `roles` contains only Keycloak defaults (`offline_access`, `uma_authorization`, `default-roles-agents`). | Principal derivation (doc 02 §5.1) uses `principal_type=agent`, else **`client_id` claim present → service**, else user. |
| 13 | Admin REST API with a client-credentials token. | **401** until the token carries audience `<issuer host>/admin/realms/<realm>`. Keycloak 26.8 adds this via the built-in client scope **`kc-admin-api`** (mapper `oidc-admin-api-audience-mapper`). | Bootstrap attaches `kc-admin-api` as a default scope of `platform-provisioner`. |
| 14 | Provisioner can manage agent clients end to end (create, read secret, add/remove optional scope, rotate, disable, delete). | **Yes**, with `manage-clients`, `view-clients`, `query-clients` + `kc-admin-api`. | As designed. |
| 15 | Can the provisioner modify **system** clients (e.g. `platform-api`)? | **Yes.** | Hardening needed (doc 02 §9): the provisioner code must refuse any client whose `clientId` doesn't start with `agent-` or lacks `platform.managed=true`. FGAP v2 remains the M9 option. |

## Other observations

- Keycloak logs a deprecation warning for "Full scope allowed" on every client-credentials token. Agent clients should set `fullScopeAllowed: false` (they need no role mappings); add in M2 and re-run the spike.
- Keycloak's token endpoint adds `clientHost` / `clientAddress` claims to service-account tokens (default `service_account` scope). Harmless; never logged.

## Addendum (M3)

| # | Question | Result | Design impact |
|---|----------|--------|---------------|
| 16 | Can the provisioner create/delete client scopes (for registered HTTP tools)? | Plain scope: create **201**, delete **204**. Scope with a protocol mapper: **403**. | `Provisioner::ensure_tool_scope` / `delete_tool_scope`, guarded to names starting with `tool:`. |
