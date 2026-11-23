//! The interface performed in this process: the sessions a host launches, each in the
//! place it was opened in, and the viewers of those open here.
mod host;
mod open;
mod updates;

pub use host::{Host, HostFuture, Kept, Resumed};
pub use open::{Deleting, OpenSessions};
pub use updates::Updates;

use super::ops::pages::Pages;
use super::ops::prompts::Broker;
use crate::agent::SessionHandle;
use crate::launch::startup::Startup;
use crate::launch::{Hosting, Launch, OpenedSession};
use crate::product::{Hosted, SessionExtension};
use crate::session::SessionStore;
use host::Own;
use indexmap::IndexMap;
use open::{Claim, Entered};
use skyhook_display::identity::{HostName, SessionId};
use skyhook_display::wire::Versions;
use skyhook_display::{
    Attendance, Closure, Entry, Held, Offered, Opening, Perform, PlaceKind, Refusal, SessionRow,
    ViewerFacts,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Notify, OnceCell, watch};
use tokio_util::sync::CancellationToken;

/// What a front end opens a host's sessions from. Clones share the host and what it
/// offers.
#[derive(Clone)]
pub struct Sessions(pub(super) Arc<Local>);

pub(super) struct Local {
    host: Arc<dyn Host>,
    /// The products whose sessions these are, each with the kind of place a new session
    /// of it is opened in, whether its configuration launches it or not: what is kept of
    /// them is read without launching anything.
    products: IndexMap<HostName, (Arc<dyn Hosted>, PlaceKind)>,
    pub(super) open: OpenSessions,
}

pub(super) struct Open {
    host: Arc<dyn Host>,
    place: PlaceKind,
    pub(super) sessions: PathBuf,
    pub(super) session: SessionHandle,
    pub(super) extension: Arc<dyn SessionExtension>,
    facts: ViewerFacts,
    /// What opened it, which its product is told.
    pub(super) opening: Opening,
    /// Set once the extension's `opened` hook has run for a new session.
    pub(super) begun: OnceCell<()>,
    /// What the session asks its viewers: none where it asks nobody, or its host
    /// answers it elsewhere.
    pub(super) asked: Option<Broker>,
    pub(super) pages: Pages,
    /// Why it closed, once its owner committed it to closing: each viewer's stream of
    /// it ends, and each later call of a viewer is refused with this.
    ending: watch::Receiver<Option<Closure>>,
    woken: Notify,
}

/// One viewer of one open session. Clones are the same viewer.
#[derive(Clone)]
pub struct Viewer(Arc<Seat>);

