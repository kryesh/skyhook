//! The session core: one thread per open session owns the only writer and the
//! state folded from the journal. Commands run on it in order, so an append is
//! validated against the state it applies to, and applied and published before
//! the next command runs. The commands queued together form a group whose commits
//! one sync makes durable: once one of them commits, what they defer and their
//! replies wait for it.
use std::{
    sync::{Arc, Mutex, PoisonError, RwLock},
    task::{Context, Poll, Wake, Waker},
    time::Instant,
};

use chrono::Utc;
use tokio::sync::{broadcast, oneshot, watch};

use super::{Schema, SessionError, blob::Attachments, db, store::SessionLock, todo::StateTodos};
use crate::target::TargetDefinition;
use skyhook_base::job::JobId;
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::provider::protocol::{Completion, ReasoningSpan, ResponseEvent};
use skyhook_display::session::{
    EventRecord, Message, RecordSeq, SessionEvent, SessionPhase, UserPart,
};
use skyhook_display::session::{ObservedEvent, RuntimeEvent};

pub(super) type StreamEnd = (Completion, Vec<ReasoningSpan>);

mod phase;
use phase::Dated;
pub(crate) use phase::{Command, refusal};
mod listed;
use listed::Listed;
mod state;
pub(crate) use state::CoreState;
pub(super) use state::{Counters, Observed};
mod waits;
pub(crate) use waits::{Dirty, Key, Wait};

/// What a command journals in one transaction, what it saves with those entries,
/// and what it changes live in the critical section that applies them.
pub(crate) struct Plan<T> {
    entries: Vec<(AgentId, SessionEvent)>,
    /// The definitions the entries pin, which the journal keeps beside them.
    targets: Vec<TargetDefinition>,
    state_todos: Option<StateTodos>,
    outputs: Vec<Prepared>,
    attachments: Attachments,
    live: Live<T>,
}

/// A finish's output, prepared for its transaction, or why it could not be: a
/// storage failure or a bug, which stops the session as a failed transaction does.
pub(crate) type Prepared = Result<db::OutputRows, SessionError>;

/// What a plan changes beside its records, given the records it committed. It
/// runs in the critical section that applies them, so it changes only core
/// state, never reads the store, and defers everything else.
type Live<T> = Box<dyn FnOnce(&mut CoreState, &[Arc<EventRecord>]) -> T + Send>;

impl<T> Plan<T> {
    pub(crate) fn new(
        entries: Vec<(AgentId, SessionEvent)>,
        live: impl FnOnce(&mut CoreState, &[Arc<EventRecord>]) -> T + Send + 'static,
    ) -> Self {
        let live = Box::new(live);
        Self {
            entries,
            targets: Vec::new(),
            state_todos: None,
            outputs: Vec::new(),
            attachments: Attachments::default(),
            live,
        }
    }

    /// The same plan, journaling `entries` and changing the state with `first`
    /// ahead of its own, whose result `map` takes.
    pub(crate) fn after<U: 'static>(
        self,
        mut entries: Vec<(AgentId, SessionEvent)>,
        first: impl FnOnce(&mut CoreState) + Send + 'static,
        map: fn(T) -> U,
    ) -> Plan<U>
    where
        T: 'static,
    {
        let live = self.live;
        let live = move |state: &mut CoreState, records: &[Arc<EventRecord>]| {
            first(state);
            map(live(state, records))
        };
        entries.extend(self.entries);
        Plan {
            entries,
            targets: self.targets,
            state_todos: self.state_todos,
            outputs: self.outputs,
            attachments: self.attachments,
            live: Box::new(live),
        }
    }

    /// Prepare the message and its blobs together, before sending the plan to the core.
    pub(crate) fn user(
        &mut self,
        agent: AgentId,
        mut content: Vec<UserPart>,
        attachments: Vec<skyhook_media::Attachment>,
    ) {
        for attachment in attachments {
            let attachment = self.attachments.prepare(attachment);
            content.push(UserPart::Attachment { attachment });
        }
        let message = Message::User(content);
        self.entries
            .push((agent, SessionEvent::MessageCommitted { message }));
    }

    pub(crate) fn defining(mut self, targets: impl IntoIterator<Item = TargetDefinition>) -> Self {
        self.targets.extend(targets);
        self
    }

    pub(crate) fn state_todos(mut self, entry: RecordSeq, edition: Option<RecordSeq>) -> Self {
        self.state_todos = edition.map(|edition| StateTodos { entry, edition });
        self
    }

    /// Also save `outputs`, the results the plan journals.
    pub(crate) fn saving(mut self, outputs: impl IntoIterator<Item = Prepared>) -> Self {
        self.outputs.extend(outputs);
        self
    }
}

impl Plan<()> {
    /// Journal `entries` and nothing more.
    pub(crate) fn journal(entries: Vec<(AgentId, SessionEvent)>) -> Self {
        Self::new(entries, |_, _| ())
    }
}

pub(super) struct Shared {
    pub(super) id: SessionId,
    pub(super) directory: std::path::PathBuf,
    /// The extension recorded at session start and the presentation its state reopens with.
    pub(super) schema: Schema,
    state: RwLock<CoreState>,
    observed: Mutex<Observed>,
    pub(super) events: broadcast::Sender<ObservedEvent>,
    /// The list row of the session as what it shows beside its counters last changed,
    /// with its counters as they then stood.
    pub(super) listed: watch::Sender<skyhook_display::session::SessionSummary>,
    /// Every task the session runs stops once this is cancelled, as when its
    /// journal fails.
    pub(super) root: crate::job::CancellationToken,
    /// The core's queue, held weakly, as its thread holds this.
    commands: tokio::sync::mpsc::WeakUnboundedSender<Work>,
}

