//! Accounts: who may use the server, each by a name, as an admin or as a user, and what
//! an admin and an account's own holder may change about them.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use libsql::Row;
use serde::Serialize;
use skyhook::db::{Db, DbResult, corrupt, enum_column, params};
use skyhook_base::{
    enums::{Kinds, NamedEnum},
    label,
};

use crate::{
    Error,
    layer::Layer,
    link::{self, Online, PeerId},
    settings::FirstAdmin,
    store::{Database, time},
};

mod oidc;
mod password;
mod sign_in;

pub(crate) use oidc::{Claimed, Identity};
pub use password::{EmptyPassword, HashError, InvalidPasswordHash, Password, PasswordHash};
use password::{Hasher, Proven};
pub use sign_in::Denied;
pub(crate) use sign_in::{Asker, Caller, Leave, SignIn, SignInId};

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

impl AccountName {
    pub(crate) fn stored(name: String) -> DbResult<Self> {
        (name.parse()).map_err(|_| corrupt(format!("{name:?} is no account name")))
    }

    /// The name that `text`, which someone else chose, makes once its ASCII letters are
    /// lowercased, if it makes one. Nothing else is folded, so no other character can
    /// become one a name holds.
    pub(crate) fn claimed(text: &str) -> Option<Self> {
        text.to_ascii_lowercase().try_into().ok()
    }
}

