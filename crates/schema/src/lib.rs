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

/// The current schema image and the same SQL for upgrading older journals.
#[proc_macro]
pub fn journal(_input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    match build() {
        Ok(image) => {
            let image = Literal::byte_string(&image);
            quote! {
                const IMAGE: &[u8] = #image;
                const RECORDINGS: &str = #RECORDINGS;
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
    db.execute("PRAGMA user_version = 3")?;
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
