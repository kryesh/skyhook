//! The transport factory interface, the backend that deploys shims over SSH and
//! WinRM, and the connector a host reaches a session's root with.
use std::sync::Arc;

use crate::target::{Route, TargetDefinition};
use futures_util::future::BoxFuture;
use skyhook_base::machine::MachineId;
use skyhook_base::path::TargetPath;
use skyhook_config::target::{Endpoint, TargetName};

use super::{
    artifact::EmbeddedShimCatalog,
    client::PooledConnection,
    error::Unnamed,
    launch::{Channel, Launcher},
    route::leg,
};

use skyhook_worker::origin::{
    Leg,
    ssh::{Authentication, ConnectionSecret},
    transport::Transport,
};

#[derive(Clone)]
pub(crate) struct ConnectionRequest {
    /// The route to connect along, whose origin, if it has one, is already `origin`.
    pub route: Route,
    pub origin: Option<Arc<PooledConnection>>,
}

/// Why a host gives a session no connection. Its `Display` is the reason as a person
/// reads it, with what they can do about it.
pub trait Reason: std::error::Error + Send + Sync + 'static {
    /// The reason as the session's model reads it in a failed call's result: what is
    /// so, with nothing only a person acts on. By default the person's own text, which
    /// a reason whose text holds a remedy must override.
    fn model(&self) -> String {
        self.to_string()
    }

    /// Why a session rooted there ends, where the root is gone for good: one being
    /// opened there is refused as ended so.
    fn ended(&self) -> Option<skyhook_display::Closure> {
        None
    }
}

/// Why a host could not connect a session's root or a machine: its reason,
/// told to each reader in their own words.
#[derive(Clone)]
pub struct ConnectorError(Arc<dyn Reason>);

impl ConnectorError {
    pub(crate) fn model(&self) -> String {
        self.0.model()
    }

    pub(crate) fn ended(&self) -> Option<skyhook_display::Closure> {
        self.0.ended()
    }
}

impl<R: Reason> From<R> for ConnectorError {
    fn from(reason: R) -> Self {
        Self(Arc::new(reason))
    }
}

impl std::fmt::Display for ConnectorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::fmt::Debug for ConnectorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.0, formatter)
    }
}

/// A byte stream a host hands a session, which the host may take back.
pub struct Lent {
    pub transport: Transport,
    /// The daemon process serving this stream, when the host can resume scripts.
    pub daemon: Option<[u8; 16]>,
    /// How the host takes the stream back, once it does. Every call reads it as it
    /// starts, so from then on none starts on the stream or on what it carries; the
    /// session ends what runs there through its own path, and only then ends the stream,
    /// in order. The host waits for that end.
    pub closing: tokio::sync::watch::Receiver<Option<Closing>>,
}

/// How a host takes a stream back: what a call made on it from then on is told.
#[derive(Clone, Debug)]
pub enum Closing {
    /// It is refused for the host's reason, as a stream sought afresh would be.
    Refused(ConnectorError),
    /// It is refused so as a stream sought afresh would be, and what already runs on
    /// it finishes there: the stream ends with the last of its calls. The host may take
    /// it back after all, as it does a refused one.
    Barred(ConnectorError),
    /// It fails as on a stream that was lost, its peer going away.
    Lost,
}

impl Closing {
    /// Whether it ends what runs on the stream, which a barring leaves to finish.
    fn ends_calls(&self) -> bool {
        match self {
            Self::Refused(_) | Self::Lost => true,
            Self::Barred(_) => false,
        }
    }
}

/// A host's hold on a stream it lends: the one way it says how it takes the stream back.
#[derive(Default)]
pub struct Lender(tokio::sync::watch::Sender<Option<Closing>>);

impl Lender {
    /// What the stream's [`Lent::closing`] reads.
    pub fn closing(&self) -> tokio::sync::watch::Receiver<Option<Closing>> {
        self.0.subscribe()
    }

