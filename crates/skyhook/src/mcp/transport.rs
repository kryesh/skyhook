//! Session-owned MCP transports: each server is started, and reached, where it is
//! called from: on the session's root, or, for a central server, from this process.

use std::{
    io,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use futures_util::StreamExt as _;
use rmcp::{
    RoleClient, ServiceExt,
    service::{ClientInitializeError, RunningService},
    transport::{
        DynamicTransportError, StreamableHttpClientTransport,
        common::client_side_sse::NeverRetry,
        streamable_http_client::{StreamableHttpClientTransportConfig, StreamableHttpError},
    },
};
use skyhook_base::failure::IoKind;
use skyhook_base::failure::{Failure, Fault};
use skyhook_root::{Service, Stdio};
use skyhook_tools::diagnostic::opaque_io;
use skyhook_worker::{
    op::{CHUNK_BYTES, Input, Program},
    origin::transport::Transport,
};
use tokio_util::sync::CancellationToken;

use super::{
    config::{CommandSpec, McpConnection, McpServerConfig, Placed},
    http::{HttpError, HttpFailure, RootHttp},
    manager::McpError,
};
use crate::{
    remote::{Caller, stream},
    target::RootMachine,
};

pub(crate) type Client = RunningService<RoleClient, ()>;

/// The largest MCP message read from a server: an HTTP body, an SSE event, or one
/// stdio line. A larger stdio line is discarded on its own and the server stays usable;
/// the call waiting for it ends at its timeout, since the discarded line cannot name it.
pub(crate) const MAX_MESSAGE_BYTES: usize = skyhook_base::limits::WHOLE_VALUE_BYTES;
const READINESS_POLL: Duration = Duration::from_millis(100);

/// A command the session runs on its root for one server: the server itself, or what
/// serves its endpoint. Only commands this session started enter this type. Each
/// leads a process tree of its own, so stopping it also reaches descendants.
/// Dropping it stops the command without waiting for its processes to be gone.
pub(crate) struct OwnedProcess {
    /// Ends the command's input, which stops it.
    stop: CancellationToken,
    ending: Arc<Ending>,
    /// The call running the command, which ends with this.
    _call: Box<dyn Send>,
}

#[derive(Default)]
struct Ending {
    ended: CancellationToken,
    /// Why, when it failed, for whoever reports it first.
    failure: Mutex<Option<McpError>>,
}

impl OwnedProcess {
    /// Start `spec`'s command on `root`, in its directory there. Piped, what it reads
    /// and writes is the stream this returns.
    async fn start(
        root: &RootMachine,
        spec: &CommandSpec,
        stdio: Stdio,
    ) -> Result<(Self, Transport), McpError> {
        let (relay, piped) = stream::pipe();
        let stop = CancellationToken::new();
        let written = match stdio {
            Stdio::Piped => {
                tokio_util::io::ReaderStream::with_capacity(piped.into_reader(), CHUNK_BYTES)
                    .boxed()
            }
            Stdio::Null => futures_util::stream::pending().boxed(),
        };
        let written = written.take_until(stop.clone().cancelled_owned());
        let service = Service {
            program: Program::Argv {
                program: spec.start_command.program().to_owned(),
                args: spec.start_command.args().to_vec(),
            },
            cwd: spec.cwd.clone().unwrap_or_else(|| ".".into()),
            env: (spec.env.iter())
                .map(|(name, value)| (name.clone(), value.as_str().to_owned()))
                .collect(),
            stdio,
            input: Input::new(tokio_util::io::StreamReader::new(written)),
        };
        let running = root.run(service, Caller::Session).await;
        let running = running.map_err(|error| McpError::Root(error.into()))?;
        let ending = Arc::<Ending>::default();
        let told = ending.clone();
        let mut stream = relay.stream(running, move |ended| {
            let failure = match ended {
                Ok(Ok(())) => None,
                Ok(Err(failure)) => Some(service_error(failure)),
                Err(error) => Some(McpError::Root(error.into())),
            };
            *told.failure.lock().unwrap_or_else(PoisonError::into_inner) = failure;
            told.ended.cancel();
            Ok::<_, std::convert::Infallible>(())
        });
        let call = std::mem::replace(&mut stream.owner, Box::new(()));
        let process = Self {
            stop,
            ending,
            _call: call,
        };
        Ok((process, stream))
    }

    /// Why the command failed, once it has: one that never started, or whose root
    /// was lost. A command that ends without failing never completes this.
    async fn failed(&mut self) -> McpError {
        self.ending.ended.cancelled().await;
        let failure = &self.ending.failure;
        let failure = failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match failure {
            Some(failure) => failure,
            None => std::future::pending().await,
        }
    }

    /// Stop the command: its root has killed and reaped its process tree once this
    /// returns.
    pub(crate) async fn shutdown(&mut self) {
        self.stop.cancel();
        self.ending.ended.cancelled().await;
    }
}

/// Why a command failed, as its root classified the cause: never the cause's own
/// text.
fn service_error(failure: Failure) -> McpError {
    match failure.fault {
        Fault::Os(error)
        | Fault::Pipe {
            error: Some(error), ..
        } => McpError::Io((&error).into()),
        _ => McpError::Transport,
    }
}

/// Classify only a failed network connection as launchable. HTTP status errors,
/// TLS/authentication errors, malformed responses and protocol negotiation are
/// deliberately *not* reasons to run a configured command.
fn unreachable(error: &ClientInitializeError) -> bool {
    let ClientInitializeError::TransportError { error, .. } = error else {
        return false;
    };
    let Some(StreamableHttpError::Client(HttpFailure::Interrupted(cut))) =
        error.error.downcast_ref::<HttpError>()
    else {
        return false;
    };
    // Reset/aborted connections can be TLS handshake failures on reachable endpoints,
    // so they are deliberately not launchable.
    match cut {
        Fault::ConnectTimeout => true,
        Fault::Os(error) => matches!(
            error.kind,
            IoKind::ConnectionRefused
                | IoKind::NotConnected
                | IoKind::AddressNotAvailable
                | IoKind::NetworkUnreachable
                | IoKind::HostUnreachable
        ),
        _ => false,
    }
}

/// Inspect concrete SDK causes, never SDK Display strings: they may carry full
/// endpoints, headers, server-controlled messages, or rejected request values.
pub(super) fn transport_error(error: DynamicTransportError) -> McpError {
    let error = match error.error.downcast::<io::Error>() {
        Ok(error) => return McpError::Io(opaque_io(*error)),
        Err(error) => error,
    };
    let Ok(error) = error.downcast::<HttpError>() else {
        return McpError::Transport;
    };
    match *error {
        StreamableHttpError::Client(HttpFailure::Failed(error)) => error,
        StreamableHttpError::Client(HttpFailure::Interrupted(cut)) => match cut {
            Fault::ConnectTimeout | Fault::RequestTimeout => McpError::Timeout,
            Fault::Os(error) => McpError::Io((&error).into()),
            Fault::Decode => McpError::Decode,
            _ => McpError::Transport,
        },
        StreamableHttpError::Io(error) => McpError::Io(opaque_io(error)),
        StreamableHttpError::AuthRequired(_) => McpError::AuthenticationRequired,
        StreamableHttpError::InsufficientScope(_) => McpError::InsufficientScope,
        StreamableHttpError::SessionExpired => McpError::SessionExpired,
        StreamableHttpError::SessionRecoveryTimeout
        | StreamableHttpError::ControlRequestTimeout => McpError::Timeout,
        StreamableHttpError::UnexpectedEndOfStream
        | StreamableHttpError::TransportChannelClosed => McpError::TransportClosed,
        StreamableHttpError::Deserialize(_) => McpError::Decode,
        StreamableHttpError::UnexpectedServerResponse(_)
        | StreamableHttpError::UnexpectedContentType(_)
        | StreamableHttpError::MissingSessionIdInResponse => McpError::UnexpectedResponse,
        _ => McpError::Transport,
    }
}

fn initialize_error(error: ClientInitializeError) -> McpError {
    match error {
        ClientInitializeError::TransportError { error, .. } => transport_error(error),
        ClientInitializeError::JsonRpcError(error) => McpError::JsonRpc(error.code.0),
        ClientInitializeError::ConnectionClosed(_) => McpError::TransportClosed,
        ClientInitializeError::Cancelled => McpError::Cancelled,
        ClientInitializeError::NoCompatibleProtocolVersion { .. }
        | ClientInitializeError::NoPreferredProtocolVersion => McpError::ProtocolVersion,
        ClientInitializeError::LegacyFallbackFailed { fallback, .. } => initialize_error(*fallback),
        ClientInitializeError::ExpectedInitResponse(_)
        | ClientInitializeError::ExpectedInitResult(_)
        | ClientInitializeError::ConflictInitResponseId(..)
        | ClientInitializeError::UncorrelatedErrorResponse { .. } => McpError::UnexpectedResponse,
        _ => McpError::Transport,
    }
}

fn http_config(endpoint: &str) -> StreamableHttpClientTransportConfig {
    let mut transport = StreamableHttpClientTransportConfig::with_uri(endpoint.to_owned());
    // A call with an uncertain outcome must never be automatically sent again.
    transport.reinit_on_expired_session = false;
    transport.retry_config = Arc::new(NeverRetry::default());
    transport.max_sse_event_size = MAX_MESSAGE_BYTES;
    transport
}

async fn http_connect(
    client: RootHttp,
    config: StreamableHttpClientTransportConfig,
) -> Result<Client, Box<ClientInitializeError>> {
    ().serve(StreamableHttpClientTransport::with_client(client, config))
        .await
        .map_err(Box::new)
}

enum ReadinessError {
    Unreachable,
    Failed(McpError),
}

/// Retry only establishment, before any tool has been advertised or invoked.
/// The first wait also gives the just-launched process time to open its listener.
async fn wait_for_readiness<T, Attempt, Wait>(
    mut attempt: impl FnMut() -> Attempt,
    mut wait: impl FnMut() -> Wait,
) -> Result<T, McpError>
where
    Attempt: Future<Output = Result<T, ReadinessError>>,
    Wait: Future<Output = ()>,
{
    loop {
        wait().await;
        match attempt().await {
            Ok(service) => return Ok(service),
            Err(ReadinessError::Unreachable) => {}
            Err(ReadinessError::Failed(error)) => return Err(error),
        }
    }
}

/// This process, which a central server is called from: its network and proxy
/// environment, and the header values it reads for the one server's connection.
fn here() -> RootMachine {
    // Only exchanges run on it, which read no directory of it and no repository.
    let local = skyhook_worker::local::Local::new(std::env::temp_dir());
    RootMachine::Here(skyhook_root::Root::scratch(local))
}

/// Connect to `config`'s server from where it is called: on `root`, the session's,
/// starting its command there, or from this process. The caller supplies an outer
/// startup deadline and retains ownership of the command outside that future, so
/// timeout/cancellation still explicitly stops it.
pub(crate) async fn connect(
    config: &McpServerConfig,
    root: &RootMachine,
    process: &mut Option<OwnedProcess>,
) -> Result<Client, McpError> {
    let (endpoint, from, start_if_unreachable) = match config.connection() {
        Placed::Rooted(McpConnection::Stdio(command)) => {
            let (started, stream) = OwnedProcess::start(root, command, Stdio::Piped).await?;
            let started = process.insert(started);
            let transport = rmcp::transport::async_rw::AsyncRwTransport::new_client(
                stream.output,
                stream.input,
            )
            .with_max_line_length(MAX_MESSAGE_BYTES);
            // A command that never started ends its stream, which is all the SDK sees.
            return tokio::select! {
                biased;
                failure = started.failed() => Err(failure),
                served = ().serve(transport) => served.map_err(initialize_error),
            };
        }
        Placed::Rooted(McpConnection::StreamableHttp {
            endpoint,
            start_if_unreachable,
        }) => (endpoint, root.clone(), start_if_unreachable.as_ref()),
        Placed::Central(endpoint) => (endpoint, here(), None),
    };
    let transport = http_config(endpoint.url.as_str());
    let client = RootHttp {
        root: from,
        headers: endpoint.headers.clone(),
        timeout: config.call_timeout().max(config.startup_timeout()),
    };
    let command = match http_connect(client.clone(), transport.clone()).await {
        Ok(service) => return Ok(service),
        Err(error)
            if unreachable(&error)
                && let Some(command) = start_if_unreachable =>
        {
            command
        }
        Err(error) => return Err(initialize_error(*error)),
    };
    let (started, _) = OwnedProcess::start(root, command, Stdio::Null).await?;
    let started = process.insert(started);
    let ready = wait_for_readiness(
        || async {
            http_connect(client.clone(), transport.clone())
                .await
                .map_err(|error| {
                    if unreachable(&error) {
                        ReadinessError::Unreachable
                    } else {
                        ReadinessError::Failed(initialize_error(*error))
                    }
                })
        },
        || tokio::time::sleep(READINESS_POLL),
    );
    tokio::select! {
        biased;
        failure = started.failed() => Err(failure),
        ready = ready => ready,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::http::tests::{client, http_fixture};
    use crate::tests::bounded;

    /// Every attempt follows a wait; only an unreachable server is tried again.
    #[tokio::test]
    async fn readiness_waits_before_each_attempt_and_retries_only_unreachable() {
        use ReadinessError::{Failed, Unreachable};
        for (outcomes, ready) in [
            (vec![Err(Unreachable), Err(Unreachable), Ok(())], true),
            (
                vec![
                    Err(Unreachable),
                    Err(Failed(McpError::AuthenticationRequired)),
                ],
                false,
            ),
        ] {
            let attempts = outcomes.len();
            let mut outcomes = outcomes.into_iter();
            let steps = std::cell::RefCell::new(Vec::new());
            let result = wait_for_readiness(
                || {
                    steps.borrow_mut().push("attempt");
                    std::future::ready(outcomes.next().unwrap())
                },
                // Recorded only once the wait, pending at first, has completed.
                || async {
                    tokio::task::yield_now().await;
                    steps.borrow_mut().push("waited");
                },
            )
            .await;
            assert_eq!(steps.into_inner(), ["waited", "attempt"].repeat(attempts));
            assert_eq!(result.is_ok(), ready);
        }
    }

    /// A command whose stream was dropped with output still on its way stops once
    /// asked: its end is told though no reader takes that output.
    #[tokio::test]
    async fn a_command_whose_stream_was_dropped_stops() {
        let directory = tempfile::tempdir().unwrap();
        let root = crate::mcp::manager::tests::root(directory.path());
        let config = serde_json::json!({"transport": "stdio", "start_command": ["yes"]});
        let config: McpServerConfig = crate::tests::decode(config).unwrap();
        let Placed::Rooted(McpConnection::Stdio(spec)) = config.connection() else {
            unreachable!()
        };
        let started = OwnedProcess::start(&root, spec, Stdio::Piped).await;
        let (mut process, mut stream) = started.unwrap();
        let mut first = [0u8; 1];
        tokio::io::AsyncReadExt::read_exact(&mut stream.output, &mut first)
            .await
            .unwrap();
        // As the client drops it at a failed startup: the end of its input stops the
        // command, racing the output the command still writes.
        drop(stream);
        crate::tests::bounded(process.shutdown()).await;
    }

    #[tokio::test]
    async fn malformed_https_endpoint_is_not_launchable() {
        let (uri, server) = http_fixture("200 OK", "text/plain", b"not TLS".to_vec()).await;
        let config = http_config(&uri.replacen("http:", "https:", 1));
        let result = bounded(http_connect(client(Default::default()), config)).await;
        let Err(error) = result else {
            panic!("plaintext endpoint unexpectedly negotiated TLS")
        };
        assert!(!unreachable(&error));
        server.await.unwrap();
    }
}
