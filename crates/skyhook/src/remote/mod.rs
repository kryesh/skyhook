//! Remote transport sessions to shims over SSH and WinRM and to a root its host
//! connects, and the platform artifacts deployed as shims.

mod artifact;
pub(crate) mod backend;
mod bootstrap;
mod client;
mod error;
mod launch;
mod manager;
mod route;
mod script;
mod sessionless;
pub(crate) mod stream;

pub use artifact::{ArtifactError, EmbeddedShim, EmbeddedShimCatalog, ShimArtifact};
pub use backend::{
    Caller, Closing, ConnectorError, Lender, Lent, MachineHost, MachineRequest, Machines, Reason,
    RootConnector, ScriptLease,
};
pub(crate) use client::{Flown, Landed};
pub(crate) use error::{Reader, RemoteError, RemoteFault, Unnamed};
pub(crate) use manager::{ConnectedRoot, PreparedConnection, RemoteManager};
pub use sessionless::Initial;
pub(crate) use sessionless::Sessionless;

#[cfg(test)]
pub(crate) mod tests {
    pub(crate) use super::backend::ConnectionFactory;
    pub(crate) use super::manager::tests::{
        Gate, Offline, Said, ServingConnector, ServingFactory, ShimFactory,
    };
}
