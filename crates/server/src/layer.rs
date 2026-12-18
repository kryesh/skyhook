//! The two layers the server keeps of what the command line reads from a user's home:
//! the system's, its rows in the system store and its skills in the data directory's
//! `skills/`, and each account's own over it, its rows in the system store too and its
//! skills in its directory's `skills/`. Every change to either is made in a turn at the
//! system store, after its caller's leave is checked in that turn.

use std::{
    collections::{HashMap, HashSet},
    io,
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::Deserialize;
use skyhook::db::{Db, DbResult, corrupt, params};
use skyhook_display::{config::Revision, identity::SessionId};
use skyhook_worker::fs::{StagedFile, check_private_directory};

use crate::{
    Error,
    account::{Account, AccountId, Asker},
    store::Database,
};

pub(crate) use skyhook_base::decode::Layer;

const SKILLS: &str = "skills";
pub(crate) const USERS: &str = "users";

/// What a change names of what it saves over, a skill's file or a configuration row, as the
/// turn that makes it reads it: whatever is there, nothing, or what is there at a revision.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Expected {
    Any,
    Absent,
    Revision(Revision),
}

impl Expected {
    pub(crate) fn check(&self, name: impl ToString, now: Option<Revision>) -> Result<(), Error> {
        let holds = match self {
            Self::Any => now.is_some(),
            Self::Absent => now.is_none(),
            Self::Revision(revision) => now.as_ref() == Some(revision),
        };
        if !holds {
            return Err(Error::Stale(name.to_string()));
        }
        Ok(())
    }
}

/// Not a skill name: a layer stages uploads here, outside every skill.
pub(crate) const STAGING: &str = ".skyhook+staging";

/// Stage on the layer's volume. If the layer does not yet exist, its nearest
/// existing ancestor is on that volume and staging creates no account or skill.
pub(crate) fn staging(skills: &Path) -> io::Result<PathBuf> {
    for directory in skills.ancestors() {
        let staging = directory.join(STAGING);
        // Never recreate an account that was deleted during the upload.
        match std::fs::DirBuilder::new().mode(0o700).create(&staging) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                check_private_directory(&staging)?
            }
            Err(error) => return Err(error),
        }
        return Ok(staging);
    }
    Err(io::ErrorKind::NotFound.into())
}

/// Before serving requests, discard unfinished uploads, not a directory supplied
/// with a layer or anything else it holds. A read-only layer still serves reads.
pub(crate) fn abandon_staged(directory: &Path) {
    let staging = directory.join(STAGING);
    if check_private_directory(&staging).is_ok()
        && let Err(error) = StagedFile::discard_in(&staging)
    {
        tracing::warn!(%error, path = %staging.display(), "unfinished uploads could not be removed");
    }
}

pub(crate) struct Layers {
    pub(crate) system: Arc<Database>,
    /// Each skill directory's turn to be changed, read and pushed, by the account whose
    /// layer it is of, none for the system's, and its name: what is pushed of it is
    /// pushed in the order it was changed, and directories apart are changed side by side.
    pub(crate) changing: crate::turns::Turns<(Option<AccountId>, String)>,
    skills: PathBuf,
    /// Each account's skills and sessions, in a directory named by its id.
    users: PathBuf,
}

impl Layers {
    pub(crate) fn new(system: Arc<Database>, data: &Path) -> Self {
        Self {
            system,
            changing: crate::turns::Turns::default(),
            skills: data.join(SKILLS),
            users: data.join(USERS),
        }
    }

    /// The directory of the account `account`'s skills and sessions: named by its id,
    /// which no later account is given, and never by anything a request says.
    fn directory(&self, account: AccountId) -> PathBuf {
        self.users.join(account.0.to_string())
    }

    pub(crate) fn skills(&self, layer: Layer, account: AccountId) -> PathBuf {
        match layer {
            Layer::System => self.skills.clone(),
            Layer::User => self.directory(account).join(SKILLS),
        }
    }

    /// Where `account`'s sessions keep job output too large for a journal: inside the
    /// account's directory, which it goes with.
    pub(crate) fn spill(&self, account: AccountId) -> PathBuf {
        self.directory(account).join("spill")
    }

    pub(crate) fn sessions(&self, account: AccountId) -> PathBuf {
        self.directory(account).join("sessions")
    }

    /// Make the directory of `account`'s sessions, and the account's directory, for the
    /// server's user alone where they are not there. A turn at the system store that
    /// finds the account standing calls it, so nothing makes them once the account is
    /// deleted.
    pub(crate) fn make_sessions(&self, account: AccountId) -> Result<(), Error> {
        created(&self.sessions(account))
    }