    /// Take the stream back as `closing` says, unless that would let finish what an earlier
    /// taking ends: a session may read only the latest, so a barring never replaces a
    /// refusal or a loss.
    pub fn take_back(&self, closing: Closing) {
        self.0.send_if_modified(|told| {
            let weaker = !closing.ends_calls() && told.as_ref().is_some_and(Closing::ends_calls);
            if !weaker {
                *told = Some(closing);
            }
            !weaker
        });
    }
}

/// A stream its host never takes back.
impl From<Transport> for Lent {
    fn from(transport: Transport) -> Self {
        Self {
            transport,
            daemon: None,
            closing: tokio::sync::watch::channel(None).1,
        }
    }
}

/// How long a connection attempt can wait for a root. A pooled connection starts
/// without waiting so either kind of caller can join it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    /// Wait for an offline root, however long, for the session's own calls.
    Session,
    /// Fail at once while offline, as a viewer or a front end reading a workspace
    /// without a session requires.
    Viewer,
}

/// Dropping the lease requests retirement of the script, even if detached.
/// An offline daemon acts on it at the next reconciliation that reaches it.
pub struct ScriptLease {
    pub id: skyhook_base::job::ScriptId,
    pub owner: Box<dyn Send + Sync>,
}

/// How a host reaches a session's root that is not in this process.
pub trait RootConnector: Send + Sync + 'static {
    /// One byte stream to a worker serving the session's root, from the worker's
    /// opening. Wait for the root while it is offline or fail at once, as `caller`
    /// says. Dropping the future, or the transport's `owner`, releases
    /// everything the stream holds.
    fn connect(&self, caller: Caller) -> BoxFuture<'_, Result<Lent, ConnectorError>>;

    /// For a daemon root, keep this script on its machine until the lease drops.
    fn script(&self, _session: &str) -> Option<ScriptLease> {
        None
    }

    /// The current leases for a start on a surviving stream while control is down.
    fn offline_scripts(&self) -> Option<skyhook_base::job::ScriptLeases> {
        None
    }

    /// The connection that read this launch's workspace file, if it is still the
    /// one `connect` would give this session. Readmit it under the same rules before
    /// returning it, and only to that launch.
    fn initial(&self) -> BoxFuture<'_, Result<Option<super::Initial>, ConnectorError>> {
        Box::pin(async { Ok(None) })
    }

    /// A connection's worker serves the session's root in `root`, the directory it
    /// resolved: the session runs there from its first connection on, so a host whose
    /// spelling of the root may resolve elsewhere later names `root` from then on.
    fn resolved(&self, _root: &TargetPath) {}
}

/// A root that is gone, which answers every connection with why.
pub(crate) struct Gone(pub(crate) ConnectorError);

impl RootConnector for Gone {
    fn connect(&self, _: Caller) -> BoxFuture<'_, Result<Lent, ConnectorError>> {
        Box::pin(async { Err(self.0.clone()) })
    }
}

/// What a host says of the machines it links that a session may use: which are its
/// targets, and the streams to them.
pub trait MachineHost: Send + Sync + 'static {
    /// The machines the session takes as targets now, read as it reads what configures
    /// its targets.
    fn machines(&self) -> BoxFuture<'_, Result<Machines, ConnectorError>>;

    /// One byte stream to a worker on the machine `request` names, under
    /// [`RootConnector::connect`]'s contract, or at once the host's reason it gives this
    /// session none.
    fn connect(&self, request: MachineRequest) -> BoxFuture<'_, Result<Lent, ConnectorError>>;
}

#[derive(Clone, Debug, Default)]
pub struct Machines {
    /// The machines by name, each an [`Endpoint::Daemon`] at its first revision.
    /// Includes the root when its name denotes it, for resolving named origins.
    pub targets: Vec<TargetDefinition>,
    /// The machine the session is rooted on, even when another has its name.
    pub root: Option<MachineId>,
}

#[derive(Debug, thiserror::Error)]
#[error("this session's host links no machines")]
pub(crate) struct NoMachines;

