//! Session-scoped MCP clients and an immutable, startup-discovered tool catalog.

mod catalog;
mod connection;

use super::config::McpServerConfig;
use crate::remote::RemoteError;
use crate::target::RootMachine;
use crate::tool::ToolError;
pub use catalog::DiscoveryLimit;
use catalog::bounded_json_size;
use connection::{Server, connect_one};
use futures_util::{FutureExt as _, StreamExt, stream};
use rmcp::{
    RoleClient,
    model::{
        CallToolRequest, CallToolRequestParams, CallToolResult, ClientRequest, ServerResult, Tool,
    },
    service::{PeerRequestOptions, RequestHandle, ServiceError},
};
use serde_json::{Map, Value};
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_display::mcp::McpServerStatus;
use skyhook_display::tool::policy::{Capability, CapabilitySet};
use skyhook_tools::diagnostic::{PartialContext, RequestEffects};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const CANCEL_TIMEOUT: Duration = Duration::from_millis(100);
const STARTUP_CONCURRENCY: usize = 4;

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("MCP {0}")]
    Header(crate::provider::http::credentials::ValueError),
    /// The session's root could not be reached, or its connection failed.
    #[error(transparent)]
    Root(#[from] RootUnreachable),
    #[error("MCP operation cancelled")]
    Cancelled,
    #[error("MCP operation timed out")]
    Timeout,
    #[error("MCP manager is shut down")]
    Closed,
    #[error("MCP tool is not in the startup catalog")]
    UnknownTool,
    #[error("MCP tool arguments exceed size limit")]
    ArgumentsTooLarge,
    #[error("server JSON-RPC error {0}")]
    JsonRpc(i32),
    #[error("MCP I/O failed: {}", .0.kind())]
    Io(#[source] std::io::Error),
    #[error("MCP HTTP request failed with status {0}")]
    HttpStatus(u16),
    #[error("MCP transport closed")]
    TransportClosed,
    #[error("unexpected MCP response")]
    UnexpectedResponse,
    #[error("MCP transport failed")]
    Transport,
    #[error("MCP authentication required")]
    AuthenticationRequired,
    #[error("MCP authorization scope is insufficient")]
    InsufficientScope,
    #[error("MCP session expired")]
    SessionExpired,
    #[error("MCP response could not be decoded")]
    Decode,
    #[error("MCP protocol versions are incompatible")]
    ProtocolVersion,
    #[error("MCP subscription buffer was exceeded")]
    SubscriptionLagged,
    #[error("MCP input-required round limit was exceeded")]
    InputRequiredRoundsExceeded,
}

/// Why the session's root could not be reached, for a server or what the session reads
/// there itself, or how its connection failed under one.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct RootUnreachable(#[from] pub(crate) RemoteError);

impl From<McpError> for ToolError {
    fn from(error: McpError) -> Self {
        match error {
            McpError::Cancelled => Self::cancelled(),
            McpError::Io(error) => Self::io(error),
            McpError::Root(RootUnreachable(error)) => error.into(),
            error => Self::failed(error),
        }
    }
}

/// Why a configured server has no session.
#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    #[error(transparent)]
    Mcp(#[from] McpError),
    #[error("MCP tools/list discovery failed: {0}")]
    Discovery(McpError),
    #[error("MCP tools/list discovery rejected: {0}")]
    Limit(#[from] DiscoveryLimit),
    /// The root's configuration file defines the server as no session reads it.
    #[error("its entry in the root's configuration file could not be read")]
    Undecoded,
}

#[derive(Debug, Clone)]
pub struct DiscoveredTool {
    pub(crate) server: String,
    pub(crate) tool: Tool,
    /// Frozen registration requirements from the configuration admitted at startup.
    pub(crate) capabilities: Vec<Capability>,
}

impl StartupError {
    fn unreachable(&self) -> Option<&RemoteError> {
        match self {
            Self::Mcp(McpError::Root(RootUnreachable(error)))
            | Self::Discovery(McpError::Root(RootUnreachable(error))) => Some(error),
            Self::Mcp(_) | Self::Discovery(_) | Self::Limit(_) | Self::Undecoded => None,
        }
    }
}

impl DiscoveredTool {
    /// The catalog's sort order, which call lookup binary-searches.
    fn key(&self) -> (&str, &str) {
        (&self.server, &self.tool.name)
    }
}

/// One configured server: its live session, or why it has none.
enum ServerEntry {
    Connected {
        server: Box<Server>,
        tools: usize,
        oversized: Vec<String>,
    },
    Failed(Arc<StartupError>),
    Skipped,
}

// rmcp request handles do not cancel on drop. Keep ownership until a response
// arrives, so aborting the caller's future also sends bounded best-effort cancel.
struct CancelOnDrop(Option<RequestHandle<RoleClient>>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                let _ = tokio::time::timeout(
                    CANCEL_TIMEOUT,
                    handle.cancel(Some("Skyhook caller cancelled or timed out".into())),
                )
                .await;
            });
        }
    }
}

