//! Synchronous access to a local SQLite database, shared by every Skyhook store. SQLite is
//! the one libsql builds; callers own their threading.

use std::{ops::ControlFlow, path::Path};

use libsql::{Value, ffi};

use skyhook_base::enums::NamedEnum;
use skyhook_media::BlobDigest;

mod cells;
mod failure;
pub mod preferences;
mod reads;
mod sqlite;
pub use cells::{Cell, Cells, Selected, spelled, spelling};
pub use failure::failure_cells;
pub(crate) use reads::Own;
pub use reads::{Opener, ReadPool, Turn};
use sqlite::Connection;
pub use sqlite::{FromValue, Row};

const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The bytes of write-ahead log a writer keeps once the log restarts: SQLite cuts a longer
/// log file back to this in the first commit after, so a file longer than this holds
/// that much log not yet restarted.
pub(crate) const LOG_KEPT: u64 = 64 << 20;

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("database failed: {0}")]
    Sql(#[from] libsql::Error),
    #[error("the database did not enter write-ahead logging mode")]
    NoWal,
    #[error("database is not a supported Skyhook database (version {0})")]
    Unsupported(i64),
    #[error("another build made this database, which this one cannot read: they differ in {0}")]
    Dictionary(&'static str),
    #[error("invalid database row: {0}")]
    Corrupt(String),
    #[error("record rejected: {0}")]
    Rejected(String),
    #[error("database file failed: {0}")]
    Io(#[from] std::io::Error),
}

pub type DbResult<T> = Result<T, DbError>;

pub fn corrupt(message: impl Into<String>) -> DbError {
    DbError::Corrupt(message.into())
}

pub fn rejected(message: impl Into<String>) -> DbError {
    DbError::Rejected(message.into())
}

/// Bind a Rust value as an SQLite parameter. Unsigned values saturate at `i64::MAX`.
/// `How` keeps the named enums, bound by their spelling, apart from every other value.
pub trait Sql<How = Plain> {
    fn sql(self) -> Value;
}

/// How a value binds when it is not a named enum.
pub enum Plain {}

/// How a named enum binds: as its spelling.
pub enum Spelled {}

/// How an optional value binds: as its value would, or as NULL.
pub struct Optional<How>(std::marker::PhantomData<How>);

macro_rules! sql_integer {
    ($($type:ty),*) => {$(
        impl Sql for $type {
            fn sql(self) -> Value {
                Value::Integer(i64::try_from(self).unwrap_or(i64::MAX))
            }
        }
    )*};
}
sql_integer!(i64, u64, u32, u16, usize);

impl Sql for bool {
    fn sql(self) -> Value {
        Value::Integer(i64::from(self))
    }
}

impl Sql for &str {
    fn sql(self) -> Value {
        Value::Text(self.to_owned())
    }
}

impl Sql for String {
    fn sql(self) -> Value {
        Value::Text(self)
    }
}

impl Sql for &String {
    fn sql(self) -> Value {
        self.as_str().sql()
    }
}

impl Sql for &[u8] {
    fn sql(self) -> Value {
        Value::Blob(self.to_vec())
    }
}

impl Sql for Vec<u8> {
    fn sql(self) -> Value {
        Value::Blob(self)
    }
}

impl Sql for BlobDigest {
    fn sql(self) -> Value {
        Value::Blob(self.to_bytes().to_vec())
    }
}

impl Sql for Value {
    fn sql(self) -> Value {
        self
    }
}

impl<How, T: Sql<How>> Sql<Optional<How>> for Option<T> {
    fn sql(self) -> Value {
        self.map_or(Value::Null, Sql::sql)
    }
}

impl<T: NamedEnum> Sql<Spelled> for T {
    fn sql(self) -> Value {
        Value::Text(self.as_str().to_owned())
    }
}

fn parse_enum<T: NamedEnum>(text: &str) -> DbResult<T> {
    T::parse(text).ok_or_else(|| {
        corrupt(format!(
            "{text:?} is not a {}",
            std::any::type_name::<T>()
                .rsplit("::")
                .next()
                .unwrap_or_default()
        ))
    })
}

/// Column `index` of `row` as one of `T`'s spellings.
pub fn enum_column<T: NamedEnum>(row: &Row, index: i32) -> DbResult<T> {
    parse_enum(row.get_str(index)?)
}

pub fn optional_enum_column<T: NamedEnum>(row: &Row, index: i32) -> DbResult<Option<T>> {
    match row.get_str(index) {
        Ok(text) => parse_enum(text).map(Some),
        Err(libsql::Error::NullValue) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Read text as a BLOB because a TEXT read ends at the first NUL.
pub fn utf8(bytes: Vec<u8>, field: &str) -> DbResult<String> {
    String::from_utf8(bytes).map_err(|_| corrupt(format!("{field} is not text")))
}

/// A fixed-width blob column: an identifier or digest.
pub fn bytes<const N: usize>(value: Vec<u8>) -> DbResult<[u8; N]> {
    value
        .try_into()
        .map_err(|_| corrupt(format!("stored value is not {N} bytes")))
}

/// Bind each value with [`Sql`], in order.
#[macro_export]
macro_rules! params {
    ($($value:expr),* $(,)?) => {
        vec![$($crate::db::Sql::sql($value)),*]
    };
}
pub use params;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// To read and write a database that is created, empty, when there is none.
    Create,
    Open,
    ReadOnly,
}

/// Whether dictionaries are being filled into a new database or checked in an
/// existing one, so that no row decodes under another meaning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seeding {
    Fill,
    Check,
}

/// Seeds or checks dictionary tables from the enums they spell.
pub struct Dictionaries<'a>(pub &'a Db, pub Seeding);

impl Dictionaries<'_> {
    /// `table` holds exactly `values`, by name.
    pub fn names<T: NamedEnum>(&self, table: &'static str, values: &[T]) -> DbResult<()> {
        self.columns(table, [], values, |_| [])
    }

    /// `table` holds `values`, each with its `flags`, a column of `columns` each.
    pub fn flagged<T: NamedEnum, const N: usize>(
        &self,
        table: &'static str,
        columns: [&str; N],
        values: &[T],
        flags: impl Fn(T) -> [bool; N],
    ) -> DbResult<()> {
        self.columns(table, columns, values, |value| {
            flags(value).map(|flag| Value::Integer(flag.into()))
        })
    }

    /// `table` holds `values`, each with its position among them as its `rank`, so SQL
    /// orders them as the enum does.
    pub fn ranked<T: NamedEnum>(&self, table: &'static str, values: &[T]) -> DbResult<()> {
        let rows = values
            .iter()
            .enumerate()
            .map(|(rank, value)| (value.as_str(), [Value::Integer(rank as i64)]))
            .collect();
        self.rows(table, ["rank"], rows)
    }

    /// `table` holds `values`, each with its `cells`, one per column of `columns`.
    pub fn columns<T: NamedEnum, const N: usize>(
        &self,
        table: &'static str,
        columns: [&str; N],
        values: &[T],
        cells: impl Fn(T) -> [Value; N],
    ) -> DbResult<()> {
        let rows = values
            .iter()
            .map(|value| (value.as_str(), cells(*value)))
            .collect();
        self.rows(table, columns, rows)
    }

    fn rows<const N: usize>(
        &self,
        table: &'static str,
        columns: [&str; N],
        mut expected: Vec<(&str, [Value; N])>,
    ) -> DbResult<()> {
        let mut columns_sql = String::from("name");
        for column in columns {
            columns_sql.push_str(", ");
            columns_sql.push_str(column);
        }
        let Self(db, seeding) = *self;
        if let Seeding::Fill = seeding {
            let slots = ", ?".repeat(N);
            let sql = format!("INSERT INTO {table} ({columns_sql}) VALUES (?{slots})");
            let mut statement = db.conn.prepare(sql.into())?;
            for (name, cells) in &expected {
                let mut params = Vec::with_capacity(N + 1);
                params.push(name.sql());
                params.extend_from_slice(cells);
                statement.execute(&params)?;
            }
        }
        // Walk the primary key in order. A missing, repeated or unknown row breaks
        // the match without building and consuming a tree for each dictionary.
        expected.sort_by_key(|&(name, _)| name);
        expected.dedup_by_key(|(name, _)| *name);
        let mut expected = expected.into_iter();
        let sql = format!("SELECT {columns_sql} FROM {table} ORDER BY name COLLATE BINARY");
        db.scan(sql, Vec::new(), |row| {
            let Some((name, cells)) = expected.next() else {
                return Err(DbError::Dictionary(table));
            };
            if !matches!(row.get_value(0)?, Value::Text(found) if found == name) {
                return Err(DbError::Dictionary(table));
            }
            for (column, cell) in cells.into_iter().enumerate() {
                if row.get_value(column as i32 + 1)? != cell {
                    return Err(DbError::Dictionary(table));
                }
            }
            Ok(ControlFlow::Continue(()))
        })?;
        if expected.next().is_some() {
            return Err(DbError::Dictionary(table));
        }
        Ok(())
    }
}

