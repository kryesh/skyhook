//! MCP's Streamable HTTP client, each exchange performed where its server is called
//! from, the session's root or this process: on its network, with the header values it
//! reads there.

use std::{collections::HashMap, io, sync::Arc, time::Duration};

use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt, stream::BoxStream};
use reqwest::{
    Method, StatusCode,
    header::{self, HeaderMap, HeaderName, HeaderValue},
};
use rmcp::{
    model::{ClientJsonRpcMessage, ClientRequest, ErrorData, JsonRpcMessage, ServerJsonRpcMessage},
    transport::streamable_http_client::{
        AuthRequiredError, HttpStatusError, InsufficientScopeError, StreamableHttpClient,
        StreamableHttpError, StreamableHttpPostResponse,
    },
};
use skyhook_base::failure::Fault;
use skyhook_root::{
    CredentialProblem, Endpoint, Exchange, ExchangeError, ExchangeEvent, HeaderLabel,
};
use skyhook_worker::op::{Headers, HttpMethod, Running};

use super::{manager::McpError, transport::MAX_MESSAGE_BYTES};
use crate::provider::http::credentials::{ConfiguredHeaders, ValueError, ValueField, ValueProblem};
use crate::{
    remote::{Caller, RemoteError},
    target::RootMachine,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const SESSION: &str = "mcp-session-id";
const LAST_EVENT: &str = "last-event-id";

fn accepted() -> HeaderValue {
    HeaderValue::from_static("text/event-stream, application/json")
}

/// Why an exchange gave no response. Its text says nothing of the exchange, since
/// the SDK may log it.
#[derive(Debug, thiserror::Error)]
pub(super) enum HttpFailure {
    /// The exchange's transport failed where it was sent from.
    #[error("MCP HTTP exchange failed")]
    Interrupted(Fault),
    /// What else kept the response, as the server's startup or call reports it.
    #[error(transparent)]
    Failed(McpError),
}

pub(super) type HttpError = StreamableHttpError<HttpFailure>;

fn failed(error: McpError) -> HttpError {
    StreamableHttpError::Client(HttpFailure::Failed(error))
}

#[derive(Debug, PartialEq, Eq)]
enum ContentType {
    Json,
    Sse,
}

impl ContentType {
    fn parse(header: &HeaderValue) -> Option<Self> {
        let essence = header
            .as_bytes()
            .split(|byte| *byte == b';')
            .next()?
            .trim_ascii();
        if essence.eq_ignore_ascii_case(b"application/json") {
            Some(Self::Json)
        } else if essence.eq_ignore_ascii_case(b"text/event-stream") {
            Some(Self::Sse)
        } else {
            None
        }
    }
}

/// A response as its exchange sent its head, with its body still arriving.
struct Response {
    status: StatusCode,
    headers: HeaderMap,
    /// The body's length, where the response fixes it.
    length: Option<u64>,
    body: BoxStream<'static, io::Result<Bytes>>,
}

impl Response {
    fn status_error(&self) -> Option<HttpError> {
        let error = self.status.is_client_error() || self.status.is_server_error();
        error.then(|| failed(McpError::HttpStatus(self.status.as_u16())))
    }

    fn header(&self, name: impl header::AsHeaderName) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }
}

/// The rest of `running`'s response: its body as it arrives. Dropping it ends the
/// exchange.
fn body(running: Running<Exchange, RemoteError>) -> BoxStream<'static, io::Result<Bytes>> {
    futures_util::stream::unfold(Some(running), |running| async move {
        let mut running = running?;
        match running.event().await {
            Some(ExchangeEvent::Body(bytes)) => Some((Ok(Bytes::from(bytes)), Some(running))),
            Some(ExchangeEvent::Head(_)) => Some((Err(io::ErrorKind::InvalidData.into()), None)),
            None => match running.end().await {
                Ok(Ok(())) => None,
                // Its cause can hold nothing a body's reader may show.
                _ => Some((Err(io::ErrorKind::UnexpectedEof.into()), None)),
            },
        }
    })
    .boxed()
}

