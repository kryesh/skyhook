//! Accounts: who may use the server, each by a name, as an admin or as a user, and what
//! an admin and an account's own holder may change about them.

use std::sync::Arc;

use chrono::Utc;
use libsql::Row;
use skyhook::db::{Db, DbResult, corrupt, enum_column, params};
use skyhook_base::{enums::Kinds, label};
pub(crate) use skyhook_display::accounts::{Access, Role};
use skyhook_display::accounts::{AccountDelta, AccountRecord};

use crate::{
    Error,
    layer::Layer,
    link::{self, Online, PeerId},
    notices::Notices,
    settings::{FirstAdmin, SignInMethods},
    store::Database,
    token::Token,
};

mod oidc;
mod password;
mod pushed;
mod sign_in;

pub(crate) use oidc::{Claimed, Identity};
pub use password::{EmptyPassword, HashError, InvalidPasswordHash, Password, PasswordHash};
use password::{Hasher, Proven};
pub use sign_in::Denied;
pub(crate) use sign_in::{Asker, Caller, Leave, SignIn, SignInId};

pub use skyhook_display::accounts::{AccountName, InvalidAccountName};

/// The account name the store holds as `name`.
pub(crate) fn stored_name(name: String) -> DbResult<AccountName> {
    (name.parse()).map_err(|_| corrupt(format!("{name:?} is no account name")))
}

/// The name that `text`, which someone else chose, makes once its ASCII letters are
/// lowercased, if it makes one. Nothing else is folded, so no other character can become
/// one a name holds.
pub(crate) fn claimed_name(text: &str) -> Option<AccountName> {
    text.to_ascii_lowercase().try_into().ok()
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Account {
    pub(crate) id: AccountId,
    pub(crate) name: AccountName,
    pub(crate) role: Role,
    /// When it was made (epoch milliseconds).
    pub(crate) created: i64,
    /// What its OIDC provider last called its holder, if it called them anything.
    pub(crate) nickname: Option<Nickname>,
    pub(crate) access: Access,
}

/// A change of one account's record, pushed to the subscriptions that hold it once the
/// turn that made it has committed.
#[derive(Clone, Debug)]
pub(crate) struct AccountChange {
    pub(crate) account: AccountId,
    pub(crate) delta: AccountDelta,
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
            name: crate::account::stored_name(row.get(first + 1)?)?,
            role: enum_column(row, first + 2)?,
            created: row.get(first + 3)?,
            nickname: nickname.map(Nickname::stored).transpose()?,
            access,
        })
    }

    /// Its record, as it crosses to whoever is shown it.
    pub(crate) fn record(&self) -> AccountRecord {
        AccountRecord {
            name: self.name.to_string(),
            role: self.role,
            created: self.created,
            nickname: self.nickname.clone().map(String::from),
            access: self.access,
        }
    }

    /// This, where it is not what `was` was: the account as a change of it pushes it.
    fn since(&self, was: Option<&Self>) -> Option<Self> {
        (was != Some(self)).then(|| self.clone())
    }

    /// Refuse to give this account a password unless it is a local one.
    fn local(&self) -> Result<(), Error> {
        match self.access {
            Access::Local { .. } => Ok(()),
            Access::Oidc => Err(Error::OidcAccount(self.name.clone())),
        }
    }

    /// Every account but `except`, by its id and name, in the order of their names.
    pub(crate) fn others(db: &Db, except: AccountId) -> DbResult<Vec<(AccountId, AccountName)>> {
        let sql = "SELECT id, name FROM account WHERE id != ?1 ORDER BY name";
        db.query(sql, params![except.0], |row| {
            Ok((AccountId(row.get(0)?), stored_name(row.get(1)?)?))
        })
    }

    pub(crate) fn find(db: &Db, name: &AccountName) -> DbResult<Option<Self>> {
        let sql = concat!(
            "SELECT ",
            account_columns!(),
            " FROM account a WHERE a.name = ?1"
        );
        db.query_row(sql, params![name.as_str()], |row| Self::read(row, 0))
    }

    /// The account `peer` stands for while it is enrolled: a client's, or an account's own
    /// machine's; a system machine stands for none.
    pub(crate) fn of_peer(db: &Db, peer: PeerId) -> DbResult<Option<Self>> {
        let sql = concat!(
            "SELECT ",
            account_columns!(),
            " FROM peer p JOIN account a ON a.id = p.account \
             WHERE p.id = ?1 AND p.status = ?2"
        );
        let values = params![peer.0, link::PeerStatus::Enrolled];
        db.query_row(sql, values, |row| Self::read(row, 0))
    }

    fn named(db: &Db, name: &AccountName) -> Result<Self, Error> {
        Self::find(db, name)?.ok_or_else(|| Error::NoAccount(name.clone()))
    }

    pub(crate) fn by_id(db: &Db, id: AccountId) -> DbResult<Option<Self>> {
        let sql = concat!(
            "SELECT ",
            account_columns!(),
            " FROM account a WHERE a.id = ?1"
        );
        db.query_row(sql, params![id.0], |row| Self::read(row, 0))
    }

    /// Every account, by name.
    fn every(db: &Db) -> DbResult<Vec<Self>> {
        let sql = concat!(
            "SELECT ",
            account_columns!(),
            " FROM account a ORDER BY a.name"
        );
        db.query(sql, Vec::new(), |row| Self::read(row, 0))
    }

    fn insert(db: &Db, name: AccountName, role: Role, made: Made) -> Result<Self, Error> {
        if Self::find(db, &name)?.is_some() {
            return Err(Error::AccountTaken(name));
        }
        // An account enrols its peers from the start, with a token of its own.
        let sql = "INSERT INTO account \
                   (name, role, kind, created, enrolment_token, enrolment_token_hash) \
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
        let mut values = params![
            name.as_str(),
            role,
            made.kind(),
            Utc::now().timestamp_millis()
        ];
        values.extend(link::kept(&Token::generate()));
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
    /// Where each change of an account's record is pushed, as its turn commits, and what
    /// its hosts subscriptions are told to read afresh as its role changes.
    notices: Arc<Notices>,
    /// What every password is checked and made by, and so every local account too: none
    /// where the deployment signs in by OIDC alone, which then reads no password.
    passwords: Option<Hasher>,
    /// Where the display connections each sign-in admitted are kept, for the turn that
    /// ends the sign-in to cut.
    online: Arc<Online>,
}

