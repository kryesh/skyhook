//! The machines and tethered clients an account manages, as the settings show them: which
//! is picked, with or without an address naming it; a machine's general settings as the rows of a
//! form, and what saving them changes; and what revoking or deleting one says it does.

use std::collections::HashSet;

use serde::Serialize;
use skyhook_base::enums::NamedEnum as _;
use skyhook_base::host::{Arch, Os, Platform};
use skyhook_display::{
    Client, ClientId, FilterCounts, HostId, Hosts, Machine, MachineId, PeerStatus, Visibility,
};

use crate::entries::{Owner, Shows, Tab};
use crate::listing::host::{Host, attached};
use crate::settings::{Choice, Control, Edit, Setting, State};

/// What the machines page shows beside its list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Pick {
    Host(HostId),
    /// How a new machine is connected.
    Connect,
}

impl Pick {
    /// The path under `settings/machines/` that names it.
    pub fn path(self) -> String {
        match self {
            Self::Host(HostId::Machine(machine)) => format!("m{}", machine.0),
            Self::Host(HostId::Client(client)) => format!("c{}", client.0),
            Self::Connect => "connect".to_owned(),
        }
    }

    pub fn href(self) -> String {
        format!("settings/machines/{}", self.path())
    }

    /// What the path under `settings/machines/` names, where it names anything.
    pub fn parse(path: &str) -> Option<Self> {
        if path == "connect" {
            return Some(Self::Connect);
        }
        let (kind, id) = path.split_at_checked(1)?;
        let id = id.parse().ok()?;
        match kind {
            "m" => Some(Self::Host(HostId::Machine(MachineId(id)))),
            "c" => Some(Self::Host(HostId::Client(ClientId(id)))),
            _ => None,
        }
    }
}

/// Every peer the account can see, in the display inventory's HostId order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Inventory {
    rows: Vec<HostLine>,
    server: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HostLine {
    pub host: Host,
    pub owner: Owner,
    pub status: PeerStatus,
}

impl HostLine {
    pub fn key_of(host: HostId) -> String {
        Pick::Host(host).path()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filter {
    shows: Shows,
    sought: String,
}

impl Filter {
    pub fn new(tab: Tab, search: &str) -> Self {
        Self {
            shows: Shows { only: None, tab },
            sought: search.trim().to_lowercase(),
        }
    }

    fn includes(&self, line: &HostLine) -> bool {
        self.shows.holds(&line.owner)
            && (self.sought.is_empty()
                || line.host.name.to_lowercase().contains(&self.sought)
                || line.owner.words().to_lowercase().contains(&self.sought))
    }
}

impl Inventory {
    pub fn of(hosts: &Hosts, account: &str, counts: Option<&FilterCounts>) -> Self {
        let sessions = |host| counts.map_or(0, |counts| counts.on(host));
        let machines = hosts.machines.iter().map(|machine| HostLine {
            host: Host::machine(machine, sessions(HostId::Machine(machine.id))),
            owner: Owner::of_machine(&machine.owner, account),
            status: machine.status,
        });
        let clients = hosts.clients.iter().map(|client| HostLine {
            host: Host::client(client, sessions(HostId::Client(client.id))),
            owner: Owner::of_account(&client.account, account),
            status: client.status,
        });
        Self {
            rows: machines.chain(clients).collect(),
            server: counts.map(|counts| counts.server),
        }
    }

    pub fn visible<'a>(&'a self, filter: &'a Filter) -> impl Iterator<Item = &'a HostLine> {
        self.rows.iter().filter(|line| filter.includes(line))
    }

    pub fn server(&self, filter: &Filter) -> Option<u32> {
        self.server
            .filter(|_| filter.shows.tab == Tab::All && filter.sought.is_empty())
    }

    /// The bare page starts with a visible peer. Filtering the list doesn't
    /// replace its editor; removing the peer lets another take its place.
    pub fn implicit(&self, previous: Option<Pick>, filter: &Filter) -> Option<Pick> {
        previous
            .filter(|&pick| self.selected(pick).is_some())
            .or_else(|| {
                self.visible(filter)
                    .next()
                    .map(|line| Pick::Host(line.host.id))
            })
    }

    pub fn selected(&self, pick: Pick) -> Option<&HostLine> {
        let Pick::Host(id) = pick else { return None };
        self.rows
            .binary_search_by_key(&id, |line| line.host.id)
            .ok()
            .map(|at| &self.rows[at])
    }

    pub fn needs_daemons(&self) -> bool {
        self.rows.iter().any(|line| line.host.outdated.is_some())
    }
}

/// The enrolment pane waits for a new machine of the chosen owner. A rename
/// or reconnection of an existing machine doesn't finish enrolment.
pub struct Waiting(HashSet<MachineId>);

impl Waiting {
    pub fn from_hosts(hosts: &Hosts) -> Self {
        Self(hosts.machines.iter().map(|machine| machine.id).collect())
    }

    pub fn enrolled(&self, hosts: &Hosts, account: &str, owner: &Owner) -> Option<MachineId> {
        hosts
            .machines
            .iter()
            .find(|machine| {
                !self.0.contains(&machine.id)
                    && machine.status == PeerStatus::Enrolled
                    && Owner::of_machine(&machine.owner, account) == *owner
            })
            .map(|machine| machine.id)
    }
}

/// Download choices in display order. An empty or
/// unavailable inventory leaves enrolment independent of downloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Downloads {
    platforms: Vec<Platform>,
    default: Platform,
}

impl Downloads {
    pub fn offered(daemons: Option<&[Platform]>) -> Option<Self> {
        let mut platforms = daemons?.to_vec();
        let common = Platform {
            os: Os::Linux,
            arch: Arch::X86_64,
        };
        let default = if platforms.contains(&common) {
            common
        } else {
            *platforms.first()?
        };
        platforms.sort_by_key(|platform| (platform.os.as_str(), platform.arch != Arch::X86_64));
        Some(Self { platforms, default })
    }

