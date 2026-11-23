//! Generic primitives with no role of their own, shared by the worker, the host and
//! the products built on them.

// The derives name this crate by its path, within it too.
extern crate self as skyhook_base;

pub mod bounded;
pub mod decode;
pub mod enums;
pub mod hex;
pub mod label;
pub mod limits;
pub mod msgpack;
pub mod newtype;
#[cfg(not(target_family = "wasm"))]
mod runtime;
pub mod schema;

#[cfg(not(target_family = "wasm"))]
pub use runtime::{Work, blocking, joined, spawn_blocking};

/// Run blocking `work` in place: a browser has no other thread to run it on.
#[cfg(target_family = "wasm")]
pub async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    work()
}
