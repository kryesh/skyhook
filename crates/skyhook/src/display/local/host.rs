//! Where the sessions performed in this process are launched from: the host that keeps
//! them, and the one a front end is when it opens one product's sessions itself.
use super::Aside;
use crate::agent::SessionHandle;
use crate::launch::Hosting;
use crate::launch::startup::Startup;
use crate::session::{Schema, SessionStore};
use futures_util::stream::BoxStream;
use skyhook_display::accounts::{AccountRecord, AccountsPush};
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::config::effective::{Configuration, ConfigurationPush};
use skyhook_display::config::row::Named;
use skyhook_display::config::skill::TheirSkills;
use skyhook_display::identity::{HostName, SessionId};
use skyhook_display::product::Presentation;
use skyhook_display::session::{FirstPrompt, SessionSummary};
use skyhook_display::{
    Account, Accounted, DraftPlace, ForgetWorkspace, Held, HostDelta, Hosts, ListPage, ListQuery,
    Missed, Place, PlaceKind, PreferencesFor, RecentPush, Refusal, RowChange, SaveWorkspace,
    SavedWorkspace, Selection, SessionRow, Site, WorkspacePush,
};
use std::path::Path;
use std::sync::Arc;
use std::{future::Future, pin::Pin};
use tokio::sync::broadcast;

pub type Following<T, Change = T> = (T, BoxStream<'static, Result<Change, Missed>>);
pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, Refusal>> + Send + 'a>>;

pub struct Kept {
    pub session: SessionId,
    pub product: HostName,
    pub schema: Schema,
    pub site: Site,
}

/// What changed of the rows a host keeps, in the order they changed, as one change of
/// its record made them.
pub type RowChanges = Arc<[RowChange]>;

/// How a front end's list presents a session's row, none for a session it does not list.
pub type Presents = Box<dyn Fn(&SessionRow) -> Option<Presentation> + Send + Sync>;

/// What a subscription to the list of the sessions a host keeps is answered first, and
/// told after, by a host that tells what changes of its rows.
pub struct Listing {
    pub page: ListPage,
    /// Each change of the rows from the page on, none of those the page holds.
    pub rows: RowStream,
}

/// An account's row changes and the scope of the connection following them.
pub struct RowStream {
    pub changes: broadcast::Receiver<RowChanges>,
    /// Which of the changed rows the front end lists.
    pub presents: Presents,
}

/// What a subscription to the accounts a front end may see is answered first, and pushed
/// after, by a host that keeps accounts.
pub struct AccountsListing {
    pub accounts: Vec<AccountRecord>,
    /// What changes of them from then on, in order, until it ends with what it missed.
    pub pushes: BoxStream<'static, Result<AccountsPush, Missed>>,
}

/// What a subscription to the configuration of a document the front end's account runs
/// its sessions with is answered first, and pushed after, by a host that keeps accounts.
pub struct ConfigurationListing {
    pub configuration: Configuration,
    /// What changes of it from then on, in order, until it ends with what it missed.
    pub pushes: BoxStream<'static, Result<ConfigurationPush, Missed>>,
}

/// What a host tells of the hosts its front end lists, as one change of its record made
/// it.
#[derive(Clone, Debug)]
pub enum HostsTold {
    /// The rows that changed, as the front end lists them, in the order they did.
    Changed(Arc<[HostDelta]>),
    /// What the front end may list changed as a whole: it reads them afresh.
    Afresh,
}

/// What a subscription to the hosts a front end lists is answered first, and told after.
pub struct HostsListing {
    pub hosts: Hosts,
    /// Each change of them from `hosts` on, none of those `hosts` holds.
    pub told: broadcast::Receiver<HostsTold>,
}

/// Saved directories in peer and path order, and every change after them.
pub type WorkspaceListing = (Vec<SavedWorkspace>, broadcast::Receiver<WorkspacePush>);

/// How a host lets its front end resume one of the sessions it keeps for it.
pub enum Resumed<'a> {
    /// Joined where it is open here; else opened afresh as `product`'s in a place of the
    /// kind `place`, on a launch of the session prepared from `launch`, which runs only
    /// then.
    Reopened {
        product: HostName,
        place: PlaceKind,
        /// The resolved place, absent when opening for history alone.
        rooted: Option<Place>,
        launch: HostFuture<'a, (Startup, Hosting)>,
    },
    /// Joined where it is open here, but never opened afresh from this front end, for
    /// the refusal's reason: its root is not the front end's to serve.
    Joined(Refusal),
}

