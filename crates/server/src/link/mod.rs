//! The server's end of its links: the peers enrolled with it, each a machine's daemon,
//! the system's or an account's own, or a command line registered to an account, the
//! tokens that enrol more, the control connections of the peers that are online, the
//! streams sessions have to the machines and terminals they are rooted on and to the
//! machines their targets name, and clients' display connections.

use std::sync::Arc;

use skyhook::db::{Db, DbResult, params};
use skyhook_link::{
    Control, PublicKey, Purpose, Refusal, ServerUrl, Socket, Terminal, Tickets, Unadmitted,
    Version, challenge,
};

use skyhook_display::Closure;

use crate::{
    Error,
    account::{Account, Asker},
    notices::Notices,
    store::Database,
};

mod enrolment;
mod hosts;
mod online;
mod peer;
mod root;

pub(crate) use enrolment::{Enrols, Whose, issue, kept};
pub(crate) use hosts::{Concerned, Told, Watched, hosts};
pub(crate) use online::{Carried, Carries, Cut, Gone, On, Online, Scope};
use online::{Connection, Contested, Displaying, Holding};
pub(crate) use peer::{
    Admitted, Class, Machine, MachineName, MachineSettings, Machines, Owner, OwnerKind, PeerId,
    PeerStatus, Role, Visibility, named, owned_machines,
};
pub(crate) use root::{InitialRoot, Sought, Unreachable, Which};

/// The version of the protocol a machine's daemon and a client's control connection
/// speak on a link's streams.
const PROTOCOL: u32 = skyhook_root::VERSION;

/// The versions a peer's control connection states to be admitted.
const VERSION: Version = Version {
    link: skyhook_link::VERSION,
    protocol: PROTOCOL,
};

fn version(purpose: Purpose) -> Version {
    match purpose {
        Purpose::Control(_) | Purpose::Stream => VERSION,
        Purpose::Display => Version {
            protocol: skyhook_display::wire::VERSION,
            ..VERSION
        },
    }
}

pub(crate) struct Accepted<S> {
    pub(crate) peer: Admitted,
    pub(crate) key: PublicKey,
    pub(crate) socket: S,
}

pub(crate) struct Links {
    db: Arc<Database>,
    /// The URL a peer must prove itself to, if the deployment sets one.
    server: Option<ServerUrl>,
    pub(crate) online: Arc<Online>,
    /// What each account's display connections are pushed and told changed, of its
    /// machines and its sessions' rows here, and of everything else where it changes.
    pub(crate) notices: Arc<Notices>,
    /// The streams asked of peers that have not arrived yet.
    tickets: Tickets,
}

impl Links {
    pub(crate) fn new(
        db: Arc<Database>,
        server: Option<ServerUrl>,
        routing: crate::config::Routing,
    ) -> Self {
        Self {
            db,
            server,
            online: Arc::default(),
            notices: Arc::new(Notices::new(routing)),
            tickets: Tickets::default(),
        }
    }

    /// Close what `write` ends only once it commits, before pushing its notices or
    /// letting the next turn admit anything. A stream's refusal is what seeking it
    /// afresh against that same commit would answer.
    pub(crate) async fn ending<T, U, W, P>(
        &self,
        write: W,
        push: P,
    ) -> Result<(U, impl Future<Output = ()> + Send + use<T, U, W, P>), Error>
    where
        W: FnOnce(&Db, &Online, &Arc<Notices>) -> Result<(Scope, Closure, T), Error>
            + Send
            + 'static,
        P: FnOnce(&Notices, T) -> U + Send + 'static,
        U: Send + 'static,
    {
        let (online, notices) = (self.online.clone(), self.notices.clone());
        let change = move |db: &Db| {
            let ended = write(db, &online, &notices)?;
            Ok::<_, Error>((ended, online, notices))
        };
        self.db
            .write_told_at(change, move |db, (ended, online, notices)| {
                let (scope, closure, written) = ended;
                let refused = |sought: &Sought, account| {
                    let why = sought.refused(db, account, &online);
                    skyhook::remote::Closing::Refused(why.into())
                };
                let closing = online.close(scope, closure, &refused);
                (push(&notices, written), closing)
            })
            .await
    }

    /// The peer `socket`, a connection dialed to the endpoint for `purpose`, was
    /// admitted as; none if it was refused, or failed first. A refusal is logged with
    /// the key and the name the peer proved, if it proved them, and nothing it presents
    /// to be enrolled.
    pub(crate) async fn admit<S: Socket>(
        &self,
        purpose: Purpose,
        socket: S,
    ) -> Option<Accepted<S>> {
        let (unadmitted, proved) = match challenge(socket, purpose, self.server.as_ref()).await {
            Err(unadmitted) => (unadmitted, None),
            Ok(proven) => {
                let presented = &proven.presented;
                let key = presented.key;
                let proved = (key, MachineName::reported(&presented.name));
                match self.decide(purpose, presented, version(purpose)).await {
                    Ok(Ok(peer)) => match proven.admit(peer.name.clone()).await {
                        Ok(socket) => return Some(Accepted { peer, key, socket }),
                        Err(error) => (error.into(), None),
                    },
                    Ok(Err(refusal)) => (proven.refuse(refusal).await, Some(proved)),
                    Err(error) => {
                        let endpoint = purpose.path();
                        tracing::error!(endpoint, %error, "the store failed during a handshake");
                        return None;
                    }
                }
            }
        };
        let endpoint = purpose.path();
        match unadmitted {
            Unadmitted::Refused(reason) => {
                let key = proved.as_ref().map(|(key, _)| tracing::field::display(key));
                let name = proved
                    .as_ref()
                    .map(|(_, name)| tracing::field::display(name));
                tracing::warn!(endpoint, key, name, %reason, "refused a peer");
            }
            Unadmitted::Socket(error) => {
                tracing::info!(endpoint, %error, "a connection ended before it was admitted");
            }
        }
        None
    }

    pub(crate) async fn redeem<S: Socket>(&self, accepted: Accepted<S>) {
        let Accepted { peer, key, socket } = accepted;
        if let Err(error) = self.tickets.redeem(key, socket).await {
            let (id, name) = (peer.id.0, &peer.name);
            tracing::warn!(peer = id, %name, %error, "a stream was not one asked for");
        }
    }

