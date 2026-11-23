//! Provider logins in the layers: each kept by the layer whose entry defines its
//! provider, with that entry, and gone with it.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use skyhook::{
    db::{Db, DbError, DbResult, params},
    provider::dialect::{LoginFuture, LoginStore, LoginTurn, SavedLogin},
};
use skyhook_display::{
    AttemptId,
    provider::{ProviderError, ProviderErrorKind::Authentication, model::ProviderName},
};
use tokio::sync::{OwnedMutexGuard, watch};
use zeroize::Zeroizing;

use super::{Ended, Logins, Phase, end};
use crate::{
    account::{AccountId, Asker, Denied, Role},
    layer::Layer,
};

/// Whose turn each layer's login of each provider is: the server's one process is
/// every holder of its stores. A turn is held here only while someone holds or awaits it.
#[derive(Default)]
pub(super) struct Turns(Mutex<HashMap<Entry, Weak<tokio::sync::Mutex<()>>>>);

impl Turns {
    /// The turn of `entry`'s login, held while it is read, refreshed, kept or forgotten.
    pub(super) async fn turn(&self, entry: &Entry) -> OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.0.lock().unwrap();
            turns.retain(|_, turn| turn.strong_count() > 0);
            let held = turns.get(entry).and_then(Weak::upgrade);
            held.unwrap_or_else(|| {
                let turn = Arc::default();
                turns.insert(entry.clone(), Arc::downgrade(&turn));
                turn
            })
        };
        turn.lock_owned().await
    }
}

/// A layer's entry of a provider, which keeps its login: the account whose layer it is,
/// none for the system's, and the provider's name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Entry(Option<AccountId>, ProviderName);

impl Entry {
    pub(super) fn of(layer: Layer, account: AccountId, provider: &ProviderName) -> Self {
        Self(account.owning(layer), provider.clone())
    }

    pub(super) fn owned_by(&self, account: AccountId) -> bool {
        self.0 == Some(account)
    }
}

pub(super) struct Store {
    pub(super) logins: Arc<Logins>,
    pub(super) layer: Layer,
    pub(super) account: AccountId,
    pub(super) keeper: Keeper,
}

/// Who keeps a login: the server, refreshing one its sessions use, or a front end's
/// sign-in, which keeps one only while it is its entry's sign-in under way, its entry
/// is as the sign-in found it, and its asker still may, as the turn keeping it finds.
#[derive(Clone)]
pub(super) enum Keeper {
    Server,
    SignIn(SignIn),
}

/// A sign-in of an entry: who asked, which sign-in of the entry it is, the entry's text
/// as it began, and where it stands.
#[derive(Clone)]
pub(super) struct SignIn {
    pub(super) asker: Asker,
    pub(super) entry: Entry,
    pub(super) id: AttemptId,
    pub(super) revision: String,
    pub(super) phase: Arc<watch::Sender<Phase>>,
}

impl Keeper {
    /// Whether the keeper may still keep `layer`'s login, as `db`, the system store,
    /// holds it now; held while a sign-in may, so that none replaces it meanwhile.
    fn stands<'a>(
        &self,
        logins: &'a Logins,
        db: &Db,
        layer: Layer,
    ) -> Result<Option<impl Sized + 'a>, Failed> {
        let Self::SignIn(sign_in) = self else {
            return Ok(None);
        };
        let account = sign_in.asker.stands(db)??;
        if layer == Layer::System && account.role != Role::Admin {
            return Err(Failed::Denied(Denied::NotAdmin));
        }
        let current = logins.under_way(&sign_in.entry, sign_in.id);
        current.map(Some).ok_or(Failed::Ended)
    }
}

/// A store's failure, which says nothing of what the store holds.
#[derive(Debug, thiserror::Error)]
enum Failed {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("the provider's entry is no longer in its layer")]
    Gone,
    #[error(transparent)]
    Denied(#[from] Denied),
    #[error("another sign-in of the provider began, or its entry changed")]
    Ended,
}

impl From<Failed> for ProviderError {
    fn from(failed: Failed) -> Self {
        match failed {
            Failed::Denied(Denied::SignedOut) => {
                Authentication.error("Your sign-in ended before the login was kept: sign in again")
            }
            Failed::Denied(Denied::NotAdmin) => {
                Authentication.error("Only an admin keeps a login of the system's provider")
            }
            Failed::Denied(Denied::Revoked) => Authentication
                .error("This command line's key was revoked before the login was kept"),
            Failed::Ended => Authentication.error(
                "Another sign-in of the provider began, or its entry changed, before the login \
                 was kept",
            ),
            failed => {
                tracing::error!(error = %failed, "a provider login was not read or kept");
                Authentication.error("The server could not read or keep the provider's login")
            }
        }
    }
}

fn read(db: &Db, owner: Option<AccountId>, provider: &str) -> DbResult<Option<Vec<u8>>> {
    let sql = "SELECT l.body FROM provider_login l \
               JOIN named_entry e ON e.id = l.entry JOIN document d ON d.id = e.document \
               WHERE d.account IS ?1 AND d.product IS NULL \
               AND e.section = 'providers' AND e.name = ?2";
    db.query_row(sql, params![owner, provider], |row| {
        Ok(row.get::<Vec<u8>>(0)?)
    })
}

