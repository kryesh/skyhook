//! The peers that are online: the control connections the server holds now, the
//! streams sessions have to machines and terminals over them, and display connections,
//! a client's or a sign-in's; the sessions rooted on each machine and terminal; and the
//! one way any of it is taken away, [`Online::close`], which alone cuts a stream a peer
//! carries.

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
};

use skyhook::{
    display::local::OpenSessions,
    remote::{Closing, Lender, ScriptLease},
};
use skyhook_base::{
    host::HostTotals,
    job::{ScriptId, ScriptLeases},
};
use skyhook_display::{Closure, identity::SessionId};
use skyhook_link::{Control, Parting, Refusal, Terminal};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{
    peer::{Admitted, Owner, PeerId, Role},
    root::Sought,
};
use crate::account::{AccountId, SignInId};

/// The control connections the server holds, each under the peer it is a connection
/// of, the streams opened on peers for sessions, display connections, and the sessions
/// rooted on peers. A machine has one connection at most, its newest. A client
/// has one for each terminal running with its key, each told from the others by the
/// terminal it names.
pub(crate) struct Online {
    held: Mutex<Held>,
    server: [u8; 16],
    /// Told whenever a stream or a rooted session is let go of: a close waits on it.
    released: watch::Sender<()>,
}

impl Default for Online {
    fn default() -> Self {
        let mut server = [0; 16];
        getrandom::fill(&mut server).expect("the system's random source is available");
        Self {
            held: Mutex::default(),
            server,
            released: watch::Sender::new(()),
        }
    }
}

#[derive(Default)]
struct Held {
    /// The number of the last connection, stream or root admitted. A session reopened
    /// under the same id gets a new number, out of reach of an earlier close.
    last: u64,
    peers: HashMap<PeerId, Present>,
    streams: HashMap<u64, Stream>,
    /// Only machines with live scripts. Admission, release and replacing control
    /// are ordered here; copying a snapshot needs just the machine's lock.
    scripts: HashMap<PeerId, Arc<Mutex<ScriptLeases>>>,
    /// The sessions open rooted on a machine or a client's terminal, each with its root,
    /// from when it is opened until it is closed.
    rooted: HashMap<SessionId, Rooted>,
    /// Each terminal a display connection names, under its client, as its first one
    /// offered it, until it is gone.
    terminals: HashMap<PeerId, HashMap<Terminal, Displayed>>,
    /// Whether the server is stopping: nothing is admitted from then on.
    stopping: bool,
    /// The machines whose daemons are stopping, each until its close is done: nothing is
    /// admitted on one meanwhile. Every other close is admitted against by the store.
    halting: HashSet<PeerId>,
    /// What sessions waiting for a peer watch, each under that peer and the session's
    /// account: told whenever what admits a stream there may have changed, so a session
    /// looks again at its own peer's changes alone and learns nothing of another
    /// account's.
    watched: HashMap<(PeerId, AccountId), watch::Sender<()>>,
}

/// Why a client's terminal is gone, once it is: its last control connection held
/// ended, or its display connection did while none was held, or its client was
/// revoked. It never comes back.
pub(crate) type Gone = Arc<OnceLock<Closure>>;

/// A terminal a display connection names: whether it is gone, and how its client's
/// listing shows it, kept for as long as it is not.
struct Displayed {
    gone: Gone,
    shown: Arc<skyhook_display::Terminal>,
}

/// What a close takes away: every root, as the server stops; what an account holds on
/// any; a peer; or one account's use of one machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    All,
    Account(AccountId),
    Peer(PeerId),
    Use(PeerId, AccountId),
}

impl Scope {
    /// Whether it takes away what `account`'s sessions hold on `peer`.
    fn covers(self, peer: PeerId, account: AccountId) -> bool {
        match self {
            Self::All => true,
            Self::Account(of) => account == of,
            Self::Peer(on) => peer == on,
            Self::Use(on, of) => peer == on && account == of,
        }
    }

    /// Whether it takes away `peer`, whose owner is `owner`, as a whole.
    fn takes(self, peer: PeerId, owner: Owner) -> bool {
        match self {
            Self::Peer(on) => peer == on,
            Self::Account(of) => owner == Owner::Account(of),
            Self::All | Self::Use(..) => false,
        }
    }
}

#[derive(Clone)]
pub(crate) enum On {
    Machine(PeerId),
    Terminal(PeerId, Terminal, Gone),
}

impl On {
    fn peer(&self) -> PeerId {
        match self {
            Self::Machine(peer) | Self::Terminal(peer, ..) => *peer,
        }
    }
}

struct Rooted {
    number: u64,
    on: On,
    account: AccountId,
    open: OpenSessions,
}

/// A peer's connections, of which there is one at least. Dropping a connection's
/// handle ends the connection, and fails as lost whatever stream is awaited on it. A
/// connection is held until its [`Holding`] goes, however it ended, or a machine's newer
/// connection replaces it in the turn that holds that one: nothing else lets one go.
struct Present {
    owner: Owner,
    /// When its first connection held began, in milliseconds since the Unix epoch: a
    /// machine's one, which a replacement begins again.
    since: i64,
    controls: Vec<(u64, Option<Terminal>, Arc<Control>)>,
}

/// A stream for `account`. It ends once it is cut, which only [`Online::close`] does for
/// one a peer carries, and [`Online::signed_out`] for a sign-in's.
struct Stream {
    account: AccountId,
    carries: Carries,
    /// How its session is to start nothing more on it, once a close says so.
    closing: Lender,
    cut: Cut,
}