/// The locks taken after the writer's connection, in this order. A commit holds the
/// connection, then the state, then, past COMMIT, `observed`, so a thread taking one while it
/// holds a later one can deadlock with it; debug builds check each thread's order.
#[derive(Clone, Copy, Debug)]
enum Order {
    State,
    Observed,
}

#[cfg(debug_assertions)]
thread_local! {
    /// How many locks of each order this thread holds.
    static HELD: std::cell::Cell<[u32; 2]> = const { std::cell::Cell::new([0; 2]) };
}

impl Order {
    /// Count a lock of this order this thread takes, by 1, or lets go of, by -1:
    /// taking one while a later one is held panics.
    #[cfg_attr(not(debug_assertions), allow(unused_variables))]
    fn count(self, by: i32) {
        #[cfg(debug_assertions)]
        HELD.with(|held| {
            let mut counts = held.get();
            let later = counts[self as usize + 1..].iter().any(|n| *n > 0);
            assert!(by < 0 || !later, "{self:?} taken after a later lock");
            counts[self as usize] = counts[self as usize].wrapping_add_signed(by);
            held.set(counts);
        });
    }
}

/// Panic if this thread holds a lock it may take only after the writer's connection.
#[cfg(debug_assertions)]
pub(super) fn assert_connection_first() {
    let held = HELD.with(std::cell::Cell::get);
    assert_eq!(
        held, [0; 2],
        "the connection is taken after the state or `observed`"
    );
}

/// A guard of a lock of one order.
pub(super) struct Ordered<G> {
    guard: G,
    order: Order,
}

impl<G> Ordered<G> {
    fn take(order: Order, lock: impl FnOnce() -> G) -> Self {
        order.count(1);
        let guard = lock();
        Self { guard, order }
    }
}

impl<G> Drop for Ordered<G> {
    fn drop(&mut self) {
        self.order.count(-1);
    }
}

impl<G: std::ops::Deref> std::ops::Deref for Ordered<G> {
    type Target = G::Target;

    fn deref(&self) -> &G::Target {
        &self.guard
    }
}

impl<G: std::ops::DerefMut> std::ops::DerefMut for Ordered<G> {
    fn deref_mut(&mut self) -> &mut G::Target {
        &mut self.guard
    }
}

type StateGuard<'a> = Ordered<std::sync::RwLockWriteGuard<'a, CoreState>>;

/// What the journal's rows reopen the session to.
type Opened = Result<(CoreState, Observed), SessionError>;

/// The state a failed commit still holds, with what its rows reopen to.
type Held<'a> = (StateGuard<'a>, Opened);

/// Why a commit failed, with the state it folded into, still held.
struct Unfolded<'a>(SessionError, Option<StateGuard<'a>>);

impl<E: Into<SessionError>> From<E> for Unfolded<'_> {
    fn from(cause: E) -> Self {
        Self(cause.into(), None)
    }
}

impl Shared {
    pub(super) fn read(&self) -> Ordered<std::sync::RwLockReadGuard<'_, CoreState>> {
        Ordered::take(Order::State, || {
            self.state.read().unwrap_or_else(PoisonError::into_inner)
        })
    }

    pub(super) fn write(&self) -> StateGuard<'_> {
        Ordered::take(Order::State, || {
            self.state.write().unwrap_or_else(PoisonError::into_inner)
        })
    }

    pub(super) fn observed(&self) -> Ordered<std::sync::MutexGuard<'_, Observed>> {
        Ordered::take(Order::Observed, || {
            self.observed.lock().unwrap_or_else(PoisonError::into_inner)
        })
    }

    /// Fold and publish an update the journal does not carry, at the revision
    /// returned.
    pub(super) fn post(&self, event: RuntimeEvent) -> u64 {
        let mut observed = self.observed();
        // Only the core writes its state, so a change of what the session asks, which its
        // list row shows, is the core's to read.
        if observed.post(event.clone())
            && let Some(commands) = self.commands.upgrade()
        {
            queue(&commands, Writer::asked);
        }
        let published = observed.publish(event);
        let revision = published.revision;
        let _ = self.events.send(published);
        revision
    }

    /// Fold `event`, streamed for `request`, publishing `Observed::stream`'s notice,
    /// if any, and returning the completion and reasoning spans at the end.
    pub(super) fn stream(
        &self,
        request: (AgentId, skyhook_display::session::RequestSeq),
        event: ResponseEvent,
    ) -> Option<StreamEnd> {
        let mut observed = self.observed();
        let (notice, end) = observed.stream(request, event);
        if let Some(notice) = notice {
            let _ = self.events.send(notice);
        }
        end
    }
}

type Work = Box<dyn FnOnce(&mut Writer) + Send>;

/// Send `work` to the core thread, which runs it once what was sent before it has run; a
/// panic in it stops the session.
fn queue(
    commands: &tokio::sync::mpsc::UnboundedSender<Work>,
    work: impl FnOnce(&mut Writer) + Send + 'static,
) {
    // The thread outlives every sender, so the queue is open.
    let _ = commands.send(Box::new(move |writer| drop(guarded(writer, work))));
}

