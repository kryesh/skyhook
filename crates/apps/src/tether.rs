//! Tethering: the command line as a thin client of a Skyhook server, which the user
//! configuration file's `server` key selects. Configuration, skills, instruction text
//! and provider logins then come from the server, and the terminal serves its own
//! directory as its sessions' root. `register` enrols the command line once. How a command
//! line runs, by itself, tethered or attached to a daemon's server, is decided here.

use std::{
    io::{self, BufRead as _, IsTerminal as _, Write as _},
    path::{Path, PathBuf},
};

use crate::args::{ProductArgs, SourceArgs};
use crate::attach::Attaching;
use crate::config::ConfigureError;
use futures_util::{FutureExt as _, future::BoxFuture};
use skyhook::config::workspace::root_file;
use skyhook::launch::{Approvals, LaunchError, request::ExecutionRequest, startup::Startup};
use skyhook::mcp::McpServerConfig;
use skyhook::remote::ArtifactError;
use skyhook::{display::Sessions, product::Product};
use skyhook_base::path::TargetPath;
use skyhook_config::target::MachineName;
use skyhook_config::{
    file::{FileError, RootFile},
    paths::{CONFIG_FILE, user_files},
    shown::Shown,
};
use skyhook_display::tool::policy::HostCapabilityDeclaration;
use skyhook_display::{
    DraftPlace, MachineId, OnHost, Place,
    identity::HostName,
    product::{Profile, form::ScopeForm},
    remote,
    wire::{Roots, TerminalHello, TerminalTold},
};
use skyhook_link::attach::Running;
use skyhook_link::{
    Endpoint, Identity, InvalidServerUrl, KeyError, Purpose, Refusal, Role, ServerUrl, Tether,
    Unadmitted, Untethered, Version, WebSocket, admit,
};
use skyhook_root::Root;
use skyhook_worker::fs::CommitMode;
use tokio_util::task::AbortOnDropHandle;

/// The user configuration file's key that tethers the command line to a server.
const SERVER: &str = "server";
/// The configuration's key whose entries let the command line run by itself.
const PROVIDERS: &str = "providers";
/// The command line's key, in `credentials/` beside the configuration file.
const KEY: &str = "client.key";

pub enum Mode {
    Local,
    Tethered(Box<Tethering>),
    /// Attached to the server of a daemon running on this computer, through its key.
    Attached(Box<crate::attach::Attaching>),
}

pub struct Tethering {
    server: ServerUrl,
    file: PathBuf,
    root: RootFile,
}

/// Why the command line could not tell how to run, or ran as it may not.
#[derive(Debug, thiserror::Error)]
pub enum TetherError {
    #[error("`{SERVER}` in {}: {problem}", file.display())]
    Server {
        file: PathBuf,
        problem: InvalidServerUrl,
    },
    #[error("`{SERVER}` in {}: must be the server's URL", file.display())]
    NotText { file: PathBuf },
    #[error("{0} is not available when tethered to a server")]
    Unavailable(String),
    #[error("{0} is not available when attached to a daemon's server")]
    UnavailableAttached(String),
    #[error("{}: the server keeps the product's settings", .0.display())]
    Settings(PathBuf),
    #[error(
        "more than one Skyhook daemon this command line could attach through is running, \
         {0}: stop all but one, name one with `--attach`, or set `{SERVER}` or \
         `{PROVIDERS}` in its configuration"
    )]
    Daemons(String),
    /// A command that signs providers in, which a command line attached to a machine
    /// does not, as it does not act as its account.
    #[error(
        "{0} is not available when attached to a daemon's server: sign providers in from \
         the server's web client or a registered command line"
    )]
    SignsIn(String),
    #[error("{command} needs a server: set `{SERVER}: <url>` in {file}")]
    Untethered { command: String, file: String },
    #[error("{0} needs a terminal to ask in")]
    NoTerminal(String),
    #[error(transparent)]
    Config(#[from] FileError),
    #[error(transparent)]
    Layers(#[from] crate::config::LayerResolutionError),
    #[error(
        "this command line is registered already: the server accepts its key, {}",
        .0.display()
    )]
    Registered(PathBuf),
    #[error("this command line is not registered: run `{0} register`")]
    Unregistered(String),
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error(transparent)]
    Name(#[from] skyhook_config::target::InvalidMachineName),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Workspace(#[from] crate::workspace::WorkspaceError),
    /// What the server said, or why it could not be reached, as a person acts on it.
    #[error("{0}")]
    Said(String),
}

impl Mode {
    /// How a command line runs whose configuration file is `explicit`, or else the first
    /// user configuration file there is, overlaid by `workspace`'s, of a product that
    /// declares `declared`, named the daemon's file `attach` if it is. Read before anything
    /// starts, as it decides whether the invocation's `.env` is loaded.
    pub fn of(
        explicit: Option<&Path>,
        workspace: &Path,
        attach: Option<&Path>,
        declared: &[HostCapabilityDeclaration],
    ) -> Result<Self, TetherError> {
        if let Some(file) = attach {
            let daemon = Running::named(file).map_err(|unusable| unusable.to_string());
            let daemon = daemon.map_err(TetherError::Said)?;
            return Ok(Self::Attached(Box::new(Attaching { daemon })));
        }
        let runtime = skyhook_link::attach::runtime();
        Self::decided(
            explicit,
            workspace,
            user_files(CONFIG_FILE),
            declared,
            runtime.as_deref(),
        )
    }

