use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};

use futures_util::future::{BoxFuture, FutureExt as _, Shared};
use tokio_util::task::TaskTracker;

use super::{
    artifact::EmbeddedShimCatalog,
    backend::{
        Backend, Caller, Closing, ConnectionFactory, ConnectionRequest, Lent, MachineHost,
        MachineRequest, Machines, RootConnector,
    },
    client::{Flown, Hold, Landed, PooledConnection},
    error::{Carrier, RemoteError, RemoteFault},
};
use crate::job::{CancellationToken, JobManager};
use crate::target::{ConfiguredPasswords, Reach, Start};
use crate::tool::authorization::AuthorizationError;
use skyhook_base::job::JobId;
use skyhook_base::path::TargetPath;
use skyhook_config::target::Revisions;
use skyhook_config::target::{Endpoint, TargetName, TargetRef};
use skyhook_worker::protocol::Wire;
use skyhook_worker::{origin::ssh::Authentication, target::Facts};

#[derive(Clone)]
pub(crate) struct RemoteManager {
    inner: Arc<RemoteInner>,
}

struct RemoteInner {
    factory: Arc<dyn ConnectionFactory>,
    root: RootOrigin,
    machines: Option<Arc<dyn MachineHost>>,
    shutdown: CancellationToken,
    tasks: TaskTracker,
    pool: Mutex<HashMap<Revisions, Arc<PooledSlot>>>,
    /// The session's jobs, which a connection its host takes back ends through their
    /// own cancellation.
    jobs: JobManager,
}

/// Where the session's root is, which starts the connection of a target that names
/// no origin.
enum RootOrigin {
    /// In this process: SSH and WinRM start here.
    Process,
    /// Where its host's connector reaches it: its worker starts them.
    Shim(Arc<dyn RootConnector>),
}

/// The session's root where its host's connector reaches it, over the pooled
/// connection to it: the pool's entry with no target on its route.
#[derive(Clone)]
pub(crate) struct ConnectedRoot {
    manager: RemoteManager,
    pub(super) connector: Arc<dyn RootConnector>,
}

impl ConnectedRoot {
    pub(crate) fn reach(&self) -> Reach {
        Reach::Root(self.connector.clone())
    }

    /// The session's connection to the root, joined or started, for `caller`'s calls in
    /// the directory its worker serves. Only the session may wait for an offline root.
    pub(crate) async fn connection(
        &self,
        cancellation: &CancellationToken,
        caller: Caller,
    ) -> Result<PreparedConnection, RemoteError> {
        let manager = &self.manager;
        let pooled = manager.pooled(self.reach(), cancellation, &|_| Ok(()), caller);
        let (slot, connection) = pooled.await?;
        Ok(PreparedConnection {
            manager: manager.clone(),
            slot,
            workspace: connection.facts().authorization_root.clone(),
            connection,
            hold: None,
        })
    }

    /// Start `operation`, which only a root serves, over the connection to the root for
    /// `caller`, as [`connection`](Self::connection) has it. A connection that fails
    /// answering it leaves the pool.
    pub(crate) async fn run<O: skyhook_root::Wire>(
        &self,
        operation: O,
        cancellation: &CancellationToken,
        caller: Caller,
    ) -> Result<skyhook_worker::op::Running<O, RemoteError>, RemoteError> {
        let prepared = self.connection(cancellation, caller).await?;
        prepared.run_root(operation)
    }

    /// What the root reported as the connection to it opened, while one stands.
    pub(crate) fn facts(&self) -> Option<Facts> {
        let slot = self.manager.pool().get(&Revisions::new())?.clone();
        let connection = slot.connection.peek()?.as_ref().ok()?;
        Some(connection.facts().clone())
    }
}

struct PooledSlot {
    /// What it reaches, by each target it depends on, which it is pooled by.
    key: Revisions,
    connection: Shared<BoxFuture<'static, Result<Arc<PooledConnection>, RemoteError>>>,
    /// Stops the startup once a redefinition replaces a target on its route, or the
    /// last caller awaiting it leaves.
    startup: CancellationToken,
    /// Only a startup retrying an offline root has this. The wait for the stream
    /// holds the refusal; once the stream arrives, viewers join its handshake.
    offline: Option<Weak<RemoteError>>,
    /// The callers awaiting the startup, counted under the pool's lock.
    waiting: AtomicUsize,
    /// The connections this one's shim carries as their origin, from when they start
    /// until they have ended.
    carried: Carried,
}

/// The connections a connection's shim carries as their origin, pooled or not: each
/// counts from when it starts until it has ended, and is known, with what it carries in
/// turn, once it has opened.
#[derive(Clone, Default)]
struct Carried {
    ended: TaskTracker,
    opened: Arc<Mutex<Opened>>,
}

/// Each connection carried that has opened, with what it carries in turn.
type Opened = Vec<(Weak<PooledConnection>, Carried)>;

impl Carried {
    fn carry(&self, connection: &Arc<PooledConnection>, carries: Carried) {
        let mut opened = self.opened.lock().unwrap_or_else(PoisonError::into_inner);
        opened.retain(|(connection, _)| connection.strong_count() > 0);
        opened.push((Arc::downgrade(connection), carries));
    }

    /// Whether `other` is these or is carried by what these carry, however deep: each is
    /// one slot's.
    fn holds(&self, other: &Carried) -> bool {
        if Arc::ptr_eq(&self.opened, &other.opened) {
            return true;
        }
        let opened = self.opened.lock().unwrap_or_else(PoisonError::into_inner);
        opened.iter().any(|(_, carries)| carries.holds(other))
    }

    /// The jobs whose calls run on what this carries, however deep.
    fn jobs(&self) -> Vec<JobId> {
        let opened = self.opened.lock().unwrap_or_else(PoisonError::into_inner);
        let jobs = opened.iter().flat_map(|(connection, carries)| {
            let own = connection.upgrade().map(|connection| connection.jobs());
            own.into_iter().flatten().chain(carries.jobs())
        });
        jobs.collect()
    }
}

impl PooledSlot {
    fn failed(&self) -> bool {
        matches!(self.connection.peek(), Some(Ok(connection)) if connection.is_failed())
    }
}

/// A caller awaiting a slot's startup. The last to leave one still starting stops it
/// and unpools its slot: nothing would end a startup that hangs, and the next call
/// would join it.
struct Waiting<'a> {
    manager: &'a RemoteManager,
    slot: &'a Arc<PooledSlot>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut pool = self.manager.pool();
        let last = self.slot.waiting.fetch_sub(1, Ordering::Relaxed) == 1;
        if last && self.slot.connection.peek().is_none() {
            self.slot.startup.cancel();
            unpool(&mut pool, self.slot);
        }
    }
}

/// Remove `slot` from `pool`, unless another has taken its place.
fn unpool(pool: &mut HashMap<Revisions, Arc<PooledSlot>>, slot: &Arc<PooledSlot>) {
    if (pool.get(&slot.key)).is_some_and(|current| Arc::ptr_eq(current, slot)) {
        pool.remove(&slot.key);
    }
}

type Pooled = (Arc<PooledSlot>, Arc<PooledConnection>);
type Admission<'a> = dyn Fn(&[(TargetName, u64)]) -> Result<(), RemoteError> + Sync + 'a;

/// A pooled connection along a route, for calls in one workspace there.
#[derive(Clone)]
pub(crate) struct PreparedConnection {
    manager: RemoteManager,
    slot: Arc<PooledSlot>,
    pub(super) connection: Arc<PooledConnection>,
    workspace: TargetPath,
    /// The job whose call the connection was prepared for, counted among those using it
    /// while any clone of this lives; none for the session's own reads of its root.
    hold: Option<Arc<Hold>>,
}

impl PreparedConnection {
    /// What the worker reported about its machine when this connection opened.
    pub(crate) fn facts(&self) -> &Facts {
        self.connection.facts()
    }

    /// The workspace its calls run in, as the worker resolved it.
    pub(crate) fn workspace(&self) -> &TargetPath {
        &self.workspace
    }

    /// The revision of each target on the route the connection was admitted at.
    pub(crate) fn admitted(&self) -> &Revisions {
        self.connection.admitted()
    }

    /// Start `operation` on the connected machine. A connection that fails
    /// answering it leaves the pool, so the next call connects afresh.
    pub(crate) fn run<O: Wire>(
        &self,
        operation: O,
    ) -> Result<skyhook_worker::op::Running<O, RemoteError>, RemoteError> {
        self.start(operation)
    }

    /// A root operation on the connection already admitted for the caller. The
    /// root alone has no target revisions; a shim never carries this operation.
    pub(crate) fn run_root<O: skyhook_root::Wire>(
        &self,
        operation: O,
    ) -> Result<skyhook_worker::op::Running<O, RemoteError>, RemoteError> {
        assert!(self.admitted().is_empty());
        self.start(operation)
    }

    fn start<O: skyhook_worker::protocol::Carried<skyhook_root::Operations>>(
        &self,
        operation: O,
    ) -> Result<skyhook_worker::op::Running<O, RemoteError>, RemoteError> {
        let running = self.connection.run(operation, self.job(), self.release());
        self.discard_failed(running)
    }

    /// Start `operation` on the connected machine in the call that resolves `paths`
    /// there, as [`PooledConnection::contain`] does.
    pub(crate) async fn contain<O: Wire>(
        &self,
        paths: skyhook_worker::op::Resolve,
        operation: O,
    ) -> Result<(Landed, Flown<O>), RemoteError> {
        let contained = (self.connection).contain(paths, operation, self.job(), self.release());
        self.discard_failed(contained.await)
    }

    fn job(&self) -> Option<JobId> {
        self.hold.as_deref().map(Hold::job)
    }

    /// What drops this connection from the pool once a call on it finds it failed.
    fn release(&self) -> impl FnOnce() + Send + 'static {
        let released = self.clone();
        move || released.manager.discard(&released)
    }

    fn discard_failed<T>(&self, started: Result<T, RemoteError>) -> Result<T, RemoteError> {
        if started.is_err() && self.connection.is_failed() {
            self.manager.discard(self);
        }
        started
    }
}

impl RemoteManager {
    /// A manager for a session whose root is in this process. Its startups and
    /// connections stop once `shutdown` is cancelled.
    pub(crate) fn new(
        catalog: EmbeddedShimCatalog,
        passwords: ConfiguredPasswords,
        shutdown: CancellationToken,
        authentication: Arc<Authentication>,
        machines: Option<Arc<dyn MachineHost>>,
        jobs: JobManager,
    ) -> Self {
        let backend = Backend::new(catalog, passwords, authentication);
        Self::rooted(backend, shutdown, RootOrigin::Process, machines, jobs)
    }

    /// [`new`](Self::new), for a session whose root `connector` reaches, with that
    /// root, whose worker starts its SSH with the agents it offers there.
    pub(crate) fn connected(
        catalog: EmbeddedShimCatalog,
        passwords: ConfiguredPasswords,
        shutdown: CancellationToken,
        connector: Arc<dyn RootConnector>,
        machines: Option<Arc<dyn MachineHost>>,
        jobs: JobManager,
    ) -> (Self, ConnectedRoot) {
        let backend = Backend::new(catalog, passwords, Arc::default());
        let root = RootOrigin::Shim(connector.clone());
        let manager = Self::rooted(backend, shutdown, root, machines, jobs);
        let root = ConnectedRoot {
            manager: manager.clone(),
            connector,
        };
        (manager, root)
    }

