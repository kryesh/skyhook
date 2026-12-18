//! What a daemon is told, all of it by its environment.

use std::{ffi::OsString, path::PathBuf};

use skyhook_config::target::{InvalidMachineName, MachineName};
use skyhook_link::{InvalidServerUrl, ServerUrl};
use skyhook_worker::secret::Secret;

pub(crate) const SERVER: &str = "SKYHOOK_SERVER";
pub(crate) const ENROLMENT_TOKEN: &str = "SKYHOOK_ENROLMENT_TOKEN";
pub(crate) const NAME: &str = "SKYHOOK_NAME";
#[cfg(target_os = "linux")]
const AUTO_UPDATE: &str = "SKYHOOK_AUTO_UPDATE";
const STATE_DIR: &str = "SKYHOOK_STATE_DIR";
const CONFIG: &str = "SKYHOOK_CONFIG";

pub(crate) struct Config {
    pub server: ServerUrl,
    #[cfg(target_os = "linux")]
    pub auto_update: bool,
    /// What enrols this machine with the server, until it has.
    pub token: Option<Secret>,
    /// The name the server lists this machine by.
    pub name: MachineName,
    /// The directory the daemon keeps its key in.
    pub state: PathBuf,
    /// The required configuration file, if the environment selects one.
    pub file: Option<PathBuf>,
    /// Its user's runtime directory, `$XDG_RUNTIME_DIR`, where it tells that user's command
    /// lines it runs, if the user has one of its own (`skyhook_link::attach::runtime_of`).
    #[cfg(unix)]
    pub runtime: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ConfigError {
    #[error("{SERVER} is not set: set it to the URL of the Skyhook server this machine serves")]
    NoServer,
    #[cfg(target_os = "linux")]
    #[error("{AUTO_UPDATE} must be true or false")]
    AutoUpdate,
    #[error("{SERVER} is {value:?}, which names no server: {problem}")]
    Server {
        value: String,
        problem: InvalidServerUrl,
    },
    #[error("{0} is not Unicode")]
    NotUnicode(&'static str),
    #[error("{NAME} is {value:?}, which is no machine's name: {problem}")]
    Name {
        value: String,
        problem: InvalidMachineName,
    },
    #[error("this user has no directory for the daemon's state: set {STATE_DIR}")]
    NoStateDirectory,
}

impl Config {
    pub(crate) fn read(
        variable: impl Fn(&str) -> Option<OsString>,
        host: String,
        home: Option<PathBuf>,
    ) -> Result<Self, ConfigError> {
        // A variable set to nothing is not set.
        let set = |name: &str| variable(name).filter(|value| !value.is_empty());
        let text = |name: &'static str| {
            let unicode = |value: OsString| value.into_string();
            let value = set(name).map(unicode).transpose();
            value.map_err(|_| ConfigError::NotUnicode(name))
        };
        let value = text(SERVER)?.ok_or(ConfigError::NoServer)?;
        let server = match value.parse() {
            Ok(server) => server,
            Err(problem) => return Err(ConfigError::Server { value, problem }),
        };
        let name = match text(NAME)? {
            None => MachineName::reported(&host),
            Some(value) => match value.parse() {
                Ok(name) => name,
                Err(problem) => return Err(ConfigError::Name { value, problem }),
            },
        };
        let state = match set(STATE_DIR) {
            Some(state) => PathBuf::from(state),
            None => state_home(set, home)
                .ok_or(ConfigError::NoStateDirectory)?
                .join("skyhook"),
        };
        Ok(Self {
            server,
            #[cfg(target_os = "linux")]
            auto_update: match text(AUTO_UPDATE)?.as_deref() {
                None | Some("true") => true,
                Some("false") => false,
                Some(_) => return Err(ConfigError::AutoUpdate),
            },
            token: text(ENROLMENT_TOKEN)?.map(Secret::new),
            name,
            state,
            file: set(CONFIG).map(PathBuf::from),
            #[cfg(unix)]
            runtime: skyhook_link::attach::runtime_of(set("XDG_RUNTIME_DIR")),
        })
    }
}

/// Where a user's programs keep their state: `%LOCALAPPDATA%` on Windows, and
/// elsewhere `$XDG_STATE_HOME`, which is `~/.local/state` unless set.
fn state_home(set: impl Fn(&str) -> Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    if cfg!(windows) {
        return set("LOCALAPPDATA").map(PathBuf::from);
    }
    let named = set("XDG_STATE_HOME").map(PathBuf::from);
    named.or_else(|| Some(home?.join(".local").join("state")))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    const SERVER_URL: (&str, &str) = (SERVER, "https://skyhook.example");

    fn read(home: Option<&str>, variables: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let variable = |name: &str| {
            let set = variables.iter().find(|(set, _)| *set == name);
            set.map(|(_, value)| OsString::from(value))
        };
        Config::read(variable, "host".into(), home.map(PathBuf::from))
    }

    /// A daemon must be told its server, by a URL that names one. Its name is its
    /// machine's host name unless the environment names another, and the state
    /// directory the environment names is the one it keeps, whatever the user's is.
    #[test]
    fn the_environment_names_the_server_and_may_name_the_rest() {
        let read = |variables: &[(&str, &str)]| read(Some("/home/user"), variables);
        assert_eq!(read(&[]).err(), Some(ConfigError::NoServer));
        assert_eq!(read(&[(SERVER, "")]).err(), Some(ConfigError::NoServer));
        let unnamed = read(&[(SERVER, "skyhook.example")]).err();
        assert!(
            matches!(unnamed, Some(ConfigError::Server { .. })),
            "{unnamed:?}"
        );

        let defaults = read(&[SERVER_URL]).unwrap();
        assert_eq!(defaults.server, "https://skyhook.example/".parse().unwrap());
        assert_eq!(defaults.name.as_str(), "host");
        assert!(defaults.token.is_none());
        #[cfg(target_os = "linux")]
        {
            assert!(defaults.auto_update);
            let configured =
                |value| read(&[SERVER_URL, (AUTO_UPDATE, value)]).map(|c| c.auto_update);
            assert_eq!(configured("false"), Ok(false));
            assert_eq!(configured("true"), Ok(true));
            assert_eq!(configured("no"), Err(ConfigError::AutoUpdate));
        }

        let named = read(&[
            SERVER_URL,
            (NAME, "build-7"),
            (ENROLMENT_TOKEN, "enrol"),
            (STATE_DIR, "/srv/daemon"),
            ("XDG_STATE_HOME", "/var/state"),
        ]);
        let named = named.unwrap();
        assert_eq!(named.name.as_str(), "build-7");
        let refused = read(&[SERVER_URL, (NAME, "build 7")]).err();
        assert!(
            matches!(refused, Some(ConfigError::Name { .. })),
            "{refused:?}"
        );
        assert_eq!(
            named.token.as_ref().map(|token| token.as_str()),
            Some("enrol")
        );
        assert_eq!(named.state, Path::new("/srv/daemon"));
    }

    /// The configuration file the environment names is the one the daemon reads, and
    /// otherwise the user's.
    #[test]
    fn the_environment_may_name_the_configuration_file() {
        let file = |variables: &[(&str, &str)]| {
            let variables = [&[SERVER_URL][..], variables].concat();
            read(Some("/home/user"), &variables).unwrap().file
        };
        let named = file(&[(CONFIG, "/srv/daemon.yaml")]);
        assert_eq!(named.as_deref(), Some(Path::new("/srv/daemon.yaml")));
        assert_eq!(file(&[]), None);
        assert_eq!(file(&[(CONFIG, "")]), None);
    }

    /// Unless the environment names the state directory, it is `skyhook` in the
    /// directory a user's state is kept in, and a user with no such directory must name
    /// one.
    #[cfg(unix)]
    #[test]
    fn the_state_directory_defaults_to_the_users() {
        let state = |home, variables: &[(&str, &str)]| {
            let variables = [&[SERVER_URL][..], variables].concat();
            read(home, &variables).map(|config| config.state)
        };
        let home = Some("/home/user");
        let xdg = ("XDG_STATE_HOME", "/var/state");
        assert_eq!(
            state(home, &[]).unwrap(),
            Path::new("/home/user/.local/state/skyhook")
        );
        assert_eq!(
            state(home, &[xdg]).unwrap(),
            Path::new("/var/state/skyhook")
        );
        assert_eq!(state(None, &[]).err(), Some(ConfigError::NoStateDirectory));
    }
}
