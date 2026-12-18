//! Session-owned Model Context Protocol tools.
//!
//! Servers are configured by the host, and by the configuration file a session's root
//! was given, and discovered once per session: each on the session's root, or, a
//! central server of the host's, from the host's own process. Their tools use the
//! same registry, capability gates and script API as builtins.

pub(crate) mod adapter;
pub mod config;
mod http;
pub(crate) mod manager;
mod transport;

pub use config::McpServerConfig;
pub use manager::{DiscoveryLimit, McpError, RootUnreachable, StartupError};
