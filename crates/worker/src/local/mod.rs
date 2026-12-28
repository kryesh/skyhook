//! This machine as a target: every operation run here, on its files, processes
//! and network, under one authorization root.

pub(crate) mod copy;
pub(crate) mod exec;
pub(crate) mod fetch;
pub(crate) mod files;
pub use files::stream;
pub(crate) mod relay;
pub(crate) mod replace;
mod resolve;
pub(crate) mod search;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub use fetch::{Clients, transport_error};
pub use relay::forward;

use crate::{
    op::{Events, Operation, Running},
    target::Target,
};

/// The events an operation may have in flight before its consumer takes them.
pub(crate) const EVENTS: usize = 16;

/// A blocking reader may wait on a full event queue. Its consumer needs blocking
/// threads too (even just to open a capture), so readers have their own pool. No
/// async workers are needed there. Spawn within the caller's work scope as usual.
async fn produce<T: Send + 'static>(read: impl FnOnce() -> T + Send + 'static) -> T {
    use tokio::runtime::{Builder, Runtime};
    static READERS: std::sync::LazyLock<Runtime> =
        std::sync::LazyLock::new(|| Builder::new_current_thread().build().expect("reader pool"));
    let task = {
        let _pool = READERS.enter();
        skyhook_base::spawn_blocking(read)
    };
    skyhook_base::joined(task.await).await
}

/// Matched lines, directory entries or paths gathered into events of about a chunk's
/// bytes each, so a window of frames is a bound on bytes.
struct Batch<T> {
    items: Vec<T>,
    bytes: usize,
}

impl<T> Default for Batch<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            bytes: 0,
        }
    }
}

impl<T> Batch<T> {
    /// What each item takes in an event beyond the text it names.
    const ITEM_BYTES: usize = 16;

    /// Add `item`, naming `text` bytes of text; the batch before it when it would
    /// pass a chunk.
    fn push(&mut self, item: T, text: usize) -> Option<Vec<T>> {
        let bytes = text + Self::ITEM_BYTES;
        let full = (self.bytes + bytes > crate::op::CHUNK_BYTES && !self.items.is_empty())
            .then(|| self.take());
        self.bytes += bytes;
        self.items.push(item);
        full
    }

    fn take(&mut self) -> Vec<T> {
        self.bytes = 0;
        std::mem::take(&mut self.items)
    }
}

/// This machine, resolving paths against its authorization root.
#[derive(Clone)]
pub struct Local(Arc<Machine>);

struct Machine {
    authorization_root: PathBuf,
    /// Where its spills are kept, when its user has a cache directory.
    spills: Option<PathBuf>,
    cache: Option<PathBuf>,
    /// The SSH origin this machine is for its connection.
    origin: crate::origin::ssh::Origin,
    /// The blocking work its calls started, which may outlive their tasks, and the
    /// SSH processes and WinRM shells its relays started, each until it is killed or
    /// deleted: its connection waits for them before it ends.
    work: skyhook_base::Work,
}

impl Local {
    /// This machine with `root`, which must already be canonical, as its authorization
    /// root.
    pub fn new(root: PathBuf) -> Self {
        Self(Arc::new(Machine {
            authorization_root: root,
            spills: crate::fs::spill::root(),
            cache: crate::fs::cache(),
            origin: Default::default(),
            work: Default::default(),
        }))
    }

    /// Where its spills are kept, when its user has a cache directory.
    pub fn spills(&self) -> Option<&Path> {
        self.0.spills.as_deref()
    }

    /// This machine keeping its spills under `root`, where the session it serves keeps
    /// its own, instead of under its user's cache directory.
    pub fn spilling_in(mut self, root: Option<PathBuf>) -> Self {
        let machine = Arc::get_mut(&mut self.0).expect("a machine is placed before it is shared");
        machine.spills = root;
        self
    }

    pub fn caching_in(mut self, cache: Option<PathBuf>) -> Self {
        let machine = Arc::get_mut(&mut self.0).expect("a machine is placed before it is shared");
        machine.cache = cache;
        self
    }

