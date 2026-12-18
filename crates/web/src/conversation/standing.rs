//! What an agent's pane says of where it stands: what it is doing under its conversation,
//! and how each of its MCP servers stands on its status.

use skyhook_display::mcp::McpServerStatus;
use skyhook_display::session::AgentActivity;
use skyhook_display::words;

/// What a session or an agent that asks whoever attends it is said to be doing.
pub const NEEDS_YOU: &str = "Needs you";

/// What an agent at work is doing, said under its conversation; none at rest, nor while
/// its tools wait on what the session asks, which the card under it says.
pub fn activity(state: &AgentActivity, asks: bool) -> Option<String> {
    match state {
        AgentActivity::Tools if asks => None,
        state => words::activity(state),
    }
}

/// How a server stands, as its line marks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    Good,
    Bad,
    Muted,
}

/// A server's line: how it stands in words and mark, and why it failed where it did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub word: String,
    pub health: Health,
    pub reason: Option<String>,
}

impl Server {
    pub fn of(status: &McpServerStatus) -> Self {
        let (word, health, reason) = match status {
            McpServerStatus::Connected { tools: 1 } => {
                ("Ready · 1 tool".to_owned(), Health::Good, None)
            }
            McpServerStatus::Connected { tools } => {
                (format!("Ready · {tools} tools"), Health::Good, None)
            }
            McpServerStatus::Failed(reason) => (
                "Failed to start".to_owned(),
                Health::Bad,
                Some(reason.to_string()),
            ),
            McpServerStatus::Skipped => ("Skipped".to_owned(), Health::Muted, None),
            McpServerStatus::Unstarted => ("Not started".to_owned(), Health::Muted, None),
        };
        Self {
            word,
            health,
            reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tools at work go unsaid while the session asks; a rest says nothing.
    #[test]
    fn activity_is_said_while_nothing_else_says_it() {
        let said = [
            activity(&AgentActivity::Tools, false),
            activity(&AgentActivity::Tools, true),
            activity(&AgentActivity::Idle, false),
        ];
        assert_eq!(said, [Some("Running tools".to_owned()), None, None]);
    }

    /// A server counts its tools, one in the singular, and a failed one says why.
    #[test]
    fn a_server_says_its_tools_or_why_it_failed() {
        let one = Server::of(&McpServerStatus::Connected { tools: 1 });
        let failed = Server::of(&McpServerStatus::Failed("no binary".into()));
        assert_eq!(
            (one.word.as_str(), one.health),
            ("Ready · 1 tool", Health::Good)
        );
        assert_eq!(
            (failed.health, failed.reason.as_deref()),
            (Health::Bad, Some("no binary"))
        );
    }
}
