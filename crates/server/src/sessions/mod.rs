//! The sessions the server hosts, each of the account that opened it: launched through
//! the product registry from the account's configuration, in a place, and served to the
//! account's display connections. A session's root is the server's own process, in a
//! scratch directory of the session's own, in the scratch place; a machine the account
//! may use, for a session on a machine; or the directory a tethered command line serves,
//! for a session in the own place.

use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use skyhook::{
    agent::Root,
    db::Db,
    display::local,
    launch::{
        Approvals, Backends, ConfiguredHost, Hosting, request::ExecutionRequest, startup::Startup,
    },
    product::Launching,
    session::{Foreign, SessionError},
    tool::builtins::{HostSkills, Shown},
};
use skyhook_display::{
    Account as Chore, Accounted, Closure, Described, Machine, Place, PlaceKind, Refusal,
    identity::{HostName, SessionId},
    product::{Profile, Rooting},
    wire::Changed,
};

use crate::{
    Error, Server,
    account::{Account, AccountId, AccountName, Asker, Caller, Denied, Leave},
    config::{Effective, Hidden, Shared},
    layer::Layer,
    link::{Carried, Carries, Cut, On, Role, Scope, Sought, Unreachable},
};

mod delete;
mod index;
mod logins;
mod machine;
mod origins;
mod own;
mod scratch;

pub(crate) use index::uproot;
use index::{Kept, Rooted};
pub(crate) use own::Tethered;

#[derive(Clone, Default)]
pub(crate) struct Held {
    /// The sessions open: every connection of the account joins them.
    open: local::OpenSessions,
    /// Ended once the account is deleted or the server stops, after the account's
    /// sessions have closed: it ends the account's connections, each told why.
    departure: Cut,
}

enum Viewing {
    Signed(Caller),
    Tethered(Tethered),
}

impl Viewing {
    fn account(&self) -> &Account {
        match self {
            Self::Signed(caller) => &caller.account,
            Self::Tethered(tethered) => &tethered.account,
        }
    }

    fn terminal(&self) -> Option<&Tethered> {
        match self {
            Self::Signed(_) => None,
            Self::Tethered(tethered) => Some(tethered),
        }
    }

    /// The kind of place the product of `profile` is opened in from the connection, if
    /// any: where it may be rooted, a terminal's own, for its own product alone, and for
    /// a signed-in front end the server's scratch place or machines.
    fn kind(&self, profile: &Profile) -> Option<PlaceKind> {
        Some(match (self, profile.rooting) {
            (Self::Signed(_), Rooting::Scratch) => PlaceKind::Scratch,
            (Self::Signed(_), Rooting::Workspace) => PlaceKind::Machine,
            (Self::Tethered(tethered), Rooting::Workspace) if tethered.product == profile.host => {
                PlaceKind::Own
            }
            (Self::Tethered(_), _) => return None,
        })
    }

    /// The terminal a session in the own place is rooted in the directory of: only a
    /// terminal is offered that place.
    fn own(&self) -> Result<&Tethered, Refusal> {
        self.terminal().ok_or(Refusal::NoTerminal)
    }

    fn asker(&self) -> Asker {
        match self {
            Self::Signed(caller) => Asker::Signed(caller.leave()),
            Self::Tethered(tethered) => Asker::Client(tethered.client),
        }
    }

    /// The display connection it is, which ends as what admits it does.
    fn carries(&self) -> Carries {
        match self {
            Self::Signed(caller) => Carries::SignedIn(caller.sign_in),
            Self::Tethered(tethered) => Carries::Display(tethered.client),
        }
    }
}

pub(crate) struct Connection {
    pub(crate) sessions: local::Sessions,
    pub(crate) departure: Cut,
    /// Cut once what admitted the connection ends: its sign-in, or its client's
    /// enrolment once what the client roots has ended.
    pub(crate) held: Carried,
    /// What the account's connections are told changed.
    pub(crate) changes: tokio::sync::broadcast::Receiver<Changed>,
}

/// What a store's failure tells the client, after it is logged.
fn failed(error: impl std::fmt::Display) -> Refusal {
    tracing::error!(%error, "a store of sessions failed");
    Refusal::StoreFailed
}

impl From<Unreachable> for Refusal {
    fn from(unreachable: Unreachable) -> Self {
        match unreachable {
            Unreachable::Db(error) => failed(error),
            unreachable => Self::Said(unreachable.to_string()),
        }
    }
}

impl Server {
    /// Stop every account's sessions, as the server stops: nothing is opened or admitted
    /// from here on, a provider's sign-in under way ends, each viewer is told the server
    /// is stopping, and each session is shut down and closed as an untethered quit leaves
    /// it, its running turn interrupted to be continued later. Every root is closed: its
    /// work ends while it still answers, and its streams end in order once it has, or
    /// once a root's connection is lost; a root that answers nothing holds the stop until
    /// then. Once every session has closed, each display connection is told the server
    /// is stopping, unless its close told it already; then every connection is closed,
    /// ending the requests in hand, and every task the server started is awaited.
    pub(crate) async fn stop(&self) {
        self.stopping.cancel();
        let held = self.held();
        let stopping = held.iter().map(|held| held.open.stop(Closure::Stopping));
        let stopping: Vec<_> = stopping.collect();
        let told = |_: &crate::link::Sought, _| {
            skyhook::remote::Closing::Refused(Unreachable::Stopping.into())
        };
        let closing = self
            .links
            .online
            .close(Scope::All, Closure::Stopping, &told);
        closing.await;
        futures_util::future::join_all(stopping).await;
        for held in &held {
            held.departure.end(Refusal::Closed(Closure::Stopping));
        }
        self.connections.close().await;
        for held in held {
            held.open.stopped().await;
        }
        self.tasks.close();
        self.tasks.wait().await;
    }

    fn held(&self) -> Vec<Held> {
        self.held.lock().unwrap().values().cloned().collect()
    }

    /// What the server holds of the account at the connection `viewing` is at, and the
    /// connection kept as a stream, taken in a turn at the system store that finds the
    /// connection standing: the turn deleting the account, ending the sign-in or
    /// revoking the client either comes after and ends the connection, or came before
    /// and it is refused. The account's sessions directory is made in the same turn, so
    /// nothing makes it again once the account is gone.
    async fn hold(self: &Arc<Self>, viewing: &Viewing) -> Result<(Held, Carried), Error> {
        let (server, carries) = (self.clone(), viewing.carries());
        let take = move |account: &Account, _: &Db| {
            let account = account.id;
            server.layers.make_sessions(account)?;
            let carried = server.links.online.stream(account, carries);
            let carried = carried.ok_or(Error::Stopping)?;
            let mut held = server.held.lock().unwrap();
            // Under the lock `stop` takes the accounts held with, once it has cancelled.
            if server.stopping.is_cancelled() {
                return Err(Error::Stopping);
            }
            Ok((held.entry(account).or_default().clone(), carried))
        };
        self.layers.turn(viewing.asker(), take).await
    }

    /// What a display connection signed in as `caller` is served: the products its
    /// account's configuration launches, in the scratch place and on machines, and the account's
    /// sessions; unless its sign-in has ended.
    pub(crate) async fn connect(self: &Arc<Self>, caller: Caller) -> Result<Connection, Refusal> {
        self.serve(Viewing::Signed(caller)).await
    }

    /// What the display connection of a client's terminal is served: the terminal's
    /// product, rooted in the directory the terminal serves, and the sessions of that
    /// product its client rooted there; unless the client is no longer enrolled.
    pub(crate) async fn tethered(
        self: &Arc<Self>,
        tethered: Tethered,
    ) -> Result<Connection, Refusal> {
        self.serve(Viewing::Tethered(tethered)).await
    }

    async fn serve(self: &Arc<Self>, viewing: Viewing) -> Result<Connection, Refusal> {
        let (held, carried) = self.hold(&viewing).await?;
        let account = viewing.account().id;
        let products = self.configs.products();
        let offered = products.hosts().filter_map(|product| {
            let hosted = products.get(product).expect("a hosted product is named");
            Some((hosted.clone(), viewing.kind(&hosted.profile())?))
        });
        let offered = offered.collect();
        let front = Arc::new(Front {
            server: self.clone(),
            sessions: self.layers.sessions(account),
            viewing,
            open: held.open.clone(),
        });
        let sessions = local::Sessions::hosted(front, offered, held.open);
        Ok(Connection {
            sessions,
            departure: held.departure,
            held: carried,
            changes: self.links.notices.follow(account),
        })
    }

