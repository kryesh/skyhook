//! A product's own tables in the sessions it creates, beside the journal's.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use super::store::{DATABASE_FILE, made_by};
use super::{Reads, Schema, SessionError, SharedDb, core::Shared, db};
use crate::{
    db::{Db, DbError, Own, Turn},
    job::{ChildResult, output::Saved},
};
use skyhook_base::blocking;
use skyhook_display::identity::{HostName, SessionId};
use skyhook_worker::job::JobId;

/// An agent job's brief and final reply as the journal holds them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentJobTexts {
    /// The prompt its launch gave the child.
    pub prompt: String,
    /// The reply its latest saved result carries; none until the child replied, or when its
    /// run saved no reply.
    pub reply: Option<String>,
}

/// Whether an extension writes through its open session, or only reads a session
/// inspected without being opened, on a connection of its own.
#[derive(Clone)]
enum Access {
    Session {
        db: SharedDb,
        /// The session's state, whose phase admits a write as it admits the journal's.
        shared: Arc<Shared>,
        turn: Arc<Turn>,
        /// Writes committed so far, counted once each has committed.
        generation: Arc<AtomicU64>,
    },
    Inspecting,
}

/// A write whose COMMIT failed: whether it committed is unknown, so what it would
/// have recorded may already exist.
#[derive(Debug, thiserror::Error)]
#[error("whether the write committed is unknown: {0}")]
pub struct Unconfirmed(pub DbError);

impl From<Unconfirmed> for DbError {
    fn from(error: Unconfirmed) -> Self {
        error.0
    }
}

impl From<Unconfirmed> for SessionError {
    fn from(error: Unconfirmed) -> Self {
        Self::Unconfirmed(Some(error.0))
    }
}

/// A session's extension tables. An open session's writes share the journal's writer,
/// so they commit in order with it and become durable with its next sync, and its
/// reads share the journal's readers.
#[derive(Clone)]
pub struct ExtensionDb {
    session: SessionId,
    reads: Reads,
    access: Access,
}

impl ExtensionDb {
    pub(super) fn new(shared: Arc<Shared>, db: SharedDb, reads: Reads) -> Self {
        Self {
            session: shared.id,
            reads,
            access: Access::Session {
                db,
                shared,
                turn: Arc::default(),
                generation: Arc::default(),
            },
        }
    }

    /// The product tables of `schema` in a session `host` made that may be open
    /// elsewhere, read-only.
    pub async fn inspect(
        root: &Path,
        id: SessionId,
        host: &HostName,
        schema: Schema,
    ) -> Result<Self, SessionError> {
        let (path, host) = (root.join(id.to_string()).join(DATABASE_FILE), host.clone());
        blocking(move || {
            if !path.is_file() {
                return Err(SessionError::NotFound(id));
            }
            let own = Own::new(path, db::opener(db::OpenMode::ReadOnly(schema)));
            own.read(|db| made_by(db, &host))?;
            Ok(Self {
                session: id,
                reads: Reads::Own(Arc::new(own)),
                access: Access::Inspecting,
            })
        })
        .await
    }

    pub fn session(&self) -> SessionId {
        self.session
    }

    /// Run `read` in one snapshot: on the reader a [`reading`](Self::reading) holds,
    /// otherwise on the writer's connection.
    pub fn read<T, E: From<DbError>>(
        &self,
        read: impl FnOnce(&Db) -> Result<T, E>,
    ) -> Result<T, E> {
        match (&self.reads, &self.access) {
            (Reads::Pool(pool), _) if pool.holds() => pool.read(read),
            (_, Access::Session { db, .. }) => {
                let db = db.lock();
                db.execute("BEGIN", Vec::new())?;
                let result = read(&db);
                match &result {
                    Ok(_) => db.commit()?,
                    Err(_) => drop(db.rollback()),
                }
                result
            }
            (reads, Access::Inspecting) => reads.read(read),
        }
    }

