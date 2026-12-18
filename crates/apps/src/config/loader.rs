//! File discovery, layer selection and side-effect-free admission of what the files merge to.

use std::{
    fmt,
    path::{Path, PathBuf},
};

use skyhook::config::{
    Refused,
    layer::{Merged, Written},
};
use skyhook_base::decode::{Decode, Diagnostics, Fields, Layer, Node, Reach, Value, named_keys};
use skyhook_base::label::escape_controls;
use skyhook_config::file::{self, Unread};
use skyhook_config::paths::user_files;

#[derive(Clone, Copy, Debug)]
pub struct ConfigFile {
    /// File name within each user configuration directory and `.skyhook`.
    pub name: &'static str,
    pub absent: Absent,
}

/// What a schema is configured as when no discovered file sets anything. Neither hides
/// rejected candidates or a missing explicit file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Absent {
    Defaults,
    /// Nothing: a file is required, and an empty effective document or user candidate
    /// is refused.
    Refused,
}

#[derive(Debug, thiserror::Error)]
enum LayerError {
    #[error("the file contains no settings")]
    Blank,
    #[error("invalid configuration: configuration is empty")]
    Empty,
    #[error("{0}")]
    Invalid(Diagnostics),
}

impl LayerError {
    /// The error as diagnostics: one per refused value, at the file that wrote it, else
    /// one of `path`.
    fn diagnostics(self, path: &Path) -> Vec<ConfigDiagnostic> {
        match self {
            Self::Invalid(diagnostics) => (diagnostics.0.into_iter())
                .map(|diagnostic| {
                    let file = diagnostic.at.file.as_deref().unwrap_or(path);
                    ConfigDiagnostic {
                        path: file.to_path_buf(),
                        position: Some((diagnostic.at.line, diagnostic.at.column)),
                        message: diagnostic.located(),
                    }
                })
                .collect(),
            error => vec![diagnostic(path, error.to_string())],
        }
    }
}

/// A file's settings, each placed where the file writes it.
fn written(node: Node) -> Result<Written, LayerError> {
    match node.value {
        Value::Map(entries) => Ok(Written {
            entries,
            at: node.at,
            layer: Layer::User,
        }),
        _ => Err(LayerError::Blank),
    }
}

/// Where resolution stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolutionStage {
    Explicit,
    Workspace,
    WorkspaceLayer,
    User,
    Effective,
}

impl ResolutionStage {
    /// What failed, as the line above the report's diagnostics.
    fn headline(self, file_name: &str, report: &ConfigReport) -> String {
        match self {
            Self::Explicit => "could not load the selected configuration file".into(),
            Self::Workspace => "could not resolve the workspace".into(),
            Self::WorkspaceLayer => file::workspace_unloaded(file_name),
            Self::User => format!("could not load the user {file_name}"),
            Self::Effective if report.sources.is_empty() => {
                format!("the default {file_name} is invalid")
            }
            Self::Effective => {
                let sources = report.sources.iter().map(|path| path.display().to_string());
                let sources = sources.collect::<Vec<_>>().join(", ");
                format!("the {file_name} merged from {sources} is invalid")
            }
        }
    }
}

/// A fatal layer error. Never includes YAML source excerpts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    pub path: PathBuf,
    /// The line and column of the refused value, when the refusal names one.
    pub position: Option<(u64, u64)>,
    pub message: String,
}

/// One line: controls in the path or message, newlines included, are escaped so that
/// only the report's own line breaks separate diagnostics.
impl fmt::Display for ConfigDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", escape_controls(self.path.display()))?;
        if let Some((line, column)) = self.position {
            write!(f, ":{line}:{column}")?;
        }
        write!(f, ": {}", escape_controls(&self.message))
    }
}

/// Selected layers in merge order and the diagnostics that stopped loading.
#[derive(Clone, Debug, Default)]
pub struct ConfigReport {
    pub sources: Vec<PathBuf>,
    pub diagnostics: Vec<ConfigDiagnostic>,
}

impl fmt::Display for ConfigReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for diagnostic in &self.diagnostics {
            write!(f, "\n  {diagnostic}")?;
        }
        Ok(())
    }
}

/// A typed configuration and the files that produced it.
#[derive(Clone, Debug)]
pub struct ResolvedConfig<T> {
    pub config: T,
    pub sources: Vec<PathBuf>,
}

