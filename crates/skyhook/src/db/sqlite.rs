//! SQLite through its own C interface: a connection, its statements and their rows. This is
//! the one place a statement is prepared, bound, stepped and read; everything else goes
//! through [`Db`](super::Db). Values and failures are libsql's types, as the stores name
//! them, and a failure is worded as libsql words it.

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_int};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Once;

use futures_util::FutureExt;
use libsql::{Builder, Error, Result, Value, ValueRef, ffi};
use rustc_hash::FxHashMap;

use super::{DbError, DbResult, SqlText};

/// An open connection, closed when dropped. Its statements are dropped before it.
pub(super) struct Connection {
    db: NonNull<ffi::sqlite3>,
    statements: RefCell<FxHashMap<Kept, Row>>,
}

// SAFETY: SQLite lets a connection move between threads. It is opened without a mutex of its
// own. The pointer makes it !Sync, and statements either move with the connection or
// borrow it, so two threads cannot use it at once.
unsafe impl Send for Connection {}

impl Connection {
    /// Open the database at `path` as `flags` say, to be used by one thread at a time.
    pub(super) fn open(path: &Path, flags: c_int) -> Result<Self> {
        let name = path.to_str().ok_or(Error::InvalidUTF8Path)?;
        if name.starts_with("libsql:") || name.starts_with("http:") || name.starts_with("https:") {
            return Err(Error::ConnectionFailed(format!(
                "Unable to open local database {name} with Database::open()"
            )));
        }
        let file = CString::new(name).map_err(|_| Error::InvalidUTF8Path)?;
        // Let libsql configure SQLite before open_v2 initializes it. Otherwise a host's
        // first libsql database after ours panics trying to configure a running SQLite.
        // Building :memory: runs libsql's initializer without opening a connection.
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            Builder::new_local(":memory:")
                .build()
                .now_or_never()
                .expect("the local builder does not suspend")
                .expect("a memory database has a valid local path");
        });
        let mut db = std::ptr::null_mut();
        // SAFETY: a C string and a place for the handle, which SQLite fills in unless it
        // has no memory for one; a handle is this value's to close even when opening failed.
        let code = unsafe {
            let flags = flags | ffi::SQLITE_OPEN_NOMUTEX;
            ffi::sqlite3_open_v2(file.as_ptr(), &mut db, flags, std::ptr::null())
        };
        let connection = NonNull::new(db).map(|db| Self {
            db,
            statements: RefCell::default(),
        });
        match (code, connection) {
            (ffi::SQLITE_OK, Some(connection)) => Ok(connection),
            _ => Err(Error::ConnectionFailed(format!(
                "Unable to open connection to local database {name}: {code}"
            ))),
        }
    }

    /// How long a statement waits for another connection's lock.
    pub(super) fn busy_timeout(&self, timeout: std::time::Duration) -> Result<()> {
        let ms = c_int::try_from(timeout.as_millis())
            .map_err(|_| Error::Misuse("busy timeout too long".into()))?;
        // SAFETY: an open connection.
        self.check(unsafe { ffi::sqlite3_busy_timeout(self.db.as_ptr(), ms) })
    }

    /// Run every statement of `sql` to its end, stopping at the first that fails.
    pub(super) fn batch(&self, sql: &str) -> Result<()> {
        let sql = CString::new(sql).map_err(|_| Error::Misuse("the SQL holds a NUL".into()))?;
        // SAFETY: an open connection and a C string; no callback, so no rows are kept.
        let code = unsafe {
            let (none, null) = (None, std::ptr::null_mut());
            ffi::sqlite3_exec(
                self.db.as_ptr(),
                sql.as_ptr(),
                none,
                null,
                std::ptr::null_mut(),
            )
        };
        self.check(code)
    }

    /// Take a statement out of the cache while in use: a row callback may run the
    /// same SQL, but must never step the same statement.
    pub(super) fn prepare(&self, sql: SqlText) -> DbResult<Statement<'_>> {
        let (kept, row) = match sql {
            SqlText::Static(sql) => {
                let key = Kept::of(sql);
                let row = match self.statements.borrow_mut().remove(&key) {
                    Some(row) => row,
                    None => self.compile(sql)?,
                };
                (Some(key), row)
            }
            SqlText::Once(sql) => (None, self.compile(sql)?),
            SqlText::Built(sql) => (None, self.compile(&sql)?),
        };
        Ok(Statement {
            conn: self,
            kept,
            row: Some(row),
        })
    }

    fn compile(&self, sql: &str) -> Result<Row> {
        // Negative lengths ask SQLite to read up to a NUL, which a Rust str need not have.
        let len = c_int::try_from(sql.len())
            .map_err(|_| Error::SqliteFailure(ffi::SQLITE_TOOBIG, "statement too long".into()))?;
        let mut statement = std::ptr::null_mut();
        // SAFETY: an open connection; the text is given with its length, and SQLite keeps
        // its own copy of what it compiles.
        let code = unsafe {
            let text = sql.as_ptr().cast::<c_char>();
            let tail = std::ptr::null_mut();
            ffi::sqlite3_prepare_v2(self.db.as_ptr(), text, len, &mut statement, tail)
        };
        self.check(code)?;
        NonNull::new(statement)
            .map(Row)
            .ok_or_else(|| Error::Misuse("the SQL holds no statement".into()))
    }

    fn check(&self, code: c_int) -> Result<()> {
        match code {
            ffi::SQLITE_OK => Ok(()),
            _ => Err(self.failure()),
        }
    }

    /// Copy the error before any other call on the connection.
    fn failure(&self) -> Error {
        // SAFETY: an open connection.
        unsafe {
            let db = self.db.as_ptr();
            let message = CStr::from_ptr(ffi::sqlite3_errmsg(db))
                .to_string_lossy()
                .into_owned();
            Error::SqliteFailure(ffi::sqlite3_extended_errcode(db), message)
        }
    }

    pub(super) fn last_insert_rowid(&self) -> i64 {
        // SAFETY: an open connection.
        unsafe { ffi::sqlite3_last_insert_rowid(self.db.as_ptr()) }
    }

    pub(super) fn is_autocommit(&self) -> bool {
        // SAFETY: an open connection.
        unsafe { ffi::sqlite3_get_autocommit(self.db.as_ptr()) != 0 }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.statements.get_mut().clear();
        // SAFETY: the handle is not used again. Its statements were finalized before it,
        // and SQLite defers the close past any that was not.
        unsafe { ffi::sqlite3_close_v2(self.db.as_ptr()) };
    }
}

