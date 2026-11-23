//! What a configuration file's text says of its targets, as far as the file alone can
//! say: the YAML reader that places each value where the file writes it, the target a
//! file defines and what it is made of, each target's own checks, the rules of a route
//! through targets, and the targets of a file decoded and checked; and where a user's
//! configuration is kept. Which targets a session takes is not here.

#[cfg(not(target_family = "wasm"))]
pub mod file;
#[cfg(not(target_family = "wasm"))]
pub mod paths;
pub mod target;
pub mod yaml;