#[derive(Clone)]
pub(super) struct RootHttp {
    /// Where the server is called from: the session's root, or this process.
    pub(super) root: RootMachine,
    /// The server's configured headers, whose values are read where it is called from.
    pub(super) headers: ConfiguredHeaders,
    /// How long a POST has, its response's body included.
    pub(super) timeout: Duration,
}

impl RootHttp {
    /// The headers a request carries beside the protocol's own: the token rmcp holds
    /// and the headers it adds. None of them, nor a configured one, may be one the
    /// protocol sets.
    fn headers(
        &self,
        token: Option<String>,
        added: HashMap<HeaderName, HeaderValue>,
    ) -> Result<HeaderMap, HttpError> {
        let reserved =
            |name: &&HeaderName| matches!(name.as_str(), "accept" | SESSION | LAST_EVENT);
        let configured = self.headers.iter().map(|(name, _)| name);
        if let Some(name) = added.keys().chain(configured).find(reserved) {
            return Err(StreamableHttpError::ReservedHeaderConflict(
                name.to_string(),
            ));
        }
        let mut headers = HeaderMap::new();
        if let Some(token) = token {
            let mut bearer = header_value(&format!("Bearer {token}"))?;
            bearer.set_sensitive(true);
            headers.append(header::AUTHORIZATION, bearer);
        }
        for (name, value) in added {
            headers.append(name, value);
        }
        Ok(headers)
    }

    /// Send `method` to `uri` from where the server is called, with `headers` and the
    /// configured ones: the response, once its head arrived.
    async fn exchange(
        &self,
        method: Method,
        uri: &str,
        headers: HeaderMap,
        body: Option<Vec<u8>>,
        timeout: Option<Duration>,
    ) -> Result<Response, HttpError> {
        let configured = self.headers.iter();
        let exchange = Exchange {
            method: HttpMethod(method),
            url: Endpoint::parse(uri).ok_or_else(|| failed(McpError::Transport))?,
            headers: Headers(headers),
            credentials: configured
                .map(|(name, credential)| (HeaderLabel(name.clone()), credential.clone()))
                .collect(),
            body,
            connect_timeout: CONNECT_TIMEOUT,
            timeout,
        };
        let lost = |error: RemoteError| failed(McpError::Root(error.into()));
        let mut running = self
            .root
            .run(exchange, Caller::Session)
            .await
            .map_err(lost)?;
        let Some(ExchangeEvent::Head(head)) = running.event().await else {
            return Err(match running.end().await {
                Err(error) => lost(error),
                Ok(Err(error)) => StreamableHttpError::Client(Self::failure(error)),
                Ok(Ok(())) => failed(McpError::UnexpectedResponse),
            });
        };
        let status = StatusCode::from_u16(head.status);
        Ok(Response {
            status: status.map_err(|_| failed(McpError::UnexpectedResponse))?,
            headers: head.headers.0,
            length: head.length,
            body: self::body(running),
        })
    }

    fn failure(error: ExchangeError) -> HttpFailure {
        match error {
            ExchangeError::Unanswered(fault) | ExchangeError::Cut(fault) => {
                HttpFailure::Interrupted(fault)
            }
            ExchangeError::Client => HttpFailure::Failed(McpError::Transport),
            ExchangeError::Credential { header, problem } => {
                let problem = match problem {
                    CredentialProblem::Unreadable(error) => ValueProblem::Unreadable(error),
                    CredentialProblem::NotHeaderValue => ValueProblem::InvalidHeaderValue,
                };
                let field = ValueField::Header(header.0);
                HttpFailure::Failed(McpError::Header(ValueError { field, problem }))
            }
        }
    }
}

fn header_value(text: &str) -> Result<HeaderValue, HttpError> {
    HeaderValue::from_str(text).map_err(|_| failed(McpError::Transport))
}

pub(super) fn bounded_bytes<S, B, E>(
    stream: S,
    limit: usize,
) -> impl Stream<Item = Result<B, io::Error>>
where
    S: Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::error::Error + Send + Sync + 'static,
{
    futures_util::stream::try_unfold((stream, limit), |(mut stream, left)| async move {
        let Some(chunk) = stream.next().await else {
            return Ok(None);
        };
        let chunk = chunk.map_err(io::Error::other)?;
        let remaining = left
            .checked_sub(chunk.as_ref().len())
            .ok_or_else(|| io::Error::other("MCP HTTP response byte limit exceeded"))?;
        Ok(Some((chunk, (stream, remaining))))
    })
}

