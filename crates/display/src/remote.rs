//! The interface performed by another process, at the other end of a connection that
//! serves it.
use super::wire::{
    Assembler, CallId, ClientMessage, Greeting, Message, Outbox, Oversized, Posted, ServerMessage,
    SessionsRequest, StreamId, ViewerId, ViewerRequest, ViewerSubscription, Violation, decoded,
    write,
};
use super::{
    Begin, Diff, Draft, DraftCatalog, Entry, FilesPush, Hosts, HostsPush, ListEdit, ListPage,
    ListPush, ListQuery, Load, Loaded, Missed, Offered, Opening, Operation, Outlined, Output,
    OutputPush, PageRows, Refusal, SavedWorkspace, SessionActivity, SessionList, Supplied, Update,
    ViewerFacts, WorkspacePush, codec, wire,
};
use crate::accounts::{AccountRecord, AccountsPush};
use crate::config::effective::{Configuration, ConfigurationPush};
use crate::config::row::Named;
use crate::config::skill::TheirSkills;
use crate::identity::AgentId;
use crate::product::form::ScopeForm;
use crate::product::page::Disclosed;
use crate::session::ObservationSnapshot;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde::{Serialize, de::DeserializeOwned};
use skyhook_base::limits::Unfinished;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::{CancellationToken, DropGuard};

/// How many updates of one stream this end keeps that its viewer has not taken: past
/// that the stream lags, as one in the serving process does.
const KEPT_UPDATES: usize = 1024;

/// Why a client that said it speaks a `Hello` was not connected.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError<Hello> {
    #[error("this client speaks {client}, the server {server}")]
    Mismatch { client: Hello, server: Hello },
    #[error("the connection ended before the server answered")]
    Lost,
    #[error(transparent)]
    Refused(Refusal),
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
    streams: HashMap<StreamId, Inbox>,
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

    /// Keep what arrives on `stream` in `inbox`.
    fn open(&self, stream: StreamId, inbox: Inbox) -> Result<(), Refusal> {
        let mut pending = self.0.lock().unwrap();
        if let Some(lost) = &pending.lost {
            return Err(lost.clone());
        }
        pending.streams.insert(stream, inbox);
        Ok(())
    }

    fn stream(&self, stream: StreamId) -> Option<Inbox> {
        self.0.lock().unwrap().streams.get(&stream).cloned()
    }
}

/// Where what arrives on one stream is kept until it is taken: an observation's updates,
/// or a subscription's pushes, each as its own encoding.
#[derive(Clone)]
enum Inbox {
    Updates(Arc<Kept<Update>>),
    Pushes(Arc<Kept<Bytes>>),
}

impl Inbox {
    fn end(&self, missed: Missed) {
        match self {
            Self::Updates(kept) => kept.end(missed),
            Self::Pushes(kept) => kept.end(missed),
        }
    }
}

struct Kept<T> {
    held: Mutex<Held<T>>,
    arrived: Notify,
}

struct Held<T> {
    arrived: VecDeque<T>,
    ended: Option<Missed>,
}

impl<T> Default for Kept<T> {
    fn default() -> Self {
        Self {
            held: Mutex::new(Held {
                arrived: VecDeque::new(),
                ended: None,
            }),
            arrived: Notify::new(),
        }
    }
}

impl<T> Kept<T> {
    /// Keep `update` for whoever takes it. Whether the stream lagged instead.
    fn deliver(&self, update: T) -> bool {
        let mut held = self.held.lock().unwrap();
        if held.ended.is_some() {
            return false;
        }
        let lagged = held.arrived.len() >= KEPT_UPDATES;
        match lagged {
            true => {
                held.arrived.clear();
                held.ended = Some(Missed::Lagged);
            }
            false => held.arrived.push_back(update),
        }
        drop(held);
        self.arrived.notify_one();
        lagged
    }

    fn end(&self, missed: Missed) {
        self.held.lock().unwrap().ended.get_or_insert(missed);
        self.arrived.notify_one();
    }