/// Failure to discover or admit a schema's layered configuration.
#[derive(Debug, thiserror::Error)]
pub enum LayerResolutionError {
    #[error("{}{report}", .stage.headline(.file_name, .report))]
    Resolution {
        file_name: &'static str,
        stage: ResolutionStage,
        report: ConfigReport,
    },
    #[error(
        "no {file_name} found; pass an explicit file or create ~/.config/skyhook/{file_name}{report}"
    )]
    Missing {
        file_name: &'static str,
        report: ConfigReport,
    },
}

impl LayerResolutionError {
    /// Sources selected before failure and what stopped loading.
    pub fn report(&self) -> &ConfigReport {
        match self {
            Self::Resolution { report, .. } | Self::Missing { report, .. } => report,
        }
    }
}

/// Launches already have a canonical workspace. Discovery on its own resolves a
/// named workspace only when it needs the workspace layer.
#[derive(Clone, Copy)]
pub(crate) enum Workspace<'a> {
    Named(&'a Path),
    Resolved(&'a Path),
}

impl<'a, P: AsRef<Path> + ?Sized> From<&'a P> for Workspace<'a> {
    fn from(path: &'a P) -> Self {
        Self::Named(path.as_ref())
    }
}

/// A schema as the applications layer it from its files, each top-level map of named
/// entries by name ([`Merged::overlay`]).
pub(crate) struct Layered<C> {
    pub(crate) file: ConfigFile,
    /// What a decoded document's parts refuse of each other. A user candidate is not
    /// complete: a workspace layer may define what it names.
    pub(crate) check: C,
}

