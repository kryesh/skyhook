//! What a configuration file's text says of its targets, as far as the file alone can
//! say: the YAML reader that places each value where the file writes it, the target a
//! file defines and what it is made of, each target's own checks, the rules of a route
//! through targets, and the targets of a file decoded and checked; the MCP servers a file
//! defines, as it writes them; how a file's targets and MCP servers are shown, with no
//! secret; how one file's settings are laid over another's, and what a root keeps of its
//! own file and its workspace's; and where a user's and a workspace's configuration is
//! kept. Which targets a session takes is not here.

#[cfg(not(target_family = "wasm"))]
pub mod file;
pub mod mcp;
#[cfg(not(target_family = "wasm"))]
pub mod paths;
pub mod shown;
pub mod target;
pub mod yaml;
