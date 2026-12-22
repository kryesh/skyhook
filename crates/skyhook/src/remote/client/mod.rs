//! The protocol client: operations run on a shim's machine, their events and
//! input flow-controlled per call, and the SSH and WinRM streams it relays as an origin.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use futures_util::future::{BoxFuture, FutureExt as _, WeakShared};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _},
    sync::{mpsc, oneshot},
};

use skyhook_root::{EventFrame, Outcome};

use skyhook_base::job::JobId;

use crate::{
    job::CancellationToken,
    remote::error::{Carrier, RemoteError, RemoteFault, Unnamed},
};
use skyhook_base::failure::{Operation, Subject};
use skyhook_base::path::Resolved;
use skyhook_base::path::TargetPath;
use skyhook_tools::diagnostic::{FailureSite, PartialContext, RequestEffects};
use skyhook_tools::target::ExecutionLocation;
use skyhook_worker::target::Facts;
use skyhook_worker::{
    op::{CHUNK_BYTES, Input, Open, Resolve, Running, Workspace},
    origin::{Leg, transport::Transport},
    protocol::{
        CallId, CallIds, Calls, Carried, FrameReader, Outbox, PREAMBLE, Violation, Wire,
        flow::{Credits, QUEUE},
    },
};

mod routing;
use routing::route_responses;

/// The operations a connection's frames can name. Every connection speaks the
/// root's frames: the root's set holds the worker's operations under the worker's own
/// names, so what a shim is sent and answers, which is only ever those, is the same
/// bytes in either.
type Carries = skyhook_root::Operations;
type ClientFrame = skyhook_worker::protocol::ClientFrame<Carries>;
type WorkerFrame = skyhook_worker::protocol::WorkerFrame<Carries>;

impl Carrier {
    /// The version of the wire its worker serves: a root's, which a machine's worker
    /// serves too, or a shim's.
    const fn version(&self) -> u32 {
        match self {
            Self::Connector(_) => skyhook_root::VERSION,
            Self::Transport(_) => skyhook_worker::protocol::VERSION,
        }
    }
}

pub(crate) struct PooledConnection {
    pub(super) daemon: Option<[u8; 16]>,
    /// What the worker reported about its machine as the connection opened.
    facts: Facts,
    /// The revision of each target on the route this connection was admitted at.
    admitted: skyhook_config::target::Revisions,
    /// Where the worker runs, at its root, which an origin's failures name.
    location: ExecutionLocation,
    /// What carries the connection, which a refused workspace names.
    carrier: Carrier,
    outbox: Outbox<ClientFrame>,
    ids: CallIds,
    state: Arc<Mutex<ConnectionState>>,
    shutdown: CancellationToken,
    taken: Taken,
}

/// Whether the host of the stream a connection runs on, its own or its origin's, has
/// taken it back, and what carries that stream, which the refusal names.
#[derive(Clone)]
pub(in crate::remote) struct Taken {
    told: tokio::sync::watch::Receiver<Option<super::Closing>>,
    carrier: Carrier,
}

impl Taken {
    fn new(told: tokio::sync::watch::Receiver<Option<super::Closing>>, carrier: Carrier) -> Self {
        Self { told, carrier }
    }

    fn refusal(&self) -> Option<RemoteError> {
        Some(match self.told.borrow().clone()? {
            super::Closing::Refused(error) | super::Closing::Barred(error) => {
                let carrier = self.carrier.clone();
                RemoteError::from(RemoteFault::Connector { carrier, error })
            }
            super::Closing::Lost => transport_error(
                self.carrier.target(),
                Violation::ClosedBeforeReply,
                Operation::Receive,
            ),
        })
    }
}

/// A call awaiting its events and end.
struct CallSlot {
    events: mpsc::Sender<EventFrame>,
    done: oneshot::Sender<Result<Outcome, RemoteError>>,
    /// Credits for the call's input, returned by the worker's `InputAck`s.
    input: Option<Credits>,
    /// Where a contained call's paths resolved, once they have.
    landing: Option<oneshot::Sender<Landed>>,
    job: Option<JobId>,
}

/// How a contained call's paths resolved where it runs: all inside the
/// authorization root, its operation performing on them, or not, the call held.
pub(crate) enum Landed {
    Performing(Vec<Resolved>),
    Held(Vec<Resolved>),
}

impl Landed {
    const fn resolved(&self) -> &Vec<Resolved> {
        match self {
            Self::Performing(resolved) | Self::Held(resolved) => resolved,
        }
    }
}

/// A contained call's operation: performing, or held where it runs until resumed.
/// Dropping it cancels the call.
pub(crate) enum Flown<O: Wire> {
    Performing(Running<O, RemoteError>),
    Held {
        running: Running<O, RemoteError>,
        connection: Arc<PooledConnection>,
        id: CallId,
    },
}

impl<O: Wire> Flown<O> {
    /// The operation's run, a held one resumed to perform on its paths' resolutions.
    pub(crate) fn running(self) -> Running<O, RemoteError> {
        match self {
            Self::Performing(running) => running,
            Self::Held {
                running,
                connection,
                id,
            } => {
                connection.sending(id, |outbox| outbox.send(ClientFrame::Resume { id }));
                running
            }
        }
    }
}

/// Never held across an await, so a call can register, and a dropped one cancel,
/// without a runtime.
#[derive(Default)]
struct ConnectionState {
    calls: HashMap<CallId, CallSlot>,
    /// The job of each hold on the connection: a call waiting with nothing on the wire,
    /// for a person's approval among others, uses it.
    held: Vec<JobId>,
    failure: Option<RemoteError>,
    /// How much longer than the end grace the worker may take to acknowledge the
    /// connection's end, given the legs it has relayed.
    ending: std::time::Duration,
    workspaces: HashMap<Vec<TargetPath>, WorkspaceState>,
}

