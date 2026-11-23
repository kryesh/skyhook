use skyhook_base::enums::NamedEnum;
use thiserror::Error;

use super::{ConnectionKind, TargetField, TargetName, TargetNameError};

/// The field that introduces a target reference, retained when resolution fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum TargetEdge {
    Origin,
    Via,
}

#[derive(Clone, Debug, Error)]
pub enum InvalidTarget {
    #[error(transparent)]
    Name(#[from] TargetNameError),
    #[error("invalid target hostname `{0}`")]
    InvalidHost(String),
    #[error("SSH option `{0}` is reserved by Skyhook")]
    ReservedSshOption(String),
    #[error("SSH option `{0}` must be yes, ask, accept-new or no")]
    InvalidHostKeyChecking(String),
    #[error("SSH option `{0}` must be yes, ask or no")]
    InvalidHostKeyUpdates(String),
    #[error("SSH option `{0}` is set through the `{1}` field, not ssh.options")]
    DedicatedSshOption(String, TargetField),
    #[error("target `{0}` sets ProxyCommand, which cannot be combined with via")]
    ProxyCommandWithVia(TargetName),
    #[error("target `{0}` sets via to its origin; omit via to connect directly from the origin")]
    ViaIsOrigin(TargetName),
    #[error(
        "target `{0}` connects with WinRM, which has no jumps; reach it from an origin instead of via"
    )]
    WinrmVia(TargetName),
    #[error("{transport}.password: {problem}")]
    InvalidPassword {
        transport: ConnectionKind,
        problem: skyhook_worker::secret::SourceProblem,
    },
    #[error("invalid {edge} target name")]
    InvalidReference { edge: TargetEdge },
    #[error("`root` cannot be used as a jump target")]
    RootCannotBeJump,
}

impl InvalidTarget {
    /// The setting the error refuses, as the keys to it from the target's own fields; none
    /// refuses the target as a whole.
    pub fn field(&self) -> Vec<&'static str> {
        let field = match self {
            Self::InvalidHost(_) => "host",
            Self::ReservedSshOption(_)
            | Self::InvalidHostKeyChecking(_)
            | Self::InvalidHostKeyUpdates(_)
            | Self::DedicatedSshOption(..)
            | Self::ProxyCommandWithVia(_) => return vec!["transport", "ssh", "options"],
            Self::InvalidPassword { transport, .. } => {
                return vec!["transport", transport.as_str(), "password"];
            }
            Self::ViaIsOrigin(_) | Self::WinrmVia(_) | Self::RootCannotBeJump => "via",
            Self::InvalidReference { edge } => edge.as_str(),
            Self::Name(_) => return Vec::new(),
        };
        vec![field]
    }
}