    /// Keep the control connection `accepted` for as long as it lasts. A client's
    /// first says which of its terminals it belongs to.
    pub(crate) async fn control<S: Socket>(&self, accepted: Accepted<S>) {
        let Accepted {
            peer,
            key,
            mut socket,
        } = accepted;
        let (id, kind, name) = (peer.id.0, peer.class.kind().as_str(), &peer.name);
        let terminal = match peer.class {
            Class::Machine(_) => None,
            Class::Client(_) => match Terminal::heard(&mut socket).await {
                Ok(Some(terminal)) => Some(terminal),
                // A command line that only proves its key, as one registering does.
                Ok(None) => return,
                Err(error) => {
                    return tracing::info!(peer = id, %name, %error, "a client named no terminal");
                }
            },
        };
        let (mut control, connection) = self.tickets.control(key, socket);
        let stopping = control.stopping();
        let mut reports = control.reports();
        let mut silent = None;
        let held = loop {
            match self.hold(&peer, terminal, control, silent).await {
                Ok(Some(Ok(held))) => break held,
                // The machine is served by a daemon that answers, and this one is not
                // wanted; one that does not is taken for lost, as one silent past the
                // link's bound is, unless another has come meanwhile.
                Ok(Some(Err(Contested {
                    control: refused,
                    held,
                }))) => match held.1.alive().await {
                    true => {
                        refused.part(skyhook_link::Parting::Refused(Refusal::Connected));
                        connection.await;
                        return tracing::info!(peer = id, %name, "a second daemon was refused");
                    }
                    false => (control, silent) = (*refused, Some(held.0)),
                },
                // Its next connection is told so.
                Ok(None) => {
                    return tracing::warn!(peer = id, kind, %name, "a peer was revoked as it connected");
                }
                Err(error) => {
                    return tracing::error!(peer = id, %error, "the store failed a peer coming online");
                }
            }
        };
        tracing::info!(peer = id, kind, %name, "a peer connected");
        let host = (peer.class.kind(), peer.id);
        // However often the peer tells its totals, this takes at most one writer turn each
        // interval, and the latest totals are pushed with it.
        let reporting = async {
            while reports.changed().await {
                if held.shown() {
                    self.retotalled(host).await;
                }
            }
            // The connection has ended, which the arm beside this one sees.
            std::future::pending::<()>().await;
        };
        let serving = async {
            let mut connection = std::pin::pin!(connection);
            tokio::select! {
                () = &mut connection => {}
                () = reporting => {}
                // A machine's daemon stopping in order: acknowledge the stop only
                // once the machine is closed, so its daemon can exit.
                // Lost meanwhile, the close still ends as what it carried is lost.
                () = stopping, if peer.class.kind() == Role::Machine => {
                    tracing::info!(peer = id, %name, "a machine's daemon is stopping");
                    let closure = Closure::MachineStopped;
                    let lost = |_: &Sought, _| skyhook::remote::Closing::Lost;
                    let closing = self.online.close(Scope::Peer(peer.id), closure, &lost);
                    tokio::join!(closing, connection);
                }
            }
        };
        serving.await;
        self.changing((peer.class.kind(), peer.id), move || drop(held))
            .await;
        tracing::info!(peer = id, kind, %name, "a peer disconnected");
    }

    /// The account `peer`'s display connection stands for, while the peer is enrolled.
    pub(crate) async fn display(&self, peer: PeerId) -> DbResult<Option<Account>> {
        self.db
            .read(move |db| Ok(Asker::Peer(peer).stands(db)?.ok()))
            .await
    }

    /// Hold `control`, the control connection `peer` was just admitted on, of
    /// `terminal` for a client, unless the peer is enrolled no more. That is settled in
    /// a turn for writing at the store, and whatever ends a peer's enrolment drops the
    /// peer's connections once its own turn has committed, in a task the server owns:
    /// so either this connection is held by then and is dropped, or its peer is found
    /// here to be gone.
    async fn hold(
        &self,
        peer: &Admitted,
        terminal: Option<Terminal>,
        control: Control,
        silent: Option<Connection>,
    ) -> DbResult<Option<Result<Holding, Contested>>> {
        let (online, peer) = (self.online.clone(), peer.clone());
        let notices = self.notices.clone();
        let watched = notices.clone();
        let write = move |db: &Db| {
            // A deleted account's peers are gone with it.
            if peer::status(db, peer.id)? != Some(PeerStatus::Enrolled) {
                return Ok((None, Told::default()));
            }
            // It stated the server's versions to be admitted: only one that was out of date
            // until now changes what may route through it.
            let outdated = "SELECT 1 FROM outdated WHERE peer = ?1";
            let hosts = match db.query_row(outdated, params![peer.id.0], |_| Ok(()))? {
                Some(()) => Watched::before(db, &watched, &online, &[(peer.class, peer.id)])?,
                None => Watched::online(db, &watched, &online, [(peer.class.kind(), peer.id)])?,
            };
            db.execute("DELETE FROM outdated WHERE peer = ?1", params![peer.id.0])?;
            let held = online.hold(&peer, terminal, control, silent);
            let hosts = match held {
                Ok(_) => hosts.after(db, &online)?,
                Err(_) => Told::default(),
            };
            Ok((Some(held), hosts))
        };
        let pushed = move |(held, hosts)| {
            notices.push_hosts(hosts);
            held
        };
        self.db.write_told(write, pushed).await
    }

    /// Make `change` to what the server holds online of `peer`, which writes nothing,
    /// between two commits, and push what it changed of the peer's row to the accounts
    /// that list it. The change is made whatever the store does: where reading the rows
    /// fails, every subscription to the hosts reads them afresh instead.
    async fn changing<T: Send + 'static>(
        &self,
        peer: (Role, PeerId),
        change: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (online, notices) = (self.online.clone(), self.notices.clone());
        self.db
            .between(move |db| {
                let watched = Watched::online(db, &notices, &online, [peer]);
                let changed = change();
                let pushed = watched.and_then(|watched| watched.after(db, &online));
                push(&notices, peer, pushed);
                changed
            })
            .await
    }

    /// Push the rows of `peer` as they are now to the accounts that list it, as what its
    /// host's totals show changed: between two commits, as [`changing`](Self::changing)
    /// pushes, so that they come in order with every turn's changes of the peer and reach
    /// only the accounts that list it then. Nothing is read where nobody follows any
    /// account's hosts, as rows read later show the totals as they are then.
    async fn retotalled(&self, peer: (Role, PeerId)) {
        if !self.notices.hosted() {
            return;
        }
        let (online, notices) = (self.online.clone(), self.notices.clone());
        let pushed = move |db: &Db| {
            let rows = Watched::rows(db, &notices, &online, peer);
            let told = rows.map(|hosts| Told {
                hosts,
                ..Told::default()
            });
            push(&notices, peer, told)
        };
        self.db.between(pushed).await;
    }

    /// Keep `terminal` of `peer`, which a display connection names, shown on the peer's
    /// row as `shown` until it is gone: a client's terminal, or a command line attached
    /// through a machine's key.
    pub(crate) async fn displaying(
        &self,
        peer: (Role, PeerId),
        terminal: Terminal,
        shown: skyhook_display::Terminal,
    ) -> Displaying {
        let online = self.online.clone();
        let displaying = move || online.displaying(peer.1, terminal, shown);
        self.changing(peer, displaying).await
    }

    /// `displaying`, a display connection of a terminal of `peer`, has ended.
    pub(crate) async fn undisplayed(&self, peer: (Role, PeerId), displaying: Displaying) {
        (self.changing(peer, move || drop(displaying))).await;
    }
}

