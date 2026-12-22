//! The primitives every crate shares: generic ones with no role of their own, and the
//! facts of a target's work that every end reads, from the worker that reports them to
//! a browser that shows them: its paths, jobs, processes, files, failures and machines.

// The derives name this crate by its path, within it too.
extern crate self as skyhook_base;

pub mod bounded;
pub mod decode;
pub mod enums;
pub mod failure;
pub mod files;
pub mod hex;
pub mod host;
pub mod job;
pub mod label;
pub mod limits;
pub mod machine;
pub mod msgpack;
pub mod newtype;
pub mod path;
pub mod process;
#[cfg(not(target_family = "wasm"))]
mod runtime;
pub mod schema;
pub mod workspace;

/// What Skyhook calls itself in each HTTP request it makes that names no `User-Agent`
/// of its own.
pub const USER_AGENT: &str = concat!("Skyhook/", env!("CARGO_PKG_VERSION"));

#[cfg(not(target_family = "wasm"))]
pub use runtime::{Work, blocking, joined, spawn_blocking};

/// Run blocking `work` in place: a browser has no other thread to run it on.
#[cfg(target_family = "wasm")]
pub async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    work()
}
