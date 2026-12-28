//! Filesystem primitives: canonical paths, regular-file reads, entry kinds, and atomic
//! replacement.

mod atomic;
mod guarded;
pub mod live;
pub mod spill;

use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub use atomic::AtomicWriteStage;
pub use atomic::StagedWriter;
pub use atomic::{AtomicWriteError, CommitMode, PermissionPolicy, StagedFile, sync_directory};
pub(crate) use atomic::{
    Contents, WriteError, atomic_write, atomic_write_blocking, rename, replace_with_link,
};
pub use guarded::{
    AsyncFile, OpenFile, open_regular_blocking, open_regular_with_metadata, read_regular,
    read_regular_blocking,
};
pub use guarded::{admit_regular, open_regular, read_to_limit};
pub use guarded::{open_as_looked, unlinked_directory};
pub use guarded::{remove_file_unless_live, remove_tree_unless_live};

/// The SHA-256 of `file` read to its end, failing as a broken pipe once `stopped`, as a
/// read nobody waits for does.
pub fn sha256(mut file: impl io::Read, stopped: impl Fn() -> bool) -> io::Result<[u8; 32]> {
    use sha2::Digest as _;
    let (mut hasher, mut chunk) = (sha2::Sha256::new(), vec![0; crate::op::CHUNK_BYTES]);
    loop {
        if stopped() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        match file.read(&mut chunk)? {
            0 => return Ok(hasher.finalize().into()),
            read => hasher.update(&chunk[..read]),
        }
    }
}

/// This machine's Skyhook cache directory, when its user has a cache directory:
/// `$XDG_CACHE_HOME/skyhook`, else `~/.cache/skyhook`; on Windows `%LOCALAPPDATA%\skyhook`,
/// whose inherited access is the user's alone.
pub fn cache() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let cache = match cfg!(windows) {
        true => PathBuf::from(set("LOCALAPPDATA")?),
        false => match set("XDG_CACHE_HOME") {
            Some(cache) => PathBuf::from(cache),
            None => std::env::home_dir()?.join(".cache"),
        },
    };
    Some(cache.join("skyhook"))
}

/// `path` with a leading `~` read as the home directory, by this machine's rules; none
/// when there is no home directory.
pub(crate) fn expand_home(path: &skyhook_base::path::TargetPath) -> Option<PathBuf> {
    match path.home_relative(skyhook_base::host::Platform::current().os) {
        Some(rest) => {
            let mut expanded = std::env::home_dir()?.into_os_string();
            expanded.push(rest);
            Some(expanded.into())
        }
        None => Some(path.native().to_owned()),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Unprivate {
    /// It exists as something others could have made or can use.
    #[error("not a directory only its user can use")]
    Shared,
    #[error(transparent)]
    At(io::Error),
}

impl From<Unprivate> for io::Error {
    fn from(unprivate: Unprivate) -> Self {
        match unprivate {
            Unprivate::At(error) => error,
            shared => Self::new(io::ErrorKind::PermissionDenied, shared),
        }
    }
}

impl From<Unprivate> for skyhook_base::failure::Fault {
    fn from(unprivate: Unprivate) -> Self {
        match unprivate {
            Unprivate::Shared => Self::NotPrivate,
            Unprivate::At(error) => Self::Os(error.into()),
        }
    }
}

/// Make `directory`, and those missing above it, for its user alone. One already there is
/// used only as this user's own private directory, never a link to another or one others
/// can enter. On Windows a directory takes its parent's inherited access, which in the
/// Skyhook cache directory is the user's alone.
pub fn private_directory(directory: &Path) -> Result<(), Unprivate> {
    let mut create = fs::DirBuilder::new();
    create.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut create, 0o700);
    create.create(directory).map_err(Unprivate::At)?;
    #[cfg(unix)]
    check_private_directory(directory)?;
    Ok(())
}

/// Check an existing directory as [`private_directory`] does, without creating it.
#[cfg(unix)]
pub fn check_private_directory(directory: &Path) -> Result<(), Unprivate> {
    use std::os::unix::fs::MetadataExt as _;
    let found = fs::symlink_metadata(directory).map_err(Unprivate::At)?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let own = found.uid() == unsafe { libc::geteuid() };
    if !(found.is_dir() && own && found.mode() & 0o077 == 0) {
        return Err(Unprivate::Shared);
    }
    Ok(())
}

/// `path` with every link resolved, as [`fs::canonicalize`] finds it, spelled as
/// Windows programs spell it.
pub fn canonical(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).map(plain)
}

/// `path` as Windows programs spell it: a verbatim (`\\?\`) drive or UNC path, as
/// Windows canonicalizes and links name them, without its prefix whenever ordinary
/// parsing reads the plain spelling as the same path. Other paths are unchanged.
pub(crate) fn plain(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(plain) = unverbatim(&path) {
        return plain;
    }
    path
}

#[cfg(windows)]
fn unverbatim(path: &Path) -> Option<PathBuf> {
    use std::path::{Component, Prefix};
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return None;
    };
    let mut plain = PathBuf::from(match prefix.kind() {
        Prefix::VerbatimDisk(drive) => format!("{}:\\", char::from(drive)).into(),
        Prefix::VerbatimUNC(server, share) => {
            let mut root = std::ffi::OsString::from(r"\\");
            for part in [
                server,
                std::ffi::OsStr::new(r"\"),
                share,
                std::ffi::OsStr::new(r"\"),
            ] {
                root.push(part);
            }
            root
        }
        _ => return None,
    });
    for component in components {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => plain.push(name),
            _ => return None,
        }
    }
    // Ordinary parsing drops trailing dots and spaces, reads `/` as a separator and
    // device names such as `NUL` anywhere: the plain spelling must survive it unchanged.
    (std::path::absolute(&plain).ok()?.as_os_str() == plain.as_os_str()).then_some(plain)
}

/// A file of a database this process holds open. Closing a descriptor of it would release
/// SQLite's locks, so nothing but its own connections opens it.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, serde::Deserialize, serde::Serialize,
)]
#[error(
    "this is a database this process holds open; opening it here would release its locks, so read it through the tools that own it"
)]
pub struct LiveDatabase;

/// A filesystem entry's own kind; a symlink is never followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    File,
    Directory,
    Symlink,
    Other,
}

impl From<fs::FileType> for FileKind {
    fn from(kind: fs::FileType) -> Self {
        if kind.is_symlink() {
            Self::Symlink
        } else if kind.is_dir() {
            Self::Directory
        } else if kind.is_file() {
            Self::File
        } else {
            Self::Other
        }
    }
}
