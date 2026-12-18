//! Reads beside the writer: each runs in one snapshot on a read-only connection,
//! which a write-ahead log lets proceed beside the writer's transactions, fsync
//! included. The database's owner supplies how a reader connection opens, and bounds
//! any work it holds a reader for that waits on its writer, since every read queued
//! behind that work waits on the writer too.

use std::{
    cell::RefCell,
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread::JoinHandle,
};

use super::{Db, DbError, DbResult};

/// How a reader connection opens the database at a path: read-only, with whatever
/// checks and settings its owner gives every reader.
pub type Opener = Arc<dyn Fn(&Path) -> DbResult<Db> + Send + Sync>;

/// Reader threads a pool starts at most, each with a connection of its own. A read
/// beyond them waits for one rather than opening another: an open parses the whole
/// schema, and more connections reading at once cost more of SQLite's process-wide
/// page-cache and shared-memory locks than they gain.
pub(crate) const CONNECTIONS: usize = 4;

/// A turn on a resource that serves one caller at a time, so that a caller waiting
/// for it holds no thread.
#[derive(Default)]
pub struct Turn(Arc<tokio::sync::Mutex<()>>);

impl Turn {
    /// Run `work` on a blocking thread once it is this caller's turn. The work holds
    /// the turn until it returns: a caller that stops waiting cannot stop work already
    /// started, so the next turn must not begin beside it.
    pub async fn take<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> T {
        let turn = Arc::clone(&self.0).lock_owned().await;
        skyhook_base::blocking(move || {
            let _turn = turn;
            work()
        })
        .await
    }
}

/// One read-only connection, opened when first read, for a reader that must never
/// wait behind other reads.
pub(crate) struct Own {
    path: PathBuf,
    opener: Opener,
    db: Mutex<RefCell<Option<Db>>>,
    turn: Turn,
}

impl Own {
    pub(crate) fn new(path: PathBuf, opener: Opener) -> Self {
        Self {
            path,
            opener,
            db: Mutex::default(),
            turn: Turn::default(),
        }
    }

    /// Run `read` against one snapshot of the committed database. It blocks.
    pub(crate) fn read<T, E: From<DbError>>(
        &self,
        read: impl FnOnce(&Db) -> Result<T, E>,
    ) -> Result<T, E> {
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        snapshot(&db, &self.path, &self.opener, read)
    }

    /// Run `work`, which reads through this connection, once it is its turn.
    pub(crate) async fn hold<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        self.turn.take(work).await
    }
}

/// Read-only connections to one database, each owned by a reader thread that runs
/// the work queued for it, started as the work needs them.
pub struct ReadPool {
    shared: Arc<Shared>,
    readers: Mutex<Vec<JoinHandle<()>>>,
}

struct Shared {
    path: PathBuf,
    opener: Opener,
    queue: Mutex<Queue>,
    /// Each reader's, by its index, signalled to wake it alone.
    wakes: [Condvar; CONNECTIONS],
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// Readers waiting for a job, or about to take one.
    idle: usize,
    /// Readers asleep until woken, by index, the one that slept last at the end. A job
    /// wakes it: its connection has prepared the statements the work just before used.
    parked: Vec<usize>,
    readers: usize,
    closed: bool,
}

type Job = Box<dyn FnOnce() + Send>;

/// A reader's connection, and the pool it serves.
struct Held {
    pool: *const Shared,
    /// Opened at the first read.
    db: RefCell<Option<Db>>,
}

