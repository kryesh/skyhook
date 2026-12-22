//! A connection to a root no session holds: one stream its host's connector opens without
//! waiting for the root, failing at once while it is offline. A front end asks about a
//! workspace this way, and a host requests cleanup after deleting a session. A launch can
//! separately prepare its own first stream, with only worker calls until admission.

use skyhook_base::path::TargetPath;
use skyhook_config::target::{Revisions, TargetRef};
use skyhook_worker::{
    op::{Running, Workspace},
    protocol::Wire,
    target::Facts,
};
use std::sync::Arc;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};

use super::{
    Caller, Lent, RootConnector,
    client::PooledConnection,
    error::{Carrier, RemoteError},
};
use crate::job::CancellationToken;

pub(crate) struct Sessionless(Arc<PooledConnection>);

impl Sessionless {
    pub(crate) async fn open(connector: &dyn RootConnector) -> Result<Self, RemoteError> {
        let lent = connector
            .connect(Caller::Viewer)
            .await
            .map_err(RemoteError::root)?;
        Self::handshake(lent, &TaskTracker::new()).await
    }

    async fn handshake(lent: Lent, tasks: &TaskTracker) -> Result<Self, RemoteError> {
        let carrier = Carrier::Connector(TargetRef::Root.into());
        let (ending, admitted) = (CancellationToken::new(), Revisions::new());
        let opening = PooledConnection::handshake(lent, carrier, admitted, tasks, ending, None);
        Ok(Self(Arc::new(opening.await?)))
    }

    /// What the root reported as the connection opened: the directory it serves, as it
    /// resolved it, among them.
    pub(crate) fn facts(&self) -> &Facts {
        self.0.facts()
    }

    /// The host can request cleanup after deleting a session. This is not a
    /// general channel for front ends to run root-only operations.
    pub(crate) async fn forget_snapshots(self, session: skyhook_display::identity::SessionId) {
        let cleanup = skyhook_root::ForgetSnapshots {
            session: session.to_bytes(),
        };
        if let Ok(running) = self.0.run(cleanup, None, || {}) {
            let _ = running.end().await;
        }
    }

    /// A front end can only start worker operations, never ask for the root's
    /// configuration file, for example. Dropping what this returns stops it there.
    pub(crate) fn run<O: Wire>(
        &self,
        operation: O,
    ) -> Result<Running<O, RemoteError>, RemoteError> {
        self.0.run(operation, None, || {})
    }
}

/// The first connection of one actual launch. The host may lend it to that launch
/// once, after admitting it again. It serves no session operations until then.
pub struct Initial {
    connection: Arc<PooledConnection>,
    tasks: TaskTracker,
    idle: AbortOnDropHandle<()>,
}

impl Initial {
    pub(crate) async fn read<T>(
        lent: Lent,
        read: impl AsyncFnOnce(&Sessionless) -> T,
    ) -> Result<(T, Self), RemoteError> {
        let mut closing = lent.closing.clone();
        let tasks = TaskTracker::new();
        let reader = Sessionless::handshake(lent, &tasks).await?;
        let answer = read(&reader).await;
        let Sessionless(connection) = reader;
        // A close must not wait for an unrelated product hook to finish. Once pooled,
        // only the session can end this stream, after its calls and carried streams.
        let ending = connection.ending().clone();
        let idle = AbortOnDropHandle::new(tasks.spawn(async move {
            if closing.wait_for(Option::is_some).await.is_ok() {
                ending.cancel();
            }
        }));
        Ok((
            answer,
            Self {
                connection,
                tasks,
                idle,
            },
        ))
    }

    /// Recheck the workspace as a fresh handshake would. The host's spelling may
    /// have changed its meaning since the file was read.
    pub async fn serving(self, workspace: TargetPath) -> Option<Self> {
        let resolve = Workspace {
            segments: vec![workspace],
        };
        let running = self.connection.run(resolve, None, || {}).ok()?;
        let resolved = running.end().await.ok()?.ok()?;
        (resolved == self.connection.facts().authorization_root).then_some(self)
    }

    pub(super) async fn take(self, tasks: &TaskTracker) -> Option<Arc<PooledConnection>> {
        self.idle.abort();
        let _ = self.idle.await;
        if self.connection.is_failed() {
            return None;
        }
        // The session's shutdown must now wait for this reader's end acknowledgement.
        self.tasks.close();
        tasks.spawn(async move { self.tasks.wait().await });
        Some(self.connection)
    }
}