    async fn stands(&self, asker: Asker) -> Result<Account, Refusal> {
        let stands = self.layers.system.read(move |db| asker.stands(db));
        stands.await.map_err(failed)?.map_err(ended)
    }

    /// Run `event` to its end in a task the server owns, whatever becomes of whoever
    /// asked. None starts once the server is stopping: whoever asks then waits for the
    /// stop, which ends the requests in hand.
    pub(crate) async fn event<T: Send + 'static>(
        &self,
        event: impl Future<Output = T> + Send + 'static,
    ) -> T {
        let task = {
            // Under the lock `stop` takes the accounts held with, once it has cancelled.
            let _held = self.held.lock().unwrap();
            (!self.stopping.is_cancelled()).then(|| self.tasks.spawn(event))
        };
        let Some(task) = task else {
            return std::future::pending().await;
        };
        task.await
            .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
    }

    /// Run `change`, which closes part of a root once it has committed, as an event,
    /// answering once it has: what it closes then ends in a task of the server's. An
    /// open admitted by the store as it was before a deletion committed holds its
    /// session by then, and is ended with it.
    pub(crate) async fn closing<C: Future<Output = ()> + Send + 'static>(
        self: &Arc<Self>,
        change: impl Future<Output = Result<C, Error>> + Send + 'static,
    ) -> Result<(), Error> {
        let tasks = self.tasks.clone();
        let closing = async move {
            tasks.spawn(change.await?);
            Ok(())
        };
        self.event(closing).await
    }

    /// Delete the account named `name`, as `leave` asks, closing the account's use of
    /// every root in the turn that deletes it: its sessions rooted on peers are ended and
    /// its streams told, and stay so should that turn's commit fail, the account still
    /// there. Once the deletion is committed this answers; then all that is held of it
    /// goes, in a task of the server's: its providers' sign-ins under way, and its open
    /// sessions, their viewers told the account was deleted, its peers' connections and
    /// its display connections once they have ended, and last its directory.
    pub(crate) async fn delete_account(
        self: &Arc<Self>,
        leave: Leave,
        name: AccountName,
    ) -> Result<(), Error> {
        let server = self.clone();
        self.event(async move {
            let online = server.links.online.clone();
            // Closed in the turn that deletes it, so nothing is admitted past its commit.
            let delete = move |db: &Db| {
                let account = crate::account::delete(db, leave, &name)?;
                let refused = crate::link::refusing(db, &online);
                let closure = Closure::AccountDeleted;
                Ok::<_, Error>((
                    account,
                    online.close(Scope::Account(account), closure, &refused),
                ))
            };
            let (account, closing) = server.layers.system.write(delete).await?;
            server.logins.forget(account);
            server.links.notices.forget(account);
            let held = server.held.lock().unwrap().remove(&account);
            let Held { open, departure } = held.unwrap_or_default();
            let stopping = open.stop(Closure::AccountDeleted);
            let layers = server.layers.clone();
            server.tasks.spawn(async move {
                closing.await;
                stopping.await;
                departure.end(Refusal::Closed(Closure::AccountDeleted));
                open.stopped().await;
                if let Err(error) = layers.forget(vec![account]).await {
                    tracing::error!(
                        account = account.0, %error,
                        "a deleted account's directory was left until the server next starts"
                    );
                }
            });
            Ok(())
        })
        .await
    }

    async fn launch(
        &self,
        viewing: &Viewing,
        (product, place): (&HostName, &Place),
        resume: Option<SessionId>,
    ) -> Result<(Startup, Hosting), Refusal> {
        let account = viewing.account();
        let machines = |rooted_on| Some(origins::machines(&self.links, account.id, rooted_on));
        let (root, machines) = match place {
            Place::Scratch => (Root::Scratch, None),
            Place::Machine { machine, workspace } => {
                let root = machine::root(&self.links, account.id, *machine, workspace, resume);
                (root.await?, machines(Some((*machine).into())))
            }
            // Its root is the client's own machine, which runs whatever the account's
            // configuration asks; of the server's files it reads only the skills it is
            // offered, through the `skill` tool, which reads nothing outside them.
            Place::Own => {
                let root = viewing.own()?.root(&self.links).map_err(Refusal::Closed);
                (root?, machines(None))
            }
        };
        let startup = self.configured(account, product, place.kind(), resume);
        let hosting = self.hosting(root, account.id, machines);
        Ok((startup.await?, hosting.await?))
    }

    /// What `account`'s opening of `product` in a place of `kind` is launched from: a new
    /// session's, or `resume`'s.
    async fn configured(
        &self,
        account: &Account,
        product: &HostName,
        kind: PlaceKind,
        resume: Option<SessionId>,
    ) -> Result<Startup, Refusal> {
        let request = ExecutionRequest { resume };
        let configured = self.configure(account, product, &request);
        let (mut host, _) = configured.await?;
        if let Some(session) = resume {
            let owner = account.id;
            let kept = (self.layers.system).read(move |db| index::mcp(db, owner, session));
            let kept = kept.await.map_err(failed)?;
            host.config.mcp.retain(|name, _| kept.contains(name));
        }
        let approvals = match kind {
            PlaceKind::Scratch => {
                let (sessions, skills) = (
                    self.layers.sessions(account.id),
                    self.skill_directories(account.id),
                );
                scratch::place(&mut host.config, &sessions, &skills)
            }
            PlaceKind::Machine | PlaceKind::Own => Approvals::Mode,
        };
        Ok(Startup {
            host,
            remembered: (None, None),
            approvals,
        })
    }

    /// `product` configured for `account`'s launch that `request` asks: the account's
    /// layer over the system's,
    /// as the product leaves it, each provider signing in where the layer that defines it
    /// keeps its login, and each MCP server starting on by the account's `mcp_defaults`
    /// entry for it, else as it was left; and what the account reads of it by name alone.
    async fn configure(
        &self,
        account: &Account,
        product: &HostName,
        request: &ExecutionRequest,
    ) -> Result<(ConfiguredHost, Hidden), Refusal> {
        let hosted = self.configs.products().get(product);
        let hosted = hosted.map_err(|unhosted| Refusal::Said(unhosted.to_string()))?;
        let Effective {
            shared: Shared {
                mut config,
                mcp_defaults,
            },
            settings,
            hidden,
        } = self.configs.effective(account.id, product).await?;
        let mut own = Vec::new();
        for (name, entry) in &mut config.providers {
            let layer = entry.layer;
            if layer == Layer::User {
                own.push(name.clone());
            }
            entry.home = self.logins.home(account.id, layer);
        }
        let launching = Launching {
            config,
            settings: &settings,
            sessions: self.layers.sessions(account.id),
            request,
        };
        let mut host = hosted.configure(launching).await?;
        for (name, server) in &mut host.config.mcp {
            if let Some(chosen) = mcp_defaults.get(name) {
                server.default = *chosen;
            }
        }
        host.product.backends = Backends::Of(own);
        Ok((host, hidden))
    }

    /// The directories of the skills the server holds for `account`'s sessions, the
    /// system's first.
    fn skill_directories(&self, account: AccountId) -> [PathBuf; 2] {
        [Layer::System, Layer::User].map(|layer| self.layers.skills(layer, account))
    }

    /// What the server supplies a session of `account`'s rooted on `root`, with the
    /// `machines` it may use as targets where it may use any.
    async fn hosting(
        &self,
        root: Root,
        account: AccountId,
        machines: Option<Arc<dyn skyhook::remote::MachineHost>>,
    ) -> Result<Hosting, Refusal> {
        let skills = self.skill_directories(account);
        let instructions = self.layers.host_instructions(account).await;
        Ok(Hosting {
            root,
            skills: HostSkills::kept(skills).await,
            instructions: instructions.map_err(failed)?,
            catalog: self.shims.clone(),
            spill: Some(self.layers.spill(account)),
            machines,
        })
    }
}

