//! The host's approval policy: what needs a person to approve, and who is asked.
use super::{PromptReply, UiInteraction};
use crate::tool::policy::{Approval, Policy, PolicyDecision};
use skyhook_display::interaction::{ApprovalMode, ApprovalReply, Asked};
use skyhook_display::tool::policy::{AuthorizationRequest, Capability, ResourceKind};
use tokio::sync::watch;

fn requires_prompt(capability: &Capability, resource: ResourceKind) -> bool {
    match capability {
        // These capabilities are enforced by the core capability gate, not an
        // approval dialog. MCP adapters normally declare requires only.
        Capability::Read | Capability::Agents | Capability::Interactive | Capability::Mcp => false,
        Capability::Exec | Capability::Targets | Capability::Network | Capability::Host(_) => true,
        // A workspace is written unasked on the session host and on a target alike:
        // a target's own connection was approved before anything reached it.
        Capability::Write => resource != ResourceKind::Workspace,
    }
}

/// Asks whoever attends the session to approve what needs a person's approval, unless
/// the session's mode allows every call. A prompt still pending once the mode becomes
/// [`ApprovalMode::Allow`] is withdrawn and its call allowed, as an answer allowing it
/// would.
pub struct HostApprovalPolicy {
    pub ui: UiInteraction,
    pub mode: watch::Receiver<ApprovalMode>,
}

impl Policy for HostApprovalPolicy {
    fn delegates_script_reads(&self) -> bool {
        !requires_prompt(&Capability::Read, ResourceKind::Workspace)
    }

