//! What a front end reads of a session's MCP servers.
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Startup outcome of one configured server on its session's root.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum McpServerStatus {
    Connected {
        tools: usize,
    },
    /// Why it did not start, as its user reads it.
    Failed(Arc<str>),
    /// Never started: excluded by capability policy, or startup was cancelled.
    Skipped,
    /// Not started yet: the session's root was not at hand as it opened, and its
    /// servers start there as its work begins.
    Unstarted,
}

/// Whether a new session gets a server unless its opening says otherwise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpDefault {
    #[default]
    On,
    Off,
}
