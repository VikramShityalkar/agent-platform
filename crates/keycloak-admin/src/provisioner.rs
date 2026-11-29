//! Agent identity provisioning (doc 02 §3–4, revised at M1).
//!
//! Every operation that touches an existing client first passes the **guard**:
//! the client's `clientId` starts with `agent-` and it carries
//! `platform.managed=true` (doc 02 §9 — the provisioner's `manage-clients` right
//! would otherwise let it modify `platform-api`).
//!
//! One narrow exception (M8, doc 02 §7.2): [`Provisioner::allow_delegation`] attaches a
//! `tool:*` scope as an optional scope of the token-exchange requester (`platform-api`,
//! a `platform.system` client) so users can delegate it. Nothing else on that client
//! is ever touched.

use std::collections::BTreeSet;

use platform_core::Secret;
use serde_json::{Value, json};

use crate::{KcError, KeycloakAdmin};

pub const AGENT_CLIENT_PREFIX: &str = "agent-";
pub const MANAGED_ATTR: &str = "platform.managed";
pub const AGENT_DEFAULT_SCOPES: [&str; 3] = [
    "platform-principal",
    "tool-gateway-audience",
    "agent-principal",
];
pub const AGENT_TOKEN_LIFESPAN_SECS: u32 = 300;
pub const SYSTEM_ATTR: &str = "platform.system";

#[derive(Debug, thiserror::Error)]
pub enum ProvisionError {
    #[error(transparent)]
    Keycloak(#[from] KcError),
    #[error("refusing to modify client `{0}`: not a platform-managed agent client")]
    Guard(String),
    #[error("client scope `{0}` does not exist in Keycloak")]
    MissingScope(String),
}

/// Result of creating an agent client.
#[derive(Debug)]
pub struct ProvisionedClient {
    pub keycloak_client_uuid: String,
    pub service_account_sub: String,
    pub secret: Secret,
}

/// `agent-<agent_id>`.
#[must_use]
pub fn agent_client_id(agent_id: &str) -> String {
    format!("{AGENT_CLIENT_PREFIX}{agent_id}")
}

/// Representation per doc 02 §3.1 (revised): no protocol mappers, shared scopes,
/// `fullScopeAllowed: false`, optional scopes = the ceiling.
#[must_use]
pub fn agent_client_rep(
    agent_id: &str,
    agent_name: &str,
    owner_sub: &str,
    ceiling: &[String],
) -> Value {
    json!({
        "clientId": agent_client_id(agent_id),
        "name": format!("Agent: {agent_name}"),
        "description": "Managed by agent-platform. Do not edit manually.",
        "enabled": true,
        "protocol": "openid-connect",
        "publicClient": false,
        "clientAuthenticatorType": "client-secret",
        "serviceAccountsEnabled": true,
        "standardFlowEnabled": false,
        "implicitFlowEnabled": false,
        "directAccessGrantsEnabled": false,
        "frontchannelLogout": false,
        "fullScopeAllowed": false,
        "attributes": {
            "access.token.lifespan": AGENT_TOKEN_LIFESPAN_SECS.to_string(),
            "client_credentials.use_refresh_token": "false",
            MANAGED_ATTR: "true",
            "platform.agent_id": agent_id,
            "platform.owner": owner_sub
        },
        "defaultClientScopes": AGENT_DEFAULT_SCOPES,
        "optionalClientScopes": ceiling
    })
}

/// True if `rep` is a client the provisioner may modify.
#[must_use]
pub fn is_managed_agent_client(rep: &Value) -> bool {
    rep["clientId"]
        .as_str()
        .is_some_and(|c| c.starts_with(AGENT_CLIENT_PREFIX))
        && rep["attributes"][MANAGED_ATTR] == "true"
}

/// High-level identity operations used by the API and the reconciler.
#[derive(Clone)]
pub struct Provisioner {
    kc: KeycloakAdmin,
    /// `clientId` of the token-exchange requester (`platform-api`); `None` disables
    /// [`Provisioner::allow_delegation`].
    delegation_requester: Option<String>,
}

impl Provisioner {
    #[must_use]
    pub fn new(kc: KeycloakAdmin) -> Self {
        Self {
            kc,
            delegation_requester: None,
        }
    }