pub struct McpManager {
    catalog: Vec<DiscoveredTool>,
    servers: BTreeMap<String, ServerEntry>,
    closed: CancellationToken,
}

impl McpManager {
    /// What each configured server reports before any is started: skipped when
    /// `capabilities` exclude it, and otherwise still to start.
    pub(crate) fn unstarted(
        configs: &BTreeMap<String, McpServerConfig>,
        capabilities: &CapabilitySet,
    ) -> BTreeMap<String, McpServerStatus> {
        let status = |config: &McpServerConfig| match config.permitted_by(capabilities) {
            true => McpServerStatus::Unstarted,
            false => McpServerStatus::Skipped,
        };
        let statuses = configs
            .iter()
            .map(|(name, config)| (name.clone(), status(config)));
        statuses.collect()
    }

    /// Start every server `capabilities` permit where it is called from: a root's on
    /// `root`, where its command runs, in the session's workspace unless its config
    /// names a directory, and its endpoint is reached, and a central one from this
    /// process; each of `undecoded` failed as it stands. Filter before creating startup
    /// futures: even secret lookup or a failed connection for an ineligible server would
    /// cross the capability boundary. An individual eligible server failure is a warning, not
    /// fatal; a root that cannot be reached is no server's failure, and starts none.
    pub(crate) async fn connect(
        configs: &BTreeMap<String, McpServerConfig>,
        undecoded: BTreeSet<String>,
        capabilities: &CapabilitySet,
        root: &RootMachine,
        cancel: CancellationToken,
    ) -> Result<Self, RemoteError> {
        let failed = Arc::new(StartupError::Undecoded);
        let failed = undecoded
            .into_iter()
            .map(|name| (name, ServerEntry::Failed(failed.clone())));
        let mut manager = Self {
            catalog: Vec::new(),
            servers: configs
                .keys()
                .map(|name| (name.clone(), ServerEntry::Skipped))
                .chain(failed)
                .collect(),
            closed: CancellationToken::new(),
        };
        // Box each startup: a server's startup nests deeper than its caller's
        // future may. Start its deadline only when it gets a concurrency slot.
        let mut futures = Vec::new();
        for (name, config) in configs {
            if !config.permitted_by(capabilities) {
                continue;
            }
            let cancel = cancel.clone();
            let startup = async move {
                let deadline = tokio::time::sleep(config.startup_timeout());
                let result = connect_one(config, root, cancel, deadline).await?;
                Some((name, config.capabilities(), result))
            };
            futures.push(startup.boxed());
        }
        let mut pending = stream::iter(futures).buffer_unordered(STARTUP_CONCURRENCY);
        while let Some(started) = pending.next().await {
            let Some((name, policy, result)) = started else {
                continue;
            };
            let entry = match result {
                Ok((catalog::Discovery { tools, oversized }, server)) => {
                    let entry = ServerEntry::Connected {
                        server: Box::new(server),
                        tools: tools.len(),
                        oversized,
                    };
                    manager
                        .catalog
                        .extend(tools.into_iter().map(|tool| DiscoveredTool {
                            server: name.clone(),
                            tool,
                            capabilities: policy.to_vec(),
                        }));
                    entry
                }
                Err(error) => ServerEntry::Failed(Arc::new(error)),
            };
            manager.servers.insert(name.clone(), entry);
        }
        let unreachable = |entry: &ServerEntry| match entry {
            ServerEntry::Failed(error) => error.unreachable().cloned(),
            ServerEntry::Connected { .. } | ServerEntry::Skipped => None,
        };
        if let Some(unreachable) = manager.servers.values().find_map(unreachable) {
            manager.shutdown().await;
            return Err(unreachable);
        }
        manager.catalog.sort_by(|a, b| a.key().cmp(&b.key()));
        Ok(manager)
    }

