//! The Skyhook web client: the page its server serves, which signs its visitor in and
//! connects to the server's display endpoint. Every request it makes is to the origin it
//! was loaded from, under the base its server gave the page.
//!
//! Its page (the connection, the calls it makes, its screens and its components) builds for
//! the browser alone. Its screens compose its components, which exist where something is
//! reused or is a shared primitive of the design; a screen may hold layout of its own. What
//! the page shows and what a form holds is decided by its logic, which needs no browser:
//! `settings`, `entries`, `hosts`, `skills`, `opens`, `table`, `markdown`, `highlight`, `docs`,
//! `listing`, `draft`, `completion`, `switcher`, `accounts`, `conversation`, `workbench` and `theme`
//! build on any target and are tested natively.

pub mod accounts;
pub mod completion;
pub mod conversation;
pub mod docs;
#[cfg(any(test, target_arch = "wasm32"))]
mod document;
pub mod draft;
pub mod entries;
pub mod highlight;
pub mod hosts;
pub mod listing;
pub mod markdown;
pub mod opens;
pub mod settings;
pub mod skills;
pub mod switcher;
pub mod table;
pub mod theme;
pub mod workbench;

/// The documentation this build embeds: what `build.rs` made of `docs/src`. Here rather than
/// in `docs`, which the build script compiles too.
pub static DOCS: std::sync::LazyLock<docs::Manifest<'static>> = std::sync::LazyLock::new(|| {
    rmp_serde::from_slice(include_bytes!(concat!(env!("OUT_DIR"), "/docs.msgpack")))
        .expect("the documentation reads as its build wrote it")
});

#[cfg(target_arch = "wasm32")]
mod api;
#[cfg(target_arch = "wasm32")]
mod app;
#[cfg(target_arch = "wasm32")]
mod components;
#[cfg(target_arch = "wasm32")]
mod connection;
#[cfg(target_arch = "wasm32")]
mod editor;
#[cfg(target_arch = "wasm32")]
mod live;
#[cfg(target_arch = "wasm32")]
mod notify;
#[cfg(target_arch = "wasm32")]
mod page;
#[cfg(target_arch = "wasm32")]
mod pages;

#[cfg(target_arch = "wasm32")]
pub use app::App;
#[cfg(target_arch = "wasm32")]
pub use pages::docs::DocsSite;
