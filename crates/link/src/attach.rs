//! A running daemon's file in its user's runtime directory, by which a command line of
//! that user on the same computer finds the server the daemon serves and the key the
//! server knows the machine by, and attaches to that server with that key. A command line
//! may also be named any daemon's file, as root can name another user's.
//!
//! The file holds the server's URL and the path of the key file, never the key. The
//! daemon holds an exclusive lock on it for as long as it runs and removes it as it
//! exits: a file nobody holds locked is a crashed daemon's. A file is read only where a
//! daemon holds it, and the key it names only where the file's owner owns it and keeps it
//! from everyone else, so that no file can point a command line at another user's key.

use std::{
    fs::{self, TryLockError},
    io::{self, Read as _},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use skyhook_base::hex::Digest;
use skyhook_config::target::MachineName;
use skyhook_worker::fs::{CommitMode, OpenFile, PermissionPolicy, StagedFile};

use crate::{
    connector::admit,
    dial::Dial,
    endpoint::{Endpoint, InvalidServerUrl, Purpose, ServerUrl},
    handshake::Unadmitted,
    identity::{Identity, KeyError, PublicKey},
    socket::{Messages, messages, send},
    tether::Offer,
};

/// What a daemon's file holds, and nothing else.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    /// The server's URL, as the daemon was configured with it.
    server: String,
    /// The daemon's key file, as an absolute path.
    key: PathBuf,
}

/// The most bytes a daemon's file holds.
const RECORD_BYTES: u64 = 64 * 1024;

/// Skyhook's directory in the runtime directory `runtime`, where a daemon's file is
/// staged before it takes its place.
fn staging(runtime: &Path) -> PathBuf {
    runtime.join("skyhook")
}

/// The directory of the daemons' files in the runtime directory `runtime`, each named
/// by its daemon's public key.
fn daemons(runtime: &Path) -> PathBuf {
    staging(runtime).join("daemons")
}

/// The runtime directory of this process's user, where its daemons keep their files and
/// its command lines look for them: `$XDG_RUNTIME_DIR`, if it has one.
pub fn runtime() -> Option<PathBuf> {
    runtime_of(std::env::var_os("XDG_RUNTIME_DIR"))
}

/// The runtime directory `named` names, where it is this process's user's: an absolute path
/// of a directory that user owns, as the XDG specification requires of it. Any other is
/// none, whoever runs this, so no process reads or writes another user's daemons' files as
/// its own.
pub fn runtime_of(named: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let named = PathBuf::from(named?);
    let found = fs::symlink_metadata(&named).ok()?;
    // SAFETY: geteuid has no preconditions and does not mutate process state.
    let own = found.uid() == unsafe { libc::geteuid() };
    (named.is_absolute() && found.is_dir() && own).then_some(named)
}

/// A running daemon's file, written and locked for as long as this is kept, and removed
/// as it is dropped.
pub struct Announced {
    /// The file as written, open for as long as its lock is held.
    held: fs::File,
    path: PathBuf,
}

impl Announced {
    /// Tell the command lines of the user whose runtime directory is `runtime` that the
    /// daemon known by `public` serves `server` with the key kept at `key`; none where a
    /// daemon of that key running already tells them.
    pub fn new(
        runtime: &Path,
        public: &PublicKey,
        server: &ServerUrl,
        key: &Path,
    ) -> io::Result<Option<Self>> {
        let directory = daemons(runtime);
        skyhook_worker::fs::private_directory(&directory)?;
        let path = directory.join(public.to_string());
        if opened(&path).is_ok_and(|file| held(&file).unwrap_or(false)) {
            return Ok(None);
        }
        let record = Record {
            server: server.to_string(),
            key: std::path::absolute(key)?,
        };
        let text = serde_json::to_vec(&record).map_err(io::Error::other)?;
        // Staged beside the daemons' files, never among them, and locked before it takes
        // its place, so no command line lists it unwritten or finds it unlocked.
        let staging = staging(runtime);
        let mut staged = StagedFile::create_in(&staging, &path, PermissionPolicy::Private)?;
        let held = staged.as_file().try_clone()?;
        held.try_lock().map_err(io::Error::from)?;
        staged.write(&text)?;
        staged.commit(CommitMode::Replace)?;
        Ok(Some(Self { held, path }))
    }
}

impl Drop for Announced {
    fn drop(&mut self) {
        // Removed before its lock goes with the file, so a daemon starting meanwhile
        // writes its own.
        let _ = fs::remove_file(&self.path);
        let _ = self.held.unlock();
    }
}

/// The regular file at `path`, opened without following a link or waiting on a FIFO or
/// device.
fn opened(path: &Path) -> Result<OpenFile, Problem> {
    let looked = match fs::symlink_metadata(path) {
        Ok(looked) if looked.is_file() => looked,
        Ok(_) => return Err(Problem::NotRegular),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(Problem::Missing),
        Err(error) => return Err(Problem::Read(error)),
    };
    match skyhook_worker::fs::open_as_looked(path, &looked, RECORD_BYTES) {
        Ok(Some(file)) => Ok(file),
        Ok(None) => Err(Problem::NotRegular),
        Err(error) => Err(Problem::Read(io::Error::other(error))),
    }
}