/// Static SQL by where its text lies, which hashing need not read: the same text at
/// two places is kept twice, never two texts as one.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Kept(usize, usize);

impl Kept {
    fn of(sql: &'static str) -> Self {
        Self(sql.as_ptr() as usize, sql.len())
    }
}

/// A statement out for use, reset and unbound between runs.
pub(super) struct Statement<'a> {
    conn: &'a Connection,
    kept: Option<Kept>,
    row: Option<Row>,
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        if let (Some(key), Some(row)) = (self.kept, self.row.take()) {
            self.conn.statements.borrow_mut().insert(key, row);
        }
    }
}

impl Statement<'_> {
    pub(super) fn execute(&mut self, params: &[Value]) -> DbResult<u64> {
        self.query(params, |rows| {
            if rows.next()?.is_some() {
                return Err(Error::ExecuteReturnedRows.into());
            }
            // SAFETY: an open connection.
            Ok(unsafe { ffi::sqlite3_changes64(rows.conn.db.as_ptr()) } as u64)
        })
    }

    /// Keep the reset guard here, not in the caller's hands: even forgetting it must
    /// not let the statement keep pointers into the caller's values.
    pub(super) fn query<T, E: From<DbError>>(
        &mut self,
        params: &[Value],
        read: impl FnOnce(&mut Rows<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        let mut reset = ffi::SQLITE_OK;
        let mut rows = Rows {
            conn: self.conn,
            row: self
                .row
                .as_mut()
                .expect("a statement holds its row until dropped"),
            reset: &mut reset,
        };
        rows.bind(params)?;
        let value = read(&mut rows)?;
        drop(rows);
        // A write with RETURNING may first fail on reset after yielding a row.
        self.conn.check(reset).map_err(DbError::from)?;
        Ok(value)
    }
}

