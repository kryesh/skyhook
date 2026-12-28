//! Atomic replacement of a file through a synced staging file.

use std::{
    fs,
    io::{self, Seek as _, Write as _},
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

use super::{
    LiveDatabase,
    guarded::{OpenFile, is_live, reading},
    live::{Identity, Registry, regular},
};
use crate::op::Mode;
use skyhook_base::{
    failure::{Effects, Failure, Fault, Operation, OsError, PathFact, PathRole, Subject},
    files::Expected,
    path::TargetPath,
};

/// The operation owning a failed atomic replacement. A failure at a commit that may have
/// moved its staging file, or at a later stage, must not be treated as proof that the
/// destination is unchanged. The directory stages name the destination's directory, as
/// its machine splits the path.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub enum AtomicWriteStage {
    Prepare,
    InspectDestination,
    CreateStaging,
    WriteStaging,
    SetPermissions,
    SyncStaging,
    /// A commit whose failed move may have changed its destination.
    Commit,
    /// A commit that left its destination as it was: refused before its move, or its
    /// move failed whole.
    Unmoved,
    OpenDirectory(TargetPath),
    SyncDirectory(TargetPath),
}

/// A failed atomic replacement: the stage that failed, and how.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct AtomicWriteError {
    pub stage: AtomicWriteStage,
    pub error: OsError,
}

impl AtomicWriteError {
    fn at(stage: AtomicWriteStage) -> impl Fn(io::Error) -> Self {
        move |error| Self {
            stage: stage.clone(),
            error: error.into(),
        }
    }

    /// This failed atomic replacement of `path`: only a completed rename proves it was
    /// replaced, and a failed commit proves the destination as it was only when it
    /// failed unmoved.
    pub fn failure(self, path: &TargetPath) -> Failure {
        use AtomicWriteStage as Stage;
        let target = || Subject::Path(path.clone());
        let staging = || Subject::StagingFile(path.clone());
        let (operation, subject, effects) = match self.stage {
            Stage::Prepare => (Operation::Prepare, target(), Some(Effects::Unchanged)),
            Stage::InspectDestination => (Operation::Inspect, target(), Some(Effects::Unchanged)),
            Stage::CreateStaging => (Operation::Create, staging(), Some(Effects::Unchanged)),
            Stage::WriteStaging => (Operation::Write, staging(), Some(Effects::Unchanged)),
            Stage::SetPermissions => (
                Operation::SetPermissions,
                staging(),
                Some(Effects::Unchanged),
            ),
            Stage::SyncStaging => (Operation::SyncFile, staging(), Some(Effects::Unchanged)),
            Stage::Commit => (Operation::Rename, target(), None),
            Stage::Unmoved => (Operation::Rename, target(), Some(Effects::Unchanged)),
            Stage::OpenDirectory(directory) => (
                Operation::OpenDirectory,
                Subject::ParentDirectory(directory),
                Some(Effects::DestinationReplaced),
            ),
            Stage::SyncDirectory(directory) => (
                Operation::SyncDirectory,
                Subject::ParentDirectory(directory),
                Some(Effects::DestinationReplaced),
            ),
        };
        let mut failure = Failure::at(operation, subject, Fault::Os(self.error));
        failure.effects = effects;
        if effects == Some(Effects::DestinationReplaced) {
            failure.paths.push(PathFact {
                role: PathRole::Resolved,
                path: path.clone(),
            });
        }
        failure
    }
}

/// Why a replacement through [`atomic_write`] did not complete.
#[derive(Debug)]
pub(crate) enum WriteError {
    Failed(AtomicWriteError),
    /// The path did not hold the digest the write expected, and was left as it was.
    Changed,
}

impl From<AtomicWriteError> for WriteError {
    fn from(error: AtomicWriteError) -> Self {
        Self::Failed(error)
    }
}

impl WriteError {
    /// This replacement of `path` through [`atomic_write`], which did not complete.
    pub(crate) fn failure(self, path: &TargetPath) -> Failure {
        match self {
            Self::Failed(error) => error.failure(path),
            Self::Changed => Failure::unchanged(Operation::Write, path, Fault::Changed),
        }
    }
}

