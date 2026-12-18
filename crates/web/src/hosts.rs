//! The machines and tethered clients an account manages, as the settings show them: which
//! is picked, by the address that names it; a machine's general settings as the rows of a
//! form, and what saving them changes; and what revoking or deleting one says it does.

use serde::Serialize;
use skyhook_base::enums::NamedEnum as _;
use skyhook_display::{Client, ClientId, HostId, Machine, MachineId, PeerStatus, Visibility};

use crate::entries::Owner;
use crate::listing::host::Host;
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
    /// admin is told; its platform, when it connected and where its load is shown, in words.
    pub fn rows(
        &self,
        machine: &Machine,
        manages: bool,
        platform: String,
        connected: String,
        load: String,
    ) -> Vec<Setting> {
        let row = |key: &str, label: &str, control: Control| Setting {
            path: vec![key.to_owned()],
            label: label.to_owned(),
            state: State::Set,
            nullable: false,
            required: false,
            control,
        };
        let fixed = |key: &str, label: &str, words: String| row(key, label, Control::fixed(words));
        let mut rows = Vec::new();
        if manages {
            rows.push(row(
                NAME,
                "Name",
                Control::Text {
                    text: self.name.clone().unwrap_or_else(|| machine.name.clone()),
                    placeholder: None,
                    number: false,
                    writing: skyhook_base::decode::Writing::Machine,
                },
            ));
            let workspace = (self.workspace.clone())
                .unwrap_or_else(|| workspace_of(machine))
                .unwrap_or_default();
            rows.push(Setting {
                state: if workspace.is_empty() {
                    State::Left
                } else {
                    State::Set
                },
                ..row(
                    WORKSPACE,
                    "Starts in",
                    Control::Text {
                        text: workspace,
                        placeholder: Some("Home directory".to_owned()),
                        number: false,
                        writing: skyhook_base::decode::Writing::Machine,
                    },
                )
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
            if let Some(grants) = &machine.grants {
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
        rows.push(fixed("key", "Key", machine.key.clone()));
        rows.push(fixed("platform", "Platform", platform));
        rows.push(row(
            "connected",
            "Connected",
            Control::Fixed {
                text: connected,
                beneath: Host::machine(machine, 0).attached(),
            },
        ));
        rows.push(row(
            "load",
            "Load and workspaces",
            Control::Link {
                text: "Machines".to_owned(),
                href: load,
            },
        ));
        rows
    }
}

/// The rows of a tethered client's general settings: its name and key.
pub fn client_rows(client: &Client, terminals: Vec<(String, String)>) -> Vec<Setting> {
    let fixed = |key: &str, label: &str, words: String| Setting {
        path: vec![key.to_owned()],
        label: label.to_owned(),
        state: State::Set,
        nullable: false,
        required: false,
        control: Control::fixed(words),
    };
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
        fixed("name", "Name", client.name.clone()),
        fixed("key", "Key", client.key.clone()),
        Setting {
            control: terminals,
            ..fixed("terminals", "Terminals", String::new())
        },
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
    use crate::listing::host::tests::machine;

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