pub(super) struct Rows<'a> {
    conn: &'a Connection,
    row: &'a mut Row,
    reset: &'a mut c_int,
}

impl<'a> Rows<'a> {
    fn bind(&mut self, params: &'a [Value]) -> DbResult<()> {
        let statement = self.row.0.as_ptr();
        // One list serves a family of statements that each name some of it, so a
        // parameter past those a statement names is passed over.
        // SAFETY: a statement.
        let named = unsafe { ffi::sqlite3_bind_parameter_count(statement) };
        for (at, param) in (1..=named).zip(params) {
            // SAFETY: the statement is reset. Text and blob buffers stay alive until
            // query drops this guard, even on a later bind error or a panic. An empty
            // buffer has a non-null address so SQLite binds it as empty, not NULL.
            let code = unsafe {
                match param {
                    Value::Null => ffi::sqlite3_bind_null(statement, at),
                    Value::Integer(value) => ffi::sqlite3_bind_int64(statement, at, *value),
                    Value::Real(value) => ffi::sqlite3_bind_double(statement, at, *value),
                    Value::Text(text) => ffi::sqlite3_bind_text64(
                        statement,
                        at,
                        text.as_ptr().cast(),
                        text.len() as u64,
                        None,
                        ffi::SQLITE_UTF8 as u8,
                    ),
                    Value::Blob(bytes) => ffi::sqlite3_bind_blob64(
                        statement,
                        at,
                        bytes.as_ptr().cast(),
                        bytes.len() as u64,
                        None,
                    ),
                }
            };
            self.conn.check(code)?;
        }
        Ok(())
    }

    pub(super) fn next(&mut self) -> DbResult<Option<&Row>> {
        // SAFETY: the statement and its bindings are live; the previous row is no
        // longer borrowed, since stepping requires the exclusive borrow back.
        match unsafe { ffi::sqlite3_step(self.row.0.as_ptr()) } {
            ffi::SQLITE_ROW => Ok(Some(self.row)),
            ffi::SQLITE_DONE => Ok(None),
            _ => Err(self.conn.failure().into()),
        }
    }
}

impl Drop for Rows<'_> {
    fn drop(&mut self) {
        // SAFETY: an open statement. Clearing its bindings releases every borrowed
        // buffer, including after a partial bind. It cannot fail for a live statement.
        unsafe {
            *self.reset = ffi::sqlite3_reset(self.row.0.as_ptr());
            ffi::sqlite3_clear_bindings(self.row.0.as_ptr());
        }
    }
}

/// The row a statement is on.
pub struct Row(NonNull<ffi::sqlite3_stmt>);

impl Drop for Row {
    fn drop(&mut self) {
        // SAFETY: the statement is no longer used or kept by the connection.
        unsafe { ffi::sqlite3_finalize(self.0.as_ptr()) };
    }
}