    /// This machine under one connection's `settings`, its root made canonical.
    pub fn open(settings: &crate::target::Settings) -> Result<Self, crate::target::SettingsError> {
        let root = &settings.authorization_root;
        let authorization_root = canonical(root, |error| {
            let path = root.clone();
            crate::target::SettingsError::AuthorizationRoot { path, error }
        })?;
        Ok(Self::new(authorization_root))
    }

    /// What this machine reports about itself, read now.
    pub fn facts(&self) -> crate::target::Facts {
        let text =
            |path: &std::path::Path| skyhook_base::path::TargetPath::new(path.to_string_lossy());
        crate::target::Facts {
            platform: skyhook_base::host::Platform::current(),
            zone: crate::target::TimeZone::local(),
            authorization_root: text(&self.0.authorization_root),
            cache: (self.0.cache.as_deref())
                .and_then(std::path::Path::to_str)
                .map(skyhook_base::path::TargetPath::new),
        }
    }

    pub fn authorization_root(&self) -> &std::path::Path {
        &self.0.authorization_root
    }

    /// Where spill `name` is kept here, its directory created.
    pub(crate) fn spill(
        &self,
        name: &crate::fs::spill::SpillName,
    ) -> Result<crate::fs::spill::SpillFile, crate::fs::spill::SpillError> {
        crate::fs::spill::place(self.0.spills.as_deref(), name)
    }

    pub(crate) fn origin(&self) -> &crate::origin::ssh::Origin {
        &self.0.origin
    }

    /// The SSH agents this machine offers, to the connections it starts as an origin
    /// and to whatever else starts SSH or runs a process for it.
    pub fn authentication(&self) -> &Arc<crate::origin::ssh::Authentication> {
        &self.0.origin.0
    }

    pub fn work(&self) -> &skyhook_base::Work {
        &self.0.work
    }
}

impl AsRef<Local> for Local {
    fn as_ref(&self) -> &Local {
        self
    }
}

/// Start `operation` on `on`, in this process. Dropping what this returns stops it.
pub fn perform<O: Operation>(operation: O, on: &O::On) -> Running<O, !>
where
    O::On: AsRef<Local>,
{
    let (sender, receiver) = tokio::sync::mpsc::channel(EVENTS);
    // A spawned task does not inherit its caller's blocking work scope.
    let work = on.as_ref().work();
    let on = on.clone();
    let task =
        tokio::spawn(work.scope(async move { operation.perform(&on, Events::new(sender)).await }));
    // Dropping the running operation drops its end, and with it the task.
    let task = tokio_util::task::AbortOnDropHandle::new(task);
    let end = async move { Ok(skyhook_base::joined(task.await).await) };
    Running::new(receiver, end, ())
}

impl Target for Local {
    type Unreachable = !;

    async fn run<O: crate::protocol::Wire>(&self, operation: O) -> Result<Running<O, !>, !> {
        Ok(perform(operation, self))
    }
}

/// The directory `path`, as a setting spells it, names, made canonical, or what `failed`
/// makes of why it cannot be: one that is no directory is refused, so no connection is
/// rooted, and no call runs, in a file. `~` names the home directory, where a login
/// starts, and a relative path is in it.
fn canonical(
    path: &str,
    failed: impl FnOnce(skyhook_base::failure::OsError) -> crate::target::SettingsError,
) -> Result<PathBuf, crate::target::SettingsError> {
    use crate::target::SettingsError;
    let path = crate::fs::expand_home(&path.into()).ok_or(SettingsError::NoHome)?;
    let path = match path.is_relative() {
        true => std::env::home_dir()
            .ok_or(SettingsError::NoHome)?
            .join(path),
        false => path,
    };
    let canonical: Result<_, skyhook_base::failure::OsError> = match crate::fs::canonical(&path) {
        Ok(canonical) if canonical.is_dir() => Ok(canonical),
        Ok(_) => Err(std::io::Error::from(std::io::ErrorKind::NotADirectory).into()),
        Err(error) => Err(error.into()),
    };
    let canonical = canonical.map_err(failed)?;
    match canonical.to_str() {
        Some(_) => Ok(canonical),
        None => Err(SettingsError::Unspelled {
            path: canonical.to_string_lossy().into_owned(),
        }),
    }
}