pub struct Db {
    conn: Connection,
    /// Last, so the file counts as held until the connection has closed it.
    _held: Option<skyhook_worker::fs::live::Held>,
}

/// The text of one SQL statement. Static text is prepared once per connection and
/// kept with it; text built at run time is prepared for each use, since what it
/// interpolates can differ every time.
pub enum SqlText {
    Static(&'static str),
    /// Static text prepared for each use, for statements run once on a connection
    /// that would otherwise keep memory for the rest of its life.
    Once(&'static str),
    Built(String),
}

impl From<&'static str> for SqlText {
    fn from(sql: &'static str) -> Self {
        Self::Static(sql)
    }
}

impl From<String> for SqlText {
    fn from(sql: String) -> Self {
        Self::Built(sql)
    }
}

/// What every connection is set to as it opens.
///
/// A page cache of 32 MiB (a negative size counts KiB): a limit, not an allocation. A
/// statement of a store revisits a few thousand pages many times over; SQLite's default of
/// 2 MiB thrashes once the tables pass a few MiB, and each miss is a read from the file.
///
/// Reads through a memory map. SQLite empties a connection's own cache, and maps the file
/// again, whenever the database changed since its last read; what survives is the kernel's
/// page cache, which a mapped read gets back for a page fault where an unmapped one pays a
/// read call and a copy. The size asked is clamped to the largest map this build of SQLite
/// allows, about 2 GiB: only that much of a larger database is mapped, and the rest is read
/// from the file. Hazard: an I/O error reading a mapped page, or the file truncated or
/// rewritten in place by anything but SQLite, raises SIGBUS, which ends the process, where
/// an unmapped read fails only the read.
const EVERY: &str = "PRAGMA cache_size = -32768; PRAGMA mmap_size = 9223372036854775807;";

impl Db {
    /// A connection in `mode`, before any schema work.
    pub fn connect(path: &Path, mode: OpenMode) -> DbResult<Self> {
        // Registered before SQLite opens the file, so it never becomes live under a
        // handle another in-process opener holds.
        let held = skyhook_worker::fs::live::Held::new(path, BUSY_TIMEOUT)?;
        let flags = match mode {
            OpenMode::ReadOnly => ffi::SQLITE_OPEN_READONLY,
            OpenMode::Create => ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE,
            OpenMode::Open => ffi::SQLITE_OPEN_READWRITE,
        };
        Self::at(path, flags, Some(held))
    }

