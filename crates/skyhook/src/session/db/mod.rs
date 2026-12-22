//! The session journal's database: its schema, connections and shared writer.

use std::sync::{Mutex, MutexGuard, TryLockError};

use libsql::{Row, Value};

use crate::{
    db::{Db, DbError, DbResult, Dictionaries, Seeding, Sql, SqlText, params, utf8},
    session::BlobError,
};
use skyhook_display::session::{MessageSeq, RecordSeq, RequestSeq};
use skyhook_media::BlobDigest;

mod agent_state;
mod changes;
mod codes;
mod contract;
mod decode;
mod diagnostic;
mod encode;
pub(super) mod history;
mod job;
mod message;
mod output;
mod pages;
mod reads;
mod requests;
mod resident;
pub(super) mod stats;
mod summary;
mod wal;

pub(crate) use crate::db::{bytes, corrupt, enum_column, optional_enum_column, rejected};
pub(super) use changes::{edits, root_changes, saved};
pub(super) use decode::{Entries, agent_paths, decode_records, u64_of};
pub(super) use encode::Encoder;
pub use encode::agent_row;
pub(crate) use job::JobRow;
pub(in crate::session) use job::agent_job;
pub use job::agent_job_briefs;
pub(super) use job::{creations, job_rows, replies, write_status};
pub(super) use message::Scope;
pub(crate) use output::{
    CaptureBytes, CaptureExtent, CaptureRow, OutputRows, Product, SavedRows, StagedBytes,
    StagedCapture, Stored, TargetFile, WrittenCapture,
};
pub(super) use output::{keep, remove_staged};
pub(super) use pages::{
    agent_summaries, child_jobs, conversation, newest_jobs, root_jobs, transcript, transcript_at,
};
pub(crate) use reads::Reads;
pub(super) use requests::requests;
pub(crate) use resident::AgentRecords;
pub(super) use resident::{Opening, agent, opening};

pub(super) use summary::{
    blocked, candidate, counters, host, origin, root_mode, root_prompt, summary, title,
};
pub(super) use wal::{COPY_PAUSE, Copies, Log};

/// Store `bytes` under `digest`, their digest, once.
pub(super) fn insert_blob(db: &Db, digest: BlobDigest, bytes: Vec<u8>) -> DbResult<()> {
    db.execute(
        SqlText::Once(
            "INSERT INTO blob (sha256, bytes) VALUES (?1, ?2) ON CONFLICT (sha256) DO NOTHING",
        ),
        params![digest, bytes],
    )
    .map(drop)
}

/// The bytes stored under `digest`, checked against it.
pub(super) fn verified_blob(db: &Db, digest: BlobDigest) -> DbResult<Result<Vec<u8>, BlobError>> {
    let bytes = db.query_row(
        "SELECT bytes FROM blob WHERE sha256 = ?1",
        params![digest],
        |row| Ok(row.get::<Vec<u8>>(0)?),
    )?;
    Ok(match bytes {
        None => Err(BlobError::Missing),
        Some(bytes) if BlobDigest::of(&bytes) != digest => Err(BlobError::HashMismatch),
        Some(bytes) => Ok(bytes),
    })
}

macro_rules! sql_sequence {
    ($($type:ty),*) => {$(
        impl Sql for $type {
            fn sql(self) -> Value {
                self.get().sql()
            }
        }
    )*};
}
sql_sequence!(RecordSeq, RequestSeq, MessageSeq, skyhook_base::job::JobId);

macro_rules! sql_text {
    ($($type:ty),*) => {$(
        impl Sql for &$type {
            fn sql(self) -> Value {
                self.as_str().sql()
            }
        }
    )*};
}
sql_text!(
    skyhook_config::target::TargetRef,
    skyhook_base::newtype::Prose,
    skyhook_display::config::mode::ModeName,
    skyhook_display::job::JobName,
    skyhook_tools::output::FieldPointer,
    skyhook_display::provider::model::ProviderName,
    skyhook_display::provider::model::ModelName,
    skyhook_display::provider::protocol::WireModel,
    skyhook_display::provider::protocol::ItemId,
    skyhook_display::provider::protocol::BlockId,
    skyhook_display::provider::protocol::Scope
);

/// Each connection's page cache, 32 MiB (a negative size counts KiB). A research statement
/// revisits a few thousand pages many times over; SQLite's default 2 MiB thrashes once those
/// tables pass a few MiB, and each miss is a read from the file.
const PAGE_CACHE: &str = "PRAGMA cache_size = -32768;";