/// What a group of commands leaves until its sync, in the order they left it.
enum Outgoing {
    Effect(state::Effect),
    /// A command's reply. If the sync that would make what it committed durable
    /// fails, a command that committed reports that failure instead.
    Reply {
        committed: bool,
        send: Box<dyn FnOnce(Option<Arc<SessionError>>) + Send>,
    },
}

/// The core thread and its queue. Dropping the last handle ends the thread
/// once the commands already queued have run, closing the session.
pub(super) struct Core {
    commands: Option<tokio::sync::mpsc::UnboundedSender<Work>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Updates an observer may fall behind by before it lags.
const PUBLICATION_CAPACITY: usize = 1024;

impl Core {
    /// Start the thread that owns `state` and writes `db`, as the session's `owner`
    /// if it is one.
    pub(super) fn start(
        (id, directory, schema): (SessionId, std::path::PathBuf, Schema),
        (mut state, observed): (CoreState, Observed),
        (db, journal): (db::SharedDb, super::Journal),
        owner: Option<SessionLock>,
    ) -> Result<(Arc<Shared>, Self), SessionError> {
        state.seed_activity();
        let (told, row) = (state.listed.clone(), state.summary());
        let prompted = state.prompt.is_some();
        let (commands, mut queue) = tokio::sync::mpsc::unbounded_channel::<Work>();
        let shared = Arc::new(Shared {
            id,
            directory,
            schema,
            state: RwLock::new(state),
            observed: Mutex::new(observed),
            events: broadcast::channel(PUBLICATION_CAPACITY).0,
            listed: watch::Sender::new(row),
            root: crate::job::CancellationToken::new(),
            commands: commands.downgrade(),
        });
        let mut writer = Writer {
            db,
            journal,
            owner,
            shared: shared.clone(),
            encoder: db::Encoder::default(),
            committed: false,
            commits: 0,
            synced: 0,
            outbox: Vec::new(),
            told,
            prompted,
            copies: db::Copies::default(),
        };
        // What a command drops, as an abandoned job lease, may spawn its cleanup.
        let runtime = tokio::runtime::Handle::current();
        let thread = std::thread::Builder::new()
            .name(format!("session-{id}"))
            .spawn(move || {
                // Waiting on the queue is outside the runtime; its commands run inside.
                let waker = Waker::from(Arc::new(Parked(std::thread::current())));
                if writer.owner.is_some() {
                    db::Copies::watch(&writer.db, waker.clone());
                }
                let mut context = Context::from_waker(&waker);
                while let Some(command) = writer.next(&mut queue, &mut context) {
                    let _runtime = runtime.enter();
                    // What is already queued behind it joins its group; nothing waits
                    // for more.
                    let queued = queue.len();
                    let behind = std::iter::from_fn(|| queue.try_recv().ok()).take(queued);
                    for command in std::iter::once(command).chain(behind) {
                        command(&mut writer);
                        // Until the group commits, what it leaves waits for no sync.
                        if writer.synced == writer.commits {
                            writer.flush();
                        }
                    }
                    writer.flush();
                    if writer.owner.is_some() {
                        writer.copies.long(&writer.db);
                    }
                }
                let _runtime = runtime.enter();
                // Only the session's owner closes it; a replica shares its connection.
                if writer.owner.is_some() {
                    let _ = writer.close();
                }
            })?;
        let core = Self {
            commands: Some(commands),
            thread: Some(thread),
        };
        Ok((shared, core))
    }

    /// Run `work` on the core thread after every command queued before it, and
    /// reply once what its group committed is durable. Once queued it runs to the
    /// end: dropping this future, with its caller or its runtime, loses only the
    /// reply. A panic in `work` stops the session.
    pub(super) async fn call<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Writer) -> T + Send + 'static,
    ) -> Result<T, SessionError> {
        let (reply, result) = oneshot::channel();
        let commands = self.commands.as_ref().expect("open until dropped");
        // The thread outlives every handle, so the queue is open.
        let _ = commands.send(Box::new(move |writer: &mut Writer| {
            let commits = writer.commits;
            let value = guarded(writer, work);
            let committed = writer.commits != commits;
            let send = move |failure: Option<Arc<SessionError>>| {
                let value =
                    failure.map_or(value, |failure| Err(SessionError::JournalFailed(failure)));
                drop(reply.send(value));
            };
            let send = Box::new(send);
            writer.outbox.push(Outgoing::Reply { committed, send });
        }));
        result.await.unwrap_or(Err(SessionError::WriterLost))
    }

    /// Queue `work` behind every command queued before it, without waiting for it.
    pub(super) fn post(&self, work: impl FnOnce(&mut Writer) + Send + 'static) {
        queue(self.commands.as_ref().expect("open until dropped"), work);
    }
}

/// Both the command queue and the log wake the core thread, which waits outside
/// the runtime so closing the session never depends on a runtime timer.
struct Parked(std::thread::Thread);

