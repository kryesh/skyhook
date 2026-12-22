//! The interface performed in this process: the sessions a host launches, each in the
//! place it was opened in, and the viewers of those open here.
mod aside;
mod host;
mod open;
mod output;
mod subscription;
mod updates;

pub use super::ops::files::FilesSubscription;
pub use super::ops::pages::PageSubscription;
pub use aside::{Aside, ForLaunch, reopening};
pub use host::{
    AccountsListing, ConfigurationListing, Following, Host, HostFuture, HostsListing, HostsTold,
    Kept, Listing, Presents, Resumed, RowChanges, RowStream, WorkspaceListing,
};
pub use open::{Deleting, OpenSessions};
pub use output::OutputSubscription;
pub use subscription::{DraftSubscription, HostsSubscription, ListSubscription};
pub use updates::Updates;

use super::ops::pages::Pages;
use super::ops::prompts::Broker;
use crate::agent::SessionHandle;
use crate::launch::startup::Startup;
use crate::launch::{Hosting, Launch, OpenedSession, Start};
use crate::product::{Hosted, SessionExtension};
use crate::remote::{RemoteError, Sessionless};
use crate::session::SessionStore;
use host::Own;
use indexmap::IndexMap;
use open::{Claim, Entered};
use skyhook_display::identity::{HostName, SessionId};
use skyhook_display::product::form::ScopeReply;
use skyhook_display::{
    Attendance, Closure, Entry, FirstMessage, Found, Held, Offered, Opening, Perform, Place,
    PlaceKind, Refusal, Selection, ViewerFacts,
};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{Notify, OnceCell, watch};
use tokio_util::sync::CancellationToken;

/// How long what a front end asks of a root on a [sessionless](Sessions::sessionless)
/// connection may take before it is given up.
pub(crate) const SESSIONLESS: std::time::Duration = std::time::Duration::from_secs(30);

/// Ask a deleted session's root to discard its script snapshots if reachable now.
pub async fn forget_snapshots(root: &dyn crate::remote::RootConnector, session: SessionId) {
    let cleanup = async {
        if let Ok(connection) = Sessionless::open(root).await {
            connection.forget_snapshots(session).await;
        }
    };
    let _ = tokio::time::timeout(SESSIONLESS, cleanup).await;
}

/// The directory a host's root actually serves, without opening a session or
/// running an operation there. Like directory completion, give up after the
/// sessionless timeout. Only the remote root can interpret the path it was given.
pub async fn resolve_workspace(
    root: &dyn crate::remote::RootConnector,
) -> Option<skyhook_base::path::TargetPath> {
    let connection = tokio::time::timeout(SESSIONLESS, Sessionless::open(root))
        .await
        .ok()?
        .ok()?;
    Some(connection.facts().authorization_root.clone())
}

/// What a front end opens a host's sessions from. Clones share the host and what it
/// offers.
#[derive(Clone)]
pub struct Sessions(pub(super) Arc<Local>);

type Selections = Arc<std::sync::OnceLock<Box<dyn Fn(&HostName, &Place, Selection) + Send + Sync>>>;

pub(super) struct Local {
    selections: Selections,
    host: Arc<dyn Host>,
    /// The products whose sessions these are, each with the kind of place a new session
    /// of it is opened in, whether its configuration launches it or not: what is kept of
    /// them is read without launching anything.
    products: IndexMap<HostName, (Arc<dyn Hosted>, PlaceKind)>,
    pub(super) open: OpenSessions,
}

/// A new session admitted for creation on its host.
struct Creation {
    launch: Launch,
    hosting: Hosting,
    product: HostName,
    place: Place,
    scope: Option<ScopeReply>,
    message: Option<FirstMessage>,
}

pub(super) struct Open {
    host: Arc<dyn Host>,
    rooted: Option<Place>,
    selections: Selections,
    pub(super) sessions: PathBuf,
    pub(super) session: SessionHandle,
    /// The schema its journal is read back with once it closed.
    schema: crate::session::Schema,
    pub(super) extension: Arc<dyn SessionExtension>,
    facts: ViewerFacts,
    pub(super) setup: Setup,
    /// What the session asks its viewers: none where it asks nobody, or its host
    /// answers it elsewhere.
    pub(super) asked: Option<Broker>,
    pub(super) pages: Pages,
    pub(super) followed: super::ops::files::Followed,
    /// Why it closed, once its owner committed it to closing: each viewer's stream of
    /// it ends, and each later call of a viewer is refused with this.
    pub(super) ending: watch::Receiver<Option<Closure>>,
    woken: Notify,
}

/// How an open session is set up before its first input, which its product is told.
pub(super) enum Setup {
    /// A new one's, with its scope form's answers where its opening sent them: once
    /// however many begin it, which `begun` is set for.
    New {
        scope: Option<ScopeReply>,
        begun: OnceCell<()>,
    },
    /// A reopened one's, which it is set up for as it next runs.
    Reopened,
}

/// One viewer of one open session. Clones are the same viewer.
#[derive(Clone)]
pub struct Viewer(Arc<Seat>);

/// What is one viewer's own, which it gives up as its last clone goes.
struct Seat {
    owner: OpenSessions,
    open: Arc<Open>,
    entry: Entry,
    saves: super::ops::files::Saves,
    editor: std::sync::OnceLock<crate::agent::QueueEditor>,
}

impl Sessions {
    /// The sessions of `product` that `startup` opens in this process's own place, on
    /// what `hosting` supplies, each launched for its opening.
    pub fn own(product: Arc<dyn Hosted>, startup: Startup, hosting: Hosting) -> Self {
        let host = Arc::new(Own { startup, hosting });
        Self::hosted(
            host,
            vec![(product, PlaceKind::Own)],
            OpenSessions::default(),
        )
    }

    /// The sessions `host` launches of `products`, each opened in the kind of place it is
    /// paired with, joining those `open` holds.
    pub fn hosted(
        host: Arc<dyn Host>,
        products: Vec<(Arc<dyn Hosted>, PlaceKind)>,
        open: OpenSessions,
    ) -> Self {
        let products = products.into_iter();
        let products = products.map(|(held, place)| (held.profile().host, (held, place)));
        Self(Arc::new(Local {
            host,
            selections: Default::default(),
            products: products.collect(),
            open,
        }))
    }

    /// Tell the serving host when an attended session accepts a selection, including
    /// from a joining viewer. Register once; this runs before the reply and must not block.
    pub fn on_selection(
        &self,
        accepted: impl Fn(&HostName, &Place, Selection) + Send + Sync + 'static,
    ) {
        assert!(self.0.selections.set(Box::new(accepted)).is_ok());
    }

    /// Each product whose sessions these are, in the kind of place it is opened in.
    pub fn offered(&self) -> Vec<Offered> {
        let products = self.0.products.values();
        let offered = products.map(|(held, place)| Offered {
            profile: held.profile(),
            place: *place,
        });
        offered.collect()
    }

    pub async fn call<O: Perform<Self>>(&self, op: O) -> Result<O::Reply, Refusal> {
        op.perform(self).await
    }

    pub(super) async fn admit(&self) -> Result<(), Refusal> {
        self.0.host.admit().await
    }

    /// Refuse a new session of `product` in a place of `kind`, its catalog or its
    /// preferences unless these sessions offer it there.
    pub(super) fn offers(&self, product: &HostName, kind: PlaceKind) -> Result<(), Refusal> {
        match self.0.products.get(product) {
            Some((_, place)) if *place == kind => Ok(()),
            _ => Err(Refusal::NotOffered {
                product: product.clone(),
                place: kind,
            }),
        }
    }

    pub(super) fn product(&self, product: &HostName) -> Result<&dyn Hosted, Refusal> {
        let held = self.0.products.get(product);
        held.map(|(held, _)| &**held)
            .ok_or_else(|| Refusal::NoProduct(product.clone()))
    }

    pub(super) async fn kept(&self, session: SessionId) -> Result<Kept, Refusal> {
        let kept = self.0.host.kept(Some(session)).await?;
        kept.into_iter().next().ok_or(Refusal::NotKept(session))
    }

    /// Create or resume a session. A resume is admitted by the host before anything
    /// else, whether the session is open here or not, and again after any wait.
    /// Resuming one already open here then joins it, as another viewer of the same
    /// session, which launches nothing and leaves it running as it was opened; one being
    /// opened or closed is waited for. A session is created only as these sessions offer
    /// it, and opened afresh only as the host's answer to its resume says,
    /// as the opening that opens it says whether anyone attends it.
    pub async fn open(&self, opening: Opening) -> Result<Viewer, Refusal> {
        let creation = match opening {
            Opening::Resume {
                session,
                attendance,
            } => return self.resume(session, attendance).await,
            Opening::New {
                product,
                place,
                scope,
                choice,
                mode,
                approvals,
                mcp,
                attendance,
                blocked,
                message,
            } => {
                self.offers(&product, place.kind())?;
                let opening = ForLaunch {
                    product: &product,
                    place: &place,
                };
                let (startup, hosting) = self.0.host.launch(opening).await?;
                let launch = startup.new_session(attendance, &blocked)?;
                let launch = launch.selecting(&choice, mode.as_ref(), approvals, mcp)?;
                Creation {
                    launch,
                    hosting,
                    product,
                    place,
                    scope,
                    message,
                }
            }
        };
        // A creation is the owner's: whatever becomes of the caller, what it made is
        // kept and published, or removed. Until its session is made it is not yet one,
        // and waits on its root only while the caller does.
        let gone = CancellationToken::new();
        let _waiting = gone.clone().drop_guard();
        let creating = self.clone().create(creation, gone);
        let created = self.0.open.owned(creating).await?;
        Ok(created.expect("a creation publishes to the caller it serves"))
    }

