//! The daemon: a machine's standing connection out to a Skyhook server, on which the
//! server opens a stream for each session that runs its tools there, and the process
//! the daemon starts to serve each stream.

mod config;
mod key;
mod session;

use std::{cell::RefCell, path::Path, process::ExitCode, sync::Arc};

use skyhook_config::{file::FileError, target::FileTargets};
use skyhook_link::{Connector, Peer, Refusal, ServerUrl, State, Version, WebSocket};
use skyhook_root::VERSION;
use skyhook_worker::protocol::{SERVE, serve::EXIT_GRACE};

use config::{Config, ENROLMENT_TOKEN, NAME, SERVER};

#[cfg(not(windows))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    // Sized for the role, not the machine's cores, as every stream has a process: the
    // connector carries bytes between streams and their processes, which one thread
    // does; a stream's process runs its calls' file and process work on the blocking
    // pool, and two workers keep one call's async work from holding up the others.
    let mut runtime = match args.first() {
        Some(mode) if mode == SERVE => {
            let mut runtime = tokio::runtime::Builder::new_multi_thread();
            runtime.worker_threads(2);
            runtime
        }
        _ => tokio::runtime::Builder::new_current_thread(),
    };
    let ran = (runtime.enable_all().build())
        .map_err(Into::into)
        .and_then(|runtime| {
            let ran = runtime.block_on(run(&args));
            runtime.shutdown_timeout(EXIT_GRACE);
            ran
        });
    match ran {
        Ok(()) => ExitCode::SUCCESS,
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

async fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    match args {
        [] => connect().await,
        [flag] if flag == "-h" || flag == "--help" => {
            println!("{USAGE}");
            Ok(())
        }
        [flag] if flag == "-V" || flag == "--version" => {
            println!("skyhook-daemon {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        [mode, root] if mode == SERVE => Ok(session::served(root.clone()).await.map(drop)?),
        _ => Err(format!(
            "unexpected arguments: the daemon is configured by its environment, {SERVER} first"
        )
        .into()),
    }
}

/// The targets of the configuration file at `file`, which every session rooted on this
/// machine is handed: none where there is no file, and why not where the file cannot be
/// read, is no configuration, or defines targets that do not hold as a file's do.
fn configured_targets(file: Option<&Path>) -> Result<FileTargets, FileError> {
    let document = file.map(skyhook_config::file::read).transpose()?.flatten();
    match document {
        Some(document) => Ok(FileTargets::of(&document)?),
        None => Ok(FileTargets::default()),
    }
}

/// Keep this machine connected to its server, serving each stream the server opens
/// with a process of its own, until the server refuses it, or the daemon is asked to
/// stop: then the server is told, ends what the daemon's streams run as it would
/// interrupt it, ends the streams and closes the connection, and the daemon exits once
/// it has, or once the connection is lost. Every stream has ended, and its process is
/// gone, when this returns.
async fn connect() -> Result<(), Box<dyn std::error::Error>> {
    let mut requests = skyhook_link::stop::StopRequests::watch(skyhook_link::stop::Asked::SERVICE)?;
    let host = skyhook_worker::target::computer_name();
    let config = Config::read(|name| std::env::var_os(name), host, std::env::home_dir())?;
    let file = skyhook_config::paths::user_config_file();
    let targets = configured_targets(file.as_deref()).map_err(|error| {
        let lines = error.to_string().replace('\n', "\n  ");
        format!("the configuration file its sessions would be given is refused:\n  {lines}")
    })?;
    let handover = session::handover(&targets)?;
    let identity = key::identity(&config.state).await?;
    let image: Arc<Path> = session::image()?.into();
    let key = identity.public_key();
    say(format_args!("this machine's key is {key}"));
    let sessions = skyhook_base::Work::default();
    let told = RefCell::new(Told::new(config.server.clone()));
    let connector = Connector {
        server: config.server,
        peer: Peer::Machine,
        identity,
        name: config.name.to_string(),
        token: config.token,
        protocol: VERSION,
        dial: WebSocket::default(),
        serve: |root, stream| {
            let (image, handover) = (image.clone(), handover.clone());
            session::serve(image, handover, root, stream, sessions.clone())
        },
        report: |state| told.borrow_mut().tell(&state).into_iter().for_each(say),
    };
    let stop = async {
        requests.next().await;
        say(told.borrow().stopping());
        requests.then_exit("skyhook-daemon: asked again to stop; exiting at once".to_owned());
    };
    let refusal = connector.run(stop).await;
    // On this one thread a stream's serving dropped with the connector is never polled
    // again, and it starts its process and puts the process's supervision on `sessions`
    // in one step, so nothing is put there once this waits.
    sessions.finished().await;
    match refusal {
        Some(refusal) => {
            Err(refused(refusal, config.name.as_str(), &key::path(&config.state)).into())
        }
        None => Ok(()),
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
            "the server already has a machine of this machine's owner named `{name}`: set \
             {NAME} to a name none of its machines has, and start the daemon again"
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

    /// Await `future`, failing the test at the caller if it stalls.
    #[track_caller]
    pub(crate) fn bounded<T>(future: impl Future<Output = T>) -> impl Future<Output = T> {
        let caller = std::panic::Location::caller();
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(20), future)
                .await
                .unwrap_or_else(|_| panic!("test synchronization timed out at {caller}"))
        }
    }

    /// Each change of the connection is told once: dialing again is not told, nor a
    /// failure that repeats, while another failure is, and so is each connection. A stop
    /// says the server ends what runs here only while the server holds the connection.
    #[test]
    fn a_change_of_the_connection_is_told_once() {
        let mut told = Told::new("https://skyhook.example".parse().unwrap());
        let failed = |kind: io::ErrorKind| State::Waiting(kind.into());
        let refused = || failed(io::ErrorKind::ConnectionRefused);
        let connected = || State::Connected {
            name: "build-1".to_owned(),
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

    /// A daemon given no configuration file, or one that does not exist, hands its
    /// sessions no targets; a file whose targets do not hold stops it.
    #[test]
    fn a_configuration_file_that_does_not_hold_stops_the_daemon() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("config.yaml");
        let none = |file| configured_targets(file).unwrap().into_iter().count();
        assert_eq!(none(None), 0);
        assert_eq!(none(Some(&file)), 0);
        std::fs::write(
            &file,
            "targets:\n  db:\n    host: 'a b'\n    transport: {ssh: {}}\n",
        )
        .unwrap();
        assert!(configured_targets(Some(&file)).is_err());
    }
}
