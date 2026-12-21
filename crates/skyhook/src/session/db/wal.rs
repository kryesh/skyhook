//! The write-ahead log's durability and its copying into the database, both kept off
//! the core's commits. The writer commits without syncing or checkpointing; the log is
//! synced once for every group of commands and copied while the writer is idle.

use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::Waker,
    time::Duration,
};

use super::{Db, SharedDb};
use crate::db::LOG_KEPT;

/// Commits between two copies of the log into the database. Journal and product writes
/// average about ten pages each, so a copy has some ten mebibytes to take.
const COPY_COMMITS: u64 = 256;

/// How long nothing must have been journaled or committed for a copy to start. A copy
/// holds the writer, so a commit made meanwhile waits for it; a pause that has lasted
/// this long, with agents waiting on models and tools, mostly lasts long enough for
/// the copy too.
pub(in crate::session) const COPY_PAUSE: Duration = Duration::from_millis(100);

/// A session's log file, synced apart from the commits that write it: a sync
/// makes every transaction written to it so far durable, as a commit under
/// `synchronous = FULL` would, whichever of the connection's writers committed it.
pub(in crate::session) struct Log {
    path: PathBuf,
    /// Held across a sync, so that what it reports is recorded before another begins.
    file: Mutex<Synced>,
    /// Commits through the connection, each counted once it committed.
    written: AtomicU64,
    /// Product and output writes take no turn in the core's queue. Wake its owner
    /// when they fill a batch, even if no command follows them.
    owner: OnceLock<Waker>,
    /// The first commit due a copy at the next pause. Only a checkpoint changes
    /// this, holding the same connection that counts the commits.
    due: AtomicU64,
    /// Whether the latest sync found a file longer than the writer keeps.
    long: AtomicBool,
}

struct Synced {
    file: LogFile,
    /// The commits the latest sync made durable.
    through: u64,
}

enum LogFile {
    /// Opened at the first sync, once the log exists. SQLite removes the log only when
    /// the last connection closes, which the writer is not while it syncs.
    Unopened,
    Open(File),
    /// A sync failed. The kernel reports a failed write-back once per open file, so
    /// what it was to make durable may be lost though a later sync succeeds: every
    /// later sync reports this one.
    Failed(io::ErrorKind),
}

impl Log {
    /// The log of the database at `database`.
    pub(in crate::session) fn of(database: &Path) -> Self {
        Self {
            path: suffixed(database, "-wal"),
            file: Mutex::new(Synced {
                file: LogFile::Unopened,
                through: 0,
            }),
            written: AtomicU64::new(0),
            owner: OnceLock::new(),
            due: AtomicU64::new(COPY_COMMITS),
            long: AtomicBool::new(false),
        }
    }

    /// Make every transaction committed so far durable; with none since the last sync,
    /// there is nothing to do.
    pub(in crate::session) fn sync(&self) -> io::Result<()> {
        let mut synced = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let written = self.written.load(Ordering::Acquire);
        let result = match &synced.file {
            LogFile::Failed(kind) => return Err((*kind).into()),
            _ if synced.through == written => return Ok(()),
            LogFile::Open(file) => file.sync_data(),
            LogFile::Unopened => {
                let opened = File::open(&self.path)?;
                let result = opened.sync_data();
                synced.file = LogFile::Open(opened);
                result
            }
        };
        match &result {
            Ok(()) => synced.through = written,
            Err(error) => synced.file = LogFile::Failed(error.kind()),
        }
        if let LogFile::Open(file) = &synced.file
            && let Ok(metadata) = file.metadata()
        {
            let long = metadata.len() > LOG_KEPT;
            if !self.long.swap(long, Ordering::Release) && long {
                self.wake();
            }
        }
        result
    }

    fn wake(&self) {
        if let Some(owner) = self.owner.get() {
            owner.wake_by_ref();
        }
    }