/// The host of the sessions a front end opens: it starts each as it opens, which the
/// sessions launch for that opening ([`Startup::new_session`]), and says which sessions it
/// keeps for that front end.
pub trait Host: Send + Sync + 'static {
    /// What a new session of `product` in `place` is launched from, and what hosts it,
    /// reading what it needs of a machine first through `aside`.
    fn launch<'a>(
        &'a self,
        product: &'a HostName,
        place: &'a Place,
        aside: Aside<'a>,
    ) -> HostFuture<'a, (Startup, Hosting)>;

    /// What a new session of `product` in `place` would be launched from now, which its
    /// draft's catalog is of: what [`launch`](Self::launch) starts it from, reading through
    /// `aside` as it does, before there is a session, and reaching nothing that would host
    /// it.
    fn startup<'a>(
        &'a self,
        product: &'a HostName,
        place: &'a DraftPlace,
        aside: Aside<'a>,
    ) -> HostFuture<'a, Startup>;

    /// How the front end resumes `session`, which every resume of it asks first, whether
    /// the session is open here or not, a launch reading through `aside` as
    /// [`launch`](Self::launch) does. A session the host keeps none of for its front end
    /// is refused as one it has never heard of.
    fn resume<'a>(&'a self, session: SessionId, aside: Aside<'a>) -> HostFuture<'a, Resumed<'a>>;

    /// Keep `session`, which a launch of `product` just created in `place`, whose
    /// workspace on a machine is the one the machine resolved. A refusal shuts the
    /// session down and removes it, journal and files.
    fn created<'a>(
        &'a self,
        session: SessionId,
        product: &'a HostName,
        place: &'a Place,
    ) -> HostFuture<'a, ()>;

    /// Every session the host keeps for its front end, or only `one` where it names one:
    /// the same question asked of one, so that a lookup never admits what the listing
    /// leaves out.
    fn kept(&self, one: Option<SessionId>) -> HostFuture<'_, Vec<Kept>>;

    /// The page `query` asks for of the sessions it keeps for its front end, read from its
    /// index of their rows where it keeps one: a host that keeps none has each row read
    /// from what it keeps of the session.
    fn page(&self, _query: &ListQuery) -> Option<HostFuture<'_, ListPage>> {
        None
    }

    /// A subscription to the page `query` asks for, from a host that tells what changes
    /// of the rows it keeps: the page, and every change after it. A host that tells none
    /// answers none, and a subscription to it is its page alone.
    fn subscribe_list(&self, _query: &ListQuery) -> Option<HostFuture<'_, Listing>> {
        None
    }

    /// Live activity across the front end's listing, with no initial page.
    fn subscribe_activity(&self) -> HostFuture<'_, RowStream> {
        Box::pin(async { Err(Refusal::NoAccount) })
    }

    /// A subscription to the accounts the front end may see, where the host keeps any.
    fn subscribe_accounts(&self) -> HostFuture<'_, AccountsListing> {
        Box::pin(async { Err(Refusal::NoAccount) })
    }

    /// A subscription to the configuration of `document` the front end's account runs its
    /// sessions with, where the host keeps accounts, with every other account's skills
    /// where `theirs` shows them and the account reads them.
    fn subscribe_configuration(
        &self,
        _document: Named,
        _theirs: TheirSkills,
    ) -> HostFuture<'_, ConfigurationListing> {
        Box::pin(async { Err(Refusal::NoAccount) })
    }

    /// Told each time a document of what the front end's new sessions launch from changed,
    /// from now on, by a host whose configuration changes while it serves: one that lags
    /// may have missed any number. A host whose configuration never changes tells none.
    fn reconfigured(&self) -> Option<broadcast::Receiver<Named>> {
        None
    }

    /// The directory the host keeps its front end's sessions in, each in a directory of
    /// its own.
    fn sessions(&self) -> &Path;

    /// A subscription to the hosts the front end lists, from a host that links to any:
    /// every row, and every change after them. One that links to none answers none, and
    /// a subscription to it holds no host.
    fn subscribe_hosts(&self) -> Option<HostFuture<'_, HostsListing>> {
        None
    }

    /// The signed-in account's saved directories and changes from that snapshot on.
    fn subscribe_saved_workspaces(&self) -> HostFuture<'_, WorkspaceListing> {
        Box::pin(async { Err(Refusal::NoAccount) })
    }

    fn save_workspace(&self, _save: SaveWorkspace) -> HostFuture<'_, SavedWorkspace> {
        Box::pin(async { Err(Refusal::NoAccount) })
    }

    fn forget_workspace(&self, _forget: ForgetWorkspace) -> HostFuture<'_, ()> {
        Box::pin(async { Err(Refusal::NoAccount) })
    }

    /// The root a new session of the front end's in `place` would have, refused as its
    /// launch there would be, reaching nothing until it is connected. A host that reaches
    /// no root of another process has none.
    fn workspace_root<'a>(
        &'a self,
        place: &'a Place,
    ) -> HostFuture<'a, Arc<dyn crate::remote::RootConnector>> {
        let refused = match place {
            Place::Machine { machine, .. } => Refusal::NoMachine(*machine),
            Place::Own | Place::Scratch => Refusal::NoTerminal,
        };
        Box::pin(async move { Err(refused) })
    }

    /// Whether the front end may still act: every call it makes asks first.
    fn admit(&self) -> HostFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn subscribe_selection(
        &self,
        _request: PreferencesFor,
    ) -> HostFuture<'_, Following<Option<Selection>>> {
        Box::pin(async { Err(Refusal::NoAccount) })
    }

    fn subscribe_recent(&self) -> HostFuture<'_, Following<Vec<ModelChoice>, RecentPush>> {
        Box::pin(async { Err(Refusal::NoAccount) })
    }

    fn sidebar(&self) -> HostFuture<'_, bool> {
        Box::pin(async { Err(Refusal::NoAccount) })
    }

    fn set_sidebar(&self, _shown: bool) -> HostFuture<'_, ()> {
        Box::pin(async { Err(Refusal::NoAccount) })
    }

    /// Perform `chore` for the front end's account, where the host keeps it, reading what
    /// it needs of a machine through `aside`.
    fn account<'a>(&'a self, _chore: Account, _aside: Aside<'a>) -> HostFuture<'a, Accounted> {
        Box::pin(async { Err(Refusal::NoAccount) })
    }

    /// `session`, which `product` created and was opened in `place`, is no longer open
    /// here, or its opening was given up: told before it can be opened here again.
    fn closed(&self, _session: SessionId, _product: &HostName, _place: PlaceKind) {}

    /// `session` is listed as `summary` shows it, held as `held` says: as it was opened
    /// here and as what it shows beside its counters changed while it is open here, held
    /// here, and last as it closed, held by nobody here. Its row is the host's to make
    /// from what it keeps of it then ([`Kept::row`]), as a listing makes it.
    fn listed(&self, _session: SessionId, _summary: SessionSummary, _held: Held) {}

    /// `session`'s first prompt opens with `prompt`, which a search finds it by: told as
    /// it is opened here, if it was asked one, and as it is first asked one while open
    /// here, never with its rows, which do not show it.
    fn prompted(&self, _session: SessionId, _prompt: FirstPrompt) {}
}