    pub fn platforms(&self) -> &[Platform] {
        &self.platforms
    }

    pub fn selection(&self, chosen: Option<Platform>) -> Platform {
        chosen
            .filter(|platform| self.platforms.contains(platform))
            .unwrap_or(self.default)
    }
}

/// What the account, an admin where `admin` says, may change of a machine of `owner`'s:
/// its own, and to an admin every one.
pub fn manages(owner: &Owner, admin: bool) -> bool {
    *owner == Owner::You || admin
}

/// On a system machine's page, don't offer to edit rows whose address in
/// the account layer belongs to a different machine, or is no longer granted.
pub fn shadowed(machine: &Machine, machines: &[Machine], me: &str) -> Vec<Owner> {
    if machine.owner != skyhook_display::MachineOwner::System {
        return Vec::new();
    }
    let mut excluded = Vec::new();
    for other in machines {
        if other.status == PeerStatus::Enrolled
            && other.name == machine.name
            && other.id != machine.id
        {
            excluded.push(Owner::of_machine(&other.owner, me));
        }
    }
    if !machine.uses && !excluded.contains(&Owner::You) {
        excluded.push(Owner::You);
    }
    excluded
}

/// What a machine of `owner`'s is called beside its name.
pub fn kind(owner: &Owner) -> String {
    match owner {
        Owner::You => "Your machine".to_owned(),
        Owner::Shared => "System machine".to_owned(),
        Owner::Account(account) => format!("{account}'s machine"),
    }
}

/// What a person changed of a machine's settings, each setting changed alone: its name,
/// the directory its calls as a target start in (none is its daemon user's home
/// directory), and whether it is offered as a target. A save sends these and nothing else,
/// so a setting changed elsewhere is not put back.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Changed {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<Visibility>,
}

const NAME: &str = "name";
const WORKSPACE: &str = "workspace";
const TARGET: &str = "target";

/// A machine's workspace as its field writes it: none as no text.
fn workspace_of(machine: &Machine) -> Option<String> {
    (machine.workspace.as_ref()).map(|at| at.as_str().to_owned())
}

fn row(key: &str, label: &str, control: Control) -> Setting {
    Setting {
        path: vec![key.to_owned()],
        label: label.to_owned(),
        state: State::Set,
        nullable: false,
        required: false,
        control,
    }
}

