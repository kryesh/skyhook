//! Where the logins a host's `auth` commands make are kept: the store a provider entry's
//! home names, and the one the library keeps itself, private files in a directory.

use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use futures_util::future::BoxFuture;
use skyhook_worker::fs::{AtomicWriteStage, CommitMode, PermissionPolicy, StagedFile, Unprivate};
use zeroize::Zeroizing;

use skyhook_display::provider::{
    ProviderError,
    ProviderErrorKind::{Authentication, Unavailable},
    model::ProviderName,
};

pub type LoginFuture<'a, T> = BoxFuture<'a, Result<T, ProviderError>>;

/// A provider's login as its dialect writes it, which only the dialect reads.
pub type SavedLogin = Zeroizing<Vec<u8>>;

/// The turn of whoever holds a provider's saved login: nobody else reads it to refresh
/// it, or changes it, until the turn is saved or dropped.
pub trait LoginTurn: Send {
    /// Keep `login` as the provider's, ending the turn.
    fn save(self: Box<Self>, login: SavedLogin) -> LoginFuture<'static, ()>;
}

/// Where a host keeps the logins of the providers its entries define, by provider name.
pub trait LoginStore: Send + Sync + 'static {
    /// `provider`'s saved login, under its turn; none where nothing is saved, which
    /// creates nothing.
    fn saved<'a>(
        &'a self,
        provider: &'a ProviderName,
    ) -> LoginFuture<'a, Option<(Box<dyn LoginTurn>, SavedLogin)>>;

    /// `provider`'s turn, with what is saved, for a login about to save one.
    fn open<'a>(
        &'a self,
        provider: &'a ProviderName,
    ) -> LoginFuture<'a, (Box<dyn LoginTurn>, Option<SavedLogin>)>;

    /// `provider`'s saved login as it is now, read with no turn taken, by a reader that
    /// changes nothing; none where nothing is saved, which creates nothing.
    fn peek<'a>(&'a self, provider: &'a ProviderName) -> LoginFuture<'a, Option<SavedLogin>>;

    /// Whether its host follows what it keeps, telling its front ends as a login is kept
    /// or forgotten, so that what they are offered may follow which providers are signed
    /// in.
    fn followed(&self) -> bool {
        false
    }

    /// What a person does about `provider`'s missing login, following "is not logged
    /// in; ".
    fn remedy(&self, _provider: &ProviderName) -> String {
        "its host keeps no login for it".to_owned()
    }
}

const MAX_STORE_BYTES: u64 = 1024 * 1024;
/// The longest provider name that is a file name beside `.json` or `.lock`.
const MAX_NAME_BYTES: usize = 250;
const LOCK_TIMEOUT: Duration = Duration::from_secs(60);
const LOCK_POLL: Duration = Duration::from_millis(25);

/// Logins kept in a directory private to its owner: one file per provider, and the lock
/// every process holds while it reads, refreshes or writes that file.
pub(super) struct Directory(pub(super) PathBuf);

/// One provider's login file and its lock, named after the provider.
#[derive(Clone)]
struct Files {
    directory: PathBuf,
    store: PathBuf,
    lock: PathBuf,
}

/// A provider name no login file can carry.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "provider `{0}` cannot name a credentials file; use a name without NUL of at most {MAX_NAME_BYTES} bytes"
)]
pub struct UnfileableName(ProviderName);

impl From<UnfileableName> for ProviderError {
    fn from(error: UnfileableName) -> Self {
        Authentication.error(error.to_string())
    }
}

impl Files {
    /// Provider names hold no `/`, so each is one file name once it fits the file
    /// system's limit beside its extension.
    fn new(directory: PathBuf, provider: &ProviderName) -> Result<Self, UnfileableName> {
        let name = provider.as_str();
        if name.len() > MAX_NAME_BYTES || name.contains('\0') {
            return Err(UnfileableName(provider.clone()));
        }
        Ok(Self {
            store: directory.join(format!("{provider}.json")),
            lock: directory.join(format!("{provider}.lock")),
            directory,
        })
    }
}

/// A file's login, its lock held.
struct Held {
    files: Files,
    _lock: File,
}

impl LoginTurn for Held {
    fn save(self: Box<Self>, login: SavedLogin) -> LoginFuture<'static, ()> {
        Box::pin(blocking(move || write(&self.files, &login)))
    }
}

impl LoginStore for Directory {
    fn saved<'a>(
        &'a self,
        provider: &'a ProviderName,
    ) -> LoginFuture<'a, Option<(Box<dyn LoginTurn>, SavedLogin)>> {
        let files = Files::new(self.0.clone(), provider);
        Box::pin(blocking(move || {
            let files = files?;
            let Some(lock) = lock_saved(&files)? else {
                return Ok(None);
            };
            let Some(login) = read(&files)? else {
                return Ok(None);
            };
            let held: Box<dyn LoginTurn> = Box::new(Held { files, _lock: lock });
            Ok(Some((held, login)))
        }))
    }

    fn open<'a>(
        &'a self,
        provider: &'a ProviderName,
    ) -> LoginFuture<'a, (Box<dyn LoginTurn>, Option<SavedLogin>)> {
        let files = Files::new(self.0.clone(), provider);
        Box::pin(blocking(move || {
            let files = files?;
            private_directory(&files.directory)?;
            let lock = lock(&files)?;
            let login = read(&files)?;
            let held: Box<dyn LoginTurn> = Box::new(Held { files, _lock: lock });
            Ok((held, login))
        }))
    }

    /// A save replaces the file whole (`write`), so a read without the lock reads one of
    /// them.
    fn peek<'a>(&'a self, provider: &'a ProviderName) -> LoginFuture<'a, Option<SavedLogin>> {
        let files = Files::new(self.0.clone(), provider);
        Box::pin(blocking(move || read(&files?)))
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ProviderError> + Send + 'static,
) -> Result<T, ProviderError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| Authentication.error("Skyhook credential storage task failed"))?
}

