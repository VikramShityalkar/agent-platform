//! Thin typed client for the Keycloak Admin REST API, covering only the
//! endpoints the platform uses (doc 02, ADR-004). There is no official Rust SDK.
//!
//! Authentication is either an admin user in the `master` realm (dev
//! bootstrap only) or a client-credentials grant for `platform-provisioner`.

pub mod provisioner;

use std::sync::Arc;

use platform_core::Secret;
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::sync::Mutex;

/// Errors from Keycloak calls. Bodies are truncated and never include tokens.
#[derive(Debug, thiserror::Error)]
pub enum KcError {
    #[error("keycloak unreachable: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("keycloak returned {status} for {what}: {body}")]
    Status {
        status: StatusCode,
        what: String,
        body: String,
    },
    #[error("keycloak authentication failed: {0}")]
    Auth(String),
    #[error("not found: {0}")]
    NotFound(String),
}

/// How the client obtains its admin access token.
#[derive(Debug, Clone)]
pub enum AdminAuth {
    /// Password grant against `master` with `admin-cli` (dev bootstrap only).
    MasterAdmin { username: String, password: Secret },
    /// Client credentials in the managed realm (e.g. `platform-provisioner`).
    ClientCredentials { client_id: String, secret: Secret },
}

/// Keycloak Admin REST client for one realm.
#[derive(Clone)]
pub struct KeycloakAdmin {
    http: reqwest::Client,
    base: String,
    realm: String,
    auth: AdminAuth,
    token: Arc<Mutex<Option<String>>>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
}

/// Minimal client representation (fields we read).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientRep {
    pub id: String,
    pub client_id: String,
    #[serde(default)]
    pub enabled: bool,
}

/// Body of `GET|POST /clients/{id}/client-secret`.
#[derive(Deserialize)]
struct CredentialRep {
    value: String,
}

/// Minimal client-scope representation.
#[derive(Debug, Clone, Deserialize)]
pub struct ClientScopeRep {
    pub id: String,
    pub name: String,
}

/// Minimal role representation (also the body for role-mapping calls).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RoleRep {
    pub id: String,
    pub name: String,
}

/// Minimal user representation.
#[derive(Debug, Clone, Deserialize)]
pub struct UserRep {
    pub id: String,
    pub username: String,
}

impl KeycloakAdmin {
    /// `base` is the internal Keycloak URL (e.g. `http://keycloak:8080`).
    #[must_use]
    pub fn new(http: reqwest::Client, base: &str, realm: &str, auth: AdminAuth) -> Self {
        Self {
            http,
            base: base.trim_end_matches('/').to_owned(),
            realm: realm.to_owned(),
            auth,
            token: Arc::new(Mutex::new(None)),
        }
    }

    #[must_use]
    pub fn realm(&self) -> &str {
        &self.realm
    }

    async fn fetch_token(&self) -> Result<String, KcError> {
        let (realm, form): (&str, Vec<(&str, &str)>) = match &self.auth {
            AdminAuth::MasterAdmin { username, password } => (
                "master",
                vec![
                    ("grant_type", "password"),
                    ("client_id", "admin-cli"),
                    ("username", username),
                    ("password", password.expose()),
                ],
            ),
            AdminAuth::ClientCredentials { client_id, secret } => (
                &self.realm,
                vec![
                    ("grant_type", "client_credentials"),
                    ("client_id", client_id),
                    ("client_secret", secret.expose()),
                ],
            ),
        };
        let url = format!("{}/realms/{realm}/protocol/openid-connect/token", self.base);
        let res = self.http.post(url).form(&form).send().await?;
        if !res.status().is_success() {
            let status = res.status();
            let body = truncate(&res.text().await.unwrap_or_default());
            return Err(KcError::Auth(format!("{status}: {body}")));
        }
        Ok(res.json::<TokenResponse>().await?.access_token)
    }

    async fn token(&self, refresh: bool) -> Result<String, KcError> {
        let mut guard = self.token.lock().await;
        if refresh || guard.is_none() {
            *guard = Some(self.fetch_token().await?);
        }
        guard
            .clone()
            .ok_or_else(|| KcError::Auth("no token".to_owned()))
    }

