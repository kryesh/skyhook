//! Tethering: the command line as a thin client of a Skyhook server, which the user
//! configuration file's `server` key selects. Configuration, skills, instruction text
//! and provider logins then come from the server, and the terminal serves its own
//! directory as its sessions' root. `register` enrols the command line once.

use std::{
    io::{self, BufRead as _, IsTerminal as _, Write as _},
    path::{Path, PathBuf},
};

use crate::args::{ProductArgs, SourceArgs};
use crate::config::ConfigureError;
use crate::state::{Prefs, Unreadable};
use futures_util::{FutureExt as _, future::BoxFuture};
use skyhook::launch::{Approvals, LaunchError, request::ExecutionRequest, startup::Startup};
use skyhook::remote::ArtifactError;
use skyhook::{display::Sessions, product::Product, session::Schema};
use skyhook_base::decode::Node;
use skyhook_config::{file::FileError, paths::user_config_file, target::FileTargets};
use skyhook_display::{
    identity::HostName,
    product::{Profile, form::ScopeForm},
    remote,
};
use skyhook_link::{
    Endpoint, Identity, InvalidServerUrl, KeyError, Purpose, Refusal, Role, ServerUrl, Tether,
    Unadmitted, Untethered, Version, WebSocket, admit,
};
use skyhook_root::Root;
use skyhook_worker::fs::CommitMode;
use tokio_util::task::AbortOnDropHandle;

/// The user configuration file's key that tethers the command line to a server.
const SERVER: &str = "server";
/// The command line's key, in `credentials/` beside the configuration file.
const KEY: &str = "client.key";

pub enum Mode {
    Local,
    Tethered(Box<Tethering>),
}

pub struct Tethering {
    server: ServerUrl,
    file: PathBuf,
    document: Node,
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
    #[error(
        "{}: the server keeps the product's settings when tethered to it",
        .0.display()
    )]
    Settings(PathBuf),
    #[error("{command} needs a server: set `{SERVER}: <url>` in {file}")]
    Untethered { command: String, file: String },
    #[error("{0} needs a terminal to ask in")]
    NoTerminal(String),
    #[error(transparent)]
    Config(#[from] FileError),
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
    /// How a command line whose configuration file is `explicit`, or else the first
    /// user configuration file there is, runs: tethered when that file names a
    /// server, and the rest of it is not validated here. A file that cannot be read,
    /// or holds no mapping of settings, runs no command; a missing one runs by itself.
    /// Read before anything starts, as it decides whether the invocation's `.env` is
    /// loaded.
    pub fn of(explicit: Option<&Path>) -> Result<Self, TetherError> {
        let Some(file) = explicit.map(Path::to_owned).or_else(user_config_file) else {
            return Ok(Self::Local);
        };
        let Some(document) = skyhook_config::file::read(&file).map_err(FileError::from)? else {
            return Ok(Self::Local);
        };
        let named = document.as_map().and_then(|settings| settings.get(SERVER));
        let Some(server) = named else {
            return Ok(Self::Local);
        };
        let Some(server) = server.as_str() else {
            return Err(TetherError::NotText { file });
        };
        match server.parse() {
            Ok(server) => Ok(Self::Tethered(Box::new(Tethering {
                server,
                file,
                document,
            }))),
            Err(problem) => Err(TetherError::Server { file, problem }),
        }
    }
}

impl Tethering {
    fn key(&self) -> PathBuf {
        let directory = self.file.parent().unwrap_or(Path::new("."));
        directory.join("credentials").join(KEY)
    }
}

/// What a person does about `refusal`, which the server answered the command line
/// `profile` with, speaking `speaks` on the connection the server refused.
fn refused(refusal: Refusal, profile: &Profile, speaks: Version) -> String {
    let name = profile.name();
    match refusal {
        Refusal::Unknown => {
            format!("the server does not know this command line: run `{name} register`")
        }
        Refusal::Token => format!(
            "the server did not accept the enrolment token: run `{name} register` again with \
             your account's current enrolment token"
        ),
        Refusal::NameTaken => format!(
            "the server refused the name this command line asked for: run `{name} register` \
             again with another name"
        ),
        Refusal::Revoked => format!(
            "the server revoked this command line's key: run `{name} register` again to \
             replace it"
        ),
        Refusal::Version { server } => {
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
        // Only a machine's daemon is refused so.
        Refusal::Connected => refusal.to_string(),
        Refusal::Signature => format!(
            "the server could not verify this command line's signature: set `{SERVER}` to \
             the URL the server knows itself by"
        ),
    }
}

/// Which side to update to match the other: versions only grow.
fn side(server: (u32, u32), own: (u32, u32)) -> &'static str {
    match server > own {
        true => "this command line",
        false => "the server",
    }
}

