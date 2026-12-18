//! One HTTP exchange from a root, on its network: its resolver, proxy environment and
//! trusted roots, its response sent back as it arrives.
use std::{
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use reqwest::{
    Client, Url,
    header::{HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use skyhook_base::failure::Fault;
use skyhook_worker::{
    local::{Clients, transport_error},
    op::{CHUNK_BYTES, Events, Headers, HttpMethod, Operation},
    secret::{Credential, ResolveError},
};
use tokio::sync::OnceCell;

use crate::Root;

/// Send one request and send its response back as it arrives: its head, then its
/// body. No redirect is followed, nothing is sent twice, and the request names no
/// client.
#[derive(Debug, Deserialize, Serialize)]
pub struct Exchange {
    pub method: HttpMethod,
    pub url: Endpoint,
    /// Headers sent as given.
    pub headers: Headers,
    /// Headers whose values this machine reads, each source once for its connection:
    /// a value read leaves the machine only in a request.
    pub credentials: Vec<(HeaderLabel, Credential)>,
    #[serde(with = "serde_bytes")]
    pub body: Option<Vec<u8>>,
    pub connect_timeout: Duration,
    /// The whole exchange's deadline, its response's body included, when it has one.
    pub timeout: Option<Duration>,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum ExchangeEvent {
    /// The response's status and headers, ahead of its body.
    Head(Head),
    /// The body's next bytes, decoded, as they arrived.
    Body(#[serde(with = "serde_bytes")] Vec<u8>),
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Head {
    pub status: u16,
    pub headers: Headers,
    /// The length of the body as it will be sent back, where the response fixes it.
    pub length: Option<u64>,
}

/// Where an exchange is sent: an absolute HTTP or HTTPS URL with a host.
#[derive(Clone, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct Endpoint(Url);

impl Endpoint {
    pub fn parse(text: &str) -> Option<Self> {
        let url = Url::parse(text).ok()?;
        let absolute = matches!(url.scheme(), "http" | "https") && url.host_str().is_some();
        absolute.then_some(Self(url))
    }
}

impl TryFrom<String> for Endpoint {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text).ok_or("not an absolute HTTP or HTTPS URL")
    }
}

impl From<Endpoint> for String {
    fn from(endpoint: Endpoint) -> Self {
        endpoint.0.into()
    }
}

/// A URL may hold a credential, so none of it is shown.
impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Endpoint(..)")
    }
}

/// A header's name, valid by construction.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct HeaderLabel(pub HeaderName);

impl TryFrom<String> for HeaderLabel {
    type Error = reqwest::header::InvalidHeaderName;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        HeaderName::from_bytes(name.as_bytes()).map(Self)
    }
}

impl From<HeaderLabel> for String {
    fn from(label: HeaderLabel) -> Self {
        label.0.as_str().to_owned()
    }
}

/// Why an exchange gave no response, or not all of one. Never the client's own
/// text, which can hold the URL.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum ExchangeError {
    /// A header's value could not be had here, so nothing was sent.
    Credential {
        header: HeaderLabel,
        problem: CredentialProblem,
    },
    /// No client could be built here.
    Client,
    /// The request failed before a response's head arrived.
    Unanswered(Fault),
    /// The response failed after its head.
    Cut(Fault),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum CredentialProblem {
    Unreadable(ResolveError),
    /// What was read is blank, or text no header carries.
    NotHeaderValue,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

static CLIENTS: Clients<Duration, ExchangeError> = Clients::new(client);

/// The client that gives a connection `connect_timeout` to open. It trusts what every
/// client of the worker's does and takes this machine's proxy environment.
fn client(connect_timeout: &Duration) -> Result<Client, ExchangeError> {
    let client = skyhook_worker::tls::client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(*connect_timeout)
        .build();
    client.map_err(|_| ExchangeError::Client)
}

/// The header values a root has read for its connection: what each source gave, so
/// that none is read twice.
#[derive(Default)]
pub(crate) struct HeaderValues(Mutex<Vec<(Credential, Arc<OnceCell<HeaderValue>>)>>);

impl HeaderValues {
    /// The header value `credential` gives, read the first time it is asked for. A
    /// read that fails keeps nothing, so the next reads again.
    async fn value(&self, credential: &Credential) -> Result<HeaderValue, CredentialProblem> {
        let read = {
            let mut values = lock(&self.0);
            match values.iter().find(|(source, _)| source == credential) {
                Some((_, read)) => Arc::clone(read),
                None => {
                    let read = Arc::default();
                    values.push((credential.clone(), Arc::clone(&read)));
                    read
                }
            }
        };
        read.get_or_try_init(|| read_value(credential))
            .await
            .cloned()
    }
}

/// `credential`'s value as a header's: what a command printed or a file holds without
/// the space around it, and anything not written out here marked sensitive.
async fn read_value(credential: &Credential) -> Result<HeaderValue, CredentialProblem> {
    let (text, produced) = match credential.read_now() {
        Some(read) => (read, false),
        None => (credential.resolve().await, true),
    };
    let text = text.map_err(CredentialProblem::Unreadable)?;
    let text = match produced {
        true => text.trim(),
        false => &text,
    };
    let value = (!text.trim().is_empty()).then(|| HeaderValue::from_str(text).ok());
    let mut value = value.flatten().ok_or(CredentialProblem::NotHeaderValue)?;
    value.set_sensitive(credential.literal().is_none());
    Ok(value)
}

impl Operation for Exchange {
    type On = Root;
    type Event = ExchangeEvent;
    type End = ();
    type Error = ExchangeError;

    async fn perform(
        self,
        root: &Root,
        events: Events<ExchangeEvent>,
    ) -> Result<(), ExchangeError> {
        let client = CLIENTS.client(&self.connect_timeout).await?;
        let mut request = client.request(self.method.0, self.url.0);
        for (name, value) in &self.headers.0 {
            request = request.header(name, value);
        }
        for (header, credential) in self.credentials {
            let value = match root.0.headers.value(&credential).await {
                Ok(value) => value,
                Err(problem) => return Err(ExchangeError::Credential { header, problem }),
            };
            request = request.header(header.0, value);
        }
        if let Some(timeout) = self.timeout {
            request = request.timeout(timeout);
        }
        if let Some(body) = self.body {
            request = request.body(body);
        }
        let sent = request.send().await;
        let mut response =
            sent.map_err(|error| ExchangeError::Unanswered(transport_error(error)))?;
        let head = Head {
            status: response.status().as_u16(),
            headers: Headers(response.headers().clone()),
            length: response.content_length(),
        };
        // A closed receiver means the exchange is being dropped.
        let mut taken = events.send(ExchangeEvent::Head(head)).await.is_ok();
        while taken {
            let chunk = response.chunk().await;
            let Some(chunk) = chunk.map_err(|error| ExchangeError::Cut(transport_error(error)))?
            else {
                break;
            };
            for piece in chunk.chunks(CHUNK_BYTES) {
                let body = ExchangeEvent::Body(piece.to_vec());
                taken = taken && events.send(body).await.is_ok();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::tests::{bounded, root};

    /// One request's head, and the names of its headers in order.
    async fn request(socket: &mut tokio::net::TcpStream) -> (String, Vec<String>) {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(socket.read_u8().await.unwrap());
        }
        let head = String::from_utf8(head).unwrap();
        let named = |line: &str| line.split_once(':').map(|(name, _)| name.to_owned());
        let mut names: Vec<_> = head.lines().skip(1).filter_map(named).collect();
        names.sort();
        (head, names)
    }

    /// A response's head and the body sent so far arrive while its server still holds
    /// it open. A header read from a file reaches the server, and its file is read once
    /// for the root: a later exchange sends the value though the file is gone.
    #[tokio::test]
    async fn a_response_arrives_as_it_is_sent_and_a_header_is_read_here_once() {
        let (root, directory) = root();
        let secret = directory.path().join("secret");
        std::fs::write(&secret, "from-file\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&secret, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/events", listener.local_addr().unwrap());
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let first = request(&mut socket).await;
            let opened = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                transfer-encoding: chunked\r\nconnection: close\r\n\r\n5\r\nfirst\r\n";
            socket.write_all(opened.as_bytes()).await.unwrap();
            held.await.unwrap();
            socket.write_all(b"4\r\nlast\r\n0\r\n\r\n").await.unwrap();
            let (mut socket, _) = listener.accept().await.unwrap();
            let second = request(&mut socket).await;
            let empty = "HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n";
            socket.write_all(empty.as_bytes()).await.unwrap();
            [first, second]
        });
        let exchange = || {
            let header = HeaderLabel(HeaderName::from_static("x-secret"));
            let file = skyhook_base::path::TargetPath::new(secret.to_str().unwrap());
            Exchange {
                method: HttpMethod(reqwest::Method::GET),
                url: Endpoint::parse(&url).unwrap(),
                headers: Headers::default(),
                credentials: vec![(header, Credential::File(file))],
                body: None,
                connect_timeout: Duration::from_secs(20),
                timeout: None,
            }
        };
        let mut running = root.run(exchange());
        let Some(ExchangeEvent::Head(head)) = bounded(running.event()).await else {
            panic!("expected the response's head");
        };
        assert_eq!((head.status, head.length), (200, None));
        assert_eq!(head.headers.0["content-type"], "text/event-stream");
        let body = async |running: &mut skyhook_worker::op::Running<Exchange, _>| match bounded(
            running.event(),
        )
        .await
        {
            Some(ExchangeEvent::Body(bytes)) => bytes,
            other => panic!("expected the body's next bytes, not {other:?}"),
        };
        assert_eq!(body(&mut running).await, b"first");
        release.send(()).unwrap();
        assert_eq!(body(&mut running).await, b"last");
        assert!(matches!(bounded(running.end()).await, Ok(Ok(()))));

        std::fs::remove_file(&secret).unwrap();
        let mut again = root.run(exchange());
        let Some(ExchangeEvent::Head(head)) = bounded(again.event()).await else {
            panic!("expected the second response's head");
        };
        assert_eq!(head.status, 204);
        assert!(matches!(bounded(again.end()).await, Ok(Ok(()))));
        for (head, names) in bounded(server).await.unwrap() {
            assert!(head.contains("\r\nx-secret: from-file\r\n"), "{head}");
            let sent = [
                "accept",
                "accept-encoding",
                "host",
                "user-agent",
                "x-secret",
            ];
            assert_eq!(names, sent);
        }
    }
}
