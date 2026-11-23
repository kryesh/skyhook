//! The configuration files the applications read: their discovery where a command line
//! says to find them, the layering of user and workspace files, and what both hand a
//! launch as values.

mod layer;
mod loader;

pub(crate) use layer::host;
pub use loader::{Absent, ConfigFile, LayerResolutionError};

use crate::args::{ProductArgs, SourceArgs};
use loader::{ConfigReport, Layered};
use skyhook::config::Config;
use skyhook::launch::{self, ConfiguredHost, LaunchError, request::ExecutionRequest};
use skyhook::product::{Product, Settings};
use std::path::PathBuf;

/// The files a launch was configured from, for what the user is told of them.
pub(crate) struct Files {
    /// The files selected, in merge order, and the diagnostics of files passed over: the
    /// main configuration's, then the product's settings'.
    pub(crate) report: ConfigReport,
    /// The file the product's settings were read from, or its name when none was found.
    settings: Option<PathBuf>,
}

impl Files {
    /// The diagnostics of files passed over, then what the product `warned` of its
    /// settings, each said of their file.
    pub(crate) fn warnings(&self, warned: Vec<String>) -> Vec<String> {
        let warned = warned.into_iter().map(|warning| match &self.settings {
            Some(file) => format!("{}: {warning}", file.display()),
            None => warning,
        });
        let passed = self.report.diagnostics.iter().map(ToString::to_string);
        passed.chain(warned).collect()
    }
}

pub(crate) async fn load<P: Product, A: ProductArgs<P::Launch>>(
    product: &P,
    source: &SourceArgs,
    args: &A,
) -> Result<(Config, P::Settings, Files), LayerResolutionError> {
    let declared = product.profile().capabilities;
    let main = host(Some(&declared));
    let main = main.resolve(&source.workspace, source.config.as_deref());
    let (host, mut report) = main.await.map(|main| (main.config, main.report))?;
    let Some(file) = A::SETTINGS else {
        let settings = None;
        return Ok((host, P::Settings::default(), Files { report, settings }));
    };
    let layered = Layered {
        file,
        check: |settings: &P::Settings, _complete: bool| settings.check(),
    };
    let own = layered.resolve(&source.workspace, args.settings()).await?;
    let read = own.report.sources.last().cloned();
    report.sources.extend(own.report.sources);
    report.diagnostics.extend(own.report.diagnostics);
    let settings = Some(read.unwrap_or_else(|| file.name.into()));
    Ok((host, own.config, Files { report, settings }))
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
/// are the resolved workspace and what the files' loaders and the product warned of, for
/// the caller to show before anything refuses the launch.
pub(crate) async fn configure<P: Product>(
    product: &P,
    args: impl ProductArgs<P::Launch>,
    source: &SourceArgs,
    execution: &ExecutionRequest,
) -> Result<(ConfiguredHost, PathBuf, Vec<String>), ConfigureError> {
    // A workspace that cannot be resolved is refused before any file is read.
    let workspace = crate::workspace::resolve(&source.workspace).await?;
    let (host, settings, files) = load(product, source, &args).await?;
    let (launch, sessions) = (args.launch(), crate::workspace::sessions(&workspace));
    let host = launch::configure(product, settings, launch, host, sessions, execution);
    let mut host = host.await?;
    let warnings = files.warnings(std::mem::take(&mut host.product.warnings));
    Ok((host, workspace, warnings))
}