    /// Send an admin request; retries once with a fresh token on 401.
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<reqwest::Response, KcError> {
        let url = format!("{}/admin/realms/{}{path}", self.base, self.realm);
        for attempt in 0..2 {
            let token = self.token(attempt > 0).await?;
            let mut req = self.http.request(method.clone(), &url).bearer_auth(token);
            if let Some(b) = body {
                req = req.json(b);
            }
            let res = req.send().await?;
            if res.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
                continue;
            }
            if res.status() == StatusCode::NOT_FOUND {
                return Err(KcError::NotFound(format!("{method} {path}")));
            }
            if !res.status().is_success() {
                let status = res.status();
                let body = truncate(&res.text().await.unwrap_or_default());
                return Err(KcError::Status {
                    status,
                    what: format!("{method} {path}"),
                    body,
                });
            }
            return Ok(res);
        }
        Err(KcError::Auth("token rejected twice".to_owned()))
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, KcError> {
        Ok(self.send(Method::GET, path, None).await?.json().await?)
    }

    // --- realm -----------------------------------------------------------------

    /// True if the realm exists (and the credentials can see it).
    ///
    /// # Errors
    /// Transport or auth failures.
    pub async fn realm_exists(&self) -> Result<bool, KcError> {
        match self.send(Method::GET, "", None).await {
            Ok(_) => Ok(true),
            Err(KcError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    // --- client scopes -----------------------------------------------------------

    /// # Errors
    /// Transport, auth or status failures.
    pub async fn client_scopes(&self) -> Result<Vec<ClientScopeRep>, KcError> {
        self.get("/client-scopes").await
    }

    /// Create the scope if no scope with that name exists. Returns its id.
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn ensure_client_scope(&self, rep: &Value) -> Result<(String, bool), KcError> {
        let name = rep["name"].as_str().unwrap_or_default();
        if let Some(s) = self
            .client_scopes()
            .await?
            .into_iter()
            .find(|s| s.name == name)
        {
            return Ok((s.id, false));
        }
        self.send(Method::POST, "/client-scopes", Some(rep)).await?;
        let created = self
            .client_scopes()
            .await?
            .into_iter()
            .find(|s| s.name == name)
            .ok_or_else(|| KcError::NotFound(format!("client scope {name} after create")))?;
        Ok((created.id, true))
    }

    /// Make the scope's protocol mappers match `desired` (by name): add missing,
    /// replace changed, delete extra. Returns a short description of the changes.
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn sync_scope_mappers(
        &self,
        scope_id: &str,
        desired: &[Value],
    ) -> Result<Vec<String>, KcError> {
        let base = format!("/client-scopes/{scope_id}/protocol-mappers/models");
        let current: Vec<Value> = self.get(&base).await?;
        let mut changes = Vec::new();
        for existing in &current {
            let name = existing["name"].as_str().unwrap_or_default();
            let wanted = desired.iter().find(|d| d["name"] == existing["name"]);
            let same = wanted.is_some_and(|d| {
                d["protocolMapper"] == existing["protocolMapper"]
                    && d["config"]
                        .as_object()
                        .is_some_and(|cfg| cfg.iter().all(|(k, v)| existing["config"][k] == *v))
            });
            if !same {
                let id = existing["id"].as_str().unwrap_or_default();
                self.send(Method::DELETE, &format!("{base}/{id}"), None)
                    .await?;
                changes.push(format!("removed mapper {name}"));
            }
        }
        for d in desired {
            let kept = current.iter().any(|e| {
                e["name"] == d["name"]
                    && e["protocolMapper"] == d["protocolMapper"]
                    && d["config"]
                        .as_object()
                        .is_some_and(|cfg| cfg.iter().all(|(k, v)| e["config"][k] == *v))
            });
            if !kept {
                self.send(Method::POST, &base, Some(d)).await?;
                changes.push(format!(
                    "added mapper {}",
                    d["name"].as_str().unwrap_or_default()
                ));
            }
        }
        Ok(changes)
    }

    /// Delete a client scope by id (missing counts as deleted).
    ///
    /// # Errors
    /// Transport, auth or other status failures.
    pub async fn delete_client_scope(&self, scope_id: &str) -> Result<(), KcError> {
        match self
            .send(Method::DELETE, &format!("/client-scopes/{scope_id}"), None)
            .await
        {
            Ok(_) | Err(KcError::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Make a scope a realm-level default for newly created clients.
    /// Idempotent: Keycloak answers 409 when it is already a default, which is success here.
    ///
    /// # Errors
    /// Transport, auth or other status failures.
    pub async fn add_realm_default_scope(&self, scope_id: &str) -> Result<(), KcError> {
        match self
            .send(
                Method::PUT,
                &format!("/default-default-client-scopes/{scope_id}"),
                None,
            )
            .await
        {
            Ok(_)
            | Err(KcError::Status {
                status: StatusCode::CONFLICT,
                ..
            }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    // --- clients -------------------------------------------------------------------

    /// Find a client by its `clientId`.
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn find_client(&self, client_id: &str) -> Result<Option<ClientRep>, KcError> {
        let list: Vec<ClientRep> = self
            .get(&format!("/clients?clientId={}", urlencode(client_id)))
            .await?;
        Ok(list.into_iter().find(|c| c.client_id == client_id))
    }

    /// Like [`Self::find_client`] but missing is an error.
    ///
    /// # Errors
    /// [`KcError::NotFound`] if absent.
    pub async fn require_client(&self, client_id: &str) -> Result<ClientRep, KcError> {
        self.find_client(client_id)
            .await?
            .ok_or_else(|| KcError::NotFound(format!("client {client_id}")))
    }

    /// Full client representation by internal id.
    ///
    /// # Errors
    /// [`KcError::NotFound`] if absent; transport, auth or status failures.
    pub async fn client_rep(&self, id: &str) -> Result<Value, KcError> {
        self.get(&format!("/clients/{id}")).await
    }

    /// All clients whose `clientId` starts with `prefix` (paged through the Admin API).
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn clients_with_prefix(&self, prefix: &str) -> Result<Vec<Value>, KcError> {
        let mut out = Vec::new();
        let mut first = 0;
        loop {
            let page: Vec<Value> = self.get(&format!("/clients?first={first}&max=100")).await?;
            let n = page.len();
            out.extend(page.into_iter().filter(|c| {
                c["clientId"]
                    .as_str()
                    .is_some_and(|id| id.starts_with(prefix))
            }));
            if n < 100 {
                return Ok(out);
            }
            first += 100;
        }
    }

    /// Create a client from a full representation. Returns its internal id.
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn create_client(&self, rep: &Value) -> Result<String, KcError> {
        let client_id = rep["clientId"].as_str().unwrap_or_default().to_owned();
        self.send(Method::POST, "/clients", Some(rep)).await?;
        Ok(self.require_client(&client_id).await?.id)
    }

    /// Merge `patch` into the client's current representation and PUT it back.
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn patch_client(&self, id: &str, patch: &Value) -> Result<(), KcError> {
        let mut current: Value = self.get(&format!("/clients/{id}")).await?;
        merge(&mut current, patch);
        self.send(Method::PUT, &format!("/clients/{id}"), Some(&current))
            .await?;
        Ok(())
    }

    /// Set a confidential client's secret to a known value.
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn set_client_secret(&self, id: &str, secret: &Secret) -> Result<(), KcError> {
        self.patch_client(id, &json!({ "secret": secret.expose() }))
            .await
    }

    /// Read a confidential client's current secret.
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn client_secret(&self, id: &str) -> Result<Secret, KcError> {
        let v: CredentialRep = self.get(&format!("/clients/{id}/client-secret")).await?;
        Ok(Secret::new(v.value))
    }

    /// Generate a new secret; the old one stops working immediately (doc 02 §4).
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn regenerate_client_secret(&self, id: &str) -> Result<Secret, KcError> {
        let v: CredentialRep = self
            .send(Method::POST, &format!("/clients/{id}/client-secret"), None)
            .await?
            .json()
            .await?;
        Ok(Secret::new(v.value))
    }

    /// Enable or disable a client (the agent kill switch).
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn set_client_enabled(&self, id: &str, enabled: bool) -> Result<(), KcError> {
        self.patch_client(id, &json!({ "enabled": enabled })).await
    }

    /// Delete a client. Missing clients count as deleted.
    ///
    /// # Errors
    /// Transport, auth or other status failures.
    pub async fn delete_client(&self, id: &str) -> Result<(), KcError> {
        match self
            .send(Method::DELETE, &format!("/clients/{id}"), None)
            .await
        {
            Ok(_) | Err(KcError::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Names of a client's optional client scopes.
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn optional_client_scopes(&self, id: &str) -> Result<Vec<ClientScopeRep>, KcError> {
        self.get(&format!("/clients/{id}/optional-client-scopes"))
            .await
    }

    /// Detach an optional client scope (shrinks an agent's ceiling).
    ///
    /// # Errors
    /// Transport, auth or other status failures.
    pub async fn remove_optional_client_scope(
        &self,
        id: &str,
        scope_id: &str,
    ) -> Result<(), KcError> {
        match self
            .send(
                Method::DELETE,
                &format!("/clients/{id}/optional-client-scopes/{scope_id}"),
                None,
            )
            .await
        {
            Ok(_) | Err(KcError::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Attach a client scope as a default scope of a client (idempotent).
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn add_default_client_scope(&self, id: &str, scope_id: &str) -> Result<(), KcError> {
        self.send(
            Method::PUT,
            &format!("/clients/{id}/default-client-scopes/{scope_id}"),
            None,
        )
        .await?;
        Ok(())
    }

    /// Attach a client scope as an optional scope of a client (idempotent).
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn add_optional_client_scope(&self, id: &str, scope_id: &str) -> Result<(), KcError> {
        self.send(
            Method::PUT,
            &format!("/clients/{id}/optional-client-scopes/{scope_id}"),
            None,
        )
        .await?;
        Ok(())
    }

    /// The service-account user of a client.
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn service_account_user(&self, id: &str) -> Result<UserRep, KcError> {
        self.get(&format!("/clients/{id}/service-account-user"))
            .await
    }

    /// A role defined on a client (e.g. `realm-management` / `manage-clients`).
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn client_role(&self, client_uuid: &str, role: &str) -> Result<RoleRep, KcError> {
        self.get(&format!("/clients/{client_uuid}/roles/{}", urlencode(role)))
            .await
    }

    /// Grant client roles to a user (idempotent in Keycloak).
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn grant_client_roles(
        &self,
        user_id: &str,
        client_uuid: &str,
        roles: &[RoleRep],
    ) -> Result<(), KcError> {
        let body = serde_json::to_value(roles).unwrap_or_default();
        self.send(
            Method::POST,
            &format!("/users/{user_id}/role-mappings/clients/{client_uuid}"),
            Some(&body),
        )
        .await?;
        Ok(())
    }

    // --- users & realm roles ----------------------------------------------------------

    /// # Errors
    /// Transport, auth or status failures.
    pub async fn find_user(&self, username: &str) -> Result<Option<UserRep>, KcError> {
        let list: Vec<UserRep> = self
            .get(&format!(
                "/users?username={}&exact=true",
                urlencode(username)
            ))
            .await?;
        Ok(list.into_iter().find(|u| u.username == username))
    }

    /// Create a user from a full representation. Returns its id.
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn create_user(&self, rep: &Value) -> Result<String, KcError> {
        let username = rep["username"].as_str().unwrap_or_default().to_owned();
        self.send(Method::POST, "/users", Some(rep)).await?;
        self.find_user(&username)
            .await?
            .map(|u| u.id)
            .ok_or_else(|| KcError::NotFound(format!("user {username} after create")))
    }

    /// Set a permanent password.
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn reset_password(&self, user_id: &str, password: &Secret) -> Result<(), KcError> {
        let body = json!({ "type": "password", "value": password.expose(), "temporary": false });
        self.send(
            Method::PUT,
            &format!("/users/{user_id}/reset-password"),
            Some(&body),
        )
        .await?;
        Ok(())
    }

    /// # Errors
    /// Transport, auth or status failures.
    pub async fn realm_role(&self, name: &str) -> Result<RoleRep, KcError> {
        self.get(&format!("/roles/{}", urlencode(name))).await
    }

    /// Grant realm roles to a user (idempotent in Keycloak).
    ///
    /// # Errors
    /// Transport, auth or status failures.
    pub async fn grant_realm_roles(&self, user_id: &str, roles: &[RoleRep]) -> Result<(), KcError> {
        let body = serde_json::to_value(roles).unwrap_or_default();
        self.send(
            Method::POST,
            &format!("/users/{user_id}/role-mappings/realm"),
            Some(&body),
        )
        .await?;
        Ok(())
    }
}

/// Representation of an OIDC client scope that carries only its name in the
/// `scope` claim (used for `tool:<name>` scopes, doc 02 §2.3).
#[must_use]
pub fn tool_scope_rep(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "description": description,
        "protocol": "openid-connect",
        "attributes": {
            "include.in.token.scope": "true",
            "display.on.consent.screen": "false"
        }
    })
}

/// Hardcoded-claim protocol mapper (access token only).
#[must_use]
pub fn hardcoded_claim_mapper(name: &str, claim: &str, value: &str) -> Value {
    json!({
        "name": name,
        "protocol": "openid-connect",
        "protocolMapper": "oidc-hardcoded-claim-mapper",
        "config": {
            "claim.name": claim,
            "claim.value": value,
            "jsonType.label": "String",
            "access.token.claim": "true",
            "id.token.claim": "false",
            "userinfo.token.claim": "false",
            "introspection.token.claim": "true"
        }
    })
}

/// Audience protocol mapper adding `audience` to `aud` of access tokens.
#[must_use]
pub fn audience_mapper(name: &str, audience: &str) -> Value {
    json!({
        "name": name,
        "protocol": "openid-connect",
        "protocolMapper": "oidc-audience-mapper",
        "config": {
            "included.client.audience": audience,
            "access.token.claim": "true",
            "id.token.claim": "false",
            "introspection.token.claim": "true"
        }
    })
}

/// Realm roles as a flat `roles` claim.
#[must_use]
pub fn realm_roles_mapper(name: &str, claim: &str) -> Value {
    json!({
        "name": name,
        "protocol": "openid-connect",
        "protocolMapper": "oidc-usermodel-realm-role-mapper",
        "config": {
            "claim.name": claim,
            "multivalued": "true",
            "jsonType.label": "String",
            "access.token.claim": "true",
            "id.token.claim": "false",
            "userinfo.token.claim": "false",
            "introspection.token.claim": "true"
        }
    })
}

/// Recursively merge JSON objects; non-objects in `patch` replace.
fn merge(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(t), Value::Object(p)) => {
            for (k, v) in p {
                merge(t.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
        (t, p) => *t = p.clone(),
    }
}

fn truncate(s: &str) -> String {
    const MAX: usize = 300;
    if s.len() <= MAX {
        s.to_owned()
    } else {
        let mut end = MAX;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    }
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_string_contains, header, method, path, query_param},
    };

    fn admin(server: &MockServer) -> KeycloakAdmin {
        KeycloakAdmin::new(
            reqwest::Client::new(),
            &server.uri(),
            "agents",
            AdminAuth::MasterAdmin {
                username: "admin".into(),
                password: Secret::new("pw"),
            },
        )
    }

    async fn mount_token(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/realms/master/protocol/openid-connect/token"))
            .and(body_string_contains("grant_type=password"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"access_token": "tok"})))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn finds_client_by_client_id_with_bearer_token() {
        let server = MockServer::start().await;
        mount_token(&server).await;
        Mock::given(method("GET"))
            .and(path("/admin/realms/agents/clients"))
            .and(query_param("clientId", "platform-api"))
            .and(header("authorization", "Bearer tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": "uuid-1", "clientId": "platform-api", "enabled": true}
            ])))
            .mount(&server)
            .await;
        let c = admin(&server)
            .find_client("platform-api")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(c.id, "uuid-1");
    }

    #[tokio::test]
    async fn ensure_scope_skips_existing() {
        let server = MockServer::start().await;
        mount_token(&server).await;
        Mock::given(method("GET"))
            .and(path("/admin/realms/agents/client-scopes"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!([{"id": "s1", "name": "tool:echo"}])),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/admin/realms/agents/client-scopes"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;
        let (id, created) = admin(&server)
            .ensure_client_scope(&tool_scope_rep("tool:echo", "Echo"))
            .await
            .unwrap();
        assert_eq!((id.as_str(), created), ("s1", false));
    }

    #[tokio::test]
    async fn status_errors_carry_context_not_tokens() {
        let server = MockServer::start().await;
        mount_token(&server).await;
        Mock::given(method("GET"))
            .and(path("/admin/realms/agents/client-scopes"))
            .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
            .mount(&server)
            .await;
        let err = admin(&server).client_scopes().await.unwrap_err();
        let text = err.to_string();
        assert!(text.contains("403"));
        assert!(text.contains("/client-scopes"));
        assert!(!text.contains("tok"));
    }

    #[tokio::test]
    async fn auth_failure_is_reported() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/realms/master/protocol/openid-connect/token"))
            .respond_with(ResponseTemplate::new(401).set_body_string("invalid_grant"))
            .mount(&server)
            .await;
        let err = admin(&server).client_scopes().await.unwrap_err();
        assert!(matches!(err, KcError::Auth(_)), "{err}");
    }

    #[test]
    fn merge_overrides_nested_fields() {
        let mut a = json!({"clientId": "x", "attributes": {"a": "1", "b": "2"}});
        merge(&mut a, &json!({"secret": "s", "attributes": {"b": "3"}}));
        assert_eq!(
            a,
            json!({"clientId": "x", "secret": "s", "attributes": {"a": "1", "b": "3"}})
        );
    }

    #[test]
    fn urlencode_escapes_reserved() {
        assert_eq!(urlencode("tool:http_fetch"), "tool%3Ahttp_fetch");
        assert_eq!(urlencode("a b&c"), "a%20b%26c");
    }
}
