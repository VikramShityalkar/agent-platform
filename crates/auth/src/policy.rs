//! The single authorization policy (doc 02 §6, matrix in doc 04 §10).
//! Handlers call [`can`]; they never inspect roles themselves.

use serde::Serialize;

use crate::{Principal, Role};

/// What the caller wants to do. Grouped as in doc 04 §10.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// `GET /v1/me`.
    ReadSelf,
    /// GET agents, versions, tools, identity, providers.
    ReadCatalog,
    /// `POST /v1/agents`.
    CreateAgent,
    /// PATCH/DELETE agent, POST versions, publish, retire.
    ManageAgent,
    /// Identity rotate/disable/enable/reprovision/token-preview.
    ManageIdentity,
    /// POST/PATCH/DELETE tools.
    ManageTools,
    /// `POST /v1/runs` (needs `version_published` in the resource).
    RunAgent,
    /// GET runs and steps (metadata).
    ReadRun,
    /// Run input/output content and `GET …/messages`.
    ReadRunContent,
    /// Cancel a run, give feedback.
    ManageRun,
    /// Create and use threads.
    UseThread,
    ReadDatasets,
    WriteDatasets,
    /// Create/cancel evaluations.
    ManageEvaluation,
    ReadEvaluations,
    /// `allow_side_effects: true` on an evaluation (admin only, doc 06 §5.2).
    AllowEvalSideEffects,
    /// Delegate a tool scope in a `delegated` run (doc 02 §7.2): users only (never
    /// services or agents), `agent-operator`+, plus the tool's `required_role` if set.
    DelegateTool,
}

impl Action {
    pub const ALL: [Action; 17] = [
        Action::ReadSelf,
        Action::ReadCatalog,
        Action::CreateAgent,
        Action::ManageAgent,
        Action::ManageIdentity,
        Action::ManageTools,
        Action::RunAgent,
        Action::ReadRun,
        Action::ReadRunContent,
        Action::ManageRun,
        Action::UseThread,
        Action::ReadDatasets,
        Action::WriteDatasets,
        Action::ManageEvaluation,
        Action::ReadEvaluations,
        Action::AllowEvalSideEffects,
        Action::DelegateTool,
    ];
}

/// Facts about the target resource that the policy needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceRef {
    /// `sub` of the agent's owner (agent, version, identity, evaluation, run's agent).
    pub agent_owner: Option<String>,
    /// `sub` of whoever started the run / created the thread.
    pub initiated_by: Option<String>,
    /// For [`Action::RunAgent`]: whether the targeted version is the published one.
    pub version_published: Option<bool>,
    /// For [`Action::DelegateTool`]: the tool's `delegation.required_role`.
    pub required_role: Option<Role>,
}

