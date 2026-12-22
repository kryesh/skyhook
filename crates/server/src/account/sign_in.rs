//! Sign-ins: the tokens that make a request an account holder's, and how long each
//! lasts.

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use skyhook::db::{Db, DbResult, params};

use super::{
    Account, AccountId, Accounts, Error, Password, PasswordHash, Proven, Role, account_columns,
};
use crate::{
    layer::Layer,
    link::{Online, PeerId, PeerStatus},
    store::time,
    token::Token,
};

/// How long a sign-in lasts after its last use.
pub(crate) const IDLE: TimeDelta = TimeDelta::days(30);

/// How far the last use the store holds for a sign-in may trail its real one. A request
/// reads the store, and writes it only to record a use this much newer than the one
/// held, so a sign-in costs a write an hour at most, and may end that much short of
/// [`IDLE`] after its real last use.
const REFRESH: TimeDelta = TimeDelta::hours(1);

/// How often a display connection records a use of its sign-in while it is open, which
/// so never goes unused for [`IDLE`] meanwhile.
const DISPLAYED: TimeDelta = TimeDelta::days(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct SignInId(pub(super) i64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct SignIn {
    pub(crate) id: SignInId,
    pub(crate) created: DateTime<Utc>,
    /// Its last use, to within the hour, or the day while a display connection holds it
    /// open.
    pub(crate) used: DateTime<Utc>,
    /// Whether it is the one that asked.
    pub(crate) current: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Caller {
    pub(crate) account: Account,
    pub(crate) sign_in: SignInId,
}

impl Caller {
    pub(crate) fn leave(&self) -> Leave {
        Leave {
            sign_in: self.sign_in,
            asking: Asking::Holder,
        }
    }

    /// The caller's leave to ask as an admin, if its account was one when it was read.
    pub(crate) fn admin(&self) -> Result<Leave, Denied> {
        match self.account.role {
            Role::Admin => Ok(Leave {
                sign_in: self.sign_in,
                asking: Asking::Admin,
            }),
            Role::User => Err(Denied::NotAdmin),
        }
    }

    /// The caller's leave to change `layer`: only an admin changes the system's, and only
    /// its holder an account's own.
    pub(crate) fn leave_in(&self, layer: Layer) -> Result<Leave, Denied> {
        match layer {
            Layer::System => self.admin(),
            Layer::User => Ok(self.leave()),
        }
    }
}

/// What a caller's leave to ask for a change rests on: its sign-in, and for what only an
/// admin asks, its account's being an admin. Only a [`Caller`] gives one, and the
/// change checks that it still stands.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Leave {
    pub(super) sign_in: SignInId,
    asking: Asking,
}

#[derive(Clone, Copy, Debug)]
enum Asking {
    Holder,
    Admin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Denied {
    #[error("sign in first")]
    SignedOut,
    #[error("only an admin does this")]
    NotAdmin,
    #[error("this command line's key was revoked")]
    Revoked,
}

/// Who asks: a signed-in caller, by its leave, or an enrolled peer, as the account it
/// stands for: a client its account, and an account's own machine that account, for a
/// command line attached through its key.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Asker {
    Signed(Leave),
    Peer(PeerId),
}

impl From<Leave> for Asker {
    fn from(leave: Leave) -> Self {
        Self::Signed(leave)
    }
}

/// The same live sign-in or enrolment, whether the caller needs the account or
/// only leave to proceed.
macro_rules! standing {
    ($columns:expr) => {
        (
            concat!(
                "SELECT ",
                $columns,
                " FROM sign_in s JOIN account a ON a.id = s.account WHERE s.id = ?1 AND s.used > ?2"
            ),
            concat!(
                "SELECT ",
                $columns,
                " FROM peer p JOIN account a ON a.id = p.account WHERE p.id = ?1 AND p.status = ?2"
            ),
        )
    };
}

impl Asker {
    /// The account it asks as, as the store holds it now, unless it no longer may: a
    /// leave as [`Leave::stands`] finds it, a peer while it is enrolled.
    pub(crate) fn stands(self, db: &Db) -> DbResult<Result<Account, Denied>> {
        self.check(db, standing!(account_columns!()), |row| {
            let account = Account::read(row, 0)?;
            Ok((account.role, account))
        })
    }

    pub(crate) fn admit(self, db: &Db) -> DbResult<Result<(), Denied>> {
        self.check(db, standing!("a.role"), |row| {
            Ok((skyhook::db::enum_column(row, 0)?, ()))
        })
    }

    fn check<T>(
        self,
        db: &Db,
        (signed, enrolled): (&'static str, &'static str),
        read: impl FnOnce(&libsql::Row) -> DbResult<(Role, T)>,
    ) -> DbResult<Result<T, Denied>> {
        let (sql, values, asking, absent) = match self {
            Self::Signed(leave) => (
                signed,
                params![leave.sign_in.0, stale(Utc::now())],
                leave.asking,
                Denied::SignedOut,
            ),
            Self::Peer(peer) => (
                enrolled,
                params![peer.0, PeerStatus::Enrolled],
                Asking::Holder,
                Denied::Revoked,
            ),
        };
        Ok(match db.query_row(sql, values, read)? {
            None => Err(absent),
            Some((role, _)) if matches!(asking, Asking::Admin) && role != Role::Admin => {
                Err(Denied::NotAdmin)
            }
            Some((_, value)) => Ok(value),
        })
    }
}

impl Leave {
    /// The account the leave's sign-in signs in to, as the store holds it now, unless
    /// the sign-in has ended, or the leave is an admin's and the account is an admin no
    /// more. A change asked on a leave reads this first in the transaction that makes
    /// it, so that whatever ends the leave meanwhile comes either after the change or
    /// before it, and then nothing is changed.
    pub(crate) fn stands(self, db: &Db) -> DbResult<Result<Account, Denied>> {
        Asker::Signed(self).stands(db)
    }
}

/// The oldest last use a sign-in still alive at `now` can have had, exclusive.
fn stale(now: DateTime<Utc>) -> i64 {
    (now - IDLE).timestamp_millis()
}

/// End the sign-ins `sql`, a `DELETE FROM sign_in … RETURNING id`, deletes, and cut the
/// display connections each admitted: every sign-in that ends goes through here, and
/// only one that ends is cut. How many ended.
pub(super) fn end(
    db: &Db,
    online: &Online,
    sql: &'static str,
    values: Vec<libsql::Value>,
) -> DbResult<usize> {
    let ended = db.query(sql, values, |row| Ok(SignInId(row.get(0)?)))?;
    online.signed_out(&ended);
    Ok(ended.len())
}

/// Sign `account` in at `now` by the token whose hash is `hash`, and let go of the
/// sign-ins that have ended by then.
pub(super) fn record(
    db: &Db,
    online: &Online,
    account: AccountId,
    hash: Vec<u8>,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let sql = "DELETE FROM sign_in WHERE used <= ?1 RETURNING id";
    end(db, online, sql, params![stale(now)])?;
    db.execute(
        "INSERT INTO sign_in (account, token_hash, created, used) VALUES (?1, ?2, ?3, ?3)",
        params![account.0, hash, now.timestamp_millis()],
    )?;
    Ok(())
}

impl Accounts {
    /// Sign in to the account named `name` with its local password. A name with no
    /// account, an account with no password and a wrong password are refused alike,
    /// after the same work.
    pub(crate) async fn sign_in(
        &self,
        name: &str,
        password: Password,
    ) -> Result<(Token, Account), Error> {
        let (account, proven) = self.holder(name, password).await?;
        self.admit(account, proven).await
    }

    pub(super) async fn holder(
        &self,
        name: &str,
        password: Password,
    ) -> Result<(Account, Proven), Error> {
        let hasher = self.hasher()?;
        let sought = name.to_owned();
        let read = move |db: &Db| {
            let sql = concat!(
                "SELECT p.hash, ",
                account_columns!(),
                " FROM account a LEFT JOIN password p ON p.account = a.id WHERE a.name = ?1"
            );
            db.query_row(sql, params![sought], |row| -> DbResult<_> {
                let hash = row.get::<Option<String>>(0)?;
                let hash = hash.as_deref().map(PasswordHash::stored).transpose()?;
                Ok((Account::read(row, 1)?, hash))
            })
        };
        let (account, hash) = self.db.read(read).await?.unzip();
        let proven = hasher.proves(password, hash.flatten()).await;
        match (account, proven) {
            (Some(account), Some(proven)) => Ok((account, proven)),
            (Some(account), None) => {
                tracing::warn!(account = %account.name, "refused a sign-in: not its password");
                Err(Error::Credentials)
            }
            // The name is not logged: a password typed in its place would be.
            (None, _) => {
                tracing::warn!("refused a sign-in: no account of that name");
                Err(Error::Credentials)
            }
        }
    }

    pub(super) async fn admit(
        &self,
        account: Account,
        proven: Proven,
    ) -> Result<(Token, Account), Error> {
        let token = Token::generate();
        let (id, hash, online) = (account.id, token.hash(), self.online.clone());
        let write = move |db: &Db| {
            // Nothing is inserted for an account deleted, or a password replaced,
            // since it was read.
            let sql = "SELECT 1 FROM password WHERE account = ?1 AND hash = ?2";
            let held = db.query_row(sql, params![id.0, proven.stored()], |_| Ok(()))?;
            held.ok_or(Error::Credentials)?;
            record(db, &online, id, hash, Utc::now())
        };
        self.db.write(write).await?;
        tracing::info!(account = %account.name, "signed in");
        Ok((token, account))
    }

    pub(crate) async fn authenticate(
        &self,
        token: &Token,
        now: DateTime<Utc>,
    ) -> Result<Option<Caller>, Error> {
        let hash = token.hash();
        let read = move |db: &Db| {
            let sql = concat!(
                "SELECT s.id, s.used, ",
                account_columns!(),
                " FROM sign_in s JOIN account a ON a.id = s.account \
                 WHERE s.token_hash = ?1 AND s.used > ?2"
            );
            db.query_row(sql, params![hash, stale(now)], |row| {
                let caller = Caller {
                    account: Account::read(row, 2)?,
                    sign_in: SignInId(row.get(0)?),
                };
                Ok((caller, row.get::<i64>(1)?))
            })
        };
        let Some((caller, used)) = self.db.read(read).await? else {
            return Ok(None);
        };
        if now.timestamp_millis() - used >= REFRESH.num_milliseconds() {
            self.used(caller.sign_in, now).await?;
        }
        Ok(Some(caller))
    }

    /// Record a use of `sign_in`, which holds a display connection open, each day for as
    /// long as it stands: once it does not, or the store fails to record it.
    pub(crate) async fn displaying(&self, sign_in: SignInId) -> Result<(), Error> {
        let day = DISPLAYED.to_std().expect("a day is a duration");
        loop {
            tokio::time::sleep(day).await;
            if !self.used(sign_in, Utc::now()).await? {
                return Ok(());
            }
        }
    }

    /// Record a use of `sign_in` at `now`, while it stands: whether it does.
    async fn used(&self, sign_in: SignInId, now: DateTime<Utc>) -> Result<bool, Error> {
        let refresh = move |db: &Db| {
            let sql = "UPDATE sign_in SET used = max(used, ?2) WHERE id = ?1 AND used > ?3";
            let values = params![sign_in.0, now.timestamp_millis(), stale(now)];
            db.execute(sql, values)
        };
        Ok(self.db.write(refresh).await? == 1)
    }

    pub(crate) async fn sign_ins(
        &self,
        caller: &Caller,
        now: DateTime<Utc>,
    ) -> Result<Vec<SignIn>, Error> {
        let (account, current) = (caller.account.id, caller.sign_in);
        let read = move |db: &Db| {
            let sql = "SELECT id, created, used FROM sign_in \
                       WHERE account = ?1 AND used > ?2 ORDER BY id";
            db.query(sql, params![account.0, stale(now)], |row| {
                let id = SignInId(row.get(0)?);
                Ok(SignIn {
                    id,
                    created: time(row.get(1)?)?,
                    used: time(row.get(2)?)?,
                    current: id == current,
                })
            })
        };
        Ok(self.db.read(read).await?)
    }

    /// End `sign_in`, one of the sign-ins to the account whose `leave` it is, and the
    /// display connections it admitted.
    pub(crate) async fn sign_out(&self, leave: Leave, sign_in: SignInId) -> Result<(), Error> {
        let online = self.online.clone();
        let write = move |db: &Db| -> Result<_, Error> {
            let account = leave.stands(db)??;
            let sql = "DELETE FROM sign_in WHERE id = ?1 AND account = ?2 RETURNING id";
            Ok(end(db, &online, sql, params![sign_in.0, account.id.0])?)
        };
        match self.db.write(write).await? {
            0 => Err(Error::NoSignIn),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        account::{
            Role,
            tests::{account, accounts, password},
        },
        sessions::tests::Hosted,
        tests::bounded,
    };
    use axum::http::header::AUTHORIZATION;
    use skyhook_display::Attendance::Attended;

    /// A sign-in lasts its idle lifetime from each use, and has ended once it goes
    /// unused that long.
    #[tokio::test]
    async fn a_sign_in_lasts_its_idle_lifetime_from_its_last_use() {
        let data = tempfile::tempdir().unwrap();
        let accounts = accounts(data.path());
        account(&accounts, "alice", Role::User).await;
        let (token, _) = accounts.sign_in("alice", password("alice")).await.unwrap();
        let signed_in = Utc::now();
        let alive = async |after: TimeDelta| {
            let caller = accounts.authenticate(&token, signed_in + after).await;
            caller.unwrap().is_some()
        };
        let almost = IDLE - TimeDelta::days(1);
        assert!(alive(almost).await);
        assert!(alive(almost * 2).await);
        assert!(!alive(almost * 2 + IDLE).await);
    }

    /// The use a display connection records each day is recorded only while its sign-in
    /// stands: one already idle past its lifetime stays ended.
    #[tokio::test]
    async fn a_display_connections_daily_use_revives_no_idle_sign_in() {
        let data = tempfile::tempdir().unwrap();
        let accounts = accounts(data.path());
        account(&accounts, "alice", Role::User).await;
        let (token, _) = accounts.sign_in("alice", password("alice")).await.unwrap();
        let caller = accounts.authenticate(&token, Utc::now()).await.unwrap();
        let later = Utc::now() + IDLE + TimeDelta::days(1);
        assert!(!accounts.used(caller.unwrap().sign_in, later).await.unwrap());
        assert!(
            accounts
                .authenticate(&token, later)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// Another account naming a sign-in's number to end it is refused, and cuts none of
    /// the display connections that sign-in admitted.
    #[tokio::test]
    async fn ending_another_accounts_sign_in_cuts_nothing() {
        use axum::http::{Method, StatusCode, header::AUTHORIZATION};
        let hosted = Hosted::start().await;
        account(&hosted.app.accounts, "bob", Role::User).await;
        let token = hosted.token("alice").await;
        let header = (AUTHORIZATION, format!("Bearer {token}"));
        let alice = hosted.display(std::slice::from_ref(&header)).await.unwrap();
        let parsed = Token::parse(&token).unwrap();
        let signed_in = hosted.app.accounts.authenticate(&parsed, Utc::now()).await;
        let id = serde_json::to_string(&signed_in.unwrap().unwrap().sign_in).unwrap();
        let bob = [hosted.bearer("bob").await];
        let path = format!("/api/v1/sign-ins/{id}");
        let ending = crate::http::tests::answered(&hosted.app, Method::DELETE, &path, &bob, None);
        assert_eq!(ending.await.status, StatusCode::NOT_FOUND);
        bounded(alice.call(skyhook_display::List::newest()))
            .await
            .unwrap();
    }

    /// A sign-in let go of as idle, as the next sign-in does, ends its display
    /// connection, a stream it observes with it.
    #[tokio::test]
    async fn a_sign_in_let_go_as_idle_ends_its_connection() {
        use skyhook_display::{List, Opening, Refusal};
        let hosted = Hosted::start().await;
        let token = hosted.token("alice").await;
        let header = (AUTHORIZATION, format!("Bearer {token}"));
        let ending = hosted.display(std::slice::from_ref(&header)).await.unwrap();
        let other = hosted.connect("alice").await;
        let viewer = crate::sessions::tests::chat(&other, None).await;
        let session = viewer.facts().id;
        let watching = bounded(ending.open(Opening::resume(session, Attended)))
            .await
            .unwrap();
        let mut updates = bounded(watching.observe()).await.unwrap().updates;
        let hash = Token::parse(&token).unwrap().hash();
        let aged = hosted.app.layers.system.write(move |db| {
            let sql = "UPDATE sign_in SET used = 0 WHERE token_hash = ?1";
            db.execute(sql, params![hash])
        });
        assert_eq!(aged.await.unwrap(), 1);
        hosted
            .app
            .accounts
            .sign_in("root", password("root"))
            .await
            .unwrap();
        bounded(async { while updates.recv().await.is_ok() {} }).await;
        assert_eq!(
            bounded(ending.call(List::newest())).await.err(),
            Some(Refusal::SignedOut)
        );
    }
}
