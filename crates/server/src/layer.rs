//! The two layers the server keeps of what the command line reads from a user's home:
//! the system's, its rows in the system store and its skills in the data directory's
//! `skills/`, and each account's own over it, its rows in the system store too and its
//! skills in its directory's `skills/`. Every change to either is made in a turn at the
//! system store, after its caller's leave is checked in that turn.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use skyhook::db::{Db, DbError, params};

use crate::{
    Error,
    account::{Account, AccountId, Asker},
    store::Database,
};

pub(crate) use skyhook_base::decode::Layer;

const SKILLS: &str = "skills";

/// Where a file is staged, in the data directory, before a change commits it into a
/// layer's skills: inside no skill, so a skill's directory holds only what was committed.
const STAGING: &str = "staging";

#[derive(Debug, thiserror::Error)]
#[error(
    "the skills directory {} is on another filesystem than the data directory {}: keep the \
     system's skills on the data directory's own volume",
    skills.display(), data.display()
)]
pub struct Apart {
    skills: PathBuf,
    data: PathBuf,
}

/// Fail unless the system's skills, if the data directory `data` holds any, are on its
/// filesystem: a file staged in the data directory is committed into a skill by a rename,
/// which crosses none.
pub(crate) fn skills_beside(data: &Path) -> Result<(), Apart> {
    use std::os::unix::fs::MetadataExt as _;
    let skills = data.join(SKILLS);
    let device = |path: &Path| std::fs::metadata(path).map(|found| found.dev());
    match (device(data), device(&skills)) {
        (Ok(data_device), Ok(skills_device)) if data_device != skills_device => Err(Apart {
            skills,
            data: data.to_owned(),
        }),
        _ => Ok(()),
    }
}

/// Remove what an earlier run staged in the data directory `data` and did not commit:
/// nothing is staged before the server starts.
pub(crate) fn abandon_staged(data: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(data.join(STAGING)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

pub(crate) struct Layers {
    pub(crate) system: Arc<Database>,
    skills: PathBuf,
    /// Each account's skills and sessions, in a directory named by its id.
    users: PathBuf,
    staging: PathBuf,
}

impl Layers {
    pub(crate) fn new(system: Arc<Database>, data: &Path) -> Self {
        Self {
            system,
            skills: data.join(SKILLS),
            users: data.join("users"),
            staging: data.join(STAGING),
        }
    }

    /// Where a change stages a file for a layer's skills, on their filesystem.
    pub(crate) fn staging(&self) -> &Path {
        &self.staging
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
        let asker = asker.into();
        let turn = move |db: &Db| work(&asker.stands(db)??, db);
        self.system.write(turn).await
    }

    /// Remove the directory of each of `accounts`, its skills and sessions, that the
    /// system store holds no account of. An account's record goes first and its
    /// directory after, so no account is ever left without its data; the check is a turn
    /// at the system store, which begins only once a turn deleting one of them has ended,
    /// and an id is never given twice, so no later account's directory is removed.
    pub(crate) async fn forget(&self, accounts: Vec<AccountId>) -> Result<(), DbError> {
        let gone = self
            .system
            .write(move |db| {
                let held = |account: &AccountId| {
                    let sql = "SELECT 1 FROM account WHERE id = ?1";
                    db.query_row(sql, params![account.0], |_| Ok(()))
                };
                let mut gone = Vec::new();
                for account in accounts {
                    if held(&account)?.is_none() {
                        gone.push(account);
                    }
                }
                Ok::<_, DbError>(gone)
            })
            .await?;
        for account in gone {
            let directory = self.directory(account);
            match skyhook_base::blocking(move || std::fs::remove_dir_all(directory)).await {
                Ok(()) => tracing::info!(account = account.0, "removed the account's directory"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::error!(
                    account = account.0, %error,
                    "the directory of a deleted account was not removed"
                ),
            }
        }
        Ok(())
    }

    /// [Forget](Self::forget) what the data directory holds of every account the system
    /// store no longer has, as a server that stopped before removing it left it.
    pub(crate) async fn forget_deleted(&self) -> Result<(), DbError> {
        let users = self.users.clone();
        let listed = skyhook_base::blocking(move || {
            let names = std::fs::read_dir(users)?.map(|entry| Ok(entry?.file_name()));
            names.collect::<std::io::Result<Vec<_>>>()
        });
        let held = match listed.await {
            Ok(names) => names,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                tracing::warn!(%error, "the accounts' directories could not be listed");
                Vec::new()
            }
        };
        let ids = held.iter().filter_map(|name| name.to_str()?.parse().ok());
        self.forget(ids.map(AccountId).collect()).await
    }
}

/// Make `directory`, an account's, for the server's user alone.
fn created(directory: &Path) -> Result<(), Error> {
    skyhook_worker::fs::private_directory(directory).map_err(|unprivate| Error::Unmade {
        path: directory.to_owned(),
        source: unprivate.into(),
    })
}
