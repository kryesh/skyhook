//! How a peer reaches its server: a WebSocket to the endpoint of each connection's
//! purpose, over TLS for an `https` server, and through an HTTP proxy's tunnel where
//! the peer's environment names a proxy for the server. The handshake and a proxy's
//! tunnel request each send [`skyhook_base::USER_AGENT`].

use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
};

use bytes::Bytes;
use futures_util::{FutureExt as _, Sink, Stream, StreamExt as _};
use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use rustls::RootCertStore;
use skyhook_base::{USER_AGENT, limits::MESSAGE_BYTES};
use skyhook_worker::tls;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    net::TcpStream,
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{
        self, Message,
        client::IntoClientRequest as _,
        http::{HeaderValue, header},
        protocol::WebSocketConfig,
    },
};

use crate::{
    endpoint::{Purpose, ServerUrl},
    socket::{Heard, Sent, Socket},
};

pub trait Dial: Sync {
    type Socket: Socket;

    /// A socket to `server`'s endpoint for `purpose`, on which the server begins the
    /// handshake.
    fn dial(
        &self,
        server: &ServerUrl,
        purpose: Purpose,
    ) -> impl Future<Output = io::Result<Self::Socket>> + Send;
}

/// Dials WebSockets, with the TLS every Skyhook client uses.
pub struct WebSocket {
    tls: Connector,
    proxies: Matcher,
}

/// A dialer that reaches a server through the proxy this process's environment names
/// for it, as curl reads `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and `NO_PROXY`.
impl Default for WebSocket {
    fn default() -> Self {
        Self::new(tls::trusted().clone(), Matcher::from_env())
    }
}

impl WebSocket {
    fn new(roots: RootCertStore, proxies: Matcher) -> Self {
        let mut config = tls::client_config(roots);
        // A WebSocket is opened by an HTTP/1.1 exchange.
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let tls = Connector::Rustls(Arc::new(config));
        Self { tls, proxies }
    }

    async fn reach(&self, server: &ServerUrl) -> io::Result<TcpStream> {
        let (host, port) = server.address();
        let uri = server.as_str().parse().ok();
        let Some(proxy) = uri.and_then(|uri| self.proxies.intercept(&uri)) else {
            return connect(host, port).await;
        };
        let uri = proxy.uri();
        let (Some("http"), Some(proxy_host)) = (uri.scheme_str(), uri.host()) else {
            let unsupported = "the proxy for the server is not an HTTP proxy";
            return Err(io::Error::new(io::ErrorKind::Unsupported, unsupported));
        };
        let mut stream = connect(proxy_host, uri.port_u16().unwrap_or(80)).await?;
        tunnel(&mut stream, &format!("{host}:{port}"), &proxy).await?;
        Ok(stream)
    }
}

/// A TCP connection to `host`, a name or an address as a URL writes it.
async fn connect(host: &str, port: u16) -> io::Result<TcpStream> {
    let bare = host.strip_prefix('[').and_then(|v6| v6.strip_suffix(']'));
    let stream = TcpStream::connect((bare.unwrap_or(host), port)).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// The most of a proxy's answer that is read.
const ANSWER_BYTES: usize = 8 * 1024;

/// Ask the proxy on `stream` for a tunnel to `authority`, the server's host and port.
/// Once it has agreed, the stream is a connection to the server.
async fn tunnel(stream: &mut TcpStream, authority: &str, proxy: &Intercept) -> io::Result<()> {
    let mut request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nUser-Agent: {USER_AGENT}\r\n"
    )
    .into_bytes();
    if let Some(credentials) = proxy.basic_auth() {
        request.extend_from_slice(b"Proxy-Authorization: ");
        request.extend_from_slice(credentials.as_bytes());
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"\r\n");
    stream.write_all(&request).await?;
    answer(stream).await
}

async fn answer(stream: &mut TcpStream) -> io::Result<()> {
    let mut answer = vec![0; ANSWER_BYTES];
    let mut used: usize = 0;
    loop {
        if used == ANSWER_BYTES {
            return Err(io::Error::other("the proxy's answer is too long"));
        }
        // Consume only the head. The tunnel may already have bytes in the same packet,
        // and the delimiter may have begun in the previous read.
        let read = stream.peek(&mut answer[used..]).await?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let from = used.saturating_sub(3);
        let end = answer[from..used + read]
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|offset| from + offset + 4);
        let until = end.unwrap_or(used + read);
        stream.read_exact(&mut answer[used..until]).await?;
        if end.is_some() {
            break;
        }
        used = until;
    }
    let line = answer.split(|byte| *byte == b'\r').next();
    let line = line.unwrap_or_default();
    // Any status of the 200s agrees to the tunnel.
    if let Some([b'2', _, _]) = line.split(|byte| *byte == b' ').nth(1) {
        return Ok(());
    }
    let line = String::from_utf8_lossy(line);
    Err(io::Error::other(format!(
        "the proxy did not open a tunnel to the server: {line}"
    )))
}

