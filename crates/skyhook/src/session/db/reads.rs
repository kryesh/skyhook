//! Where a session's reads run, on the shared read connections.

use std::sync::Arc;

use super::{Db, DbError, SharedDb};
use crate::db::{Own, ReadPool, Turn};

/// Where a session's reads run: its read pool; a connection of their own, for a
/// reader that must never wait behind other reads; or the writer's connection,
/// whose holds take turns.
#[derive(Clone)]
pub(crate) enum Reads {
    Pool(Arc<ReadPool>, i64),
    Own(Arc<Own>, i64),
    Writer(SharedDb, Arc<Turn>, i64),
}

impl Reads {
    #[cfg(test)]
    /// Reads on the session's writer's connection.
    pub(crate) fn writer(db: SharedDb) -> Self {
        Self::Writer(db, Arc::default(), crate::session::Schema::JOURNAL.latest())
    }

    /// Run `read` against one snapshot of the committed session. It blocks; a pool
    /// reads only inside [`Reads::hold`], on the held connection.
    pub(in crate::session) fn read<T, E: From<DbError>>(
        &self,
        read: impl FnOnce(&Db) -> Result<T, E>,
    ) -> Result<T, E> {
        // Even a writer's handles can outlive its ownership lock. Verify inside
        // the snapshot that will supply the data, never before BEGIN.
        let read = |db: &Db, expected| {
            let version = db.version()?;
            if version != expected {
                return Err(DbError::Unsupported(version).into());
            }
            read(db)
        };
        match self {
            Self::Pool(pool, version) => pool.read(|db| read(db, *version)),
            Self::Own(own, version) => own.read(|db| read(db, *version)),
            Self::Writer(db, _, version) => {
                let db = db.lock();
                db.execute("BEGIN", Vec::new())?;
                let result = read(&db, *version);
                match &result {
                    Ok(_) => db.commit()?,
                    Err(_) => drop(db.rollback()),
                }
                result
            }
        }
    }

    /// Run `work`, which reads through these reads, on one of their reader threads,
    /// with its connection serving all of its reads. Waiting for a reader holds no
    /// thread. `work` must not wait on reads made on another thread, and its panic is
    /// raised again in the caller, as in any blocking task.
    pub(crate) async fn hold<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        match self {
            Self::Pool(pool, _) => pool.hold(work).await,
            Self::Own(own, _) => own.hold(work).await,
            Self::Writer(_, turn, _) => turn.take(work).await,
        }
    }
}
