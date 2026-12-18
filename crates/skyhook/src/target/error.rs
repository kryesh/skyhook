//! Why a target name, field or route is invalid.
use std::borrow::Cow;

use thiserror::Error;

use skyhook_base::failure::{Operation, Subject};
use skyhook_config::target::{InvalidTarget, RouteError, TargetEdge, TargetName};
use skyhook_tools::error::OperationError;

/// Why a dependency prevents a target from being used. Safe to report even
/// when the names and settings of the targets on the route are private.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum Unavailable {
    #[error("a system route depends on a non-system target")]
    System,
    #[error("its `{0}` target is missing or cannot be used")]
    Dependency(TargetEdge),
    #[error("its `{0}` target does not fit the route")]
    Incompatible(TargetEdge),
}

#[derive(Clone, Debug, Error)]
pub enum TargetError {
    #[error(transparent)]
    Invalid(#[from] InvalidTarget),
    #[error(transparent)]
    Route(#[from] RouteError),
    #[error("unknown target `{0}`")]
    Unknown(TargetName),
    #[error("target `{0}` unavailable: {1}")]
    Unavailable(TargetName, Unavailable),
}

impl TargetError {
    /// The setting the error refuses, as the keys to it from the target's own fields; none
    /// refuses the target as a whole.
    pub fn field(&self) -> Vec<&'static str> {
        match self {
            Self::Invalid(invalid) => invalid.field(),
            Self::Route(route) => route.field().into_iter().collect(),
            Self::Unknown(_) | Self::Unavailable(..) => Vec::new(),
        }
    }
}

/// Agent-facing reasons never carry aliases or submitted values: a saved
/// diagnostic can later be read with fewer capabilities than its first reader.
impl<O> From<TargetError> for OperationError<O> {
    fn from(error: TargetError) -> Self {
        let fixed = |reason: &'static str| Some(Cow::Borrowed(reason));
        let reason = match &error {
            TargetError::Invalid(InvalidTarget::InvalidHost(_)) => {
                fixed("hostname must be nonempty and contain no whitespace or control characters")
            }
            TargetError::Invalid(InvalidTarget::ReservedSshOption(_)) => {
                fixed("SSH option is reserved by Skyhook")
            }
            TargetError::Invalid(InvalidTarget::InvalidHostKeyChecking(_)) => {
                fixed("StrictHostKeyChecking must be yes, ask, accept-new or no")
            }
            TargetError::Invalid(InvalidTarget::InvalidHostKeyUpdates(_)) => {
                fixed("UpdateHostKeys must be yes, ask or no")
            }
            TargetError::Invalid(InvalidTarget::DedicatedSshOption(_, field)) => Some(
                format!("SSH option must be set through the {field} field, not ssh.options").into(),
            ),
            TargetError::Invalid(InvalidTarget::ProxyCommandWithVia(_)) => {
                fixed("ProxyCommand cannot be combined with via")
            }
            TargetError::Invalid(InvalidTarget::ViaIsOrigin(_)) => fixed(
                "via cannot be the connection origin; omit via to connect directly from the origin",
            ),
            TargetError::Invalid(InvalidTarget::WinrmVia(_)) => {
                fixed("a WinRM target has no jumps; reach it from an origin instead of via")
            }
            TargetError::Route(RouteError::OriginMismatch { .. }) => {
                fixed("target and its jump must start SSH from the same origin")
            }
            TargetError::Invalid(InvalidTarget::InvalidPassword { problem, .. }) => {
                Some(problem.to_string().into())
            }
            TargetError::Route(RouteError::NotJumpable { kind, .. }) => {
                let jumps = skyhook_config::target::jumps();
                Some(format!("{jumps}; the target it names is `{}`", kind.as_str()).into())
            }
            TargetError::Unknown(_) => fixed("unknown target"),
            TargetError::Unavailable(_, reason) => {
                Some(format!("target unavailable: {reason}").into())
            }
            TargetError::Route(RouteError::UnknownReference { edge, .. }) => match edge {
                TargetEdge::Origin => fixed("unknown origin target"),
                TargetEdge::Via => fixed("unknown jump target"),
            },
            TargetError::Route(RouteError::Cycle(_)) => fixed("target route contains a cycle"),
            TargetError::Route(RouteError::SecretsInOneConnection { .. }) => fixed(
                "one SSH connection types only one password or key passphrase; reach the later target from the earlier, or a target after it, with origin instead of via",
            ),
            TargetError::Invalid(
                InvalidTarget::Name(_)
                | InvalidTarget::InvalidReference { .. }
                | InvalidTarget::RootCannotBeJump,
            ) => None,
        };
        let subject = match &error {
            TargetError::Invalid(InvalidTarget::Name(_)) => Subject::argument(["name"]),
            TargetError::Unknown(_) | TargetError::Unavailable(..) => Subject::argument(["target"]),
            TargetError::Route(
                RouteError::Cycle(_) | RouteError::SecretsInOneConnection { .. },
            ) => Subject::Label("target route".into()),
            error => Subject::argument(error.field()),
        };
        // Variants without a payload render nothing private.
        Self::invalid_arguments(reason.unwrap_or_else(|| error.to_string().into()))
            .operation(Operation::Validate, subject)
    }
}