thread_local! {
    /// The connection of the reader running on this thread.
    static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

impl ReadPool {
    /// The readers of the database at `path`, each opened by `opener` at its first read.
    pub fn new(path: PathBuf, opener: Opener) -> Self {
        Self {
            shared: Arc::new(Shared {
                path,
                opener,
                queue: Mutex::default(),
                wakes: Default::default(),
            }),
            readers: Mutex::default(),
        }
    }

    /// Whether this runs inside one of this pool's holds, where [`ReadPool::read`]
    /// reads.
    pub(crate) fn holds(&self) -> bool {
        let pool = Arc::as_ptr(&self.shared);
        HELD.with_borrow(|held| held.as_ref().is_some_and(|held| held.pool == pool))
    }

    /// Read in one snapshot on the connection of the reader this runs on: only work
    /// a hold runs reads the pool. Reads inside a read share its snapshot.
    pub fn read<T, E: From<DbError>>(
        &self,
        read: impl FnOnce(&Db) -> Result<T, E>,
    ) -> Result<T, E> {
        let shared = &self.shared;
        let pool = Arc::as_ptr(shared);
        HELD.with_borrow(|held| {
            let held = held.as_ref().filter(|held| held.pool == pool);
            let held = held.expect("a read pool reads only inside a hold");
            snapshot(&held.db, &shared.path, &shared.opener, read)
        })
    }

    /// Run `work`, which reads through this pool, on one of its reader threads, with
    /// its connection serving all of its reads. Waiting for a reader holds no thread.
    /// `work` must not wait on reads made on another thread, and its panic is raised
    /// again in the caller, as in any blocking task.
    pub async fn hold<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> T {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.push(Box::new(move || {
            // A caller that has gone needs nothing read.
            if !reply.is_closed() {
                let _ = reply.send(catch_unwind(AssertUnwindSafe(work)));
            }
        }));
        match result.await.expect("a reader runs every queued job") {
            Ok(done) => done,
            Err(panic) => resume_unwind(panic),
        }
    }

    fn push(&self, job: Job) {
        let mut queue = self.shared.queue();
        queue.jobs.push_back(job);
        if let Some(reader) = queue.parked.pop() {
            self.shared.wakes[reader].notify_one();
        }
        let start = (queue.jobs.len() > queue.idle && queue.readers < CONNECTIONS).then(|| {
            queue.idle += 1;
            queue.readers += 1;
            queue.readers - 1
        });
        drop(queue);
        if let Some(index) = start {
            let shared = self.shared.clone();
            let reader = std::thread::Builder::new()
                .name("read-pool".into())
                .spawn(move || shared.serve(index))
                .expect("start a reader thread");
            self.readers().push(reader);
        }
    }

    fn readers(&self) -> MutexGuard<'_, Vec<JoinHandle<()>>> {
        self.readers.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Shared {
    /// Run queued jobs, as reader `index`, until the pool closes and nothing is left
    /// queued.
    fn serve(&self, index: usize) {
        HELD.set(Some(Held {
            pool: self,
            db: RefCell::default(),
        }));
        let mut queue = self.queue();
        loop {
            if let Some(job) = queue.jobs.pop_front() {
                queue.idle -= 1;
                drop(queue);
                job();
                queue = self.queue();
                queue.idle += 1;
                continue;
            }
            if queue.closed {
                break;
            }
            queue.parked.push(index);
            let asleep = |queue: &mut Queue| queue.parked.contains(&index) && !queue.closed;
            queue = (self.wakes[index].wait_while(queue, asleep))
                .unwrap_or_else(PoisonError::into_inner);
            queue.parked.retain(|parked| *parked != index);
        }
        drop(queue);
        drop(HELD.take());
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for ReadPool {
    fn drop(&mut self) {
        self.shared.queue().closed = true;
        for wake in &self.shared.wakes {
            wake.notify_all();
        }
        // The last handle can drop on a reader, with the work it ran.
        let current = std::thread::current().id();
        for reader in self.readers().drain(..) {
            if reader.thread().id() != current {
                let _ = reader.join();
            }
        }
    }
}

/// Run `read` in one snapshot on `slot`'s connection, opening it first if there is
/// none. A read that fails or panics inside its snapshot closes the connection, so
/// none is handed on inside an abandoned transaction.
fn snapshot<T, E: From<DbError>>(
    slot: &RefCell<Option<Db>>,
    path: &Path,
    opener: &Opener,
    read: impl FnOnce(&Db) -> Result<T, E>,
) -> Result<T, E> {
    struct Unfinished<'a>(&'a RefCell<Option<Db>>);
    impl Drop for Unfinished<'_> {
        fn drop(&mut self) {
            self.0.borrow_mut().take_if(|db| !db.is_autocommit());
        }
    }
    if let Some(db) = slot.borrow().as_ref() {
        if !db.is_autocommit() {
            return read(db);
        }
    } else {
        slot.replace(Some(opener(path)?));
    }
    let _unfinished = Unfinished(slot);
    let opened = slot.borrow();
    let db = opened.as_ref().expect("opened above");
    db.execute("BEGIN", Vec::new())?;
    let value = read(db);
    db.commit()?;
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::OpenMode, tests::bounded};

    fn read_only() -> Opener {
        Arc::new(|path| Db::connect(path, OpenMode::ReadOnly))
    }

    /// A caller that stops waiting leaves its started work holding the turn, so the
    /// next caller's work runs after it, never beside it.
    #[tokio::test]
    async fn cancelled_work_keeps_the_turn_until_it_returns() {
        let turn = Arc::new(Turn::default());
        let log = Arc::new(Mutex::new(Vec::new()));
        let (started, running) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let first = {
            let (turn, log) = (turn.clone(), log.clone());
            tokio::spawn(async move {
                turn.take(move || {
                    log.lock().unwrap().push("first started");
                    started.send(()).unwrap();
                    gate.recv().unwrap();
                    log.lock().unwrap().push("first ended");
                })
                .await
            })
        };
        bounded(tokio::task::spawn_blocking(move || running.recv().unwrap()))
            .await
            .unwrap();
        first.abort();
        let _ = bounded(first).await;
        assert!(
            turn.0.try_lock().is_err(),
            "the started work still holds the turn"
        );
        release.send(()).unwrap();
        let second = log.clone();
        let next = move || second.lock().unwrap().push("second");
        bounded(turn.take(next)).await;
        assert_eq!(
            *log.lock().unwrap(),
            ["first started", "first ended", "second"]
        );
    }

    #[tokio::test]
    async fn nested_reads_see_one_snapshot_while_the_writer_commits() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("session.db");
        let writer = Db::connect(&path, OpenMode::Create).unwrap();
        writer.wal().unwrap();
        writer.batch("CREATE TABLE t (x)").unwrap();
        let pool = Arc::new(ReadPool::new(path, read_only()));
        let held = pool.clone();
        let read = move || -> DbResult<()> {
            let count = |db: &Db| {
                db.query_row("SELECT count(*) FROM t", Vec::new(), |row| {
                    Ok(row.get::<i64>(0)?)
                })
            };
            held.read(|db| -> DbResult<()> {
                assert_eq!(count(db)?, Some(0));
                writer.batch("INSERT INTO t VALUES (1)")?;
                assert_eq!(held.read(count)?, Some(0));
                Ok(())
            })?;
            assert_eq!(held.read(count)?, Some(1));
            Ok(())
        };
        pool.hold(read).await.unwrap();
    }

    #[tokio::test]
    async fn a_read_that_fails_inside_its_snapshot_frees_its_connection() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("session.db");
        Db::connect(&path, OpenMode::Create)
            .unwrap()
            .batch("CREATE TABLE t (x)")
            .unwrap();
        let pool = Arc::new(ReadPool::new(path, read_only()));
        for _ in 0..=CONNECTIONS {
            let held = pool.clone();
            let read = move || {
                let read = || {
                    held.read(|_| held.read(|_| -> DbResult<()> { panic!("a read that fails") }))
                };
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).is_err()
            };
            assert!(pool.hold(read).await);
        }
        let held = pool.clone();
        let read = move || held.read(|db| db.batch("SELECT 1"));
        pool.hold(read).await.unwrap();
    }

    #[tokio::test]
    async fn a_panic_in_held_work_is_raised_in_the_caller() {
        let pool = ReadPool::new("never-read.db".into(), read_only());
        let caller = tokio::spawn(async move { pool.hold(|| panic!("held work")).await });
        let panic = caller.await.unwrap_err().into_panic();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"held work"));
    }
}
