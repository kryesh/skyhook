//! What a harness's sessions run with, checked as the harness is made.

use super::{Harness, HarnessError, HostInstructions, QuestionHandler, inbox};
use crate::config::mode::Instructions;
use crate::mcp::McpServerConfig;
use crate::provider::ModelEntry;
use crate::remote::EmbeddedShimCatalog;
use crate::target::TargetsConfig;
use crate::tool::ToolRegistry;
use crate::tool::builtins::HostSkills;
use crate::tool::policy::{AllowAll, Policy};
use skyhook_display::config::delegation::{Delegation, DelegationName, ModelChoice};
use skyhook_display::config::mode::ModeName;
use skyhook_display::product::RootMode;
use skyhook_display::provider::model::ModelRef;
use skyhook_display::tool::policy::ModeCapabilities;
use skyhook_display::{
    config::mode::Mode,
    tool::policy::{CapabilitySet, HostCapability, HostCapabilityDeclaration},
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::fs;

/// Where the root agent of a harness's sessions works.
#[derive(Clone)]
pub enum Root {
    /// In this process, in a directory of its machine.
    Local(PathBuf),
    /// In this process, in a directory of the session's own: `scratch`, beside its
    /// journal, which the session makes as it first opens and which goes with it.
    Scratch,
    /// On the machine the host's connector reaches, in the directory its worker serves
    /// there.
    Remote(Arc<dyn crate::remote::RootConnector>),
    /// No machine or command line serves this opening: the session can be read,
    /// but cannot run on this root.
    Gone(crate::remote::ConnectorError),
}

impl Root {
    pub(super) fn rooting(&self) -> skyhook_display::product::Rooting {
        match self {
            Self::Local(_) | Self::Remote(_) | Self::Gone(_) => {
                skyhook_display::product::Rooting::Workspace
            }
            Self::Scratch => skyhook_display::product::Rooting::Scratch,
        }
    }
}

/// What every session a harness opens runs with. Made by [`HarnessConfig::configured`]
/// or [`HarnessConfig::new`] and then edited; [`Harness::new`] checks it.
#[non_exhaustive]
pub struct HarnessConfig {
    pub root: Root,
    /// Where each session is kept, in a directory of its own.
    pub sessions: PathBuf,
    pub host: skyhook_display::identity::HostName,
    pub models: indexmap::IndexMap<ModelRef, ModelEntry>,
    /// The delegations a session's root may run in, each offering its agents what they
    /// may choose for their children.
    pub delegations: indexmap::IndexMap<DelegationName, Delegation>,
    /// What a new session's root runs on: a delegation, or a model alone.
    pub starts: ModelChoice,
    pub modes: Modes,
    /// What no agent of a new session is granted, which its start journals. The
    /// configuration the harness is given is defined without it.
    pub blocked: ModeCapabilities,
    /// What modes, tool requirements and MCP servers may name of the host's own
    /// capabilities. Declaring one does not grant it.
    pub host_capabilities: Vec<HostCapabilityDeclaration>,
    pub policy: Arc<dyn Policy>,
    pub questions: Option<Arc<dyn QuestionHandler>>,
    pub extension: Arc<dyn crate::product::SessionExtension>,
    /// The schema of every session created, with any tables of the host's own, checked on
    /// every one of the host's reopened.
    pub schema: crate::session::Schema,
    pub tools: ToolRegistry,
    /// The host's templates, which render its persona and its modes' instructions for each
    /// agent, with its section of that agent's context. Reopening renders fresh prompts.
    pub prompts: crate::prompts::Prompts,
    /// The host's own skills, which the `skill` tool offers under those of each session's
    /// workspace.
    pub skills: HostSkills,
    /// The host's instructions, the system's and the user's, which every agent is given
    /// before the workspace's.
    pub instructions: HostInstructions,
    /// The host's MCP servers, each run on the session's root or, a central one, called
    /// from this process, beside which a session gets those of its root's own file;
    /// discovered as each session starts.
    pub mcp: BTreeMap<String, McpServerConfig>,
    pub max_child_depth: usize,
    pub targets: TargetsConfig,
    /// What its sessions' workspace's configuration file gives their roots, laid over the
    /// root's own file's: its targets and MCP servers.
    pub workspace: skyhook_config::file::RootFile,
    /// The platform shims SSH-backed tools and agents are bootstrapped with.
    pub shims: EmbeddedShimCatalog,
    /// Where the session host keeps the output its jobs save that is too large for the
    /// journal: by default its user's spill directory, when the user has a cache
    /// directory. With none, such output is not kept.
    pub spill: Option<PathBuf>,
    /// What the host says of the machines it links, which are targets of the session;
    /// with nothing, it has none.
    pub machines: Option<Arc<dyn crate::remote::MachineHost>>,
    /// What the host warns of the configuration it handed in, which its sessions' warnings
    /// begin with.
    pub warnings: Vec<String>,
    pub(super) coalescing: inbox::Coalescing,
    pub(super) foreground: super::foreground::Limits,
}

/// The modes a harness serves, the one a new session starts in, and whether a message
/// sends its root into another.
#[derive(Clone)]
pub struct Modes {
    pub modes: indexmap::IndexMap<ModeName, Mode<Instructions>>,
    pub default: ModeName,
    /// Fixed, a message sends the root in `default` alone; children take any.
    pub root: RootMode,
}

impl Modes {
    /// `modes`, a new session starting in `default`, its root switching between them.
    pub fn of(modes: indexmap::IndexMap<ModeName, Mode<Instructions>>, default: ModeName) -> Self {
        Self {
            modes,
            default,
            root: RootMode::Switchable,
        }
    }

    /// The modes the root runs in, in configured order.
    pub(super) fn root_modes(&self) -> impl Iterator<Item = (&ModeName, &Mode<Instructions>)> {
        self.root.modes(&self.default, &self.modes)
    }

    /// The most any agent of a session can hold: what the modes its root runs in grant,
    /// and interaction where someone can be `asked`.
    pub(super) fn ceiling(&self, asked: bool) -> CapabilitySet {
        Mode::ceiling(self.root_modes().map(|(_, mode)| mode), asked)
    }

    pub(super) fn sent(&self, name: &ModeName) -> Result<(), HarnessError> {
        if self.modes.contains_key(name) && self.root.runs_in(&self.default, name) {
            Ok(())
        } else {
            Err(HarnessError::UnknownMode(name.clone()))
        }
    }
}

impl HarnessConfig {
    pub fn new(
        root: Root,
        sessions: impl Into<PathBuf>,
        host: skyhook_display::identity::HostName,
        models: indexmap::IndexMap<ModelRef, ModelEntry>,
        starts: impl Into<ModelChoice>,
    ) -> Self {
        Self {
            root,
            sessions: sessions.into(),
            host,
            models,
            delegations: indexmap::IndexMap::new(),
            starts: starts.into(),
            modes: Modes::of(
                crate::config::default_modes(),
                crate::config::default_mode(),
            ),
            blocked: ModeCapabilities::empty(),
            host_capabilities: Vec::new(),
            policy: Arc::new(AllowAll),
            questions: None,
            extension: Arc::new(()),
            schema: crate::session::Schema::JOURNAL,
            tools: ToolRegistry::default(),
            prompts: Default::default(),
            skills: HostSkills::default(),
            instructions: HostInstructions::default(),
            mcp: BTreeMap::new(),
            max_child_depth: crate::config::DEFAULT_MAX_CHILD_DEPTH,
            targets: TargetsConfig::default(),
            workspace: Default::default(),
            shims: EmbeddedShimCatalog::default(),
            spill: skyhook_worker::fs::spill::root(),
            machines: None,
            warnings: Vec::new(),
            coalescing: inbox::Coalescing::default(),
            foreground: super::foreground::Limits::default(),
        }
    }

    /// Sessions serving every model and delegation `choice`'s configuration offers, which
    /// start new sessions on `choice`, in that configuration's modes, MCP servers and
    /// targets, warned of what it leaves out of its delegations.
    pub fn configured(
        choice: &crate::config::ConfiguredChoice,
        root: Root,
        sessions: impl Into<PathBuf>,
        host: skyhook_display::identity::HostName,
    ) -> Self {
        let runtime = choice.config();
        let config = runtime.config();
        let models = runtime.catalog(&host);
        let default = runtime.default_mode().clone();
        let starts = choice.choice().clone();
        Self {
            modes: Modes::of(config.modes.clone(), default),
            delegations: runtime.delegations().clone(),
            max_child_depth: config.max_child_depth,
            mcp: config.mcp.clone(),
            targets: config.targets.clone(),
            warnings: runtime.left_out().iter().map(ToString::to_string).collect(),
            ..Self::new(root, sessions, host, models, starts)
        }
    }

    /// The model `choice` runs on and the delegation it selects, where these sessions
    /// serve them.
    pub(super) fn runs<'a>(
        &'a self,
        choice: &'a ModelChoice,
    ) -> Option<(&'a ModelRef, Option<(&'a DelegationName, &'a Delegation)>)> {
        let (model, delegation) = match choice {
            ModelChoice::Model(model) => (model, None),
            ModelChoice::Delegation(name) => {
                let (name, delegation) = self.delegations.get_key_value(name)?;
                (&delegation.model, Some((name, delegation)))
            }
        };
        self.models
            .contains_key(model)
            .then_some((model, delegation))
    }

    pub(super) fn jobs(&self, store: crate::session::SessionStore) -> crate::job::JobManager {
        let spill = crate::job::output::Spill::kept_in(self.spill.clone());
        crate::job::JobManager::spilling(store, spill)
    }
}