/// How a stream, or whatever else ends a display connection, is ended, and what its
/// client is told of why, once it is: the first reason given. A display connection is
/// hushed as it is ended, or before, in the turn that will end it: from then on it is
/// pushed nothing.
#[derive(Clone)]
pub(crate) struct Cut {
    token: CancellationToken,
    hushed: CancellationToken,
    why: Arc<OnceLock<skyhook_display::Refusal>>,
}

impl Default for Cut {
    fn default() -> Self {
        let token = CancellationToken::new();
        Self {
            hushed: token.child_token(),
            token,
            why: Arc::default(),
        }
    }
}

impl Cut {
    pub(crate) fn end(&self, why: skyhook_display::Refusal) {
        let _ = self.why.set(why);
        self.token.cancel();
    }

    /// What its client is told of why it ends, once it is to.
    pub(crate) fn ended(&self) -> impl Future<Output = skyhook_display::Refusal> + use<> {
        let cut = self.clone();
        async move {
            cut.token.cancelled().await;
            let why = cut.why.get().cloned();
            why.expect("a cut is made with why")
        }
    }
}

/// What a display connection a close cuts is told.
fn departed(closure: Closure) -> skyhook_display::Refusal {
    match closure {
        Closure::Revoked => skyhook_display::Refusal::KeyRevoked,
        closure => skyhook_display::Refusal::Closed(closure),
    }
}

pub(crate) enum Carries {
    /// A client's display connection, which carries no calls: it is cut once what its
    /// client roots has ended.
    Display(PeerId),
    /// A display connection a sign-in admitted, which carries no calls: it is cut as
    /// the sign-in ends.
    SignedIn(SignInId),
    /// A stream to a peer, for a session's calls or for a listing without a session.
    Stream(Sought),
}

impl Carries {
    /// The peer that carries it, if a peer does.
    fn peer(&self) -> Option<PeerId> {
        match self {
            Self::Display(client) => Some(*client),
            Self::SignedIn(_) => None,
            Self::Stream(sought) => Some(sought.peer()),
        }
    }
}

impl Stream {
    /// Whether `scope` takes it away.
    fn in_scope(&self, scope: Scope) -> bool {
        let peer = self.carries.peer();
        peer.is_some_and(|peer| scope.covers(peer, self.account))
    }
}

/// How a close parts with the peers it takes away as a whole, once what they carried
/// has ended.
fn parting(closure: Closure) -> Option<Parting> {
    match closure {
        Closure::MachineRevoked | Closure::Revoked => Some(Parting::Refused(Refusal::Revoked)),
        Closure::AccountDeleted => Some(Parting::Refused(Refusal::Unknown)),
        Closure::MachineStopped => Some(Parting::Stopped),
        _ => None,
    }
}

struct Script {
    online: Arc<Online>,
    peer: PeerId,
    number: u64,
}

impl Drop for Script {
    fn drop(&mut self) {
        let mut held = self.online.held();
        held.last += 1;
        let scripts = held.scripts[&self.peer].clone();
        let mut live = scripts.lock().unwrap();
        live.through.number = held.last;
        live.sessions.remove(&self.number);
        if live.sessions.is_empty() {
            held.scripts.remove(&self.peer);
            // Control may keep the last set until the next retirement.
            live.sessions = HashMap::new();
        }
        drop(live);
        if let Some((_, _, control)) = held.peers.get(&self.peer).and_then(|p| p.controls.last()) {
            control.scripts(scripts);
        }
    }
}

fn empty_scripts(through: ScriptId) -> Arc<Mutex<ScriptLeases>> {
    Arc::new(Mutex::new(ScriptLeases {
        through,
        sessions: HashMap::new(),
    }))
}

impl Online {
    pub(super) fn script(self: &Arc<Self>, peer: PeerId, session: &str) -> ScriptLease {
        let mut held = self.held();
        held.last += 1;
        let id = ScriptId {
            server: self.server,
            number: held.last,
        };
        let scripts = held
            .scripts
            .entry(peer)
            .or_insert_with(|| empty_scripts(id));
        let mut live = scripts.lock().unwrap();
        live.through = id;
        live.sessions.insert(id.number, session.to_owned());
        ScriptLease {
            id,
            owner: Box::new(Script {
                online: self.clone(),
                peer,
                number: id.number,
            }),
        }
    }