    /// A user or explicit file naming a server tethers the command line. Only when a
    /// daemon runs does discovery need the effective configuration's providers. An
    /// invalid configuration selects neither the daemon nor a local command.
    fn decided(
        explicit: Option<&Path>,
        workspace: &Path,
        candidates: impl IntoIterator<Item = PathBuf>,
        declared: &[HostCapabilityDeclaration],
        runtime: Option<&Path>,
    ) -> Result<Self, TetherError> {
        let selected =
            skyhook_config::file::discover(explicit, candidates).map_err(FileError::from)?;
        if let Some((file, document)) = &selected
            && let Some(server) = document.as_map().and_then(|settings| settings.get(SERVER))
        {
            let file = file.clone();
            let Some(server) = server.as_str() else {
                return Err(TetherError::NotText { file });
            };
            let server = server.parse().map_err(|problem| TetherError::Server {
                file: file.clone(),
                problem,
            })?;
            let root = root_file(document, None).map_err(FileError::from)?;
            return Ok(Self::Tethered(Box::new(Tethering { server, file, root })));
        }
        let mut running = runtime
            .map(skyhook_link::attach::running)
            .unwrap_or_default();
        if running.is_empty() {
            return Ok(Self::Local);
        }
        // Its threads are joined as it drops, before `.env` is loaded into this process.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime of this thread starts");
        let host = crate::config::host(Some(declared));
        let resolved = host.resolve_read(workspace, explicit.is_some(), Ok(selected));
        match runtime.block_on(resolved) {
            Ok(loaded) if !loaded.config.providers.is_empty() => return Ok(Self::Local),
            Ok(_) | Err(crate::config::LayerResolutionError::Missing { .. }) => {}
            Err(error) => return Err(error.into()),
        }
        match running.len() {
            1 => match running.remove(0) {
                Ok(daemon) => Ok(Self::Attached(Box::new(Attaching { daemon }))),
                Err(unusable) => Err(TetherError::Said(unusable.to_string())),
            },
            _ => Err(TetherError::Daemons(crate::attach::several(&running))),
        }
    }
}

impl Tethering {
    fn key(&self) -> PathBuf {
        let directory = self.file.parent().unwrap_or(Path::new("."));
        directory.join("credentials").join(KEY)
    }
}

/// Whose key a command line connects by: its own, registered as `profile`'s command line,
/// or a daemon's, whose machine it attaches through.
#[derive(Clone, Copy)]
pub(crate) enum Key<'a> {
    Client(&'a Profile),
    Machine,
}

/// What a person does about `refusal`, which the server answered the command line
/// connecting by `key` with, speaking `speaks` on the connection the server refused.
fn refused(refusal: Refusal, key: Key<'_>, speaks: Version) -> String {
    match (refusal, key) {
        (Refusal::Unknown, Key::Client(profile)) => format!(
            "the server does not know this command line: run `{} register`",
            profile.name()
        ),
        (Refusal::Token, Key::Client(profile)) => format!(
            "the server did not accept the enrolment token: run `{} register` again with \
             your account's current enrolment token",
            profile.name()
        ),
        (Refusal::NameTaken, Key::Client(profile)) => format!(
            "the server refused the name this command line asked for: run `{} register` \
             again with another name",
            profile.name()
        ),
        (Refusal::Revoked, Key::Client(profile)) => format!(
            "the server revoked this command line's key: run `{} register` again to \
             replace it",
            profile.name()
        ),
        (Refusal::Signature, Key::Client(_)) => format!(
            "the server could not verify this command line's signature: set `{SERVER}` to \
             the URL the server knows itself by"
        ),
        (Refusal::Unknown, Key::Machine) => {
            "the server does not know the key of the machine this command line attaches \
             through"
                .to_owned()
        }
        (Refusal::Revoked, Key::Machine) => {
            "the server revoked the key of the machine this command line attaches through"
                .to_owned()
        }
        (Refusal::Signature, Key::Machine) => {
            "the server could not verify this command line's signature: the daemon it \
             attaches through serves the server by another URL than the server knows \
             itself by"
                .to_owned()
        }
        (Refusal::Version { server }, _) => {
            let side = side(
                (server.link, server.protocol),
                (speaks.link, speaks.protocol),
            );
            format!(
                "this command line speaks link {} and protocol {}, the server link {} and \
                 protocol {}: update {side}",
                speaks.link, speaks.protocol, server.link, server.protocol
            )
        }
        // Only a machine's daemon is refused so, and only an enrolment by its token.
        (refusal @ (Refusal::Connected | Refusal::Token | Refusal::NameTaken), _) => {
            refusal.to_string()
        }
    }
}

/// Which side to update to match the other: versions only grow.
fn side<V: Ord>(server: V, own: V) -> &'static str {
    match server > own {
        true => "this command line",
        false => "the server",
    }
}

pub(crate) fn unadmitted(unadmitted: Unadmitted, key: Key<'_>, speaks: Version) -> TetherError {
    TetherError::Said(match unadmitted {
        Unadmitted::Refused(refusal) => refused(refusal, key, speaks),
        Unadmitted::Socket(error) => format!("could not reach the server: {error}"),
    })
}