/// The writer never checkpoints inside a commit: its session copies the log into the
/// database when the writer is idle (see [`Copies`]). It is mapped for opening a session,
/// which reads the resident state through it.
pub(super) fn configure_writer(db: &Db) -> DbResult<()> {
    db.configure_writer()?;
    db.batch("PRAGMA wal_autocheckpoint = 0;")?;
    db.batch(MAPPED)?;
    db.batch(PAGE_CACHE)
}

/// Read through a memory map. SQLite empties a connection's own cache, and maps
/// the file again, whenever the database changed since its last read; what survives is the
/// kernel's page cache, which a mapped read gets back for a page fault where an unmapped one
/// pays a read call and a copy. The size asked is clamped to the largest map this build of
/// SQLite allows, about 2 GiB: only that much of a larger database is mapped, and the rest is
/// read from the file. Hazard: an I/O error reading a mapped page, or the file truncated or
/// rewritten in place by anything but SQLite, raises SIGBUS, which ends the process, where an
/// unmapped read fails only the read.
const MAPPED: &str = "PRAGMA mmap_size = 9223372036854775807;";

fn configure_reader(db: &Db) -> DbResult<()> {
    db.batch("PRAGMA foreign_keys = ON; PRAGMA query_only = 1;")?;
    db.batch(MAPPED)?;
    db.batch(PAGE_CACHE)
}

/// Reader checks belong inside the snapshot: a concurrent upgrade may commit
/// between opening the connection and its first read.
pub(super) fn opener() -> crate::db::Opener {
    std::sync::Arc::new(|path| {
        let db = Db::connect(path, crate::db::OpenMode::ReadOnly)?;
        configure_reader(&db)?;
        Ok(db)
    })
}

/// Fill or check the dictionaries.
pub(super) fn initialize(db: &Db, seeding: Seeding) -> DbResult<()> {
    codes::seed(&Dictionaries(db, seeding))
}

/// Freeze the shared connection before relinquishing ownership. SQLite also
/// rejects writes made through queries with RETURNING; retained output handles
/// keep reading but cannot mutate this or a later owner's output generation.
pub(super) fn close_writes(db: &Db) -> DbResult<()> {
    db.batch("PRAGMA query_only = ON")
}

/// The session's one read-write connection, shared by the ledger writer and job output
/// streams, and the log that makes what it commits durable. Every write holds it from
/// BEGIN through COMMIT, so none observes another's open transaction.
#[derive(Clone)]
pub(crate) struct SharedDb {
    db: std::sync::Arc<Mutex<Db>>,
    log: std::sync::Arc<Log>,
}

/// Why a write did not commit, or may not have.
pub(super) enum WriteError<E = DbError> {
    /// Its work failed, and its transaction rolled back.
    Refused(E),
    /// Its COMMIT failed, which leaves whether it committed unknown.
    Unconfirmed(DbError),
}

impl From<WriteError> for DbError {
    fn from(error: WriteError) -> Self {
        match error {
            WriteError::Refused(error) | WriteError::Unconfirmed(error) => error,
        }
    }
}

impl SharedDb {
    pub(super) fn new(db: Db, log: std::sync::Arc<Log>) -> Self {
        Self {
            db: std::sync::Arc::new(Mutex::new(db)),
            log,
        }
    }