    fn take(&self) -> Option<Result<T, Missed>> {
        let mut held = self.held.lock().unwrap();
        match held.arrived.pop_front() {
            Some(update) => Some(Ok(update)),
            None => held.ended.map(Err),
        }
    }

    /// What arrived next, once something has. Cancelling it loses nothing.
    async fn next(&self) -> Result<T, Missed> {
        loop {
            let arrived = self.arrived.notified();
            if let Some(next) = self.take() {
                return next;
            }
            arrived.await;
        }
    }
}

impl Sessions {
    /// The sessions served at the other end of a connection, which delivers its frames
    /// on `incoming` and takes this end's on `outgoing`, to a client that speaks `client`;
    /// what the server told it as it welcomed it; and the connection's work: reading and
    /// writing it, which the host runs until it completes, once the connection is lost or
    /// every handle to it is gone, with why the server said it ended the connection, none
    /// where it said nothing. Letting the work go loses the connection.
    pub async fn connect<Hello, Told, I, O>(
        incoming: I,
        outgoing: O,
        client: Hello,
    ) -> Result<
        (
            Self,
            Told,
            impl Future<Output = Option<Refusal>> + use<Hello, Told, I, O>,
        ),
        ConnectError<Hello>,
    >
    where
        Hello: Serialize + DeserializeOwned,
        Told: DeserializeOwned,
        I: Stream<Item = Bytes> + Unpin,
        O: Sink<Bytes> + Unpin,
    {
        let ceiling = Unfinished::CONNECTION;
        Self::within(incoming, outgoing, ceiling, client).await
    }

    /// [`connect`](Self::connect), each end holding at most `ceiling` of the messages
    /// the other has begun.
    pub async fn within<Hello, Told, I, O>(
        mut incoming: I,
        mut outgoing: O,
        ceiling: Unfinished,
        client: Hello,
    ) -> Result<
        (
            Self,
            Told,
            impl Future<Output = Option<Refusal>> + use<Hello, Told, I, O>,
        ),
        ConnectError<Hello>,
    >
    where
        Hello: Serialize + DeserializeOwned,
        Told: DeserializeOwned,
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
        let (offered, told) = match codec::decode(&greeting).map_err(Violation::from)? {
            Greeting::Welcome { offered, told } => (offered, told),
            Greeting::Mismatch(server) => return Err(ConnectError::Mismatch { client, server }),
            Greeting::Refused(refusal) => return Err(ConnectError::Refused(refusal)),
        };
        let awaited = Arc::new(Awaited::default());
        let outbox = Outbox::within(ceiling);
        let stop = CancellationToken::new();
        let running = {
            let (lost, outbox, stop) = (Lost(awaited.clone()), outbox.clone(), stop.clone());
            async move {
                let Lost(awaited) = &lost;
                tokio::select! {
                    biased;
                    () = stop.cancelled() => {}
                    _ = read(&mut incoming, assembler, awaited, &outbox) => {}
                    () = write(&outbox, &mut outgoing) => {}
                }
                awaited.lose()
            }
        };
        let connection = Arc::new(Connection {
            awaited,
            outbox,
            next: AtomicU64::new(0),
            _running: stop.drop_guard(),
        });
        let sessions = Self {
            connection,
            offered,
            fill: None,
        };
        Ok((sessions, told, running))
    }

    pub fn offered(&self) -> &[Offered] {
        &self.offered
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
        Ok(filled(self.fill.as_deref(), self.call(draft).await?))
    }

    fn subject(
        &self,
        subscription: wire::Subscription,
    ) -> Result<(&Arc<Connection>, Subject), Refusal> {
        let encoded = codec::encode(&subscription)?;
        Ok((&self.connection, Subject::Connection(encoded.into())))
    }

    /// Subscribe to the list `query` asks for: its first page, and what keeps it.
    pub async fn subscribe_list(
        &self,
        query: ListQuery,
    ) -> Result<(ListPage, ListSubscription), Refusal> {
        let subject = ListSubscription::subject(&query)?;
        let (page, subscribed) = Subscribed::open(&self.connection, &subject).await?;
        let subscription = ListSubscription { subscribed, query };
        Ok((page, subscription))
    }

    /// Subscribe to the catalog `draft` asks for: as it is now, and again each time it is
    /// another. Each is filled as [`catalog`](Self::catalog) fills it.
    pub async fn subscribe_draft(
        &self,
        draft: Draft,
    ) -> Result<(DraftCatalog, DraftSubscription), Refusal> {
        let (connection, subject) = self.subject(wire::Subscription::Draft(draft))?;
        let (catalog, subscribed) = Subscribed::open(connection, &subject).await?;
        let subscription = DraftSubscription {
            subscribed,
            subject,
            fill: self.fill.clone(),
        };
        Ok((subscription.filled(catalog), subscription))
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
    awaited: &Awaited,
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
                let lagged = match awaited.stream(stream) {
                    Some(Inbox::Updates(kept)) => kept.deliver(update),
                    _ => false,
                };
                if lagged {
                    post(outbox, &ClientMessage::Unobserve { stream });
                }
            }
            ServerMessage::Pushed { stream, push } => {
                let lagged = match awaited.stream(stream) {
                    Some(Inbox::Pushes(kept)) => kept.deliver(message.slice_ref(push)),
                    _ => false,
                };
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
        let mut waiting = self.waiting(call, Cancel::None)?;
        let posted = self.outbox.post(message, None, None);
        let posted = posted.map_err(|Oversized { ceiling }| Refusal::Unsent(ceiling))?;
        waiting.cancel = Cancel::Withdraw(posted);
        waiting.reply().await
    }

    fn waiting(&self, call: CallId, cancel: Cancel) -> Result<Waiting<'_>, Refusal> {
        Ok(Waiting {
            connection: self,
            call,
            replied: self.awaited.expect(call)?,
            cancel,
        })
    }
}