impl Wake for Parked {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Run `work`; a panic in it stops the session.
fn guarded<T>(writer: &mut Writer, work: impl FnOnce(&mut Writer) -> T) -> Result<T, SessionError> {
    let run = std::panic::AssertUnwindSafe(|| work(&mut *writer));
    std::panic::catch_unwind(run).map_err(|_| writer.lost())
}

impl Drop for Core {
    fn drop(&mut self) {
        drop(self.commands.take());
        // The last handle can drop inside a command, on the thread itself.
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
        {
            // A check that fails as the session closes fails what closed it.
            if let Err(panic) = thread.join()
                && cfg!(debug_assertions)
                && !std::thread::panicking()
            {
                std::panic::resume_unwind(panic);
            }
        }
    }
}

/// The only read-write connection, owned by the core thread.
pub(super) struct Writer {
    db: db::SharedDb,
    /// What the journal committed, read without the connection output writers share.
    journal: super::Journal,
    /// The session's lock, until it releases the session, if it owns it.
    pub(super) owner: Option<SessionLock>,
    pub(super) shared: Arc<Shared>,
    encoder: db::Encoder,
    /// Whether the running command committed, until it has applied it.
    committed: bool,
    /// Transactions committed, and how many of them the last sync made durable.
    commits: u64,
    synced: u64,
    /// What the commands run since the last sync left for after it.
    outbox: Vec<Outgoing>,
    /// What a list row of the session showed as its host was last told it changed.
    told: Listed,
    prompted: bool,
    /// When the log was last copied into the database.
    copies: db::Copies,
}

impl Writer {
    /// Wait for work, copying a batch of the log if the writer stays idle.
    fn next(
        &mut self,
        queue: &mut tokio::sync::mpsc::UnboundedReceiver<Work>,
        context: &mut Context<'_>,
    ) -> Option<Work> {
        let mut pause = None;
        loop {
            if let Poll::Ready(command) = queue.poll_recv(context) {
                return command;
            }
            let Some(written) = self.copy_due() else {
                std::thread::park();
                continue;
            };
            // A wake need not mean a command arrived. Keep the same deadline
            // across spurious wakes and check for intervening commits at expiry.
            let (paused, until) =
                *pause.get_or_insert_with(|| (written, Instant::now() + db::COPY_PAUSE));
            if let Some(left) = until.checked_duration_since(Instant::now()) {
                std::thread::park_timeout(left);
            } else {
                self.copies.idle(&self.db, paused);
                pause = None;
            }
        }
    }

    /// The commits made so far, if the log is due a copy once the writer pauses. Only
    /// the session's owner copies it: once it lets go of the session another may write
    /// the database, and a checkpoint beside another connection's writes can meet the
    /// fault SQLite before 3.51.3 has when a checkpoint begins as a writer restarts
    /// the log.
    fn copy_due(&self) -> Option<u64> {
        self.owner.as_ref()?;
        self.copies.due(&self.db)
    }

    /// Run `plan` against the current state, if its phase admits `command`, and
    /// commit what it plans, dated and moving the phase as `command` does. A
    /// command that closes the session releases it once it applies.
    pub(super) fn run<T, E: From<SessionError>>(
        &mut self,
        command: Command,
        plan: impl FnOnce(&CoreState) -> Result<Plan<T>, E>,
    ) -> Result<T, E> {
        let state = self.shared.read();
        let (phase, dated) = state.admits(command)?;
        let plan = plan(&state)?;
        drop(state);
        let closes = phase == SessionPhase::Closed;
        let value = self.commit(plan, dated, |state| {
            state.set_phase(phase);
            if closes {
                state.close();
            }
        })?;
        if closes {
            self.release()?;
        }
        Ok(value)
    }

    /// Journal `plan` with its targets, outputs and attachments in one transaction,
    /// folding each record into the state, whose changed job, request and agent rows it
    /// writes, before COMMIT; then fold them into what observers see, publish them and
    /// apply `advance` and the live change in the critical section the fold began.
    /// What observers see is taken only after COMMIT, so posts never wait for the
    /// database. Entries that name what the session does not have are refused, and
    /// nothing is journaled; a transaction the journal cannot take stops the session.
    fn commit<T>(
        &mut self,
        plan: Plan<T>,
        dated: Dated,
        advance: impl FnOnce(&mut CoreState),
    ) -> Result<T, SessionError> {
        let live = |state: &mut CoreState, records: &[Arc<EventRecord>]| {
            advance(state);
            (plan.live)(state, records)
        };
        if plan.entries.is_empty() {
            return Ok(self.change(|state| live(state, &[])));
        }
        let addressed: Vec<_> = self.shared.read().jobs.addressed(&plan.entries).collect();
        let records = self.accept(plan.entries, dated)?;
        if let Err(cause) = self.hold(addressed) {
            return Err(self.fail(cause));
        }
        let outputs = match plan.outputs.into_iter().collect::<Result<Vec<_>, _>>() {
            Ok(outputs) => outputs,
            Err(cause) => return Err(self.fail(cause)),
        };
        let shared = Arc::clone(&self.shared);
        let (db, encoder) = (self.db.clone(), &mut self.encoder);
        let work = |db: &crate::db::Db| {
            plan.attachments.insert(db)?;
            encoder.records(
                db,
                &records,
                &plan.targets,
                plan.state_todos,
                &shared.schema,
            )?;
            // The same command can create a job and save its output.
            (outputs.into_iter()).try_for_each(|output| output.insert(db))?;
            // Held through COMMIT, or through the rollback and what its rows reopen to,
            // so no reader sees the state ahead of the journal.
            let mut state = shared.write();
            let fold = || {
                let mut views = Vec::with_capacity(records.len());
                for record in &records {
                    // A record arrives with the job it moved already as it leaves it.
                    let (job, read) = state.apply(record)?;
                    views.push((job.and_then(|job| state.jobs.view(job)), read));
                }
                state.targets.apply(plan.targets);
                // The title as the journal chooses it, read only where it may move.
                if records
                    .iter()
                    .any(|record| record.retitles(state.listed.title.is_none()))
                {
                    state.listed.title = db::title(db)?;
                }
                db::write_status(db, state.jobs.take_changed())?;
                let folded = &mut *state;
                let rows = folded.agent_states.take_unwritten();
                encoder.write_rows(db, &rows, &folded.requests)?;
                Ok::<_, SessionError>(views)
            };
            match fold() {
                Ok(views) => Ok((state, views)),
                Err(cause) => Err(Unfolded(cause, Some(state))),
            }
        };
        let written = db.write_undoing(work, |db, failed| {
            let (cause, state) = match failed {
                Ok(((state, ..), cause)) => (SessionError::Unconfirmed(Some(cause)), Some(state)),
                Err(Unfolded(cause, state)) => (cause, state),
            };
            let _ = super::db::close_writes(db);
            let held = state.map(|state| {
                let opened = super::store::open_state(db, shared.id, shared.schema.presentation());
                (state, opened)
            });
            (cause, held)
        });
        let (state, views) = match written {
            Ok(written) => written,
            Err((cause, held)) => return Err(self.fail_holding(cause, held)),
        };
        self.commits += 1;
        self.committed = true;
        let value = self.changed(state, |state| {
            let mut observed = shared.observed();
            for (record, (view, read)) in records.iter().zip(views) {
                state.applied(&mut observed, record, read);
                let events = view.map(|view| RuntimeEvent::Job(Box::new(view)));
                let record = RuntimeEvent::Record(Arc::clone(record));
                for event in events.into_iter().chain([record]) {
                    let _ = shared.events.send(observed.publish(event));
                }
            }
            state.published = observed.revision();
            drop(observed);
            live(state, &records)
        });
        self.committed = false;
        Ok(value)
    }