/// Only the waiting calls own the resolution: dropping the last cancels the
/// request on the worker. The connection keeps the answer on success.
enum WorkspaceState {
    Resolving(WeakShared<BoxFuture<'static, Result<TargetPath, RemoteError>>>),
    Resolved(TargetPath),
}

/// A job's use of a connection, counted in its state for as long as this lives.
pub(in crate::remote) struct Hold {
    state: Arc<Mutex<ConnectionState>>,
    job: JobId,
}

impl Hold {
    pub(in crate::remote) const fn job(&self) -> JobId {
        self.job
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let held = &mut lock(&self.state).held;
        if let Some(index) = held.iter().position(|job| *job == self.job) {
            held.swap_remove(index);
        }
    }
}

fn lock(state: &Mutex<ConnectionState>) -> MutexGuard<'_, ConnectionState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PooledConnection {
    pub(crate) fn facts(&self) -> &Facts {
        &self.facts
    }

    pub(crate) fn admitted(&self) -> &skyhook_config::target::Revisions {
        &self.admitted
    }

    /// Whether nothing more starts on it: it failed, or its host took it back.
    pub(in crate::remote) fn is_failed(&self) -> bool {
        lock(&self.state).failure.is_some() || self.taken.told.borrow().is_some()
    }

    pub(in crate::remote) fn taken(&self) -> &Taken {
        &self.taken
    }

    pub(in crate::remote) fn ending(&self) -> &CancellationToken {
        &self.shutdown
    }