/// What a front end opens its sessions from, and what it shows of how it got them.
pub(crate) struct Opened {
    /// Refused, once what the configuration warned of is shown, where the sessions could
    /// not be launched.
    pub(crate) sessions: Result<Sessions, LaunchError>,
    /// The front end's workspace directory.
    pub(crate) workspace: PathBuf,
    /// Where the new sessions it opens are rooted.
    pub(crate) rooting: Rooting,
    /// What the configuration's files warned of, shown first.
    pub(crate) warnings: Vec<String>,
    /// Completes, with what to tell the user, once a tethered or attached front end's
    /// server refuses the command line or a connection of it is lost.
    pub(crate) lost: BoxFuture<'static, String>,
    /// What a refusal of the catalog of a new session of a product the front end asks as
    /// it starts tells the user.
    pub(crate) unopened: fn(&HostName, skyhook_display::Refusal) -> OpenError,
}

/// Why a front end opened no sessions, or no new one.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Shims(#[from] ArtifactError),
    #[error(transparent)]
    Configure(#[from] ConfigureError),
    #[error(transparent)]
    Tether(#[from] TetherError),
    #[error(transparent)]
    Refused(#[from] skyhook_display::Refusal),
}

impl Mode {
    /// What `product`'s front end opens its sessions from. By itself, it is `product`
    /// configured from the files `config` names for the launch `options` and `request`
    /// choose. Tethered or attached, it is what the
    /// server offers the command line in the workspace, a new session's scope form showing
    /// what `options` choose for it; a product's settings file is refused, as the server
    /// keeps the product's settings.
    pub(crate) async fn open<P: Product<Launch: Default + Sync> + Clone>(
        &self,
        product: &P,
        options: impl ProductArgs<P::Launch>,
        (config, request): (&SourceArgs, &ExecutionRequest),
    ) -> Result<Opened, OpenError> {
        let Some(served) = self.served() else {
            let catalog = crate::shims::catalog()?;
            let configured = crate::config::configure(product, options, config, request);
            let (host, workspace, warnings) = configured.await?;
            let hosting = crate::workspace::hosting(workspace.clone(), catalog).await;
            let sessions = hosting.map(|hosting| {
                let startup = Startup {
                    host,
                    approvals: Approvals::Mode,
                    workspace: Default::default(),
                };
                Sessions::own(std::sync::Arc::new(product.clone()), startup, hosting)
            });
            return Ok(Opened {
                sessions,
                workspace,
                rooting: Rooting::Own,
                warnings,
                lost: std::future::pending().boxed(),
                unopened: |_, refusal| refusal.into(),
            });
        };
        // What would widen or redefine a session is the server's to decide.
        if let Some(file) = options.settings() {
            return Err(TetherError::Settings(file.to_owned()).into());
        }
        let workspace = crate::workspace::resolve(&config.workspace).await;
        let workspace = workspace.map_err(TetherError::from)?;
        let profile = product.profile();
        let (remote, rooting, lost) = served.display(&profile, &workspace).await?;
        let mut offered = remote.offered().iter();
        if !offered.any(|offered| offered.profile.host == profile.host) {
            let host = &profile.host;
            let unoffered = format!("the server hosts no {host} sessions for this account");
            return Err(TetherError::Said(unoffered).into());
        }
        let (product, launch) = (product.clone(), options.launch());
        let fill = move |form: &mut ScopeForm| product.fill(&launch, form);
        Ok(Opened {
            sessions: Ok(Sessions::Remote(remote.filled(fill))),
            workspace,
            rooting,
            warnings: Vec::new(),
            lost,
            unopened: |host, refusal| {
                let said =
                    format!("the server cannot open {host} sessions for this account: {refusal}");
                TetherError::Said(said).into()
            },
        })
    }

    /// The server the command line is a client of, tethered or attached; none by itself.
    pub(crate) fn served(&self) -> Option<Served<'_>> {
        match self {
            Self::Local => None,
            Self::Tethered(tethering) => Some(Served::Tethered(tethering)),
            Self::Attached(attaching) => Some(Served::Attached(attaching)),
        }
    }
}

/// A server a command line is a client of, and how.
#[derive(Clone, Copy)]
pub(crate) enum Served<'a> {
    Tethered(&'a Tethering),
    Attached(&'a crate::attach::Attaching),
}

impl<'a> Served<'a> {
    /// Why the command line's option `option`, which would redefine a session, is refused.
    pub(crate) fn unavailable(self, option: String) -> TetherError {
        match self {
            Self::Tethered(_) => TetherError::Unavailable(option),
            Self::Attached(_) => TetherError::UnavailableAttached(option),
        }
    }

    /// The display connection of `profile`'s command line in `workspace`: all the server
    /// serves it, whether or not it offers sessions of the product; where those it opens
    /// are rooted; and what completes once it is lost.
    async fn display(
        self,
        profile: &Profile,
        workspace: &Path,
    ) -> Result<(remote::Sessions, Rooting, BoxFuture<'static, String>), TetherError> {
        let hello = TerminalHello::new(profile.host.clone());
        match self {
            Self::Tethered(tethering) => {
                let (sessions, lost) = display(tethering, profile, hello, workspace).await?;
                Ok((sessions, Rooting::Own, lost))
            }
            Self::Attached(attaching) => attaching.display(hello).await,
        }
    }
}

/// Where a front end's new sessions are rooted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Rooting {
    /// In its own place, in this process or the terminal's directory a server reaches
    /// through it: a session it launched stops as it leaves.
    Own,
    /// On the machine named `name`, as its server lists it, through whose daemon's key
    /// the command line attached: a session runs on as it leaves.
    Machine {
        machine: MachineId,
        name: MachineName,
    },
}

impl Rooting {
    /// Where the server told a command line attached through the machine it lists as
    /// `name` that the sessions it opens are rooted.
    pub(crate) fn told(roots: Roots, name: MachineName) -> Self {
        match roots {
            Roots::Own => Self::Own,
            Roots::Machine(machine) => Self::Machine { machine, name },
        }
    }

    fn roots(&self) -> Roots {
        match self {
            Self::Own => Roots::Own,
            Self::Machine { machine, .. } => Roots::Machine(*machine),
        }
    }

    /// Where a draft of a new session in `workspace`, the front end's directory, is.
    pub(crate) fn draft(&self, workspace: &Path) -> DraftPlace {
        self.roots().draft(&workspace.display().to_string())
    }

    /// Where a new session in `workspace`, the front end's directory, is rooted.
    pub(crate) fn place(&self, workspace: &Path) -> Place {
        self.roots().place(&workspace.display().to_string())
    }

    /// Whether a session the front end launched stops as it leaves.
    pub(crate) fn stops(&self) -> bool {
        matches!(self, Self::Own)
    }

    /// Where the sessions a front end in `workspace` lists are rooted, where its server
    /// lists more: on a machine, those of the workspace alone.
    pub(crate) fn listed(&self, workspace: &Path) -> Option<OnHost> {
        match self {
            Self::Own => None,
            Self::Machine { machine, .. } => Some(OnHost::Workspace {
                machine: *machine,
                workspace: TargetPath::new(workspace.display().to_string()),
            }),
        }
    }
}

impl Rooting {
    /// What a command of `profile`'s command line that is no terminal says first, on
    /// standard error, attached to a machine.
    pub(crate) fn attached(&self, profile: &Profile) -> Option<String> {
        match self {
            Self::Own => None,
            Self::Machine { name, .. } => {
                Some(format!("{}: attached to machine {name}", profile.name()))
            }
        }
    }
}

/// What the footer of a front end attached to a machine shows beside its workspace.
impl std::fmt::Display for Rooting {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Own => Ok(()),
            Self::Machine { name, .. } => write!(formatter, " · on {name}"),
        }
    }
}