    pub(super) fn offline_scripts(&self, peer: PeerId) -> Option<ScriptLeases> {
        let held = self.held();
        if held.peers.contains_key(&peer) {
            return None;
        }
        let scripts = held.scripts.get(&peer)?.clone();
        drop(held);
        Some(scripts.lock().unwrap().clone())
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Told once what admits a stream for `account` to `peer` may have changed.
    pub(crate) fn watch(&self, peer: PeerId, account: AccountId) -> watch::Receiver<()> {
        let mut held = self.held();
        let watched = held.watched.entry((peer, account));
        watched
            .or_insert_with(|| watch::Sender::new(()))
            .subscribe()
    }

    pub(crate) fn changed(&self, scope: Scope) {
        self.held().changed(scope);
    }

    /// Hold `control`, a control connection of `peer`, of `terminal` for a client,
    /// until what this returns is dropped or the peer's connections are. A client's are
    /// held together. A machine has one: its connection is held only while none is, or
    /// in place of `silent`, the one its caller found not to answer, which is closed,
    /// failing the streams awaited on it, which are then asked of this one. Another held
    /// is handed back with `control`, for the caller to challenge in turn.
    pub(crate) fn hold(
        self: &Arc<Self>,
        peer: &Admitted,
        terminal: Option<Terminal>,
        control: Control,
        silent: Option<Connection>,
    ) -> Result<Holding, Contested> {
        let mut guard = self.held();
        let held = &mut *guard;
        let since = chrono::Utc::now().timestamp_millis();
        let present = held.peers.entry(peer.id).or_insert_with(|| Present {
            owner: peer.class.owner(),
            since,
            controls: Vec::new(),
        });
        if peer.class.kind() == Role::Machine
            && let Some((connection, _, old)) = present.controls.last()
        {
            let now = (Connection(*connection), old.clone());
            if Some(now.0) != silent {
                return Err(Contested {
                    control: Box::new(control),
                    held: now,
                });
            }
            present.controls.clear();
            present.since = since;
            now.1.close();
        }
        held.last += 1;
        let connection = held.last;
        let scripts = (peer.class.kind() == Role::Machine).then(|| {
            held.scripts.get(&peer.id).cloned().unwrap_or_else(|| {
                empty_scripts(ScriptId {
                    server: self.server,
                    number: connection,
                })
            })
        });
        control.held(scripts);
        present
            .controls
            .push((connection, terminal, Arc::new(control)));
        held.changed(Scope::Peer(peer.id));
        drop(guard);
        Ok(Holding {
            online: self.clone(),
            peer: peer.id,
            terminal,
            connection,
        })
    }

    /// Keep `session` of `account`, open in `open`, among the sessions rooted `on` a
    /// peer, until it is unrooted; ended at once if what it is rooted on is gone or
    /// being closed.
    pub(crate) fn root(&self, session: SessionId, on: On, account: AccountId, open: OpenSessions) {
        let mut held = self.held();
        let gone = match &on {
            On::Terminal(.., gone) => gone.get().copied(),
            On::Machine(_) => None,
        };
        let closed = (held.stopping.then_some(Closure::Stopping)).or_else(|| {
            held.halting
                .contains(&on.peer())
                .then_some(Closure::MachineStopped)
        });
        match gone.or(closed) {
            Some(closure) => open.end(session, closure),
            None => {
                held.last += 1;
                let rooted = Rooted {
                    number: held.last,
                    on,
                    account,
                    open,
                };
                drop(held.rooted.insert(session, rooted));
            }
        }
    }

    /// Keep `terminal` of `client`, which a display connection names, shown as `shown`
    /// unless another of its display connections named it first, until it is gone.
    pub(crate) fn displaying(
        self: &Arc<Self>,
        client: PeerId,
        terminal: Terminal,
        shown: skyhook_display::Terminal,
    ) -> Displaying {
        let mut held = self.held();
        let displayed = held.terminals.entry(client).or_default();
        let displayed = displayed.entry(terminal).or_insert_with(|| Displayed {
            gone: Gone::default(),
            shown: Arc::new(shown),
        });
        let gone = displayed.gone.clone();
        drop(held);
        Displaying {
            online: self.clone(),
            terminal: (client, terminal),
            gone,
        }
    }

    /// No longer keep `session` among the sessions rooted on peers: it is closed, and is
    /// not opened again before this.
    pub(crate) fn unroot(&self, session: SessionId) {
        self.held().rooted.remove(&session);
        self.released.send_replace(());
    }

    /// The newest control connection of `peer`, if it has one and its daemon is not
    /// stopping.
    pub(crate) fn control(&self, peer: PeerId) -> Option<Arc<Control>> {
        let held = self.held();
        if held.halting.contains(&peer) {
            return None;
        }
        let (_, _, control) = held.peers.get(&peer)?.newest()?;
        Some(control.clone())
    }

    pub(crate) fn terminal(&self, client: PeerId, terminal: Terminal) -> Option<Arc<Control>> {
        let held = self.held();
        let mut controls = held.peers.get(&client)?.controls.iter().rev();
        let found = controls.find(|(_, held, _)| *held == Some(terminal));
        found.map(|(_, _, control)| control.clone())
    }

    /// Keep a stream for `account`, which `carries` says what of, until what this
    /// returns is dropped, and tell it once a close takes it away; none while the server
    /// stops or the daemon of the peer carrying it does, which the store cannot refuse.
    pub(crate) fn stream(
        self: &Arc<Self>,
        account: AccountId,
        carries: Carries,
    ) -> Option<Carried> {
        let mut held = self.held();
        let halting = carries
            .peer()
            .is_some_and(|peer| held.halting.contains(&peer));
        if held.stopping || halting {
            return None;
        }
        held.last += 1;
        let (number, cut) = (held.last, Cut::default());
        let closing = Lender::default();
        let told = closing.closing();
        let stream = Stream {
            account,
            carries,
            closing,
            cut: cut.clone(),
        };
        held.streams.insert(number, stream);
        Some(Carried {
            online: self.clone(),
            number,
            cut,
            told,
        })
    }

    /// End the sessions rooted in `scope` and tell every stream there to start nothing
    /// more. A stopping server or daemon refuses admission here; for every other close
    /// the caller holds the turn that committed the refusal. What this returns waits for
    /// those sessions and streams to finish in order before cutting display connections
    /// and parting with the peers taken as a whole. A later grant may admit new ones
    /// meanwhile: the close neither waits for them nor ends them.
    pub(crate) fn close(
        self: &Arc<Self>,
        scope: Scope,
        closure: Closure,
        why: &dyn Fn(&Sought, AccountId) -> Closing,
    ) -> impl Future<Output = ()> + Send + use<> {
        let mut held = self.held();
        match (scope, closure) {
            (Scope::All, _) => held.stopping = true,
            (Scope::Peer(machine), Closure::MachineStopped) => drop(held.halting.insert(machine)),
            _ => {}
        }
        let last = held.last;
        if let Scope::Peer(client) = scope
            && let Some(terminals) = held.terminals.remove(&client)
        {
            for displayed in terminals.into_values() {
                let _ = displayed.gone.set(closure);
            }
        }
        for (session, rooted) in &held.rooted {
            if scope.covers(rooted.on.peer(), rooted.account) {
                rooted.open.end(*session, closure);
            }
        }
        let mut streams = Vec::new();
        for (&number, stream) in &held.streams {
            match &stream.carries {
                Carries::Stream(sought) if stream.in_scope(scope) => {
                    streams.push((number, sought.clone(), stream.account));
                }
                // Hush a deleted account's displays before any notice of its deletion.
                Carries::Display(_) | Carries::SignedIn(_)
                    if scope == Scope::Account(stream.account) =>
                {
                    stream.cut.hushed.cancel();
                }
                _ => {}
            }
        }
        drop(held);
        // `why` may read the store, and reads the peers online: not while they are locked.
        // Nothing in scope is admitted meanwhile, by the turn the caller holds or by what
        // was set above.
        let told: Vec<_> = (streams.into_iter())
            .map(|(number, sought, account)| (number, why(&sought, account)))
            .collect();
        let mut held = self.held();
        for (number, closing) in told {
            if let Some(stream) = held.streams.get(&number) {
                stream.closing.take_back(closing);
            }
        }
        held.changed(scope);
        drop(held);
        let closing = Underway {
            online: self.clone(),
            scope,
            closure,
        };
        async move {
            let online = &closing.online;
            online.drained(scope, closure, last).await;
            let held = online.held();
            if let Some(parting) = parting(closure) {
                let peers = held.peers.iter();
                let taken = peers.filter(|(peer, present)| scope.takes(**peer, present.owner));
                taken.for_each(|(_, present)| present.part(parting, last));
            }
            for (&number, stream) in &held.streams {
                if number <= last && stream.in_scope(scope) {
                    stream.cut.end(departed(closure));
                }
            }
        }
    }

    /// Once every root and session stream taken by this close has gone.
    async fn drained(&self, scope: Scope, closure: Closure, last: u64) {
        let mut told = false;
        loop {
            let mut released = self.released.subscribe();
            let (sessions, streams) = self.held().holding(scope, last);
            if sessions == 0 && streams == 0 {
                return;
            }
            if !told {
                tracing::info!(
                    ?scope, %closure, sessions, streams,
                    "a close waits for the sessions and streams it closed to end"
                );
                told = true;
            }
            let _ = released.changed().await;
        }
    }

    /// Refuse every call from now on on the streams sessions hold to `machine` as a target,
    /// hidden as it is now, leaving what runs there to finish; its other streams, a root's
    /// among them, are untouched, and one a close has taken back stays as that close told.
    pub(crate) fn bar(&self, machine: PeerId) {
        let held = self.held();
        for stream in held.streams.values() {
            if let Carries::Stream(Sought::Target {
                machine: on,
                target,
                ..
            }) = &stream.carries
                && *on == machine
            {
                let hidden = super::Unreachable::Hidden(target.clone()).into();
                stream.closing.take_back(Closing::Barred(hidden));
            }
        }
    }

    /// Cut the display connections each of `sign_ins`, which have ended, admitted.
    pub(crate) fn signed_out(&self, sign_ins: &[SignInId]) {
        for stream in self.held().streams.values() {
            if let Carries::SignedIn(sign_in) = stream.carries
                && sign_ins.contains(&sign_in)
            {
                stream.cut.end(skyhook_display::Refusal::SignedOut);
            }
        }
    }

    pub(crate) fn stopping(&self) -> bool {
        self.held().stopping
    }

    pub(crate) fn peers(&self) -> HashSet<PeerId> {
        self.held().peers.keys().copied().collect()
    }

    pub(crate) fn present(&self, peer: PeerId) -> bool {
        self.held().peers.contains_key(&peer)
    }

    /// When the connection held of `peer` longest began, in milliseconds since the Unix
    /// epoch: a machine's one; none while it is offline.
    pub(crate) fn connected(&self, peer: PeerId) -> Option<i64> {
        self.held().peers.get(&peer).map(|present| present.since)
    }

    /// The totals of its host that the connection of `peer` its row shows
    /// ([`Held::reporting`]) told last; none while it has none, or that connection has
    /// told none.
    pub(crate) fn totals(&self, peer: PeerId) -> Option<HostTotals> {
        let held = self.held();
        let (_, _, control) = held.reporting(peer)?;
        control.told()
    }

    /// The terminals of `client` connected now, in the order their display connections
    /// began.
    pub(crate) fn terminals(&self, client: PeerId) -> Vec<Arc<skyhook_display::Terminal>> {
        let held = self.held();
        let displayed = held
            .terminals
            .get(&client)
            .into_iter()
            .flat_map(HashMap::values);
        let mut terminals: Vec<_> = displayed.map(|displayed| displayed.shown.clone()).collect();
        drop(held);
        terminals.sort_by_key(|terminal| terminal.connected);
        terminals
    }
}

impl Held {
    /// The connection of `peer` whose totals its row shows, only while the row shows it
    /// online: a machine's one, and a client's newest whose terminal is listed.
    fn reporting(&self, peer: PeerId) -> Option<&(u64, Option<Terminal>, Arc<Control>)> {
        let listed = self.terminals.get(&peer);
        let shown =
            |terminal: &Terminal| listed.is_some_and(|listed| listed.contains_key(terminal));
        let mut controls = self.peers.get(&peer)?.controls.iter().rev();
        controls.find(|(_, terminal, _)| terminal.as_ref().is_none_or(shown))
    }

