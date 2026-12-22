//! Session persistence in one normalized SQLite database per session.
pub(crate) mod agent_state;
mod blob;
mod contract;
mod core;
mod db;
mod error;
pub(crate) mod extension;
mod history;
pub(crate) mod observation;
mod pages;
mod schema;
pub mod stats;
mod store;
pub(crate) mod todo;

pub use blob::BlobError;
pub(crate) use contract::{
    Applied, AppliedDelegation, AppliedMode, Contract, Contracts, Journaled,
};
pub(crate) use core::{Command, CoreState, Dirty, Key, Plan, Prepared, Wait, refusal};
pub(crate) use db::{
    CaptureBytes, CaptureExtent, CaptureRow, JobRow, OutputRows, Product, Reads, SavedRows,
    SharedDb, StagedBytes, StagedCapture, Stored, TargetFile, WrittenCapture,
};
pub use db::{ModelUse, agent_job_briefs, agent_row, models, prompts};
pub(crate) use error::JOURNAL_FAILED;
pub use error::{Foreign, SessionError};
pub use extension::{AgentJobTexts, ExtensionDb, Unconfirmed};
pub(crate) use history::Projected;
pub use history::Projection;
pub(crate) use history::{CompletedRequest, OpenedHistory, Requested};
pub use observation::Observation;
pub(crate) use observation::Sent;
pub use schema::{ProductImage, Schema};
pub use store::SessionStore;
pub(crate) use store::{Journal, OutputChanges, Posts, Responses};
pub(crate) use store::{LiveTail, OwnSpills};
pub(crate) use todo::{ReplaceError, TodoUpdate};

#[cfg(test)]
pub(crate) mod tests {
    //! Session tests, and fixtures other modules reuse: every journaled entry references a
    //! started agent, so tests start the agents they write for.

    pub(crate) use super::extension::tests::TABLES;
    use super::schema::BASELINE;
    use super::store::DATABASE_FILE;
    use super::*;
    use crate::tests::TestRuntime;
    use crate::tests::new_id;
    use serde_json::json;
    use skyhook_base::job::JobId;
    use skyhook_display::identity::{AgentId, SessionId};
    use skyhook_display::session::*;
    use skyhook_display::tool::ToolDefinition;
    use skyhook_display::tool::policy::Capability;
    use skyhook_display::tool::policy::ModeCapabilities;
    use skyhook_display::{
        provider::protocol::{HistoryLifetime, ModelRequest, SystemSegment, Usage},
        session::TurnFailure,
    };
    use skyhook_tools::target::ExecutionLocation;
    use std::assert_matches;
    use std::{path::Path, sync::Arc};

    impl SessionStore {
        /// Fail every later sync of the journal, as a failed write-back does.
        pub(crate) fn fail_syncs(&self) {
            self.inner.db.fail_syncs();
        }

        pub(crate) async fn inherit_lock(&self) -> Option<std::fs::File> {
            let inherit = |writer: &mut core::Writer| {
                (writer.owner.as_ref()).and_then(|lock| lock.0.try_clone().ok())
            };
            self.inner.core.call(inherit).await.unwrap()
        }

        /// The session as a reopen opens it, over the same database. Its appends do
        /// not reach this store's state.
        pub(crate) fn replica(&self) -> Self {
            let (id, schema) = (self.id(), self.inner.shared.schema);
            let opened = |db: &_| store::open_state(db, id, schema.presentation());
            let state = self.test_reads().read(opened).unwrap();
            let (db, directory) = (self.inner.db.clone(), self.inner.shared.directory.clone());
            let journal = self.test_journal();
            // Its source owns the log they share.
            let connections = (db.clone(), journal.clone());
            let identity = (id, directory, schema);
            let started = core::Core::start(identity, state, connections, None);
            let (shared, core) = started.unwrap();
            Self {
                inner: Arc::new(store::StoreInner {
                    host: self.host().clone(),
                    shared,
                    db,
                    journal,
                    core,
                    extension: self.inner.extension.clone(),
                }),
            }
        }

        /// Replace a stored blob's bytes, or delete it, as disk corruption would.
        pub(crate) fn corrupt_blob(&self, blob: skyhook_media::BlobDigest, bytes: Option<Vec<u8>>) {
            let key = blob.to_bytes().to_vec();
            let db = self.outputs();
            let db = db.lock();
            match bytes {
                Some(bytes) => db.execute(
                    "UPDATE blob SET bytes = ?1 WHERE sha256 = ?2",
                    crate::db::params![bytes, key],
                ),
                None => db.execute(
                    "DELETE FROM blob WHERE sha256 = ?1",
                    crate::db::params![key],
                ),
            }
            .unwrap();
        }

        /// Read a blob bounded by `limit`, verified against its digest and size.
        pub(crate) async fn read_blob(
            &self,
            blob: &skyhook_media::BlobRef,
            limit: usize,
        ) -> Result<Vec<u8>, SessionError> {
            let blob = *blob;
            self.snapshot(move |db| blob::read_blob(db, blob, limit))
                .await
        }

        /// Run `read` against one snapshot of the committed journal.
        pub(crate) fn test_read<T>(
            &self,
            read: impl FnOnce(&crate::db::Db) -> crate::db::DbResult<T>,
        ) -> crate::db::DbResult<T> {
            self.test_reads().read(read)
        }

        /// Every committed record.
        pub(crate) fn records(&self) -> Vec<Arc<EventRecord>> {
            let id = self.id();
            let read = |db: &crate::db::Db| db::decode_records(db, id, db::Entries::All);
            self.test_reads().read(read).unwrap()
        }

        /// The committed journal, for a test reading it on any thread.
        pub(crate) fn test_journal(&self) -> Journal {
            Journal {
                session: self.id(),
                reads: self.test_reads(),
            }
        }

        /// Reads a test may run on its own thread, on a connection of their own.
        pub(crate) fn test_reads(&self) -> Reads {
            let path = self.inner.shared.directory.join(DATABASE_FILE);
            let own = crate::db::Own::new(path, db::opener());
            Reads::Own(Arc::new(own), self.inner.shared.schema.latest())
        }

        /// Move the phase as `command` does, journaling nothing.
        pub(crate) async fn enter(&self, command: Command) -> Result<(), SessionError> {
            let nothing = |_: &CoreState| Ok(Plan::journal(Vec::new()));
            self.commit(command, nothing).await
        }

        /// Commit `event` with the events `follow` builds from its sequence, in one
        /// transaction.
        pub(crate) async fn append_then(
            &self,
            agent: AgentId,
            event: SessionEvent,
            follow: impl FnOnce(RecordSeq) -> Vec<(AgentId, SessionEvent)> + Send + 'static,
        ) -> Result<Vec<Arc<EventRecord>>, SessionError> {
            let records = |_: &mut CoreState, records: &[Arc<EventRecord>]| records.to_vec();
            self.commit(Command::Journal, move |state| {
                let mut events = vec![(agent, event)];
                events.extend(follow(state.next_sequence()));
                Ok(Plan::new(events, records))
            })
            .await
        }
    }

    /// Refuses, while held, every write `rule` matches, as a failing journal does.
    /// `rule` is a trigger's timing and event, such as `BEFORE INSERT ON job_finish`.
    pub(crate) struct Refusal(SharedDb, String);

