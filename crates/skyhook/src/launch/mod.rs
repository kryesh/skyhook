//! Opening a product's sessions for a front end, attended or not: the configuration it
//! hands in with the product's edit, the root's model and mode, what it supplies each
//! session, the approval policy, and the session.
pub mod request;
pub mod startup;

use crate::config::mode::Instructions;
use crate::product::{Error, Opening, Product, SessionContext, SessionExtension, SessionFactory};
use crate::{
    agent::{Harness, HarnessConfig, HarnessError, HostInstructions, Root, SessionHandle},
    config::{Config, ConfigError, ConfiguredChoice},
    interaction::{Prompt, UiInteraction, policy::HostApprovalPolicy},
    remote::EmbeddedShimCatalog,
    session::{Schema, SessionError},
    tool::{
        builtins::HostSkills,
        policy::{AllowAll, Policy},
    },
};
use request::ExecutionRequest;
use skyhook_base::decode::Expected;
use skyhook_display::config::delegation::{DelegationName, ModelChoice};
use skyhook_display::config::mode::{Mode, ModeName};
use skyhook_display::identity::SessionId;
use skyhook_display::interaction::ApprovalMode;
use skyhook_display::product::Profile;
use skyhook_display::product::RootMode;
use skyhook_display::product::form::Mismatch;
use skyhook_display::product::form::ScopeReply;
use skyhook_display::provider::model::{ModelRef, ProviderName};
use skyhook_display::tool::policy::{CapabilitySet, ModeCapabilities};
use skyhook_display::{Attendance, FirstMessage};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};
use tokio::sync::{mpsc, watch};

/// Which providers' backends, the API root and codec their models are served at, the
/// catalogs of a launch disclose to its front ends.
#[derive(Clone, Debug, Default)]
pub enum Backends {
    /// Every provider's: the front end is the host's own.
    #[default]
    All,
    Of(Vec<ProviderName>),
}

impl Backends {
    pub(crate) fn disclose(&self, provider: &ProviderName) -> bool {
        match self {
            Self::All => true,
            Self::Of(disclosed) => disclosed.contains(provider),
        }
    }
}

