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
pub(crate) mod stream;

pub use artifact::{ArtifactError, EmbeddedShim, EmbeddedShimCatalog, ShimArtifact};
#[cfg(test)]
pub(crate) use backend::ConnectionFactory;
pub use backend::{
    Closing, ConnectorError, Lender, Lent, MachineHost, MachineRequest, Machines, Reason,
    RootConnector,
};
pub(crate) use client::{Flown, Landed};
pub(crate) use error::{Reader, RemoteError, RemoteFault, Unnamed};
#[cfg(test)]
pub(crate) use manager::tests::{Said, ServingConnector, ServingFactory, ShimFactory};
pub(crate) use manager::{ConnectedRoot, PreparedConnection, RemoteManager};
