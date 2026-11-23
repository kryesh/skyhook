//! File discovery, layer selection and side-effect-free admission of what the files merge to.

use std::{
    fmt,
    path::{Path, PathBuf},
};

use skyhook::config::{
    Refused,
    layer::{Merged, Written},
};
use skyhook_base::decode::{Decode, Diagnostics, Fields, Layer, Reach, Value, named_keys};
use skyhook_config::file::{self, Problem};
use skyhook_config::paths::user_config_directories;
use skyhook_tools::diagnostic::escape_controls;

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
    #[error("file not found")]
    Missing,
    #[error(transparent)]
    Unread(Problem),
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

/// The settings `path` writes, each placed where the file writes it.
async fn read_layer(path: &Path) -> Result<Written, LayerError> {
    let file =
        std::path::absolute(path).map_err(|error| LayerError::Unread(Problem::Read(error)))?;
    let read = skyhook_base::blocking(move || file::read(&file)).await;
    let node = read.map_err(|unread| LayerError::Unread(unread.problem))?;
    let node = node.ok_or(LayerError::Missing)?;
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
    NoUsableLayer,
    Effective,
}

impl ResolutionStage {
    /// What failed, as the line above the report's diagnostics.
    fn headline(self, file_name: &str, report: &ConfigReport) -> String {
        match self {
            Self::Explicit => "could not load the selected configuration file".into(),
            Self::Workspace => "could not resolve the workspace".into(),
            Self::WorkspaceLayer => format!("could not load the workspace {file_name}"),
            Self::NoUsableLayer => format!("no usable {file_name}; every file found was refused"),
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

/// A rejected candidate or fatal layer error. Never includes YAML source excerpts.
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

/// Selected layers in merge order, plus rejected candidate diagnostics.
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

/// A typed configuration and the selected and rejected files that produced it.
#[derive(Clone, Debug)]
pub struct ResolvedConfig<T> {
    pub config: T,
    pub report: ConfigReport,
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
    /// Sources selected before failure and rejected-candidate diagnostics.
    pub fn report(&self) -> &ConfigReport {
        match self {
            Self::Resolution { report, .. } | Self::Missing { report, .. } => report,
        }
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
    /// the first usable user file wins: `$XDG_CONFIG_HOME/skyhook/<name>`, then
    /// `$HOME/.config/skyhook/<name>`. Missing or invalid candidates are reported,
    /// and the workspace's `.skyhook/<name>` overlays the selected user file.
    /// Invalid workspace files are fatal; explicit files are always required.
    ///
    /// YAML must be a mapping, with string keys and no duplicates. The files merge only
    /// the values they write, never defaults; the result is then decoded and checked.
    /// Each user candidate is decoded and checked before it is selected. Workspace
    /// layers may be partial: they are decoded only as part of the effective document.
    /// Decoding and checking must not read credentials, run commands, or otherwise
    /// perform external work.
    pub(crate) async fn resolve<T: Decode + Fields>(
        &self,
        workspace: &Path,
        explicit: Option<&Path>,
    ) -> Result<ResolvedConfig<T>, LayerResolutionError>
    where
        C: Fn(&T, bool) -> Vec<Refused>,
    {
        // Do not even inspect environment roots or workspace for explicit selection.
        let candidates = if explicit.is_some() {
            Vec::new()
        } else {
            user_config_directories()
                .into_iter()
                .map(|directory| directory.join(self.file.name))
                .collect()
        };
        self.resolve_paths(workspace, explicit, candidates).await
    }

    pub(super) async fn resolve_paths<T: Decode + Fields>(
        &self,
        workspace: &Path,
        explicit: Option<&Path>,
        candidates: Vec<PathBuf>,
    ) -> Result<ResolvedConfig<T>, LayerResolutionError>
    where
        C: Fn(&T, bool) -> Vec<Refused>,
    {
        let named = named_keys::<T>();
        let mut report = ConfigReport::default();
        let mut merged = Merged::default();
        if let Some(path) = explicit {
            let explicit = |report: &mut ConfigReport, error: LayerError| {
                self.failure(report, ResolutionStage::Explicit, error.diagnostics(path))
            };
            let layer = read_layer(path)
                .await
                .map_err(|error| explicit(&mut report, error))?;
            merged.overlay(layer, &named);
            let config = self
                .decode(&merged, true)
                .map_err(|error| explicit(&mut report, error))?;
            report.sources.push(path.to_path_buf());
            return Ok(ResolvedConfig { config, report });
        }

        let mut seen = Vec::new();
        for path in candidates {
            // Relative/absolute identical candidates must not duplicate diagnostics.
            let identity = std::path::absolute(&path).unwrap_or_else(|_| path.clone());
            if seen.contains(&identity) {
                continue;
            }
            seen.push(identity);
            let loaded = match read_layer(&path).await {
                Ok(layer) => {
                    let mut candidate = Merged::default();
                    candidate.overlay(layer, &named);
                    self.decode::<T>(&candidate, false)
                        .map(|_| candidate)
                        .map_err(|error| error.diagnostics(&path))
                }
                // An absent candidate is the ordinary case, not a diagnostic.
                Err(LayerError::Missing) => continue,
                Err(error) => Err(error.diagnostics(&path)),
            };
            match loaded {
                Ok(candidate) => {
                    merged = candidate;
                    report.sources.push(path);
                    break;
                }
                Err(diagnostics) => report.diagnostics.extend(diagnostics),
            }
        }

        let workspace = crate::workspace::resolve(workspace)
            .await
            .map_err(|error| {
                let diagnostics = vec![diagnostic(workspace, error.problem.to_string())];
                self.failure(&mut report, ResolutionStage::Workspace, diagnostics)
            })?;
        let workspace_path = crate::workspace::directory(&workspace).join(self.file.name);
        match read_layer(&workspace_path).await {
            Ok(layer) => {
                merged.overlay(layer, &named);
                report.sources.push(workspace_path.clone());
            }
            Err(LayerError::Missing) => {}
            Err(error) => {
                let diagnostics = error.diagnostics(&workspace_path);
                let stage = ResolutionStage::WorkspaceLayer;
                return Err(self.failure(&mut report, stage, diagnostics));
            }
        }
        if report.sources.is_empty() {
            if !report.diagnostics.is_empty() {
                return Err(LayerResolutionError::Resolution {
                    file_name: self.file.name,
                    stage: ResolutionStage::NoUsableLayer,
                    report,
                });
            }
            if self.file.absent == Absent::Refused {
                return Err(LayerResolutionError::Missing {
                    file_name: self.file.name,
                    report,
                });
            }
        }
        let config = self.decode(&merged, true).map_err(|error| {
            let path = report.sources.last().unwrap_or(&workspace_path);
            let diagnostics = error.diagnostics(path);
            self.failure(&mut report, ResolutionStage::Effective, diagnostics)
        })?;
        Ok(ResolvedConfig { config, report })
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
            report: report.clone(),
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

    #[derive(Debug, Decode)]
    #[expect(dead_code, reason = "documents write the optional keys; none is read")]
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
        assert!(resolved.report.sources.is_empty());
        // Absent candidates are the ordinary case and raise no diagnostic.
        assert!(resolved.report.diagnostics.is_empty());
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

    /// Discovery takes the first usable candidate: an absent one is silent, a
    /// refused one is reported once, and with none usable the workspace file alone
    /// configures.
    #[tokio::test]
    async fn candidates_fall_back_past_refusals_once_each() {
        let f = Fixture::new(EXAMPLE);
        write(&f.home, "models:\n  kept: {value: 1}\n");
        let candidates = vec![f.xdg.clone(), f.xdg.clone(), f.home.clone()];
        let example = example();
        let resolve = || example.resolve_paths(&f.workspace, None, candidates.clone());
        let refusals: [Option<&[u8]>; 8] = [
            None,
            Some(b"DIRECTORY"), // read failure, works even when tests run as root
            Some(b"\xff\xfe"),  // invalid UTF-8
            Some(b""),          // not a mapping
            Some(b"malformed: ["), // YAML
            Some(b"limit: bad"), // type
            Some(b"unrecognized: 1"), // unknown field
            Some(b"limit: 0\nmodels:\n  a: {value: 1}"), // check
        ];
        for refused in refusals {
            if f.xdg.is_dir() {
                std::fs::remove_dir(&f.xdg).unwrap();
            }
            match refused {
                Some(b"DIRECTORY") => std::fs::create_dir(&f.xdg).unwrap(),
                Some(bytes) => write(&f.xdg, bytes),
                None => {}
            }
            let resolved = resolve()
                .await
                .unwrap_or_else(|error| panic!("{refused:?}: {error}"));
            assert_eq!(resolved.report.sources, std::slice::from_ref(&f.home));
            let diagnostics = &resolved.report.diagnostics;
            assert_eq!(
                diagnostics.len(),
                usize::from(refused.is_some()),
                "{refused:?}"
            );
            assert!(
                diagnostics
                    .iter()
                    .all(|diagnostic| diagnostic.path == f.xdg)
            );
            let config = resolved.config;
            assert_eq!(config.models.keys().collect::<Vec<_>>(), ["kept"]);
        }
        std::fs::remove_file(&f.home).unwrap();
        write(&f.local, "models:\n  local: {value: 2}\n");
        for (candidates, diagnostics) in [(candidates.clone(), 1), (Vec::new(), 0)] {
            let resolved = example.resolve_paths(&f.workspace, None, candidates);
            let resolved = resolved.await.unwrap();
            assert_eq!(resolved.report.sources, std::slice::from_ref(&f.local));
            assert_eq!(resolved.report.diagnostics.len(), diagnostics);
            assert_eq!(resolved.config.models["local"].value, 2);
        }
    }
}