/// Lock the store where logins are saved; nothing is created where none are. A saved
/// file whose lock is missing, as a restore may leave it, gets one.
fn lock_saved(files: &Files) -> Result<Option<File>, ProviderError> {
    match fs::symlink_metadata(&files.directory) {
        Ok(_) => private_directory(&files.directory)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Authentication.error("Cannot inspect Skyhook credential directory")),
    }
    match fs::symlink_metadata(&files.store) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Authentication.error("Cannot inspect Skyhook credentials")),
    }
    lock(files).map(Some)
}

// OS locking is performed in spawn_blocking, never on a Tokio worker. Bounded
// try-lock polling also bounds the lifetime of a cancelled blocking operation.
fn lock(files: &Files) -> Result<File, ProviderError> {
    let lock = private_open(&files.lock, true)
        .map_err(|_| Authentication.error("Cannot open Skyhook credential lock"))?;
    let start = std::time::Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(fs::TryLockError::Error(_)) => {
                return Err(Authentication.error("Cannot lock Skyhook credentials"));
            }
            Err(fs::TryLockError::WouldBlock) if start.elapsed() >= LOCK_TIMEOUT => {
                let unavailable = Unavailable;
                return Err(unavailable.error("Cannot acquire Skyhook credential lock; try again"));
            }
            Err(fs::TryLockError::WouldBlock) => std::thread::sleep(LOCK_POLL),
        }
    }
}

fn private_directory(directory: &Path) -> Result<(), ProviderError> {
    skyhook_worker::fs::private_directory(directory).map_err(|unprivate| match unprivate {
        Unprivate::Shared => Authentication.error(format!(
            "Skyhook credential directory {} must be private to its owner (chmod 700)",
            directory.display()
        )),
        Unprivate::At(_) => Authentication.error("Cannot create Skyhook credential directory"),
    })
}

fn private_open(path: &Path, create: bool) -> std::io::Result<File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut options = OpenOptions::new();
    options.read(true).write(create).create(create);
    options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    let file = options.open(path)?;
    let metadata = skyhook_worker::fs::admit_regular(file.metadata()?, u64::MAX)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::PermissionDenied))?;
    if metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

fn read(files: &Files) -> Result<Option<SavedLogin>, ProviderError> {
    let file = match private_open(&files.store, false) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(Authentication
                .error("Cannot read Skyhook credentials; require an owned private regular file"));
        }
    };
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(MAX_STORE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Authentication.error("Cannot read Skyhook credentials"))?;
    if bytes.len() as u64 > MAX_STORE_BYTES {
        return Err(Authentication.error("Skyhook credential file is too large"));
    }
    Ok(Some(bytes))
}

fn write(files: &Files, login: &[u8]) -> Result<(), ProviderError> {
    let mut staged = StagedFile::create(&files.store, PermissionPolicy::Private)
        .map_err(|_| Authentication.error("Cannot create private Skyhook credential file"))?;
    staged
        .write(login)
        .map_err(|_| Authentication.error("Cannot write Skyhook credentials"))?;
    staged
        .commit(CommitMode::Replace)
        .map_err(|failure| match failure.stage {
            AtomicWriteStage::OpenDirectory(_) | AtomicWriteStage::SyncDirectory(_) => {
                Authentication.error("Cannot sync Skyhook credential directory")
            }
            _ => Authentication.error("Cannot atomically save Skyhook credentials"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each provider keeps its own login in a shared directory, private to its owner;
    /// reading creates nothing, and a restore that skips the lock still reads.
    #[tokio::test]
    async fn logins_are_private_files_per_provider() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("credentials");
        let store = Directory(path.clone());
        let (test, other) = ("test".parse().unwrap(), "other".parse().unwrap());
        assert!(store.saved(&test).await.unwrap().is_none());
        assert!(!path.exists());
        let (turn, saved) = store.open(&test).await.unwrap();
        assert!(saved.is_none());
        turn.save(Zeroizing::new(b"login".to_vec())).await.unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path.join("test.json")), 0o600);
        assert_eq!(mode(&path), 0o700);
        let (_, saved) = store.saved(&test).await.unwrap().unwrap();
        assert_eq!(&saved[..], b"login");
        assert!(store.saved(&other).await.unwrap().is_none());
        assert!(!path.join("other.lock").exists());
        fs::remove_file(path.join("test.lock")).unwrap();
        assert!(store.saved(&test).await.unwrap().is_some());
    }

    #[test]
    fn private_store_rejects_symlinks_and_permissive_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir().unwrap();
        let name = |text: String| text.parse::<ProviderName>().unwrap();
        let files = |provider: String| Files::new(temp.path().to_path_buf(), &name(provider));
        assert!(files("a".repeat(MAX_NAME_BYTES)).is_ok());
        assert!(files("a".repeat(MAX_NAME_BYTES + 1)).is_err());
        assert!(files("a\0b".into()).is_err());
        let files = files("test".into()).unwrap();
        let path = files.store.clone();
        let unrelated = temp.path().join("unrelated");
        fs::write(&unrelated, b"DO-NOT-READ").unwrap();
        symlink(&unrelated, &path).unwrap();
        assert!(read(&files).is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"TOP-SECRET").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let err = read(&files).err().unwrap();
        assert!(!format!("{err:?}").contains("TOP-SECRET"));
    }
}
