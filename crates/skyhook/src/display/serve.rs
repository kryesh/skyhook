//! Serving the display interface over one connection.
use super::{Observation, local};
use bytes::Bytes;
use futures_util::stream::BoxStream;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde::{Serialize, de::DeserializeOwned};
use skyhook_base::limits::Unfinished;
use skyhook_display::accounts::AccountsPush;
use skyhook_display::codec;
use skyhook_display::config::effective::ConfigurationPush;
use skyhook_display::identity::AgentId;
use skyhook_display::wire::{
    Assembler, BrowserHello, CallId, ClientMessage, Greeting, Message, Outbox, Oversized,
    ServedPage, ServerMessage, SessionsRequest, StreamId, Subscription, TerminalHello,
    TerminalTold, ViewerId, ViewerRequest, ViewerSubscription, Violation, decoded, write,
};
use skyhook_display::{
    Begin, Load, Missed, Outline, PageRows, Perform, Refusal, Update, WorkspacePush,
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::{AbortHandle, JoinSet};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

/// How many updates or pushes of one stream wait to be sent at most. A stream whose
/// connection is slower than what it follows stops taking what changes meanwhile, and
/// lags once it misses more than is kept for it, as one in-process that stops reading
/// does: an observation's client then observes the session again, and a subscription
/// is pushed what it holds afresh.
const QUEUED_UPDATES: usize = 8;

/// What a client's first message says it speaks. The server serves it only where what
/// it speaks itself, which it answers with otherwise, is the same.
pub trait Hello: Serialize + DeserializeOwned + fmt::Display + fmt::Debug + Send + 'static {
    /// What the host serving the connection tells a client of this kind it welcomes
    /// beside its sessions, which the library cannot know.
    type Told: Serialize + Send + 'static;

    /// The server's reply if the client speaks another display version.
    fn mismatch(&self) -> Option<Self>;
}

impl Hello for TerminalHello {
    type Told = TerminalTold;

    fn mismatch(&self) -> Option<Self> {
        (self.display != skyhook_display::wire::VERSION).then(|| Self::new(self.product.clone()))
    }
}

impl Hello for BrowserHello {
    type Told = ServedPage;

    fn mismatch(&self) -> Option<Self> {
        (*self != Self::SPOKEN).then_some(Self::SPOKEN)
    }
}