/// What is one viewer's own, which it gives up as its last clone goes.
struct Seat {
    owner: OpenSessions,
    open: Arc<Open>,
    entry: Entry,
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
            products: products.collect(),
            open,
        }))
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

    /// What a client reading `product`'s sessions must speak, if they are offered.
    pub fn versions(&self, product: &HostName) -> Option<Versions> {
        let (held, _) = self.0.products.get(product)?;
        Some(held.schema().versions(product.clone()))
    }

    pub async fn call<O: Perform<Self>>(&self, op: O) -> Result<O::Reply, Refusal> {
        op.perform(self).await
    }

    pub(super) async fn admit(&self) -> Result<(), Refusal> {
        self.0.host.admit().await
    }

    /// Refuse a new session of `product` in a place of `kind`, or its catalog, unless
    /// these sessions offer it there: a front end opens what it was offered and nothing
    /// else, whatever its opening names.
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
        match opening {
            opening @ Opening::Resume { .. } => self.resume(opening).await,
            opening @ Opening::New { .. } => self.create(opening).await,
        }
    }

    async fn create(&self, opening: Opening) -> Result<Viewer, Refusal> {
        let Opening::New {
            product,
            place,
            model,
            mode,
            approvals,
            mcp,
            attendance,
            blocked,
            ..
        } = &opening
        else {
            unreachable!("a creation is of a new session")
        };
        self.offers(product, place.kind())?;
        let (startup, hosting) = self.0.host.launch(product, place).await?;
        let launch = startup.new_session(*attendance, blocked)?;
        let launch = launch.selecting(model, mode.as_ref(), *approvals, mcp)?;
        // A creation is the owner's: whatever becomes of the caller, what it made is
        // kept and published, or removed. Until its session is made it is not yet one,
        // and waits on its root only while the caller does.
        let gone = CancellationToken::new();
        let _waiting = gone.clone().drop_guard();
        let sessions = self.clone();
        let creating = async move { sessions.created(&launch, &hosting, opening, &gone).await };
        let created = self.0.open.owned(creating).await?;
        Ok(created.expect("a creation publishes to the caller it serves"))
    }

    /// Create a session on `launch` and `hosting` as `opening` asks, and publish it with
    /// its caller as a viewer; none once `gone` says the caller is.
    async fn created(
        &self,
        launch: &Launch,
        hosting: &Hosting,
        opening: Opening,
        gone: &CancellationToken,
    ) -> Result<Option<Viewer>, Refusal> {
        let Opening::New {
            product,
            place,
            mcp,
            scope,
            ..
        } = &opening
        else {
            unreachable!("a creation is of a new session")
        };
        // Claimed before anything of it exists: once it can be found kept, it is held.
        let mut claim = self.0.open.claim_new()?;
        let opened = tokio::select! {
            biased;
            () = gone.cancelled() => return Ok(None),
            opened = launch.create(hosting, claim.id(), scope.as_ref()) => opened?,
        };
        let session = &opened.session;
        claim.hosted(&self.0.host, product, place.kind());
        let kept = async {
            if gone.is_cancelled() {
                return Ok(None);
            }
            let rooted = host::rooted(session, place.clone()).await?;
            self.0
                .host
                .created(session.id(), product, &rooted, mcp)
                .await?;
            Ok(Some(rooted))
        };
        let kept = tokio::select! {
            biased;
            closure = claim.ended() => Err(closure),
            kept = kept => Ok(kept),
        };
        let place = match kept {
            Ok(Ok(Some(place))) => place,
            // Ended as its host may have kept it: what ended it removes it with the host's
            // record, or the host's next start removes what no record names.
            Err(closure) => {
                let _ = open::shut(session).await;
                return Err(Refusal::Closed(closure));
            }
            Ok(kept) => {
                discard(opened.session, &launch.product.sessions).await;
                return kept.map(|_| None);
            }
        };
        let (viewed, place) = (!gone.is_cancelled(), place.kind());
        self.publish(&claim, launch, (place, opened), opening, viewed)
            .await
    }

    async fn resume(&self, opening: Opening) -> Result<Viewer, Refusal> {
        let Opening::Resume {
            session: id,
            attendance,
        } = opening
        else {
            unreachable!("a resume is of a kept session")
        };
        let local = &*self.0;
        loop {
            let resumed = local.host.resume(id).await?;
            let mut claim = match local.open.enter(id)? {
                Entered::Joined(viewer) => return Ok(viewer),
                Entered::Busy(moving) => {
                    open::moved(moving).await;
                    continue;
                }
                Entered::Claimed(claim) => claim,
            };
            let (product, place, launch) = match resumed {
                Resumed::Reopened {
                    product,
                    place,
                    launch,
                } => (product, place, launch),
                Resumed::Joined(refusal) => return Err(refusal),
            };
            claim.hosted(&local.host, &product, place);
            let opened = async {
                let (startup, hosting) = launch.await?;
                let launch = startup.reopen(attendance, id).await?;
                let opened = launch.create(&hosting, id, None).await?;
                Ok::<_, Refusal>((launch, opened))
            };
            let (launch, opened) = tokio::select! {
                biased;
                closure = claim.ended() => return Err(Refusal::Closed(closure)),
                opened = opened => opened?,
            };
            let viewer = self.publish(&claim, &launch, (place, opened), opening, true);
            let viewer = viewer.await?;
            return Ok(viewer.expect("a resume publishes to its opener"));
        }
    }

    /// Publish what `claim` opened, with its opener as a viewer of it if `viewed` says
    /// so. One the owner no longer lets be published is shut down and closed, and
    /// refused with why.
    async fn publish(
        &self,
        claim: &Claim,
        launch: &Launch,
        (place, opened): (PlaceKind, OpenedSession),
        opening: Opening,
        viewed: bool,
    ) -> Result<Option<Viewer>, Refusal> {
        let OpenedSession {
            session,
            extension,
            approvals,
            asked,
        } = opened;
        let titles = extension.views().iter();
        let facts = ViewerFacts {
            id: session.id(),
            root: session.root_agent().clone(),
            catalog: Arc::new(super::catalog(launch, place, launch.root_modes())),
            attendance: opening.attendance(),
            blocked: launch.blocked.clone(),
            views: titles.map(|title| (*title).to_owned()).collect(),
        };
        let posts = session.store().posts();
        let asked = asked.map(|asked| Broker::attend(posts, asked, approvals));
        let open = Arc::new(Open {
            host: self.0.host.clone(),
            place,
            sessions: launch.product.sessions.clone(),
            session,
            extension,
            facts,
            opening,
            begun: OnceCell::new(),
            asked,
            pages: Pages::default(),
            ending: claim.ending(),
            woken: Notify::new(),
        });
        match claim.publish(open.clone(), viewed) {
            Ok(viewer) => Ok(viewer),
            Err(closure) => {
                let _ = open::shut(&open.session).await;
                Err(Refusal::Closed(closure))
            }
        }
    }

    pub(super) fn host(&self) -> &dyn Host {
        &*self.0.host
    }

    pub(super) async fn row(&self, kept: Kept) -> Option<SessionRow> {
        let Kept {
            session: id,
            product,
            schema,
            site,
        } = kept;
        let root = self.0.host.sessions();
        let live = self.0.open.live(id);
        let held = async {
            if live.is_some() || self.0.open.holds(id) {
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
                Some(session) => Ok(session.store().read(crate::session::CoreState::summary)),
                None => SessionStore::summary(root, id, &product, schema).await,
            }
        };
        let (summary, held) = tokio::join!(summary, held);
        let summary = summary.ok()?;
        Some(SessionRow {
            id,
            product,
            site,
            summary,
            held,
        })
    }
}