impl Row {
    /// What column `at` stores, where the row holds it. A text ends at its first NUL.
    pub fn cell(&self, at: i32) -> ValueRef<'_> {
        if !(0..self.column_count()).contains(&at) {
            return ValueRef::Null;
        }
        let row = self.0.as_ptr();
        // SAFETY: a statement on a row. Each value is read as the type its column stores
        // and never as another, so SQLite converts nothing in place, and what an earlier
        // read borrowed stays where it is whatever is read after it. Text and bytes stay
        // until the statement is stepped, reset or finalized, which the borrow of the row
        // from its `Rows` ends before. SQLite ends a text with a NUL; the length of a blob
        // is asked after its address, as SQLite wants, and an empty one has no address.
        unsafe {
            match ffi::sqlite3_column_type(row, at) {
                ffi::SQLITE_INTEGER => ValueRef::Integer(ffi::sqlite3_column_int64(row, at)),
                ffi::SQLITE_FLOAT => ValueRef::Real(ffi::sqlite3_column_double(row, at)),
                ffi::SQLITE_TEXT => match ffi::sqlite3_column_text(row, at) {
                    text if text.is_null() => ValueRef::Null,
                    text => ValueRef::Text(CStr::from_ptr(text.cast()).to_bytes()),
                },
                ffi::SQLITE_BLOB => match ffi::sqlite3_column_blob(row, at) {
                    start if start.is_null() => ValueRef::Blob(&[]),
                    start => {
                        let len = ffi::sqlite3_column_bytes(row, at) as usize;
                        ValueRef::Blob(std::slice::from_raw_parts(start.cast(), len))
                    }
                },
                _ => ValueRef::Null,
            }
        }
    }

    /// Column `at` as a `T`. NULL is an error unless `T` is an `Option`; a column of
    /// another type than `T` reads is a mistake of the caller's and panics.
    pub fn get<T: FromValue>(&self, at: i32) -> Result<T> {
        T::from_value(self.get_value(at)?)
    }

    pub fn get_value(&self, at: i32) -> Result<Value> {
        Ok(match self.cell(at) {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(value) => Value::Integer(value),
            ValueRef::Real(value) => Value::Real(value),
            ValueRef::Text(text) => Value::Text(utf8(text).to_owned()),
            ValueRef::Blob(bytes) => Value::Blob(bytes.to_vec()),
        })
    }

    /// The text of column `at` where the row holds it, up to its first NUL.
    pub fn get_str(&self, at: i32) -> Result<&str> {
        match self.cell(at) {
            ValueRef::Text(text) => Ok(utf8(text)),
            ValueRef::Null => Err(Error::NullValue),
            _ => Err(Error::InvalidColumnType),
        }
    }

    /// Whether column `at` is NULL, as a column the row lacks is: a text it holds is not
    /// measured, as [`Row::cell`] does.
    pub fn null(&self, at: i32) -> bool {
        // SAFETY: a statement on a row, asked only of a column it has.
        !(0..self.column_count()).contains(&at)
            || unsafe { ffi::sqlite3_column_type(self.0.as_ptr(), at) == ffi::SQLITE_NULL }
    }

    pub fn column_count(&self) -> i32 {
        // SAFETY: a statement.
        unsafe { ffi::sqlite3_column_count(self.0.as_ptr()) }
    }
}

/// A text as SQLite stores every text of a database written as UTF-8.
fn utf8(text: &[u8]) -> &str {
    std::str::from_utf8(text).expect("SQLite gives text as UTF-8")
}

/// A type a cell's value is read as by [`Row::get`].
pub trait FromValue: Sized {
    fn from_value(value: Value) -> Result<Self>;
}

impl FromValue for Value {
    fn from_value(value: Value) -> Result<Self> {
        Ok(value)
    }
}

impl<T: FromValue> FromValue for Option<T> {
    fn from_value(value: Value) -> Result<Self> {
        match value {
            Value::Null => Ok(None),
            value => T::from_value(value).map(Some),
        }
    }
}

macro_rules! from_value {
    ($($type:ty: $stored:ident($value:ident) => $read:expr;)+) => {$(
        impl FromValue for $type {
            fn from_value(value: Value) -> Result<Self> {
                match value {
                    Value::Null => Err(Error::NullValue),
                    Value::$stored($value) => $read,
                    _ => unreachable!("invalid value type"),
                }
            }
        }
    )+};
}