    /// The first message, if any, commits with the session's first record. The
    /// product then sets it up before the host keeps it. Only once kept may the
    /// first turn begin, and what goes wrong then is that turn's to fail.
    async fn create(
        self,
        new: Creation,
        gone: CancellationToken,
    ) -> Result<Option<Viewer>, Refusal> {
        let kind = new.place.kind();
        // Claimed before anything of it exists: once it can be found kept, it is held.
        let mut claim = self.0.open.claim_new()?;
        let start = Start::New {
            id: claim.id(),
            scope: new.scope.as_ref(),
            message: new.message,
        };
        let mut opened = tokio::select! {
            biased;
            () = gone.cancelled() => return Ok(None),
            opened = new.launch.open(&new.hosting, start) => opened?,
        };
        let first = opened.first.take();
        let setup = Setup::New {
            scope: new.scope,
            begun: OnceCell::new(),
        };
        let mut open = self.instance(&claim, &new.launch, kind, opened, setup);
        claim.hosted(&self.0.host, &new.product, kind);
        if gone.is_cancelled() {
            discard(open).await;
            return Ok(None);
        }
        let keep = async {
            let prepare = async {
                let rooted = host::rooted(&open.session, new.place).await?;
                if first.is_some() {
                    open.begin().await?;
                }
                Ok::<_, Refusal>(rooted)
            };
            let rooted = tokio::select! {
                biased;
                closure = claim.ended() => return Err(Refusal::Closed(closure)),
                rooted = prepare => rooted?,
            };
            let host = self.host();
            host.created(claim.id(), &new.product, &rooted).await?;
            open.rooted = Some(rooted);
            Ok(())
        };
        let Some(kept) = claim.keep(keep).await else {
            let _ = open::shut(&open.session).await;
            return Err(Refusal::Closed(Closure::Deleted));
        };
        if let Err(refused) = kept {
            discard(open).await;
            return Err(refused);
        }
        let open = Arc::new(open);
        if let Some(first) = first {
            open.accepted(Selection {
                choice: new.launch.choice.choice().clone(),
                mode: new.launch.mode,
            });
            first.begin().await;
        }
        claim.publish(open, !gone.is_cancelled()).await
    }

    async fn resume(&self, id: SessionId, attendance: Attendance) -> Result<Viewer, Refusal> {
        let local = &*self.0;
        loop {
            let resumed = local.host.resume(id, Aside(self)).await?;
            let mut claim = match local.open.enter(id)? {
                Entered::Joined(viewer) => return Ok(viewer),
                Entered::Busy(moving) => {
                    open::moved(moving).await;
                    continue;
                }
                Entered::Claimed(claim) => claim,
            };
            let (product, place, rooted, launch) = match resumed {
                Resumed::Reopened {
                    product,
                    place,
                    rooted,
                    launch,
                } => (product, place, rooted, launch),
                Resumed::Joined(refusal) => return Err(refusal),
            };
            claim.hosted(&local.host, &product, place);
            let opened = async {
                let (startup, hosting) = launch.await?;
                let launch = startup.reopen(attendance, id).await?;
                let opened = launch.open(&hosting, Start::Resume(id)).await?;
                Ok::<_, Refusal>((launch, opened))
            };
            let (launch, opened) = tokio::select! {
                biased;
                closure = claim.ended() => return Err(Refusal::Closed(closure)),
                opened = opened => opened?,
            };
            let mut open = self.instance(&claim, &launch, place, opened, Setup::Reopened);
            open.rooted = rooted;
            let viewer = claim.publish(Arc::new(open), true).await?;
            return Ok(viewer.expect("a resume publishes to its opener"));
        }
    }

    /// The instance of what `claim` opened, which nobody views until it is published.
    fn instance(
        &self,
        claim: &Claim,
        launch: &Launch,
        place: PlaceKind,
        opened: OpenedSession,
        setup: Setup,
    ) -> Open {
        let OpenedSession {
            session,
            extension,
            approvals,
            asked,
            first: _,
        } = opened;
        let titles = extension.views().iter();
        let facts = ViewerFacts {
            id: session.id(),
            root: session.root_agent().clone(),
            read_only: session.read_only().map(ToString::to_string),
            catalog: Arc::new(super::catalog(launch, place, session.modes())),
            attendance: launch.attendance,
            blocked: launch.blocked.clone(),
            views: titles.map(|title| (*title).to_owned()).collect(),
        };
        let posts = session.store().posts();
        let asked = asked.map(|asked| Broker::attend(posts, asked, approvals));
        Open {
            host: self.0.host.clone(),
            selections: self.0.selections.clone(),
            rooted: None,
            sessions: launch.product.sessions.clone(),
            session,
            schema: launch.product.schema,
            extension,
            facts,
            setup,
            asked,
            pages: Pages::default(),
            followed: Default::default(),
            ending: claim.ending(),
            woken: Notify::new(),
        }
    }

    pub(super) fn host(&self) -> &dyn Host {
        &*self.0.host
    }

    /// A connection of its own to the root a new session of `product` in `place` would
    /// have, for an operation the front end asks there without a session: refused as that
    /// session's launch would be, and else connected, or why it was not. It reaches the
    /// root as the session would, without waiting for it, and ends once dropped.
    pub(super) async fn sessionless(
        &self,
        product: &HostName,
        place: &Place,
    ) -> Result<Result<Sessionless, RemoteError>, Refusal> {
        self.offers(product, place.kind())?;
        let root = self.0.host.workspace_root(place).await?;
        Ok(Sessionless::open(&*root).await)
    }

    /// The row of `kept`, as its product presents it, with the opening of its first
    /// prompt where `prompts` asks for it.
    pub(super) async fn row(&self, kept: Kept, prompts: bool) -> Option<Found> {
        let Kept {
            session: id,
            ref product,
            schema,
            ..
        } = kept;
        let root = self.0.host.sessions();
        let live = self.0.open.live(id);
        let held = async {
            if self.0.open.holds(id) {
                return Held::Here;
            }
            match SessionStore::is_open(root, id).await {
                Ok(true) => Held::Elsewhere,
                Ok(false) => Held::Free,
                Err(_) => Held::Unknown,
            }
        };
        // One open here is as its session holds it, which its journal tells only once it
        // stops.
        let summary = async {
            match &live {
                Some(session) => Ok(session
                    .store()
                    .read(|state| (state.summary(), if prompts { state.prompt() } else { None }))),
                None => SessionStore::discover(root, id, product, schema, prompts).await,
            }
        };
        let (read, held) = tokio::join!(summary, held);
        let (summary, prompt) = read.ok()?;
        let presentation = schema.presentation();
        let row = kept.row(summary, held);
        Some(Found {
            row,
            presentation,
            prompt,
        })
    }
}

/// Shut `open`, which nothing else holds, down and remove it from its sessions, its
/// journal and files with it: nothing would ever reach it again.
async fn discard(open: Open) {
    let _ = open::shut(&open.session).await;
    let directory = open.sessions.join(open.facts.id.to_string());
    drop(open);
    let _ = tokio::fs::remove_dir_all(directory).await;
}

impl Open {
    fn accepted(&self, selection: Selection) {
        if self.facts.attendance == Attendance::Attended
            && let Some(accepted) = self.selections.get()
            && let Some(place) = &self.rooted
        {
            accepted(&self.facts.catalog.profile.host, place, selection);
        }
    }
}

impl Viewer {
    pub(super) fn open(&self) -> &Arc<Open> {
        &self.0.open
    }

    pub fn facts(&self) -> &ViewerFacts {
        &self.open().facts
    }

    pub fn entry(&self) -> Entry {
        self.0.entry
    }

    /// Perform `op`, unless what the viewer views of its session has closed: then it is
    /// refused with why, wherever the call came from.
    pub async fn call<O: Perform<Self>>(&self, op: O) -> Result<O::Reply, Refusal> {
        self.ended()?;
        op.perform(self).await
    }

    pub(super) fn editor(&self) -> crate::agent::QueueEditor {
        self.0.editor.get_or_init(Default::default).clone()
    }

    pub(super) fn session(&self) -> &SessionHandle {
        &self.open().session
    }

    pub(super) fn saves(&self) -> &super::ops::files::Saves {
        &self.0.saves
    }

    pub(super) fn accepting(&self, selection: Selection) -> Option<crate::agent::Accepted> {
        let open = self.open().clone();
        Some(Box::new(move || open.accepted(selection)))
    }

    pub(super) fn owner(&self) -> &OpenSessions {
        &self.0.owner
    }

    pub(super) fn ended(&self) -> Result<(), Refusal> {
        (*self.open().ending.borrow()).map_or(Ok(()), |closure| Err(Refusal::Closed(closure)))
    }