/// A call whose reply is awaited, which stops being awaited as it is dropped.
struct Waiting<'a> {
    connection: &'a Connection,
    call: CallId,
    replied: oneshot::Receiver<Result<Bytes, Refusal>>,
    cancel: Cancel,
}

/// Only the call that posted a request can withdraw it. A history read is
/// cancelled independently of its visit and of the other read.
enum Cancel {
    None,
    Withdraw(Posted),
    Call,
}

impl Waiting<'_> {
    async fn reply(mut self) -> Result<Bytes, Refusal> {
        (&mut self.replied)
            .await
            .map_err(|_| Refusal::Disconnected)?
    }

    async fn decode<T: DeserializeOwned + Send + 'static>(self) -> Result<T, Refusal> {
        decoded(self.reply().await?).await
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let Connection {
            awaited, outbox, ..
        } = self.connection;
        if awaited.0.lock().unwrap().calls.remove(&self.call).is_none() {
            return;
        }
        let cancel = match std::mem::replace(&mut self.cancel, Cancel::None) {
            Cancel::None => false,
            Cancel::Withdraw(posted) => outbox.withdraw(posted),
            Cancel::Call => true,
        };
        if cancel {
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
        let updates = Updates::open(connection)?;
        let observed = connection.request(|call| ClientMessage::Observe {
            call,
            viewer: *id,
            stream: updates.followed.stream,
        });
        let snapshot = decoded(observed.await?).await?;
        Ok((snapshot, updates))
    }

    /// Begin and start the first observation and history reads in one trip. The scope
    /// is available as soon as Begin succeeds, even if a later stage fails.
    pub async fn visit(
        &self,
        begin: Begin,
        load: Load,
    ) -> Result<(Option<ScopeForm>, Visit<'_>), Refusal> {
        let Viewing { connection, id, .. } = &*self.0;
        let request = codec::encode(&(begin, load))?;
        let awaiting = |cancel| connection.waiting(CallId(connection.next()), cancel);
        let visit = Visit {
            updates: Updates::open(connection)?,
            snapshot: awaiting(Cancel::None)?, // Dropping the stream cancels observation.
            outline: awaiting(Cancel::Call)?,
            page: awaiting(Cancel::Call)?,
        };
        let begun = connection.request(|begin| ClientMessage::Visit {
            viewer: *id,
            stream: visit.updates.followed.stream,
            begin,
            observe: visit.snapshot.call,
            outline: visit.outline.call,
            load: visit.page.call,
            request: &request,
        });
        Ok((decoded(begun.await?).await?, visit))
    }

    fn subject(
        &self,
        subscription: ViewerSubscription,
    ) -> Result<(&Arc<Connection>, Subject), Refusal> {
        let encoded = codec::encode(&subscription)?;
        Ok((
            &self.0.connection,
            Subject::Viewer(self.clone(), encoded.into()),
        ))
    }
}

