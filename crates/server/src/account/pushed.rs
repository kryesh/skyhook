//! What a display connection's subscription to accounts holds, and what it is pushed as
//! they change.

use std::sync::Arc;

use skyhook::db::{Db, DbError, DbResult};
use skyhook_display::{
    Missed,
    accounts::{AccountDelta, AccountRecord, AccountsPush, Role},
};
use tokio::sync::broadcast::{self, error::RecvError};

use super::{Account, AccountChange, AccountId, Accounts, Asker, Denied};
use crate::{notices::Notices, store::Database};

/// Which accounts a subscription holds: every one for an admin's, and its own alone for
/// any other.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Seen {
    Every,
    Own,
}

impl Seen {
    fn of(role: Role) -> Self {
        match role {
            Role::Admin => Self::Every,
            Role::User => Self::Own,
        }
    }
}

/// What a subscription holds, read in one snapshot: which accounts, their records, and the
/// changes pushed after that snapshot of those it holds.
struct Held {
    seen: Seen,
    accounts: Vec<AccountRecord>,
    changes: broadcast::Receiver<AccountChange>,
}

/// A connection's subscription to accounts, after what it held first. It keeps no record.
pub(crate) struct Following {
    db: Arc<Database>,
    notices: Arc<Notices>,
    asker: Asker,
    own: AccountId,
    seen: Seen,
    changes: broadcast::Receiver<AccountChange>,
    /// Set once what it holds is to be read afresh, before anything else.
    lagged: bool,
}

impl Accounts {
    /// Subscribe as `asker`, which asks as the account `own`, to the accounts it may see:
    /// each as it stands between two commits, and what changes of them from there, unless
    /// it may no longer ask.
    pub(crate) async fn follow(
        &self,
        asker: Asker,
        own: AccountId,
    ) -> DbResult<Result<(Vec<AccountRecord>, Following), Denied>> {
        let (db, notices) = (self.db.clone(), self.notices.clone());
        let held = held(&db, &notices, asker, own).await?;
        Ok(held.map(|held| {
            let following = Following {
                db,
                notices,
                asker,
                own,
                seen: held.seen,
                changes: held.changes,
                lagged: false,
            };
            (held.accounts, following)
        }))
    }
}

/// What `asker`, which asks as `own`, holds of the accounts, read in a snapshot pinned
/// between two commits, unless it may no longer ask: an admin follows every account's
/// changes, any other subscription its own account's alone.
async fn held(
    db: &Database,
    notices: &Arc<Notices>,
    asker: Asker,
    own: AccountId,
) -> DbResult<Result<Held, Denied>> {
    let notices = notices.clone();
    let followed = move || notices.accounts(own);
    let read = move |db: &Db, (owns, every)| {
        let account = match asker.stands(db)? {
            Ok(account) => account,
            Err(denied) => return Ok::<_, DbError>(Err(denied)),
        };
        let seen = Seen::of(account.role);
        let (accounts, changes) = match seen {
            Seen::Every => (Account::every(db)?, every),
            Seen::Own => (vec![account], owns),
        };
        let accounts = accounts.iter().map(Account::record).collect();
        Ok(Ok(Held {
            seen,
            accounts,
            changes,
        }))
    };
    db.read_pinned(followed, read).await
}

impl Following {
    /// What is pushed next, once an account it holds changed. One that fell behind, or
    /// whose own role changed which accounts it holds, reads them afresh and yields them
    /// as lagged; refused that, it ends as lagged. Cancelling it loses nothing.
    pub(crate) async fn next(&mut self) -> Result<AccountsPush, Missed> {
        loop {
            if self.lagged {
                let held = held(&self.db, &self.notices, self.asker, self.own).await;
                let Ok(Ok(held)) = held else {
                    return Err(Missed::Lagged);
                };
                (self.seen, self.changes, self.lagged) = (held.seen, held.changes, false);
                return Ok(AccountsPush::Lagged(held.accounts));
            }
            let AccountChange { account, delta } = match self.changes.recv().await {
                Ok(change) => change,
                Err(RecvError::Lagged(_)) => {
                    self.lagged = true;
                    continue;
                }
                Err(RecvError::Closed) => return Err(Missed::Disconnected),
            };
            if let AccountDelta::Upsert(record) = &delta
                && account == self.own
                && Seen::of(record.role) != self.seen
            {
                self.lagged = true;
                continue;
            }
            return Ok(AccountsPush::Changed(delta));
        }
    }
}