fn unadmitted(unadmitted: Unadmitted, profile: &Profile, speaks: Version) -> TetherError {
    TetherError::Said(match unadmitted {
        Unadmitted::Refused(refusal) => refused(refusal, profile, speaks),
        Unadmitted::Socket(error) => format!("could not reach the server: {error}"),
    })
}

/// What a front end opens its sessions from, and what it shows of how it got them.
pub(crate) struct Opened {
    /// Refused, once what the configuration warned of is shown, where the sessions could
    /// not be launched.
    pub(crate) sessions: Result<Sessions, LaunchError>,
    /// The directory the sessions run in, which keeps the front end's UI state.
    pub(crate) workspace: PathBuf,
    /// What the configuration's files warned of, shown first.
    pub(crate) warnings: Vec<String>,
    pub(crate) prefs: Prefs,
    pub(crate) unreadable: Option<Unreadable>,
    /// Completes, with what to tell the user, once a tethered front end's server refuses
    /// the command line or either of its connections is lost.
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
    /// What `product`'s front end opens its sessions from, its UI state in `state_file`
    /// in the workspace `config` names. By itself, it is `product` configured from the
    /// files `config` names for the launch `options` and `request` choose, a new session
    /// remembering the model and mode last chosen. Tethered, it is what the server offers
    /// the command line serving the workspace, a new session's scope form showing what
    /// `options` choose for it; a product's settings file is refused, as the server keeps
    /// the product's settings.
    pub(crate) async fn open<P: Product<Launch: Default + Sync> + Clone>(
        &self,
        product: &P,
        options: impl ProductArgs<P::Launch>,
        (config, request): (&SourceArgs, &ExecutionRequest),
        state_file: &str,
    ) -> Result<Opened, OpenError> {
        match self {
            Self::Local => {
                let catalog = crate::shims::catalog()?;
                let configured = crate::config::configure(product, options, config, request);
                let (host, workspace, warnings) = configured.await?;
                let (prefs, unreadable) = Prefs::load(&workspace, state_file);
                let saved = prefs.saved.borrow().clone();
                let hosting = crate::workspace::hosting(workspace.clone(), catalog).await;
                let sessions = hosting.map(|hosting| {
                    let startup = Startup {
                        host,
                        remembered: (saved.model, saved.mode),
                        approvals: Approvals::Mode,
                    };
                    Sessions::own(std::sync::Arc::new(product.clone()), startup, hosting)
                });
                Ok(Opened {
                    sessions,
                    workspace,
                    warnings,
                    prefs,
                    unreadable,
                    lost: std::future::pending().boxed(),
                    unopened: |_, refusal| refusal.into(),
                })
            }
            Self::Tethered(tethering) => {
                // What would widen or redefine a session is the server's to decide.
                if let Some(file) = options.settings() {
                    return Err(TetherError::Settings(file.to_owned()).into());
                }
                let workspace = crate::workspace::resolve(&config.workspace).await;
                let workspace = workspace.map_err(TetherError::from)?;
                let (profile, schema) = (product.profile(), product.schema());
                let (remote, lost) = display(tethering, &profile, schema, &workspace).await?;
                let mut offered = remote.offered().iter();
                if !offered.any(|offered| offered.profile.host == profile.host) {
                    let host = &profile.host;
                    let unoffered = format!("the server hosts no {host} sessions for this account");
                    return Err(TetherError::Said(unoffered).into());
                }
                let (product, launch) = (product.clone(), options.launch());
                let fill = move |form: &mut ScopeForm| product.fill(&launch, form);
                let (prefs, unreadable) = Prefs::load(&workspace, state_file);
                Ok(Opened {
                    sessions: Ok(Sessions::Remote(remote.filled(fill))),
                    workspace,
                    warnings: Vec::new(),
                    prefs,
                    unreadable,
                    lost,
                    unopened: |host, refusal| {
                        let said = format!(
                            "the server cannot open {host} sessions for this account: {refusal}"
                        );
                        TetherError::Said(said).into()
                    },
                })
            }
        }
    }
}

