//! Per-server startup and cancellation-safe ownership of sessions and processes.
use super::super::{
    config::McpServerConfig,
    transport::{self, Client, OwnedProcess},
};
use super::{
    McpError, StartupError,
    catalog::{Discovery, discover},
};
use crate::target::RootMachine;
use rmcp::{Peer, RoleClient};
use std::time::Duration;
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const MAX_CONCURRENT_CALLS: usize = 16;

struct Resources {
    process: Option<OwnedProcess>,
    client: Option<Client>,
}

impl Resources {
    async fn shutdown(mut self) {
        // Stop owned commands even if remote protocol cleanup stalls: their root
        // has killed and reaped them once it answers, and one that never does has
        // its command's call dropped.
        if let Some(process) = &mut self.process {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, process.shutdown()).await;
        }
        if let Some(mut client) = self.client {
            let _ = client.close_with_timeout(CLOSE_TIMEOUT).await;
        }
    }
}

enum ResourceState {
    Running(Box<Resources>),
    Closing(tokio::task::JoinHandle<()>),
    Closed,
}

pub(super) struct Server {
    pub(super) peer: Peer<RoleClient>,
    pub(super) timeout: Duration,
    resources: Mutex<ResourceState>,
    pub(super) calls: Semaphore,
}

impl Server {
    pub(super) async fn shutdown(&self) {
        // Store the teardown task before awaiting it. A cancelled shutdown
        // waiter releases the lock but does not lose kill/reap ownership;
        // another caller can still join the same cleanup task.
        let mut state = self.resources.lock().await;
        *state = match std::mem::replace(&mut *state, ResourceState::Closed) {
            ResourceState::Running(resources) => {
                ResourceState::Closing(tokio::spawn(resources.shutdown()))
            }
            other => other,
        };
        if let ResourceState::Closing(task) = &mut *state {
            let _ = task.await;
            *state = ResourceState::Closed;
        }
    }
}