    #[must_use]
    pub fn with_delegation_requester(mut self, client_id: impl Into<String>) -> Self {
        self.delegation_requester = Some(client_id.into());
        self
    }

    #[must_use]
    pub fn admin(&self) -> &KeycloakAdmin {
        &self.kc
    }

    /// Load a client by internal id and enforce the guard.
    async fn guarded(&self, uuid: &str) -> Result<Value, ProvisionError> {
        let rep = self.kc.client_rep(uuid).await?;
        if is_managed_agent_client(&rep) {
            Ok(rep)
        } else {
            Err(ProvisionError::Guard(
                rep["clientId"].as_str().unwrap_or(uuid).to_owned(),
            ))
        }
    }

    /// Create the agent client and read its secret and service-account user.
    /// Saga (doc 02 §4.2): if anything fails after the client exists, delete it.
    ///
    /// # Errors
    /// Keycloak failures; no client is left behind.
    pub async fn provision(
        &self,
        agent_id: &str,
        agent_name: &str,
        owner_sub: &str,
        ceiling: &[String],
    ) -> Result<ProvisionedClient, ProvisionError> {
        let uuid = self
            .kc
            .create_client(&agent_client_rep(agent_id, agent_name, owner_sub, ceiling))
            .await?;
        let finish = async {
            let secret = self.kc.client_secret(&uuid).await?;
            let sa = self.kc.service_account_user(&uuid).await?;
            Ok::<_, KcError>((secret, sa.id))
        }
        .await;
        match finish {
            Ok((secret, service_account_sub)) => Ok(ProvisionedClient {
                keycloak_client_uuid: uuid,
                service_account_sub,
                secret,
            }),
            Err(e) => {
                if let Err(cleanup) = self.kc.delete_client(&uuid).await {
                    tracing::error!(%agent_id, error = %cleanup, "compensation failed: orphan agent client");
                }
                Err(e.into())
            }
        }
    }

    /// Remove a leftover client with this agent's `clientId` (reprovisioning).
    ///
    /// # Errors
    /// Keycloak failures, or the guard if the existing client isn't ours.
    pub async fn remove_existing(&self, agent_id: &str) -> Result<bool, ProvisionError> {
        match self.kc.find_client(&agent_client_id(agent_id)).await? {
            None => Ok(false),
            Some(c) => {
                self.guarded(&c.id).await?;
                self.kc.delete_client(&c.id).await?;
                Ok(true)
            }
        }
    }

    /// Make the client's optional scopes equal `desired` (the ceiling, doc 02 §3.3).
    /// Only `tool:*` scopes are added or removed. Returns `(added, removed)`.
    ///
    /// # Errors
    /// Keycloak failures, missing scopes, or the guard.
    pub async fn sync_scopes(
        &self,
        uuid: &str,
        desired: &[String],
    ) -> Result<(Vec<String>, Vec<String>), ProvisionError> {
        self.guarded(uuid).await?;
        let current: BTreeSet<String> = self
            .kc
            .optional_client_scopes(uuid)
            .await?
            .into_iter()
            .map(|s| s.name)
            .filter(|n| n.starts_with("tool:"))
            .collect();
        let want: BTreeSet<String> = desired.iter().cloned().collect();
        let to_add: Vec<String> = want.difference(&current).cloned().collect();
        let to_remove: Vec<String> = current.difference(&want).cloned().collect();
        if to_add.is_empty() && to_remove.is_empty() {
            return Ok((to_add, to_remove));
        }
        let all = self.kc.client_scopes().await?;
        let id_of = |name: &str| {
            all.iter()
                .find(|s| s.name == name)
                .map(|s| s.id.clone())
                .ok_or_else(|| ProvisionError::MissingScope(name.to_owned()))
        };
        for name in &to_add {
            self.kc
                .add_optional_client_scope(uuid, &id_of(name)?)
                .await?;
        }
        for name in &to_remove {
            self.kc
                .remove_optional_client_scope(uuid, &id_of(name)?)
                .await?;
        }
        Ok((to_add, to_remove))
    }