impl Harness {
    /// A harness opening sessions as `config` says, once it holds together: a local
    /// workspace made canonical, a default model it serves, valid model limits, a
    /// starting mode it declares, every host capability it names declared, and sound
    /// target routes.
    pub async fn new(mut config: HarnessConfig) -> Result<Self, HarnessError> {
        // Each session makes its own scratch as it opens; a worker says what directory it
        // serves, as it resolved it.
        if let Root::Local(workspace) = &mut config.root {
            *workspace = spelled(workspace).await?;
        }
        let delegated = config.delegations.values().flat_map(|delegation| {
            let children = delegation.children.iter().map(|(model, _)| model);
            [&delegation.model].into_iter().chain(children)
        });
        let starts = match &config.starts {
            ModelChoice::Model(model) => Some(model),
            ModelChoice::Delegation(name) if config.delegations.contains_key(name) => None,
            ModelChoice::Delegation(name) => {
                return Err(HarnessError::UnknownDelegation(name.clone()));
            }
        };
        let served = |model: &&ModelRef| config.models.contains_key(*model);
        if let Some(model) = starts
            .into_iter()
            .chain(delegated)
            .find(|model| !served(model))
        {
            return Err(HarnessError::UnknownModel(model.clone()));
        }
        for (name, entry) in &config.models {
            let model = name.clone();
            let limits = entry.profile.validate_limits();
            limits.map_err(|error| HarnessError::InvalidModel { model, error })?;
            let max_context = entry.profile.max_context.get();
            let max_output = entry.profile.max_output.get();
            if max_output >= max_context.div_ceil(2) {
                config.warnings.push(format!(
                    "Model `{name}`: max_output ({max_output}) is at least 50% of max_context ({max_context}); \
                     most of the context window will not be used for input before compaction. Consider lowering max_output."
                ));
            }
        }
        let Modes { modes, default, .. } = &config.modes;
        if !modes.contains_key(default) {
            return Err(HarnessError::UnknownMode(default.clone()));
        }
        let named = (modes.values().flat_map(|mode| mode.capabilities.iter()))
            .chain(config.tools.required_capabilities())
            .chain(
                config
                    .mcp
                    .values()
                    .flat_map(|server| server.capabilities().iter()),
            );
        let declared = |host: &HostCapability| {
            (config.host_capabilities.iter()).any(|declared| declared.name == *host)
        };
        if let Some(host) = skyhook_display::tool::policy::undeclared(named, declared).next() {
            return Err(HarnessError::UndeclaredHostCapability(host.clone()));
        }
        config.targets.definitions()?;
        Ok(Self {
            inner: Arc::new(config),
        })
    }
}

