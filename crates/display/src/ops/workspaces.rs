//! Saved directories belong to an account, not to its sessions or its host grants.

use serde::{Deserialize, Serialize};

use crate::HostId;

/// A personal workspace. Sessions can also name a workspace the account never saved.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SavedWorkspace {
    pub host: HostId,
    pub path: String,
    pub title: Option<String>,
}

impl SavedWorkspace {
    pub fn label(&self) -> String {
        self.title
            .clone()
            .unwrap_or_else(|| Self::directory(&self.path).to_owned())
    }

    /// A path on the host, not necessarily on the browser's own platform.
    pub fn directory(path: &str) -> &str {
        path.rsplit(['/', '\\'])
            .find(|part| !part.is_empty())
            .unwrap_or(path)
    }
}

/// Resolve and save a directory, or change the title of an already known one.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveWorkspace {
    pub host: HostId,
    pub path: String,
    /// Omit to preserve a title at the resolved path, send null to clear it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    pub title: Option<Option<String>>,
}

/// Forget an exact saved path without changing the host or its sessions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgetWorkspace {
    pub host: HostId,
    pub path: String,
}

/// Changes to one account's saved directories, in commit order. Losing access to
/// a machine does not delete it or any of its saved directories.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspacePush {
    Saved(SavedWorkspace),
    Forgotten(ForgetWorkspace),
    Deleted(HostId),
    Lagged(Vec<SavedWorkspace>),
}

impl SavedWorkspace {
    /// Keep the snapshot's order by peer number (shared by machines and clients), then path.
    pub fn apply(rows: &mut Vec<Self>, push: WorkspacePush) {
        fn key(host: HostId, path: &str) -> (i64, HostId, &str) {
            let id = match host {
                HostId::Machine(machine) => machine.0,
                HostId::Client(client) => client.0,
            };
            (id, host, path)
        }
        let find = |host, path: &str| {
            let sought = key(host, path);
            rows.binary_search_by(|row| key(row.host, &row.path).cmp(&sought))
        };
        match push {
            WorkspacePush::Saved(row) => match find(row.host, &row.path) {
                Ok(at) => rows[at] = row,
                Err(at) => rows.insert(at, row),
            },
            WorkspacePush::Forgotten(location) => {
                if let Ok(at) = find(location.host, &location.path) {
                    rows.remove(at);
                }
            }
            WorkspacePush::Deleted(host) => rows.retain(|row| row.host != host),
            WorkspacePush::Lagged(all) => *rows = all,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClientId, MachineId};

    #[test]
    fn a_workspace_uses_its_directory_until_given_a_title() {
        let mut workspace = SavedWorkspace {
            host: HostId::Machine(MachineId(1)),
            path: "/src/platform/".into(),
            title: None,
        };
        assert_eq!(workspace.label(), "platform");
        workspace.path = r"D:\src\task".into();
        assert_eq!(workspace.label(), "task");
        workspace.path = "/".into();
        assert_eq!(workspace.label(), "/");
        workspace.title = Some("System".into());
        assert_eq!(workspace.label(), "System");
    }

    #[test]
    fn changes_keep_peer_and_path_order_and_replace_only_the_named_rows() {
        let client = HostId::Client(ClientId(1));
        let machine = HostId::Machine(MachineId(2));
        let saved = |host, path: &str| SavedWorkspace {
            host,
            path: path.into(),
            title: None,
        };
        let mut rows = vec![saved(machine, "/project")];
        let terminal = saved(client, "/project");
        let other = saved(machine, "/other");
        let mut project = rows[0].clone();
        project.title = Some("Work".into());
        for row in [&terminal, &other, &project] {
            SavedWorkspace::apply(&mut rows, WorkspacePush::Saved(row.clone()));
        }
        assert_eq!(rows, [terminal.clone(), other, project.clone()]);
        let location = ForgetWorkspace {
            host: machine,
            path: "/other".into(),
        };
        SavedWorkspace::apply(&mut rows, WorkspacePush::Forgotten(location));
        assert_eq!(rows, [terminal.clone(), project.clone()]);
        SavedWorkspace::apply(&mut rows, WorkspacePush::Deleted(machine));
        assert_eq!(rows, [terminal]);
        SavedWorkspace::apply(&mut rows, WorkspacePush::Lagged(vec![project.clone()]));
        assert_eq!(rows, [project]);
    }
}