/// What a turn that writes an account tells once it has committed.
struct Told {
    /// The account as the turn leaves it, where a subscription holds its record.
    record: Option<Account>,
    /// The account whose role the turn changed, where it did.
    role: Option<AccountId>,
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
    let mark = "INSERT INTO account_deleting (account) VALUES (?1)";
    db.execute(mark, params![account.id])?;
    db.execute("DELETE FROM account WHERE id = ?1", params![account.id])?;
    Ok(account.id)
}

impl Accounts {
    pub(crate) fn new(
        db: Arc<Database>,
        online: Arc<Online>,
        notices: Arc<Notices>,
        sign_in: &SignInMethods,
    ) -> Self {
        let passwords = match sign_in {
            SignInMethods::Passwords(_) => Some(Hasher::default()),
            SignInMethods::Oidc(_) => None,
        };
        Self {
            db,
            notices,
            passwords,
            online,
        }
    }

    pub(crate) fn offers_passwords(&self) -> bool {
        self.passwords.is_some()
    }

    fn hasher(&self) -> Result<&Hasher, Error> {
        self.passwords.as_ref().ok_or(Error::NoPasswords)
    }

    pub(crate) async fn list(&self) -> Result<Vec<Account>, Error> {
        Ok(self.db.read(Account::every).await?)
    }