/// The host of one display connection's sessions: its account's, as long as its sign-in
/// stands, or its client is enrolled.
struct Front {
    server: Arc<Server>,
    /// The account's sessions directory.
    sessions: PathBuf,
    viewing: Viewing,
    open: local::OpenSessions,
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        match error {
            Error::Denied(denied) => ended(denied),
            Error::Stopping => Self::Closed(Closure::Stopping),
            Error::Refused(diagnostics) => {
                let lines: Vec<_> = diagnostics.iter().map(ToString::to_string).collect();
                Self::Misconfigured(lines.join("\n"))
            }
            error if error.internal() => failed(error),
            error => Self::Said(error.to_string()),
        }
    }
}

impl Front {
    fn account(&self) -> &Account {
        self.viewing.account()
    }

    /// Whether this connection may view `session` of `product`, rooted as `rooted` says,
    /// and how: it is opened afresh from here only in a kind of place the connection
    /// opens `product`'s sessions in and, in the own place, only on a terminal of the
    /// client that rooted it, serving the directory it was rooted in. A terminal views
    /// nothing else, refusing another product's session as the store does; a signed-in
    /// front end joins any of its account's while it is open.
    fn resumed(
        &self,
        session: SessionId,
        product: HostName,
        rooted: Rooted,
    ) -> Result<local::Resumed<'_>, Refusal> {
        let terminal = self.viewing.terminal();
        if let Some(terminal) = terminal
            && terminal.product != product
        {
            return Err(SessionError::Unsupported(Foreign::Product(product)).into());
        }
        let hosted = self.server.configs.products().get(&product);
        let profile = hosted
            .map_err(|unhosted| Refusal::Said(unhosted.to_string()))?
            .profile();
        let place = rooted.place();
        let kind = place.kind();
        let unrooted = match &rooted {
            Rooted::Own { client, workspace }
                if !terminal.is_some_and(|terminal| terminal.serves(*client, workspace)) =>
            {
                Some(Refusal::RootedElsewhere {
                    session,
                    workspace: workspace.clone(),
                })
            }
            _ if self.viewing.kind(&profile) != Some(kind) => Some(Refusal::PlacedElsewhere {
                session,
                place: kind,
            }),
            _ => None,
        };
        match (unrooted, terminal) {
            (Some(refusal), Some(_)) => return Err(refusal),
            (Some(refusal), None) => return Ok(local::Resumed::Joined(refusal)),
            (None, _) => {}
        }
        let (named, at) = (product.clone(), place.clone());
        let launch: local::HostFuture<'_, (Startup, Hosting)> = Box::pin(async move {
            let (resume, viewing) = (Some(session), &self.viewing);
            let launch = (self.server).launch(viewing, (&named, &at), resume);
            let launch = launch.await?;
            self.roots(session, &at)?;
            let (account, kind) = (&self.account().name, at.kind());
            tracing::info!(%account, product = %named, place = %kind, %session, "resumed a session");
            Ok(launch)
        });
        Ok(local::Resumed::Reopened {
            product,
            place: kind,
            launch,
        })
    }

    /// How this connection reads `session` of `product`, whose root, a peer of `kind`,
    /// was deleted: a signed-in front end opens it on a root that refuses every connection,
    /// in a command line's directory as on a machine. That is the one session in the own
    /// place a signed-in front end opens, and it starts no work and reaches no root: what
    /// would begin work activates the session first, which its root refuses before
    /// anything is journaled. A terminal reads none.
    fn read(
        &self,
        session: SessionId,
        product: HostName,
        kind: Role,
    ) -> Result<local::Resumed<'_>, Refusal> {
        if self.viewing.terminal().is_some() {
            return Err(Unreachable::Deleted(kind).into());
        }
        let place = match kind {
            Role::Machine => PlaceKind::Machine,
            Role::Client => PlaceKind::Own,
        };
        let named = product.clone();
        let launch: local::HostFuture<'_, (Startup, Hosting)> = Box::pin(async move {
            let (server, account) = (&self.server, self.account());
            let launch = server
                .configured(account, &named, place, Some(session))
                .await?;
            let hosting = server
                .hosting(crate::link::deleted(kind), account.id, None)
                .await?;
            let (account, product) = (&account.name, &named);
            tracing::info!(%account, %product, %place, %session, "opened a session to read");
            Ok((launch, hosting))
        });
        Ok(local::Resumed::Reopened {
            product,
            place,
            launch,
        })
    }

    fn rooted(&self, place: &Place) -> Result<Rooted, Refusal> {
        Ok(match place {
            Place::Scratch => Rooted::Scratch,
            Place::Machine { machine, workspace } => Rooted::Machine {
                machine: *machine,
                workspace: workspace.clone(),
            },
            Place::Own => {
                let terminal = self.viewing.own()?;
                Rooted::Own {
                    client: terminal.client,
                    workspace: terminal.root.clone(),
                }
            }
        })
    }

    fn roots(&self, session: SessionId, place: &Place) -> Result<(), Refusal> {
        if let Some((on, _)) = self.on(place)? {
            let (account, open) = (self.account().id, self.open.clone());
            (self.server.links.online).root(session, on, account, open);
        }
        Ok(())
    }

    fn on(&self, place: &Place) -> Result<Option<(On, Sought)>, Refusal> {
        Ok(Some(match place {
            Place::Scratch => return Ok(None),
            Place::Machine { machine, workspace } => {
                let machine = (*machine).into();
                let workspace = workspace.clone();
                (On::Machine(machine), Sought::Root { machine, workspace })
            }
            Place::Own => {
                let terminal = self.viewing.own()?;
                let (client, gone) = (terminal.client, terminal.gone.clone());
                let on = On::Terminal(client, terminal.terminal, gone.clone());
                let sought = Sought::Terminal {
                    client,
                    terminal: terminal.terminal,
                    workspace: terminal.root.clone(),
                    gone,
                };
                (on, sought)
            }
        }))
    }
}