impl<C> Layered<C> {
    /// Resolve the schema as `T` using Skyhook's shared configuration discovery rules.
    ///
    /// An explicit file disables discovery, including workspace resolution. Otherwise
    /// the first user file present wins: `$XDG_CONFIG_HOME/skyhook/<name>`, then
    /// `$HOME/.config/skyhook/<name>`. All errors are fatal,
    /// and the workspace's `.skyhook/<name>` overlays the selected user file.
    ///
    /// YAML must be a mapping, with string keys and no duplicates. The files merge only
    /// the values they write, never defaults; the result is then decoded and checked.
    /// Each user candidate is decoded and checked before it is selected. Workspace
    /// layers may be partial: they are decoded only as part of the effective document.
    /// Decoding and checking must not read credentials, run commands, or otherwise
    /// perform external work.
    pub(crate) async fn resolve<'a, T: Decode + Fields>(
        &self,
        workspace: impl Into<Workspace<'a>>,
        explicit: Option<&Path>,
    ) -> Result<ResolvedConfig<T>, LayerResolutionError>
    where
        C: Fn(&T, bool) -> Vec<Refused>,
    {
        let candidates = explicit
            .is_none()
            .then(|| user_files(self.file.name).collect());
        self.resolve_paths(workspace, explicit, candidates.unwrap_or_default())
            .await
    }

    pub(crate) async fn resolve_paths<'a, T: Decode + Fields>(
        &self,
        workspace: impl Into<Workspace<'a>>,
        explicit: Option<&Path>,
        candidates: Vec<PathBuf>,
    ) -> Result<ResolvedConfig<T>, LayerResolutionError>
    where
        C: Fn(&T, bool) -> Vec<Refused>,
    {
        let selected = explicit.map(Path::to_owned);
        let read =
            skyhook_base::blocking(move || file::discover(selected.as_deref(), candidates)).await;
        self.resolve_read(workspace, explicit.is_some(), read).await
    }

    /// Use the same document that decided whether the command line tethers.
    pub(crate) async fn resolve_read<'a, T: Decode + Fields>(
        &self,
        workspace: impl Into<Workspace<'a>>,
        explicit: bool,
        read: Result<Option<(PathBuf, Node)>, Unread>,
    ) -> Result<ResolvedConfig<T>, LayerResolutionError>
    where
        C: Fn(&T, bool) -> Vec<Refused>,
    {
        let named = named_keys::<T>();
        let mut report = ConfigReport::default();
        let mut merged = Merged::default();
        let stage = if explicit {
            ResolutionStage::Explicit
        } else {
            ResolutionStage::User
        };
        let selected = read.map_err(|error| {
            self.failure(
                &mut report,
                stage,
                vec![diagnostic(&error.path, error.problem.to_string())],
            )
        })?;
        if let Some((path, document)) = selected {
            let mut failed =
                |error: LayerError| self.failure(&mut report, stage, error.diagnostics(&path));
            merged.overlay(written(document).map_err(&mut failed)?, &named);
            let config = self.decode(&merged, explicit).map_err(failed)?;
            report.sources.push(path);
            if explicit {
                return Ok(ResolvedConfig {
                    config,
                    sources: report.sources,
                });
            }
        }

        let resolved;
        let workspace = match workspace.into() {
            Workspace::Resolved(path) => path,
            Workspace::Named(path) => {
                resolved = crate::workspace::resolve(path).await.map_err(|error| {
                    let diagnostics = vec![diagnostic(path, error.problem.to_string())];
                    self.failure(&mut report, ResolutionStage::Workspace, diagnostics)
                })?;
                &resolved
            }
        };
        let workspace_path = crate::workspace::directory(workspace).join(self.file.name);
        let path = workspace_path.clone();
        let read = skyhook_base::blocking(move || file::read(&path)).await;
        let stage = ResolutionStage::WorkspaceLayer;
        let document = read.map_err(|error| {
            self.failure(
                &mut report,
                stage,
                vec![diagnostic(&error.path, error.problem.to_string())],
            )
        })?;
        if let Some(document) = document {
            let layer = written(document).map_err(|error| {
                self.failure(&mut report, stage, error.diagnostics(&workspace_path))
            })?;
            merged.overlay(layer, &named);
            report.sources.push(workspace_path.clone());
        }
        if report.sources.is_empty() && self.file.absent == Absent::Refused {
            return Err(LayerResolutionError::Missing {
                file_name: self.file.name,
                report,
            });
        }
        let config = self.decode(&merged, true).map_err(|error| {
            let path = report.sources.last().unwrap_or(&workspace_path);
            let diagnostics = error.diagnostics(path);
            self.failure(&mut report, ResolutionStage::Effective, diagnostics)
        })?;
        Ok(ResolvedConfig {
            config,
            sources: report.sources,
        })
    }

    fn decode<T: Decode>(&self, merged: &Merged, complete: bool) -> Result<T, LayerError>
    where
        C: Fn(&T, bool) -> Vec<Refused>,
    {
        if merged.is_empty() && self.file.absent == Absent::Refused {
            return Err(LayerError::Empty);
        }
        let check = |config: &T| (self.check)(config, complete);
        merged
            .decode(Reach::Process, check)
            .map_err(LayerError::Invalid)
    }

    fn failure(
        &self,
        report: &mut ConfigReport,
        stage: ResolutionStage,
        diagnostics: Vec<ConfigDiagnostic>,
    ) -> LayerResolutionError {
        report.diagnostics.extend(diagnostics);
        LayerResolutionError::Resolution {
            file_name: self.file.name,
            stage,
            report: std::mem::take(report),
        }
    }
}