    fn at(
        path: &Path,
        flags: std::ffi::c_int,
        held: Option<skyhook_worker::fs::live::Held>,
    ) -> DbResult<Self> {
        let conn = Connection::open(path, flags)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let db = Self { conn, _held: held };
        db.batch(EVERY)?;
        Ok(db)
    }

    /// A new database at `path` holding `image`, a serialized database, on which
    /// `init` then runs in one transaction.
    pub(crate) fn create(
        path: &Path,
        image: &'static [u8],
        init: impl FnOnce(&Self) -> DbResult<()>,
    ) -> DbResult<Self> {
        let held = skyhook_worker::fs::live::Held::new(path, BUSY_TIMEOUT)?;
        // The mode SQLite creates a database with; `create_new` alone would ask 0666.
        let mut file = std::os::unix::fs::OpenOptionsExt::mode(
            std::fs::OpenOptions::new().write(true).create_new(true),
            0o644,
        )
        .open(path)?;
        std::io::Write::write_all(&mut file, image)?;
        file.sync_all()?;
        drop(file);
        let db = Self::at(path, ffi::SQLITE_OPEN_READWRITE, Some(held))?;
        db.wal()?;
        db.batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;")?;
        db.atomic(|| init(&db))?;
        Ok(db)
    }

    /// The file's `(application_id, user_version)` as SQLite sees them, including
    /// commits still in the write-ahead log.
    pub fn identity(&self) -> DbResult<(i64, i64)> {
        let application = self
            .query_row("PRAGMA application_id", Vec::new(), |row| Ok(row.get(0)?))?
            .ok_or_else(|| corrupt("missing application_id"))?;
        Ok((application, self.version()?))
    }