    pub(in crate::remote) fn closing(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<super::Closing>> {
        self.taken.told.clone()
    }

    /// The jobs using it: those with a call on the wire, and those holding it.
    pub(in crate::remote) fn jobs(&self) -> Vec<JobId> {
        let state = lock(&self.state);
        let calls = state.calls.values().filter_map(|call| call.job);
        calls.chain(state.held.iter().copied()).collect()
    }

    /// Count `job` among those using it until the hold is dropped.
    pub(in crate::remote) fn hold(&self, job: JobId) -> Hold {
        lock(&self.state).held.push(job);
        let state = self.state.clone();
        Hold { state, job }
    }

    /// The workspace `segments` name on the worker's machine, resolved there once for
    /// the connection; one the worker cannot use is refused.
    pub(in crate::remote) async fn workspace(
        self: &Arc<Self>,
        segments: Vec<TargetPath>,
    ) -> Result<TargetPath, RemoteError> {
        let pending = {
            let mut state = lock(&self.state);
            match state.workspaces.get(&segments) {
                Some(WorkspaceState::Resolved(path)) => return Ok(path.clone()),
                Some(WorkspaceState::Resolving(weak)) if let Some(pending) = weak.upgrade() => {
                    pending
                }
                _ => {
                    let resolving = self.clone().resolve_workspace(segments.clone());
                    let pending = resolving.boxed().shared();
                    let weak = pending
                        .downgrade()
                        .expect("a new resolution has not finished");
                    state
                        .workspaces
                        .insert(segments, WorkspaceState::Resolving(weak));
                    pending
                }
            }
        };
        pending.await
    }

    async fn resolve_workspace(
        self: Arc<Self>,
        segments: Vec<TargetPath>,
    ) -> Result<TargetPath, RemoteError> {
        let named = Workspace {
            segments: segments.clone(),
        };
        let workspace = (self.run(named, None, || {})?)
            .end()
            .await?
            .map_err(|error| {
                lock(&self.state).workspaces.remove(&segments);
                let carrier = self.carrier.clone();
                let error = Box::new(error);
                RemoteFault::Refused { carrier, error }
            })?;
        lock(&self.state)
            .workspaces
            .insert(segments, WorkspaceState::Resolved(workspace.clone()));
        Ok(workspace)
    }

    /// Send on call `id`'s stream while the call is live, under the lock it ends
    /// under: a call that has ended, its waiting frames taken back, sends no more.
    fn sending<T>(&self, id: CallId, send: impl FnOnce(&Outbox<ClientFrame>) -> T) -> Option<T> {
        (lock(&self.state).calls.contains_key(&id)).then(|| send(&self.outbox))
    }

    /// Register a call and send its frame under one lock, so every call observes the
    /// same failure state.
    fn submit(
        self: &Arc<Self>,
        register: impl FnOnce(CallId, &mut ConnectionState) -> ClientFrame,
    ) -> Result<CancelOnDrop, RemoteError> {
        let mut state = lock(&self.state);
        // Read under the lock calls register under, so none registers once the host
        // has said it takes the stream back.
        if let Some(failure) = state.failure.clone().or_else(|| self.taken.refusal()) {
            // This attempt never registered, even if earlier calls may have executed.
            return Err(failure.not_started());
        }
        let id = self.ids.next();
        self.outbox.send(register(id, &mut state));
        Ok(CancelOnDrop {
            connection: self.clone(),
            id,
        })
    }

    /// Open a protocol session on the stream `carrier` carries. Where the stream
    /// runs through an origin it inherits how that stream is taken back.
    pub(in crate::remote) async fn handshake(
        lent: super::Lent,
        carrier: Carrier,
        admitted: skyhook_config::target::Revisions,
        tasks: &tokio_util::task::TaskTracker,
        shutdown: CancellationToken,
        inherited: Option<Taken>,
    ) -> Result<Self, RemoteError> {
        let taken = inherited.unwrap_or_else(|| Taken::new(lent.closing, carrier.clone()));
        let Transport {
            mut input,
            mut output,
            owner,
        } = lent.transport;
        let target = carrier.target().clone();
        let received =
            |error: Unnamed| transport_error(&target, error, Operation::Receive).not_started();
        let own = carrier.version();
        let peer = worker_version(&mut output, lent.daemon.is_some())
            .await
            .map_err(received)?;
        // A worker of another version is told this one's, and nothing more.
        let told = async {
            input.write_u32(own).await?;
            input.flush().await
        };
        (told.await)
            .map_err(|error| transport_error(&target, error, Operation::Send).not_started())?;
        if peer != own {
            return Err(received(Violation::Version { peer, own }.into()));
        }
        let ids = CallIds::default();
        let mut output = FrameReader::new(output, Calls::Own(ids.clone()));
        let answer = output
            .next::<WorkerFrame>()
            .await
            .map_err(|error| received(error.into()))?;
        let facts = match answer {
            Some(WorkerFrame::Ready(facts)) => facts,
            Some(WorkerFrame::Refused(error)) => {
                let refused = RemoteFault::Refused {
                    carrier,
                    error: Box::new(error),
                };
                return Err(refused.into());
            }
            None if lent.daemon.is_some() => {
                return Err(received(Violation::ClosedBeforeReply.into()));
            }
            _ => return Err(received(Violation::InvalidHandshake.into())),
        };
        let location = ExecutionLocation {
            target,
            workspace: facts.authorization_root.clone(),
        };
        let state = Arc::new(Mutex::new(ConnectionState::default()));
        let (outbox, writer) = Outbox::new();
        let routing = (
            state.clone(),
            outbox.clone(),
            shutdown.clone(),
            carrier.clone(),
        );
        tasks.spawn(async move {
            let (state, outbox, shutdown, carrier) = routing;
            let writing = writer.spawn(input);
            route_responses(output, writing, outbox, &state, shutdown, carrier, owner).await;
        });
        Ok(PooledConnection {
            daemon: lent.daemon,
            facts,
            admitted,
            location,
            carrier,
            outbox,
            ids,
            state,
            shutdown,
            taken,
        })
    }

    /// Start `operation` on this connection's machine, which must serve it: any
    /// machine serves the worker's operations, and only a root its own. Dropping
    /// what it returns cancels the call there.
    pub(in crate::remote) fn run<O: Carried<Carries>>(
        self: &Arc<Self>,
        operation: O,
        job: Option<JobId>,
        unreachable: impl FnOnce() + Send + 'static,
    ) -> Result<Running<O, RemoteError>, RemoteError> {
        Ok(self.start(operation, None, job, unreachable)?.1)
    }

    /// Start `operation` on this connection's machine in the call that resolves
    /// `paths` there, its operation naming them as requested: it performs on their
    /// resolutions at once when they all resolve inside the authorization root, and
    /// is otherwise held there until resumed. Dropping what it returns cancels it.
    pub(crate) async fn contain<O: Wire>(
        self: &Arc<Self>,
        paths: Resolve,
        operation: O,
        job: Option<JobId>,
        unreachable: impl FnOnce() + Send + 'static,
    ) -> Result<(Landed, Flown<O>), RemoteError> {
        let (landing, landed) = oneshot::channel();
        let answers = skyhook_worker::op::Operation::answers(&paths);
        let contained = Some((paths, landing));
        let (id, running) = self.start(operation, contained, job, unreachable)?;
        match landed.await {
            Ok(landed) if !answers(landed.resolved()) => {
                let target = self.carrier.target();
                let unfit = transport_error(target, Violation::UnfitAnswer, Operation::Receive);
                fail_connection(&self.state, unfit.clone());
                Err(unfit)
            }
            Ok(landed @ Landed::Performing(_)) => Ok((landed, Flown::Performing(running))),
            Ok(landed @ Landed::Held(_)) => {
                let connection = self.clone();
                let held = Flown::Held {
                    running,
                    connection,
                    id,
                };
                Ok((landed, held))
            }
            Err(_) => Err((running.end().await.err()).unwrap_or_else(|| {
                transport_error(
                    self.carrier.target(),
                    Violation::ForeignAnswer,
                    Operation::Receive,
                )
            })),
        }
    }

    fn start<O: Carried<Carries>>(
        self: &Arc<Self>,
        mut operation: O,
        contained: Option<(Resolve, oneshot::Sender<Landed>)>,
        job: Option<JobId>,
        unreachable: impl FnOnce() + Send + 'static,
    ) -> Result<(CallId, Running<O, RemoteError>), RemoteError> {
        let input = operation.input().map(std::mem::take);
        let answers = operation.answers();
        let credits = input.as_ref().map(|_| Credits::default());
        let (events, mut frames) = mpsc::channel(QUEUE);
        let (done, ended) = oneshot::channel();
        let slot_credits = credits.clone();
        let cancel = self.submit(move |id, state| {
            let op = Box::new(operation.into_request());
            let (contained, landing) = contained.unzip();
            let slot = CallSlot {
                events,
                done,
                input: slot_credits,
                landing,
                job,
            };
            state.calls.insert(id, slot);
            ClientFrame::Call { id, op, contained }
        })?;
        let id = cancel.id;
        let pump = input.zip(credits).map(|(input, credits)| {
            let connection = self.clone();
            tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                connection.send_input(id, input, credits).await
            }))
        });
        // Each frame of events is acknowledged once its consumer has room for its last.
        let (typed, received) = mpsc::channel(1);
        let connection = self.clone();
        let forward = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                let Some(events) = O::from_events(frame) else {
                    let foreign = transport_error(
                        connection.carrier.target(),
                        Violation::ForeignEvent,
                        Operation::Receive,
                    );
                    return fail_connection(&connection.state, foreign);
                };
                for event in events {
                    if typed.send(event).await.is_err() {
                        return;
                    }
                }
                connection.sending(id, |outbox| {
                    outbox.acknowledge(ClientFrame::EventAck { id })
                });
            }
        }));
        let connection = self.clone();
        // A call whose own input failed fails alone: only a connection that failed, or a
        // worker's answer that breaks the protocol, is the connection's to answer for.
        let end = async move {
            let target = connection.carrier.target();
            let ended = ended.await.map_err(|_| {
                transport_error(target, Violation::DispatcherStopped, Operation::Receive)
                    .or(PartialContext::default().request(RequestEffects::MayHaveExecuted))
            });
            let outcome = match ended.and_then(|done| done) {
                Ok(outcome) => outcome,
                Err(failure) => {
                    if connection.is_failed() {
                        unreachable();
                    }
                    return Err(failure);
                }
            };
            let violation = match O::from_outcome(outcome) {
                Some(Ok(end)) if !answers(&end) => Violation::UnfitAnswer,
                Some(answer) => return Ok(answer),
                None => Violation::ForeignAnswer,
            };
            unreachable();
            Err(transport_error(target, violation, Operation::Receive))
        };
        Ok((id, Running::new(received, end, (cancel, pump, forward))))
    }

    /// Send a call's input in credited chunks, then its end; input that fails to read
    /// fails the call and stops it. Each chunk is read once its credit is held, so it
    /// takes whatever arrived while the credit was awaited.
    async fn send_input(&self, id: CallId, input: Input, credits: Credits) {
        let mut reader = input.into_reader();
        loop {
            credits.take().await;
            let mut data = Vec::with_capacity(CHUNK_BYTES);
            let mut chunk = reader.as_mut().take(CHUNK_BYTES as u64);
            let frame = match chunk.read_buf(&mut data).await {
                Ok(0) => {
                    self.sending(id, |outbox| outbox.send(ClientFrame::InputEnd { id }));
                    return;
                }
                Ok(_) => ClientFrame::Input { id, data },
                Err(error) => {
                    let failure = (Unnamed::from(error).reaching(self.carrier.target()))
                        .or(PartialContext::default().request(RequestEffects::MayHaveExecuted));
                    return self.stop(id, Some(failure));
                }
            };
            let Some(written) = self.sending(id, |outbox| outbox.send_data(frame)) else {
                return;
            };
            written.await;
        }
    }

    /// Stop call `id` unless it already ended, ending it with `failure` when one is
    /// given: the frames it still had waiting to be written are taken back, and the
    /// worker is told to stop it unless its request was among them.
    fn stop(&self, id: CallId, failure: Option<RemoteError>) {
        let call = {
            let mut state = lock(&self.state);
            if state.failure.is_some() {
                return;
            }
            let Some(call) = state.calls.remove(&id) else {
                return;
            };
            let unsent = self.outbox.withdraw(id);
            if !(unsent.iter()).any(|frame| matches!(frame, ClientFrame::Call { .. })) {
                self.outbox.send(ClientFrame::Cancel { id });
            }
            call
        };
        if let Some(failure) = failure {
            let _ = call.done.send(Err(failure));
        }
    }

    /// Open `leg` from this connection's machine, running `command` at its
    /// destination, `target`, and relay its byte stream.
    pub(in crate::remote) async fn open(
        self: &Arc<Self>,
        leg: Leg,
        command: String,
        target: skyhook_config::target::TargetRef,
    ) -> Result<Transport, RemoteError> {
        {
            let mut state = lock(&self.state);
            state.ending = state.ending.max(leg.ending());
        }
        let (relay, input) = super::stream::pipe();
        let open = Open {
            leg,
            command,
            input,
        };
        let running = self.run(open, None, || {})?;
        let location = self.location.clone();
        Ok(relay.stream(running, move |ended| match ended {
            Ok(Ok(())) => Ok(()),
            // An origin's failure names the machine it happened on.
            Ok(Err(failure)) => {
                let site = PartialContext::default().at(FailureSite::Execution(location));
                Err(Unnamed::from(failure).reaching(&target).or(site))
            }
            Err(error) => Err(error),
        }))
    }
}