/// Check the descriptor reached by opening a destination that named a regular file.
/// A rename may have substituted a link or a live database's file: park that database's
/// descriptor before rejecting a different identity. Hash under the registry's lock,
/// so every commit and database open in the process waits for the read.
fn check_digest(
    registry: &mut Registry,
    named: Identity,
    file: fs::File,
    digest: [u8; 32],
) -> Result<(), WriteError> {
    use super::live::{Descriptor, Probe, Reached};
    let inspect = AtomicWriteError::at(AtomicWriteStage::InspectDestination);
    // Closed under the lock when its file is unknown, as a guarded open's is.
    let reached = Descriptor::inspect(&file).map_err(&inspect)?;
    let probe = Probe {
        file: Some(Reached {
            identity: reached.identity,
            aliased: true,
        }),
        directory: None,
        name: None,
    };
    let file = registry.admit(&probe, file).ok_or(WriteError::Changed)?;
    if reached.identity != named {
        return Err(WriteError::Changed);
    }
    let length = reached.metadata(&file).map_err(&inspect)?.len();
    if !hashes_to(&file, length, digest).map_err(inspect)? {
        return Err(WriteError::Changed);
    }
    Ok(())
}

/// Whether `file`, `length` bytes long as it opened, holds content of `digest`, hashed
/// only as far as one byte past `length`: one that grew meanwhile is judged changed,
/// however long it grows.
fn hashes_to(file: impl io::Read, length: u64, digest: [u8; 32]) -> io::Result<bool> {
    let mut bounded = io::Read::take(file, length + 1);
    let hashed = super::sha256(&mut bounded, || false)?;
    Ok(bounded.limit() > 0 && hashed == digest)
}

impl From<AtomicWriteError> for io::Error {
    fn from(error: AtomicWriteError) -> Self {
        io::Error::from(&error.error)
    }
}

/// Who may access a staged file once it is committed, as unix permissions. Windows has
/// no such permissions: there every policy is the same, the file taking its directory's
/// inherited access control and no attributes of the destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub enum PermissionPolicy {
    /// Ordinary creation (0o666 less umask), keeping an existing destination's permissions.
    Inherit,
    /// Owner read and write only (0o600), whatever the destination had.
    Private,
}

impl PermissionPolicy {
    pub fn private(self) -> bool {
        self != Self::Inherit
    }
}

/// How a commit treats an existing destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitMode {
    Replace,
    NoClobber,
}

/// What a staging file's name starts and ends with.
const STAGING_PREFIX: &str = ".skyhook-";
const STAGING_SUFFIX: &str = ".tmp";

/// A staging file that atomically becomes its destination on commit. Dropping it
/// uncommitted removes the staging file.
pub struct StagedFile {
    file: tempfile::NamedTempFile,
    destination: PathBuf,
    directory: PathBuf,
    permissions: Option<fs::Permissions>,
}