impl Changed {
    /// Make `edit` of the setting at `key`.
    pub fn edit(&mut self, key: &str, edit: Edit) {
        let text = |edit: Edit| match edit {
            Edit::Put(serde_json::Value::String(text)) | Edit::Rename(text) => text,
            Edit::Put(_) | Edit::Clear => String::new(),
        };
        match key {
            NAME => self.name = Some(text(edit)),
            WORKSPACE => {
                let typed = text(edit);
                let typed = typed.trim();
                self.workspace = Some((!typed.is_empty()).then(|| typed.to_owned()));
            }
            TARGET => {
                if let Edit::Put(serde_json::Value::String(chosen)) = edit
                    && let Some(target) = Visibility::parse(&chosen)
                {
                    self.target = Some(target);
                }
            }
            _ => {}
        }
    }

    /// What of it `machine` does not hold already: what a save of it sends.
    pub fn over(&self, machine: &Machine) -> Self {
        Self {
            name: self.name.clone().filter(|name| *name != machine.name),
            workspace: self
                .workspace
                .clone()
                .filter(|workspace| *workspace != workspace_of(machine)),
            target: self.target.filter(|target| *target != machine.target),
        }
    }

    /// `sent` was saved: each setting it sent and not changed again since is changed no
    /// more.
    pub fn saved(&mut self, sent: &Changed) {
        if sent.name.is_some() && self.name == sent.name {
            self.name = None;
        }
        if sent.workspace.is_some() && self.workspace == sent.workspace {
            self.workspace = None;
        }
        if sent.target.is_some() && self.target == sent.target {
            self.target = None;
        }
    }

    /// The rows of `machine`'s general settings, each as changed here, else as the machine
    /// holds it, edited where the account manages it, with whom it is granted to where an
    /// admin is told; its platform and when it connected, in words.
    pub fn rows(
        &self,
        machine: &Machine,
        manages: bool,
        platform: String,
        connected: String,
    ) -> Vec<Setting> {
        let mut rows = Vec::new();
        if manages {
            let text = |text, placeholder| Control::Text {
                text,
                placeholder,
                number: false,
                writing: skyhook_base::decode::Writing::Machine,
            };
            let name = self.name.as_ref().unwrap_or(&machine.name);
            rows.push(row(NAME, "Name", text(name.clone(), None)));
            let workspace = self
                .workspace
                .clone()
                .unwrap_or_else(|| workspace_of(machine))
                .unwrap_or_default();
            let state = if workspace.is_empty() {
                State::Left
            } else {
                State::Set
            };
            let directory = text(workspace, Some("Home directory".to_owned()));
            rows.push(Setting {
                state,
                ..row(WORKSPACE, "Starts in", directory)
            });
            let options = [
                (Visibility::Visible, "Visible"),
                (Visibility::Hidden, "Hidden"),
            ]
            .map(|(target, label)| Choice {
                name: target.as_str().to_owned(),
                label: label.to_owned(),
                short: None,
                group: None,
            });
            rows.push(row(
                TARGET,
                "Target",
                Control::Select {
                    value: Some(self.target.unwrap_or(machine.target).as_str().to_owned()),
                    options: options.to_vec(),
                    left: String::new(),
                },
            ));
            // Only an admin manages a system machine. An empty list still offers Add;
            // no list means the server did not grant access to this control.
            if machine.owner == skyhook_display::MachineOwner::System
                && let Some(grants) = &machine.grants
            {
                let items = (grants.iter()).map(|name| crate::settings::Item {
                    kind: None,
                    text: name.clone(),
                });
                rows.push(row(
                    "grants",
                    "Granted to",
                    Control::List {
                        items: items.collect(),
                        kinds: Vec::new(),
                        placeholder: Some("Account name".to_owned()),
                        mono: false,
                    },
                ));
            }
        }
        rows.push(row("key", "Key", Control::fixed(machine.key.clone())));
        rows.push(row("platform", "Platform", Control::fixed(platform)));
        rows.push(row(
            "connected",
            "Connected",
            Control::Fixed {
                text: connected,
                beneath: attached(machine.terminals.len()),
            },
        ));
        rows
    }
}

/// The rows of a tethered client's general settings: its name and key.
pub fn client_rows(client: &Client, terminals: Vec<(String, String)>) -> Vec<Setting> {
    // Each terminal connected now, by when it connected, beside the directory it serves.
    let terminals = match terminals.is_empty() {
        true => Control::fixed("Not connected".to_owned()),
        false => Control::Texts {
            keys: None,
            key: "Terminal".to_owned(),
            called: None,
            entries: terminals,
            ordered: false,
            writing: skyhook_base::decode::Writing::Machine,
        },
    };
    vec![
        row(NAME, "Name", Control::fixed(client.name.clone())),
        row("key", "Key", Control::fixed(client.key.clone())),
        row("terminals", "Terminals", terminals),
    ]
}