/// How much of the event a stream is sending its parser retains: its lines, but
/// for comments, each with the newline that joins it to the next.
#[derive(Default)]
struct EventSize {
    retained: usize,
    line: usize,
    comment: bool,
    after_return: bool,
}

impl EventSize {
    /// Count `chunk`: whether the event it continues still fits `limit` bytes.
    fn fits(&mut self, chunk: &[u8], limit: usize) -> bool {
        for &byte in chunk {
            let after_return = std::mem::take(&mut self.after_return);
            match byte {
                b'\n' if after_return => continue,
                b'\r' | b'\n' => {
                    // A blank line ends the event.
                    self.retained = match self.line {
                        0 => 0,
                        _ if self.comment => self.retained,
                        line => self.retained + line + 1,
                    };
                    (self.line, self.comment) = (0, false);
                    self.after_return = byte == b'\r';
                }
                _ => {
                    self.comment = match self.line {
                        0 => byte == b':',
                        _ => self.comment,
                    };
                    self.line += 1;
                }
            }
            if self.retained + self.line > limit {
                return false;
            }
        }
        true
    }
}

/// The events of `body`, failing at one of more than `limit` bytes before it is
/// parsed.
fn bounded_events(
    body: BoxStream<'static, io::Result<Bytes>>,
    limit: usize,
) -> BoxStream<'static, Result<sse_stream::Sse, sse_stream::Error>> {
    let state = (body, EventSize::default());
    let bytes = futures_util::stream::try_unfold(state, move |(mut body, mut size)| async move {
        let Some(chunk) = body.next().await else {
            return Ok(None);
        };
        let chunk = chunk?;
        match size.fits(&chunk, limit) {
            true => Ok(Some((chunk, (body, size)))),
            false => Err(io::Error::other("MCP SSE event byte limit exceeded")),
        }
    });
    sse_stream::SseStream::from_bytes_stream(Box::pin(bytes)).boxed()
}

fn body_error() -> HttpError {
    // Never include an untrusted response body (potentially secrets) in errors.
    StreamableHttpError::UnexpectedServerResponse(
        "MCP HTTP body unreadable or byte limit exceeded".into(),
    )
}

// rmcp's own adapter bounds SSE events, but collects JSON/error bodies without a
// limit. Own the POST parser so every body is bounded BEFORE parsing.
async fn parse_post_response(
    response: Response,
    message: &ClientJsonRpcMessage,
    session_attached: bool,
) -> Result<StreamableHttpPostResponse, HttpError> {
    let status = response.status;
    if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT) {
        return Ok(StreamableHttpPostResponse::Accepted);
    }
    if status == StatusCode::NOT_FOUND && session_attached {
        return Err(StreamableHttpError::SessionExpired);
    }
    // Authentication failures must never enter legacy discovery fallback.
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Err(failed(McpError::HttpStatus(status.as_u16())));
    }
    let status_error = response.status_error();
    let content_type = response
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(ContentType::parse);
    let session = response.header(SESSION).map(str::to_owned);
    if status.is_success()
        && response.length == Some(0)
        && !matches!(message, ClientJsonRpcMessage::Request(_))
    {
        return Ok(StreamableHttpPostResponse::Accepted);
    }
    if status.is_success() && content_type == Some(ContentType::Sse) {
        // Deliberately cap the entire POST stream, including comments and
        // progress events. This also bounds each raw event before parsing.
        let bytes = bounded_bytes(response.body, MAX_MESSAGE_BYTES);
        let events = sse_stream::SseStream::from_bytes_stream(bytes).boxed();
        return Ok(StreamableHttpPostResponse::Sse(events, session));
    }
    if response
        .length
        .is_some_and(|n| n > MAX_MESSAGE_BYTES as u64)
    {
        return Err(body_error());
    }
    let body = bounded_bytes(response.body, MAX_MESSAGE_BYTES)
        .try_fold(Vec::new(), |mut body, chunk| async move {
            body.extend_from_slice(&chunk);
            Ok(body)
        })
        .await
        .map_err(|_| body_error())?;
    if content_type == Some(ContentType::Json) {
        let parsed = serde_json::from_slice::<ServerJsonRpcMessage>(&body);
        match parsed {
            Ok(message) if status.is_success() || matches!(message, JsonRpcMessage::Error(_)) => {
                return Ok(StreamableHttpPostResponse::Json(message, session));
            }
            _ => {}
        }
    }
    // rmcp 3.2 probes server/discover before initializing older servers.
    // Retain its legacy 4xx fallback, without copying raw response text.
    if !session_attached
        && status.is_client_error()
        && let ClientJsonRpcMessage::Request(request) = message
        && matches!(request.request, ClientRequest::DiscoverRequest(_))
    {
        return Ok(StreamableHttpPostResponse::Json(
            ServerJsonRpcMessage::error(
                ErrorData::invalid_request(
                    format!("server/discover rejected with HTTP {status}"),
                    None,
                ),
                Some(request.id.clone()),
            ),
            None,
        ));
    }
    Err(status_error.unwrap_or_else(|| {
        StreamableHttpError::UnexpectedServerResponse("invalid MCP HTTP response".into())
    }))
}