impl StagedFile {
    /// Discard staging files left after a crash in a dedicated staging directory.
    /// The caller must hold exclusive use of the directory.
    pub fn discard_in(staging: &Path) -> io::Result<()> {
        for entry in fs::read_dir(staging)? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str()
                && name.starts_with(STAGING_PREFIX)
                && name.ends_with(STAGING_SUFFIX)
                && entry.file_type()?.is_file()
            {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    /// A staging file beside `destination`.
    pub fn create(destination: &Path, policy: PermissionPolicy) -> Result<Self, AtomicWriteError> {
        let directory = destination
            .parent()
            .ok_or_else(|| io::Error::other("path has no parent"))
            .map_err(AtomicWriteError::at(AtomicWriteStage::Prepare))?;
        Self::create_in(directory, destination, policy)
    }

    /// A staging file in the directory `staging`, which is on `destination`'s filesystem
    /// and is not its directory: the destination's directory never holds a write in flight.
    pub fn create_in(
        staging: &Path,
        destination: &Path,
        policy: PermissionPolicy,
    ) -> Result<Self, AtomicWriteError> {
        use AtomicWriteStage as Stage;
        let directory = destination
            .parent()
            .ok_or_else(|| io::Error::other("path has no parent"))
            .map_err(AtomicWriteError::at(Stage::Prepare))?
            .to_owned();
        if is_live(destination) {
            return Err(AtomicWriteError::at(Stage::InspectDestination)(
                io::Error::other(LiveDatabase),
            ));
        }
        // Windows permissions are a file's attributes, such as being a directory, which
        // are not the replacement's to copy.
        let permissions = match policy {
            PermissionPolicy::Inherit if cfg!(unix) => match fs::metadata(destination) {
                Ok(metadata) => Some(metadata.permissions()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(AtomicWriteError::at(Stage::InspectDestination)(error)),
            },
            _ => None,
        };
        let mut builder = tempfile::Builder::new();
        builder.prefix(STAGING_PREFIX).suffix(STAGING_SUFFIX);
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(match policy {
            PermissionPolicy::Inherit => 0o666,
            PermissionPolicy::Private => 0o600,
        }));
        let file = builder
            .tempfile_in(staging)
            .map_err(AtomicWriteError::at(Stage::CreateStaging))?;
        Ok(Self {
            file,
            destination: destination.to_owned(),
            directory,
            permissions,
        })
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), AtomicWriteError> {
        self.file
            .write_all(bytes)
            .map_err(AtomicWriteError::at(AtomicWriteStage::WriteStaging))
    }

    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    pub fn as_file(&self) -> &fs::File {
        self.file.as_file()
    }

    /// Sync the staging file, move it to the destination, and sync the parent
    /// directory. Errors from the directory stages follow a completed commit.
    pub fn commit(self, mode: CommitMode) -> Result<(), AtomicWriteError> {
        self.commit_with(mode, |_, _| Ok(()))
    }

    /// [`Self::commit`], refused as `unchanged` refuses the destination just before its
    /// rename. That is decided under the registry's lock, which holds off every other
    /// commit through it but no other writer.
    fn commit_with<E: From<AtomicWriteError>>(
        self,
        mode: CommitMode,
        unchanged: impl FnOnce(&mut Registry, &Path) -> Result<(), E>,
    ) -> Result<(), E> {
        use AtomicWriteStage as Stage;
        if let Some(permissions) = self.permissions {
            self.file
                .as_file()
                .set_permissions(permissions)
                .map_err(AtomicWriteError::at(Stage::SetPermissions))?;
        }
        self.file
            .as_file()
            .sync_all()
            .map_err(AtomicWriteError::at(Stage::SyncStaging))?;
        // Decided and done under the registry's lock: the destination is checked again,
        // and the staging descriptor, now the destination's, closes before a database
        // can open there.
        let mut registry =
            lock_destination(&self.destination).map_err(AtomicWriteError::at(Stage::Unmoved))?;
        unchanged(&mut registry, &self.destination)?;
        let committed = match mode {
            CommitMode::Replace => self.file.persist(&self.destination),
            CommitMode::NoClobber => self.file.persist_noclobber(&self.destination),
        }
        .map_err(|error| AtomicWriteError::at(failed_move(mode, &error.error))(error.error))?;
        drop(committed);
        drop(registry);
        Ok(sync_directory(&self.directory)?)
    }
}

/// A [`StagedFile`] written as its bytes arrive. A write's bytes are taken when it is
/// first polled and reach the file in the order taken, whatever becomes of what awaited
/// it: every later step waits for them first, and fails as their write did. Each step
/// is blocking work its connection counts, so one still running when this drops is
/// waited for before the connection says its work is done.
pub struct StagedWriter {
    /// Before the staged file, so ordinary drop closes it first.
    file: std::sync::Arc<fs::File>,
    staged: StagedFile,
    /// The bytes taken that no write has begun on, and the write under way.
    taken: Vec<u8>,
    writing: Option<tokio::task::JoinHandle<io::Result<()>>>,
}

impl StagedWriter {
    pub async fn create(destination: &Path, policy: PermissionPolicy) -> Result<Self, OsError> {
        let destination = destination.to_owned();
        Self::staging(move || StagedFile::create(&destination, policy)).await
    }

    pub async fn create_in(
        staging: &Path,
        destination: &Path,
        policy: PermissionPolicy,
    ) -> Result<Self, OsError> {
        let (staging, destination) = (staging.to_owned(), destination.to_owned());
        Self::staging(move || StagedFile::create_in(&staging, &destination, policy)).await
    }

    async fn staging(
        create: impl FnOnce() -> Result<StagedFile, AtomicWriteError> + Send + 'static,
    ) -> Result<Self, OsError> {
        skyhook_base::blocking(move || {
            let staged = create().map_err(|error| error.error)?;
            let file = std::sync::Arc::new(staged.as_file().try_clone()?);
            Ok(Self {
                file,
                staged,
                taken: Vec::new(),
                writing: None,
            })
        })
        .await
    }

    pub(crate) fn path(&self) -> &Path {
        self.staged.path()
    }

    pub async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.taken.extend_from_slice(bytes);
        self.written().await
    }

    /// Once the file holds every byte taken.
    async fn written(&mut self) -> io::Result<()> {
        loop {
            if let Some(writing) = &mut self.writing {
                let ended = writing.await;
                self.writing = None;
                skyhook_base::joined(ended).await?;
            }
            if self.taken.is_empty() {
                return Ok(());
            }
            let (file, bytes) = (self.file.clone(), std::mem::take(&mut self.taken));
            let write = move || (&*file).write_all(&bytes);
            self.writing = Some(skyhook_base::spawn_blocking(write));
        }
    }

    pub async fn sync(&mut self) -> io::Result<()> {
        self.written().await?;
        let file = self.file.clone();
        skyhook_base::blocking(move || file.sync_all()).await
    }

    /// The staged file, once it holds every byte taken.
    pub async fn staged(mut self) -> Result<StagedFile, AtomicWriteError> {
        let written = self.written().await;
        written.map_err(AtomicWriteError::at(AtomicWriteStage::WriteStaging))?;
        Ok(self.staged)
    }

    /// [`StagedFile::commit`], which runs to its end once started.
    pub(crate) async fn commit(self, mode: CommitMode) -> Result<(), AtomicWriteError> {
        let staged = self.staged().await?;
        skyhook_base::blocking(move || staged.commit(mode)).await
    }
}

/// The stage a commit whose move failed with `error` failed at. On unix the kernel's
/// VFS refuses, before any filesystem's rename or link runs, a move onto a directory,
/// one through a name that is not a directory, one across filesystems, and one that may
/// not replace onto a name that exists; any other error may come from a filesystem that
/// had already acted, as a journal's I/O error, a network filesystem that removed the
/// destination to retry, or a FUSE daemon can. On Windows only a move that may not
/// replace and found its destination there is known to have left it.
fn failed_move(mode: CommitMode, error: &io::Error) -> AtomicWriteStage {
    use io::ErrorKind::{AlreadyExists, CrossesDevices, IsADirectory, NotADirectory};
    let refused = match error.kind() {
        AlreadyExists => mode == CommitMode::NoClobber,
        IsADirectory | NotADirectory | CrossesDevices => cfg!(unix),
        _ => false,
    };
    match refused {
        true => AtomicWriteStage::Unmoved,
        false => AtomicWriteStage::Commit,
    }
}

/// Hold the registry through the replacement so no database opens at `path`
/// between the check and the rename.
fn lock_destination(path: &Path) -> io::Result<Registry> {
    let registry = super::live::lock();
    if registry.holds(&super::live::Probe::path(path)) {
        return Err(io::Error::other(LiveDatabase));
    }
    Ok(registry)
}

/// Move one entry without replacing another. As for a staged commit, the check
/// and move share the lock with every database open and file commit.
pub(crate) fn rename(path: &TargetPath, to: &TargetPath) -> Result<(), Failure> {
    let registry = super::live::lock();
    let from = path.native();
    let kind = super::guarded::movable(&registry, from)
        .map_err(|error| Failure::unchanged(Operation::Rename, path, error))?;
    if kind.is_dir() {
        let tree = fs::canonicalize(from)
            .map_err(|error| Failure::unchanged(Operation::Inspect, path, error))?;
        if registry.holds_tree(&tree) {
            return Err(Failure::unchanged(Operation::Rename, path, Fault::Live));
        }
    }
    if registry.holds(&super::live::Probe::path(to.native())) {
        return Err(Failure::unchanged(Operation::Rename, to, Fault::Live));
    }
    move_new(from, to.native()).map_err(|error| {
        let stage = failed_move(CommitMode::NoClobber, &error);
        AtomicWriteError::at(stage)(error).failure(to)
    })
}

#[cfg(unix)]
fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}