impl Kept {
    /// Its row, showing `summary` and held as `held` says: what a listing reads, and
    /// what a host makes of what it is told.
    pub(super) fn row(&self, summary: SessionSummary, held: Held) -> SessionRow {
        SessionRow {
            id: self.session,
            product: self.product.clone(),
            site: self.site.clone(),
            summary,
            held,
        }
    }
}

/// `place`, where `session` was just created, as its root settled it: a machine's
/// workspace as the machine resolved it.
pub(super) async fn rooted(session: &SessionHandle, place: Place) -> Result<Place, Refusal> {
    Ok(match place {
        Place::Machine { machine, .. } => Place::Machine {
            machine,
            workspace: session.workspace().await?,
        },
        place @ (Place::Own | Place::Scratch) => place,
    })
}

/// The host a front end is when it opens its own product's sessions in its own place, on
/// what its hosting supplies.
pub(super) struct Own {
    pub(super) startup: Startup,
    pub(super) hosting: Hosting,
}

impl Own {
    fn host(&self) -> &HostName {
        &self.startup.host.product.profile.host
    }

    /// What it keeps of `session`, one of its own product's in its own place.
    pub(super) fn record(&self, session: SessionId) -> Kept {
        let configured = &self.startup.host.product;
        Kept {
            session,
            product: configured.profile.host.clone(),
            schema: configured.schema,
            site: Site::Own,
        }
    }