    fn rooted(
        backend: Backend,
        shutdown: CancellationToken,
        root: RootOrigin,
        machines: Option<Arc<dyn MachineHost>>,
        jobs: JobManager,
    ) -> Self {
        Self {
            inner: Arc::new(RemoteInner {
                factory: Arc::new(backend),
                root,
                machines,
                shutdown,
                tasks: TaskTracker::new(),
                pool: Mutex::new(HashMap::new()),
                jobs,
            }),
        }
    }

    /// What follows its host taking back the connection that reaches `reached`, on which,
    /// as on every connection it carries, no call starts from then on. A root's, which
    /// depends on no target, is left to the session, which ends what runs there through
    /// its own shutdown. A machine's leaves the pool with what it carries; the jobs whose
    /// calls run on it, its `own`, or on what it `carried`, pooled or not, are cancelled
    /// as a closing session's are, and this returns once they have let go and every
    /// connection it carried has ended.
    async fn taken(&self, reached: &Revisions, own: Vec<JobId>, carried: &Carried) {
        if reached.is_empty() {
            return std::future::pending().await;
        }
        self.pool().retain(|key, _| !key.starts_with(reached));
        let mut jobs = own;
        jobs.extend(carried.jobs());
        self.inner.jobs.close(jobs).await;
        carried.ended.close();
        carried.ended.wait().await;
    }

    fn pool(&self) -> std::sync::MutexGuard<'_, HashMap<Revisions, Arc<PooledSlot>>> {
        self.inner
            .pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The machines the session's host gives it as targets now: none where the host
    /// links none.
    pub(crate) async fn machines(&self) -> Result<Machines, RemoteError> {
        let Some(host) = &self.inner.machines else {
            return Ok(Machines::default());
        };
        let carrier = Carrier::Connector(TargetRef::Root.into());
        let machines = host.machines().await;
        Ok(machines.map_err(|error| RemoteFault::Connector { carrier, error })?)
    }

    pub(crate) async fn shutdown(&self) {
        self.inner.shutdown.cancel();
        {
            let mut pool = self.pool();
            pool.clear();
            self.inner.tasks.close();
        }
        // Startups register readers before their own tracked lifetime ends, so
        // shutdown cannot miss a reader published by an in-flight handshake.
        self.inner.tasks.wait().await;
        self.inner.factory.shutdown().await;
    }

    /// The pooled connection `reach` names, joined or started once `admitted`
    /// allows it, for calls in `workspace` there, as its worker resolves it.
    pub(crate) async fn connection(
        &self,
        reach: Reach,
        workspace: Vec<TargetPath>,
        job: JobId,
        cancellation: &CancellationToken,
        admitted: &Admission<'_>,
    ) -> Result<PreparedConnection, RemoteError> {
        let pooled = self.pooled(reach, cancellation, admitted, Caller::Session);
        let (slot, connection) = pooled.await?;
        let hold = Some(Arc::new(connection.hold(job)));
        let resolved = tokio::select! {
            resolved = connection.workspace(workspace) => resolved,
            () = cancellation.cancelled() => return Err(RemoteFault::Cancelled.into()),
        };
        if resolved.is_err() && connection.is_failed() {
            self.remove_slot(&slot);
        }
        Ok(PreparedConnection {
            manager: self.clone(),
            slot,
            hold,
            connection,
            workspace: resolved?,
        })
    }