/// A display connection opened with `hello` once the server has welcomed it: its
/// sessions, what the server told it, and the connection's work, which ends with
/// why the server ended it, if it said.
pub(crate) async fn welcomed(
    display: skyhook_link::Messages,
    hello: TerminalHello,
) -> Result<
    (
        remote::Sessions,
        TerminalTold,
        impl Future<Output = Option<skyhook_display::Refusal>> + use<>,
    ),
    TetherError,
> {
    let connected = remote::Sessions::connect(display.incoming, display.outgoing, hello);
    connected.await.map_err(|error| {
        TetherError::Said(match error {
            remote::ConnectError::Mismatch {
                ref client,
                ref server,
            } => {
                let side = side(server.display, client.display);
                format!("{error}: update {side}")
            }
            remote::ConnectError::Refused(refusal) => refusal.to_string(),
            error => format!("the display connection failed: {error}"),
        })
    })
}

/// The display connection of `profile`'s command line, tethered to its server and
/// serving `workspace`: all the server serves it, whether or not it offers sessions of
/// the product; and what completes once it is lost.
async fn display(
    tethering: &Tethering,
    profile: &Profile,
    hello: TerminalHello,
    workspace: &Path,
) -> Result<(remote::Sessions, BoxFuture<'static, String>), TetherError> {
    let key = tethering.key();
    let identity = match Identity::kept(&key).await {
        Ok(identity) => identity,
        Err(error) if error.missing() => {
            return Err(TetherError::Unregistered(profile.name().to_owned()));
        }
        Err(error) => return Err(error.into()),
    };
    let display = hello.display;
    let file = tethering.root.clone();
    let tether = Tether {
        server: tethering.server.clone(),
        identity,
        name: skyhook_worker::target::computer_name(),
        root: workspace.display().to_string(),
        product: hello.product.to_string(),
        file: shown(&file),
        protocol: skyhook_root::VERSION,
        display,
        dial: WebSocket::default(),
        serve: move |root, stream| {
            let file = file.clone();
            skyhook_root::serve(stream, root, |local| Root::configured(local, file))
        },
    };
    let key = Key::Client(profile);
    let tethered = tether.connect().await.map_err(|error| match error {
        Untethered::Control(error) => unadmitted(error, key, speaks(skyhook_root::VERSION)),
        Untethered::Display(error) => unadmitted(error, key, speaks(display)),
    })?;
    let (remote, _, work) = welcomed(tethered.display, hello).await?;
    let display = tokio::spawn(work).map(Result::ok).map(Option::flatten);
    let lost = lost(
        tethered.control,
        display,
        profile.clone(),
        speaks(skyhook_root::VERSION),
    );
    Ok((remote, lost.boxed()))
}