/// Start one server on `root`, failing with a timeout once `deadline` completes.
pub(super) async fn connect_one(
    config: &McpServerConfig,
    root: &RootMachine,
    cancel: CancellationToken,
    deadline: impl Future<Output = ()>,
) -> Option<Result<(Discovery, Server), StartupError>> {
    if cancel.is_cancelled() {
        return None;
    }
    let mut resources = Resources {
        process: None,
        client: None,
    };
    let startup = async {
        let client = transport::connect(config, root, &mut resources.process).await?;
        let client = resources.client.insert(client);
        Ok::<_, StartupError>((client.peer().clone(), discover(client).await?))
    };
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(McpError::Cancelled.into()),
        result = startup => result,
        () = deadline => Err(McpError::Timeout.into()),
    };
    Some(match result {
        Ok((peer, discovery)) => Ok((
            discovery,
            Server {
                peer,
                timeout: config.call_timeout(),
                resources: Mutex::new(ResourceState::Running(Box::new(resources))),
                calls: Semaphore::new(MAX_CONCURRENT_CALLS),
            },
        )),
        Err(error) => {
            resources.shutdown().await;
            Err(error)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::assert_process_reaped;
    use super::super::tests::{
        Fixture, connect, fixture_call, is, root, server, shutdown, start, wait_for_file,
    };
    use super::super::{McpManager, STARTUP_CONCURRENCY, ServerEntry, StartupError};
    use super::McpError;
    use crate::tests::bounded;
    use serde_json::{Value, json};
    use std::{collections::BTreeMap, time::Duration};
    use tokio_util::sync::CancellationToken;

    const HTTP_FIXTURE: &str = r#"
import http.server, json, os, threading
with open(os.environ['MCP_TEST_PID'] + '.tmp', 'w') as f:
    f.write(str(os.getpid()))
os.replace(os.environ['MCP_TEST_PID'] + '.tmp', os.environ['MCP_TEST_PID'])

def record(method):
    if os.environ.get('MCP_TEST_HTTP_COUNTS'):
        with open(os.environ['MCP_TEST_HTTP_COUNTS'], 'a') as f:
            f.write(method + '\n')

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def do_GET(self):
        self.send_error(405)
    def do_DELETE(self):
        record('DELETE')
        if os.environ.get('MCP_TEST_HTTP_HANG'):
            threading.Event().wait()
        self.send_response(204)
        self.end_headers()
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        if 'id' not in request:
            self.send_response(202)
            self.send_header('Content-Length', '0')
            self.end_headers()
            return
        method = request['method']
        record(method)
        if method != 'initialize' and os.environ.get('MCP_TEST_HTTP_HANG'):
            threading.Event().wait()
        # The session expires under a call to the `expired` tool.
        if method == 'tools/call' and request['params']['name'] == 'expired':
            self.send_error(404)
            return
        if method == 'initialize':
            result = {'protocolVersion': request['params']['protocolVersion'],
                      'capabilities': {'tools': {}},
                      'serverInfo': {'name': 'http-fixture', 'version': '1'}}
        elif method == 'tools/list':
            result = {'tools': [{'name': name, 'inputSchema': {'type': 'object'}}
                                for name in ['echo', 'expired']]}
        elif method == 'tools/call':
            result = {'content': [{'type': 'text', 'text': 'http fixture response'}]}
        else:
            result = {}
        body = json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Mcp-Session-Id', 'fixture-session')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

# SO_REUSEPORT shares the port the test holds reserved without listening.
class Server(http.server.ThreadingHTTPServer):
    allow_reuse_port = True
server = Server(('127.0.0.1', int(os.environ['MCP_TEST_PORT'])), Handler)
with open(os.environ['MCP_TEST_READY'] + '.tmp', 'w') as f:
    f.write(str(server.server_port))
os.replace(os.environ['MCP_TEST_READY'] + '.tmp', os.environ['MCP_TEST_READY'])
server.serve_forever()
"#;

    fn with_env(mut config: Value, name: &str, value: String) -> Value {
        config["env"][name] = value.into();
        config
    }

    fn hanging(fixture: &Fixture) -> Value {
        with_env(fixture.config(), "MCP_TEST_HANG_INITIALIZE", "1".into())
    }

    fn http_fixture_config(fixture: &Fixture, port: u16) -> Value {
        let mut config = fixture.config();
        config["transport"] = json!("streamable_http");
        config["url"] = json!(format!("http://127.0.0.1:{port}/mcp"));
        config["start_command"] = json!(["python3", "-u", "-c", HTTP_FIXTURE]);
        let config = with_env(config, "MCP_TEST_PORT", port.to_string());
        with_env(config, "MCP_TEST_READY", fixture.path("ready"))
    }

    /// The HTTP fixture's server, run by this process rather than by a session, and the
    /// configuration that reaches it, which names no command.
    async fn external_http(fixture: &Fixture) -> (tokio::process::Child, Value) {
        let mut config = http_fixture_config(fixture, 0);
        let argv: Vec<String> = serde_json::from_value(config["start_command"].clone()).unwrap();
        let env: BTreeMap<String, String> = serde_json::from_value(config["env"].clone()).unwrap();
        let child = tokio::process::Command::new(&argv[0])
            .args(&argv[1..])
            .envs(&env)
            .kill_on_drop(true)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        wait_for_file(&fixture.directory.path().join("ready")).await;
        let port = std::fs::read_to_string(fixture.path("ready")).unwrap();
        config["url"] = json!(format!("http://127.0.0.1:{port}/mcp"));
        for launch in ["start_command", "cwd", "env"] {
            config.as_object_mut().unwrap().remove(launch);
        }
        (child, config)
    }

    #[tokio::test]
    async fn startup_timeout_reaps_owned_stdio_child() {
        let fixture = Fixture::new();
        let config = server(hanging(&fixture));
        // The deadline expires once the child it must reap is running.
        let pid = fixture.directory.path().join("pid");
        let root = root(&std::env::temp_dir());
        let connect = super::connect_one(
            &config,
            &root,
            CancellationToken::new(),
            wait_for_file(&pid),
        );
        let result = bounded(connect).await;
        assert!(matches!(
            result,
            Some(Err(StartupError::Mcp(McpError::Timeout)))
        ));
        assert_process_reaped(fixture.pid()).await;
    }

    #[tokio::test]
    async fn reachable_http_errors_never_launch_a_configured_command() {
        use crate::tests::{read_request, reply};
        use tokio::io::AsyncWriteExt;

        let fixture = Fixture::new();
        // Authentication, application, and malformed-protocol failures must not be
        // confused with an unreachable endpoint that is eligible for launch.
        for status in [
            "401 Unauthorized",
            "403 Forbidden",
            "500 Internal Server Error",
            "200 OK",
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(bounded(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                // Consume the full request before closing, avoiding a TCP reset
                // from unread bytes that could disguise an HTTP error as refusal.
                read_request(&mut stream).await;
                let body = "{\"error\":\"private-server-diagnostic\"}";
                let response = reply(status, "Content-Type: application/json\r\n", body);
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }));
            let mut config = fixture.config();
            config["transport"] = json!("streamable_http");
            config["url"] = json!(format!("http://{address}/mcp"));
            let manager = connect(config).await;
            server.await.expect("HTTP fixture task succeeds");
            assert!(manager.catalog().is_empty(), "{status}");
            assert!(!manager.warnings().is_empty(), "{status}");
            assert!(
                !fixture.directory.path().join("pid").exists(),
                "{status} must not launch a process"
            );
            let leaked = |warning: &String| warning.contains("private-server-diagnostic");
            assert!(!manager.warnings().iter().any(leaked));
            shutdown(&manager).await;
        }
    }

    /// An expired session never reinitializes or replays a tool call.
    #[tokio::test]
    async fn refused_http_port_launches_command_waits_for_readiness_and_reaps_child() {
        let fixture = Fixture::new();
        // No request can succeed until the manager launches the HTTP subprocess.
        let port = crate::tests::RefusedPort::new();
        let config = http_fixture_config(&fixture, port.address().port());
        let config = with_env(config, "MCP_TEST_HTTP_COUNTS", fixture.path("http-counts"));
        let manager = connect(config).await;
        assert!(manager.warnings().is_empty(), "{:?}", manager.warnings());
        let names = manager.catalog().iter().map(|entry| &*entry.tool.name);
        assert_eq!(names.collect::<Vec<_>>(), ["echo", "expired"]);
        assert!(fixture.directory.path().join("ready").exists());
        let result = fixture_call(&manager, "echo").await.unwrap();
        assert_eq!(
            serde_json::to_value(result).unwrap()["content"][0]["text"],
            "http fixture response"
        );
        assert!(fixture_call(&manager, "expired").await.is_err());
        let counts = std::fs::read_to_string(fixture.path("http-counts")).unwrap();
        let count = |name| counts.lines().filter(|method| *method == name).count();
        assert_eq!((count("initialize"), count("tools/call")), (1, 2));
        let pid = fixture.pid();
        shutdown(&manager).await;
        assert_process_reaped(pid).await;
    }

    #[tokio::test]
    async fn failed_startup_reaps_owned_server_without_waiting_for_session_close() {
        let fixture = Fixture::new();
        let port = crate::tests::RefusedPort::new();
        let config = http_fixture_config(&fixture, port.address().port());
        let config = with_env(config, "MCP_TEST_HTTP_COUNTS", fixture.path("http-counts"));
        let config = with_env(config, "MCP_TEST_HTTP_HANG", "1".into());
        let configs = BTreeMap::from([("fixture".to_owned(), server(config))]);
        let cancel = CancellationToken::new();
        let capabilities = skyhook_display::tool::policy::CapabilitySet::default();
        let workspace = std::env::temp_dir();
        let connect = start(&configs, &capabilities, &workspace, cancel.clone());
        let methods = || std::fs::read_to_string(fixture.path("http-counts")).unwrap_or_default();
        // Abandon startup once discovery hangs inside an established session.
        let cancel_when_hung = async {
            while !methods().lines().any(|method| method == "tools/list") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancel.cancel();
        };
        let (manager, ()) = bounded(async { tokio::join!(connect, cancel_when_hung) }).await;
        assert!(manager.catalog().is_empty());
        assert_process_reaped(fixture.pid()).await;
        // A session close before the kill would reach the live server and hang on it.
        assert!(!methods().lines().any(|method| method == "DELETE"));
        shutdown(&manager).await;
    }

    #[tokio::test]
    async fn shutdown_does_not_terminate_an_externally_managed_http_server() {
        let fixture = Fixture::new();
        let (mut child, external) = external_http(&fixture).await;
        let mut config = external.clone();
        // If a reachable endpoint incorrectly triggers a launch, it fails visibly.
        config["start_command"] = json!([fixture.path("must-not-be-executed")]);
        let manager = connect(config).await;
        assert!(manager.warnings().is_empty(), "{:?}", manager.warnings());
        assert_eq!(manager.catalog().len(), 2);
        shutdown(&manager).await;
        assert!(
            child.try_wait().unwrap().is_none(),
            "manager does not own existing HTTP server"
        );
        // Establish a fresh session to verify that the external server still works.
        let second = connect(external).await;
        assert_eq!(second.catalog().len(), 2, "{:?}", second.warnings());
        shutdown(&second).await;
        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }

    #[tokio::test]
    async fn startup_cancellation_reaps_child_and_does_not_launch_later_servers() {
        let [queued, started @ ..]: [Fixture; STARTUP_CONCURRENCY + 1] =
            std::array::from_fn(|_| Fixture::new());
        // Fill every startup slot with hanging initialization, leaving one more
        // queued. Cancellation must drain/reap the started slots but never
        // launch the queued server.
        let mut configs = BTreeMap::from([("z-queued".to_owned(), queued.config())]);
        for (index, fixture) in started.iter().enumerate() {
            configs.insert(format!("b-{index}"), hanging(fixture));
        }
        let configs = configs
            .into_iter()
            .map(|(name, config)| (name, server(config)))
            .collect();
        let cancel = CancellationToken::new();
        let capabilities = skyhook_display::tool::policy::CapabilitySet::default();
        let workspace = std::env::temp_dir();
        let connect = start(&configs, &capabilities, &workspace, cancel.clone());
        let cancel_when_started = async {
            for fixture in &started {
                wait_for_file(&fixture.directory.path().join("pid")).await;
            }
            let queued_pid = queued.directory.path().join("pid");
            assert!(!queued_pid.exists(), "every startup slot is taken");
            cancel.cancel();
        };
        let (manager, ()) = bounded(async { tokio::join!(connect, cancel_when_started) }).await;
        assert!(manager.catalog().is_empty());
        assert!(!manager.warnings().is_empty());
        assert!(
            !queued.directory.path().join("pid").exists(),
            "cancelled startup must not spawn later servers"
        );
        for fixture in &started {
            assert_process_reaped(fixture.pid()).await;
        }
        shutdown(&manager).await;
    }

    #[tokio::test]
    async fn shutdown_kills_entire_owned_process_group_not_unrelated_processes() {
        use std::os::unix::process::ExitStatusExt;
        let fixture = Fixture::new();
        let manager = connect(fixture.config()).await;
        let pid = fixture.pid();
        // A cancelled shutdown waiter does not discard the cleanup task: one poll
        // stores it, and dropping the waiter then cancels only the wait.
        let mut waiter = Box::pin(manager.shutdown());
        assert!(futures_util::poll!(&mut waiter).is_pending());
        drop(waiter);
        // Join a test-owned child to the server group. Retaining its Child handle
        // lets the test reap it (real grandchildren are reaped by their new parent).
        let sleeper = |group| {
            tokio::process::Command::new("python3")
                .args(["-c", "import time; time.sleep(60)"])
                .process_group(group)
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        };
        let (mut member, mut unrelated) = (sleeper(pid), sleeper(0));
        shutdown(&manager).await;
        assert_process_reaped(pid).await;
        let status = bounded(member.wait()).await.unwrap();
        shutdown(&manager).await; // repeated shutdown must remain safe
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(unrelated.try_wait().unwrap().is_none());
        unrelated.kill().await.unwrap();
        unrelated.wait().await.unwrap();
    }

    /// On a root its host connects, a server's command runs and its endpoint is
    /// reached where the root is served: a stdio server and an HTTP server each
    /// answer a call over the root's connection. Once that connection is lost its
    /// root has stopped both commands: the stdio server's next call finds its transport
    /// closed and the HTTP server's is refused, while an HTTP server whose command the
    /// session did not run answers over the root's next connection.
    #[tokio::test]
    async fn servers_run_on_a_connected_root_and_end_with_its_connection() {
        let (stdio, http, outside) = (Fixture::new(), Fixture::new(), Fixture::new());
        let (mut outside, external) = external_http(&outside).await;
        let served = tempfile::tempdir().unwrap();
        let connector = crate::remote::tests::ServingConnector::serving(served.path());
        let (catalog, passwords, session) = Default::default();
        let runtime = crate::tests::TestRuntime::new().await;
        let (remote, root) = crate::remote::RemoteManager::connected(
            catalog,
            passwords,
            session,
            connector.clone(),
            None,
            runtime.jobs.clone(),
        );
        let root = crate::target::RootMachine::Connected(root);
        let port = crate::tests::RefusedPort::new();
        let started = http_fixture_config(&http, port.address().port());
        let configs = [
            ("stdio", stdio.config()),
            ("http", started),
            ("external", external),
        ]
        .map(|(name, config)| (name.to_owned(), server(config)));
        let (configs, capabilities) = (BTreeMap::from(configs), Default::default());
        let started = McpManager::connect(
            &configs,
            Default::default(),
            &capabilities,
            &root,
            Default::default(),
        );
        let manager = bounded(started).await.unwrap();
        assert!(manager.warnings().is_empty(), "{:?}", manager.warnings());
        let call = |server| manager.call(server, "echo", Default::default(), Default::default());
        for server in ["stdio", "http", "external"] {
            bounded(call(server)).await.unwrap();
        }
        let ran = connector.served();
        for operation in ["Service", "Exchange"] {
            assert!(ran.iter().any(|ran| ran == operation), "{ran:?}");
        }

        let pids = [stdio.pid(), http.pid()];
        connector.cut();
        for pid in pids {
            assert_process_reaped(pid).await;
        }
        let ServerEntry::Connected { server, .. } = &manager.servers["stdio"] else {
            panic!("the stdio server is connected")
        };
        bounded(async {
            while !server.peer.is_transport_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let closed = bounded(call("stdio")).await.unwrap_err();
        assert!(is(&closed, McpError::TransportClosed), "{closed:?}");
        bounded(call("http")).await.unwrap_err();
        bounded(call("external")).await.unwrap();
        shutdown(&manager).await;
        remote.shutdown().await;
        outside.kill().await.unwrap();
    }

    /// A central server is called from this process, never through the session's root:
    /// it starts and answers on a root that cannot be reached, which is never asked for
    /// a connection.
    #[tokio::test]
    async fn a_central_server_is_called_from_this_process_never_through_the_root() {
        let fixture = Fixture::new();
        let (mut child, external) = external_http(&fixture).await;
        let served = tempfile::tempdir().unwrap();
        let connector = crate::remote::tests::ServingConnector::serving(served.path());
        connector.fail(true);
        let (catalog, passwords, session) = Default::default();
        let runtime = crate::tests::TestRuntime::new().await;
        let (remote, root) = crate::remote::RemoteManager::connected(
            catalog,
            passwords,
            session,
            connector.clone(),
            None,
            runtime.jobs.clone(),
        );
        let root = crate::target::RootMachine::Connected(root);
        let central = server(external)
            .central()
            .expect("an HTTP server is central");
        let configs = BTreeMap::from([("central".to_owned(), central)]);
        let capabilities = Default::default();
        let started = McpManager::connect(
            &configs,
            Default::default(),
            &capabilities,
            &root,
            Default::default(),
        );
        let manager = bounded(started).await.unwrap();
        assert!(manager.warnings().is_empty(), "{:?}", manager.warnings());
        let call = manager.call("central", "echo", Default::default(), Default::default());
        bounded(call).await.unwrap();
        assert_eq!(connector.connects(), 0);
        shutdown(&manager).await;
        remote.shutdown().await;
        child.kill().await.unwrap();
    }
}
