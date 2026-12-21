//! The session store: opening, creating and locking a session, and the write, read
//! and wait API every change goes through.

use skyhook_display::product::Presentation;
use std::{
    fs::OpenOptions as StdOpenOptions,
    path::{Path, PathBuf},
    sync::Arc,
};

use super::{
    Command, CoreState, ExtensionDb, JobRow, Plan, Reads, Schema, SessionError, SharedDb, Wait,
    core, db, schema::Format,
};
use crate::db::DbError;
use crate::session::observation::Sent;
use crate::target::TargetRegistry;
use futures_util::StreamExt;
use skyhook_base::blocking;
use skyhook_base::job::JobId;
use skyhook_config::target::Revisions;
use skyhook_config::target::TargetRef;
use skyhook_display::Change;
use skyhook_display::config::mode::{Edition, ModeName};
use skyhook_display::identity::{AgentId, HostName, SessionId};
use skyhook_display::session::FirstPrompt;
use skyhook_display::session::{
    EventRecord, RecordSeq, RequestSeq, SessionEvent, SessionPhase, SessionSummary, SessionTitle,
};
use skyhook_display::tool::policy::{Capability, ModeCapabilities, PermissionUse, ResourceId};
use skyhook_worker::fs::spill::SpillFile;

pub(super) const DATABASE_FILE: &str = "session.db";

const LOCK_FILE: &str = "lock";

pub(super) struct SessionLock(pub(super) std::fs::File);

impl Drop for SessionLock {
    fn drop(&mut self) {
        // Ownership ends with the store, not with a transient fork-inherited fd.
        let _ = self.0.unlock();
    }
}

/// How long an open waits before its one retry of a held lock: `is_open` holds
/// it shared for an instant, which must not make an open fail.
const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(50);

fn lock_session(directory: &Path, id: SessionId) -> Result<SessionLock, SessionError> {
    let lock = StdOpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join(LOCK_FILE))?;
    lock.try_lock()
        .or_else(|_| {
            std::thread::sleep(LOCK_RETRY);
            lock.try_lock()
        })
        .map_err(|_| SessionError::AlreadyOpen(id))?;
    Ok(SessionLock(lock))
}

enum Opening {
    Create(HostName, Schema),
    /// A saved session the product made, of the schema.
    Existing(HostName, Schema),
}

pub(super) struct StoreInner {
    pub(super) host: HostName,
    pub(super) shared: Arc<core::Shared>,
    pub(super) db: SharedDb,
    pub(super) journal: Journal,
    pub(super) core: core::Core,
    pub(super) extension: Option<ExtensionDb>,
}

#[derive(Clone)]
pub struct SessionStore {
    pub(super) inner: Arc<StoreInner>,
}

/// Tells those who follow a job when a run of it captured output. It keeps nothing of
/// the session alive.
#[derive(Clone)]
pub(crate) struct OutputChanges(std::sync::Weak<core::Shared>);

impl SessionStore {
    /// What tells, from now on, each time `job`'s output or state may have changed.
    pub(crate) fn follow(
        &self,
        job: skyhook_base::job::JobId,
    ) -> tokio::sync::watch::Receiver<u64> {
        self.inner.shared.observed().follow(job)
    }

    /// One who [followed](Self::follow) `job` is gone, with what told it.
    pub(crate) fn unfollow(&self, job: skyhook_base::job::JobId) {
        self.inner.shared.observed().unfollow(job);
    }
}

impl OutputChanges {
    /// `run` captured output that is now readable.
    pub(crate) fn changed(&self, crate::job::Run(job, _): crate::job::Run) {
        if let Some(shared) = self.0.upgrade() {
            shared.observed().changed(job);
        }
    }

    /// `capture`'s target told of the `latest` of the stream it is keeping, which
    /// replaces what it told before; none once the capture is finished or gone.
    pub(crate) fn latest(&self, capture: i64, latest: Option<LiveTail>) {
        if let Some(shared) = self.0.upgrade() {
            let mut observed = shared.observed();
            match latest {
                Some(latest) => observed.latest.insert(capture, latest),
                None => observed.latest.remove(&capture),
            };
        }
    }

    /// The latest of each capture whose target is keeping its stream.
    pub(crate) fn following(&self) -> std::collections::HashMap<i64, LiveTail> {
        let shared = self.0.upgrade();
        shared.map_or_else(Default::default, |shared| shared.observed().latest.clone())
    }
}

/// The latest of a stream its target keeps in a file while its command runs: what
/// the target counted of it so far, and its last bytes. The capture's rows hold its
/// first bytes, and what lies between is on the target until the command ends.
#[derive(Clone)]
pub(crate) struct LiveTail {
    pub extent: db::CaptureExtent,
    pub text: Arc<str>,
}