/// `workspace` made canonical, which tools can name only when it is text.
pub(super) async fn spelled(workspace: &std::path::Path) -> Result<PathBuf, HarnessError> {
    let workspace = fs::canonicalize(workspace).await?;
    match workspace.to_str() {
        Some(_) => Ok(workspace),
        None => Err(HarnessError::UnspelledWorkspace(workspace)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tests::*;
    use crate::tool::catalog::ToolOptions;
    use skyhook_display::provider::model::LimitsError;
    use std::assert_matches;

    #[derive(serde::Deserialize, schemars::JsonSchema)]
    struct HostInput {}

    fn host_tool(options: ToolOptions) -> ToolRegistry {
        let mut tools = ToolRegistryBuilder::default();
        let review = crate::tests::completing(|_, _: HostInput| async { Ok(()) });
        tools
            .register("review", "Record a review.", options, review)
            .unwrap();
        tools.build()
    }

    /// Tools name the workspace as text, so a workspace that is not is refused
    /// before anything starts.
    #[tokio::test]
    async fn a_workspace_that_is_not_text_is_refused() {
        use std::os::unix::ffi::OsStringExt as _;
        let root = tempfile::tempdir().unwrap();
        let name = std::ffi::OsString::from_vec(b"work-\xff".to_vec());
        let workspace = std::fs::canonicalize(root.path()).unwrap().join(name);
        std::fs::create_dir(&workspace).unwrap();
        let sessions = root.path().join("sessions");
        let config = test_config(&workspace, &sessions, Arc::new(HangingProvider), false);
        let refused = Harness::new(config).await.err().unwrap();
        assert_matches!(refused, HarnessError::UnspelledWorkspace(path) if path == workspace);
    }

    #[tokio::test]
    async fn a_harness_refuses_undeclared_host_capabilities() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let base = || test_config(root.path(), &sessions, Arc::new(HangingProvider), false);
        let host: HostCapability = "host.review".parse().unwrap();
        let capability = Capability::Host(host.clone());
        let mode = |capabilities| Mode {
            capabilities,
            instructions: None,
            hint: None,
            description: None,
        };
        let modes = [
            (mode_name("read"), mode(listed(&[Capability::Read]))),
            (
                mode_name("review"),
                mode(listed(std::slice::from_ref(&capability))),
            ),
        ];
        let server = json!({
            "transport": "stdio",
            "start_command": ["never-started"],
            "capabilities": [capability],
        });
        let server = crate::tests::decode(server).unwrap();
        let modes = || Modes::of(modes.clone().into(), mode_name("read"));
        let cases = [
            (
                "inactive mode",
                HarnessConfig {
                    modes: modes(),
                    ..base()
                },
            ),
            (
                "tool requirement",
                HarnessConfig {
                    tools: host_tool(ToolOptions::default().requires(capability.clone())),
                    ..base()
                },
            ),
            (
                "tool execution capability",
                HarnessConfig {
                    tools: host_tool(ToolOptions::new(vec![capability.clone()])),
                    ..base()
                },
            ),
            (
                "root requirement",
                HarnessConfig {
                    tools: host_tool(ToolOptions::default().requires_for_root(capability.clone())),
                    ..base()
                },
            ),
            (
                "MCP server requirement",
                HarnessConfig {
                    mcp: [("research".to_owned(), server)].into(),
                    ..base()
                },
            ),
        ];
        for (case, config) in cases {
            assert!(
                matches!(Harness::new(config).await, Err(HarnessError::UndeclaredHostCapability(found)) if found == host),
                "{case} must require a declaration"
            );
        }
        let declared = HostCapabilityDeclaration {
            name: host,
            title: "Host action".into(),
        };
        let config = HarnessConfig {
            modes: modes(),
            host_capabilities: vec![declared],
            ..base()
        };
        assert!(Harness::new(config).await.is_ok());
    }

    #[tokio::test]
    async fn a_harness_refuses_invalid_model_profiles() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let base = || test_config(root.path(), &sessions, Arc::new(HangingProvider), false);
        let limit = crate::tests::limit(8);
        let mut bad = base();
        let profile = ModelProfile::new("model".parse().unwrap(), None, limit, limit, false);
        let provider = Arc::new(HangingProvider);
        bad.models
            .extend(models("test", provider, [("bad", profile)]));
        let cases = [
            (
                "missing default",
                HarnessConfig {
                    starts: "test/absent".parse::<ModelRef>().unwrap().into(),
                    ..base()
                },
            ),
            ("output limit", bad),
        ];
        for (case, config) in cases {
            let (model, error) = match Harness::new(config).await {
                Err(HarnessError::UnknownModel(model)) => (model, None),
                Err(HarnessError::InvalidModel { model, error }) => (model, Some(error)),
                other => panic!("{case}: expected a profile error, got {:?}", other.err()),
            };
            let expected = match case {
                "missing default" => ("test/absent", None),
                _ => ("test/bad", Some(LimitsError)),
            };
            assert_eq!((model.to_string().as_str(), error), expected, "{case}");
        }
        assert!(Harness::new(base()).await.is_ok());
    }

    #[tokio::test]
    async fn models_reserving_half_their_context_for_output_warn_whether_selected_or_not() {
        let root = tempfile::tempdir().unwrap();
        let cases = [
            (100, 49, false),
            (100, 50, true),
            (101, 50, false),
            (101, 51, true),
        ];
        let profile = |context, output| ModelProfile {
            max_context: crate::tests::limit(context),
            max_output: crate::tests::limit(output),
            ..crate::tests::profile("test", false)
        };
        let names: Vec<_> = (0..cases.len())
            .map(|index| format!("case-{index}"))
            .collect();
        let profiles: [_; 4] = std::array::from_fn(|index| {
            let (context, output, _) = cases[index];
            (names[index].as_str(), profile(context, output))
        });
        let models = models("test", Arc::new(HangingProvider), profiles);
        let sessions = root.path().join("sessions");
        let workspace = Root::Local(root.path().into());
        let host = "test".parse().unwrap();
        let first: ModelRef = "test/case-0".parse().unwrap();
        let config = HarnessConfig::new(workspace, sessions, host, models, first);
        let harness = Harness::new(config).await.unwrap();
        for (index, &(context, output, warns)) in cases.iter().enumerate() {
            let name = format!("Model `test/case-{index}`:");
            let warned = (harness.inner.warnings.iter()).any(|warning| warning.starts_with(&name));
            assert_eq!(warned, warns, "{context}/{output}");
        }
    }

    /// A harness refuses a starting mode its modes do not declare.
    #[tokio::test]
    async fn a_harness_starts_in_a_declared_mode() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let (look, missing) = (mode_name("look"), mode_name("missing"));
        let modes = Modes::of(
            [(look, mode(&[Capability::Read], None))].into(),
            missing.clone(),
        );
        let config = test_config(root.path(), &sessions, Arc::new(HangingProvider), false);
        let error = Harness::new(HarnessConfig { modes, ..config }).await;
        assert_matches!(error.err().unwrap(), HarnessError::UnknownMode(mode) if mode == missing);
    }
}
