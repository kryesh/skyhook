//! The configuration files the applications read: their discovery where a command line
//! says to find them, the layering of user and workspace files, and what both hand a
//! launch as values.

mod layer;
mod loader;

pub(crate) use layer::host;
pub(crate) use loader::Workspace;
pub use loader::{Absent, ConfigFile, LayerResolutionError};

use crate::args::{ProductArgs, SourceArgs};
use loader::{Layered, ResolvedConfig};
use skyhook::config::Config;
use skyhook::launch::{self, ConfiguredHost, LaunchError, request::ExecutionRequest};
use skyhook::product::{Product, Settings};
use std::path::{Path, PathBuf};

/// The files a launch was configured from, for what the user is told of them.
pub(crate) struct Files {
    /// The main configuration's files, then the product's settings', in merge order.
    pub(crate) sources: Vec<PathBuf>,
    /// The file the product's settings were read from, or its name when none was found.
    settings: Option<PathBuf>,
}

impl Files {
    /// What the product warned of its settings, each said of their file.
    pub(crate) fn warnings(&self, warned: Vec<String>) -> Vec<String> {
        let warned = warned.into_iter().map(|warning| match &self.settings {
            Some(file) => format!("{}: {warning}", file.display()),
            None => warning,
        });
        warned.collect()
    }
}

pub(crate) async fn load<P: Product, A: ProductArgs<P::Launch>>(
    product: &P,
    workspace: Workspace<'_>,
    explicit: Option<&Path>,
    args: &A,
) -> Result<(Config, P::Settings, Files), LayerResolutionError> {
    let declared = product.profile().capabilities;
    let main = host(Some(&declared)).resolve(workspace, explicit).await?;
    let ResolvedConfig {
        config,
        mut sources,
    } = main;
    let Some(file) = A::SETTINGS else {
        let settings = None;
        return Ok((config, P::Settings::default(), Files { sources, settings }));
    };
    let layered = Layered {
        file,
        check: |settings: &P::Settings, _complete: bool| settings.check(),
    };
    let own = layered.resolve(workspace, args.settings()).await?;
    let read = own.sources.last().cloned();
    sources.extend(own.sources);
    let settings = Some(read.unwrap_or_else(|| file.name.into()));
    Ok((config, own.config, Files { sources, settings }))
}

/// Why a product could not be configured for a launch.
#[derive(Debug, thiserror::Error)]
pub enum ConfigureError {
    #[error(transparent)]
    Workspace(#[from] crate::workspace::WorkspaceError),
    #[error(transparent)]
    Files(#[from] LayerResolutionError),
    #[error(transparent)]
    Launch(#[from] LaunchError),
}

/// Configure `product` for the sessions `execution` asks for, from the
/// files `source` and `args` name and what `args` chose for the launch. Beside the launch
/// are the resolved workspace and what the product warned of, for
/// the caller to show before anything refuses the launch.
pub(crate) async fn configure<P: Product>(
    product: &P,
    args: impl ProductArgs<P::Launch>,
    source: &SourceArgs,
    execution: &ExecutionRequest,
) -> Result<(ConfiguredHost, PathBuf, Vec<String>), ConfigureError> {
    // A workspace that cannot be resolved is refused before any file is read.
    let workspace = crate::workspace::resolve(&source.workspace).await?;
    let main = source.config.as_deref();
    let (host, settings, files) =
        load(product, Workspace::Resolved(&workspace), main, &args).await?;
    let (launch, sessions) = (args.launch(), crate::workspace::sessions(&workspace));
    let host = launch::configure(product, settings, launch, host, sessions, execution);
    let mut host = host.await?;
    let warnings = files.warnings(std::mem::take(&mut host.product.warnings));
    Ok((host, workspace, warnings))
}