#[cfg(windows)]
fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let wide = |path: &Path| -> io::Result<Vec<u16>> {
        let mut name: Vec<_> = path.as_os_str().encode_wide().collect();
        if name.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        name.push(0);
        Ok(name)
    };
    let (from, to) = (wide(from)?, wide(to)?);
    // SAFETY: both paths are NUL-terminated and live through the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// What an atomic replacement writes.
pub(crate) enum Contents<'a> {
    Bytes(Vec<u8>),
    /// A whole file, copied from its start in bounded chunks.
    File(OpenFile),
    /// Bytes read to their end in bounded chunks.
    Reader(Box<dyn io::Read + Send + 'a>),
}

const COPY_CHUNK_BYTES: usize = 64 * 1024;

/// Replace through a [`StagedFile`], with `mode`'s bits, or none for the
/// [`PermissionPolicy::Inherit`] policy, when the path holds what is `expected`.
///
/// Dropping the awaiter cancels an uncommitted write and cleans its staging file; a
/// commit under way runs to its end, so a dropped awaiter proves nothing of the
/// destination.
/// Returns the number of bytes written.
pub(crate) async fn atomic_write(
    path: &Path,
    contents: Contents<'static>,
    mode: Option<Mode>,
    expected: Option<Expected>,
) -> Result<u64, WriteError> {
    let path = path.to_owned();
    let cancellation = CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    // Own creation, IO, rename and cleanup in ONE blocking operation. A guard
    // installed after tokio::fs::open().await cannot own a late creation; a
    // dropped rename awaiter likewise cannot safely decide whether to clean up.
    skyhook_base::blocking(move || {
        atomic_write_blocking(&path, contents, mode, expected, &cancellation)
    })
    .await
}

