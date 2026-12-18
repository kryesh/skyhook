//! A configuration file's targets and MCP servers as a person is shown them, which builds
//! for a browser.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::target::TargetName;

/// A configuration file's targets and MCP servers, each by its name: its settings as the
/// file writes them, but every secret as where it comes from alone, written in the file or
/// read from a source of a kind, never its value, a variable's name, a path or a command.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Shown {
    pub targets: BTreeMap<TargetName, serde_json::Value>,
    pub mcp: BTreeMap<String, serde_json::Value>,
}