/// The files the session's runs had their targets create in their spill directories,
/// each with the route its run reached that target along. They are the session's own
/// output: reading one needs no approval wherever that route still reaches, every
/// target on it defined as it was then.
#[derive(Default)]
pub(crate) struct OwnSpills(std::collections::HashMap<ResourceId, Revisions>);

impl OwnSpills {
    /// Those the journal's rows hold, each as its route and its path's components.
    pub(super) fn opened(files: Vec<(Revisions, Vec<String>)>) -> Self {
        let mut own = Self::default();
        for (route, components) in files {
            own.own(route, components);
        }
        own
    }

    /// The file at `components` on the machine `route` ends at, the root when it
    /// names no target.
    fn own(&mut self, route: Revisions, components: Vec<String>) {
        let target = (route.last()).map_or(TargetRef::Root, |(name, _)| name.clone().into());
        self.0
            .insert(ResourceId::Path { target, components }, route);
    }

    /// Whether `permission` reads one of them on the route `targets` still define
    /// as its run reached it.
    pub(crate) fn covers(&self, permission: &PermissionUse, targets: &TargetRegistry) -> bool {
        permission.capability == Capability::Read
            && (self.0.get(&permission.resource)).is_some_and(|route| targets.stands(route))
    }
}

/// The committed journal, read by index: what the core reads back of the jobs it
/// no longer holds. Each read runs in one snapshot of what was committed.
#[derive(Clone)]
pub(crate) struct Journal {
    pub(super) session: SessionId,
    pub(super) reads: Reads,
}

impl Journal {
    /// The status rows of those of `jobs` that exist, in id order.
    pub(crate) fn jobs(&self, jobs: &[JobId]) -> Result<Vec<JobRow>, SessionError> {
        let session = self.session;
        Ok(self
            .reads
            .read(|db| db::job_rows(db, session, jobs, None))?)
    }

    /// The records `agent`'s contract is journaled in, as its loop starts: those of
    /// the `profiled` and `granted` entries and the agent model `context` its state names.
    pub(super) fn agent(
        &self,
        agent: &AgentId,
        entries: [RecordSeq; 2],
        context: Option<RecordSeq>,
    ) -> Result<Option<db::AgentRecords>, SessionError> {
        let session = self.session;
        Ok(self
            .reads
            .read(|db| db::agent(db, session, agent, entries, context))?)
    }
}

/// The state the journal in `db` opens to, as its rows hold it.
pub(super) fn open_state(
    db: &crate::db::Db,
    id: SessionId,
    presentation: Presentation,
) -> Result<(CoreState, core::Observed), SessionError> {
    let opening = db::opening(db, id, presentation)?;
    core::CoreState::open(db::counters(db)?, opening, presentation)
}

/// `work` for the core, run once `jobs` are held, in the same call.
fn held<T, E: From<SessionError>>(
    jobs: impl IntoIterator<Item = JobId>,
    work: impl FnOnce(&mut core::Writer) -> Result<T, E> + Send + 'static,
) -> impl FnOnce(&mut core::Writer) -> Result<T, E> + Send + 'static {
    let jobs: Vec<_> = jobs.into_iter().collect();
    move |writer| {
        writer.hold(jobs)?;
        work(writer)
    }
}

/// Reads the responses a session's observers are told changed; see
/// [`skyhook_display::session::RuntimeEvent::ResponseChanged`]. It keeps nothing of the
/// session alive.
pub(crate) struct Responses(std::sync::Weak<core::Shared>);

impl Responses {
    /// How `request`'s response changed as it streamed for a viewer that holds `sent`
    /// of it: what streams next is news again. None once the response is gone, as its
    /// commit or its agent's next request lets go of it, which updates of their own tell
    /// observers, and none while the viewer holds all it would read.
    pub(crate) fn read(&self, request: &(AgentId, RequestSeq), sent: &mut Sent) -> Option<Change> {
        self.0.upgrade()?.observed().response(request, sent)
    }

    pub(crate) fn of(&self, agent: &AgentId, sent: &mut Sent) -> Vec<(RequestSeq, Change)> {
        let shared = self.0.upgrade();
        shared.map_or_else(Vec::new, |shared| shared.observed().responses(agent, sent))
    }
}

/// Tells a session's observers of what the journal does not carry, as
/// [`SessionStore::post`] does. It keeps nothing of the session alive.
pub(crate) struct Posts(std::sync::Weak<core::Shared>);

impl Posts {
    pub(crate) fn post(&self, event: skyhook_display::session::RuntimeEvent) {
        if let Some(shared) = self.0.upgrade() {
            shared.post(event);
        }
    }
}