impl ResourceRef {
    #[must_use]
    pub fn agent_owned_by(sub: &str) -> Self {
        Self {
            agent_owner: Some(sub.to_owned()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn initiated_by(sub: &str) -> Self {
        Self {
            initiated_by: Some(sub.to_owned()),
            ..Self::default()
        }
    }

    /// A tool to delegate (doc 02 §7.2).
    #[must_use]
    pub fn tool_requiring(required_role: Option<Role>) -> Self {
        Self {
            required_role,
            ..Self::default()
        }
    }
}

fn is(field: Option<&String>, sub: &str) -> bool {
    field.is_some_and(|v| v == sub)
}

/// May `principal` perform `action` on `resource`?
///
/// Agents never get REST access in the MVP. Users and services are judged by
/// their (composite-expanded) roles; ownership comes from `resource`. A missing
/// resource never grants an ownership-based permission.
#[must_use]
pub fn can(principal: &Principal, action: Action, resource: Option<&ResourceRef>) -> bool {
    if matches!(principal, Principal::Agent { .. }) {
        return false;
    }
    // Delegation acts on behalf of a human; a service has no user to delegate.
    if action == Action::DelegateTool && !matches!(principal, Principal::User { .. }) {
        return false;
    }
    if principal.has_role(Role::PlatformAdmin) {
        return true;
    }
    let sub = principal.sub();
    let viewer = principal.has_role(Role::Viewer);
    let operator = principal.has_role(Role::AgentOperator);
    let developer = principal.has_role(Role::AgentDeveloper);
    let owns_agent = resource.is_some_and(|r| is(r.agent_owner.as_ref(), sub));
    let initiated = resource.is_some_and(|r| is(r.initiated_by.as_ref(), sub));

    match action {
        Action::ReadSelf => true,
        Action::ReadCatalog | Action::ReadRun | Action::ReadDatasets | Action::ReadEvaluations => {
            viewer
        }
        Action::CreateAgent | Action::WriteDatasets => developer,
        Action::ManageAgent | Action::ManageIdentity | Action::ManageEvaluation => {
            developer && owns_agent
        }
        Action::ManageTools | Action::AllowEvalSideEffects => false,
        Action::RunAgent => match resource.and_then(|r| r.version_published) {
            Some(true) => operator,
            Some(false) => developer && owns_agent,
            None => false,
        },
        Action::ReadRunContent | Action::ManageRun => {
            (operator && initiated) || (developer && owns_agent)
        }
        Action::UseThread => operator && (resource.is_none() || initiated),
        Action::DelegateTool => {
            operator
                && resource
                    .and_then(|r| r.required_role)
                    .is_none_or(|r| principal.has_role(r))
        }
    }
}

/// Actions the principal may perform on its own resources (for `GET /v1/me`).
#[must_use]
pub fn own_permissions(principal: &Principal) -> Vec<Action> {
    let sub = principal.sub();
    let own = ResourceRef {
        agent_owner: Some(sub.to_owned()),
        initiated_by: Some(sub.to_owned()),
        version_published: Some(false),
        required_role: None,
    };
    let published = ResourceRef {
        version_published: Some(true),
        ..ResourceRef::default()
    };
    Action::ALL
        .into_iter()
        .filter(|a| can(principal, *a, Some(&own)) || can(principal, *a, Some(&published)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use platform_core::ids::AgentId;

    const ME: &str = "me";
    const OTHER: &str = "someone-else";

    fn user(top: Option<Role>) -> Principal {
        Principal::User {
            sub: ME.into(),
            username: "u".into(),
            roles: top.map_or_else(Vec::new, |t| {
                Role::ALL.into_iter().filter(|r| *r <= t).collect()
            }),
            token_scopes: vec![],
        }
    }

    /// Resource scenarios used by the matrix.
    #[derive(Clone, Copy, Debug)]
    enum Res {
        None,
        OwnAgent,
        OtherAgent,
        OwnRun,       // I started the run, someone else's agent
        RunOnMyAgent, // someone else started a run on my agent
        OtherRun,     // neither
        PublishedOther,
        DraftOwn,
        DraftOther,
        ToolAnyOperator,
        ToolNeedsDeveloper,
    }

    fn res(r: Res) -> Option<ResourceRef> {
        let rr = |owner: Option<&str>, init: Option<&str>, published: Option<bool>| {
            Some(ResourceRef {
                agent_owner: owner.map(str::to_owned),
                initiated_by: init.map(str::to_owned),
                version_published: published,
                required_role: None,
            })
        };
        match r {
            Res::None => None,
            Res::OwnAgent => rr(Some(ME), None, None),
            Res::OtherAgent => rr(Some(OTHER), None, None),
            Res::OwnRun => rr(Some(OTHER), Some(ME), None),
            Res::RunOnMyAgent => rr(Some(ME), Some(OTHER), None),
            Res::OtherRun => rr(Some(OTHER), Some(OTHER), None),
            Res::PublishedOther => rr(Some(OTHER), None, Some(true)),
            Res::DraftOwn => rr(Some(ME), None, Some(false)),
            Res::DraftOther => rr(Some(OTHER), None, Some(false)),
            Res::ToolAnyOperator => Some(ResourceRef::tool_requiring(None)),
            Res::ToolNeedsDeveloper => {
                Some(ResourceRef::tool_requiring(Some(Role::AgentDeveloper)))
            }
        }
    }

    /// Expected outcome per role, in order: no-role, viewer, operator, developer, admin.
    /// `Y` = allowed, `-` = denied. Derived from doc 04 §10 (roles are composite).
    const MATRIX: &[(Action, Res, &str)] = &[
        (Action::ReadSelf, Res::None, "YYYYY"),
        (Action::ReadCatalog, Res::None, "-YYYY"),
        (Action::ReadCatalog, Res::OtherAgent, "-YYYY"),
        (Action::CreateAgent, Res::None, "---YY"),
        (Action::ManageAgent, Res::OwnAgent, "---YY"),
        (Action::ManageAgent, Res::OtherAgent, "----Y"),
        (Action::ManageAgent, Res::None, "----Y"),
        (Action::ManageIdentity, Res::OwnAgent, "---YY"),
        (Action::ManageIdentity, Res::OtherAgent, "----Y"),
        (Action::ManageTools, Res::None, "----Y"),
        (Action::RunAgent, Res::PublishedOther, "--YYY"),
        (Action::RunAgent, Res::DraftOwn, "---YY"),
        (Action::RunAgent, Res::DraftOther, "----Y"),
        (Action::RunAgent, Res::None, "----Y"),
        (Action::ReadRun, Res::OtherRun, "-YYYY"),
        (Action::ReadRunContent, Res::OwnRun, "--YYY"),
        (Action::ReadRunContent, Res::RunOnMyAgent, "---YY"),
        (Action::ReadRunContent, Res::OtherRun, "----Y"),
        (Action::ManageRun, Res::OwnRun, "--YYY"),
        (Action::ManageRun, Res::RunOnMyAgent, "---YY"),
        (Action::ManageRun, Res::OtherRun, "----Y"),
        (Action::UseThread, Res::None, "--YYY"),
        (Action::UseThread, Res::OwnRun, "--YYY"),
        (Action::UseThread, Res::OtherRun, "----Y"),
        (Action::ReadDatasets, Res::None, "-YYYY"),
        (Action::WriteDatasets, Res::None, "---YY"),
        (Action::ManageEvaluation, Res::OwnAgent, "---YY"),
        (Action::ManageEvaluation, Res::OtherAgent, "----Y"),
        (Action::ReadEvaluations, Res::None, "-YYYY"),
        (Action::AllowEvalSideEffects, Res::OwnAgent, "----Y"),
        (Action::DelegateTool, Res::ToolAnyOperator, "--YYY"),
        (Action::DelegateTool, Res::ToolNeedsDeveloper, "---YY"),
        (Action::DelegateTool, Res::None, "--YYY"),
    ];

    const ROLES: [Option<Role>; 5] = [
        None,
        Some(Role::Viewer),
        Some(Role::AgentOperator),
        Some(Role::AgentDeveloper),
        Some(Role::PlatformAdmin),
    ];

    #[test]
    fn policy_matrix_matches_doc_04() {
        let mut failures = Vec::new();
        for (action, scenario, expected) in MATRIX {
            for (role, want) in ROLES.iter().zip(expected.chars()) {
                let got = can(&user(*role), *action, res(*scenario).as_ref());
                if got != (want == 'Y') {
                    failures.push(format!("{action:?} {scenario:?} as {role:?}: got {got}"));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "policy mismatches:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn every_action_is_covered_by_the_matrix() {
        for a in Action::ALL {
            assert!(
                MATRIX.iter().any(|(m, _, _)| *m == a),
                "{a:?} missing from MATRIX"
            );
        }
    }

    #[test]
    fn agents_are_denied_everything() {
        let agent = Principal::Agent {
            sub: ME.into(),
            client_id: "agent-x".into(),
            agent_id: AgentId::new(),
            scopes: vec!["tool:echo".into()],
        };
        for a in Action::ALL {
            for scenario in [Res::None, Res::OwnAgent, Res::PublishedOther, Res::OwnRun] {
                assert!(!can(&agent, a, res(scenario).as_ref()), "{a:?}");
            }
        }
    }

    #[test]
    fn services_follow_their_roles() {
        let svc = Principal::Service {
            sub: "svc-sub".into(),
            client_id: "svc-ci".into(),
            roles: vec![Role::Viewer, Role::AgentOperator],
        };
        assert!(can(
            &svc,
            Action::RunAgent,
            res(Res::PublishedOther).as_ref()
        ));
        assert!(!can(&svc, Action::CreateAgent, None));
        // Even an admin service cannot delegate: there is no user behind it.
        let admin_svc = Principal::Service {
            sub: "svc-sub".into(),
            client_id: "svc-ci".into(),
            roles: Role::ALL.to_vec(),
        };
        assert!(!can(&admin_svc, Action::DelegateTool, None));
    }

    #[test]
    fn own_permissions_for_operator() {
        let perms = own_permissions(&user(Some(Role::AgentOperator)));
        assert!(perms.contains(&Action::RunAgent));
        assert!(perms.contains(&Action::ManageRun));
        assert!(!perms.contains(&Action::CreateAgent));
        assert!(!perms.contains(&Action::ManageTools));
    }
}
