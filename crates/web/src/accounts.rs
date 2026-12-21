//! What the account settings say of accounts and sign-ins, and what they offer on each: the
//! words of an account's row, what an admin may do to it, what deleting it takes with it,
//! and when a sign-in began and was last used.

use std::collections::BTreeSet;

use crate::settings::Edit;
use skyhook_display::accounts::{Access, AccountName, AccountRecord, InvalidAccountName, Role};
use skyhook_display::{Hosts, MachineOwner};

/// A recreated account may reuse a name. Changes to the role, password or
/// provider's nickname, on the other hand, do not change whose drafts these are.
pub fn same_account(original: &AccountRecord, current: &AccountRecord) -> bool {
    original.name == current.name && original.created == current.created
}

/// An account list edits one grant at a time. Removing its last chip clears the field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Grant {
    Add(AccountName),
    Withdraw(AccountName),
}

impl Grant {
    pub fn change<'a>(
        accounts: impl IntoIterator<Item = &'a str>,
        edit: Edit,
    ) -> Result<Option<Self>, InvalidAccountName> {
        let items = match edit {
            Edit::Put(serde_json::Value::Array(items)) => items,
            Edit::Clear => Vec::new(),
            _ => return Ok(None),
        };
        let before: BTreeSet<_> = accounts.into_iter().collect();
        let after: BTreeSet<_> = items.iter().filter_map(serde_json::Value::as_str).collect();
        if let Some(added) = after.difference(&before).next() {
            return added.parse().map(Self::Add).map(Some);
        }
        before
            .difference(&after)
            .next()
            .map(|name| name.parse().map(Self::Withdraw))
            .transpose()
    }
}

/// Whether an account has a password: an OIDC account never does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Password {
    None,
    NotSet,
    Set,
}

impl Password {
    pub fn of(record: &AccountRecord) -> Self {
        match record.access {
            Access::Oidc => Self::None,
            Access::Local { password: false } => Self::NotSet,
            Access::Local { password: true } => Self::Set,
        }
    }

    pub fn words(self) -> &'static str {
        match self {
            Self::None => "",
            Self::NotSet => "Not set",
            Self::Set => "Set",
        }
    }
}

/// What an admin is offered on an account's row, as the server serves it: no account
/// deletes itself, the last admin is not made a user, and only a local account other than
/// its own is given a password, while the server takes passwords. The last admin an admin
/// sees is itself, so what spares it from deletion is that it is its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offers {
    pub role: bool,
    pub delete: bool,
    pub password: bool,
}

impl Offers {
    /// What `own`, the caller's account, is offered on `record`, one of `accounts`.
    pub fn of(
        accounts: &[AccountRecord],
        record: &AccountRecord,
        own: &str,
        passwords: bool,
    ) -> Self {
        let admins = accounts
            .iter()
            .filter(|held| held.role == Role::Admin)
            .count();
        let last_admin = record.role == Role::Admin && admins == 1;
        let yours = record.name == own;
        let local = matches!(record.access, Access::Local { .. });
        Self {
            role: !last_admin,
            delete: !yours,
            password: !yours && local && passwords,
        }
    }
}

/// What deleting the account `name` takes with it, as its confirmation lists it: its
/// sessions in words, never counted, since an admin reads none of another account's; its
/// clients, its own machines and the system machines granted to it, by name, as `hosts`,
/// an admin's, lists them.
pub fn goes(name: &str, hosts: &Hosts) -> Vec<String> {
    let clients: Vec<&str> = (hosts.clients.iter())
        .filter(|client| client.account.as_str() == name)
        .map(|client| client.name.as_str())
        .collect();
    let owned = |machine: &&skyhook_display::Machine| matches!(&machine.owner, MachineOwner::Account(owner) if owner.as_str() == name);
    let machines: Vec<&str> = (hosts.machines.iter())
        .filter(owned)
        .map(|machine| machine.name.as_str())
        .collect();
    let granted: Vec<&str> = (hosts.machines.iter())
        .filter(|machine| {
            (machine.grants.iter()).any(|grants| grants.iter().any(|grant| grant == name))
        })
        .map(|machine| machine.name.as_str())
        .collect();
    let mut goes = vec![
        "Stops and permanently deletes all its sessions".to_owned(),
        "Removes its sign-ins and its enrolment token".to_owned(),
    ];
    let named = |one: &str, many: &str, names: &[&str]| match names {
        [] => None,
        [name] => Some(format!("{one}, {name}")),
        names => Some(format!("{many}, {}", listed(names))),
    };
    goes.extend(named(
        "Revokes its tethered client",
        "Revokes its tethered clients",
        &clients,
    ));
    goes.extend(named(
        "Removes its own machine",
        "Removes its own machines",
        &machines,
    ));
    goes.extend(match granted.as_slice() {
        [] => None,
        [machine] => Some(format!("Withdraws its grant to {machine}")),
        machines => Some(format!("Withdraws its grants to {}", listed(machines))),
    });
    goes.push("Removes its configuration".to_owned());
    goes.push("Leaves the files its sessions wrote on machines".to_owned());
    goes
}