    pub(super) fn started(&self) -> (Startup, Hosting) {
        (self.startup.clone(), self.hosting.clone())
    }

    /// Refuse what is not its own product in its own place.
    fn owns(&self, product: &HostName, place: PlaceKind) -> Result<(), Refusal> {
        match (product == self.host(), place) {
            (true, PlaceKind::Own) => Ok(()),
            _ => Err(Refusal::OwnOnly {
                own: self.host().clone(),
                product: product.clone(),
                place,
            }),
        }
    }
}

impl Host for Own {
    fn launch<'a>(
        &'a self,
        product: &'a HostName,
        place: &'a Place,
        _: Aside<'a>,
    ) -> HostFuture<'a, (Startup, Hosting)> {
        let started = self.owns(product, place.kind()).map(|()| self.started());
        Box::pin(std::future::ready(started))
    }

    fn startup<'a>(
        &'a self,
        product: &'a HostName,
        place: &'a DraftPlace,
        _: Aside<'a>,
    ) -> HostFuture<'a, Startup> {
        let startup = self
            .owns(product, place.kind())
            .map(|()| self.startup.clone());
        Box::pin(std::future::ready(startup))
    }

    fn resume<'a>(&'a self, _: SessionId, _: Aside<'a>) -> HostFuture<'a, Resumed<'a>> {
        Box::pin(async move {
            Ok(Resumed::Reopened {
                product: self.host().clone(),
                place: PlaceKind::Own,
                rooted: Some(Place::Own),
                launch: Box::pin(async move { Ok(self.started()) }),
            })
        })
    }

    fn created<'a>(&'a self, _: SessionId, _: &'a HostName, _: &'a Place) -> HostFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn kept(&self, one: Option<SessionId>) -> HostFuture<'_, Vec<Kept>> {
        Box::pin(async move {
            let sessions = self.sessions();
            let ids = match one {
                None => SessionStore::ids(sessions).await,
                Some(one) => tokio::fs::try_exists(sessions.join(one.to_string()))
                    .await
                    .map(|kept| Vec::from_iter(kept.then_some(one))),
            };
            let ids =
                ids.map_err(|error| Refusal::from(crate::session::SessionError::from(error)))?;
            Ok(ids
                .into_iter()
                .map(|session| self.record(session))
                .collect())
        })
    }

    fn sessions(&self) -> &Path {
        &self.startup.host.product.sessions
    }
}