/// Keep `login` for `owner`'s entry `provider`: a sign-in's where the entry's text is
/// `revision`, a refresh's (no revision) only in place of the login the entry holds;
/// whether it was kept. Entry ids are reused, but only a sign-in makes a login, in the
/// entry's turn, which a refresh holds from its read to its save: a refresh finds the
/// login it read, or none where its entry was deleted, whatever replaced it.
fn write(
    db: &Db,
    owner: Option<AccountId>,
    provider: &str,
    login: &[u8],
    revision: Option<&str>,
) -> DbResult<bool> {
    let sql = "INSERT INTO provider_login (entry, body) SELECT e.id, ?3 FROM named_entry e \
               JOIN document d ON d.id = e.document \
               WHERE d.account IS ?1 AND d.product IS NULL \
               AND e.section = 'providers' AND e.name = ?2 AND (?4 IS NULL OR e.body = ?4) \
               AND (?4 IS NOT NULL OR e.id IN (SELECT entry FROM provider_login)) \
               ON CONFLICT (entry) DO UPDATE SET body = excluded.body";
    let values = params![owner, provider, login.to_vec(), revision];
    Ok(db.execute(sql, values)? == 1)
}

pub(super) fn forget(db: &Db, owner: Option<AccountId>, provider: &str) -> DbResult<()> {
    let sql = "DELETE FROM provider_login WHERE entry IN (SELECT e.id FROM named_entry e \
               JOIN document d ON d.id = e.document \
               WHERE d.account IS ?1 AND d.product IS NULL \
               AND e.section = 'providers' AND e.name = ?2)";
    db.execute(sql, params![owner, provider])?;
    Ok(())
}

impl Store {
    async fn turn(&self, provider: &ProviderName) -> OwnedMutexGuard<()> {
        let entry = Entry::of(self.layer, self.account, provider);
        self.logins.turns.turn(&entry).await
    }

    async fn saved_login(&self, provider: &ProviderName) -> Result<Option<SavedLogin>, Failed> {
        let (name, owner) = (
            provider.as_str().to_owned(),
            self.account.owning(self.layer),
        );
        let read = move |db: &Db| Ok::<_, Failed>(read(db, owner, &name)?);
        let saved = self.logins.layers.system.read(read).await?;
        Ok(saved.map(Zeroizing::new))
    }

    fn held(&self, provider: &ProviderName, turn: OwnedMutexGuard<()>) -> Box<dyn LoginTurn> {
        Box::new(Held {
            logins: self.logins.clone(),
            layer: self.layer,
            account: self.account,
            keeper: self.keeper.clone(),
            provider: provider.clone(),
            _turn: turn,
        })
    }
}

impl LoginStore for Store {
    fn saved<'a>(
        &'a self,
        provider: &'a ProviderName,
    ) -> LoginFuture<'a, Option<(Box<dyn LoginTurn>, SavedLogin)>> {
        Box::pin(async move {
            let turn = self.turn(provider).await;
            let saved = self.saved_login(provider).await?;
            Ok(saved.map(|login| (self.held(provider, turn), login)))
        })
    }

    fn open<'a>(
        &'a self,
        provider: &'a ProviderName,
    ) -> LoginFuture<'a, (Box<dyn LoginTurn>, Option<SavedLogin>)> {
        Box::pin(async move {
            let turn = self.turn(provider).await;
            let saved = self.saved_login(provider).await?;
            Ok((self.held(provider, turn), saved))
        })
    }

    fn remedy(&self, provider: &ProviderName) -> String {
        match self.layer {
            Layer::System => "it is the system's provider, which an admin signs in".to_owned(),
            Layer::User => format!(
                "sign it in on the server: `auth login {provider}` from a tethered command line"
            ),
        }
    }
}

struct Held {
    logins: Arc<Logins>,
    layer: Layer,
    account: AccountId,
    keeper: Keeper,
    provider: ProviderName,
    _turn: OwnedMutexGuard<()>,
}

impl LoginTurn for Held {
    fn save(self: Box<Self>, login: SavedLogin) -> LoginFuture<'static, ()> {
        Box::pin(async move {
            let (layer, keeper, logins) = (self.layer, self.keeper.clone(), self.logins.clone());
            let (provider, owner) = (
                self.provider.as_str().to_owned(),
                self.account.owning(layer),
            );
            let write = move |db: &Db| {
                let _standing = keeper.stands(&logins, db, layer)?;
                let (revision, gone) = match &keeper {
                    Keeper::Server => (None, Failed::Gone),
                    Keeper::SignIn(sign_in) => (Some(sign_in.revision.as_str()), Failed::Ended),
                };
                if !write(db, owner, &provider, &login, revision)? {
                    return Err(gone);
                }
                // In the keeping turn, so that no sign-in begun meanwhile replaces it first.
                if let Keeper::SignIn(sign_in) = &keeper {
                    end(&sign_in.phase, Ended::Kept);
                }
                Ok(())
            };
            Ok(self.logins.layers.system.write(write).await?)
        })
    }
}