    /// Hold those of `jobs` that were created, with their ancestors, as the journal
    /// leaves them, for a command, a wait or the records it commits to read them by
    /// id; the sweep after the next change lets go of any nothing keeps. Only this
    /// thread changes the state, so what the journal is read for stays unheld until
    /// it is held, and no lock is held across the read.
    pub(super) fn hold(&self, jobs: Vec<JobId>) -> Result<(), SessionError> {
        let mut unheld = self.shared.read().jobs.unheld(jobs);
        if unheld.is_empty() {
            return Ok(());
        }
        let mut settled = crate::job::Settled::default();
        while !unheld.is_empty() {
            let parents = settled.merge(crate::job::Settled::read(&self.journal, &unheld)?);
            unheld = self.shared.read().jobs.unheld(parents);
        }
        self.shared.write().restore(settled);
        Ok(())
    }

    /// Change the state in one critical section that also resolves the waits it
    /// decides and publishes the phase it moves to, leaving the effects it deferred
    /// to run, in order, once the group's commits are durable.
    pub(super) fn change<T>(&mut self, change: impl FnOnce(&mut CoreState) -> T) -> T {
        let shared = Arc::clone(&self.shared);
        self.changed(shared.write(), change)
    }

    /// [`Writer::change`], in the critical section `state` holds.
    fn changed<T>(
        &mut self,
        mut state: StateGuard<'_>,
        change: impl FnOnce(&mut CoreState) -> T,
    ) -> T {
        let phase = state.phase().clone();
        let value = change(&mut state);
        let (effects, activity) = state.settle();
        debug_assert!(
            (state.jobs.written() && state.agent_states.written())
                || state.phase().failure().is_some(),
            "a job's, request's or agent's state changed outside the fold of its records"
        );
        if let Some(warnings) = state.targets.take_warnings() {
            let mut observed = self.shared.observed();
            if let Some(update) = observed.routes(warnings) {
                let _ = self.shared.events.send(update);
            }
        }
        let moved = (state.phase() != &phase).then(|| RuntimeEvent::Phase(state.phase().clone()));
        for (agent, activity) in activity {
            let held = activity.as_ref().is_some_and(|activity| activity.held);
            let event = RuntimeEvent::Activity {
                agent: agent.clone(),
                activity,
            };
            let revision = self.shared.post(event);
            state.agents.published(&agent, revision, held);
        }
        // Observers let go of the jobs the sweep evicted, whose rows are final.
        let unheld = Some(state.jobs.take_evicted()).filter(|jobs| !jobs.is_empty());
        for event in moved
            .into_iter()
            .chain(unheld.map(RuntimeEvent::JobsUnheld))
        {
            self.shared.post(event);
        }
        if state.listed != self.told || state.prompt.is_some() != self.prompted {
            self.prompted = state.prompt.is_some();
            self.told.clone_from(&state.listed);
            self.shared.listed.send_replace(state.summary());
        }
        drop(state);
        self.outbox
            .extend(effects.into_iter().map(Outgoing::Effect));
        value
    }

    /// Show in the session's list row what the prompts the observation holds ask, as a
    /// post that changed that asks. Prompts are posted outside the core, so this reads
    /// them as they then are: one asked and answered before it runs tells nothing.
    fn asked(&mut self) {
        let shared = Arc::clone(&self.shared);
        self.change(|state| state.listed.asking = shared.observed().asking());
    }