/// The display connection of `profile`'s command line, whose sessions are of `schema`,
/// tethered to its server and serving `workspace`: all the server serves it, whether or
/// not it offers sessions of the product; and what completes once it is lost.
async fn display(
    tethering: &Tethering,
    profile: &Profile,
    schema: Schema,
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
    let display = skyhook_display::wire::VERSION;
    // The root gets the targets of the file the command line was started with.
    let targets = FileTargets::of(&tethering.document).map_err(FileError::from)?;
    let tether = Tether {
        server: tethering.server.clone(),
        identity,
        name: skyhook_worker::target::computer_name(),
        root: workspace.display().to_string(),
        product: profile.host.to_string(),
        protocol: skyhook_root::VERSION,
        display,
        dial: WebSocket::default(),
        serve: move |root, stream| {
            let targets = targets.clone();
            skyhook_root::serve(stream, root, |local| Root::configured(local, targets))
        },
    };
    let speaks = |protocol| Version {
        link: skyhook_link::VERSION,
        protocol,
    };
    let tethered = tether.connect().await.map_err(|error| match error {
        Untethered::Control(error) => unadmitted(error, profile, speaks(skyhook_root::VERSION)),
        Untethered::Display(error) => unadmitted(error, profile, speaks(display)),
    })?;
    let display = tethered.display;
    let versions = schema.versions(profile.host.clone());
    let connected = remote::Sessions::connect(display.incoming, display.outgoing, versions);
    let (remote, work) = connected.await.map_err(|error| {
        TetherError::Said(match error {
            remote::ConnectError::Mismatch {
                ref client,
                ref server,
            } => {
                let side = side(
                    (server.display, server.sessions),
                    (client.display, client.sessions),
                );
                format!("{error}: update {side}")
            }
            error => format!("the display connection failed: {error}"),
        })
    })?;
    let display = tokio::spawn(work).map(Result::ok).map(Option::flatten);
    let speaks = speaks(skyhook_root::VERSION);
    let lost = lost(tethered.control, display, profile.clone(), speaks);
    Ok((remote, lost.boxed()))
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
        (None, Ok(Unadmitted::Refused(refusal))) => refused(refusal, &profile, speaks),
        (None, _) => ended.to_string(),
    }
}

/// What `asking` gets of the server `profile`'s command line, whose sessions are of
/// `schema`, is tethered to, through a display connection serving `workspace`; or what to
/// tell the user once the server refuses the command line or the connection is lost.
pub(crate) async fn through<T, E: From<TetherError>>(
    tethering: &Tethering,
    profile: &Profile,
    schema: Schema,
    workspace: &Path,
    asking: impl AsyncFnOnce(&Sessions) -> Result<T, E>,
) -> Result<T, E> {
    let workspace = crate::workspace::resolve(workspace).await;
    let workspace = workspace.map_err(TetherError::from)?;
    let (sessions, lost) = display(tethering, profile, schema, &workspace).await?;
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
        Mode::Local => {
            let file = explicit.map(Path::to_owned).or_else(user_config_file);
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
    let admitted = admitted.map_err(|error| unadmitted(error, profile, speaks))?;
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
        Err(unadmitted) => Err(self::unadmitted(unadmitted, profile, speaks)),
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

    /// A configuration file that names a server tethers the command line, and nothing
    /// else of it, nor of the workspace or the environment, is read: providers and
    /// modes it defines, valid or not, are not the session's. A file without the key,
    /// or none at all, runs the command line by itself.
    #[test]
    fn a_server_in_the_configuration_file_tethers_and_nothing_else_of_it_is_read() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("config.yaml");
        let local =
            "providers:\n  mine:\n    dialect: nonsense\nmodes:\n  own: {capabilities: [exec]}\n";
        std::fs::write(&file, format!("server: https://skyhook.example/\n{local}")).unwrap();
        let Mode::Tethered(tethering) = Mode::of(Some(&file)).unwrap() else {
            panic!("a file naming a server tethers");
        };
        assert_eq!(tethering.server.as_str(), "https://skyhook.example/");
        assert_eq!(
            tethering.key(),
            directory.path().join("credentials/client.key")
        );

        std::fs::write(&file, local).unwrap();
        assert!(matches!(Mode::of(Some(&file)).unwrap(), Mode::Local));
        let absent = directory.path().join("absent.yaml");
        assert!(matches!(Mode::of(Some(&absent)).unwrap(), Mode::Local));
        std::fs::write(&file, "server: ftp://skyhook.example\n").unwrap();
        assert!(matches!(
            Mode::of(Some(&file)),
            Err(TetherError::Server { .. })
        ));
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
        let mode = Mode::of(Some(&file)).unwrap();
        crate::stats::run(product, request, &mode, &mut Vec::new())
            .await
            .unwrap();
        std::fs::write(&file, "- server\n").unwrap();
        assert!(Mode::of(Some(&file)).is_err());
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        let refused = Mode::of(Some(&file)).err().unwrap().to_string();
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
        let said = |refusal| refused(refusal, &profile, own);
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
