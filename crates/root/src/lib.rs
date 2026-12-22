//! What only a session's root serves: the operations a root performs beside the
//! worker's, the set of both that its connection carries, and the machine that
//! performs them, in the session's own process or wherever a host reaches its root.

mod agent;
mod changes;
mod diff;
mod digest;
mod exchange;
mod file;
mod find;
mod git;
mod publish;
pub mod script;
mod service;
mod spilled;
mod tree;
mod workspace;

pub use crate::{
    agent::Agent,
    diff::{Base, Diff},
    digest::Digest,
    exchange::{
        CredentialProblem, Endpoint, Exchange, ExchangeError, ExchangeEvent, Head, HeaderLabel,
    },
    file::RootFile,
    find::Find,
    git::LIMIT,
    publish::{Publish, Stage},
    script::{Attach, Script},
    service::{Service, Stdio},
    spilled::{ForgetSnapshots, Sample, Selection, SpillAddress, SpillLines, Spilled},
    tree::Tree,
};
use skyhook_base::workspace::Unreadable;
use skyhook_worker::{
    local::Local,
    op::{Operation, Running},
    origin::transport::Transport,
    protocol::Carried,
    target::Settings,
};
use std::sync::Arc;

/// The version of the wire a root serves, [`Operations`]. It is bumped, by hand,
/// with every breaking change to what a root's connection carries: to the frames or
/// the handshake, to an operation of the worker's or anything one carries, each of
/// which bumps the worker's own version too, and to an operation only a root serves
/// or anything one carries. Adding an operation to the set is such a change.
pub const VERSION: u32 = 4;

/// The operations a root's connection carries: the worker's, and those only a root
/// serves.
#[derive(Debug)]
pub enum Operations {}

skyhook_worker::extend_operations! {
    Operations on Root, version VERSION;
    Service, Exchange, Agent, Digest, RootFile, Tree, Diff, Find, Spilled, Stage, Publish, Script, Sample, Attach, SpillLines, ForgetSnapshots
}

/// An operation only a root performs, with its wire form on a root's connection.
pub trait Wire: Carried<Operations> + Operation<On = Root> {}

impl<O: Carried<Operations> + Operation<On = Root>> Wire for O {}

/// This machine as a session's root: what any target is, what it keeps of the
/// configuration files it reads, and what a root keeps for its one connection.
#[derive(Clone)]
pub struct Root(Arc<Kept>);

struct Kept {
    local: Local,
    scripts: Option<script::Scripts>,
    file: skyhook_config::file::RootFile,
    headers: exchange::HeaderValues,
    repositories: Repositories,
}

/// Whether a root reads the repositories its workspace is in or holds, which [`Tree`] and
/// [`Diff`] compare the workspace with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Repositories {
    /// As Git finds them, following what a `.git` file or `commondir` names.
    Read,
    /// None: the workspace is in no repository, whatever it holds.
    Never,
}

/// A root given no configuration file.
impl From<Local> for Root {
    fn from(local: Local) -> Self {
        Self::configured(local, Default::default())
    }
}

impl Root {
    /// A root that answers what its host read of its own configuration file.
    pub fn configured(local: Local, file: skyhook_config::file::RootFile) -> Self {
        Self::kept(local, file, Repositories::Read)
    }

    /// This machine as the root of a session in a host's scratch place: given no
    /// configuration file, and reading no repository, so what a session writes there
    /// never makes the host's process read another directory as one.
    pub fn scratch(local: Local) -> Self {
        Self::kept(local, Default::default(), Repositories::Never)
    }

    fn kept(
        local: Local,
        file: skyhook_config::file::RootFile,
        repositories: Repositories,
    ) -> Self {
        let headers = exchange::HeaderValues::default();
        Self(Arc::new(Kept {
            local,
            scripts: None,
            file,
            headers,
            repositories,
        }))
    }

    /// The repository `dir` is in, as this root reads repositories: the nearest at or above
    /// it within the workspace, found as Git finds one, else the workspace's. Finding none
    /// from `dir`, as at a `.git` that is no repository's or across a mount, leaves it the
    /// workspace's.
    fn repository(&self, dir: &std::path::Path) -> Result<Option<git::Repository>, Unreadable> {
        let workspace = self.0.local.authorization_root();
        if self.0.repositories == Repositories::Never {
            return Ok(None);
        }
        if dir != workspace
            && dir.starts_with(workspace)
            && let Some(nearest) = git::Repository::open(dir)?
        {
            return Ok(Some(nearest));
        }
        git::Repository::open(workspace)
    }
}

impl AsRef<Local> for Root {
    fn as_ref(&self) -> &Local {
        &self.0.local
    }
}

impl Root {
    /// Start `operation` here, in this process. Dropping what this returns stops it.
    pub fn run<O: Wire>(&self, operation: O) -> Running<O, !> {
        skyhook_worker::local::perform(operation, self)
    }
}

/// Serve one root's connection over `stream`, in this process, with `root` as its
/// authorization root, on the root `machine` makes of this machine there, until the
/// stream or its host ends it. How it ended is the host's to see.
pub async fn serve(
    stream: Transport,
    root: String,
    machine: impl FnOnce(Local) -> Root + Send + 'static,
) {
    let Transport {
        input,
        output,
        owner,
    } = stream;
    let settings = Settings {
        authorization_root: root,
    };
    let served =
        skyhook_worker::protocol::serve::serve::<Operations>(output, input, settings, machine);
    let _ = served.await;
    drop(owner);
}

#[cfg(test)]
mod tests {
    /// Await `future`, failing the test at the caller if it stalls.
    #[track_caller]
    pub(crate) fn bounded<T>(future: impl Future<Output = T>) -> impl Future<Output = T> {
        let caller = std::panic::Location::caller();
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(20), future)
                .await
                .unwrap_or_else(|_| panic!("test synchronization timed out at {caller}"))
        }
    }

    /// This machine as a root in a fresh directory, and the directory.
    pub(crate) fn root() -> (super::Root, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let local = skyhook_worker::local::Local::new(directory.path().to_owned());
        (local.into(), directory)
    }

    /// The repository with nothing committed whose worktree's top is `top`.
    pub(crate) fn repository(top: &std::path::Path) -> crate::git::Repository {
        std::fs::create_dir_all(top.join(".git/objects")).unwrap();
        std::fs::write(top.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        crate::git::Repository::open(top).unwrap().unwrap()
    }

    /// Index bytes, version 2, holding an entry for each of `paths`, in order, and then
    /// `extensions`, each a signature and its data; the trailing checksum is left null.
    pub(crate) fn index(
        paths: impl IntoIterator<Item = String>,
        extensions: &[(&[u8; 4], &[u8])],
    ) -> Vec<u8> {
        let paths: Vec<_> = paths.into_iter().collect();
        let mut bytes = b"DIRC".to_vec();
        bytes.extend(2u32.to_be_bytes());
        bytes.extend((paths.len() as u32).to_be_bytes());
        for path in &paths {
            let start = bytes.len();
            bytes.extend([0; 24]);
            bytes.extend(0o100644u32.to_be_bytes());
            bytes.extend([0; 12]);
            bytes.extend([0x11; 20]);
            bytes.extend((path.len() as u16).to_be_bytes());
            bytes.extend(path.as_bytes());
            let padded = start + ((bytes.len() - start + 8) & !7);
            bytes.resize(padded, 0);
        }
        for (signature, data) in extensions {
            bytes.extend(*signature);
            bytes.extend((data.len() as u32).to_be_bytes());
            bytes.extend(*data);
        }
        bytes.extend([0; 20]);
        bytes
    }
}
