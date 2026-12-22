//! Linux installs the build its server offers independently of the link handshake.

use std::{
    cell::{Cell, RefCell},
    fs, io,
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    time::Duration,
};

use reqwest::{Client, StatusCode, header};
use rustix::fs::{Access, access};
use sha2::Digest as _;
use skyhook_base::{blocking, hex::Sha256, host::Platform};
use skyhook_link::{Identity, Refusal, ServerUrl, State, download};
use skyhook_worker::{
    fs::{AtomicWriteStage, CommitMode, PermissionPolicy, StagedWriter},
    secret::Secret,
    tls,
};
use tokio::sync::Notify;

use crate::{Config, say};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Restart;

/// Control events wake one updater, never a stream or a timer. A slow download
/// doesn't delay admission or service, and reconnects can't queue downloads behind it.
#[derive(Default)]
pub(super) struct Updates {
    peer: Option<(ServerUrl, Identity)>,
    wake: Notify,
    pending: Cell<bool>,
    link: Cell<Link>,
    token: RefCell<Option<Secret>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Link {
    #[default]
    Connecting,
    Held,
    Incompatible,
    Refused(Refusal),
}

impl Updates {
    pub(super) fn new(config: &Config, identity: &Identity) -> Self {
        if !config.auto_update {
            return Self::default();
        }
        Self {
            peer: Some((config.server.clone(), identity.clone())),
            token: RefCell::new(config.token.clone()),
            ..Self::default()
        }
    }

    pub(super) fn report(&self, state: &State) {
        match state {
            State::Connecting => {
                self.pending.set(true);
                self.link.set(Link::Connecting);
                self.wake.notify_one();
            }
            State::Connected { .. } => {
                self.token.take();
                self.link.set(Link::Held);
            }
            State::Waiting(error)
                if self.link.get() == Link::Connecting
                    && error.kind() == io::ErrorKind::InvalidData =>
            {
                self.link.set(Link::Incompatible);
                self.wake.notify_one();
            }
            State::Waiting(_) | State::Scripts(_) => {}
        }
    }

    pub(super) async fn run(
        &self,
        running: impl Future<Output = Option<Refusal>>,
    ) -> Result<Option<Refusal>, Restart> {
        let opening =
            blocking(|| Installation::open(std::env::current_exe()?, tls::client_builder()));
        self.checking(running, opening).await
    }

