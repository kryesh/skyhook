//! What only a session's root serves: the operations a root performs beside the
//! worker's, the set of both that its connection carries, and the machine that
//! performs them, in the session's own process or wherever a host reaches its root.

mod agent;
mod digest;
mod exchange;
mod service;
mod targets;

use std::sync::Arc;

use skyhook_config::target::FileTargets;

use skyhook_worker::{
    local::Local,
    op::{Operation, Running},
    origin::transport::Transport,
    protocol::Carried,
    target::Settings,
};

pub use agent::Agent;
pub use digest::Digest;
pub use exchange::{
    CredentialProblem, Endpoint, Exchange, ExchangeError, ExchangeEvent, Head, HeaderLabel,
};
pub use service::{Service, Stdio};
pub use targets::Targets;

/// The version of the wire a root serves, [`Operations`]. It is bumped, by hand,
/// with every breaking change to what a root's connection carries: to the frames or
/// the handshake, to an operation of the worker's or anything one carries, each of
/// which bumps the worker's own version too, and to an operation only a root serves
/// or anything one carries. Adding an operation to the set is such a change.
pub const VERSION: u32 = 1;

/// The operations a root's connection carries: the worker's, and those only a root
/// serves.
#[derive(Debug)]
pub enum Operations {}

skyhook_worker::extend_operations! {
    Operations on Root, version VERSION;
    Service, Exchange, Agent, Digest, Targets
}

/// An operation only a root performs, with its wire form on a root's connection.
pub trait Wire: Carried<Operations> + Operation<On = Root> {}

impl<O: Carried<Operations> + Operation<On = Root>> Wire for O {}

/// This machine as a session's root: what any target is, the targets of the
/// configuration file it was given, and what a root keeps for its one connection.
#[derive(Clone)]
pub struct Root(Arc<Kept>);

struct Kept {
    local: Local,
    targets: FileTargets,
    headers: exchange::HeaderValues,
}

/// A root given no configuration file.
impl From<Local> for Root {
    fn from(local: Local) -> Self {
        Self::configured(local, FileTargets::default())
    }
}

impl Root {
    pub fn configured(local: Local, targets: FileTargets) -> Self {
        let headers = exchange::HeaderValues::default();
        Self(Arc::new(Kept {
            local,
            targets,
            headers,
        }))
    }
}

impl AsRef<Local> for Root {
    fn as_ref(&self) -> &Local {
        &self.0.local
    }
}

impl Root {
    /// Start `operation` here, in this process. Dropping what this returns stops it.
    pub fn run<O: Wire>(&self, operation: O) -> Running<O, std::convert::Infallible> {
        skyhook_worker::local::perform(operation, self)
    }
}

/// Serve one root's connection over `stream`, in this process, with `root` as its
/// authorization root, on the root `machine` makes of this machine there, until the
/// stream or its host ends it. How it ended is the host's to see.
pub async fn serve(stream: Transport, root: String, machine: impl FnOnce(Local) -> Root + Send) {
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
}