impl Reason for NoMachines {}

/// A machine a target names, as its host is asked to reach it: for the target `target`,
/// serving `workspace`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineRequest {
    pub machine: MachineId,
    pub workspace: TargetPath,
    pub target: TargetName,
}

/// Session-owned transport construction and shared authentication.
///
/// Dropping a `connect` future or a transport's `owner` must release every
/// resource of that connection.
pub(crate) trait ConnectionFactory: Send + Sync {
    /// Open the shim byte stream; the manager performs the common handshake.
    fn connect(&self, request: ConnectionRequest) -> BoxFuture<'_, Result<Transport, Unnamed>>;

    /// Release session-owned resources once the session's connections have ended:
    /// its authentication, and the processes and shells those connections left to
    /// kill and delete.
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// The session's backend: it deploys and starts a destination's shim over the
/// destination's transport, from root or the origin the request names. SSH
/// authentication stays lazy and shared across every connection in the session.
pub(crate) struct Backend {
    catalog: EmbeddedShimCatalog,
    passwords: crate::target::ConfiguredPasswords,
    /// The agents the SSH it starts from root uses: the root's own, which the root
    /// offers the processes it runs too.
    authentication: Arc<Authentication>,
    /// The SSH processes and WinRM shells this session's connections from root
    /// started, each until it is killed or deleted: finished before its targets shut
    /// down.
    work: skyhook_base::Work,
}

impl Backend {
    pub fn new(
        catalog: EmbeddedShimCatalog,
        passwords: crate::target::ConfiguredPasswords,
        authentication: Arc<Authentication>,
    ) -> Self {
        Self {
            catalog,
            passwords,
            authentication,
            work: Default::default(),
        }
    }
}

impl ConnectionFactory for Backend {
    fn connect(&self, request: ConnectionRequest) -> BoxFuture<'_, Result<Transport, Unnamed>> {
        Box::pin(async move {
            let destination = &request.route.destination;
            let Endpoint::Remote(remote) = &destination.endpoint else {
                unreachable!("the host connects the machines it links");
            };
            let channel = match (
                leg(&request.route, remote, &self.passwords)?,
                request.origin,
            ) {
                (leg, Some(origin)) => Channel::Origin {
                    leg,
                    origin,
                    target: destination.name.clone().into(),
                },
                (Leg::Ssh(route), None) => Channel::Ssh {
                    environment: self.authentication.route_environment(&route).await?,
                    secret: ConnectionSecret::default(),
                    work: self.work.clone(),
                    route,
                },
                (Leg::Winrm(route), None) => {
                    let client = route.connect(&self.work).await?;
                    Channel::Winrm { route, client }
                }
            };
            Launcher {
                root: destination.workspace.clone(),
                os: destination.os,
                channel,
            }
            .connect(&self.catalog)
            .await
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            tokio::join!(self.authentication.shutdown(), self.work.finished());
        })
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;
    use crate::remote::tests::Said;

    /// A stream taken back so as to end what runs on it stays so when it is then barred,
    /// its holder told nothing new, while a barred one is taken back after all, and a
    /// refusal and a loss each replace the other.
    #[test]
    fn a_barring_replaces_neither_a_refusal_nor_a_loss() {
        let lender = Lender::default();
        let mut told = lender.closing();
        let barred = || Closing::Barred(Said("hidden".into()).into());
        lender.take_back(barred());
        assert_matches!(*told.borrow_and_update(), Some(Closing::Barred(_)));
        lender.take_back(Closing::Lost);
        assert_matches!(*told.borrow_and_update(), Some(Closing::Lost));
        lender.take_back(barred());
        assert!(!told.has_changed().unwrap());
        lender.take_back(Closing::Refused(Said("revoked".into()).into()));
        lender.take_back(barred());
        assert_matches!(*told.borrow_and_update(), Some(Closing::Refused(_)));
        lender.take_back(Closing::Lost);
        assert_matches!(*told.borrow(), Some(Closing::Lost));
    }
}