/// [`atomic_write`] on this thread, an uncommitted write stopping once `cancellation`
/// is cancelled.
pub(crate) fn atomic_write_blocking(
    path: &Path,
    contents: Contents<'_>,
    mode: Option<Mode>,
    expected: Option<Expected>,
    cancellation: &CancellationToken,
) -> Result<u64, WriteError> {
    let cancelled = AtomicWriteError::at(AtomicWriteStage::Prepare);
    check_cancelled(cancellation).map_err(&cancelled)?;
    // A file given a mode is its user's alone while staged and takes the mode's bits as
    // it commits, where the umask has no say.
    let policy = mode.map_or(PermissionPolicy::Inherit, |_| PermissionPolicy::Private);
    let staged = StagedFile::create(path, policy).map_err(|error| match expected {
        // Only a missing directory fails staging as not found: a digest's file went with it.
        Some(Expected::Digest(_))
            if error.error.kind == skyhook_base::failure::IoKind::NotFound =>
        {
            WriteError::Changed
        }
        _ => WriteError::Failed(error),
    });
    let mut staged = staged?;
    #[cfg(unix)]
    if let Some(mode) = mode {
        let permissions = std::os::unix::fs::PermissionsExt::from_mode(mode.bits());
        staged.permissions = Some(permissions);
    }
    let written = match contents {
        Contents::Bytes(bytes) => staged.write(&bytes).map(|()| bytes.len() as u64),
        Contents::File(mut source) => {
            (source.rewind()).map_err(AtomicWriteError::at(AtomicWriteStage::WriteStaging))?;
            copy(source, &mut staged, cancellation)
        }
        Contents::Reader(source) => copy(source, &mut staged, cancellation),
    }?;
    check_cancelled(cancellation).map_err(cancelled)?;
    let commit = match expected {
        Some(Expected::Absent) => CommitMode::NoClobber,
        Some(Expected::Digest(_)) | None => CommitMode::Replace,
    };
    let unchanged = |registry: &mut Registry, destination: &Path| match expected {
        Some(Expected::Digest(digest)) => {
            let lookup = |error: io::Error| match error.kind() {
                io::ErrorKind::NotFound => WriteError::Changed,
                _ => AtomicWriteError::at(AtomicWriteStage::InspectDestination)(error).into(),
            };
            // A socket or a FIFO is judged by its kind and never opened.
            let named = regular(destination)
                .map_err(lookup)?
                .ok_or(WriteError::Changed)?;
            let file = reading().open(destination).map_err(lookup)?;
            check_digest(registry, named, file, digest)
        }
        Some(Expected::Absent) | None => Ok(()),
    };
    // No cancellation check after this point: rename may already be visible.
    staged.commit_with(commit, unchanged)?;
    Ok(written)
}

/// Copy `source` to its end in bounded chunks, stopping promptly when cancelled.
fn copy(
    mut source: impl io::Read,
    staged: &mut StagedFile,
    cancellation: &CancellationToken,
) -> Result<u64, AtomicWriteError> {
    let failed = AtomicWriteError::at(AtomicWriteStage::WriteStaging);
    let mut buffer = vec![0; COPY_CHUNK_BYTES];
    let mut written = 0;
    loop {
        check_cancelled(cancellation).map_err(&failed)?;
        let read = source.read(&mut buffer).map_err(&failed)?;
        if read == 0 {
            return Ok(written);
        }
        staged.write(&buffer[..read])?;
        written += read as u64;
    }
}

/// Put a link to `to` at `path`, in place of whatever but a directory is there: made
/// under a staging name beside it, then moved over it. `directory` says whether Windows
/// is to hold it as a link to a directory.
pub(crate) fn replace_with_link(path: &Path, to: &Path, directory: bool) -> io::Result<()> {
    let name = format!(
        "{STAGING_PREFIX}{}{STAGING_SUFFIX}",
        uuid::Uuid::new_v4().simple()
    );
    let staged = path.with_file_name(name);
    #[cfg(unix)]
    let made = {
        let _ = directory;
        std::os::unix::fs::symlink(to, &staged)
    };
    #[cfg(windows)]
    let made = match directory {
        true => std::os::windows::fs::symlink_dir(to, &staged),
        false => std::os::windows::fs::symlink_file(to, &staged),
    };
    made?;
    lock_destination(path)
        .and_then(|_registry| fs::rename(&staged, path))
        .inspect_err(|_| {
            let _ = super::remove_file_unless_live(&staged);
        })
}

