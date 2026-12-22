//! Remote connection, deployment and authorization errors, with tool-facing conversion.
use super::ConnectorError;
use crate::tool::authorization::AuthorizationError;
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_base::host::{Os, Platform};
use skyhook_config::target::TargetRef;
use skyhook_tools::{
    diagnostic::{ConnectionFault, PartialContext, RequestEffects},
    error::{AdmissionError, OperationError},
};
use skyhook_worker::target::SettingsError;
use skyhook_worker::{
    origin::error::{SshError, TransportError},
    protocol::Violation,
};
use std::{io, sync::Arc};
use thiserror::Error;

/// Why a target could not be reached, or its connection failed, with the facts its
/// call reports of it, such as whether it started. The facts are boxed so every
/// `Result` it fails stays small.
#[derive(Clone, Debug, Error)]
#[error("{fault}")]
pub(crate) struct RemoteError {
    pub(crate) fault: RemoteFault,
    facts: Box<PartialContext>,
}

#[derive(Clone, Debug, Error)]
pub(crate) enum RemoteFault {
    #[error("target connection authorization failed: {0}")]
    Authorization(AuthorizationError),
    #[error("remote connection startup task failed: {0}")]
    StartupFailed(#[source] Arc<tokio::task::JoinError>),
    /// The connection to `target` failed for the reason its route, its shim's deployment
    /// or its transport gave.
    #[error("{fault}")]
    Unreached {
        target: Box<TargetRef>,
        fault: Box<Unreached>,
    },
    /// The worker refused a connection setting.
    #[error("{error}")]
    Refused {
        carrier: Carrier,
        error: Box<SettingsError>,
    },
    /// The session's host could not connect its root, or a machine it links, for the
    /// reason it gave.
    #[error("{error}")]
    Connector {
        carrier: Carrier,
        error: ConnectorError,
    },
    /// The host stopped the connection: its session, startup or caller was cancelled.
    #[error("target connection was cancelled")]
    Cancelled,
}

/// Why a connection did not reach its target, or lost it, as what raised it said.
#[derive(Clone, Debug, Error)]
pub(crate) enum Unreached {
    #[error("remote shim deployment failed: {0}")]
    Deployment(#[from] DeploymentError),
    #[error(transparent)]
    Password(#[from] crate::target::PasswordUnconfigured),
    #[error(transparent)]
    Transport(#[from] TransportError),
}

/// A failure on the way to a target, before the connection reaching it names it: raised
/// on the way, or told already by the connection it is carried over, naming its own.
#[derive(Debug)]
pub(crate) enum Unnamed {
    Raised(Unreached),
    Told(RemoteError),
}

impl Unnamed {
    pub(crate) fn reaching(self, target: &TargetRef) -> RemoteError {
        match self {
            Self::Told(error) => error,
            Self::Raised(Unreached::Transport(TransportError::Cancelled)) => {
                RemoteFault::Cancelled.into()
            }
            Self::Raised(fault) => RemoteFault::Unreached {
                target: target.clone().into(),
                fault: fault.into(),
            }
            .into(),
        }
    }
}

/// What carries a connection to the target it names, which a failure to connect names.
#[derive(Clone, Debug)]
pub(crate) enum Carrier {
    /// The host's connector, to the session's root or to the target of a machine it
    /// links.
    Connector(Box<TargetRef>),
    /// The SSH or WinRM transport the session started.
    Transport(Box<TargetRef>),
}

impl Carrier {
    pub(super) fn target(&self) -> &TargetRef {
        match self {
            Self::Connector(target) | Self::Transport(target) => target,
        }
    }
}

/// Why no shim could be installed on the remote host.
#[derive(Clone, Debug, Error)]
pub(crate) enum DeploymentError {
    #[error("platform probe returned invalid output")]
    Probe,
    #[error("unsupported remote platform `{os}-{arch}`")]
    UnsupportedPlatform { os: String, arch: String },
    /// The target's shell ran the commands of the system it declares, and named another.
    #[error("the target declares os {declared} but runs {reported}")]
    OsMismatch { declared: Os, reported: Os },
    #[error("no shims are embedded in this build, so remote targets are unavailable")]
    NoShims,
    #[error("no shim is embedded for remote platform {platform}")]
    NoShim { platform: Platform },
    #[error("embedded shim `{name}` could not be read")]
    Unreadable { name: Box<str> },
    #[error("shim installation failed")]
    Install,
    #[error("upload name generation failed: {0}")]
    Random(getrandom::Error),
}

impl RemoteError {
    /// The session's root, which its host could not connect for `error`.
    pub(crate) fn root(error: ConnectorError) -> Self {
        let carrier = Carrier::Connector(TargetRef::Root.into());
        RemoteFault::Connector { carrier, error }.into()
    }

    /// Fill the facts still unset without replacing those already reported.
    #[must_use]
    pub(crate) fn or(mut self, context: PartialContext) -> Self {
        *self.facts = std::mem::take(&mut *self.facts).or(context);
        self
    }

    /// This failure of a call that never started.
    #[must_use]
    pub(crate) fn not_started(mut self) -> Self {
        *self.facts = std::mem::take(&mut *self.facts).effects(Effects::NotStarted);
        self
    }

    /// A failed attempt to reattach says nothing about the original request's effects.
    #[must_use]
    pub(super) fn reattaching(mut self) -> Self {
        *self.facts = std::mem::take(&mut *self.facts)
            .effects(Effects::Unknown)
            .request(RequestEffects::MayHaveExecuted);
        self
    }
}

/// Who reads why a connection failed: a host's reason is told to each in its own words.
#[derive(Clone, Copy)]
pub(crate) enum Reader {
    Person,
    Model,
}

/// A call's result is read by its model.
impl<O> From<RemoteError> for OperationError<O> {
    fn from(error: RemoteError) -> Self {
        error.told(Reader::Model)
    }
}

impl RemoteError {
    /// The failure of the operation sent to a target that could not be reached, as
    /// `reader` is told it: with what its fault says of itself, then the facts its call
    /// reported.
    pub(crate) fn told<O>(self, reader: Reader) -> OperationError<O> {
        type Failed<O> = OperationError<O>;
        use ConnectionFault as Fault;
        let Self { fault, facts } = self;
        let connect = |failed: Failed<O>, target: &TargetRef| {
            failed.operation(Operation::Connect, Subject::Label(target.as_str().into()))
        };
        let reason = |error: ConnectorError| match reader {
            Reader::Person => error.to_string(),
            Reader::Model => error.model(),
        };
        let failed = match fault {
            RemoteFault::Authorization(error) => AdmissionError::from(error).widen(),
            RemoteFault::Cancelled => Failed::cancelled(),
            RemoteFault::Refused { carrier, error } => {
                connect(Failed::connection(Fault::Refused, *error), carrier.target())
            }
            RemoteFault::Connector { carrier, error } => {
                let failed = Failed::connection(Fault::Connector, reason(error));
                connect(failed, carrier.target())
            }
            error @ RemoteFault::StartupFailed(_) => Failed::connection(Fault::Startup, error),
            RemoteFault::Unreached { target, fault } => match *fault {
                Unreached::Password(error) => {
                    connect(Failed::connection(Fault::Password, error), &target)
                        .effects(Effects::NotStarted)
                }
                Unreached::Deployment(error) => {
                    connect(Failed::connection(Fault::Deployment, error), &target)
                        .effects(Effects::NotStarted)
                }
                Unreached::Transport(TransportError::Ssh(error)) => {
                    connect(Failed::connection(Fault::Ssh, error), &target)
                }
                Unreached::Transport(TransportError::Winrm(error)) => {
                    connect(Failed::connection(Fault::Winrm, error), &target)
                }
                Unreached::Transport(TransportError::Start(error) | TransportError::Io(error)) => {
                    error.into()
                }
                Unreached::Transport(error @ TransportError::Protocol(_)) => {
                    Failed::connection(Fault::Protocol, error)
                }
                Unreached::Transport(TransportError::Cancelled) => Failed::cancelled(),
            },
        };
        failed.or(*facts)
    }
}

impl<F: Into<RemoteFault>> From<F> for RemoteError {
    fn from(fault: F) -> Self {
        let error = Self {
            fault: fault.into(),
            facts: Box::default(),
        };
        match error.fault {
            RemoteFault::Refused { .. } | RemoteFault::Connector { .. } => error.not_started(),
            _ => error,
        }
    }
}

impl From<!> for RemoteFault {
    fn from(never: !) -> Self {
        never
    }
}

impl<F: Into<Unreached>> From<F> for Unnamed {
    fn from(fault: F) -> Self {
        Self::Raised(fault.into())
    }
}

impl From<RemoteError> for Unnamed {
    fn from(error: RemoteError) -> Self {
        Self::Told(error)
    }
}

/// A transport stream reports its producer's failure as its read error: a relayed
/// one's as its relay told it.
impl From<io::Error> for Unnamed {
    fn from(error: io::Error) -> Self {
        error
            .downcast()
            .map_or_else(|error| TransportError::from(error).into(), Self::Told)
    }
}

impl From<SshError> for Unreached {
    fn from(error: SshError) -> Self {
        Self::Transport(error.into())
    }
}

impl From<Violation> for Unreached {
    fn from(violation: Violation) -> Self {
        Self::Transport(violation.into())
    }
}

impl From<AuthorizationError> for RemoteFault {
    fn from(error: AuthorizationError) -> Self {
        match error {
            AuthorizationError::Cancelled => Self::Cancelled,
            error => Self::Authorization(error),
        }
    }
}