impl Dial for WebSocket {
    type Socket = Tungstenite<MaybeTlsStream<TcpStream>>;

    async fn dial(&self, server: &ServerUrl, purpose: Purpose) -> io::Result<Self::Socket> {
        let limits = WebSocketConfig::default()
            .max_message_size(Some(MESSAGE_BYTES))
            .max_frame_size(Some(MESSAGE_BYTES));
        let url = server.endpoint(purpose);
        let mut request = url.as_str().into_client_request().map_err(failed)?;
        let agent = HeaderValue::from_static(USER_AGENT);
        request.headers_mut().insert(header::USER_AGENT, agent);
        let stream = self.reach(server).await?;
        let connector = Some(self.tls.clone());
        let dialed = client_async_tls_with_config(request, stream, Some(limits), connector);
        let (socket, _response) = dialed.await.map_err(failed)?;
        Ok(Tungstenite::new(socket))
    }
}

/// What a socket's failure fails its reader with: a peer gone without a close is its
/// connection reset, as the system tells one.
fn failed(error: tungstenite::Error) -> io::Error {
    use tungstenite::error::ProtocolError::ResetWithoutClosingHandshake;
    match error {
        tungstenite::Error::Io(error) => error,
        tungstenite::Error::Protocol(ResetWithoutClosingHandshake) => {
            io::ErrorKind::ConnectionReset.into()
        }
        error => io::Error::other(error),
    }
}

/// A tungstenite WebSocket as a link's [`Socket`]. However its connection ends, it is
/// closed as WebSockets are as it goes, as far as its socket takes the close at once:
/// nothing waits on a peer that reads nothing.
pub struct Tungstenite<T: AsyncRead + AsyncWrite + Unpin> {
    socket: WebSocketStream<T>,
    /// Whether its reads have ended.
    closed: bool,
    ending: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl<T: AsyncRead + AsyncWrite + Unpin> Drop for Tungstenite<T> {
    fn drop(&mut self) {
        let _ = self.socket.close(None).now_or_never();
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin> Tungstenite<T> {
    /// `socket`, either end of a WebSocket, as a link uses it.
    pub fn new(socket: WebSocketStream<T>) -> Self {
        Self::ending(socket, std::future::pending())
    }

    /// `socket`, whose reads end once `ending` completes, as though the other end had
    /// closed it: whatever serves it then closes it while it can still send a close.
    pub fn ending(
        socket: WebSocketStream<T>,
        ending: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        let (closed, ending) = (false, Box::pin(ending));
        Self {
            socket,
            closed,
            ending,
        }
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin> Stream for Tungstenite<T> {
    type Item = io::Result<Heard>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.closed || self.ending.as_mut().poll(cx).is_ready() {
            self.closed = true;
            return Poll::Ready(None);
        }
        Poll::Ready(match ready!(self.socket.poll_next_unpin(cx)) {
            Some(Ok(Message::Binary(bytes))) => Some(Ok(Heard::Binary(bytes))),
            // The close is the end, however the connection under it ends after it: not
            // every TLS end says that it is closing. The socket answers the close when
            // it is next flushed, which is now if it can be.
            Some(Ok(Message::Close(_))) => {
                let _ = Pin::new(&mut self.socket).poll_flush(cx);
                self.closed = true;
                None
            }
            None => {
                self.closed = true;
                None
            }
            // A ping, which the socket answers by itself, or the answer to one.
            Some(Ok(_)) => Some(Ok(Heard::Alive)),
            Some(Err(error)) => Some(Err(failed(error))),
        })
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin> Sink<Sent> for Tungstenite<T> {
    type Error = io::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_ready(cx).map_err(failed)
    }

    fn start_send(mut self: Pin<&mut Self>, sent: Sent) -> io::Result<()> {
        let message = match sent {
            Sent::Binary(bytes) => Message::Binary(bytes),
            Sent::Ping => Message::Ping(Bytes::new()),
        };
        Pin::new(&mut self.socket)
            .start_send(message)
            .map_err(failed)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx).map_err(failed)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_close(cx).map_err(failed)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use futures_util::SinkExt as _;
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use tokio::{net::TcpListener, sync::mpsc};
    use tokio_tungstenite::tungstenite::handshake::server::Request;
    use tokio_util::either::Either;

    use super::*;
    use crate::{socket::receive, tests::bounded};

    async fn listen() -> (TcpListener, SocketAddr) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        (listener, address)
    }

    /// An HTTP proxy that gives `answer` to each request for a tunnel and, where that
    /// agrees to one, carries the tunnel's bytes to the server the request names and
    /// back: its address, and the requests it read.
    async fn proxy(answer: &'static str) -> (SocketAddr, mpsc::UnboundedReceiver<String>) {
        let (listener, address) = listen().await;
        let (asked, requests) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (mut peer, _) = listener.accept().await.unwrap();
                peer.set_nodelay(true).unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(peer.read_u8().await.unwrap());
                }
                let request = String::from_utf8(request).unwrap();
                let server = request.split(' ').nth(1).unwrap().to_owned();
                let _ = asked.send(request);
                peer.write_all(answer.as_bytes()).await.unwrap();
                if answer.contains(" 200 ") {
                    let mut server = TcpStream::connect(server).await.unwrap();
                    server.set_nodelay(true).unwrap();
                    tokio::spawn(async move {
                        tokio::io::copy_bidirectional(&mut peer, &mut server).await
                    });
                }
            }
        });
        (address, requests)
    }