/// The version a worker states as `output` opens: its preamble, then the version. A
/// stream that opens with anything else, or ends first, is no worker's.
async fn worker_version(
    output: &mut (impl AsyncRead + Unpin),
    daemon: bool,
) -> Result<u32, Unnamed> {
    let mut preamble = [0; PREAMBLE.len()];
    let opening = async {
        output.read_exact(&mut preamble).await?;
        output.read_u32().await
    };
    match opening.await {
        Ok(version) if preamble == PREAMBLE => Ok(version),
        Err(error) if daemon || error.kind() != std::io::ErrorKind::UnexpectedEof => {
            Err(error.into())
        }
        _ => Err(Violation::InvalidHandshake.into()),
    }
}

fn transport_error(
    target: &skyhook_config::target::TargetRef,
    error: impl Into<Unnamed>,
    operation: Operation,
) -> RemoteError {
    error.into().reaching(target).or(PartialContext::new(
        operation,
        Subject::Label("remote transport".into()),
    )
    .at(FailureSite::Host))
}

/// Cancels a call dropped before its end, so the worker stops it, whether or not a
/// runtime is there to drop it on.
struct CancelOnDrop {
    connection: Arc<PooledConnection>,
    id: CallId,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.connection.stop(self.id, None);
    }
}

/// Keep the first failure and end every call with it.
fn fail_connection(state: &Mutex<ConnectionState>, failure: RemoteError) {
    let (failure, calls) = {
        let mut state = lock(state);
        let failure = state.failure.get_or_insert(failure).clone();
        (failure, std::mem::take(&mut state.calls))
    };
    for call in calls.into_values() {
        let failure = failure.clone();
        let failure =
            failure.or(PartialContext::default().request(RequestEffects::MayHaveExecuted));
        let _ = call.done.send(Err(failure));
    }
}

