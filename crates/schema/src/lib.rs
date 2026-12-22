//! The session journal's schema image, built at compile time: an SQLite database holding
//! only the schema, serialized, which creating a session copies instead of running the
//! DDL. SQLite's file format is platform-independent, so an image built on the host
//! serves every platform.

use std::ffi::{CStr, CString, c_char};

use libsql::ffi;
use proc_macro2::Literal;
use quote::quote;

/// The frozen format 2 layout, also used by the upgrade fixture.
const BASELINE: &str = include_str!("session.sql");

/// Script calls completed and delivered by the root before being journaled.
const RECORDINGS: &str = "ALTER TABLE job ADD COLUMN recorded_start_millis INTEGER;
    ALTER TABLE job ADD COLUMN recorded_end_millis INTEGER
      CHECK ((recorded_start_millis IS NULL) = (recorded_end_millis IS NULL));";

/// A state lists its agent's own jobs in one flat table, without its location: the agents
/// under a job are counted on its row, and a target is one other than the agent's own.
const STATES: &str = "ALTER TABLE message_state_job RENAME TO nested_job;
    ALTER TABLE message_state RENAME TO located_state;
    -- The agent's state as a request sent it: its time in Unix milliseconds, its unfinished
    -- jobs and todos, and the host's own section when the host supplies one.
    CREATE TABLE message_state (
      message INTEGER PRIMARY KEY REFERENCES message(id),
      time INTEGER NOT NULL,
      host TEXT,
      -- The replacement or checkpoint captured with this state; NULL for an empty list.
      todos INTEGER REFERENCES entry(seq)
    ) STRICT;
    -- An agent job has turns/tool_calls, its progress, and agents, how many unfinished agents
    -- work under it; any other job names its tool.
    CREATE TABLE message_state_job (
      message INTEGER NOT NULL REFERENCES message_state(message),
      position INTEGER NOT NULL CHECK (position >= 0),
      job INTEGER NOT NULL REFERENCES job(id),
      tool TEXT,
      name TEXT,
      state TEXT NOT NULL REFERENCES job_state(name),
      target INTEGER REFERENCES target(id),
      age_seconds INTEGER NOT NULL CHECK (age_seconds >= 0),
      turns INTEGER CHECK (turns >= 0),
      tool_calls INTEGER CHECK (tool_calls >= 0),
      agents INTEGER CHECK (agents >= 0),
      PRIMARY KEY (message, position),
      CHECK ((turns IS NULL) = (tool_calls IS NULL)),
      CHECK ((turns IS NULL) = (agents IS NULL)),
      CHECK ((tool IS NULL) = (turns IS NOT NULL))
    ) STRICT, WITHOUT ROWID;
    INSERT INTO message_state SELECT message, time, host, todos FROM located_state;
    -- Nested jobs are in pre-order, so those under a job are the rows up to the next one's.
    INSERT INTO message_state_job
      SELECT j.message, row_number() OVER own - 1, j.job, j.tool, j.name, j.state,
        nullif(j.target, s.location_target), j.age_seconds, j.turns, j.tool_calls,
        CASE WHEN j.turns IS NOT NULL THEN lead(j.position, 1, j.jobs) OVER own - j.position - 1 END
      FROM (SELECT *, count(*) OVER (PARTITION BY message) AS jobs FROM nested_job) j
        JOIN located_state s ON s.message = j.message
      WHERE j.parent_position IS NULL
      WINDOW own AS (PARTITION BY j.message ORDER BY j.position);
    DROP TABLE nested_job;
    DROP TABLE located_state;";

/// The current schema image and the same SQL for upgrading older journals.
#[proc_macro]
pub fn journal(_input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    match build() {
        Ok(image) => {
            let image = Literal::byte_string(&image);
            quote! {
                const IMAGE: &[u8] = #image;
                const RECORDINGS: &str = #RECORDINGS;
                const STATES: &str = #STATES;
                #[cfg(test)]
                pub(super) const FORMAT_2: &str = #BASELINE;
            }
        }
        Err(message) => quote!(compile_error!(#message);),
    }
    .into()
}

fn build() -> Result<Vec<u8>, String> {
    let db = Connection::open()?;
    db.execute(BASELINE)?;
    db.execute(RECORDINGS)?;
    db.execute(STATES)?;
    db.execute("PRAGMA user_version = 4")?;
    // SQLite serializes in rollback mode. Set the write and read versions to WAL so
    // enabling WAL need not journal and sync a change to page one of every new file.
    let mut image = db.serialize()?;
    image[18] = 2;
    image[19] = 2;
    Ok(image)
}

/// A connection of the SQLite libsql builds, closed when dropped.
struct Connection(*mut ffi::sqlite3);

impl Connection {
    fn open() -> Result<Self, String> {
        let mut db = std::ptr::null_mut();
        // SAFETY: `db` receives a handle this value owns, even when the open fails.
        let rc = unsafe {
            ffi::sqlite3_open_v2(
                c":memory:".as_ptr(),
                &mut db,
                ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE,
                std::ptr::null(),
            )
        };
        let connection = Self(db);
        match rc {
            ffi::SQLITE_OK => Ok(connection),
            _ => Err(connection.message()),
        }
    }

    fn execute(&self, ddl: &str) -> Result<(), String> {
        let ddl = CString::new(ddl).map_err(|_| "the DDL holds a NUL".to_owned())?;
        let mut error: *mut c_char = std::ptr::null_mut();
        // SAFETY: an open handle and a C string; SQLite allocates any error message,
        // which is freed after copying it out.
        unsafe {
            match ffi::sqlite3_exec(self.0, ddl.as_ptr(), None, std::ptr::null_mut(), &mut error) {
                ffi::SQLITE_OK => Ok(()),
                _ if error.is_null() => Err(self.message()),
                _ => {
                    let message = CStr::from_ptr(error).to_string_lossy().into_owned();
                    ffi::sqlite3_free(error.cast());
                    Err(message)
                }
            }
        }
    }

    fn serialize(&self) -> Result<Vec<u8>, String> {
        let mut size = 0;
        // SAFETY: an open handle; SQLite allocates the copy, freed after copying it out.
        unsafe {
            let bytes = ffi::sqlite3_serialize(self.0, c"main".as_ptr(), &mut size, 0);
            if bytes.is_null() {
                return Err(self.message());
            }
            let image = std::slice::from_raw_parts(bytes, size as usize).to_vec();
            ffi::sqlite3_free(bytes.cast());
            Ok(image)
        }
    }

    fn message(&self) -> String {
        // SAFETY: an open handle, or null, for which SQLite reports out of memory.
        unsafe { CStr::from_ptr(ffi::sqlite3_errmsg(self.0)) }
            .to_string_lossy()
            .into_owned()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: the handle is this value's alone; closing null is a no-op.
        unsafe { ffi::sqlite3_close(self.0) };
    }
}