    /// Commit `work` in a transaction of its own, which the group's sync makes
    /// durable. A transaction the journal cannot take stops the session.
    pub(super) fn write<T>(
        &mut self,
        work: impl FnOnce(&crate::db::Db, &mut db::Encoder) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        let encoder = &mut self.encoder;
        match self.db.write(|db| work(db, encoder)) {
            Ok(value) => {
                self.commits += 1;
                Ok(value)
            }
            Err(db::WriteError::Refused(cause)) => Err(self.fail(cause)),
            Err(db::WriteError::Unconfirmed(cause)) => {
                Err(self.fail(SessionError::Unconfirmed(Some(cause))))
            }
        }
    }

    /// End the group: make what it committed durable, then run what it deferred and
    /// send its replies, in order. A sync that fails stops the session, and so does
    /// an effect that panics; the replies of what committed then report the failure,
    /// and nothing more the group deferred runs.
    pub(super) fn flush(&mut self) {
        let mut failure = self.sync().err().map(|cause| self.stop(cause, None));
        for outgoing in std::mem::take(&mut self.outbox) {
            match outgoing {
                Outgoing::Effect(effect) if failure.is_none() => {
                    let run = std::panic::AssertUnwindSafe(effect);
                    if std::panic::catch_unwind(run).is_err() {
                        failure = Some(self.stop(SessionError::WriterLost, None));
                    }
                }
                Outgoing::Effect(_) => {}
                Outgoing::Reply { committed, send } => send(failure.clone().filter(|_| committed)),
            }
        }
    }

    /// Make what committed since the last sync durable, through the connection's other
    /// writers too.
    fn sync(&mut self) -> Result<(), SessionError> {
        self.synced = self.commits;
        let synced = self.db.sync();
        synced.map_err(|source| SessionError::Unconfirmed(Some(source.into())))
    }

    /// What a command that panicked leaves: past its COMMIT, its own append is
    /// indeterminate; before it, nothing durable, as the connection's next holder
    /// rolls back the transaction it left open. Either stops the session.
    fn lost(&mut self) -> SessionError {
        let cause = match std::mem::take(&mut self.committed) {
            true => SessionError::Unconfirmed(None),
            false => SessionError::WriterLost,
        };
        self.fail(cause)
    }

    /// Stop the session for `cause`, unless an earlier failure already did, as a
    /// crash stops it: the connection takes no more writes, the session's work is
    /// cancelled and no agent runs, and every wait and reply resolves with the
    /// failure, which every later write reports too. Its state is what reopening it
    /// shows. What the group committed before it stands, durable, with what that
    /// deferred.
    pub(super) fn fail(&mut self, cause: SessionError) -> SessionError {
        self.fail_holding(cause, None)
    }

    /// [`fail`](Self::fail), where `held` is the state a failed commit still holds,
    /// with what the rows it rolled back reopen to.
    fn fail_holding(&mut self, cause: SessionError, held: Option<Held<'_>>) -> SessionError {
        self.committed = false;
        let failure = self.stop(cause, held);
        self.flush();
        SessionError::JournalFailed(failure)
    }

    /// Stop the session for `cause`, unless an earlier failure already did.
    fn stop(&mut self, cause: SessionError, held: Option<Held<'_>>) -> Arc<SessionError> {
        self.encoder.reset();
        let shared = Arc::clone(&self.shared);
        let (state, opened) = match held {
            Some(held) => held,
            None => {
                let db = self.db.lock();
                let _ = super::db::close_writes(&db);
                if let Some(failure) = shared.read().failure().cloned() {
                    return failure;
                }
                let opened = super::store::open_state(&db, shared.id, shared.schema.presentation());
                drop(db);
                (shared.write(), opened)
            }
        };
        let (failure, replaced) = self.changed(state, |state| {
            if let Some(failure) = state.failure() {
                return (failure.clone(), None);
            }
            let failure = Arc::new(cause);
            let replaced = state.fail(&mut shared.observed(), failure.clone(), opened);
            shared.root.cancel();
            (failure, Some(replaced))
        });
        drop(replaced);
        failure
    }

    /// Admit `entries` against the state and date them. Each must name an agent the
    /// session started, or one they start: any other the session does not have, and
    /// is refused to the caller without failing the journal.
    fn accept(
        &self,
        entries: Vec<(AgentId, SessionEvent)>,
        dated: Dated,
    ) -> Result<Vec<Arc<EventRecord>>, SessionError> {
        let state = self.shared.read();
        let starts = |agent: &AgentId| {
            (entries.iter()).any(|(started, event)| {
                started == agent && matches!(event, SessionEvent::AgentStarted { .. })
            })
        };
        let unknown = (entries.iter()).find(|(agent, _)| {
            agent.session() != self.shared.id
                || (state.agent_states.get(agent).is_none() && !starts(agent))
        });
        if let Some((agent, _)) = unknown {
            return Err(SessionError::NoAgent(agent.clone()));
        }
        let first = state.next_sequence();
        let now = || Utc::now().timestamp_millis();
        let timestamp_millis = match dated {
            Dated::Now => now(),
            Dated::LastActivity => state.last_activity().unwrap_or_else(now),
        };
        let mut records = Vec::with_capacity(entries.len());
        // A definition that differs from its name's latest edition records a new one.
        // Appends are serialized here, so agents applying one at once record it once.
        let (mut modes, mut delegations) = Default::default();
        let latest = &state.contracts.editions;
        for (offset, (agent, mut event)) in entries.into_iter().enumerate() {
            let (mode, delegation) = match &mut event {
                SessionEvent::AgentStarted {
                    mode, delegation, ..
                } => (mode.as_mut(), delegation.as_mut()),
                SessionEvent::ModeChanged { mode, .. } => (Some(mode), None),
                SessionEvent::ModelChanged { delegation, .. } => (None, delegation.as_mut()),
                _ => (None, None),
            };
            if let Some(mode) = mode {
                latest.modes.deduplicate(&mut modes, mode);
            }
            if let Some(delegation) = delegation {
                latest.delegations.deduplicate(&mut delegations, delegation);
            }
            records.push(Arc::new(EventRecord {
                sequence: RecordSeq::new(first.get().saturating_add(offset as u64)),
                timestamp_millis,
                agent,
                event,
            }));
        }
        Ok(records)
    }