    fn holds(&self, (client, terminal): (PeerId, Terminal)) -> bool {
        let controls = self.peers.get(&client).map(|present| &present.controls);
        controls.is_some_and(|controls| controls.iter().any(|(_, of, _)| *of == Some(terminal)))
    }

    fn holding(&self, scope: Scope, last: u64) -> (usize, usize) {
        let sessions = self.rooted.values().filter(|rooted| {
            rooted.number <= last && scope.covers(rooted.on.peer(), rooted.account)
        });
        let streams = self.streams.iter().filter(|&(&number, stream)| {
            number <= last && stream.in_scope(scope) && matches!(stream.carries, Carries::Stream(_))
        });
        (sessions.count(), streams.count())
    }

    /// What admits a stream for an account to a peer `scope` covers may have changed:
    /// each session waiting there looks again.
    fn changed(&mut self, scope: Scope) {
        self.watched.retain(|&(peer, account), watched| {
            if scope.covers(peer, account) {
                watched.send_replace(());
            }
            watched.receiver_count() > 0
        });
    }

    /// `terminal` is gone, for `closure`: each session it roots ends, and so does one
    /// rooted on it from now on.
    fn gone(&mut self, terminal: (PeerId, Terminal), closure: Closure) {
        let (client, of) = terminal;
        if let Some(displayed) = self.terminals.get_mut(&client) {
            if let Some(displayed) = displayed.remove(&of) {
                let _ = displayed.gone.set(closure);
            }
            if displayed.is_empty() {
                self.terminals.remove(&client);
            }
        }
        for (session, rooted) in &self.rooted {
            if let On::Terminal(client, of, _) = &rooted.on
                && (*client, *of) == terminal
            {
                rooted.open.end(*session, closure);
            }
        }
        self.changed(Scope::Peer(terminal.0));
    }
}

impl Present {
    /// Its newest connection, which is asked for streams.
    fn newest(&self) -> Option<&(u64, Option<Terminal>, Arc<Control>)> {
        self.controls.last()
    }

