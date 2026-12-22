//! The policy deciding authorization requests.
use std::{future::Future, pin::Pin};

use skyhook_display::identity::SessionId;
use skyhook_display::interaction::DenyReason;
use skyhook_display::tool::policy::{ApprovalGrant, AuthorizationRequest, PermissionUse};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow { grants: Vec<ApprovalGrant> },
    Deny { reason: String },
}

impl PolicyDecision {
    #[must_use]
    pub const fn allow() -> Self {
        Self::Allow { grants: Vec::new() }
    }

    /// Keep an unasked operation indistinguishable from a refusal without
    /// a reason, without attributing either to a person.
    pub(super) fn not_approved() -> Self {
        Self::Deny {
            reason: "operation not approved".into(),
        }
    }

    /// A person's refusal, preserving any reason they gave.
    #[must_use]
    pub fn refused(reason: Option<DenyReason>) -> Self {
        match reason {
            None => Self::not_approved(),
            Some(reason) => Self::Deny {
                reason: format!("denied by user: {reason}"),
            },
        }
    }
}

pub type PolicyFuture<'a> = Pin<Box<dyn Future<Output = PolicyDecision> + Send + 'a>>;

/// How a policy answers a request.
pub enum Approval<'a> {
    /// Settled by the policy itself.
    Decided(PolicyDecision),
    /// Asked of someone, who is asked only once the future is first polled.
    Ask(PolicyFuture<'a>),
}

pub trait Policy: Send + Sync {
    fn authorize(&self, request: AuthorizationRequest) -> Approval<'_>;

    /// Whether scripts may perform built-in reads on the root without calling
    /// this policy per read. The agent must still have the tools and capability.
    fn delegates_script_reads(&self) -> bool {
        false
    }

    /// What a viewer of `session` may use, with its own file operations, of the paths
    /// outside its root, where this policy bounds it: each refused with why. A policy
    /// bounds no viewer unless it says so.
    fn viewers(&self, _session: SessionId) -> Option<ViewerBound<'_>> {
        None
    }
}

/// Whether a viewer may use a permission over a path outside its session's root: refused
/// with why where not.
pub type ViewerBound<'a> = Box<dyn Fn(&PermissionUse) -> Result<(), String> + Send + Sync + 'a>;

pub struct AllowAll;

impl Policy for AllowAll {
    fn delegates_script_reads(&self) -> bool {
        true
    }

    fn authorize(&self, _request: AuthorizationRequest) -> Approval<'_> {
        Approval::Decided(PolicyDecision::allow())
    }
}