/// The versions a command line states, its streams' and display's protocols among them
/// as `protocol`.
pub(crate) fn speaks(protocol: u32) -> Version {
    Version {
        link: skyhook_link::VERSION,
        protocol,
    }
}

/// The targets and MCP servers of `file` as the server is shown them, every secret as
/// where it comes from alone.
fn shown(file: &RootFile) -> Shown {
    Shown {
        targets: file.targets.shown(),
        mcp: McpServerConfig::shown(&file.mcp),
    }
}

/// What to tell the user of `profile`'s command line, speaking `speaks` on `control`,
/// once it has lost its server: why the server ended the display connection, once
/// `display` completes with it; otherwise the remedy for the server's refusal, if the
/// server told one on `control`, which is closed once the display connection ends;
/// otherwise that the connection ended, as each call on it is refused. A reason already
/// in hand is told, whatever else has ended. A server refuses the control connection
/// only once it has ended the display connection, so a refusal waits for that
/// connection's reason; one that drops the control connection alone may keep the display
/// connection, so a control connection gone unrefused ends the terminal at once.
async fn lost(
    mut control: AbortOnDropHandle<Unadmitted>,
    display: impl Future<Output = Option<skyhook_display::Refusal>>,
    profile: Profile,
    speaks: Version,
) -> String {
    let mut display = std::pin::pin!(display);
    let ended = skyhook_display::Refusal::Disconnected;
    let (departed, unadmitted) = tokio::select! {
        biased;
        departed = &mut display => (departed, control.await),
        unadmitted = &mut control => match unadmitted {
            Ok(Unadmitted::Refused(_)) => (display.await, unadmitted),
            _ => return ended.to_string(),
        },
    };
    match (departed, unadmitted) {
        (Some(departed), _) => departed.to_string(),
        (None, Ok(Unadmitted::Refused(refusal))) => refused(refusal, Key::Client(&profile), speaks),
        (None, _) => ended.to_string(),
    }
}

/// What `asking` gets of the server through `profile`'s display connection in
/// `workspace`, or what to tell the user once the server refuses the command line or
/// the connection is lost. Attached, the command line says first, on standard error, where.
pub(crate) async fn through<T, E: From<TetherError>>(
    served: Served<'_>,
    profile: &Profile,
    workspace: &Path,
    asking: impl AsyncFnOnce(&Sessions) -> Result<T, E>,
) -> Result<T, E> {
    let workspace = crate::workspace::resolve(workspace).await;
    let workspace = workspace.map_err(TetherError::from)?;
    let (sessions, rooting, lost) = served.display(profile, &workspace).await?;
    if let Some(attached) = rooting.attached(profile) {
        eprintln!("{attached}");
    }
    let sessions = Sessions::Remote(sessions);
    tokio::select! {
        asked = asking(&sessions) => asked,
        said = lost => Err(TetherError::Said(said).into()),
    }
}

/// Register `profile`'s command line with the server its configuration file, `explicit`
/// or the user's, names: ask for the name the server lists it by and for the account's
/// enrolment token, enrol a new key with them, and keep the key beside the file. A key
/// kept there already is refused while the server accepts it, and replaced once the
/// server has enrolled the new one where the server no longer knows it or revoked it.
pub async fn register(
    profile: &Profile,
    mode: &Mode,
    explicit: Option<&Path>,
) -> Result<(), TetherError> {
    let command = format!("{} register", profile.name());
    let tethering = match mode {
        Mode::Tethered(tethering) => tethering,
        Mode::Local | Mode::Attached(_) => {
            let file = explicit
                .map(Path::to_owned)
                .or_else(|| user_files(CONFIG_FILE).find(|path| path.exists()));
            let file = file.map_or_else(
                || "your configuration file".to_owned(),
                |file| file.display().to_string(),
            );
            return Err(TetherError::Untethered { command, file });
        }
    };
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(TetherError::NoTerminal(command));
    }
    let key = tethering.key();
    let endpoint = Endpoint {
        server: &tethering.server,
        purpose: Purpose::Control(Role::Client),
        protocol: skyhook_root::VERSION,
    };
    let speaks = Version {
        link: skyhook_link::VERSION,
        protocol: skyhook_root::VERSION,
    };
    let dial = WebSocket::default();
    let host = skyhook_worker::target::computer_name();
    let kept = match Identity::kept(&key).await {
        Ok(kept) => {
            let admitted = admit(&dial, &endpoint, &kept, &host, None).await;
            renewed(admitted.map(drop), profile, speaks, &key)?;
            CommitMode::Replace
        }
        Err(error) if error.missing() => CommitMode::NoClobber,
        Err(error) => return Err(error.into()),
    };
    let asked = skyhook_base::blocking(move || {
        let named = skyhook_config::target::MachineName::reported(&host);
        let name = match ask(&format!("Name [{named}]: "), true)?.trim() {
            "" => named,
            name => name.parse()?,
        };
        let token = zeroize::Zeroizing::new(ask("Enrolment token: ", false)?);
        Ok::<_, TetherError>((name, token))
    });
    let (name, token) = asked.await?;
    let identity = Identity::generate();
    let admitted = admit(
        &dial,
        &endpoint,
        &identity,
        name.as_str(),
        Some(token.trim()),
    )
    .await;
    let admitted = admitted.map_err(|error| unadmitted(error, Key::Client(profile), speaks))?;
    identity.keep(&key, kept).await?;
    println!("registered as {}", admitted.name);
    Ok(())
}

