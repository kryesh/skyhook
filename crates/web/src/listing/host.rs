//! A host's row as its lists show it: its name and state, its load while it is online, the
//! daemon it needs while it is out of date, whether a session can start on it, and how
//! many of the account's sessions it holds.
use skyhook_base::host::Platform;

use std::collections::BTreeMap;

use super::{Away, load::Load};
use skyhook_display::{Client, HostId, Hosts, Machine, OutOfDate, PeerStatus};

/// Where a host stands, as its mark draws it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostState {
    Online,
    Offline,
    /// It speaks another version than the server's, so it is not connected.
    Outdated,
}

impl HostState {
    /// A host out of date is that before anything else; one revoked is offline whatever
    /// its connection.
    fn of(online: bool, status: PeerStatus, out_of_date: Option<OutOfDate>) -> Self {
        match (out_of_date, online && status == PeerStatus::Enrolled) {
            (Some(_), _) => Self::Outdated,
            (None, true) => Self::Online,
            (None, false) => Self::Offline,
        }
    }
}

/// Each host `hosts` lists that cannot run its sessions now, and why: one revoked, else
/// one not online, out of date among them.
pub fn away(hosts: &Hosts) -> BTreeMap<HostId, Away> {
    let away = |id, online, status, out_of_date| {
        let away = match (status, HostState::of(online, status, out_of_date)) {
            (PeerStatus::Revoked, _) => Away::Revoked,
            (_, HostState::Online) => return None,
            _ => Away::Offline,
        };
        Some((id, away))
    };
    let machines = (hosts.machines.iter()).filter_map(|machine| {
        let id = HostId::Machine(machine.id);
        away(id, machine.online(), machine.status, machine.out_of_date)
    });
    let clients = (hosts.clients.iter()).filter_map(|client| {
        let id = HostId::Client(client.id);
        away(id, client.online(), client.status, client.out_of_date)
    });
    machines.chain(clients).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Host {
    pub id: HostId,
    pub name: String,
    pub state: HostState,
    /// Its load as last told, while it is online.
    pub load: Option<Load>,
    /// The platform whose daemon it needs, while it is out of date.
    pub outdated: Option<Platform>,
    /// Whether a new session can be rooted on it now.
    pub starts: bool,
    /// How many of the account's sessions it holds.
    pub sessions: u32,
    /// How many command lines are attached through its key now: a machine's alone.
    pub attached: usize,
}

impl Host {
    pub fn machine(machine: &Machine, sessions: u32) -> Self {
        let state = HostState::of(machine.online(), machine.status, machine.out_of_date);
        Self {
            id: HostId::Machine(machine.id),
            name: machine.name.clone(),
            state,
            load: (machine.totals.as_ref())
                .filter(|_| state == HostState::Online)
                .map(Load::of),
            outdated: machine.out_of_date.map(|_| machine.platform),
            starts: machine.roots(),
            sessions,
            attached: machine.terminals.len(),
        }
    }

    pub fn client(client: &Client, sessions: u32) -> Self {
        let state = HostState::of(client.online(), client.status, client.out_of_date);
        Self {
            id: HostId::Client(client.id),
            name: client.name.clone(),
            state,
            load: (client.totals.as_ref())
                .filter(|_| state == HostState::Online)
                .map(Load::of),
            outdated: None,
            starts: false,
            sessions,
            attached: 0,
        }
    }

    /// An out-of-date daemon is downloadable only for the exact platform
    /// the server carries. A tethered client is not a daemon.
    pub fn download(&self, daemons: &[Platform]) -> Option<Platform> {
        self.outdated.filter(|platform| daemons.contains(platform))
    }

    /// How many of the account's sessions it holds, in words.
    pub fn held(&self) -> String {
        held(self.sessions)
    }

    /// What its row says of the command lines attached through its key, while any is.
    pub fn attached(&self) -> Option<String> {
        match self.attached {
            0 => None,
            1 => Some("1 command line attached".to_owned()),
            many => Some(format!("{many} command lines attached")),
        }
    }
}

/// How many sessions a place holds, in words.
pub fn held(sessions: u32) -> String {
    match sessions {
        1 => "1 session".to_owned(),
        many => format!("{many} sessions"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use skyhook_base::host::{Cpu, HostTotals, Memory, Permille};
    use skyhook_display::{MachineId, MachineOwner, PeerVersion, Visibility};

    pub(crate) fn machine(connected: bool, status: PeerStatus, out_of_date: bool) -> Machine {
        let version = PeerVersion {
            link: 1,
            protocol: 1,
        };
        Machine {
            id: MachineId(1),
            name: "build-1".to_owned(),
            owner: MachineOwner::System,
            platform: Platform::parse("linux-aarch64").unwrap(),
            key: String::new(),
            status,
            enrolled: 0,
            out_of_date: out_of_date.then_some(OutOfDate {
                speaks: version,
                server: version,
            }),
            connected: connected.then_some(5),
            workspace: None,
            target: Visibility::Visible,
            uses: true,
            grants: None,
            totals: Some(HostTotals {
                cpu: Cpu {
                    share: Permille::try_from(500).unwrap(),
                    cores: 1,
                    load: None,
                },
                memory: Memory {
                    used: 1,
                    total: 2,
                    swap: None,
                },
                storage: None,
            }),
            terminals: Vec::new(),
        }
    }

    /// Out of date before anything else, with the daemon it needs; revoked is offline
    /// whatever its connection; only a host online shows its load and starts a session.
    /// A machine says how many command lines are attached through its key, while any is,
    /// and every host how many sessions it holds.
    #[test]
    fn a_host_shows_its_state_and_its_load_only_while_online() {
        let shown = |machine: &Machine| {
            let host = Host::machine(machine, 3);
            let platform = host.outdated.map(|platform| platform.to_string());
            (host.state, host.load.is_some(), host.starts, platform)
        };
        let enrolled = PeerStatus::Enrolled;
        assert_eq!(
            shown(&machine(true, enrolled, false)),
            (HostState::Online, true, true, None)
        );
        assert_eq!(
            shown(&machine(false, enrolled, false)),
            (HostState::Offline, false, false, None)
        );
        assert_eq!(
            shown(&machine(true, PeerStatus::Revoked, false)),
            (HostState::Offline, false, false, None)
        );
        let outdated = (
            HostState::Outdated,
            false,
            false,
            Some("linux-aarch64".to_owned()),
        );
        assert_eq!(shown(&machine(false, enrolled, true)), outdated);
        assert_eq!(shown(&machine(true, enrolled, true)), outdated);
        let host = Host::machine(&machine(false, enrolled, true), 3);
        let x86 = Platform::parse("linux-x86_64").unwrap();
        let arm = Platform::parse("linux-aarch64").unwrap();
        assert_eq!(host.download(&[x86]), None);
        assert_eq!(host.download(&[x86, arm]), Some(arm));
        let attached = |count: usize| {
            let terminal = skyhook_display::Terminal {
                connected: 5,
                serving: None,
            };
            let machine = Machine {
                terminals: vec![terminal; count],
                ..machine(true, enrolled, false)
            };
            Host::machine(&machine, 0).attached()
        };
        assert_eq!(attached(0), None);
        assert_eq!(attached(1).as_deref(), Some("1 command line attached"));
        assert_eq!(attached(2).as_deref(), Some("2 command lines attached"));
        let held = |sessions| Host::machine(&machine(true, enrolled, false), sessions).held();
        assert_eq!(
            [held(1), held(0), held(5)],
            ["1 session", "0 sessions", "5 sessions"]
        );
    }

    /// A host revoked cannot run its sessions for that, whatever its connection; one
    /// enrolled, for being offline or out of date; one online can.
    #[test]
    fn a_host_is_away_revoked_or_offline() {
        let numbered = |id, machine: Machine| Machine {
            id: MachineId(id),
            ..machine
        };
        let enrolled = PeerStatus::Enrolled;
        let hosts = Hosts {
            machines: vec![
                numbered(1, machine(true, enrolled, false)),
                numbered(2, machine(false, enrolled, false)),
                numbered(3, machine(true, PeerStatus::Revoked, false)),
                numbered(4, machine(true, enrolled, true)),
            ],
            clients: Vec::new(),
        };
        let at = |id| HostId::Machine(MachineId(id));
        assert_eq!(
            away(&hosts),
            BTreeMap::from([
                (at(2), Away::Offline),
                (at(3), Away::Revoked),
                (at(4), Away::Offline),
            ])
        );
    }
}