/// Push `changes` of `peer`'s rows, or, where they could not be read, have every
/// subscription to the hosts read them afresh.
fn push(notices: &Notices, peer: (Role, PeerId), changes: DbResult<Told>) {
    match changes {
        Ok(changes) => notices.push_hosts(changes),
        Err(error) => {
            tracing::error!(peer = peer.1.0, %error, "the store failed a host's row");
            notices.rehost_every();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};

    use skyhook::remote::Caller as Calls;
    use skyhook_base::{host::Platform, path::TargetPath};
    use skyhook_display::MachineOwner;
    use skyhook_link::{Connector, Dial, Endpoint, Identity, Refusal, Role, State, Tungstenite};
    use skyhook_worker::{
        origin::transport::Transport,
        protocol::serve::{Ended, serve},
        target::Settings,
    };
    use tokio::{io::DuplexStream, sync::mpsc};
    use tokio_util::task::AbortOnDropHandle;
    use zeroize::Zeroizing;

    use super::{
        peer::{Owner, SERVER},
        *,
    };
    use crate::{
        Server,
        account::{
            Caller, Denied, Role as Granted,
            tests::{account, caller, name, password},
        },
        http::tests::sockets,
        tests::{bounded, server, until},
        token::Token,
    };

    /// The version of the protocol a machine's daemon speaks to the server.
    pub(crate) const MACHINE: u32 = PROTOCOL;

    /// The URL the fixtures' server knows itself by.
    pub(crate) const URL: &str = "http://skyhook.example";

    /// Dials a server in memory. The server serves each connection as it serves one
    /// that its listener took.
    struct Wired(Arc<Server>);

    impl Dial for Wired {
        type Socket = Tungstenite<DuplexStream>;

        async fn dial(&self, _: &ServerUrl, purpose: Purpose) -> io::Result<Self::Socket> {
            let (peer, socket) = sockets().await;
            let server = self.0.clone();
            tokio::spawn(crate::http::tests::link(server, purpose, socket));
            Ok(peer)
        }
    }

    /// A peer's connector, running until it is dropped or the server refuses it. Every
    /// stream it serves ends with it.
    pub(crate) struct Running {
        pub(crate) cache: Arc<tempfile::TempDir>,
        states: mpsc::UnboundedReceiver<State>,
        /// The directory of each stream it serves, as the stream begins.
        begun: mpsc::UnboundedReceiver<String>,
        /// The directory of each stream it served, as the stream ends, and how it ended.
        served: mpsc::UnboundedReceiver<(String, Ended)>,
        /// Why it ended: the server's refusal, or none once it stopped in order.
        ended: AbortOnDropHandle<Option<Refusal>>,
        /// Dropped, it is asked to stop, as its process is.
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        /// Set, each root it serves reads nothing more, and so answers nothing more.
        muted: Arc<AtomicBool>,
    }

    /// What a served root reads, until it is muted: then nothing, for good.
    struct Muting {
        read: skyhook_worker::origin::transport::Reader,
        muted: Arc<AtomicBool>,
    }

    impl tokio::io::AsyncRead for Muting {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            match self.muted.load(Ordering::SeqCst) {
                true => std::task::Poll::Pending,
                false => std::pin::Pin::new(&mut self.read).poll_read(cx, buf),
            }
        }
    }

    /// What a test's peer does with a stream the server asks it for.
    #[derive(Clone, Copy)]
    enum Serves {
        /// Nothing: the stream ends as it arrives.
        Nothing,
        /// It serves a root in the directory the server named, with this process's own
        /// worker, as a machine's daemon does.
        Root,
    }

    /// How a test's peer presents itself to a server.
    #[derive(Clone, Copy)]
    pub(crate) struct Presenting<'a> {
        pub(crate) role: Role,
        pub(crate) identity: &'a Identity,
        pub(crate) token: Option<&'a str>,
        /// The name it asks to be listed by.
        pub(crate) name: &'a str,
    }

    /// Run the connector of `peer`, which speaks `protocol` and `serves` streams so,
    /// against the server at `url`, which `dial` reaches.
    fn run(
        url: &str,
        dial: impl Dial + Send + 'static,
        peer: Presenting<'_>,
        protocol: u32,
        serves: Serves,
    ) -> Running {
        let Presenting {
            role,
            identity,
            token,
            name,
        } = peer;
        let (report, states) = mpsc::unbounded_channel();
        let (beginning, begun) = mpsc::unbounded_channel();
        let (ending, served) = mpsc::unbounded_channel();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        // What a served root keeps for sessions is the test's own, never the user's cache.
        let cache = Arc::new(tempfile::tempdir().unwrap());
        let keeping = cache.clone();
        let muted = Arc::new(AtomicBool::new(false));
        let muting = muted.clone();
        let scripts = skyhook_root::script::Scripts::default();
        let serving = scripts.clone();
        let serve = move |root: String, stream: Transport| {
            let scripts = serving.clone();
            let (ending, cache) = (ending.clone(), cache.clone());
            let muted = muting.clone();
            let _ = beginning.send(root.clone());
            async move {
                let ended = match serves {
                    Serves::Nothing => {
                        drop(stream);
                        Ended::Unrequested
                    }
                    Serves::Root => {
                        let settings = Settings {
                            authorization_root: root.clone(),
                        };
                        let machine = move |local: skyhook_worker::local::Local| {
                            let spills = cache.path().join("spill");
                            let local = local.spilling_in(Some(spills));
                            skyhook_root::Root::from(
                                local.caching_in(Some(cache.path().to_owned())),
                            )
                            .with_scripts(scripts)
                        };
                        let read = stream.output;
                        let served = serve::<skyhook_root::Operations>(
                            Muting { read, muted },
                            stream.input,
                            settings,
                            machine,
                        );
                        served.await.unwrap_or(Ended::Unrequested)
                    }
                };
                let _ = ending.send((root, ended));
            }
        };
        let connector = Connector {
            server: url.parse().unwrap(),
            peer: match role {
                Role::Machine => skyhook_link::Peer::machine(),
                Role::Client => skyhook_link::Peer::Client(Terminal::generate()),
            },
            identity: Identity::from_pkcs8(&identity.to_pkcs8()).unwrap(),
            name: name.to_owned(),
            token: token.map(|token| Zeroizing::new(token.to_owned())),
            protocol,
            dial,
            serve,
            report: move |state| match state {
                State::Scripts(leases) => scripts.reconcile(leases),
                state => drop(report.send(state)),
            },
        };
        let stopped = async {
            let _ = stopped.await;
        };
        let ended = AbortOnDropHandle::new(tokio::spawn(connector.run(stopped)));
        Running {
            cache: keeping,
            states,
            begun,
            served,
            ended,
            stop: Some(stop),
            muted,
        }
    }

    /// Run the connector of `peer`, which speaks the server's protocol, against the
    /// server at `url`, which `dial` reaches.
    pub(crate) fn dialing(
        url: &str,
        dial: impl Dial + Send + 'static,
        peer: Presenting<'_>,
    ) -> Running {
        run(url, dial, peer, PROTOCOL, Serves::Nothing)
    }

    /// Run the connector of a peer named `peer` that speaks the server's protocol
    /// against `server`, which knows itself as [`URL`], in memory.
    pub(crate) fn peer(
        server: &Arc<Server>,
        role: Role,
        identity: &Identity,
        token: Option<&str>,
    ) -> Running {
        named(server, role, identity, token, "peer")
    }

    /// [`peer`], asking to be listed as `name`.
    fn named(
        server: &Arc<Server>,
        role: Role,
        identity: &Identity,
        token: Option<&str>,
        name: &str,
    ) -> Running {
        let peer = Presenting {
            role,
            identity,
            token,
            name,
        };
        dialing(URL, Wired(server.clone()), peer)
    }

    /// Run the daemon of a machine of `server`'s named `name`, in memory, which serves
    /// each stream the server asks for with this process's own root, in the directory
    /// the server names, and speaks `protocol`.
    pub(crate) fn machine(
        server: &Arc<Server>,
        identity: &Identity,
        name: &str,
        token: Option<&str>,
        protocol: u32,
    ) -> Running {
        let peer = Presenting {
            role: Role::Machine,
            identity,
            token,
            name,
        };
        let url = server.public_url.server().as_str();
        run(url, Wired(server.clone()), peer, protocol, Serves::Root)
    }

    impl Running {
        async fn state(&mut self) -> State {
            let state = bounded(self.states.recv()).await;
            state.expect("a connector reports until it is refused")
        }

        /// Why the connector lost the connection it held.
        pub(crate) async fn lost(&mut self) -> io::Error {
            match self.state().await {
                State::Waiting(lost) => lost,
                state => panic!("the connector held its connection: {state:?}"),
            }
        }

        /// The connector dials, and the server admits it.
        pub(crate) async fn admitted(&mut self) {
            let states = [self.state().await, self.state().await];
            assert!(
                matches!(states, [State::Connecting, State::Connected { .. }]),
                "{states:?}"
            );
        }

        /// The connector stops with `refusal`, told on the connection it held, which it
        /// did not lose first: it dials no more.
        pub(crate) async fn told(self, refusal: Refusal) {
            let Self {
                mut states, ended, ..
            } = self;
            assert_eq!(bounded(ended).await.unwrap(), Some(refusal));
            let lost = states.try_recv();
            assert!(lost.is_err(), "it lost its connection first: {lost:?}");
        }

        /// Each root it serves, and each it serves from now on, reads nothing more.
        pub(crate) fn mute(&self) {
            self.muted.store(true, Ordering::SeqCst);
        }

        /// What the server refuses the connector with.
        pub(crate) async fn refused(self) -> Refusal {
            let refused = bounded(self.ended).await.unwrap();
            refused.expect("the connector was refused")
        }

        /// Ask it to stop in order, as its process is asked to stop.
        pub(crate) fn stop(&mut self) {
            self.stop = None;
        }

        /// The directory of the next stream it serves.
        pub(crate) async fn begun(&mut self) -> String {
            bounded(self.begun.recv()).await.unwrap()
        }

        /// The directories of the streams it began serving since this was last asked.
        pub(crate) fn begun_since(&mut self) -> Vec<String> {
            std::iter::from_fn(|| self.begun.try_recv().ok()).collect()
        }

        /// The directory of the next stream it served to end, and whether its client
        /// ended it in order.
        pub(crate) async fn ended(&mut self) -> (String, Ended) {
            bounded(self.served.recv()).await.unwrap()
        }
    }

    /// A server with no peers yet, and a sign-in to each of its accounts `root`, an
    /// admin, and `alice`.
    struct Linked {
        _data: tempfile::TempDir,
        server: Arc<Server>,
        root: Caller,
        alice: Caller,
    }

    impl Linked {
        async fn new() -> Self {
            let data = tempfile::tempdir().unwrap();
            let server = Arc::new(server(data.path(), URL, None).await);
            Self {
                root: caller(&server.accounts, "root").await,
                alice: caller(&server.accounts, "alice").await,
                _data: data,
                server,
            }
        }

        fn links(&self) -> &Links {
            &self.server.links
        }

        /// A new token for the peers of `role`: for machines the system's, as `root`
        /// asks, and for clients `alice`'s, as she does, which enrols her own machines
        /// too.
        async fn rotate(&self, role: Role) -> String {
            let (leave, enrols) = match role {
                Role::Machine => (self.root.admin().unwrap(), Enrols::System),
                Role::Client => (self.alice.leave(), Enrols::Account(Whose::Own)),
            };
            self.links().rotate(leave, enrols).await.unwrap().reveal()
        }

        /// The token that enrols the peers of `role` now: the one [`rotate`](Self::rotate)
        /// replaces.
        async fn token(&self, role: Role) -> String {
            let owner = match role {
                Role::Machine => Owner::System,
                Role::Client => Owner::Account(self.alice.account.id),
            };
            self.links().token(owner).await.unwrap().reveal()
        }

        fn peer(&self, role: Role, identity: &Identity, token: Option<&str>) -> Running {
            peer(&self.server, role, identity, token)
        }

        /// The server's one machine, once it is online or not as `online` says.
        async fn machine(&self, online: bool) -> skyhook_display::Machine {
            until(async || {
                let [machine] = <[_; 1]>::try_from(self.machines().await).ok()?;
                (machine.online() == online).then_some(machine)
            })
            .await
        }

        /// Every machine, as an admin is listed them.
        async fn machines(&self) -> Vec<skyhook_display::Machine> {
            self.links().machines(&self.root.account).await.unwrap()
        }

        /// Whose each machine is and its name, as an admin is listed them.
        async fn names(&self) -> Vec<(MachineOwner, String)> {
            let machines = self.machines().await.into_iter();
            machines
                .map(|machine| (machine.owner, machine.name))
                .collect()
        }

        /// The server's one client, as an admin is listed it.
        async fn client(&self) -> skyhook_display::Client {
            let clients = self.links().clients(&self.root.account).await.unwrap();
            let [client] = <[_; 1]>::try_from(clients).unwrap();
            client
        }
    }

    /// The system's token enrols a machine of the system's, and an account's a client
    /// of that account or a machine of its own; the system's enrols no client. An
    /// unknown key with no token is refused, and an enrolled one is admitted by itself
    /// from then on.
    #[tokio::test]
    async fn each_token_enrols_peers_of_its_kind_and_owner_which_then_need_only_their_keys() {
        let linked = Linked::new().await;
        let system = linked.rotate(Role::Machine).await;
        let alices = linked.rotate(Role::Client).await;
        let unknown = Token::generate().reveal();
        let identities = [(); 3].map(|()| Identity::generate());
        for (role, identity, token, other) in [
            (Role::Machine, &identities[0], &system, &unknown),
            (Role::Machine, &identities[1], &alices, &unknown),
            (Role::Client, &identities[2], &alices, &system),
        ] {
            for (presented, refusal) in [(None, Refusal::Unknown), (Some(other), Refusal::Token)] {
                let presented = presented.map(String::as_str);
                let refused = linked.peer(role, identity, presented).refused().await;
                assert_eq!(refused, refusal, "{role:?}");
            }
            linked.peer(role, identity, Some(token)).admitted().await;
            linked.peer(role, identity, None).admitted().await;
        }

        let machines = linked.machines().await;
        let owners: Vec<_> = machines.iter().map(|machine| &machine.owner).collect();
        let alice = MachineOwner::Account(linked.alice.account.name.clone());
        assert_eq!(owners, [&MachineOwner::System, &alice]);
        for (machine, identity) in machines.iter().zip(&identities) {
            assert_eq!(machine.name, "peer");
            assert_eq!(machine.key, identity.public_key().to_string());
            assert_eq!(machine.platform, Platform::current());
            assert_eq!(machine.status, PeerStatus::Enrolled);
        }
        let client = linked.client().await;
        assert_eq!(client.account, linked.alice.account.name);
        assert_eq!(client.key, identities[2].public_key().to_string());
    }

    /// The system's token and an account's each enrol from the start, the store's and
    /// the account's, and read the same until a new one takes its place, which they
    /// then read as. The one before enrols nothing more at either endpoint. The peers
    /// that one enrolled are admitted as before.
    #[tokio::test]
    async fn a_token_enrols_from_the_start_and_reads_the_same_until_a_new_one_replaces_it() {
        let linked = Linked::new().await;
        for (token, role) in [
            (Role::Machine, Role::Machine),
            (Role::Client, Role::Client),
            (Role::Client, Role::Machine),
        ] {
            let first = linked.token(token).await;
            let (enrolled, late) = (Identity::generate(), Identity::generate());
            linked.peer(role, &enrolled, Some(&first)).admitted().await;
            let second = linked.rotate(token).await;
            assert_eq!(linked.token(token).await, second, "{role:?}");
            let late_peer = |token| named(&linked.server, role, &late, Some(token), "late");
            assert_eq!(
                late_peer(&first).refused().await,
                Refusal::Token,
                "{role:?}"
            );
            linked.peer(role, &enrolled, None).admitted().await;
            late_peer(&second).admitted().await;
        }
    }

    /// Revoking a peer drops the connections it has, telling each first, so that its
    /// connector stops with the refusal without dialing again; and its key is refused
    /// from then on, with a token that enrols as without. An admin revokes any peer,
    /// and a user its own clients alone.
    #[tokio::test]
    async fn a_revoked_peer_is_dropped_and_no_token_enrols_its_key_again() {
        let linked = Linked::new().await;
        let links = linked.links();
        account(&linked.server.accounts, "bob", Granted::User).await;
        let bob = caller(&linked.server.accounts, "bob").await;
        let machines = linked.rotate(Role::Machine).await;
        let alices = linked.rotate(Role::Client).await;

        let identity = Identity::generate();
        let mut machine = linked.peer(Role::Machine, &identity, Some(&machines));
        machine.admitted().await;
        let listed = PeerId::from(linked.machine(true).await.id);
        let alice = linked.alice.leave();
        let users = links.revoke(alice, Role::Machine, listed).await;
        assert!(matches!(users, Err(Error::NoPeer(Role::Machine, _))));
        let root = linked.root.admin().unwrap();
        links
            .revoke(root, Role::Machine, listed)
            .await
            .unwrap()
            .await;
        machine.told(Refusal::Revoked).await;
        assert_eq!(linked.machine(false).await.status, PeerStatus::Revoked);
        for token in [None, Some(machines.as_str())] {
            let again = linked.peer(Role::Machine, &identity, token);
            assert_eq!(again.refused().await, Refusal::Revoked);
        }

        let identity = Identity::generate();
        let mut client = linked.peer(Role::Client, &identity, Some(&alices));
        client.admitted().await;
        let mut second = linked.peer(Role::Client, &identity, None);
        second.admitted().await;
        let listed = PeerId(linked.client().await.id.0);
        let admitted = || links.db.read(move |db| Asker::Peer(listed).admit(db));
        assert_eq!(admitted().await.unwrap(), Ok(()));
        for (by, kind) in [(bob.leave(), Role::Client), (root, Role::Machine)] {
            let another = links.revoke(by, kind, listed).await;
            assert!(matches!(another, Err(Error::NoPeer(..))), "{kind:?}");
        }
        links
            .revoke(alice, Role::Client, listed)
            .await
            .unwrap()
            .await;
        client.told(Refusal::Revoked).await;
        assert_eq!(admitted().await.unwrap(), Err(Denied::Revoked));
        second.told(Refusal::Revoked).await;
        let again = linked.peer(Role::Client, &identity, Some(&alices));
        assert_eq!(again.refused().await, Refusal::Revoked);
    }

    /// A key enrolled as a machine is no client and one enrolled as a client no
    /// machine, whatever token it presents at the other's endpoint, and a machine's
    /// key that presents another owner's token is the machine it was. A client's key and
    /// an account's own machine's are admitted at the display endpoint, and a system
    /// machine's is not known there.
    #[tokio::test]
    async fn a_key_stays_the_kind_and_owner_of_peer_it_enrolled_as() {
        let linked = Linked::new().await;
        let system = linked.rotate(Role::Machine).await;
        let alices = linked.rotate(Role::Client).await;
        let server = URL.parse().unwrap();
        let display = Endpoint {
            server: &server,
            purpose: Purpose::Display,
            protocol: skyhook_display::wire::VERSION,
        };
        for (role, token, other, others, again, displays) in [
            (
                Role::Machine,
                &system,
                Role::Client,
                &alices,
                Some(&alices),
                false,
            ),
            (
                Role::Machine,
                &alices,
                Role::Client,
                &alices,
                Some(&system),
                true,
            ),
            (Role::Client, &alices, Role::Machine, &alices, None, true),
        ] {
            let identity = Identity::generate();
            linked.peer(role, &identity, Some(token)).admitted().await;
            for (presented, refusal) in [(None, Refusal::Unknown), (Some(others), Refusal::Token)] {
                let presented = presented.map(String::as_str);
                let refused = linked.peer(other, &identity, presented).refused().await;
                assert_eq!(refused, refusal, "{role:?} as {other:?}");
            }
            let again = again.map(String::as_str);
            linked.peer(role, &identity, again).admitted().await;
            let wired = Wired(linked.server.clone());
            let admitted = skyhook_link::admit(&wired, &display, &identity, "peer", None);
            match bounded(admitted).await {
                Ok(_) => assert!(displays, "{role:?} displays"),
                Err(refused) => {
                    let unknown = matches!(refused, Unadmitted::Refused(Refusal::Unknown));
                    assert!(!displays && unknown, "{role:?}: {refused:?}");
                }
            }
        }
        let alice = MachineOwner::Account(linked.alice.account.name.clone());
        let owners = linked.names().await.into_iter().map(|(owner, _)| owner);
        assert_eq!(owners.collect::<Vec<_>>(), [MachineOwner::System, alice]);
        let clients = linked.links().clients(&linked.root.account).await.unwrap();
        assert_eq!(clients.len(), 1);
    }

    /// A machine that asks for a name another enrolled machine of its owner has is
    /// refused for it; an account's machines are named apart from the system's. Once
    /// the machine of that name is revoked, its name is free to enrol under.
    #[tokio::test]
    async fn a_machine_asking_for_a_name_in_use_is_refused_until_that_machine_is_revoked() {
        let linked = Linked::new().await;
        let system = linked.rotate(Role::Machine).await;
        let alices = linked.rotate(Role::Client).await;
        let enrol =
            |identity: &Identity, token: &str| linked.peer(Role::Machine, identity, Some(token));
        for token in [&system, &alices] {
            enrol(&Identity::generate(), token).admitted().await;
        }
        let late = Identity::generate();
        assert_eq!(enrol(&late, &system).refused().await, Refusal::NameTaken);

        let first = PeerId::from(linked.machines().await[0].id);
        let root = linked.root.admin().unwrap();
        linked
            .links()
            .revoke(root, Role::Machine, first)
            .await
            .unwrap()
            .await;
        enrol(&late, &system).admitted().await;
        let alice = MachineOwner::Account(linked.alice.account.name.clone());
        let names = [
            (MachineOwner::System, "peer"),
            (alice, "peer"),
            (MachineOwner::System, "peer"),
        ];
        let names = names.map(|(owner, name)| (owner, name.to_owned()));
        assert_eq!(linked.names().await, names);
    }

    /// A machine is renamed to no name another enrolled machine of its owner has. Once
    /// that machine is revoked its name is free, and the machine that replaces it takes
    /// it, listed beside the revoked one.
    #[tokio::test]
    async fn a_remade_machine_takes_the_name_of_the_revoked_one_it_replaces() {
        let linked = Linked::new().await;
        let links = linked.links();
        let system = linked.rotate(Role::Machine).await;
        for name in ["peer", "spare"] {
            let identity = Identity::generate();
            let server = &linked.server;
            let mut enrolling = named(server, Role::Machine, &identity, Some(&system), name);
            enrolling.admitted().await;
        }
        let machines = linked.machines().await;
        let [old, new] = [0, 1].map(|machine| PeerId::from(machines[machine].id));
        let root = linked.root.admin().unwrap();
        let named = || "peer".parse::<MachineName>().unwrap();
        let renamed = || super::MachineSettings {
            name: Some(named()),
            ..Default::default()
        };
        let taken = links.set(root, new, renamed()).await;
        assert!(matches!(taken, Err(Error::MachineTaken(name)) if name == named()));

        links.revoke(root, Role::Machine, old).await.unwrap().await;
        links.set(root, new, renamed()).await.unwrap();
        let listed = linked.machines().await.into_iter();
        let listed = listed.map(|machine| (PeerId::from(machine.id), machine.name, machine.status));
        let expected = [(old, PeerStatus::Revoked), (new, PeerStatus::Enrolled)];
        let expected = expected.map(|(machine, status)| (machine, named().to_string(), status));
        assert_eq!(listed.collect::<Vec<_>>(), expected);
    }

    /// A machine of `server`'s named `name`, which `token` enrols if it is not yet,
    /// whose control connection stays up but which never dials a stream it is asked
    /// for: the receiver hears each request. Dropping the handle drops the connection,
    /// which otherwise ends once the server closes it.
    pub(crate) async fn mute(
        server: &Arc<Server>,
        identity: &Identity,
        token: Option<&str>,
        name: &str,
    ) -> (AbortOnDropHandle<()>, mpsc::UnboundedReceiver<Vec<u8>>) {
        use futures_util::{SinkExt as _, StreamExt as _};
        let url: ServerUrl = server.public_url.server().as_str().parse().unwrap();
        let endpoint = Endpoint {
            server: &url,
            purpose: Purpose::Control(Role::Machine),
            protocol: PROTOCOL,
        };
        let dial = Wired(server.clone());
        let admitted = skyhook_link::admit(&dial, &endpoint, identity, name, token);
        let mut socket = bounded(admitted).await.unwrap().socket;
        // The server's first request says it holds the connection.
        let first = bounded(socket.next()).await;
        assert!(matches!(first, Some(Ok(skyhook_link::Heard::Binary(_)))));
        let (asked, asking) = mpsc::unbounded_channel();
        let held = tokio::spawn(async move {
            let mut pings = tokio::time::interval(std::time::Duration::from_secs(10));
            loop {
                tokio::select! {
                    heard = socket.next() => match heard {
                        Some(Ok(skyhook_link::Heard::Binary(request))) => {
                            drop(asked.send(request.to_vec()));
                        }
                        Some(Ok(skyhook_link::Heard::Alive)) => {}
                        _ => return,
                    },
                    _ = pings.tick() => {
                        if socket.send(skyhook_link::Sent::Ping).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        (AbortOnDropHandle::new(held), asking)
    }

    /// A stream asked of a machine that has not dialed it is waited for, and asked
    /// again once the machine is back from being offline; once the account may use the
    /// machine no more, the wait ends with that reason.
    #[tokio::test]
    async fn a_stream_not_yet_dialed_is_waited_for_until_its_machine_is_unusable() {
        let linked = Linked::new().await;
        let links = linked.links();
        let token = linked.rotate(Role::Machine).await;
        let identity = Identity::generate();
        let (held, mut asked) = mute(&linked.server, &identity, Some(&token), "mute").await;
        let machine = PeerId::from(linked.machine(true).await.id);
        let (root, alice) = (linked.root.admin().unwrap(), &linked.alice.account);
        links
            .grant(root, machine, alice.name.clone())
            .await
            .unwrap();
        let (server, account) = (linked.server.clone(), alice.id);
        let reaching = tokio::spawn(async move {
            let sought = Sought::Root {
                machine,
                workspace: TargetPath::new("/work"),
            };
            server
                .links
                .reach(account, &sought, Calls::Session)
                .await
                .map(drop)
        });
        bounded(asked.recv()).await.unwrap();
        drop((held, asked));
        let (_held, mut asked) = mute(&linked.server, &identity, None, "mute").await;
        bounded(asked.recv()).await.unwrap();
        links
            .withdraw(root, machine, alice.name.clone())
            .await
            .unwrap()
            .await;
        let reached = bounded(reaching).await.unwrap();
        assert!(
            matches!(reached, Err(Unreachable::Unusable(unusable)) if unusable == machine),
            "{reached:?}"
        );
    }

    /// A stream asked of a session's root that does not wait for it is refused at once
    /// while the machine is offline, saying so.
    #[tokio::test]
    async fn a_stream_that_does_not_wait_is_refused_while_its_root_is_offline() {
        let linked = Linked::new().await;
        let links = linked.links();
        let token = linked.rotate(Role::Machine).await;
        let identity = Identity::generate();
        let mut daemon = linked.peer(Role::Machine, &identity, Some(&token));
        daemon.admitted().await;
        let machine = PeerId::from(linked.machine(true).await.id);
        let (root, alice) = (linked.root.admin().unwrap(), &linked.alice.account);
        links
            .grant(root, machine, alice.name.clone())
            .await
            .unwrap();
        drop(daemon);
        linked.machine(false).await;
        let sought = Sought::Root {
            machine,
            workspace: TargetPath::new("/work"),
        };
        let reached = links.reach(alice.id, &sought, Calls::Viewer);
        let reached = bounded(reached).await.map(drop);
        assert!(
            matches!(reached, Err(Unreachable::Away(Role::Machine))),
            "{reached:?}"
        );
    }

    /// Dials the server's end of each connection into the channel, for the test to
    /// serve.
    struct Gated(mpsc::UnboundedSender<Tungstenite<DuplexStream>>);
    impl Dial for Gated {
        type Socket = Tungstenite<DuplexStream>;
        async fn dial(&self, _: &ServerUrl, _: Purpose) -> io::Result<Self::Socket> {
            let (peer, server) = sockets().await;
            let _ = self.0.send(server);
            Ok(peer)
        }
    }

    #[tokio::test]
    async fn control_alone_retires_detached_scripts_after_cancellation_and_server_restart() {
        use futures_util::FutureExt as _;
        use skyhook_root::script::{Attach, Frame, Script, Scripts};
        let (dial, mut dialed) = mpsc::unbounded_channel();
        let scripts = Scripts::default();
        let registry = scripts.clone();
        let (connected, mut held) = mpsc::unbounded_channel();
        let connector = Connector {
            server: URL.parse().unwrap(),
            peer: skyhook_link::Peer::machine(),
            identity: Identity::generate(),
            name: "peer".into(),
            token: None,
            protocol: PROTOCOL,
            dial: Gated(dial),
            serve: |_, _| async { panic!("no session opened a stream") },
            report: move |state| match state {
                State::Scripts(leases) => registry.reconcile(leases),
                State::Connected { .. } => connected.send(()).unwrap(),
                _ => {}
            },
        };
        let _daemon = AbortOnDropHandle::new(tokio::spawn(connector.run(std::future::pending())));
        let peer = Admitted {
            id: PeerId(1),
            class: Class::Machine(Owner::System),
            name: MachineName::reported("peer"),
        };
        let mut connect = async |online: &Arc<Online>| {
            // Advance the connector's reconnect backoff, not the script.
            tokio::time::pause();
            let socket = bounded(dialed.recv()).await.unwrap();
            tokio::time::resume();
            let proven = challenge(socket, Purpose::Control(Role::Machine), None)
                .await
                .unwrap();
            let key = proven.presented.key;
            let admitted = proven.admit("peer".parse().unwrap()).await.unwrap();
            let (control, connection) = Tickets::default().control(key, admitted);
            let holding = online
                .hold(&peer, None, control, None)
                .unwrap_or_else(|_| panic!("old control"));
            let connection = AbortOnDropHandle::new(tokio::spawn(connection));
            bounded(held.recv()).await.unwrap();
            (holding, connection)
        };
        let dir = tempfile::tempdir().unwrap();
        let root =
            skyhook_root::Root::from(skyhook_worker::local::Local::new(dir.path().to_owned()))
                .with_scripts(scripts);
        let online = Arc::new(Online::default());
        let first = connect(&online).await;
        let detached = async |session: &str, lease: skyhook::remote::ScriptLease| {
            let script = Script {
                source: "await receive();".into(),
                config: r#"{"builders":[],"terminal":[],"filename":"test.js"}"#.into(),
                scope: None,
                input: Default::default(),
            };
            let (_writer, input) = tokio::io::duplex(32);
            let mut run = root.run(Attach {
                id: lease.id,
                session: session.to_owned(),
                reconcile: online.offline_scripts(peer.id),
                generation: 1,
                received: 0,
                start: Some(Arc::new(script)),
                input: skyhook_worker::op::Input::new(input),
            });
            assert!(matches!(bounded(run.event()).await, Some(Frame::Ack(0))));
            assert!(matches!(bounded(run.event()).await, Some(Frame::Data(_))));
            lease
        };
        let start = |session| online.script(peer.id, session);
        let previous = detached("previous", start("previous")).await;
        drop(first);
        // The surviving stream must retire even a release between admission
        // and attachment, when the watermark is already newer than the start.
        let cancel = start("cancel");
        let keep = start("keep");
        drop(previous);
        let cancelled = detached("cancel", cancel).await;
        bounded(root.script_writes_finished("previous")).await;
        assert!(root.script_writes_finished("keep").now_or_never().is_none());
        let _surviving = detached("keep", keep).await;
        drop(cancelled);
        assert!(
            root.script_writes_finished("cancel")
                .now_or_never()
                .is_none()
        );
        // Cold starts wait for control. Its first update covers them all;
        // their attachments have no old set to send again.
        let pending: Vec<_> = (0..2048).map(|_| start("waiting")).collect();
        let _other = online.script(PeerId(2), "other");
        let second = connect(&online).await;
        assert!(online.offline_scripts(peer.id).is_none());
        assert!(
            root.script_writes_finished("waiting")
                .now_or_never()
                .is_none()
        );
        bounded(root.script_writes_finished("other")).await;
        drop(pending);
        bounded(root.script_writes_finished("waiting")).await;
        bounded(root.script_writes_finished("cancel")).await;
        assert!(root.script_writes_finished("keep").now_or_never().is_none());
        drop(detached("retired", start("retired")).await);
        bounded(root.script_writes_finished("retired")).await;
        drop(second);
        let restarted = Arc::new(Online::default());
        let _third = connect(&restarted).await;
        bounded(root.script_writes_finished("keep")).await;
    }

    /// Two daemons of one machine, both admitted while none of its connections is held,
    /// end with one serving it, which never loses its connection, and the other refused,
    /// whichever is held first.
    #[tokio::test]
    async fn of_two_daemons_admitted_together_the_one_held_first_stays() {
        for first in [0, 1] {
            let linked = Linked::new().await;
            let token = linked.rotate(Role::Machine).await;
            let identity = Identity::generate();
            let (dial, mut dialed) = mpsc::unbounded_channel();
            let presenting = || Presenting {
                role: Role::Machine,
                identity: &identity,
                token: Some(&token),
                name: "peer",
            };
            let mut daemons = [(); 2].map(|()| dialing(URL, Gated(dial.clone()), presenting()));
            let links = &linked.server.links;
            let purpose = Purpose::Control(Role::Machine);
            let mut sockets = Vec::new();
            for _ in 0..2 {
                sockets.push(bounded(dialed.recv()).await.unwrap());
            }
            let [a, b] = <[_; 2]>::try_from(sockets).ok().unwrap();
            let (a, b) =
                bounded(async { tokio::join!(links.admit(purpose, a), links.admit(purpose, b)) })
                    .await;
            let mut accepted = [a.unwrap(), b.unwrap()];
            accepted.swap(0, first);
            let [held_first, held_second] = accepted;
            let server = linked.server.clone();
            let _first = AbortOnDropHandle::new(tokio::spawn(async move {
                server.links.control(held_first).await;
            }));
            linked.machine(true).await;
            let server = linked.server.clone();
            let _second = AbortOnDropHandle::new(tokio::spawn(async move {
                server.links.control(held_second).await;
            }));
            let [one, other] = &mut daemons;
            let (refused, serving) = bounded(async {
                tokio::select! {
                    refused = &mut one.ended => (refused.unwrap(), other),
                    refused = &mut other.ended => (refused.unwrap(), one),
                }
            })
            .await;
            assert_eq!(refused, Some(Refusal::Connected));
            serving.admitted().await;
            let lost = serving.states.try_recv();
            assert!(lost.is_err(), "{lost:?}");
            assert!(!serving.ended.is_finished());
        }
    }

    /// A daemon dialing as a machine whose daemon is connected and answers is refused,
    /// and the one connected keeps its connection and the stream it serves.
    #[tokio::test]
    async fn a_second_daemon_of_a_connected_machine_is_refused() {
        let linked = Linked::new().await;
        let links = linked.links();
        let token = linked.rotate(Role::Machine).await;
        let identity = Identity::generate();
        let mut connected = machine(&linked.server, &identity, "peer", Some(&token), PROTOCOL);
        connected.admitted().await;
        let machine = PeerId::from(linked.machine(true).await.id);
        let (root, alice) = (linked.root.admin().unwrap(), &linked.alice.account);
        links
            .grant(root, machine, alice.name.clone())
            .await
            .unwrap();
        let sought = Sought::Root {
            machine,
            workspace: TargetPath::new("/work"),
        };
        let lent = bounded(linked.server.links.reach(alice.id, &sought, Calls::Session)).await;
        let lent = lent.unwrap();
        assert_eq!(connected.begun().await, "/work");

        let mut second = linked.peer(Role::Machine, &identity, None);
        let refused = bounded(&mut second.ended).await.unwrap();
        assert_eq!(refused, Some(Refusal::Connected));
        let told: Vec<_> = std::iter::from_fn(|| second.states.try_recv().ok()).collect();
        assert!(matches!(told[..], [State::Connecting]), "{told:?}");
        assert!(lent.closing.borrow().is_none());
        assert!(connected.states.try_recv().is_err());
        let ended = connected.served.try_recv();
        assert!(ended.is_err(), "{ended:?}");
    }

    /// A machine's new connection takes over a stream its last was asked for and never
    /// dialed, once the last is gone: the server asks the new one, which serves the
    /// stream, and refuses the ticket it first asked under.
    #[tokio::test]
    async fn a_machines_new_connection_takes_over_a_stream_its_last_never_dialed() {
        use futures_util::{SinkExt as _, StreamExt as _};
        let linked = Linked::new().await;
        let links = linked.links();
        let token = linked.rotate(Role::Machine).await;
        let identity = Identity::generate();
        let (held, mut asked) = mute(&linked.server, &identity, Some(&token), "peer").await;
        let machine = PeerId::from(linked.machine(true).await.id);
        let (root, alice) = (linked.root.admin().unwrap(), &linked.alice.account);
        links
            .grant(root, machine, alice.name.clone())
            .await
            .unwrap();
        let (server, account) = (linked.server.clone(), alice.id);
        let reaching = tokio::spawn(async move {
            let sought = Sought::Root {
                machine,
                workspace: TargetPath::new("/work"),
            };
            server
                .links
                .reach(account, &sought, Calls::Session)
                .await
                .map(drop)
        });
        let request = bounded(asked.recv()).await.unwrap();
        drop(held);
        let mut replacing = linked.peer(Role::Machine, &identity, None);
        replacing.admitted().await;
        assert_eq!(replacing.begun().await, "/work");
        bounded(reaching).await.unwrap().unwrap();

        type Open<'a> = std::collections::HashMap<&'a str, (&'a [u8], &'a str)>;
        let open = skyhook_base::msgpack::decode::<Open>(&request);
        let ticket = serde_bytes::Bytes::new(open.unwrap()["Open"].0);
        let ticket = skyhook_display::codec::encode(&(ticket, [0u8; 16])).unwrap();
        let url = URL.parse().unwrap();
        let endpoint = Endpoint {
            server: &url,
            purpose: Purpose::Stream,
            protocol: PROTOCOL,
        };
        let dial = Wired(linked.server.clone());
        let admitted = skyhook_link::admit(&dial, &endpoint, &identity, "peer", None);
        let mut late = bounded(admitted).await.unwrap().socket;
        late.send(skyhook_link::Sent::Binary(ticket.into()))
            .await
            .unwrap();
        bounded(async { while let Some(Ok(_)) = late.next().await {} }).await;
    }

    /// A peer that states another version is enrolled if its token enrols it, refused
    /// with the server's version, and listed as out of date with its own. It is so no
    /// more once it has connected at the server's version.
    #[tokio::test]
    async fn a_peer_of_another_version_is_out_of_date_until_it_connects_at_the_servers() {
        let linked = Linked::new().await;
        let token = linked.rotate(Role::Machine).await;
        let identity = Identity::generate();
        let enrolling = Presenting {
            role: Role::Machine,
            identity: &identity,
            token: Some(&token),
            name: "peer",
        };
        let other = PROTOCOL + 1;
        let stale = run(
            URL,
            Wired(linked.server.clone()),
            enrolling,
            other,
            Serves::Nothing,
        );
        assert_eq!(stale.refused().await, Refusal::Version { server: VERSION });
        let speaks = skyhook_display::PeerVersion {
            protocol: other,
            ..SERVER
        };
        let listed = linked.machine(false).await;
        let out_of_date = skyhook_display::OutOfDate {
            speaks,
            server: SERVER,
        };
        assert_eq!(listed.out_of_date, Some(out_of_date));

        let mut current = linked.peer(Role::Machine, &identity, None);
        current.admitted().await;
        assert_eq!(linked.machine(true).await.out_of_date, None);
        drop(current);
        assert_eq!(linked.machine(false).await.out_of_date, None);
    }

    /// A token asked for on a sign-in that has since ended is refused as a signed-out
    /// request is, and the token before it still enrols.
    #[tokio::test]
    async fn a_token_asked_for_on_an_ended_sign_in_takes_no_place() {
        let linked = Linked::new().await;
        let token = linked.rotate(Role::Client).await;
        let alice = linked.alice.leave();
        let ended = linked.server.accounts.sign_out(alice, linked.alice.sign_in);
        ended.await.unwrap();

        let asked = linked.links().rotate(alice, Enrols::Account(Whose::Own));
        assert!(matches!(asked.await, Err(Error::Denied(Denied::SignedOut))));
        let mut enrolling = linked.peer(Role::Client, &Identity::generate(), Some(&token));
        enrolling.admitted().await;
    }

    /// A new password, set by the account's holder or by an admin, replaces the
    /// account's enrolment token: the one before enrols no peer more, and the account
    /// reads the new one, which does. The clients the one before enrolled stay enrolled.
    #[tokio::test]
    async fn a_password_change_replaces_the_accounts_enrolment_token_and_keeps_its_clients() {
        let linked = Linked::new().await;
        let accounts = &linked.server.accounts;
        let enrolled = Identity::generate();
        let token = linked.token(Role::Client).await;
        let mut enrolling = linked.peer(Role::Client, &enrolled, Some(&token));
        enrolling.admitted().await;
        let replaced = async |token: &str| {
            let late = Identity::generate();
            let refused = linked.peer(Role::Client, &late, Some(token)).refused();
            assert_eq!(refused.await, Refusal::Token);
            linked.peer(Role::Client, &enrolled, None).admitted().await;
            let new = linked.token(Role::Client).await;
            linked
                .peer(Role::Client, &late, Some(&new))
                .admitted()
                .await;
            new
        };

        let changed = accounts.change_password(&linked.alice, password("alice"), password("mine"));
        changed.await.unwrap();
        let token = replaced(&token).await;
        let root = linked.root.admin().unwrap();
        let reset = accounts.set_password(root, name("alice"), password("reset"));
        reset.await.unwrap();
        replaced(&token).await;
    }

    /// A machine that serves no stream it is asked for, its control connection up, is
    /// asked again only once something changes: a session's call on it as a target is
    /// asked once and fails as offline.
    #[tokio::test]
    async fn a_call_on_a_peer_that_serves_no_stream_asks_it_once() {
        use futures_util::{SinkExt as _, StreamExt as _};
        let linked = Linked::new().await;
        let links = linked.links();
        let token = linked.rotate(Role::Machine).await;
        let identity = Identity::generate();
        let url = URL.parse().unwrap();
        let endpoint = Endpoint {
            server: &url,
            purpose: Purpose::Control(Role::Machine),
            protocol: PROTOCOL,
        };
        let dial = Wired(linked.server.clone());
        let admitted = skyhook_link::admit(&dial, &endpoint, &identity, "unserving", Some(&token));
        let mut socket = bounded(admitted).await.unwrap().socket;
        let (count, asked) = tokio::sync::watch::channel(0);
        let _unserving = AbortOnDropHandle::new(tokio::spawn(async move {
            while let Some(Ok(heard)) = socket.next().await {
                let skyhook_link::Heard::Binary(request) = heard else {
                    continue;
                };
                type Open<'a> = std::collections::HashMap<&'a str, (&'a [u8], &'a str)>;
                // What is no request for a stream is the server's word that it holds
                // the connection.
                let Ok(open) = skyhook_base::msgpack::decode::<Open>(&request) else {
                    continue;
                };
                count.send_modify(|count| *count += 1);
                let ticket = serde_bytes::Bytes::new(open["Open"].0);
                let notice = std::collections::HashMap::from([("Unserved", ticket)]);
                let notice = skyhook_display::codec::encode(&notice).unwrap();
                socket
                    .send(skyhook_link::Sent::Binary(notice.into()))
                    .await
                    .unwrap();
            }
        }));
        let machine = PeerId::from(linked.machine(true).await.id);
        let (root, alice) = (linked.root.admin().unwrap(), &linked.alice.account);
        links
            .grant(root, machine, alice.name.clone())
            .await
            .unwrap();
        let (server, account) = (linked.server.clone(), alice.id);
        let (workspace, target) = (TargetPath::new("/work"), "gpu".parse().unwrap());
        let sought = Sought::Target {
            machine,
            workspace,
            target,
        };
        let reached = bounded(server.links.reach(account, &sought, Calls::Session)).await;
        assert!(matches!(reached, Err(Unreachable::Offline(_))));
        assert_eq!(*asked.borrow(), 1);
    }
}