    /// How many writes have committed to the tables through this session since it
    /// opened. On a session this process owns, what is derived from the tables in a
    /// snapshot begun after reading a generation stays current while the generation
    /// does. An inspected session has none: whoever owns it may change its tables
    /// meanwhile.
    pub fn generation(&self) -> Option<u64> {
        match &self.access {
            Access::Session { generation, .. } => Some(generation.load(Ordering::Acquire)),
            Access::Inspecting => None,
        }
    }

    /// Reads that run outside [`read`](Self::read): on the reader a
    /// [`reading`](Self::reading) holds, otherwise on the writer's connection.
    fn reads(&self) -> Reads {
        match (&self.reads, &self.access) {
            (Reads::Pool(pool), _) if pool.holds() => self.reads.clone(),
            (_, Access::Session { db, .. }) => Reads::writer(db.clone()),
            (reads, Access::Inspecting) => reads.clone(),
        }
    }

    /// The brief `job` launched a child agent with; none for another job.
    pub fn agent_job_brief(&self, job: JobId) -> Result<Option<String>, DbError> {
        Ok(self
            .read(|db| db::agent_job(db, job))?
            .map(|(prompt, _)| prompt))
    }

    /// `job`'s brief and its child's latest reply, read whole, when it launched a child
    /// agent; none for another job. The brief and the reply are each read in a snapshot of
    /// their own, outside any [`read`](Self::read).
    pub fn agent_job_texts(&self, job: JobId) -> Result<Option<AgentJobTexts>, DbError> {
        let Some((prompt, run)) = self.read(|db| db::agent_job(db, job))? else {
            return Ok(None);
        };
        let corrupt =
            |error: &dyn std::fmt::Display| db::corrupt(format!("agent job result: {error}"));
        let reads = self.reads();
        let rows = run.map(|run| reads.saved(run)).transpose()?;
        let result = (rows.map(|rows| Saved::of(reads, rows).result()))
            .transpose()
            .map_err(|error| corrupt(&error))?
            .flatten();
        let reply = (result.map(serde_json::from_value::<ChildResult>))
            .transpose()
            .map_err(|error| corrupt(&error))?
            .map(|result| result.reply);
        Ok(Some(AgentJobTexts { prompt, reply }))
    }

    /// Run `write` in one immediate transaction on the session's writer and commit it,
    /// while the session runs: the tables are part of what it saved, which a session
    /// only viewed never changes. A failed COMMIT is reported as [`Unconfirmed`], apart
    /// from work that rolled back.
    pub fn write<T, E: From<DbError> + From<Unconfirmed>>(
        &self,
        write: impl FnOnce(&Db) -> Result<T, E>,
    ) -> Result<T, E> {
        match &self.access {
            Access::Session {
                db,
                shared,
                generation,
                ..
            } => {
                let state = shared.read();
                if !state.phase().runs() {
                    return Err(DbError::Rejected(state.refusal().to_string()).into());
                }
                drop(state);
                let result = db.write(write);
                // Counted after the commit, and for one whose outcome is unknown, so a
                // generation never names tables older than it.
                if !matches!(result, Err(db::WriteError::Refused(_))) {
                    generation.fetch_add(1, Ordering::Release);
                }
                result.map_err(|error| match error {
                    db::WriteError::Refused(error) => error,
                    db::WriteError::Unconfirmed(error) => Unconfirmed(error).into(),
                })
            }
            Access::Inspecting => {
                Err(DbError::Rejected("the session is only inspected".into()).into())
            }
        }
    }

    /// Run `work`, whose reads go to one reader, on that reader's thread. Waiting for
    /// a reader holds no thread.
    pub async fn reading<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> T {
        self.reads.hold(work).await
    }