    /// Stop admission and release the session for another open; closing a
    /// closed one does nothing. A failed session is released too, and reports
    /// its failure.
    pub(super) fn close(&mut self) -> Result<(), SessionError> {
        let nothing = |_: &CoreState| Ok::<_, SessionError>(Plan::new(Vec::new(), |_, _| ()));
        self.run(Command::Close, nothing)
            .inspect_err(|_| drop(self.release()))
    }

    /// Take no more writes and release the session for another open, once what it
    /// committed is durable, then report the failure that stopped it, if one did. Its
    /// owner removes a session that journaled nothing.
    fn release(&mut self) -> Result<(), SessionError> {
        self.flush();
        let lock = self.owner.take();
        // Taking the connection rolls back a transaction a panicked command left
        // open, which would otherwise keep the next owner from writing. Only the
        // database knows whether an append whose outcome was lost committed.
        let frozen = super::db::close_writes(&self.db.lock());
        // What another writer committed since the flush.
        self.flush();
        let entry =
            (self.db.lock()).query_row("SELECT 1 FROM entry LIMIT 1", Vec::new(), |_| Ok(()));
        if let Some(_lock) = lock
            && let Ok(None) = entry
        {
            let _ = std::fs::remove_dir_all(&self.shared.directory);
        }
        frozen.map_err(|cause| self.fail(cause.into()))?;
        self.shared.read().failed()
    }
}

#[cfg(test)]
mod tests {
    use crate::agent::tests::{Script, Step, enqueue_prompts, models, response, tool_call};
    use crate::agent::tests::{answer, mode, mode_name, open_session};
    use crate::agent::{Harness, HarnessConfig, Modes, Root, SessionHandle};
    use crate::session::{CoreState, Journal, SessionError, SessionStore, Wait};
    use crate::tests::bounded;
    use skyhook_display::Queued;
    use skyhook_display::interaction::{Asked, PromptId};
    use skyhook_display::session::SessionSummary;
    use skyhook_display::session::TurnFailure;
    use skyhook_display::session::{AgentActivity, RootTurn, RuntimeEvent, TitleSource};
    use skyhook_display::tool::policy::Capability;
    use std::sync::Arc;
    use tokio::sync::watch;

    impl SessionStore {
        /// Read on the core's journal before taking the state lock. Register the wait
        /// in that same command so no change can land between the read and the wait.
        pub(crate) async fn until_read<T: Send + 'static>(
            &self,
            read: impl FnOnce(&Journal) -> Wait<T> + Send + 'static,
        ) -> Result<T, SessionError> {
            let (reply, outcome) = tokio::sync::oneshot::channel();
            let register = move |writer: &mut super::Writer| {
                let wait = read(&writer.journal);
                writer.hold(wait.jobs())?;
                writer.change(|state| state.wait(wait, reply));
                Ok::<_, SessionError>(())
            };
            self.inner.core.call(register).await??;
            match outcome.await {
                Ok(outcome) => Ok(outcome),
                Err(_) => Err(self.behind(|state| state.refusal()).await),
            }
        }
    }

    /// Until the root's activity, as observers are told it, is `done`.
    async fn root_until(session: &SessionHandle, done: impl Fn(&AgentActivity) -> bool) {
        let root = session.root_agent().clone();
        let mut observed = session.store().observe();
        let activity = |observed: &crate::session::Observation| {
            let activity = observed.snapshot.activity.get(&root);
            activity.is_some_and(|activity| done(&activity.state))
        };
        while !activity(&observed) {
            let update = bounded(observed.updates.recv()).await.unwrap();
            drop(observed.snapshot.apply(update));
        }
    }

    /// What a session's row shows beside its counters: its title, its mode, where its
    /// root's turn stands, and how many questions it asks.
    type Shown = (
        Option<(String, TitleSource)>,
        Option<String>,
        &'static str,
        u32,
    );

    fn shown(summary: SessionSummary) -> Shown {
        let turn = match summary.turn {
            RootTurn::Idle => "idle",
            RootTurn::Working { .. } => "working",
            RootTurn::Stopped(TurnFailure::Interrupted) => "interrupted",
            RootTurn::Stopped(TurnFailure::Cancelled) => "cancelled",
            RootTurn::Stopped(TurnFailure::Failed(_)) => "failed",
        };
        let title = summary
            .title
            .map(|title| (title.text.to_string(), title.source));
        let mode = summary.mode.map(|mode| mode.to_string());
        (title, mode, turn, summary.asking.questions)
    }