    async fn checking(
        &self,
        running: impl Future<Output = Option<Refusal>>,
        opening: impl Future<Output = Result<Installation, Error>>,
    ) -> Result<Option<Refusal>, Restart> {
        let Some((server, identity)) = &self.peer else {
            return Ok(running.await);
        };
        let checks = async {
            let mut installation = match opening.await {
                Ok(installation) => Some(installation),
                Err(error) => {
                    if !matches!(error, Error::Managed) {
                        say(format_args!("no automatic updates: {error}"));
                    }
                    self.token.take();
                    None
                }
            };
            let mut failure = None;
            loop {
                self.wake.notified().await;
                if self.pending.take()
                    && let Some(installation) = &mut installation
                {
                    let token = self.token.borrow().clone();
                    let before = installation.installed;
                    let checked = installation
                        .check(server, identity, token.as_ref().map(|s| s.as_str()))
                        .await;
                    let error = checked.err().map(|error| error.to_string());
                    if failure != error {
                        if let Some(error) = &error {
                            say(format_args!("automatic update failed: {error}"));
                        }
                        failure = error;
                    }
                    if before != installation.installed {
                        say("installed the server's daemon for the next start");
                    }
                }
                let link = self.link.get();
                if matches!(link, Link::Incompatible | Link::Refused(_))
                    && installation
                        .as_ref()
                        .is_some_and(|i| i.running != i.installed)
                {
                    return Err(Restart);
                }
                if let Link::Refused(reason) = link
                    && !self.pending.get()
                {
                    return Ok(Some(reason));
                }
            }
        };
        let mut checks = std::pin::pin!(checks);
        tokio::select! {
            ended = running => match ended {
                Some(reason @ Refusal::Version { .. }) => {
                    // Finish this attempt's check even if the verdict arrived first.
                    self.link.set(Link::Refused(reason));
                    self.wake.notify_one();
                    checks.await
                }
                ended => Ok(ended),
            },
            ended = &mut checks => ended,
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("the installation directory is not writable; upgrade this installation externally")]
    Managed,
    #[error(transparent)]
    File(#[from] io::Error),
    #[error(transparent)]
    Request(#[from] reqwest::Error),
    #[error("the server answered with {0}")]
    Status(StatusCode),
    #[error("the download has no SHA-256 ETag")]
    Tag,
    #[error("the download is empty or does not match its SHA-256 ETag")]
    Content,
}

struct Installation {
    // On Linux current_exe can name a deleted file once we replace it.
    path: PathBuf,
    running: Sha256,
    installed: Sha256,
    mode: u32,
    client: Client,
}

impl Installation {
    fn open(path: PathBuf, client: reqwest::ClientBuilder) -> Result<Self, Error> {
        let directory = path.parent().ok_or(Error::Managed)?;
        access(directory, Access::WRITE_OK).map_err(|_| Error::Managed)?;
        let file = fs::File::open(&path)?;
        // Retain existing access, but never install set-id or group/other writable code.
        let mode = (file.metadata()?.permissions().mode() & 0o755) | 0o500;
        let running = Sha256::from_bytes(skyhook_worker::fs::sha256(file, || false)?);
        let client = client
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            path,
            running,
            installed: running,
            mode,
            client,
        })
    }

    async fn check(
        &mut self,
        server: &ServerUrl,
        identity: &Identity,
        token: Option<&str>,
    ) -> Result<(), Error> {
        let path = download::path(Platform::current());
        let base = server.as_str().trim_end_matches('/');
        let request = || {
            self.client.get(format!("{base}{path}")).header(
                header::IF_NONE_MATCH,
                format!("\"sha256-{}\"", self.installed),
            )
        };
        // A service may still have a rotated enrolment token. Its enrolled key
        // remains valid even when this handshake will be refused for its version.
        let signed = || {
            request().header(
                header::AUTHORIZATION,
                download::authorization(identity, &path),
            )
        };
        let mut response = match token {
            Some(token) => {
                let response = request().bearer_auth(token).send().await?;
                if response.status() == StatusCode::UNAUTHORIZED {
                    signed().send().await?
                } else {
                    response
                }
            }
            None => signed().send().await?,
        };
        match response.status() {
            StatusCode::NOT_MODIFIED => return Ok(()),
            StatusCode::OK => (),
            status => return Err(Error::Status(status)),
        }
        let expected = digest(response.headers()).ok_or(Error::Tag)?;
        let mut file = StagedWriter::create(&self.path, PermissionPolicy::Private)
            .await
            .map_err(|e| io::Error::from(&e))?;
        let mut hash = sha2::Sha256::new();
        while let Some(chunk) = response.chunk().await? {
            hash.update(&chunk);
            file.write(&chunk).await?;
        }
        let received = Sha256::from_bytes(hash.finalize().into());
        if received != expected || received == Sha256::of([]) {
            return Err(Error::Content);
        }
        if received == self.installed {
            return Ok(());
        }
        let staged = file.staged().await.map_err(io::Error::from)?;
        let mode = self.mode;
        let committed = blocking(move || {
            staged
                .as_file()
                .set_permissions(fs::Permissions::from_mode(mode))?;
            Ok::<_, io::Error>(staged.commit(CommitMode::Replace))
        })
        .await?;
        if let Err(error) = committed {
            // Even a failed directory sync follows a successful rename.
            if matches!(
                error.stage,
                AtomicWriteStage::OpenDirectory(_) | AtomicWriteStage::SyncDirectory(_)
            ) {
                self.installed = received;
            }
            return Err(io::Error::from(error).into());
        }
        self.installed = received;
        Ok(())
    }
}

/// Gzip and identity responses name the same decoded bytes. The former's tag is weak.
fn digest(headers: &header::HeaderMap) -> Option<Sha256> {
    let mut tags = headers.get_all(header::ETAG).iter();
    let tag = tags.next()?.to_str().ok()?;
    if tags.next().is_some() {
        return None;
    }
    let tag = tag.trim_prefix("W/");
    Sha256::from_lowercase_hex(tag.strip_prefix("\"sha256-")?.strip_suffix('"')?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read as _, net::Ipv4Addr, os::unix::fs::MetadataExt as _};
    use tokio::{
        io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
        net::TcpListener,
    };

    async fn bounded<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(15), future)
            .await
            .unwrap()
    }

