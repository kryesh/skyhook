//! The daemon: a machine's standing connection out to a Skyhook server, on which the
//! server opens a stream for each session that runs its tools there, each served in the
//! daemon's own process.

mod config;
mod key;
#[cfg(target_os = "linux")]
mod update;

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    process::ExitCode,
};

use skyhook_config::{
    file::{FileError, RootFile, discover},
    paths::{CONFIG_FILE, user_files},
    target::FileTargets,
};
use skyhook_link::{Connector, Peer, Refusal, ServerUrl, State, Version, WebSocket};
use skyhook_root::{Root, VERSION};
use skyhook_worker::protocol::serve::EXIT_GRACE;

use config::{Config, ENROLMENT_TOKEN, NAME, SERVER};

#[cfg(not(windows))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let ran = match args.as_slice() {
        [] => serve(),
        [flag] if flag == "-h" || flag == "--help" => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        [flag] if flag == "-V" || flag == "--version" => {
            println!("skyhook-daemon {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        _ => Err(format!(
            "unexpected arguments: the daemon is configured by its environment, {SERVER} first"
        )
        .into()),
    };
    match ran {
        Ok(status) => status,
        Err(error) => {
            say(error);
            ExitCode::FAILURE
        }
    }
}

const USAGE: &str = "\
Usage: skyhook-daemon

Connects this machine out to a Skyhook server. It is configured by SKYHOOK_* environment variables.

Options:
  -h, --help     Print help
  -V, --version  Print version";

fn say(line: impl std::fmt::Display) {
    eprintln!("skyhook-daemon: {line}");
}

/// Read what the daemon is told, then keep it connected on a runtime of its own.
fn serve() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let host = skyhook_worker::target::computer_name();
    let config = Config::read(|name| std::env::var_os(name), host, std::env::home_dir())?;
    // Every session's commands inherit this process's environment, and what enrols a
    // machine is not for them.
    // SAFETY: no other thread exists yet to read the environment as it changes.
    unsafe { std::env::remove_var(ENROLMENT_TOKEN) };
    #[cfg(target_os = "linux")]
    raise_open_files();
    // Sized for the role, not the machine's cores: a stream's async work is framing and
    // forwarding, its calls' file and process work runs on the blocking pool, and two
    // workers keep one call's async work from holding up the others.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let ran = runtime.block_on(connect(config));
    runtime.shutdown_timeout(EXIT_GRACE);
    ran
}