/// A visit after Begin. Take the snapshot before its history; either may already
/// be waiting, as may updates from after the snapshot.
pub struct Visit<'a> {
    updates: Updates,
    snapshot: Waiting<'a>,
    outline: Waiting<'a>,
    page: Waiting<'a>,
}

impl Visit<'_> {
    pub async fn observe(
        self,
    ) -> Result<
        (
            ObservationSnapshot,
            Updates,
            impl Future<Output = Result<Outlined, Refusal>>,
            impl Future<Output = Result<Loaded, Refusal>>,
        ),
        Refusal,
    > {
        let snapshot = self.snapshot.decode().await?;
        Ok((
            snapshot,
            self.updates,
            self.outline.decode(),
            self.page.decode(),
        ))
    }
}

/// One viewer's stream of updates from a session another process serves. The server
/// reads the responses of the agent watched; what streamed of a newly watched one
/// follows as updates.
pub struct Updates {
    followed: Followed,
    kept: Arc<Kept<Update>>,
    watched: Option<AgentId>,
}

/// One stream of a connection, followed until it is dropped: then nothing more of it is
/// kept, and the server is told to send no more.
struct Followed {
    connection: Arc<Connection>,
    stream: StreamId,
}

impl Followed {
    /// A new stream of `connection`, whose arrivals `inbox` keeps.
    fn open(connection: &Arc<Connection>, inbox: Inbox) -> Result<Self, Refusal> {
        let stream = StreamId(connection.next());
        connection.awaited.open(stream, inbox)?;
        let connection = connection.clone();
        Ok(Self { connection, stream })
    }

    fn post(&self, message: &ClientMessage<'_>) {
        post(&self.connection.outbox, message);
    }
}

impl Drop for Followed {
    fn drop(&mut self) {
        let Connection { awaited, .. } = &*self.connection;
        awaited.0.lock().unwrap().streams.remove(&self.stream);
        self.post(&ClientMessage::Unobserve {
            stream: self.stream,
        });
    }
}

impl Updates {
    fn open(connection: &Arc<Connection>) -> Result<Self, Refusal> {
        let kept = Arc::new(Kept::default());
        let followed = Followed::open(connection, Inbox::Updates(kept.clone()))?;
        Ok(Self {
            followed,
            kept,
            watched: None,
        })
    }

    pub async fn recv(&mut self) -> Result<Update, Missed> {
        self.kept.next().await
    }

    pub fn try_recv(&mut self) -> Result<Option<Update>, Missed> {
        self.kept.take().transpose()
    }

    pub fn watch(&mut self, agent: Option<&AgentId>) {
        if self.watched.as_ref() == agent {
            return;
        }
        self.watched = agent.cloned();
        let agent = self.watched.clone();
        let stream = self.followed.stream;
        self.followed.post(&ClientMessage::Watch { stream, agent });
    }
}

/// What a subscription is of, with its encoding: of the connection, or of a viewer's
/// session, whose viewer it keeps, so it subscribes afresh as that viewer while it lasts.
#[derive(Clone)]
enum Subject {
    Connection(Bytes),
    Viewer(Viewer, Bytes),
}