/// Why a connection to a client that said it speaks a `Hello` ended other than by its
/// client leaving.
#[derive(Debug, thiserror::Error)]
pub enum ServeError<Hello> {
    #[error("a client speaking {client} was refused: this server speaks {server}")]
    Mismatch { client: Hello, server: Hello },
    #[error(transparent)]
    Violation(#[from] Violation),
    #[error("the welcome is too large to send: {0}")]
    Oversized(#[from] Oversized),
}

/// Serve `sessions` to the client at the other end of a connection, which delivers its
/// frames on `incoming` and takes this end's on `outgoing`, once its first message, an
/// `H`, says it speaks what this end does for it, telling it `told` as it welcomes it;
/// until the client leaves or
/// `departure` says why the server ends the connection, which the client is told last.
/// Once `hushed` is cancelled, no
/// subscription pushes anything more, though the connection goes on until `departure`
/// says why it ends: what a host tells a subscription after cancelling it is never sent.
/// Calls are performed as they arrive, side by side, each once the sessions' host
/// admits it; each update stream is sent as the connection takes it, and one the
/// connection is too slow for lags alone. Everything the client opened is let go of as
/// the connection ends, as its last viewer leaving leaves a session it alone viewed.
/// Each stream then ends at once, with why its session closed if it has, and what the
/// streams ended with is sent before `outgoing` is closed, as far as it takes it.
///
/// The future is boxed, so whoever spawns it holds a type that is plainly `Send`.
pub fn serve<H, I, O>(
    sessions: local::Sessions,
    told: H::Told,
    incoming: I,
    outgoing: O,
    (departure, hushed): (
        impl Future<Output = Refusal> + Send + 'static,
        CancellationToken,
    ),
) -> Pin<Box<dyn Future<Output = Result<(), ServeError<H>>> + Send>>
where
    H: Hello,
    I: Stream<Item = Bytes> + Unpin + Send + 'static,
    O: Sink<Bytes> + Unpin + Send + 'static,
{
    let ceiling = Unfinished::CONNECTION;
    let ends = (departure, hushed);
    let serving = serving((sessions, told), incoming, outgoing, ends, ceiling);
    Box::pin(serving)
}

/// Answer the client at the other end of a connection, which delivers its frames on
/// `incoming` and takes this end's on `outgoing`, once its first message, an `H`, has
/// arrived, that it is served nothing, for `refusal`; then end the connection.
pub async fn refuse<H, I, O>(mut incoming: I, mut outgoing: O, refusal: Refusal)
where
    H: Hello,
    I: Stream<Item = Bytes> + Unpin,
    O: Sink<Bytes> + Unpin,
{
    let mut assembler = Assembler::within(Unfinished::CONNECTION);
    while let Some(frame) = incoming.next().await {
        match assembler.take(frame) {
            Ok(None) => continue,
            Ok(Some(_)) => break,
            Err(_) => return,
        }
    }
    if let Ok(refused) = Message::of(&Greeting::<H, H::Told>::Refused(refusal)) {
        let _ = outgoing.send(refused.whole()).await;
    }
    let _ = outgoing.close().await;
}

/// [`serve`], each end holding at most `ceiling` of the messages the other has begun.
async fn serving<H, I, O>(
    (sessions, told): (local::Sessions, H::Told),
    mut incoming: I,
    mut outgoing: O,
    (departure, hushed): (impl Future<Output = Refusal>, CancellationToken),
    ceiling: Unfinished,
) -> Result<(), ServeError<H>>
where
    H: Hello,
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
    let client: H = codec::decode(&hello).map_err(Violation::from)?;
    if let Some(server) = client.mismatch() {
        let mismatch = Message::of(&Greeting::<_, H::Told>::Mismatch(&server));
        let _ = outgoing
            .send(mismatch.map_err(Violation::from)?.whole())
            .await;
        return Err(ServeError::Mismatch { client, server });
    }
    let outbox = Outbox::within(ceiling);
    let offered = sessions.offered();
    let welcome = Message::of(&Greeting::<H, _>::Welcome { offered, told });
    outbox.post(welcome.map_err(Violation::from)?, None, None)?;
    let mut served = Served::new(sessions, outbox.clone(), &hushed);
    let writing = write(&outbox, &mut outgoing);
    tokio::pin!(writing);
    // A departure asked is told, whatever else is ready with it: the reads ending as the
    // server cuts the connection among them.
    let departed = loop {
        tokio::select! {
            biased;
            refusal = &mut departure => break Some(refusal),
            () = &mut writing => return Ok(()),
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
    /// Cancelled once the connection ends or is hushed, which ends every subscription.
    pushing: CancellationToken,
}

/// One stream the connection sends, and what its client asks of it while it does.
struct Forwarding {
    asks: mpsc::UnboundedSender<Asked>,
    sending: AbortOnDropHandle<()>,
}

/// What a client asks of a stream it follows: an observation to present an agent's
/// responses, a subscription to hold more rows. Each stream takes only what it is asked
/// of its kind.
enum Asked {
    Watch(Option<AgentId>),
    Extend(PageRows),
}

enum Done {
    Replied(Result<Vec<u8>, Refusal>),
    Skipped,
    Opened(ViewerId, Result<local::Viewer, Refusal>),
}

impl Served {
    fn new(sessions: local::Sessions, outbox: Outbox, hushed: &CancellationToken) -> Self {
        Self {
            sessions,
            outbox,
            viewers: HashMap::new(),
            streams: HashMap::new(),
            calls: JoinSet::new(),
            running: HashMap::new(),
            leaving: CancellationToken::new(),
            pushing: hushed.child_token(),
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
        self.pushing.cancel();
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
            } => self.stream(call, stream, |served, asked| {
                let observed = (served.sessions.clone(), served.viewer(viewer)?);
                let sending = served.sending(stream, &served.leaving);
                Ok(forward(observed, call, sending, asked, None))
            })?,
            ClientMessage::Visit {
                viewer,
                stream,
                begin,
                observe,
                outline,
                load,
                request,
            } => {
                // Reads are calls in their own right. Even if the stream lags and the
                // client stops it before the history arrives, both must still answer.
                let visit = Visit {
                    begin,
                    request: message.slice_ref(request),
                    outlining: self.read(outline),
                    loading: self.read(load),
                };
                self.stream(begin, stream, |served, asked| {
                    let observed = (served.sessions.clone(), served.viewer(viewer)?);
                    let sending = served.sending(stream, &served.leaving);
                    Ok(forward(observed, observe, sending, asked, Some(visit)))
                })?;
            }
            ClientMessage::Subscribe {
                call,
                stream,
                subscription,
            } => self.stream(call, stream, |served, asked| {
                let subscription = message.slice_ref(subscription);
                let subscribed = Pushing::subscribe(served.sessions.clone(), subscription);
                let sending = served.sending(stream, &served.pushing);
                Ok(push(subscribed, call, sending, asked))
            })?,
            ClientMessage::ViewerSubscribe {
                call,
                viewer,
                stream,
                subscription,
            } => self.stream(call, stream, |served, asked| {
                let viewer = served.viewer(viewer)?;
                let subscription = message.slice_ref(subscription);
                let subscribed =
                    Pushing::subscribe_viewer(served.sessions.clone(), viewer, subscription);
                let sending = served.sending(stream, &served.pushing);
                Ok(push(subscribed, call, sending, asked))
            })?,
            ClientMessage::Watch { stream, agent } => self.ask(stream, Asked::Watch(agent)),
            ClientMessage::Extend { stream, rows } => self.ask(stream, Asked::Extend(rows)),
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

    /// How `stream` sends through the connection, until `leaving` is cancelled.
    fn sending(&self, stream: StreamId, leaving: &CancellationToken) -> Sending {
        Sending {
            stream,
            outbox: self.outbox.clone(),
            queued: Arc::new(Semaphore::new(QUEUED_UPDATES)),
            leaving: leaving.clone(),
        }
    }

    /// Start a stream with its own requests, or refuse the call without registering
    /// a stream if its viewer is gone. A stream named twice breaks the protocol.
    fn stream<F>(
        &mut self,
        call: CallId,
        stream: StreamId,
        start: impl FnOnce(&Self, mpsc::UnboundedReceiver<Asked>) -> Result<F, Refusal>,
    ) -> Result<(), Violation>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let (asks, asked) = mpsc::unbounded_channel();
        let sending = match start(self, asked) {
            Ok(sending) => sending,
            Err(refusal) => {
                self.reply(call, Err(refusal));
                return Ok(());
            }
        };
        let sending = AbortOnDropHandle::new(tokio::spawn(sending));
        let forwarding = Forwarding { asks, sending };
        match self.streams.insert(stream, forwarding) {
            Some(_) => Err(Violation("a stream opened twice".to_owned())),
            None => Ok(()),
        }
    }

    fn ask(&self, stream: StreamId, asked: Asked) {
        if let Some(forwarding) = self.streams.get(&stream) {
            let _ = forwarding.asks.send(asked);
        }
    }

    /// A visit's history read, after the observation has its snapshot.
    fn read<O: Perform<local::Viewer>>(
        &mut self,
        call: CallId,
    ) -> oneshot::Sender<(local::Viewer, O)> {
        let (send, ready) = oneshot::channel::<(local::Viewer, O)>();
        let sessions = self.sessions.clone();
        let running = self.calls.spawn(async move {
            let Ok((viewer, read)) = ready.await else {
                return (call, Done::Skipped);
            };
            let reply = async {
                sessions.admit().await?;
                Ok(codec::encode(&viewer.call(read).await?)?)
            };
            (call, Done::Replied(reply.await))
        });
        self.running.insert(call, running);
        send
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
            Done::Skipped => return,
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

/// Whether the reply was posted without a refusal, so the next stage may start.
fn replied(outbox: &Outbox, call: CallId, reply: Result<Vec<u8>, Refusal>) -> bool {
    let refused = |refusal| {
        let refused = Message::of(&ServerMessage::Refused { call, refusal });
        refused.expect("a refusal encodes")
    };
    let reply = reply.and_then(|reply| {
        Message::of(&ServerMessage::Replied {
            call,
            reply: &reply,
        })
        .map_err(Refusal::from)
    });
    let answered = reply.is_ok();
    if let Err(Oversized { ceiling }) = outbox.post(reply.unwrap_or_else(refused), None, None) {
        let posted = outbox.post(refused(Refusal::Unreplied(ceiling)), None, None);
        posted.expect("a refusal fits a connection");
        return false;
    }
    answered
}

/// What one stream sends through its connection: at most [`QUEUED_UPDATES`] of its
/// messages wait to be sent, and nothing once the connection ends.
struct Sending {
    stream: StreamId,
    outbox: Outbox,
    queued: Arc<Semaphore>,
    /// Cancelled once the connection ends, or, for a subscription, once it is hushed.
    leaving: CancellationToken,
}

impl Sending {
    /// Continue only after posting a successful reply. A departure, refusal or
    /// oversized reply leaves no stream to end.
    async fn start<T>(
        &self,
        call: CallId,
        opening: impl Future<Output = Result<(Vec<u8>, T), Refusal>>,
    ) -> Option<T> {
        let opened = tokio::select! {
            biased;
            () = self.leaving.cancelled() => return None,
            opened = opening => opened,
        };
        let (first, next) = match opened {
            Ok(opened) => opened,
            Err(refusal) => {
                replied(&self.outbox, call, Err(refusal));
                return None;
            }
        };
        replied(&self.outbox, call, Ok(first)).then_some(next)
    }

    /// A place for the stream's next message, taken before it is read: a stream whose
    /// client is behind reads nothing meanwhile, and its next read has all that changed
    /// since. None once the connection ends, as nothing waits on the client then.
    async fn place(&self) -> Option<OwnedSemaphorePermit> {
        tokio::select! {
            held = self.queued.clone().acquire_owned() => Some(held.expect("never closed")),
            () = self.leaving.cancelled() => None,
        }
    }

    /// Send `message` in the place `held`; none where it cannot cross, or once the stream
    /// is to end: what was read after that may be of a change made after it.
    fn send(&self, message: &ServerMessage<'_>, held: OwnedSemaphorePermit) -> Option<()> {
        if self.leaving.is_cancelled() {
            return None;
        }
        let message = Message::of(message).ok()?;
        let posted = self.outbox.post(message, Some(self.stream.0), Some(held));
        posted.ok().map(drop)
    }

    /// End the stream, telling its client `missed`.
    fn end(&self, missed: Missed) {
        let stream = self.stream;
        let ended = Message::of(&ServerMessage::Ended { stream, missed });
        let posted = self
            .outbox
            .post(ended.expect("an end encodes"), Some(stream.0), None);
        posted.expect("an end fits a connection");
    }
}

struct Visit {
    begin: CallId,
    request: Bytes,
    outlining: oneshot::Sender<(local::Viewer, Outline)>,
    loading: oneshot::Sender<(local::Viewer, Load)>,
}

/// Establish the observation, with each operation admitted separately. Only the
/// reads keep the viewer after the snapshot; the stream never holds a seat.
async fn observe(
    (sessions, viewer): (local::Sessions, local::Viewer),
    call: CallId,
    sending: &Sending,
    visit: Option<Visit>,
) -> Option<super::Updates> {
    let reads = if let Some(visit) = visit {
        let begun = async {
            sessions.admit().await?;
            let (op, load): (Begin, Load) = decoded(visit.request).await?;
            let scope = viewer.call(op).await?;
            Ok((codec::encode(&scope)?, load))
        };
        let page = sending.start(visit.begin, begun).await?;
        Some((visit.outlining, visit.loading, page))
    } else {
        None
    };
    let observed = async {
        sessions.admit().await?;
        let Observation { snapshot, updates } = viewer.observe().await?;
        Ok((codec::encode(&snapshot)?, updates))
    };
    let updates = sending.start(call, observed).await?;
    if let Some((outlining, loading, page)) = reads {
        let _ = outlining.send((viewer.clone(), Outline));
        let _ = loading.send((viewer, page));
    }
    Some(updates)
}

async fn forward(
    observed: (local::Sessions, local::Viewer),
    call: CallId,
    sending: Sending,
    mut asked: mpsc::UnboundedReceiver<Asked>,
    visit: Option<Visit>,
) {
    let Some(mut updates) = observe(observed, call, &sending, visit).await else {
        return;
    };
    let stream = sending.stream;
    let send = |update, held| sending.send(&ServerMessage::Update { stream, update }, held);
    let left = |updates: &mut super::Updates| match updates.try_recv() {
        Err(Missed::Closed(closure)) => Missed::Closed(closure),
        _ => Missed::Disconnected,
    };
    let missed = loop {
        let Some(held) = sending.place().await else {
            break left(&mut updates);
        };
        let sent = tokio::select! {
            biased;
            () = sending.leaving.cancelled() => break left(&mut updates),
            asked = asked.recv() => {
                let agent = match asked {
                    Some(Asked::Watch(agent)) => agent,
                    Some(Asked::Extend(_)) => continue,
                    None => return,
                };
                drop(held);
                let mut sent = Some(());
                for streamed in updates.watch(agent.as_ref()) {
                    let Some(held) = sending.place().await else {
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
    sending.end(missed);
}

/// Push changes until the stream or connection ends.
async fn push(
    subscribed: impl Future<Output = Result<(Vec<u8>, Pushing), Refusal>>,
    call: CallId,
    sending: Sending,
    mut asked: mpsc::UnboundedReceiver<Asked>,
) {
    let Some(mut pushing) = sending.start(call, subscribed).await else {
        return;
    };
    let stream = sending.stream;
    let missed = loop {
        let Some(held) = sending.place().await else {
            break Missed::Disconnected;
        };
        let pushed = tokio::select! {
            biased;
            () = sending.leaving.cancelled() => break Missed::Disconnected,
            asked = asked.recv() => {
                match asked {
                    Some(asked) => pushing.ask(asked),
                    None => return,
                }
                continue;
            }
            pushed = pushing.recv() => pushed,
        };
        let push = match pushed {
            Ok(push) => push,
            Err(missed) => break missed,
        };
        let pushed = sending.send(
            &ServerMessage::Pushed {
                stream,
                push: &push,
            },
            held,
        );
        // What cannot cross ends the stream: subscribed again, it would only end again.
        if pushed.is_none() {
            break Missed::Disconnected;
        }
    };
    sending.end(missed);
}

/// What a subscription's pushes come from: its subject's own kind of subscription.
enum Pushing {
    Sessions(Box<local::ListSubscription>),
    Activity(local::RowStream),
    Accounts(BoxStream<'static, Result<AccountsPush, Missed>>),
    Page(Box<local::PageSubscription>),
    Hosts(local::HostsSubscription),
    SavedWorkspaces(tokio::sync::broadcast::Receiver<WorkspacePush>),
    Recent(BoxStream<'static, Result<skyhook_display::RecentPush, Missed>>),
    Selection(BoxStream<'static, Result<Option<skyhook_display::Selection>, Missed>>),
    Files(Box<local::FilesSubscription>),
    Output(Box<local::OutputSubscription>),
    Configuration(BoxStream<'static, Result<ConfigurationPush, Missed>>),
    Draft(Box<local::DraftSubscription>),
}

impl Pushing {
    fn opened<S>(
        (first, stream): (impl Serialize, impl Into<S>),
        keep: fn(S) -> Self,
    ) -> Result<(Vec<u8>, Self), Refusal> {
        Ok((codec::encode(&first)?, keep(stream.into())))
    }

    /// What the subscription holds first, and what pushes each change of it.
    async fn subscribe(
        sessions: local::Sessions,
        subscription: Bytes,
    ) -> Result<(Vec<u8>, Self), Refusal> {
        match decoded(subscription).await? {
            Subscription::Sessions(query) => {
                Self::opened(sessions.subscribe_list(query).await?, Self::Sessions)
            }
            Subscription::Activity => {
                sessions.admit().await?;
                Self::opened(
                    ((), sessions.host().subscribe_activity().await?),
                    Self::Activity,
                )
            }
            Subscription::Accounts => {
                let listing = sessions.subscribe_accounts().await?;
                Self::opened((listing.accounts, listing.pushes), Self::Accounts)
            }
            Subscription::SavedWorkspaces => {
                sessions.admit().await?;
                Self::opened(
                    sessions.host().subscribe_saved_workspaces().await?,
                    Self::SavedWorkspaces,
                )
            }
            Subscription::Recent => {
                sessions.admit().await?;
                Self::opened(sessions.host().subscribe_recent().await?, Self::Recent)
            }
            Subscription::Selection(request) => Self::opened(
                sessions.subscribe_selection(request).await?,
                Self::Selection,
            ),
            Subscription::Hosts => Self::opened(sessions.subscribe_hosts().await?, Self::Hosts),
            Subscription::Configuration(document, theirs) => {
                let listing = sessions.subscribe_configuration(document, theirs).await?;
                Self::opened((listing.configuration, listing.pushes), Self::Configuration)
            }
            Subscription::Draft(draft) => {
                sessions.admit().await?;
                Self::opened(sessions.subscribe_draft(draft).await?, Self::Draft)
            }
        }
    }

    /// Once subscribed the stream holds nothing of the viewer, which its client may
    /// leave while it keeps the stream.
    async fn subscribe_viewer(
        sessions: local::Sessions,
        viewer: local::Viewer,
        subscription: Bytes,
    ) -> Result<(Vec<u8>, Self), Refusal> {
        sessions.admit().await?;
        match decoded(subscription).await? {
            ViewerSubscription::Page { view, open } => {
                Self::opened(viewer.subscribe_page(view, open).await?, Self::Page)
            }
            ViewerSubscription::Files(diff) => {
                Self::opened(viewer.subscribe_files(diff).await?, Self::Files)
            }
            ViewerSubscription::Output(output) => {
                Self::opened(viewer.follow_output(output).await?, Self::Output)
            }
        }
    }

    /// Take what its client asks of it: a list holds more rows; nothing else takes
    /// anything.
    fn ask(&mut self, asked: Asked) {
        if let (Self::Sessions(list), Asked::Extend(rows)) = (self, asked) {
            list.extend(rows);
        }
    }

    /// The encoding of what is pushed next, once something changed: what does not encode
    /// cannot cross. Cancelling it loses nothing.
    async fn recv(&mut self) -> Result<Cow<'_, [u8]>, Missed> {
        async fn next<T>(pushes: &mut BoxStream<'_, Result<T, Missed>>) -> Result<T, Missed> {
            pushes.next().await.unwrap_or(Err(Missed::Disconnected))
        }
        let encoded = match self {
            Self::Sessions(list) => codec::encode(&list.recv().await?),
            Self::Activity(rows) => codec::encode(&rows.activity().await?),
            Self::Recent(pushes) => codec::encode(&next(pushes).await?),
            Self::Selection(pushes) => codec::encode(&next(pushes).await?),
            Self::Accounts(pushes) => codec::encode(&next(pushes).await?),
            Self::Configuration(pushes) => codec::encode(&next(pushes).await?),
            Self::Draft(draft) => return Ok(Cow::Borrowed(draft.changed().await?.1)),
            Self::Page(page) => codec::encode(&page.recv().await?),
            Self::SavedWorkspaces(rows) => codec::encode(&rows.recv().await?),
            Self::Hosts(hosts) => codec::encode(&hosts.recv().await?),
            Self::Files(files) => codec::encode(&files.recv().await?),
            Self::Output(output) => codec::encode(&output.recv().await?),
        };
        encoded.map(Cow::Owned).map_err(|_| Missed::Disconnected)
    }
}

#[cfg(test)]
pub(in crate::display) mod tests {
    use super::*;
    use crate::display::local::tests::{Admission, admitting, ended, new, opening, sessions};
    use crate::display::ops::prompts::tests::next;
    use crate::display::{Sessions, Viewer};
    use crate::tests::bounded;
    use futures_util::{sink, stream};
    use skyhook_base::limits::MESSAGE_BYTES;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::session::{RuntimeEvent, SessionEvent};
    use skyhook_display::{Closure, Note, Noted, Opening, Rename, StartScript, Title, remote};
    use tokio::task::JoinHandle;

    /// What a server of sessions in a terminal's own place tells it.
    pub(in crate::display) const OWN: TerminalTold = TerminalTold {
        roots: skyhook_display::wire::Roots::Own,
    };

    fn terminal(sessions: &local::Sessions) -> TerminalHello {
        TerminalHello::new(sessions.offered().remove(0).profile.host)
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
        pub(in crate::display) serving: JoinHandle<Result<(), ServeError<TerminalHello>>>,
        pub(in crate::display) work: JoinHandle<Option<Refusal>>,
        /// Hushes the connection, as cutting it does.
        pub(in crate::display) hushed: CancellationToken,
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
        let hushed = CancellationToken::new();
        let serving = serving::<TerminalHello, _, _>(
            (sessions.clone(), OWN),
            server_in,
            server_out,
            (std::future::pending(), hushed.clone()),
            ceiling,
        );
        let serving = tokio::spawn(serving);
        let client = remote::Sessions::within(client_in, client_out, ceiling, terminal(sessions));
        let (client, OWN, work) = bounded(client).await.unwrap() else {
            panic!("a terminal is told its sessions are its own");
        };
        let work = tokio::spawn(work);
        let client = Sessions::Remote(client);
        Wired {
            client,
            to_server,
            to_client,
            serving,
            work,
            hushed,
        }
    }

    fn listed(id: skyhook_display::identity::SessionId, last: i64) -> skyhook_display::Found {
        use skyhook_display::product::Presentation;
        use skyhook_display::session::{RootTurn, SessionSummary};
        use skyhook_display::{Found, Held, SessionRow, Site};
        Found {
            row: SessionRow {
                id,
                product: "skyhook".parse().unwrap(),
                site: Site::Own,
                summary: SessionSummary {
                    title: None,
                    last_millis: last,
                    entries: 0,
                    mode: None,
                    turn: RootTurn::Idle,
                    asking: Default::default(),
                    reply: None,
                },
                held: Held::Free,
            },
            presentation: Presentation::Workbench,
            prompt: None,
        }
    }

    #[tokio::test]
    async fn activity_reaches_the_twenty_first_session_and_starts_fresh_on_reconnect() {
        use crate::display::local::tests::Telling;
        use skyhook_display::identity::SessionId;
        use skyhook_display::session::{RootTurn, TurnKind};
        use skyhook_display::{Held, ListQuery, Order, PageRows};
        let root = tempfile::tempdir().unwrap();
        let rows: Vec<_> = (1..=21)
            .map(|at| {
                let mut found = listed(SessionId::from_bytes([at; 16]), i64::from(at));
                found.row.held = Held::Here;
                found.row.summary.turn = RootTurn::Working { since: 1 };
                found
            })
            .collect();
        let mut oldest = rows[0].clone();
        let id = oldest.row.id;
        let host = Telling::new(root.path(), rows, 4);
        let sessions = host.sessions();
        let connect = async || {
            let Sessions::Remote(client) = wired(&sessions).await.client else {
                unreachable!()
            };
            client
        };
        let client = connect().await;
        let query = ListQuery::first(Order::NEWEST, PageRows::try_from(20).unwrap());
        let (page, _recent) = bounded(client.subscribe_list(query)).await.unwrap();
        assert_eq!(page.rows.len(), 20);
        assert!(page.rows.iter().all(|row| row.id != id));
        let ((), mut activity) = bounded(client.subscribe_activity()).await.unwrap();
        oldest.row.summary.asking.questions = 1;
        host.change(id, Some(oldest.clone()));
        let push = bounded(activity.recv()).await.unwrap();
        let [asked] = push.as_slice() else {
            panic!("{push:?}")
        };
        assert_eq!(asked.row, oldest.row);
        assert_eq!(asked.previous_asking.questions, 0);
        drop(activity);

        oldest.row.summary.asking.questions = 2;
        host.change(id, Some(oldest.clone()));
        let ((), mut again) = bounded(connect().await.subscribe_activity()).await.unwrap();
        oldest.row.summary.turn = RootTurn::Idle;
        host.change(id, Some(oldest.clone()));
        let push = bounded(again.recv()).await.unwrap();
        let [ended] = push.as_slice() else {
            panic!("{push:?}")
        };
        assert_eq!(ended.row, oldest.row);
        assert_eq!(ended.previous_asking.questions, 2);
        assert_eq!(ended.previous_turn, TurnKind::Working);
    }

    /// A subscriber through a connection is pushed each change of the rows it holds as
    /// its host tells it: a row that comes before its last, changes or leaves; it holds
    /// more as it asks; once its connection fell behind what its host keeps for it, it is
    /// pushed what it holds afresh, told it lagged, and goes on from there; and once it
    /// lets go, its host tells it nothing more.
    #[tokio::test]
    async fn a_subscriber_is_pushed_each_change_and_afresh_once_it_lags() {
        use crate::display::local::tests::Telling;
        use skyhook_display::session::{SessionTitle, TitleSource};
        use skyhook_display::{ListPush, ListQuery, Order, PageRows, SessionList};
        let root = tempfile::tempdir().unwrap();
        let id = |id: u8| skyhook_display::identity::SessionId::from_bytes([id; 16]);
        let row = |at, last| Some(listed(id(at), last));
        let rows = [(1, 10), (2, 20), (3, 30)].map(|(at, last)| listed(id(at), last));
        let host = Telling::new(root.path(), rows.into(), 4);
        let mut wired = wired(&host.sessions()).await;
        let two = PageRows::try_from(2).unwrap();
        let query = ListQuery::first(Order::NEWEST, two);
        let subscribed = bounded(wired.client.subscribe_list(query.clone())).await;
        let (page, mut subscription) = subscribed.unwrap();
        let mut list = SessionList::of(&query, page);
        let ids = |list: &SessionList| {
            let rows = list.rows().iter();
            Vec::from_iter(rows.map(|row| row.id.to_bytes()[0]))
        };
        // The next push, and the rows the list holds once it takes it.
        let next = async |list: &mut SessionList,
                          subscribed: &mut crate::display::ListSubscription| {
            let push = bounded(subscribed.recv()).await.unwrap();
            list.apply(push.clone());
            (push, ids(list))
        };
        assert_eq!(ids(&list), [3, 2]);
        host.change(id(4), row(4, 40));
        assert_eq!(next(&mut list, &mut subscription).await.1, [4, 3, 2]);
        subscription.extend(two);
        let (extended, held) = next(&mut list, &mut subscription).await;
        assert!(matches!(extended, ListPush::Extended(_)), "{extended:?}");
        assert_eq!((held, list.more()), (vec![4, 3, 2, 1], false));
        host.change(id(1), None);
        assert_eq!(next(&mut list, &mut subscription).await.1, [4, 3, 2]);
        // More than the host keeps for a subscriber that takes none.
        wired.to_client.hold();
        for last in 100..120 {
            host.change(id(2), row(2, last));
        }
        host.change(id(6), row(6, 6));
        host.change(id(7), row(7, 5));
        wired.to_client.release(Semaphore::MAX_PERMITS / 2);
        let lagged = loop {
            if let (ListPush::Lagged(_), held) = next(&mut list, &mut subscription).await {
                break held;
            }
        };
        // Read afresh as many rows as it asked for, its extension's among them, and held
        // up to where they end: a row past them changes nothing it holds.
        assert_eq!((lagged, list.more()), (vec![2, 4, 3, 6], true));
        host.change(id(7), row(7, 4));
        host.change(id(5), row(5, 200));
        assert_eq!(next(&mut list, &mut subscription).await.1, [5, 2, 4, 3, 6]);
        drop(subscription);
        bounded(async {
            while host.subscribers() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;

        // An oversized first reply releases the subscription without waiting for
        // the client's Unobserve. Let only its subscription request through.
        let ceiling = Unfinished {
            bytes: 64 * 1024,
            ..Unfinished::CONNECTION
        };
        let mut large = listed(id(8), 300);
        large.row.summary.title = SessionTitle::of("x".repeat(ceiling.bytes), TitleSource::User);
        host.change(id(8), Some(large));
        let mut limited = wired_within(&host.sessions(), ceiling).await;
        limited.to_server.hold();
        limited.to_server.release(1);
        let refused = bounded(limited.client.subscribe_list(query)).await;
        assert!(matches!(refused, Err(Refusal::Unreplied(_))));
        assert_eq!(host.subscribers(), 0);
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

    async fn visiting<'a>(viewer: &'a Viewer, admission: &Admission) -> remote::Visit<'a> {
        let Viewer::Remote(viewer) = viewer else {
            unreachable!()
        };
        let load = Load {
            agent: viewer.facts().root.clone(),
            want: skyhook_display::Want::Conversation(skyhook_display::session::Page::Last),
            page: 64,
            list: 128,
        };
        let (_, visit) = bounded(viewer.visit(Begin { choice: None }, load))
            .await
            .unwrap();
        // Open, Begin and Observe passed. Both history reads must be waiting.
        admission.entered(5).await;
        assert_eq!(admission.permits.available_permits(), 0);
        visit
    }

    /// One outbound message after opening is enough. Hold both history reads at
    /// admission, journal a record after the snapshot and see it on both paths.
    #[tokio::test]
    async fn a_visit_observes_before_history_and_admits_each_operation() {
        let root = tempfile::tempdir().unwrap();
        let (sessions, admission) = admitting(root.path(), 3);
        let local = new(&sessions).await;
        let mut wired = wired(&sessions).await;
        wired.to_server.hold();
        wired.to_server.release(2);
        let viewer = joined(&wired.client, &local).await;
        let visit = visiting(&viewer, &admission).await;
        let (snapshot, updates, outline, loaded) = bounded(visit.observe()).await.unwrap();
        let note = Note {
            agent: local.facts().root.clone(),
            message: "during".into(),
        };
        assert_eq!(bounded(local.call(note)).await.unwrap(), Noted::Journaled);
        let mut updates = crate::display::Updates::Remote(updates);
        let sequence = next(&mut updates, |event| match event {
            RuntimeEvent::Record(record) => match &record.event {
                SessionEvent::Status { message } if message == "during" => Some(record.sequence),
                _ => None,
            },
            _ => None,
        })
        .await;
        assert!(sequence > snapshot.applied);
        // The reads still answer if the stream is stopped, as it is on lag.
        drop(updates);
        wired.to_server.release(1);
        admission.permits.add_permits(2);
        let (outline, loaded) = bounded(futures_util::future::try_join(outline, loaded))
            .await
            .unwrap();
        assert_eq!(admission.permits.available_permits(), 0);
        assert_eq!(outline.agents.agents[0].agent, viewer.facts().root);
        let skyhook_display::Read::Conversation(_, page) = loaded.read else {
            panic!("a conversation")
        };
        assert!(page.records.iter().any(|read| read.sequence() == sequence));
        local.session().shutdown().await.unwrap();
    }

    /// Cancelling a visit with both history reads awaiting admission must release
    /// the viewer without waiting for either, even if the observation is kept.
    #[tokio::test]
    async fn abandoning_a_visit_during_history_releases_the_viewer() {
        let root = tempfile::tempdir().unwrap();
        let (sessions, admission) = admitting(root.path(), 3);
        let wired = wired(&sessions).await;
        let viewer = bounded(wired.client.open(opening(&sessions).await))
            .await
            .unwrap();
        let visit = visiting(&viewer, &admission).await;
        let (_, updates, outline, loaded) = bounded(visit.observe()).await.unwrap();
        drop((outline, loaded));
        drop(viewer);
        let mut kept = crate::display::Updates::Remote(updates);
        assert_eq!(ended(&mut kept).await, Missed::Closed(Closure::Stopped));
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
        let title = Some("x".repeat(ceiling.bytes));
        bounded(local.call(Rename { title })).await.unwrap();
        let refused = bounded(viewer.call(Title)).await.unwrap_err();
        assert!(matches!(refused, Refusal::Unreplied(_)), "{refused}");
        let note = Note {
            agent: viewer.facts().root.clone(),
            message: "after it".to_owned(),
        };
        assert_eq!(bounded(viewer.call(note)).await.unwrap(), Noted::Journaled);
        local.session().shutdown().await.unwrap();
    }

    /// Both ends name the product and both versions even when the newer terminal
    /// sends a field the server does not know.
    #[tokio::test]
    async fn a_terminal_and_server_of_different_display_versions_stop_naming_both() {
        #[derive(Debug, Serialize, serde::Deserialize)]
        struct FutureHello {
            #[serde(flatten)]
            hello: TerminalHello,
            future: Option<bool>,
        }

        impl fmt::Display for FutureHello {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.hello.fmt(f)
            }
        }

        let root = tempfile::tempdir().unwrap();
        let served = sessions(root.path());
        let ours = terminal(&served);
        let other = TerminalHello {
            display: ours.display + 1,
            ..ours.clone()
        };
        let (_, client_out, server_in) = Gate::new();
        let (_, server_out, client_in) = Gate::new();
        let serving = serve::<TerminalHello, _, _>(
            served,
            OWN,
            server_in,
            server_out,
            (std::future::pending(), CancellationToken::new()),
        );
        let connecting = remote::Sessions::connect::<_, TerminalTold, _, _>(
            client_in,
            client_out,
            FutureHello {
                hello: other.clone(),
                future: Some(true),
            },
        );
        let (served, connected) = bounded(async { tokio::join!(serving, connecting) }).await;
        let refused = served.unwrap_err();
        let stopped = connected.err().unwrap();
        std::assert_matches!(&refused, ServeError::Mismatch { client, server }
            if *client == other && *server == ours);
        std::assert_matches!(&stopped, remote::ConnectError::Mismatch { client, server }
            if client.hello == other && server.hello == ours);
        for said in [refused.to_string(), stopped.to_string()] {
            assert!(said.contains(ours.product.as_str()), "{said}");
            for version in [ours.display, other.display] {
                assert!(
                    said.contains(&format!("display version {version}")),
                    "{said}"
                );
            }
        }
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
        let served = serving::<TerminalHello, _, _>(
            (sessions.clone(), OWN),
            server_in,
            server_out,
            (departure, CancellationToken::new()),
            ceiling,
        );
        let serving = tokio::spawn(served);
        let client = remote::Sessions::within(client_in, client_out, ceiling, terminal(&sessions));
        let (client, OWN, work) = bounded(client).await.unwrap() else {
            panic!("a terminal is told its sessions are its own");
        };
        let work = tokio::spawn(work);
        let client = Sessions::Remote(client);
        let viewer = joined(&client, &local).await;
        let title = Some("x".repeat(16 * MESSAGE_BYTES));
        bounded(local.call(Rename { title })).await.unwrap();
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
        let root = tempfile::tempdir().unwrap();
        let (sessions, admission) = admitting(root.path(), 1);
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
        let served = serving::<TerminalHello, _, _>(
            (sessions.clone(), OWN),
            server_in,
            server_out,
            (departure, CancellationToken::new()),
            ceiling,
        );
        let serving = tokio::spawn(served);
        let client = remote::Sessions::within(client_in, client_out, ceiling, terminal(&sessions));
        let (client, OWN, work) = bounded(client).await.unwrap() else {
            panic!("a terminal is told its sessions are its own");
        };
        let work = tokio::spawn(work);
        let viewer = joined(&Sessions::Remote(client), &local).await;
        // The join took the one permit; the observation waits for another.
        let observation = tokio::spawn(async move { viewer.observe().await });
        admission.entered(2).await;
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
        let hushed = CancellationToken::new();
        (Served::new(sessions(root), outbox.clone(), &hushed), outbox)
    }

    /// A stream posts nothing once it is to end, though it read what it would post
    /// before: what a subscription reads after its connection is hushed may be of a change
    /// made after. Its end is posted still.
    #[tokio::test]
    async fn a_stream_posts_nothing_once_it_is_to_end() {
        let (outbox, leaving) = (
            Outbox::within(Unfinished::CONNECTION),
            CancellationToken::new(),
        );
        let stream = StreamId(1);
        let sending = Sending {
            stream,
            outbox: outbox.clone(),
            queued: Arc::new(Semaphore::new(1)),
            leaving: leaving.clone(),
        };
        let held = sending.place().await.unwrap();
        leaving.cancel();
        let push = ServerMessage::Pushed { stream, push: &[] };
        assert!(sending.send(&push, held).is_none());
        sending.end(Missed::Lagged);
        let written = first_written(&outbox).await;
        let ended = codec::decode::<ServerMessage<'_>>(&written).unwrap();
        assert!(matches!(ended, ServerMessage::Ended { .. }));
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
        let served = serving::<TerminalHello, _, _>(
            (sessions.clone(), OWN),
            incoming,
            outgoing,
            (departure, CancellationToken::new()),
            ceiling,
        );
        let serving = tokio::spawn(served);
        let hello = Message::of(&terminal(&sessions)).unwrap();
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
