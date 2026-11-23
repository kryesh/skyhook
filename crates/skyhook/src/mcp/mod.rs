//! Root-owned Model Context Protocol tools.
//!
//! Servers are configured by the host and discovered once per session. Their
//! tools use the same registry, capability gates and script API as builtins.

pub(crate) mod adapter;
pub mod config;
mod http;
pub(crate) mod manager;
mod transport;

pub use config::McpServerConfig;
pub use manager::{DiscoveryLimit, McpError, RootUnreachable, StartupError};