    fn installed() -> (tempfile::TempDir, Installation) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon");
        fs::write(&path, b"local").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o6777)).unwrap();
        let installation = Installation::open(path, tls::client_builder().no_proxy()).unwrap();
        (dir, installation)
    }

    async fn server() -> (TcpListener, ServerUrl) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("http://{}/skyhook/", listener.local_addr().unwrap());
        (listener, url.parse().unwrap())
    }

    fn updates(
        url: &ServerUrl,
        identity: &Identity,
        enabled: bool,
        token: Option<&str>,
    ) -> Updates {
        let config = Config::read(
            |name| match name {
                "SKYHOOK_SERVER" => Some(url.as_str().into()),
                "SKYHOOK_AUTO_UPDATE" => Some(enabled.to_string().into()),
                "SKYHOOK_ENROLMENT_TOKEN" => token.map(Into::into),
                _ => None,
            },
            "test".into(),
            Some("/home/user".into()),
        )
        .unwrap();
        Updates::new(&config, identity)
    }

    async fn reply(listener: &TcpListener, headers: &str, body: &[u8]) -> String {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut request = String::new();
        while !request.ends_with("\r\n\r\n") {
            assert_ne!(socket.read_line(&mut request).await.unwrap(), 0);
        }
        let response = format!("HTTP/1.1 {headers}\r\nConnection: close\r\n\r\n");
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.write_all(body).await.unwrap();
        request
    }

    fn tag(bytes: &[u8]) -> String {
        format!("\"sha256-{}\"", Sha256::of(bytes))
    }

    fn version() -> Refusal {
        Refusal::Version {
            server: skyhook_link::Version {
                link: 100,
                protocol: 200,
            },
        }
    }

    /// The server may roll back to the running build, in which case there is no
    /// longer a replacement to restart into. Open descriptors always see the old file.
    #[tokio::test]
    async fn a_reconnect_checks_the_installed_bytes_and_can_roll_back() {
        let (dir, mut installation) = installed();
        let mut original = fs::File::open(&installation.path).unwrap();
        let identity = Identity::generate();
        let (listener, url) = server().await;
        let next = tag(b"next");
        let local = tag(b"local");
        // gzip of "next".
        let compressed = [
            31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 203, 75, 173, 40, 1, 0, 60, 16, 47, 4, 4, 0, 0, 0,
        ];
        for (headers, bytes, condition, expected) in [
            (
                format!("200 OK\r\nContent-Encoding: gzip\r\nETag: W/{next}"),
                &compressed[..],
                &local,
                &b"next"[..],
            ),
            ("304 Not Modified".to_owned(), &[][..], &next, b"next"),
            (
                format!("200 OK\r\nETag: {local}"),
                &b"local"[..],
                &next,
                b"local",
            ),
        ] {
            let (checked, request) = bounded(async {
                tokio::join!(
                    installation.check(&url, &identity, None),
                    reply(&listener, &headers, bytes)
                )
            })
            .await;
            checked.unwrap();
            assert!(
                request.contains(&format!("if-none-match: {condition}\r\n")),
                "{request}"
            );
            assert_eq!(fs::read(&installation.path).unwrap(), expected);
            assert_eq!(
                fs::metadata(&installation.path).unwrap().mode() & 0o7777,
                0o755
            );
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
            assert_eq!(
                installation.running != installation.installed,
                expected != b"local"
            );
            let mut old = String::new();
            original.read_to_string(&mut old).unwrap();
            assert_eq!(old, "local");
            std::io::Seek::rewind(&mut original).unwrap();
        }
    }

    #[tokio::test]
    async fn bad_downloads_leave_the_installed_file_intact() {
        let (dir, mut installation) = installed();
        let original = fs::metadata(&installation.path).unwrap().ino();
        let identity = Identity::generate();
        let (listener, url) = server().await;
        let next = tag(b"next");
        for (headers, body) in [
            ("302 Found\r\nLocation: /elsewhere".to_owned(), ""),
            ("404 Not Found".to_owned(), ""),
            ("200 OK".to_owned(), "next"),
            (format!("200 OK\r\nETag: {}", next.to_uppercase()), "next"),
            (format!("200 OK\r\nETag: {next}\r\nETag: {next}"), "next"),
            (format!("200 OK\r\nETag: {}", tag(b"")), ""),
            (format!("200 OK\r\nETag: {next}"), "corrupt"),
            (
                format!("200 OK\r\nETag: {next}\r\nContent-Length: 20"),
                "next",
            ),
        ] {
            let (checked, _) = bounded(async {
                tokio::join!(
                    installation.check(&url, &identity, None),
                    reply(&listener, &headers, body.as_bytes())
                )
            })
            .await;
            assert!(checked.is_err(), "{headers}");
            assert_eq!(fs::metadata(&installation.path).unwrap().ino(), original);
            assert_eq!(fs::read(&installation.path).unwrap(), b"local");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    /// The incompatible link can finish before HTTP. A stale token does not
    /// prevent an already enrolled daemon from fetching its replacement.
    #[tokio::test]
    async fn a_version_refusal_waits_for_an_authenticated_replacement() {
        let (listener, url) = server().await;
        let identity = Identity::generate();
        let updates = updates(&url, &identity, true, Some("expired"));
        let refused = async {
            updates.report(&State::Connecting);
            Some(version())
        };
        let (_dir, installation) = installed();
        let path = installation.path.clone();
        let serving = async {
            let first = reply(&listener, "401 Unauthorized", &[]).await;
            assert!(first.contains("authorization: Bearer expired\r\n"));
            let request = reply(
                &listener,
                &format!("200 OK\r\nETag: {}", tag(b"new")),
                b"new",
            )
            .await;
            let route = download::path(Platform::current());
            assert!(request.starts_with(&format!("GET /skyhook{route} HTTP/1.1\r\n")));
            let signed = request
                .lines()
                .find_map(|line| line.strip_prefix("authorization: "))
                .unwrap();
            assert_eq!(
                download::signer(signed, &route),
                Some(identity.public_key())
            );
        };
        let run = updates.checking(refused, async { Ok(installation) });
        let (ended, ()) = bounded(async { tokio::join!(run, serving) }).await;
        assert_eq!(ended, Err(Restart));
        assert_eq!(fs::read(path).unwrap(), b"new");
    }

    /// An admitted daemon stays up with a replacement, even across a network
    /// failure. A later undecodable initial message needs that replacement.
    #[tokio::test]
    async fn a_compatible_link_runs_until_an_incompatible_reconnect() {
        let (listener, url) = server().await;
        let identity = Identity::generate();
        let updates = updates(&url, &identity, true, Some("enrol"));
        let (_dir, installation) = installed();
        let path = installation.path.clone();
        let running = async {
            updates.report(&State::Connecting);
            let request = reply(
                &listener,
                &format!("200 OK\r\nETag: {}", tag(b"new")),
                b"new",
            )
            .await;
            assert!(request.contains("authorization: Bearer enrol\r\n"));
            updates.report(&State::Connected {
                name: "builder".parse().unwrap(),
            });
            updates.report(&State::Waiting(io::ErrorKind::ConnectionReset.into()));
            updates.report(&State::Connecting);
            let request = reply(&listener, "304 Not Modified", &[]).await;
            assert!(request.contains("authorization: Skyhook-Download "));
            assert!(request.contains(&format!("if-none-match: {}\r\n", tag(b"new"))));
            assert_eq!(fs::read(&path).unwrap(), b"new");
            updates.report(&State::Waiting(io::ErrorKind::InvalidData.into()));
            std::future::pending().await
        };
        let run = updates.checking(running, async { Ok(installation) });
        assert_eq!(bounded(run).await, Err(Restart));
    }

    #[tokio::test]
    async fn a_refusal_without_a_replacement_stays_a_refusal() {
        let (listener, url) = server().await;
        let identity = Identity::generate();
        let refused = async |updates: &Updates| {
            updates.report(&State::Connecting);
            Some(version())
        };
        let off = updates(&url, &identity, false, None);
        let disabled = off.checking(refused(&off), async {
            panic!("opened the installation with updates disabled")
        });
        assert_eq!(bounded(disabled).await, Ok(Some(version())));
        let updates = updates(&url, &identity, true, None);
        let (_dir, installation) = installed();
        let run = updates.checking(refused(&updates), async { Ok(installation) });
        let (ended, _) =
            bounded(async { tokio::join!(run, reply(&listener, "404 Not Found", &[])) }).await;
        assert_eq!(ended, Ok(Some(version())));
    }
}