    /// Run `write` in one turn of the store, and tell what it answers it changed once the
    /// turn has committed, before any other turn.
    async fn write<T: Send + 'static>(
        &self,
        write: impl FnOnce(&Db) -> Result<(T, Told), Error> + Send + 'static,
    ) -> Result<T, Error> {
        let notices = self.notices.clone();
        let pushed = move |(written, told): (T, Told)| {
            if let Some(account) = told.record {
                notices.push_account(account.id, || AccountDelta::Upsert(account.record()));
            }
            if let Some(account) = told.role {
                notices.rerole(account);
            }
            written
        };
        self.db.write_told(write, pushed).await
    }

    pub(crate) async fn create(
        &self,
        leave: Leave,
        name: AccountName,
        role: Role,
        password: Option<Password>,
    ) -> Result<Account, Error> {
        // A local account is signed in to by its password alone.
        let hasher = self.hasher().map_err(|_| Error::NoLocalAccounts)?;
        let hash = match password {
            Some(password) => Some(Box::new(hasher.hash(password).await?)),
            None => None,
        };
        let write = move |db: &Db| {
            leave.stands(db)??;
            let account = Account::insert(db, name, role, Made::Local(hash))?;
            let record = account.since(None);
            Ok((account, Told { record, role: None }))
        };
        self.write(write).await
    }

    /// Give the account named `name` the role `role`, from its next request on, and the
    /// hosts, the configuration and the drafts' catalogs its subscriptions hold once that
    /// has committed.
    pub(crate) async fn set_role(
        &self,
        leave: Leave,
        name: AccountName,
        role: Role,
    ) -> Result<Account, Error> {
        let write = move |db: &Db| {
            leave.stands(db)??;
            let was = Account::named(db, &name)?;
            let account = was.clone().with_role(db, role)?;
            let told = Told {
                record: account.since(Some(&was)),
                role: (was.role != role).then_some(account.id),
            };
            Ok((account, told))
        };
        self.write(write).await
    }

    /// Make `password` the password of the local account named `name`, and end every
    /// way in to it but the sign-in `leave` rests on.
    pub(crate) async fn set_password(
        &self,
        leave: Leave,
        name: AccountName,
        password: Password,
    ) -> Result<(), Error> {
        let hasher = self.hasher()?;
        let account = self.db.read(move |db| Account::named(db, &name)).await?;
        account.local()?;
        let hash = hasher.hash(password).await?.text();
        // Hashing happens outside any transaction, so the write names the account by
        // its id, which no later account of its name has, nor another kind.
        let (id, name, online) = (account.id, account.name, self.online.clone());
        let notices = self.notices.clone();
        let write = move |db: &Db| {
            leave.stands(db)??;
            // Read for the subscriptions that hold the account alone, where any does.
            let was = match notices.following_account(id) {
                true => Account::by_id(db, id)?,
                false => None,
            };
            let sql = "INSERT INTO password (account, hash) \
                       SELECT id, ?2 FROM account WHERE id = ?1 \
                       ON CONFLICT (account) DO UPDATE SET hash = excluded.hash";
            if db.execute(sql, params![id.0, hash])? == 0 {
                return Err(Error::NoAccount(name));
            }
            end_other_ways_in(db, &online, id.0, leave.sign_in)?;
            let record = was.and_then(|was| {
                let access = Access::Local { password: true };
                Account {
                    access,
                    ..was.clone()
                }
                .since(Some(&was))
            });
            Ok(((), Told { record, role: None }))
        };
        self.write(write).await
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
        let hasher = self.hasher()?;
        caller.account.local()?;
        let account = caller.account.id.0;
        let read = move |db: &Db| {
            let sql = "SELECT hash FROM password WHERE account = ?1";
            db.query_row(sql, params![account], |row| {
                PasswordHash::stored(&row.get::<String>(0)?)
            })
        };
        let hash = self.db.read(read).await?;
        let proven = hasher.proves(current, hash).await;
        proven.ok_or(Error::CurrentPassword)
    }

    /// Make `password` the password of the account whose `leave` it is, in place of
    /// the one `proven`, and end every way in to it but the sign-in `leave` rests on.
    async fn replace(&self, leave: Leave, proven: Proven, password: Password) -> Result<(), Error> {
        let (hash, online) = (
            self.hasher()?.hash(password).await?.text(),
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
/// each admitted, and replace its enrolment token: whoever held its password before
/// holds no way in. The peers enrolled already stay so.
fn end_other_ways_in(db: &Db, online: &Online, account: i64, keep: SignInId) -> Result<(), Error> {
    let sql = "DELETE FROM sign_in WHERE account = ?1 AND id != ?2 RETURNING id";
    sign_in::end(db, online, sql, params![account, keep.0])?;
    link::issue(db, link::Owner::Account(AccountId(account)))?;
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
        Accounts::new(
            Arc::new(system),
            Arc::default(),
            crate::notices::tests::notices(),
            &SignInMethods::Passwords(None),
        )
    }

    /// A new account whose password is its name, checked at the cost its hash carries.
    pub(crate) fn insert(db: &Db, name: AccountName, role: Role) -> Result<Account, Error> {
        let made = Made::Local(Some(Box::new(password::tests::cheap(name.as_str()))));
        Account::insert(db, name, role, made)
    }

    pub(crate) async fn account(accounts: &Accounts, name: &str, role: Role) -> Account {
        let name = self::name(name);
        accounts
            .db
            .write(move |db| insert(db, name, role))
            .await
            .unwrap()
    }

    impl Accounts {
        /// Look up a fixture account without creating a sign-in.
        pub(crate) async fn named(&self, account: &str) -> Account {
            let name = name(account);
            self.db
                .read(move |db| Account::named(db, &name))
                .await
                .unwrap()
        }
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

    /// A role change tells its account's configuration subscriptions to read afresh as it
    /// commits, before any other turn begins, so that none is pushed a later turn's change
    /// as the role it had reads it.
    #[tokio::test]
    async fn a_role_change_rereads_the_configuration_before_the_next_turn() {
        let data = tempfile::tempdir().unwrap();
        let accounts = accounts(data.path());
        account(&accounts, "root", Role::Admin).await;
        let bob = account(&accounts, "bob", Role::Admin).await;
        let root = caller(&accounts, "root").await.admin().unwrap();
        let named = skyhook_display::config::row::Named::Config;
        let [(_, mut told), _] = accounts.notices.configuration(bob.id, &named);
        // A turn that holds the writer until it is let go.
        let (started, holding) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let db = Arc::clone(&accounts.db);
        let holder = tokio::spawn(async move {
            let hold = move |_: &Db| {
                started.send(()).unwrap();
                held.recv().unwrap();
                Ok::<_, skyhook::db::DbError>(())
            };
            db.write(hold).await
        });
        crate::tests::bounded(holding).await.unwrap();
        // The demotion waits behind it, and the reading turn behind the demotion.
        let demoted = accounts.set_role(root, name("bob"), Role::User);
        let mut demoted = std::pin::pin!(demoted);
        assert!(futures_util::poll!(demoted.as_mut()).is_pending());
        let db = Arc::clone(&accounts.db);
        let ((queued, waiting), (read, next)) = (
            tokio::sync::oneshot::channel(),
            tokio::sync::oneshot::channel(),
        );
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let turn = db.write(move |_: &Db| Ok::<_, skyhook::db::DbError>(told.try_recv()));
                let mut turn = std::pin::pin!(turn);
                assert!(futures_util::poll!(turn.as_mut()).is_pending());
                queued.send(()).unwrap();
                drop(read.send(turn.await.unwrap()));
            });
        });
        crate::tests::bounded(waiting).await.unwrap();
        release.send(()).unwrap();
        crate::tests::bounded(holder).await.unwrap().unwrap();
        // The writer is the demotion's now: polled once, its turn runs, and it is polled
        // again only once the reading turn has read what it was told.
        let first = futures_util::poll!(demoted.as_mut());
        let next = crate::tests::bounded(next).await.unwrap();
        assert!(matches!(
            next,
            Ok(crate::notices::ConfigurationTold::Afresh)
        ));
        match first {
            std::task::Poll::Ready(demoted) => demoted.unwrap(),
            std::task::Poll::Pending => crate::tests::bounded(demoted).await.unwrap(),
        };
    }

    /// A role an OIDC sign-in's claims change is changed as an admin changes one: its
    /// account's configuration subscriptions read afresh.
    #[tokio::test]
    async fn an_oidc_role_change_rereads_the_configuration() {
        let data = tempfile::tempdir().unwrap();
        let accounts = accounts(data.path());
        let sign_in = async |role| {
            let identity = Identity {
                issuer: "https://id.example".to_owned(),
                subject: "dave".to_owned(),
            };
            let claimed = Claimed {
                name: Some(name("dave")),
                nickname: None,
                role: Some(role),
            };
            accounts.sign_in_as(identity, claimed).await.unwrap().1
        };
        let dave = sign_in(Role::User).await;
        let named = skyhook_display::config::row::Named::Config;
        let [(_, mut told), _] = accounts.notices.configuration(dave.id, &named);
        sign_in(Role::Admin).await;
        assert!(matches!(
            told.try_recv(),
            Ok(crate::notices::ConfigurationTold::Afresh)
        ));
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

    /// Where the deployment signs in through OIDC alone, no password signs in, not even
    /// one stored before, none is set or changed, and no local account is made, with a
    /// password or without.
    #[tokio::test]
    async fn under_oidc_alone_no_password_signs_in_or_is_set_and_no_local_account_is_made() {
        let data = tempfile::tempdir().unwrap();
        let system = Database::open(data.path().join("system.db")).unwrap();
        let oidc = SignInMethods::Oidc(crate::oidc::OidcSettings {
            issuer: "https://id.example".parse().unwrap(),
            client_id: "skyhook".to_owned(),
            client_secret: "secret".to_owned().into(),
            admin_role: None,
            role_scope: None,
        });
        let notices = crate::notices::tests::notices();
        let accounts = Accounts::new(Arc::new(system), Arc::default(), notices, &oidc);
        account(&accounts, "alice", Role::User).await;
        let identity = Identity {
            issuer: "https://id.example".to_owned(),
            subject: "root".to_owned(),
        };
        let claimed = Claimed {
            name: Some(name("root")),
            nickname: None,
            role: Some(Role::Admin),
        };
        let (token, _) = accounts.sign_in_as(identity, claimed).await.unwrap();
        let root = accounts.authenticate(&token, Utc::now()).await.unwrap();
        let root = root.unwrap();
        let admin = root.admin().unwrap();

        let signed_in = accounts.sign_in("alice", password("alice")).await;
        assert!(matches!(signed_in, Err(Error::NoPasswords)));
        let set = accounts.set_password(admin, name("alice"), password("reset"));
        assert!(matches!(set.await, Err(Error::NoPasswords)));
        let changed = accounts.change_password(&root, password("guess"), password("mine"));
        assert!(matches!(changed.await, Err(Error::NoPasswords)));
        for password in [None, Some(password("bob"))] {
            let created = accounts
                .create(admin, name("bob"), Role::User, password)
                .await;
            assert!(matches!(created, Err(Error::NoLocalAccounts)));
        }
        let listed = accounts.list().await.unwrap();
        let names: Vec<_> = listed.iter().map(|account| account.name.as_str()).collect();
        assert_eq!(names, ["alice", "root"]);
    }

    /// Each change of an account's record is pushed, as it is now, to every admin's
    /// subscription to accounts, a terminal's among them, and to its own account's, and to
    /// no other: a user's holds its own account alone. An OIDC sign-in that changes its
    /// account's nickname pushes it too. One whose own role changes which accounts it
    /// holds, or that falls behind what changed, is pushed what it holds afresh: a user
    /// made an admin holds every account, and an admin made a user its own alone.
    #[tokio::test]
    async fn an_account_change_reaches_admins_and_its_holder_alone() {
        use crate::sessions::tests::{Hosted, SPEAKS, directory, registered, tether};
        use crate::tests::bounded;
        use axum::http::header::AUTHORIZATION;
        use skyhook::display::Sessions;
        use skyhook_display::accounts::{AccountDelta, AccountsPush};
        use skyhook_display::remote::AccountsSubscription;

        let subscribed = async |sessions: &Sessions| {
            let Sessions::Remote(remote) = sessions else {
                unreachable!("a display connection is remote");
            };
            bounded(remote.subscribe_accounts()).await.unwrap()
        };
        let next = async |subscription: &mut AccountsSubscription| {
            bounded(subscription.recv()).await.unwrap()
        };
        let hosted = Hosted::start().await;
        let accounts = &hosted.app.accounts;
        // What a fresh read gives of the account named `name`, and of every account.
        let record = async |name: &str| {
            let name = self::name(name);
            let found = accounts.db.read(move |db| Account::find(db, &name)).await;
            found.unwrap().unwrap().record()
        };
        let every =
            async || Vec::from_iter(accounts.list().await.unwrap().iter().map(Account::record));
        let upsert =
            async |name: &str| AccountsPush::Changed(AccountDelta::Upsert(record(name).await));
        let removed = |name: &str| AccountsPush::Changed(AccountDelta::Removed(name.to_owned()));
        let oidc = async |nickname: &str| {
            let identity = Identity {
                issuer: "https://id.example".to_owned(),
                subject: "dave".to_owned(),
            };
            let claimed = Claimed {
                name: Some(name("dave")),
                nickname: Some(nickname.parse().unwrap()),
                role: None,
            };
            bounded(accounts.sign_in_as(identity, claimed))
                .await
                .unwrap()
                .0
        };

        let (root, alice) = (hosted.connect("root").await, hosted.connect("alice").await);
        let identity = registered(&hosted, "root").await;
        let (_directory, directory) = directory();
        let terminal = tether(&hosted, &identity, &directory, SPEAKS)
            .await
            .unwrap();
        let (held, mut roots) = subscribed(&root).await;
        assert_eq!(held, every().await);
        let (held, mut alices) = subscribed(&alice).await;
        assert_eq!(held, [record("alice").await]);
        let (held, mut terminals) = subscribed(&terminal.sessions).await;
        assert_eq!(held, every().await);

        let by_root = caller(accounts, "root").await.admin().unwrap();
        let created = accounts.create(by_root, name("carol"), Role::User, None);
        bounded(created).await.unwrap();
        for subscription in [&mut roots, &mut terminals] {
            assert_eq!(next(subscription).await, upsert("carol").await);
        }
        let set = accounts.set_password(by_root, name("carol"), password("carol"));
        bounded(set).await.unwrap();
        for subscription in [&mut roots, &mut terminals] {
            assert_eq!(next(subscription).await, upsert("carol").await);
        }
        let promoted = accounts.set_role(by_root, name("alice"), Role::Admin);
        bounded(promoted).await.unwrap();
        for subscription in [&mut roots, &mut terminals] {
            assert_eq!(next(subscription).await, upsert("alice").await);
        }
        assert_eq!(next(&mut alices).await, AccountsPush::Lagged(every().await));
        let token = oidc("Dave").await;
        for subscription in [&mut roots, &mut terminals, &mut alices] {
            assert_eq!(next(subscription).await, upsert("dave").await);
        }
        let bearer = (AUTHORIZATION, format!("Bearer {}", token.reveal()));
        let dave = hosted.display(&[bearer]).await.unwrap();
        let (held, mut daves) = subscribed(&dave).await;
        assert_eq!(held, [record("dave").await]);
        oidc("David").await;
        for subscription in [&mut roots, &mut terminals, &mut alices, &mut daves] {
            assert_eq!(next(subscription).await, upsert("dave").await);
        }
        bounded(hosted.app.delete_account(by_root, name("carol")))
            .await
            .unwrap();
        for subscription in [&mut roots, &mut terminals, &mut alices] {
            assert_eq!(next(subscription).await, removed("carol"));
        }
        let by_alice = caller(accounts, "alice").await.admin().unwrap();
        let demoted = accounts.set_role(by_alice, name("root"), Role::User);
        bounded(demoted).await.unwrap();
        for subscription in [&mut roots, &mut terminals] {
            let held = AccountsPush::Lagged(vec![record("root").await]);
            assert_eq!(next(subscription).await, held);
        }
        assert_eq!(next(&mut alices).await, upsert("root").await);

        // More changes than are kept for a subscription that takes none.
        let alice = caller(accounts, "alice").await;
        let followed = accounts.follow(Asker::Signed(alice.leave()), alice.account.id);
        let (_, mut behind) = followed.await.unwrap().unwrap();
        for made in 0..70 {
            let created = accounts.create(by_alice, name(&format!("made{made}")), Role::User, None);
            bounded(created).await.unwrap();
        }
        assert_eq!(
            bounded(behind.next()).await.unwrap(),
            AccountsPush::Lagged(every().await)
        );
    }
}