/// Shut `session` down and remove it from `sessions`, its journal and files with it:
/// nothing would ever reach it again.
async fn discard(session: SessionHandle, sessions: &Path) {
    let _ = open::shut(&session).await;
    let directory = sessions.join(session.id().to_string());
    drop(session);
    let _ = tokio::fs::remove_dir_all(directory).await;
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

    pub(super) fn session(&self) -> &SessionHandle {
        &self.open().session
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
    use skyhook_display::config::mode::ModeName;
    use skyhook_display::interaction::{ApprovalMode, ApprovalReply};
    use skyhook_display::product::Required;
    use skyhook_display::product::page::Page;
    use skyhook_display::provider::model::ModelRef;
    use skyhook_display::session::{AgentActivity, ObservedActivity, RuntimeEvent, SessionPhase};
    use skyhook_display::tool::policy::{
        Capability, CapabilitySet, ModeCapabilities, Requires, UnknownCapability,
    };
    use skyhook_display::{Draft, DraftCatalog, Inspect, List, Missed, Shutdown, Title};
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
            place,
            attendance: Attended,
            blocked: ModeCapabilities::empty(),
        };
        bounded(sessions.call(draft)).await.unwrap()
    }

    /// A new session in the place the first product of `sessions` is offered in, opened
    /// as its catalog selects its root.
    pub(in crate::display) async fn opening(sessions: &Sessions) -> Opening {
        let drafted = catalog(sessions).await;
        let catalog = &drafted.catalog;
        let place = match catalog.place {
            PlaceKind::Own => Place::Own,
            PlaceKind::Scratch => Place::Scratch,
            PlaceKind::Machine => unreachable!("no fixture offers a machine"),
        };
        Opening::New {
            product: catalog.profile.host.clone(),
            place,
            scope: None,
            model: drafted.model.clone(),
            mode: None,
            approvals: None,
            mcp: catalog.default_mcp(),
            attendance: Attended,
            blocked: ModeCapabilities::empty(),
        }
    }

    /// The model and mode `viewer`'s root runs in, as its outline says.
    pub(in crate::display) async fn root_runs(viewer: &Viewer) -> (ModelRef, ModeName) {
        let outlined = bounded(viewer.call(skyhook_display::Outline))
            .await
            .unwrap();
        let mut agents = outlined.agents.agents.into_iter();
        let root = agents
            .find(|agent| agent.agent == viewer.facts().root)
            .unwrap();
        (root.outline.model, root.outline.mode.unwrap())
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
    /// asked to keep and keeps it once `gate` lets it, and admits each call once its
    /// `admission` does, if it has one. Each resume's launch tells `launching` and takes
    /// one of `launches`; its first `listed` once `listing` is armed tells `listed` and
    /// holds its thread until released.
    struct Gated {
        admission: Option<Arc<Admission>>,
        own: Own,
        place: Place,
        told: mpsc::UnboundedSender<SessionId>,
        gate: Semaphore,
        launching: Notify,
        launches: Semaphore,
        listing: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        listed: mpsc::UnboundedSender<()>,
    }

    impl Host for Gated {
        fn admit(&self) -> HostFuture<'_, ()> {
            Box::pin(async {
                if let Some(admission) = &self.admission {
                    admission.entered.notify_one();
                    admission.permits.acquire().await.unwrap().forget();
                }
                Ok(())
            })
        }

        fn launch<'a>(
            &'a self,
            _: &'a HostName,
            _: &'a Place,
        ) -> HostFuture<'a, (Startup, Hosting)> {
            Box::pin(async { Ok(self.own.started()) })
        }

        fn startup<'a>(&'a self, _: &'a HostName, _: PlaceKind) -> HostFuture<'a, Startup> {
            Box::pin(async { Ok(self.own.startup.clone()) })
        }

        fn resume(&self, _: SessionId) -> HostFuture<'_, Resumed<'_>> {
            Box::pin(async move {
                Ok(Resumed::Reopened {
                    product: self.own.startup.host.product.profile.host.clone(),
                    place: self.place.kind(),
                    launch: Box::pin(async {
                        self.launching.notify_one();
                        self.launches.acquire().await.unwrap().forget();
                        Ok(self.own.started())
                    }),
                })
            })
        }

        fn created<'a>(
            &'a self,
            session: SessionId,
            _: &'a HostName,
            _: &'a Place,
            _: &'a std::collections::BTreeSet<String>,
        ) -> HostFuture<'a, ()> {
            Box::pin(async move {
                let _ = self.told.send(session);
                self.gate.acquire().await.unwrap().forget();
                Ok(())
            })
        }

        fn kept(&self, one: Option<SessionId>) -> HostFuture<'_, Vec<Kept>> {
            self.own.kept(one)
        }

        fn sessions(&self) -> &Path {
            self.own.sessions()
        }

        fn listed(&self) {
            let held = self.listing.lock().unwrap().take();
            if let Some(held) = held {
                let _ = self.listed.send(());
                // Off the worker's core, so what this task spawned runs meanwhile.
                let _ = tokio::task::block_in_place(|| held.recv());
            }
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
        pub(in crate::display) entered: Notify,
        pub(in crate::display) permits: Semaphore,
    }

    /// The sessions of a [`Gated`] host of the scratch place under `root`, which admits
    /// each call as `admission` lets it.
    pub(in crate::display) fn admitting(root: &Path, admission: Arc<Admission>) -> Sessions {
        let host = Arc::new(gating(root, Some(admission)));
        let offered = vec![(skyhook(), PlaceKind::Scratch)];
        Sessions::hosted(host, offered, OpenSessions::default())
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
            launching: Notify::new(),
            launches: Semaphore::new(Semaphore::MAX_PERMITS),
            listing: std::sync::Mutex::new(None),
            listed: mpsc::unbounded_channel().0,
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

    /// A root whose connections wait, once `holding`, for a permit, telling of each.
    pub(in crate::display) struct HeldRoot {
        serving: Arc<crate::remote::ServingConnector>,
        pub(in crate::display) holding: std::sync::atomic::AtomicBool,
        pub(in crate::display) entered: Notify,
        pub(in crate::display) permits: Semaphore,
    }

    impl crate::remote::RootConnector for HeldRoot {
        fn connect(
            &self,
        ) -> futures_util::future::BoxFuture<
            '_,
            Result<crate::remote::Lent, crate::remote::ConnectorError>,
        > {
            Box::pin(async move {
                if self.holding.load(std::sync::atomic::Ordering::SeqCst) {
                    self.entered.notify_one();
                    self.permits.acquire().await.unwrap().forget();
                }
                self.serving.connect().await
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
        let connector = Arc::new(HeldRoot {
            serving: crate::remote::ServingConnector::serving(root),
            holding: Default::default(),
            entered: Notify::new(),
            permits: Semaphore::new(0),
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
            let Opening::New {
                product,
                scope,
                model,
                mode,
                approvals,
                mcp,
                ..
            } = opening(&sessions).await
            else {
                unreachable!("the fixture opens a new session")
            };
            let opening = Opening::New {
                product: other.unwrap_or(product),
                place: place.clone(),
                scope,
                model,
                mode,
                approvals,
                mcp,
                attendance: Attended,
                blocked: ModeCapabilities::empty(),
            };
            let refused = bounded(sessions.open(opening)).await.err();
            let refused = refused.unwrap_or_else(|| panic!("{place:?} opened"));
            assert!(matches!(refused, Refusal::NotOffered { .. }), "{refused:?}");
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
        assert!(sessions.call(List).await.unwrap().is_empty());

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
                place: PlaceKind::Own,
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

    /// A session deleted while it is being created is never published, and its deletion
    /// waits on nothing its host does to keep it: its creator is told it was deleted, its
    /// journal is closed for its files to be removed, and an open of it is refused.
    #[tokio::test]
    async fn a_session_deleted_as_it_is_created_is_never_published() {
        let root = tempfile::tempdir().unwrap();
        let mut hosted = gated(root.path(), 0);
        let opening = opening(&hosted.sessions).await;
        let sessions = hosted.sessions.clone();
        let creating = tokio::spawn(async move { sessions.open(opening).await });
        let session = bounded(hosted.told.recv()).await.unwrap();
        let _deleting = bounded(hosted.open.delete(session)).await;
        assert!(!locked(&hosted.kept, session).await);
        closed_for(bounded(creating).await.unwrap(), Closure::Deleted);
        let resumed = hosted.sessions.open(Opening::resume(session, Attended));
        closed_for(bounded(resumed).await, Closure::Deleted);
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
            connector.holding.store(!answering, SeqCst);
            let opening = opening(&sessions).await;
            let mut creating = Box::pin(sessions.open(opening));
            if answering {
                assert!((&mut creating).now_or_never().is_none());
            } else {
                tokio::select! {
                    _ = &mut creating => panic!("its root has not answered"),
                    () = bounded(connector.entered.notified()) => {}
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
        let refused = crate::agent::QueuedPrompt {
            text: "oversized".into(),
            attachments: crate::tests::over_limit_images().await,
            ..Default::default()
        };
        let seen = viewer.session().store().revision();
        bounded(
            viewer
                .session()
                .enqueue_prompts(vec![refused], skyhook_display::agent::Seen::At(seen)),
        )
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

    /// A viewer that joins a session nobody views, as its work settles, keeps it open
    /// whichever comes first: the session closes only once that viewer leaves too.
    #[tokio::test]
    async fn a_viewer_joining_as_an_idle_session_would_close_keeps_it_open() {
        let root = tempfile::tempdir().unwrap();
        let hosted = gated(root.path(), Semaphore::MAX_PERMITS);
        let first = new(&hosted.sessions).await;
        let session = first.facts().id;
        let store = first.session().store().clone();
        let mut shown = first.observe().await.unwrap().updates;
        // A command asking approval keeps a job open: the session is not settled.
        let ran = command(&first);
        let (prompt, _) = asked(&mut shown).await;
        let snapshot = store.observe().snapshot;
        let jobs: Vec<_> = snapshot.jobs.keys().copied().collect();
        let busy = snapshot.activity.iter();
        let busy = busy.filter(|(_, activity)| activity.state.is_busy());
        let busy: Vec<_> = busy.map(|(agent, _)| agent.clone()).collect();
        drop((shown, first));
        // The keeper follows the session's work with nobody viewing it.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let joined = hosted.sessions.open(Opening::resume(session, Attended));
        let joined = joined.now_or_never().expect("joining waits for nothing");
        let joined = joined.unwrap();
        store.post(RuntimeEvent::JobsUnheld(jobs));
        for agent in busy {
            let activity = Some(ObservedActivity {
                state: AgentActivity::Idle,
                since: 0,
                queued: Vec::new(),
                held: false,
            });
            store.post(RuntimeEvent::Activity { agent, activity });
        }
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        joined.call(Title).await.unwrap();
        assert!(joined.session().phase().runs());
        let denied = joined.call(approval(prompt, ApprovalReply::Deny));
        bounded(denied).await.unwrap();
        assert!(refused(ran).await);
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

    /// A session's approval mode lasts while it is loaded: once a session nobody views
    /// has settled and closed, it opens again in its configured mode.
    #[tokio::test]
    async fn the_approval_mode_is_forgotten_with_the_unload() {
        let root = tempfile::tempdir().unwrap();
        let hosted = gated(root.path(), Semaphore::MAX_PERMITS);
        let viewer = new(&hosted.sessions).await;
        let session = viewer.facts().id;
        let allow = skyhook_display::SetApprovals {
            mode: ApprovalMode::Allow,
        };
        bounded(viewer.call(allow)).await.unwrap();
        assert_eq!(approvals(&viewer).await, Some(ApprovalMode::Allow));
        drop(viewer);
        unlocked(&hosted.kept, session).await;
        let reopened = hosted.sessions.open(Opening::resume(session, Attended));
        let reopened = bounded(reopened).await.unwrap();
        assert_eq!(approvals(&reopened).await, Some(ApprovalMode::Ask));
        reopened.session().shutdown().await.unwrap();
    }

    /// A new session its host refuses to keep is refused, and its journal and files
    /// are removed.
    #[tokio::test]
    async fn a_session_its_host_does_not_keep_is_removed() {
        use skyhook_display::identity::HostName;
        struct Unkept(Own);
        impl Host for Unkept {
            fn launch<'a>(
                &'a self,
                product: &'a HostName,
                place: &'a Place,
            ) -> HostFuture<'a, (Startup, Hosting)> {
                self.0.launch(product, place)
            }
            fn startup<'a>(
                &'a self,
                product: &'a HostName,
                place: PlaceKind,
            ) -> HostFuture<'a, Startup> {
                self.0.startup(product, place)
            }
            fn resume(&self, id: SessionId) -> HostFuture<'_, Resumed<'_>> {
                self.0.resume(id)
            }
            fn created<'a>(
                &'a self,
                _: SessionId,
                _: &'a HostName,
                _: &'a Place,
                _: &'a std::collections::BTreeSet<String>,
            ) -> HostFuture<'a, ()> {
                Box::pin(async { Err(Refusal::Said("not kept".to_owned())) })
            }
            fn kept(&self, one: Option<SessionId>) -> HostFuture<'_, Vec<Kept>> {
                self.0.kept(one)
            }
            fn sessions(&self) -> &Path {
                self.0.sessions()
            }
        }
        let root = tempfile::tempdir().unwrap();
        let startup = startup(root.path(), &test_config().into_runtime().unwrap());
        let hosting = hosting(root.path());
        let host = Arc::new(Unkept(Own { startup, hosting }));
        let (open, offered) = (OpenSessions::default(), vec![(skyhook(), PlaceKind::Own)]);
        let sessions = Sessions::hosted(host, offered, open);
        let refused = bounded(sessions.open(opening(&sessions).await))
            .await
            .err()
            .unwrap();
        assert_eq!(refused, Refusal::Said("not kept".to_owned()));
        let kept = std::fs::read_dir(root.path().join("kept")).unwrap();
        assert_eq!(kept.count(), 0);
    }

    /// A draft's catalog is what its opening would be offered: a mode lists none of what
    /// it blocks, nobody attending is offered no approval mode, and a product or place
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
            place: PlaceKind::Own,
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
        let batch = bounded(sessions.call(draft(Attendance::Batch, &blocked)));
        let batch = batch.await.unwrap();
        assert!(!lists(&batch.catalog) && batch.catalog.approvals.is_none());
        // Either may be opened in every mode; a new root in one may ask only where someone
        // attends it.
        let asks = |catalog: &skyhook_display::Catalog| {
            let modes = catalog.modes.values();
            Vec::from_iter(modes.map(|mode| mode.new_root.contains(&Capability::Interactive)))
        };
        let (attending, batching) = (&attended.catalog, &batch.catalog);
        assert!(attending.modes.len() > 1 && !asks(attending).contains(&false));
        assert!(batching.modes.keys().eq(attending.modes.keys()));
        assert!(!asks(batching).contains(&true));
        let elsewhere = Draft {
            place: PlaceKind::Scratch,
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
            assert!(offered.clone().eq([&other]), "{:?}", facts.catalog.modes);
            assert!(offered.eq(viewer.session().modes()));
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
        if let Opening::New { model, .. } = &mut stale {
            *model = gone.clone();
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
                value: Cell::from(id.to_string()),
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
            place: PlaceKind::Own,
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
        let rows = bounded(sessions.call(List)).await.unwrap();
        let row = |id| rows.iter().find(|row: &&SessionRow| row.id == id).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(row(free).held, Held::Free);
        assert_eq!(row(elsewhere).held, Held::Elsewhere);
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
            let rows = bounded(sessions.call(List)).await.unwrap();
            let row = rows.into_iter().find(|row| row.id == id).unwrap();
            row.summary.turn
        };
        assert_eq!(turn().await, RootTurn::Working);
        bounded(viewer.call(skyhook_display::Interrupt))
            .await
            .unwrap();
        bounded(answered).await.unwrap().unwrap_err();
        let interrupted = RootTurn::Stopped(skyhook_display::session::TurnFailure::Interrupted);
        assert_eq!(turn().await, interrupted);
        viewer.session().shutdown().await.unwrap();
    }

    /// A claim lets go only of its own opening: an opener still holding its claim as it
    /// tells its host it published leaves alone the opening of another opener that
    /// claimed the session once what it published closed, which then opens it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_old_claim_leaves_a_new_opening_alone() {
        let root = tempfile::tempdir().unwrap();
        let (listed, mut heard) = mpsc::unbounded_channel();
        let host = Arc::new(Gated {
            gate: Semaphore::new(Semaphore::MAX_PERMITS),
            launches: Semaphore::new(1),
            listed,
            ..gating(root.path(), None)
        });
        let offered = vec![(skyhook(), PlaceKind::Scratch)];
        let sessions = Sessions::hosted(host.clone(), offered, OpenSessions::default());
        let id = close(&new(&sessions).await).await;
        unlocked(host.sessions(), id).await;
        let (release, held) = std::sync::mpsc::channel();
        *host.listing.lock().unwrap() = Some(held);
        let opener = sessions.clone();
        let old = tokio::spawn(async move { opener.open(Opening::resume(id, Attended)).await });
        bounded(heard.recv()).await.unwrap();
        bounded(host.launching.notified()).await;
        let joined = bounded(sessions.open(Opening::resume(id, Attended))).await;
        let joined = joined.unwrap();
        assert_eq!(joined.entry(), Entry::Joined);
        bounded(joined.call(Shutdown)).await.unwrap();
        drop(joined);
        let opener = sessions.clone();
        let new = tokio::spawn(async move { opener.open(Opening::resume(id, Attended)).await });
        bounded(host.launching.notified()).await;
        release.send(()).unwrap();
        bounded(old).await.unwrap().unwrap();
        host.launches.add_permits(1);
        let viewer = bounded(new).await.unwrap().unwrap();
        assert_eq!(viewer.entry(), Entry::Launched);
        viewer.session().shutdown().await.unwrap();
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
        let title = skyhook_display::SetTitle {
            title: "run it".into(),
        };
        bounded(viewer.call(title)).await.unwrap();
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
}