impl StreamableHttpClient for RootHttp {
    type Error = HttpFailure;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        let mut headers = self.headers(auth_header, custom_headers)?;
        headers.append(header::ACCEPT, accepted());
        let attached = session_id.is_some();
        if let Some(session) = session_id {
            headers.append(SESSION, header_value(&session)?);
        }
        let typed = |name: &HeaderName| *name == header::CONTENT_TYPE;
        if !headers.keys().any(typed) && !self.headers.iter().any(|(name, _)| typed(name)) {
            let json = HeaderValue::from_static("application/json");
            headers.append(header::CONTENT_TYPE, json);
        }
        let body = Some(serde_json::to_vec(&message)?);
        let sent = self.exchange(Method::POST, &uri, headers, body, Some(self.timeout));
        parse_post_response(sent.await?, &message, attached).await
    }

    // rmcp opens this stream in a task that close aborts, and never reconnects, so
    // only the raw event size needs bounding here.
    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<sse_stream::Sse, sse_stream::Error>>, HttpError> {
        let mut headers = self.headers(auth_header, custom_headers)?;
        headers.append(header::ACCEPT, accepted());
        if let Some(session) = session_id {
            headers.append(SESSION, header_value(&session)?);
        }
        if let Some(event) = last_event_id {
            headers.append(LAST_EVENT, header_value(&event)?);
        }
        let sent = self.exchange(Method::GET, &uri, headers, None, None);
        let response = sent.await?;
        let status = response.status;
        if status == StatusCode::METHOD_NOT_ALLOWED {
            return Err(StreamableHttpError::ServerDoesNotSupportSse);
        }
        let challenged = matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN);
        if challenged && let Some(challenge) = response.headers.get(header::WWW_AUTHENTICATE) {
            let Ok(challenge) = challenge.to_str().map(str::to_owned) else {
                let invalid = "invalid www-authenticate header value";
                return Err(StreamableHttpError::UnexpectedServerResponse(
                    invalid.into(),
                ));
            };
            return Err(match status {
                StatusCode::UNAUTHORIZED => {
                    StreamableHttpError::AuthRequired(AuthRequiredError::new(challenge))
                }
                _ => StreamableHttpError::InsufficientScope(InsufficientScopeError::new(
                    challenge, None,
                )),
            });
        }
        if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            let retry_after = response.header(header::RETRY_AFTER).map(str::to_owned);
            return Err(HttpStatusError::new(status.as_u16(), retry_after).into());
        }
        if let Some(error) = response.status_error() {
            return Err(error);
        }
        let content_type = response.headers.get(header::CONTENT_TYPE);
        if content_type.and_then(ContentType::parse).is_none() {
            let kind = content_type.map(|kind| String::from_utf8_lossy(kind.as_bytes()).into());
            return Err(StreamableHttpError::UnexpectedContentType(kind));
        }
        Ok(bounded_events(response.body, MAX_MESSAGE_BYTES))
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), HttpError> {
        let mut headers = self.headers(auth_header, custom_headers)?;
        headers.append(SESSION, header_value(&session_id)?);
        let sent = self.exchange(Method::DELETE, &uri, headers, None, None);
        let response = sent.await?;
        // A server need not let a session be deleted.
        match response.status_error() {
            Some(error) if response.status != StatusCode::METHOD_NOT_ALLOWED => Err(error),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::mcp::config::{McpConnection, McpServerConfig, Placed};
    use crate::tests::bounded;
    use std::assert_matches;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A client whose exchanges run on this process's machine, sending `headers`.
    pub(in crate::mcp) fn client(headers: ConfiguredHeaders) -> RootHttp {
        let local = skyhook_worker::local::Local::new(std::env::temp_dir());
        RootHttp {
            root: local.into(),
            headers,
            // Never fires on its own; a test expires it or `bounded` guards the call.
            timeout: Duration::from_secs(3600),
        }
    }

    fn ping_message() -> ClientJsonRpcMessage {
        serde_json::from_value(serde_json::json!({"jsonrpc":"2.0", "id":1, "method":"ping"}))
            .unwrap()
    }

    /// A server's configured headers are read where its requests are sent, as each
    /// is: a literal as written and what a command prints reach the server, and a
    /// missing environment value refuses the request, naming the header.
    #[tokio::test]
    async fn configured_headers_are_read_on_the_root_as_a_request_is_sent() {
        let configured = |headers: &str| -> ConfiguredHeaders {
            let text = format!(
                "transport: streamable_http\nurl: http://localhost:1/mcp\nheaders: {{{headers}}}"
            );
            let config: McpServerConfig = skyhook_config::yaml::parse(&text).unwrap();
            match config.connection() {
                Placed::Rooted(McpConnection::StreamableHttp { endpoint, .. }) => {
                    endpoint.headers.clone()
                }
                _ => unreachable!("a root's HTTP server"),
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = crate::tests::read_request(&mut socket).await;
            let accepted = crate::tests::reply("202 Accepted", "", "");
            socket.write_all(accepted.as_bytes()).await.unwrap();
            request
        });
        let read = configured("x-literal: plain, x-command: {command: 'printf made'}");
        let post = |headers| {
            let (client, uri) = (client(headers), uri.clone());
            async move {
                let post = client.post_message(uri, ping_message(), None, None, HashMap::new());
                bounded(post).await
            }
        };
        assert_matches!(post(read).await, Ok(StreamableHttpPostResponse::Accepted));
        let request = bounded(server).await.unwrap();
        let sent = |name| crate::tests::header_values(&request, name);
        assert_eq!(
            (sent("x-literal"), sent("x-command")),
            (vec!["plain".to_owned()], vec!["made".to_owned()])
        );
        let missing = configured("x-missing: {env: SKYHOOK_MCP_TEST_UNSET_47213}");
        assert_matches!(
            post(missing).await,
            Err(StreamableHttpError::Client(HttpFailure::Failed(McpError::Header(error))))
                if error.field == ValueField::Header(HeaderName::from_static("x-missing"))
        );
    }

    #[tokio::test]
    async fn raw_http_limit_counts_across_chunks_and_allows_exact_limit() {
        for (limit, accepted) in [(4, true), (3, false)] {
            let chunks = futures_util::stream::iter([
                Ok::<_, io::Error>(b"ab".to_vec()),
                Ok(b"cd".to_vec()),
            ]);
            let collected = bounded_bytes(chunks, limit).try_collect::<Vec<_>>().await;
            assert_eq!(
                collected.map(|chunks| chunks.len()).ok(),
                accepted.then_some(2)
            );
        }
    }

    // Chunked encoding exercises the streaming response path without Content-Length.
    pub(in crate::mcp) async fn http_fixture(
        status: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> (Arc<str>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
        let headers = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
            body.len()
        );
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            // Early rejection may close the connection while we're writing.
            if socket.write_all(headers.as_bytes()).await.is_ok()
                && socket.write_all(&body).await.is_ok()
            {
                let _ = socket.write_all(b"\r\n0\r\n\r\n").await;
            }
        });
        (uri, server)
    }

    #[test]
    fn accepted_content_types_match_the_whole_mime_essence() {
        for (name, kind) in [
            ("application/json", ContentType::Json),
            ("text/event-stream", ContentType::Sse),
        ] {
            for suffix in ["", "; charset=utf-8", " ;p=v"] {
                let value = format!("{}{suffix}", name.to_ascii_uppercase());
                assert_eq!(
                    ContentType::parse(&HeaderValue::from_str(&value).unwrap()).as_ref(),
                    Some(&kind)
                );
            }
            let extra = HeaderValue::from_str(&format!("{name}x; charset=utf-8")).unwrap();
            assert_eq!(ContentType::parse(&extra), None);
        }
    }

    #[tokio::test]
    async fn http_bodies_are_bounded_before_parsing() {
        // One unknown-length response chunk, rejected before either POST parser
        // reads it. The same allocation backs both streams.
        let oversized = Bytes::from(vec![0; MAX_MESSAGE_BYTES + 1]);
        let response = |kind| Response {
            status: StatusCode::OK,
            headers: HeaderMap::from_iter([(header::CONTENT_TYPE, HeaderValue::from_static(kind))]),
            length: None,
            body: futures_util::stream::iter([Ok(oversized.clone())]).boxed(),
        };
        let ping = ping_message();
        let json = parse_post_response(response("application/json"), &ping, false).await;
        assert_matches!(json, Err(StreamableHttpError::UnexpectedServerResponse(text))
            if text.contains("byte limit"));
        let sse = parse_post_response(response("text/event-stream"), &ping, false).await;
        let StreamableHttpPostResponse::Sse(mut stream, _) = sse.unwrap() else {
            panic!("expected POST event stream");
        };
        assert!(stream.next().await.unwrap().is_err());

        // GET limits each event, not the stream. An exact fit ends across a
        // split CRLF, then an unterminated event exceeds the cap mid-line.
        let chunks =
            ["data: a\r", "\n\r\ndata: b", "cd"].map(|s| Ok(Bytes::from_static(s.as_bytes())));
        let mut events = bounded_events(futures_util::stream::iter(chunks).boxed(), 8);
        assert_eq!(
            events.next().await.unwrap().unwrap().data.as_deref(),
            Some("a")
        );
        assert!(events.next().await.unwrap().is_err());
    }

    #[tokio::test]
    async fn chunked_http_delivers_json_and_post_and_get_events() {
        let client = client(Default::default());
        let json = br#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_vec();
        let (uri, server) = http_fixture("200 OK", "application/json", json).await;
        let post = client.post_message(uri, ping_message(), None, None, HashMap::new());
        assert_matches!(
            bounded(post).await,
            Ok(StreamableHttpPostResponse::Json(..))
        );
        bounded(server).await.unwrap();

        for get in [false, true] {
            let body = b"data: hello\n\n".to_vec();
            let (uri, server) = http_fixture("200 OK", "text/event-stream", body).await;
            let mut stream = if get {
                bounded(client.get_stream(uri, None, None, None, HashMap::new()))
                    .await
                    .unwrap()
            } else {
                let post = client.post_message(uri, ping_message(), None, None, HashMap::new());
                let StreamableHttpPostResponse::Sse(stream, _) = bounded(post).await.unwrap()
                else {
                    panic!("expected POST event stream");
                };
                stream
            };
            let event = bounded(stream.next()).await.unwrap().unwrap();
            assert_eq!(event.data.as_deref(), Some("hello"));
            bounded(server).await.unwrap();
        }
    }

    #[tokio::test]
    async fn http_post_has_a_transport_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
        let (accepted, connected) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            accepted.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        let client = client(Default::default());
        let post = client.post_message(uri, ping_message(), None, None, HashMap::new());
        let (result, _) = crate::tests::expire(post, connected, client.timeout).await;
        assert_matches!(
            result,
            Err(StreamableHttpError::Client(HttpFailure::Interrupted(
                Fault::RequestTimeout
            )))
        );
        server.abort();
        let _ = server.await;
    }
}