    /// The user version in this connection's snapshot.
    pub fn version(&self) -> DbResult<i64> {
        self.query_row("PRAGMA user_version", Vec::new(), |row| Ok(row.get(0)?))?
            .ok_or_else(|| corrupt("missing user_version"))
    }

    /// Require write-ahead logging. SQLite can return the old mode without an error.
    /// Do this after admission and outside a transaction: WAL persists in the file.
    pub fn wal(&self) -> DbResult<()> {
        let sql = SqlText::Once("PRAGMA journal_mode = WAL");
        let mode = self.query_row(sql, Vec::new(), |row| Ok(row.get::<String>(0)?))?;
        match mode.as_deref() {
            Some("wal") => Ok(()),
            _ => Err(DbError::NoWal),
        }
    }

    /// Settings for a connection that writes: foreign keys enforced, temporary tables
    /// in memory, [`LOG_KEPT`] of log kept after a checkpoint, and commits that sync at
    /// checkpoints rather than each commit. A write-ahead database stays consistent across
    /// a power loss under that setting, though its last commits can be lost.
    pub fn configure_writer(&self) -> DbResult<()> {
        self.batch(&format!(
            "PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY; \
             PRAGMA journal_size_limit = {LOG_KEPT};"
        ))
    }

    /// Copy what the write-ahead log holds into the database, as far as the reads in
    /// progress allow, without waiting for them, and return whether that was all of it.
    /// No transaction may be open on this connection.
    pub(crate) fn checkpoint(&self) -> DbResult<bool> {
        let copy = "PRAGMA wal_checkpoint(PASSIVE)";
        let all =
            |row: &Row| Ok(row.get::<i64>(0)? == 0 && row.get::<i64>(1)? == row.get::<i64>(2)?);
        Ok(self.query_row(copy, Vec::new(), all)?.unwrap_or(false))
    }

    /// Whether no transaction is open on this connection.
    pub fn is_autocommit(&self) -> bool {
        self.conn.is_autocommit()
    }

    pub fn batch(&self, sql: &str) -> DbResult<()> {
        Ok(self.conn.batch(sql)?)
    }

    pub fn execute(&self, sql: impl Into<SqlText>, params: Vec<Value>) -> DbResult<u64> {
        self.conn.prepare(sql.into())?.execute(&params)
    }

