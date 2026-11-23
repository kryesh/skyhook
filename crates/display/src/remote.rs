//! The interface performed by another process, at the other end of a connection that
//! serves it.
use super::wire::{
    Assembler, CallId, Changed, ClientMessage, Greeting, Message, Outbox, Oversized, Posted,
    ServerMessage, SessionsRequest, StreamId, Versions, ViewerId, ViewerRequest, Violation,
    decoded, write,
};
use super::{
    Draft, DraftCatalog, Entry, Missed, Offered, Opening, Operation, Refusal, Update, ViewerFacts,
    codec,
};
use crate::identity::AgentId;
use crate::product::form::ScopeForm;
use crate::session::ObservationSnapshot;
use bytes::Bytes;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use skyhook_base::limits::Unfinished;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, broadcast, oneshot};
use tokio_util::sync::{CancellationToken, DropGuard};

/// How many updates of one stream this end keeps that its viewer has not taken: past
/// that the stream lags, as one in the serving process does.
const KEPT_UPDATES: usize = 1024;

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error(
        "this client speaks display version {} for {} sessions {}, the server display \
         version {} for {} sessions {}",
        client.display,
        client.product,
        client.sessions,
        server.display,
        server.product,
        server.sessions
    )]
    Mismatch { client: Versions, server: Versions },
    #[error("the connection ended before the server answered")]
    Lost,
    #[error(transparent)]
    Violation(#[from] Violation),
}

/// What a front end makes of a draft's scope form before it shows and sends it.
type Fill = dyn Fn(&mut ScopeForm) + Send + Sync;

/// The sessions another process serves. Clones share the connection, which ends once
/// every clone and every viewer and stream opened through it is gone.
#[derive(Clone)]
pub struct Sessions {
    connection: Arc<Connection>,
    offered: Vec<Offered>,
    /// What this end shows and sends of a new session's scope form, made from the form a
    /// draft is offered.
    fill: Option<Arc<Fill>>,
}

struct Connection {
    awaited: Arc<Awaited>,
    outbox: Outbox,
    next: AtomicU64,
    /// What the server said changed, for whoever follows it.
    changed: broadcast::Sender<Changed>,
    /// Ends the connection's work once the last handle is gone.
    _running: DropGuard,
}

#[derive(Default)]
struct Awaited(Mutex<Pending>);

#[derive(Default)]
struct Pending {
    /// Why the connection ends, once the server said or it ended: no call is made from
    /// then on.
    lost: Option<Refusal>,
    calls: HashMap<CallId, oneshot::Sender<Result<Bytes, Refusal>>>,
    streams: HashMap<StreamId, Arc<Inbox>>,
}

/// Loses the connection as the work holding it ends: completed, or let go by its host
/// before or while it ran.
struct Lost(Arc<Awaited>);

impl Drop for Lost {
    fn drop(&mut self) {
        drop(self.0.lose());
    }
}

impl Awaited {
    /// The connection ended: each call still awaited is refused with why the server said
    /// it ends the connection, if it said, and each stream ends. Returns what the server
    /// said, none where it said nothing.
    fn lose(&self) -> Option<Refusal> {
        let mut pending = self.0.lock().unwrap();
        let departed = pending.lost.clone();
        let why = pending.lost.get_or_insert(Refusal::Disconnected).clone();
        for (_, call) in pending.calls.drain() {
            let _ = call.send(Err(why.clone()));
        }
        for (_, inbox) in pending.streams.drain() {
            inbox.end(Missed::Disconnected);
        }
        departed
    }

    /// Why the server ends the connection: no call is made from now on, and one it
    /// answers before the connection ends keeps its answer.
    fn depart(&self, why: Refusal) {
        self.0.lock().unwrap().lost.get_or_insert(why);
    }

    fn expect(&self, call: CallId) -> Result<oneshot::Receiver<Result<Bytes, Refusal>>, Refusal> {
        let mut pending = self.0.lock().unwrap();
        if let Some(lost) = &pending.lost {
            return Err(lost.clone());
        }
        let (reply, replied) = oneshot::channel();
        pending.calls.insert(call, reply);
        Ok(replied)
    }

    fn answer(&self, call: CallId, reply: Result<Bytes, Refusal>) {
        let waiting = self.0.lock().unwrap().calls.remove(&call);
        if let Some(waiting) = waiting {
            let _ = waiting.send(reply);
        }
    }