impl local::Host for Front {
    fn launch<'a>(
        &'a self,
        product: &'a HostName,
        place: &'a Place,
    ) -> local::HostFuture<'a, (Startup, Hosting)> {
        let launch = (self.server).launch(&self.viewing, (product, place), None);
        Box::pin(launch)
    }

    fn startup<'a>(
        &'a self,
        product: &'a HostName,
        place: PlaceKind,
    ) -> local::HostFuture<'a, Startup> {
        Box::pin(async move {
            let account = self.account();
            let configured = self.server.configured(account, product, place, None).await;
            configured.inspect_err(|refusal| {
                tracing::info!(
                    account = %account.name, %product, %place, %refusal,
                    "the account's configuration does not launch a product"
                );
            })
        })
    }

    fn resume(&self, session: SessionId) -> local::HostFuture<'_, local::Resumed<'_>> {
        Box::pin(async move {
            let account = self.account().id;
            let find = move |db: &Db| index::find(db, account, session);
            let found = self.server.layers.system.read(find).await.map_err(failed)?;
            let (product, kept) = found.ok_or(Refusal::NotYours(session))?;
            match kept {
                Kept::Rooted(rooted) => self.resumed(session, product, rooted),
                Kept::Deleted(kind) => self.read(session, product, kind),
            }
        })
    }

    fn created<'a>(
        &'a self,
        session: SessionId,
        product: &'a HostName,
        place: &'a Place,
        mcp: &'a BTreeSet<String>,
    ) -> local::HostFuture<'a, ()> {
        Box::pin(async move {
            let (named, rooted, mcp) = (product.clone(), self.rooted(place)?, mcp.clone());
            let on = self.on(place)?;
            let (online, open) = (self.server.links.online.clone(), self.open.clone());
            // Rooted in the turn that admits it, so a close of its root commits in a turn
            // before, which this refuses, or after, which ends it.
            let insert = move |account: &Account, db: &Db| {
                if let Some((on, sought)) = on {
                    if let Err(unreachable) = sought.settle(db, account.id, &online) {
                        return Ok(Err(unreachable));
                    }
                    online.root(session, on, account.id, open);
                }
                index::insert(db, account.id, session, &named, &rooted, &mcp)?;
                Ok(Ok(()))
            };
            let layers = &self.server.layers;
            let admitted = layers.turn(self.viewing.asker(), insert).await?;
            admitted?;
            let (account, place) = (&self.account().name, place.kind());
            tracing::info!(%account, %product, %place, %session, "opened a session");
            Ok(())
        })
    }

    fn kept(&self, one: Option<SessionId>) -> local::HostFuture<'_, Vec<local::Kept>> {
        Box::pin(async move {
            let account = self.account().id;
            let terminal = (self.viewing.terminal()).map(|terminal| {
                let Tethered {
                    client,
                    root,
                    product,
                    ..
                } = terminal;
                (*client, root.clone(), product.clone())
            });
            let list = move |db: &Db| {
                let terminal = terminal.as_ref();
                let terminal = terminal.map(|(client, root, product)| (*client, &**root, product));
                index::list(db, account, terminal, one)
            };
            let listed = self.server.layers.system.read(list).await.map_err(failed)?;
            let products = self.server.configs.products();
            // A product no longer hosted has nothing to read its sessions as.
            let kept = listed.into_iter().filter_map(|(session, product, site)| {
                let schema = products.get(&product).ok()?.schema();
                Some(local::Kept {
                    session,
                    product,
                    schema,
                    site,
                })
            });
            Ok(kept.collect())
        })
    }

    fn sessions(&self) -> &std::path::Path {
        &self.sessions
    }

    fn listed(&self) {
        let account = self.account().id;
        self.server.links.notices.tell([account], Changed::Sessions);
    }

    fn machines(&self) -> local::HostFuture<'_, Vec<Machine>> {
        Box::pin(machine::usable(&self.server.links, self.account().id))
    }

    fn admit(&self) -> local::HostFuture<'_, ()> {
        Box::pin(async move {
            if self.server.stopping.is_cancelled() {
                return Err(Refusal::Closed(Closure::Stopping));
            }
            self.server.stands(self.viewing.asker()).await.map(drop)
        })
    }

    fn closed(&self, session: SessionId, product: &HostName, place: PlaceKind) {
        self.server.links.online.unroot(session);
        let account = &self.account().name;
        tracing::info!(%account, %product, %place, %session, "closed a session");
    }

    /// Provider sign-ins of the entry that defines the provider for the account, by the
    /// browser flow on a terminal's connection alone; the
    /// configuration as the account may read it, what the system layer defines by name
    /// alone; the system's skills, and over them the account's own, each named by the
    /// layer that holds it, so no path on the server reaches the account.
    fn account(&self, chore: Chore) -> local::HostFuture<'_, Accounted> {
        Box::pin(async move {
            let logins = &self.server.logins;
            Ok::<_, Refusal>(match chore {
                // The browser returns to a loopback address on the machine of the front end
                // that began it, which only a command line listens on.
                Chore::Authorize { provider } | Chore::Returned { provider, .. }
                    if self.viewing.terminal().is_none() =>
                {
                    return Err(Refusal::DeviceCodeOnly(provider));
                }
                Chore::LogIn { provider } => {
                    let (defined, asker) = self.signs_in(&provider).await?;
                    Accounted::Device(logins.log_in(defined, asker).await?)
                }
                Chore::Authorize { provider } => {
                    let (defined, asker) = self.signs_in(&provider).await?;
                    Accounted::Authorizing(logins.authorize(defined, asker).await?)
                }
                Chore::Returned { provider, returned } => {
                    let (defined, _) = self.signs_in(&provider).await?;
                    Accounted::Login(logins.returned(defined, returned).await?)
                }
                Chore::Login { provider, settle } => {
                    let (defined, _) = self.signs_in(&provider).await?;
                    Accounted::Login(logins.state(defined, settle).await?)
                }
                Chore::Check { provider } => {
                    let (defined, _) = self.signs_in(&provider).await?;
                    Accounted::Checked(logins.check(defined).await?)
                }
                Chore::Configuration { product } => {
                    let request = ExecutionRequest { resume: None };
                    let account = self.account();
                    let configured = self.server.configure(account, &product, &request);
                    let (host, hidden) = configured.await?;
                    Accounted::Configuration(hidden.shown(&host.config).map_err(failed)?)
                }
                Chore::Skills => {
                    let [system, own] = self.server.skill_directories(self.account().id);
                    let mut described = Described::default();
                    for (directory, holder) in [
                        (system, "the server's system skills"),
                        (own, "your account's skills on the server"),
                    ] {
                        let held = HostSkills::kept([directory]).await;
                        let Described { skills, errors } = held.describe(Shown::Held(holder)).await;
                        described.skills.extend(skills);
                        described.errors.extend(errors);
                    }
                    Accounted::Skills(described)
                }
            })
        })
    }
}