/// Raise the soft limit of open files to the hard one: every session on the machine draws
/// on this one process's. A raise refused leaves the limit as it was.
#[cfg(target_os = "linux")]
fn raise_open_files() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls only read or write `limit`, which outlives them.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < limit.rlim_max
        {
            limit.rlim_cur = limit.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

/// A daemon supplies only the targets from its selected file or first user file.
fn configured(
    file: Option<&Path>,
    candidates: impl IntoIterator<Item = PathBuf>,
) -> Result<RootFile, FileError> {
    let Some((_, document)) = discover(file, candidates)? else {
        return Ok(RootFile::default());
    };
    Ok(RootFile::from(FileTargets::of(&document)?))
}

/// Keep this machine connected to its server as `config` says, serving each stream the
/// server opens, until the server refuses it, or the daemon is asked to stop: then the
/// server is told, ends what the daemon's streams run as it would interrupt it, ends the
/// streams and acknowledges the stop. Until then, a lost control connection is dialed
/// again while any stream is still served.
async fn connect(config: Config) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let mut requests = skyhook_link::stop::StopRequests::watch(skyhook_link::stop::Asked::SERVICE)?;
    let file = configured(config.file.as_deref(), user_files(CONFIG_FILE)).map_err(|error| {
        let lines = error.to_string().replace('\n', "\n  ");
        format!("the configuration file its sessions would be given is refused:\n  {lines}")
    })?;
    let identity = key::identity(&config.state).await?;
    let key = identity.public_key();
    say(format_args!("this machine's key is {key}"));
    // Held until every stream has ended, as this returns.
    #[cfg(unix)]
    let _announced = announce(&config, &key);
    let told = RefCell::new(Told::new(config.server.clone()));
    #[cfg(target_os = "linux")]
    let updates = update::Updates::new(&config, &identity);
    let scripts = skyhook_root::script::Scripts::default();
    let connector = Connector {
        server: config.server,
        peer: Peer::machine(),
        identity,
        name: config.name.to_string(),
        token: config.token,
        protocol: VERSION,
        dial: WebSocket::default(),
        serve: |root, stream| {
            let file = file.clone();
            let scripts = scripts.clone();
            skyhook_root::serve(stream, root, move |local| {
                Root::configured(local, file).with_scripts(scripts)
            })
        },
        report: |state| {
            if let State::Scripts(leases) = state {
                return scripts.reconcile(leases);
            }
            #[cfg(target_os = "linux")]
            updates.report(&state);
            told.borrow_mut().tell(&state).into_iter().for_each(say);
        },
    };
    let stop = async {
        requests.next().await;
        say(told.borrow().stopping());
        requests.then_exit("skyhook-daemon: asked again to stop; exiting at once".to_owned());
    };
    let running = connector.run(stop);
    #[cfg(not(target_os = "linux"))]
    let ended = running.await;
    #[cfg(target_os = "linux")]
    let ended = match updates.run(running).await {
        Ok(ended) => ended,
        Err(update::Restart) => {
            say(
                "this daemon is incompatible with the server; restart to use the installed replacement",
            );
            return Ok(ExitCode::from(2));
        }
    };
    match ended {
        Some(refusal) => {
            Err(refused(refusal, config.name.as_str(), &key::path(&config.state)).into())
        }
        None => Ok(ExitCode::SUCCESS),
    }
}

/// Tell the command lines of the daemon's user that it runs, in that user's runtime
/// directory, for as long as what this returns is kept: none where the user has none, or
/// a daemon of this key tells them already.
#[cfg(unix)]
fn announce(
    config: &Config,
    key: &skyhook_link::PublicKey,
) -> Option<skyhook_link::attach::Announced> {
    let runtime = config.runtime.as_deref()?;
    let held = key::path(&config.state);
    match skyhook_link::attach::Announced::new(runtime, key, &config.server, &held) {
        Ok(announced) => announced,
        Err(error) => {
            say(format_args!(
                "no command line can attach through this daemon: its file in {} could not be \
                 written: {error}",
                runtime.display()
            ));
            None
        }
    }
}

/// What whoever runs the daemon has been told of its connection, so that they are
/// told each change once, however often the connector tries again.
struct Told {
    server: ServerUrl,
    connection: Connection,
}

/// The control connection, as it was last told of.
enum Connection {
    /// Not held by the server, since the failure told of, if one was.
    Unheld(Option<String>),
    Held,
}

impl Told {
    fn new(server: ServerUrl) -> Self {
        let connection = Connection::Unheld(None);
        Self { server, connection }
    }

    /// What `state` adds to what was told already.
    fn tell(&mut self, state: &State) -> Option<String> {
        match state {
            State::Scripts(_) => None,
            // Dialing again after a failure is news only once it ends otherwise.
            State::Connecting if matches!(self.connection, Connection::Unheld(Some(_))) => None,
            State::Connecting => Some(format!("connecting to {}", self.server)),
            State::Connected { name } => {
                self.connection = Connection::Held;
                Some(format!("connected as {name}"))
            }
            State::Waiting(failure) => {
                let failure = failure.to_string();
                let told =
                    matches!(&self.connection, Connection::Unheld(Some(told)) if *told == failure);
                let line = (!told).then(|| format!("not connected: {failure}; trying again"));
                self.connection = Connection::Unheld(Some(failure));
                line
            }
        }
    }

    /// What a stop asked for now does: the server ends what runs here while it holds
    /// the connection, and otherwise once one is dialed to tell it, if anything runs.
    fn stopping(&self) -> &'static str {
        match self.connection {
            Connection::Held => "stopping: the server is ending what runs here",
            Connection::Unheld(_) => "stopping",
        }
    }
}