    fn inbox(&self, stream: StreamId) -> Result<Arc<Inbox>, Refusal> {
        let mut pending = self.0.lock().unwrap();
        if let Some(lost) = &pending.lost {
            return Err(lost.clone());
        }
        let inbox = Arc::new(Inbox::default());
        pending.streams.insert(stream, inbox.clone());
        Ok(inbox)
    }

    fn stream(&self, stream: StreamId) -> Option<Arc<Inbox>> {
        self.0.lock().unwrap().streams.get(&stream).cloned()
    }
}

#[derive(Default)]
struct Inbox {
    held: Mutex<Held>,
    arrived: Notify,
}

#[derive(Default)]
struct Held {
    updates: VecDeque<Update>,
    ended: Option<Missed>,
}

impl Inbox {
    /// Keep `update` for the viewer. Whether the stream lagged instead.
    fn deliver(&self, update: Update) -> bool {
        let mut held = self.held.lock().unwrap();
        if held.ended.is_some() {
            return false;
        }
        let lagged = held.updates.len() >= KEPT_UPDATES;
        match lagged {
            true => {
                held.updates.clear();
                held.ended = Some(Missed::Lagged);
            }
            false => held.updates.push_back(update),
        }
        drop(held);
        self.arrived.notify_one();
        lagged
    }

    fn end(&self, missed: Missed) {
        self.held.lock().unwrap().ended.get_or_insert(missed);
        self.arrived.notify_one();
    }

    fn take(&self) -> Option<Result<Update, Missed>> {
        let mut held = self.held.lock().unwrap();
        match held.updates.pop_front() {
            Some(update) => Some(Ok(update)),
            None => held.ended.map(Err),
        }
    }
}

impl Sessions {
    /// The sessions served at the other end of a connection, which delivers its frames
    /// on `incoming` and takes this end's on `outgoing`, to a client that speaks `client`,
    /// and the connection's work: reading and writing it, which the host runs until it
    /// completes, once the connection is lost or every handle to it is gone, with why the
    /// server said it ended the connection, none where it said nothing. Letting the work
    /// go loses the connection.
    pub async fn connect<I, O>(
        incoming: I,
        outgoing: O,
        client: Versions,
    ) -> Result<(Self, impl Future<Output = Option<Refusal>> + use<I, O>), ConnectError>
    where
        I: Stream<Item = Bytes> + Unpin,
        O: Sink<Bytes> + Unpin,
    {
        let ceiling = Unfinished::CONNECTION;
        Self::within(incoming, outgoing, ceiling, client).await
    }

    /// [`connect`](Self::connect), each end holding at most `ceiling` of the messages
    /// the other has begun.
    pub async fn within<I, O>(
        mut incoming: I,
        mut outgoing: O,
        ceiling: Unfinished,
        client: Versions,
    ) -> Result<(Self, impl Future<Output = Option<Refusal>> + use<I, O>), ConnectError>
    where
        I: Stream<Item = Bytes> + Unpin,
        O: Sink<Bytes> + Unpin,
    {
        let hello = Message::of(&client).map_err(Violation::from)?;
        if outgoing.send(hello.whole()).await.is_err() {
            return Err(ConnectError::Lost);
        }
        let mut assembler = Assembler::within(ceiling);
        let greeting = loop {
            let frame = incoming.next().await.ok_or(ConnectError::Lost)?;
            if let Some(greeting) = assembler.take(frame)? {
                break greeting;
            }
        };
        let offered = match codec::decode(&greeting).map_err(Violation::from)? {
            Greeting::Welcome { offered } => offered,
            Greeting::Mismatch(server) => return Err(ConnectError::Mismatch { client, server }),
        };
        let awaited = Arc::new(Awaited::default());
        let outbox = Outbox::within(ceiling);
        let stop = CancellationToken::new();
        let (changed, _) = broadcast::channel(16);
        let running = {
            let (lost, outbox, stop) = (Lost(awaited.clone()), outbox.clone(), stop.clone());
            let changed = changed.clone();
            async move {
                let Lost(awaited) = &lost;
                tokio::select! {
                    biased;
                    () = stop.cancelled() => {}
                    _ = read(&mut incoming, assembler, (awaited, &changed), &outbox) => {}
                    () = write(&outbox, &mut outgoing) => {}
                }
                awaited.lose()
            }
        };
        let connection = Arc::new(Connection {
            awaited,
            outbox,
            next: AtomicU64::new(0),
            changed,
            _running: stop.drop_guard(),
        });
        let sessions = Self {
            connection,
            offered,
            fill: None,
        };
        Ok((sessions, running))
    }