/// One subscription's stream of `P`s, as this end keeps what its server pushes on it.
struct Subscribed<P> {
    followed: Followed,
    kept: Arc<Kept<Bytes>>,
    taken: Taken<P>,
}

/// What a subscription took of its stream and has yet to yield, which the next call goes
/// on with: so a call given up on loses nothing it took.
enum Taken<P> {
    Nothing,
    /// A push, as it is decoded.
    Decoding(BoxFuture<'static, Result<P, Refusal>>),
    /// That this end missed what was pushed: it subscribes afresh before anything else is
    /// taken.
    Lagged,
}

impl<P: DeserializeOwned + Send + 'static> Subscribed<P> {
    /// Subscribe through `connection` as `subject` asks: what it holds first, and the
    /// stream of what changes of that.
    async fn open<T: DeserializeOwned + Send + 'static>(
        connection: &Arc<Connection>,
        subject: &Subject,
    ) -> Result<(T, Self), Refusal> {
        let kept = Arc::new(Kept::default());
        let followed = Followed::open(connection, Inbox::Pushes(kept.clone()))?;
        let stream = followed.stream;
        let subscribed = connection.request(|call| match subject {
            Subject::Connection(subscription) => ClientMessage::Subscribe {
                call,
                stream,
                subscription,
            },
            Subject::Viewer(viewer, subscription) => ClientMessage::ViewerSubscribe {
                call,
                viewer: viewer.0.id,
                stream,
                subscription,
            },
        });
        let first = decoded(subscribed.await?).await?;
        let subscribed = Self {
            followed,
            kept,
            taken: Taken::Nothing,
        };
        Ok((first, subscribed))
    }

    /// What was pushed next, once something has. One that fell behind what its server
    /// pushed, or was pushed what it cannot read, subscribes afresh and yields what it
    /// holds then, as `lagged` tells it; refused that, it ends as lagged, and is asked
    /// again by the next call. Cancelling it loses nothing.
    async fn next<T>(
        &mut self,
        subject: impl FnOnce() -> Result<Subject, Refusal>,
        lagged: impl FnOnce(T) -> P,
    ) -> Result<P, Missed>
    where
        T: DeserializeOwned + Send + 'static,
    {
        loop {
            match &mut self.taken {
                Taken::Nothing => match self.kept.next().await {
                    Ok(push) => self.taken = Taken::Decoding(Box::pin(decoded(push))),
                    Err(Missed::Lagged) => self.taken = Taken::Lagged,
                    Err(missed) => return Err(missed),
                },
                Taken::Decoding(decoding) => {
                    let push = decoding.await;
                    self.taken = Taken::Nothing;
                    match push {
                        Ok(push) => return Ok(push),
                        Err(_) => self.taken = Taken::Lagged,
                    }
                }
                Taken::Lagged => {
                    let subject = subject().map_err(|_| Missed::Lagged)?;
                    let subscribed = Self::open(&self.followed.connection, &subject).await;
                    let (first, fresh) = subscribed.map_err(|_| Missed::Lagged)?;
                    *self = fresh;
                    return Ok(lagged(first));
                }
            }
        }
    }
}

/// A subscription to a list of the sessions another process serves: what changes of the
/// rows it holds, as its server pushes it.
pub struct ListSubscription {
    subscribed: Subscribed<ListPush>,
    query: ListQuery,
}

impl ListSubscription {
    fn subject(query: &ListQuery) -> Result<Subject, Refusal> {
        let request = wire::Subscription::Sessions(query.clone());
        Ok(Subject::Connection(codec::encode(&request)?.into()))
    }

    /// What changed next, once something has: its first page afresh, as many rows as it
    /// asked for, as lagged, once it fell behind. Cancelling it loses nothing.
    pub async fn recv(&mut self) -> Result<ListPush, Missed> {
        self.subscribed
            .next(|| Self::subject(&self.query), ListPush::Lagged)
            .await
    }