    /// Current optional `tool:*` scopes (reconciler).
    ///
    /// # Errors
    /// Keycloak failures.
    pub async fn current_scopes(&self, uuid: &str) -> Result<Vec<String>, ProvisionError> {
        let mut v: Vec<String> = self
            .kc
            .optional_client_scopes(uuid)
            .await?
            .into_iter()
            .map(|s| s.name)
            .filter(|n| n.starts_with("tool:"))
            .collect();
        v.sort();
        Ok(v)
    }

    /// Regenerate the secret; the old one stops working immediately (spike #10).
    ///
    /// # Errors
    /// Keycloak failures or the guard.
    pub async fn rotate_secret(&self, uuid: &str) -> Result<Secret, ProvisionError> {
        self.guarded(uuid).await?;
        Ok(self.kc.regenerate_client_secret(uuid).await?)
    }

    /// Kill switch (spike #9: disabled → `invalid_client`).
    ///
    /// # Errors
    /// Keycloak failures or the guard.
    pub async fn set_enabled(&self, uuid: &str, enabled: bool) -> Result<(), ProvisionError> {
        self.guarded(uuid).await?;
        Ok(self.kc.set_client_enabled(uuid, enabled).await?)
    }

    /// `enabled` flag of the client, or `None` if it no longer exists (reconciler).
    ///
    /// # Errors
    /// Keycloak failures or the guard.
    pub async fn client_state(&self, uuid: &str) -> Result<Option<bool>, ProvisionError> {
        match self.kc.client_rep(uuid).await {
            Ok(rep) if is_managed_agent_client(&rep) => Ok(Some(rep["enabled"] == true)),
            Ok(rep) => Err(ProvisionError::Guard(
                rep["clientId"].as_str().unwrap_or(uuid).to_owned(),
            )),
            Err(KcError::NotFound(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Delete an agent client (hard delete after retention only).
    ///
    /// # Errors
    /// Keycloak failures or the guard.
    pub async fn delete(&self, uuid: &str) -> Result<(), ProvisionError> {
        self.guarded(uuid).await?;
        Ok(self.kc.delete_client(uuid).await?)
    }

    /// Create the `tool:<name>` client scope (M3 spike: `manage-clients` may create
    /// plain client scopes, but not ones with protocol mappers). Idempotent.
    ///
    /// # Errors
    /// Keycloak failures, or [`ProvisionError::Guard`] for non-`tool:` names.
    pub async fn ensure_tool_scope(
        &self,
        scope: &str,
        description: &str,
    ) -> Result<String, ProvisionError> {
        if !scope.starts_with("tool:") {
            return Err(ProvisionError::Guard(scope.to_owned()));
        }
        let (id, _) = self
            .kc
            .ensure_client_scope(&crate::tool_scope_rep(scope, description))
            .await?;
        Ok(id)
    }

    /// Delete a `tool:<name>` client scope; never touches other scopes.
    ///
    /// # Errors
    /// Keycloak failures, or [`ProvisionError::Guard`] for non-`tool:` names.
    pub async fn delete_tool_scope(&self, scope: &str) -> Result<bool, ProvisionError> {
        if !scope.starts_with("tool:") {
            return Err(ProvisionError::Guard(scope.to_owned()));
        }
        match self.tool_scope_id(scope).await? {
            None => Ok(false),
            Some(id) => {
                self.kc.delete_client_scope(&id).await?;
                Ok(true)
            }
        }
    }

    /// Let users delegate `scope` (doc 02 §7.2): attach it as an optional scope of the
    /// token-exchange requester. Keycloak rejects an exchange that asks for a scope the
    /// requester doesn't have (spike). Idempotent; returns `false` if no requester is set.
    ///
    /// # Errors
    /// Keycloak failures; [`ProvisionError::Guard`] for non-`tool:` names or a requester
    /// that is not a `platform.system` client.
    pub async fn allow_delegation(
        &self,
        scope: &str,
        scope_id: &str,
    ) -> Result<bool, ProvisionError> {
        if !scope.starts_with("tool:") {
            return Err(ProvisionError::Guard(scope.to_owned()));
        }
        let Some(requester) = &self.delegation_requester else {
            return Ok(false);
        };
        let client = self.kc.require_client(requester).await?;
        let rep = self.kc.client_rep(&client.id).await?;
        if rep["attributes"][SYSTEM_ATTR] != "true" || is_managed_agent_client(&rep) {
            return Err(ProvisionError::Guard(requester.clone()));
        }
        self.kc
            .add_optional_client_scope(&client.id, scope_id)
            .await?;
        Ok(true)
    }

    /// Id of the `tool:<name>` client scope, if it exists (built-ins are created by bootstrap).
    ///
    /// # Errors
    /// Keycloak failures.
    pub async fn tool_scope_id(&self, scope: &str) -> Result<Option<String>, ProvisionError> {
        Ok(self
            .kc
            .client_scopes()
            .await?
            .into_iter()
            .find(|s| s.name == scope)
            .map(|s| s.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AdminAuth;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path, query_param},
    };

    fn prov(server: &MockServer) -> Provisioner {
        Provisioner::new(KeycloakAdmin::new(
            reqwest::Client::new(),
            &server.uri(),
            "agents",
            AdminAuth::ClientCredentials {
                client_id: "platform-provisioner".into(),
                secret: Secret::new("s"),
            },
        ))
    }

    async fn token(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/realms/agents/protocol/openid-connect/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "access_token": "t" })))
            .mount(server)
            .await;
    }

    #[test]
    fn rep_matches_revised_doc_02() {
        let rep = agent_client_rep("agt_1", "Summariser", "owner", &["tool:echo".into()]);
        assert_eq!(rep["clientId"], "agent-agt_1");
        assert_eq!(rep["fullScopeAllowed"], false);
        assert!(rep.get("protocolMappers").is_none());
        assert_eq!(rep["defaultClientScopes"], json!(AGENT_DEFAULT_SCOPES));
        assert_eq!(rep["optionalClientScopes"], json!(["tool:echo"]));
        assert_eq!(rep["attributes"]["access.token.lifespan"], "300");
        assert!(is_managed_agent_client(&rep));
    }

    #[test]
    fn guard_rejects_system_and_unmanaged_clients() {
        assert!(!is_managed_agent_client(
            &json!({ "clientId": "platform-api", "attributes": { "platform.managed": "true" } })
        ));
        assert!(!is_managed_agent_client(
            &json!({ "clientId": "agent-x", "attributes": {} })
        ));
        assert!(!is_managed_agent_client(&json!({ "clientId": "agent-x" })));
    }

    #[tokio::test]
    async fn keycloak_500_after_create_deletes_the_client() {
        let server = MockServer::start().await;
        token(&server).await;
        Mock::given(method("POST"))
            .and(path("/admin/realms/agents/clients"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/admin/realms/agents/clients"))
            .and(query_param("clientId", "agent-agt_1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!([{ "id": "u1", "clientId": "agent-agt_1" }])),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/admin/realms/agents/clients/u1/client-secret"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/admin/realms/agents/clients/u1"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let err = prov(&server)
            .provision("agt_1", "n", "o", &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"), "{err}");
    }

    #[tokio::test]
    async fn guard_blocks_rotation_of_system_client() {
        let server = MockServer::start().await;
        token(&server).await;
        Mock::given(method("GET"))
            .and(path("/admin/realms/agents/clients/sys"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({ "id": "sys", "clientId": "platform-api", "attributes": {} }),
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/admin/realms/agents/clients/sys/client-secret"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let err = prov(&server).rotate_secret("sys").await.unwrap_err();
        assert!(matches!(err, ProvisionError::Guard(ref c) if c == "platform-api"));
    }
}
