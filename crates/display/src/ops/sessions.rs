//! What a front end asks of the sessions a launch keeps.
use crate::identity::{HostName, SessionId};
use crate::session::SessionSummary;
use crate::{MachineId, PlaceKind};
use serde::{Deserialize, Serialize};
use skyhook_base::files::Beginning;
use skyhook_base::path::TargetPath;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRow {
    pub id: SessionId,
    pub product: HostName,
    pub site: Site,
    pub summary: SessionSummary,
    pub held: Held,
}

/// Where a saved session's root works, as a person knows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Site {
    /// The own place of the process the front end opens its sessions in.
    Own,
    Scratch,
    /// In `workspace` on `machine`, named while the account may use it.
    Machine {
        machine: MachineId,
        name: Option<String>,
        workspace: TargetPath,
    },
    /// In the own place of a command line, in the directory its terminal served.
    Client {
        client: ClientId,
        name: String,
        workspace: String,
    },
    /// On a machine or a command line that was deleted: it is read, and never runs again.
    Deleted(Uprooted),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Uprooted {
    Machine,
    Client,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClientId(pub i64);

/// Who held a saved session open when the list was read: only a hint, as opening
/// decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Held {
    Free,
    /// Open in this process: opening it joins it, or waits for it to close.
    Here,
    Elsewhere,
    /// Its lock could not be read.
    Unknown,
}

impl Site {
    /// The host its root works on, while there is one.
    pub fn host(&self) -> Option<crate::HostId> {
        self.workspace().map(|(host, _)| host)
    }

    /// The exact host and directory of this site, when rooted on a host.
    pub fn workspace(&self) -> Option<(crate::HostId, &str)> {
        match self {
            Self::Machine {
                machine, workspace, ..
            } => Some((crate::HostId::Machine(*machine), workspace.as_str())),
            Self::Client {
                client, workspace, ..
            } => Some((crate::HostId::Client(*client), workspace)),
            Self::Own | Self::Scratch | Self::Deleted(_) => None,
        }
    }

    /// Whether the host it worked on was deleted.
    pub fn uprooted(&self) -> bool {
        matches!(self, Self::Deleted(_))
    }

    /// The kind of place its root works in, or worked in before it was deleted.
    pub fn kind(&self) -> PlaceKind {
        match self {
            Self::Own | Self::Client { .. } | Self::Deleted(Uprooted::Client) => PlaceKind::Own,
            Self::Scratch => PlaceKind::Scratch,
            Self::Machine { .. } | Self::Deleted(Uprooted::Machine) => PlaceKind::Machine,
        }
    }
}

/// Where a session runs, as a list names it: a host's name, and the directory there
/// where it has one. What a list sorted by place sorts by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shelter {
    pub name: String,
    pub path: Option<String>,
}

impl Shelter {
    pub fn of(site: &Site) -> Self {
        let (name, path) = match site {
            Site::Machine {
                name, workspace, ..
            } => (
                name.clone()
                    .unwrap_or_else(|| "A machine no longer offered".to_owned()),
                Some(workspace.as_str().to_owned()),
            ),
            Site::Client {
                name, workspace, ..
            } => (format!("{name} terminal"), Some(workspace.clone())),
            Site::Deleted(Uprooted::Machine) => ("Deleted machine".to_owned(), None),
            Site::Deleted(Uprooted::Client) => ("Deleted tethered client".to_owned(), None),
            Site::Own | Site::Scratch => ("On the server".to_owned(), None),
        };
        Self { name, path }
    }
}

/// The accounting of one saved session, read without opening it.
#[derive(Serialize, Deserialize)]
pub struct Stats {
    pub session: SessionId,
}

/// The totals of every saved session, read without opening any: one whose journal
/// cannot be read is left out, as the list leaves it out.
#[derive(Serialize, Deserialize)]
pub struct StatsList;

/// The directories in `dir` on `machine` that `beginning` matches, by name, for a new
/// session of `product` there to be rooted in: asked of a machine the front end may root
/// one on, as its launch there would be, and listed there as the user its daemon runs as,
/// `dir` resolving as a workspace does. A link to a directory is one. A directory that
/// cannot be listed lists none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Directories {
    pub product: HostName,
    pub machine: MachineId,
    pub dir: TargetPath,
    pub beginning: Beginning,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row names its host and the directory there, or says where it ran.
    #[test]
    fn a_row_names_where_it_runs() {
        let machine = |name: Option<&str>| Site::Machine {
            machine: MachineId(1),
            name: name.map(str::to_owned),
            workspace: TargetPath::new("~/infra"),
        };
        let client = Site::Client {
            client: ClientId(2),
            name: "kestrel".to_owned(),
            workspace: "~/src/ledger-api".to_owned(),
        };
        let places = [
            (machine(Some("build-1")), ("build-1", Some("~/infra"))),
            (
                machine(None),
                ("A machine no longer offered", Some("~/infra")),
            ),
            (client, ("kestrel terminal", Some("~/src/ledger-api"))),
            (
                Site::Deleted(Uprooted::Client),
                ("Deleted tethered client", None),
            ),
            (Site::Scratch, ("On the server", None)),
        ];
        for (site, (name, path)) in places {
            let shelter = Shelter::of(&site);
            assert_eq!(
                (shelter.name.as_str(), shelter.path.as_deref()),
                (name, path)
            );
        }
    }
}