impl Operation for crate::op::Workspace {
    type On = Local;
    type Event = crate::op::Never;
    type End = skyhook_base::path::TargetPath;
    type Error = crate::target::SettingsError;

    async fn perform(
        self,
        _: &Local,
        _: Events<crate::op::Never>,
    ) -> Result<skyhook_base::path::TargetPath, crate::target::SettingsError> {
        skyhook_base::blocking(move || {
            let joined: PathBuf = self
                .segments
                .iter()
                .map(skyhook_base::path::TargetPath::as_str)
                .collect();
            let path = joined.to_string_lossy().into_owned();
            let refused = |error| {
                let path = path.clone();
                crate::target::SettingsError::Workspace { path, error }
            };
            let workspace = canonical(&path, refused)?;
            Ok(skyhook_base::path::TargetPath::new(
                workspace.to_string_lossy(),
            ))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use crate::target::{Settings, SettingsError, Target as _};

    /// A setting's `~` is the home directory, where a login starts, and a relative
    /// setting, or one under `~/`, is in it; a workspace's segments join in order, an
    /// absolute one replacing those before; a workspace that is not there, or is no
    /// directory, is refused, naming it as joined, and a root that is no directory is
    /// refused as the connection opens.
    #[tokio::test]
    async fn settings_resolve_from_the_home_directory_and_join_in_order() {
        let home = crate::fs::canonical(&std::env::home_dir().unwrap()).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let elsewhere = crate::fs::canonical(elsewhere.path()).unwrap();
        let text = |path: &std::path::Path| path.to_str().unwrap().to_owned();
        let open = |root: &str| {
            let authorization_root = root.into();
            super::Local::open(&Settings { authorization_root }).unwrap()
        };
        assert_eq!(open("~").facts().authorization_root.as_str(), text(&home));
        let local = open(".");
        assert_eq!(local.facts().authorization_root.as_str(), text(&home));
        let workspace = |segments: Vec<String>| crate::op::Workspace {
            segments: segments.into_iter().map(Into::into).collect(),
        };
        let Ok(joined) = local
            .call(workspace(vec![".".into(), text(&elsewhere)]))
            .await;
        assert_eq!(joined.unwrap().as_str(), text(&elsewhere));
        let up = "../".repeat(home.components().count());
        let under_home = format!("~/{up}{}", &text(&elsewhere)[1..]);
        let Ok(joined) = local.call(workspace(vec![under_home])).await;
        assert_eq!(joined.unwrap().as_str(), text(&elsewhere));
        let missing = text(&elsewhere.join("missing"));
        let Ok(refused) = local.call(workspace(vec![missing.clone()])).await;
        assert!(matches!(refused, Err(SettingsError::Workspace { path, .. }) if path == missing));
        let file = elsewhere.join("file");
        std::fs::write(&file, "").unwrap();
        let Ok(refused) = local.call(workspace(vec![text(&file)])).await;
        assert!(
            matches!(refused, Err(SettingsError::Workspace { path, error })
            if path == text(&file) && error.kind == skyhook_base::failure::IoKind::NotADirectory)
        );
        let authorization_root = text(&file);
        let refused = super::Local::open(&Settings { authorization_root }).err();
        assert!(
            matches!(refused, Some(SettingsError::AuthorizationRoot { path, error })
            if path == text(&file) && error.kind == skyhook_base::failure::IoKind::NotADirectory)
        );
    }

    /// A batch fills to about a chunk's bytes however small its items, and an item
    /// that alone passes the bound still starts a batch of its own.
    #[test]
    fn batches_are_bounded_by_bytes() {
        let mut batch = super::Batch::default();
        let mut full = Vec::new();
        let large = crate::op::CHUNK_BYTES;
        for text in std::iter::repeat_n(0, 5000).chain([large, 1]) {
            full.extend(batch.push(text, text).map(|items| items.len()));
        }
        let per_chunk = crate::op::CHUNK_BYTES / super::Batch::<usize>::ITEM_BYTES;
        assert_eq!(full, [per_chunk, per_chunk, 5000 - 2 * per_chunk, 1]);
        assert_eq!(batch.take(), [1]);
    }
}