    /// Run `work`, which may write, once it is this caller's turn among the
    /// extension's writers; waiting holds no thread.
    pub async fn writing<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> T {
        match &self.access {
            Access::Session { turn, .. } => turn.take(work).await,
            Access::Inspecting => blocking(work).await,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::session::Foreign;
    use crate::tests::new_id;
    use crate::{
        db::{DbResult, Dictionaries, Seeding},
        session::SessionStore,
    };

    pub(crate) fn seed(db: &Db, seeding: Seeding) -> DbResult<()> {
        Dictionaries(db, seeding).names("fixture_kind", &skyhook_display::job::JobState::ALL)
    }

    /// An agent job yields its child's reply whole, one the saved document holds as a
    /// capture included, whether read beside a held reader or not.
    #[tokio::test]
    async fn an_agent_jobs_texts_read_its_reply_whole() {
        use crate::job::JobManager;
        use skyhook_display::job::JobRole;
        use skyhook_display::job::JobSpec;
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let store = SessionStore::create_ephemeral(&sessions, TABLES)
            .await
            .unwrap();
        let agent = crate::session::tests::started(&store, root.path()).await;
        let jobs = JobManager::new(store.clone());
        let spec = JobSpec {
            role: JobRole::Agent,
            arguments: serde_json::json!({"prompt": "brief"}),
            ..crate::tests::job_spec("agent")
        };
        let child = jobs.test_running(&agent, spec).await.into_test_id();
        // Longer than a saved document keeps a string inline.
        let reply = "r".repeat(5000);
        jobs.test_reply(child, &reply).await;
        let tables = store.extension().unwrap().clone();
        let expected = Some(AgentJobTexts {
            prompt: "brief".into(),
            reply: Some(reply),
        });
        assert_eq!(tables.agent_job_texts(child).unwrap(), expected);
        let held = tables.clone();
        let read = move || Ok::<_, SessionError>(held.agent_job_texts(child)?);
        assert_eq!(tables.reading(read).await.unwrap(), expected);
    }

    const DDL: &str = "CREATE TABLE fixture_kind(name TEXT PRIMARY KEY) STRICT; \
         CREATE TABLE fixture(id INTEGER PRIMARY KEY, note TEXT NOT NULL) STRICT;";

    pub(crate) const TABLES: Schema = Schema::extended(
        crate::session::ProductImage::layered(DDL, std::num::NonZeroU16::MIN),
        seed,
    );

    /// A product's session opens, is listed and is inspected only by its own product
    /// with its own schema: with its tables at another revision, or as another
    /// product's, it is refused as an unsupported version, as a plain session is to the
    /// product; another product of the same schema refuses it as of its maker. One
    /// whose journal is another build's is refused to every schema.
    #[tokio::test]
    async fn product_sessions_open_only_with_their_own_schema() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path();
        let host: skyhook_display::identity::HostName = "test".parse().unwrap();
        let store = SessionStore::create(sessions, new_id(), host.clone(), TABLES)
            .await
            .unwrap();
        let id = store.id();
        // A session that journaled nothing is discarded as it closes.
        let root_agent = skyhook_display::identity::AgentId::root(id);
        store
            .append_all(crate::session::tests::start_events(&root_agent, sessions))
            .await
            .unwrap();
        let tables = store.extension().unwrap().clone();
        let write = tables.clone();
        tables
            .writing(move || {
                write.write(|db| {
                    db.execute("INSERT INTO fixture(note) VALUES ('kept')", Vec::new())?;
                    Ok::<_, SessionError>(())
                })
            })
            .await
            .unwrap();
        // A committed write moves the generation; a refused one leaves it.
        assert_eq!(tables.generation(), Some(1));
        let refused = tables.write(|db| {
            db.execute("INSERT INTO fixture(note) VALUES ('dropped')", Vec::new())?;
            Err::<(), _>(SessionError::NotFound(id))
        });
        assert!(refused.is_err());
        assert_eq!(tables.generation(), Some(1));
        let note = |db: &Db| {
            Ok::<_, SessionError>(db.query_row("SELECT note FROM fixture", Vec::new(), |row| {
                Ok(row.get::<String>(0)?)
            })?)
        };
        let inspected = ExtensionDb::inspect(sessions, id, &host, TABLES)
            .await
            .unwrap();
        assert_eq!(inspected.read(note).unwrap().as_deref(), Some("kept"));
        assert!(inspected.write(|_| Ok::<_, SessionError>(())).is_err());
        store.close().await.unwrap();
        drop(store);

        let ours = i64::from(TABLES.version());
        let revised = std::num::NonZeroU16::new(2).unwrap();
        let revised = Schema::extended(crate::session::ProductImage::layered(DDL, revised), seed);
        for other in [revised, Schema::JOURNAL] {
            assert!(matches!(
                SessionStore::open(sessions, id, &host, other).await,
                Err(SessionError::Unsupported(Foreign::Version(found))) if found == ours
            ));
            assert!(matches!(
                SessionStore::summary(sessions, id, &host, other).await,
                Err(SessionError::Unsupported(Foreign::Version(found))) if found == ours
            ));
            assert!(matches!(
                ExtensionDb::inspect(sessions, id, &host, other).await,
                Err(SessionError::Unsupported(Foreign::Version(found))) if found == ours
            ));
        }
        // Another product of the same schema refuses it in the same way, naming its maker.
        let other = "other".parse().unwrap();
        let open = SessionStore::open(sessions, id, &other, TABLES).await;
        let summary = SessionStore::summary(sessions, id, &other, TABLES).await;
        let inspect = ExtensionDb::inspect(sessions, id, &other, TABLES).await;
        for refused in [open.map(drop), summary.map(drop), inspect.map(drop)] {
            let made = matches!(refused, Err(SessionError::Unsupported(Foreign::Product(made))) if made == host);
            assert!(made);
        }
        let reopened = SessionStore::open(sessions, id, &host, TABLES)
            .await
            .unwrap();
        let tables = reopened.extension().unwrap().clone();
        let read = tables.clone();
        let kept = tables.reading(move || read.read(note)).await.unwrap();
        assert_eq!(kept.as_deref(), Some("kept"));
        reopened.close().await.unwrap();
        drop(reopened);

        let journal = SessionStore::create(sessions, new_id(), host.clone(), Schema::JOURNAL)
            .await
            .unwrap();
        let bare = journal.id();
        let root_agent = skyhook_display::identity::AgentId::root(bare);
        journal
            .append_all(crate::session::tests::start_events(&root_agent, sessions))
            .await
            .unwrap();
        journal.close().await.unwrap();
        drop(journal);
        assert!(matches!(
            SessionStore::open(sessions, bare, &host, TABLES).await,
            Err(SessionError::Unsupported(Foreign::Version(_)))
        ));

        // The product's revision over the next journal format.
        let path = sessions.join(id.to_string()).join(DATABASE_FILE);
        let raw = Db::connect(&path, crate::db::OpenMode::Open).unwrap();
        raw.batch(&format!("PRAGMA user_version = {}", ours + 1))
            .unwrap();
        drop(raw);
        for schema in [TABLES, Schema::JOURNAL] {
            assert!(matches!(
                SessionStore::open(sessions, id, &host, schema).await,
                Err(SessionError::Unsupported(Foreign::Version(_)))
            ));
        }
    }

    /// A write to the tables alone becomes durable with the next drain, and with the
    /// close, as the journal's own writes do.
    #[tokio::test]
    async fn extension_only_writes_are_synced_by_drain_and_close() {
        let root = tempfile::tempdir().unwrap();
        let host = "test".parse().unwrap();
        let store = SessionStore::create(root.path(), new_id(), host, TABLES)
            .await
            .unwrap();
        let root_agent = skyhook_display::identity::AgentId::root(store.id());
        let start = crate::session::tests::start_events(&root_agent, root.path());
        store.append_all(start).await.unwrap();
        let tables = store.extension().unwrap().clone();
        let insert = || {
            tables.write(|db| {
                db.execute("INSERT INTO fixture(note) VALUES ('kept')", Vec::new())?;
                Ok::<_, SessionError>(())
            })
        };
        let syncs = || store.inner.db.test_syncs();
        let before = syncs();
        insert().unwrap();
        store.drain().await.unwrap();
        assert_eq!(syncs(), before + 1);
        store.drain().await.unwrap();
        assert_eq!(syncs(), before + 1, "nothing new to sync");
        insert().unwrap();
        store.close().await.unwrap();
        assert_eq!(syncs(), before + 2);
    }
}