    pub(crate) fn refuse(store: &SessionStore, rule: &str) -> Refusal {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("refuse_{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let db = store.outputs();
        let trigger = format!(
            "CREATE TEMP TRIGGER {name} {rule} BEGIN SELECT RAISE(ABORT, 'injected fault'); END;"
        );
        db.lock().batch(&trigger).unwrap();
        Refusal(db, name)
    }

    impl Drop for Refusal {
        fn drop(&mut self) {
            // A session closed since takes no writes, so it has nothing to refuse.
            let _ = self.0.lock().batch(&format!("DROP TRIGGER {}", self.1));
        }
    }

    /// Every request `records` journal, as their rows leave it, and what folding each
    /// record decided.
    #[derive(Default)]
    pub(crate) struct Folded {
        pub(crate) requests: std::collections::BTreeMap<RequestSeq, RequestRecord>,
        pub(crate) facts: std::collections::HashMap<RecordSeq, Fact>,
    }

    pub(crate) fn fold(records: &[Arc<EventRecord>]) -> Folded {
        let mut ledger = ResidentLedger::default();
        let mut agents = super::agent_state::AgentStates::default();
        let facts = (records.iter())
            .filter_map(|record| Some((record.sequence, agents.apply(record, &mut ledger)?)))
            .collect();
        let requests = agents.take_unwritten().requests;
        Folded { requests, facts }
    }

    impl Folded {
        pub(crate) fn usage(&self) -> Usage {
            let mut usage = Usage::default();
            for request in self.requests.values() {
                usage.accumulate(request.usage);
            }
            usage
        }
    }

    /// The record journaled at `sequence`. Records must be in sequence order.
    pub(crate) fn record_at(
        records: &[Arc<EventRecord>],
        sequence: RecordSeq,
    ) -> Option<&EventRecord> {
        let index = records
            .binary_search_by_key(&sequence, |record| record.sequence)
            .ok()?;
        Some(&records[index])
    }

    /// The purpose of the context the request journaled as `record` was issued under,
    /// as `records` hold it.
    pub(crate) fn request_purpose(
        records: &[Arc<EventRecord>],
        record: &EventRecord,
    ) -> Option<ModelPurpose> {
        let SessionEvent::ModelRequested { context, .. } = &record.event else {
            return None;
        };
        match &record_at(records, *context)?.event {
            SessionEvent::ModelContext { context } => Some(context.purpose),
            _ => None,
        }
    }

    /// Whether anything still keeps `store`'s session open.
    pub(crate) fn kept(store: &SessionStore) -> impl Fn() -> bool + use<> {
        let weak = Arc::downgrade(&store.inner);
        move || weak.strong_count() > 0
    }

    /// A wait on `agent`'s records, those journaled so far and each applied after,
    /// that resolves with what `decide` makes of them once it decides.
    pub(crate) fn on_records<T: Send + 'static>(
        store: &SessionStore,
        agent: &AgentId,
        decide: impl Fn(&[Arc<EventRecord>]) -> Option<T> + Send + Sync + 'static,
    ) -> Wait<T> {
        let (through, feed) = store.inner.shared.observed().subscribe(agent, |_| true);
        let journaled = (store.records().into_iter())
            .filter(|record| record.sequence <= through && &record.agent == agent)
            .collect::<Vec<_>>();
        let fed = std::sync::Mutex::new((feed, journaled));
        Wait::on([Key::Agent(agent.clone())], move |_| {
            let (feed, records) = &mut *fed.lock().unwrap();
            records.extend(feed.try_iter());
            decide(records)
        })
    }

    /// Start `start`'s future in the change that applies the first record of
    /// `agent` from here on that `matches` accepts, before that commit's caller
    /// hears back or its effects run, so what the future queues on the core
    /// first runs right behind that commit, and returns the future's output. Its
    /// first poll runs on the core, where it must queue work rather than read
    /// the state.
    pub(crate) async fn on_commit<F, S>(
        store: &SessionStore,
        agent: &AgentId,
        matches: fn(&SessionEvent) -> bool,
        start: S,
    ) -> impl std::future::Future<Output = F::Output> + use<F, S>
    where
        F: std::future::Future + Send + 'static,
        S: FnOnce() -> F + Send + 'static,
    {
        use tokio::sync::oneshot::channel;
        let ((armed, arming), (started, starting)) = (channel(), channel());
        let start = std::sync::Mutex::new(Some((start, started)));
        let (_, feed) = store.inner.shared.observed().subscribe(agent, |_| true);
        // What the agent's records applied so far hold, kept once one matched.
        let fed = std::sync::Mutex::new((feed, false));
        let from = move |_: &mut CoreState| {
            let _ = armed.send(());
        };
        let key = Key::Agent(agent.clone());
        let applied = move |()| {
            let decide = move |_: &CoreState| {
                let (feed, matched) = &mut *fed.lock().unwrap();
                *matched |= feed.try_iter().any(|record| matches(&record.event));
                matched.then_some(())
            };
            let take = move |_: &mut CoreState, ()| {
                let Some((start, started)) = start.lock().unwrap().take() else {
                    return;
                };
                // Erased, which keeps proving the wait `Send` and `Sync` shallow.
                let mut future: std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>> =
                    Box::pin(start());
                let mut context = std::task::Context::from_waker(std::task::Waker::noop());
                assert!(std::future::Future::poll(future.as_mut(), &mut context).is_pending());
                let _ = started.send(future);
            };
            Wait::taking([key], decide, take)
        };
        let store = store.clone();
        tokio::spawn(async move { store.until_after(from, applied).await });
        arming.await.unwrap();
        async move { starting.await.unwrap().await }
    }

    /// Holds the session's connection from another thread until dropped: output
    /// writes wait for it, and so does the core at its next commit, with every
    /// command queued behind that commit, in order.
    pub(crate) struct HeldConnection {
        _release: std::sync::mpsc::Sender<()>,
    }

