//! Capabilities, permissions, and what an authorization request asks.
use crate::identity::AgentId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use skyhook_base::job::JobId;

mod capability;
mod resource;

pub use capability::{
    Capability, CapabilitySet, HostCapability, HostCapabilityDeclaration, InvalidCapability,
    InvalidHostCapability, UnknownCapability, undeclared,
};
pub use resource::{
    ApprovalCoverage, ApprovalGrant, Described, PermissionUse, ResourceId, ResourceKind,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuthorizationRequest {
    pub agent: AgentId,
    pub job: JobId,
    pub parent: Option<JobId>,
    pub tool: String,
    pub permissions: Vec<PermissionUse>,
    pub arguments: Value,
}

impl AuthorizationRequest {
    /// What approving its proposed scope grants: each permission's proposed grant.
    pub fn proposed_grants(&self) -> impl Iterator<Item = ApprovalGrant> + '_ {
        (self.permissions.iter()).filter_map(PermissionUse::proposed_grant)
    }
}

/// What a mode grants. Interaction follows the host, so a mode never lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "CapabilitySet", into = "CapabilitySet")]
pub struct ModeCapabilities(CapabilitySet);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("interactive is controlled by the runtime host, not the capability allowlist")]
pub struct InteractiveListed;

impl TryFrom<CapabilitySet> for ModeCapabilities {
    type Error = InteractiveListed;

    fn try_from(capabilities: CapabilitySet) -> Result<Self, Self::Error> {
        match capabilities.contains(&Capability::Interactive) {
            true => Err(InteractiveListed),
            false => Ok(Self(capabilities)),
        }
    }
}

skyhook_base::decode_via!(ModeCapabilities => CapabilitySet);

impl From<ModeCapabilities> for CapabilitySet {
    fn from(capabilities: ModeCapabilities) -> Self {
        capabilities.0
    }
}

impl ModeCapabilities {
    /// No capability at all.
    pub const fn empty() -> Self {
        Self(CapabilitySet::empty())
    }

    /// Every built-in capability a mode may name: the built-in `general` mode's.
    pub fn general() -> Self {
        Self(Capability::listed().collect())
    }

    pub fn set(&self) -> &CapabilitySet {
        &self.0
    }

    pub fn iter(&self) -> impl Iterator<Item = &Capability> {
        self.0.iter()
    }

    /// These capabilities less `withheld`.
    #[must_use]
    pub fn without(&self, withheld: &CapabilitySet) -> Self {
        let kept = self.0.iter().filter(|held| !withheld.contains(held));
        Self(kept.cloned().collect())
    }
}

/// What a mode cannot work without: each clause is met by holding any one of its
/// capabilities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Requires(Vec<CapabilitySet>);

impl Requires {
    pub const fn none() -> Self {
        Self(Vec::new())
    }

    /// Each of `capabilities`.
    pub fn all(capabilities: impl IntoIterator<Item = Capability>) -> Self {
        let clause = |capability| CapabilitySet::from_iter([capability]);
        Self(capabilities.into_iter().map(clause).collect())
    }

    /// These, and any one of `capabilities`.
    #[must_use]
    pub fn any(mut self, capabilities: impl IntoIterator<Item = Capability>) -> Self {
        self.0.push(capabilities.into_iter().collect());
        self
    }

    /// The clauses an agent holding only what `holds` keeps leaves unmet.
    #[must_use]
    pub fn unmet(&self, holds: impl Fn(&Capability) -> bool) -> Self {
        let unmet = (self.0.iter()).filter(|clause| !clause.iter().any(&holds));
        Self(unmet.cloned().collect())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Its clauses as a person reads them: "`security.live`, and `exec` or `network`".
impl std::fmt::Display for Requires {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let clause = |clause: &CapabilitySet| {
            let named = clause.iter().map(|capability| format!("`{capability}`"));
            named.collect::<Vec<_>>().join(" or ")
        };
        let clauses = self.0.iter().map(clause).collect::<Vec<_>>();
        formatter.write_str(&clauses.join(", and "))
    }
}
