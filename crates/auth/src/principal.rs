//! Who is calling (doc 02 §5.1, revised at M1 — see docs/spikes/keycloak.md):
//!
//! - `principal_type == "agent"` → **Agent**; `agent_id` comes from `azp` = `agent-<agent_id>`.
//! - else a `client_id` claim (client-credentials token) → **Service**.
//! - else → **User**.
//!
//! Roles come from the flat `roles` claim and `realm_access.roles`, with the
//! composite hierarchy expanded (admin ⊃ developer ⊃ operator ⊃ viewer).

use std::sync::Arc;

use axum::{
    extract::{FromRef, FromRequestParts},
    http::{header, request::Parts},
};
use platform_core::ids::AgentId;
use serde::Serialize;

use crate::{AuthError, Verifier, verify::Claims};

/// Platform realm roles (doc 02 §2.2), lowest to highest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    Viewer,
    AgentOperator,
    AgentDeveloper,
    PlatformAdmin,
}

impl Role {
    pub const ALL: [Role; 4] = [
        Role::Viewer,
        Role::AgentOperator,
        Role::AgentDeveloper,
        Role::PlatformAdmin,
    ];

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "viewer" => Some(Self::Viewer),
            "agent-operator" => Some(Self::AgentOperator),
            "agent-developer" => Some(Self::AgentDeveloper),
            "platform-admin" => Some(Self::PlatformAdmin),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::AgentOperator => "agent-operator",
            Self::AgentDeveloper => "agent-developer",
            Self::PlatformAdmin => "platform-admin",
        }
    }
}

/// Known roles from both role claims, expanded down the composite chain, sorted.
#[must_use]
pub fn effective_roles(claims: &Claims) -> Vec<Role> {
    let names = claims
        .roles
        .iter()
        .chain(claims.realm_access.iter().flat_map(|r| r.roles.iter()));
    let highest = names.filter_map(|n| Role::from_name(n)).max();
    match highest {
        None => Vec::new(),
        Some(top) => Role::ALL.into_iter().filter(|r| *r <= top).collect(),
    }
}

/// The authenticated caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    User {
        sub: String,
        username: String,
        roles: Vec<Role>,
        token_scopes: Vec<String>,
    },
    Service {
        sub: String,
        client_id: String,
        roles: Vec<Role>,
    },
    Agent {
        sub: String,
        client_id: String,
        agent_id: AgentId,
        scopes: Vec<String>,
    },
}

impl Principal {
    /// Derive the principal from verified claims.
    ///
    /// # Errors
    /// [`AuthError::Invalid`] if an agent token's `azp` is not `agent-<agent_id>`.
    pub fn from_claims(claims: &Claims) -> Result<Self, AuthError> {
        if claims.principal_type.as_deref() == Some("agent") {
            let client_id = claims
                .azp
                .clone()
                .or_else(|| claims.client_id.clone())
                .ok_or(AuthError::Invalid("agent token without azp"))?;
            let agent_id = client_id
                .strip_prefix("agent-")
                .and_then(|id| id.parse::<AgentId>().ok())
                .ok_or(AuthError::Invalid("agent azp is not agent-<agent_id>"))?;
            return Ok(Self::Agent {
                sub: claims.sub.clone(),
                client_id,
                agent_id,
                scopes: claims.scopes(),
            });
        }
        if let Some(client_id) = &claims.client_id {
            return Ok(Self::Service {
                sub: claims.sub.clone(),
                client_id: client_id.clone(),
                roles: effective_roles(claims),
            });
        }
        Ok(Self::User {
            sub: claims.sub.clone(),
            username: claims
                .preferred_username
                .clone()
                .unwrap_or_else(|| claims.sub.clone()),
            roles: effective_roles(claims),
            token_scopes: claims.scopes(),
        })
    }

    #[must_use]
    pub fn sub(&self) -> &str {
        match self {
            Self::User { sub, .. } | Self::Service { sub, .. } | Self::Agent { sub, .. } => sub,
        }
    }

