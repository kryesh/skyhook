//! A host's row as its lists show it: its name and state, its load while it is online, the
//! daemon it needs while it is out of date, whether a session can start on it, and how
//! many of the account's sessions it holds.
use skyhook_base::host::Platform;

use std::collections::BTreeMap;

use super::{Away, load::Load};
use crate::workbench::counted;
use skyhook_display::{Client, Closure, HostId, Hosts, Machine, OutOfDate, PeerStatus, Refusal};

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
    /// How many of the account's sessions it holds.
    pub sessions: u32,
    /// How many command lines are attached through its key now: a machine's alone.
    pub attached: usize,
}

impl Host {
    /// The host of a session, without a session count.
    pub fn of(hosts: &Hosts, id: HostId) -> Option<Self> {
        match id {
            HostId::Machine(id) => Some(Self::machine(hosts.machine(id)?, 0)),
            HostId::Client(id) => Some(Self::client(hosts.client(id)?, 0)),
        }
    }

    /// A tethered client's name may also be a valid machine name. Only a
    /// machine waits for its daemon; a tethered session loses its terminal.
    pub fn unreached(&self) -> Option<String> {
        if self.state == HostState::Online {
            return None;
        }
        Some(match self.id {
            HostId::Client(_) => Closure::Left.to_string(),
            HostId::Machine(_) => match self.name.parse() {
                Ok(name) => Refusal::Offline(name).to_string(),
                Err(_) => Closure::MachineStopped.to_string(),
            },
        })
    }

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
            sessions,
            attached: 0,
        }
    }

    /// An out-of-date daemon is downloadable only for the exact platform
    /// the server carries. A tethered client is not a daemon.
    pub fn download(&self, daemons: &[Platform]) -> Option<Platform> {
        self.outdated.filter(|platform| daemons.contains(platform))
    }

    pub fn attached(&self) -> Option<String> {
        attached(self.attached)
    }
}

/// What the machine row and its settings say about attached command lines.
pub(crate) fn attached(count: usize) -> Option<String> {
    (count > 0).then(|| {
        counted(
            count as u64,
            "command line attached",
            "command lines attached",
        )
    })
}

/// How many sessions a place holds, in words.
pub fn held(sessions: u32) -> String {
    counted(sessions.into(), "session", "sessions")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use skyhook_base::host::{Cpu, HostTotals, Memory, Permille};
    use skyhook_display::{ClientId, MachineId, MachineOwner, PeerVersion, Visibility};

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

    pub(crate) fn client(id: i64, name: &str, account: &str) -> Client {
        Client {
            id: ClientId(id),
            name: name.to_owned(),
            account: account.parse().unwrap(),
            platform: Platform::parse("linux-x86_64").unwrap(),
            key: String::new(),
            status: PeerStatus::Enrolled,
            enrolled: 0,
            out_of_date: None,
            terminals: Vec::new(),
            totals: None,
        }
    }

    /// Out of date before anything else, with the daemon it needs; revoked is offline
    /// whatever its connection; only a host online shows its load.
    /// A machine says how many command lines are attached through its key, while any is,
    /// and every host how many sessions it holds.
    #[test]
    fn a_host_shows_its_state_and_its_load_only_while_online() {
        let shown = |machine: Machine| {
            let host = Host::machine(&machine, 3);
            let hosts = Hosts {
                machines: vec![machine],
                clients: Vec::new(),
            };
            (
                host.state,
                host.load.is_some(),
                away(&hosts).get(&host.id).copied(),
            )
        };
        let enrolled = PeerStatus::Enrolled;
        assert_eq!(
            shown(machine(true, enrolled, false)),
            (HostState::Online, true, None)
        );
        assert_eq!(
            shown(machine(false, enrolled, false)),
            (HostState::Offline, false, Some(Away::Offline))
        );
        assert_eq!(
            shown(machine(true, PeerStatus::Revoked, false)),
            (HostState::Offline, false, Some(Away::Revoked))
        );
        assert_eq!(
            shown(machine(true, enrolled, true)),
            (HostState::Outdated, false, Some(Away::Offline))
        );
        assert_eq!(
            shown(machine(false, PeerStatus::Revoked, true)),
            (HostState::Outdated, false, Some(Away::Revoked))
        );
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
        assert_eq!(
            [held(1), held(0), held(5)],
            ["1 session", "0 sessions", "5 sessions"]
        );
    }

    #[test]
    fn an_offline_tethered_client_is_not_a_same_named_machine() {
        let hosts = Hosts {
            machines: vec![machine(false, PeerStatus::Enrolled, false)],
            clients: vec![client(2, "build-1", "ann")],
        };
        let reason = |id| Host::of(&hosts, id)?.unreached();
        assert_eq!(
            away(&hosts).get(&HostId::Client(ClientId(2))),
            Some(&Away::Offline)
        );
        assert_eq!(
            reason(HostId::Client(ClientId(2))),
            Some(Closure::Left.to_string())
        );
        assert_eq!(
            reason(HostId::Machine(MachineId(1))),
            Some(Refusal::Offline("build-1".parse().unwrap()).to_string())
        );
    }
}
