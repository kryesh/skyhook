//! The MCP servers a configuration file defines, as far as a root keeps them: each by its
//! name, as the file writes it. What a server is, and whether it holds, is for the host
//! that connects it to decode.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The `mcp` of a configuration file: each server by its name, as the file writes it,
/// which is what crosses to a peer.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct FileMcp(BTreeMap<String, serde_json::Value>);

impl FileMcp {
    pub fn iter(&self) -> impl Iterator<Item = (&str, &serde_json::Value)> {
        self.0.iter().map(|(name, server)| (name.as_str(), server))
    }
}

impl FromIterator<(String, serde_json::Value)> for FileMcp {
    fn from_iter<I: IntoIterator<Item = (String, serde_json::Value)>>(servers: I) -> Self {
        Self(servers.into_iter().collect())
    }
}

impl IntoIterator for FileMcp {
    type Item = (String, serde_json::Value);
    type IntoIter = std::collections::btree_map::IntoIter<String, serde_json::Value>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}