/// Make the entries of `directory` durable. Windows offers no directory sync: NTFS
/// journals a rename's metadata itself, so there this does nothing.
pub fn sync_directory(directory: &Path) -> Result<(), AtomicWriteError> {
    if cfg!(windows) {
        return Ok(());
    }
    let named = TargetPath::new(directory.to_string_lossy());
    fs::File::open(directory)
        .map_err(AtomicWriteError::at(AtomicWriteStage::OpenDirectory(
            named.clone(),
        )))?
        .sync_all()
        .map_err(AtomicWriteError::at(AtomicWriteStage::SyncDirectory(named)))
}

fn check_cancelled(cancellation: &CancellationToken) -> io::Result<()> {
    if cancellation.is_cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "atomic write awaiter dropped",
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_base::failure::IoKind;

    impl WriteError {
        fn failed(self) -> AtomicWriteError {
            match self {
                Self::Failed(error) => error,
                Self::Changed => panic!("the write was refused as changed"),
            }
        }
    }

    impl StagedWriter {
        /// A writer for `destination` whose bytes go to `file` instead, the other end
        /// of which decides when a write ends and how.
        pub(crate) fn writing_to(file: fs::File, destination: &Path) -> Self {
            Self {
                file: file.into(),
                staged: StagedFile::create(destination, PermissionPolicy::Private).unwrap(),
                taken: Vec::new(),
                writing: None,
            }
        }
    }

    #[test]
    fn cancellation_before_commit_keeps_destination_and_cleans_staging() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("destination");
        fs::write(&path, b"old").unwrap();
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let error = atomic_write_blocking(
            &path,
            Contents::Bytes(b"new".to_vec()),
            None,
            None,
            &cancellation,
        )
        .unwrap_err()
        .failed();
        assert_eq!(error.stage, AtomicWriteStage::Prepare);
        assert_eq!(error.error.kind, IoKind::Interrupted);
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_link_cannot_replace_a_live_database_or_its_companions() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("live.db");
        fs::write(&database, b"database").unwrap();
        fs::write(root.path().join("live.db-wal"), b"wal").unwrap();
        fs::hard_link(&database, root.path().join("alias")).unwrap();
        let _held = crate::fs::live::Held::new(&database, std::time::Duration::ZERO).unwrap();
        let files = ["live.db", "alias", "live.db-wal"];
        for name in files.into_iter().chain(["live.db-shm", "live.db-journal"]) {
            assert!(
                replace_with_link(&root.path().join(name), Path::new("target"), false).is_err()
            );
        }
        assert!(files.iter().all(|name| root.path().join(name).is_file()));
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), files.len());
    }

    /// A rename that fails leaves its destination as it was, and the staging file goes.
    #[tokio::test]
    async fn rename_failure_cleans_uncommitted_staging() {
        let root = tempfile::tempdir().unwrap();
        // Renaming a file over a non-empty directory fails after the staging write.
        let path = root.path().join("destination");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("child"), b"old").unwrap();
        let error = atomic_write(&path, Contents::Bytes(b"new".to_vec()), None, None)
            .await
            .unwrap_err()
            .failed();
        let shown = TargetPath::new(path.to_str().unwrap());
        let failure = error.failure(&shown);
        let renamed = Some((Operation::Rename, Subject::Path(shown)));
        let unchanged = Some(Effects::Unchanged);
        assert_eq!((failure.operation, failure.effects), (renamed, unchanged));
        assert_eq!(fs::read(path.join("child")).unwrap(), b"old");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    /// A write that expects what it replaces commits only over that: nothing, or a regular
    /// file the path itself names with the content of its digest. It refuses anything else,
    /// a link to that content included, and leaves it as it was, missing parents and all.
    #[tokio::test]
    async fn an_expected_write_commits_only_over_what_it_expects() {
        use crate::op::{Content, Write};
        use crate::target::Target as _;
        use skyhook_base::failure::IoKind;
        use skyhook_base::hex::Sha256;
        use std::assert_matches;
        let root = tempfile::tempdir().unwrap();
        let (path, link) = (root.path().join("file"), root.path().join("link"));
        let local = crate::local::Local::new(PathBuf::from("/"));
        let digest = |bytes: &[u8]| Expected::Digest(*Sha256::of(bytes).as_bytes());
        let write = async |path: &Path, bytes: &[u8], expected| {
            let write = Write {
                path: TargetPath::new(path.to_str().unwrap()),
                content: Content::Inline(bytes.to_vec()),
                mode: None,
                expected: Some(expected),
            };
            let Ok(written) = crate::tests::bounded(local.call(write)).await;
            written.map(|_| ())
        };
        let unchanged = Some(Effects::Unchanged);
        let refused = write(&path, b"new", digest(b"")).await.unwrap_err();
        assert_eq!(
            (refused.fault, refused.effects),
            (Fault::Changed, unchanged)
        );
        let parent = root.path().join("parent");
        let refused = write(&parent.join("file"), b"new", digest(b""))
            .await
            .unwrap_err();
        assert_eq!(
            (refused.fault, refused.effects),
            (Fault::Changed, unchanged)
        );
        assert!(!parent.exists());
        write(&path, b"first", Expected::Absent).await.unwrap();
        let occupied = write(&path, b"new", Expected::Absent).await.unwrap_err();
        let renamed = Some((Operation::Rename, Subject::path(path.to_str().unwrap())));
        assert_eq!((occupied.operation, occupied.effects), (renamed, unchanged));
        assert_matches!(occupied.fault, Fault::Os(error) if error.kind == IoKind::AlreadyExists);
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let socket = root.path().join("socket");
        let _listening = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        for (path, expected) in [
            (&path, digest(b"other")),
            (&link, digest(b"first")),
            (&socket, digest(b"")),
        ] {
            let refused = write(path, b"new", expected).await.unwrap_err();
            assert_eq!(
                (refused.fault, refused.effects),
                (Fault::Changed, unchanged)
            );
        }
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read(&path).unwrap(), b"first");
        write(&path, b"second", digest(b"first")).await.unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 3);
    }

    /// Between lookup and open a rename substitutes a link to the expected bytes or a
    /// hard link to a live database. Neither may be replaced, nor the database's locks lost.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_digest_write_raced_by_renames_keeps_what_it_reaches_and_never_commits() {
        use crate::fs::live::{Held, identity};
        use rustix::fs::{FlockOperation, fcntl_lock};
        use std::os::fd::AsRawFd as _;
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        let database = at("live.db");
        let _held = Held::new(&database, std::time::Duration::ZERO).unwrap();
        let connection = fs::File::create(&database).unwrap();
        fcntl_lock(&connection, FlockOperation::NonBlockingLockExclusive).unwrap();

        let (alias, link) = (at("alias"), at("link"));
        fs::hard_link(&database, &alias).unwrap();
        fs::write(at("expected"), b"expected").unwrap();
        std::os::unix::fs::symlink(at("expected"), &link).unwrap();
        let digest = skyhook_base::hex::Sha256::of(b"expected");
        let entry = |path: &Path| identity(&fs::symlink_metadata(path).unwrap());
        for replacement in [alias, link] {
            let before = entry(&replacement);
            let name = replacement.with_extension("destination");
            fs::write(&name, b"other").unwrap();
            let mut staged = StagedFile::create(&name, PermissionPolicy::Inherit).unwrap();
            staged.write(b"new").unwrap();
            let written = staged.commit_with(CommitMode::Replace, |registry, destination| {
                let named = regular(destination).unwrap().unwrap();
                fs::rename(&replacement, destination).unwrap();
                let file = reading().open(destination).unwrap();
                check_digest(registry, named, file, *digest.as_bytes())
            });
            std::assert_matches!(written, Err(WriteError::Changed));
            assert_eq!(entry(&name), before);
        }
        // The kernel's own record of the locks this process holds through the connection's
        // descriptor. The system-wide `/proc/locks` is no such record: it is read in pieces
        // while other processes lock and unlock, and skips lines.
        let locks = format!("/proc/self/fdinfo/{}", connection.as_raw_fd());
        let locks = fs::read_to_string(locks).unwrap();
        let kept = locks
            .lines()
            .any(|line| line.starts_with("lock:") && line.contains(" POSIX "));
        assert!(kept, "the database's lock was released");
    }

    /// A destination holds the digest of what it held as long as it was when opened: one
    /// that grew while it was hashed is judged changed, even into the content expected.
    #[test]
    fn a_destination_that_grows_while_hashed_is_changed() {
        let digest = |bytes: &[u8]| *skyhook_base::hex::Sha256::of(bytes).as_bytes();
        assert!(hashes_to(&b"abc"[..], 3, digest(b"abc")).unwrap());
        assert!(!hashes_to(&b"abcd"[..], 3, digest(b"abcd")).unwrap());
    }

    #[test]
    fn directory_sync_failure_reports_that_replacement_already_committed() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("destination");
        let target = TargetPath::new(path.to_str().unwrap());
        // Only the post-rename directory step uses this path. A missing path fails
        // to open; /dev/null opens but cannot be synced.
        for (directory, operation) in [
            (root.path().join("missing"), Operation::OpenDirectory),
            (PathBuf::from("/dev/null"), Operation::SyncDirectory),
        ] {
            fs::write(&path, b"old").unwrap();
            let mut staged = StagedFile::create(&path, PermissionPolicy::Private).unwrap();
            staged.write(b"new").unwrap();
            staged.directory = directory;
            let error = staged.commit(CommitMode::Replace).unwrap_err();
            let failure = error.failure(&target);
            assert_eq!(failure.operation.unwrap().0, operation);
            assert_eq!(failure.effects, Some(Effects::DestinationReplaced));
            assert_eq!(fs::read(&path).unwrap(), b"new");
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        }
    }

    #[tokio::test]
    async fn file_contents_copy_whole_from_the_start_across_chunks() {
        let root = tempfile::tempdir().unwrap();
        let source_path = root.path().join("source");
        let bytes: Vec<u8> = (0..COPY_CHUNK_BYTES * 2 + 7)
            .map(|i| (i % 251) as u8)
            .collect();
        fs::write(&source_path, &bytes).unwrap();
        let mut source = crate::fs::open_regular_blocking(&source_path, u64::MAX).unwrap();
        source.seek(io::SeekFrom::Start(5)).unwrap();
        let path = root.path().join("copy");
        let written = atomic_write(&path, Contents::File(source), None, None)
            .await
            .unwrap();
        assert_eq!(written, bytes.len() as u64);
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[tokio::test]
    async fn inherit_keeps_existing_permissions_or_uses_the_umask_and_private_resets_them() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let root = tempfile::tempdir().unwrap();
        let (existing, created, reference) = (
            root.path().join("existing"),
            root.path().join("created"),
            root.path().join("reference"),
        );
        fs::write(&existing, b"old").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o751)).unwrap();
        fs::write(&reference, b"").unwrap();
        for path in [&existing, &created] {
            atomic_write(path, Contents::Bytes(b"new".to_vec()), None, None)
                .await
                .unwrap();
            assert_eq!(fs::read(path).unwrap(), b"new");
        }
        assert_eq!(mode(&existing), 0o751);
        // Ordinary creation mode (umask applied), not a private 0o600.
        assert_eq!(mode(&created), mode(&reference));
        let mut private = StagedFile::create(&existing, PermissionPolicy::Private).unwrap();
        private.write(b"secret").unwrap();
        private.commit(CommitMode::Replace).unwrap();
        assert_eq!(mode(&existing), 0o600);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 3);
    }

    #[tokio::test]
    async fn a_mode_sets_exactly_its_bits_whatever_the_umask_and_the_destination_had() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let root = tempfile::tempdir().unwrap();
        let existing = root.path().join("existing");
        fs::write(&existing, b"old").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o600)).unwrap();
        for (umask, bits) in [(0o077, 0o755), (0o000, 0o640)] {
            // SAFETY: umask only replaces the process's file mode creation mask.
            let previous = unsafe { libc::umask(umask) };
            let created = root.path().join(format!("created-{umask:o}"));
            for path in [&created, &existing] {
                let given = Some(Mode::try_from(bits).unwrap());
                (atomic_write(path, Contents::Bytes(b"new".to_vec()), given, None).await).unwrap();
                assert_eq!(mode(path), bits);
            }
            // SAFETY: as above.
            unsafe { libc::umask(previous) };
        }
    }

    /// A write whose awaiter is gone is still the work of the scope that started it:
    /// once that work has finished, the staging file holds the bytes.
    #[tokio::test]
    async fn a_staged_write_is_its_scopes_work_after_its_awaiter_is_dropped() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("destination");
        let staged = StagedWriter::create(&destination, PermissionPolicy::Private);
        let mut staged = staged.await.unwrap();
        let work = skyhook_base::Work::default();
        work.scope(async {
            let write = staged.write(b"kept");
            tokio::pin!(write);
            let _ = futures_util::poll!(write);
        })
        .await;
        crate::tests::bounded(work.finished()).await;
        assert_eq!(fs::read(staged.path()).unwrap(), b"kept");
    }
}