impl SessionStore {
    /// Read a session `host` made, of `schema`, without taking its lock; a live owner
    /// may keep writing.
    pub async fn read_records(
        root: &Path,
        id: SessionId,
        host: &HostName,
        schema: Schema,
    ) -> Result<Vec<Arc<EventRecord>>, SessionError> {
        let read = move |db: &crate::db::Db| db::decode_records(db, id, db::Entries::All);
        Self::read_only(root, id, host, schema, read).await
    }

    /// The sessions stored under `root`: every entry named as a session id. A missing
    /// root holds none.
    pub async fn ids(root: &Path) -> std::io::Result<Vec<SessionId>> {
        let mut entries = match tokio::fs::read_dir(root).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut ids = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            ids.extend(
                entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<SessionId>().ok()),
            );
        }
        Ok(ids)
    }

    /// `read` of each of `sessions`, as the reads finish, a few overlapping.
    pub async fn read_each<S, T, F: Future<Output = T>>(
        sessions: impl IntoIterator<Item = S>,
        read: impl FnMut(S) -> F,
    ) -> Vec<T> {
        // Each read holds what one session's read takes.
        const CONCURRENT_READS: usize = 4;
        let reads = futures_util::stream::iter(sessions).map(read);
        reads.buffer_unordered(CONCURRENT_READS).collect().await
    }

    /// Whether a store, in this process or another, holds the session open. The
    /// probe shares the lock for an instant; an open racing it waits that out.
    pub async fn is_open(root: &Path, id: SessionId) -> Result<bool, SessionError> {
        let path = root.join(id.to_string()).join(LOCK_FILE);
        blocking(move || {
            let lock = match StdOpenOptions::new().read(true).open(&path) {
                Ok(lock) => lock,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            match lock.try_lock_shared() {
                Ok(()) => {
                    lock.unlock()?;
                    Ok(false)
                }
                Err(std::fs::TryLockError::WouldBlock) => Ok(true),
                Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
            }
        })
        .await
    }

    /// What no agent of a session `host` made, of `schema`, is granted, and where `ran`
    /// asks, the mode its root runs in as it recorded it: read without decoding the session
    /// or taking its lock unless it first needs an upgrade.
    pub(crate) async fn reopening(
        root: &Path,
        id: SessionId,
        host: &HostName,
        schema: Schema,
        ran: bool,
    ) -> Result<(ModeCapabilities, Option<(ModeName, Edition)>), SessionError> {
        let read = move |db: &crate::db::Db| {
            let mode = ran.then(|| db::root_mode(db)).transpose()?.flatten();
            Ok((db::blocked(db)?, mode))
        };
        let probe = move |db: &crate::db::Db, format| match format {
            Format::Current => read(db).map(Some),
            Format::Earlier(_) => Ok(None),
        };
        if let Some(state) = Self::probe(root, id, host, schema, probe).await? {
            return Ok(state);
        }
        // Launch needs current projections before it can prepare the product. Upgrade
        // under the same ownership lock as an ordinary open, without starting the core.
        let (directory, host) = (root.join(id.to_string()), host.clone());
        blocking(move || {
            let _lock = lock_session(&directory, id)?;
            let db = schema.open(&directory.join(DATABASE_FILE), id, &host)?;
            Ok(read(&db)?)
        })
        .await
    }

    /// A session list row of a session `host` made, of `schema`, without decoding the
    /// session or taking its lock.
    pub async fn summary(
        root: &Path,
        id: SessionId,
        host: &HostName,
        schema: Schema,
    ) -> Result<SessionSummary, SessionError> {
        let read = move |db: &crate::db::Db| Ok(db::summary(db, schema.presentation(), false)?.0);
        Self::read_only(root, id, host, schema, read).await
    }

    /// [`summary`](Self::summary), with the first text the session's
    /// root was sent, which a search finds the session by.
    pub async fn found(
        root: &Path,
        id: SessionId,
        host: &HostName,
        schema: Schema,
    ) -> Result<(SessionSummary, Option<FirstPrompt>), SessionError> {
        let read = move |db: &crate::db::Db| db::summary(db, schema.presentation(), true);
        Self::read_only(root, id, host, schema, read).await
    }

    /// An ephemeral local list row, including an earlier session the user can resume
    /// to upgrade. Its partial row must not replace an indexed summary.
    pub(crate) async fn discover(
        root: &Path,
        id: SessionId,
        host: &HostName,
        schema: Schema,
        prompts: bool,
    ) -> Result<(SessionSummary, Option<FirstPrompt>), SessionError> {
        Self::probe(root, id, host, schema, move |db, format| match format {
            Format::Current => db::summary(db, schema.presentation(), prompts),
            Format::Earlier(_) => db::candidate(db, prompts),
        })
        .await
    }

    /// Run `read` against one snapshot of a session `host` made, of `schema`, that may
    /// not be open here.
    pub(super) async fn read_only<T: Send + 'static>(
        root: &Path,
        id: SessionId,
        host: &HostName,
        schema: Schema,
        read: impl FnOnce(&crate::db::Db) -> Result<T, DbError> + Send + 'static,
    ) -> Result<T, SessionError> {
        Self::probe(root, id, host, schema, move |db, format| {
            format.current()?;
            read(db)
        })
        .await
    }

    async fn probe<T: Send + 'static>(
        root: &Path,
        id: SessionId,
        host: &HostName,
        schema: Schema,
        read: impl FnOnce(&crate::db::Db, Format) -> Result<T, DbError> + Send + 'static,
    ) -> Result<T, SessionError> {
        let (path, host) = (root.join(id.to_string()).join(DATABASE_FILE), host.clone());
        blocking(move || {
            if !path.is_file() {
                return Err(SessionError::NotFound(id));
            }
            crate::db::Own::new(path, db::opener()).read(|db| {
                let format = schema.inspect(db, id, &host)?;
                Ok(read(db, format)?)
            })
        })
        .await
    }

    /// A new session of `host`, holding `schema`, kept as `id`.
    pub(crate) async fn create(
        root: &Path,
        id: SessionId,
        host: HostName,
        schema: Schema,
    ) -> Result<Self, SessionError> {
        let root = root.to_owned();
        blocking(move || {
            std::fs::create_dir_all(&root)?;
            let directory = root.join(id.to_string());
            std::fs::create_dir(&directory)?;
            // Only this creation owns the directory until the core takes over
            // removing a session that journaled nothing.
            let opening = Opening::Create(host, schema);
            Self::start(id, directory.clone(), opening).inspect_err(|_| {
                let _ = std::fs::remove_dir_all(directory);
            })
        })
        .await
    }

    pub async fn open(
        root: &Path,
        id: SessionId,
        host: &HostName,
        schema: Schema,
    ) -> Result<Self, SessionError> {
        let (directory, opening) = (
            root.join(id.to_string()),
            Opening::Existing(host.clone(), schema),
        );
        blocking(move || Self::start(id, directory, opening)).await
    }

    fn start(id: SessionId, directory: PathBuf, opening: Opening) -> Result<Self, SessionError> {
        let existing = matches!(opening, Opening::Existing(..));
        let path = directory.join(DATABASE_FILE);
        if existing && !path.is_file() {
            return Err(SessionError::NotFound(id));
        }
        // Acquire ownership before opening a potentially active database.
        let lock = lock_session(&directory, id)?;
        let log = Arc::new(db::Log::of(&path));
        let (db, host, schema) = match opening {
            Opening::Create(host, schema) => (schema.create(&path)?, host, schema),
            Opening::Existing(host, schema) => {
                let db = schema.open(&path, id, &host)?;
                (db, host, schema)
            }
        };
        let db = SharedDb::new(db, log);
        // Before the first append the bare image holds only dictionaries. Product
        // initialization runs its own SQL, so read its result as on a reopen.
        let (mut state, observed) = if !existing && schema.extension().is_none() {
            (
                CoreState::empty(schema.presentation()),
                core::Observed::default(),
            )
        } else {
            // Read the state in the cleanup transaction, not one snapshot per query.
            // No sync needed: what a crash undoes, the next open removes again.
            let restore = |db: &crate::db::Db| -> Result<_, SessionError> {
                let opened = open_state(db, id, schema.presentation())?;
                db::remove_staged(db)?;
                Ok(opened)
            };
            db.write(restore).map_err(|error| match error {
                db::WriteError::Refused(error) => error,
                db::WriteError::Unconfirmed(error) => SessionError::from(error),
            })?
        };
        // A reopened session runs nothing until something changes it.
        if existing {
            state.set_phase(SessionPhase::Viewing);
        }
        // The core reads on a connection of its own, so that it never waits behind
        // other reads.
        let pool = crate::db::ReadPool::new(path.clone(), db::opener());
        let own = crate::db::Own::new(path, db::opener());
        let reads = Reads::Pool(Arc::new(pool), schema.latest());
        let core_reads = Reads::Own(Arc::new(own), schema.latest());
        let state = (state, observed);
        let core_journal = Journal {
            session: id,
            reads: core_reads,
        };
        let connections = (db.clone(), core_journal);
        let identity = (id, directory, schema);
        let (shared, core) = core::Core::start(identity, state, connections, Some(lock))?;
        let extension = schema
            .extension()
            .map(|_| ExtensionDb::new(shared.clone(), db.clone(), reads.clone()));
        let journal = Journal { session: id, reads };
        let inner = Arc::new(StoreInner {
            host,
            shared,
            db,
            journal,
            core,
            extension,
        });
        Ok(Self { inner })
    }

    pub fn id(&self) -> SessionId {
        self.inner.shared.id
    }

    /// The tables of the extension this session was opened with, if any.
    pub fn extension(&self) -> Option<&ExtensionDb> {
        self.inner.extension.as_ref()
    }

    /// The host that created this session; opening it never changes its origin.
    pub fn host(&self) -> &HostName {
        &self.inner.host
    }

    /// The session's live part and the updates after it, without a gap between
    /// them. It copies nothing of the history, which pages read.
    pub fn observe(&self) -> crate::session::Observation {
        self.observing(|_| ()).0
    }

    /// [`observe`](Self::observe), with what a viewer sent the snapshot holds of each
    /// response streaming in it.
    pub(crate) fn observe_streams(&self) -> (crate::session::Observation, Sent) {
        self.observing(core::Observed::seeded)
    }

    fn observing<T>(
        &self,
        also: impl FnOnce(&core::Observed) -> T,
    ) -> (crate::session::Observation, T) {
        let shared = &self.inner.shared;
        // The core publishes only under the state's write lock, and posts take
        // only `observed`: subscribing under both, then copying the committed
        // state before the read lock drops, leaves every update either in the
        // snapshot or after it.
        let state = shared.read();
        let (posted, also, updates) = {
            let mut observed = shared.observed();
            let also = also(&observed);
            (observed.posted(), also, shared.events.subscribe())
        };
        let mut snapshot = state.snapshot(posted);
        drop(state);
        snapshot.read_phase();
        (crate::session::Observation { snapshot, updates }, also)
    }

    /// What the session publishes to its observers from now on, with no snapshot of what
    /// it holds.
    pub(crate) fn published(
        &self,
    ) -> tokio::sync::broadcast::Receiver<skyhook_display::session::ObservedEvent> {
        self.inner.shared.events.subscribe()
    }

    /// The committed journal, read by index.
    pub(crate) fn journal(&self) -> Journal {
        self.inner.journal.clone()
    }

    /// The revision of the newest update a snapshot folds.
    pub fn revision(&self) -> u64 {
        self.inner.shared.observed().revision()
    }

    /// Fold and publish an update the journal does not carry. Nothing the core
    /// plans reads these views, so they wait neither behind its commands nor
    /// behind readers of its state, only on the observation's lock: a commit holds
    /// it from its records' fold into these views to their publication, after COMMIT.
    pub(crate) fn post(&self, event: skyhook_display::session::RuntimeEvent) {
        self.inner.shared.post(event);
    }

    /// Fold `event`, streamed for `agent`'s `request`, as [`post`](Self::post) does.
    /// Observers are told the response changed once until one of them
    /// [reads it](Responses::read), however much streams meanwhile. Where the event ends
    /// the response, returns how long each of its reasoning items streamed as observers
    /// saw it, which its completion journals.
    pub(crate) fn stream(
        &self,
        agent: &AgentId,
        request: RequestSeq,
        event: skyhook_display::provider::protocol::ResponseEvent,
    ) -> Option<Vec<skyhook_display::provider::protocol::ReasoningSpan>> {
        self.inner.shared.stream((agent.clone(), request), event)
    }

    pub(crate) fn responses(&self) -> Responses {
        Responses(Arc::downgrade(&self.inner.shared))
    }

    /// The list row of the session, told from now on whenever what it shows beside its
    /// counters changes, with its counters as they then stand.
    pub(crate) fn listed(
        &self,
    ) -> tokio::sync::watch::Receiver<skyhook_display::session::SessionSummary> {
        self.inner.shared.listed.subscribe()
    }

    /// What [posts](Self::post) to the session's observers while the session lasts.
    pub(crate) fn posts(&self) -> Posts {
        Posts(Arc::downgrade(&self.inner.shared))
    }

    /// Read the core's state.
    pub(crate) fn read<T>(&self, read: impl FnOnce(&CoreState) -> T) -> T {
        read(&self.inner.shared.read())
    }

    /// Append one event; dropping this waiter does not cancel persistence.
    pub(crate) async fn append(
        &self,
        agent: AgentId,
        event: SessionEvent,
    ) -> Result<Arc<EventRecord>, SessionError> {
        Ok(self.append_all(vec![(agent, event)]).await?.remove(0))
    }

    /// Append several events committed in one transaction.
    pub(crate) async fn append_all(
        &self,
        events: Vec<(AgentId, SessionEvent)>,
    ) -> Result<Vec<Arc<EventRecord>>, SessionError> {
        let records = |_: &mut CoreState, records: &[Arc<EventRecord>]| records.to_vec();
        let plan = move |_: &CoreState| Ok(Plan::new(events, records));
        self.commit(Command::Journal, plan).await
    }

    /// Run `plan` on the core thread against the state it commits to, if the
    /// session's phase admits `command`; dropping this waiter does not cancel it.
    pub(crate) async fn commit<T: Send + 'static, E: From<SessionError> + Send + 'static>(
        &self,
        command: Command,
        plan: impl FnOnce(&CoreState) -> Result<Plan<T>, E> + Send + 'static,
    ) -> Result<T, E> {
        self.commit_on(None, command, plan).await
    }

    /// [`commit`](Self::commit) a plan that reads `jobs` by id: each is held first,
    /// as the journal leaves it, if it was ever created.
    pub(crate) async fn commit_on<T: Send + 'static, E: From<SessionError> + Send + 'static>(
        &self,
        jobs: impl IntoIterator<Item = JobId>,
        command: Command,
        plan: impl FnOnce(&CoreState) -> Result<Plan<T>, E> + Send + 'static,
    ) -> Result<T, E> {
        let run = move |writer: &mut core::Writer| writer.run(command, plan);
        self.inner.core.call(held(jobs, run)).await?
    }

    /// Change facts the journal does not record, in order with every commit.
    pub(crate) async fn live<T: Send + 'static>(
        &self,
        change: impl FnOnce(&mut CoreState) -> T + Send + 'static,
    ) -> T {
        let live = move |writer: &mut core::Writer| writer.change(change);
        let changed = self.inner.core.call(live).await;
        changed.expect("only a panicking change fails")
    }

    /// Change facts the journal does not record, behind every command queued
    /// before it, without waiting for the change.
    pub(crate) fn enqueue(&self, change: impl FnOnce(&mut CoreState) + Send + 'static) {
        self.inner.core.post(move |writer| writer.change(change));
    }

    /// Resolve once `wait` decides, as it reads the state when registered and
    /// after every change to what it declares, consuming what it decides on as
    /// it decides: its waiter must lose nothing by abandoning the reply. Refused
    /// as closed, or with its failure, once the session decides nothing more.
    /// The jobs it declares are held as it registers, so it first decides on
    /// their facts; one let go after is as it was then.
    pub(crate) async fn until<T: Send + 'static>(&self, wait: Wait<T>) -> Result<T, SessionError> {
        self.register(wait.jobs(), |_| (), |()| wait).await
    }

    /// [`until`](Self::until) the wait `wait` builds from what `first` returns,
    /// registered in the change that applies `first`, so it and every other wait
    /// first read the state as `first` leaves it, which holds the jobs it reads.
    pub(crate) async fn until_after<F: Send + 'static, T: Send + 'static>(
        &self,
        first: impl FnOnce(&mut CoreState) -> F + Send + 'static,
        wait: impl FnOnce(F) -> Wait<T> + Send + 'static,
    ) -> Result<T, SessionError> {
        self.register(Vec::new(), first, wait).await
    }

    /// Hold `jobs`, then register the wait `wait` builds from what `first` returns.
    async fn register<F: Send + 'static, T: Send + 'static>(
        &self,
        jobs: Vec<JobId>,
        first: impl FnOnce(&mut CoreState) -> F + Send + 'static,
        wait: impl FnOnce(F) -> Wait<T> + Send + 'static,
    ) -> Result<T, SessionError> {
        let (reply, outcome) = tokio::sync::oneshot::channel();
        let register = move |writer: &mut core::Writer| {
            writer.change(|state| {
                let first = first(state);
                state.wait(wait(first), reply);
            });
            Ok::<_, SessionError>(())
        };
        self.inner.core.call(held(jobs, register)).await??;
        match outcome.await {
            Ok(outcome) => Ok(outcome),
            Err(_) => Err(self.behind(|state| state.refusal()).await),
        }
    }

    /// Read the state behind the command that dropped a reply, which may not have
    /// moved the phase yet, as a command that panics drops it first; as it
    /// stands once the core has stopped.
    pub(crate) async fn behind<T: Send + 'static>(&self, read: fn(&CoreState) -> T) -> T {
        let behind = move |writer: &mut core::Writer| read(&writer.shared.read());
        let stopped = self.inner.core.call(behind).await;
        stopped.unwrap_or_else(|_| self.read(read))
    }

    /// Await accepted appends and report the failure that stopped the session,
    /// if its journal failed, without closing admission.
    pub(crate) async fn drain(&self) -> Result<(), SessionError> {
        // Its reply follows the sync of every commit queued before it.
        self.inner.core.call(|_| ()).await?;
        self.read(|state| state.failed())
    }

    /// The token whose cancellation stops everything the session runs, as its
    /// journal failing does.
    pub(crate) fn root(&self) -> crate::job::CancellationToken {
        self.inner.shared.root.clone()
    }

    /// Close behind every command queued before this, without waiting.
    pub(crate) fn close_soon(&self) {
        self.inner.core.post(|writer| drop(writer.close()));
    }

    /// Stop admission, wait out operations already queued, release the session
    /// for another open, and report the failure that stopped the session, if its
    /// journal failed. Retained handles, including output streams, can still read
    /// but can no longer write.
    pub async fn close(&self) -> Result<(), SessionError> {
        self.inner.core.call(core::Writer::close).await?
    }

    /// The title the session list shows: see [`SessionSummary::title`].
    pub async fn title(&self) -> Result<Option<SessionTitle>, SessionError> {
        self.snapshot(|db| Ok(db::title(db)?)).await
    }

    /// Run `read` against one snapshot of the committed session, off the async workers.
    pub(super) async fn snapshot<T: Send + 'static>(
        &self,
        read: impl FnOnce(&crate::db::Db) -> Result<T, SessionError> + Send + 'static,
    ) -> Result<T, SessionError> {
        let reads = self.reads();
        self.reads().hold(move || reads.read(read)).await
    }

    /// The entries that created those of `jobs` that `agent` created, with their
    /// creations, in id order.
    pub(crate) async fn job_creations(
        &self,
        jobs: Vec<JobId>,
        agent: &AgentId,
    ) -> Result<Vec<(RecordSeq, SessionEvent)>, SessionError> {
        let session = self.id();
        let read = move |db: &crate::db::Db, row| db::creations(db, session, &jobs, row);
        self.read_agent(agent, Vec::new(), read).await
    }

    /// Record where `run` keeps files of its output: on the machine its connection
    /// reached along `route`, each target on it at the revision that connection was
    /// admitted at, none for the session host. The files in `spilled`, which that
    /// machine created in its spill directory, are the session's own from then on,
    /// in this and every later opening. Rows the journal cannot take stop the
    /// session, as an append does.
    pub(crate) async fn keep(
        &self,
        run: crate::job::Run,
        route: Revisions,
        spilled: Vec<SpillFile>,
    ) -> Result<(), SessionError> {
        let keep = move |writer: &mut core::Writer| {
            writer.shared.read().admits(Command::Journal)?;
            writer.write(|db, _| Ok(db::keep(db, run, &route, &spilled)?))?;
            writer.change(|state| {
                for file in spilled {
                    state.spills.own(route.clone(), file.components);
                }
            });
            Ok(())
        };
        self.inner.core.call(keep).await?
    }

    /// The connection job output streams write through.
    pub(crate) fn outputs(&self) -> SharedDb {
        self.inner.db.clone()
    }

    /// Where reads that must not wait on the writer run.
    pub(crate) fn reads(&self) -> Reads {
        self.inner.journal.reads.clone()
    }

    /// What output streams tell observers through.
    pub(crate) fn output_changes(&self) -> OutputChanges {
        OutputChanges(Arc::downgrade(&self.inner.shared))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::tests::definition;
    use skyhook_config::target::TargetName;

    /// A failure installing a product's tables leaves the id free to create again.
    /// Once taken, a failed creation with that id leaves the journal intact.
    #[tokio::test]
    async fn a_failed_creation_removes_only_its_own_directory() {
        use crate::session::ProductImage;
        use crate::session::tests::{host, started};
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path();
        let id = crate::tests::new_id();
        let image = ProductImage::layered(
            "notes",
            "CREATE TABLE note(agent INTEGER REFERENCES agent(id)) STRICT;",
            &[],
        );
        // Foreign keys must already be enforced when the product seeds its tables,
        // before any agent has been journaled.
        let invalid = Schema::extended(image, |db, _| {
            db.execute("INSERT INTO note(agent) VALUES (1)", Vec::new())
                .map(drop)
        });
        let create = |schema| SessionStore::create(sessions, id, host(), schema);
        assert!(matches!(
            create(invalid).await,
            Err(SessionError::Database(DbError::Sql(
                libsql::Error::SqliteFailure(libsql::ffi::SQLITE_CONSTRAINT_FOREIGNKEY, _)
            )))
        ));
        let store = create(Schema::JOURNAL).await.unwrap();
        started(&store, sessions).await;
        store.close().await.unwrap();
        drop(store);
        assert!(create(Schema::JOURNAL).await.is_err());
        SessionStore::summary(sessions, id, &host(), Schema::JOURNAL)
            .await
            .unwrap();
    }

    /// What a session shows live of its agents' jobs and of a completed request, its
    /// reply and the mode it was made in whatever the agent changed to after, it shows
    /// alike once reopened from its journal, and the reply reads where it stands.
    #[tokio::test]
    async fn a_reopened_session_shows_its_jobs_and_requests_as_it_showed_them_live() {
        use crate::session::tests::{attempt, job_created, profile, requested};
        use skyhook_base::job::JobId;
        use skyhook_display::job::JobRole;
        use skyhook_display::provider::protocol::AssistantItem;
        use skyhook_display::session::{
            AttemptRef, CompletedOutcome, Message, ModeSelection, ModelPurpose, Page, RequestPhase,
        };
        let crate::tests::TestRuntime {
            root, store, agent, ..
        } = crate::tests::TestRuntime::new().await;
        let append = async |event| store.append(agent.clone(), event).await.unwrap().sequence;
        let moved = async |mode: &str| {
            let capabilities = skyhook_display::tool::policy::CapabilitySet::empty();
            let definition = skyhook_display::config::mode::Edition {
                capabilities: capabilities.clone().try_into().unwrap(),
                instructions: None,
                hint: None,
            };
            let mode = ModeSelection {
                name: mode.parse().unwrap(),
                definition: Some(definition),
            };
            append(SessionEvent::ModeChanged { mode, capabilities }).await;
        };
        let id = |id| JobId::new(id).unwrap();
        append(job_created(id(1), JobRole::Script)).await;
        for nested in [2, 4] {
            let mut nested = job_created(id(nested), JobRole::Tool);
            if let SessionEvent::JobCreated { spec, .. } = &mut nested {
                Arc::make_mut(spec).parent = Some(id(1));
            }
            append(nested).await;
        }
        append(job_created(id(3), JobRole::Tool)).await;
        moved("look").await;
        let context = crate::tests::model_context(ModelPurpose::Agent, profile());
        let context = append(SessionEvent::ModelContext { context }).await;
        let request = append(requested(context)).await.request();
        append(attempt(request, 1)).await;
        let items = vec![AssistantItem::text("text", 0, "done")];
        let message = append(SessionEvent::MessageCommitted {
            message: Message::Assistant(items),
        })
        .await;
        append(SessionEvent::ResponseCompleted {
            attempt: AttemptRef {
                request,
                attempt: 1,
            },
            message: message.message(),
            outcome: CompletedOutcome::Answer,
            reasoning: Vec::new(),
        })
        .await;
        moved("act").await;
        let live = store.observe().snapshot;
        let shown = live.requests.get(request).unwrap().clone();
        assert!(
            matches!(shown.phase, RequestPhase::Completed { reply: Some(reply), .. }
            if reply == message.message())
        );
        assert_eq!(
            shown.mode.as_ref().map(ToString::to_string).as_deref(),
            Some("look")
        );
        let (session, sessions) = (store.id(), root.path().join("sessions"));
        store.close().await.unwrap();
        drop(store);
        let reopened = crate::session::tests::reopen(&sessions, session).await;
        let replayed = reopened.observe().snapshot;
        assert_eq!(replayed.views.jobs, live.views.jobs);
        let tally = skyhook_display::session::JobTally { roots: 2, tools: 3 };
        assert_eq!(live.views.jobs.get(&agent), Some(&tally));
        let (read, _) = reopened
            .requests(&agent, Page::First.into(), 10)
            .await
            .unwrap();
        assert_eq!(read, [(request, shown)]);
        // The reply is read where it stands in its agent's transcript.
        let (page, at) = reopened.transcript_at(&agent, message, 1).await.unwrap();
        let (records, ordinal) = (at.records, at.first);
        assert_eq!(records[0].sequence, message);
        assert_eq!(page, Page::After(ordinal - 1));
    }

    /// Redefining the jump, not the destination, also changes where a spill is read.
    #[test]
    fn a_spill_is_not_owned_once_its_route_gains_a_hop() {
        let name = |name: &str| -> TargetName { name.parse().unwrap() };
        let registry = |via, revision| {
            let mut home = definition("home", ".", via);
            home.revision = revision;
            TargetRegistry::opened([
                definition("edge", ".", None),
                home,
                definition("behind", ".", Some("home")),
            ])
        };
        let before = registry(None, 1);
        let route = before.route(&name("behind")).unwrap().identity();
        let components = vec!["/".to_owned(), "spill".to_owned()];
        let spills = OwnSpills::opened(vec![(route, components.clone())]);
        let target = TargetRef::Named(name("behind"));
        let resource = ResourceId::Path { target, components };
        let read = PermissionUse::exact(Capability::Read, resource);
        assert!(spills.covers(&read, &before));
        assert!(!spills.covers(&read, &registry(Some("edge"), 2)));
    }
}