    fn authorize(&self, request: AuthorizationRequest) -> Approval<'_> {
        let allowed = *self.mode.borrow() == ApprovalMode::Allow;
        if allowed
            || !request.permissions.iter().any(|permission| {
                requires_prompt(&permission.capability, permission.resource.kind())
            })
        {
            return Approval::Decided(PolicyDecision::allow());
        }
        let mut mode = self.mode.clone();
        Approval::Ask(Box::pin(async move {
            let grants = request.proposed_grants().collect();
            let asked = Asked::Approval(request);
            let allowed = async {
                // A mode nobody switches any more is never switched to allow.
                if mode
                    .wait_for(|mode| *mode == ApprovalMode::Allow)
                    .await
                    .is_err()
                {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                // A viewer's answer already accepted precedes a later mode switch.
                biased;
                answer = self.ui.request(asked, PromptReply::Approval) => match answer {
                    Ok(ApprovalReply::Allow) => PolicyDecision::allow(),
                    Ok(ApprovalReply::Grant) => PolicyDecision::Allow { grants },
                    Ok(ApprovalReply::Deny { reason }) => PolicyDecision::refused(reason),
                    Err(why) => PolicyDecision::Deny {
                        reason: why.to_string(),
                    },
                },
                () = allowed => PolicyDecision::allow(),
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Capability::*;
    use skyhook_display::interaction::{Dismissed, PromptAnswer};
    use skyhook_display::tool::policy::{PermissionUse, ResourceId};

    /// A root agent's request to run `true` in the workspace.
    fn approval_request() -> AuthorizationRequest {
        let session = skyhook_display::identity::SessionId::from_bytes([1; 16]);
        AuthorizationRequest {
            agent: skyhook_display::identity::AgentId::root(session),
            job: skyhook_base::job::JobId::new(1).unwrap(),
            parent: None,
            tool: "exec".into(),
            permissions: vec![PermissionUse::new(Exec, workspace("root"))],
            arguments: serde_json::json!({"tool": {"command": ["true"]}}),
        }
    }

    /// An item of `target`'s workspace.
    fn workspace(target: &str) -> ResourceId {
        ResourceId::workspace(&target.parse().unwrap(), &"item".into())
    }

    fn mcp_item(target: &str) -> ResourceId {
        ResourceId::mcp(target, "item")
    }

    /// What the policy settles by itself; `None` when it would ask the interface.
    fn decided(
        policy: &HostApprovalPolicy,
        permissions: &[PermissionUse],
    ) -> Option<PolicyDecision> {
        let request = AuthorizationRequest {
            permissions: permissions.to_vec(),
            ..approval_request()
        };
        match policy.authorize(request) {
            Approval::Decided(decision) => Some(decision),
            Approval::Ask(_) => None,
        }
    }

    /// A policy over a prompt channel nobody attends, in `mode`.
    fn policy(mode: ApprovalMode) -> HostApprovalPolicy {
        let (ui, _) = UiInteraction::new();
        let mode = watch::channel(mode).1;
        HostApprovalPolicy { ui, mode }
    }

    #[test]
    fn automatic_approvals_go_unasked_and_others_are_asked_unless_allowed() {
        let automatic = [
            PermissionUse::new(Read, workspace("root")),
            PermissionUse::new(Read, mcp_item("build")),
            PermissionUse::new(Agents, mcp_item("build")),
            PermissionUse::new(Write, workspace("root")),
            PermissionUse::new(Write, workspace("build")),
            // Gating-only capabilities must not become human approvals.
            PermissionUse::new(Interactive, mcp_item("root")),
            PermissionUse::new(Mcp, mcp_item("root")),
        ];
        let approvals = [
            PermissionUse::new(Exec, workspace("root")),
            PermissionUse::new(Targets, mcp_item("root")),
            PermissionUse::new(Host("test.access".parse().unwrap()), mcp_item("root")),
            PermissionUse::new(
                Network,
                ResourceId::network(
                    &skyhook_config::target::TargetRef::Root,
                    "https://example.com",
                ),
            ),
            PermissionUse::new(
                Network,
                ResourceId::network(&"build".parse().unwrap(), "https://example.com"),
            ),
            PermissionUse::new(Write, mcp_item("root")),
        ];
        let (asking, allowing) = (policy(ApprovalMode::Ask), policy(ApprovalMode::Allow));
        assert!(asking.delegates_script_reads());
        assert!(allowing.delegates_script_reads());
        assert_eq!(decided(&asking, &[]), Some(PolicyDecision::allow()));
        assert_eq!(decided(&asking, &automatic), Some(PolicyDecision::allow()));
        for approval in &approvals {
            // An auto-allowed permission cannot mask another's need for approval.
            let permissions = [
                PermissionUse::new(Read, workspace("root")),
                approval.clone(),
            ];
            assert_eq!(decided(&asking, &permissions), None);
            let allowed = decided(&allowing, &permissions);
            assert_eq!(allowed, Some(PolicyDecision::allow()));
        }
    }

    #[tokio::test]
    async fn approval_replies_preserve_decisions_and_only_proposed_grants() {
        use skyhook_display::tool::policy::ApprovalGrant;
        let mut request = approval_request();
        let grant = ApprovalGrant::exact(Read, workspace("root"));
        request
            .permissions
            .push(PermissionUse::exact(Read, workspace("root")));
        let deny = |reason: &str| PolicyDecision::Deny {
            reason: reason.into(),
        };
        for (answer, expected) in [
            (
                PromptAnswer::Approval(ApprovalReply::Allow),
                PolicyDecision::allow(),
            ),
            (
                PromptAnswer::Approval(ApprovalReply::Deny { reason: None }),
                deny("operation not approved"),
            ),
            // The agent that asked reads the reason a person gave.
            (
                PromptAnswer::Approval(ApprovalReply::Deny {
                    reason: Some("not on the shared host".parse().unwrap()),
                }),
                deny("denied by user: not on the shared host"),
            ),
            (
                PromptAnswer::Approval(ApprovalReply::Grant),
                PolicyDecision::Allow {
                    grants: vec![grant.clone()],
                },
            ),
            (
                PromptAnswer::Dismiss(Dismissed::Closed),
                deny("interface closed"),
            ),
        ] {
            let (ui, mut rx) = UiInteraction::new();
            let request = request.clone();
            let mode = watch::channel(ApprovalMode::Ask).1;
            let policy = HostApprovalPolicy { ui, mode };
            let task = tokio::spawn(async move {
                let Approval::Ask(asked) = policy.authorize(request) else {
                    panic!("an interactive approval asks");
                };
                asked.await
            });
            assert!(rx.recv().await.unwrap().answer(answer).is_ok());
            assert_eq!(task.await.unwrap(), expected);
        }
    }
}