    /// Join or start the pooled connection `reach` names, for `caller`, once `admitted`
    /// allows it. It is asked under the pool's lock, which `invalidate` takes
    /// too, so a startup it admits is one any later invalidation sees. Try the root
    /// without waiting first, whichever caller arrived first. Only if the host gives
    /// no stream do session callers wait; never retry a handshake or a call.
    fn pooled<'a>(
        &'a self,
        reach: Reach,
        cancellation: &'a CancellationToken,
        admitted: &'a Admission<'a>,
        caller: Caller,
    ) -> BoxFuture<'a, Result<Pooled, RemoteError>> {
        Box::pin(async move {
            let key = reach.identity();
            let mut offline = None;
            loop {
                let slot = {
                    let mut pool = self.pool();
                    if self.inner.shutdown.is_cancelled() {
                        return Err(RemoteFault::Cancelled.into());
                    }
                    admitted(&key)?;
                    // A connection that failed since it opened is replaced by the next one.
                    let slot = if let Some(slot) = pool.get(&key).filter(|slot| !slot.failed()) {
                        if caller == Caller::Viewer
                            && let Some(error) = slot.offline.as_ref().and_then(Weak::upgrade)
                        {
                            return Err((*error).clone());
                        }
                        slot.clone()
                    } else {
                        let slot = self.start(reach.clone(), key.clone(), offline);
                        pool.insert(key.clone(), slot.clone());
                        slot
                    };
                    slot.waiting.fetch_add(1, Ordering::Relaxed);
                    slot
                };
                let waiting = Waiting {
                    manager: self,
                    slot: &slot,
                };
                let result = tokio::select! {
                    result = slot.connection.clone() => result,
                    () = cancellation.cancelled() => return Err(RemoteFault::Cancelled.into()),
                };
                drop(waiting);
                match result {
                    Ok(connection) => return Ok((slot, connection)),
                    Err(error) => {
                        self.remove_slot(&slot);
                        if caller == Caller::Session
                            && matches!(reach, Reach::Root(_))
                            && slot.offline.is_none()
                            && matches!(error.fault, RemoteFault::Connector { .. })
                        {
                            offline = Some(Arc::new(error));
                        } else {
                            return Err(error);
                        }
                    }
                }
            }
        })
    }

    /// A slot whose connection, as `reach` names it, is starting: started under the
    /// pool's lock, which shutdown takes too, so shutdown waits for it.
    fn start(
        &self,
        reach: Reach,
        key: Revisions,
        waiting: Option<Arc<RemoteError>>,
    ) -> Arc<PooledSlot> {
        let offline = waiting.as_ref().map(Arc::downgrade);
        let reached = key.clone();
        let manager = self.clone();
        let startup = self.inner.shutdown.child_token();
        let stopped = startup.clone();
        let carried = Carried::default();
        let carrying = carried.clone();
        let started = self.inner.tasks.spawn(async move {
            let connect = manager.connect(reach, reached, &stopped, carrying, waiting);
            tokio::select! {
                biased;
                () = stopped.cancelled() => Err(if manager.inner.shutdown.is_cancelled() {
                    RemoteFault::Cancelled.into()
                } else {
                    AuthorizationError::TargetRedefined.into()
                }),
                result = connect => result,
            }
        });
        let connection = async move {
            started
                .await
                .map_err(|error| RemoteFault::StartupFailed(Arc::new(error)))?
        }
        .boxed()
        .shared();
        Arc::new(PooledSlot {
            key,
            connection,
            startup,
            offline,
            waiting: AtomicUsize::new(0),
            carried,
        })
    }

    pub(crate) fn is_current(&self, prepared: &PreparedConnection) -> bool {
        let slot = &prepared.slot;
        (self.pool().get(&slot.key)).is_some_and(|current| Arc::ptr_eq(current, slot))
    }

    pub(crate) fn discard(&self, prepared: &PreparedConnection) {
        self.remove_slot(&prepared.slot);
    }

    fn remove_slot(&self, slot: &Arc<PooledSlot>) {
        unpool(&mut self.pool(), slot);
    }

    /// Stop pooling the connections along a route that no longer `stands`, stopping
    /// those still starting. Connections already handed out keep running.
    pub(crate) fn invalidate(&self, stands: impl Fn(&Revisions) -> bool) {
        self.pool().retain(|reached, slot| {
            let standing = stands(reached);
            if !standing {
                slot.startup.cancel();
            }
            standing
        });
    }

    /// Connect as `reach` names, waiting only after an immediate refusal. The
    /// connection ends once its last owner drops it, or once the session shuts down and
    /// the connections it has `carried` as their origin have ended: ending it sooner would
    /// stop their shims before they finish.
    async fn connect(
        &self,
        reach: Reach,
        reached: Revisions,
        startup: &CancellationToken,
        carried: Carried,
        waiting: Option<Arc<RemoteError>>,
    ) -> Result<Arc<PooledConnection>, RemoteError> {
        let mut root = None;
        let (lent, carrier, inherited) = match reach {
            Reach::Root(connector) => {
                if let Some(initial) = connector.initial().await.map_err(RemoteError::root)?
                    && let Some(connection) = initial.take(&self.inner.tasks).await
                {
                    connector.resolved(&connection.facts().authorization_root);
                    self.watch(&connection, reached, carried, Some(connection.closing()));
                    return Ok(connection);
                }
                let connected = match waiting {
                    Some(_waiting) => connector.connect(Caller::Session).await,
                    None => connector.connect(Caller::Viewer).await,
                };
                root = Some(connector);
                let carrier = Carrier::Connector(TargetRef::Root.into());
                (connected.map_err(RemoteError::root)?, carrier, None)
            }
            Reach::Route(route) if let Endpoint::Daemon(machine) = route.destination.endpoint => {
                let destination = &route.destination;
                let carrier = Carrier::Connector(TargetRef::Named(destination.name.clone()).into());
                let unreached = |error| RemoteFault::Connector {
                    carrier: carrier.clone(),
                    error,
                };
                let host = (self.inner.machines.as_ref())
                    .ok_or_else(|| unreached(super::backend::NoMachines.into()))?;
                let request = MachineRequest {
                    machine,
                    workspace: destination.workspace.clone(),
                    target: destination.name.clone(),
                };
                (
                    host.connect(request).await.map_err(unreached)?,
                    carrier,
                    None,
                )
            }
            Reach::Route(route) => {
                let origin = match (&route.origin, &self.inner.root) {
                    (Start::Target(origin), _) => Some(Reach::Route(origin.clone())),
                    (Start::Root, RootOrigin::Shim(connector)) => {
                        Some(Reach::Root(connector.clone()))
                    }
                    (Start::Root, RootOrigin::Process) => None,
                };
                let origin = match origin {
                    None => None,
                    Some(origin) => {
                        // Once this startup stops, it starts no origin connection.
                        let redefined = || AuthorizationError::TargetRedefined.into();
                        let running = |_: &[(TargetName, u64)]| {
                            (!startup.is_cancelled())
                                .then_some(())
                                .ok_or_else(redefined)
                        };
                        let cancellation = CancellationToken::new();
                        let pooled = self.pooled(origin, &cancellation, &running, Caller::Session);
                        let (slot, connection) = pooled.await?;
                        Some((connection, slot.carried.clone()))
                    }
                };
                let target = TargetRef::Named(route.destination.name.clone());
                let request = ConnectionRequest {
                    route: *route,
                    origin: origin.as_ref().map(|(origin, _)| origin.clone()),
                };
                let mut transport = (self.inner.factory.connect(request).await)
                    .map_err(|error| error.reaching(&target))?;
                // Taken back with its origin's stream, as what that stream carries, among
                // which it counts until this connection has ended.
                let inherited = (origin.as_ref())
                    .map(|(origin, carrying)| (origin.taken().clone(), carrying.clone()));
                // Retain the origin's session for the whole child stream, independently
                // of the backend's own transport lifetime guards.
                let origin = origin.map(|(origin, carrying)| (origin, carrying.ended.token()));
                transport.owner = Box::new((transport.owner, origin));
                let carrier = Carrier::Transport(target.into());
                (Lent::from(transport), carrier, inherited)
            }
        };
        let ending = CancellationToken::new();
        // Only a stream the host lent this connection is taken back by its own close.
        let (taken, carrying) = inherited.unzip();
        let opening = PooledConnection::handshake(
            lent,
            carrier,
            reached.clone(),
            &self.inner.tasks,
            ending,
            taken,
        );
        let connection = Arc::new(opening.await?);
        if let Some(connector) = root {
            connector.resolved(&connection.facts().authorization_root);
        }
        let closing = carrying.is_none().then(|| connection.closing());
        if let Some(carrying) = carrying {
            carrying.carry(&connection, carried.clone());
        }
        self.watch(&connection, reached, carried, closing);
        Ok(connection)
    }

    fn watch(
        &self,
        connection: &Arc<PooledConnection>,
        reached: Revisions,
        carried: Carried,
        closing: Option<tokio::sync::watch::Receiver<Option<Closing>>>,
    ) {
        let ending = connection.ending().clone();
        let (manager, taken_back) = (Arc::downgrade(&self.inner), Arc::downgrade(connection));
        let shutdown = self.inner.shutdown.clone();
        self.inner.tasks.spawn(async move {
            let emptied = async {
                shutdown.cancelled().await;
                carried.ended.close();
                carried.ended.wait().await;
            };
            let taken = async {
                let mut closing = match closing {
                    Some(closing) => closing,
                    None => return std::future::pending().await,
                };
                // Barred, its slot and those of what it carries leave the pool at once,
                // so it ends with the last call on it.
                let barred = closing.wait_for(Option::is_some).await;
                if let (Ok(barred), Some(inner)) = (barred, manager.upgrade())
                    && let Some(Closing::Barred(_)) = *barred
                {
                    drop(barred);
                    let manager = RemoteManager { inner };
                    manager
                        .pool()
                        .retain(|_, slot| !carried.holds(&slot.carried));
                }
                let taken = |told: &Option<Closing>| {
                    matches!(told, Some(Closing::Refused(_) | Closing::Lost))
                };
                let told = closing.wait_for(taken).await.is_ok();
                let own = taken_back.upgrade().map(|connection| connection.jobs());
                if let (true, Some(inner)) = (told, manager.upgrade()) {
                    let own = own.unwrap_or_default();
                    RemoteManager { inner }.taken(&reached, own, &carried).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                () = ending.cancelled() => {}
                () = emptied => ending.cancel(),
                () = taken => ending.cancel(),
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::remote::{Closing, ConnectorError};
    use crate::target::TargetDefinition;
    use crate::tests::bounded;
    use skyhook_root::Op;
    use skyhook_worker::{
        origin::transport::Transport,
        protocol::{CallId, Calls, FrameReader, Outbox, PREAMBLE, Set, VERSION, write_frame},
    };

    /// A host's reason as a test gives it, told alike to a person and a model.
    #[derive(Debug, thiserror::Error)]
    #[error("{0}")]
    pub(crate) struct Said(pub(crate) String);

    impl crate::remote::Reason for Said {
        fn model(&self) -> String {
            self.0.clone()
        }
    }

    /// A fake worker reads and writes the frames of every connection's client.
    type ClientFrame = skyhook_worker::protocol::ClientFrame<skyhook_root::Operations>;
    type WorkerFrame = skyhook_worker::protocol::WorkerFrame<skyhook_root::Operations>;
    use std::assert_matches;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::{
        io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
        sync::Semaphore,
    };

    impl RemoteManager {
        pub(crate) fn with_connection_factory(
            mut self,
            factory: Arc<dyn ConnectionFactory>,
        ) -> Self {
            Arc::get_mut(&mut self.inner)
                .expect("connection factories are installed before sharing a manager")
                .factory = factory;
            self
        }

        /// Reach machines as `machines` says.
        pub(crate) fn with_machines(mut self, machines: Arc<dyn MachineHost>) -> Self {
            Arc::get_mut(&mut self.inner)
                .expect("machines are installed before sharing a manager")
                .machines = Some(machines);
            self
        }
    }

    impl ConnectedRoot {
        /// Once no connection to the root stands for a call to join: the one pooled
        /// has failed, as one whose worker went away does once its end reads that.
        pub(crate) async fn until_lost(&self) {
            let standing = || {
                let pool = self.manager.pool();
                (pool.get(&Revisions::new())).is_some_and(|slot| !slot.failed())
            };
            bounded(async {
                while standing() {
                    tokio::task::yield_now().await;
                }
            })
            .await;
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct RecordedRequest {
        target: String,
        route: Vec<String>,
        has_origin: bool,
    }

    /// The transport failure `error` tells, if it tells one.
    pub(crate) fn transport_failure(
        error: &RemoteError,
    ) -> Option<&skyhook_worker::origin::error::TransportError> {
        match &error.fault {
            RemoteFault::Unreached { fault, .. } => match &**fault {
                crate::remote::error::Unreached::Transport(error) => Some(error),
                _ => None,
            },
            _ => None,
        }
    }

    /// What a fake worker answers call `id`: a workspace's segments joined, the agent
    /// it offers as a root, each path `resolving` to the workspace, and no other
    /// operation.
    fn answer(id: CallId, op: &Op, resolving: bool) -> Option<WorkerFrame> {
        let outcome = match op {
            Op::Workspace(workspace) => {
                let joined: std::path::PathBuf =
                    workspace.segments.iter().map(TargetPath::as_str).collect();
                let joined = TargetPath::new(joined.to_string_lossy());
                skyhook_worker::op::Workspace::outcome(Ok(joined)).into()
            }
            Op::Agent(_) => {
                let agent = [("SSH_AUTH_SOCK".into(), ShimFactory::AGENT.into())];
                skyhook_root::Outcome::Agent(Ok(agent.into()))
            }
            Op::Resolve(resolve) if resolving => {
                use skyhook_base::path::ResolvedPath;
                use skyhook_base::path::{Resolution, Resolved};
                let resolved = resolve.paths.iter().map(|_| Resolved {
                    spelled: resolve.workspace.clone(),
                    resolution: Ok(Resolution::Resolved(ResolvedPath {
                        path: resolve.workspace.clone(),
                        components: vec!["build".into()],
                        directory: true,
                        outside: false,
                    })),
                });
                skyhook_worker::op::Resolve::outcome(Ok(resolved.collect())).into()
            }
            _ => return None,
        };
        Some(WorkerFrame::Done { id, outcome })
    }

    /// How a fake worker opens a connection: its preamble and `version` written to
    /// `sent`, then the version its client answers with, read from `received`.
    pub(crate) async fn exchange_versions(
        received: &mut (impl AsyncRead + Unpin),
        sent: &mut (impl AsyncWrite + Unpin),
        version: u32,
    ) -> std::io::Result<u32> {
        sent.write_all(PREAMBLE).await?;
        sent.write_u32(version).await?;
        received.read_u32().await
    }

    /// Counts transport-owner drops, aborting any fake shim task it owns.
    struct DropCounter(Arc<AtomicUsize>, Option<tokio::task::JoinHandle<()>>);

    impl Drop for DropCounter {
        fn drop(&mut self) {
            if let Some(shim) = &self.1 {
                shim.abort();
            }
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Starts fake shims, recording each request; a shim holds its handshake until
    /// `ready` has a permit, then answers no call but those a fake worker
    /// [answers](answer), only the connection's end, which it records. While
    /// `invalid`, transports never answer the handshake.
    pub(crate) struct ShimFactory {
        pub starts: AtomicUsize,
        handshakes: Arc<Semaphore>,
        calls: Arc<Semaphore>,
        /// The operations called and left unanswered, oldest first.
        unanswered: Arc<std::sync::Mutex<Vec<Op>>>,
        pub ready: Arc<Semaphore>,
        dropped: Arc<AtomicUsize>,
        invalid: AtomicBool,
        /// Whether its workers resolve the paths they are asked to.
        resolving: bool,
        requests: std::sync::Mutex<Vec<RecordedRequest>>,
        origins: std::sync::Mutex<Vec<std::sync::Weak<PooledConnection>>>,
        /// The targets whose connections were ended, in that order.
        ended: Arc<tokio::sync::watch::Sender<Vec<String>>>,
        /// The machines it was asked to connect, in that order.
        machines: std::sync::Mutex<Vec<crate::remote::MachineRequest>>,
    }

    impl ShimFactory {
        /// The socket of the agent a shim offers the processes of a root it serves.
        pub const AGENT: &str = "/root/agent.sock";

        /// Shims whose handshake waits for `ready`.
        pub fn new() -> Arc<Self> {
            Self::with_ready(0)
        }

        /// Shims that answer their handshake at once.
        pub fn answering() -> Arc<Self> {
            Self::with_ready(Semaphore::MAX_PERMITS)
        }

        /// [`answering`](Self::answering) shims whose workers resolve paths too.
        fn resolving() -> Arc<Self> {
            let mut shims = Self::answering();
            Arc::get_mut(&mut shims).unwrap().resolving = true;
            shims
        }

        fn with_ready(permits: usize) -> Arc<Self> {
            Arc::new(Self {
                resolving: false,
                starts: AtomicUsize::new(0),
                handshakes: Arc::new(Semaphore::new(0)),
                calls: Arc::new(Semaphore::new(0)),
                unanswered: Default::default(),
                ready: Arc::new(Semaphore::new(permits)),
                dropped: Arc::new(AtomicUsize::new(0)),
                invalid: AtomicBool::new(false),
                requests: Default::default(),
                origins: Default::default(),
                ended: Arc::new(tokio::sync::watch::Sender::new(Vec::new())),
                machines: Default::default(),
            })
        }

        /// Once a shim holds a handshake its client began.
        pub async fn wait_for_handshake(&self) {
            bounded(self.handshakes.acquire()).await.unwrap().forget();
        }

        /// Once a shim was called for an operation it leaves unanswered: the oldest
        /// such operation not yet waited for.
        pub async fn wait_for_call(&self) -> Op {
            bounded(self.calls.acquire()).await.unwrap().forget();
            self.unanswered.lock().unwrap().remove(0)
        }

        /// (transports started, transport owners dropped)
        pub fn counts(&self) -> (usize, usize) {
            let starts = self.starts.load(Ordering::SeqCst);
            (starts, self.dropped.load(Ordering::SeqCst))
        }

        /// The stream of a fake shim started at `target`, speaking `version`.
        fn start(&self, target: String, version: u32) -> BoxFuture<'_, Transport> {
            Box::pin(async move {
                self.starts.fetch_add(1, Ordering::SeqCst);
                if self.invalid.load(Ordering::SeqCst) {
                    return Transport {
                        input: Box::new(tokio::io::sink()),
                        output: Box::new(tokio::io::empty()),
                        owner: Box::new(DropCounter(self.dropped.clone(), None)),
                    };
                }
                let (handshakes, ready, calls, unanswered) = (
                    self.handshakes.clone(),
                    self.ready.clone(),
                    self.calls.clone(),
                    self.unanswered.clone(),
                );
                let (ended, resolving) = (self.ended.clone(), self.resolving);
                let (client, shim) = tokio::io::duplex(4096);
                let shim = tokio::spawn(async move {
                    let (mut frames, mut shim) = tokio::io::split(shim);
                    let answered = exchange_versions(&mut frames, &mut shim, version).await;
                    if answered.ok() != Some(version) {
                        return;
                    }
                    let mut frames = FrameReader::new(frames, Calls::Peer);
                    handshakes.add_permits(1);
                    ready.acquire().await.unwrap().forget();
                    if write_frame(&mut shim, &WorkerFrame::Ready(facts()))
                        .await
                        .is_ok()
                    {
                        while let Ok(Some(frame)) = frames.next::<ClientFrame>().await {
                            match frame {
                                ClientFrame::Call { id, op, .. } => {
                                    match answer(id, &op, resolving) {
                                        Some(answer) => {
                                            let _ = write_frame(&mut shim, &answer).await;
                                        }
                                        None => {
                                            unanswered.lock().unwrap().push(*op);
                                            calls.add_permits(1);
                                        }
                                    }
                                }
                                ClientFrame::End => {
                                    ended.send_modify(|ended| ended.push(target));
                                    let _ = write_frame(&mut shim, &WorkerFrame::Ended).await;
                                    return;
                                }
                                _ => {}
                            }
                        }
                    }
                });
                let (output, input) = tokio::io::split(client);
                Transport {
                    input: Box::new(input),
                    output: Box::new(output),
                    owner: Box::new(DropCounter(self.dropped.clone(), Some(shim))),
                }
            })
        }
    }

    impl ConnectionFactory for ShimFactory {
        fn connect(
            &self,
            request: ConnectionRequest,
        ) -> BoxFuture<'_, Result<Transport, crate::remote::Unnamed>> {
            if let Some(origin) = &request.origin {
                self.origins.lock().unwrap().push(Arc::downgrade(origin));
            }
            let target = request.route.destination.name.to_string();
            self.requests.lock().unwrap().push(RecordedRequest {
                target: target.clone(),
                route: (request.route.jumps.iter().map(|jump| &jump.name))
                    .chain([&request.route.destination.name])
                    .map(ToString::to_string)
                    .collect(),
                has_origin: request.origin.is_some(),
            });
            Box::pin(async move { Ok(self.start(target, VERSION).await) })
        }
    }

    /// A fake shim serves the session's root too, ended as `root`.
    impl RootConnector for ShimFactory {
        fn connect(&self, _: Caller) -> BoxFuture<'_, Result<Lent, ConnectorError>> {
            Box::pin(async move {
                Ok(self
                    .start("root".into(), skyhook_root::VERSION)
                    .await
                    .into())
            })
        }
    }

    /// A fake shim serves the machines a host links too, ended as their targets, and
    /// the host gives a session none as targets.
    impl MachineHost for ShimFactory {
        fn machines(&self) -> BoxFuture<'_, Result<Machines, ConnectorError>> {
            Box::pin(async { Ok(Machines::default()) })
        }

        fn connect(&self, request: MachineRequest) -> BoxFuture<'_, Result<Lent, ConnectorError>> {
            let target = request.target.to_string();
            self.machines.lock().unwrap().push(request);
            Box::pin(async move { Ok(self.start(target, skyhook_root::VERSION).await.into()) })
        }
    }

    /// What this process's own worker, serving connections as a shim would, was
    /// called for.
    #[derive(Default)]
    pub(crate) struct Served {
        /// The operation each call named.
        operations: std::sync::Mutex<Vec<String>>,
        reads: HeldReads,
        /// The calls given to a worker, each once it passes.
        pub(crate) calls: Gate,
        pub(crate) answers: Gate,
        pub(crate) input_end: Gate,
        /// Lose only the client's writes, letting the worker finish sending.
        pub(crate) half_close: tokio::sync::Notify,
    }

    /// What a test holds until it lets each through: from when `holding` is set, each that
    /// comes waits for a permit, telling of itself as it begins to.
    pub(crate) struct Gate {
        pub(crate) holding: AtomicBool,
        pub(crate) entered: tokio::sync::Notify,
        pub(crate) permits: tokio::sync::Semaphore,
    }

    impl Default for Gate {
        fn default() -> Self {
            Self {
                holding: AtomicBool::new(false),
                entered: tokio::sync::Notify::new(),
                permits: tokio::sync::Semaphore::new(0),
            }
        }
    }

    impl Gate {
        /// Pass, once let through while holding.
        pub(crate) async fn pass(&self) {
            if self.holding.load(Ordering::SeqCst) {
                self.held().await;
            }
        }

        /// Pass once let through.
        async fn held(&self) {
            self.entered.notify_one();
            self.permits.acquire().await.unwrap().forget();
        }
    }

    /// Reads a worker is never given, once they are held, and what became of them; and
    /// writes alike.
    struct HeldReads {
        holding: AtomicBool,
        held: Semaphore,
        cancelled: tokio::sync::Notify,
        holding_writes: AtomicBool,
        held_write: tokio::sync::Notify,
    }

    impl Default for HeldReads {
        fn default() -> Self {
            Self {
                holding: AtomicBool::new(false),
                held: Semaphore::new(0),
                cancelled: Default::default(),
                holding_writes: AtomicBool::new(false),
                held_write: Default::default(),
            }
        }
    }

    /// Serves each connection with this process's own worker, as a shim would, in its
    /// target's workspace, keeping its spills in the directory it was given, if any.
    #[derive(Default)]
    pub(crate) struct ServingFactory(Arc<Served>, Option<std::path::PathBuf>);

    impl ServingFactory {
        pub(crate) fn spilling_in(spills: &std::path::Path) -> Self {
            Self(Arc::default(), Some(spills.to_owned()))
        }
    }

    impl std::ops::Deref for ServingFactory {
        type Target = Served;

        fn deref(&self) -> &Served {
            &self.0
        }
    }

    impl ConnectionFactory for ServingFactory {
        fn connect(
            &self,
            request: ConnectionRequest,
        ) -> BoxFuture<'_, Result<Transport, crate::remote::Unnamed>> {
            let settings = skyhook_worker::target::Settings {
                authorization_root: request.route.destination.workspace.clone().into(),
            };
            let spills = self.1.clone();
            let local = |local: skyhook_worker::local::Local| local.spilling_in(spills);
            let (transport, _) =
                (self.0).connect::<skyhook_worker::protocol::Operations>(settings, local);
            Box::pin(async move { Ok(transport) })
        }
    }

    /// Serves a session's root with this process's own worker, in `directory`, given a
    /// configuration file of which it keeps `file`, and with `cache` as its user's cache
    /// directory and `spills` as its spill directory if it has them: each connection a
    /// host's connector would hand over, counted, unless it is failing.
    pub(crate) struct ServingConnector {
        daemon: Option<Arc<Daemon>>,
        directory: String,
        file: skyhook_config::file::RootFile,
        cache: Option<std::path::PathBuf>,
        spills: Option<std::path::PathBuf>,
        served: Arc<Served>,
        connects: AtomicUsize,
        failing: AtomicBool,
        /// What serves the latest connection.
        serving: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    }

    struct Daemon {
        scripts: skyhook_root::script::Scripts,
        leases: Mutex<skyhook_base::job::ScriptLeases>,
        process: AtomicUsize,
    }

    struct Lease(Arc<Daemon>, u64);

    impl Drop for Lease {
        fn drop(&mut self) {
            let mut leases = self.0.leases.lock().unwrap();
            leases.through.number += 1;
            leases.sessions.remove(&self.1);
            self.0.scripts.reconcile(leases.clone());
        }
    }

    impl std::ops::Deref for ServingConnector {
        type Target = Served;

        fn deref(&self) -> &Served {
            &self.served
        }
    }

    impl ServingConnector {
        pub(crate) fn serving(directory: &std::path::Path) -> Arc<Self> {
            Self::configured(directory, Default::default(), None)
        }

        /// [`serving`](Self::serving), keeping the root's spills in `spills`.
        pub(crate) fn spilling(directory: &std::path::Path, spills: &std::path::Path) -> Arc<Self> {
            let mut connector = Self::configured(directory, Default::default(), None);
            Arc::get_mut(&mut connector).unwrap().spills = Some(spills.to_owned());
            connector
        }

        pub(crate) fn daemon(directory: &std::path::Path, spills: &std::path::Path) -> Arc<Self> {
            let mut connector = Self::spilling(directory, spills);
            let through = skyhook_base::job::ScriptId {
                server: [0; 16],
                number: 0,
            };
            let leases = skyhook_base::job::ScriptLeases {
                through,
                sessions: HashMap::new(),
            };
            let scripts = skyhook_root::script::Scripts::default();
            scripts.reconcile(leases.clone());
            Arc::get_mut(&mut connector).unwrap().daemon = Some(Arc::new(Daemon {
                scripts,
                leases: Mutex::new(leases),
                process: AtomicUsize::new(1),
            }));
            connector
        }

        pub(crate) fn restart(&self) {
            self.daemon
                .as_ref()
                .unwrap()
                .process
                .fetch_add(1, Ordering::SeqCst);
            self.cut();
        }

        pub(crate) fn configured(
            directory: &std::path::Path,
            file: skyhook_config::file::RootFile,
            cache: Option<std::path::PathBuf>,
        ) -> Arc<Self> {
            Arc::new(Self {
                daemon: None,
                directory: crate::tests::text(directory).into(),
                file,
                cache,
                spills: None,
                served: Arc::default(),
                connects: AtomicUsize::new(0),
                failing: AtomicBool::new(false),
                serving: Default::default(),
            })
        }

        /// How many connections were asked for.
        pub(crate) fn connects(&self) -> usize {
            self.connects.load(Ordering::SeqCst)
        }

        /// Fail every connection asked for from now on, or no longer.
        pub(crate) fn fail(&self, failing: bool) {
            self.failing.store(failing, Ordering::SeqCst);
        }

        /// Stop serving the latest connection, as a worker that went away does.
        pub(crate) fn cut(&self) {
            let serving = self.serving.lock().unwrap().take();
            serving.expect("a connection to cut").abort();
        }
    }

    impl RootConnector for ServingConnector {
        fn script(&self, session: &str) -> Option<crate::remote::ScriptLease> {
            let daemon = self.daemon.as_ref()?;
            let mut leases = daemon.leases.lock().unwrap();
            leases.through.number += 1;
            let id = leases.through;
            leases.sessions.insert(id.number, session.to_owned());
            Some(crate::remote::ScriptLease {
                id,
                owner: Box::new(Lease(daemon.clone(), id.number)),
            })
        }

        fn connect(&self, _: Caller) -> BoxFuture<'_, Result<Lent, ConnectorError>> {
            Box::pin(async move {
                self.connects.fetch_add(1, Ordering::SeqCst);
                if self.failing.load(Ordering::SeqCst) {
                    return Err(Said("the root's machine is not connected".into()).into());
                }
                let settings = skyhook_worker::target::Settings {
                    authorization_root: self.directory.clone(),
                };
                let (file, cache) = (self.file.clone(), self.cache.clone());
                let daemon = self
                    .daemon
                    .as_ref()
                    .map(|daemon| [daemon.process.load(Ordering::SeqCst) as u8; 16]);
                let scripts = self.daemon.as_ref().map(|daemon| daemon.scripts.clone());
                let spills = self.spills.clone();
                let root = |local: skyhook_worker::local::Local| {
                    let local = local.caching_in(cache).spilling_in(spills);
                    let root = skyhook_root::Root::configured(local, file);
                    match scripts {
                        None => root,
                        Some(scripts) => root.with_scripts(scripts),
                    }
                };
                let (transport, serving) =
                    (self.served).connect::<skyhook_root::Operations>(settings, root);
                *self.serving.lock().unwrap() = Some(serving);
                Ok(Lent {
                    daemon,
                    ..transport.into()
                })
            })
        }
    }

    impl Served {
        /// The operations called since last asked, each as its wire variant names it.
        pub(crate) fn served(&self) -> Vec<String> {
            std::mem::take(&mut *self.operations.lock().unwrap())
        }

        /// Leave file reads unanswered, but still serve directory listings.
        pub(crate) fn hold_reads(&self) {
            self.reads.holding.store(true, Ordering::SeqCst);
        }

        /// Once a read was left unanswered.
        pub(crate) async fn read_held(&self) {
            bounded(self.reads.held.acquire()).await.unwrap().forget();
        }

        /// Leave the writes called from now on unanswered.
        pub(crate) fn hold_writes(&self) {
            self.reads.holding_writes.store(true, Ordering::SeqCst);
        }

        /// Once a write was left unanswered, the worker never given it.
        pub(crate) async fn write_held(&self) {
            bounded(self.reads.held_write.notified()).await;
        }

        /// Once a call was cancelled while reads are held.
        pub(crate) async fn call_cancelled(&self) {
            bounded(self.reads.cancelled.notified()).await;
        }

        /// A connection to a worker serving `S` under `settings` on the machine `machine`
        /// makes, which ends once its transport is dropped, and what serves it.
        fn connect<S: Set>(
            self: &Arc<Self>,
            settings: skyhook_worker::target::Settings,
            machine: impl FnOnce(skyhook_worker::local::Local) -> S::Machine + Send + 'static,
        ) -> (Transport, tokio::task::AbortHandle) {
            let (client, tapped) = tokio::io::duplex(64 * 1024);
            let (mut sent, mut answers) = tokio::io::split(tapped);
            let (mut forwarded, shim_input) = tokio_util::io::simplex::new(64 * 1024);
            let (shim_output, mut answered) = tokio_util::io::simplex::new(64 * 1024);
            let served = self.clone();
            let serving = tokio::spawn(async move {
                let serve = skyhook_worker::protocol::serve::serve::<S>(
                    shim_input,
                    shim_output,
                    settings,
                    machine,
                );
                let tap = async {
                    // The client's version precedes its frames.
                    let Ok(version) = sent.read_u32().await else {
                        return;
                    };
                    if forwarded.write_u32(version).await.is_err() {
                        return;
                    }
                    let (forwarding, writer) = Outbox::new();
                    let _writing = writer.spawn(forwarded);
                    let mut sent = FrameReader::new(sent, Calls::Peer);
                    while let Ok(Some(frame)) = sent.next::<ClientFrame>().await {
                        if matches!(frame, ClientFrame::InputEnd { .. }) {
                            served.input_end.pass().await;
                        }
                        let called = match &frame {
                            ClientFrame::Call {
                                op,
                                contained: None,
                                ..
                            } => Some(("", op)),
                            ClientFrame::Call { op, .. } => Some(("Contained", op)),
                            _ => None,
                        };
                        // A call's workspace resolves once for the connection.
                        if let Some((prefix, op)) = called
                            && !matches!(**op, Op::Workspace(_))
                            && let Ok(serde_json::Value::Object(op)) = serde_json::to_value(op)
                        {
                            let named = op.keys().map(|name| format!("{prefix}{name}"));
                            served.operations.lock().unwrap().extend(named);
                        }
                        let reads = &served.reads;
                        if let ClientFrame::Call { op, .. } = &frame
                            && matches!(**op, Op::Write(_))
                            && reads.holding_writes.load(Ordering::SeqCst)
                        {
                            reads.held_write.notify_one();
                            continue;
                        }
                        match (&frame, reads.holding.load(Ordering::SeqCst)) {
                            (ClientFrame::Call { op, .. }, true)
                                if let Op::Read(read) = &**op
                                    && !matches!(
                                        read.mode,
                                        skyhook_worker::op::ReadMode::Directory
                                    ) =>
                            {
                                reads.held.add_permits(1);
                                continue;
                            }
                            (ClientFrame::Cancel { .. }, true) => reads.cancelled.notify_one(),
                            _ => {}
                        }
                        // A held call waits apart, so the frames after it, its own among
                        // them, pass it: a held call takes no input.
                        let held = served.calls.holding.load(Ordering::SeqCst);
                        if held && matches!(frame, ClientFrame::Call { .. }) {
                            let (served, forwarding) = (served.clone(), forwarding.clone());
                            tokio::spawn(async move {
                                served.calls.held().await;
                                forwarding.send(frame);
                            });
                        } else {
                            forwarding.send(frame);
                        }
                    }
                };
                let sending = async {
                    tokio::select! {
                        () = served.half_close.notified() => {}
                        () = tap => {}
                    }
                };
                let answer = async {
                    let mut buffer = [0; 8192];
                    while let Ok(n @ 1..) = answered.read(&mut buffer).await {
                        served.answers.pass().await;
                        if answers.write_all(&buffer[..n]).await.is_err() {
                            return;
                        }
                    }
                };
                drop(tokio::join!(serve, sending, answer));
            });
            let abort = serving.abort_handle();
            let (output, input) = tokio::io::split(client);
            let transport = Transport {
                input: Box::new(input),
                output: Box::new(output),
                owner: Box::new(tokio_util::task::AbortOnDropHandle::new(serving)),
            };
            (transport, abort)
        }
    }

    /// A manager over `runtime`'s jobs whose connections `factory` makes, its root at
    /// `root`, which reaches machines as `machines` says.
    fn over(
        runtime: &crate::tests::TestRuntime,
        factory: Arc<dyn ConnectionFactory>,
        root: RootOrigin,
        machines: Option<Arc<dyn MachineHost>>,
    ) -> RemoteManager {
        RemoteManager {
            inner: Arc::new(RemoteInner {
                factory,
                root,
                machines,
                shutdown: CancellationToken::new(),
                tasks: TaskTracker::new(),
                pool: Mutex::default(),
                jobs: runtime.jobs.clone(),
            }),
        }
    }

    /// [`over`], rooted in this process and reaching no machine.
    fn manager(
        runtime: &crate::tests::TestRuntime,
        factory: Arc<dyn ConnectionFactory>,
    ) -> RemoteManager {
        over(runtime, factory, RootOrigin::Process, None)
    }

    /// The job a test's calls are for.
    fn job() -> JobId {
        JobId::new(1).unwrap()
    }

    /// The route to the last of `targets`.
    fn route(targets: Vec<TargetDefinition>) -> Reach {
        let name = targets.last().unwrap().name.clone();
        let registry = crate::target::TargetRegistry::from_definitions(targets).unwrap();
        registry.route(&name).unwrap().into()
    }

    fn admitted(_: &[(TargetName, u64)]) -> Result<(), RemoteError> {
        Ok(())
    }

    fn berlin() -> skyhook_worker::target::TimeZone {
        skyhook_worker::target::TimeZone {
            name: Some("Europe/Berlin".into()),
            offset: 3600,
        }
    }

    /// What a fake shim reports: a Linux machine in Berlin.
    pub(crate) fn facts() -> skyhook_worker::target::Facts {
        let path = skyhook_base::path::TargetPath::new("/build");
        skyhook_worker::target::Facts {
            platform: skyhook_base::host::Platform::current(),
            zone: berlin(),
            authorization_root: path,
            cache: None,
        }
    }

    fn build_route() -> Reach {
        route(vec![crate::target::tests::definition(
            "build", "/build", None,
        )])
    }

    /// A connection whose transport fails under a call leaves the pool, and the
    /// call ends with that failure, naming the target; a call dropped before its end
    /// is cancelled.
    #[tokio::test]
    async fn failed_connections_leave_the_pool_and_dropped_calls_cancel() {
        use skyhook_worker::origin::{
            error::{SshError, TransportError},
            transport::ReportingReader,
        };
        struct ControlledFactory(std::sync::Mutex<Option<Transport>>);
        impl ConnectionFactory for ControlledFactory {
            fn connect(
                &self,
                _: ConnectionRequest,
            ) -> BoxFuture<'_, Result<Transport, crate::remote::Unnamed>> {
                let transport = self.0.lock().unwrap().take().unwrap();
                Box::pin(async { Ok(transport) })
            }
        }

        let (client, shim) = tokio::io::duplex(4096);
        let (mut frames, mut shim) = tokio::io::split(shim);
        let (output, input) = tokio::io::split(client);
        let (exit, exited) = tokio::sync::oneshot::channel::<Result<(), TransportError>>();
        let runtime = crate::tests::TestRuntime::new().await;
        let manager = manager(
            &runtime,
            Arc::new(ControlledFactory(std::sync::Mutex::new(Some(Transport {
                input: Box::new(input),
                output: Box::new(ReportingReader::new(output, exited)),
                owner: Box::new(()),
            })))),
        );
        let cancellation = CancellationToken::new();
        let connecting = manager.connection(
            build_route(),
            vec!["/build".into()],
            job(),
            &cancellation,
            &admitted,
        );
        let handshake = async {
            let answered = exchange_versions(&mut frames, &mut shim, VERSION).await;
            assert_eq!(answered.unwrap(), VERSION);
            let mut frames = FrameReader::new(frames, Calls::Peer);
            write_frame(&mut shim, &WorkerFrame::Ready(facts()))
                .await
                .unwrap();
            let Some(ClientFrame::Call { id, op, .. }) = frames.next().await.unwrap() else {
                panic!("expected the workspace's resolution");
            };
            write_frame(&mut shim, &answer(id, &op, false).unwrap())
                .await
                .unwrap();
            frames
        };
        let (prepared, mut frames) = bounded(async { tokio::join!(connecting, handshake) }).await;
        let prepared = prepared.unwrap();
        let resolve = || skyhook_worker::op::Resolve {
            workspace: skyhook_base::path::TargetPath::new("/build"),
            paths: Vec::new(),
        };
        let running = prepared.run(resolve()).unwrap();
        let call = frames.next::<ClientFrame>().await.unwrap();
        let Some(ClientFrame::Call { id, .. }) = call else {
            panic!("expected the call");
        };
        drop(running);
        let cancel = bounded(frames.next::<ClientFrame>()).await.unwrap();
        assert_matches!(cancel, Some(ClientFrame::Cancel { id: cancelled }) if cancelled == id);

        let running = prepared.run(resolve()).unwrap();
        let call = bounded(frames.next::<ClientFrame>()).await.unwrap();
        assert_matches!(call, Some(ClientFrame::Call { .. }));
        let status = skyhook_base::process::ExitStatus::Exited(255);
        let stderr = "Connection to build.example.com closed by remote host.".into();
        exit.send(Err(SshError::Exited { status, stderr }.into()))
            .unwrap();
        drop((frames, shim));
        let ended = bounded(running.end()).await.unwrap_err();
        let diagnostic = crate::tool::ToolError::from(ended).diagnostic();
        assert_eq!(
            diagnostic.context.request,
            skyhook_tools::diagnostic::RequestEffects::MayHaveExecuted
        );
        assert_eq!(
            diagnostic.render(skyhook_tools::diagnostic::TargetView::Named),
            "connect build failed: SSH exited with exit status: 255: Connection to \
             build.example.com closed by remote host.; request may have executed"
        );
        assert!(!manager.is_current(&prepared));
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn every_factory_uses_common_handshake_and_failed_slots_are_retryable() {
        let factory = ShimFactory::answering();
        factory.invalid.store(true, Ordering::SeqCst);
        let runtime = crate::tests::TestRuntime::new().await;
        let manager = manager(&runtime, factory.clone());
        let cancellation = CancellationToken::new();
        let connect = || {
            manager.connection(
                build_route(),
                vec!["/build".into()],
                job(),
                &cancellation,
                &admitted,
            )
        };
        let failed = connect().await.err().unwrap();
        let handshake = skyhook_worker::protocol::Violation::InvalidHandshake;
        assert_matches!(
            transport_failure(&failed),
            Some(skyhook_worker::origin::error::TransportError::Protocol(violation))
                if *violation == handshake
        );
        let error = crate::tool::ToolError::from(failed).diagnostic();
        assert_eq!(
            error.context.operation,
            skyhook_base::failure::Operation::Receive
        );
        assert_eq!(
            error.context.site,
            skyhook_tools::diagnostic::FailureSite::Host
        );
        assert_eq!(
            error.context.effects,
            skyhook_base::failure::Effects::NotStarted
        );
        assert_matches!(
            error.cause,
            skyhook_tools::diagnostic::Cause::Connection {
                fault: skyhook_tools::diagnostic::ConnectionFault::Protocol,
                ..
            }
        );
        assert_eq!(factory.counts(), (1, 1));
        assert!(manager.pool().is_empty());
        factory.invalid.store(false, Ordering::SeqCst);
        let first = connect().await.unwrap();
        let second = connect().await.unwrap();
        assert!(Arc::ptr_eq(&first.connection, &second.connection));
        // A connection keeps the facts its worker reported in its handshake.
        assert_eq!(first.facts(), &facts());
        assert_eq!(factory.requests.lock().unwrap().len(), 2);
        manager.shutdown().await;
    }

    /// A startup stops with the last caller awaiting it, so the next call starts
    /// afresh; while another waits it goes on, shared with those arriving later.
    #[tokio::test]
    async fn a_startup_stops_with_its_last_waiter_and_is_shared_until_then() {
        let factory = ShimFactory::new();
        let runtime = crate::tests::TestRuntime::new().await;
        let manager = manager(&runtime, factory.clone());
        let connect = |cancel| {
            manager.connection(
                build_route(),
                vec!["/build".into()],
                job(),
                cancel,
                &admitted,
            )
        };
        let (cancelled, survivor) = (CancellationToken::new(), CancellationToken::new());
        let mut alone = Box::pin(connect(&cancelled));
        assert!(futures_util::poll!(&mut alone).is_pending());
        factory.wait_for_handshake().await;
        cancelled.cancel();
        let stopped = |ended: Result<PreparedConnection, RemoteError>| {
            matches!(
                ended.err().map(|ended| ended.fault),
                Some(RemoteFault::Cancelled)
            )
        };
        assert!(stopped(alone.await));
        assert!(manager.pool().is_empty());
        bounded(async {
            while factory.counts() != (1, 1) {
                tokio::task::yield_now().await;
            }
        })
        .await;

        let cancelled = CancellationToken::new();
        let first = connect(&cancelled);
        let joined = connect(&survivor);
        tokio::pin!(first, joined);
        assert!(futures_util::poll!(&mut first).is_pending());
        factory.wait_for_handshake().await;
        assert!(futures_util::poll!(&mut joined).is_pending());
        cancelled.cancel();
        assert!(stopped(first.await));
        assert!(futures_util::poll!(&mut joined).is_pending());
        assert_eq!(factory.counts(), (2, 1));

        // A waiter arriving after the cancellation joins the same startup too.
        let second = connect(&survivor);
        tokio::pin!(second);
        assert!(futures_util::poll!(&mut second).is_pending());
        factory.ready.add_permits(1);
        bounded(joined).await.unwrap();
        let prepared = bounded(second).await.unwrap();
        assert_eq!(factory.counts(), (2, 1));
        drop(prepared);
        manager.shutdown().await;
        assert_eq!(factory.counts(), (2, 2));
    }

    #[tokio::test]
    async fn shutdown_drops_transport_during_shared_pending_handshake() {
        let factory = ShimFactory::new();
        let runtime = crate::tests::TestRuntime::new().await;
        let manager = manager(&runtime, factory.clone());
        let connect = |cancel| {
            manager.connection(
                build_route(),
                vec!["/build".into()],
                job(),
                cancel,
                &admitted,
            )
        };
        let cancellation = CancellationToken::new();
        let first = connect(&cancellation);
        let second = connect(&cancellation);
        tokio::pin!(first, second);
        assert!(futures_util::poll!(&mut first).is_pending());
        factory.wait_for_handshake().await;
        assert!(futures_util::poll!(&mut second).is_pending());
        assert_eq!(factory.counts(), (1, 0));

        manager.shutdown().await;
        let (first, second) = bounded(async { tokio::join!(first, second) }).await;
        for ended in [first, second] {
            let fault = ended.err().map(|ended| ended.fault);
            assert_matches!(fault, Some(RemoteFault::Cancelled));
        }
        assert_eq!(factory.counts(), (1, 1));
        assert!(manager.pool().is_empty());
    }

    /// Calls in two workspaces along one route share its one connection, each
    /// prepared for its own workspace as the worker resolved it, resolved once.
    #[tokio::test]
    async fn two_workspaces_share_one_connection() {
        let factory = ShimFactory::answering();
        let runtime = crate::tests::TestRuntime::new().await;
        let manager = manager(&runtime, factory.clone());
        let cancellation = CancellationToken::new();
        let prepare = |workspace: &str| {
            let workspace = vec!["/build".into(), workspace.into()];
            manager.connection(build_route(), workspace, job(), &cancellation, &admitted)
        };
        let (first, second) = tokio::join!(prepare("one"), prepare("/two"));
        let (first, second) = (first.unwrap(), second.unwrap());
        assert!(Arc::ptr_eq(&first.connection, &second.connection));
        assert_eq!(first.workspace(), &TargetPath::new("/build/one"));
        assert_eq!(second.workspace(), &TargetPath::new("/two"));
        let again = prepare("one").await.unwrap();
        assert_eq!(again.workspace(), first.workspace());
        assert_eq!(factory.counts(), (1, 0));
        drop((first, second, again));
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn factory_receives_only_route_after_its_origin() {
        let factory = ShimFactory::answering();
        let runtime = crate::tests::TestRuntime::new().await;
        let manager = manager(&runtime, factory.clone());
        let origin = crate::target::tests::definition("origin", "/origin", None);
        let mut via = crate::target::tests::definition("via", "/via", None);
        crate::target::tests::remote_mut(&mut via).origin =
            skyhook_config::target::Origin::Target("origin".parse().unwrap());
        // The jump belongs to the SSH process the destination's origin starts.
        let mut destination = crate::target::tests::definition("build", "/build", Some("via"));
        crate::target::tests::remote_mut(&mut destination).origin =
            skyhook_config::target::Origin::Target("origin".parse().unwrap());
        // Origins nest: deep's WinRM client runs on build's shim, which SSH reached.
        let mut deep = crate::target::tests::winrm("deep", Some("build"));
        deep.os = skyhook_base::host::Platform::current().os;
        let route = route(vec![origin, via, destination, deep]);
        let cancellation = CancellationToken::new();
        let prepared = manager.connection(
            route,
            vec!["/override".into()],
            job(),
            &cancellation,
            &admitted,
        );
        let prepared = prepared.await.unwrap();
        assert_eq!(prepared.workspace(), &TargetPath::new("/override"));
        let expected = [
            ("origin", vec!["origin"], false),
            ("build", vec!["via", "build"], true),
            ("deep", vec!["deep"], true),
        ]
        .map(|(target, route, has_origin)| RecordedRequest {
            target: target.into(),
            route: route.into_iter().map(String::from).collect(),
            has_origin,
        });
        assert_eq!(*factory.requests.lock().unwrap(), expected);
        let origin = factory.origins.lock().unwrap()[0].clone();
        let mut redefined = crate::target::tests::definition("origin", "/origin", None);
        redefined.revision = 2;
        manager.invalidate(|reached| !reached.contains(&(redefined.name.clone(), 1)));
        assert!(
            origin.upgrade().is_some(),
            "child stream must retain its origin"
        );
        // Still held, each connection ends before the origin whose shim carries it.
        manager.shutdown().await;
        assert_eq!(*factory.ended.borrow(), ["deep", "build", "origin"]);
        assert!(
            origin.upgrade().is_none(),
            "shutdown must release transport owners"
        );
    }

    /// Where a connector reaches the session's root, a target naming no origin is
    /// started by the root's worker: its connection is asked for with the root's as
    /// its origin, and ends before the root's does.
    #[tokio::test]
    async fn a_target_naming_no_origin_starts_from_a_connected_root() {
        let shims = ShimFactory::answering();
        let runtime = crate::tests::TestRuntime::new().await;
        let manager = over(
            &runtime,
            shims.clone(),
            RootOrigin::Shim(shims.clone()),
            None,
        );
        let cancellation = CancellationToken::new();
        let workspace = vec!["/build".into()];
        let prepared =
            manager.connection(build_route(), workspace, job(), &cancellation, &admitted);
        let prepared = bounded(prepared).await.unwrap();
        let requested = RecordedRequest {
            target: "build".into(),
            route: vec!["build".into()],
            has_origin: true,
        };
        assert_eq!(*shims.requests.lock().unwrap(), [requested]);
        let carried = shims.origins.lock().unwrap()[0].upgrade().unwrap();
        assert!(carried.admitted().is_empty(), "the root is on no route");
        drop(carried);
        manager.shutdown().await;
        assert_eq!(*shims.ended.borrow(), ["build", "root"]);
        drop(prepared);
    }

    /// A connection to the root that failed with no call on it is replaced by the
    /// next call, whose connection its connector is asked for anew.
    #[tokio::test]
    async fn a_failed_root_connection_is_replaced_by_the_next_call() {
        let directory = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(directory.path()).unwrap();
        let connector = ServingConnector::serving(&directory);
        let (catalog, passwords, shutdown) = Default::default();
        let runtime = crate::tests::TestRuntime::new().await;
        let (manager, root) = RemoteManager::connected(
            catalog,
            passwords,
            shutdown,
            connector.clone(),
            None,
            runtime.jobs.clone(),
        );
        let cancellation = CancellationToken::new();
        let first = bounded(root.connection(&cancellation, Caller::Session))
            .await
            .unwrap();
        assert_eq!(first.workspace(), &crate::tests::text(&directory));
        connector.cut();
        bounded(async {
            while !first.connection.is_failed() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let second = bounded(root.connection(&cancellation, Caller::Session))
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&first.connection, &second.connection));
        assert_eq!(connector.connects(), 2);
        assert_eq!(root.facts().as_ref(), Some(second.facts()));
        drop((first, second));
        manager.shutdown().await;
    }

    /// A machine its host links is a target whose calls run on the stream the host gives
    /// for it, serving the target's workspace; a target whose origin it is starts from
    /// its worker and ends before it. The host's refusal fails the connection with its
    /// reason, naming the target.
    #[tokio::test]
    async fn a_machines_target_runs_on_the_stream_its_host_gives() {
        /// Refuses every machine.
        struct Refusing;
        impl MachineHost for Refusing {
            fn machines(&self) -> BoxFuture<'_, Result<Machines, ConnectorError>> {
                Box::pin(async { Ok(Machines::default()) })
            }

            fn connect(&self, _: MachineRequest) -> BoxFuture<'_, Result<Lent, ConnectorError>> {
                Box::pin(async { Err(Said("the machine `lab` is offline".into()).into()) })
            }
        }
        let shims = ShimFactory::answering();
        let runtime = crate::tests::TestRuntime::new().await;
        let manager = |machines| over(&runtime, shims.clone(), RootOrigin::Process, Some(machines));
        let lab = crate::target::tests::daemon("lab", 7);
        let mut build = crate::target::tests::definition("build", "/build", None);
        crate::target::tests::remote_mut(&mut build).origin =
            skyhook_config::target::Origin::Target("lab".parse().unwrap());
        let route = || route(vec![lab.clone(), build.clone()]);
        let (cancellation, workspace) = (CancellationToken::new(), || vec!["/build".into()]);
        let reaching = manager(shims.clone());
        let prepared = reaching.connection(route(), workspace(), job(), &cancellation, &admitted);
        let prepared = bounded(prepared).await.unwrap();
        let requested = RecordedRequest {
            target: "build".into(),
            route: vec!["build".into()],
            has_origin: true,
        };
        assert_eq!(*shims.requests.lock().unwrap(), [requested]);
        let asked = MachineRequest {
            machine: skyhook_base::machine::MachineId(7),
            workspace: ".".into(),
            target: "lab".parse().unwrap(),
        };
        assert_eq!(*shims.machines.lock().unwrap(), [asked]);
        drop(prepared);
        reaching.shutdown().await;
        assert_eq!(*shims.ended.borrow(), ["build", "lab"]);

        let refused = manager(Arc::new(Refusing));
        let failed = refused.connection(route(), workspace(), job(), &cancellation, &admitted);
        let failed = bounded(failed).await.err().unwrap();
        let diagnostic = crate::tool::ToolError::from(failed).to_string();
        let offline = "connect lab failed: the machine `lab` is offline";
        assert!(diagnostic.contains(offline), "{diagnostic}");
        refused.shutdown().await;
    }

    /// Lends one stream, to a root or a machine, which it takes back when told why;
    /// asked again it refuses.
    struct Lending {
        shims: Arc<ShimFactory>,
        closing: std::sync::Mutex<Option<tokio::sync::watch::Receiver<Option<Closing>>>>,
    }

    impl Lending {
        /// The lender, and what takes its stream back.
        fn new(
            shims: &Arc<ShimFactory>,
        ) -> (Arc<Self>, tokio::sync::watch::Sender<Option<Closing>>) {
            let (take, closing) = tokio::sync::watch::channel(None);
            let closing = std::sync::Mutex::new(Some(closing));
            let shims = shims.clone();
            (Arc::new(Self { shims, closing }), take)
        }

        fn lend(&self, name: &'static str) -> BoxFuture<'_, Result<Lent, ConnectorError>> {
            let closing = self.closing.lock().unwrap().take();
            Box::pin(async move {
                let closing = closing.ok_or(Said(format!("`{name}` was taken back")))?;
                let transport = self.shims.start(name.into(), skyhook_root::VERSION).await;
                Ok(Lent {
                    transport,
                    closing,
                    daemon: None,
                })
            })
        }
    }

    impl RootConnector for Lending {
        fn connect(&self, _: Caller) -> BoxFuture<'_, Result<Lent, ConnectorError>> {
            self.lend("root")
        }
    }

    impl MachineHost for Lending {
        fn machines(&self) -> BoxFuture<'_, Result<Machines, ConnectorError>> {
            Box::pin(async { Ok(Machines::default()) })
        }

        fn connect(&self, _: MachineRequest) -> BoxFuture<'_, Result<Lent, ConnectorError>> {
            self.lend("lab")
        }
    }

    /// A machine its host takes back while a session's call runs on a target it starts:
    /// the call's job ends cancelled through the session's own jobs, nothing more starts
    /// there, and only once the target's connection has ended does the machine's, in
    /// order. So too when a redefinition of the target has since unpooled its connection,
    /// which runs on. The session lives on: its next call on the target connects afresh,
    /// which the host refuses with its reason. A machine its host only bars refuses the
    /// next call so, and the call running on what it carries runs on.
    #[tokio::test]
    async fn a_machine_taken_back_ends_the_calls_on_what_it_carries_and_then_itself() {
        use skyhook_display::job::JobState;
        for (redefining, barred) in [(false, false), (true, false), (false, true)] {
            let runtime = crate::tests::TestRuntime::new().await;
            let shims = ShimFactory::answering();
            let (routes, take) = Lending::new(&shims);
            let mut build = crate::target::tests::definition("build", "/build", None);
            crate::target::tests::remote_mut(&mut build).origin =
                skyhook_config::target::Origin::Target("lab".parse().unwrap());
            let mut redefined = build.clone();
            redefined.revision += 1;
            let policy = Arc::new(crate::tool::policy::AllowAll);
            let lab = crate::target::tests::daemon("lab", 7);
            let router = crate::target::TargetRouter::test(&runtime, [lab, build], policy).await;
            let router = router.with_connection_factory(shims.clone());
            let router = router.with_machines(routes);
            let mut builder = crate::tool::ToolRegistryBuilder::default();
            crate::tool::target_tools::exec(&mut builder).unwrap();
            let mut targets = skyhook_display::tool::policy::CapabilitySet::default();
            targets.insert(skyhook_display::tool::policy::Capability::Targets);
            let executor = runtime.routed_executor(builder, router.clone());
            let executor = executor.with_capabilities(targets);
            let run = || {
                let (executor, agent) = (executor.clone(), runtime.agent.clone());
                let command = serde_json::json!({"command": "sleep 60", "target": "build"});
                tokio::spawn(async move { executor.run_host(&agent, "exec", command).await })
            };
            let running = run();
            assert_matches!(shims.wait_for_call().await, Op::Exec(_));
            if redefining {
                let job = runtime.jobs.list(&runtime.agent).await.unwrap()[0].id;
                let subject = runtime.subject(job, CancellationToken::new());
                bounded(router.add(redefined, &subject)).await.unwrap();
            }
            let mut ended = shims.ended.subscribe();
            let taken = "connect lab failed: `lab` was taken back";
            if barred {
                let hidden = Said("`lab` is no target".into());
                take.send_replace(Some(Closing::Barred(hidden.into())));
                let jobs = runtime.jobs.list(&runtime.agent).await.unwrap();
                assert_eq!(jobs[0].state, JobState::Running);
                // Its last call ended, the stream ends, the target's before the machine's.
                runtime.jobs.cancel(jobs[0].id).await.unwrap();
                drop(bounded(running).await);
                let ended = bounded(ended.wait_for(|ended| ended.iter().any(|end| end == "lab")));
                assert_eq!(*ended.await.unwrap(), ["build", "lab"]);
                let refused = bounded(run()).await.unwrap().unwrap_err().to_string();
                assert!(refused.contains(taken), "{refused}");
                router.shutdown().await;
                continue;
            }
            take.send_replace(Some(Closing::Refused(
                Said("`lab` was revoked".into()).into(),
            )));
            let ended = bounded(ended.wait_for(|ended| ended.iter().any(|end| end == "lab")));
            assert_eq!(*ended.await.unwrap(), ["build", "lab"]);
            let cancelled = bounded(running).await.unwrap().unwrap_err().to_string();
            assert!(cancelled.contains("operation cancelled"), "{cancelled}");
            let jobs = runtime.jobs.list(&runtime.agent).await.unwrap();
            assert_eq!(jobs[0].state, JobState::Cancelled);
            let refused = bounded(run()).await.unwrap().unwrap_err().to_string();
            assert!(refused.contains(taken), "{refused}");
            router.shutdown().await;
        }
    }

    /// A machine its host takes back does not wait on a person: a call waiting for
    /// approval on a target it carries, holding that target's connection with nothing on
    /// the wire, is cancelled with the calls on it, as one on the machine itself is.
    #[tokio::test]
    async fn a_machine_taken_back_cancels_a_call_awaiting_approval_on_what_it_carries() {
        use crate::tool::policy::{Approval, Policy, PolicyDecision};
        use skyhook_display::tool::policy::{AuthorizationRequest, Capability};
        /// Allows every request but one to execute, which it asks of nobody, forever.
        struct Unanswered(tokio::sync::mpsc::UnboundedSender<()>);
        impl Policy for Unanswered {
            fn authorize(&self, request: AuthorizationRequest) -> Approval<'_> {
                let mut permissions = request.permissions.iter();
                if !permissions.any(|use_| use_.capability == Capability::Exec) {
                    return Approval::Decided(PolicyDecision::allow());
                }
                let _ = self.0.send(());
                Approval::Ask(Box::pin(std::future::pending()))
            }
        }
        for target in ["build", "lab"] {
            let runtime = crate::tests::TestRuntime::new().await;
            let shims = ShimFactory::resolving();
            let (routes, take) = Lending::new(&shims);
            let mut build = crate::target::tests::definition("build", "/build", None);
            crate::target::tests::remote_mut(&mut build).origin =
                skyhook_config::target::Origin::Target("lab".parse().unwrap());
            let (asking, mut asked) = tokio::sync::mpsc::unbounded_channel();
            let lab = crate::target::tests::daemon("lab", 7);
            let policy = Arc::new(Unanswered(asking));
            let router = crate::target::TargetRouter::test(&runtime, [lab, build], policy).await;
            let router = router.with_connection_factory(shims.clone());
            let router = router.with_machines(routes);
            let mut builder = crate::tool::ToolRegistryBuilder::default();
            crate::tool::target_tools::exec(&mut builder).unwrap();
            let granted = [Capability::Targets, Capability::Exec]
                .into_iter()
                .collect();
            let executor = runtime.routed_executor(builder, router.clone());
            let executor = executor.with_capabilities(granted);
            let (agent, arguments) = (
                runtime.agent.clone(),
                serde_json::json!({"command": "true", "target": target}),
            );
            let running =
                tokio::spawn(async move { executor.run_host(&agent, "exec", arguments).await });
            // Asked whether it may fly approved, and then, its paths resolved, for itself.
            for _ in 0..2 {
                bounded(asked.recv()).await.unwrap();
            }
            assert!(shims.unanswered.lock().unwrap().is_empty(), "{target}");
            let mut ended = shims.ended.subscribe();
            take.send_replace(Some(Closing::Refused(
                Said("`lab` was revoked".into()).into(),
            )));
            let lab = bounded(ended.wait_for(|ended| ended.iter().any(|end| end == "lab")));
            drop(lab.await.unwrap());
            let cancelled = bounded(running).await.unwrap().unwrap_err().to_string();
            assert!(cancelled.contains("cancelled"), "{target}: {cancelled}");
            router.shutdown().await;
        }
    }

    /// A root its host takes back starts nothing more: a call made on a connection to it
    /// once the host has said so is refused with the host's reason, as one that never
    /// started, whatever of the session has run since, while the call running there is
    /// left for the session's own shutdown to end. The next connection is asked of the
    /// host afresh.
    #[tokio::test]
    async fn a_root_taken_back_refuses_every_call_started_after() {
        let runtime = crate::tests::TestRuntime::new().await;
        let shims = ShimFactory::answering();
        let (connector, take) = Lending::new(&shims);
        let (catalog, passwords, shutdown) = Default::default();
        let jobs = runtime.jobs.clone();
        let (manager, root) =
            RemoteManager::connected(catalog, passwords, shutdown, connector, None, jobs);
        let cancellation = CancellationToken::new();
        let prepared = bounded(root.connection(&cancellation, Caller::Session))
            .await
            .unwrap();
        let running = prepared.run(resolve()).unwrap();
        assert_matches!(shims.wait_for_call().await, Op::Resolve(_));
        take.send_replace(Some(Closing::Refused(
            Said("the root was revoked".into()).into(),
        )));
        let refused = prepared.run(resolve()).err().unwrap();
        let refused = crate::tool::ToolError::from(refused);
        let effects = refused.diagnostic().context.effects;
        assert_eq!(effects, skyhook_base::failure::Effects::NotStarted);
        let refused = refused.to_string();
        let revoked = "connect root failed: the root was revoked";
        assert!(refused.contains(revoked), "{refused}");
        let afresh = bounded(root.connection(&cancellation, Caller::Session))
            .await
            .err()
            .unwrap();
        assert!(
            afresh.to_string().contains("`root` was taken back"),
            "{afresh}"
        );
        drop((running, prepared));
        manager.shutdown().await;
        assert_eq!(*shims.ended.borrow(), ["root"]);
    }

    /// The request of a call that resolves nothing, at the workspace `/build`.
    fn resolve() -> skyhook_worker::op::Resolve {
        skyhook_worker::op::Resolve {
            workspace: TargetPath::new("/build"),
            paths: Vec::new(),
        }
    }

    /// Fails every connection it is asked for as `failure` says.
    struct Failing(fn() -> crate::remote::Unnamed);

    impl ConnectionFactory for Failing {
        fn connect(
            &self,
            _: ConnectionRequest,
        ) -> BoxFuture<'_, Result<Transport, crate::remote::Unnamed>> {
            let failure = (self.0)();
            Box::pin(async move { Err(failure) })
        }
    }

    /// A connection's failure names the target it could not reach: the destination of
    /// the connection whose route, shim or transport failed, a jump on its route
    /// included, or the origin whose own connection failed first.
    #[tokio::test]
    async fn a_failure_to_connect_names_the_target_it_could_not_reach() {
        use skyhook_config::target::{Origin, Password, SshAuth};
        use skyhook_worker::origin::error::{SshError, TransportError, WinrmStreamError};
        let runtime = crate::tests::TestRuntime::new().await;
        let told = async |factory: Arc<dyn ConnectionFactory>, targets| {
            let manager = manager(&runtime, factory);
            let cancellation = CancellationToken::new();
            let workspace = vec!["/build".into()];
            let failed =
                manager.connection(route(targets), workspace, job(), &cancellation, &admitted);
            let failed = crate::tool::ToolError::from(bounded(failed).await.err().unwrap());
            failed
                .diagnostic()
                .render(skyhook_tools::diagnostic::TargetView::Named)
        };
        let definition = crate::target::tests::definition;
        let denied = || {
            let status = skyhook_base::process::ExitStatus::Exited(255);
            let stderr = "Permission denied (publickey).".into();
            SshError::Exited { status, stderr }.into()
        };
        let refused = || {
            let offered = vec!["Kerberos".into()];
            let error = skyhook_worker::origin::winrm::WinrmError::Refused { offered };
            let target = "win".into();
            TransportError::from(WinrmStreamError::Connection { target, error }).into()
        };
        let no_shims = || super::super::error::DeploymentError::NoShims.into();
        let mut db = definition("db", "/build", None);
        crate::target::tests::remote_mut(&mut db).origin =
            Origin::Target("bastion".parse().unwrap());
        let mut jumped = definition("bastion", "/build", None);
        crate::target::tests::ssh_mut(&mut jumped).auth = SshAuth::Password {
            password: Password::Configured,
        };
        let backend = Arc::new(Backend::new(
            EmbeddedShimCatalog::default(),
            ConfiguredPasswords::default(),
            Arc::default(),
        ));
        let denial = "SSH exited with exit status: 255: Permission denied (publickey).";
        let unset = "the configuration no longer gives a target on the route its password";
        let cases: [(Arc<dyn ConnectionFactory>, Vec<TargetDefinition>, String); 7] = [
            (
                Arc::new(Failing(denied)),
                vec![definition("build", "/build", None)],
                format!("connect build failed: {denial}"),
            ),
            (
                Arc::new(Failing(refused)),
                vec![crate::target::tests::winrm("win", None)],
                "connect win failed: target `win`: the WinRM listener refused the credentials; \
                 it offers Kerberos"
                    .into(),
            ),
            (
                Arc::new(Failing(no_shims)),
                vec![definition("build", "/build", None)],
                "connect build failed: no shims are embedded in this build, so remote targets \
                 are unavailable; operation did not start"
                    .into(),
            ),
            (
                Arc::new(Failing(denied)),
                vec![definition("bastion", "/build", None), db],
                format!("connect bastion failed: {denial}"),
            ),
            (
                Arc::new(Failing(denied)),
                vec![
                    definition("bastion", "/build", None),
                    definition("db", "/build", Some("bastion")),
                ],
                format!("connect db failed: {denial}"),
            ),
            (
                backend,
                vec![jumped, definition("db", "/build", Some("bastion"))],
                format!("connect db failed: {unset}; operation did not start"),
            ),
            (
                Arc::new(ServingFactory::default()),
                vec![definition("build", "/missing", None)],
                "connect build failed: authorization root /missing: not found; operation did \
                 not start"
                    .into(),
            ),
        ];
        for (factory, targets, expected) in cases {
            assert_eq!(told(factory, targets).await, expected);
        }
    }

    /// A root that refuses a viewer and holds a session until given a stream.
    pub(crate) struct Offline {
        pub(crate) waiting: AtomicUsize,
        pub(crate) refused: AtomicUsize,
        supply: Gate,
        shim: Arc<ShimFactory>,
    }

    impl Default for Offline {
        fn default() -> Self {
            Self {
                waiting: AtomicUsize::new(0),
                refused: AtomicUsize::new(0),
                supply: Gate::default(),
                shim: ShimFactory::new(),
            }
        }
    }

    impl RootConnector for Offline {
        fn connect(&self, caller: Caller) -> BoxFuture<'_, Result<Lent, ConnectorError>> {
            Box::pin(async move {
                match caller {
                    Caller::Session => {
                        self.waiting.fetch_add(1, Ordering::SeqCst);
                        self.supply.held().await;
                        RootConnector::connect(self.shim.as_ref(), caller).await
                    }
                    Caller::Viewer => {
                        self.refused.fetch_add(1, Ordering::SeqCst);
                        Err(Said("offline".into()).into())
                    }
                }
            })
        }
    }

    pub(in crate::remote) fn connected(
        runtime: &crate::tests::TestRuntime,
        connector: Arc<dyn RootConnector>,
    ) -> ConnectedRoot {
        let (catalog, passwords, shutdown) = Default::default();
        RemoteManager::connected(
            catalog,
            passwords,
            shutdown,
            connector,
            None,
            runtime.jobs.clone(),
        )
        .1
    }

    /// An immediate refusal is shared, but only the session waits afterwards.
    /// Viewers get the host's reason until it supplies a stream, then join its handshake.
    #[tokio::test]
    async fn only_the_session_waits_for_an_offline_root() {
        let runtime = crate::tests::TestRuntime::new().await;
        for session_first in [false, true] {
            let connector = Arc::new(Offline::default());
            let root = connected(&runtime, connector.clone());
            let cancel = CancellationToken::new();
            let mut session = Box::pin(root.connection(&cancel, Caller::Session));
            let viewer = || root.connection(&cancel, Caller::Viewer);
            let mut first = Box::pin(viewer());
            // Poll both before yielding to the startup task.
            if session_first {
                assert!(futures_util::poll!(&mut session).is_pending());
            }
            assert!(futures_util::poll!(&mut first).is_pending());
            if !session_first {
                assert!(futures_util::poll!(&mut session).is_pending());
            }
            let refused = bounded(first).await.err().unwrap();
            assert!(refused.to_string().contains("offline"));
            assert!(futures_util::poll!(&mut session).is_pending());
            bounded(connector.supply.entered.notified()).await;
            let again = bounded(viewer()).await.err().unwrap();
            assert_eq!(again.to_string(), refused.to_string());

            connector.supply.permits.add_permits(1);
            connector.shim.wait_for_handshake().await;
            let mut joined = Box::pin(viewer());
            assert!(futures_util::poll!(&mut joined).is_pending());
            connector.shim.ready.add_permits(1);
            let joined = bounded(joined).await.unwrap();
            let session = bounded(session).await.unwrap();
            assert!(Arc::ptr_eq(&joined.connection, &session.connection));
            assert_eq!(connector.refused.load(Ordering::SeqCst), 1);
            assert_eq!(connector.waiting.load(Ordering::SeqCst), 1);
            drop((joined, session));
            bounded(root.manager.shutdown()).await;
        }
    }

    /// Whichever caller starts the root, both share the stream and its handshake,
    /// including a failed handshake. Only a later call may start another connection.
    #[tokio::test]
    async fn viewers_and_session_share_one_root_startup() {
        let runtime = crate::tests::TestRuntime::new().await;
        for (first, second) in [
            (Caller::Session, Caller::Viewer),
            (Caller::Viewer, Caller::Session),
        ] {
            let factory = ShimFactory::new();
            let root = connected(&runtime, factory.clone());
            let cancel = CancellationToken::new();
            let call = |caller| root.connection(&cancel, caller);
            factory.invalid.store(true, Ordering::SeqCst);
            let failed = bounded(async { tokio::join!(biased; call(first), call(second)) }).await;
            assert!(failed.0.is_err() && failed.1.is_err());
            assert_eq!(factory.counts(), (1, 1));
            factory.invalid.store(false, Ordering::SeqCst);
            let mut started = Box::pin(call(first));
            assert!(futures_util::poll!(&mut started).is_pending());
            factory.wait_for_handshake().await;
            let mut joined = Box::pin(call(second));
            assert!(futures_util::poll!(&mut joined).is_pending());
            factory.ready.add_permits(1);
            let started = bounded(started).await.unwrap();
            for connection in [bounded(joined).await, bounded(call(first)).await] {
                assert!(Arc::ptr_eq(
                    &started.connection,
                    &connection.unwrap().connection
                ));
            }
            assert_eq!(factory.counts(), (2, 1));
            drop(started);
            bounded(root.manager.shutdown()).await;
        }
    }
}
