//! The accounts a host keeps, as a front end is shown them: each one's record, and what a
//! subscription to those it may see is pushed after its first read.
use serde::{Deserialize, Serialize};
use skyhook_base::enums::NamedEnum;

skyhook_base::string_newtype! {
    /// An account's name, which its holder signs in with and which names the account
    /// wherever one is named: 1 to 254 lowercase ASCII letters, digits, `.`, `_`, `-`,
    /// `+` and `@`, the first a letter or a digit. An email address fits, as long as
    /// one may be, and such a name is one spelling in every case rule, one segment of a
    /// URL's path as it is, and one word of a log line.
    #[derive(PartialOrd, Ord)]
    pub struct AccountName(InvalidAccountName) = admissible;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "an account name is 1 to 254 lowercase letters, digits, `.`, `_`, `-`, `+` and `@`, the \
     first a letter or a digit"
)]
pub struct InvalidAccountName;

fn admissible(name: &str) -> Result<(), InvalidAccountName> {
    let plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let admitted = name.len() <= 254
        && name.bytes().next().is_some_and(plain)
        && name
            .bytes()
            .all(|byte| plain(byte) || b"._-+@".contains(&byte));
    admitted.then_some(()).ok_or(InvalidAccountName)
}

/// One account as its host keeps it. It carries nothing its holder signs in with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRecord {
    pub name: String,
    pub role: Role,
    /// When it was made (epoch milliseconds).
    pub created: i64,
    /// What its OIDC provider last called its holder, if it called them anything.
    pub nickname: Option<String>,
    #[serde(flatten)]
    pub access: Access,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Manages every account.
    Admin,
    User,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Access {
    /// Signed in to with its local password, once it has one.
    Local { password: bool },
    /// Signed in to through the OIDC identity it was made for, and never with a password.
    Oidc,
}

/// What a subscription to the accounts its connection may see is pushed, in the order the
/// changes were made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountsPush {
    Changed(AccountDelta),
    /// It holds these, as they are now, in place of every one it held: it fell behind what
    /// changed, or its own account's role changed which accounts it may see.
    Lagged(Vec<AccountRecord>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountDelta {
    /// The account is this now, the record of its name before it, if any, gone.
    Upsert(AccountRecord),
    /// The account of this name is gone.
    Removed(String),
}

/// Hold what `push` says in `accounts`, which are kept in the order of their names.
pub fn apply(accounts: &mut Vec<AccountRecord>, push: AccountsPush) {
    match push {
        AccountsPush::Changed(AccountDelta::Upsert(record)) => {
            match accounts.binary_search_by(|held| held.name.cmp(&record.name)) {
                Ok(at) => accounts[at] = record,
                Err(at) => accounts.insert(at, record),
            }
        }
        AccountsPush::Changed(AccountDelta::Removed(name)) => {
            accounts.retain(|held| held.name != name);
        }
        AccountsPush::Lagged(every) => *accounts = every,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &str, role: Role) -> AccountRecord {
        AccountRecord {
            name: name.to_owned(),
            role,
            created: 0,
            nickname: None,
            access: Access::Local { password: true },
        }
    }

    #[test]
    fn a_push_upserts_by_name_removes_and_replaces_what_lagged() {
        let mut held = vec![record("bob", Role::User)];
        let upsert = |record| AccountsPush::Changed(AccountDelta::Upsert(record));
        apply(&mut held, upsert(record("carol", Role::User)));
        apply(&mut held, upsert(record("alice", Role::User)));
        apply(&mut held, upsert(record("bob", Role::Admin)));
        let (alice, carol) = (record("alice", Role::User), record("carol", Role::User));
        let bob = record("bob", Role::Admin);
        assert_eq!(held, [alice.clone(), bob, carol.clone()]);
        let removed = AccountsPush::Changed(AccountDelta::Removed("bob".to_owned()));
        apply(&mut held, removed);
        assert_eq!(held, [alice, carol]);
        apply(
            &mut held,
            AccountsPush::Lagged(vec![record("dana", Role::User)]),
        );
        assert_eq!(held, [record("dana", Role::User)]);
    }
}