    pub fn offered(&self) -> &[Offered] {
        &self.offered
    }

    /// What the server says changed of what the connection's account holds, from now
    /// on: one that falls behind misses what it did not take, and is to ask everything
    /// again.
    pub fn changes(&self) -> broadcast::Receiver<Changed> {
        self.connection.changed.subscribe()
    }

    /// These sessions, each draft's scope form as `fill` makes it: what a front end shows
    /// and sends of a new session's scope, not what the server offers.
    pub fn filled(self, fill: impl Fn(&mut ScopeForm) + Send + Sync + 'static) -> Self {
        let fill = Some(Arc::new(fill) as Arc<Fill>);
        Self { fill, ..self }
    }

    /// What a new session opened as `draft` says would be offered, its scope form as this
    /// end fills it.
    pub async fn catalog(&self, draft: Draft) -> Result<DraftCatalog, Refusal> {
        let mut catalog = self.call(draft).await?;
        if let (Some(fill), Some(form)) = (&self.fill, &mut catalog.form) {
            fill(form);
        }
        Ok(catalog)
    }

    pub async fn call<O>(&self, op: O) -> Result<O::Reply, Refusal>
    where
        O: Operation + Into<SessionsRequest>,
    {
        let request = codec::encode(&op.into())?;
        let reply = (self.connection).request(|call| ClientMessage::Sessions {
            call,
            request: &request,
        });
        decoded(reply.await?).await
    }

    /// Create or resume a session, as opening one where the sessions are does: resuming
    /// one already open there joins it.
    pub async fn open(&self, opening: Opening) -> Result<Viewer, Refusal> {
        let connection = &self.connection;
        let id = ViewerId(connection.next());
        let opening = codec::encode(&opening)?;
        let opened = connection.request(|call| ClientMessage::Open {
            call,
            viewer: id,
            opening: &opening,
        });
        // An open given up on, or whose reply did not decode, leaves the viewer the
        // server may have opened.
        let leaving = Leaving(connection, id);
        let opened = codec::decode(&opened.await?);
        let (facts, entry): (ViewerFacts, Entry) = opened?;
        std::mem::forget(leaving);
        let connection = connection.clone();
        Ok(Viewer(Arc::new(Viewing {
            connection,
            id,
            facts,
            entry,
        })))
    }
}

/// Leaves a viewer as it is dropped.
struct Leaving<'a>(&'a Connection, ViewerId);

impl Drop for Leaving<'_> {
    fn drop(&mut self) {
        let Self(connection, viewer) = self;
        post(
            &connection.outbox,
            &ClientMessage::Leave { viewer: *viewer },
        );
    }
}

async fn read<I>(
    incoming: &mut I,
    mut assembler: Assembler,
    (awaited, changed): (&Awaited, &broadcast::Sender<Changed>),
    outbox: &Outbox,
) -> Result<(), Violation>
where
    I: Stream<Item = Bytes> + Unpin,
{
    while let Some(frame) = incoming.next().await {
        let Some(message) = assembler.take(frame)? else {
            continue;
        };
        match codec::decode(&message)? {
            ServerMessage::Replied { call, reply } => {
                awaited.answer(call, Ok(message.slice_ref(reply)));
            }
            ServerMessage::Refused { call, refusal } => awaited.answer(call, Err(refusal)),
            ServerMessage::Update { stream, update } => {
                let lagged = awaited
                    .stream(stream)
                    .is_some_and(|inbox| inbox.deliver(update));
                if lagged {
                    post(outbox, &ClientMessage::Unobserve { stream });
                }
            }
            ServerMessage::Ended { stream, missed } => {
                if let Some(inbox) = awaited.stream(stream) {
                    inbox.end(missed);
                }
            }
            ServerMessage::Departed(why) => awaited.depart(why),
            ServerMessage::Changed(what) => drop(changed.send(what)),
        }
    }
    Ok(())
}

/// Send `message`, which always encodes and fits a connection, with nothing awaiting
/// its reply.
fn post(outbox: &Outbox, message: &ClientMessage<'_>) {
    let message = Message::of(message).expect("a message naming what is open encodes");
    let posted = outbox.post(message, None, None);
    posted.expect("a message naming what is open fits a connection");
}