    /// Count a commit, which the next sync makes durable. It is counted on the
    /// connection that made it, still held: a close takes the connection before its
    /// last sync, so it never syncs short of a commit it has not counted.
    pub(super) fn committed(&self, _held: &Db) {
        let written = self.written.fetch_add(1, Ordering::Release) + 1;
        if written == self.due.load(Ordering::Relaxed) {
            self.wake();
        }
    }
}

/// When a session's log is copied into its database: on the connection that writes it,
/// by the thread that runs its commands, so nothing else ever checkpoints beside the
/// writer. A copy holds the connection: it takes everything but what a read in progress
/// still needs, the next commit reuses the log from its start, and a commit made
/// meanwhile waits for the copy.
///
/// So a copy starts once the writer has been idle for [`COPY_PAUSE`]. A writer that
/// never pauses waits for one each time its log file has passed [`LOG_KEPT`]. A read
/// holding its snapshot keeps a copy from taking what was committed after it began: the
/// log grows past that length for as long as such a read lasts, and the pause after the
/// next commit copies again.
#[derive(Default)]
pub(in crate::session) struct Copies {
    /// The commits made as the latest copy began.
    begun: u64,
    /// A copy failed, which ends the copying. What it left stays in the log, which the
    /// last connection to close copies; copying again here could let the log be reused
    /// over pages a failed write-back never put in the database.
    failed: bool,
}

impl Copies {
    pub(in crate::session) fn watch(db: &SharedDb, owner: Waker) {
        db.log
            .owner
            .set(owner)
            .expect("one owner per session writer");
    }

    /// The commits made through `db` so far, if its log is due a copy once nothing more
    /// is committed for a pause: a batch of commits is in it, or its file is longer than
    /// the log keeps.
    pub(in crate::session) fn due(&self, db: &SharedDb) -> Option<u64> {
        let written = db.log.written.load(Ordering::Acquire);
        let grown =
            written >= db.log.due.load(Ordering::Relaxed) || db.log.long.load(Ordering::Acquire);
        (grown && written != self.begun && !self.failed).then_some(written)
    }

    /// After a group, copy a batch without waiting if the log is already long.
    pub(in crate::session) fn long(&mut self, db: &SharedDb) {
        let written = db.log.written.load(Ordering::Acquire);
        if !self.failed
            && written - self.begun >= COPY_COMMITS
            && db.log.long.load(Ordering::Acquire)
        {
            self.copy(db, &db.lock());
        }
    }

    /// A product write or read on the connection is not a pause. Leave the core free
    /// to run commands that don't need it. As with a busy command queue, only a log
    /// past its limit warrants waiting; product writes can grow it without a sync.
    pub(in crate::session) fn idle(&mut self, db: &SharedDb, paused: u64) {
        let writer = db.try_lock();
        let written = db.log.written.load(Ordering::Acquire);
        if writer.is_some() && written == paused
            || (written - self.begun >= COPY_COMMITS
                && db
                    .log
                    .path
                    .metadata()
                    .is_ok_and(|file| file.len() > LOG_KEPT))
        {
            self.copy(db, &writer.unwrap_or_else(|| db.lock()));
        }
    }

    fn copy(&mut self, db: &SharedDb, writer: &Db) {
        let written = db.log.written.load(Ordering::Acquire);
        self.begun = written;
        let next = match writer.checkpoint() {
            Ok(true) => COPY_COMMITS,
            Ok(false) => 1,
            Err(_) => {
                self.failed = true;
                return;
            }
        };
        db.log.due.store(written + next, Ordering::Relaxed);
    }
}