from_value! {
    i64: Integer(value) => Ok(value);
    i32: Integer(value) => Ok(value as i32);
    u32: Integer(value) => Ok(value as u32);
    u64: Integer(value) => Ok(value as u64);
    f64: Real(value) => Ok(value);
    String: Text(text) => Ok(text);
    Vec<u8>: Blob(bytes) => Ok(bytes);
    bool: Integer(value) => match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error::InvalidColumnType),
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Db, params};

    fn memory() -> Db {
        let flags = ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE;
        Db::at(Path::new(":memory:"), flags, None).unwrap()
    }

    #[tokio::test]
    async fn a_host_can_open_libsql_after_skyhook() -> DbResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("libsql:local.db");
        let _db = Db::connect(&path, crate::db::OpenMode::Create)?;
        let host = Builder::new_local(":memory:").build().await?;
        host.connect()?.execute("CREATE TABLE host(id)", ()).await?;
        Ok(())
    }

    #[test]
    fn local_opens_reject_remote_prefixes() {
        let flags = ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE | ffi::SQLITE_OPEN_MEMORY;
        for name in ["libsql:local.db", "http:local.db", "https:local.db"] {
            assert!(matches!(
                Connection::open(Path::new(name), flags),
                Err(Error::ConnectionFailed(_))
            ));
        }
    }

    #[test]
    fn failed_bind_neither_runs_the_statement_nor_keeps_earlier_values() -> DbResult<()> {
        let db = memory();
        db.batch("CREATE TABLE item(name TEXT, body BLOB)")?;
        let insert = "INSERT INTO item VALUES (?1, ?2)";
        // SAFETY: the connection is open and idle. Exercise SQLite's size limit with
        // a small buffer rather than allocating a gigabyte.
        unsafe { ffi::sqlite3_limit(db.conn.db.as_ptr(), ffi::SQLITE_LIMIT_LENGTH, 512) };
        assert!(matches!(
            db.execute(insert, params!["name", vec![1u8; 513]]),
            Err(DbError::Sql(Error::SqliteFailure(ffi::SQLITE_TOOBIG, _)))
        ));
        db.execute(insert, vec![])?;
        db.execute(insert, params!["name", vec![2u8], "unnamed"])?;
        let items = db.query("SELECT * FROM item", vec![], |r| {
            Ok((r.get_value(0)?, r.get_value(1)?))
        })?;
        let named = (Value::Text("name".into()), Value::Blob(vec![2]));
        assert_eq!(items, [(Value::Null, Value::Null), named]);
        Ok(())
    }

    #[test]
    fn returning_a_row_does_not_mean_the_write_committed() -> DbResult<()> {
        let db = memory();
        db.batch(
            "PRAGMA foreign_keys=ON; CREATE TABLE parent(id INTEGER PRIMARY KEY);
                  CREATE TABLE child(id REFERENCES parent DEFERRABLE INITIALLY DEFERRED)",
        )?;
        let insert = "INSERT INTO child VALUES (1) RETURNING id";
        let mut yielded = false;
        let result = db.query_row(insert, vec![], |_| {
            yielded = true;
            Ok(())
        });
        assert!(yielded);
        assert!(matches!(
            result,
            Err(DbError::Sql(Error::SqliteFailure(
                ffi::SQLITE_CONSTRAINT_FOREIGNKEY,
                _
            )))
        ));
        db.execute("INSERT INTO parent VALUES (1)", vec![])?;
        assert_eq!(
            db.query_row(insert, vec![], |row| Ok(row.get::<i64>(0)?))?,
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn nested_use_of_the_same_sql_preserves_borrowed_cells() -> DbResult<()> {
        let db = memory();
        let sql = "SELECT ?1, ?2, CAST(?1 AS BLOB)";
        db.query_row(sql, params!["abc\0def", vec![0xff, 0, 1]], |row| {
            let text = row.get_str(0)?;
            let blob = row.cell(1);
            assert!(matches!(row.get_str(1), Err(Error::InvalidColumnType)));
            assert!(matches!(row.cell(-1), ValueRef::Null));
            assert!(matches!(row.cell(row.column_count()), ValueRef::Null));
            assert!(row.null(-1) && row.null(row.column_count()) && !row.null(0));
            let empty = db.query_row(sql, params!["", Vec::<u8>::new()], |nested| {
                Ok((nested.get::<String>(0)?, nested.get::<Vec<u8>>(1)?))
            })?;
            assert_eq!(empty, Some((String::new(), vec![])));
            assert_eq!(text, "abc");
            assert_eq!(blob.as_blob(), Some(&[0xff, 0, 1][..]));
            assert_eq!(row.get::<Vec<u8>>(2)?, b"abc\0def");
            Ok(())
        })?
        .unwrap();
        Ok(())
    }
}