    fn part(&self, parting: Parting, last: u64) {
        for (number, _, control) in &self.controls {
            if *number > last {
                break;
            }
            control.part(parting);
        }
    }
}

/// A close under way: once it is done, or given up, what it closed is admitted again as
/// the store says, unless it never comes back.
struct Underway {
    online: Arc<Online>,
    scope: Scope,
    closure: Closure,
}

impl Drop for Underway {
    fn drop(&mut self) {
        if let (Scope::Peer(machine), Closure::MachineStopped) = (self.scope, self.closure) {
            let mut held = self.online.held();
            held.halting.remove(&machine);
            held.changed(Scope::Peer(machine));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Connection(u64);

/// A machine's control connection not held, as another of the machine's is: `held`.
pub(crate) struct Contested {
    pub(crate) control: Box<Control>,
    pub(crate) held: (Connection, Arc<Control>),
}

/// A control connection held, until this goes. Its holder lets it go in the turn that
/// pushes what that changed of its peer's rows.
pub(crate) struct Holding {
    online: Arc<Online>,
    peer: PeerId,
    terminal: Option<Terminal>,
    connection: u64,
}

impl Holding {
    /// Whether its peer's row shows the totals its connection tells.
    pub(crate) fn shown(&self) -> bool {
        let held = self.online.held();
        let reporting = held.reporting(self.peer);
        reporting.is_some_and(|(connection, ..)| *connection == self.connection)
    }
}

/// A display connection of a client's terminal, for as long as this is kept: once it
/// goes while no control connection of that terminal is held, the terminal is gone.
pub(crate) struct Displaying {
    online: Arc<Online>,
    terminal: (PeerId, Terminal),
    pub(crate) gone: Gone,
}

pub(crate) struct Carried {
    online: Arc<Online>,
    number: u64,
    cut: Cut,
    told: watch::Receiver<Option<Closing>>,
}

impl Carried {
    /// Completes once the stream is to end. Only [`Online`] ends it, so no holder is
    /// handed what could.
    pub(crate) fn cut(&self) -> tokio_util::sync::WaitForCancellationFutureOwned {
        self.cut.token.clone().cancelled_owned()
    }

    /// What its client is told of why it ends, once it is to.
    pub(crate) fn ended(&self) -> impl Future<Output = skyhook_display::Refusal> + use<> {
        self.cut.ended()
    }

    /// Cancelled once a display connection it carries is to be pushed nothing more.
    pub(crate) fn hushed(&self) -> CancellationToken {
        self.cut.hushed.clone()
    }

    pub(crate) fn closing(&self) -> watch::Receiver<Option<Closing>> {
        self.told.clone()
    }
}

impl Drop for Carried {
    fn drop(&mut self) {
        self.online.held().streams.remove(&self.number);
        self.online.released.send_replace(());
    }
}

impl Drop for Displaying {
    fn drop(&mut self) {
        let mut held = self.online.held();
        if !held.holds(self.terminal) {
            held.gone(self.terminal, Closure::Left);
        }
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        let mut held = self.online.held();
        if let Entry::Occupied(mut present) = held.peers.entry(self.peer) {
            let controls = &mut present.get_mut().controls;
            controls.retain(|(connection, ..)| *connection != self.connection);
            if controls.is_empty() {
                present.remove();
            }
        }
        let terminal = self.terminal.map(|terminal| (self.peer, terminal));
        if let Some(terminal) = terminal.filter(|terminal| !held.holds(*terminal)) {
            held.gone(terminal, Closure::Left);
        }
    }
}

#[cfg(test)]
mod tests {
    use skyhook_display::Attendance::Attended;
    use std::pin::Pin;

    use crate::account::SignInId;

    use futures_util::FutureExt as _;
    use skyhook_link::{Identity, Tickets};
    use tokio_util::task::AbortOnDropHandle;

    use super::*;
    use crate::{
        http::tests::sockets,
        link::peer::{Class, MachineName},
        tests::bounded,
    };

    /// A machine's row shows the totals of its one connection; a client's those of its
    /// newest connection whose terminal is listed, and none while it lists no terminal,
    /// as it is then offline: its terminals' control connections come before their
    /// display connections.
    #[tokio::test]
    async fn a_row_shows_the_totals_of_its_newest_connection_it_shows_online() {
        let online = Arc::new(Online::default());
        let tickets = Tickets::default();
        let mut kept = Vec::new();
        let mut connect = async |peer: &Admitted, terminal: Option<Terminal>| {
            let (staying, server) = sockets().await;
            let key = Identity::generate().public_key();
            let (control, connection) = tickets.control(key, server);
            kept.push((staying, AbortOnDropHandle::new(tokio::spawn(connection))));
            let held = online.hold(peer, terminal, control, None);
            held.unwrap_or_else(|_| panic!("another connection was held"))
        };
        let admitted = |id, class| Admitted {
            id: PeerId(id),
            class,
            name: MachineName::reported("peer"),
        };
        let machine = admitted(1, Class::Machine(Owner::System));
        assert!(connect(&machine, None).await.shown());

        let client = admitted(2, Class::Client(AccountId(7)));
        let [older, newer] = [(); 2].map(|()| Terminal::generate());
        let first = connect(&client, Some(older)).await;
        let second = connect(&client, Some(newer)).await;
        assert!(!first.shown() && !second.shown());
        let displayed = || skyhook_display::Terminal {
            connected: 0,
            serving: None,
        };
        let shown_older = online.displaying(client.id, older, displayed());
        assert!(first.shown() && !second.shown());
        let shown_newer = online.displaying(client.id, newer, displayed());
        assert!(!first.shown() && second.shown());
        // A terminal stays listed while its control connection is held.
        drop(shown_newer);
        assert!(!first.shown() && second.shown());
        drop(second);
        assert!(first.shown());
        drop(shown_older);
        assert!(first.shown());
    }

    /// A machine's control connection is held only in place of the one held before it
    /// that its caller found silent, which then ends; while another is held it is handed
    /// back. A client's are held together, each until it goes; a close of the client's
    /// account ends them, and no other account's.
    #[tokio::test]
    async fn a_machines_connection_replaces_only_one_found_silent_and_a_clients_are_held_together()
    {
        let online = Arc::new(Online::default());
        let tickets = Tickets::default();
        let admitted = |id, class| Admitted {
            id: PeerId(id),
            class,
            name: MachineName::reported("peer"),
        };
        // A control connection whose peer stays: it ends once its handle is dropped.
        type Link = Pin<Box<dyn Future<Output = ()>>>;
        let connect = async |peer: &Admitted| -> (Result<Holding, Contested>, Link) {
            let (staying, server) = sockets().await;
            let key = Identity::generate().public_key();
            let (control, connection) = tickets.control(key, server);
            let connection: Link = Box::pin(async move {
                connection.await;
                drop(staying);
            });
            let terminal = match peer.class {
                Class::Machine(_) => None,
                Class::Client(_) => Some(Terminal::generate()),
            };
            (online.hold(peer, terminal, control, None), connection)
        };
        let held = |peer: &Admitted| {
            let held = online.held();
            let present = held.peers.get(&peer.id);
            present.map_or(0, |present| present.controls.len())
        };
        let running = |connection: &mut Link| connection.now_or_never().is_none();
        let held_now = |holding: Result<Holding, Contested>| match holding {
            Ok(holding) => holding,
            Err(_) => panic!("another connection was held"),
        };

        let machine = admitted(1, Class::Machine(Owner::System));
        let (first, mut replaced) = connect(&machine).await;
        let first = held_now(first);
        let (contested, mut replacement) = connect(&machine).await;
        let Err(Contested {
            control,
            held: silent,
        }) = contested
        else {
            panic!("a machine's second connection was held beside its first");
        };
        assert!(running(&mut replaced));
        assert_eq!(held(&machine), 1);
        // A close begun by the old daemon must not part with its replacement.
        let lost = |_: &Sought, _| Closing::Lost;
        let stopping = online.close(Scope::Peer(machine.id), Closure::MachineStopped, &lost);
        let second = held_now(online.hold(&machine, None, *control, Some(silent.0)));
        bounded(replaced).await;
        bounded(stopping).await;
        assert!(running(&mut replacement));
        assert_eq!(held(&machine), 1);
        // The one that was replaced leaves its replacement held when it goes.
        drop(first);
        assert_eq!(online.peers(), HashSet::from([machine.id]));
        drop(second);
        assert!(online.peers().is_empty());

        let account = AccountId(7);
        let client = admitted(2, Class::Client(account));
        let (_first, mut kept) = connect(&client).await;
        let (second, _connection) = connect(&client).await;
        let second = held_now(second);
        assert!(running(&mut kept));
        assert_eq!(held(&client), 2);
        drop(second);
        assert_eq!(held(&client), 1);
        let other = admitted(3, Class::Client(AccountId(8)));
        let (_other, mut others) = connect(&other).await;
        bounded(online.close(Scope::Account(account), Closure::AccountDeleted, &lost)).await;
        bounded(kept).await;
        assert!(running(&mut others));
    }

    /// A terminal is held as its display connection offered it, the directory it serves
    /// among it, from when that connection begins until the terminal is gone: its display
    /// connection ending while a control connection of it is held leaves it, and that
    /// control connection ending then takes it away.
    #[tokio::test]
    async fn a_terminal_is_held_with_the_directory_it_serves_until_gone() {
        let online = Arc::new(Online::default());
        let client = Admitted {
            id: PeerId(2),
            class: Class::Client(AccountId(7)),
            name: MachineName::reported("laptop"),
        };
        let terminal = Terminal::generate();
        let shown = skyhook_display::Terminal {
            connected: 1,
            serving: Some(skyhook_display::Serving {
                root: "/work".to_owned(),
                file: skyhook_config::shown::Shown::default(),
            }),
        };
        let held = || online.terminals(client.id);
        let displaying = online.displaying(client.id, terminal, shown.clone());
        let shown = Arc::new(shown);
        assert_eq!(held(), std::slice::from_ref(&shown));
        let (_staying, server) = sockets().await;
        let key = Identity::generate().public_key();
        let (control, _connection) = Tickets::default().control(key, server);
        let holding = online.hold(&client, Some(terminal), control, None);
        let Ok(holding) = holding else {
            panic!("a client's connection was refused");
        };
        drop(displaying);
        assert_eq!(held(), [shown]);
        drop(holding);
        assert!(held().is_empty());
    }

    /// A session waiting for a peer is told of what changes there for its own account
    /// alone: another account's client coming online, or that account's close, tells it
    /// nothing; a close covering its account's use of the machine does, and so does the
    /// machine's connection.
    #[tokio::test]
    async fn a_session_waiting_for_a_peer_is_told_of_its_own_changes_alone() {
        let online = Arc::new(Online::default());
        let tickets = Tickets::default();
        let (alice, bob) = (AccountId(7), AccountId(8));
        let hold = async |id, class, terminal| {
            let peer = Admitted {
                id: PeerId(id),
                class,
                name: MachineName::reported("peer"),
            };
            let (staying, server) = sockets().await;
            let key = Identity::generate().public_key();
            let (control, connection) = tickets.control(key, server);
            let holding = online.hold(&peer, terminal, control, None);
            (staying, connection, holding.ok().unwrap())
        };
        let mut watched = online.watch(PeerId(1), alice);
        let _bobs = hold(2, Class::Client(bob), Some(Terminal::generate())).await;
        let lost = |_: &Sought, _| Closing::Lost;
        bounded(online.close(Scope::Account(bob), Closure::AccountDeleted, &lost)).await;
        assert!(!watched.has_changed().unwrap());
        let withdrawn = Scope::Use(PeerId(1), alice);
        bounded(online.close(withdrawn, Closure::MachineWithdrawn, &lost)).await;
        assert!(watched.has_changed().unwrap());
        watched.borrow_and_update();
        let _machine = hold(1, Class::Machine(Owner::System), None).await;
        assert!(watched.has_changed().unwrap());
    }

    /// While a machine's daemon stops nothing is admitted on it: its control connection
    /// is asked for no stream, no stream to it is kept, and a session rooted on it then
    /// ends as it is rooted. The close is done only once the sessions rooted there before
    /// it have closed.
    #[tokio::test]
    async fn nothing_is_admitted_on_a_stopping_machine_and_its_close_waits_for_its_sessions() {
        let online = Arc::new(Online::default());
        let machine = Admitted {
            id: PeerId(1),
            class: Class::Machine(Owner::System),
            name: MachineName::reported("peer"),
        };
        let (_staying, server) = sockets().await;
        let key = Identity::generate().public_key();
        let (control, _connection) = Tickets::default().control(key, server);
        let _holding = online.hold(&machine, None, control, None);
        let (account, open) = (AccountId(7), OpenSessions::default());
        let on = || On::Machine(machine.id);
        let rooted = SessionId::from_bytes([1; 16]);
        online.root(rooted, on(), account, open.clone());
        let lost = |_: &Sought, _| Closing::Lost;
        let closing = online.close(Scope::Peer(machine.id), Closure::MachineStopped, &lost);
        let mut closing = Box::pin(closing);
        assert!((&mut closing).now_or_never().is_none());
        assert!(online.control(machine.id).is_none());
        let sought = Sought::Root {
            machine: machine.id,
            workspace: "/work".into(),
        };
        let stream = online.stream(account, Carries::Stream(sought));
        assert!(stream.is_none());
        let late = SessionId::from_bytes([2; 16]);
        online.root(late, on(), account, open);
        assert!(!online.held().rooted.contains_key(&late));
        online.unroot(rooted);
        bounded(closing).await;
    }

    /// A close waits for the roots and streams it ended, not another account's or
    /// those a new grant admits, even when the same session reopens on the same machine.
    #[tokio::test]
    async fn a_close_waits_only_for_the_instances_it_ended() {
        let (machine, account, other) = (PeerId(1), AccountId(7), AccountId(8));
        let rooted = SessionId::from_bytes([1; 16]);
        let theirs = SessionId::from_bytes([2; 16]);
        let on = || On::Machine(machine);
        let sought = || {
            Carries::Stream(Sought::Root {
                machine,
                workspace: "/work".into(),
            })
        };
        let lost = |_: &Sought, _| Closing::Lost;
        for (scope, closure) in [
            (Scope::Account(account), Closure::AccountDeleted),
            (Scope::Use(machine, account), Closure::MachineWithdrawn),
        ] {
            let online = Arc::new(Online::default());
            let open = OpenSessions::default();
            online.root(rooted, on(), account, open.clone());
            online.root(theirs, on(), other, open.clone());
            let stream = online.stream(account, sought()).unwrap();
            let display = online.stream(account, Carries::Display(machine)).unwrap();
            let mut closing = Box::pin(online.close(scope, closure, &lost));
            assert!(stream.closing().borrow().is_some());
            assert!((&mut closing).now_or_never().is_none());
            // Release the root and stream in either order. Both must go before the cut.
            if closure == Closure::MachineWithdrawn {
                online.unroot(rooted);
                assert!((&mut closing).now_or_never().is_none());
                online.root(rooted, on(), account, open);
                let later = [sought(), Carries::Display(machine)]
                    .map(|what| online.stream(account, what).unwrap());
                drop(stream);
                bounded(closing).await;
                for stream in later {
                    assert!(stream.cut().now_or_never().is_none());
                }
            } else {
                drop(stream);
                assert!((&mut closing).now_or_never().is_none());
                online.unroot(rooted);
                bounded(closing).await;
            }
            assert!(display.cut().now_or_never().is_some());
        }
    }

    /// A creation waiting for its terminal's control connection, which never arrives,
    /// is woken once the terminal is gone and refused as a launch after it is: nothing
    /// of it stays claimed, and no task of it is left.
    #[tokio::test]
    async fn a_creation_waiting_on_a_terminal_that_goes_is_refused() {
        use skyhook::session::SessionStore;
        use skyhook_display::{List, Place, Refusal};

        use crate::{
            sessions::tests::{Hosted, directory, displayed, held_open, registered},
            tests::until,
        };
        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = Terminal::generate();
        let creating = displayed(&hosted, &identity, &root, terminal).await;
        let leaving = displayed(&hosted, &identity, &root, terminal).await;
        let catalog =
            crate::sessions::tests::catalog(&creating, "skyhook", skyhook_display::PlaceKind::Own);
        let opening = crate::sessions::tests::opening(&catalog.await.unwrap(), Place::Own);
        let online = hosted.app.links.online.clone();
        let created = tokio::spawn(async move { creating.open(opening).await.map(drop) });
        // Its root is sought, and waits for the terminal.
        let watching = || {
            online
                .held()
                .watched
                .values()
                .any(|watched| watched.receiver_count() > 0)
        };
        until(async || watching().then_some(())).await;
        drop(leaving);
        let refused = bounded(created).await.unwrap().unwrap_err();
        assert_eq!(refused, Refusal::Closed(Closure::Left));
        bounded(held_open(&hosted, "alice").await.stopped()).await;
        let web = hosted.connect("alice").await;
        assert!(
            bounded(web.call(List::newest()))
                .await
                .unwrap()
                .rows
                .is_empty()
        );
        let sessions = hosted.sessions("alice").await;
        assert!(SessionStore::ids(&sessions).await.unwrap().is_empty());
    }
    /// A terminal's opening that fails leaves nothing rooted on the terminal: here a
    /// resume whose journal another process holds.
    #[tokio::test]
    async fn a_failed_opening_leaves_nothing_rooted_on_its_terminal() {
        use skyhook::{
            product::{Product, Skyhook},
            session::SessionStore,
        };
        use skyhook_display::{Opening, Refusal, Shutdown};

        use crate::sessions::tests::{Hosted, SPEAKS, directory, registered, tether};
        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let opening = terminal.opening("skyhook").await;
        let viewer = bounded(terminal.sessions.open(opening)).await.unwrap();
        let session = viewer.facts().id;
        bounded(viewer.call(Shutdown)).await.unwrap();
        let kept = hosted.sessions("alice").await;
        let host = Skyhook.profile().host;
        let held = SessionStore::open(&kept, session, &host, skyhook::product::schema(&Skyhook));
        let _held = bounded(held).await.unwrap();
        let resumed = bounded(terminal.sessions.open(Opening::resume(session, Attended))).await;
        assert_eq!(resumed.err().unwrap(), Refusal::AlreadyOpen(session));
        let online = &hosted.app.links.online;
        assert!(!online.held().rooted.contains_key(&session));
    }

    /// A sign-out hushes that sign-in's display connection alone, not the account's other
    /// ones nor its terminals'; an account's deletion hushes every display connection of
    /// the account, signed-in and terminal, and nobody else's.
    #[test]
    fn a_cut_hushes_the_connections_it_ends_alone() {
        let online = Arc::new(Online::default());
        let sign_in = |id: i64| serde_json::from_value::<SignInId>(serde_json::json!(id)).unwrap();
        let (alice, bob) = (AccountId(1), AccountId(2));
        let streams = [
            (alice, Carries::SignedIn(sign_in(1))),
            (alice, Carries::SignedIn(sign_in(2))),
            (alice, Carries::Display(PeerId(7))),
            (bob, Carries::SignedIn(sign_in(3))),
            (bob, Carries::Display(PeerId(8))),
        ];
        let carried = streams.map(|(account, carries)| online.stream(account, carries).unwrap());
        let hushed = || {
            carried
                .each_ref()
                .map(|carried| carried.hushed().is_cancelled())
        };
        online.signed_out(&[sign_in(1)]);
        assert_eq!(hushed(), [true, false, false, false, false]);
        let lost = |_: &Sought, _| Closing::Lost;
        let _closing = online.close(Scope::Account(bob), Closure::AccountDeleted, &lost);
        assert_eq!(hushed(), [true, false, false, true, true]);
    }
}
