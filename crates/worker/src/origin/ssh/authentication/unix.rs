//! A unix origin's agents: the one it inherited, else a private agent it starts.
use super::{AUTH_SOCK, inherited};
use crate::origin::ssh::route::{HopAuth, SshRoute};
use crate::origin::{
    ProcessEnvironment,
    error::{SshError, TransportError},
};
use std::{process::Stdio, time::Duration};
use tokio::{
    process::{Child, Command},
    sync::Mutex,
};

/// The agent this process inherited in SSH_AUTH_SOCK: on a remote origin, the one
/// forwarded to its shim.
pub(in crate::origin::ssh) fn user_agent() -> Option<String> {
    inherited()
}

/// The program a private agent runs, found on the search path.
const AGENT_PROGRAM: &str = "ssh-agent";
/// How long the managed ssh-agent may take to accept connections.
const AGENT_START_TIMEOUT: Duration = Duration::from_secs(5);
/// ssh-agent announces nothing when its socket is ready, so startup polls it.
const AGENT_READY_POLL: Duration = Duration::from_millis(10);

#[derive(Default)]
pub struct Authentication {
    agent: Mutex<AgentState>,
}

/// The agent starts on first use and restarts if it exits; once shut down it never restarts.
#[derive(Default)]
enum AgentState {
    #[default]
    Idle,
    Running(Box<Agent>),
    ShutDown,
}

impl AgentState {
    /// The running agent's environment.
    fn running(&mut self) -> Option<&ProcessEnvironment> {
        let Self::Running(agent) = self else {
            return None;
        };
        let exited = agent.child.try_wait().ok().flatten().is_some();
        (!exited).then_some(&agent.environment)
    }
}

struct Agent {
    child: Child,
    _directory: tempfile::TempDir,
    environment: ProcessEnvironment,
}

#[derive(Debug)]
enum Unstarted {
    /// Its program is not there to run.
    Absent(std::io::Error),
    Failed(TransportError),
}

impl From<std::io::Error> for Unstarted {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error.into())
    }
}

impl From<SshError> for Unstarted {
    fn from(error: SshError) -> Self {
        Self::Failed(error.into())
    }
}

impl From<Unstarted> for TransportError {
    fn from(unstarted: Unstarted) -> Self {
        match unstarted {
            Unstarted::Absent(error) => Self::start(error),
            Unstarted::Failed(error) => error,
        }
    }
}

impl Agent {
    async fn start(program: &str) -> Result<Self, Unstarted> {
        let (directory, socket) = socket_directory("skyhook-agent-", "agent.sock")?;
        let environment = ProcessEnvironment::from([(
            AUTH_SOCK.into(),
            // The forwarded environment is a UTF-8 protocol.
            (socket.to_str().ok_or(SshError::UnrepresentablePath)?).to_owned(),
        )]);
        let mut child = Command::new(program)
            .arg("-D")
            .arg("-a")
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            // A group of its own, so a Ctrl-C at the terminal of the process that runs it
            // reaches that process alone, which ends the agent with what it serves.
            .process_group(0)
            .spawn()
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => Unstarted::Absent(error),
                _ => Unstarted::Failed(TransportError::start(error)),
            })?;
        let ready = async {
            loop {
                if tokio::net::UnixStream::connect(&socket).await.is_ok() {
                    return Ok(());
                }
                if child.try_wait()?.is_some() {
                    return Err(std::io::Error::other(
                        "managed ssh-agent exited during startup",
                    ));
                }
                tokio::time::sleep(AGENT_READY_POLL).await;
            }
        };
        tokio::time::timeout(AGENT_START_TIMEOUT, ready)
            .await
            .map_err(|_| SshError::AgentTimeout)??;
        Ok(Self {
            child,
            _directory: directory,
            environment,
        })
    }
}

impl SshRoute {
    /// A file key works directly. Start an agent only for forwarding or when
    /// another hop needs to authenticate with a key loaded by this route.
    fn starts_agent(&self) -> bool {
        let mut loads_key = false;
        for (hop, auth) in self.hops() {
            if hop.forward_agent {
                return true;
            }
            match auth {
                HopAuth::Key(_) | HopAuth::EncryptedKey(_) => loads_key = true,
                HopAuth::Agent if loads_key => return true,
                HopAuth::Agent | HopAuth::Password => {}
            }
        }
        false
    }
}

impl Authentication {
    /// The agent environment local processes receive: none when this process
    /// inherited an agent, which they inherit too, otherwise the private agent's, and
    /// none where its program is not there to run. That absence is asked again each
    /// time, so an agent installed meanwhile is offered from then on.
    pub async fn agent_environment(&self) -> Result<ProcessEnvironment, TransportError> {
        if user_agent().is_some() {
            return Ok(ProcessEnvironment::new());
        }
        match self.private_environment().await {
            Err(Unstarted::Absent(_)) => Ok(ProcessEnvironment::new()),
            offered => Ok(offered?),
        }
    }

    /// The environment naming the private agent, started if need be.
    async fn private_environment(&self) -> Result<ProcessEnvironment, Unstarted> {
        let mut state = self.agent.lock().await;
        if matches!(*state, AgentState::ShutDown) {
            return Err(Unstarted::Failed(TransportError::Cancelled));
        }
        if let Some(environment) = state.running() {
            return Ok(environment.clone());
        }
        let agent = Agent::start(AGENT_PROGRAM).await?;
        let environment = agent.environment.clone();
        *state = AgentState::Running(Box::new(agent));
        Ok(environment)
    }