/// Why the server refused this daemon, which asked to be named `name` and whose key is
/// kept at `key`, and what gets it admitted.
fn refused(refusal: Refusal, name: &str, key: &Path) -> String {
    match refusal {
        Refusal::NameTaken => format!(
            "the machine name `{name}` is already in use: set {NAME} to another name and \
             start the daemon again"
        ),
        Refusal::Unknown => format!(
            "the server does not know this machine: set {ENROLMENT_TOKEN} to an enrolment \
             token, the server's system token or your account's, and start the daemon again"
        ),
        Refusal::Token => format!(
            "the server did not accept {ENROLMENT_TOKEN}: set it to a current enrolment \
             token, the server's system token or your account's, and start the daemon again"
        ),
        Refusal::Revoked => format!(
            "the server revoked this machine's key: to enrol the machine anew, remove {} and \
             start the daemon with {ENROLMENT_TOKEN} set",
            key.display()
        ),
        Refusal::Version { server } => {
            let own = Version {
                link: skyhook_link::VERSION,
                protocol: VERSION,
            };
            format!(
                "this daemon is of version {own} and the server of version {server}: install \
                 the daemon of the server's version"
            )
        }
        Refusal::Connected => "another daemon is connected as this machine; stopping".to_owned(),
        Refusal::Signature => format!(
            "the server could not verify this daemon's signature: set {SERVER} to the URL the \
             server knows itself by"
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    /// Each change of the connection is told once: dialing again is not told, nor a
    /// failure that repeats, while another failure is, and so is each connection. A stop
    /// says the server ends what runs here only while the server holds the connection.
    #[test]
    fn a_change_of_the_connection_is_told_once() {
        let mut told = Told::new("https://skyhook.example".parse().unwrap());
        let failed = |kind: io::ErrorKind| State::Waiting(kind.into());
        let refused = || failed(io::ErrorKind::ConnectionRefused);
        let connected = || State::Connected {
            name: "build-1".parse().unwrap(),
        };
        let states = [
            (State::Connecting, true),
            (refused(), true),
            (State::Connecting, false),
            (refused(), false),
            (State::Connecting, false),
            (failed(io::ErrorKind::TimedOut), true),
            (State::Connecting, false),
            (connected(), true),
            (refused(), true),
            (State::Connecting, false),
            (connected(), true),
        ];
        let ending = "stopping: the server is ending what runs here";
        for (step, (state, news)) in states.iter().enumerate() {
            assert_eq!(told.tell(state).is_some(), *news, "{step}: {state:?}");
            let held = matches!(state, State::Connected { .. });
            assert_eq!(told.stopping() == ending, held, "{step}: {state:?}");
        }
    }

    /// A daemon gives its sessions' roots its file's targets as they hold when it starts,
    /// and none when no user file exists. A missing explicit file or any invalid target
    /// stops it.
    #[test]
    fn a_configuration_file_that_does_not_hold_stops_the_daemon() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("config.yaml");
        let hosts = |file: RootFile| {
            let shown = file.targets.shown();
            let hosts = shown
                .iter()
                .map(|(name, target)| (name.to_string(), target["host"].clone()));
            hosts.collect::<Vec<_>>()
        };
        let defaults = || [directory.path().join("absent"), file.clone()];
        assert!(hosts(configured(None, defaults()).unwrap()).is_empty());
        let missing = configured(Some(&file), []).unwrap_err();
        assert!(missing.to_string().contains(&file.display().to_string()));
        std::fs::write(
            &file,
            "mcp: {docs: {transport: nonsense}}\ntargets:\n  db:\n    host: db.example\n    transport: {ssh: {}}\n",
        )
        .unwrap();
        let db = ("db".to_owned(), "db.example".into());
        assert_eq!(hosts(configured(None, defaults()).unwrap()), [db]);
        std::fs::write(
            &file,
            "targets:\n  db:\n    host: 'a b'\n    transport: {ssh: {}}\n",
        )
        .unwrap();
        assert!(configured(Some(&file), []).is_err());
    }
}