    pub(crate) fn hold_connection(store: &SessionStore) -> HeldConnection {
        let db = store.outputs();
        let (held, holding) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let _connection = db.lock();
            held.send(()).unwrap();
            let _ = released.recv();
        });
        holding.recv().unwrap();
        HeldConnection { _release: release }
    }

    /// Reopen the session `id` and activate it, as a reopened session's first
    /// change does, so it takes appends.
    pub(crate) async fn reopen(root: &Path, id: SessionId) -> SessionStore {
        let store = SessionStore::open(root, id, &host(), Schema::JOURNAL)
            .await
            .unwrap();
        store.enter(Command::Activate).await.unwrap();
        store
    }

    /// `agent`'s history as the journal holds it now, read as an opening context reads it.
    pub(crate) async fn projected(store: &SessionStore, agent: &AgentId) -> Projection {
        store.open_history(agent).await.unwrap().projection
    }

    /// Journal a session start and its root agent; returns the root.
    pub(crate) async fn started(store: &SessionStore, workspace: &Path) -> AgentId {
        let agent = AgentId::root(store.id());
        store
            .append_all(start_events(&agent, workspace))
            .await
            .unwrap();
        agent
    }

    /// Start `parent`'s child `index` in any store.
    pub(crate) async fn start_child(
        store: &SessionStore,
        parent: &AgentId,
        index: u32,
        owner_job: Option<JobId>,
        workspace: &Path,
    ) -> AgentId {
        let child = parent.child(index);
        let location = ExecutionLocation::root(crate::tests::text(workspace));
        store
            .append(child.clone(), child_started(owner_job, location))
            .await
            .unwrap();
        child
    }

    /// Journal `targets` as `agent`'s, their definitions beside the record that pins them.
    pub(crate) async fn define(
        store: &SessionStore,
        agent: AgentId,
        targets: Vec<crate::target::TargetDefinition>,
    ) {
        let pinned = crate::target::pins(&targets);
        let upserted = SessionEvent::TargetsUpserted { targets: pinned };
        let plan = move |_: &CoreState| {
            Ok::<_, SessionError>(Plan::journal(vec![(agent, upserted)]).defining(targets))
        };
        store.commit(Command::Journal, plan).await.unwrap();
    }

    /// The product test sessions record, as [`start_events`] names it.
    pub(crate) fn host() -> skyhook_display::identity::HostName {
        "test".parse().unwrap()
    }

    pub(crate) fn start_events(agent: &AgentId, workspace: &Path) -> Vec<(AgentId, SessionEvent)> {
        vec![
            (
                agent.clone(),
                SessionEvent::SessionStarted {
                    host: host(),
                    targets: Vec::new(),
                    blocked: ModeCapabilities::empty(),
                },
            ),
            (agent.clone(), agent_started(workspace)),
        ]
    }

    pub(crate) fn profile() -> ProfileSnapshot {
        ProfileSnapshot {
            name: "test/test".parse().unwrap(),
            profile: crate::tests::profile("test", false),
        }
    }

    pub(crate) fn usage(input: u64, cached: u64, output: u64) -> Usage {
        Usage::prompted(input, cached, 0, output)
    }

    /// A request against `context` with no checkpoint or history range.
    pub(crate) fn requested(context: RecordSeq) -> SessionEvent {
        SessionEvent::ModelRequested {
            context,
            checkpoint: None,
            through: None,
            from: None,
            tail: Vec::new(),
            history_lifetime: Default::default(),
        }
    }

    pub(crate) fn attempt(request: RequestSeq, attempt: u64) -> SessionEvent {
        SessionEvent::ModelAttemptStarted(AttemptRef { request, attempt })
    }

    pub(crate) fn record(agent: &AgentId, sequence: u64, event: SessionEvent) -> Arc<EventRecord> {
        Arc::new(EventRecord {
            sequence: RecordSeq::new(sequence),
            timestamp_millis: 0,
            agent: agent.clone(),
            event,
        })
    }

    /// Job `job` created for `role` in the root workspace; only an agent job
    /// accepts input.
    pub(crate) fn job_created(job: JobId, role: skyhook_display::job::JobRole) -> SessionEvent {
        let spec = skyhook_display::job::JobSpec {
            role,
            arguments: serde_json::Value::Null,
            accepts_input: role == skyhook_display::job::JobRole::Agent,
            ..crate::tests::job_spec(role.as_str())
        };
        let spec = Arc::new(spec);
        SessionEvent::job_created(job, spec)
    }

    pub(crate) fn agent_started(workspace: &Path) -> SessionEvent {
        child_started(None, ExecutionLocation::root(crate::tests::text(workspace)))
    }

    /// An agent start owned by `owner_job` at `location`, for fixtures that script children.
    pub(crate) fn child_started(
        owner_job: Option<JobId>,
        location: ExecutionLocation,
    ) -> SessionEvent {
        SessionEvent::AgentStarted {
            owner_job,
            profile: profile(),
            available_depth: 0,
            mode: None,
            delegation: None,
            capabilities: [Capability::Read].into_iter().collect(),
            location,
        }
    }

    /// An on-disk session journaled under `root/sessions`, its id and its root.
    async fn fresh() -> (tempfile::TempDir, SessionStore, SessionId, AgentId) {
        let TestRuntime {
            root, store, agent, ..
        } = TestRuntime::new().await;
        let id = store.id();
        (root, store, id, agent)
    }

    pub(crate) fn text_message(text: &str) -> Message {
        Message::User(vec![UserPart::Text { text: text.into() }])
    }

    pub(crate) fn committed(message: Message) -> SessionEvent {
        SessionEvent::MessageCommitted { message }
    }

    pub(crate) fn requested_history(
        context: RecordSeq,
        checkpoint: Option<RecordSeq>,
        history: &[RecordSeq],
        tail: &str,
        history_lifetime: HistoryLifetime,
    ) -> SessionEvent {
        SessionEvent::ModelRequested {
            context,
            checkpoint,
            through: history.last().map(|source| source.message()),
            from: None,
            tail: vec![text_message(tail)],
            history_lifetime,
        }
    }

    pub(crate) fn context(
        purpose: ModelPurpose,
        provider: &str,
        model: &str,
        system: &str,
    ) -> SessionEvent {
        let mut profile = profile();
        profile.name.provider = provider.parse().unwrap();
        profile.profile.model = model.parse().unwrap();
        profile.profile.reasoning = Some(skyhook_display::provider::model::Effort::High);
        SessionEvent::ModelContext {
            context: skyhook_display::session::ModelContext {
                purpose,
                profile,
                system: vec![SystemSegment {
                    text: system.into(),
                    cache: true,
                }],
                tools: vec![std::sync::Arc::new(ToolDefinition {
                    name: "read".into(),
                    description: "original description".into(),
                    input_schema: json!({"type":"object"}),
                })],
                response_schema: Some(skyhook_display::provider::protocol::ResponseSchema::new("answer", json!({"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false})).unwrap()),
            },
        }
    }

    pub(crate) fn sequences(projection: &Projection) -> Vec<u64> {
        projection
            .messages
            .iter()
            .map(|projected| projected.sequence.get())
            .collect()
    }

    /// A command queued before its caller's runtime shuts down still commits:
    /// the shutdown drops only the waiter, which reports nothing.
    #[test]
    fn a_command_outlives_its_runtime() {
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
        };
        let first = runtime().unwrap();
        let (root, store, id, agent) = first.block_on(fresh());
        let sessions = root.path().join("sessions");
        let held = hold_connection(&store);
        let mut appending = Box::pin(store.append(agent, SessionEvent::AgentInterrupted));
        first.block_on(async { assert!(futures_util::poll!(&mut appending).is_pending()) });
        drop(appending);
        drop(first);
        drop(held);
        drop(store);
        let replay = runtime().unwrap().block_on(SessionStore::open(
            &sessions,
            id,
            &host(),
            Schema::JOURNAL,
        ));
        let last = replay.unwrap().records().pop().unwrap();
        assert_matches!(last.event, SessionEvent::AgentInterrupted);
    }

    /// Output can be captured for a committed job even while its publication waits.
    #[tokio::test]
    async fn output_can_be_written_while_a_commit_publishes() {
        use crate::tests::bounded;
        use skyhook_tools::output::{CaptureKind, FieldPointer};
        let (_root, store, _, agent) = fresh().await;
        let job = JobId::new(1).unwrap();
        let (reached, publishing) = tokio::sync::oneshot::channel();
        let (resume, resumed) = tokio::sync::oneshot::channel::<()>();
        let live = move |_: &mut CoreState, _: &[Arc<EventRecord>]| {
            let _ = reached.send(());
            let _ = resumed.blocking_recv();
        };
        let entries = vec![(agent, job_created(job, skyhook_display::job::JobRole::Tool))];
        let plan = move |_: &CoreState| Ok::<_, SessionError>(Plan::new(entries, live));
        let db = store.outputs();
        let appending = tokio::spawn(async move { store.commit(Command::Journal, plan).await });
        bounded(publishing).await.unwrap();
        let capture = tokio::task::spawn_blocking(move || {
            let run = crate::job::Run(job, Default::default());
            let field = FieldPointer::result().property("stdout");
            let capture = db
                .create_capture(run, &field, CaptureKind::Text)
                .unwrap()
                .unwrap();
            db.append_capture(capture, CaptureExtent::default(), b"ok")
                .unwrap()
        });
        assert_eq!(bounded(capture).await.unwrap().bytes, 2);
        resume.send(()).unwrap();
        bounded(appending).await.unwrap().unwrap();
    }

    /// Park the core until the returned sender is used, which then leaves the
    /// commands queued meanwhile to run as one group; the handle ends with the park.
    async fn parked(
        store: &SessionStore,
    ) -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
        let (parked, parking) = tokio::sync::oneshot::channel();
        let (resume, resumed) = std::sync::mpsc::channel::<()>();
        let store = store.clone();
        let park = tokio::spawn(async move {
            let park = move |_: &mut CoreState| {
                let _ = parked.send(());
                let _ = resumed.recv();
            };
            store.live(park).await
        });
        parking.await.unwrap();
        (resume, park)
    }

    /// An entry naming an agent the session has not started, another session's or a
    /// child it never started, is refused to its caller with nothing journaled, and
    /// the session runs on.
    #[tokio::test]
    async fn an_entry_naming_an_agent_the_session_has_not_started_is_refused() {
        let (_root, store, _id, agent) = fresh().await;
        let status = || SessionEvent::Status {
            message: "a note".to_owned(),
        };
        let journaled = store.applied();
        for stranger in [
            AgentId::root(SessionId::from_bytes([9; 16])),
            agent.child(77),
        ] {
            let refused = store.append(stranger.clone(), status()).await;
            assert_matches!(refused, Err(SessionError::NoAgent(named)) if named == stranger);
        }
        assert_eq!(store.applied(), journaled);
        assert!(store.read(|state| state.phase().runs()));
        store.append(agent, status()).await.unwrap();
    }

    /// The commands queued together commit as one group, which one sync makes
    /// durable, each planned against the state the ones before it leave: one its
    /// plan refuses is refused alone, and the others commit and reply in order.
    #[tokio::test]
    async fn a_refused_plan_in_a_group_leaves_its_neighbours_committed() {
        let (_root, store, _id, agent) = fresh().await;
        let (resume, park) = parked(&store).await;
        // Each queues as it is first polled.
        let mut first = Box::pin(store.append(agent.clone(), SessionEvent::AgentInterrupted));
        assert!(futures_util::poll!(&mut first).is_pending());
        let (seen, saw) = tokio::sync::oneshot::channel();
        let stranger = agent.child(77);
        let refusing = move |state: &CoreState| {
            let _ = seen.send(state.next_sequence());
            Err::<Plan<()>, _>(SessionError::NoAgent(stranger))
        };
        let mut refused = Box::pin(store.commit(Command::Journal, refusing));
        assert!(futures_util::poll!(&mut refused).is_pending());
        let mut last = Box::pin(store.append(agent.clone(), SessionEvent::AgentCompleted));
        assert!(futures_util::poll!(&mut last).is_pending());
        resume.send(()).unwrap();
        crate::tests::bounded(park).await.unwrap();
        let first = crate::tests::bounded(first).await.unwrap();
        assert_matches!(
            crate::tests::bounded(refused).await,
            Err(SessionError::NoAgent(_))
        );
        let last = crate::tests::bounded(last).await.unwrap();
        assert_eq!(saw.await.unwrap(), first.sequence.next());
        assert_eq!(last.sequence, first.sequence.next());
        let records = store.records();
        assert_eq!(&records[records.len() - 2..], [first, last]);
        assert_eq!(store.inner.db.unsynced(), 0);
    }

    /// A group whose sync fails stops the session: what committed in it reports
    /// the failure, and so do a drain and a close queued behind it.
    #[tokio::test]
    async fn a_failed_group_sync_fails_the_drain_and_close_behind_its_commits() {
        let (_root, store, _id, agent) = fresh().await;
        let (resume, park) = parked(&store).await;
        store.inner.db.fail_syncs();
        let mut appended = Box::pin(store.append(agent, SessionEvent::AgentInterrupted));
        assert!(futures_util::poll!(&mut appended).is_pending());
        let mut drained = Box::pin(store.drain());
        assert!(futures_util::poll!(&mut drained).is_pending());
        let mut closed = Box::pin(store.close());
        assert!(futures_util::poll!(&mut closed).is_pending());
        resume.send(()).unwrap();
        crate::tests::bounded(park).await.unwrap();
        for reply in [
            crate::tests::bounded(appended).await.map(drop),
            crate::tests::bounded(drained).await,
            crate::tests::bounded(closed).await,
        ] {
            assert_matches!(reply, Err(SessionError::JournalFailed(failure))
                if matches!(failure.as_ref(), SessionError::Unconfirmed(Some(_))));
        }
    }

    /// Every writer failure stops the session: the command that met it reports
    /// it, as does every later write, a blob's too, and closing, which still
    /// frees the session; every wait resolves with it. The connection takes no
    /// more writes, and the failed change applies nothing live, not even what it
    /// deferred. Reopening sees exactly what committed, which the failed session
    /// already shows, and a session whose only append was refused is removed.
    #[tokio::test]
    async fn every_writer_failure_stops_the_journal_and_reopen_sees_what_committed() {
        use std::sync::atomic::{AtomicBool, Ordering};
        enum Fault {
            /// A row its fold writes is refused, after the fold.
            Rejected,
            /// Lost while planning, before it was accepted.
            Lost,
            /// Lost applying what it committed.
            Applied,
            Blob,
        }
        for fault in [Fault::Rejected, Fault::Lost, Fault::Applied, Fault::Blob] {
            let (root, store, id, agent) = fresh().await;
            let sessions = root.path().join("sessions");
            let before = store.records();
            let mut attached = store.observe().updates;
            let interrupted = || SessionEvent::AgentInterrupted;
            let waiting = store.until(Wait::on([], |_| None::<()>));
            let mut waiting = Box::pin(waiting);
            assert!(futures_util::poll!(&mut waiting).is_pending());
            let live = Arc::new(AtomicBool::new(false));
            let journal = |agent: AgentId| {
                let (ran, entries) = (live.clone(), vec![(agent, interrupted())]);
                let live = move |_: &mut CoreState, _: &[Arc<EventRecord>]| {
                    ran.store(true, Ordering::SeqCst);
                };
                store.commit::<(), SessionError>(Command::Journal, move |_| {
                    Ok(Plan::new(entries, live))
                })
            };
            let (failed, durable) = match fault {
                Fault::Rejected => {
                    let _refused = refuse(&store, "BEFORE INSERT ON agent_state");
                    (journal(agent.clone()).await, false)
                }
                Fault::Lost => {
                    let lost = |_| panic!("injected loss before acceptance");
                    let failed = store.append_then(agent.clone(), interrupted(), lost).await;
                    (failed.map(drop), false)
                }
                Fault::Applied => {
                    let entries = vec![(agent.clone(), interrupted())];
                    let ran = live.clone();
                    let applied = store.commit::<(), SessionError>(Command::Journal, move |_| {
                        Ok(Plan::new(entries, move |state, _| {
                            state.defer(move || ran.store(true, Ordering::SeqCst));
                            panic!("injected loss after commit")
                        }))
                    });
                    (applied.await, true)
                }
                Fault::Blob => {
                    let _refused = refuse(&store, "BEFORE INSERT ON blob");
                    (store.store_blob(b"refused").await.map(drop), false)
                }
            };
            let reason = failed.as_ref().unwrap_err().to_string();
            let same = |result: Result<(), SessionError>| {
                let Err(SessionError::JournalFailed(cause)) = result else {
                    return false;
                };
                matches!(
                    (&fault, cause.as_ref()),
                    (Fault::Rejected | Fault::Blob, SessionError::Database(_))
                        | (Fault::Lost, SessionError::WriterLost)
                        | (Fault::Applied, SessionError::Unconfirmed(None))
                )
            };
            assert!(same(failed));
            assert!(same(crate::tests::bounded(waiting).await));
            assert!(same(
                store.append(agent.clone(), interrupted()).await.map(drop)
            ));
            assert!(same(store.store_blob(b"later").await.map(drop)));
            assert!(same(store.drain().await));
            assert!(store.root().is_cancelled());
            let written = store
                .outputs()
                .lock()
                .batch("UPDATE blob SET bytes = bytes");
            assert!(written.is_err(), "the connection still takes writes");
            assert!(!live.load(Ordering::SeqCst), "a failed change applied live");
            assert_eq!(
                store.read(|state| state.phase().clone()),
                SessionPhase::Failed(reason.into())
            );
            // An observation attached before the failure is told it no longer follows
            // the session; observing again shows what reopening does.
            let told = std::iter::from_fn(|| attached.try_recv().ok()).any(|update| {
                matches!(
                    update.event,
                    skyhook_display::session::RuntimeEvent::Phase(SessionPhase::Failed(_))
                )
            });
            assert!(told, "the failure is published");
            let shown = |store: &SessionStore| {
                let root = |state: &CoreState| state.agent_states.get(&agent).cloned();
                let snapshot = store.observe().snapshot;
                (store.read(root), snapshot.applied, snapshot.requests)
            };
            let failed = shown(&store);
            assert!(same(store.close().await));
            let reopened = reopen(&sessions, id).await;
            assert_eq!(shown(&reopened), failed);
            let replay = reopened.records();
            assert_eq!(replay.len(), before.len() + usize::from(durable));
            let appended = reopened.append(agent.clone(), interrupted()).await.unwrap();
            assert_eq!(appended.sequence.get(), replay.len() as u64 + 1);
            assert!(same(store.append(agent, interrupted()).await.map(drop)));
            drop(reopened);
            if let Fault::Rejected = fault {
                let first = SessionStore::create(
                    &sessions,
                    new_id(),
                    "test".parse().unwrap(),
                    Schema::JOURNAL,
                )
                .await
                .unwrap();
                let refused = refuse(&first, "BEFORE INSERT ON entry");
                let start = start_events(&AgentId::root(first.id()), root.path());
                assert!(first.append_all(start).await.is_err());
                assert!(first.close().await.is_err());
                assert!(!first.inner.shared.directory.exists());
                drop(refused);
            }
        }
    }

    /// A wait that a panicking predicate drops resolves with the failure the
    /// panic leaves, though it drops before the session reads failed: here,
    /// while the failure waits for the connection.
    #[tokio::test]
    async fn a_wait_a_panic_drops_resolves_with_its_failure() {
        struct Woken(tokio::sync::Notify);
        impl std::task::Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.notify_one();
            }
        }
        let TestRuntime {
            root: _root,
            store,
            agent,
            ..
        } = TestRuntime::new().await;
        let mut waiting = Box::pin(store.until(Wait::on([], |_| None::<()>)));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        store.drain().await.unwrap();
        let woken = Arc::new(Woken(tokio::sync::Notify::new()));
        let waker = std::task::Waker::from(woken.clone());
        let mut poll = || (waiting.as_mut()).poll(&mut std::task::Context::from_waker(&waker));
        assert!(poll().is_pending(), "registered");
        // The predicate holds the connection, from another thread, before it panics.
        let (db, before) = (store.outputs(), store.read(CoreState::next_sequence));
        let held = Arc::new(std::sync::Barrier::new(2));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holding = held.clone();
        let holder = std::thread::spawn(move || {
            holding.wait();
            let _db = db.lock();
            holding.wait();
            let _ = released.recv();
        });
        let mut panicking = Box::pin(store.until(Wait::on(
            [Key::Agent(agent.clone())],
            move |state| {
                if state.next_sequence() > before {
                    held.wait();
                    held.wait();
                    panic!("injected predicate panic");
                }
                None::<()>
            },
        )));
        assert!(futures_util::poll!(&mut panicking).is_pending());
        store.drain().await.unwrap();
        let mut appending = Box::pin(store.append(agent, SessionEvent::AgentInterrupted));
        assert!(futures_util::poll!(&mut appending).is_pending());
        crate::tests::bounded(woken.0.notified()).await;
        assert!(poll().is_pending(), "answered before the failure");
        release.send(()).unwrap();
        holder.join().unwrap();
        let failed = |result| matches!(result, Err(SessionError::JournalFailed(_)));
        assert!(failed(crate::tests::bounded(waiting).await));
        assert!(failed(appending.await.map(drop)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_under_traffic_stops_admission_and_frees_the_lease_for_reopen() {
        let (root, store, id, agent) = fresh().await;
        let sessions = root.path().join("sessions");
        let mut events = store.observe().updates;
        let traffic = async {
            for _ in 0..3 {
                // Dropped waiters: one poll queues each commit ahead of `close`.
                let mut appending =
                    Box::pin(store.append(agent.clone(), SessionEvent::AgentInterrupted));
                let _ = futures_util::poll!(&mut appending);
            }
            store.close().await
        };
        let (blob, closed) = tokio::join!(store.store_blob(b"racing"), traffic);
        let blob = blob.unwrap();
        closed.unwrap();
        let late = store.append(agent, SessionEvent::AgentCompleted).await;
        assert_matches!(late, Err(SessionError::Refused(SessionPhase::Closed)));
        let reopened = reopen(&sessions, id).await;
        let records = reopened.records();
        assert_eq!(records.len(), 5);
        for committed in &records[2..] {
            let skyhook_display::session::RuntimeEvent::Record(record) =
                events.recv().await.unwrap().event
            else {
                panic!("only records were published");
            };
            assert_eq!(&record, committed);
        }
        let late = store.store_blob(b"late").await;
        assert_matches!(late, Err(SessionError::Refused(SessionPhase::Closed)));
        let current = reopened.store_blob(b"current").await.unwrap();
        for (blob, bytes) in [
            (blob, b"racing".as_slice()),
            (current, b"current".as_slice()),
        ] {
            assert_eq!(store.read_blob(&blob, usize::MAX).await.unwrap(), bytes);
        }
    }

    #[tokio::test]
    async fn owner_lock_excludes_competing_writers_but_not_readers() {
        let (root, store, id, agent) = fresh().await;
        let sessions = root.path().join("sessions");
        let missing = SessionId::from_bytes([9; 16]);
        assert!(!SessionStore::is_open(&sessions, missing).await.unwrap());
        store
            .append(agent.clone(), SessionEvent::AgentInterrupted)
            .await
            .unwrap();
        let path = sessions.join(id.to_string()).join(DATABASE_FILE);
        let before = std::fs::read(&path).unwrap();
        assert!(matches!(
            SessionStore::open(&sessions, id, &host(), Schema::JOURNAL).await,
            Err(SessionError::AlreadyOpen(locked)) if locked == id
        ));
        assert!(SessionStore::is_open(&sessions, id).await.unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        // Readers see committed records while the owner is live.
        let read = SessionStore::read_records(&sessions, id, &host(), Schema::JOURNAL)
            .await
            .unwrap();
        assert_eq!(read, store.records());
        // Model a descriptor briefly inherited by a concurrently spawned process.
        let inherited_lock = store.inherit_lock().await.unwrap();
        drop(store);
        let store = reopen(&sessions, id).await;
        drop(inherited_lock);
        assert!(SessionStore::is_open(&sessions, id).await.unwrap());
        assert_eq!(store.records(), read);
        let appended = store
            .append(agent, SessionEvent::AgentCompleted)
            .await
            .unwrap();
        assert_eq!(store.records().last(), Some(&appended));
        drop(store);
        assert!(!SessionStore::is_open(&sessions, id).await.unwrap());
    }

    /// Resume continues a root whose conversation still awaits the model, whose
    /// latest request of any purpose never completed, or whose turn failed;
    /// otherwise it is idle. A child's conversation is its own.
    #[tokio::test]
    async fn summary_reads_how_the_root_would_resume() {
        use skyhook_display::provider::protocol::{AssistantItem, ToolCall, ToolResult};
        use skyhook_display::session::Failure;
        use skyhook_display::session::RootTurn;
        let (root, store, id, agent) = fresh().await;
        let sessions = root.path().join("sessions");
        // The core, as resume reads it, agrees with the session list throughout.
        let stopped = async || {
            let listed = SessionStore::summary(&sessions, id, &host(), Schema::JOURNAL).await;
            let listed = listed.unwrap();
            let read = store.read(|state| state.stopped_turn(&agent));
            let turn = (read.clone()).map_or(RootTurn::Idle, RootTurn::Stopped);
            assert_eq!(turn, listed.turn);
            read
        };
        let append = async |event| store.append(agent.clone(), event).await.unwrap().sequence;
        let commit = async |message| append(SessionEvent::MessageCommitted { message }).await;
        let text = |text: &str| Message::User(vec![UserPart::Text { text: text.into() }]);
        let answer = || Message::Assistant(vec![AssistantItem::text("answer", 0, "done")]);
        let interrupted = Some(TurnFailure::Interrupted);
        assert_eq!(stopped().await, None);
        commit(text("prompt")).await;
        assert_eq!(stopped().await, interrupted);
        let context = crate::tests::model_context(ModelPurpose::Agent, profile());
        let context = append(SessionEvent::ModelContext { context }).await;
        let request = async || {
            let request = append(requested(context)).await.request();
            append(attempt(request, 1)).await;
            request
        };
        request().await;
        let call = ToolCall::new("call", "exec", serde_json::json!({})).unwrap();
        commit(Message::Assistant(vec![AssistantItem::tool_call(
            "tool", 0, call,
        )]))
        .await;
        assert_eq!(stopped().await, interrupted);
        let result = ToolResult {
            call_id: "call".into(),
            name: "exec".into(),
            result: serde_json::json!({}).into(),
            images: vec![],
            is_error: false,
        };
        commit(Message::Tool(result)).await;
        assert_eq!(stopped().await, interrupted);
        let second = request().await;
        let answered = commit(answer()).await;
        // An answer whose request never completed was cut short.
        assert_eq!(stopped().await, interrupted);
        let completed = SessionEvent::ResponseCompleted {
            attempt: AttemptRef {
                request: second,
                attempt: 1,
            },
            message: answered.message(),
            outcome: CompletedOutcome::Answer,
            reasoning: Vec::new(),
        };
        append(completed).await;
        assert_eq!(stopped().await, None);

        let context = crate::tests::model_context(ModelPurpose::Compaction, profile());
        let context = append(SessionEvent::ModelContext { context }).await;
        let summary = append(requested(context)).await.request();
        append(attempt(summary, 1)).await;
        assert_eq!(stopped().await, interrupted);
        let checkpoint = CompactionCheckpoint {
            frontier: answered,
            message: text("summary"),
            todos: Vec::new(),
            retained: Vec::new(),
            attempt: AttemptRef {
                request: summary,
                attempt: 1,
            },
            trigger: skyhook_display::session::CompactionTrigger::Occupancy(100),
        };
        append(SessionEvent::Compaction { checkpoint }).await;
        assert_eq!(stopped().await, None);
        let child = start_child(&store, &agent, 1, None, root.path()).await;
        let message = text("child prompt");
        let prompt = SessionEvent::MessageCommitted { message };
        store.append(child, prompt).await.unwrap();
        assert_eq!(stopped().await, None);

        // A failure stops only a turn still open: with nothing to continue it
        // leaves the root idle.
        let failure = Failure::Other("boom".into());
        let failed = || SessionEvent::AgentFailed {
            failure: failure.clone(),
        };
        append(failed()).await;
        assert_eq!(stopped().await, None);
        commit(text("again")).await;
        assert_eq!(stopped().await, interrupted);
        append(failed()).await;
        assert_eq!(stopped().await, Some(TurnFailure::Failed(failure.clone())));
    }

    /// The user's title holds until cleared, whatever automatic titles follow;
    /// otherwise the newest automatic title shows, and before any, the first prompt.
    /// Each reports where it came from.
    #[tokio::test]
    async fn summary_title_prefers_the_users_then_the_newest_automatic_one() {
        use TitleSource::{Generated, Prompt, User};
        let session = crate::tests::TestRuntime::new().await;
        let title = async |event| {
            let store = &session.store;
            store.append(session.agent.clone(), event).await.unwrap();
            store.title().await.unwrap()
        };
        let set = |title: &str, source| SessionEvent::TitleSet {
            title: title.into(),
            source,
        };
        let shown = |text: &str, source| {
            let text = text.into();
            Some(SessionTitle { text, source })
        };
        assert_eq!(session.store.title().await.unwrap(), None);
        let message = Message::User(vec![UserPart::Text {
            text: "first prompt".into(),
        }]);
        let committed = SessionEvent::MessageCommitted { message };
        assert_eq!(title(committed).await, shown("first prompt", Prompt));
        for (event, expected) in [
            (set("prompt", Prompt), shown("prompt", Prompt)),
            (set("generated", Generated), shown("generated", Generated)),
            (set("user", User), shown("user", User)),
            (set("later prompt", Prompt), shown("user", User)),
            (set("regenerated", Generated), shown("user", User)),
            (SessionEvent::TitleCleared, shown("regenerated", Generated)),
            (set("renamed", User), shown("renamed", User)),
        ] {
            assert_eq!(title(event).await, expected);
        }
    }

    #[tokio::test]
    async fn unsupported_databases_are_rejected() {
        let (root, store, id, _agent) = fresh().await;
        let sessions = root.path().join("sessions");
        drop(store);
        let path = sessions.join(id.to_string()).join(DATABASE_FILE);
        let raw = crate::db::Db::connect(&path, crate::db::OpenMode::Open).unwrap();
        raw.batch("PRAGMA journal_mode = DELETE").unwrap();
        let exact = "test\0suffix";
        raw.execute("UPDATE session SET host = ?1", crate::db::params![exact])
            .unwrap();
        let exact = exact.parse().unwrap();
        SessionStore::summary(&sessions, id, &exact, Schema::JOURNAL)
            .await
            .unwrap();
        // The host and public id are checked even before a product with entirely
        // different tables tries to read its dictionaries.
        assert!(matches!(
            SessionStore::open(&sessions, id, &host(), TABLES).await,
            Err(SessionError::Unsupported(Foreign::Product(made))) if made == exact
        ));
        raw.execute(
            "UPDATE session SET host = ?1, public_id = zeroblob(16)",
            crate::db::params![host().as_str()],
        )
        .unwrap();
        for result in [
            SessionStore::open(&sessions, id, &host(), TABLES)
                .await
                .map(drop),
            SessionStore::reopening(&sessions, id, &host(), TABLES, true)
                .await
                .map(drop),
            SessionStore::summary(&sessions, id, &host(), TABLES)
                .await
                .map(drop),
            SessionStore::stats(&sessions, id, &host(), TABLES)
                .await
                .map(drop),
            SessionStore::stats_row(&sessions, id, &host(), TABLES)
                .await
                .map(drop),
            ExtensionDb::inspect(&sessions, id, &host(), TABLES)
                .await
                .map(drop),
        ] {
            assert_matches!(
                result,
                Err(SessionError::Database(crate::db::DbError::Corrupt(_)))
            );
        }
        for version in [BASELINE - 1, Schema::JOURNAL.latest() + 1] {
            raw.batch(&format!("PRAGMA user_version = {version}"))
                .unwrap();
            for result in [
                SessionStore::discover(&sessions, id, &host(), Schema::JOURNAL, true)
                    .await
                    .map(drop),
                SessionStore::stats_row(&sessions, id, &host(), Schema::JOURNAL)
                    .await
                    .map(drop),
                SessionStore::open(&sessions, id, &host(), Schema::JOURNAL)
                    .await
                    .map(drop),
                SessionStore::read_records(&sessions, id, &host(), Schema::JOURNAL)
                    .await
                    .map(drop),
            ] {
                assert_matches!(
                    result,
                    Err(SessionError::Unsupported(Foreign::Version(v))) if v == version
                );
            }
        }
        raw.batch(&format!(
            "PRAGMA application_id = 0x534B5948; PRAGMA user_version = {BASELINE}"
        ))
        .unwrap();
        assert!(matches!(
            SessionStore::open(&sessions, id, &host(), Schema::JOURNAL).await,
            Err(SessionError::Unsupported(Foreign::Application(0x534B5948)))
        ));
        let mode = raw.query_row("PRAGMA journal_mode", Vec::new(), |row| {
            Ok(row.get::<String>(0)?)
        });
        assert_eq!(mode.unwrap().as_deref(), Some("delete"));
    }

    /// A job's status row says whether it stays resident from the transaction that
    /// changes it, through a restart, and the next open holds only the jobs it names.
    #[tokio::test]
    async fn status_rows_name_the_jobs_reopening_holds() {
        use skyhook_display::job::{AgentProgress, JobEnd, JobRole, JobState, JobTransition};
        use skyhook_display::session::{RuntimeState, StateJob, StateJobKind};
        let (root, store, id, agent) = fresh().await;
        let resident = |store: &SessionStore| {
            let sql = "SELECT job FROM job_status WHERE resident ORDER BY job";
            let read = |db: &crate::db::Db| db.query(sql, Vec::new(), |row| Ok(row.get::<u64>(0)?));
            store.test_reads().read(read).unwrap()
        };
        let held =
            |store: &SessionStore, job| store.read(|state| state.jobs.unheld([job]).is_empty());
        let job = JobId::new(1).unwrap();
        let append = async |event| store.append(agent.clone(), event).await.unwrap();
        let moved = |state| SessionEvent::JobStateChanged { job, state };
        let completed = || SessionEvent::JobFinished {
            job,
            state: JobEnd::Completed,
            diagnostic: None,
            images: Vec::new(),
            outcome: None,
        };
        append(job_created(job, JobRole::Tool)).await;
        append(moved(JobTransition::Pending)).await;
        append(moved(JobTransition::Running)).await;
        append(completed()).await;
        assert_eq!(resident(&store), [1]);
        append(SessionEvent::JobClaimed { job }).await;
        assert_eq!(resident(&store), Vec::<u64>::new());
        assert!(!held(&store, job));
        append(moved(JobTransition::Running)).await;
        assert_eq!(resident(&store), [1]);
        append(completed()).await;
        append(SessionEvent::JobClaimed { job }).await;
        let running = JobId::new(2).unwrap();
        append(job_created(running, JobRole::Tool)).await;
        let listed = |job, kind| StateJob {
            job,
            kind,
            name: None,
            state: JobState::Running,
            target: None,
            age_seconds: 12,
        };
        let progress = AgentProgress {
            turns: 3,
            tool_calls: 8,
        };
        let tool = "exec".to_owned();
        append(committed(Message::State(RuntimeState {
            time: chrono::DateTime::UNIX_EPOCH,
            jobs: vec![
                listed(
                    job,
                    StateJobKind::Agent {
                        progress,
                        agents: 2,
                    },
                ),
                listed(running, StateJobKind::Tool { tool }),
            ],
            todos: Vec::new(),
            host: None,
        })))
        .await;
        store.close().await.unwrap();
        let records = store.records();
        drop(store);

        // The same history in a format 2 journal, with a claimed finish, a resident
        // creation, and a state nesting two agents under the first job. Only the session and agent starts use the current encoder.
        use crate::db::{Db, DbError, OpenMode, Seeding};
        let sessions = root.path().join("old");
        let directory = sessions.join(id.to_string());
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(DATABASE_FILE);
        let db = Db::connect(&path, OpenMode::Create).unwrap();
        db.batch("BEGIN").unwrap();
        db.batch(schema::FORMAT_2).unwrap();
        db::initialize(&db, Seeding::Fill).unwrap();
        db::Encoder::default()
            .records(&db, &records[..2], &[], None, &Schema::JOURNAL)
            .unwrap();
        for record in &records[2..] {
            db.execute(
                "INSERT INTO entry VALUES (?1, 1, ?2 - 1, ?3, ?2)",
                crate::db::params![
                    record.timestamp_millis,
                    record.sequence.get(),
                    record.event.kind()
                ],
            )
            .unwrap();
        }
        db.batch(
            "INSERT INTO agent_state (agent, profiled, granted, awaiting, last, last_entry,
                 input_tokens, cached_input_tokens, cache_write_input_tokens, output_tokens, roots, tools)
             VALUES (1, 2, 2, 1, 'awaiting', 12, 0, 0, 0, 0, 2, 2);
             INSERT INTO job VALUES
                 (1, 3, 1, NULL, NULL, 'tool', NULL, 'tool', 'null', NULL, 0, 0, 1, '.'),
                 (2, 11, 1, NULL, NULL, 'tool', NULL, 'tool', 'null', NULL, 0, 0, 1, '.');
             INSERT INTO job_transition VALUES (4, 1, 'pending'), (5, 1, 'running'), (8, 1, 'running');
             INSERT INTO job_finish VALUES (6, 1, 'completed'), (9, 1, 'completed');
             INSERT INTO job_delivery VALUES (7, 1, NULL, NULL), (10, 1, NULL, NULL);
             INSERT INTO job_status (job, agent, root, state, terminal, invocation, background,
                 cancel_recorded, pending, first_run_millis, ended_millis, resident)
             SELECT 1, 1, 1, 'completed', 1, 1, 0, 0, NULL, a.created_millis, b.created_millis, 0
             FROM entry a, entry b WHERE a.seq = 8 AND b.seq = 9;
             INSERT INTO job_status (job, agent, root, state, terminal, invocation, background,
                 cancel_recorded, pending, resident) VALUES (2, 1, 1, 'queued', 0, 0, 0, 0, 11, 1);
             INSERT INTO message (id, role) VALUES (1, 'state');
             INSERT INTO message_commit (entry, message) VALUES (12, 1);
             INSERT INTO message_state VALUES (1, 0, 1, '.', NULL, NULL);
             INSERT INTO message_state_job VALUES
                 (1, 0, NULL, 1, NULL, NULL, 'running', 1, '.', 12, 3, 8),
                 (1, 1, 0, 2, NULL, NULL, 'running', 1, '.', 12, 0, 0),
                 (1, 2, 1, 2, NULL, NULL, 'running', 1, '.', 12, 0, 0),
                 (1, 3, NULL, 2, 'exec', NULL, 'running', 1, '.', 12, NULL, NULL);
             INSERT INTO todo_status VALUES ('obsolete');",
        ).unwrap();
        db.commit().unwrap();
        drop(db);
        let schema = Schema::JOURNAL;
        let listings = async |dir: &Path| {
            let mut row = SessionStore::discover(dir, id, &host(), schema, true)
                .await
                .unwrap();
            // An earlier format's row does not say how the turn was left.
            row.0.turn = skyhook_display::session::RootTurn::Idle;
            let stats = SessionStore::stats_row(dir, id, &host(), schema)
                .await
                .unwrap();
            (row, stats)
        };
        assert_eq!(
            listings(&sessions).await,
            listings(&root.path().join("sessions")).await
        );
        assert!(matches!(
            SessionStore::stats_row(&sessions, id, &"other".parse().unwrap(), schema).await,
            Err(SessionError::Unsupported(Foreign::Product(made))) if made == host()
        ));
        assert_matches!(
            SessionStore::stats_row(&sessions, id, &host(), TABLES).await,
            Err(SessionError::Unsupported(Foreign::Extension))
        );
        assert_matches!(
            SessionStore::stats(&sessions, id, &host(), schema).await,
            Err(SessionError::Unsupported(Foreign::Version(2)))
        );
        // A failed destination check rolls back both ALTERs; retry must be able to add both columns.
        assert_matches!(
            SessionStore::reopening(&sessions, id, &host(), schema, true).await,
            Err(SessionError::Database(DbError::Dictionary("todo_status")))
        );
        let db = Db::connect(&path, OpenMode::Open).unwrap();
        assert_eq!(db.version().unwrap(), 2);
        db.batch("DELETE FROM todo_status WHERE name = 'obsolete'")
            .unwrap();
        drop(db);
        let reopened = reopen(&sessions, id).await;
        assert_eq!(reopened.records(), records);
        assert_eq!(resident(&reopened), [2]);
        assert!(!held(&reopened, job) && held(&reopened, running));
        let next = JobId::new(3).unwrap();
        reopened
            .append(agent, job_created(next, JobRole::Tool))
            .await
            .unwrap();
        assert_eq!(resident(&reopened), [2, 3]);
    }

    /// Each agent's entries count from 0 without gaps, across a reopen.
    #[tokio::test]
    async fn agent_ordinals_count_each_agents_entries_across_reopening() {
        let (root, store, id, agent) = fresh().await;
        let status = || SessionEvent::Status {
            message: "status".into(),
        };
        let child = start_child(&store, &agent, 1, None, root.path()).await;
        for agent in [&agent, &child, &agent] {
            store.append(agent.clone(), status()).await.unwrap();
        }
        store.close().await.unwrap();
        let store = reopen(&root.path().join("sessions"), id).await;
        let both = vec![(child, status()), (agent, status())];
        store.append_all(both).await.unwrap();
        let ordinals = "SELECT agent, agent_ordinal FROM entry ORDER BY seq";
        let read = |db: &crate::db::Db| {
            db.query(ordinals, Vec::new(), |row| {
                Ok((row.get::<i64>(0)?, row.get::<u64>(1)?))
            })
        };
        let mut by_agent = std::collections::BTreeMap::<_, Vec<_>>::new();
        for (agent, ordinal) in store.test_reads().read(read).unwrap() {
            by_agent.entry(agent).or_default().push(ordinal);
        }
        assert_eq!(by_agent.len(), 2);
        for ordinals in by_agent.values() {
            assert!(
                ordinals.iter().copied().eq(0..ordinals.len() as u64),
                "{ordinals:?}"
            );
        }
    }

    #[tokio::test]
    async fn stored_attachments_load_by_digest_and_reject_corrupt_blobs() {
        use skyhook_display::provider::protocol::{Message, ToolResult, UserContent};
        use skyhook_media::{AttachmentRef, ImageFormat, LoadError, LoadedBlobs, TextRef};
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::create(
            root.path(),
            new_id(),
            "test".parse().unwrap(),
            Schema::JOURNAL,
        )
        .await
        .unwrap();
        let png = crate::tests::png(b"pixels").await;
        let image = store
            .store_image(Some("shot.png".into()), png.clone())
            .await
            .unwrap();
        let text = TextRef {
            file: None,
            blob: store.store_blob(b"notes").await.unwrap(),
        };
        assert_eq!(image.file.as_deref(), Some("shot.png"));
        assert_eq!(image.format, ImageFormat::Png);
        let mut request = ModelRequest {
            context: crate::tests::entries(vec![
                Message::User(vec![UserContent::Attachment {
                    attachment: AttachmentRef::Text(text.clone()),
                }]),
                Message::Tool(vec![ToolResult {
                    call_id: "call".into(),
                    name: "read".into(),
                    result: serde_json::json!({}).into(),
                    images: vec![image.clone()],
                    is_error: false,
                }]),
            ]),
            ..crate::tests::model_request("fixture")
        };
        assert_matches!(request.blobs.get(&image.blob), Err(LoadError::NotLoaded));
        let mut cache = LoadedBlobs::default();
        store.load_blobs(&mut request, &mut cache).await.unwrap();
        assert_eq!(request.blobs.text(&text).unwrap(), "notes");
        assert_eq!(request.blobs.get(&image.blob).unwrap(), png.bytes());
        // A retained provider request owns the old index. A text reference
        // exempts a blob from image sniffing even if the image comes last.
        let previous = request.clone();
        let mislabeled = skyhook_media::ImageRef {
            blob: text.blob,
            ..image.clone()
        };
        let mut shared = request.clone();
        shared.context.push(
            Message::User(vec![UserContent::Attachment {
                attachment: AttachmentRef::Image(mislabeled),
            }])
            .into(),
        );
        store.load_blobs(&mut shared, &mut cache).await.unwrap();
        shared.context.reverse();
        store.load_blobs(&mut shared, &mut cache).await.unwrap();
        shared.context.pop();
        assert_matches!(
            store.load_blobs(&mut shared, &mut cache).await,
            Err(SessionError::Blob {
                reason: BlobError::UnsupportedImage,
                ..
            })
        );
        // A store read verifies the bytes; cached blobs were verified when read.
        for (bytes, reason) in [
            (Some(b"changed".to_vec()), BlobError::HashMismatch),
            (None, BlobError::Missing),
        ] {
            store.corrupt_blob(image.blob.sha256, bytes);
            let mut uncached = LoadedBlobs::default();
            let error = store.load_blobs(&mut request, &mut uncached).await;
            assert_matches!(
                error.unwrap_err(),
                SessionError::Blob { digest, reason: found }
                    if digest == image.blob.sha256 && found == reason
            );
            store.load_blobs(&mut request, &mut cache).await.unwrap();
        }
        // A reused request and its cache keep only what its history still references.
        request.context.pop();
        store.load_blobs(&mut request, &mut cache).await.unwrap();
        assert_eq!(previous.blobs.get(&image.blob).unwrap(), png.bytes());
        for blobs in [&request.blobs, &cache] {
            assert_matches!(blobs.get(&image.blob), Err(LoadError::NotLoaded));
        }
    }

    /// A session started with a configured target and a machine that added one with its
    /// own password: its directory, its store and id, and the definitions it holds.
    async fn targeted() -> (
        tempfile::TempDir,
        SessionStore,
        SessionId,
        Vec<crate::target::TargetDefinition>,
    ) {
        use crate::target::tests::{definition, ssh_mut};
        use skyhook_config::target::{Password, SshAuth};
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let store = SessionStore::create(&sessions, new_id(), host(), Schema::JOURNAL);
        let store = store.await.unwrap();
        let started = vec![
            definition("build", "/build", None),
            crate::target::tests::daemon("gpu", 7),
        ];
        let mut added = definition("lab", ".", None);
        added.source = crate::target::Source::Session;
        let password = Password::Given(skyhook_worker::secret::Credential::Literal(
            "lab-secret".into(),
        ));
        ssh_mut(&mut added).user = Some("alice".parse().unwrap());
        ssh_mut(&mut added).auth = SshAuth::Password { password };
        let agent = AgentId::root(store.id());
        let mut events = start_events(&agent, root.path());
        events[0].1 = SessionEvent::SessionStarted {
            host: host(),
            targets: crate::target::pins(&started),
            blocked: ModeCapabilities::empty(),
        };
        let defined = started.clone();
        let plan =
            move |_: &CoreState| Ok::<_, SessionError>(Plan::journal(events).defining(defined));
        store.commit(Command::Journal, plan).await.unwrap();
        define(&store, agent, vec![added.clone()]).await;
        let id = store.id();
        (root, store, id, [started, vec![added]].concat())
    }

    /// The session's targets are those its journal defines, whole and the same once it
    /// is reopened as while it ran.
    #[tokio::test]
    async fn a_reopened_session_holds_the_targets_its_journal_defines() {
        let (root, store, id, defined) = targeted().await;
        let held = |store: &SessionStore| store.read(|state| state.targets.list());
        let live = held(&store);
        assert_eq!(live, defined);
        store.close().await.unwrap();
        let reopened = reopen(&root.path().join("sessions"), id).await;
        assert_eq!(held(&reopened), live);
    }

    /// What a viewer is sent of a session's targets, as they are journaled and as they
    /// are read back, names each target at its revision and nothing of its definition.
    #[tokio::test]
    async fn viewers_are_sent_only_the_names_of_a_sessions_targets() {
        let (_root, store, id, _) = targeted().await;
        let mut updates = store.observe().updates;
        let agent = AgentId::root(id);
        let added = crate::target::tests::definition("added", ".", None);
        define(&store, agent.clone(), vec![added]).await;
        let sent = loop {
            if let RuntimeEvent::Record(record) = updates.recv().await.unwrap().event {
                break record;
            }
        };
        let read = store.transcript(&agent, Page::First, 10).await.unwrap();
        let pinned = (read.records.iter()).filter(|record| !record.event.pins().is_empty());
        let events = Vec::from_iter(pinned.map(|record| json!(record.event)));
        assert_eq!(events.last(), Some(&json!(sent.event)));
        assert_eq!(
            events,
            [
                json!({"type": "session_started", "host": "test", "targets": [["build", 1], ["gpu", 1]], "blocked": []}),
                json!({"type": "targets_upserted", "targets": [["lab", 1]]}),
                json!({"type": "targets_upserted", "targets": [["added", 1]]}),
            ]
        );
    }
}