/// Why a session could not be created or resumed.
#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error(transparent)]
    Product(#[from] Error),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Harness(#[from] HarnessError),
    #[error(transparent)]
    Scope(#[from] Mismatch),
    /// An opening blocked a capability its product does not declare.
    #[error(transparent)]
    Capability(#[from] skyhook_display::tool::policy::UnknownCapability),
    /// An opening blocked what its product's root cannot run without.
    #[error(transparent)]
    Required(#[from] skyhook_display::product::Required),
    /// An opening named an approval mode where a new session has no choice of one.
    #[error("{}", skyhook_display::Refusal::Unswitched)]
    Unswitched,
    /// An opening named a model its launch's configuration does not have.
    #[error("{}", skyhook_display::Refusal::UnknownModel(.0.clone()))]
    UnknownModel(ModelRef),
    /// An opening named a delegation its launch's configuration does not offer.
    #[error("{}", skyhook_display::Refusal::UnknownDelegation(.0.clone()))]
    UnknownDelegation(DelegationName),
}

/// What a host supplies the sessions a launch opens, beside the directory it keeps them
/// in. The library finds none of it itself.
#[derive(Clone)]
pub struct Hosting {
    pub root: Root,
    /// The host's own skills, which the `skill` tool offers under the workspace's.
    pub skills: HostSkills,
    /// The host's instructions, the system's and the user's, which every agent is given
    /// before the workspace's.
    pub instructions: HostInstructions,
    /// The shims remote targets are bootstrapped with.
    pub catalog: EmbeddedShimCatalog,
    /// Where job output too large for a journal is kept, if anywhere.
    pub spill: Option<PathBuf>,
    /// What the host says of the machines it links, if it links any.
    pub machines: Option<Arc<dyn crate::remote::MachineHost>>,
}

/// How the sessions of a launch are approved, which its host says as it prepares the
/// launch.
#[derive(Clone)]
pub enum Approvals {
    /// As each session's approval mode says: it starts in the configuration's
    /// `default_approvals`, or the one its opening names, and any of its viewers
    /// switches it. A batch job, which nobody attends, allows every call.
    Mode,
    /// By this policy of the host's alone, which no viewer switches: what it allows
    /// runs unasked.
    Policy(Arc<dyn Policy>),
}

/// A product configured for one launch, its configuration admitted for one opening of a
/// session, without what that session blocks, and its root's model and mode selected:
/// what a front end is told of the launch and reads its saved sessions with, and opens
/// its sessions from, on what a [`Hosting`] supplies, through
/// [`display::Sessions`](crate::display::Sessions).
#[derive(Clone)]
pub struct Launch {
    pub(crate) product: ConfiguredProduct,
    /// What a new session's root starts on.
    pub(crate) choice: ConfiguredChoice,
    /// The mode a new session's root starts in. A front end names one of the launch's
    /// modes and never capabilities.
    pub(crate) mode: ModeName,
    pub(crate) approvals: Approvals,
    /// The approval mode a new session starts in where its approvals are a choice.
    starts: ApprovalMode,
    pub(crate) mcp: BTreeSet<String>,
    /// Whether anyone attends the session it opens.
    pub(crate) attendance: Attendance,
    /// What no agent of the session is granted: its configuration was admitted without
    /// it.
    pub(crate) blocked: ModeCapabilities,
    /// What its workspace's configuration file gives its sessions besides its modes.
    pub(crate) workspace: crate::config::workspace::Workspace,
}

/// What a launch opens. Only a new session can take a scope and a first message.
pub(crate) enum Start<'a> {
    New {
        id: SessionId,
        scope: Option<&'a ScopeReply>,
        message: Option<FirstMessage>,
    },
    Resume(SessionId),
}

impl Launch {
    /// This launch running `choice` of its own configuration, its root in `mode` of that
    /// configuration where one is named, and otherwise as the launch was prepared, its
    /// sessions starting in `approvals` where one is named and getting the servers of
    /// that configuration `mcp` names. A named approval mode is refused where whoever
    /// attends a new session has no choice of one.
    pub(crate) fn selecting(
        self,
        choice: &ModelChoice,
        mode: Option<&ModeName>,
        approvals: Option<ApprovalMode>,
        mcp: BTreeSet<String>,
    ) -> Result<Self, LaunchError> {
        let config = self.choice.config();
        let root = self.product.profile.root_mode;
        let mode = match mode {
            Some(mode) => config.select_mode(mode, root)?.clone(),
            None => self.mode.clone(),
        };
        let starts = match (approvals, self.new_approvals()) {
            (Some(_), None) => return Err(LaunchError::Unswitched),
            (named, _) => named.unwrap_or(self.starts),
        };
        let configured = &config.config().mcp;
        if let Some(name) = mcp.iter().find(|name| !configured.contains_key(*name)) {
            let configured = Expected(configured.keys().cloned().collect());
            let name = name.clone();
            return Err(ConfigError::Mcp { name, configured }.into());
        }
        let unknown = |_| match choice {
            ModelChoice::Model(model) => LaunchError::UnknownModel(model.clone()),
            ModelChoice::Delegation(name) => LaunchError::UnknownDelegation(name.clone()),
        };
        Ok(Self {
            choice: config.select(choice).map_err(unknown)?,
            mode,
            starts,
            mcp,
            ..self
        })
    }

    /// Open the session on what `hosting` supplies. A new session's scope answers
    /// are refused unless its factory's form offers them.
    pub(crate) async fn open(
        &self,
        hosting: &Hosting,
        start: Start<'_>,
    ) -> Result<OpenedSession, LaunchError> {
        let opening = match &start {
            Start::New { scope, .. } => Opening::New(*scope),
            Start::Resume(id) => Opening::Resume(*id),
        };
        let context = self.context(opening);
        if let Opening::New(Some(reply)) = opening {
            let form = self.product.factory.form(context);
            form.ok_or(Mismatch::Unasked)?.admit(reply)?;
        }
        let product = &self.product;
        let (root, host) = (hosting.root.clone(), product.profile.host.clone());
        let mut config = HarnessConfig::configured(&self.choice, root, &product.sessions, host);
        config.mcp.retain(|name, _| self.mcp.contains(name));
        config.host_capabilities = product.profile.capabilities.clone();
        config.schema = product.schema;
        config.skills = hosting.skills.clone();
        config.instructions = hosting.instructions.clone();
        let said = self.workspace.said().map(ToOwned::to_owned);
        let warnings = product.warnings.iter().cloned().chain(said);
        config.warnings.splice(0..0, warnings);
        config.workspace = self.workspace.given();
        let mut root_mode = product.profile.root_mode;
        // A resumed session continues in its own mode, which may not be configured.
        if let Opening::New(_) = opening {
            config.modes.default = self.mode.clone();
            if self.attendance == Attendance::Batch {
                root_mode = RootMode::Fixed;
            }
        }
        config.modes.root = root_mode;
        config.shims = hosting.catalog.clone();
        config.machines = hosting.machines.clone();
        config.spill = hosting.spill.clone();
        config.blocked = self.blocked.clone();
        // Whoever attends a session is asked through a prompt channel of its own.
        let attended = (self.attendance == Attendance::Attended).then(UiInteraction::new);
        let (ui, asked) = attended.map(|(ui, asked)| (Arc::new(ui), asked)).unzip();
        let mut approvals = None;
        config.policy = match (&self.approvals, &ui) {
            (Approvals::Policy(policy), _) => policy.clone(),
            (Approvals::Mode, Some(ui)) => {
                let mode = approvals.insert(watch::Sender::new(self.starts));
                let (ui, mode) = ((**ui).clone(), mode.subscribe());
                Arc::new(HostApprovalPolicy { ui, mode })
            }
            // Nobody attends to answer: the guides state the risk.
            (Approvals::Mode, None) => Arc::new(AllowAll),
        };
        config.questions = ui.map(|ui| ui as _);
        (product.factory).prepare(&mut config, context).await?;
        let extension = config.extension.clone();
        let harness = Harness::new(config).await?;
        let (session, first) = match start {
            Start::Resume(id) => (harness.resume_session(id).await?, None),
            Start::New {
                id,
                message: Some(message),
                ..
            } => {
                let (session, first) = harness.new_session_holding(id, message).await?;
                (session, Some(first))
            }
            Start::New {
                id, message: None, ..
            } => (harness.new_session(id).await?, None),
        };
        Ok(OpenedSession {
            session,
            extension,
            approvals,
            asked,
            first,
        })
    }
}

pub(crate) struct OpenedSession {
    pub(crate) session: SessionHandle,
    pub(crate) extension: Arc<dyn SessionExtension>,
    /// The session's approval mode, where its viewers switch it.
    pub(crate) approvals: Option<watch::Sender<ApprovalMode>>,
    /// What the session asks whoever attends it: none where nobody does.
    pub(crate) asked: Option<mpsc::UnboundedReceiver<Prompt>>,
    /// The first turn of a new session opened holding its first message.
    pub(crate) first: Option<crate::agent::FirstTurn>,
}

impl Launch {
    /// What a new root of the session it opens holds in `mode`: all the mode grants, and
    /// no `agents` where nothing may be delegated.
    pub(crate) fn new_root(&self, mode: &Mode<Instructions>) -> CapabilitySet {
        let asked = self.attendance == Attendance::Attended;
        let depth = self.choice.config().config().max_child_depth;
        Mode::ceiling([mode], asked).for_agent(depth)
    }

    /// The modes a new session of it may be opened in, in order: those its product's rule
    /// lets a root start in, whoever attends it.
    pub(crate) fn start_modes(&self) -> impl Iterator<Item = (&ModeName, &Mode<Instructions>)> {
        let runtime = self.choice.config();
        let root = self.product.profile.root_mode;
        root.modes(runtime.default_mode(), &runtime.config().modes)
    }

    /// The approval mode a new session starts in, which its viewers switch: none where
    /// the host's own policy decides its approvals, or nobody attends it.
    pub(crate) fn new_approvals(&self) -> Option<ApprovalMode> {
        match (&self.approvals, self.attendance) {
            (Approvals::Mode, Attendance::Attended) => Some(self.starts),
            (Approvals::Mode, Attendance::Batch) | (Approvals::Policy(_), _) => None,
        }
    }

    pub(crate) fn context<'a>(&'a self, opening: Opening<'a>) -> SessionContext<'a> {
        SessionContext {
            sessions: &self.product.sessions,
            opening,
        }
    }
}

/// A product configured for one launch, attended or not, before its configuration is
/// admitted and its root selected.
#[derive(Clone)]
pub struct ConfiguredHost {
    /// The configuration as the product left it, which the host may narrow further
    /// before the launch admits it.
    pub config: Config,
    pub product: ConfiguredProduct,
}

/// What configuring a product for one launch made beside its configuration, which the
/// launch carries unchanged.
#[derive(Clone)]
pub struct ConfiguredProduct {
    pub profile: Profile,
    pub(crate) schema: Schema,
    pub(crate) factory: Arc<dyn SessionFactory>,
    /// What the product warned of its settings: shown with each session's own warnings,
    /// unless the host takes them to show itself.
    pub warnings: Vec<String>,
    /// Whose backends the launch's catalogs disclose: every provider's unless the host
    /// says otherwise.
    pub backends: Backends,
    pub(crate) sessions: PathBuf,
    /// The delegations the product's configuration adds or replaces of the shared ones:
    /// the product's own, which its catalogs mark as such.
    pub(crate) own_delegations: BTreeSet<DelegationName>,
}

/// Configure `product` over `config`, the configuration its host read or built, with the
/// `settings` its host keeps for it and what this `launch` chose, for the sessions `request`
/// asks for. Its host keeps them under `sessions`, each in a directory of its own, which is
/// where the launch creates and resumes them.
pub async fn configure<P: Product>(
    product: &P,
    settings: P::Settings,
    launch: P::Launch,
    mut config: Config,
    sessions: PathBuf,
    request: &ExecutionRequest,
) -> Result<ConfiguredHost, LaunchError> {
    let context = SessionContext {
        sessions: &sessions,
        opening: request.resume.map_or(Opening::New(None), Opening::Resume),
    };
    let shared = config.delegations.clone();
    let configured = product
        .configure(&mut config, settings, launch, context)
        .await?;
    let own_delegations = (config.delegations.iter())
        .filter(|(name, delegation)| shared.get(*name) != Some(*delegation))
        .map(|(name, _)| name.clone())
        .collect();
    let product = ConfiguredProduct {
        profile: product.profile(),
        schema: crate::product::schema(product),
        factory: configured.factory,
        warnings: configured.warnings,
        backends: Backends::All,
        sessions,
        own_delegations,
    };
    Ok(ConfiguredHost { config, product })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::product::{Configured, NoSettings, Skyhook};
    use request::ExecutionRequest;
    use skyhook_display::product::RootMode;
    use skyhook_display::product::form::{Choice, Field, FieldKind, FieldValue, ScopeForm};
    use std::assert_matches;
    use std::path::Path;

    /// A product whose configuration edit selects a mode of its own, `inspect`, offers a
    /// delegation of its own, `own`, in place of the shared `replaced`, and reports a warning
    /// carrying a control sequence.
    pub(super) struct Configuring;
    impl Product for Configuring {
        type Settings = NoSettings;
        type Launch = ();
        fn profile(&self) -> Profile {
            Skyhook.profile()
        }
        async fn configure(
            &self,
            config: &mut Config,
            _: NoSettings,
            (): (),
            _: SessionContext<'_>,
        ) -> Result<Configured, Error> {
            config.default_mode = "inspect".parse().unwrap();
            config
                .modes
                .insert(config.default_mode.clone(), config.modes["general"].clone());
            let mut own = delegation();
            own.children = [("test/first".parse().unwrap(), "Its own".parse().unwrap())]
                .into_iter()
                .collect();
            for name in ["own", "replaced"] {
                config
                    .delegations
                    .insert(name.parse().unwrap(), own.clone());
            }
            Ok(Configured {
                warnings: vec!["fixture warning\u{1b}[31m".into()],
                ..Configured::default()
            })
        }
    }

    /// A delegation of [`CONFIG`]'s model offering its agents nothing.
    fn delegation() -> skyhook_display::config::delegation::Delegation {
        skyhook_display::config::delegation::Delegation {
            model: "test/first".parse().unwrap(),
            children: Default::default(),
        }
    }

    /// The plain product, as a host holds it.
    pub(crate) fn skyhook() -> Arc<dyn crate::product::Hosted> {
        Arc::new(Skyhook)
    }

    /// A configuration with one model, `test/first`, on an unreachable server. Its models
    /// come last, so a test can list more after them.
    pub(crate) const CONFIG: &str = "providers:\n  test:\n    dialect: compatible\n    codec: chat_completions\n    base_url: http://127.0.0.1:1\n    models:\n      first:\n        model: fixture\n        max_context: 128000\n        max_output: 4096\n";

    /// [`CONFIG`], parsed.
    pub(crate) fn test_config() -> Config {
        Config::from_yaml(CONFIG).unwrap()
    }

    /// A new session's request for the configured default model.
    const NEW: ExecutionRequest = ExecutionRequest { resume: None };

    /// What a host with no skills, instructions or shims supplies sessions working in
    /// `root`.
    pub(crate) fn hosting(root: &Path) -> Hosting {
        Hosting {
            root: Root::Local(root.to_owned()),
            skills: HostSkills::default(),
            instructions: HostInstructions::default(),
            catalog: EmbeddedShimCatalog::default(),
            spill: None,
            machines: None,
        }
    }

    /// Skyhook configured by `config` for an interactive invocation, its sessions kept in
    /// `root`'s `kept`.
    fn host(root: &Path, config: Config) -> ConfiguredHost {
        let product = ConfiguredProduct {
            profile: Skyhook.profile(),
            schema: Schema::JOURNAL,
            factory: Arc::new(()),
            warnings: Vec::new(),
            backends: Backends::All,
            sessions: root.join("kept"),
            own_delegations: BTreeSet::new(),
        };
        ConfiguredHost { config, product }
    }

    /// An interactive invocation for `root` with `config`'s first model, its sessions
    /// kept in `root`'s `kept`.
    pub(crate) fn startup(root: &Path, config: &RuntimeConfig) -> startup::Startup {
        startup::Startup {
            host: host(root, config.config().clone()),
            approvals: Approvals::Mode,
            workspace: Default::default(),
        }
    }

    /// The [`startup`]'s launch of an attended opening.
    pub(crate) fn launch(root: &Path, config: &RuntimeConfig) -> Launch {
        startup(root, config)
            .new_session(Attendance::Attended, &ModeCapabilities::empty())
            .unwrap()
    }

    /// A [`startup`] of [`test_config`] with a second mode, `other`, defined as the
    /// default is, its product's root taking its mode as `root_mode` says.
    pub(crate) fn moded(root: &Path, root_mode: RootMode) -> (startup::Startup, ModeName) {
        let mut config = test_config();
        let other: ModeName = "other".parse().unwrap();
        let general = config.modes["general"].clone();
        let described = skyhook_display::config::mode::Mode {
            description: Some("Another".parse().unwrap()),
            ..general
        };
        config.modes.insert(other.clone(), described);
        let mut startup = startup(root, &config.into_runtime().unwrap());
        startup.host.product.profile.root_mode = root_mode;
        (startup, other)
    }

    /// `startup`, its sessions prepared by `factory`.
    pub(crate) fn producing(
        mut startup: startup::Startup,
        factory: Arc<dyn SessionFactory>,
    ) -> startup::Startup {
        startup.host.product.factory = factory;
        startup
    }

    pub(super) fn unprompted(id: SessionId) -> Start<'static> {
        Start::New {
            id,
            scope: None,
            message: None,
        }
    }

    /// A launch keeps each session in a directory of its own where its host says.
    #[tokio::test]
    async fn sessions_are_kept_where_the_host_says() {
        let root = tempfile::tempdir().unwrap();
        let configured = test_config().into_runtime().unwrap();
        let launch = launch(root.path(), &configured);
        let id = SessionId::generate().unwrap();
        let hosting = hosting(root.path());
        let session = launch.open(&hosting, unprompted(id));
        let session = session.await.unwrap().session;
        let kept = root.path().join("kept").join(id.to_string());
        assert!(kept.join("session.db").is_file());
        session.shutdown().await.unwrap();
    }

    /// A new session gets the MCP servers its opening names, of those configured, alone.
    #[tokio::test]
    async fn a_new_session_gets_the_mcp_servers_its_opening_names() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config();
        let server = "transport: stdio\n    start_command: [absent]";
        let servers = format!("mcp:\n  first:\n    {server}\n  second:\n    {server}\n");
        config.mcp = Config::from_yaml(&servers).unwrap().mcp;
        let configured = config.into_runtime().unwrap();
        let named = BTreeSet::from(["second".to_owned()]);
        let model = ModelChoice::Model("test/first".parse().unwrap());
        let launch = launch(root.path(), &configured).selecting(&model, None, None, named);
        let (launch, hosting) = (launch.unwrap(), hosting(root.path()));
        let id = SessionId::generate().unwrap();
        let session = launch.open(&hosting, unprompted(id)).await.unwrap().session;
        let mcp = session.store().observe().snapshot.mcp;
        assert_eq!(Vec::from_iter(mcp.keys()), ["second"]);
        session.shutdown().await.unwrap();
    }

    /// A session holds at most what the modes its root runs in grant: every mode for a
    /// root that switches, the one a new batch job starts in, and interaction only where
    /// someone attends.
    #[tokio::test]
    async fn the_ceiling_follows_the_modes_the_root_runs_in() {
        use skyhook_display::tool::policy::Capability::{Exec, Interactive, Read};
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config();
        config.modes = crate::config::Config::from_yaml("modes:\n  wide:\n    capabilities: [read, exec]\n  narrow:\n    capabilities: [read]\n  none:\n    capabilities: []").unwrap().modes;
        config.modes.shift_remove("general");
        config.default_mode = "wide".parse().unwrap();
        let config = config.into_runtime().unwrap();
        let mut launch = launch(root.path(), &config);
        let hosting = hosting(root.path());
        let batch = SessionId::generate().unwrap();
        let new = || unprompted(SessionId::generate().unwrap());
        for (mode, attendance, start, expected) in [
            (
                "none",
                Attendance::Attended,
                new(),
                &[Read, Exec, Interactive][..],
            ),
            ("narrow", Attendance::Batch, new(), &[Read]),
            ("none", Attendance::Batch, unprompted(batch), &[]),
            // The batch job before, resumed, may be sent into any mode.
            (
                "none",
                Attendance::Batch,
                Start::Resume(batch),
                &[Read, Exec],
            ),
        ] {
            launch.mode = mode.parse().unwrap();
            launch.attendance = attendance;
            let session = launch.open(&hosting, start).await.unwrap().session;
            let modes: Vec<_> = session.modes().collect();
            let grants = modes.iter().flat_map(|(_, _, grants)| grants.iter());
            let held = CapabilitySet::from_iter(grants.cloned());
            assert!(held.iter().eq(expected), "{mode} {attendance:?}: {held:?}");
            session.shutdown().await.unwrap();
        }
    }

    /// A factory whose form asks how far to go: low or high.
    struct Leveled;
    impl SessionFactory for Leveled {
        fn form(&self, _: SessionContext<'_>) -> Option<ScopeForm> {
            let level = Choice::new(vec!["low".into(), "high".into()], 0)?;
            Some(ScopeForm {
                title: "Scope".into(),
                fields: vec![Field {
                    name: "level".into(),
                    prompt: "How far".into(),
                    kind: FieldKind::Choice(level),
                }],
                message: "Start.".into(),
            })
        }
    }

    /// A launch refuses scope answers its factory's form does not offer, whoever
    /// sent them, and creates the session for answers it does.
    #[tokio::test]
    async fn a_launch_admits_only_the_scope_answers_its_form_offers() {
        let root = tempfile::tempdir().unwrap();
        let mut launch = launch(root.path(), &test_config().into_runtime().unwrap());
        launch.product.factory = Arc::new(Leveled);
        let create = async |answer| {
            let reply = vec![FieldValue::Choice(answer)];
            let id = SessionId::generate().unwrap();
            let start = Start::New {
                id,
                scope: Some(&reply),
                message: None,
            };
            launch.open(&hosting(root.path()), start).await
        };
        let refused = create(2).await.err();
        assert_matches!(refused, Some(LaunchError::Scope(Mismatch::Field(field))) if field == "level");
        let session = create(1).await.unwrap().session;
        session.shutdown().await.unwrap();
    }

    /// A product edits the resolved configuration before it is admitted; the delegations
    /// it adds or replaces are its own, and those it keeps are shared.
    #[tokio::test]
    async fn product_configuration_precedes_admission() {
        let root = tempfile::tempdir().unwrap();
        let mut config = test_config();
        config.default_mode = "unknown".parse().unwrap();
        for name in ["shared", "replaced"] {
            config
                .delegations
                .insert(name.parse().unwrap(), delegation());
        }
        assert!(config.clone().into_runtime().is_err());
        let sessions = root.path().join("kept");
        let (product, settings) = (Configuring, NoSettings {});
        let host = configure(&product, settings, (), config, sessions, &NEW);
        let host = host.await.unwrap();
        assert_eq!(host.product.warnings, ["fixture warning\u{1b}[31m"]);
        let own = Vec::from_iter(host.product.own_delegations.iter().map(ToString::to_string));
        assert_eq!(own, ["own", "replaced"]);
        let startup = startup::Startup {
            host,
            approvals: Approvals::Mode,
            workspace: Default::default(),
        };
        let launch = startup.new_session(Attendance::Attended, &ModeCapabilities::empty());
        assert_eq!(launch.unwrap().mode.as_str(), "inspect");
    }
}