    /// Execute an INSERT and return the new row's rowid.
    pub fn insert(&self, sql: impl Into<SqlText>, params: Vec<Value>) -> DbResult<i64> {
        self.execute(sql, params)?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn query<T>(
        &self,
        sql: impl Into<SqlText>,
        params: Vec<Value>,
        map: impl FnMut(&Row) -> DbResult<T>,
    ) -> DbResult<Vec<T>> {
        self.query_as(sql, params, map)
    }

    pub fn query_row<T>(
        &self,
        sql: impl Into<SqlText>,
        params: Vec<Value>,
        map: impl FnOnce(&Row) -> DbResult<T>,
    ) -> DbResult<Option<T>> {
        self.conn
            .prepare(sql.into())?
            .query(&params, |rows| rows.next()?.map(map).transpose())
    }

    /// The rows of a statement, each read by its type in the statement's order.
    pub fn select<S: Selected>(
        &self,
        sql: impl Into<SqlText>,
        params: Vec<Value>,
    ) -> DbResult<Vec<S>> {
        self.select_up_to(sql, params, usize::MAX)
    }

    /// The first `limit` rows of [`Db::select`], of a statement that binds no limit.
    pub fn select_up_to<S: Selected>(
        &self,
        sql: impl Into<SqlText>,
        params: Vec<Value>,
        limit: usize,
    ) -> DbResult<Vec<S>> {
        self.query_up_to(sql, params, limit, |row| S::select(&mut Cells::of(row)))
    }

    /// The first row of [`Db::select`].
    pub fn select_one<S: Selected>(
        &self,
        sql: impl Into<SqlText>,
        params: Vec<Value>,
    ) -> DbResult<Option<S>> {
        self.query_row(sql, params, |row| S::select(&mut Cells::of(row)))
    }

    /// [`Db::query`] under the caller's error type, for extensions with their own errors.
    pub fn query_as<T, E: From<DbError>>(
        &self,
        sql: impl Into<SqlText>,
        params: Vec<Value>,
        map: impl FnMut(&Row) -> Result<T, E>,
    ) -> Result<Vec<T>, E> {
        self.query_up_to(sql, params, usize::MAX, map)
    }

    /// Read at most `limit` rows of `sql`. For a streaming query this avoids binding a
    /// `LIMIT` that can cause SQLite to recompile the statement. A query that sorts can
    /// also use a SQL `LIMIT` to bound the rows it keeps during the sort.
    pub fn query_up_to<T, E: From<DbError>>(
        &self,
        sql: impl Into<SqlText>,
        params: Vec<Value>,
        limit: usize,
        mut map: impl FnMut(&Row) -> Result<T, E>,
    ) -> Result<Vec<T>, E> {
        self.conn.prepare(sql.into())?.query(&params, |rows| {
            let mut values = Vec::new();
            while values.len() < limit
                && let Some(row) = rows.next()?
            {
                values.push(map(row)?);
            }
            Ok(values)
        })
    }

    pub fn scan<E: From<DbError>>(
        &self,
        sql: impl Into<SqlText>,
        params: Vec<Value>,
        mut step: impl FnMut(&Row) -> Result<ControlFlow<()>, E>,
    ) -> Result<(), E> {
        self.conn.prepare(sql.into())?.query(&params, |rows| {
            while let Some(row) = rows.next()? {
                if step(row)?.is_break() {
                    break;
                }
            }
            Ok(())
        })
    }

    /// Run `work` inside `BEGIN IMMEDIATE`; any error rolls back.
    pub fn transaction<T, E: From<DbError>>(
        &self,
        work: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        self.execute("BEGIN IMMEDIATE", Vec::new())?;
        let result = work();
        if result.is_err() {
            let _ = self.rollback();
        }
        result
    }

    /// Run `work` in one immediate transaction and commit it. However it fails, by a
    /// panic too, the transaction is rolled back, so the connection's next one starts
    /// clean.
    pub fn atomic<T, E: From<DbError>>(&self, work: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        struct Unfinished<'a>(&'a Db);
        impl Drop for Unfinished<'_> {
            fn drop(&mut self) {
                if !self.0.is_autocommit() {
                    let _ = self.0.rollback();
                }
            }
        }
        let _unfinished = Unfinished(self);
        let value = self.transaction(work)?;
        self.commit()?;
        Ok(value)
    }

    pub fn commit(&self) -> DbResult<()> {
        self.execute("COMMIT", Vec::new()).map(drop)
    }

    pub fn rollback(&self) -> DbResult<()> {
        self.execute("ROLLBACK", Vec::new()).map(drop)
    }
}

#[cfg(test)]
mod tests {
    /// Connections read in parallel only where SQLite was compiled to keep each one's page
    /// cache its own and to count no allocation: the build's to see to, for every binary.
    #[test]
    fn sqlite_is_compiled_without_locks_of_the_whole_process() {
        let mut options = Vec::new();
        // SAFETY: SQLite gives each option as a static C string, and none past the last.
        unsafe {
            while let Some(option) = libsql::ffi::sqlite3_compileoption_get(options.len() as i32)
                .as_ref()
                .map(|option| std::ffi::CStr::from_ptr(option))
            {
                options.push(option.to_str().unwrap());
            }
        }
        assert!(
            !options.contains(&"ENABLE_MEMORY_MANAGEMENT"),
            "{options:?}"
        );
        assert!(options.contains(&"DEFAULT_MEMSTATUS=0"), "{options:?}");
    }
}