fn diagnostic(path: &Path, message: impl Into<String>) -> ConfigDiagnostic {
    ConfigDiagnostic {
        path: path.to_path_buf(),
        position: None,
        message: message.into(),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use indexmap::IndexMap;
    use skyhook_base::decode::Segment;
    use std::assert_matches;

    #[derive(Debug, Decode)]
    #[serde(default)]
    struct ExampleConfig {
        models: IndexMap<String, Entry>,
        roles: IndexMap<String, Entry>,
        limit: usize,
    }

    impl Default for ExampleConfig {
        fn default() -> Self {
            Self {
                models: IndexMap::new(),
                roles: IndexMap::new(),
                limit: 1,
            }
        }
    }

    #[derive(Debug, serde::Serialize, Decode)]
    struct Entry {
        value: usize,
        note: Option<String>,
        cwd: Option<PathBuf>,
    }

    const EXAMPLE: ConfigFile = ConfigFile {
        name: "example.yaml",
        absent: Absent::Defaults,
    };

    /// [`EXAMPLE`] holding an [`ExampleConfig`] of at most `limit` models.
    fn example() -> Layered<impl Fn(&ExampleConfig, bool) -> Vec<Refused>> {
        let check = |config: &ExampleConfig, _complete: bool| {
            let path = vec![Segment::Key("models".into())];
            let exceeded = config.models.len() > config.limit;
            Vec::from_iter(exceeded.then(|| Refused::new(path, "model count exceeds limit")))
        };
        Layered {
            file: EXAMPLE,
            check,
        }
    }

    /// A workspace with a file's user candidates (XDG, then home) and its workspace file,
    /// their directories created and the files left absent.
    pub(in crate::config) struct Fixture {
        _root: tempfile::TempDir,
        pub(in crate::config) workspace: PathBuf,
        pub(in crate::config) xdg: PathBuf,
        pub(in crate::config) home: PathBuf,
        pub(in crate::config) local: PathBuf,
    }

    impl Fixture {
        pub(in crate::config) fn new(file: ConfigFile) -> Self {
            let root = tempfile::tempdir().unwrap();
            let workspace = root.path().join("project");
            let xdg = root.path().join("xdg/skyhook").join(file.name);
            let home = root.path().join("home/.config/skyhook").join(file.name);
            let local = workspace.join(".skyhook").join(file.name);
            for path in [&xdg, &home, &local] {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            }
            Self {
                _root: root,
                workspace,
                xdg,
                home,
                local,
            }
        }

        /// The user candidates, most preferred first.
        pub(in crate::config) fn candidates(&self) -> Vec<PathBuf> {
            vec![self.xdg.clone(), self.home.clone()]
        }

        /// The example file resolved from the fixture's candidates and workspace.
        async fn resolve(&self) -> Result<ResolvedConfig<ExampleConfig>, LayerResolutionError> {
            let (example, candidates) = (example(), self.candidates());
            let resolved = example.resolve_paths(&self.workspace, None, candidates);
            resolved.await
        }

        /// The example file as `explicit` alone holds it.
        async fn explicit(
            &self,
            explicit: &Path,
        ) -> Result<ResolvedConfig<ExampleConfig>, LayerResolutionError> {
            example().resolve(&self.workspace, Some(explicit)).await
        }
    }

    pub(in crate::config) fn write(path: &Path, contents: impl AsRef<[u8]>) {
        std::fs::write(path, contents).unwrap();
    }

    /// Absent files yield the schema's admitted defaults, which an explicit file
    /// or a required file never fall back to.
    #[tokio::test]
    async fn missing_files_use_admitted_defaults() {
        let f = Fixture::new(EXAMPLE);
        let resolved = f.resolve().await.unwrap();
        assert!(resolved.sources.is_empty());
        // Absent candidates are the ordinary case and raise no diagnostic.
        assert_eq!(resolved.config.limit, 1);
        write(&f.local, "{}");
        assert_eq!(f.resolve().await.unwrap().config.limit, 1);

        let required = crate::config::host(None);
        let missing = required.resolve_paths(&f.workspace, None, Vec::new());
        assert_matches!(
            missing.await.unwrap_err(),
            LayerResolutionError::Missing {
                file_name: "config.yaml",
                ..
            }
        );
        let refused = |config: &ExampleConfig, _complete: bool| {
            let path = vec![Segment::Key("limit".into())];
            let message = format!("a limit of {} is refused", config.limit);
            vec![Refused::new(path, message)]
        };
        let defaults = ConfigFile {
            name: "defaults.yaml",
            absent: Absent::Defaults,
        };
        let limited = Layered {
            file: defaults,
            check: refused,
        };
        let error = limited.resolve_paths(&f.workspace, None, Vec::new());
        let error = error.await.unwrap_err();
        assert_matches!(
            error,
            LayerResolutionError::Resolution {
                file_name: "defaults.yaml",
                stage: ResolutionStage::Effective,
                ..
            }
        );
        assert_eq!(
            error.report().diagnostics[0].path,
            f.local.with_file_name("defaults.yaml")
        );
        assert!(error.to_string().contains("a limit of 1 is refused"));

        let explicit = f.home.with_file_name("override.yaml");
        let error = f.explicit(&explicit).await.unwrap_err();
        assert_matches!(
            error,
            LayerResolutionError::Resolution {
                stage: ResolutionStage::Explicit,
                ..
            }
        );
        assert_eq!(error.report().diagnostics[0].path, explicit);
    }

    /// A refusal reads as a headline over one line per diagnostic, each naming the file
    /// read; a refused root says what it was, and controls inside a diagnostic, its
    /// newlines among them, cannot start a line of their own.
    #[tokio::test]
    async fn refusals_render_one_line_per_diagnostic() {
        let f = Fixture::new(EXAMPLE);
        for (text, message) in [
            ("", "the file contains no settings"),
            ("# only a comment\n", "the file contains no settings"),
            (
                "[a, b]",
                "configuration must be a mapping of settings, not a list",
            ),
            (
                "plain",
                "configuration must be a mapping of settings, not a string",
            ),
            (
                "\"bad\\nkey\\u001b\": 1",
                "unknown field `bad\\nkey\\u{1b}`",
            ),
        ] {
            write(&f.xdg, text);
            let error = f.explicit(&f.xdg).await.unwrap_err();
            let rendered = error.to_string();
            let lines = rendered.lines().collect::<Vec<_>>();
            assert_eq!(lines.len(), 2, "{rendered}");
            assert_eq!(lines[0], "could not load the selected configuration file");
            let diagnostic = lines[1].strip_prefix("  ").unwrap();
            let diagnostic = diagnostic.strip_prefix(f.xdg.to_str().unwrap()).unwrap();
            assert!(diagnostic.contains(message), "{text:?}: {diagnostic}");
        }
    }

    /// A refused value is reported at the line and column of the file that wrote it,
    /// a merged entry at its own file's, and the report quotes no text around it.
    #[tokio::test]
    async fn refusals_name_where_the_refused_value_is_written() {
        let f = Fixture::new(EXAMPLE);
        write(
            &f.xdg,
            "limit: 4\nmodels:\n  user: {value: 1, note: do-not-leak}\n",
        );
        let refused = async |text: &str| {
            write(&f.local, text);
            let error = f.resolve().await.unwrap_err();
            assert!(!error.to_string().contains("do-not-leak"), "{error}");
            let diagnostic = error.report().diagnostics.last().unwrap().clone();
            (diagnostic.path, diagnostic.position)
        };
        let nested = "roles:\n  r:\n    value: 1\n    cwd: [x]\n";
        assert_eq!(refused(nested).await, (f.local.clone(), Some((4, 10))));
        let entry = "models:\n  workspace: {value: one}\n";
        assert_eq!(refused(entry).await, (f.local.clone(), Some((2, 22))));
        let top = "# leading comment\nlimit: [1]\n";
        assert_eq!(refused(top).await, (f.local.clone(), Some((2, 8))));
        write(&f.xdg, "\n\nmodels:\n  user: {value: 1, notes: x}\n");
        let error = f.explicit(&f.xdg).await.unwrap_err();
        let diagnostic = &error.report().diagnostics[0];
        assert_eq!(diagnostic.position, Some((4, 20)));
        assert!(
            (diagnostic.to_string()).starts_with(&format!("{}:4:20: ", f.xdg.display())),
            "{diagnostic}"
        );
    }

    /// Missing paths are the only candidates discovery passes over, even with a valid
    /// fallback and a valid workspace layer.
    #[tokio::test]
    async fn discovery_stops_at_the_first_file_present() {
        let f = Fixture::new(EXAMPLE);
        write(&f.home, "models: {kept: {value: 1}}");
        let found = f.resolve().await.unwrap();
        assert_eq!(found.sources, std::slice::from_ref(&f.home));
        assert_eq!(found.config.models["kept"].value, 1);
        write(&f.local, "limit: 2");
        for bytes in [
            &b"\xff\xfe"[..],
            b"",
            b"malformed: [",
            b"limit: bad",
            b"unrecognized: 1",
            b"limit: 0\nmodels: {a: {value: 1}}",
        ] {
            write(&f.xdg, bytes);
            let error = f.resolve().await.unwrap_err();
            assert_eq!(error.report().diagnostics[0].path, f.xdg);
        }
        std::fs::remove_file(&f.xdg).unwrap();
        std::fs::create_dir(&f.xdg).unwrap();
        assert_eq!(
            f.resolve().await.unwrap_err().report().diagnostics[0].path,
            f.xdg
        );
    }
}