fn ended(denied: Denied) -> Refusal {
    match denied {
        Denied::SignedOut => Refusal::SignedOut,
        Denied::NotAdmin => Refusal::Said(denied.to_string()),
        Denied::Revoked => Refusal::KeyRevoked,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use skyhook_display::Attendance::Attended;
    use skyhook_display::config::mode::ModeName;
    use skyhook_display::tool::policy::ModeCapabilities;
    use std::net::Ipv4Addr;

    use axum::{
        extract::State,
        http::{HeaderMap, HeaderName, StatusCode, header::AUTHORIZATION},
        response::IntoResponse,
    };
    use futures_util::{SinkExt as _, StreamExt as _, future::ready};
    use serde_json::{Value, json};
    use skyhook::{
        display::{Sessions, Viewer},
        session::SessionStore,
    };
    use skyhook_display::{
        Begin, List, Opening, Prompt, provider::model::ModelRef, remote, wire::Versions,
    };
    use tokio::{
        net::TcpListener,
        sync::{mpsc, watch},
    };
    use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};
    use tokio_util::{bytes::Bytes, task::AbortOnDropHandle};

    pub(crate) use super::machine::tests::system;
    pub(crate) use super::origins::tests::owned;
    pub(crate) use super::own::tests::{SPEAKS, directory, displayed, registered, tether};
    use super::*;
    use crate::{
        account::tests::{caller, password},
        config::{Change, Named, Row, tests::entry},
        tests::{bounded, server, until},
    };

    /// The sessions open for `account`, as the server holds them.
    pub(crate) async fn held_open(hosted: &Hosted, account: &str) -> local::OpenSessions {
        let account = caller(&hosted.app.accounts, account).await.account.id;
        hosted.app.held.lock().unwrap()[&account].open.clone()
    }

    /// Why `updates` ends, once it does.
    pub(crate) async fn ended(updates: &mut skyhook::display::Updates) -> skyhook_display::Missed {
        bounded(async {
            loop {
                if let Err(missed) = updates.recv().await {
                    return missed;
                }
            }
        })
        .await
    }

    /// What a client of the plain product's sessions speaks.
    pub(crate) fn plain() -> Versions {
        let plain = skyhook::product::Skyhook;
        let host = skyhook::product::Product::profile(&plain).host;
        skyhook::product::Product::schema(&plain).versions(host)
    }

    /// What a request to the [`Model`] said.
    pub(crate) struct Asked {
        pub(crate) path: String,
        body: Value,
        pub(crate) authorization: Option<String>,
    }

    impl Asked {
        /// The results of tool calls the request carries, each as the text the model
        /// reads.
        pub(super) fn results(&self) -> Vec<String> {
            let messages = self.body["messages"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let results = messages.iter().filter(|message| message["role"] == "tool");
            results
                .map(|message| message["content"].to_string())
                .collect()
        }
    }

    /// What the [`Model`] answers a request with.
    pub(crate) enum Reply {
        /// A stream of these chat completion chunks.
        Frames(Vec<Value>),
        Status(StatusCode),
    }

    /// A model server on loopback, which tells of each request it takes and answers it
    /// as the test says: chat completions, for the compatible dialect.
    pub(crate) struct Model {
        pub(crate) root: String,
        pub(crate) asked: mpsc::UnboundedReceiver<Asked>,
        replies: mpsc::UnboundedSender<Reply>,
        _serving: AbortOnDropHandle<()>,
    }

    #[derive(Clone)]
    struct Faked {
        asked: mpsc::UnboundedSender<Asked>,
        replies: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Reply>>>,
    }

    async fn completion(
        State(faked): State<Faked>,
        uri: axum::http::Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> axum::response::Response {
        let authorization = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok());
        let _ = faked.asked.send(Asked {
            path: uri.path().to_owned(),
            body: serde_json::from_slice(&body).unwrap_or_default(),
            authorization: authorization.map(str::to_owned),
        });
        match faked.replies.lock().await.recv().await {
            Some(Reply::Frames(frames)) => {
                let frames = frames.iter().map(|frame| format!("data: {frame}\n\n"));
                let body = frames.collect::<String>() + "data: [DONE]\n\n";
                ([("content-type", "text/event-stream")], body).into_response()
            }
            Some(Reply::Status(status)) => (status, "{}").into_response(),
            None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }

    impl Model {
        pub(crate) async fn start() -> Self {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let root = format!("http://{}", listener.local_addr().unwrap());
            let (asked, asking) = mpsc::unbounded_channel();
            let (replies, replied) = mpsc::unbounded_channel();
            let faked = Faked {
                asked,
                replies: Arc::new(tokio::sync::Mutex::new(replied)),
            };
            let router = axum::Router::new()
                .route("/{*path}", axum::routing::post(completion))
                .with_state(faked);
            let serving = tokio::spawn(async move { drop(axum::serve(listener, router).await) });
            Self {
                root,
                asked: asking,
                replies,
                _serving: AbortOnDropHandle::new(serving),
            }
        }

        /// The next request the model takes.
        pub(crate) async fn asked(&mut self) -> Asked {
            bounded(self.asked.recv()).await.unwrap()
        }

        pub(crate) fn reply(&self, reply: Reply) {
            self.replies.send(reply).unwrap();
        }

        /// Answer the next request with `text`.
        pub(crate) fn says(&self, text: &str) {
            self.reply(Reply::Frames(vec![
                json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": text}}]}),
                json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
            ]));
        }

        /// Answer the next request with a call of each named tool with its arguments.
        pub(super) fn calls(&self, calls: &[(&str, Value)]) {
            let calls = calls.iter().enumerate().map(|(index, (name, arguments))| {
                json!({"index": index, "id": format!("call-{index}"), "type": "function",
                       "function": {"name": name, "arguments": arguments.to_string()}})
            });
            let calls: Vec<_> = calls.collect();
            self.reply(Reply::Frames(vec![
                json!({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": calls}}]}),
                json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
            ]));
        }
    }

    /// A provider entry of `dialect` at `root`, for a model that takes images.
    pub(crate) fn provider(dialect: &str, root: &str) -> String {
        let codec = match dialect {
            "compatible" => "codec: chat_completions\n",
            "codex" => "codec: responses\n",
            _ => "",
        };
        format!(
            "dialect: {dialect}\n{codec}base_url: {root}\nmodels:\n  \
             m: {{model: x, max_context: 128000, max_output: 4096, supports_images: true}}\n"
        )
    }

    /// A server listening on loopback, with the admin `root` and the user `alice`, whose
    /// system layer configures one provider, `local`, at a [`Model`].
    pub(crate) struct Hosted {
        _directory: tempfile::TempDir,
        pub(crate) data: PathBuf,
        pub(crate) app: Arc<crate::Server>,
        address: std::net::SocketAddr,
        pub(crate) model: Model,
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        serving: AbortOnDropHandle<Result<(), crate::RunError>>,
    }

    impl Hosted {
        /// A server served as `run` serves one, holding its data directory.
        pub(crate) async fn start() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let address = listener.local_addr().unwrap();
            let app = server(directory.path(), &format!("http://{address}"), None).await;
            let app = Arc::new(app);
            let held = crate::hold(directory.path()).unwrap();
            let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
            let stopping = async {
                let _ = stopping.await;
            };
            let serving = crate::serve(app.clone(), held, listener, stopping);
            let hosted = Self {
                data: directory.path().to_owned(),
                _directory: directory,
                app,
                address,
                model: Model::start().await,
                stop: Some(stop),
                serving: AbortOnDropHandle::new(tokio::spawn(serving)),
            };
            let local = provider("compatible", &format!("{}/v1", hosted.model.root));
            hosted
                .put("root", Layer::System, "providers", "local", &local)
                .await;
            hosted
        }

        /// Put `body` as the entry `section`.`name` of `layer`'s shared configuration,
        /// as `account` asks.
        pub(crate) async fn put(
            &self,
            account: &str,
            layer: Layer,
            section: &str,
            name: &str,
            body: &str,
        ) {
            let written = self.written(account, layer, section, name, body);
            written.await.unwrap();
        }

        /// Whether `account` may put `body` as `name` in `section` of `layer`.
        pub(crate) async fn written(
            &self,
            account: &str,
            layer: Layer,
            section: &str,
            name: &str,
            body: &str,
        ) -> Result<(), crate::Error> {
            let caller = caller(&self.app.accounts, account).await;
            let leave = caller.leave_in(layer).unwrap();
            let row = Row::Entry {
                section: section.parse().unwrap(),
                name: name.parse().unwrap(),
            };
            let change = Change::Put(body.to_owned());
            let changed = self
                .app
                .configs
                .change(leave, layer, Named::Config, row, change);
            changed.await
        }

        /// Stop the server, as its stop signal does, and wait until it has.
        pub(crate) async fn stop(&mut self) {
            self.stopping();
            self.stopped().await;
        }

        /// Give the server its stop signal.
        pub(crate) fn stopping(&mut self) {
            drop(self.stop.take());
        }

        /// Once the server has stopped.
        pub(crate) async fn stopped(&mut self) {
            bounded(&mut self.serving).await.unwrap().unwrap();
        }

        /// Serve a server again over the stopped one's data directory, at its address.
        pub(crate) async fn restart(&mut self) {
            let listener = TcpListener::bind(self.address).await.unwrap();
            let system = crate::store::Database::open(self.data.join("system.db")).unwrap();
            let (url, products) = (
                self.origin().parse().unwrap(),
                crate::config::tests::products(),
            );
            let shims = Default::default();
            let app = crate::Server::over(system, &self.data, products, url, None, shims, None);
            self.app = Arc::new(app);
            let held = crate::hold(&self.data).unwrap();
            let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
            let stopping = async {
                let _ = stopping.await;
            };
            let serving = crate::serve(self.app.clone(), held, listener, stopping);
            self.stop = Some(stop);
            self.serving = AbortOnDropHandle::new(tokio::spawn(serving));
        }

        pub(crate) async fn token(&self, account: &str) -> String {
            let signed_in = self.app.accounts.sign_in(account, password(account));
            signed_in.await.unwrap().0.reveal()
        }

        /// The address of the server's display endpoint.
        pub(crate) fn origin(&self) -> String {
            format!("http://{}", self.address)
        }

        /// A display connection presenting `headers`, or how its upgrade was refused.
        pub(crate) async fn display(
            &self,
            headers: &[(HeaderName, String)],
        ) -> Result<Sessions, StatusCode> {
            let tcp = tokio::net::TcpStream::connect(self.address).await.unwrap();
            self.display_on(tcp, headers, watch::channel(true).1).await
        }

        /// [`display`](Self::display) on `tcp`, reading what the server sends only while
        /// `reading` says so.
        async fn display_on(
            &self,
            tcp: tokio::net::TcpStream,
            headers: &[(HeaderName, String)],
            reading: watch::Receiver<bool>,
        ) -> Result<Sessions, StatusCode> {
            let url = format!("ws://{}/display", self.address);
            let mut request = url.into_client_request().unwrap();
            for (name, value) in headers {
                request.headers_mut().insert(name, value.parse().unwrap());
            }
            let socket = match tokio_tungstenite::client_async(request, tcp).await {
                Ok((socket, _)) => socket,
                Err(tungstenite::Error::Http(response)) => return Err(response.status()),
                Err(error) => panic!("{error}"),
            };
            let (sink, heard) = socket.split();
            let read = heard.then(move |heard| {
                let mut reading = reading.clone();
                async move {
                    let _ = reading.wait_for(|reading| *reading).await;
                    heard
                }
            });
            let incoming = read
                .take_while(|heard| ready(matches!(heard, Ok(message) if !message.is_close())))
                .filter_map(|heard| {
                    ready(match heard {
                        Ok(Message::Binary(frame)) => Some(frame),
                        _ => None,
                    })
                });
            let outgoing =
                sink.with(|frame| ready(Ok::<_, tungstenite::Error>(Message::Binary(frame))));
            let (incoming, outgoing) = (Box::pin(incoming), Box::pin(outgoing));
            let connected = remote::Sessions::connect(incoming, outgoing, plain());
            let (remote, work) = bounded(connected).await.unwrap();
            tokio::spawn(work);
            Ok(Sessions::Remote(remote))
        }

        /// The bearer of a new sign-in to `account`.
        pub(crate) async fn bearer(&self, account: &str) -> crate::http::tests::Header {
            (
                AUTHORIZATION,
                format!("Bearer {}", self.token(account).await),
            )
        }

        /// A display connection signed in as `account` by a bearer token.
        pub(crate) async fn connect(&self, account: &str) -> Sessions {
            self.display(&[self.bearer(account).await]).await.unwrap()
        }

        /// Where `account`'s sessions are kept.
        pub(crate) async fn sessions(&self, account: &str) -> PathBuf {
            let id = caller(&self.app.accounts, account).await.account.id;
            self.data
                .join("users")
                .join(id.0.to_string())
                .join("sessions")
        }
    }

    /// An MCP server's program, which offers one tool, `echo`.
    const MCP: &str = "import json, sys\n\
        for line in sys.stdin:\n\
        \x20   request = json.loads(line)\n\
        \x20   if 'id' in request:\n\
        \x20       method = request['method']\n\
        \x20       result = {'protocolVersion': request['params']['protocolVersion'], \
        'capabilities': {'tools': {}}, 'serverInfo': {'name': 'echo', 'version': '1'}} \
        if method == 'initialize' else {'tools': [{'name': 'echo', 'inputSchema': \
        {'type': 'object'}}]} if method == 'tools/list' else {}\n\
        \x20       print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], \
        'result': result}), flush=True)\n";

    /// The catalog of an attended new session of `product` in a place of the kind
    /// `place`, blocking nothing, or why it was refused.
    pub(crate) async fn catalog(
        sessions: &Sessions,
        product: &str,
        place: PlaceKind,
    ) -> Result<skyhook_display::DraftCatalog, Refusal> {
        let draft = skyhook_display::Draft {
            product: product.parse().unwrap(),
            place,
            attendance: Attended,
            blocked: ModeCapabilities::empty(),
        };
        bounded(sessions.catalog(draft)).await
    }

    /// The model and mode `viewer`'s root runs in, as its outline says.
    pub(crate) async fn root_runs(viewer: &Viewer) -> (ModelRef, ModeName) {
        let outlined = bounded(viewer.call(skyhook_display::Outline))
            .await
            .unwrap();
        let mut agents = outlined.agents.agents.into_iter();
        let root = agents
            .find(|agent| agent.agent == viewer.facts().root)
            .unwrap();
        (root.outline.model, root.outline.mode.unwrap())
    }

    /// A new session in `place`, of the chat product in the scratch place and else of the
    /// plain product, begun, on `model` where one is named, or why it was refused.
    pub(crate) async fn open(
        sessions: &Sessions,
        place: Place,
        model: Option<&str>,
    ) -> Result<Viewer, Refusal> {
        let product = match place.kind() {
            PlaceKind::Scratch => "skyhook-chat",
            PlaceKind::Machine | PlaceKind::Own => "skyhook",
        };
        let mut drafted = catalog(sessions, product, place.kind()).await?;
        if let Some(model) = model {
            drafted.model = model.parse().unwrap();
        }
        let viewer = bounded(sessions.open(opening(&drafted, place))).await?;
        bounded(viewer.call(Begin { model: None })).await.unwrap();
        Ok(viewer)
    }

    /// The opening of an attended new session in `place` as `drafted` offers it, blocking
    /// nothing.
    pub(crate) fn opening(drafted: &skyhook_display::DraftCatalog, place: Place) -> Opening {
        Opening::New {
            product: drafted.catalog.profile.host.clone(),
            place,
            scope: None,
            model: drafted.model.clone(),
            mode: None,
            approvals: None,
            mcp: drafted.catalog.default_mcp(),
            attendance: Attended,
            blocked: ModeCapabilities::empty(),
        }
    }

    /// A new session of the chat product, begun, on `model` where one is named.
    pub(crate) async fn chat(sessions: &Sessions, model: Option<&str>) -> Viewer {
        open(sessions, Place::Scratch, model).await.unwrap()
    }

    /// `viewer`'s prompt `text`, with `attachments`, as it comes to its answer.
    pub(crate) fn prompt(
        viewer: &Viewer,
        text: &str,
        attachments: Vec<skyhook_media::Attachment>,
    ) -> tokio::task::JoinHandle<Result<String, Refusal>> {
        let (viewer, text) = (viewer.clone(), text.to_owned());
        tokio::spawn(async move {
            let prompt = Prompt {
                text,
                attachments,
                model: None,
                mode: None,
            };
            viewer.call(prompt).await
        })
    }

    /// A chat session answers its prompt, and its file tools work in its own scratch
    /// directory, beside its journal under its account's directory: a file written
    /// there, and one copied there from a skill the server holds, by the location the
    /// `skill` tool gives.
    #[tokio::test]
    async fn a_chat_session_answers_and_writes_in_its_scratch_directory() {
        let mut hosted = Hosted::start().await;
        let skills = hosted.data.join("skills");
        crate::skills::tests::placed(&skills, "kit", "---\ndescription: A kit\n---\nUse it.");
        std::fs::write(skills.join("kit/tool.bin"), [0, 1, 2]).unwrap();
        let alice = hosted.connect("alice").await;
        let viewer = chat(&alice, None).await;
        let answered = prompt(&viewer, "note it", Vec::new());
        hosted.model.asked().await;
        hosted.model.calls(&[("skill", json!({"name": "kit"}))]);
        let results = hosted.model.asked().await.results();
        let location = std::fs::canonicalize(skills.join("kit")).unwrap();
        let location = location.display().to_string();
        assert!(results[0].contains(&location), "{results:?}");
        let note = json!({"path": "notes/a.txt", "content": "noted"});
        let source =
            json!({"path": "tool.bin", "source": {"path": format!("{location}/tool.bin")}});
        hosted.model.calls(&[("write", note), ("write", source)]);
        let results = hosted.model.asked().await.results();
        assert!(
            results[1..].iter().all(|result| result.contains("bytes")),
            "{results:?}"
        );
        hosted.model.says("done");
        assert_eq!(bounded(answered).await.unwrap().unwrap(), "done");
        let session = viewer.facts().id.to_string();
        let directory = hosted.sessions("alice").await.join(session);
        assert!(directory.join("session.db").is_file());
        let scratch = directory.join("scratch");
        let written = std::fs::read_to_string(scratch.join("notes/a.txt"));
        assert_eq!(written.unwrap(), "noted");
        assert_eq!(std::fs::read(scratch.join("tool.bin")).unwrap(), [0, 1, 2]);
    }

    /// A session's agents are given the system's instruction text and then the
    /// account's, each under its own label.
    #[tokio::test]
    async fn a_sessions_agents_are_given_the_systems_instructions_then_the_accounts() {
        let mut hosted = Hosted::start().await;
        let alice = hosted.connect("alice").await;
        for (account, layer, rules) in [
            ("root", Layer::System, "shared rules"),
            ("alice", Layer::User, "own rules"),
        ] {
            let caller = caller(&hosted.app.accounts, account).await;
            let leave = caller.leave_in(layer).unwrap();
            let put = Change::Put(rules.to_owned());
            let changed = hosted.app.layers.change_instructions(leave, layer, put);
            changed.await.unwrap();
        }
        let viewer = chat(&alice, None).await;
        let answered = prompt(&viewer, "hello", Vec::new());
        let asked = hosted.model.asked().await;
        hosted.model.says("hello");
        bounded(answered).await.unwrap().unwrap();
        let system = &asked.body["messages"][0];
        assert_eq!(system["role"], "system");
        let given = system["content"].as_str().unwrap();
        let blocks = [
            "system AGENTS.md:\nshared rules",
            "user AGENTS.md:\nown rules",
        ];
        let [system_at, user_at] = blocks.map(|block| given.find(block));
        assert!(system_at.is_some() && system_at < user_at, "{given}");
    }

    /// A catalog the server sends tells of each model its context size and whether it
    /// takes images, and of where its requests go only where the account's own layer
    /// defines its provider: never at the system's providers' addresses.
    #[tokio::test]
    async fn a_catalog_discloses_only_the_accounts_own_providers_backends() {
        let hosted = Hosted::start().await;
        let own = provider("compatible", "http://127.0.0.1:1/own");
        hosted
            .put("alice", Layer::User, "providers", "mine", &own)
            .await;
        let alice = hosted.connect("alice").await;
        for offered in alice.offered() {
            let catalog = catalog(&alice, offered.profile.host.as_str(), offered.place).await;
            let catalog = catalog.unwrap();
            let model = |name: &str| &catalog.catalog.models[&name.parse::<ModelRef>().unwrap()];
            let (system, own) = (model("local/m"), model("mine/m"));
            for entry in [system, own] {
                assert_eq!(entry.context.get(), 128_000);
                assert!(entry.images);
            }
            assert!(system.backend.is_none(), "{}", catalog.catalog.profile.host);
            let backend = own.backend.as_ref().unwrap();
            assert_eq!(backend.root, "http://127.0.0.1:1/own");
        }
    }

    /// A product is offered only in the kinds of place it may be rooted in: one that needs
    /// a workspace on machines, and one that needs none, the chat product among them, in
    /// the scratch place alone.
    #[tokio::test]
    async fn a_product_is_offered_only_where_it_may_be_rooted() {
        let hosted = Hosted::start().await;
        let alice = hosted.connect("alice").await;
        let offered = alice.offered();
        let offered = offered.iter();
        let offered = offered.map(|offered| (offered.profile.host.as_str(), offered.place));
        let expected = [
            ("skyhook", PlaceKind::Machine),
            ("tools", PlaceKind::Machine),
            ("skyhook-chat", PlaceKind::Scratch),
        ];
        assert_eq!(Vec::from_iter(offered), expected);
    }

    /// A product the account's configuration does not launch is offered still, where it
    /// would be: its catalog is refused with why, and a client reading its sessions must
    /// still speak the number they are of.
    #[tokio::test]
    async fn a_product_that_cannot_launch_is_refused_its_catalog() {
        let hosted = Hosted::start().await;
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let local = entry("providers", "local");
        let changed =
            hosted
                .app
                .configs
                .change(root, Layer::System, Named::Config, local, Change::Delete);
        changed.await.unwrap();
        let web = hosted.connect("alice").await;
        let expected = [
            ("skyhook", PlaceKind::Machine),
            ("tools", PlaceKind::Machine),
            ("skyhook-chat", PlaceKind::Scratch),
        ];
        let products = hosted.app.configs.products();
        let alice = caller(&hosted.app.accounts, "alice").await;
        let local = hosted.app.connect(alice).await.unwrap().sessions;
        for (host, place) in expected {
            let refused = catalog(&web, host, place).await.err();
            assert!(
                matches!(refused, Some(Refusal::Said(_))),
                "{host}: {refused:?}"
            );
            let host = host.parse().unwrap();
            let schema = products.get(&host).unwrap().schema();
            let speaks = schema.versions(host.clone());
            assert_eq!(local.versions(&host), Some(speaks), "{host}");
        }
    }

    /// A display connection whose account is deleted after it is served ends, once the
    /// sessions it views are closed, each viewer told the account was deleted; one that
    /// reaches the server after the deletion is refused, holds nothing of the account,
    /// and makes nothing of its directory again.
    #[tokio::test]
    async fn a_connection_either_ends_with_its_accounts_deletion_or_is_refused() {
        use skyhook_display::{Closure, Missed};
        let hosted = Hosted::start().await;
        let app = &hosted.app;
        crate::account::tests::account(&app.accounts, "bob", crate::account::Role::User).await;
        let bob = caller(&app.accounts, "bob").await;
        let directory = hosted.sessions("bob").await;
        let served = app.connect(bob.clone()).await.unwrap();
        assert!(directory.is_dir());
        let viewer = chat(&Sessions::Local(served.sessions.clone()), None).await;
        let session = viewer.facts().id;
        let mut updates = bounded(viewer.observe()).await.unwrap().updates;
        let (departed, sessions) = (served.departure.ended(), directory.clone());
        let open_when_cut = tokio::spawn(async move {
            departed.await;
            SessionStore::is_open(&sessions, session).await.unwrap()
        });
        let root = caller(&app.accounts, "root").await.admin().unwrap();
        let name = crate::account::tests::name("bob");
        app.delete_account(root, name).await.unwrap();
        assert!(!bounded(open_when_cut).await.unwrap());
        let ended = ended(&mut updates).await;
        assert_eq!(ended, Missed::Closed(Closure::AccountDeleted));
        let refused = app.connect(bob.clone()).await.err().unwrap();
        assert_eq!(refused.to_string(), "Your sign-in has ended: sign in again");
        assert!(!app.held.lock().unwrap().contains_key(&bob.account.id));
        until(async || (!directory.parent().unwrap().exists()).then_some(())).await;
    }

    /// A viewer on a display connection whose account is deleted is told so before the
    /// connection closes, though its client was reading nothing meanwhile and what the
    /// session sent before it was still waiting to cross.
    #[tokio::test]
    async fn a_deleted_accounts_viewer_is_told_the_account_was_deleted() {
        use skyhook_display::{Closure, Missed, Note};
        let hosted = Hosted::start().await;
        let app = &hosted.app;
        crate::account::tests::account(&app.accounts, "bob", crate::account::Role::User).await;
        let bearer = hosted.bearer("bob").await;
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        let tcp = socket.connect(hosted.address).await.unwrap();
        let (reading, read) = watch::channel(true);
        let bob = hosted.display_on(tcp, &[bearer], read).await.unwrap();
        let viewer = chat(&bob, None).await;
        let mut updates = bounded(viewer.observe()).await.unwrap().updates;
        let local = app.connect(caller(&app.accounts, "bob").await).await;
        let local = Sessions::Local(local.unwrap().sessions);
        let session = viewer.facts().id;
        let noting = bounded(local.open(Opening::resume(session, Attended)))
            .await
            .unwrap();
        // More than the connection holds, sent while its client reads nothing.
        reading.send_replace(false);
        for _ in 0..16 {
            let agent = noting.facts().root.clone();
            let message = "x".repeat(512 * 1024);
            bounded(noting.call(Note { agent, message })).await.unwrap();
        }
        let root = [hosted.bearer("root").await];
        let path = "/api/v1/accounts/bob";
        let method = axum::http::Method::DELETE;
        let deleted = crate::http::tests::answered(app, method, path, &root, None).await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        reading.send_replace(true);
        let missed = ended(&mut updates).await;
        assert_eq!(missed, Missed::Closed(Closure::AccountDeleted));
    }

    /// An account's directory goes only once its deletion is committed: a deletion that
    /// fails before its commit ends nothing of the account and leaves it with its data,
    /// and the directory of one deleted by a server that stopped before removing it is
    /// removed by the next server to start, while every account standing keeps its own.
    #[tokio::test]
    async fn no_account_is_left_without_its_data_and_a_deleted_ones_goes() {
        let mut hosted = Hosted::start().await;
        let app = hosted.app.clone();
        let mut stores = Vec::new();
        for name in ["bob", "carol"] {
            let user = crate::account::Role::User;
            crate::account::tests::account(&app.accounts, name, user).await;
            let id = caller(&app.accounts, name).await.account.id;
            app.layers.make_sessions(id).unwrap();
            stores.push(hosted.sessions(name).await);
        }
        let bob = caller(&app.accounts, "bob").await;
        let served = app.connect(bob).await.unwrap();
        let root = caller(&app.accounts, "root").await.admin().unwrap();
        let name = crate::account::tests::name;
        let failing = "CREATE TEMP TRIGGER failing BEFORE DELETE ON account \
                       WHEN old.name = 'bob' BEGIN SELECT RAISE(ABORT, 'it fails'); END";
        let failing = move |db: &Db| db.batch(failing);
        app.layers.system.write(failing).await.unwrap();
        let deleted = app.delete_account(root, name("bob")).await;
        assert!(matches!(deleted, Err(Error::Db(_))));
        let departed = futures_util::FutureExt::now_or_never(served.departure.ended());
        assert!(departed.is_none());
        let carol = move |db: &Db| crate::account::delete(db, root, &name("carol"));
        app.layers.system.write(carol).await.unwrap();
        hosted.stop().await;
        app.accounts.sign_in("bob", password("bob")).await.unwrap();
        assert!(stores.iter().all(|store| store.is_dir()));

        let settings = crate::tests::settings(&hosted.data);
        let products = crate::config::tests::products();
        let _next = bounded(crate::Server::start(settings, |_| None, products))
            .await
            .unwrap();
        assert!(stores[0].is_dir());
        assert!(!stores[1].parent().unwrap().exists());
    }

    /// An account lists, opens and resumes only its own sessions: another account's,
    /// an admin's included, is refused exactly as one nobody has.
    #[tokio::test]
    async fn an_account_reaches_only_its_own_sessions() {
        let hosted = Hosted::start().await;
        let alice = hosted.connect("alice").await;
        let own = chat(&alice, None).await.facts().id;
        let listed = bounded(alice.call(List)).await.unwrap();
        assert_eq!(Vec::from_iter(listed.iter().map(|row| row.id)), [own]);
        let row = (listed[0].product.as_str(), &listed[0].site);
        assert_eq!(row, ("skyhook-chat", &skyhook_display::Site::Scratch));
        let root = hosted.connect("root").await;
        assert!(bounded(root.call(List)).await.unwrap().is_empty());
        for session in [own, SessionId::from_bytes([7; 16])] {
            let refused = bounded(root.open(Opening::resume(session, Attended))).await;
            let refused = refused.err().unwrap().to_string();
            assert_eq!(refused, format!("You have no session {session}"));
        }
    }

    /// A prompt with several images, larger together than any frame either end sends or
    /// the server reads, crosses the display connection whole and reaches the model.
    #[tokio::test]
    async fn a_prompt_with_several_large_images_crosses_whole() {
        let mut hosted = Hosted::start().await;
        let alice = hosted.connect("alice").await;
        let viewer = chat(&alice, None).await;
        let mut images = Vec::new();
        for seed in 0..3u32 {
            let noise = image::RgbImage::from_fn(400, 400, |x, y| {
                let value =
                    (x * 7919 + y * 104_729 + seed * 15_485_863).wrapping_mul(2_654_435_761);
                image::Rgb([value as u8, (value >> 8) as u8, (value >> 16) as u8])
            });
            let mut png = std::io::Cursor::new(Vec::new());
            noise.write_to(&mut png, image::ImageFormat::Png).unwrap();
            let image = skyhook_media::Image::decode(png.into_inner())
                .await
                .unwrap();
            images.push(skyhook_media::Attachment::Image { file: None, image });
        }
        let answered = prompt(&viewer, "look", images);
        let messages = hosted.model.asked().await.body["messages"].to_string();
        assert_eq!(messages.matches(r#""type":"image_url""#).count(), 3);
        hosted.model.says("seen");
        assert_eq!(bounded(answered).await.unwrap().unwrap(), "seen");
    }

    /// A signed-in display connection is told the server is stopping as it stops, though
    /// it views no session; one that views a session in the scratch place is told only
    /// once that session has closed.
    #[tokio::test]
    async fn a_signed_in_connection_is_told_the_server_is_stopping_once_its_sessions_closed() {
        let mut hosted = Hosted::start().await;
        let idle = hosted.connect("alice").await;
        let alice = caller(&hosted.app.accounts, "alice").await;
        let served = hosted.app.connect(alice).await.unwrap();
        let viewer = chat(&Sessions::Local(served.sessions.clone()), None).await;
        let (departed, session) = (served.departure.ended(), viewer.facts().id);
        let sessions = hosted.sessions("alice").await;
        let open_when_told = tokio::spawn(async move {
            let why = departed.await;
            (
                why,
                SessionStore::is_open(&sessions, session).await.unwrap(),
            )
        });
        hosted.stop().await;
        let stopping = Refusal::Closed(Closure::Stopping);
        let told = bounded(open_when_told).await.unwrap();
        assert_eq!(told, (stopping.clone(), false));
        assert_eq!(bounded(idle.call(List)).await.err(), Some(stopping));
    }

    /// A server starts on for an account by the account's `mcp_defaults` entry for it,
    /// else by its own `default`, else on, whichever layer or product defines it: one a
    /// product adds, in place of a shared one of its name or alone, as well.
    #[tokio::test]
    async fn a_server_starts_on_by_the_accounts_choice_then_its_own_default_then_on() {
        use skyhook_display::mcp::McpDefault;
        let data = tempfile::tempdir().unwrap();
        let server = server(data.path(), "http://skyhook.example", None).await;
        let root = caller(&server.accounts, "root").await.admin().unwrap();
        let alice = caller(&server.accounts, "alice").await;
        let put = async |leave, layer, named, row, body: &str| {
            let change = Change::Put(body.to_owned());
            let changed = server.configs.change(leave, layer, named, row, change);
            changed.await.unwrap();
        };
        let entry_of = |default: &str| format!("transport: stdio\nstart_command: [s]\n{default}");
        let (off, on) = (entry_of("default: false\n"), entry_of("default: true\n"));
        for (name, body) in [
            ("plain", entry_of("")),
            ("off", off.clone()),
            ("chosen", off.clone()),
            ("declined", on),
        ] {
            put(
                root,
                Layer::System,
                Named::Config,
                entry("mcp", name),
                &body,
            )
            .await;
        }
        let tools = || Named::Product("tools".parse().unwrap());
        for name in ["declined", "added"] {
            put(
                root,
                Layer::System,
                tools(),
                entry("mcp", name),
                &entry_of(""),
            )
            .await;
        }
        let own = alice.leave();
        put(own, Layer::User, Named::Config, entry("mcp", "own"), &off).await;
        let defaults = Row::Value {
            key: "mcp_defaults".parse().unwrap(),
        };
        let chosen = "{chosen: true, declined: false, added: false, gone: false}";
        put(own, Layer::User, Named::Config, defaults, chosen).await;
        let request = ExecutionRequest { resume: None };
        let product = "tools".parse().unwrap();
        let (host, _) = server
            .configure(&alice.account, &product, &request)
            .await
            .unwrap();
        let mcp = &host.config.mcp;
        let defaults = mcp
            .iter()
            .map(|(name, server)| (name.as_str(), server.default));
        let expected = [
            ("added", McpDefault::Off),
            ("chosen", McpDefault::On),
            ("declined", McpDefault::Off),
            ("off", McpDefault::Off),
            ("own", McpDefault::Off),
            ("plain", McpDefault::On),
        ];
        assert!(defaults.eq(expected), "{mcp:?}");
    }

    /// A session resumed keeps the MCP servers it was opened with: not one its opening
    /// left out, nor one its account has configured since.
    #[tokio::test]
    async fn a_resumed_session_keeps_the_servers_it_was_opened_with() {
        use super::machine::tests::{on, workspace};
        use skyhook_display::Shutdown;
        let hosted = Hosted::start().await;
        let entry = json!({"transport": "stdio", "start_command": ["python3", "-c", MCP]});
        let entry = entry.to_string();
        for name in ["first", "second"] {
            hosted.put("alice", Layer::User, "mcp", name, &entry).await;
        }
        let daemon = system(&hosted, "peer", &["alice"]).await;
        let alice = hosted.connect("alice").await;
        let directory = tempfile::tempdir().unwrap();
        let place = on(daemon.id, &workspace(directory.path()));
        let drafted = catalog(&alice, "skyhook", PlaceKind::Machine)
            .await
            .unwrap();
        let mut opening = opening(&drafted, place);
        if let Opening::New { mcp, .. } = &mut opening {
            *mcp = ["second".to_owned()].into();
        }
        let viewer = bounded(alice.open(opening)).await.unwrap();
        bounded(viewer.call(Shutdown)).await.unwrap();
        hosted
            .put("alice", Layer::User, "mcp", "third", &entry)
            .await;
        let session = Opening::resume(viewer.facts().id, Attended);
        let resumed = bounded(alice.open(session)).await.unwrap();
        let mcp = bounded(resumed.observe()).await.unwrap().snapshot.mcp;
        assert_eq!(Vec::from_iter(mcp.keys()), ["second"]);
    }

    /// A signed-in front end is refused both steps of the browser sign-in, whose return
    /// it can never catch, before anything is read of the provider it names.
    #[tokio::test]
    async fn a_signed_in_front_end_is_refused_the_browser_sign_in() {
        let hosted = Hosted::start().await;
        let alice = hosted.connect("alice").await;
        let provider: skyhook_display::provider::model::ProviderName = "nowhere".parse().unwrap();
        let returned = skyhook_display::provider::login::Returned {
            code: "granted".to_owned(),
            state: "state".to_owned(),
        };
        let steps = [
            Chore::Authorize {
                provider: provider.clone(),
            },
            Chore::Returned { provider, returned },
        ];
        for step in steps {
            let refused = bounded(alice.call(step)).await.err().unwrap();
            let expected = "Sign `nowhere` in here with a device code: a browser sign-in can \
                            only be started from a tethered CLI";
            assert_eq!(refused.to_string(), expected);
        }
    }
}