    pub(super) fn attendance(&self) -> Attendance {
        self.open().facts.attendance
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::display::Updates as Stream;
    use crate::display::ops::prompts::tests::{approval, approvals, asked, command, refused};
    use crate::launch::tests::{hosting, skyhook, startup, test_config};
    use crate::tests::bounded;
    use crate::tests::new_id;
    use futures_util::FutureExt;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::Place;
    use skyhook_display::config::delegation::ModelChoice;
    use skyhook_display::config::mode::ModeName;
    use skyhook_display::config::row::Named;
    use skyhook_display::interaction::{ApprovalMode, ApprovalReply};
    use skyhook_display::product::Presentation;
    use skyhook_display::product::Required;
    use skyhook_display::product::page::Page;
    use skyhook_display::session::{RuntimeEvent, SessionPhase};
    use skyhook_display::tool::policy::{
        Capability, CapabilitySet, ModeCapabilities, Requires, UnknownCapability,
    };
    use skyhook_display::{
        Draft, DraftCatalog, DraftPlace, Inspect, List, ListPage, ListQuery, Missed, RowChange,
        SessionRow, Shutdown, Title,
    };
    use std::path::Path;
    use tokio::sync::{Semaphore, mpsc};

    pub(in crate::display) fn sessions(root: &std::path::Path) -> Sessions {
        let startup = startup(root, &test_config().into_runtime().unwrap());
        Sessions::own(skyhook(), startup, hosting(root))
    }

    /// The catalog of an attended new session of the first product `sessions` offers,
    /// blocking nothing.
    pub(in crate::display) async fn catalog(sessions: &Sessions) -> DraftCatalog {
        let Offered { profile, place } = sessions.offered().remove(0);
        let draft = Draft {
            product: profile.host,
            place: DraftPlace::from(&self::place(place)),
            attendance: Attended,
            blocked: ModeCapabilities::empty(),
        };
        bounded(sessions.call(draft)).await.unwrap()
    }

    /// A place of the kind `kind`, which no fixture offers on a machine.
    fn place(kind: PlaceKind) -> Place {
        match kind {
            PlaceKind::Own => Place::Own,
            PlaceKind::Scratch => Place::Scratch,
            PlaceKind::Machine => unreachable!("no fixture offers a machine"),
        }
    }

    /// A new session in the place the first product of `sessions` is offered in, opened
    /// as its catalog selects its root.
    pub(in crate::display) async fn opening(sessions: &Sessions) -> Opening {
        let drafted = catalog(sessions).await;
        let catalog = &drafted.catalog;
        let place = self::place(catalog.place);
        Opening::New {
            product: catalog.profile.host.clone(),
            place,
            scope: None,
            choice: drafted.choice.clone(),
            mode: None,
            approvals: None,
            mcp: catalog.default_mcp(),
            attendance: Attended,
            blocked: ModeCapabilities::empty(),
            message: None,
        }
    }

    /// What `viewer`'s root runs on and its mode, as its outline says.
    pub(in crate::display) async fn root_runs(viewer: &Viewer) -> (ModelChoice, ModeName) {
        let outlined = bounded(viewer.call(skyhook_display::Outline))
            .await
            .unwrap();
        let mut agents = outlined.agents.agents.into_iter();
        let root = agents
            .find(|agent| agent.agent == viewer.facts().root)
            .unwrap();
        (root.outline.choice(), root.outline.mode.unwrap())
    }

    pub(in crate::display) async fn new(sessions: &Sessions) -> Viewer {
        bounded(sessions.open(opening(sessions).await))
            .await
            .unwrap()
    }

    /// Stop `viewer`'s session, as a front end leaving it does.
    pub(in crate::display) async fn close(viewer: &Viewer) -> SessionId {
        viewer.call(Shutdown).await.unwrap();
        viewer.facts().id
    }

    /// Why `updates` ends, once it does.
    pub(in crate::display) async fn ended(updates: &mut Stream) -> Missed {
        bounded(async {
            loop {
                if let Err(missed) = updates.recv().await {
                    return missed;
                }
            }
        })
        .await
    }

    /// Whether the refusal `refused` says what its viewer viewed closed for `closure`.
    #[track_caller]
    pub(in crate::display) fn closed_for<T>(refused: Result<T, Refusal>, closure: Closure) {
        let refused = refused.err().expect("refused");
        assert_eq!(refused, Refusal::Closed(closure));
    }

    /// A host of one launch's sessions in `place`, which tells of each session it is
    /// asked to keep and keeps it once `gate` lets it, refusing it once `gate` is closed,
    /// and admits each call once its
    /// `admission` does, if it has one. It makes each row it is told from what it keeps,
    /// and sends it to `listed`, and each first prompt it is told to `prompted`, but the
    /// first row once
    /// `listing` is armed tells `holding` and holds its thread until released before it
    /// goes. It keeps its sessions at `site` from when that is set.
    struct Gated {
        admission: Option<Arc<Admission>>,
        own: Own,
        place: Place,
        told: mpsc::UnboundedSender<SessionId>,
        gate: Semaphore,
        listing: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        holding: Notify,
        listed: mpsc::UnboundedSender<SessionRow>,
        prompted: mpsc::UnboundedSender<(SessionId, skyhook_display::session::FirstPrompt)>,
        site: std::sync::Mutex<Option<skyhook_display::Site>>,
    }

    impl Host for Gated {
        fn admit(&self) -> HostFuture<'_, ()> {
            Box::pin(async {
                if let Some(admission) = &self.admission {
                    admission.entered.add_permits(1);
                    admission.permits.acquire().await.unwrap().forget();
                }
                Ok(())
            })
        }

        fn launch<'a>(&'a self, _: ForLaunch<'a>) -> HostFuture<'a, (Startup, Hosting)> {
            Box::pin(async { Ok(self.own.started()) })
        }

        fn startup<'a>(
            &'a self,
            _: &'a HostName,
            _: &'a DraftPlace,
            _: Aside<'a>,
        ) -> HostFuture<'a, Startup> {
            Box::pin(async { Ok(self.own.startup.clone()) })
        }

        fn resume<'a>(&'a self, _: SessionId, _: Aside<'a>) -> HostFuture<'a, Resumed<'a>> {
            Box::pin(async move {
                Ok(Resumed::Reopened {
                    product: self.own.startup.host.product.profile.host.clone(),
                    place: self.place.kind(),
                    rooted: Some(self.place.clone()),
                    launch: Box::pin(async { Ok(self.own.started()) }),
                })
            })
        }

        fn created<'a>(
            &'a self,
            session: SessionId,
            _: &'a HostName,
            _: &'a Place,
        ) -> HostFuture<'a, ()> {
            Box::pin(async move {
                let _ = self.told.send(session);
                match self.gate.acquire().await {
                    Ok(permit) => {
                        permit.forget();
                        Ok(())
                    }
                    Err(_) => Err(Refusal::Said("not kept".to_owned())),
                }
            })
        }

        fn kept(&self, one: Option<SessionId>) -> HostFuture<'_, Vec<Kept>> {
            Box::pin(async move {
                let kept = self.own.kept(one).await?;
                Ok(kept.into_iter().map(|kept| self.moved(kept)).collect())
            })
        }

        fn sessions(&self) -> &Path {
            self.own.sessions()
        }

        fn listed(
            &self,
            session: SessionId,
            summary: skyhook_display::session::SessionSummary,
            held: Held,
        ) {
            let row = self.moved(self.own.record(session)).row(summary, held);
            let held = self.listing.lock().unwrap().take();
            if let Some(held) = held {
                self.holding.notify_one();
                // Off the worker's core, so what this task spawned runs meanwhile.
                let _ = tokio::task::block_in_place(|| held.recv());
            }
            let _ = self.listed.send(row);
        }

        fn prompted(&self, session: SessionId, prompt: skyhook_display::session::FirstPrompt) {
            let _ = self.prompted.send((session, prompt));
        }
    }

    impl Gated {
        /// `kept` at the site it keeps its sessions at now.
        fn moved(&self, mut kept: Kept) -> Kept {
            if let Some(site) = self.site.lock().unwrap().clone() {
                kept.site = site;
            }
            kept
        }
    }

    /// A host of one launch's sessions in its own place whose rows are those the test
    /// sets, each change of which it tells as a host that keeps an index does, keeping at
    /// most `held` changes for a subscriber that takes none. It tells each change of what
    /// new sessions launch from that `reconfigured` sends, and reads each draft once one of
    /// `drafts` lets it, refused once `refusing` is set.
    pub(in crate::display) struct Telling {
        own: Own,
        rows: std::sync::Mutex<Vec<Found>>,
        told: tokio::sync::broadcast::Sender<RowChanges>,
        pub(in crate::display) reconfigured: tokio::sync::broadcast::Sender<Named>,
        pub(in crate::display) drafts: Semaphore,
        pub(in crate::display) refusing: std::sync::atomic::AtomicBool,
    }

    impl Telling {
        pub(in crate::display) fn new(root: &Path, rows: Vec<Found>, held: usize) -> Arc<Self> {
            let startup = startup(root, &test_config().into_runtime().unwrap());
            Arc::new(Self {
                own: Own {
                    startup,
                    hosting: hosting(root),
                },
                rows: std::sync::Mutex::new(rows),
                told: tokio::sync::broadcast::channel(held).0,
                reconfigured: tokio::sync::broadcast::channel(held).0,
                drafts: Semaphore::new(Semaphore::MAX_PERMITS),
                refusing: Default::default(),
            })
        }

        /// The sessions it hosts.
        pub(in crate::display) fn sessions(self: &Arc<Self>) -> Sessions {
            let offered = vec![(skyhook(), PlaceKind::Own)];
            Sessions::hosted(self.clone(), offered, OpenSessions::default())
        }

        /// Session `id`'s row is `now`, or none: tell the change.
        pub(in crate::display) fn change(&self, id: SessionId, now: Option<Found>) {
            let mut rows = self.rows.lock().unwrap();
            let at = rows.iter().position(|found| found.row.id == id);
            let was = at.map(|at| rows.remove(at));
            let told = |found: &Found| skyhook_display::Told {
                row: found.row.clone(),
                prompt: found.prompt.clone().map(Arc::new),
            };
            let change = RowChange::between(was.as_ref().map(told), now.as_ref().map(told));
            rows.extend(now);
            let _ = self.told.send(change.into_iter().collect());
        }

        fn stream(&self) -> RowStream {
            RowStream {
                changes: self.told.subscribe(),
                presents: Box::new(|_| Some(Presentation::Workbench)),
            }
        }

        /// How many subscriptions it tells its changes.
        pub(in crate::display) fn subscribers(&self) -> usize {
            self.told.receiver_count()
        }
    }

    impl Host for Telling {
        fn launch<'a>(&'a self, opening: ForLaunch<'a>) -> HostFuture<'a, (Startup, Hosting)> {
            self.own.launch(opening)
        }

        fn startup<'a>(
            &'a self,
            product: &'a HostName,
            place: &'a DraftPlace,
            aside: Aside<'a>,
        ) -> HostFuture<'a, Startup> {
            Box::pin(async move {
                self.drafts.acquire().await.unwrap().forget();
                if self.refusing.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(Refusal::Said("reconfigured".to_owned()));
                }
                self.own.startup(product, place, aside).await
            })
        }

        fn resume<'a>(
            &'a self,
            session: SessionId,
            aside: Aside<'a>,
        ) -> HostFuture<'a, Resumed<'a>> {
            self.own.resume(session, aside)
        }

        fn created<'a>(
            &'a self,
            session: SessionId,
            product: &'a HostName,
            place: &'a Place,
        ) -> HostFuture<'a, ()> {
            self.own.created(session, product, place)
        }

        fn kept(&self, one: Option<SessionId>) -> HostFuture<'_, Vec<Kept>> {
            self.own.kept(one)
        }

        fn sessions(&self) -> &Path {
            self.own.sessions()
        }

        fn page(&self, query: &ListQuery) -> Option<HostFuture<'_, ListPage>> {
            let page = query.page(self.rows.lock().unwrap().clone());
            Some(Box::pin(std::future::ready(Ok(page))))
        }

        fn subscribe_list(&self, query: &ListQuery) -> Option<HostFuture<'_, Listing>> {
            let rows = self.rows.lock().unwrap();
            let listing = Listing {
                page: query.page(rows.clone()),
                rows: self.stream(),
            };
            Some(Box::pin(std::future::ready(Ok(listing))))
        }

        fn subscribe_activity(&self) -> HostFuture<'_, RowStream> {
            Box::pin(std::future::ready(Ok(self.stream())))
        }

        fn reconfigured(&self) -> Option<tokio::sync::broadcast::Receiver<Named>> {
            Some(self.reconfigured.subscribe())
        }
    }

    /// The sessions a [`Gated`] host keeps in the scratch place.
    struct Hosted {
        sessions: Sessions,
        open: OpenSessions,
        told: mpsc::UnboundedReceiver<SessionId>,
        kept: PathBuf,
    }

    /// A [`Gated`] host of the scratch place under `root`, keeping `permits` sessions
    /// before its gate holds.
    fn gated(root: &Path, permits: usize) -> Hosted {
        let host = gating(root, None);
        let (told, heard) = mpsc::unbounded_channel();
        let host = Arc::new(Gated {
            told,
            gate: Semaphore::new(permits),
            ..host
        });
        let (open, kept) = (OpenSessions::default(), host.sessions().to_owned());
        let offered = vec![(skyhook(), PlaceKind::Scratch)];
        Hosted {
            sessions: Sessions::hosted(host, offered, open.clone()),
            open,
            told: heard,
            kept,
        }
    }

    /// What a [`Gated`] host admits calls by: each call it is asked to admit is told, and
    /// takes one of `permits`.
    pub(in crate::display) struct Admission {
        entered: Semaphore,
        pub(in crate::display) permits: Semaphore,
    }

    impl Admission {
        pub(in crate::display) async fn entered(&self, count: u32) {
            bounded(self.entered.acquire_many(count))
                .await
                .unwrap()
                .forget();
        }
    }

    pub(in crate::display) fn admitting(root: &Path, permits: usize) -> (Sessions, Arc<Admission>) {
        let admission = Arc::new(Admission {
            entered: Semaphore::new(0),
            permits: Semaphore::new(permits),
        });
        let host = Arc::new(gating(root, Some(admission.clone())));
        let offered = vec![(skyhook(), PlaceKind::Scratch)];
        (
            Sessions::hosted(host, offered, OpenSessions::default()),
            admission,
        )
    }

    /// A [`Gated`] host of the scratch place under `root`, admitting each call as
    /// `admission` lets it, if it is given one, and keeping one session before its gate
    /// holds.
    fn gating(root: &Path, admission: Option<Arc<Admission>>) -> Gated {
        let startup = startup(root, &test_config().into_runtime().unwrap());
        let (told, _) = mpsc::unbounded_channel();
        let hosting = hosting(root);
        Gated {
            admission,
            own: Own { startup, hosting },
            place: Place::Scratch,
            told,
            gate: Semaphore::new(1),
            listing: std::sync::Mutex::new(None),
            holding: Notify::new(),
            listed: mpsc::unbounded_channel().0,
            prompted: mpsc::unbounded_channel().0,
            site: std::sync::Mutex::new(None),
        }
    }

    /// Whether the session `id` kept in `kept` is held open by anyone.
    async fn locked(kept: &Path, id: SessionId) -> bool {
        bounded(SessionStore::is_open(kept, id)).await.unwrap()
    }

    /// Wait until nothing holds the session `id` kept in `kept` open.
    pub(in crate::display) async fn unlocked(kept: &Path, id: SessionId) {
        bounded(async {
            while locked(kept, id).await {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    /// A root whose connections pass `connections` as they are asked for.
    pub(in crate::display) struct HeldRoot {
        pub(in crate::display) serving: Arc<crate::remote::tests::ServingConnector>,
        pub(in crate::display) connections: crate::remote::tests::Gate,
    }

    impl crate::remote::RootConnector for HeldRoot {
        fn connect(
            &self,
            caller: crate::remote::Caller,
        ) -> futures_util::future::BoxFuture<
            '_,
            Result<crate::remote::Lent, crate::remote::ConnectorError>,
        > {
            Box::pin(async move {
                self.connections.pass().await;
                self.serving.connect(caller).await
            })
        }
    }

    /// The sessions of a [`Gated`] host of the scratch place under `root`, which keeps
    /// every session in the directory returned, reached through a [`HeldRoot`] and
    /// configured by `yaml` after the test configuration.
    pub(in crate::display) fn remote(
        root: &Path,
        yaml: &str,
    ) -> (Sessions, Arc<HeldRoot>, PathBuf) {
        served(
            root,
            yaml,
            crate::remote::tests::ServingConnector::serving(root),
        )
    }

    /// [`remote`], its root keeping its spills in `spills`.
    pub(in crate::display) fn spilling(
        root: &Path,
        spills: &Path,
    ) -> (Sessions, Arc<HeldRoot>, PathBuf) {
        served(
            root,
            "",
            crate::remote::tests::ServingConnector::spilling(root, spills),
        )
    }

    fn served(
        root: &Path,
        yaml: &str,
        serving: Arc<crate::remote::tests::ServingConnector>,
    ) -> (Sessions, Arc<HeldRoot>, PathBuf) {
        let connections = Default::default();
        let connector = Arc::new(HeldRoot {
            serving,
            connections,
        });
        let config = format!("{}{yaml}", crate::launch::tests::CONFIG);
        let config = crate::config::Config::from_yaml(&config).unwrap();
        let mut gated = gating(root, None);
        gated.own.startup = startup(root, &config.into_runtime().unwrap());
        gated.own.hosting.root = crate::agent::Root::Remote(connector.clone());
        gated.gate = Semaphore::new(Semaphore::MAX_PERMITS);
        let kept = gated.sessions().to_owned();
        let offered = vec![(skyhook(), PlaceKind::Scratch)];
        let sessions = Sessions::hosted(Arc::new(gated), offered, OpenSessions::default());
        (sessions, connector, kept)
    }

    /// A front end opens a session only as a catalog of its sessions offers it: an
    /// opening that names another kind of place, or another product, is refused before
    /// its host is asked to launch anything. One that blocks a capability the product
    /// does not declare is refused as a mode naming it is, and nothing of it is kept. One
    /// whose root would lack what the product cannot run without is refused for it,
    /// whether its blocks or how deep its agents may delegate withdrew it, as its draft
    /// and a reopen of a session that root would run are.
    #[tokio::test]
    async fn an_opening_no_catalog_offers_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let unoffered = [
            (None, Place::Scratch),
            (Some("other".parse().unwrap()), Place::Own),
        ];
        for (other, place) in unoffered {
            let mut request = opening(&sessions).await;
            if let Opening::New {
                product,
                place: asked,
                ..
            } = &mut request
            {
                if let Some(other) = other {
                    *product = other;
                }
                let preferences = skyhook_display::PreferencesFor {
                    product: product.clone(),
                    place: place.clone(),
                };
                let refused = bounded(sessions.subscribe_selection(preferences)).await;
                assert!(matches!(refused, Err(Refusal::NotOffered { .. })));
                *asked = place;
            }
            let refused = bounded(sessions.open(request)).await.err();
            assert!(
                matches!(refused, Some(Refusal::NotOffered { .. })),
                "{refused:?}"
            );
        }
        let undeclared = CapabilitySet::from_iter(["foo.bar".parse().unwrap()]);
        let mut blocking = opening(&sessions).await;
        if let Opening::New { blocked, .. } = &mut blocking {
            *blocked = undeclared.clone().try_into().unwrap();
        }
        let refused = bounded(sessions.open(blocking)).await.err();
        let declared = &sessions.offered()[0].profile.capabilities;
        let unknown = UnknownCapability::among(undeclared.iter(), declared).next();
        assert_eq!(refused, Some(Refusal::Said(unknown.unwrap().to_string())));
        assert!(sessions.call(List::newest()).await.unwrap().rows.is_empty());

        let opened = opening(&sessions).await;
        let kept = close(&new(&sessions).await).await;
        let depth = test_config().max_child_depth;
        for (blocks, depth) in [
            (ModeCapabilities::general(), depth),
            (ModeCapabilities::empty(), 0),
        ] {
            let mut config = test_config();
            config.max_child_depth = depth;
            let mut startup = startup(root.path(), &config.into_runtime().unwrap());
            let profile = &mut startup.host.product.profile;
            profile.required = Requires::all([Capability::Agents]);
            let required = Some(Refusal::Required(Required {
                product: profile.host.clone(),
                capabilities: Requires::all([Capability::Agents]),
            }));
            let sessions = Sessions::own(skyhook(), startup, hosting(root.path()));
            let draft = Draft {
                product: skyhook().profile().host,
                place: DraftPlace::Own,
                attendance: Attended,
                blocked: blocks.clone(),
            };
            assert_eq!(bounded(sessions.call(draft)).await.err(), required);
            let mut blocking = opened.clone();
            if let Opening::New { blocked, .. } = &mut blocking {
                *blocked = blocks;
            }
            assert_eq!(bounded(sessions.open(blocking)).await.err(), required);
            // A reopen keeps the session's own blocks, of which it has none.
            if depth == 0 {
                let reopened = sessions.open(Opening::resume(kept, Attended));
                assert_eq!(bounded(reopened).await.err(), required);
            }
        }
    }

    /// A viewer that stops its session stops it for every viewer, itself included, each
    /// stream ending as stopped, and staying delays nothing: an open once the stop has
    /// returned opens the session afresh while that viewer is still held.
    #[tokio::test]
    async fn a_viewer_that_stops_a_session_and_stays_delays_no_open() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let viewer = new(&sessions).await;
        let session = viewer.facts().id;
        let guest = bounded(sessions.open(Opening::resume(session, Attended))).await;
        let guest = guest.unwrap();
        let mut streams = Vec::new();
        for viewing in [&viewer, &guest] {
            streams.push(viewing.observe().await.unwrap().updates);
        }
        bounded(viewer.call(Shutdown)).await.unwrap();
        for updates in &mut streams {
            assert_eq!(ended(updates).await, Missed::Closed(Closure::Stopped));
        }
        closed_for(viewer.call(Title).await, Closure::Stopped);
        let reopened = bounded(sessions.open(Opening::resume(session, Attended))).await;
        assert_eq!(reopened.unwrap().session().phase(), SessionPhase::Viewing);
    }

    /// Two reasons ending one instance come to the greater, whichever lands first: a
    /// session its root left as it was deleted, in either order, is deleted, its viewer
    /// told so; and a delete landing once its keeper has begun closing it for its root's
    /// leaving is not forgotten: an open is refused while the deletion runs.
    #[tokio::test]
    async fn a_delete_competing_with_another_ending_is_not_forgotten() {
        enum Order {
            LeftFirst,
            DeletedFirst,
            /// Its keeper is shutting it down for its root's leaving.
            KeeperClosing,
        }
        for order in [Order::LeftFirst, Order::DeletedFirst, Order::KeeperClosing] {
            let root = tempfile::tempdir().unwrap();
            let sessions = sessions(root.path());
            let viewer = new(&sessions).await;
            let session = viewer.facts().id;
            let mut updates = viewer.observe().await.unwrap().updates;
            let left = || sessions.0.open.end(session, Closure::Left);
            let mut deleting = Box::pin(sessions.0.open.delete(session));
            match order {
                Order::LeftFirst => {
                    left();
                    assert!((&mut deleting).now_or_never().is_none());
                }
                Order::DeletedFirst => {
                    assert!((&mut deleting).now_or_never().is_none());
                    left();
                }
                Order::KeeperClosing => {
                    left();
                    bounded(async {
                        while viewer.session().phase() == SessionPhase::Running {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await;
                }
            }
            let _deleting = bounded(deleting).await;
            if !matches!(order, Order::KeeperClosing) {
                assert_eq!(ended(&mut updates).await, Missed::Closed(Closure::Deleted));
                closed_for(viewer.call(Title).await, Closure::Deleted);
            }
            let resumed = sessions.open(Opening::resume(session, Attended));
            closed_for(bounded(resumed).await, Closure::Deleted);
        }
    }

    /// A stop's reason stands for every session it ends: a root leaving one meanwhile
    /// is not told in its place.
    #[tokio::test]
    async fn a_root_leaving_a_stopping_session_leaves_the_stop_its_reason() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let viewer = new(&sessions).await;
        let mut updates = viewer.observe().await.unwrap().updates;
        let stopping = sessions.0.open.stop(Closure::Stopping);
        sessions.0.open.end(viewer.facts().id, Closure::Left);
        assert_eq!(ended(&mut updates).await, Missed::Closed(Closure::Stopping));
        bounded(stopping).await;
    }

    /// A session being deleted is not opened while its deletion runs, and nothing of it
    /// is kept here once its deletion lets go of it: its host alone answers an open then.
    #[tokio::test]
    async fn a_deleted_session_is_remembered_only_while_its_deletion_runs() {
        let open = OpenSessions::default();
        let session = SessionId::from_bytes([7; 16]);
        let deleting = bounded(open.delete(session)).await;
        let refused = open.enter(session).err().expect("refused while deleting");
        assert_eq!(refused, Refusal::Closed(Closure::Deleted));
        drop(deleting);
        assert!(matches!(open.enter(session), Ok(Entered::Claimed(_))));
    }

    /// A creation its caller gives up on leaves no journal behind, and nothing open,
    /// given up as it begins or while its root has yet to answer: it waits on its root
    /// only while its caller does.
    #[tokio::test]
    async fn a_cancelled_creation_leaves_no_journal() {
        use std::sync::atomic::Ordering::SeqCst;
        for answering in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let (sessions, connector, kept) = remote(root.path(), "");
            connector.connections.holding.store(!answering, SeqCst);
            let opening = opening(&sessions).await;
            let mut creating = Box::pin(sessions.open(opening));
            if answering {
                assert!((&mut creating).now_or_never().is_none());
            } else {
                tokio::select! {
                    _ = &mut creating => panic!("its root has not answered"),
                    () = bounded(connector.connections.entered.notified()) => {}
                }
            }
            drop(creating);
            bounded(sessions.0.open.stopped()).await;
            let kept = std::fs::read_dir(kept);
            assert_eq!(kept.map_or(0, Iterator::count), 0, "{answering}");
        }
    }

    /// Nothing is done as the owner's once it has stopped: a creation that reaches it
    /// after its drain, as one admitted before an account's deletion does, is refused
    /// for the stop's reason and makes nothing, not even the directory its sessions were
    /// kept in.
    #[tokio::test]
    async fn a_creation_after_its_owners_drain_makes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let hosted = gated(root.path(), Semaphore::MAX_PERMITS);
        bounded(hosted.open.stop(Closure::AccountDeleted)).await;
        bounded(hosted.open.stopped()).await;
        let _ = std::fs::remove_dir_all(&hosted.kept);
        let created = hosted.sessions.open(opening(&hosted.sessions).await);
        closed_for(bounded(created).await, Closure::AccountDeleted);
        assert!(!hosted.kept.exists());
    }

    /// Stopping ends every session open and opens none: each viewer is told why, its
    /// stream ending, each session is closed, and an open of one is refused.
    #[tokio::test]
    async fn stopping_closes_every_session_and_opens_none() {
        let root = tempfile::tempdir().unwrap();
        let hosted = gated(root.path(), Semaphore::MAX_PERMITS);
        let viewer = new(&hosted.sessions).await;
        let session = viewer.facts().id;
        let mut updates = viewer.observe().await.unwrap().updates;
        bounded(hosted.open.stop(Closure::Stopping)).await;
        assert_eq!(ended(&mut updates).await, Missed::Closed(Closure::Stopping));
        closed_for(viewer.call(Title).await, Closure::Stopping);
        assert!(!locked(&hosted.kept, session).await);
        let resumed = hosted.sessions.open(Opening::resume(session, Attended));
        closed_for(bounded(resumed).await, Closure::Stopping);
        bounded(hosted.open.stopped()).await;
    }

    /// A stop of the sessions here completes for one whose root holds prompts a refusal
    /// stopped.
    #[tokio::test]
    async fn a_stop_completes_for_a_session_holding_prompts() {
        let root = tempfile::tempdir().unwrap();
        let hosted = gated(root.path(), Semaphore::MAX_PERMITS);
        let viewer = new(&hosted.sessions).await;
        let agent = viewer.facts().root.clone();
        let held = |viewer: &Viewer| {
            let snapshot = viewer.session().store().observe().snapshot;
            let activity = snapshot.activity.get(&agent);
            activity
                .filter(|activity| activity.held)
                .map(|activity| activity.queued.len())
        };
        let refused = skyhook_display::Queued {
            text: "oversized".into(),
            attachments: crate::tests::over_limit_images().await,
            ..Default::default()
        };
        let seen = viewer.session().store().revision();
        bounded(crate::agent::tests::enqueue_at(
            viewer.session(),
            vec![refused],
            skyhook_display::agent::Seen::At(seen),
        ))
        .await
        .unwrap();
        bounded(async {
            while held(&viewer) != Some(1) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        bounded(hosted.open.stop(Closure::Stopping)).await;
    }

    /// Joining a session with no viewers but a job still running keeps it open
    /// after the job settles, until the joining viewer leaves too.
    #[tokio::test]
    async fn a_viewer_joining_as_an_idle_session_would_close_keeps_it_open() {
        let root = tempfile::tempdir().unwrap();
        let hosted = gated(root.path(), Semaphore::MAX_PERMITS);
        let first = new(&hosted.sessions).await;
        let session = first.facts().id;
        let mut shown = first.observe().await.unwrap().updates;
        let ran = command(&first);
        let (prompt, _) = asked(&mut shown).await;
        drop((shown, first));
        assert!(locked(&hosted.kept, session).await);
        let joining = hosted.sessions.open(Opening::resume(session, Attended));
        let joined = bounded(joining).await.unwrap();
        assert_eq!(joined.entry(), Entry::Joined);
        let denied = joined.call(approval(prompt, ApprovalReply::Deny { reason: None }));
        bounded(denied).await.unwrap();
        assert!(refused(ran).await);
        bounded(joined.call(Title)).await.unwrap();
        drop(joined);
        unlocked(&hosted.kept, session).await;
    }

    /// The catalog offers the configured approval mode where a new session's approvals
    /// are a choice, and an opening naming another starts the session in it; where its
    /// host's policy decides alone, the catalog offers none and an opening naming one is
    /// refused.
    #[tokio::test]
    async fn a_new_session_starts_in_the_approval_mode_its_opening_names() {
        use crate::launch::Approvals;
        let root = tempfile::tempdir().unwrap();
        let fixed = Approvals::Policy(Arc::new(crate::tool::policy::AllowAll));
        for (approving, offered) in [(Approvals::Mode, true), (fixed, false)] {
            let mut startup = startup(root.path(), &test_config().into_runtime().unwrap());
            startup.approvals = approving;
            let sessions = Sessions::own(skyhook(), startup, hosting(root.path()));
            let catalog = catalog(&sessions).await.catalog.approvals;
            assert_eq!(catalog, offered.then_some(ApprovalMode::Ask));
            let mut named = opening(&sessions).await;
            if let Opening::New { approvals, .. } = &mut named {
                *approvals = Some(ApprovalMode::Allow);
            }
            let opened = bounded(sessions.open(named)).await;
            if offered {
                let viewer = opened.unwrap();
                assert_eq!(approvals(&viewer).await, Some(ApprovalMode::Allow));
                viewer.session().shutdown().await.unwrap();
            } else {
                assert_eq!(opened.err(), Some(Refusal::Unswitched));
            }
        }
    }

    /// A session's mode and grants last while loaded. Reopening after unload
    /// starts in the configured mode and asks again for the same operation.
    #[tokio::test]
    async fn the_approval_mode_is_forgotten_with_the_unload() {
        let root = tempfile::tempdir().unwrap();
        let hosted = gated(root.path(), Semaphore::MAX_PERMITS);
        let viewer = new(&hosted.sessions).await;
        let session = viewer.facts().id;
        let outside = tempfile::tempdir().unwrap();
        let args = serde_json::json!({"path":outside.path().join("file"), "content":""});
        let write = format!("return await tool.write({args});");
        let approve = async |viewer: &Viewer| {
            let mut updates = viewer.observe().await.unwrap().updates;
            let grant = async {
                let (prompt, _) = asked(&mut updates).await;
                viewer
                    .call(approval(prompt, ApprovalReply::Grant))
                    .await
                    .unwrap();
            };
            let run = viewer.session().run_script(&write);
            let (result, ()) = bounded(async { tokio::join!(run, grant) }).await;
            result.unwrap();
        };
        approve(&viewer).await;
        let allow = skyhook_display::SetApprovals {
            mode: ApprovalMode::Allow,
        };
        bounded(viewer.call(allow)).await.unwrap();
        assert_eq!(approvals(&viewer).await, Some(ApprovalMode::Allow));
        assert_eq!(
            viewer.observe().await.unwrap().snapshot.views.grants.len(),
            1
        );
        drop(viewer);
        unlocked(&hosted.kept, session).await;
        let reopened = hosted.sessions.open(Opening::resume(session, Attended));
        let reopened = bounded(reopened).await.unwrap();
        assert_eq!(approvals(&reopened).await, Some(ApprovalMode::Ask));
        approve(&reopened).await;
        reopened.session().shutdown().await.unwrap();
    }

    /// The opening of `sessions`' new session carrying `text`, with `attachments`, as its
    /// first message.
    async fn carrying(
        sessions: &Sessions,
        text: &str,
        attachments: Vec<skyhook_media::Attachment>,
    ) -> Opening {
        let mut opening = opening(sessions).await;
        if let Opening::New { message, .. } = &mut opening {
            let text = text.to_owned();
            *message = Some(skyhook_display::FirstMessage { text, attachments });
        }
        opening
    }

    /// Its product's extension, sending each session on `began` as it is begun.
    struct Begins(mpsc::UnboundedSender<SessionHandle>);

    impl crate::product::SessionExtension for Begins {
        fn opened<'a>(
            &'a self,
            session: &'a SessionHandle,
            _: crate::product::SessionContext<'a>,
        ) -> crate::product::HookFuture<'a, ()> {
            let _ = self.0.send(session.clone());
            Box::pin(async { Ok(()) })
        }
    }

    struct Beginning(Arc<Begins>);

    impl crate::product::SessionFactory for Beginning {
        fn prepare<'a>(
            &'a self,
            config: &'a mut crate::agent::HarnessConfig,
            _: crate::product::SessionContext<'a>,
        ) -> crate::product::HookFuture<'a, ()> {
            config.extension = self.0.clone();
            Box::pin(async { Ok(()) })
        }
    }

    /// What sessions under `root` open from, each sent on the receiver as it is begun.
    fn beginning(root: &Path) -> (Startup, mpsc::UnboundedReceiver<SessionHandle>) {
        let (began, begun) = mpsc::unbounded_channel();
        let startup = startup(root, &test_config().into_runtime().unwrap());
        let beginning = Arc::new(Beginning(Arc::new(Begins(began))));
        (crate::launch::tests::producing(startup, beginning), begun)
    }

    /// An opening carrying its first message sets the session up, its product's setup run
    /// once and not again by a viewer's `Begin`, opened holding the message as its first
    /// prompt, and its root's first turn already running on it as its opener is answered.
    #[tokio::test]
    async fn an_opening_carrying_its_first_message_begins_the_session_and_runs_it() {
        use crate::session::CoreState;
        let root = tempfile::tempdir().unwrap();
        let (startup, mut begun) = beginning(root.path());
        let sessions = Sessions::own(skyhook(), startup, hosting(root.path()));
        let opening = carrying(&sessions, "find the walrus", Vec::new()).await;
        let viewer = bounded(sessions.open(opening)).await.unwrap();
        let root_agent = viewer.facts().root.clone();
        let store = viewer.session().store();
        assert!(
            store.observe().snapshot.activity[&root_agent]
                .state
                .is_busy()
        );
        drop(begun.try_recv().unwrap());
        let begin = viewer.call(skyhook_display::Begin { choice: None });
        bounded(begin).await.unwrap();
        assert!(begun.try_recv().is_err());
        let prompt = store.read(CoreState::prompt).unwrap();
        assert_eq!(prompt.as_str(), "find the walrus");
        viewer.session().shutdown().await.unwrap();
    }

    /// Only deletion can abandon a pending keep or beat a successful one. An
    /// ordinary close gives the opener the kept session's closed viewer instead.
    #[tokio::test]
    async fn a_creation_kept_as_it_ends_is_refused_only_for_deletion() {
        use crate::session::CoreState;
        use Finish::*;
        enum Finish {
            Refuse,
            Close,
            DeleteBlocked,
            DeleteReady,
        }
        for message in [None, Some("find the walrus")] {
            for finish in [Refuse, Close, DeleteBlocked, DeleteReady] {
                let root = tempfile::tempdir().unwrap();
                let (startup, mut begun) = beginning(root.path());
                let (told, mut heard) = mpsc::unbounded_channel();
                let host = Arc::new(Gated {
                    own: Own {
                        startup,
                        hosting: hosting(root.path()),
                    },
                    told,
                    gate: Semaphore::new(0),
                    ..gating(root.path(), None)
                });
                let open = OpenSessions::default();
                let offered = vec![(skyhook(), PlaceKind::Scratch)];
                let sessions = Sessions::hosted(host.clone(), offered, open.clone());
                let (accepted, mut selections) = mpsc::unbounded_channel();
                sessions.on_selection(move |_, _, selection| accepted.send(selection).unwrap());
                let opening = match message {
                    Some(text) => carrying(&sessions, text, Vec::new()).await,
                    None => opening(&sessions).await,
                };
                let opener = sessions.clone();
                let opened = tokio::spawn(async move { opener.open(opening).await });
                let id = bounded(heard.recv()).await.unwrap();
                // The message is committed and setup has run, but no turn has begun.
                let updates = message.map(|text| {
                    let session = begun.try_recv().unwrap();
                    let prompt = session.store().read(CoreState::prompt).unwrap();
                    assert_eq!(prompt.as_str(), text);
                    let observed = session.store().observe();
                    let agent = &observed.snapshot.activity[session.root_agent()];
                    assert!(agent.queued.is_empty() && !agent.state.is_busy());
                    observed.updates
                });
                assert!(begun.try_recv().is_err());
                // Make both answers ready before the opener resumes on this runtime.
                if matches!(finish, Close | DeleteReady) {
                    host.gate.add_permits(1);
                }
                match finish {
                    Close => {
                        open.end(id, Closure::Left);
                        let viewer = bounded(opened).await.unwrap().unwrap();
                        assert_eq!(viewer.facts().id, id);
                        closed_for(viewer.call(Title).await, Closure::Left);
                        let found = SessionStore::found(
                            host.sessions(),
                            id,
                            &viewer.facts().catalog.profile.host,
                            viewer.open().schema,
                        );
                        let (_, prompt) = bounded(found).await.unwrap();
                        assert_eq!(prompt.as_ref().map(|text| text.as_str()), message);
                    }
                    DeleteBlocked | DeleteReady => {
                        let _deleting = bounded(open.delete(id)).await;
                        assert!(!locked(host.sessions(), id).await);
                        closed_for(bounded(opened).await.unwrap(), Closure::Deleted);
                        let resumed = sessions.open(Opening::resume(id, Attended));
                        closed_for(bounded(resumed).await, Closure::Deleted);
                    }
                    Refuse => {
                        host.gate.close();
                        let refused = bounded(opened).await.unwrap().err();
                        assert_eq!(refused, Some(Refusal::Said("not kept".to_owned())));
                        assert!(!host.sessions().join(id.to_string()).exists());
                    }
                }
                assert_eq!(
                    selections.try_recv().is_ok(),
                    message.is_some() && matches!(finish, Close)
                );
                if let Some(mut updates) = updates {
                    let mut events = std::iter::from_fn(|| updates.try_recv().ok());
                    let ran = events.any(|update| match update.event {
                        RuntimeEvent::Activity {
                            activity: Some(activity),
                            ..
                        } => activity.state.is_busy(),
                        _ => false,
                    });
                    assert_eq!(ran, matches!(finish, Close));
                }
            }
        }
    }

    /// An opening whose first message the root's model cannot take is refused for it, in
    /// the words its turn would have failed with, and leaves nothing: no journal or files,
    /// and no session its host was asked to keep. Opened again, without the image, it
    /// opens the one session.
    #[tokio::test]
    async fn an_opening_whose_first_message_is_refused_leaves_no_session() {
        let root = tempfile::tempdir().unwrap();
        let mut hosted = gated(root.path(), Semaphore::MAX_PERMITS);
        let image = skyhook_media::Attachment::Image {
            file: None,
            image: crate::tests::png(b"").await,
        };
        let opening = carrying(&hosted.sessions, "look", vec![image]).await;
        let refused = bounded(hosted.sessions.open(opening)).await;
        let Some(Refusal::Said(said)) = refused.err() else {
            panic!("the image is refused")
        };
        assert!(said.ends_with("does not support image inputs"), "{said}");
        assert!(hosted.told.try_recv().is_err());
        assert_eq!(std::fs::read_dir(&hosted.kept).unwrap().count(), 0);
        let opening = carrying(&hosted.sessions, "look", Vec::new()).await;
        let viewer = bounded(hosted.sessions.open(opening)).await.unwrap();
        assert_eq!(hosted.told.try_recv(), Ok(viewer.facts().id));
        assert_eq!(std::fs::read_dir(&hosted.kept).unwrap().count(), 1);
        viewer.session().shutdown().await.unwrap();
    }

    /// A draft's catalog is what its opening would be offered: a mode lists none of what
    /// it blocks and shows its description, nobody attending is offered no approval mode, and a product or place
    /// not offered is refused as opening it is. The session it opens is told that catalog
    /// as its own, its modes those its root may run in, whether anyone attends it, and what
    /// it blocks, to each viewer that joins it; reopened, it is told what it blocks again.
    #[tokio::test]
    async fn a_session_is_offered_what_its_opening_was() {
        use skyhook_display::product::RootMode;
        use skyhook_display::tool::policy::Capability;
        let root = tempfile::tempdir().unwrap();
        let (startup, other) = crate::launch::tests::moded(root.path(), RootMode::Switchable);
        let sessions = Sessions::own(skyhook(), startup, hosting(root.path()));
        let exec = ModeCapabilities::try_from(CapabilitySet::from_iter([Capability::Exec]));
        let draft = |attendance, blocked: &ModeCapabilities| Draft {
            product: skyhook().profile().host,
            place: DraftPlace::Own,
            attendance,
            blocked: blocked.clone(),
        };
        let lists = |catalog: &skyhook_display::Catalog| {
            let mut modes = catalog.modes.values();
            modes.any(|mode| mode.capabilities.contains(&Capability::Exec))
        };
        let blocked = exec.unwrap();
        let attended = bounded(sessions.call(draft(Attended, &ModeCapabilities::empty())));
        let attended = attended.await.unwrap();
        assert!(lists(&attended.catalog) && attended.catalog.approvals.is_some());
        let shown = attended.catalog.modes[&other].description.as_ref();
        assert_eq!(shown.map(|text| text.as_str()), Some("Another"));
        let batch = bounded(sessions.call(draft(Attendance::Batch, &blocked)));
        let batch = batch.await.unwrap();
        assert!(!lists(&batch.catalog) && batch.catalog.approvals.is_none());
        // Either may be opened in every mode; a new root in one may ask only where someone
        // attends it.
        let asks = |catalog: &skyhook_display::Catalog| {
            let modes = catalog.modes.values();
            Vec::from_iter(modes.map(|mode| mode.root_grants.contains(&Capability::Interactive)))
        };
        let (attending, batching) = (&attended.catalog, &batch.catalog);
        assert!(attending.modes.len() > 1 && !asks(attending).contains(&false));
        assert!(batching.modes.keys().eq(attending.modes.keys()));
        assert!(!asks(batching).contains(&true));
        let elsewhere = Draft {
            place: DraftPlace::Scratch,
            ..draft(Attended, &blocked)
        };
        let refused = bounded(sessions.call(elsewhere)).await.err();
        assert!(
            matches!(refused, Some(Refusal::NotOffered { .. })),
            "{refused:?}"
        );
        // A batch job opened in a mode not the default runs in that one alone.
        assert_ne!(attended.default_mode, other);
        let mut opening = opening(&sessions).await;
        if let Opening::New {
            attendance,
            blocked: blocks,
            mode,
            ..
        } = &mut opening
        {
            (*attendance, *blocks, *mode) =
                (Attendance::Batch, blocked.clone(), Some(other.clone()));
        }
        let opened = bounded(sessions.open(opening)).await.unwrap();
        let joined = sessions.open(Opening::resume(opened.facts().id, Attended));
        let joined = bounded(joined).await.unwrap();
        for viewer in [&opened, &joined] {
            let facts = viewer.facts();
            assert_eq!(facts.attendance, Attendance::Batch);
            assert!(!lists(&facts.catalog) && facts.catalog.approvals.is_none());
            let offered = facts.catalog.modes.keys();
            assert!(offered.eq([&other]), "{:?}", facts.catalog.modes);
            assert_eq!(facts.blocked, blocked);
        }
        let reopened = sessions.open(Opening::resume(close(&opened).await, Attended));
        let reopened = bounded(reopened).await.unwrap();
        assert_eq!(reopened.facts().blocked, blocked);
        reopened.session().shutdown().await.unwrap();
    }

    /// An opening naming a model the configuration does not have, as a draft asked before
    /// the configuration changed may, is refused as naming an unknown model.
    #[tokio::test]
    async fn an_opening_of_a_model_not_configured_is_refused_as_unknown() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let gone: skyhook_display::provider::model::ModelRef = "test/gone".parse().unwrap();
        let mut stale = opening(&sessions).await;
        if let Opening::New { choice, .. } = &mut stale {
            *choice = gone.clone().into();
        }
        let refused = bounded(sessions.open(stale)).await.err();
        assert_eq!(refused, Some(Refusal::UnknownModel(gone)));
    }

    /// What is kept of a product's sessions is read without launching it: where its host
    /// cannot launch it, its page of its sessions and its view of one still name the
    /// session kept.
    #[tokio::test]
    async fn a_products_saved_pages_are_read_where_it_cannot_launch() {
        use crate::product::{Error, NoSettings, Product};
        use skyhook_display::Survey;
        use skyhook_display::product::page::{Block, Cell, Disclosed, Fact};
        /// The plain product, whose pages name the sessions they are of.
        struct Naming;
        fn named(ids: Vec<SessionId>) -> Page {
            let named = ids.into_iter().map(|id| Fact {
                label: "session".to_owned(),
                value: Cell::from(id.to_string()).into(),
            });
            Page {
                blocks: vec![Block::Facts(named.collect())],
            }
        }
        impl Product for Naming {
            type Settings = NoSettings;
            type Launch = ();
            fn profile(&self) -> skyhook_display::product::Profile {
                crate::product::Skyhook.profile()
            }
            async fn survey(
                &self,
                _: &Path,
                ids: Vec<SessionId>,
                _: Disclosed,
            ) -> Result<Page, Error> {
                Ok(named(ids))
            }
            async fn inspect(
                &self,
                _: usize,
                _: &Path,
                session: SessionId,
                _: Disclosed,
            ) -> Result<Page, Error> {
                Ok(named(vec![session]))
            }
        }
        let root = tempfile::tempdir().unwrap();
        let kept = close(&new(&sessions(root.path())).await).await;
        let mut startup = startup(root.path(), &test_config().into_runtime().unwrap());
        startup.host.config.default_mode = "unconfigured".parse().unwrap();
        let host = Arc::new(Own {
            startup,
            hosting: hosting(root.path()),
        });
        let open = OpenSessions::default();
        let sessions = Sessions::hosted(host, vec![(Arc::new(Naming), PlaceKind::Own)], open);
        let product = skyhook().profile().host;
        let draft = Draft {
            product: product.clone(),
            place: DraftPlace::Own,
            attendance: Attended,
            blocked: ModeCapabilities::empty(),
        };
        assert!(bounded(sessions.call(draft)).await.is_err());
        let open = Disclosed::whole;
        let surveyed = bounded(sessions.call(Survey {
            product,
            open: open(),
        }));
        assert_eq!(surveyed.await.unwrap(), named(vec![kept]));
        let inspect = Inspect {
            session: kept,
            view: 0,
            open: open(),
        };
        assert_eq!(
            bounded(sessions.call(inspect)).await.unwrap(),
            named(vec![kept])
        );
    }

    /// The list reads every saved session of the product as its journal leaves it, and
    /// tells one open here from one another process holds and one nobody does. Another
    /// product's session kept beside them, of the same schema, is neither listed nor
    /// opened.
    #[tokio::test]
    async fn the_list_says_where_each_saved_session_is_held() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let here = new(&sessions).await;
        let free = close(&new(&sessions).await).await;
        let elsewhere = close(&new(&sessions).await).await;
        let directory = root.path().join("kept");
        let (host, schema) = (
            here.facts().catalog.profile.host.clone(),
            crate::session::Schema::JOURNAL,
        );
        let held = SessionStore::open(&directory, elsewhere, &host, schema);
        let _held = held.await.unwrap();
        let other =
            SessionStore::create(&directory, new_id(), crate::session::tests::host(), schema);
        let other = other.await.unwrap();
        let root_agent = skyhook_display::identity::AgentId::root(other.id());
        let start = crate::session::tests::start_events(&root_agent, &directory);
        other.append_all(start).await.unwrap();
        let session = other.id();
        other.close().await.unwrap();
        drop(other);
        assert!(
            bounded(sessions.open(Opening::resume(session, Attended)))
                .await
                .is_err()
        );
        let rows = bounded(sessions.call(List::newest())).await.unwrap().rows;
        let row = |id| rows.iter().find(|row: &&SessionRow| row.id == id).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(row(free).held, Held::Free);
        assert_eq!(row(elsewhere).held, Held::Elsewhere);
        let mut query = List::newest().query;
        query.filter.session = Some(free);
        let all = bounded(sessions.call(List {
            query: query.clone(),
        }))
        .await
        .unwrap();
        assert_eq!(all.counts.unwrap().all(), 3);
        let one = bounded(sessions.call(List {
            query: query.uncounted(),
        }))
        .await
        .unwrap();
        assert_eq!(one.rows, all.rows);
        assert_eq!(one.rows, [row(free).clone()]);
        let listed = row(here.facts().id);
        assert_eq!(listed.held, Held::Here);
        let own = (
            &here.facts().catalog.profile.host,
            &skyhook_display::Site::Own,
        );
        assert_eq!((&listed.product, &listed.site), own);
        let observed = here.session().store().observe().snapshot;
        assert_eq!(Some(listed.summary.last_millis), observed.last_activity);
        here.session().shutdown().await.unwrap();
    }

    /// A session open here is listed as it is now: one whose turn runs is listed as
    /// working, though its journal reads as one a resume would continue, and once
    /// interrupted, as interrupted.
    #[tokio::test]
    async fn the_list_says_what_a_session_open_here_is_doing() {
        use crate::display::ops::commands::tests::{prompted, unanswering};
        use skyhook_display::session::RootTurn;
        let root = tempfile::tempdir().unwrap();
        let (sessions, mut requests) = unanswering(root.path());
        let viewer = new(&sessions).await;
        let id = viewer.facts().id;
        let answered = prompted(&viewer, "first");
        bounded(requests.recv()).await.unwrap();
        let turn = async || {
            let rows = bounded(sessions.call(List::newest())).await.unwrap().rows;
            let row = rows.into_iter().find(|row| row.id == id).unwrap();
            row.summary.turn
        };
        assert!(matches!(turn().await, RootTurn::Working { .. }));
        bounded(viewer.call(skyhook_display::Interrupt))
            .await
            .unwrap();
        bounded(answered).await.unwrap().unwrap_err();
        let interrupted = RootTurn::Stopped(skyhook_display::session::TurnFailure::Interrupted);
        assert_eq!(turn().await, interrupted);
        viewer.session().shutdown().await.unwrap();
    }

    /// A session's host is told its row as it opens here, as what the row shows changes
    /// while it is open, and last as it closes: as its journal then leaves it, at the site
    /// its host keeps it at by then, which is what the list reads of it. A close whose
    /// journal cannot be read tells the row as the session then stands, as a closed
    /// session shows it, changes its host was not yet told included; and a close while
    /// the opening row is being told tells after it.
    /// A host is told the opening of a session's first prompt as the session is first sent
    /// one, and not again as it is sent more or its row changes; and as the session opens
    /// again with one.
    #[tokio::test]
    async fn a_host_is_told_a_sessions_prompt_as_it_first_has_one_and_as_it_opens() {
        use crate::session::tests::committed;
        use skyhook_display::session::{Message, UserPart};
        let root = tempfile::tempdir().unwrap();
        let (prompted, mut heard) = mpsc::unbounded_channel();
        let (listed, mut rows) = mpsc::unbounded_channel();
        let host = Arc::new(Gated {
            prompted,
            listed,
            gate: Semaphore::new(Semaphore::MAX_PERMITS),
            ..gating(root.path(), None)
        });
        let open = OpenSessions::default();
        let offered = vec![(skyhook(), PlaceKind::Scratch)];
        let sessions = Sessions::hosted(host, offered, open.clone());
        let viewer = new(&sessions).await;
        let (id, agent) = (viewer.facts().id, viewer.facts().root.clone());
        let sent = async |text: &str| {
            let text = text.to_owned();
            let message = committed(Message::User(vec![UserPart::Text { text }]));
            let store = viewer.session().store();
            bounded(store.append(agent.clone(), message)).await.unwrap();
        };
        sent("find the walrus").await;
        let told = bounded(heard.recv()).await.unwrap();
        assert_eq!((told.0, told.1.as_str()), (id, "find the walrus"));
        sent("and then the seal").await;
        let title = Some("named".to_owned());
        bounded(viewer.call(skyhook_display::Rename { title }))
            .await
            .unwrap();
        bounded(async {
            loop {
                let row = rows.recv().await.unwrap();
                if row
                    .summary
                    .title
                    .is_some_and(|title| title.text.as_ref() == "named")
                {
                    return;
                }
            }
        })
        .await;
        close(&viewer).await;
        bounded(async {
            while open.holds(id) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(heard.try_recv().is_err());
        let opening = Opening::resume(id, Attended);
        let _reopened = bounded(sessions.open(opening)).await.unwrap();
        let told = bounded(heard.recv()).await.unwrap();
        assert_eq!((told.0, told.1.as_str()), (id, "find the walrus"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_host_is_told_each_row_of_a_session_open_here() {
        let root = tempfile::tempdir().unwrap();
        let (listed, mut heard) = mpsc::unbounded_channel();
        let (told, mut created) = mpsc::unbounded_channel();
        let host = Arc::new(Gated {
            listed,
            told,
            gate: Semaphore::new(Semaphore::MAX_PERMITS),
            ..gating(root.path(), None)
        });
        let open = OpenSessions::default();
        let offered = vec![(skyhook(), PlaceKind::Scratch)];
        let sessions = Sessions::hosted(host.clone(), offered, open.clone());
        // What `heard` was told, all of `id`, from here until `id` was let go of.
        async fn rest(
            open: &OpenSessions,
            heard: &mut mpsc::UnboundedReceiver<SessionRow>,
            id: SessionId,
        ) -> Vec<SessionRow> {
            bounded(async {
                while open.holds(id) {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let mut rows = Vec::new();
            while let Ok(row) = heard.try_recv() {
                assert_eq!(row.id, id);
                rows.push(row);
            }
            rows
        }

        let viewer = new(&sessions).await;
        let id = bounded(created.recv()).await.unwrap();
        let row = bounded(heard.recv()).await.unwrap();
        assert_eq!(
            (row.id, row.held, row.summary.title),
            (id, Held::Here, None)
        );
        let title = Some("named".to_owned());
        let rename = skyhook_display::Rename {
            title: title.clone(),
        };
        bounded(viewer.call(rename)).await.unwrap();
        // Told while it is open: a close at once may be all that tells it.
        let renamed = bounded(async {
            loop {
                let row = heard.recv().await.unwrap();
                if row.summary.title.is_some() {
                    return row;
                }
            }
        });
        let renamed = renamed.await;
        let renamed = (
            renamed.held,
            renamed.summary.title.map(|title| title.text.to_string()),
        );
        assert_eq!(renamed, (Held::Here, title.clone()));
        let moved = skyhook_display::Site::Deleted(skyhook_display::Uprooted::Machine);
        *host.site.lock().unwrap() = Some(moved);
        close(&viewer).await;
        let row = rest(&open, &mut heard, id).await.pop().unwrap();
        let rows = bounded(sessions.call(List::newest())).await.unwrap().rows;
        let listed = rows.into_iter().find(|row| row.id == id).unwrap();
        let shown = (row.held, &row.site, &row.summary);
        assert_eq!(shown, (Held::Free, &listed.site, &listed.summary));
        assert_eq!(
            listed.summary.title.map(|title| title.text.to_string()),
            title
        );
        *host.site.lock().unwrap() = None;

        let viewer = new(&sessions).await;
        let id = bounded(created.recv()).await.unwrap();
        bounded(heard.recv()).await.unwrap();
        let (release, held) = std::sync::mpsc::channel();
        *host.listing.lock().unwrap() = Some(held);
        let asked = RuntimeEvent::Asked {
            prompt: skyhook_display::interaction::PromptId(0),
            asked: Arc::new(skyhook_display::interaction::Asked::Questions {
                questions: vec![crate::tests::question("q")],
                agent: viewer.facts().root.clone(),
                background: false,
            }),
        };
        viewer.session().store().post(asked);
        // Its host is held telling a row while it is renamed, its journal goes, and it
        // ends.
        bounded(host.holding.notified()).await;
        let rename = skyhook_display::Rename {
            title: title.clone(),
        };
        bounded(viewer.call(rename)).await.unwrap();
        let journal = host.sessions().join(id.to_string()).join("session.db");
        std::fs::rename(&journal, journal.with_extension("moved")).unwrap();
        open.end(id, Closure::Stopped);
        release.send(()).unwrap();
        let row = rest(&open, &mut heard, id).await.pop().unwrap();
        let closed = (
            row.held,
            row.summary.title.map(|title| title.text.to_string()),
        );
        assert_eq!(closed, (Held::Free, title));
        assert_eq!(row.summary.asking, Default::default());

        let (release, held) = std::sync::mpsc::channel();
        *host.listing.lock().unwrap() = Some(held);
        let opener = sessions.clone();
        let mut opening = tokio::spawn(async move { new(&opener).await });
        bounded(host.holding.notified()).await;
        let id = bounded(created.recv()).await.unwrap();
        open.end(id, Closure::Stopped);
        // Until the opening returns, or a row overtakes the one being told.
        let overtaking = bounded(async {
            tokio::select! {
                opened = &mut opening => drop(opened.unwrap()),
                row = heard.recv() => return row,
            }
            None
        });
        let overtaking = overtaking.await;
        release.send(()).unwrap();
        if overtaking.is_some() {
            drop(bounded(opening).await.unwrap());
        }
        let rows = overtaking
            .into_iter()
            .chain(rest(&open, &mut heard, id).await);
        let held: Vec<_> = rows.map(|row| row.held).collect();
        let (last, before) = held.split_last().unwrap();
        assert_eq!(last, &Held::Free, "{held:?}");
        assert!(before.iter().all(|held| *held == Held::Here), "{held:?}");
    }

    /// Viewers of a session reopened on a root its host connects are told what its MCP
    /// servers came to as its work prepares the root: one observing it before is told
    /// each is unstarted, then by an update what it came to and what that warned of,
    /// which a viewer joining later is told in its snapshot.
    #[tokio::test]
    async fn a_viewer_is_told_what_a_reopened_sessions_servers_came_to() {
        use skyhook_display::mcp::McpServerStatus::{Failed, Unstarted};
        use skyhook_display::session::RuntimeEvent;
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing-mcp-server");
        let yaml = format!(
            "mcp:\n  missing:\n    transport: stdio\n    start_command: [{}]\n",
            missing.display()
        );
        let (sessions, _, kept) = remote(root.path(), &yaml);
        let id = close(&new(&sessions).await).await;
        unlocked(&kept, id).await;
        let viewer = bounded(sessions.open(Opening::resume(id, Attended))).await;
        let viewer = viewer.unwrap();
        let mut observed = bounded(viewer.observe()).await.unwrap();
        assert!(matches!(observed.snapshot.mcp["missing"], Unstarted));
        bounded(viewer.session().run_script("return 1;"))
            .await
            .unwrap();
        let (mcp, warnings) = bounded(async {
            loop {
                if let Ok(skyhook_display::Update::Event(update)) = observed.updates.recv().await
                    && let RuntimeEvent::Prepared { mcp, warnings } = update.event
                {
                    return (mcp, warnings);
                }
            }
        })
        .await;
        assert!(matches!(mcp["missing"], Failed(_)), "{mcp:?}");
        assert!(warnings.iter().any(|warning| warning.contains("missing")));
        let joined = bounded(sessions.open(Opening::resume(id, Attended))).await;
        let joined = bounded(joined.unwrap().observe()).await.unwrap().snapshot;
        assert!(matches!(joined.mcp["missing"], Failed(_)));
        assert_eq!(joined.warnings, warnings);
        viewer.session().shutdown().await.unwrap();
    }

    /// A host of one launch's sessions on a machine, each served in this process by
    /// `connector` in its directory.
    struct Machined(Own, Arc<crate::remote::tests::ServingConnector>);

    impl Host for Machined {
        fn launch<'a>(&'a self, opening: ForLaunch<'a>) -> HostFuture<'a, (Startup, Hosting)> {
            self.0.launch(opening)
        }
        fn startup<'a>(
            &'a self,
            product: &'a HostName,
            place: &'a DraftPlace,
            aside: Aside<'a>,
        ) -> HostFuture<'a, Startup> {
            self.0.startup(product, place, aside)
        }
        fn resume<'a>(&'a self, id: SessionId, aside: Aside<'a>) -> HostFuture<'a, Resumed<'a>> {
            self.0.resume(id, aside)
        }
        fn created<'a>(
            &'a self,
            session: SessionId,
            product: &'a HostName,
            place: &'a Place,
        ) -> HostFuture<'a, ()> {
            self.0.created(session, product, place)
        }
        fn kept(&self, one: Option<SessionId>) -> HostFuture<'_, Vec<Kept>> {
            self.0.kept(one)
        }
        fn sessions(&self) -> &Path {
            self.0.sessions()
        }
        fn workspace_root<'a>(
            &'a self,
            _: &'a Place,
        ) -> HostFuture<'a, Arc<dyn crate::remote::RootConnector>> {
            let root: Arc<dyn crate::remote::RootConnector> = self.1.clone();
            Box::pin(async move { Ok(root) })
        }
    }

    /// The sessions of a host whose machine serves `root`, which counts its connections;
    /// and the place of a new session there.
    pub(in crate::display) fn machined(
        root: &Path,
    ) -> (Sessions, Arc<crate::remote::tests::ServingConnector>, Place) {
        let startup = startup(root, &test_config().into_runtime().unwrap());
        let connector = crate::remote::tests::ServingConnector::serving(root);
        let own = Own {
            startup,
            hosting: hosting(root),
        };
        let host = Arc::new(Machined(own, connector.clone()));
        let offered = vec![(skyhook(), PlaceKind::Machine)];
        let sessions = Sessions::hosted(host, offered, OpenSessions::default());
        let workspace = skyhook_base::path::TargetPath::new(".");
        let machine = skyhook_display::MachineId(1);
        (sessions, connector, Place::Machine { machine, workspace })
    }
}