    /// Platform roles (agents have none).
    #[must_use]
    pub fn roles(&self) -> &[Role] {
        match self {
            Self::User { roles, .. } | Self::Service { roles, .. } => roles,
            Self::Agent { .. } => &[],
        }
    }

    #[must_use]
    pub fn has_role(&self, role: Role) -> bool {
        self.roles().contains(&role)
    }

    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::User { .. } => "user",
            Self::Service { .. } => "service",
            Self::Agent { .. } => "agent",
        }
    }
}

/// Extract `Authorization: Bearer <jwt>` and verify it. Rejections are 401 problem+json.
impl<S> FromRequestParts<S> for Principal
where
    Arc<Verifier>: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = AuthError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let value = parts
            .headers
            .get(header::AUTHORIZATION)
            .ok_or(AuthError::MissingToken)?
            .to_str()
            .map_err(|_| AuthError::Malformed)?;
        let token = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
            .ok_or(AuthError::MissingToken)?
            .trim();
        if token.is_empty() {
            return Err(AuthError::MissingToken);
        }
        let verifier = Arc::<Verifier>::from_ref(state);
        let claims = verifier.verify(token).await?;
        Principal::from_claims(&claims)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::RealmAccess;

    fn claims() -> Claims {
        Claims {
            sub: "s1".into(),
            iss: "i".into(),
            exp: 0,
            jti: None,
            azp: None,
            client_id: None,
            preferred_username: None,
            principal_type: None,
            roles: vec![],
            realm_access: None,
            scope: None,
        }
    }

    #[test]
    fn user_with_composite_roles_expanded() {
        let mut c = claims();
        c.preferred_username = Some("dev-developer".into());
        c.roles = vec!["agent-developer".into(), "offline_access".into()];
        c.principal_type = Some("user".into());
        let p = Principal::from_claims(&c).unwrap();
        assert_eq!(
            p,
            Principal::User {
                sub: "s1".into(),
                username: "dev-developer".into(),
                roles: vec![Role::Viewer, Role::AgentOperator, Role::AgentDeveloper],
                token_scopes: vec![],
            }
        );
    }

    #[test]
    fn roles_also_read_from_realm_access() {
        let mut c = claims();
        c.realm_access = Some(RealmAccess {
            roles: vec!["platform-admin".into()],
        });
        assert_eq!(effective_roles(&c), Role::ALL.to_vec());
    }

    #[test]
    fn client_id_claim_means_service() {
        let mut c = claims();
        c.client_id = Some("svc-ci".into());
        c.azp = Some("svc-ci".into());
        c.roles = vec!["agent-operator".into()];
        let p = Principal::from_claims(&c).unwrap();
        assert_eq!(p.kind(), "service");
        assert_eq!(p.roles(), [Role::Viewer, Role::AgentOperator]);
    }

    #[test]
    fn agent_id_from_azp() {
        let id = AgentId::new();
        let mut c = claims();
        c.principal_type = Some("agent".into());
        c.azp = Some(format!("agent-{id}"));
        c.client_id = c.azp.clone();
        c.scope = Some("tool:calculator tool:echo".into());
        c.roles = vec!["platform-admin".into()]; // ignored for agents
        let p = Principal::from_claims(&c).unwrap();
        match &p {
            Principal::Agent {
                agent_id, scopes, ..
            } => {
                assert_eq!(*agent_id, id);
                assert_eq!(scopes, &["tool:calculator", "tool:echo"]);
            }
            other => panic!("expected agent, got {other:?}"),
        }
        assert!(p.roles().is_empty());
    }

    #[test]
    fn agent_with_bad_azp_is_rejected() {
        let mut c = claims();
        c.principal_type = Some("agent".into());
        c.azp = Some("svc-pretending".into());
        assert!(Principal::from_claims(&c).is_err());
        c.azp = Some("agent-not-a-typeid".into());
        assert!(Principal::from_claims(&c).is_err());
    }

    #[test]
    fn unknown_roles_are_ignored() {
        let mut c = claims();
        c.roles = vec!["default-roles-agents".into(), "uma_authorization".into()];
        assert!(effective_roles(&c).is_empty());
    }
}