impl Drop for PooledConnection {
    fn drop(&mut self) {
        // The session tracks the reader, which ends the connection.
        self.shutdown.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::manager::tests::{exchange_versions, facts, transport_failure};
    use crate::tests::bounded;
    use serde_json::json;
    use skyhook_base::failure::Effects;
    use skyhook_base::path::TargetPath;
    use skyhook_tools::diagnostic::Cause;
    use skyhook_worker::{
        op::{Content, Read, ReadEnd, ReadEvent, ReadMode, Resolve, Write, Written},
        origin::error::{TransportError, WinrmStreamError},
        protocol::{VERSION, flow::WINDOW, write_frame},
        secret::{ResolveError, SourceProblem},
    };
    use std::assert_matches;

    fn location() -> ExecutionLocation {
        ExecutionLocation::named("build".parse().unwrap(), "/build".into())
    }

    /// The transport the session started to `build`.
    fn carrier() -> Carrier {
        Carrier::Transport(location().target.into())
    }

    /// A worker's end of a connection no worker answers: the frames it receives, and
    /// where it sends its own.
    struct Peer {
        frames: FrameReader<tokio::io::DuplexStream>,
        sent: tokio::io::DuplexStream,
    }

    /// A connection to a peer, whose frames reach it through a pipe of `buffer` bytes.
    async fn wired(buffer: usize) -> (Arc<PooledConnection>, Peer) {
        let tasks = tokio_util::task::TaskTracker::new();
        wired_owning(buffer, Box::new(()), &tasks, carrier()).await
    }

    /// [`wired`], its transport owned by `owner` and its frames routed on a task
    /// `tasks` tracks.
    async fn wired_owning(
        buffer: usize,
        owner: Box<dyn Send>,
        tasks: &tokio_util::task::TaskTracker,
        carrier: Carrier,
    ) -> (Arc<PooledConnection>, Peer) {
        let (input, mut frames) = tokio::io::duplex(buffer);
        let (mut sent, output) = tokio::io::duplex(64 * 1024);
        let transport = Transport {
            input: Box::new(input),
            output: Box::new(output),
            owner,
        };
        let version = carrier.version();
        let connecting = PooledConnection::handshake(
            transport.into(),
            carrier,
            Default::default(),
            tasks,
            CancellationToken::new(),
            None,
        );
        let handshake = async {
            let answered = exchange_versions(&mut frames, &mut sent, version);
            let answered = answered.await.unwrap();
            let ready = WorkerFrame::Ready(facts());
            write_frame(&mut sent, &ready).await.unwrap();
            answered
        };
        let (connection, answered) = tokio::join!(connecting, bounded(handshake));
        assert_eq!(answered, version);
        let frames = FrameReader::new(frames, Calls::Peer);
        (Arc::new(connection.unwrap()), Peer { frames, sent })
    }

    fn route() -> skyhook_worker::origin::ssh::SshRoute {
        serde_json::from_value(
            serde_json::json!({"Plain": [{"name": "build", "host": "build.test",
            "port": null, "user": null, "key": null, "forward_agent": false, "host_keys": "yes",
            "options": []}]}),
        )
        .unwrap()
    }

    fn resolve() -> Resolve {
        Resolve {
            workspace: TargetPath::new("/build"),
            paths: Vec::new(),
        }
    }

    async fn next(peer: &mut Peer) -> ClientFrame {
        bounded(peer.frames.next::<ClientFrame>())
            .await
            .unwrap()
            .unwrap()
    }

    /// A call dropped while its request still waits to be written, behind one the
    /// transport is slow to take, is taken back, nothing of it sent; one dropped once
    /// its request is written, here off any runtime, is cancelled where it runs.
    /// A workspace resolution stays on the wire as long as another caller awaits it.
    #[tokio::test]
    async fn dropped_calls_are_taken_back_or_cancelled() {
        let (connection, mut peer) = wired(1).await;
        let prepare = || Box::pin(connection.workspace(vec!["build".into()]));
        let mut first = prepare();
        assert!(futures_util::poll!(&mut first).is_pending());
        let ClientFrame::Call { id, .. } = next(&mut peer).await else {
            panic!("expected the workspace's resolution");
        };
        let mut joined = prepare();
        assert!(futures_util::poll!(&mut joined).is_pending());
        drop(first);
        let path = TargetPath::new("/build");
        let outcome = Workspace::outcome(Ok(path.clone())).into();
        let done = WorkerFrame::Done { id, outcome };
        write_frame(&mut peer.sent, &done).await.unwrap();
        assert_eq!(bounded(joined).await.unwrap(), path);
        assert_eq!(bounded(prepare()).await.unwrap(), path);

        let running = connection.run(resolve(), None, || {}).unwrap();
        drop(connection.run(resolve(), None, || {}).unwrap());
        let ClientFrame::Call { id, .. } = next(&mut peer).await else {
            panic!("expected the call");
        };
        std::thread::spawn(move || drop(running)).join().unwrap();
        assert_matches!(next(&mut peer).await, ClientFrame::Cancel { id: cancelled } if cancelled == id);
        assert!(lock(&connection.state).calls.is_empty());
    }

    /// A call answered as another operation fails as its transport's failure, not as
    /// its tool's own, and tells its connection unreachable. A frame the protocol does not
    /// allow fails the connection, and every call on it ends with that failure.
    #[tokio::test]
    async fn invalid_frames_fail_the_calls_on_their_connection() {
        let (connection, mut peer) = wired(4096).await;
        let unreachable = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let told = unreachable.clone();
        let tell = move || told.store(true, std::sync::atomic::Ordering::SeqCst);
        let running = connection.run(resolve(), None, tell).unwrap();
        let ClientFrame::Call { id, .. } = next(&mut peer).await else {
            panic!("expected the call");
        };
        let outcome = <Write as Wire>::outcome(Ok(Written { bytes: 0 })).into();
        let foreign = WorkerFrame::Done { id, outcome };
        write_frame(&mut peer.sent, &foreign).await.unwrap();
        let foreign = bounded(running.end()).await.unwrap_err();
        assert_matches!(
            transport_failure(&foreign),
            Some(TransportError::Protocol(Violation::ForeignAnswer))
        );
        assert!(unreachable.load(std::sync::atomic::Ordering::SeqCst));
        let foreign = crate::tool::ToolError::from(foreign).diagnostic();
        assert_eq!(foreign.context.operation, Operation::Receive);
        let protocol = skyhook_tools::diagnostic::ConnectionFault::Protocol;
        assert_matches!(foreign.cause, Cause::Connection { fault, .. } if fault == protocol);
        let running = connection.run(resolve(), None, || {}).unwrap();
        let ready = WorkerFrame::Ready(connection.facts().clone());
        write_frame(&mut peer.sent, &ready).await.unwrap();
        let ended = bounded(running.end()).await.unwrap_err();
        assert_matches!(
            transport_failure(&ended),
            Some(TransportError::Protocol(Violation::SecondHandshake))
        );
        assert!(connection.is_failed());
    }

    /// A reply of the operation that does not answer its request, as a batch's of another
    /// count, is a protocol failure, not an answer: a call's end, and the resolutions a
    /// contained call lands on, which fail its connection.
    #[tokio::test]
    async fn a_reply_that_does_not_fit_its_request_is_a_protocol_failure() {
        let (connection, mut peer) = wired(4096).await;
        let one = || Resolve {
            paths: vec![(TargetPath::new("."), skyhook_worker::op::PathKind::Existing)],
            ..resolve()
        };
        let unfit = |failed: &RemoteError| {
            let failure = transport_failure(failed);
            matches!(
                failure,
                Some(TransportError::Protocol(Violation::UnfitAnswer))
            )
        };
        let running = connection.run(one(), None, || {}).unwrap();
        let ClientFrame::Call { id, .. } = next(&mut peer).await else {
            panic!("expected the call");
        };
        let outcome = <Resolve as Wire>::outcome(Ok(Vec::new())).into();
        write_frame(&mut peer.sent, &WorkerFrame::Done { id, outcome })
            .await
            .unwrap();
        assert!(unfit(&bounded(running.end()).await.unwrap_err()));
        let contained = connection.contain(one(), resolve(), None, || {});
        let land = async {
            let ClientFrame::Call { id, .. } = next(&mut peer).await else {
                panic!("expected the call");
            };
            let performing = WorkerFrame::Performing {
                id,
                resolved: Vec::new(),
            };
            write_frame(&mut peer.sent, &performing).await.unwrap();
        };
        let (landed, ()) = bounded(async { tokio::join!(contained, land) }).await;
        assert!(landed.err().is_some_and(|failed| unfit(&failed)));
        assert!(connection.is_failed());
    }

    /// A worker of another version fails the connection as it opens, nothing started:
    /// a protocol fault naming the worker's version. The worker is sent this version,
    /// and nothing after it.
    #[tokio::test]
    async fn a_worker_of_another_version_fails_the_connection() {
        let (input, mut received) = tokio::io::duplex(4096);
        let (mut sent, output) = tokio::io::duplex(4096);
        let other = VERSION + 1;
        sent.write_all(PREAMBLE).await.unwrap();
        sent.write_u32(other).await.unwrap();
        let transport = Transport {
            input: Box::new(input),
            output: Box::new(output),
            owner: Box::new(()),
        };
        let tasks = tokio_util::task::TaskTracker::new();
        let opening = PooledConnection::handshake(
            transport.into(),
            carrier(),
            Default::default(),
            &tasks,
            CancellationToken::new(),
            None,
        );
        let failed = bounded(opening).await.err().unwrap();
        assert_matches!(
            transport_failure(&failed),
            Some(TransportError::Protocol(Violation::Version { peer, own }))
                if (*peer, *own) == (other, VERSION)
        );
        let failed = crate::tool::ToolError::from(failed).diagnostic();
        assert_eq!(failed.context.effects, Effects::NotStarted);
        let protocol = skyhook_tools::diagnostic::ConnectionFault::Protocol;
        assert_matches!(failed.cause, Cause::Connection { fault, .. } if fault == protocol);
        let mut told = Vec::new();
        bounded(received.read_to_end(&mut told)).await.unwrap();
        assert_eq!(told, VERSION.to_be_bytes());
    }

    /// Ending a target's connection whose worker never acknowledges the end, its frames
    /// never taken or taken and left unanswered, still ends once the grace is over: the
    /// transport is released and the connection fails. A stream a root or a machine lent
    /// is held however long its worker takes, and released once its transport is lost.
    #[tokio::test(start_paused = true)]
    async fn an_end_never_acknowledged_releases_a_targets_transport_and_holds_a_lent_one() {
        struct Released(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Released {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let target = carrier();
        let ends = [
            (target.clone(), false),
            (target, true),
            (
                Carrier::Connector(skyhook_config::target::TargetRef::Root.into()),
                true,
            ),
        ];
        for (carrier, taken) in ends {
            let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let is_released = || released.load(std::sync::atomic::Ordering::SeqCst);
            let tasks = tokio_util::task::TaskTracker::new();
            let owner = Box::new(Released(released.clone()));
            let buffer = if taken { 64 * 1024 } else { 1 };
            let (connection, peer) = wired_owning(buffer, owner, &tasks, carrier.clone()).await;
            let stalled = connection.run(resolve(), None, || {}).unwrap();
            // The whole peer is the task's, so that ending it loses the transport.
            let reading = tokio::spawn(async move {
                let mut peer = peer;
                while taken && let Ok(Some(_)) = peer.frames.next::<ClientFrame>().await {}
                std::future::pending::<()>().await;
            });
            connection.shutdown.cancel();
            tasks.close();
            if let Carrier::Connector(_) = carrier {
                let long = std::time::Duration::from_secs(3600);
                let held = tokio::time::timeout(long, tasks.wait()).await;
                assert!(held.is_err() && !is_released(), "{carrier:?}");
                reading.abort();
            }
            bounded(tasks.wait()).await;
            assert!(is_released(), "{carrier:?} {taken}");
            assert!(connection.is_failed());
            drop((stalled, reading));
        }
    }

    /// Input runs one credit window ahead of the worker's acknowledgements, and
    /// stops once its call has ended.
    #[tokio::test]
    async fn input_waits_for_credit_and_stops_with_its_call() {
        let (connection, mut peer) = wired(64 * 1024).await;
        let bytes = vec![7; CHUNK_BYTES * (WINDOW + 2)];
        let write = Write {
            path: TargetPath::new("/build/file"),
            content: Content::Streamed(Input::new(std::io::Cursor::new(bytes))),
            mode: None,
            expected: None,
        };
        let running = connection.run(write, None, || {}).unwrap();
        let ClientFrame::Call { id, .. } = next(&mut peer).await else {
            panic!("expected the call");
        };
        for _ in 0..WINDOW {
            assert_matches!(next(&mut peer).await, ClientFrame::Input { .. });
        }
        assert!(
            lock(&connection.state).calls[&id]
                .input
                .as_ref()
                .unwrap()
                .acknowledge()
        );
        assert_matches!(next(&mut peer).await, ClientFrame::Input { .. });
        let CallSlot { done, .. } = lock(&connection.state).calls.remove(&id).unwrap();
        let ended = <Write as Wire>::outcome(Ok(Written { bytes: 0 }));
        done.send(Ok(ended.into())).unwrap();
        assert_matches!(bounded(running.end()).await, Ok(Ok(Written { bytes: 0 })));
        // The input sent nothing more, not even its end.
        drop(connection);
        let rest = bounded(peer.frames.next::<ClientFrame>()).await;
        assert_matches!(rest.unwrap(), Some(ClientFrame::End) | None);
    }

    /// Input whose reading fails part way fails its call with that failure and cancels
    /// it where it runs, never ending the input as though it were complete. The
    /// connection is not the call's to answer for: it serves on, never told unreachable.
    #[tokio::test]
    async fn input_that_fails_to_read_fails_and_cancels_its_call() {
        let (connection, mut peer) = wired(64 * 1024).await;
        let chunks = futures_util::stream::iter([
            Ok(bytes::Bytes::from_static(b"prefix")),
            Err(std::io::Error::other("the source failed")),
        ]);
        let write = Write {
            path: TargetPath::new("/build/file"),
            content: Content::Streamed(Input::new(tokio_util::io::StreamReader::new(chunks))),
            mode: None,
            expected: None,
        };
        let unreachable = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let told = unreachable.clone();
        let running = connection.run(write, None, move || {
            told.store(true, std::sync::atomic::Ordering::SeqCst)
        });
        let ClientFrame::Call { id, .. } = next(&mut peer).await else {
            panic!("expected the call");
        };
        assert_matches!(next(&mut peer).await, ClientFrame::Input { .. });
        assert_matches!(next(&mut peer).await, ClientFrame::Cancel { id: cancelled } if cancelled == id);
        let ended = bounded(running.unwrap().end()).await.unwrap_err();
        assert_matches!(transport_failure(&ended), Some(TransportError::Io(failed))
            if failed.detail.as_deref() == Some("the source failed"));
        assert!(lock(&connection.state).calls.is_empty());
        assert!(!connection.is_failed() && !unreachable.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A failed write fails the calls waiting on it as ones that may have run,
    /// quarantines the connection so later calls never start, and ends its relayed
    /// streams.
    #[tokio::test]
    async fn failed_connections_refuse_calls_and_end_relayed_streams() {
        use tokio::io::AsyncReadExt as _;
        let (connection, mut peer) = wired(4096).await;
        let mut stream = connection
            .open(Leg::Ssh(route()), "true".into(), location().target)
            .await
            .unwrap();
        assert_matches!(next(&mut peer).await, ClientFrame::Call { .. });
        let Peer {
            frames,
            sent: _sent,
        } = peer;
        drop(frames);
        let running = connection.run(resolve(), None, || {}).unwrap();
        let error = bounded(running.end()).await.unwrap_err();
        let error = crate::tool::ToolError::from(error).diagnostic();
        assert_eq!(error.context.operation, Operation::Send);
        assert_eq!(error.context.site, FailureSite::Host);
        assert_eq!(error.context.request, RequestEffects::MayHaveExecuted);
        assert_matches!(error.cause, Cause::Io(_));
        let retry = connection.run(resolve(), None, || {}).err().unwrap();
        let retry = crate::tool::ToolError::from(retry).diagnostic();
        assert_eq!(retry.context.effects, Effects::NotStarted);
        let ended = bounded(stream.output.read_to_end(&mut Vec::new())).await;
        let Unnamed::Told(ended) = Unnamed::from(ended.unwrap_err()) else {
            panic!("a relayed stream ends as its origin's connection failed");
        };
        let ended = crate::tool::ToolError::from(ended).diagnostic();
        assert_eq!(ended.context.operation, Operation::Send);
        assert!(lock(&connection.state).calls.is_empty());
    }

    type Worker = tokio::task::JoinHandle<
        Result<skyhook_worker::protocol::serve::Ended, skyhook_worker::protocol::serve::ServeError>,
    >;

    /// A connection to a worker serving `root` in this process, the worker, and the
    /// tasks that route its frames.
    async fn served(root: &str) -> (Arc<PooledConnection>, Worker, tokio_util::task::TaskTracker) {
        let settings = skyhook_worker::target::Settings {
            authorization_root: root.to_owned(),
        };
        let (client, shim) = tokio::io::duplex(64 * 1024);
        let (shim_input, shim_output) = tokio::io::split(shim);
        let serve = skyhook_worker::protocol::serve::serve::<skyhook_worker::protocol::Operations>;
        let worker = tokio::spawn(serve(
            shim_input,
            shim_output,
            settings,
            std::convert::identity,
        ));
        let (output, input) = tokio::io::split(client);
        let transport = Transport {
            input: Box::new(input),
            output: Box::new(output),
            owner: Box::new(()),
        };
        let tasks = tokio_util::task::TaskTracker::new();
        let connection = PooledConnection::handshake(
            transport.into(),
            carrier(),
            Default::default(),
            &tasks,
            CancellationToken::new(),
            None,
        );
        let connection = Arc::new(bounded(connection).await.unwrap());
        (connection, worker, tasks)
    }

    /// A WinRM stream an origin opens reads its password there, admitted by the origin's
    /// own rules before anything is read, and the origin's failure comes back as the
    /// stream's, naming the target it could not reach and the machine it happened on.
    #[tokio::test]
    async fn winrm_streams_read_their_password_on_the_origin() {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let (connection, _worker, _tasks) = served(root.to_str().unwrap()).await;
        let unset = "SKYHOOK_TEST_WINRM_PASSWORD_NEVER_SET";
        let win = skyhook_config::target::TargetRef::Named("win".parse().unwrap());
        let viewer = ExecutionLocation::root("/".into());
        let viewer = skyhook_tools::diagnostic::DiagnosticViewer::new(
            skyhook_tools::diagnostic::TargetView::Named,
            &viewer,
        );
        for (password, expected) in [
            (json!({"env": unset}), ResolveError::NotSet),
            (json!({"file": "pw"}), SourceProblem::RelativeFile.into()),
        ] {
            let route = json!({"name": "win", "endpoint": {"host": "127.0.0.1", "port": 9},
                "auth": {"Negotiate": {"user": "u", "password": password}}, "tls": "off"});
            let route = serde_json::from_value(route).unwrap();
            let mut stream = connection
                .open(Leg::Winrm(route), "ignored".into(), win.clone())
                .await
                .unwrap();
            let read = bounded(stream.output.read_to_end(&mut Vec::new())).await;
            let Unnamed::Told(error) = Unnamed::from(read.unwrap_err()) else {
                panic!("a relayed failure is told as the relay names it");
            };
            assert_matches!(&error.fault, RemoteFault::Unreached { target, .. } if **target == win);
            assert_matches!(
                transport_failure(&error),
                Some(TransportError::Winrm(WinrmStreamError::Password { target, error }))
                    if target == "win" && *error == expected
            );
            let diagnostic = crate::tool::ToolError::from(error).diagnostic();
            assert_matches!(&diagnostic.context.site, FailureSite::Execution(origin)
                if origin.target == location().target);
            assert_eq!(
                diagnostic.render_for(viewer),
                "connect win failed on target `build`: target `win`: its credential could not be read"
            );
        }
    }

    /// A request and an end too large for one frame cross whole, and a call whose
    /// consumer takes nothing holds up no other call on its connection.
    #[tokio::test]
    async fn large_frames_and_stalled_calls_leave_other_calls_running() {
        let root = tempfile::tempdir().unwrap();
        let root_path = std::fs::canonicalize(root.path()).unwrap();
        let large = vec![1; CHUNK_BYTES * (WINDOW + 2)];
        std::fs::write(root_path.join("large"), &large).unwrap();
        std::fs::write(root_path.join("small"), b"small").unwrap();
        let text = root_path.to_str().unwrap().to_owned();
        let (connection, _worker, _tasks) = served(&text).await;
        let read = |name: &str| Read {
            path: TargetPath::new(format!("{text}/{name}")),
            workspace: TargetPath::new(&text),
            mode: ReadMode::File(Default::default()),
        };
        let _stalled = connection.run(read("large"), None, || {}).unwrap();
        let paths = (0..5000).map(|index| {
            let path = format!("missing/{index:0>32}");
            (
                TargetPath::new(path),
                skyhook_worker::op::PathKind::Writable,
            )
        });
        let resolve = Resolve {
            workspace: TargetPath::new(&text),
            paths: paths.collect(),
        };
        let resolved = connection.run(resolve, None, || {}).unwrap();
        let resolved = bounded(resolved.end()).await.unwrap().unwrap();
        assert_eq!(resolved.len(), 5000);
        let mut small = connection.run(read("small"), None, || {}).unwrap();
        let mut received = Vec::new();
        while let Some(event) = bounded(small.event()).await {
            if let ReadEvent::Bytes(chunk) = event {
                received.extend(chunk);
            }
        }
        assert_eq!(received, b"small");
    }

    /// Retargeting a release symlink changes what a new connection resolves,
    /// not the workspace already in use on a pooled connection.
    #[tokio::test]
    async fn a_pooled_workspace_stays_on_its_resolved_release() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().canonicalize().unwrap();
        let link = directory.join("current");
        let workspace = || vec![TargetPath::new(link.to_str().unwrap())];
        for release in ["a", "b"] {
            std::fs::create_dir(directory.join(release)).unwrap();
        }
        std::os::unix::fs::symlink("a", &link).unwrap();
        for release in ["a", "b"] {
            let (connection, worker, tasks) = served(directory.to_str().unwrap()).await;
            let resolve = || bounded(connection.workspace(workspace()));
            let expected = TargetPath::new(directory.join(release).to_str().unwrap());
            assert_eq!(resolve().await.unwrap(), expected);
            if release == "a" {
                std::fs::remove_file(&link).unwrap();
                std::os::unix::fs::symlink("b", &link).unwrap();
                assert_eq!(resolve().await.unwrap(), expected);
            }
            drop(connection);
            bounded(worker).await.unwrap().unwrap();
            tasks.close();
            bounded(tasks.wait()).await;
        }
    }

    /// Calls run on the machine a worker serves, their events crossing in more
    /// chunks than one credit window, and dropping the connection ends it.
    #[tokio::test]
    async fn calls_run_where_the_worker_serves_them() {
        let root = tempfile::tempdir().unwrap();
        let root_path = std::fs::canonicalize(root.path()).unwrap();
        let bytes: Vec<u8> = (0..CHUNK_BYTES * (WINDOW + 2) + 11)
            .map(|index| (index % 253) as u8)
            .collect();
        std::fs::write(root_path.join("file"), &bytes).unwrap();
        let text = root_path.to_str().unwrap().to_owned();
        let (connection, worker, tasks) = served(&text).await;
        let workspace = connection.workspace(vec![TargetPath::new(&text)]);
        assert_eq!(
            bounded(workspace).await.unwrap(),
            TargetPath::new(text.clone())
        );
        let read = Read {
            path: TargetPath::new(format!("{text}/file")),
            workspace: TargetPath::new(text),
            mode: ReadMode::File(Default::default()),
        };
        let mut running = connection.run(read, None, || {}).unwrap();
        let mut received = Vec::new();
        while let Some(event) = bounded(running.event()).await {
            if let ReadEvent::Bytes(chunk) = event {
                received.extend(chunk);
            }
        }
        assert_matches!(bounded(running.end()).await, Ok(Ok(ReadEnd::File { .. })));
        assert_eq!(received, bytes);
        drop(connection);
        let ended = bounded(worker).await.unwrap().unwrap();
        assert_eq!(ended, skyhook_worker::protocol::serve::Ended::Requested);
        tasks.close();
        bounded(tasks.wait()).await;
    }
}