    /// Run `work` in a turn at the system store, in one transaction, once `asker` is
    /// found to stand there, with the account it stands for and the system store.
    pub(crate) async fn turn<T: Send + 'static>(
        &self,
        asker: impl Into<Asker>,
        work: impl FnOnce(&Account, &Db) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        self.turn_told(asker, work, |worked| worked).await
    }

    /// [`turn`](Self::turn), then `told` with what it committed, as
    /// [`Database::write_told`](crate::store::Database::write_told) tells it.
    pub(crate) async fn turn_told<T, U: Send + 'static>(
        &self,
        asker: impl Into<Asker>,
        work: impl FnOnce(&Account, &Db) -> Result<T, Error> + Send + 'static,
        told: impl FnOnce(T) -> U + Send + 'static,
    ) -> Result<U, Error> {
        let asker = asker.into();
        let turn = move |db: &Db| work(&asker.stands(db)??, db);
        self.system.write_told(turn, told).await
    }

    /// The account's deletion has committed. Its number is never reused, and its
    /// deletion mark stands until the directory is gone, even across a restart.
    pub(crate) async fn forget(&self, account: AccountId) -> DbResult<()> {
        if removed(&self.directory(account)).await.is_err() {
            return Ok(());
        }
        let clear = move |db: &Db| {
            let sql = "DELETE FROM account_deleting WHERE account = ?1";
            db.execute(sql, params![account]).map(drop)
        };
        self.system.write(clear).await?;
        tracing::info!(account = account.0, "removed the account's directory");
        Ok(())
    }

    /// Finish marked account deletions and report unrecorded data. A restored store
    /// may predate whole accounts: reserve their numbers before serving requests.
    pub(crate) async fn recover(
        self: &Arc<Self>,
        recorded: HashMap<AccountId, HashSet<SessionId>>,
    ) -> DbResult<()> {
        let marked = |db: &Db| {
            db.query("SELECT account FROM account_deleting", params![], |row| {
                Ok(AccountId(row.get(0)?))
            })
        };
        let deleting = HashSet::from_iter(self.system.read(marked).await?);
        for &account in &deleting {
            self.forget(account).await?;
        }
        let layers = self.clone();
        let inspect = move || layers.unrecorded(&recorded, &deleting);
        let retained = skyhook_base::blocking(inspect).await.inspect_err(|error| {
            tracing::error!(
                path = %self.users.display(), %error,
                "the accounts' directories could not be listed"
            );
        })?;
        if retained > 0 {
            self.system
                .write(move |db| {
                    let sql =
                        "UPDATE sqlite_sequence SET seq = max(seq, ?1) WHERE name = 'account'";
                    if db.execute(sql, params![retained])? == 0 {
                        return Err(corrupt("missing account sequence"));
                    }
                    Ok(())
                })
                .await?;
        }
        Ok(())
    }

    /// Discard unfinished uploads, report unmatched directories and return the highest
    /// account number to reserve.
    /// Only the top-level listing has to succeed: session ids are random, not sequential.
    fn unrecorded(
        &self,
        recorded: &HashMap<AccountId, HashSet<SessionId>>,
        deleting: &HashSet<AccountId>,
    ) -> std::io::Result<i64> {
        abandon_staged(&self.skills);
        abandon_staged(&self.users);
        let mut highest = 0;
        entries(&self.users, |name, entry| {
            let Ok(id) = name.parse::<i64>() else { return };
            if name != id.to_string() {
                return;
            }
            let account = AccountId(id);
            if let Some(sessions) = recorded.get(&account) {
                abandon_staged(&entry.path());
                abandon_staged(&entry.path().join(SKILLS));
                for path in [self.sessions(account), self.spill(account)] {
                    report_sessions(&path, sessions);
                }
            } else if !deleting.contains(&account) {
                tracing::warn!(
                    path = %entry.path().display(), "retained an unrecorded account directory"
                );
                highest = highest.max(id);
            }
        })?;
        Ok(highest)
    }
}

fn report_sessions(path: &Path, recorded: &HashSet<SessionId>) {
    let listed = entries(path, |name, entry| {
        if let Ok(session) = name.parse::<SessionId>()
            && !recorded.contains(&session)
        {
            tracing::warn!(
                path = %entry.path().display(), "retained an unrecorded session or spill directory"
            );
        }
    });
    if let Err(error) = listed {
        tracing::warn!(path = %path.display(), %error, "sessions' files could not be listed");
    }
}

fn entries(path: &Path, mut visit: impl FnMut(&str, &std::fs::DirEntry)) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str() {
            visit(name, &entry);
        }
    }
    Ok(())
}

/// Remove a marked account's or session's directory. An earlier attempt may
/// already have removed it without clearing the mark.
pub(crate) async fn removed(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_dir_all(path).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            tracing::error!(
                path = %path.display(), %error,
                "a directory marked for deletion was not removed"
            );
            Err(error)
        }
        _ => Ok(()),
    }
}

/// Make `directory`, an account's, for the server's user alone.
fn created(directory: &Path) -> Result<(), Error> {
    skyhook_worker::fs::private_directory(directory).map_err(|unprivate| Error::Unmade {
        path: directory.to_owned(),
        source: unprivate.into(),
    })
}
