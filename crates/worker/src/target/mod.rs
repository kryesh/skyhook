//! Execution targets as the worker knows them: the trait every operation runs through,
//! the facts a target reports about itself, the settings one connection runs under, and
//! the file a shim installs as.

mod facts;
mod settings;
mod shim;

pub use facts::{Facts, TimeZone, computer_name};
pub use settings::{Settings, SettingsError};
pub use shim::ShimName;

use crate::{
    op::{self, Answer, Never, Running},
    protocol::Wire,
};

use skyhook_base::{
    failure::Failure,
    files::{Entry, ReadFrom},
    path::TargetPath,
};

/// A machine tools run on: the session's own ([`Local`](crate::local::Local)) or
/// one reached over the protocol. Every operation runs there whole.
pub trait Target: Send + Sync {
    /// Why an operation could not reach the target, or its answer come back.
    type Unreachable: std::error::Error + Send + Sync + 'static;

    fn run<O: Wire>(
        &self,
        operation: O,
    ) -> impl Future<Output = Result<Running<O, Self::Unreachable>, Self::Unreachable>> + Send;

    /// An operation that streams nothing, to its end.
    fn call<O: Wire<Event = Never>>(
        &self,
        operation: O,
    ) -> impl Future<Output = Answer<O::End, O::Error, Self::Unreachable>> + Send {
        async move { self.run(operation).await?.end().await }
    }
}

/// The entries of the resolved `directory`, each classified by its own metadata.
pub async fn list<T: Target>(
    target: &T,
    directory: &TargetPath,
) -> Answer<Vec<Entry>, Failure, T::Unreachable> {
    let read = op::Read {
        path: directory.clone(),
        workspace: directory.clone(),
        mode: op::ReadMode::Directory,
        from: ReadFrom::Start,
    };
    let mut running = target.run(read).await?;
    let mut entries = Vec::new();
    while let Some(event) = running.event().await {
        if let op::ReadEvent::Entries(listed) = event {
            entries.extend(listed);
        }
    }
    Ok(running.end().await?.map(|_| entries))
}
