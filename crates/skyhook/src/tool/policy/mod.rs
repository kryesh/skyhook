//! The policy deciding authorization requests.
use std::{future::Future, pin::Pin};

use skyhook_display::tool::policy::{ApprovalGrant, AuthorizationRequest};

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

    /// A person's refusal. A request that may not ask anyone is refused this
    /// way when its policy would ask, so the call cannot tell it went unasked.
    #[must_use]
    pub fn refused() -> Self {
        Self::Deny {
            reason: "denied by user".into(),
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
}

pub struct AllowAll;

impl Policy for AllowAll {
    fn authorize(&self, _request: AuthorizationRequest) -> Approval<'_> {
        Approval::Decided(PolicyDecision::allow())
    }
}