/// What a host's action is: Revoke while it is enrolled, Delete once it is revoked.
pub fn action(status: PeerStatus) -> &'static str {
    match status {
        PeerStatus::Enrolled => "Revoke",
        PeerStatus::Revoked => "Delete",
    }
}

/// What revoking a host says it does, naming `sessions`, the account's own there; deleting
/// one revoked says nothing more than it asks.
pub fn revoking(status: PeerStatus, sessions: &[String]) -> Option<String> {
    if status == PeerStatus::Revoked {
        return None;
    }
    let mut said = "Its running sessions stop for good and stay readable.".to_owned();
    if !sessions.is_empty() {
        said.push_str(&format!(" Yours: {}.", sessions.join(", ")));
    }
    Some(said)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listing::host::tests::{client, machine};
    use skyhook_display::{HostDelta, HostsPush, MachineOwner};

    #[test]
    fn filtering_preserves_the_selected_peer_until_it_leaves_the_inventory() {
        let system = machine(true, PeerStatus::Enrolled, false);
        let mine = Machine {
            id: MachineId(2),
            name: "office".to_owned(),
            owner: MachineOwner::Account("ann".parse().unwrap()),
            ..system.clone()
        };
        let shared = HostId::Machine(system.id);
        let personal = HostId::Machine(mine.id);
        let tethered = HostId::Client(ClientId(3));
        let mut hosts = Hosts {
            machines: vec![system, mine],
            clients: vec![client(3, "build-1", "bob")],
        };
        let rows = Inventory::of(&hosts, "ann", None);
        let all = Filter::new(Tab::All, "");
        let first = rows.implicit(None, &all);
        assert_eq!(first, Some(Pick::Host(shared)));
        for filter in [
            Filter::new(Tab::Mine, ""),
            Filter::new(Tab::All, " Office "),
        ] {
            assert_eq!(
                rows.visible(&filter)
                    .map(|line| line.host.id)
                    .collect::<Vec<_>>(),
                [personal]
            );
            assert_eq!(rows.implicit(None, &filter), Some(Pick::Host(personal)));
            assert_eq!(rows.implicit(first, &filter), first);
        }
        let none = Filter::new(Tab::All, "nomatch");
        assert_eq!(rows.implicit(None, &none), None);
        assert_eq!(rows.implicit(first, &none), first);
        assert_eq!(
            rows.selected(Pick::Host(tethered)).unwrap().host.id,
            tethered
        );
        assert!(rows.selected(Pick::Connect).is_none());
        hosts.apply(HostsPush::Changed(vec![HostDelta::Removed(shared)]));
        let remaining = Inventory::of(&hosts, "ann", None);
        assert!(remaining.selected(Pick::Host(shared)).is_none());
        assert_eq!(remaining.implicit(first, &none), None);
        assert_eq!(remaining.implicit(first, &all), Some(Pick::Host(personal)));
    }

    #[test]
    fn enrolment_waits_for_a_new_machine_of_the_chosen_owner() {
        let mut hosts = Hosts {
            machines: vec![machine(false, PeerStatus::Enrolled, false)],
            clients: vec![],
        };
        let waiting = Waiting::from_hosts(&hosts);
        hosts.machines[0].connected = Some(10);
        let mine = Machine {
            id: MachineId(2),
            owner: MachineOwner::Account("ann".parse().unwrap()),
            ..machine(true, PeerStatus::Enrolled, false)
        };
        hosts.machines.push(mine);
        assert_eq!(waiting.enrolled(&hosts, "ann", &Owner::Shared), None);
        assert_eq!(
            waiting.enrolled(&hosts, "ann", &Owner::You),
            Some(MachineId(2))
        );
    }

    #[test]
    fn downloads_offer_only_available_platforms() {
        assert_eq!(Downloads::offered(None), None);
        assert_eq!(Downloads::offered(Some(&[])), None);
        let linux = Platform::parse("linux-x86_64").unwrap();
        let windows = Platform::parse("windows-x86_64").unwrap();
        let downloads = Downloads::offered(Some(&[windows, linux])).unwrap();
        assert_eq!(downloads.selection(None), linux);
        assert_eq!(downloads.selection(Some(windows)), windows);
        let arm = Platform::parse("linux-aarch64").unwrap();
        let changed = Downloads::offered(Some(&[windows, arm])).unwrap();
        assert_eq!(changed.selection(Some(linux)), windows);
        assert_eq!(changed.platforms(), [arm, windows]);
    }

    #[test]
    fn a_system_machines_page_excludes_rows_of_same_named_account_machines() {
        let system = machine(true, PeerStatus::Enrolled, false);
        let mut mine = system.clone();
        mine.id = MachineId(2);
        mine.owner = skyhook_display::MachineOwner::Account("alice".parse().unwrap());
        mine.target = Visibility::Hidden;
        assert_eq!(
            shadowed(&system, std::slice::from_ref(&mine), "alice"),
            [Owner::You]
        );
        mine.status = PeerStatus::Revoked;
        assert!(shadowed(&system, &[mine], "alice").is_empty());
    }

    #[test]
    fn a_system_machines_grant_list_is_editable_only_by_an_admin() {
        let mut held = machine(true, PeerStatus::Enrolled, false);
        let accounts = |machine: &Machine, owner: Owner, admin| {
            let rows = Changed::default().rows(
                machine,
                manages(&owner, admin),
                String::new(),
                String::new(),
            );
            rows.into_iter().find_map(|row| match row.control {
                Control::List { items, .. } => {
                    Some(items.into_iter().map(|item| item.text).collect::<Vec<_>>())
                }
                _ => None,
            })
        };
        held.grants = Some(vec!["alice".to_owned(), "bob".to_owned()]);
        assert_eq!(
            accounts(&held, Owner::Shared, true).unwrap(),
            ["alice", "bob"]
        );
        assert_eq!(accounts(&held, Owner::Shared, false), None);
        held.grants = Some(Vec::new());
        assert_eq!(accounts(&held, Owner::Shared, true), Some(Vec::new()));
        held.owner = skyhook_display::MachineOwner::Account("alice".parse().unwrap());
        assert_eq!(accounts(&held, Owner::You, true), None);
    }

    /// A save sends what the person changed alone, an emptied workspace as none: a setting
    /// changed elsewhere meanwhile is not put back, one typed again during the save stays
    /// changed, and one changed back to what the machine holds is not sent.
    #[test]
    fn a_save_sends_what_was_changed() {
        let mut held = machine(true, PeerStatus::Enrolled, false);
        held.workspace = Some("/srv".into());
        let mut changed = Changed::default();
        assert_eq!(changed.over(&held), Changed::default());
        changed.edit(WORKSPACE, Edit::Clear);
        changed.edit(NAME, Edit::Rename("first".to_owned()));
        let mut elsewhere = held.clone();
        elsewhere.target = Visibility::Hidden;
        let sent = changed.over(&elsewhere);
        assert_eq!(
            sent,
            Changed {
                name: Some("first".to_owned()),
                workspace: Some(None),
                target: None,
            }
        );
        changed.edit(NAME, Edit::Rename("second".to_owned()));
        changed.edit(TARGET, Edit::Put("visible".into()));
        changed.saved(&sent);
        assert_eq!(
            changed,
            Changed {
                name: Some("second".to_owned()),
                target: Some(Visibility::Visible),
                ..Changed::default()
            }
        );
        changed.edit(NAME, Edit::Rename(held.name.clone()));
        assert_eq!(changed.over(&held), Changed::default());
    }

    /// Revoking a host says what it does and names the account's own sessions there;
    /// deleting one revoked asks nothing more.
    #[test]
    fn revoking_names_the_accounts_sessions() {
        let said = revoking(PeerStatus::Enrolled, &["Nightly import".to_owned()]);
        assert_eq!(
            said.as_deref(),
            Some("Its running sessions stop for good and stay readable. Yours: Nightly import.")
        );
        assert_eq!(
            revoking(PeerStatus::Revoked, &["Nightly import".to_owned()]),
            None
        );
    }

    /// A pick's path names it again.
    #[test]
    fn a_pick_is_its_path() {
        let picks = [
            Pick::Host(HostId::Machine(MachineId(3))),
            Pick::Host(HostId::Client(ClientId(4))),
            Pick::Connect,
        ];
        for pick in picks {
            assert_eq!(Pick::parse(&pick.path()), Some(pick));
        }
        assert_eq!(Pick::parse("x1"), None);
    }
}