    /// Reuse an inherited or already running private agent even when the
    /// route would not start one.
    pub async fn route_environment(
        &self,
        route: &SshRoute,
    ) -> Result<ProcessEnvironment, TransportError> {
        if user_agent().is_some() {
            return Ok(ProcessEnvironment::new());
        }
        if route.starts_agent() {
            return Ok(self.private_environment().await?);
        }
        Ok((self.agent.lock().await.running().cloned()).unwrap_or_default())
    }

    pub async fn shutdown(&self) {
        let state = std::mem::replace(&mut *self.agent.lock().await, AgentState::ShutDown);
        if let AgentState::Running(mut agent) = state {
            let _ = agent.child.kill().await;
            let _ = agent.child.wait().await;
        }
    }
}

/// The longest path a socket binds to: `sun_path` holds it and a terminating NUL.
const SOCKET_PATH_BYTES: usize =
    size_of::<libc::sockaddr_un>() - std::mem::offset_of!(libc::sockaddr_un, sun_path) - 1;

/// A new owner-only directory for the socket `socket`, private from creation even under
/// umask 000, with the socket's path in it. That path must fit `sun_path`, which a deep
/// `TMPDIR` overruns, so the per-user runtime directory, which exists for sockets, comes
/// first, then the temporary directory, then `/tmp`, where any socket name fits.
fn socket_directory(
    prefix: &str,
    socket: &str,
) -> std::io::Result<(tempfile::TempDir, std::path::PathBuf)> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut builder = tempfile::Builder::new();
    builder
        .prefix(prefix)
        .permissions(std::fs::Permissions::from_mode(0o700));
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|directory| directory.is_absolute());
    // Restore owner bits if an unusually restrictive umask removed them, before a candidate
    // that does not fit is dropped: removing it reads it.
    let create = |parent: std::path::PathBuf| {
        let directory = builder.tempdir_in(parent)?;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
        std::io::Result::Ok(directory)
    };
    let fits = |directory: &tempfile::TempDir| {
        directory.path().join(socket).as_os_str().len() <= SOCKET_PATH_BYTES
    };
    let directory = (runtime.into_iter().chain([std::env::temp_dir()]))
        .filter_map(|parent| create(parent).ok())
        .find(fits);
    let directory = match directory {
        Some(directory) => directory,
        None => create("/tmp".into())?,
    };
    let socket = directory.path().join(socket);
    Ok((directory, socket))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    #[test]
    fn file_keys_need_no_new_agent_unless_forwarded_or_used_by_a_later_hop() {
        use crate::origin::ssh::config::tests::hop;
        use serde_json::json;

        let key = || hop("key", json!({"key": "/key"}));
        let agent = || hop("agent", json!({}));
        assert!(!SshRoute::Plain(vec![key()]).starts_agent());
        assert!(!SshRoute::Plain(vec![agent()]).starts_agent());
        assert!(SshRoute::Plain(vec![key(), agent()]).starts_agent());
        let forwarded = hop("key", json!({"key": "/key", "forward_agent": true}));
        assert!(SshRoute::Plain(vec![forwarded]).starts_agent());
        let encrypted = SshRoute::Secret {
            before: vec![],
            hop: key(),
            credential: serde_json::from_value(json!({"env": "PASSPHRASE"})).unwrap(),
            after: vec![],
        };
        assert!(!encrypted.starts_agent());
    }

    #[tokio::test]
    async fn shut_down_authentication_refuses_its_agent() {
        let authentication = Authentication::default();
        authentication.shutdown().await;
        let refused = authentication.private_environment().await;
        assert_matches!(refused, Err(Unstarted::Failed(TransportError::Cancelled)));
    }

    /// An agent whose program is not there to run is absent, which a route that
    /// needs it still fails to start with.
    #[tokio::test]
    async fn an_agent_without_its_program_is_absent() {
        let missing = tempfile::tempdir().unwrap();
        let program = missing.path().join("ssh-agent");
        let absent = Agent::start(program.to_str().unwrap()).await;
        let Err(unstarted @ Unstarted::Absent(_)) = absent else {
            panic!("expected an absent agent");
        };
        assert_matches!(TransportError::from(unstarted), TransportError::Start(_));
    }

    #[test]
    fn socket_directories_ignore_umask_and_a_deep_tmpdir() {
        use std::os::unix::fs::PermissionsExt as _;
        // Sockets cannot fit under this TMPDIR, so they use the runtime directory, or
        // `/tmp` without one.
        let root = tempfile::tempdir().unwrap();
        let deep = root.path().join("deep/".repeat(20));
        std::fs::create_dir_all(&deep).unwrap();
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        // Both umask extremes, and both directory choices.
        for (mask, runtime) in [(0o000, Some(&runtime)), (0o777, None)] {
            // SAFETY: nextest runs each test in a process of its own, so no other test
            // reads or changes the environment or the umask meanwhile.
            let restore = unsafe {
                std::env::set_var("TMPDIR", &deep);
                match runtime {
                    Some(runtime) => std::env::set_var("XDG_RUNTIME_DIR", runtime),
                    None => std::env::remove_var("XDG_RUNTIME_DIR"),
                }
                libc::umask(mask)
            };
            let (directory, socket) = socket_directory("skyhook-test-", "test.sock").unwrap();
            if runtime.is_none() {
                assert!(socket.starts_with("/tmp"), "{}", socket.display());
            }
            let mode = std::fs::metadata(directory.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(mode, 0o700, "umask {mask:o}");
            std::os::unix::net::UnixListener::bind(&socket).unwrap();
            // SAFETY: as above.
            unsafe { libc::umask(restore) };
        }
        // No directory the socket did not fit is left behind, whatever the umask.
        assert_eq!(std::fs::read_dir(&deep).unwrap().count(), 0);
    }
}