/// Whether `profile`'s command line, speaking `speaks`, registers again in place of the
/// key it keeps at `key`, as the server answered that key: only once the server no
/// longer knows it or revoked it. While the server accepts it, it is registered already;
/// a server that cannot be reached, or refuses it for anything else, decides nothing.
fn renewed(
    answered: Result<(), Unadmitted>,
    profile: &Profile,
    speaks: Version,
    key: &Path,
) -> Result<(), TetherError> {
    match answered {
        Ok(()) => Err(TetherError::Registered(key.to_owned())),
        Err(Unadmitted::Refused(Refusal::Unknown | Refusal::Revoked)) => Ok(()),
        Err(unadmitted) => Err(self::unadmitted(unadmitted, Key::Client(profile), speaks)),
    }
}

fn ask(prompt: &str, echo: bool) -> io::Result<String> {
    let mut stdout = io::stdout();
    stdout.write_all(prompt.as_bytes())?;
    stdout.flush()?;
    let hidden = (!echo).then(Hidden::start).transpose()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    if hidden.is_some() {
        drop(hidden);
        stdout.write_all(b"\n")?;
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// The terminal not echoing what is typed, until this is dropped.
struct Hidden(libc::termios);

impl Hidden {
    fn start() -> io::Result<Self> {
        // SAFETY: termios is plain data, filled by tcgetattr before it is read.
        let mut settings: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: the descriptor is this process's standard input, and `settings` is
        // writable.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut settings) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let saved = settings;
        settings.c_lflag &= !libc::ECHO;
        // SAFETY: as above, with settings tcgetattr filled.
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &settings) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(saved))
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        // SAFETY: restores the settings read from the same descriptor.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_config::target::TargetName;

    /// The command line runs as its configuration can: a file that names a server tethers
    /// it, and nothing else of that file, nor of the workspace, is read. Otherwise, while a
    /// daemon runs, a configuration that defines a provider runs it by itself, in the user
    /// file the loader takes or in the workspace's over it. A refused file, a misspelt
    /// key or a missing named file stops it; one that decodes and defines
    /// none, no file among them, attaches it to the daemon's server. With no daemon it runs
    /// by itself, and with two it stops, naming each. A file named alone is not overlaid
    /// by the workspace's. A daemon's file named to attach through attaches it whatever
    /// the configuration says, and one no daemon holds stops it, saying why.
    #[test]
    fn the_command_line_runs_as_its_configuration_can() {
        use skyhook_link::{Identity, attach::Announced};
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let (xdg, home) = (root.join("xdg/config.yaml"), root.join("home/config.yaml"));
        let workspace = root.join("workspace");
        let overlay = crate::workspace::directory(&workspace).join("config.yaml");
        let runtime = root.join("runtime");
        for directory in [xdg.parent(), home.parent(), overlay.parent()] {
            std::fs::create_dir_all(directory.unwrap()).unwrap();
        }
        std::fs::create_dir(&runtime).unwrap();
        let declared = skyhook::product::Product::profile(&skyhook::product::Skyhook).capabilities;
        let decided = |named: Option<&Path>| {
            Mode::decided(
                named,
                &workspace,
                [xdg.clone(), home.clone()],
                &declared,
                Some(&runtime),
            )
        };
        let providers = crate::tests::CONFIG;
        let targets = "targets:\n  db:\n    host: db.internal\n    transport: {ssh: {}}\n";
        let write = |file: &Path, text: &str| std::fs::write(file, text).unwrap();
        let alone = |mode: Result<Mode, TetherError>| matches!(mode.unwrap(), Mode::Local);
        let attached = |mode: Result<Mode, TetherError>| match mode.unwrap() {
            Mode::Attached(attaching) => attaching.daemon.server.to_string(),
            _ => panic!("the command line attaches"),
        };

        write(
            &xdg,
            &format!("server: https://skyhook.example/\n{providers}"),
        );
        let Mode::Tethered(tethering) = decided(None).unwrap() else {
            panic!("a file naming a server tethers");
        };
        assert_eq!(tethering.server.as_str(), "https://skyhook.example/");
        assert_eq!(tethering.key(), root.join("xdg/credentials/client.key"));
        write(&xdg, "server: ftp://skyhook.example\n");
        assert!(matches!(decided(None), Err(TetherError::Server { .. })));

        let daemon = |server: &str| {
            let (key, server) = (Identity::generate().public_key(), server.parse().unwrap());
            let held = runtime.join("daemon.key");
            Announced::new(&runtime, &key, &server, &held)
                .unwrap()
                .unwrap()
        };
        let running = daemon("https://daemon.example/");
        let attaches = "https://daemon.example/";
        write(&xdg, targets);
        assert_eq!(attached(decided(None)), attaches);
        write(&home, providers);
        assert_eq!(
            attached(decided(None)),
            attaches,
            "the loader takes the first"
        );
        for refused in [
            "{}",
            "provders: {}\n",
            "targets: [",
            "targets: {bad: {host: 'a b', transport: {ssh: {}}}}",
        ] {
            write(&xdg, refused);
            let error = decided(None).err().unwrap().to_string();
            assert!(error.contains(&xdg.display().to_string()), "{error}");
        }
        std::fs::remove_file(&home).unwrap();
        write(&xdg, targets);
        write(&overlay, providers);
        assert!(
            alone(decided(None)),
            "the workspace's file defines a provider"
        );
        assert_eq!(
            attached(decided(Some(&xdg))),
            attaches,
            "a named file stands alone"
        );
        assert!(decided(Some(&root.join("absent.yaml"))).is_err());
        std::fs::remove_file(&overlay).unwrap();
        std::fs::remove_file(&xdg).unwrap();
        assert_eq!(
            attached(decided(None)),
            attaches,
            "no file defines no provider"
        );

        let [file] = <[_; 1]>::try_from(skyhook_link::attach::running(&runtime)).unwrap();
        let file = file.unwrap().file;
        write(&xdg, "server: https://skyhook.example/\n");
        let named = Mode::of(Some(&xdg), &workspace, Some(&file), &declared);
        assert_eq!(attached(named), attaches, "a named daemon's file attaches");
        let second = daemon("https://elsewhere.example/");
        std::fs::remove_file(&xdg).unwrap();
        let several = decided(None).err().unwrap().to_string();
        for server in [attaches, "https://elsewhere.example/"] {
            assert!(several.contains(&format!(" serving {server}")), "{several}");
        }
        assert!(several.contains(&file.display().to_string()), "{several}");
        drop((running, second));
        assert!(alone(decided(None)));
        let unheld = Mode::of(None, &workspace, Some(&file), &declared);
        let unheld = unheld.err().unwrap().to_string();
        assert!(unheld.starts_with("the daemon's file"), "{unheld}");
    }

    /// A tethered command line shows the server each target and MCP server of its file
    /// with its settings, every secret as where it comes from alone: written in the file,
    /// or read from a source of a kind, and never its value, a variable's name, a path or
    /// a command; and of the environment a server's command is started with, each
    /// variable's name alone.
    #[test]
    fn a_tethered_files_entries_are_shown_with_no_secrets_value_or_source() {
        let document = r#"
targets:
  db:
    host: db.internal
    transport: {ssh: {user: ssh-user, password: target-secret}}
  vault:
    host: vault.internal
    transport: {ssh: {user: ops, password: {file: /secrets/vault-path}}}
mcp:
  web:
    transport: streamable_http
    url: https://mcp.internal/mcp
    headers: {authorization: {env: WEB_TOKEN}, x-team: {command: [print-team-token]}}
  files:
    transport: stdio
    start_command: [files-server]
    env: {FILES_TOKEN: env-secret-value}
"#;
        let document = skyhook_config::yaml::read(document, None).unwrap();
        let shown = shown(&root_file(&document, None).unwrap());
        let ssh = |shown: &serde_json::Value| shown["transport"]["ssh"].clone();
        let target = |name: &str| &shown.targets[&name.parse::<TargetName>().unwrap()];
        let db = ssh(target("db"));
        let set = serde_json::json!({"set": true});
        assert_eq!((&db["user"], &db["password"]), (&"ssh-user".into(), &set));
        let vault = ssh(target("vault"));
        assert_eq!(vault["password"], serde_json::json!({"file": true}));
        let web = &shown.mcp["web"];
        assert_eq!(web["url"], "https://mcp.internal/mcp");
        let headers =
            serde_json::json!({"authorization": {"env": true}, "x-team": {"command": true}});
        assert_eq!(web["headers"], headers);
        let files = &shown.mcp["files"];
        let env = serde_json::json!({"FILES_TOKEN": {"set": true}});
        assert_eq!(
            (&files["start_command"][0], &files["env"]),
            (&"files-server".into(), &env)
        );
        let written = serde_json::to_string(&shown).unwrap();
        for secret in [
            "target-secret",
            "vault-path",
            "WEB_TOKEN",
            "print-team-token",
            "env-secret-value",
        ] {
            assert!(!written.contains(secret), "{written}");
        }
    }

    /// A configuration file that cannot be read, or holds no mapping of settings, stops
    /// every command, even one that never reads the rest of it, such as `stats`; with
    /// none at all, such a command runs by itself.
    #[tokio::test]
    async fn an_unreadable_configuration_file_stops_every_command() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("config.yaml");
        let request = crate::stats::StatsRequest {
            target: crate::stats::StatsTarget::List,
            workspace: directory.path().to_owned(),
        };
        let product = &skyhook::product::Skyhook;
        let decided = || Mode::decided(Some(&file), directory.path(), [], &[], None);
        assert!(decided().is_err());
        let mode = Mode::decided(None, directory.path(), [file.clone()], &[], None).unwrap();
        crate::stats::run(product, request, &mode, &mut Vec::new())
            .await
            .unwrap();
        std::fs::write(&file, "- server\n").unwrap();
        assert!(decided().is_err());
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        let refused = decided().err().unwrap().to_string();
        let unreadable = format!("{}: could not read configuration: ", file.display());
        assert!(refused.starts_with(&unreadable), "{refused}");
    }

    /// Each refusal a server answers with tells the user what to do: register, with
    /// another token or anew, or update whichever side is behind, naming both versions.
    #[test]
    fn each_refusal_says_what_to_do() {
        let profile = skyhook::product::Product::profile(&skyhook::product::Skyhook);
        let own = Version {
            link: 2,
            protocol: 5,
        };
        let said = |refusal| refused(refusal, Key::Client(&profile), own);
        assert!(said(Refusal::Unknown).contains("run `skyhook register`"));
        assert!(said(Refusal::Token).contains("current enrolment token"));
        assert!(said(Refusal::Revoked).contains("run `skyhook register` again"));
        for (server, side) in [
            (
                Version {
                    link: 2,
                    protocol: 6,
                },
                "update this command line",
            ),
            (
                Version {
                    link: 1,
                    protocol: 9,
                },
                "update the server",
            ),
        ] {
            let said = said(Refusal::Version { server });
            let versions = format!(
                "link 2 and protocol 5, the server link {} and protocol {}",
                server.link, server.protocol
            );
            assert!(said.contains(&versions) && said.ends_with(side), "{said}");
        }
    }

    /// A terminal that lost its server shows why the server ended its display
    /// connection, where the server said and the terminal has that reason by the time it
    /// sees the control connection unrefused and gone; otherwise the remedy for the
    /// refusal the server told on its control connection, and otherwise that the
    /// connection ended.
    #[tokio::test]
    async fn a_terminal_that_lost_its_server_shows_why_the_server_said() {
        use skyhook_display::{Closure, Refusal as Departure};
        /// Which connection the terminal sees end first, or both ended before it looks,
        /// the control connection first.
        #[derive(Clone, Copy, Debug)]
        enum First {
            Display,
            Control,
            Both,
        }
        let profile = skyhook::product::Product::profile(&skyhook::product::Skyhook);
        let speaks = Version {
            link: 2,
            protocol: 5,
        };
        let revoked = || Unadmitted::Refused(Refusal::Revoked);
        let closed = || Unadmitted::Socket(io::Error::from(io::ErrorKind::UnexpectedEof));
        let remedy = "the server revoked this command line's key: run `skyhook register` again \
                      to replace it";
        let signed_out = "Your sign-in has ended: sign in again";
        let stopping = "The server is stopping: open this session again once it is back";
        let ended = "The connection to the session's server ended";
        for first in [First::Display, First::Control, First::Both] {
            for (departed, told, said) in [
                (Some(Departure::SignedOut), revoked(), [signed_out; 3]),
                (None, revoked(), [remedy; 3]),
                (None, closed(), [ended; 3]),
                (
                    Some(Departure::Closed(Closure::Stopping)),
                    closed(),
                    [stopping, ended, stopping],
                ),
            ] {
                let said = said[first as usize];
                let (gone, going) = tokio::sync::oneshot::channel::<()>();
                let (control, display, ended_first) = match first {
                    First::Display => (
                        async move {
                            drop(going.await);
                            told
                        }
                        .boxed(),
                        async move {
                            drop(gone);
                            departed
                        }
                        .boxed(),
                        None,
                    ),
                    First::Control => (
                        async move {
                            drop(gone);
                            told
                        }
                        .boxed(),
                        // The display connection's end comes a step after the control's.
                        async move {
                            drop(going.await);
                            tokio::task::yield_now().await;
                            departed
                        }
                        .boxed(),
                        None,
                    ),
                    First::Both => (
                        async move {
                            drop(gone);
                            told
                        }
                        .boxed(),
                        std::future::ready(departed).boxed(),
                        Some(going),
                    ),
                };
                let control = AbortOnDropHandle::new(tokio::spawn(control));
                // On this runtime's one thread, the control connection's end is in once
                // its signal is read.
                if let Some(going) = ended_first {
                    drop(going.await);
                }
                let lost = lost(control, display, profile.clone(), speaks);
                assert_eq!(crate::tests::bounded(lost).await, said, "{first:?}");
            }
        }
    }

    /// A kept key the server still accepts is registered already; one it revoked, or no
    /// longer knows, is registered again; a server that cannot be reached, or refuses it
    /// for anything else, stops registering with why.
    #[test]
    fn registering_again_replaces_only_a_key_the_server_no_longer_accepts() {
        let profile = skyhook::product::Product::profile(&skyhook::product::Skyhook);
        let key = Path::new("/home/me/.config/skyhook/credentials/client.key");
        let speaks = Version {
            link: 2,
            protocol: 5,
        };
        let renewed = |answered| renewed(answered, &profile, speaks, key);
        let accepted = renewed(Ok(())).unwrap_err();
        assert!(matches!(&accepted, TetherError::Registered(kept) if kept == key));
        for refusal in [Refusal::Revoked, Refusal::Unknown] {
            renewed(Err(Unadmitted::Refused(refusal))).unwrap();
        }
        let unreachable = io::Error::from(io::ErrorKind::ConnectionRefused);
        let said = renewed(Err(Unadmitted::Socket(unreachable))).unwrap_err();
        assert!(
            said.to_string().starts_with("could not reach the server"),
            "{said}"
        );
        let server = Version {
            link: 2,
            protocol: 6,
        };
        let said = renewed(Err(Unadmitted::Refused(Refusal::Version { server })));
        let said = said.unwrap_err().to_string();
        assert!(said.ends_with("update this command line"), "{said}");
    }
}
