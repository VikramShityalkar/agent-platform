# Spike: Keycloak standard token exchange for delegated runs (M8)

**Date:** 2026-11-29 · **Keycloak:** 26.8 (`quay.io/keycloak/keycloak:26.8`, compose) · Proves the `⚠ VERIFY` items of doc 02 §7.

Method: after `platformctl bootstrap` (M6 realm config), an exploratory script exchanged real user tokens (`dev-operator`, `dev-viewer` via `platform-cli-dev`, so `aud ∋ platform-api`) as requester `platform-api`, changing one realm setting at a time. The behaviors the platform relies on are covered by live tests:

```
scripts/in-network.sh cargo test -p tool-gateway --test gateway_e2e -- --ignored --test-threads=1   # check7_delegated_tokens, delegable_tool_registration_…
scripts/in-network.sh cargo test -p platform-worker --test runtime_e2e -- --ignored --test-threads=1 delegated
```

Request shape (RFC 8693, doc 02 §7.1): `grant_type=urn:ietf:params:oauth:grant-type:token-exchange`, `client_id=platform-api`, `client_secret`, `subject_token=<user token>`, `subject_token_type=…:access_token`, `requested_token_type=…:access_token`, `audience=tool-gateway`, `scope=tool:…`.

## Results

| # | Question | Result | Design impact |
|---|----------|--------|---------------|
| 1 | Is standard token exchange on by default? | **No.** `400 invalid_request` "Standard token exchange is not enabled for the requested client". Switch = client attribute `standard.token.exchange.enabled=true`. | Bootstrap sets it on `platform-api`. |
| 2 | Exchange with no `audience`/`scope`. | Works: `azp=platform-api`, `sub` = the user, `aud=account`, scope `email profile`, lifetime 300 s (realm default), `issued_token_type=…:access_token`, **no refresh token**. | Delegated runs cannot be refreshed (Q6 default holds). |
| 3 | `audience=tool-gateway` with no gateway audience on `platform-api`. | `400 invalid_request` "Requested audience not available: tool-gateway". | The requester needs an audience mapper for the target. |
| 4 | `tool-gateway-audience` as **optional** scope of `platform-api`. | Still "not available" unless `scope=tool-gateway-audience` is also requested; then `aud = "tool-gateway"`. As a **default** scope: `audience=tool-gateway` → `aud = "tool-gateway"` only (without `audience`, `aud = [tool-gateway, account]`). | Bootstrap adds `tool-gateway-audience` as a **default** scope of `platform-api`; the API always sends `audience=tool-gateway`. |
| 5 | `scope=tool:echo` when `tool:echo` is not a scope of `platform-api`. | `400 invalid_scope` "Invalid scopes: tool:echo". | Every delegable `tool:*` scope must be an **optional** scope of `platform-api` (doc 02 §7.2). |
| 6–8 | Optional `tool:*` scopes on `platform-api`. | Requested ones appear in `scope` (`email tool:echo profile tool:calculator`); with no `scope` param none do. | Downscoping works; the API sends exactly the scopes the user may delegate. |
| 9–10 | One requested scope not on `platform-api`. | Whole request rejected (`invalid_scope`), as with client credentials (M1 #6). | API computes the scope set first; a scope Keycloak drops anyway is treated as `NotPermitted`. |
| 11 | Unknown `audience`. | `400 invalid_client` "Audience not found". | Mapped to *misconfigured* → `502 keycloak_unavailable`. |
| 12 | Wrong requester secret. | `401 unauthorized_client`. | *Misconfigured*. |
| 13 | Garbage subject token. | `400 invalid_request` "Invalid token". | *Subject rejected* → `401 unauthenticated`. |
| 14 | Re-exchanging an exchanged token (`aud=tool-gateway`, `azp=platform-api`). | Works (Keycloak accepts the requester as `azp`). | Harmless: only `platform-api` holds the requester secret. |
| 15 | Subject token whose `aud` lacks `platform-api` (e.g. a service-account token). | `403 access_denied` "Client is not within the token audience". | Confirms the doc 02 §7 VERIFY. Mapped to *subject rejected*. |
| 16 | Does Keycloak gate `tool:*` scopes by the user's roles? | **No**: `dev-viewer` got `tool:echo`. | Role checks stay in the platform: `can(DelegateTool)` in the API (which scopes to request) and gateway check 7 (`required_role` vs the delegated token's roles). |
| 17 | Role claims of the exchanged token. | `realm_access.roles` present (composites expanded); no flat `roles` claim. | Bootstrap adds `platform-principal` as a default scope of `platform-api` → flat `roles`, same as user tokens. |
| 18 | `principal_type` on the exchanged token. | Absent (`platform-api` has neither `agent-principal` nor `platform-api-audience`). | Gateway check 7 rejects a delegated token with `principal_type=agent`. |
| 19 | Exchange after the user's sessions were logged out (admin API). | `400 invalid_request` "Invalid token". | A still-unexpired but logged-out token cannot start a delegated run. |
| 20 | Exchange for a disabled user. | `400 invalid_request` "Invalid token". | Same. |
| 21 | Provisioner (`manage-clients`) attaching a new `tool:*` scope to `platform-api`. | Works; deleting the client scope detaches it from `platform-api` automatically. | Registered delegable tools get their scope attached via `Provisioner::allow_delegation` (guarded: `tool:*` only, requester must be a `platform.system` client). |

## Error mapping (implemented in `crates/auth::token_exchange`)

| Keycloak answer | `ExchangeError` | API response |
|-----------------|-----------------|--------------|
| `400 invalid_request` "Invalid token…", `403 access_denied`, `invalid_grant`, `invalid_token` | `SubjectRejected` | `401 unauthenticated` |
| `400 invalid_scope` / `invalid_target`, or a requested scope missing from a 200 | `NotPermitted` | `422 delegation_not_allowed` |
| other `invalid_request`, `invalid_client`, `unauthorized_client` | `Misconfigured` | `502 keycloak_unavailable` (logged as error) |
| 5xx / network | `Unavailable` | `502 keycloak_unavailable` |