impl Connection {
    fn next(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    /// Send the call `request` makes, and wait for its reply. One larger than the
    /// connection carries is refused unsent. Given up on, the call is withdrawn if it
    /// was not sent whole, or else cancelled.
    async fn request<'a>(
        &self,
        request: impl FnOnce(CallId) -> ClientMessage<'a>,
    ) -> Result<Bytes, Refusal> {
        let call = CallId(self.next());
        let message = Message::of(&request(call))?;
        let replied = self.awaited.expect(call)?;
        let mut waiting = Waiting {
            connection: self,
            call,
            posted: None,
        };
        let posted = self.outbox.post(message, None, None);
        waiting.posted = Some(posted.map_err(|Oversized { ceiling }| Refusal::Unsent(ceiling))?);
        let reply = replied.await;
        waiting.posted = None;
        reply.unwrap_or_else(|_| Err(Refusal::Disconnected))
    }
}

/// A call whose reply is awaited, which stops being awaited as it is dropped.
struct Waiting<'a> {
    connection: &'a Connection,
    call: CallId,
    /// Present from when it is sent until its reply arrives.
    posted: Option<Posted>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let Connection {
            awaited, outbox, ..
        } = self.connection;
        awaited.0.lock().unwrap().calls.remove(&self.call);
        if let Some(posted) = self.posted.take()
            && outbox.withdraw(posted)
        {
            post(outbox, &ClientMessage::Cancel { call: self.call });
        }
    }
}

/// One viewer of a session another process serves. Clones are the same viewer.
#[derive(Clone)]
pub struct Viewer(Arc<Viewing>);

struct Viewing {
    connection: Arc<Connection>,
    id: ViewerId,
    facts: ViewerFacts,
    entry: Entry,
}

impl Drop for Viewing {
    fn drop(&mut self) {
        drop(Leaving(&self.connection, self.id));
    }
}

impl Viewer {
    pub fn facts(&self) -> &ViewerFacts {
        &self.0.facts
    }

    pub fn entry(&self) -> Entry {
        self.0.entry
    }

    /// Whether the connection it is reached through stands: neither has its server
    /// departed nor has it been lost, so what is asked on it is answered.
    pub fn connected(&self) -> bool {
        self.0.connection.awaited.0.lock().unwrap().lost.is_none()
    }

    pub async fn call<O>(&self, op: O) -> Result<O::Reply, Refusal>
    where
        O: Operation + Into<ViewerRequest>,
    {
        let request = codec::encode(&op.into())?;
        let reply = (self.0.connection).request(|call| ClientMessage::Viewer {
            call,
            viewer: self.0.id,
            request: &request,
        });
        decoded(reply.await?).await
    }

    pub async fn observe(&self) -> Result<(ObservationSnapshot, Updates), Refusal> {
        let Viewing { connection, id, .. } = &*self.0;
        let stream = StreamId(connection.next());
        let inbox = connection.awaited.inbox(stream)?;
        let updates = Updates {
            connection: connection.clone(),
            stream,
            inbox,
            watched: None,
        };
        let observed = connection.request(|call| ClientMessage::Observe {
            call,
            viewer: *id,
            stream,
        });
        let snapshot = decoded(observed.await?).await?;
        Ok((snapshot, updates))
    }
}

/// One viewer's stream of updates from a session another process serves. The server
/// reads the responses of the agent watched; what streamed of a newly watched one
/// follows as updates.
pub struct Updates {
    connection: Arc<Connection>,
    stream: StreamId,
    inbox: Arc<Inbox>,
    watched: Option<AgentId>,
}

impl Drop for Updates {
    fn drop(&mut self) {
        let Connection {
            awaited, outbox, ..
        } = &*self.connection;
        awaited.0.lock().unwrap().streams.remove(&self.stream);
        post(
            outbox,
            &ClientMessage::Unobserve {
                stream: self.stream,
            },
        );
    }
}

impl Updates {
    pub async fn recv(&mut self) -> Result<Update, Missed> {
        loop {
            let arrived = self.inbox.arrived.notified();
            if let Some(update) = self.inbox.take() {
                return update;
            }
            arrived.await;
        }
    }

    pub fn try_recv(&mut self) -> Result<Option<Update>, Missed> {
        self.inbox.take().transpose()
    }

    pub fn watch(&mut self, agent: Option<&AgentId>) {
        if self.watched.as_ref() == agent {
            return;
        }
        self.watched = agent.cloned();
        let agent = self.watched.clone();
        let stream = self.stream;
        post(
            &self.connection.outbox,
            &ClientMessage::Watch { stream, agent },
        );
    }
}