/// Names as a sentence lists them: `a`, `a and b`, `a, b and c`.
fn listed(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listing::host;
    use host::tests::client;
    use skyhook_display::{Machine, MachineId, PeerStatus};

    #[test]
    fn grants_diff_by_account_including_the_last_removal() {
        let list = |names: &[&str]| Edit::Put(serde_json::json!(names));
        let change = |names| Grant::change(["ann", "bob"], list(names));
        assert_eq!(change(&["bob", "ann"]), Ok(None));
        assert_eq!(
            change(&["ann", "bob", "carol"]),
            Ok(Some(Grant::Add("carol".parse().unwrap())))
        );
        assert_eq!(
            change(&["bob"]),
            Ok(Some(Grant::Withdraw("ann".parse().unwrap())))
        );
        assert_eq!(
            Grant::change(["bob"], Edit::Clear),
            Ok(Some(Grant::Withdraw("bob".parse().unwrap())))
        );
        assert_eq!(
            change(&["ann", "bob", "invalid name"]),
            Err(InvalidAccountName)
        );
    }

    fn record(name: &str, role: Role, access: Access) -> AccountRecord {
        AccountRecord {
            name: name.to_owned(),
            role,
            created: 0,
            nickname: None,
            access,
        }
    }

    #[test]
    fn reconnect_keeps_work_across_role_changes_but_not_account_replacement() {
        let original = record("alice", Role::Admin, Access::Oidc);
        let mut current = record("alice", Role::User, Access::Oidc);
        current.nickname = Some("A".into());
        assert!(same_account(&original, &current));
        current.name = "bob".into();
        assert!(!same_account(&original, &current));
        current.name = original.name.clone();
        current.created += 1;
        assert!(!same_account(&original, &current));
    }

    #[test]
    fn an_admin_is_offered_what_the_server_serves_on_each_account() {
        let local = Access::Local { password: false };
        let root = record("root", Role::Admin, local);
        let ann = record("ann", Role::User, Access::Oidc);
        let bob = record("bob", Role::User, local);
        let offers = |accounts: &[AccountRecord], at: usize, passwords| {
            Offers::of(accounts, &accounts[at], "root", passwords)
        };
        let accounts = [root.clone(), ann, bob];
        let only = |role, delete, password| Offers {
            role,
            delete,
            password,
        };
        assert_eq!(offers(&accounts, 0, true), only(false, false, false));
        assert_eq!(offers(&accounts, 1, true), only(true, true, false));
        assert_eq!(offers(&accounts, 2, true), only(true, true, true));
        assert_eq!(offers(&accounts, 2, false), only(true, true, false));
        let second = [root, record("cat", Role::Admin, local)];
        assert_eq!(offers(&second, 0, true), only(true, false, false));
        assert_eq!(offers(&second, 1, true), only(true, true, true));
    }

    fn machine(id: i64, name: &str, owner: MachineOwner, grants: Option<&[&str]>) -> Machine {
        Machine {
            id: MachineId(id),
            name: name.to_owned(),
            owner,
            grants: grants.map(|names| names.iter().map(|name| (*name).to_owned()).collect()),
            ..host::tests::machine(true, PeerStatus::Enrolled, false)
        }
    }

    #[test]
    fn deleting_an_account_names_its_hosts_and_grants_and_counts_no_session() {
        let bob = || MachineOwner::Account("bob".parse().unwrap());
        let hosts = Hosts {
            machines: vec![
                machine(1, "build-1", MachineOwner::System, Some(&["ann", "bob"])),
                machine(2, "bob-mini", bob(), None),
                machine(3, "lab-runner", MachineOwner::System, Some(&["bob"])),
                machine(
                    4,
                    "ann-box",
                    MachineOwner::Account("ann".parse().unwrap()),
                    None,
                ),
                machine(5, "bob-tower", bob(), None),
            ],
            clients: vec![client(1, "laptop", "bob"), client(2, "desk", "ann")],
        };
        assert_eq!(
            goes("bob", &hosts),
            [
                "Stops and permanently deletes all its sessions",
                "Removes its sign-ins and its enrolment token",
                "Revokes its tethered client, laptop",
                "Removes its own machines, bob-mini and bob-tower",
                "Withdraws its grants to build-1 and lab-runner",
                "Removes its configuration",
                "Leaves the files its sessions wrote on machines",
            ]
        );
        let alone = goes("cat", &hosts);
        assert_eq!(alone.len(), 4);
        assert!(alone.iter().all(|item| !item.contains(", ")));
    }
}