skyhook_base::string_newtype! {
    /// What an account's holder is called, as display text: a [label](skyhook_base::label).
    pub(crate) struct Nickname(InvalidNickname) = |text| {
        label::is_label(text, label::CHARACTERS).then_some(()).ok_or(InvalidNickname)
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a nickname is 1 to 64 printable characters, with no space at either end")]
pub(crate) struct InvalidNickname;

impl Nickname {
    pub(crate) fn reported(text: &str) -> Option<Self> {
        label::nearest(text).map(Self)
    }

    fn stored(text: String) -> DbResult<Self> {
        (text.try_into()).map_err(|_| corrupt("a stored nickname is no label"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Manages every account.
    Admin,
    User,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Access {
    /// Signed in to with its local password, once it has one.
    Local { password: bool },
    /// Signed in to through the OIDC identity it was made for, and never with a password.
    Oidc,
}

/// What a new account is made with, of the kind it is for good.
#[derive(Kinds)]
#[kinds(name = Kind)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Made {
    Local(Option<Box<PasswordHash>>),
    Oidc(Identity),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AccountId(pub(crate) i64);

impl AccountId {
    /// The account whose rows are `layer` as this account has it: none for the system's.
    /// Every statement that reads or writes a layer's rows is scoped by it.
    pub(crate) fn owning(self, layer: Layer) -> Option<AccountId> {
        match layer {
            Layer::System => None,
            Layer::User => Some(self),
        }
    }
}

impl skyhook::db::Sql for AccountId {
    fn sql(self) -> libsql::Value {
        self.0.sql()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Account {
    #[serde(skip)]
    pub(crate) id: AccountId,
    pub(crate) name: AccountName,
    pub(crate) role: Role,
    pub(crate) created: DateTime<Utc>,
    /// What its OIDC provider last called its holder, if it called them anything.
    pub(crate) nickname: Option<Nickname>,
    #[serde(flatten)]
    pub(crate) access: Access,
}

/// The columns [`Account::read`] reads, of an `account a`.
macro_rules! account_columns {
    () => {
        "a.id, a.name, a.role, a.created, a.nickname, a.kind, \
         EXISTS (SELECT 1 FROM password p WHERE p.account = a.id)"
    };
}
use account_columns;

impl Account {
    fn read(row: &Row, first: i32) -> DbResult<Self> {
        let access = match enum_column(row, first + 5)? {
            Kind::Local => Access::Local {
                password: row.get::<i64>(first + 6)? != 0,
            },
            Kind::Oidc => Access::Oidc,
        };
        let nickname = row.get::<Option<String>>(first + 4)?;
        Ok(Self {
            id: AccountId(row.get(first)?),
            name: AccountName::stored(row.get(first + 1)?)?,
            role: enum_column(row, first + 2)?,
            created: time(row.get(first + 3)?)?,
            nickname: nickname.map(Nickname::stored).transpose()?,
            access,
        })
    }

    /// Refuse to give this account a password unless it is a local one.
    fn local(&self) -> Result<(), Error> {
        match self.access {
            Access::Local { .. } => Ok(()),
            Access::Oidc => Err(Error::OidcAccount(self.name.clone())),
        }
    }

    pub(crate) fn find(db: &Db, name: &AccountName) -> DbResult<Option<Self>> {
        let sql = concat!(
            "SELECT ",
            account_columns!(),
            " FROM account a WHERE a.name = ?1"
        );
        db.query_row(sql, params![name.as_str()], |row| Self::read(row, 0))
    }

    /// The account the client `peer` acts as, while it is enrolled.
    pub(crate) fn of_client(db: &Db, peer: PeerId) -> DbResult<Option<Self>> {
        let sql = concat!(
            "SELECT ",
            account_columns!(),
            " FROM peer c JOIN account a ON a.id = c.account \
             WHERE c.id = ?1 AND c.kind = ?2 AND c.status = ?3"
        );
        let values = params![peer.0, link::Role::Client, link::Status::Enrolled];
        db.query_row(sql, values, |row| Self::read(row, 0))
    }

    fn named(db: &Db, name: &AccountName) -> Result<Self, Error> {
        Self::find(db, name)?.ok_or_else(|| Error::NoAccount(name.clone()))
    }

    fn insert(db: &Db, name: AccountName, role: Role, made: Made) -> Result<Self, Error> {
        if Self::find(db, &name)?.is_some() {
            return Err(Error::AccountTaken(name));
        }
        let sql = "INSERT INTO account (name, role, kind, created) VALUES (?1, ?2, ?3, ?4)";
        let values = params![
            name.as_str(),
            role,
            made.kind(),
            Utc::now().timestamp_millis()
        ];
        let id = db.insert(sql, values)?;
        match made {
            Made::Local(None) => {}
            Made::Local(Some(hash)) => {
                let sql = "INSERT INTO password (account, hash) VALUES (?1, ?2)";
                db.execute(sql, params![id, hash.text()])?;
            }
            Made::Oidc(Identity { issuer, subject }) => {
                let sql = "INSERT INTO oidc_identity (account, issuer, subject) \
                           VALUES (?1, ?2, ?3)";
                db.execute(sql, params![id, issuer, subject])?;
            }
        }
        Self::named(db, &name)
    }

    /// Refuse to take the admin role from this account, by deleting or demoting it,
    /// when no other account has it.
    fn spare_last_admin(&self, db: &Db) -> Result<(), Error> {
        if self.role != Role::Admin {
            return Ok(());
        }
        let sql = "SELECT 1 FROM account WHERE role = ?1 AND id != ?2";
        let another = db.query_row(sql, params![Role::Admin, self.id.0], |_| Ok(()))?;
        another.ok_or_else(|| Error::LastAdmin(self.name.clone()))
    }

    fn with_role(self, db: &Db, role: Role) -> Result<Self, Error> {
        if role != Role::Admin {
            self.spare_last_admin(db)?;
        }
        let sql = "UPDATE account SET role = ?2 WHERE id = ?1";
        db.execute(sql, params![self.id.0, role])?;
        Ok(Self { role, ..self })
    }
}

/// Make the first admin, `admin`, in `db`'s turn, with the hash it was given.
pub(crate) fn first_admin(db: &Db, admin: FirstAdmin) -> Result<Account, Error> {
    let made = Made::Local(Some(Box::new(admin.password)));
    Account::insert(db, admin.name, Role::Admin, made)
}

pub(crate) struct Accounts {
    db: Arc<Database>,
    hasher: Hasher,
    /// Where the display connections each sign-in admitted are kept, for the turn that
    /// ends the sign-in to cut.
    online: Arc<Online>,
}

/// Delete the account named `name` in `db`'s turn, as the account whose `leave` it is
/// asks: never its own, nor the last admin.
pub(crate) fn delete(db: &Db, leave: Leave, name: &AccountName) -> Result<AccountId, Error> {
    let caller = leave.stands(db)??;
    let account = Account::named(db, name)?;
    if account.id == caller.id {
        return Err(Error::Oneself);
    }
    account.spare_last_admin(db)?;
    db.execute("DELETE FROM account WHERE id = ?1", params![account.id.0])?;
    Ok(account.id)
}

impl Accounts {
    pub(crate) fn new(db: Arc<Database>, online: Arc<Online>) -> Self {
        Self {
            db,
            hasher: Hasher::default(),
            online,
        }
    }

    pub(crate) async fn list(&self) -> Result<Vec<Account>, Error> {
        let sql = concat!(
            "SELECT ",
            account_columns!(),
            " FROM account a ORDER BY a.name"
        );
        let read = move |db: &Db| db.query(sql, Vec::new(), |row| Account::read(row, 0));
        Ok(self.db.read(read).await?)
    }

    pub(crate) async fn create(
        &self,
        leave: Leave,
        name: AccountName,
        role: Role,
        password: Option<Password>,
    ) -> Result<Account, Error> {
        let hash = match password {
            Some(password) => Some(Box::new(self.hasher.hash(password).await?)),
            None => None,
        };
        let write = move |db: &Db| {
            leave.stands(db)??;
            Account::insert(db, name, role, Made::Local(hash))
        };
        self.db.write(write).await
    }

    /// Give the account named `name` the role `role`, from its next request on.
    pub(crate) async fn set_role(
        &self,
        leave: Leave,
        name: AccountName,
        role: Role,
    ) -> Result<Account, Error> {
        let write = move |db: &Db| {
            leave.stands(db)??;
            Account::named(db, &name)?.with_role(db, role)
        };
        self.db.write(write).await
    }

    /// Make `password` the password of the local account named `name`, and end every
    /// way in to it but the sign-in `leave` rests on.
    pub(crate) async fn set_password(
        &self,
        leave: Leave,
        name: AccountName,
        password: Password,
    ) -> Result<(), Error> {
        let account = self.db.read(move |db| Account::named(db, &name)).await?;
        account.local()?;
        let hash = self.hasher.hash(password).await?.text();
        // Hashing happens outside any transaction, so the write names the account by
        // its id, which no later account of its name has, nor another kind.
        let (id, name, online) = (account.id.0, account.name, self.online.clone());
        let write = move |db: &Db| {
            leave.stands(db)??;
            let sql = "INSERT INTO password (account, hash) \
                       SELECT id, ?2 FROM account WHERE id = ?1 \
                       ON CONFLICT (account) DO UPDATE SET hash = excluded.hash";
            if db.execute(sql, params![id, hash])? == 0 {
                return Err(Error::NoAccount(name));
            }
            end_other_ways_in(db, &online, id, leave.sign_in)
        };
        self.db.write(write).await
    }

    /// [`set_password`](Self::set_password) for `caller`'s own account, once `current`
    /// is its password.
    pub(crate) async fn change_password(
        &self,
        caller: &Caller,
        current: Password,
        password: Password,
    ) -> Result<(), Error> {
        let proven = self.current(caller, current).await?;
        self.replace(caller.leave(), proven, password).await
    }

    async fn current(&self, caller: &Caller, current: Password) -> Result<Proven, Error> {
        caller.account.local()?;
        let account = caller.account.id.0;
        let read = move |db: &Db| {
            let sql = "SELECT hash FROM password WHERE account = ?1";
            db.query_row(sql, params![account], |row| {
                PasswordHash::stored(&row.get::<String>(0)?)
            })
        };
        let hash = self.db.read(read).await?;
        let proven = self.hasher.proves(current, hash).await;
        proven.ok_or(Error::CurrentPassword)
    }

    /// Make `password` the password of the account whose `leave` it is, in place of
    /// the one `proven`, and end every way in to it but the sign-in `leave` rests on.
    async fn replace(&self, leave: Leave, proven: Proven, password: Password) -> Result<(), Error> {
        let (hash, online) = (
            self.hasher.hash(password).await?.text(),
            self.online.clone(),
        );
        let write = move |db: &Db| {
            let id = leave.stands(db)??.id.0;
            // The password proven is no longer the account's if another took its place
            // meanwhile, which this one then does not replace.
            let sql = "UPDATE password SET hash = ?2 WHERE account = ?1 AND hash = ?3";
            if db.execute(sql, params![id, hash, proven.stored()])? == 0 {
                return Err(Error::CurrentPassword);
            }
            end_other_ways_in(db, &online, id, leave.sign_in)
        };
        self.db.write(write).await
    }
}

/// End every sign-in to the account `account` but `keep`, with the display connections
/// each admitted, and its enrolment token: whoever held its password before holds no
/// way in. The peers enrolled already stay so.
fn end_other_ways_in(db: &Db, online: &Online, account: i64, keep: SignInId) -> Result<(), Error> {
    let sql = "DELETE FROM sign_in WHERE account = ?1 AND id != ?2 RETURNING id";
    sign_in::end(db, online, sql, params![account, keep.0])?;
    let sql = "DELETE FROM account_enrolment WHERE account = ?1";
    db.execute(sql, params![account])?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn name(name: &str) -> AccountName {
        name.parse().unwrap()
    }

    pub(crate) fn password(password: &str) -> Password {
        password.to_owned().try_into().unwrap()
    }

    /// The accounts of a new system store under `data`.
    pub(crate) fn accounts(data: &std::path::Path) -> Accounts {
        let system = Database::open(data.join("system.db")).unwrap();
        Accounts::new(Arc::new(system), Arc::default())
    }

    /// A new account whose password is its name. The hash kept of it is made at next
    /// to no cost, and a hash is checked at the cost it carries, so signing in to the
    /// account waits for no hashing.
    pub(crate) async fn account(accounts: &Accounts, name: &str, role: Role) -> Account {
        let made = Made::Local(Some(Box::new(password::tests::cheap(name))));
        let name = self::name(name);
        let insert = move |db: &Db| Account::insert(db, name, role, made);
        accounts.db.write(insert).await.unwrap()
    }

    /// The caller of a new sign-in to the [`account`] named `name`.
    pub(crate) async fn caller(accounts: &Accounts, name: &str) -> Caller {
        let (token, _) = accounts.sign_in(name, password(name)).await.unwrap();
        let caller = accounts.authenticate(&token, Utc::now()).await.unwrap();
        caller.unwrap()
    }

    /// A password replaced while its holder's request was being checked against it is
    /// replaced for that request too: the old password signs nobody in, and its
    /// holder's own change of it does not take the new one's place.
    #[tokio::test]
    async fn a_replaced_password_holds_against_what_the_old_one_proved() {
        let data = tempfile::tempdir().unwrap();
        let accounts = accounts(data.path());
        account(&accounts, "alice", Role::Admin).await;
        let caller = caller(&accounts, "alice").await;
        let (alice, signing_in) = accounts.holder("alice", password("alice")).await.unwrap();
        let changing = accounts.current(&caller, password("alice")).await.unwrap();

        let admin = caller.admin().unwrap();
        let reset = accounts.set_password(admin, name("alice"), password("reset"));
        reset.await.unwrap();

        let admitted = accounts.admit(alice, signing_in).await;
        assert!(matches!(admitted, Err(Error::Credentials)));
        let replaced = accounts.replace(caller.leave(), changing, password("mine"));
        let replaced = replaced.await;
        assert!(matches!(replaced, Err(Error::CurrentPassword)));
        accounts.sign_in("alice", password("reset")).await.unwrap();
    }

    /// The last admin is neither deleted nor demoted, by anyone; once there is another,
    /// either may be.
    #[tokio::test]
    async fn the_last_admin_is_neither_removed_nor_demoted() {
        let data = tempfile::tempdir().unwrap();
        let accounts = accounts(data.path());
        let root = account(&accounts, "root", Role::Admin).await;
        account(&accounts, "alice", Role::User).await;
        let by_root = caller(&accounts, "root").await.admin().unwrap();
        let alice = caller(&accounts, "alice").await;

        let delete = |leave| {
            accounts
                .db
                .write(move |db| delete(db, leave, &name("root")))
        };
        let demoted = accounts.set_role(by_root, name("root"), Role::User).await;
        assert!(matches!(demoted, Err(Error::LastAdmin(last)) if last == root.name));
        let deleted = delete(alice.leave()).await;
        assert!(matches!(deleted, Err(Error::LastAdmin(_))));

        let promoted = accounts.set_role(by_root, name("alice"), Role::Admin).await;
        assert_eq!(promoted.unwrap().role, Role::Admin);
        let own = delete(by_root).await;
        assert!(matches!(own, Err(Error::Oneself)));
        let by_alice = caller(&accounts, "alice").await.admin().unwrap();
        let demoted = accounts.set_role(by_alice, name("root"), Role::User);
        demoted.await.unwrap();
        delete(by_alice).await.unwrap();
        let last = accounts.set_role(by_alice, name("alice"), Role::User).await;
        assert!(matches!(last, Err(Error::LastAdmin(_))));
    }

    /// A change asked on a leave that no longer stands changes nothing, and is refused
    /// as its caller is refused now: signed out once its sign-in has ended, with its
    /// account or otherwise, and not an admin once its account is one no more.
    #[tokio::test]
    async fn a_change_asked_on_a_leave_that_no_longer_stands_changes_nothing() {
        let data = tempfile::tempdir().unwrap();
        let accounts = accounts(data.path());
        let admin = async |name: &str| {
            account(&accounts, name, Role::Admin).await;
            caller(&accounts, name).await.admin().unwrap()
        };
        let root = admin("root").await;
        let mallory = admin("mallory").await;
        let bob = admin("bob").await;

        let delete = |leave, account: &'static str| {
            accounts
                .db
                .write(move |db| delete(db, leave, &name(account)))
        };
        delete(root, "mallory").await.unwrap();
        let back = delete(mallory, "root").await;
        assert!(matches!(back, Err(Error::Denied(Denied::SignedOut))));
        let demoted = accounts.set_role(root, name("bob"), Role::User);
        demoted.await.unwrap();
        let created = accounts.create(bob, name("backdoor"), Role::Admin, None);
        let created = created.await;
        assert!(matches!(created, Err(Error::Denied(Denied::NotAdmin))));
        let listed = accounts.list().await.unwrap();
        let roles: Vec<_> = listed.iter().map(|a| (a.name.as_str(), a.role)).collect();
        assert_eq!(roles, [("bob", Role::User), ("root", Role::Admin)]);
    }
}