    /// Whether `session`'s host was told a row since `told` last looked, and what the row
    /// it was last told shows, which the session's row shows as it stands.
    fn row(session: &SessionHandle, told: &mut watch::Receiver<SessionSummary>) -> (bool, Shown) {
        // Read once the change that told it, which holds the state, is done.
        let current = shown(session.store().read(CoreState::summary));
        let changed = told.has_changed().unwrap();
        let row = shown(told.borrow_and_update().clone());
        assert_eq!(row, current);
        (changed, row)
    }

    /// A session's host is told its row as each change of what it shows beside its
    /// counters leaves it: its root starting work and finishing it, and nothing of the
    /// inputs queued for its turn; a batch the root refuses, which fails the turn it
    /// starts, and that batch taken back; its first prompt's title and a rename; a mode
    /// taken mid-turn; an interrupt; each question it asks, and each answered.
    #[tokio::test]
    async fn a_host_is_told_each_change_of_a_row_as_it_reads() {
        let todo = serde_json::json!({"items": []});
        let script = Script::new(
            [
                Step::new(response(vec![tool_call(0, "todo", "todo", todo)])).gated(),
                Step::new(answer("interrupted")).gated(),
                Step::new(answer("done")),
            ],
            &Default::default(),
        );
        let root = tempfile::tempdir().unwrap();
        let profile = crate::tests::profile("root", true);
        let models = models("test", script.clone(), [("root", profile)]);
        let modes = [
            (mode_name("work"), mode(&[Capability::Read], None)),
            (mode_name("look"), mode(&[Capability::Read], None)),
        ];
        let workspace = Root::Local(root.path().into());
        let (sessions, host) = (root.path().join("sessions"), "test".parse().unwrap());
        let model: skyhook_display::provider::model::ModelRef = "test/root".parse().unwrap();
        let mut config = HarnessConfig::new(workspace, sessions, host, models, model);
        config.modes = Modes::of(modes.into(), mode_name("work"));
        let harness = Harness::new(config);
        let session = open_session(&harness.await.unwrap()).await;
        let mut told = session.store().listed();
        let told = &mut told;
        // The root's start gave the row its mode, as the session was made.
        let work = || Some("work".to_owned());
        assert_eq!(row(&session, told), (false, (None, work(), "idle", 0)));

        let image = skyhook_media::Attachment::Image {
            file: None,
            image: crate::tests::png(b"").await,
        };
        let many = Queued {
            text: "many".into(),
            attachments: vec![image; crate::agent::ImageBudget::MAX_IMAGES + 1],
            ..Default::default()
        };
        let rows = bounded(enqueue_prompts(&session, vec![many]))
            .await
            .unwrap();
        let failed =
            |root: &AgentActivity| matches!(root, AgentActivity::Stopped(TurnFailure::Failed(_)));
        root_until(&session, failed).await;
        assert_eq!(row(&session, told), (true, (None, work(), "failed", 0)));
        assert!(bounded(session.withdraw(rows[0])).await.is_some());
        root_until(&session, |root| matches!(root, AgentActivity::Idle)).await;
        assert_eq!(row(&session, told), (true, (None, work(), "idle", 0)));

        let prompted = {
            let session = session.clone();
            tokio::spawn(async move { session.prompt("go").await })
        };
        script.request(0).await;
        let go = || Some(("go".to_owned(), TitleSource::Prompt));
        assert_eq!(row(&session, told), (true, (go(), work(), "working", 0)));
        let look = Queued {
            text: "look".into(),
            mode: Some(mode_name("look")),
            ..Default::default()
        };
        bounded(enqueue_prompts(&session, vec![look]))
            .await
            .unwrap();
        assert_eq!(row(&session, told), (false, (go(), work(), "working", 0)));
        script.release(0);
        script.request(1).await;
        let look = || Some("look".to_owned());
        assert_eq!(row(&session, told), (true, (go(), look(), "working", 0)));
        bounded(session.interrupt()).await;
        drop(bounded(prompted).await.unwrap());
        root_until(&session, |root| !root.is_busy()).await;
        assert_eq!(
            row(&session, told),
            (true, (go(), look(), "interrupted", 0))
        );

        bounded(session.rename(Some("named".to_owned())))
            .await
            .unwrap();
        let named = || Some(("named".to_owned(), TitleSource::User));
        let interrupted = (named(), look(), "interrupted", 0);
        assert_eq!(row(&session, told), (true, interrupted));

        assert_eq!(bounded(session.prompt("again")).await.unwrap(), "done");
        root_until(&session, |root| matches!(root, AgentActivity::Idle)).await;
        assert_eq!(row(&session, told), (true, (named(), look(), "idle", 0)));

        let asked = |prompt| RuntimeEvent::Asked {
            prompt: PromptId(prompt),
            asked: Arc::new(Asked::Questions {
                questions: vec![crate::tests::question("q")],
                agent: session.root_agent().clone(),
                background: false,
            }),
        };
        let unasked = |prompt| RuntimeEvent::Unasked(PromptId(prompt));
        let prompts = [
            (asked(0), 1),
            (asked(1), 2),
            (unasked(0), 1),
            (unasked(1), 0),
        ];
        let store = session.store();
        for (event, questions) in prompts {
            store.post(event);
            // Behind what the post queued on the core.
            bounded(store.live(|_| ())).await;
            let shown = (named(), look(), "idle", questions);
            assert_eq!(row(&session, told), (true, shown));
        }
        let _ = bounded(session.shutdown()).await;
    }
}