/// Whether a running daemon holds `file` locked; a shared lock taken to tell is let go
/// at once.
fn held(file: &fs::File) -> io::Result<bool> {
    match file.try_lock_shared() {
        Ok(()) => file.unlock().map(|()| false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// A daemon running on this computer, as its file says: the server it serves, and the
/// key the server knows its machine by.
#[derive(Debug)]
pub struct Running {
    /// Its file.
    pub file: PathBuf,
    pub server: ServerUrl,
    key: PathBuf,
    /// The user who owns its file, who must own the key.
    owner: u32,
}

impl Running {
    /// The daemon whose file is at `file`, as a command line is named it.
    pub fn named(file: &Path) -> Result<Self, Unusable> {
        read(file).map_err(|problem| Unusable::Named {
            path: file.to_owned(),
            problem,
        })
    }

    /// The key the server knows the daemon's machine by, as the daemon keeps it.
    pub async fn identity(&self) -> Result<Identity, KeyError> {
        Identity::kept_by(&self.key, self.owner).await
    }

    /// The display connection of a command line, called `name`, attached through
    /// `identity`, the daemon's key, to the daemon's server, which `dial` reaches: it opens
    /// `product`'s sessions and carries the display protocol of version `display`. It is
    /// the command line's one connection, and roots nothing. With it, the name the server
    /// lists the daemon's machine by.
    pub async fn attach(
        &self,
        identity: &Identity,
        name: &str,
        (product, display): (String, u32),
        dial: &impl Dial,
    ) -> Result<(Messages, MachineName), Unadmitted> {
        let endpoint = Endpoint {
            server: &self.server,
            purpose: Purpose::Display,
            protocol: display,
        };
        let admitted = admit(dial, &endpoint, identity, name, None).await?;
        let (mut socket, machine) = (admitted.socket, admitted.name);
        send(&mut socket, &Offer::Machine { product }).await?;
        Ok((messages(socket), machine))
    }
}

/// Why a daemon's file could not be used: one a look through the runtime directory found,
/// or one a command line was named.
#[derive(Debug, thiserror::Error)]
pub enum Unusable {
    #[error("found the daemon's file {}, but it could not be used: {problem}", path.display())]
    Found { path: PathBuf, problem: Problem },
    #[error("the daemon's file {} cannot be used: {problem}", path.display())]
    Named { path: PathBuf, problem: Problem },
}

impl Unusable {
    /// The file.
    pub fn path(&self) -> &Path {
        match self {
            Self::Found { path, .. } | Self::Named { path, .. } => path,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Problem {
    #[error("there is no file there")]
    Missing,
    #[error("it is not a regular file")]
    NotRegular,
    #[error("no running daemon holds it")]
    NotHeld,
    #[error(transparent)]
    Read(io::Error),
    #[error("it holds no daemon's record: {0}")]
    Record(serde_json::Error),
    #[error("its key's path is not absolute")]
    Relative,
    #[error("its server's URL names no server: {0}")]
    Server(InvalidServerUrl),
}

impl Problem {
    /// Whether it says the file is no running daemon's at all, which a look through a
    /// directory of them passes over: one gone as its daemon exits among them.
    fn passed_over(&self) -> bool {
        matches!(self, Self::Missing | Self::NotRegular | Self::NotHeld)
    }
}

/// Every daemon running with a file in the runtime directory `runtime`, or why the file
/// of one could not be used. Only an entry named as a daemon's file is, a public key, is
/// looked at, and one that is no running daemon's file is passed over.
pub fn running(runtime: &Path) -> Vec<Result<Running, Unusable>> {
    let entries = fs::read_dir(daemons(runtime))
        .into_iter()
        .flatten()
        .flatten();
    let named = entries.filter(|entry| {
        let name = entry.file_name();
        name.to_str()
            .is_some_and(|name| Digest::<32>::from_lowercase_hex(name).is_some())
    });
    let read = named.filter_map(|entry| {
        let path = entry.path();
        match read(&path) {
            Ok(running) => Some(Ok(running)),
            Err(problem) if problem.passed_over() => None,
            Err(problem) => Some(Err(Unusable::Found { path, problem })),
        }
    });
    read.collect()
}

/// The daemon whose file is at `path`: a regular file a running daemon holds locked.
fn read(path: &Path) -> Result<Running, Problem> {
    let mut file = opened(path)?;
    if !held(&file).map_err(Problem::Read)? {
        return Err(Problem::NotHeld);
    }
    let owner = file.metadata().map_err(Problem::Read)?.uid();
    let mut text = Vec::new();
    (&mut file)
        .take(RECORD_BYTES)
        .read_to_end(&mut text)
        .map_err(Problem::Read)?;
    let record: Record = serde_json::from_slice(&text).map_err(Problem::Record)?;
    if !record.key.is_absolute() {
        return Err(Problem::Relative);
    }
    let server = record.server.parse().map_err(Problem::Server)?;
    Ok(Running {
        file: path.to_owned(),
        server,
        key: record.key,
        owner,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A running daemon's file is found while the daemon holds it, with the server it
    /// serves and the key it is known by, and as it is named; it is gone once the daemon
    /// is, and a second daemon of the same key writes none while the first runs. Two
    /// daemons' files are both found. A look through the directory passes over whatever is
    /// no running daemon's file, a crashed daemon's, a link, a FIFO, a directory or a file
    /// named as no daemon's though held, while one a command line is named is refused, saying
    /// why, a path where nothing is among them.
    #[tokio::test]
    async fn a_running_daemons_file_is_found_while_it_runs() {
        let home = tempfile::tempdir().unwrap();
        let runtime = home.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        let server: ServerUrl = "https://skyhook.example".parse().unwrap();
        let identity = Identity::generate();
        let key = home.path().join("state").join("daemon.key");
        identity.keep(&key, CommitMode::NoClobber).await.unwrap();
        let public = identity.public_key();

        let announced = Announced::new(&runtime, &public, &server, &key);
        let announced = announced.unwrap().unwrap();
        let again = Announced::new(&runtime, &public, &server, &key).unwrap();
        assert!(again.is_none(), "a second daemon of a key writes nothing");
        let [found] = <[_; 1]>::try_from(running(&runtime)).unwrap();
        let found = found.unwrap();
        assert_eq!(found.server, server);
        let kept = found.identity().await.unwrap();
        assert_eq!(kept.public_key(), public);
        let named = Running::named(&found.file).unwrap();
        assert_eq!(named.server, server);

        let other = Identity::generate().public_key();
        let elsewhere: ServerUrl = "https://elsewhere.example".parse().unwrap();
        let second = Announced::new(&runtime, &other, &elsewhere, &key);
        let second = second.unwrap().unwrap();
        let mut servers: Vec<_> = (running(&runtime).into_iter())
            .map(|found| found.unwrap().server.to_string())
            .collect();
        servers.sort();
        assert_eq!(servers, [elsewhere.to_string(), server.to_string()]);

        drop(announced);
        let directory = daemons(&runtime);
        let (gone, left) = (public.to_string(), other.to_string());
        let (gone, left) = (directory.join(gone), directory.join(left));
        assert!(!gone.exists());
        // A crashed daemon's file, which nobody holds.
        std::fs::copy(&left, &gone).unwrap();
        drop(second);
        let unheld = Running::named(&gone).unwrap_err().to_string();
        assert!(unheld.ends_with("no running daemon holds it"), "{unheld}");
        let keyed = |name: u8| directory.join(format!("{name:02x}").repeat(32));
        std::os::unix::fs::symlink(home.path().join("absent"), keyed(1)).unwrap();
        let fifo = std::ffi::CString::new(keyed(2).into_os_string().into_encoded_bytes());
        // SAFETY: the path is a valid C string, and mkfifo reads it alone.
        assert_eq!(unsafe { libc::mkfifo(fifo.unwrap().as_ptr(), 0o600) }, 0);
        std::fs::create_dir(keyed(3)).unwrap();
        // Held, as a daemon's file is, but named as none.
        let notes = directory.join("notes");
        std::fs::write(&notes, "").unwrap();
        let notes = std::fs::File::open(&notes).unwrap();
        notes.try_lock().unwrap();
        assert!(running(&runtime).is_empty(), "{:?}", running(&runtime));
        let named = |path: &Path| Running::named(path).unwrap_err().to_string();
        let fifo = named(&keyed(2));
        assert_eq!(
            fifo,
            format!(
                "the daemon's file {} cannot be used: it is not a regular file",
                keyed(2).display()
            )
        );
        let absent = named(&keyed(4));
        assert!(absent.ends_with(": there is no file there"), "{absent}");
    }

    /// A runtime directory is this user's own, an absolute path of a directory it owns,
    /// or none: one named relative, one that is no directory, one that does not exist and
    /// one another user owns are none.
    #[test]
    fn a_runtime_directory_is_this_users_own_or_none() {
        let home = tempfile::tempdir().unwrap();
        let own = home.path().join("runtime");
        std::fs::create_dir(&own).unwrap();
        let file = home.path().join("file");
        std::fs::write(&file, "").unwrap();
        let runtime = |path: &Path| runtime_of(Some(path.as_os_str().to_owned()));
        assert_eq!(runtime(&own), Some(own.clone()));
        // The working directory, which is this user's own.
        assert_eq!(runtime(Path::new(".")), None);
        assert_eq!(runtime(&file), None);
        assert_eq!(runtime(&home.path().join("absent")), None);
        // Root's, which no test runs as.
        assert_eq!(runtime(Path::new("/")), None);
        assert_eq!(runtime_of(None), None);
    }
}