    /// Frozen for the lifetime of the session.
    pub fn catalog(&self) -> &[DiscoveredTool] {
        &self.catalog
    }
    /// One line per failed server or tool skipped during discovery.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        for (name, entry) in &self.servers {
            match entry {
                ServerEntry::Failed(error) => {
                    warnings.push(format!("MCP server {name:?} unavailable: {error}"));
                }
                ServerEntry::Connected { oversized, .. } => {
                    for tool in oversized {
                        warnings.push(format!(
                            "MCP tool {name}/{tool} skipped: tool schema/metadata exceeds size limit"
                        ));
                    }
                }
                ServerEntry::Skipped => {}
            }
        }
        warnings
    }
    /// Every configured server, including those that failed or were skipped.
    pub fn servers(&self) -> BTreeMap<String, McpServerStatus> {
        self.servers
            .iter()
            .map(|(name, entry)| {
                let status = match entry {
                    ServerEntry::Connected { tools, .. } => {
                        McpServerStatus::Connected { tools: *tools }
                    }
                    ServerEntry::Failed(error) => McpServerStatus::Failed(error.to_string().into()),
                    ServerEntry::Skipped => McpServerStatus::Skipped,
                };
                (name.clone(), status)
            })
            .collect()
    }

    /// Send exactly one request. Cancellation and timeout report an uncertain
    /// outcome.
    pub async fn call(
        &self,
        server: &str,
        tool: &str,
        arguments: Map<String, Value>,
        cancel: CancellationToken,
    ) -> Result<CallToolResult, ToolError> {
        let mut stage =
            PartialContext::new(Operation::Prepare, Subject::None).effects(Effects::NotStarted);
        self.call_staged(
            server,
            tool,
            arguments,
            cancel,
            tokio::time::sleep,
            &mut stage,
        )
        .await
        .map_err(|error| {
            let subject = Subject::Label(format!("MCP server {server}, tool {tool}"));
            ToolError::from(error).context(stage.subject(subject))
        })
    }

    /// `stage` names the step a failure interrupted and what it left behind;
    /// the caller supplies the subject.
    /// `deadline` turns the server's call timeout into the future that ends the call.
    async fn call_staged<D: Future<Output = ()>>(
        &self,
        server: &str,
        tool: &str,
        arguments: Map<String, Value>,
        cancel: CancellationToken,
        deadline: impl FnOnce(Duration) -> D,
        stage: &mut PartialContext,
    ) -> Result<CallToolResult, McpError> {
        if self.closed.is_cancelled() {
            return Err(McpError::Closed);
        }
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let advertised = self
            .catalog
            .binary_search_by(|entry| entry.key().cmp(&(server, tool)))
            .is_ok();
        let Some(ServerEntry::Connected { server, .. }) =
            self.servers.get(server).filter(|_| advertised)
        else {
            return Err(McpError::UnknownTool);
        };
        let mut deadline = std::pin::pin!(deadline(server.timeout));
        let _permit = guarded(&self.closed, &cancel, &mut deadline, server.calls.acquire())
            .await?
            .map_err(|_| McpError::Closed)?;
        if bounded_json_size(&arguments, skyhook_base::limits::MODEL_CONTENT_BYTES).is_none() {
            return Err(McpError::ArgumentsTooLarge);
        }
        let request = ClientRequest::CallToolRequest(CallToolRequest::new(
            CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments),
        ));
        let send = server
            .peer
            .send_cancellable_request(request, PeerRequestOptions::default());
        // Once submission starts, neither cancellation nor a failed transport
        // proves that the server did not execute the request. Never replay it.
        let sent = |operation| {
            PartialContext::new(operation, Subject::None).request(RequestEffects::MayHaveExecuted)
        };
        *stage = sent(Operation::Send);
        let handle = guarded(&self.closed, &cancel, &mut deadline, send)
            .await?
            .map_err(request_error)?;
        *stage = sent(Operation::Receive);
        let mut handle = CancelOnDrop(Some(handle));
        let response = &mut handle.0.as_mut().expect("active request").rx;
        let result = match guarded(&self.closed, &cancel, &mut deadline, response).await {
            Ok(Ok(Ok(ServerResult::CallToolResult(result)))) => Ok(result),
            Ok(Ok(Ok(_))) => Err(McpError::UnexpectedResponse),
            Ok(Ok(Err(error))) => Err(request_error(error)),
            Ok(Err(_)) => Err(McpError::TransportClosed),
            Err(error) => Err(error),
        };
        if !matches!(
            result,
            Err(McpError::Cancelled | McpError::Timeout | McpError::Closed)
        ) {
            handle.0.take(); // Completed: never send a spurious cancellation.
        }
        result
    }

    /// Idempotent. Close all sessions, and kill/reap only processes we launched.
    pub async fn shutdown(&self) {
        self.closed.cancel();
        for entry in self.servers.values() {
            if let ServerEntry::Connected { server, .. } = entry {
                server.shutdown().await;
            }
        }
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

/// Runs `future` until the manager closes, the caller cancels, or the deadline passes.
async fn guarded<T>(
    closed: &CancellationToken,
    cancel: &CancellationToken,
    deadline: &mut std::pin::Pin<&mut impl Future<Output = ()>>,
    future: impl Future<Output = T>,
) -> Result<T, McpError> {
    tokio::select! {
        biased;
        () = closed.cancelled() => Err(McpError::Closed),
        () = cancel.cancelled() => Err(McpError::Cancelled),
        () = deadline => Err(McpError::Timeout),
        value = future => Ok(value),
    }
}

// SDK diagnostics and JSON-RPC messages may echo credential-bearing URLs or
// request arguments. Keep only typed classifications and protocol error codes.
fn request_error(error: ServiceError) -> McpError {
    match error {
        ServiceError::McpError(error) => McpError::JsonRpc(error.code.0),
        ServiceError::TransportSend(error) => super::transport::transport_error(error),
        ServiceError::TransportClosed => McpError::TransportClosed,
        ServiceError::UnexpectedResponse => McpError::UnexpectedResponse,
        ServiceError::SubscriptionLagged { .. } => McpError::SubscriptionLagged,
        ServiceError::InputRequiredRoundsExceeded { .. } => McpError::InputRequiredRoundsExceeded,
        ServiceError::Timeout { .. } => McpError::Timeout,
        ServiceError::Cancelled { .. } => McpError::Cancelled,
        _ => McpError::Transport,
    }
}

#[cfg(test)]
pub(in crate::mcp) mod tests {
    use super::*;
    use crate::mcp::{config::McpServerConfig, manager::McpManager};
    use crate::tests::bounded;
    use serde_json::{Map, Value, json};
    use skyhook_tools::diagnostic::Cause;
    use std::assert_matches;
    use std::{collections::BTreeMap, path::Path, time::Duration};
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    const FIXTURE: &str = r#"
import json, os, sys, threading, time

with open(os.environ['MCP_TEST_PID'] + '.tmp', 'w') as f:
    f.write(str(os.getpid()))
os.replace(os.environ['MCP_TEST_PID'] + '.tmp', os.environ['MCP_TEST_PID'])
lock = threading.Lock()
frame = int(os.environ['MCP_TEST_FRAME'])
def send(message):
    with lock:
        print(json.dumps(message), flush=True)
def tool(name):
    return {'name': name, 'description': 'fixture ' + name,
            'inputSchema': {'type': 'object', 'additionalProperties': True}}
def handle(request):
    if request.get('method') == 'notifications/cancelled':
        with open(os.environ['MCP_TEST_CANCELLED'], 'w') as f:
            f.write(json.dumps(request['params']))
    if 'id' not in request:
        return
    ident = request['id']
    method = request['method']
    params = request.get('params', {})
    if method == 'initialize':
        if os.environ.get('MCP_TEST_HANG_INITIALIZE') == '1':
            time.sleep(60)
        result = {'protocolVersion': params['protocolVersion'],
                  'capabilities': {'tools': {}},
                  'serverInfo': {'name': 'skyhook-test', 'version': '1'}}
    elif method == 'tools/list':
        if os.environ.get('MCP_TEST_DISCOVERY') == 'repeated_cursor':
            result = {'tools': [], 'nextCursor': 'repeat'}
            send({'jsonrpc': '2.0', 'id': ident, 'result': result})
            return
        cursor = params.get('cursor')
        if cursor is None:
            result = {'tools': [tool('echo')], 'nextCursor': 'second-page'}
            if os.environ.get('MCP_TEST_DISCOVERY') == 'oversized':
                result['tools'].append(dict(tool('huge'), description='x' * (256 * 1024)))
        elif cursor == 'second-page':
            result = {'tools': [tool('tool_error'), tool('rpc_error'), tool('slow')]}
        else:
            send({'jsonrpc': '2.0', 'id': ident,
                  'error': {'code': -32602, 'message': 'unexpected cursor'}})
            return
    elif method == 'tools/call':
        name = params['name']
        if name == 'echo' and params.get('arguments', {}).get('oversized_frame'):
            with lock:
                chunk = b'x' * (64 * 1024)
                count, rest = divmod(frame + 1, len(chunk))
                for _ in range(count):
                    sys.stdout.buffer.write(chunk)
                sys.stdout.buffer.write(chunk[:rest] + b'\n')
                sys.stdout.buffer.flush()
            with open(os.environ['MCP_TEST_STARTED'], 'w') as f:
                f.write('sent')
            return
        if name == 'rpc_error':
            send({'jsonrpc': '2.0', 'id': ident,
                  'error': {'code': -32602, 'message': 'fixture protocol error'}})
            return
        if name == 'slow':
            with open(os.environ['MCP_TEST_STARTED'], 'w') as f:
                f.write('started')
            time.sleep(60)
        if name == 'tool_error':
            result = {'content': [{'type': 'text', 'text': 'fixture tool error'}],
                      'isError': True}
        else:
            payload = {'arguments': params.get('arguments', {}),
                       'cwd': os.getcwd(), 'env': os.environ.get('MCP_TEST_VALUE')}
            result = {'content': [{'type': 'text', 'text': json.dumps(payload)}],
                      'isError': False}
    elif method == 'ping':
        result = {}
    else:
        send({'jsonrpc': '2.0', 'id': ident,
              'error': {'code': -32601, 'message': 'unknown method'}})
        return
    send({'jsonrpc': '2.0', 'id': ident, 'result': result})

# Daemon request workers let a cancelled call remain pending without preventing
# subsequent requests, or keeping the process alive once the client closes stdin.
for line in sys.stdin:
    threading.Thread(target=handle, args=(json.loads(line),), daemon=True).start()
"#;

    pub(super) struct Fixture {
        pub(super) directory: TempDir,
    }

    impl Fixture {
        pub(super) fn new() -> Self {
            Self {
                directory: tempfile::tempdir().expect("fixture directory"),
            }
        }

        /// The fixture server's configuration, to edit before [`server`] reads it.
        pub(super) fn config(&self) -> Value {
            let mut env: BTreeMap<_, _> = ["pid", "started", "cancelled"]
                .into_iter()
                .map(|name| (format!("MCP_TEST_{}", name.to_uppercase()), self.path(name)))
                .collect();
            env.insert("MCP_TEST_VALUE".into(), "configured child value".into());
            let frame = crate::mcp::transport::MAX_MESSAGE_BYTES;
            env.insert("MCP_TEST_FRAME".into(), frame.to_string());
            json!({
                "transport": "stdio", "start_command": ["python3", "-u", "-c", FIXTURE],
                "cwd": self.directory.path(), "env": env
            })
        }

        pub(super) fn path(&self, name: &str) -> String {
            self.directory
                .path()
                .join(name)
                .to_str()
                .unwrap()
                .to_owned()
        }

        pub(super) fn pid(&self) -> libc::pid_t {
            let pid = std::fs::read_to_string(self.path("pid")).expect("fixture wrote its pid");
            pid.parse().expect("fixture pid is numeric")
        }
    }

    // Process handles (manager-owned or explicit test Children) have kill-on-drop
    // fallbacks. Do not kill by saved PID: a reaped PID can be reused.

    pub(super) fn server(config: Value) -> McpServerConfig {
        crate::tests::decode(config).unwrap()
    }

    pub(super) async fn connect(config: Value) -> McpManager {
        let configs = BTreeMap::from([("fixture".into(), server(config))]);
        let capabilities = CapabilitySet::default();
        let workspace = std::env::temp_dir();
        let connect = start(
            &configs,
            &capabilities,
            &workspace,
            CancellationToken::new(),
        );
        bounded(connect).await
    }

    /// This process's machine as a session's root working in `workspace`.
    pub(in crate::mcp) fn root(workspace: &Path) -> RootMachine {
        skyhook_worker::local::Local::new(workspace.to_owned()).into()
    }

    /// Start `configs`' servers on this process's machine, in `workspace`.
    pub(in crate::mcp) async fn start(
        configs: &BTreeMap<String, McpServerConfig>,
        capabilities: &CapabilitySet,
        workspace: &Path,
        cancel: CancellationToken,
    ) -> McpManager {
        let root = root(workspace);
        let started = McpManager::connect(configs, Default::default(), capabilities, &root, cancel);
        started.await.expect("a root in this process is at hand")
    }

    pub(super) async fn fixture_call(
        manager: &McpManager,
        tool: &str,
    ) -> Result<CallToolResult, ToolError> {
        manager
            .call("fixture", tool, Map::new(), CancellationToken::new())
            .await
    }

    fn stage(error: ToolError) -> (Operation, Effects, RequestEffects) {
        let context = error.diagnostic().context;
        (context.operation, context.effects, context.request)
    }

    pub(super) fn is(error: &ToolError, expected: McpError) -> bool {
        error.diagnostic().cause == ToolError::from(expected).diagnostic().cause
    }

    pub(super) fn failure(manager: &McpManager, name: &str) -> Arc<StartupError> {
        match &manager.servers[name] {
            ServerEntry::Failed(error) => error.clone(),
            ServerEntry::Connected { .. } | ServerEntry::Skipped => panic!("{name} did not fail"),
        }
    }

    pub(super) async fn shutdown(manager: &McpManager) {
        bounded(manager.shutdown()).await;
    }

    pub(super) async fn wait_for_file(path: &Path) {
        bounded(async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }

    pub(super) async fn assert_process_reaped(pid: libc::pid_t) {
        bounded(async {
            // SAFETY: signal zero only checks whether the recorded child exists.
            while unsafe { libc::kill(pid, 0) } != -1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let error = std::io::Error::last_os_error().raw_os_error();
            assert_eq!(error, Some(libc::ESRCH));
        })
        .await;
    }

    #[tokio::test]
    async fn ineligible_servers_have_no_startup_effects_or_failure_warnings() {
        let fixture = Fixture::new();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let mut stdio = fixture.config();
        stdio["capabilities"] = json!(["read", "exec"]);
        let mut http = stdio.clone();
        http["transport"] = json!("streamable_http");
        http["url"] = json!(format!("http://{address}/mcp"));
        let missing = "SKYHOOK_MCP_TEST_MISSING_HEADER_90212829";
        http["headers"] = json!({"Authorization": {"env": missing}});
        let configs = BTreeMap::from([
            ("stdio".into(), server(stdio)),
            ("http".into(), server(http)),
        ]);
        for missing in [Capability::Mcp, Capability::Read, Capability::Exec] {
            let mut capabilities = CapabilitySet::default();
            capabilities.remove(&missing);
            let workspace = std::env::temp_dir();
            let manager = start(&configs, &capabilities, &workspace, Default::default()).await;
            assert!(manager.catalog().is_empty());
            // Missing header resolution or command startup would produce a warning.
            assert!(manager.warnings().is_empty(), "{:?}", manager.warnings());
            let mut servers = manager.servers().into_values();
            assert!(servers.all(|status| matches!(status, McpServerStatus::Skipped)));
            assert!(!fixture.directory.path().join("pid").exists());
            let accepted = listener.accept().unwrap_err();
            assert_eq!(accepted.kind(), std::io::ErrorKind::WouldBlock);
            shutdown(&manager).await;
        }
    }

    #[tokio::test]
    async fn discovers_all_pages_and_passes_arguments_cwd_and_env() {
        let fixture = Fixture::new();
        let workspace = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(workspace.path()).unwrap();
        let process = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        assert_ne!(workspace, process);
        let configured = std::fs::canonicalize(fixture.directory.path()).unwrap();
        let mut omitted = fixture.config();
        omitted.as_object_mut().unwrap().remove("cwd");
        omitted["env"]["MCP_TEST_DISCOVERY"] = "oversized".into();
        // A loaded config's origin is gone by now: an omitted cwd from either
        // layer is `None` and must not inherit Skyhook's own directory.
        // One failed server does not hide a healthy server's tools.
        let mut broken = fixture.config();
        broken["start_command"] = json!([fixture.path("nonexistent-executable")]);
        let broken = Some(("broken".to_owned(), server(broken)));
        for (config, expected, broken) in [
            (fixture.config(), configured, broken),
            (omitted, workspace.clone(), None),
        ] {
            let configs = std::iter::once(("fixture".to_owned(), server(config)))
                .chain(broken)
                .collect();
            let capabilities = CapabilitySet::default();
            let connect = start(
                &configs,
                &capabilities,
                &workspace,
                CancellationToken::new(),
            );
            let manager = bounded(connect).await;
            if configs.contains_key("broken") {
                assert_matches!(
                    *failure(&manager, "broken"),
                    StartupError::Mcp(McpError::Io(_))
                );
            } else {
                // An oversized first-page entry hides neither its neighbor nor later pages.
                let warnings = manager.warnings();
                assert_matches!(
                    warnings.as_slice(),
                    [warning] if warning.contains("fixture/huge") && warning.contains("size limit")
                );
            }
            assert_matches!(
                manager.servers()["fixture"],
                McpServerStatus::Connected { tools: 4 }
            );
            let catalog = manager.catalog();
            assert!(catalog.iter().all(|entry| entry.server == "fixture"));
            let names: Vec<_> = catalog
                .iter()
                .map(|entry| entry.tool.name.as_ref())
                .collect();
            assert_eq!(names, ["echo", "rpc_error", "slow", "tool_error"]);

            let arguments =
                json!({"message": "hello", "nested": {"number": 7}, "list": [true, null]});
            let object = arguments.as_object().unwrap().clone();
            let call = manager.call("fixture", "echo", object, CancellationToken::new());
            let result = serde_json::to_value(call.await.expect("echo call succeeds")).unwrap();
            let payload: Value =
                serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(payload["arguments"], arguments);
            assert_eq!(payload["env"], "configured child value");
            let cwd = std::fs::canonicalize(payload["cwd"].as_str().unwrap()).unwrap();
            assert_eq!(cwd, expected);
            shutdown(&manager).await;
        }
    }

    #[tokio::test]
    async fn call_errors_cancellation_and_unknown_tools_do_not_poison_the_session() {
        let fixture = Fixture::new();
        let manager = connect(fixture.config()).await;
        assert_eq!(manager.catalog().len(), 4, "{:?}", manager.warnings());
        let result = fixture_call(&manager, "tool_error")
            .await
            .expect("isError is a valid MCP result, not a transport failure");
        let result = serde_json::to_value(result).unwrap();
        assert_eq!(result["isError"], true);
        assert_eq!(result["content"][0]["text"], "fixture tool error");
        let error = fixture_call(&manager, "rpc_error")
            .await
            .expect_err("JSON-RPC error must fail the call");
        assert!(error.to_string().contains("-32602"), "{error}");
        // A failed call must not poison a healthy server session.
        assert!(fixture_call(&manager, "echo").await.is_ok());
        // Pre-cancelled and unknown calls are not sent to the server.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = manager
            .call("fixture", "slow", Map::new(), cancel)
            .await
            .unwrap_err();
        assert!(is(&error, McpError::Cancelled), "{error:?}");
        assert_eq!(
            stage(error),
            (
                Operation::Prepare,
                Effects::NotStarted,
                RequestEffects::Unknown
            )
        );
        // Cancellation while waiting for a call slot is also definitely pre-send.
        let ServerEntry::Connected { server, .. } = &manager.servers["fixture"] else {
            panic!("fixture server is connected")
        };
        let all = connection::MAX_CONCURRENT_CALLS as u32;
        let permits = server.calls.acquire_many(all).await.unwrap();
        let cancel = CancellationToken::new();
        let call = manager.call("fixture", "slow", Map::new(), cancel.clone());
        tokio::pin!(call);
        assert!(futures_util::poll!(&mut call).is_pending());
        cancel.cancel();
        let error = call.await.unwrap_err();
        assert!(is(&error, McpError::Cancelled), "{error:?}");
        assert_eq!(
            stage(error),
            (
                Operation::Prepare,
                Effects::NotStarted,
                RequestEffects::Unknown
            )
        );
        assert!(!fixture.directory.path().join("started").exists());
        drop(permits);
        let error = fixture_call(&manager, "not-advertised").await.unwrap_err();
        assert!(is(&error, McpError::UnknownTool), "{error:?}");
        shutdown(&manager).await;
        let error = fixture_call(&manager, "echo").await.unwrap_err();
        assert!(is(&error, McpError::Closed), "{error:?}");
    }

    #[tokio::test]
    async fn cancelled_and_dropped_inflight_calls_notify_the_server_and_keep_the_session() {
        let fixture = Fixture::new();
        let manager = std::sync::Arc::new(connect(fixture.config()).await);
        let (started, cancelled) = (fixture.path("started"), fixture.path("cancelled"));
        let cancel = CancellationToken::new();
        let call = manager.call("fixture", "slow", Map::new(), cancel.clone());
        let cancel_when_started = async {
            wait_for_file(Path::new(&started)).await;
            cancel.cancel();
        };
        let (result, ()) = bounded(async { tokio::join!(call, cancel_when_started) }).await;
        let error = result.unwrap_err();
        let diagnostic = error.diagnostic();
        assert_eq!(diagnostic.cause, Cause::Cancelled);
        assert_eq!(
            diagnostic.context,
            PartialContext::new(
                Operation::Receive,
                Subject::Label("MCP server fixture, tool slow".into())
            )
            .request(RequestEffects::MayHaveExecuted)
            .resolve()
        );
        wait_for_file(Path::new(&cancelled)).await;
        fixture_call(&manager, "echo").await.unwrap();

        // Dropping the caller's future has the same effect as its token.
        std::fs::remove_file(&started).unwrap();
        std::fs::remove_file(&cancelled).unwrap();
        let call_manager = manager.clone();
        let task = tokio::spawn(async move { fixture_call(&call_manager, "slow").await });
        wait_for_file(Path::new(&started)).await;
        task.abort();
        let _ = task.await;
        wait_for_file(Path::new(&cancelled)).await;
        fixture_call(&manager, "echo").await.unwrap();
        shutdown(&manager).await;
    }

    #[tokio::test]
    async fn a_call_timeout_ends_its_call_and_the_session_stays_usable() {
        let fixture = Fixture::new();
        let manager = connect(fixture.config()).await;
        // The deadline expires once the server has received the call.
        let started = fixture.directory.path().join("started");
        let mut reached = PartialContext::default();
        let slow = manager.call_staged(
            "fixture",
            "slow",
            Map::new(),
            CancellationToken::new(),
            |_| wait_for_file(&started),
            &mut reached,
        );
        let error = bounded(slow).await.unwrap_err();
        assert_matches!(error, McpError::Timeout, "{error:?}");
        assert_eq!(
            reached,
            PartialContext::new(Operation::Receive, Subject::None)
                .request(RequestEffects::MayHaveExecuted)
        );
        // The session stays usable.
        fixture_call(&manager, "echo").await.unwrap();
        // A message beyond the frame guard is discarded on its own: the call it
        // answered ends at its deadline, and the server keeps serving the next call.
        std::fs::remove_file(&started).unwrap();
        let arguments = Map::from_iter([("oversized_frame".into(), Value::Bool(true))]);
        let call = manager.call_staged(
            "fixture",
            "echo",
            arguments,
            CancellationToken::new(),
            |_| wait_for_file(&started),
            &mut reached,
        );
        let error = bounded(call).await.unwrap_err();
        assert_matches!(error, McpError::Timeout, "{error:?}");
        fixture_call(&manager, "echo").await.unwrap();
        shutdown(&manager).await;
    }

    #[test]
    fn sdk_transport_error_diagnostics_are_redacted() {
        use rmcp::transport::{DynamicTransportError, async_rw::AsyncRwTransport};
        type FixtureTransport = AsyncRwTransport<RoleClient, tokio::io::Empty, tokio::io::Sink>;
        let secret = "https://user:password@example.invalid/mcp?token=private-secret";
        let error = std::io::Error::other(secret);
        let error = DynamicTransportError::new::<FixtureTransport, RoleClient>(error);
        let error = request_error(ServiceError::TransportSend(error));
        assert_matches!(&error, McpError::Io(error) if error.get_ref().is_none());
        let rendered = ToolError::from(error).to_string();
        for leaked in ["private-secret", "password", "example.invalid"] {
            assert!(!rendered.contains(leaked));
        }
        // JSON-RPC messages are server-controlled; only the code is retained.
        let rpc = rmcp::model::ErrorData::invalid_params(secret, Some(json!({"secret":secret})));
        assert_matches!(
            request_error(ServiceError::McpError(rpc)),
            McpError::JsonRpc(-32602)
        );
    }
}
