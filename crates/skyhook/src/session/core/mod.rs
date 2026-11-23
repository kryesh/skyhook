//! The session core: one thread per open session owns the only writer and the
//! state folded from the journal. Commands run on it in order, so an append is
//! validated against the state it applies to, and applied and published before
//! the next command runs. The commands queued together form a group whose commits
//! one sync makes durable: once one of them commits, what they defer and their
//! replies wait for it.
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use chrono::Utc;
use tokio::sync::{broadcast, oneshot, watch};

use super::{SessionError, db, store::SessionLock};
use crate::target::TargetDefinition;
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::session::{EventRecord, RecordSeq, SessionEvent, SessionPhase};
use skyhook_display::session::{ObservedEvent, RuntimeEvent};
use skyhook_worker::job::JobId;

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

/// What a command journals in one transaction, the target definitions and the output
/// it saves in that transaction, and what it changes live in the critical section that
/// applies it.
pub(crate) struct Plan<T> {
    entries: Vec<(AgentId, SessionEvent)>,
    /// The definitions the entries pin, which the journal keeps beside them.
    targets: Vec<TargetDefinition>,
    outputs: Vec<Prepared>,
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
            outputs: Vec::new(),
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
        (Plan::new(entries, live).defining(self.targets)).saving(self.outputs)
    }

    pub(crate) fn defining(mut self, targets: impl IntoIterator<Item = TargetDefinition>) -> Self {
        self.targets.extend(targets);
        self
    }

    /// Also save `outputs`, the products of the finishes the plan journals.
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
    state: RwLock<CoreState>,
    observed: Mutex<Observed>,
    pub(super) events: broadcast::Sender<ObservedEvent>,
    /// How many times what the list row of the session shows beside its counters changed
    /// since it opened.
    pub(super) listed: watch::Sender<u64>,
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
        // Only the core writes its state, so a change of whether a prompt stands, which
        // its list row shows, is the core's to read.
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
    /// if any.
    pub(super) fn stream(
        &self,
        request: (AgentId, skyhook_display::session::RequestSeq),
        event: skyhook_display::provider::protocol::ResponseEvent,
    ) {
        let mut observed = self.observed();
        if let Some(notice) = observed.stream(request, event) {
            let _ = self.events.send(notice);
        }
    }

    /// Publish `Observed::output_changed`'s notice, if any.
    pub(super) fn output_changed(&self, run: crate::job::Run) {
        let mut observed = self.observed();
        if let Some(notice) = observed.output_changed(run) {
            let _ = self.events.send(notice);
        }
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
        id: SessionId,
        directory: std::path::PathBuf,
        (mut state, observed): (CoreState, Observed),
        (db, journal): (db::SharedDb, super::Journal),
        owner: Option<SessionLock>,
    ) -> Result<(Arc<Shared>, Self), SessionError> {
        state.seed_activity();
        let told = state.listed.clone();
        let (commands, mut queue) = tokio::sync::mpsc::unbounded_channel::<Work>();
        let shared = Arc::new(Shared {
            id,
            directory,
            state: RwLock::new(state),
            observed: Mutex::new(observed),
            events: broadcast::channel(PUBLICATION_CAPACITY).0,
            listed: watch::Sender::new(0),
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
            #[cfg(test)]
            fail_committed: false,
        };
        if writer.owner.is_some() {
            // Nothing here needs a sync: what a crash undoes, the next open removes again.
            let removed = writer.db.write(db::remove_staged);
            removed.map_err(crate::db::DbError::from)?;
        }
        // What a command drops, as an abandoned job lease, may spawn its cleanup.
        let runtime = tokio::runtime::Handle::current();
        let thread = std::thread::Builder::new()
            .name(format!("session-{id}"))
            .spawn(move || {
                // Waiting on the queue is outside the runtime; its commands run inside.
                while let Some(command) = queue.blocking_recv() {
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
    /// Test fault: the next commit fails once it committed.
    #[cfg(test)]
    pub(super) fail_committed: bool,
}

impl Writer {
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
        let Plan {
            entries,
            targets,
            outputs,
            live,
        } = plan(&state)?;
        drop(state);
        let closes = phase == SessionPhase::Closed;
        let live = move |state: &mut CoreState, records: &[Arc<EventRecord>]| {
            state.set_phase(phase);
            if closes {
                state.close();
            }
            live(state, records)
        };
        let value = self.commit(entries, &targets, outputs, dated, live)?;
        if closes {
            self.release()?;
        }
        Ok(value)
    }

    /// Journal `entries` with the `targets` they pin and `outputs` in one transaction,
    /// folding each record into the state, whose changed job, request and agent rows it
    /// writes, before COMMIT; then fold them into what observers see, publish them and
    /// apply `live` in the critical section the fold began. What observers see is taken
    /// only after COMMIT, so posts never wait for the database. Entries that name
    /// what the session does not have are refused, and nothing is journaled; a
    /// transaction the journal cannot take stops the session.
    fn commit<T>(
        &mut self,
        entries: Vec<(AgentId, SessionEvent)>,
        targets: &[TargetDefinition],
        outputs: Vec<Prepared>,
        dated: Dated,
        live: impl FnOnce(&mut CoreState, &[Arc<EventRecord>]) -> T,
    ) -> Result<T, SessionError> {
        if entries.is_empty() {
            return Ok(self.change(|state| live(state, &[])));
        }
        let addressed: Vec<_> = self.shared.read().jobs.addressed(&entries).collect();
        let records = self.accept(entries, dated)?;
        if let Err(cause) = self.hold(addressed) {
            return Err(self.fail(cause));
        }
        let outputs = match outputs.into_iter().collect::<Result<Vec<_>, _>>() {
            Ok(outputs) => outputs,
            Err(cause) => return Err(self.fail(cause)),
        };
        let shared = Arc::clone(&self.shared);
        let (db, encoder) = (self.db.clone(), &mut self.encoder);
        let work = |db: &crate::db::Db| {
            (outputs.into_iter()).try_for_each(|output| output.insert(db))?;
            encoder.start(db, &records)?;
            for record in &records {
                encoder.record(db, record, targets)?;
            }
            // Held through COMMIT, or through the rollback and what its rows reopen to,
            // so no reader sees the state ahead of the journal.
            let mut state = shared.write();
            let mut fold = || {
                let mut views = Vec::with_capacity(records.len());
                for record in &records {
                    // A record arrives with the job it moved already as it leaves it.
                    let (job, read) = state.apply(record, targets)?;
                    views.push((job.and_then(|job| state.jobs.view(job)), read));
                }
                // The title as the journal chooses it, read only where it may move.
                if records
                    .iter()
                    .any(|record| state.listed.retitled_by(record))
                {
                    state.listed.title = db::title(db)?;
                }
                db::write_status(db, &state.jobs.take_changed())?;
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
            let held = state.map(|state| (state, super::store::open_state(db, shared.id)));
            (cause, held)
        });
        let (state, views) = match written {
            Ok(written) => written,
            Err((cause, held)) => return Err(self.fail_holding(cause, held)),
        };
        self.commits += 1;
        self.committed = true;
        #[cfg(test)]
        if std::mem::take(&mut self.fail_committed) {
            drop(state);
            return Err(self.fail(SessionError::Unconfirmed(None)));
        }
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
    /// it is held, and no lock is held across the read: under one, an in-memory
    /// session's read through its writer's connection could wait on a holder of
    /// that connection waiting on the lock.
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
        if state.listed != self.told {
            self.told.clone_from(&state.listed);
            self.shared.listed.send_modify(|told| *told += 1);
        }
        drop(state);
        self.outbox
            .extend(effects.into_iter().map(Outgoing::Effect));
        value
    }

    /// Show the session asking in its list row while a prompt the observation holds
    /// stands, as a post that changed whether one does asks. Prompts are posted outside
    /// the core, so this reads them as they then are: one asked and answered before it
    /// runs tells nothing.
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
                let opened = super::store::open_state(&db, shared.id);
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
        let mut editions = std::collections::HashMap::new();
        for (offset, (agent, mut event)) in entries.into_iter().enumerate() {
            if let SessionEvent::AgentStarted {
                mode: Some(mode), ..
            }
            | SessionEvent::ModeChanged { mode, .. } = &mut event
                && let Some(definition) = &mode.definition
            {
                let latest =
                    (editions.get(&mode.name)).or_else(|| state.contracts.edition(&mode.name));
                if latest == Some(definition) {
                    mode.definition = None;
                } else {
                    editions.insert(mode.name.clone(), definition.clone());
                }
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
    use crate::agent::tests::{answer, ephemeral_session, mode, mode_name};
    use crate::agent::{Harness, HarnessConfig, Modes, QueuedPrompt, Root, SessionHandle};
    use crate::session::CoreState;
    use crate::tests::bounded;
    use skyhook_display::interaction::{Asked, PromptId};
    use skyhook_display::session::TurnFailure;
    use skyhook_display::session::{AgentActivity, RootTurn, RuntimeEvent, TitleSource};
    use skyhook_display::tool::policy::Capability;
    use std::sync::Arc;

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

    /// How many changes of a session's row its host was told, and the row: its title,
    /// its mode, where its root's turn stands, and whether it asks anything.
    type Row = (
        u64,
        Option<(String, TitleSource)>,
        Option<String>,
        &'static str,
        bool,
    );

    fn row(session: &SessionHandle, told: &tokio::sync::watch::Receiver<u64>) -> Row {
        let summary = session.store().read(CoreState::summary);
        let turn = match summary.turn {
            RootTurn::Idle => "idle",
            RootTurn::Working => "working",
            RootTurn::Stopped(TurnFailure::Interrupted) => "interrupted",
            RootTurn::Stopped(TurnFailure::Cancelled) => "cancelled",
            RootTurn::Stopped(TurnFailure::Failed(_)) => "failed",
        };
        let title = summary.title.map(|title| (title.text, title.source));
        let mode = summary.mode.map(|mode| mode.to_string());
        (*told.borrow(), title, mode, turn, summary.asking)
    }

    /// A session's host is told each change of what its list row shows beside its
    /// counters, once, as the row reads it: its root starting work and finishing it,
    /// however many requests and queued inputs its turn takes; a batch the root refuses,
    /// which fails the turn it starts, and that batch taken back; its first prompt's
    /// title and a rename; a mode taken mid-turn; an interrupt; the first of the prompts
    /// it asks, and the last of them answered; a prompt standing as its journal fails.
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
        let model = "test/root".parse().unwrap();
        let mut config = HarnessConfig::new(workspace, sessions, host, models, model);
        config.modes = Modes::of(modes.into(), mode_name("work"));
        let harness = Harness::new(config);
        let session = ephemeral_session(&harness.await.unwrap()).await;
        let told = session.store().listed();
        // The root's start gave the row its mode, as the session was made.
        let work = || Some("work".to_owned());
        assert_eq!(row(&session, &told), (1, None, work(), "idle", false));

        let image = skyhook_media::Attachment::Image {
            file: None,
            image: crate::tests::png(b"").await,
        };
        let many = QueuedPrompt {
            text: "many".into(),
            attachments: vec![image; crate::agent::ImageBudget::MAX_IMAGES + 1],
            options: session.selection(None, None).unwrap(),
        };
        let rows = bounded(enqueue_prompts(&session, vec![many]))
            .await
            .unwrap();
        let failed =
            |root: &AgentActivity| matches!(root, AgentActivity::Stopped(TurnFailure::Failed(_)));
        root_until(&session, failed).await;
        assert_eq!(row(&session, &told), (3, None, work(), "failed", false));
        assert!(bounded(session.withdraw(rows[0])).await.is_some());
        root_until(&session, |root| matches!(root, AgentActivity::Idle)).await;
        assert_eq!(row(&session, &told), (4, None, work(), "idle", false));

        let prompted = {
            let session = session.clone();
            tokio::spawn(async move { session.prompt("go").await })
        };
        script.request(0).await;
        let go = || Some(("go".to_owned(), TitleSource::Prompt));
        assert_eq!(row(&session, &told), (6, go(), work(), "working", false));
        let look = QueuedPrompt {
            text: "look".into(),
            attachments: Vec::new(),
            options: session.selection(None, Some(&mode_name("look"))).unwrap(),
        };
        bounded(enqueue_prompts(&session, vec![look]))
            .await
            .unwrap();
        script.release(0);
        script.request(1).await;
        let look = || Some("look".to_owned());
        assert_eq!(row(&session, &told), (7, go(), look(), "working", false));
        bounded(session.interrupt()).await;
        drop(bounded(prompted).await.unwrap());
        root_until(&session, |root| !root.is_busy()).await;
        assert_eq!(
            row(&session, &told),
            (8, go(), look(), "interrupted", false)
        );

        bounded(session.rename(Some("named".to_owned())))
            .await
            .unwrap();
        let named = || Some(("named".to_owned(), TitleSource::User));
        assert_eq!(
            row(&session, &told),
            (9, named(), look(), "interrupted", false)
        );

        assert_eq!(bounded(session.prompt("again")).await.unwrap(), "done");
        root_until(&session, |root| matches!(root, AgentActivity::Idle)).await;
        assert_eq!(row(&session, &told), (11, named(), look(), "idle", false));

        let asked = |prompt| RuntimeEvent::Asked {
            prompt: PromptId(prompt),
            asked: Arc::new(Asked::Questions {
                questions: Vec::new(),
                agent: session.root_agent().clone(),
                background: false,
            }),
        };
        let unasked = |prompt| RuntimeEvent::Unasked(PromptId(prompt));
        let prompts = [
            (asked(0), 12, true),
            (asked(1), 12, true),
            (unasked(0), 12, true),
            (unasked(1), 13, false),
        ];
        let store = session.store();
        for (event, changes, asking) in prompts {
            store.post(event);
            // Behind what the post queued on the core.
            bounded(store.live(|_| ())).await;
            let shown = (changes, named(), look(), "idle", asking);
            assert_eq!(row(&session, &told), shown);
        }

        // A journal that fails as it commits the title's removal reopens without it, and
        // leaves the prompt standing, which the row still shows.
        store.post(asked(2));
        bounded(store.fail_committed()).await;
        assert!(bounded(session.rename(None)).await.is_err());
        assert!(store.read(|state| state.failure().is_some()));
        assert_eq!(row(&session, &told), (15, go(), look(), "idle", true));
        let _ = bounded(session.shutdown()).await;
    }
}
