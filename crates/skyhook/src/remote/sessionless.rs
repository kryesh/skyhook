//! A connection to a root no session holds: one stream its host's connector opens without
//! waiting for the root, failing at once while it is offline, for operations a front end
//! asks of a workspace outside any session. It ends once dropped.

use skyhook_config::target::{Revisions, TargetRef};
use skyhook_worker::{op::Running, protocol::Wire, target::Facts};

use super::{
    Caller, RootConnector,
    client::PooledConnection,
    error::{Carrier, RemoteError},
};
use crate::job::CancellationToken;

pub(crate) struct Sessionless(std::sync::Arc<PooledConnection>);

impl Sessionless {
    pub(crate) async fn open(connector: &dyn RootConnector) -> Result<Self, RemoteError> {
        let lent = (connector.connect(Caller::Viewer).await)
            .map_err(|error| RemoteError::root(error).not_started())?;
        let carrier = Carrier::Connector(TargetRef::Root.into());
        // Its frames are routed on a task of its own, which ends with the connection.
        let tasks = tokio_util::task::TaskTracker::new();
        let (ending, admitted) = (CancellationToken::new(), Revisions::new());
        let opening = PooledConnection::handshake(lent, carrier, admitted, &tasks, ending, None);
        Ok(Self(std::sync::Arc::new(opening.await?)))
    }

    /// What the root reported as the connection opened: the directory it serves, as it
    /// resolved it, among them.
    pub(crate) fn facts(&self) -> &Facts {
        self.0.facts()
    }

    /// Start `operation` on the root: one of the worker's, so nothing only a root answers,
    /// its configuration file's targets among them, is asked without a session. Dropping
    /// what this returns stops it there.
    pub(crate) fn run<O: Wire>(
        &self,
        operation: O,
    ) -> Result<Running<O, RemoteError>, RemoteError> {
        self.0.run(operation, None, || {})
    }
}