    fn connection(&self) -> &Mutex<Db> {
        #[cfg(debug_assertions)]
        super::core::assert_connection_first();
        &self.db
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Db> {
        self.connection()
            .lock()
            .unwrap_or_else(|error| self.recover(error.into_inner()))
    }

    fn try_lock(&self) -> Option<MutexGuard<'_, Db>> {
        match self.connection().try_lock() {
            Ok(db) => Some(db),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Poisoned(error)) => Some(self.recover(error.into_inner())),
        }
    }

    /// A holder that panicked may have left a transaction open; roll it back so
    /// later statements cannot join it.
    fn recover<'a>(&self, db: MutexGuard<'a, Db>) -> MutexGuard<'a, Db> {
        self.db.clear_poison();
        let _ = db.rollback();
        db
    }

    /// Run `work` in one immediate transaction and commit it. What it commits becomes
    /// durable with the next sync.
    pub(super) fn write<T, E: From<DbError>>(
        &self,
        work: impl FnOnce(&Db) -> Result<T, E>,
    ) -> Result<T, WriteError<E>> {
        let failed = |_: &Db, failed| match failed {
            Ok((_, cause)) => WriteError::Unconfirmed(cause),
            Err(error) => WriteError::Refused(error),
        };
        self.write_undoing(work, failed)
    }

    /// [`write`](Self::write) `work`; once a failed transaction rolled back, `undo` runs
    /// on the connection still held, given `work`'s error, or its value with COMMIT's,
    /// and returns the error.
    pub(super) fn write_undoing<T, E: From<DbError>, F>(
        &self,
        work: impl FnOnce(&Db) -> Result<T, E>,
        undo: impl FnOnce(&Db, Result<(T, DbError), E>) -> F,
    ) -> Result<T, F> {
        let db = self.lock();
        let failed = match db.transaction(|| work(&db)) {
            Ok(value) => match db.commit() {
                Ok(()) => {
                    self.log.committed(&db);
                    return Ok(value);
                }
                Err(cause) => {
                    let _ = db.rollback();
                    Ok((value, cause))
                }
            },
            Err(error) => Err(error),
        };
        Err(undo(&db, failed))
    }

    /// Make what every transaction committed through it so far durable. It does
    /// not take the connection.
    pub(super) fn sync(&self) -> std::io::Result<()> {
        self.log.sync()
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::sync::Arc;
    // Schema-level rejection of inconsistent rows. The fixture also drives the
    // encode -> decode round trips in encode.rs.
    use serde_json::json;

    use super::{Db, DbError, Encoder, decode_records, params};
    use crate::session::tests::{attempt, child_started, profile, requested, start_events};
    use crate::session::{Schema, SessionError};
    use skyhook_base::job::JobId;
    use skyhook_display::identity::{AgentId, SessionId};
    use skyhook_display::{
        job::JobTransition,
        provider::protocol::{AssistantItem, ToolCall, ToolResult},
        session::{
            EntryKind, EventRecord, Message, ModelPurpose, RecordSeq, SessionEvent, TurnFailure,
            UserPart,
        },
    };
    use skyhook_media::{AttachmentRef, BlobRef, ImageFormat, ImageRef};
    use skyhook_tools::target::ExecutionLocation;

    pub(super) struct Fixture {
        _root: tempfile::TempDir,
        pub(super) db: Db,
        encoder: Encoder,
        pub(super) records: Vec<Arc<EventRecord>>,
        session: SessionId,
        /// The folds whose rows each commit writes, as the core's do.
        requests: skyhook_display::session::ResidentLedger,
        agents: crate::session::agent_state::AgentStates,
    }

    impl Fixture {
        pub(super) fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("session.db");
            Self {
                db: Schema::JOURNAL.create(&path).unwrap(),
                _root: root,
                encoder: Encoder::default(),
                records: Vec::new(),
                session: SessionId::from_bytes([3; 16]),
                requests: Default::default(),
                agents: Default::default(),
            }
        }

        fn root(&self) -> AgentId {
            AgentId::root(self.session)
        }

        pub(super) fn blob(&self, bytes: &[u8]) -> BlobRef {
            let blob = BlobRef::of(bytes);
            self.db
                .execute(
                    "INSERT INTO blob (sha256, bytes) VALUES (?1, ?2)",
                    params![blob.sha256.to_bytes().to_vec(), bytes.to_vec()],
                )
                .unwrap();
            blob
        }

        /// Commit events as one transaction; returns their sequences.
        pub(super) fn commit(
            &mut self,
            events: Vec<(AgentId, SessionEvent)>,
        ) -> Result<Vec<RecordSeq>, super::DbError> {
            self.commit_defining(events, &[], None)
        }

        /// [`commit`](Self::commit) `events` with the definitions of `defined` they pin.
        pub(super) fn commit_defining(
            &mut self,
            events: Vec<(AgentId, SessionEvent)>,
            defined: &[crate::target::TargetDefinition],
            state_todos: Option<crate::session::todo::StateTodos>,
        ) -> Result<Vec<RecordSeq>, super::DbError> {
            let first = self.records.len() as u64 + 1;
            let records: Vec<_> = events
                .into_iter()
                .enumerate()
                .map(|(offset, (agent, event))| {
                    Arc::new(EventRecord {
                        sequence: RecordSeq::new(first + offset as u64),
                        timestamp_millis: 1_700_000_000_000 + offset as i64,
                        agent,
                        event,
                    })
                })
                .collect();
            let (db, encoder) = (&self.db, &mut self.encoder);
            let (mut requests, mut agents) = (self.requests.clone(), self.agents.clone());
            let result = db.transaction(|| {
                encoder.records(db, &records, defined, state_todos, &Schema::JOURNAL)?;
                for record in &records {
                    agents.apply(record, &mut requests);
                }
                encoder.write_rows(db, &agents.take_unwritten(), &requests)
            });
            match result {
                Ok(()) => {
                    db.commit().unwrap();
                    (self.requests, self.agents) = (requests, agents);
                }
                Err(error) => {
                    encoder.reset();
                    return Err(error);
                }
            }
            let sequences = records.iter().map(|record| record.sequence).collect();
            self.records.extend(records);
            Ok(sequences)
        }

        /// Start the session and its root agent.
        pub(super) fn start(&mut self, workspace: &str) -> AgentId {
            let root = self.root();
            let events = start_events(&root, std::path::Path::new(workspace));
            self.commit(events).unwrap();
            root
        }

        pub(super) fn one(&mut self, agent: AgentId, event: SessionEvent) -> RecordSeq {
            self.commit(vec![(agent, event)]).unwrap()[0]
        }

        pub(super) fn reject(&mut self, agent: AgentId, event: SessionEvent) {
            let before = self.records.len();
            assert!(
                self.commit(vec![(agent, event.clone())]).is_err(),
                "accepted {event:?}"
            );
            assert_eq!(self.records.len(), before);
        }

        /// Hand-write the root's entry `seq` of `kind` and the `rows` filed under it, or
        /// none of them. Each row binds `?1` to `seq`, then `params`.
        pub(super) fn file(
            &self,
            seq: u64,
            kind: EntryKind,
            rows: &[&'static str],
            params: Vec<libsql::Value>,
        ) -> Result<(), DbError> {
            self.db.atomic(|| self.entry_rows(seq, kind, rows, params))
        }

        fn entry_rows(
            &self,
            seq: u64,
            kind: EntryKind,
            rows: &[&'static str],
            params: Vec<libsql::Value>,
        ) -> Result<(), DbError> {
            self.db.execute(
                "INSERT INTO entry (seq, agent, agent_ordinal, created_millis, kind) \
                 SELECT ?1, a.id, \
                   (SELECT count(*) FROM entry WHERE agent = a.id), 0, ?2 \
                 FROM (SELECT min(id) AS id FROM agent) a",
                params![seq, kind],
            )?;
            for row in rows {
                let params = params![seq].into_iter().chain(params.iter().cloned());
                self.db.execute(*row, params.collect())?;
            }
            Ok(())
        }

        pub(super) fn decode(&self) -> Result<Vec<Arc<EventRecord>>, DbError> {
            decode_records(&self.db, self.session, super::Entries::All)
        }

        pub(super) fn assert_round_trip(&self) {
            let decoded = self.decode().unwrap();
            assert_eq!(decoded.len(), self.records.len());
            for (decoded, expected) in decoded.iter().zip(&self.records) {
                assert_eq!(decoded, expected);
            }
        }
    }

    pub(super) fn user(text: &str) -> Message {
        Message::User(vec![UserPart::Text { text: text.into() }])
    }

    pub(super) fn call(id: &str, name: &str) -> AssistantItem {
        AssistantItem::tool_call(
            format!("item-{id}"),
            0,
            ToolCall::new(id, name, json!({"path": "file"})).unwrap(),
        )
    }

    pub(super) fn result(id: &str, name: &str, images: Vec<ImageRef>) -> SessionEvent {
        SessionEvent::MessageCommitted {
            message: Message::Tool(ToolResult {
                call_id: id.into(),
                name: name.into(),
                result: json!({"ok": true, "nested": [1, null]}).into(),
                images,
                is_error: false,
            }),
        }
    }

    #[test]
    fn inconsistent_rows_are_rejected_without_partial_writes() {
        let mut fixture = Fixture::new();
        let root = fixture.root();
        let workspace = ExecutionLocation::root("/workspace".into());
        // Nothing references an agent before it starts.
        fixture.reject(root.clone(), SessionEvent::AgentCompleted);
        fixture.start("/workspace");
        macro_rules! one {
            ($event:expr $(,)?) => {
                fixture.one(root.clone(), $event)
            };
        }
        // A second root agent.
        fixture.reject(root.clone(), child_started(None, workspace));
        // Results need an open committed call.
        fixture.reject(root.clone(), result("missing", "read", Vec::new()));
        one!(SessionEvent::MessageCommitted {
            message: Message::Assistant(vec![call("a", "read")]),
        });
        fixture.reject(root.clone(), result("a", "write", Vec::new()));
        one!(result("a", "read", Vec::new()));
        fixture.reject(root.clone(), result("a", "read", Vec::new()));
        // Unknown jobs.
        let job = JobId::new(1).unwrap();
        fixture.reject(
            root.clone(),
            SessionEvent::JobStateChanged {
                job,
                state: JobTransition::Running,
            },
        );
        // Unstored blobs cannot be referenced.
        let image = ImageRef {
            file: None,
            format: ImageFormat::Png,
            blob: BlobRef::of(b"never stored"),
        };
        fixture.reject(
            root.clone(),
            SessionEvent::MessageCommitted {
                message: Message::User(vec![UserPart::Attachment {
                    attachment: AttachmentRef::Image(image),
                }]),
            },
        );
        // A failed batch leaves nothing behind, including rows of its valid events.
        let batch = fixture.commit(vec![
            (
                root.clone(),
                SessionEvent::Status {
                    message: "kept?".into(),
                },
            ),
            (root.clone(), result("missing", "read", Vec::new())),
        ]);
        assert!(batch.is_err());
        fixture.assert_round_trip();
    }

    #[test]
    fn session_files_are_created_with_sqlites_permissions() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("session.db");
        let sqlite = root.path().join("sqlite.db");
        Db::connect(&sqlite, crate::db::OpenMode::Create).unwrap();
        Schema::JOURNAL.create(&path).unwrap();
        let permissions = |path| std::fs::metadata(path).unwrap().permissions();
        assert_eq!(permissions(path), permissions(sqlite));
    }

    #[test]
    fn an_opened_journal_must_hold_this_builds_dictionaries() {
        // An extra row, a changed flag and an unparsable capability.
        for (table, tamper) in [
            (
                "todo_status",
                "INSERT INTO todo_status (name) VALUES ('abandoned')",
            ),
            (
                "capability",
                "INSERT INTO capability (name) VALUES ('not a name')",
            ),
            (
                "entry_kind",
                "UPDATE entry_kind SET activity = 1 - activity WHERE name = 'agent_interrupted'",
            ),
        ] {
            let mut fixture = Fixture::new();
            let id = fixture.start("/w").session();
            fixture.db.batch(tamper).unwrap();
            let opened = Schema::JOURNAL.inspect(&fixture.db, id, &crate::session::tests::host());
            assert!(
                matches!(opened, Err(SessionError::Database(DbError::Dictionary(name))) if name == table)
            );
        }
    }

    /// A stray subtype row never decodes, alone or alongside a real owner of
    /// that kind. The session list ignores it, but reads a failure as filed.
    #[test]
    fn rows_under_another_kinds_entry_are_corrupt() {
        let user_part = "INSERT INTO user_part (message, position, kind, text) \
                         VALUES (?1 + 1000, 0, 'text', 'stray')";
        let commit = "INSERT INTO message_commit (entry, message) VALUES (?1, ?1 + 1000)";
        let user = "INSERT INTO message (id, role) VALUES (?1 + 1000, 'user')";
        let events = "INSERT INTO user_part (id, message, position, kind) \
                      VALUES (?1 + 1000, ?1 + 1000, 0, 'job_events')";
        let saved = "INSERT INTO user_part_job_event_path (part, position, ordinal, path) \
                     VALUES (?1 + 1000, 0, 0, '/w/a')";
        let title = "INSERT INTO title (entry, source, text) VALUES (?1, 'user', 'stray')";
        let cases: [(EntryKind, &[&str]); 9] = [
            (EntryKind::AgentCompleted, &[title]),
            (
                EntryKind::MessageCommitted,
                &[
                    "INSERT INTO message (id, role) VALUES (?1 + 1000, 'state')",
                    "INSERT INTO message_state (message, time, location_target, location_workspace, todos) \
                     VALUES (?1 + 1000, 0, (SELECT min(id) FROM target), '/w', ?1)",
                    commit,
                ],
            ),
            (
                EntryKind::AgentFailed,
                &[
                    "INSERT INTO failure (entry, failure, detail, provider, retry_millis) \
                   VALUES (?1, 'provider', 'x', (SELECT min(name) FROM provider_error_kind), 5)",
                ],
            ),
            (
                EntryKind::AgentCompleted,
                &["INSERT INTO todo_item (entry, position, text, status) \
                   VALUES (?1, 0, 'stray', 'pending')"],
            ),
            (
                EntryKind::AgentCompleted,
                &["INSERT INTO agent_capability (entry, capability) VALUES (?1, 'read')"],
            ),
            (
                EntryKind::MessageCommitted,
                &[
                    "INSERT INTO message (id, role) VALUES (?1 + 1000, 'assistant')",
                    user_part,
                    commit,
                ],
            ),
            (
                EntryKind::Status,
                &[
                    "INSERT INTO entry_text (entry, text) VALUES (?1, 'stray')",
                    "INSERT INTO message (id, role) VALUES (?1 + 1000, 'user')",
                    user_part,
                    commit,
                ],
            ),
            (
                EntryKind::MessageCommitted,
                &[
                    user,
                    events,
                    "INSERT INTO user_part_job_event (part, position, kind, cursor, view) \
                     VALUES (?1 + 1000, 0, 'host', 1, '{}')",
                    saved,
                    commit,
                ],
            ),
            (
                EntryKind::MessageCommitted,
                &[
                    user,
                    events,
                    "INSERT INTO user_part_job_event (part, position, kind) \
                     VALUES (?1 + 1000, 0, 'edited')",
                    commit,
                ],
            ),
        ];
        let mut fixture = Fixture::new();
        let root = fixture.start("/w");
        let context = crate::tests::model_context(ModelPurpose::Agent, profile());
        let context = fixture.one(root.clone(), SessionEvent::ModelContext { context });
        let request = fixture.one(root.clone(), requested(context)).request();
        fixture.one(root, attempt(request, 1));
        let summary = || {
            super::summary::summary(
                &fixture.db,
                skyhook_display::product::Presentation::Workbench,
                false,
            )
            .unwrap()
            .0
        };
        let before = summary();
        let interrupted = skyhook_display::session::RootTurn::Stopped(TurnFailure::Interrupted);
        assert_eq!(before.turn, interrupted);
        let file = |seq, kind, rows: &[&'static str]| fixture.entry_rows(seq, kind, rows, vec![]);
        let mixed = [100, 101, 102].map(RecordSeq::new);
        for (kind, rows) in cases {
            use super::Scope::{All, Only};
            fixture.db.transaction(|| file(100, kind, rows)).unwrap();
            let after = summary();
            assert_eq!(after.title, before.title, "{rows:?}");
            if kind != EntryKind::AgentFailed {
                assert_eq!(after.turn, before.turn, "{rows:?}");
            }
            file(101, EntryKind::TitleSet, &[title]).unwrap();
            file(102, EntryKind::MessageCommitted, &[user, user_part, commit]).unwrap();
            let read = |scope| decode_records(&fixture.db, fixture.session, scope);
            assert_eq!(read(Only(&mixed[1..])).unwrap().len(), 2);
            for scope in [Only(&mixed[..1]), Only(&mixed), All] {
                let decoded = read(scope);
                assert_matches!(decoded, Err(DbError::Corrupt(_)), "{rows:?}");
            }
            fixture.db.rollback().unwrap();
        }
        fixture.assert_round_trip();
    }

    /// Closing a session, which interrupts its agents, leaves its last activity
    /// where it was; a message moves it on.
    #[test]
    fn last_activity_ignores_closing() {
        let mut fixture = Fixture::new();
        let root = fixture.start("/w");
        let text = "prompt".into();
        let message = SessionEvent::MessageCommitted {
            message: Message::User(vec![UserPart::Text { text }]),
        };
        let interrupted = SessionEvent::AgentInterrupted;
        let mut last_after = |events: Vec<SessionEvent>, activity: usize| {
            let events = events.into_iter().map(|event| (root.clone(), event));
            let sequences = fixture.commit(events.collect()).unwrap();
            // A commit's records are a millisecond apart, in order.
            let at = |index: usize| {
                let sequence = sequences[index];
                let record = fixture.records.iter().find(|r| r.sequence == sequence);
                record.unwrap().timestamp_millis
            };
            let last = super::summary::summary(
                &fixture.db,
                skyhook_display::product::Presentation::Workbench,
                false,
            )
            .unwrap()
            .0
            .last_millis;
            assert_eq!(last, at(activity));
            last
        };
        let before = last_after(vec![message.clone(), interrupted.clone()], 0);
        let after = last_after(vec![interrupted, message], 1);
        assert!(after > before);
    }
}
