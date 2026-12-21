//! The hosts a front end lists: the machines its account may use, or for an admin every
//! machine, and its account's command lines, or for an admin everyone's. A subscription
//! to them is answered with every row, then pushed each row that changes.
use crate::accounts::AccountName;
use crate::{ClientId, MachineId};
use serde::{Deserialize, Serialize};
use skyhook_base::enums::NamedEnum;
use skyhook_base::host::{HostTotals, Platform};
use skyhook_base::path::TargetPath;
use skyhook_config::shown::Shown;

/// A machine whose daemon connects out to the host, as a listing shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub id: MachineId,
    pub name: String,
    pub owner: MachineOwner,
    pub platform: Platform,
    /// Its public key, as its daemon prints it.
    pub key: String,
    pub status: PeerStatus,
    /// When it was enrolled, in milliseconds since the Unix epoch.
    pub enrolled: i64,
    pub out_of_date: Option<OutOfDate>,
    /// When the connection the host holds of it began, in milliseconds since the Unix
    /// epoch; none while it is offline. A new session is refused on one that is offline;
    /// a session already rooted on one waits for it.
    pub connected: Option<i64>,
    /// Where its calls as a target run; none is its daemon user's home directory.
    pub workspace: Option<TargetPath>,
    pub target: Visibility,
    /// Whether the front end's account may use it: its own, or granted it. Whether a new
    /// session can be rooted on it now is [`roots`](Self::roots).
    pub uses: bool,
    /// The names of the accounts it is granted to, the names alone: present only in an
    /// admin's rows of the system's machines.
    pub grants: Option<Vec<String>>,
    /// How loaded it is, as its daemon told last; none while it is offline or has told
    /// none yet.
    pub totals: Option<HostTotals>,
    /// Each command line attached through its key now, a terminal of its account's that
    /// serves nothing: its sessions are the machine's.
    pub terminals: Vec<Terminal>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineOwner {
    /// The host's own, which it lets accounts use.
    System,
    /// The named account's own.
    Account(AccountName),
}

/// A command line enrolled for an account, which acts as it, as a listing shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Client {
    pub id: ClientId,
    pub name: String,
    /// The name of the account it acts as.
    pub account: AccountName,
    pub platform: Platform,
    pub key: String,
    pub status: PeerStatus,
    pub enrolled: i64,
    pub out_of_date: Option<OutOfDate>,
    /// Each of its terminals connected now: it is online while it has any.
    pub terminals: Vec<Terminal>,
    /// How loaded the machine running its newest terminal is, as that terminal told last;
    /// none until that terminal has told any.
    pub totals: Option<HostTotals>,
}

/// A terminal running a command line, from when its display connection began until the
/// last of its connections ends; of a command line attached to a machine, until its one
/// connection ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Terminal {
    /// When its display connection began, in milliseconds since the Unix epoch.
    pub connected: i64,
    /// What it serves: none for a command line attached to a machine.
    pub serving: Option<Serving>,
}

/// What a terminal serves, as its display connection offered it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Serving {
    /// The directory it roots its sessions in, as it names it.
    pub root: String,
    /// The targets and MCP servers of the configuration file it was started with, and of
    /// its directory's file laid over it, each with its settings, no secret's value or
    /// source among them; to an admin of another account's terminal, each with none.
    pub file: Shown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum PeerStatus {
    Enrolled,
    /// Refused from now on, whatever enrolment token its key comes with.
    Revoked,
}

/// Whether a machine is a target of the sessions of the accounts that may use it. A hidden
/// one still roots sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Visible,
    Hidden,
}

/// The versions a peer stated when the host last refused it for them, beside the host's
/// own: set while it has no connection for that reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutOfDate {
    pub speaks: PeerVersion,
    pub server: PeerVersion,
}

/// The versions a peer's connections are admitted by: the link's, and the protocol's its
/// streams carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerVersion {
    pub link: u32,
    pub protocol: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostId {
    Machine(MachineId),
    Client(ClientId),
}

/// Machines before clients, each kind in the order of its ids.
impl Ord for HostId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let key = |host: &Self| match host {
            Self::Machine(id) => (0, id.0),
            Self::Client(id) => (1, id.0),
        };
        key(self).cmp(&key(other))
    }
}

impl PartialOrd for HostId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Machine {
    pub fn online(&self) -> bool {
        self.connected.is_some()
    }

    /// Whether a new session of the front end's account can be rooted on it now: one it
    /// uses, enrolled, connected and not out of date. Its host refuses any other.
    pub fn roots(&self) -> bool {
        let enrolled = self.status == PeerStatus::Enrolled;
        self.uses && enrolled && self.online() && self.out_of_date.is_none()
    }
}

impl Client {
    pub fn online(&self) -> bool {
        !self.terminals.is_empty()
    }
}

/// Every host a front end lists, each kind in the order of its ids.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hosts {
    pub machines: Vec<Machine>,
    pub clients: Vec<Client>,
}

/// One host's row as it changed among those a front end lists: as it is now, or no
/// longer listed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostDelta {
    Machine(Machine),
    Client(Client),
    Removed(HostId),
}

/// What a subscription to the hosts is sent after them, in order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostsPush {
    /// The rows that changed, in the order they did.
    Changed(Vec<HostDelta>),
    /// It fell behind what changed, or what its account may list changed as a whole:
    /// what it holds is these, as they are now.
    Lagged(Hosts),
}

impl Hosts {
    pub fn machine(&self, id: MachineId) -> Option<&Machine> {
        let at = self
            .machines
            .binary_search_by_key(&id.0, |machine| machine.id.0)
            .ok()?;
        Some(&self.machines[at])
    }

    pub fn client(&self, id: ClientId) -> Option<&Client> {
        let at = self
            .clients
            .binary_search_by_key(&id.0, |client| client.id.0)
            .ok()?;
        Some(&self.clients[at])
    }

    /// Hold what `push` says, each row in its place by its id.
    pub fn apply(&mut self, push: HostsPush) {
        match push {
            HostsPush::Changed(deltas) => {
                for delta in deltas {
                    match delta {
                        HostDelta::Machine(machine) => {
                            upsert(&mut self.machines, machine, |machine| machine.id.0);
                        }
                        HostDelta::Client(client) => {
                            upsert(&mut self.clients, client, |client| client.id.0);
                        }
                        HostDelta::Removed(HostId::Machine(id)) => {
                            self.machines.retain(|machine| machine.id != id);
                        }
                        HostDelta::Removed(HostId::Client(id)) => {
                            self.clients.retain(|client| client.id != id);
                        }
                    }
                }
            }
            HostsPush::Lagged(hosts) => *self = hosts,
        }
    }
}

fn upsert<T>(rows: &mut Vec<T>, row: T, id: impl Fn(&T) -> i64) {
    match rows.binary_search_by(|held| id(held).cmp(&id(&row))) {
        Ok(at) => rows[at] = row,
        Err(at) => rows.insert(at, row),
    }
}
