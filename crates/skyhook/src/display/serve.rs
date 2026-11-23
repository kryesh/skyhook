//! Serving the display interface over one connection.
use super::{Observation, local};
use bytes::Bytes;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use skyhook_base::limits::Unfinished;
use skyhook_display::codec;
use skyhook_display::identity::AgentId;
use skyhook_display::wire::{
    Assembler, CallId, Changed, ClientMessage, Greeting, Message, Outbox, Oversized, Posted,
    ServerMessage, SessionsRequest, StreamId, Versions, ViewerId, ViewerRequest, Violation,
    decoded, write,
};
use skyhook_display::{Missed, Refusal, Update};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio::task::{AbortHandle, JoinSet};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

/// How many updates of one stream wait to be sent at most. A stream whose connection is
/// slower than its session stops taking its session's updates meanwhile, and lags once
/// it misses more than the session keeps for it, as a viewer in-process that stops
/// reading does; its client then observes the session again.
const QUEUED_UPDATES: usize = 8;

/// Why a connection ended other than by its client leaving.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error(
        "a client speaking display version {} for {} sessions {} was refused: this server \
         speaks display version {} for {} sessions {}",
        client.display,
        client.product,
        client.sessions,
        server.display,
        server.product,
        server.sessions
    )]
    Mismatch { client: Versions, server: Versions },
    #[error(transparent)]
    Violation(#[from] Violation),
    #[error("the welcome is too large to send: {0}")]
    Oversized(#[from] Oversized),
}

/// Serve `sessions` to the client at the other end of a connection, which delivers its
/// frames on `incoming` and takes this end's on `outgoing`, until the client leaves or
/// `departure` says why the server ends the connection, which the client is told last.
/// What `changes` says changed of what the client's account holds is told it as it is
/// said: everything, where the connection fell behind it.
/// Calls are performed as they arrive, side by side, each once the sessions' host
/// admits it; each update stream is sent as the connection takes it, and one the
/// connection is too slow for lags alone. Everything the client opened is let go of as
/// the connection ends, as its last viewer leaving leaves a session it alone viewed.
/// Each stream then ends at once, with why its session closed if it has, and what the
/// streams ended with is sent before `outgoing` is closed, as far as it takes it.
///
/// The future is boxed, so whoever spawns it holds a type that is plainly `Send`.
pub fn serve<I, O>(
    sessions: local::Sessions,
    incoming: I,
    outgoing: O,
    departure: impl Future<Output = Refusal> + Send + 'static,
    changes: broadcast::Receiver<Changed>,
) -> Pin<Box<dyn Future<Output = Result<(), ServeError>> + Send>>
where
    I: Stream<Item = Bytes> + Unpin + Send + 'static,
    O: Sink<Bytes> + Unpin + Send + 'static,
{
    let ceiling = Unfinished::CONNECTION;
    let serving = serving(sessions, incoming, outgoing, (departure, changes), ceiling);
    Box::pin(serving)
}

/// [`serve`], each end holding at most `ceiling` of the messages the other has begun.
async fn serving<I, O>(
    sessions: local::Sessions,
    mut incoming: I,
    mut outgoing: O,
    (departure, mut changes): (impl Future<Output = Refusal>, broadcast::Receiver<Changed>),
    ceiling: Unfinished,
) -> Result<(), ServeError>
where
    I: Stream<Item = Bytes> + Unpin,
    O: Sink<Bytes> + Unpin,
{
    let mut departure = std::pin::pin!(departure);
    let mut assembler = Assembler::within(ceiling);
    let hello = loop {
        let frame = tokio::select! {
            frame = incoming.next() => frame,
            _ = &mut departure => None,
        };
        let Some(frame) = frame else {
            return Ok(());
        };
        if let Some(hello) = assembler.take(frame)? {
            break hello;
        }
    };
    let client: Versions = codec::decode(&hello).map_err(Violation::from)?;
    // A product not offered here is compared by the display version alone: the client is
    // then offered none of its sessions.
    let server = (sessions.versions(&client.product)).unwrap_or_else(|| Versions {
        display: skyhook_display::wire::VERSION,
        ..client.clone()
    });
    if client != server {
        let mismatch = Message::of(&Greeting::Mismatch(server.clone()));
        let _ = outgoing
            .send(mismatch.map_err(Violation::from)?.whole())
            .await;
        return Err(ServeError::Mismatch { client, server });
    }
    let outbox = Outbox::within(ceiling);
    let offered = sessions.offered();
    let welcome = Message::of(&Greeting::Welcome { offered });
    outbox.post(welcome.map_err(Violation::from)?, None, None)?;
    let mut served = Served::new(sessions, outbox.clone());
    let writing = write(&outbox, &mut outgoing);
    tokio::pin!(writing);
    let mut told = true;
    // A departure asked is told, whatever else is ready with it: the reads ending as the
    // server cuts the connection among them.
    let departed = loop {
        tokio::select! {
            biased;
            refusal = &mut departure => break Some(refusal),
            () = &mut writing => return Ok(()),
            changed = changes.recv(), if told => match changed {
                Ok(changed) => served.changed(&[changed]),
                Err(broadcast::error::RecvError::Lagged(_)) => served.changed(&Changed::EVERY),
                Err(broadcast::error::RecvError::Closed) => told = false,
            },
            frame = incoming.next() => {
                let Some(frame) = frame else {
                    break None;
                };
                if let Some(message) = assembler.take(frame)? {
                    served.dispatch(message)?;
                }
            }
            Some(done) = served.calls.join_next() => served.done(done),
        }
    };
    served.leave().await;
    let departed = departed.and_then(|why| Message::of(&ServerMessage::Departed(why)).ok());
    let _ = served.outbox.end(departed);
    writing.await;
    Ok(())
}

struct Served {
    sessions: local::Sessions,
    outbox: Outbox,
    viewers: HashMap<ViewerId, local::Viewer>,
    streams: HashMap<StreamId, Forwarding>,
    calls: JoinSet<(CallId, Done)>,
    running: HashMap<CallId, AbortHandle>,
    /// Cancelled once the connection ends, which ends every stream at once.
    leaving: CancellationToken,
    /// The notice of each kind of change last posted, in the order of `Changed::EVERY`:
    /// the client is told each kind at most once until it reads it.
    told: [Option<Posted>; Changed::EVERY.len()],
}

struct Forwarding {
    watch: mpsc::UnboundedSender<Option<AgentId>>,
    sending: AbortOnDropHandle<()>,
}

enum Done {
    Replied(Result<Vec<u8>, Refusal>),
    Opened(ViewerId, Result<local::Viewer, Refusal>),
}

impl Served {
    fn new(sessions: local::Sessions, outbox: Outbox) -> Self {
        Self {
            sessions,
            outbox,
            viewers: HashMap::new(),
            streams: HashMap::new(),
            calls: JoinSet::new(),
            running: HashMap::new(),
            leaving: CancellationToken::new(),
            told: Default::default(),
        }
    }

    /// Tell the client each of `changed` changed: in place of a notice of its kind it has
    /// not been sent yet.
    fn changed(&mut self, changed: &[Changed]) {
        for changed in changed {
            let at = Changed::EVERY.iter().position(|kind| kind == changed);
            let told = &mut self.told[at.expect("every kind is listed")];
            if let Some(pending) = told.take() {
                self.outbox.withdraw(pending);
            }
            let message = Message::of(&ServerMessage::Changed(*changed));
            let message = message.expect("a change notice encodes");
            let posted = self.outbox.post(message, None, None);
            *told = Some(posted.expect("a change notice fits a connection"));
        }
    }

    /// Let go of everything the client opened, the viewers its calls hold too, so that
    /// each session its front end held has closed; then end each stream, its ending
    /// posted. A call that finished first is answered: its reply exists.
    async fn leave(&mut self) {
        self.calls.abort_all();
        while let Some(done) = self.calls.join_next().await {
            self.done(done);
        }
        self.viewers.clear();
        self.leaving.cancel();
        for (_, forwarding) in self.streams.drain() {
            let _ = forwarding.sending.await;
        }
    }

    fn dispatch(&mut self, message: Bytes) -> Result<(), Violation> {
        match codec::decode(&message)? {
            ClientMessage::Sessions { call, request } => {
                let request = message.slice_ref(request);
                let sessions = self.sessions.clone();
                self.call(call, async move {
                    sessions.admit().await?;
                    let request: SessionsRequest = decoded(request).await?;
                    request.perform(&sessions).await
                });
            }
            ClientMessage::Viewer {
                call,
                viewer,
                request,
            } => {
                let request = message.slice_ref(request);
                let viewer = self.viewer(viewer);
                let sessions = self.sessions.clone();
                self.call(call, async move {
                    let viewer = viewer?;
                    sessions.admit().await?;
                    let request: ViewerRequest = decoded(request).await?;
                    viewer.ended()?;
                    request.perform(&viewer).await
                });
            }
            ClientMessage::Open {
                call,
                viewer,
                opening,
            } => {
                let opening = message.slice_ref(opening);
                let sessions = self.sessions.clone();
                let opened = async move {
                    let opened = async {
                        sessions.admit().await?;
                        sessions.open(decoded(opening).await?).await
                    };
                    (call, Done::Opened(viewer, opened.await))
                };
                let running = self.calls.spawn(opened);
                self.running.insert(call, running);
            }
            ClientMessage::Observe {
                call,
                viewer,
                stream,
            } => {
                let viewer = match self.viewer(viewer) {
                    Ok(viewer) => viewer,
                    Err(refusal) => {
                        self.reply(call, Err(refusal));
                        return Ok(());
                    }
                };
                let (watch, watched) = mpsc::unbounded_channel();
                let observed = (self.sessions.clone(), viewer);
                let (outbox, leaving) = (self.outbox.clone(), self.leaving.clone());
                let sending = forward(observed, call, stream, outbox, watched, leaving);
                let sending = AbortOnDropHandle::new(tokio::spawn(sending));
                let forwarding = Forwarding { watch, sending };
                if self.streams.insert(stream, forwarding).is_some() {
                    return Err(Violation("a stream observed twice".to_owned()));
                }
            }
            ClientMessage::Watch { stream, agent } => {
                if let Some(forwarding) = self.streams.get(&stream) {
                    let _ = forwarding.watch.send(agent);
                }
            }
            ClientMessage::Unobserve { stream } => drop(self.streams.remove(&stream)),
            ClientMessage::Leave { viewer } => drop(self.viewers.remove(&viewer)),
            ClientMessage::Cancel { call } => {
                if let Some(running) = self.running.remove(&call) {
                    running.abort();
                }
            }
        }
        Ok(())
    }

    fn viewer(&self, viewer: ViewerId) -> Result<local::Viewer, Refusal> {
        self.viewers.get(&viewer).cloned().ok_or(Refusal::NoViewer)
    }

    fn call(
        &mut self,
        call: CallId,
        replied: impl Future<Output = Result<Vec<u8>, Refusal>> + Send + 'static,
    ) {
        let running = self
            .calls
            .spawn(async move { (call, Done::Replied(replied.await)) });
        self.running.insert(call, running);
    }

    /// Send what a call came to, unless it was aborted or its client gave up on it.
    fn done(&mut self, joined: Result<(CallId, Done), tokio::task::JoinError>) {
        let Ok((call, done)) = joined else {
            return;
        };
        if self.running.remove(&call).is_none() {
            return;
        }
        let reply = match done {
            Done::Replied(reply) => reply,
            Done::Opened(id, opened) => opened.and_then(|viewer| {
                let opened = (viewer.facts(), viewer.entry());
                let opened = codec::encode(&opened)?;
                self.viewers.insert(id, viewer);
                Ok(opened)
            }),
        };
        self.reply(call, reply);
    }

    fn reply(&self, call: CallId, reply: Result<Vec<u8>, Refusal>) {
        replied(&self.outbox, call, reply);
    }
}

fn replied(outbox: &Outbox, call: CallId, reply: Result<Vec<u8>, Refusal>) {
    let refused = |refusal| {
        let refused = Message::of(&ServerMessage::Refused { call, refusal });
        refused.expect("a refusal encodes")
    };
    let message = match reply {
        Ok(reply) => Message::of(&ServerMessage::Replied {
            call,
            reply: &reply,
        }),
        Err(refusal) => Ok(refused(refusal)),
    };
    let message = message.unwrap_or_else(|error| refused(error.into()));
    if let Err(Oversized { ceiling }) = outbox.post(message, None, None) {
        let posted = outbox.post(refused(Refusal::Unreplied(ceiling)), None, None);
        posted.expect("a refusal fits a connection");
    }
}

/// Observe `viewer`'s session for `call`, once `sessions` admit it, and send what
/// follows its snapshot on `stream`, presenting the agent `watched` names, until the
/// stream ends, or at once once `leaving` is cancelled: an observation not yet
/// established then is not answered, and only an established stream posts its ending.
/// The stream holds nothing of the viewer, which its client may leave while it keeps
/// the stream.
async fn forward(
    (sessions, viewer): (local::Sessions, local::Viewer),
    call: CallId,
    stream: StreamId,
    outbox: Outbox,
    mut watched: mpsc::UnboundedReceiver<Option<AgentId>>,
    leaving: CancellationToken,
) {
    let observed = async {
        sessions.admit().await?;
        viewer.observe().await
    };
    let observed = tokio::select! {
        biased;
        () = leaving.cancelled() => return,
        observed = observed => observed,
    };
    drop(viewer);
    let Observation {
        snapshot,
        mut updates,
    } = match observed {
        Ok(observation) => observation,
        Err(refusal) => return replied(&outbox, call, Err(refusal)),
    };
    replied(
        &outbox,
        call,
        codec::encode(&snapshot).map_err(Refusal::from),
    );
    drop(snapshot);
    let queued = Arc::new(Semaphore::new(QUEUED_UPDATES));
    // A place for the next update, taken before it is read: a stream whose client is
    // behind reads nothing meanwhile, and its next read has all that streamed since.
    // None once the connection ends, as nothing waits on the client then.
    let place = async || {
        tokio::select! {
            held = queued.clone().acquire_owned() => Some(held.expect("never closed")),
            () = leaving.cancelled() => None,
        }
    };
    let send = |update: Update, held| {
        let message = Message::of(&ServerMessage::Update { stream, update });
        let posted = outbox.post(message.ok()?, Some(stream.0), Some(held));
        posted.ok().map(drop)
    };
    let left = |updates: &mut super::Updates| match updates.try_recv() {
        Err(Missed::Closed(closure)) => Missed::Closed(closure),
        _ => Missed::Disconnected,
    };
    let missed = loop {
        let Some(held) = place().await else {
            break left(&mut updates);
        };
        let sent = tokio::select! {
            biased;
            () = leaving.cancelled() => break left(&mut updates),
            agent = watched.recv() => {
                let Some(agent) = agent else {
                    return;
                };
                drop(held);
                let mut sent = Some(());
                for streamed in updates.watch(agent.as_ref()) {
                    let Some(held) = place().await else {
                        break;
                    };
                    sent = send(Update::Response(streamed), held);
                    if sent.is_none() {
                        break;
                    }
                }
                sent
            }
            update = updates.recv() => match update {
                Ok(update) => send(update, held),
                Err(missed) => break missed,
            },
        };
        // What cannot cross ends the stream: observed again, it would only end again.
        if sent.is_none() {
            break Missed::Disconnected;
        }
    };
    let ended = Message::of(&ServerMessage::Ended { stream, missed });
    let posted = outbox.post(ended.expect("an end encodes"), Some(stream.0), None);
    posted.expect("an end fits a connection");
}

#[cfg(test)]
pub(in crate::display) mod tests {
    use super::*;
    use crate::display::local::tests::{ended, new, opening, sessions};
    use crate::display::ops::prompts::tests::next;
    use crate::display::{Sessions, Viewer};
    use crate::tests::bounded;
    use futures_util::{sink, stream};
    use skyhook_base::limits::MESSAGE_BYTES;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::session::{RuntimeEvent, SessionEvent};
    use skyhook_display::{Closure, Note, Noted, Opening, SetTitle, StartScript, Title, remote};
    use tokio::task::JoinHandle;

    /// Notices of changes none of which is ever told.
    pub(in crate::display) fn unchanged() -> broadcast::Receiver<Changed> {
        broadcast::channel(1).1
    }

    /// One direction of a connection in memory, its frames passing one at a time as
    /// the test lets them.
    pub(in crate::display) struct Gate {
        passes: Arc<Semaphore>,
        /// The first byte of each frame that passed, as it does.
        passed: mpsc::UnboundedReceiver<u8>,
    }

    impl Gate {
        /// A gate letting every frame pass, and the ends of its direction.
        pub(in crate::display) fn new() -> (
            Self,
            impl Sink<Bytes> + Unpin + Send + 'static,
            impl Stream<Item = Bytes> + Unpin + Send + 'static,
        ) {
            let (sent, mut arriving) = mpsc::channel::<Bytes>(1);
            let (passing, received) = mpsc::channel::<Bytes>(1);
            let passes = Arc::new(Semaphore::new(Semaphore::MAX_PERMITS));
            let (told, passed) = mpsc::unbounded_channel();
            let gate = passes.clone();
            tokio::spawn(async move {
                while let Some(frame) = arriving.recv().await {
                    gate.acquire().await.unwrap().forget();
                    let _ = told.send(frame[0]);
                    if passing.send(frame).await.is_err() {
                        return;
                    }
                }
            });
            let sink = sink::unfold(sent, async |sent, frame| {
                sent.send(frame).await.map(|()| sent)
            });
            let stream = stream::unfold(received, async |mut received| {
                Some((received.recv().await?, received))
            });
            let gate = Self { passes, passed };
            (gate, Box::pin(sink), Box::pin(stream))
        }

        /// Let no more frames pass, and forget those that did.
        pub(in crate::display) fn hold(&mut self) {
            self.passes.forget_permits(Semaphore::MAX_PERMITS);
            while self.passed.try_recv().is_ok() {}
        }

        /// Let `frames` more pass.
        pub(in crate::display) fn release(&self, frames: usize) {
            self.passes.add_permits(frames);
        }

        /// The first byte of the next frame that passes.
        pub(in crate::display) async fn passed(&mut self) -> u8 {
            bounded(self.passed.recv()).await.unwrap()
        }
    }

    /// A client of some sessions through a connection in memory, its directions gated.
    pub(in crate::display) struct Wired {
        pub(in crate::display) client: Sessions,
        pub(in crate::display) to_server: Gate,
        pub(in crate::display) to_client: Gate,
        pub(in crate::display) serving: JoinHandle<Result<(), ServeError>>,
        pub(in crate::display) work: JoinHandle<Option<Refusal>>,
        /// What the server tells the client changed.
        pub(in crate::display) changes: broadcast::Sender<Changed>,
    }

    /// A client of `sessions` through a connection.
    pub(in crate::display) async fn wired(sessions: &local::Sessions) -> Wired {
        wired_within(sessions, Unfinished::CONNECTION).await
    }

    /// [`wired`], each end holding at most `ceiling` of the messages the other has begun.
    pub(in crate::display) async fn wired_within(
        sessions: &local::Sessions,
        ceiling: Unfinished,
    ) -> Wired {
        let (to_server, client_out, server_in) = Gate::new();
        let (to_client, server_out, client_in) = Gate::new();
        let (changes, told) = broadcast::channel(1024);
        let serving = serving(
            sessions.clone(),
            server_in,
            server_out,
            (std::future::pending(), told),
            ceiling,
        );
        let serving = tokio::spawn(serving);
        let host = &sessions.offered()[0].profile.host;
        let versions = sessions.versions(host).unwrap();
        let client = remote::Sessions::within(client_in, client_out, ceiling, versions);
        let (client, work) = bounded(client).await.unwrap();
        let work = tokio::spawn(work);
        let client = Sessions::Remote(client);
        Wired {
            client,
            to_server,
            to_client,
            serving,
            work,
            changes,
        }
    }

    /// What a connection reading nothing is told changed is held as one notice of each
    /// kind: once it reads again it is told each kind once, and then what changes after.
    #[tokio::test]
    async fn a_connection_reading_nothing_holds_one_notice_of_each_kind() {
        let root = tempfile::tempdir().unwrap();
        let mut wired = wired(&sessions(root.path())).await;
        let Sessions::Remote(client) = &wired.client else {
            unreachable!("a wired client is remote");
        };
        let mut told = client.changes();
        wired.to_client.hold();
        let flood = [Changed::Configuration, Changed::Machines, Changed::Sessions];
        for _ in 0..100 {
            for changed in flood {
                wired.changes.send(changed).unwrap();
            }
        }
        // Every notice is taken by the connection, which sends none of them yet.
        bounded(async {
            while !wired.changes.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        wired.to_client.release(1 << 20);
        // A reply posted after them comes after them.
        bounded(wired.client.call(skyhook_display::List))
            .await
            .unwrap();
        let mut kinds = Vec::new();
        while let Ok(changed) = told.try_recv() {
            kinds.push(changed);
        }
        // Those already on their way, written past the server's outbox before the gate
        // shut (one waiting at the gate, one in its channel, one with the writer), and one
        // of each kind.
        assert!(kinds.len() <= 3 + Changed::EVERY.len(), "{kinds:?}");
        assert!(
            Changed::EVERY.iter().all(|kind| kinds.contains(kind)),
            "{kinds:?}"
        );
    }

    /// Another viewer of `viewer`'s session, through `sessions`.
    pub(in crate::display) async fn joined(sessions: &Sessions, viewer: &local::Viewer) -> Viewer {
        let session = viewer.facts().id;
        bounded(sessions.open(Opening::resume(session, Attended)))
            .await
            .unwrap()
    }

    /// A message larger than a frame crosses whole, and a call sent while its pieces are
    /// held is answered, and the update it makes arrives, between them.
    #[tokio::test]
    async fn a_large_message_crosses_whole_as_others_go_between_its_pieces() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let local = new(&sessions).await;
        let mut wired = wired(&sessions).await;
        let viewer = joined(&wired.client, &local).await;
        let mut updates = bounded(viewer.observe()).await.unwrap().updates;
        wired.to_server.hold();
        let source = format!("// {}\nreturn 1;", "x".repeat(16 * MESSAGE_BYTES));
        let script = tokio::spawn({
            let viewer = viewer.clone();
            async move { viewer.call(StartScript { source }).await }
        });
        wired.to_server.release(1);
        // A frame whole is tagged 0; the script's first is a piece.
        assert_ne!(wired.to_server.passed().await, 0);
        let note = Note {
            agent: viewer.facts().root.clone(),
            message: "between".to_owned(),
        };
        let noted = tokio::spawn({
            let viewer = viewer.clone();
            async move { viewer.call(note).await }
        });
        let mut pieces = 1;
        loop {
            wired.to_server.release(1);
            match wired.to_server.passed().await {
                0 => break,
                _ => pieces += 1,
            }
        }
        assert_eq!(bounded(noted).await.unwrap().unwrap(), Noted::Journaled);
        let status = |event| match event {
            RuntimeEvent::Record(record) => match &record.event {
                SessionEvent::Status { message } => Some(message.clone()),
                _ => None,
            },
            _ => None,
        };
        assert_eq!(next(&mut updates, status).await, "between");
        assert!(pieces < 16 && !script.is_finished());
        wired.to_server.release(Semaphore::MAX_PERMITS / 2);
        bounded(script).await.unwrap().unwrap();
        local.session().shutdown().await.unwrap();
    }

    /// A viewer whose connection takes nothing lags alone, while a viewer on another
    /// connection keeps up; observed again, it goes on from the session as it is.
    #[tokio::test]
    async fn a_slow_connection_lags_alone_and_its_viewer_observes_again() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let local = new(&sessions).await;
        let (mut slow, fast) = (wired(&sessions).await, wired(&sessions).await);
        let lagging = joined(&slow.client, &local).await;
        let keeping = joined(&fast.client, &local).await;
        let mut lagged = bounded(lagging.observe()).await.unwrap().updates;
        let mut kept = bounded(keeping.observe()).await.unwrap().updates;
        slow.to_client.hold();
        let store = local.session().store();
        let publish = || {
            let agent = local.facts().root.clone();
            store.post(RuntimeEvent::TurnCompleted { agent });
            store.revision()
        };
        // More than the session keeps for a viewer that takes none of it.
        for _ in 0..2048 {
            let published = publish();
            let Update::Event(taken) = bounded(kept.recv()).await.unwrap() else {
                panic!("the session published an event");
            };
            assert_eq!(taken.revision, published);
        }
        slow.to_client.release(Semaphore::MAX_PERMITS / 2);
        let missed = async {
            loop {
                if let Err(missed) = lagged.recv().await {
                    return missed;
                }
            }
        };
        assert_eq!(bounded(missed).await, Missed::Lagged);
        let Observation {
            snapshot,
            mut updates,
        } = bounded(lagging.observe()).await.unwrap();
        assert_eq!(snapshot.revision, store.revision());
        let published = publish();
        let Update::Event(next) = bounded(updates.recv()).await.unwrap() else {
            panic!("the session published an event");
        };
        assert_eq!(next.revision, published);
        local.session().shutdown().await.unwrap();
    }

    /// A viewer through a connection leaving releases its seat, though its client keeps
    /// the stream it observed: its settled session, which nobody else views, closes, and
    /// that stream ends, told why.
    #[tokio::test]
    async fn a_remote_viewer_left_is_released_though_its_stream_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let wired = wired(&sessions).await;
        let viewer = bounded(wired.client.open(opening(&sessions).await)).await;
        let viewer = viewer.unwrap();
        let mut kept = bounded(viewer.observe()).await.unwrap().updates;
        drop(viewer);
        assert_eq!(ended(&mut kept).await, Missed::Closed(Closure::Stopped));
    }

    /// A reply larger than its connection carries is refused as that call's answer in
    /// its place, and the connection carries on.
    #[tokio::test]
    async fn a_reply_larger_than_its_connection_carries_is_refused_alone() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let local = new(&sessions).await;
        let ceiling = Unfinished {
            bytes: 64 * 1024,
            ..Unfinished::CONNECTION
        };
        let wired = wired_within(&sessions, ceiling).await;
        let viewer = joined(&wired.client, &local).await;
        let title = "x".repeat(ceiling.bytes);
        bounded(local.call(SetTitle { title })).await.unwrap();
        let refused = bounded(viewer.call(Title)).await.unwrap_err();
        assert!(matches!(refused, Refusal::Unreplied(_)), "{refused}");
        let note = Note {
            agent: viewer.facts().root.clone(),
            message: "after it".to_owned(),
        };
        assert_eq!(bounded(viewer.call(note)).await.unwrap(), Noted::Journaled);
        local.session().shutdown().await.unwrap();
    }

    /// Ends whose sessions differ do not talk: a server answers a client reading another
    /// number of a product it serves with its own and ends the connection, and a client
    /// a server answers so stops; each says the product and both ends' numbers.
    #[tokio::test]
    async fn ends_of_different_sessions_stop_naming_both() {
        use crate::display::{ServeError, local::tests::sessions, serve::tests::Gate};
        use futures_util::{SinkExt, StreamExt};
        use skyhook_display::remote;
        let root = tempfile::tempdir().unwrap();
        let served = sessions(root.path());
        let ours = served.versions(&served.offered()[0].profile.host).unwrap();
        let other = Versions {
            sessions: ours.sessions + 1,
            ..ours.clone()
        };
        let named = |said: String| {
            let product = ours.product.as_str();
            let both = [ours.sessions, other.sessions].map(|n| format!("{product} sessions {n}"));
            assert!(both.iter().all(|number| said.contains(number)), "{said}");
        };
        let (_, mut client_out, server_in) = Gate::new();
        let (_, server_out, mut client_in) = Gate::new();
        let serving = tokio::spawn(serve(
            served,
            server_in,
            server_out,
            std::future::pending(),
            unchanged(),
        ));
        let hello = Message::of(&other).unwrap().whole();
        assert!(client_out.send(hello).await.is_ok());
        let answer = bounded(client_in.next()).await.unwrap();
        let Greeting::Mismatch(server) = codec::decode(&answer[1..]).unwrap() else {
            panic!("a server reading other sessions answers with its own");
        };
        assert_eq!(server, ours);
        let refused = bounded(serving).await.unwrap().unwrap_err();
        assert!(matches!(&refused, ServeError::Mismatch { client, .. } if *client == other));
        named(refused.to_string());

        let (_, client_out, mut server_in) = Gate::new();
        let (_, mut server_out, client_in) = Gate::new();
        let connecting = tokio::spawn(remote::Sessions::connect(
            client_in,
            client_out,
            ours.clone(),
        ));
        bounded(server_in.next()).await.unwrap();
        let mismatch = Message::of(&Greeting::Mismatch(other.clone())).unwrap();
        assert!(server_out.send(mismatch.whole()).await.is_ok());
        named(
            bounded(connecting)
                .await
                .unwrap()
                .err()
                .unwrap()
                .to_string(),
        );
    }

    /// A reply the server posted before it departs answers its call, though the
    /// departure is posted while the reply's pieces are still on their way; the client's
    /// connection then ends with the departure's reason.
    #[tokio::test]
    async fn a_reply_posted_before_the_departure_answers_its_call() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let local = new(&sessions).await;
        let (_to_server, client_out, server_in) = Gate::new();
        let (mut to_client, server_out, client_in) = Gate::new();
        let (depart, departure) = tokio::sync::oneshot::channel::<Refusal>();
        let departure = async move { departure.await.unwrap() };
        let ceiling = Unfinished::CONNECTION;
        let served = serving(
            sessions.clone(),
            server_in,
            server_out,
            (departure, unchanged()),
            ceiling,
        );
        let serving = tokio::spawn(served);
        let host = &sessions.offered()[0].profile.host;
        let versions = sessions.versions(host).unwrap();
        let client = remote::Sessions::within(client_in, client_out, ceiling, versions);
        let (client, work) = bounded(client).await.unwrap();
        let work = tokio::spawn(work);
        let client = Sessions::Remote(client);
        let viewer = joined(&client, &local).await;
        let title = "x".repeat(16 * MESSAGE_BYTES);
        bounded(local.call(SetTitle { title })).await.unwrap();
        to_client.hold();
        let asked = tokio::spawn({
            let viewer = viewer.clone();
            async move { viewer.call(Title).await }
        });
        to_client.release(1);
        // The reply's first piece: the reply is posted whole by now.
        assert_eq!(to_client.passed().await, 1);
        depart.send(Refusal::SignedOut).unwrap();
        to_client.release(Semaphore::MAX_PERMITS / 2);
        let answered = bounded(asked).await.unwrap();
        bounded(serving).await.unwrap().unwrap();
        assert!(answered.is_ok(), "answered {:?}", answered.err());
        assert_eq!(bounded(work).await.unwrap(), Some(Refusal::SignedOut));
        local.session().shutdown().await.unwrap();
    }

    /// An observation still being admitted as its connection departs is refused with the
    /// departure, as every other call unanswered then is, though it is admitted after.
    #[tokio::test]
    async fn an_observation_being_admitted_as_its_connection_departs_is_refused_with_it() {
        use crate::display::local::tests::{Admission, admitting};
        let root = tempfile::tempdir().unwrap();
        let admission = Arc::new(Admission {
            entered: tokio::sync::Notify::new(),
            permits: Semaphore::new(1),
        });
        let sessions = admitting(root.path(), admission.clone());
        let local = new(&sessions).await;
        let (_to_server, client_out, server_in) = Gate::new();
        let (_to_client, server_out, client_in) = Gate::new();
        let (depart, departure) = tokio::sync::oneshot::channel::<()>();
        let (taken, departing) = tokio::sync::oneshot::channel();
        let departure = async move {
            departure.await.unwrap();
            taken.send(()).unwrap();
            Refusal::SignedOut
        };
        let ceiling = Unfinished::CONNECTION;
        let served = serving(
            sessions.clone(),
            server_in,
            server_out,
            (departure, unchanged()),
            ceiling,
        );
        let serving = tokio::spawn(served);
        let host = &sessions.offered()[0].profile.host;
        let versions = sessions.versions(host).unwrap();
        let client = remote::Sessions::within(client_in, client_out, ceiling, versions);
        let (client, work) = bounded(client).await.unwrap();
        let work = tokio::spawn(work);
        let viewer = joined(&Sessions::Remote(client), &local).await;
        // The join took the one permit; the observation waits for another.
        bounded(admission.entered.notified()).await;
        let observation = tokio::spawn(async move { viewer.observe().await });
        bounded(admission.entered.notified()).await;
        depart.send(()).unwrap();
        bounded(departing).await.unwrap();
        admission.permits.add_permits(1);
        let observed = bounded(observation).await.unwrap();
        assert_eq!(observed.err(), Some(Refusal::SignedOut));
        bounded(serving).await.unwrap().unwrap();
        assert_eq!(bounded(work).await.unwrap(), Some(Refusal::SignedOut));
        local.session().shutdown().await.unwrap();
    }

    /// What a connection to the sessions under `root` serves, and the outbox it posts to.
    fn served(root: &std::path::Path) -> (Served, Outbox) {
        let outbox = Outbox::within(Unfinished::CONNECTION);
        (Served::new(sessions(root), outbox.clone()), outbox)
    }

    /// The first message `outbox` writes once it ends.
    async fn first_written(outbox: &Outbox) -> Bytes {
        let (frames, mut written) = mpsc::unbounded_channel();
        let mut sink = Box::pin(sink::unfold(frames, async |frames, frame| {
            frames.send(frame).map(|()| frames)
        }));
        let _ = outbox.end(None);
        write(outbox, &mut sink).await;
        let frame = written.try_recv().expect("a message is written");
        let assembled = Assembler::within(Unfinished::CONNECTION).take(frame);
        assembled.unwrap().expect("a message is whole in its frame")
    }

    /// A call whose work finished as its connection departs is answered: its reply is
    /// posted ahead of the departure, not dropped with the calls still running.
    #[tokio::test]
    async fn a_call_finished_as_its_connection_departs_is_answered() {
        let root = tempfile::tempdir().unwrap();
        let (mut served, outbox) = served(root.path());
        let call: CallId = codec::decode(&codec::encode(&1u64).unwrap()).unwrap();
        let (finished, finishing) = tokio::sync::oneshot::channel();
        served.call(call, async move {
            let _ = finished.send(());
            Ok(b"done".to_vec())
        });
        // On this runtime's one thread, the call has returned once its signal is read.
        bounded(finishing).await.unwrap();
        served.leave().await;
        let message = first_written(&outbox).await;
        let replied = codec::decode(&message).unwrap();
        let ServerMessage::Replied {
            call: answered,
            reply,
        } = replied
        else {
            panic!("the finished call is answered");
        };
        assert_eq!((answered, reply), (call, &b"done"[..]));
    }

    /// An opening that does not decode is refused as undecodable, as any request that does
    /// not is, and the connection goes on.
    #[tokio::test]
    async fn an_opening_that_does_not_decode_is_refused_alone() {
        let root = tempfile::tempdir().unwrap();
        let (mut served, outbox) = served(root.path());
        let named = codec::encode(&1u64).unwrap();
        let unread = codec::encode(&"not an opening").unwrap();
        let open = ClientMessage::Open {
            call: codec::decode(&named).unwrap(),
            viewer: codec::decode(&named).unwrap(),
            opening: &unread,
        };
        served
            .dispatch(Bytes::from(codec::encode(&open).unwrap()))
            .unwrap();
        let done = bounded(served.calls.join_next()).await.unwrap();
        served.done(done);
        let message = first_written(&outbox).await;
        let refused = codec::decode(&message).unwrap();
        let ServerMessage::Refused { refusal, .. } = refused else {
            panic!("the opening is refused");
        };
        assert!(matches!(refusal, Refusal::Undecodable(_)), "{refusal:?}");
    }

    /// A departure asked as the connection's reads end, as a stopping server cuts them,
    /// is told to the client before the connection closes.
    #[tokio::test]
    async fn a_departure_asked_as_the_reads_end_is_told() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let ceiling = Unfinished::CONNECTION;
        let (to_server, arriving) = mpsc::unbounded_channel::<Bytes>();
        let incoming = Box::pin(stream::unfold(arriving, async |mut arriving| {
            Some((arriving.recv().await?, arriving))
        }));
        let (frames, mut written) = mpsc::unbounded_channel();
        let outgoing = Box::pin(sink::unfold(frames, async |frames, frame| {
            frames.send(frame).map(|()| frames)
        }));
        let (depart, departure) = tokio::sync::oneshot::channel::<Refusal>();
        let departure = async move { departure.await.unwrap() };
        let served = serving(
            sessions.clone(),
            incoming,
            outgoing,
            (departure, unchanged()),
            ceiling,
        );
        let serving = tokio::spawn(served);
        let host = &sessions.offered()[0].profile.host;
        let hello = Message::of(&sessions.versions(host).unwrap()).unwrap();
        to_server.send(hello.whole()).unwrap();
        // The welcome is written from inside the serving loop.
        bounded(written.recv()).await.unwrap();
        depart.send(Refusal::SignedOut).unwrap();
        drop(to_server);
        bounded(serving).await.unwrap().unwrap();
        let mut assembler = Assembler::within(ceiling);
        let mut departed = None;
        while let Ok(frame) = written.try_recv() {
            if let Some(message) = assembler.take(frame).unwrap()
                && let ServerMessage::Departed(why) = codec::decode(&message).unwrap()
            {
                departed = Some(why);
            }
        }
        assert_eq!(departed, Some(Refusal::SignedOut));
    }
}