    /// Apply the push just received to a list kept to its newest page, never extended.
    /// If that page needs a replacement, the next receive takes a fresh subscription:
    /// its first page and the changes after it share the same snapshot boundary.
    pub fn apply_newest(&mut self, list: &mut SessionList, push: ListPush) -> ListEdit {
        list.apply_newest(self.query.rows, push).unwrap_or_else(|| {
            self.subscribed.taken = Taken::Lagged;
            ListEdit::Unchanged
        })
    }

    /// Hold `rows` more of the list: they follow as [`ListPush::Extended`].
    pub fn extend(&mut self, rows: PageRows) {
        let followed = &self.subscribed.followed;
        let stream = followed.stream;
        followed.post(&ClientMessage::Extend { stream, rows });
        self.query.extend(rows);
    }
}

// An ordinary subscription keeps the same subject across every lag. A list grows
// with extension requests, and a draft fills the scope form on every answer.
macro_rules! subscription {
    ($(#[$doc:meta])* $on:ident::$method:ident($($arg:ident: $ty:ty),*)
        -> ($first:ty, $handle:ident), $request:expr, $push:ty, $lagged:expr) => {
        impl $on {
            $(#[$doc])*
            pub async fn $method(&self, $($arg: $ty),*) -> Result<($first, $handle), Refusal> {
                let (connection, subject) = self.subject($request)?;
                let (first, subscribed) = Subscribed::open(connection, &subject).await?;
                Ok((first, $handle { subscribed, subject }))
            }
        }

        $(#[$doc])*
        pub struct $handle {
            subscribed: Subscribed<$push>,
            subject: Subject,
        }

        impl $handle {
            /// What changed next, or a fresh snapshot after lag. Cancelling it loses nothing.
            pub async fn recv(&mut self) -> Result<$push, Missed> {
                self.subscribed.next::<$first>(|| Ok(self.subject.clone()), $lagged).await
            }
        }
    };
}

subscription!(
    /// Live changes of turn state and outstanding requests for every session the
    /// connection lists. A lag starts afresh with no past changes.
    Sessions::subscribe_activity() -> ((), ActivitySubscription),
    wire::Subscription::Activity, Vec<SessionActivity>, |()| Vec::new()
);
subscription!(
    /// The accounts the connection may see, then what changes of them.
    Sessions::subscribe_accounts() -> (Vec<AccountRecord>, AccountsSubscription),
    wire::Subscription::Accounts, AccountsPush, AccountsPush::Lagged
);
subscription!(
    /// The signed-in account's saved workspaces, then what changes of them.
    Sessions::subscribe_saved_workspaces() -> (Vec<SavedWorkspace>, SavedWorkspacesSubscription),
    wire::Subscription::SavedWorkspaces, WorkspacePush, WorkspacePush::Lagged
);
subscription!(
    /// The account's picker order across products and places.
    Sessions::subscribe_recent() -> (Vec<crate::config::delegation::ModelChoice>, RecentSubscription),
    wire::Subscription::Recent, crate::RecentPush, crate::RecentPush::Lagged
);
subscription!(
    /// The last submission for one product and place.
    Sessions::subscribe_selection(request: crate::PreferencesFor) -> (Option<crate::Selection>, SelectionSubscription),
    wire::Subscription::Selection(request), Option<crate::Selection>, std::convert::identity
);
subscription!(
    /// Every host the connection's account lists, then what changes of them.
    Sessions::subscribe_hosts() -> (Hosts, HostsSubscription),
    wire::Subscription::Hosts, HostsPush, HostsPush::Lagged
);
subscription!(
    /// The configuration of `document`, including other accounts' skills where `theirs`
    /// shows them and the account reads them, then what changes of it.
    Sessions::subscribe_configuration(document: Named, theirs: TheirSkills)
        -> (Configuration, ConfigurationSubscription),
    wire::Subscription::Configuration(document, theirs), ConfigurationPush, ConfigurationPush::Lagged
);
subscription!(
    /// The product's page with the detail `open` shows, then each different page
    /// it supplies, until the session closes.
    Viewer::subscribe_page(view: usize, open: Disclosed) -> (Supplied, PageSubscription),
    ViewerSubscription::Page { view, open }, Supplied, std::convert::identity
);
subscription!(
    /// How the workspace differs from `HEAD` as `diff` asks, then what changes of that
    /// answer, until the session closes.
    Viewer::subscribe_files(diff: Diff) -> (FilesPush, FilesSubscription),
    ViewerSubscription::Files(diff), FilesPush, std::convert::identity
);
subscription!(
    /// What `output` reads of the job now, then what changes of it.
    Viewer::follow_output(output: Output) -> (crate::Inspected, OutputSubscription),
    ViewerSubscription::Output(output), OutputPush, OutputPush::Replaced
);

/// A subscription to a draft's catalog another process serves: what the draft answers
/// again each time that is another, each catalog filled as the sessions it was made
/// through fill one.
pub struct DraftSubscription {
    subscribed: Subscribed<Result<DraftCatalog, Refusal>>,
    subject: Subject,
    fill: Option<Arc<Fill>>,
}

impl DraftSubscription {
    /// The draft's answer next pushed, once it is another: the catalog as it is then, once
    /// it fell behind. Cancelling it loses nothing.
    pub async fn recv(&mut self) -> Result<Result<DraftCatalog, Refusal>, Missed> {
        let answer = self
            .subscribed
            .next(|| Ok(self.subject.clone()), Ok)
            .await?;
        Ok(answer.map(|catalog| self.filled(catalog)))
    }

    fn filled(&self, catalog: DraftCatalog) -> DraftCatalog {
        filled(self.fill.as_deref(), catalog)
    }
}

/// `catalog`, its scope form as `fill` makes it where it has both.
fn filled(fill: Option<&Fill>, mut catalog: DraftCatalog) -> DraftCatalog {
    if let (Some(fill), Some(form)) = (fill, &mut catalog.form) {
        fill(form);
    }
    catalog
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ListDelta, Order, RowDelta, identity::SessionId};
    use futures_util::FutureExt;

    /// A push is the subscription's from when a call takes it until a call yields it: a
    /// call given up on while what decodes it waits loses nothing, and the next yields it.
    #[test]
    fn a_push_a_cancelled_call_took_is_yielded_by_the_next() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            // The one thread a push too large to decode inline is decoded on, held until
            // the test lets it go.
            let (release, held) = std::sync::mpsc::channel::<()>();
            let holding = tokio::task::spawn_blocking(move || held.recv());
            let connection = Arc::new(Connection {
                awaited: Arc::default(),
                outbox: Outbox::within(Unfinished::CONNECTION),
                next: AtomicU64::new(0),
                _running: CancellationToken::new().drop_guard(),
            });
            let kept = Arc::new(Kept::default());
            let followed = Followed::open(&connection, Inbox::Pushes(kept.clone())).unwrap();
            let rows = PageRows::try_from(50).unwrap();
            let mut list = ListSubscription {
                subscribed: Subscribed {
                    followed,
                    kept: kept.clone(),
                    taken: Taken::Nothing,
                },
                query: ListQuery::first(Order::NEWEST, rows),
            };
            let removed =
                (0..4096u128).map(|i| RowDelta::Removed(SessionId::from_bytes(i.to_be_bytes())));
            let push = ListPush::Changed(ListDelta {
                rows: removed.collect(),
                counts: None,
            });
            kept.deliver(Bytes::from(codec::encode(&push).unwrap()));
            assert!(
                list.recv().now_or_never().is_none(),
                "the push waits to be decoded"
            );
            list.extend(rows);
            release.send(()).unwrap();
            holding.await.unwrap().unwrap();
            let next = tokio::time::timeout(std::time::Duration::from_secs(20), list.recv()).await;
            assert_eq!(next.expect("the push taken is yielded"), Ok(push));
        });
    }
}