    /// The dialer reaches a server without TLS and with it, where it agrees on HTTP/1.1
    /// with a front that would rather speak HTTP/2, both directly and through the
    /// tunnel of a proxy, which it asks for one with the credentials it was given. The
    /// handshake and the tunnel's request each say they are Skyhook's. A
    /// ping is heard at the server and its answer at the dialer, a message of the
    /// largest size a link sends crosses both ways, and the server's close ends the
    /// socket.
    #[tokio::test]
    async fn the_dialer_reaches_an_endpoint_with_and_without_tls() {
        let certificate = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let key = PrivatePkcs8KeyDer::from(certificate.signing_key.serialize_der());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.cert.der().clone()], key.into())
            .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let (proxy, mut tunnels) = proxy("HTTP/1.1 200 Connection established\r\n\r\n").await;
        let roots = || tls::roots([certificate.cert.der().clone()]);
        let through = Matcher::builder().all(format!("http://user:secret@{proxy}"));
        let direct = WebSocket::new(roots(), Matcher::builder().build());
        let tunnelling = WebSocket::new(roots(), through.build());
        let http1 = Some(&b"http/1.1"[..]);
        for (scheme, agreed, tunnelled) in [
            ("https", http1, false),
            ("http", None, false),
            ("https", http1, true),
            ("http", None, true),
        ] {
            let dialer = if tunnelled { &tunnelling } else { &direct };
            let (listener, address) = listen().await;
            let server: ServerUrl = format!("{scheme}://{address}").parse().unwrap();
            let acceptor = (scheme == "https").then(|| acceptor.clone());
            let serving = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                stream.set_nodelay(true).unwrap();
                let stream = match acceptor {
                    Some(acceptor) => Either::Left(acceptor.accept(stream).await.unwrap()),
                    None => Either::Right(stream),
                };
                let protocol = match &stream {
                    Either::Left(stream) => stream.get_ref().1.alpn_protocol(),
                    Either::Right(_) => None,
                };
                let protocol = protocol.map(<[u8]>::to_vec);
                let mut agent = None;
                let named = |request: &Request, response| {
                    agent = request.headers().get(header::USER_AGENT).cloned();
                    Ok(response)
                };
                let socket = tokio_tungstenite::accept_hdr_async(stream, named);
                let mut socket = Tungstenite::new(socket.await.unwrap());
                let ping = socket.next().await.unwrap().unwrap();
                let message = receive(&mut socket).await.unwrap();
                socket.send(Sent::Binary(message)).await.unwrap();
                socket.close().await.unwrap();
                assert!(socket.next().await.is_none());
                (protocol, ping, agent)
            });
            let mut socket = bounded(dialer.dial(&server, Purpose::Stream))
                .await
                .unwrap();
            let message = Bytes::from(vec![7; MESSAGE_BYTES]);
            socket.send(Sent::Ping).await.unwrap();
            socket.send(Sent::Binary(message.clone())).await.unwrap();
            let answer = bounded(socket.next()).await.unwrap().unwrap();
            let echo = bounded(socket.next()).await.unwrap().unwrap();
            assert_eq!((answer, echo), (Heard::Alive, Heard::Binary(message)));
            let ended = bounded(socket.next()).await;
            assert!(ended.is_none(), "{scheme}: {ended:?}");
            let (protocol, ping, agent) = bounded(serving).await.unwrap();
            assert_eq!((protocol.as_deref(), ping), (agreed, Heard::Alive));
            assert_eq!(agent, Some(HeaderValue::from_static(USER_AGENT)));
            let asked = format!(
                "CONNECT {address} HTTP/1.1\r\nHost: {address}\r\nUser-Agent: {USER_AGENT}\r\n\
                 Proxy-Authorization: Basic dXNlcjpzZWNyZXQ=\r\n\r\n"
            );
            assert_eq!(tunnels.try_recv().ok(), tunnelled.then_some(asked));
        }
    }

    /// The limit ends at the delimiter, even when the first bytes of the tunnel
    /// arrive with the answer.
    #[tokio::test]
    async fn a_proxy_answer_ends_where_the_tunnel_begins() {
        let (listener, address) = listen().await;
        for size in [64, ANSWER_BYTES, ANSWER_BYTES + 1] {
            let mut reader = TcpStream::connect(address).await.unwrap();
            let (mut writer, _) = listener.accept().await.unwrap();
            let mut head = b"HTTP/1.1 200 OK\r\nX: ".to_vec();
            head.resize(size - 4, b'x');
            head.extend_from_slice(b"\r\n\r\nfirst");
            writer.write_all(&head).await.unwrap();
            let agreed = bounded(answer(&mut reader)).await;
            if size > ANSWER_BYTES {
                assert!(agreed.is_err());
            } else {
                agreed.unwrap();
                let mut first = [0; 5];
                bounded(reader.read_exact(&mut first)).await.unwrap();
                assert_eq!(&first, b"first");
            }
        }
    }

    /// A proxy that does not agree to a tunnel fails the dial with its answer, and a
    /// server the proxy rules exempt is dialed without the proxy.
    #[tokio::test]
    async fn a_refused_tunnel_fails_the_dial_and_an_exempt_server_needs_none() {
        let (proxy, _tunnels) = proxy("HTTP/1.1 407 Proxy Authentication Required\r\n\r\n").await;
        let (listener, address) = listen().await;
        let server: ServerUrl = format!("http://{address}").parse().unwrap();
        let dialer = |exempt: &str| {
            let rules = Matcher::builder().http(format!("http://{proxy}"));
            WebSocket::new(tls::roots([]), rules.no(exempt).build())
        };
        let refused = bounded(dialer("").dial(&server, Purpose::Stream)).await;
        let refused = refused.err().unwrap().to_string();
        assert!(
            refused.ends_with("407 Proxy Authentication Required"),
            "{refused}"
        );

        let accepting = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap();
        });
        let dialed = bounded(dialer("127.0.0.1").dial(&server, Purpose::Stream)).await;
        assert!(dialed.is_ok(), "{:?}", dialed.err());
        bounded(accepting).await.unwrap();
    }

    /// A socket closes as WebSockets do as it goes, so its other end reads the end of
    /// the socket rather than a connection reset. One lost without a close, as its
    /// peer's process is killed, fails as a connection reset and nothing more.
    #[tokio::test]
    async fn a_socket_closes_as_it_goes() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        for closes in [true, false] {
            let (near, far) = tokio::io::duplex(1024);
            let far = WebSocketStream::from_raw_socket(far, Role::Server, None);
            let near = WebSocketStream::from_raw_socket(near, Role::Client, None).await;
            let mut far = Tungstenite::new(far.await);
            match closes {
                true => drop(Tungstenite::new(near)),
                false => drop(near.into_inner()),
            }
            let ended = bounded(far.next()).await;
            match closes {
                true => assert!(ended.is_none(), "{ended:?}"),
                false => {
                    let lost = ended.unwrap().unwrap_err();
                    assert_eq!(lost.kind(), io::ErrorKind::ConnectionReset);
                    assert!(lost.get_ref().is_none(), "{lost}");
                }
            }
        }
    }
}
