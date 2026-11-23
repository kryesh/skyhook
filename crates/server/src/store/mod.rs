//! The server's system store, `system.db`, under its data directory, on the library's
//! `db` primitives: one connection writes, its writers taking turns, and a few read
//! beside it, each read in a snapshot of what was committed before it began.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use chrono::{DateTime, Utc};
use skyhook::db::{
    Db, DbError, DbResult, Dictionaries, OpenMode, ReadPool, Seeding, SqlText, Turn, corrupt,
};
use skyhook_display::PlaceKind;
use skyhook_worker::target::{Arch, Os};

use crate::{
    account::{self, Role},
    link,
};

/// The store's `application_id`, which tells its files from every other SQLite file.
const APPLICATION: i64 = 0x534B_5953;

/// The store's `user_version`: the layout of its tables. A build reads and writes one,
/// and refuses a store in another, since none is ever converted.
const FORMAT: i64 = 1;

/// A database file this build does not open.
#[derive(Debug, thiserror::Error)]
#[error("{}: {fault}", path.display())]
pub struct StoreError {
    path: PathBuf,
    fault: Unfit,
}

#[derive(Debug, thiserror::Error)]
enum Unfit {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("it is not this Skyhook server database")]
    Foreign,
    #[error(
        "it is in format {found} and this build keeps format {expected}. Stores are never \
         converted: run the build that wrote it, or start from an empty data directory"
    )]
    Format { found: i64, expected: i64 },
}

/// Make the database on `db` the system store if it holds nothing at all, and otherwise
/// check that it is one, in this build's format; its dictionaries are filled from the
/// Rust enums they spell, or checked against them.
fn admit(db: &Db) -> Result<(), Unfit> {
    let number = |sql: &'static str| -> DbResult<i64> {
        let read = db.query_row(SqlText::Once(sql), Vec::new(), |row| Ok(row.get(0)?))?;
        Ok(read.unwrap_or_default())
    };
    let identity = (
        number("PRAGMA application_id")?,
        number("PRAGMA user_version")?,
    );
    let seeding = match identity {
        (0, 0) if number("SELECT count(*) FROM sqlite_schema")? == 0 => {
            db.batch(include_str!("system.sql"))?;
            db.batch(&format!(
                "PRAGMA application_id = {APPLICATION}; PRAGMA user_version = {FORMAT};"
            ))?;
            Seeding::Fill
        }
        (APPLICATION, FORMAT) => Seeding::Check,
        (APPLICATION, found) => {
            return Err(Unfit::Format {
                found,
                expected: FORMAT,
            });
        }
        _ => return Err(Unfit::Foreign),
    };
    let dictionaries = Dictionaries(db, seeding);
    dictionaries.names("role", &Role::ALL)?;
    dictionaries.names("account_kind", &account::Kind::ALL)?;
    dictionaries.names("peer_kind", &link::Role::ALL)?;
    dictionaries.names("peer_owner", &link::OwnerKind::ALL)?;
    dictionaries.names("peer_status", &link::Status::ALL)?;
    dictionaries.names("machine_target", &link::Visibility::ALL)?;
    dictionaries.names("os", &Os::ALL)?;
    dictionaries.names("arch", &Arch::ALL)?;
    Ok(dictionaries.names("place", &PlaceKind::ALL)?)
}

pub(crate) struct Database {
    /// Closed first: the last connection to close folds the log into the database
    /// file, which only the one that writes can do.
    readers: Arc<ReadPool>,
    turn: Turn,
    writer: Arc<Mutex<Db>>,
}

impl Database {
    /// Open the system store at `path`, creating it when there is none. It blocks.
    pub(crate) fn open(path: PathBuf) -> Result<Self, StoreError> {
        let writer = || -> Result<Db, Unfit> {
            let db = Db::connect(&path, OpenMode::Create)?;
            // Kept in the file from then on; it cannot change inside a transaction.
            let wal = SqlText::Once("PRAGMA journal_mode = WAL");
            db.query_row(wal, Vec::new(), |_| Ok(()))?;
            db.configure_writer()?;
            // A commit is synced before it is answered: a sign-in that was ended, or a
            // password that was replaced, must not come back with the power.
            db.batch("PRAGMA synchronous = FULL")?;
            db.atomic(|| admit(&db))?;
            Ok(db)
        };
        let writer = writer().map_err(|fault| StoreError {
            path: path.clone(),
            fault,
        })?;
        // The writer checked what the readers open.
        let reader = |path: &Path| {
            let db = Db::connect(path, OpenMode::ReadOnly)?;
            db.batch("PRAGMA query_only = 1")?;
            Ok(db)
        };
        Ok(Self {
            readers: Arc::new(ReadPool::new(path, Arc::new(reader))),
            turn: Turn::default(),
            writer: Arc::new(Mutex::new(writer)),
        })
    }

    /// Run `read` in one snapshot of what has been committed.
    pub(crate) async fn read<T, E>(
        &self,
        read: impl FnOnce(&Db) -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<DbError> + Send + 'static,
    {
        let readers = self.readers.clone();
        self.readers.hold(move || readers.read(read)).await
    }

    /// Run `write` in one transaction, once it is its turn, and commit it; if it fails,
    /// nothing of it is kept.
    pub(crate) async fn write<T, E>(
        &self,
        write: impl FnOnce(&Db) -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<DbError> + Send + 'static,
    {
        let writer = self.writer.clone();
        let work = move || {
            let db = writer.lock().unwrap_or_else(PoisonError::into_inner);
            db.atomic(|| write(&db))
        };
        self.turn.take(work).await
    }
}

/// The first start of a store, while it has not had it: the one write that ends it is
/// [`write`](Self::write).
pub(crate) struct FirstStart(());

impl Database {
    /// The store's first start, unless it has had it.
    pub(crate) async fn first_start(&self) -> Result<Option<FirstStart>, DbError> {
        let read = |db: &Db| db.query_row("SELECT 1 FROM first_start", Vec::new(), |_| Ok(()));
        Ok(self.read(read).await?.map(FirstStart))
    }
}

impl FirstStart {
    /// Run `first` on `store` in the one transaction that ends its first start: if it
    /// fails, the next start is the first still.
    pub(crate) async fn write<T, E>(
        self,
        store: &Database,
        first: impl FnOnce(&Db) -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<DbError> + Send + 'static,
    {
        let write = move |db: &Db| {
            db.execute("DELETE FROM first_start", Vec::new())?;
            first(db)
        };
        store.write(write).await
    }
}

pub(crate) fn time(millis: i64) -> DbResult<DateTime<Utc>> {
    DateTime::from_timestamp_millis(millis)
        .ok_or_else(|| corrupt(format!("timestamp {millis} is out of range")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store opens again as the build that created it left it, and is refused, with
    /// the file named, once its format is another or it is some other database.
    #[test]
    fn a_store_of_another_format_or_another_kind_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("system.db");
        let open = || Database::open(path.clone());
        drop(open().unwrap());
        drop(open().unwrap());

        let set = |pragma: &str| {
            let db = Db::connect(&path, OpenMode::Open).unwrap();
            db.batch(pragma).unwrap();
        };
        let other = FORMAT + 1;
        set(&format!("PRAGMA user_version = {other}"));
        let refused = open().err().unwrap();
        assert!(matches!(refused.fault, Unfit::Format { found, .. } if found == other));
        assert!(refused.to_string().contains("system.db"), "{refused}");
        set("PRAGMA application_id = 7");
        assert!(matches!(open().err().unwrap().fault, Unfit::Foreign));
    }
}