fn suffixed(database: &Path, suffix: &str) -> PathBuf {
    let mut path = database.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idle_copy_leaves_a_busy_writer_for_the_next_pause() {
        use crate::session::extension::tests::TABLES;
        use std::sync::{Arc, mpsc};

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("session.db");
        let db = SharedDb::new(TABLES.create(&path).unwrap(), Arc::new(Log::of(&path)));
        for _ in 0..COPY_COMMITS {
            db.write(|db| db.execute("INSERT INTO fixture(note) VALUES ('note')", Vec::new()))
                .map_err(crate::db::DbError::from)
                .unwrap();
        }
        let mut copies = Copies::default();
        let paused = copies.due(&db).unwrap();
        let (done, returned) = mpsc::channel();
        std::thread::scope(|scope| {
            let _busy = db.lock();
            scope.spawn(|| {
                copies.idle(&db, paused);
                done.send(()).unwrap();
            });
            returned.recv_timeout(Duration::from_secs(20)).unwrap();
        });
        assert_eq!(copies.due(&db), Some(paused));
        copies.idle(&db, paused);
        assert_eq!(copies.due(&db), None);
    }

    impl super::super::SharedDb {
        /// Fail every later sync of the log, as a failed write-back does.
        pub(in crate::session) fn fail_syncs(&self) {
            self.log.file.lock().unwrap().file = LogFile::Failed(io::ErrorKind::Other);
        }

        /// How many commits no sync has made durable yet.
        pub(in crate::session) fn unsynced(&self) -> u64 {
            let through = self.log.file.lock().unwrap().through;
            self.log.written.load(Ordering::Acquire) - through
        }
    }

    /// An open session's database takes what its log holds once the writer pauses, the
    /// rest of it once a read that kept its snapshot has ended, and holds everything
    /// when the session is opened again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_open_sessions_log_is_copied_into_its_database() {
        use crate::db::params;
        use crate::session::extension::tests::TABLES;
        use crate::session::{SessionError, SessionStore};
        use crate::tests::{bounded, new_id};

        let root = tempfile::tempdir().unwrap();
        let host: skyhook_display::identity::HostName = "test".parse().unwrap();
        let store = SessionStore::create(root.path(), new_id(), host.clone(), TABLES)
            .await
            .unwrap();
        let id = store.id();
        crate::session::tests::started(&store, root.path()).await;
        let tables = store.extension().unwrap().clone();
        let database = root.path().join(id.to_string()).join("session.db");
        let size = || std::fs::metadata(&database).unwrap().len();
        let note = "n".repeat(4096);
        let insert = || {
            tables.write(|db| {
                db.execute("INSERT INTO fixture(note) VALUES (?1)", params![&note])?;
                Ok::<_, SessionError>(())
            })
        };
        let count = |db: &Db| {
            let rows = db.query_row("SELECT count(*) FROM fixture", Vec::new(), |row| {
                Ok(row.get::<u64>(0)?)
            })?;
            Ok::<_, SessionError>(rows.unwrap_or_default())
        };
        // Pin the middle of the batch. Even with the core's command queue empty,
        // the first half should reach the database. Its size can lag the bytes
        // inserted where the rows fit on existing pages.
        let initial = size();
        let half = COPY_COMMITS / 2;
        let copied = async |rows| {
            while size() < initial + rows * 3072 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        for _ in 0..half {
            insert().unwrap();
        }
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let held = tables.clone();
        let read = move || {
            held.read(|db| {
                let before = count(db)?;
                started.send(()).unwrap();
                gate.recv().unwrap();
                Ok::<_, SessionError>((before, count(db)?))
            })
        };
        let reading = tokio::spawn({
            let tables = tables.clone();
            async move { tables.reading(read).await }
        });
        bounded(running).await.unwrap();
        for _ in half..COPY_COMMITS {
            insert().unwrap();
        }
        bounded(copied(half)).await;
        release.send(()).unwrap();
        let (before, after) = bounded(reading).await.unwrap().unwrap();
        assert_eq!(before, after, "the read kept its snapshot");

        // A single commit after the reader lets go is enough to retry the rest.
        insert().unwrap();
        bounded(copied(COPY_COMMITS)).await;
        let rows = tables.read(count).unwrap();
        store.close().await.unwrap();
        drop((tables, store));
        let reopened = SessionStore::open(root.path(), id, &host, TABLES)
            .await
            .unwrap();
        assert_eq!(reopened.extension().unwrap().read(count).unwrap(), rows);
    }
}
