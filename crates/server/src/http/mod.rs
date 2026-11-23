//! The server's one port: a health check, the management API under `/api/v1`, sign-in
//! by OIDC under `/sign-in/oidc`, the link's endpoints under `/link`, and the daemon
//! binaries under `/download`.

use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Instant,
};

use axum::{
    Router,
    extract::{DefaultBodyLimit, Request},
    middleware::{self, Next},
    response::Response,
    routing::get,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
};
use tokio_util::{
    sync::{CancellationToken, WaitForCancellationFutureOwned},
    task::TaskTracker,
};
use tracing::Instrument;

use crate::Server;

mod api;
mod auth;
mod display;
mod download;
mod error;
mod oidc;
mod websocket;

pub(crate) use auth::OwnOrigin;
#[cfg(test)]
pub(crate) use websocket::serve as link;

type App = Arc<Server>;

/// The most bytes a request's body may have. Every body is a small JSON object.
const BODY_LIMIT: usize = 64 * 1024;

pub(crate) fn router(app: App) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .nest("/api/v1", api::routes())
        .merge(oidc::routes())
        .merge(websocket::routes())
        .merge(display::routes())
        .route("/download/daemon/{platform}", get(download::daemon))
        .method_not_allowed_fallback(async || crate::Error::NoMethod)
        .fallback(async || crate::Error::NoRoute)
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn(logged))
        .with_state(app)
}

/// The server's connections, each request's and each one a request was switched to, a
/// link's or the display's, served by a task of its own until it ends or the server
/// closes it.
#[derive(Default)]
pub(crate) struct Connections {
    tasks: TaskTracker,
    closing: CancellationToken,
}

impl Connections {
    fn serve(&self, serving: impl Future<Output = ()> + Send + 'static) {
        if !self.closing.is_cancelled() {
            drop(self.tasks.spawn(serving));
        }
    }

    /// `listener`, whose connections end once these are closed.
    pub(crate) fn listening(&self, listener: TcpListener) -> Listening {
        let closing = self.closing.clone();
        Listening { listener, closing }
    }

    /// Close every connection, and serve none from here on: returns once each switched
    /// connection's task has ended, as each does by itself once its reads end and its
    /// writes wait on nothing.
    pub(crate) async fn close(&self) {
        self.closing.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }
}

/// A listener whose connections end, as though their peers had gone, once the server
/// closes its connections: no request in hand, nor a peer that sends or reads nothing,
/// holds a connection past what its socket takes at once.
pub(crate) struct Listening {
    listener: TcpListener,
    closing: CancellationToken,
}

impl axum::serve::Listener for Listening {
    type Io = Cut;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Cut, SocketAddr) {
        let (io, address) = axum::serve::Listener::accept(&mut self.listener).await;
        if let Err(error) = io.set_nodelay(true) {
            tracing::debug!(%address, %error, "TCP_NODELAY not set");
        }
        let closing = self.closing.clone();
        let closed = Box::pin(closing.clone().cancelled_owned());
        (
            Cut {
                io,
                closing,
                closed,
            },
            address,
        )
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

/// A connection, which reads as ended once the server closes its connections, and from
/// then on refuses what its socket does not take at once.
pub(crate) struct Cut {
    io: TcpStream,
    closing: CancellationToken,
    closed: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl Cut {
    /// Whether the server closed its connections, waking `cx` once it does.
    fn cut(&mut self, cx: &mut Context<'_>) -> bool {
        self.closing.is_cancelled() || self.closed.as_mut().poll(cx).is_ready()
    }
}

impl AsyncRead for Cut {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.cut(cx) {
            true => Poll::Ready(Ok(())),
            false => Pin::new(&mut self.io).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Cut {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let cut = self.cut(cx);
        match Pin::new(&mut self.io).poll_write(cx, buf) {
            Poll::Pending if cut => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
            written => written,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// Serve `request` and log it in one line: its method and path, the account it acted
/// as once it signed in as one, its status and how long it took. Neither its query nor
/// any header is logged, so nothing a caller presents to sign in is.
async fn logged(request: Request, next: Next) -> Response {
    let started = Instant::now();
    let span = tracing::info_span!(
        "request",
        method = %request.method(),
        path = request.uri().path(),
        account = tracing::field::Empty,
    );
    let response = next.run(request).instrument(span.clone()).await;
    let status = response.status().as_u16();
    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    tracing::info!(parent: &span, status, ms, "served");
    response
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        net::Ipv4Addr,
        path::{Path, PathBuf},
    };

    use axum::{
        body::Body,
        http::{
            HeaderMap, HeaderName, Method, StatusCode,
            header::{
                AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_TYPE, COOKIE, ORIGIN, SET_COOKIE,
            },
        },
    };
    use serde_json::{Value, json};
    use skyhook_link::{Identity, Refusal, Role as Linked, WebSocket};
    use tokio::net::TcpListener;
    use tokio_util::task::AbortOnDropHandle;
    use tower::ServiceExt as _;

    pub(crate) use super::websocket::tests::sockets;
    use super::*;
    use crate::{
        account::{
            Accounts, Role,
            tests::{account, caller, name, password},
        },
        link::tests::{Presenting, URL, dialing, peer},
        tests::{server, until},
    };

    /// A server with the admin `root` and the user `alice`, each with its name for a
    /// password.
    pub(super) struct Served {
        _directory: tempfile::TempDir,
        /// Its data directory.
        data: PathBuf,
        pub(super) app: App,
    }

    pub(crate) type Header = (HeaderName, String);

    pub(crate) struct Answer {
        pub(crate) status: StatusCode,
        pub(super) headers: HeaderMap,
        pub(crate) body: Value,
    }

    impl Answer {
        /// The status and the kind of a refusal.
        pub(crate) fn refusal(&self) -> (StatusCode, &str) {
            (self.status, self.body["error"].as_str().unwrap_or_default())
        }
    }

    impl Served {
        pub(super) async fn at(public_url: &str) -> Self {
            Self::carrying(public_url, None).await
        }

        /// A server that hands out the daemon binaries in `daemons`.
        async fn carrying(public_url: &str, daemons: Option<&Path>) -> Self {
            let data = tempfile::tempdir().unwrap();
            let daemons = daemons.map(Path::to_owned);
            let app = Arc::new(server(data.path(), public_url, daemons).await);
            Self {
                data: data.path().to_owned(),
                _directory: data,
                app,
            }
        }

        /// A server started as a deployment that sets `variables` and a new data
        /// directory starts.
        pub(super) async fn started(variables: &[(&str, &str)]) -> Self {
            let data = tempfile::tempdir().unwrap();
            let directory = data.path().join("data");
            let read = |name: &str| match name {
                "SKYHOOK_DATA_DIR" => Some(directory.clone().into()),
                name => (variables.iter())
                    .find(|(variable, _)| *variable == name)
                    .map(|(_, value)| value.into()),
            };
            let settings = crate::Settings::from_environment(read).unwrap();
            let products = crate::config::tests::products();
            let (app, _) = Server::start(settings, read, products).await.unwrap();
            Self {
                _directory: data,
                data: directory,
                app,
            }
        }

        pub(super) fn data(&self) -> &Path {
            &self.data
        }

        pub(super) fn accounts(&self) -> &Accounts {
            &self.app.accounts
        }

        /// The token of a new sign-in to `account`.
        async fn token(&self, account: &str) -> String {
            let signed_in = self.accounts().sign_in(account, password(account));
            signed_in.await.unwrap().0.reveal()
        }

        /// A new sign-in to `account`, as a client that keeps no cookies presents it.
        pub(super) async fn bearer(&self, account: &str) -> [Header; 1] {
            let token = self.token(account).await;
            [(AUTHORIZATION, format!("Bearer {token}"))]
        }

        pub(super) async fn send(
            &self,
            method: Method,
            path: &str,
            headers: &[Header],
            body: Option<&Value>,
        ) -> Answer {
            let body = body.map(|body| ("application/json", body.to_string().into_bytes()));
            self.exchange(method, path, headers, body).await
        }

        /// What the server answers a request with `body`, of its content type.
        pub(super) async fn exchange(
            &self,
            method: Method,
            path: &str,
            headers: &[Header],
            body: Option<(&str, Vec<u8>)>,
        ) -> Answer {
            answered(&self.app, method, path, headers, body).await
        }

        /// What `GET path` answers `headers` with, which is no refusal.
        pub(super) async fn read(&self, path: &str, headers: &[Header]) -> Value {
            let answer = self.send(Method::GET, path, headers, None).await;
            assert_eq!(answer.status, StatusCode::OK, "{path}: {}", answer.body);
            answer.body
        }

        /// The token that `POST path` rotates for `headers`.
        async fn rotate(&self, path: &str, headers: &[Header]) -> String {
            let rotated = self.send(Method::POST, path, headers, None).await;
            assert_eq!(rotated.status, StatusCode::OK, "{path}: {}", rotated.body);
            rotated.body["token"].as_str().unwrap().to_owned()
        }

        /// The one peer `path` lists for `headers`, once it is online.
        async fn online(&self, path: &str, headers: &[Header]) -> Value {
            until(async || {
                let listed = self.read(path, headers).await;
                (listed[0]["online"] == true).then(|| listed[0].clone())
            })
            .await
        }

        async fn sign_in(&self, name: &str, password: &str) -> Answer {
            let credentials = json!({"name": name, "password": password});
            let path = "/api/v1/sign-in";
            self.send(Method::POST, path, &[], Some(&credentials)).await
        }

        /// Whether what `headers` present still signs in.
        async fn signed_in(&self, headers: &[Header]) -> bool {
            let own = self.send(Method::GET, "/api/v1/account", headers, None);
            match own.await.status {
                StatusCode::OK => true,
                StatusCode::UNAUTHORIZED => false,
                status => panic!("{status}"),
            }
        }
    }

    /// What `app` answers a request with `body`, of its content type.
    pub(crate) async fn answered(
        app: &App,
        method: Method,
        path: &str,
        headers: &[Header],
        body: Option<(&str, Vec<u8>)>,
    ) -> Answer {
        let mut request = Request::builder().method(method).uri(path);
        for (header, value) in headers {
            request = request.header(header, value);
        }
        let request = match body {
            Some((kind, body)) => request.header(CONTENT_TYPE, kind).body(Body::from(body)),
            None => request.body(Body::empty()),
        };
        let response = router(app.clone()).oneshot(request.unwrap());
        let (parts, body) = response.await.unwrap().into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        // A body that is no JSON is its text.
        let text = |_| Value::from(String::from_utf8_lossy(&body));
        Answer {
            status: parts.status,
            headers: parts.headers,
            body: serde_json::from_slice(&body).unwrap_or_else(text),
        }
    }

    /// A password signs in to its account and the token answered acts as it. A wrong
    /// password, a name with no account and an account with no password are told the
    /// same thing.
    #[tokio::test]
    async fn sign_in_answers_a_wrong_password_and_an_unknown_name_alike() {
        let served = Served::at("http://skyhook.example").await;
        let accounts = served.accounts();
        let root = caller(accounts, "root").await.admin().unwrap();
        let created = accounts.create(root, name("carol"), Role::User, None);
        created.await.unwrap();

        let wrong = served.sign_in("alice", "root").await;
        assert_eq!(wrong.refusal(), (StatusCode::UNAUTHORIZED, "credentials"));
        for (name, password) in [("nobody", "alice"), ("carol", "carol")] {
            let refused = served.sign_in(name, password).await;
            assert_eq!(refused.status, wrong.status, "{name}");
            assert_eq!(refused.body, wrong.body, "{name}");
            assert!(!refused.headers.contains_key(SET_COOKIE), "{name}");
        }

        let signed_in = served.sign_in("alice", "alice").await;
        assert_eq!(signed_in.status, StatusCode::OK);
        assert_eq!(signed_in.body["account"]["role"], "user");
        let token = signed_in.body["token"].as_str().unwrap();
        let bearer = [(AUTHORIZATION, format!("Bearer {token}"))];
        let own = served.send(Method::GET, "/api/v1/account", &bearer, None);
        assert_eq!(own.await.body, signed_in.body["account"]);
    }

    /// The cookie is the browser's alone to send, to this site alone, and over TLS
    /// alone where the server is reached over TLS.
    #[tokio::test]
    async fn the_sign_in_cookie_follows_the_public_urls_scheme() {
        for (public_url, name, secure) in [
            ("https://skyhook.example", "__Host-skyhook_sign_in", true),
            ("http://skyhook.example", "skyhook_sign_in", false),
        ] {
            let served = Served::at(public_url).await;
            let signed_in = served.sign_in("alice", "alice").await;
            let cookie = signed_in.headers[SET_COOKIE].to_str().unwrap();
            let (token, attributes) = cookie.split_once("; ").unwrap();
            let expected = format!("{name}={}", signed_in.body["token"].as_str().unwrap());
            assert_eq!(token, expected);
            let attributes: Vec<_> = attributes.split("; ").collect();
            for attribute in ["Path=/", "HttpOnly", "SameSite=Strict"] {
                assert!(attributes.contains(&attribute), "{cookie}");
            }
            assert_eq!(attributes.contains(&"Secure"), secure, "{cookie}");
            assert!(served.signed_in(&[(COOKIE, token.to_owned())]).await);
        }
    }

    /// A cookie reads from anywhere, and changes something only for a request from the
    /// public URL's origin. A bearer token says nothing of where it comes from, and a
    /// request that carries a bearer is judged by it alone, whatever it holds.
    #[tokio::test]
    async fn a_cookie_changes_nothing_without_the_public_origin_and_a_bearer_needs_none() {
        let served = Served::at("https://skyhook.example").await;
        let token = served.token("alice").await;
        let cookie = (COOKIE, format!("__Host-skyhook_sign_in={token}"));
        let sign_out = async |headers: &[Header]| {
            let answer = served.send(Method::POST, "/api/v1/sign-out", headers, None);
            answer.await
        };
        for origin in [
            None,
            Some("https://elsewhere.example"),
            Some("http://skyhook.example"),
            Some("https://skyhook.example:8443"),
        ] {
            let mut headers = vec![cookie.clone()];
            headers.extend(origin.map(|origin| (ORIGIN, origin.to_owned())));
            let refused = sign_out(&headers).await;
            let expected = (StatusCode::FORBIDDEN, "cross_origin");
            assert_eq!(refused.refusal(), expected, "{origin:?}");
        }
        assert!(served.signed_in(std::slice::from_ref(&cookie)).await);
        let bare = (AUTHORIZATION, "Bearer".to_owned());
        assert!(!served.signed_in(&[cookie.clone(), bare]).await);
        let origin = (ORIGIN, "https://skyhook.example".to_owned());
        let signed_out = sign_out(&[cookie.clone(), origin]).await;
        assert_eq!(signed_out.status, StatusCode::NO_CONTENT);
        let taken = signed_out.headers[SET_COOKIE].to_str().unwrap();
        assert!(taken.contains("Max-Age=0"), "{taken}");
        assert!(!served.signed_in(&[cookie]).await);

        let bearer = served.bearer("alice").await;
        assert_eq!(sign_out(&bearer).await.status, StatusCode::NO_CONTENT);
        assert!(!served.signed_in(&bearer).await);
    }

    /// What only an admin does is refused to a user, and to whoever is not signed in,
    /// before anything of the request is done.
    #[tokio::test]
    async fn admin_routes_refuse_a_user_and_all_refuse_a_stranger() {
        let served = Served::at("http://skyhook.example").await;
        let before = served.accounts().list().await.unwrap();
        let alice = served.bearer("alice").await;
        let new = json!({"name": "bob", "role": "admin"});
        let (role, reset) = (json!({"role": "admin"}), json!({"password": "mine"}));
        let depth = json!({"body": "3"});
        for (method, path, body) in [
            (Method::GET, "/api/v1/accounts", None),
            (Method::POST, "/api/v1/accounts", Some(&new)),
            (Method::DELETE, "/api/v1/accounts/root", None),
            (Method::PUT, "/api/v1/accounts/alice/role", Some(&role)),
            (Method::PUT, "/api/v1/accounts/root/password", Some(&reset)),
            (Method::POST, "/api/v1/accounts/root/enrolment-token", None),
            (Method::POST, "/api/v1/machines/enrolment-token", None),
            (Method::GET, "/api/v1/machines/1/grants", None),
            (Method::PUT, "/api/v1/machines/1/grants/alice", None),
            (Method::DELETE, "/api/v1/machines/1/grants/alice", None),
            (Method::GET, "/api/v1/config/system", None),
            (
                Method::PUT,
                "/api/v1/config/system/max_child_depth",
                Some(&depth),
            ),
            (
                Method::DELETE,
                "/api/v1/config/system/providers/local",
                None,
            ),
            (Method::GET, "/api/v1/products/tools/system", None),
        ] {
            let user = served.send(method.clone(), path, &alice, body).await;
            let expected = (StatusCode::FORBIDDEN, "not_admin");
            assert_eq!(user.refusal(), expected, "{method} {path}");
            let stranger = served.send(method.clone(), path, &[], body).await;
            let expected = (StatusCode::UNAUTHORIZED, "signed_out");
            assert_eq!(stranger.refusal(), expected, "{method} {path}");
        }
        assert_eq!(served.accounts().list().await.unwrap(), before);
        assert_eq!(served.sign_in("root", "root").await.status, StatusCode::OK);
    }

    /// A path the server serves nothing at is refused as every other request is, whoever
    /// asks; and so is a method a path is not served by, which says the ones it is.
    #[tokio::test]
    async fn a_path_or_method_served_nothing_at_answers_a_refusal() {
        let served = Served::at("http://skyhook.example").await;
        let alice = served.bearer("alice").await;
        for (path, headers) in [
            ("/api/v1/nothing-here", &alice[..]),
            ("/api/v1/sessions", &alice[..]),
            ("/nothing-here", &[]),
        ] {
            let answer = served.send(Method::GET, path, headers, None).await;
            let refusal = json!({"error": "no_route", "message": "not found"});
            assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
            assert_eq!(answer.body, refusal, "{path}");
        }
        for (path, allowed) in [
            ("/api/v1/accounts", "GET,HEAD,POST"),
            ("/healthz", "GET,HEAD"),
        ] {
            let answer = served.send(Method::PUT, path, &alice, None).await;
            let refusal = json!({"error": "no_method", "message": "method not allowed"});
            assert_eq!(answer.status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
            assert_eq!(answer.body, refusal, "{path}");
            assert_eq!(answer.headers["allow"], allowed, "{path}");
        }
    }

    /// An admin's accounts: created with a role and, if given one, a password; listed;
    /// and deleted, which ends the account's sign-ins.
    #[tokio::test]
    async fn an_admin_creates_lists_and_deletes_accounts() {
        let served = Served::at("http://skyhook.example").await;
        let root = served.bearer("root").await;
        let create = async |account: Value| {
            let path = "/api/v1/accounts";
            served.send(Method::POST, path, &root, Some(&account)).await
        };
        let bob = json!({"name": "bob", "role": "admin", "password": "bob"});
        let created = create(bob).await;
        assert_eq!(created.status, StatusCode::CREATED);
        let local = (&created.body["kind"], &created.body["password"]);
        assert_eq!(local, (&json!("local"), &json!(true)));
        let taken = (StatusCode::CONFLICT, "name_taken");
        let again = json!({"name": "bob", "role": "user"});
        assert_eq!(create(again).await.refusal(), taken);
        for unreadable in [
            json!({"name": "Bob", "role": "user"}),
            json!({"name": "dave", "role": "owner"}),
            json!({"name": "dave", "role": "user", "pasword": "dave"}),
        ] {
            let expected = (StatusCode::UNPROCESSABLE_ENTITY, "request");
            assert_eq!(create(unreadable).await.refusal(), expected);
        }
        let listed = served.send(Method::GET, "/api/v1/accounts", &root, None);
        let listed = listed.await.body;
        let listed = listed.as_array().unwrap().iter();
        let listed: Vec<_> = listed.map(|account| &account["name"]).collect();
        assert_eq!(listed, ["alice", "bob", "root"]);

        let alice = served.bearer("alice").await;
        let delete = async |account: &str| {
            let path = format!("/api/v1/accounts/{account}");
            served.send(Method::DELETE, &path, &root, None).await
        };
        assert_eq!(delete("alice").await.status, StatusCode::NO_CONTENT);
        assert!(!served.signed_in(&alice).await);
        let none = (StatusCode::NOT_FOUND, "no_account");
        assert_eq!(delete("alice").await.refusal(), none);
        let own = (StatusCode::CONFLICT, "oneself");
        assert_eq!(delete("root").await.refusal(), own);
    }

    /// A new password, set by the account's holder with the current one or by an
    /// admin, ends every other sign-in to the account.
    #[tokio::test]
    async fn a_password_change_ends_the_accounts_other_sign_ins() {
        let served = Served::at("http://skyhook.example").await;
        let here = served.bearer("alice").await;
        let elsewhere = served.bearer("alice").await;
        let change = async |current: &str| {
            let change = json!({"current": current, "password": "changed"});
            let path = "/api/v1/account/password";
            served.send(Method::PUT, path, &here, Some(&change)).await
        };
        let wrong = (StatusCode::FORBIDDEN, "current_password");
        assert_eq!(change("root").await.refusal(), wrong);
        assert!(served.signed_in(&elsewhere).await);

        assert_eq!(change("alice").await.status, StatusCode::NO_CONTENT);
        assert!(served.signed_in(&here).await);
        assert!(!served.signed_in(&elsewhere).await);
        let changed = served.sign_in("alice", "changed").await;
        assert_eq!(changed.status, StatusCode::OK);

        let root = served.bearer("root").await;
        let path = "/api/v1/accounts/alice/password";
        let reset = json!({"password": "reset"});
        let reset = served.send(Method::PUT, path, &root, Some(&reset));
        assert_eq!(reset.await.status, StatusCode::NO_CONTENT);
        assert!(!served.signed_in(&here).await);
        assert!(served.signed_in(&root).await);
    }

    /// An account sees its own sign-ins, the asking one marked, and ends any of them,
    /// and no other account's.
    #[tokio::test]
    async fn an_account_lists_and_ends_its_own_sign_ins() {
        let served = Served::at("http://skyhook.example").await;
        let here = served.bearer("alice").await;
        let elsewhere = served.bearer("alice").await;
        let root = served.bearer("root").await;
        let listed = served.send(Method::GET, "/api/v1/sign-ins", &here, None);
        let listed = listed.await.body;
        let listed = listed.as_array().unwrap();
        let current: Vec<_> = listed.iter().map(|sign_in| &sign_in["current"]).collect();
        assert_eq!(current, [true, false]);

        let other = format!("/api/v1/sign-ins/{}", listed[1]["id"]);
        let end = async |as_whom: &[Header]| {
            let ended = served.send(Method::DELETE, &other, as_whom, None);
            ended.await
        };
        let none = (StatusCode::NOT_FOUND, "no_sign_in");
        assert_eq!(end(&root).await.refusal(), none);
        assert_eq!(end(&here).await.status, StatusCode::NO_CONTENT);
        assert!(!served.signed_in(&elsewhere).await);
        assert!(served.signed_in(&here).await);
    }

    /// A user is listed the machines an admin granted its account and no others. An
    /// admin is listed every machine, sets its name, workspace and whether it is a target
    /// with one change, each given leaving the others, and reads whom it is granted to.
    #[tokio::test]
    async fn a_user_is_listed_the_machines_granted_to_its_account() {
        let served = Served::at(URL).await;
        let (root, alice) = (served.bearer("root").await, served.bearer("alice").await);
        let token = served.rotate("/api/v1/machines/enrolment-token", &root);
        let token = token.await;
        let identity = Identity::generate();
        let mut machine = peer(&served.app, Linked::Machine, &identity, Some(&token));
        machine.admitted().await;
        let listed = served.online("/api/v1/machines", &root).await;
        assert_eq!(listed["key"], identity.public_key().to_string());
        let granted = async || served.read("/api/v1/machines", &alice).await;
        assert_eq!(granted().await, json!([]));

        let machine = format!("/api/v1/machines/{}", listed["id"]);
        let change = async |method: Method, path: &str, body: Option<Value>| {
            let path = format!("{machine}/{path}");
            served.send(method, &path, &root, body.as_ref()).await
        };
        let grant = change(Method::PUT, "grants/alice", None).await;
        assert_eq!(grant.status, StatusCode::NO_CONTENT);
        assert_eq!(granted().await, json!([listed]));
        let grants = served.read(&format!("{machine}/grants"), &root).await;
        assert_eq!(grants, json!(["alice"]));
        let set = async |body: Value| {
            let set = served
                .send(Method::PATCH, &machine, &root, Some(&body))
                .await;
            assert_eq!(set.status, StatusCode::NO_CONTENT, "{body}");
            let listed = granted().await;
            json!([
                listed[0]["name"],
                listed[0]["workspace"],
                listed[0]["target"]
            ])
        };
        let defaults = json!([listed["name"], null, "visible"]);
        assert_eq!(
            json!([listed["name"], listed["workspace"], listed["target"]]),
            defaults
        );
        let named = set(json!({"name": "build-7", "workspace": "/srv/work"})).await;
        assert_eq!(named, json!(["build-7", "/srv/work", "visible"]));
        let hidden = set(json!({"workspace": null, "target": "hidden"})).await;
        assert_eq!(hidden, json!(["build-7", null, "hidden"]));
        let withdrawn = change(Method::DELETE, "grants/alice", None).await;
        assert_eq!(withdrawn.status, StatusCode::NO_CONTENT);
        assert_eq!(granted().await, json!([]));

        let unreadable = (StatusCode::UNPROCESSABLE_ENTITY, "request");
        for refused in [json!({"name": "build 7"}), json!({"workspace": ""})] {
            let refused = served.send(Method::PATCH, &machine, &root, Some(&refused));
            assert_eq!(refused.await.refusal(), unreadable);
        }
        let nobody = change(Method::PUT, "grants/nobody", None).await;
        assert_eq!(nobody.refusal(), (StatusCode::NOT_FOUND, "no_account"));
        let nothing = "/api/v1/machines/0/grants/alice";
        let nothing = served.send(Method::PUT, nothing, &root, None).await;
        assert_eq!(nothing.refusal(), (StatusCode::NOT_FOUND, "no_machine"));
    }

    /// An account's token enrols a machine of the account's own, which the account
    /// lists, renames, revokes and, once revoked, deletes, beside the system's machines
    /// granted to it, and which no other account sees or touches. An admin lists the
    /// machine with its owner, renames and revokes it, but does not grant it.
    #[tokio::test]
    async fn an_accounts_own_machine_is_its_own_to_list_rename_and_revoke() {
        let served = Served::at(URL).await;
        account(served.accounts(), "bob", Role::User).await;
        let (root, alice) = (served.bearer("root").await, served.bearer("alice").await);
        let bob = served.bearer("bob").await;
        let mut machines = Vec::new();
        for (path, headers) in [
            ("/api/v1/machines/enrolment-token", &root),
            ("/api/v1/account/enrolment-token", &alice),
            ("/api/v1/account/enrolment-token", &bob),
        ] {
            let token = served.rotate(path, headers).await;
            let identity = Identity::generate();
            let mut machine = peer(&served.app, Linked::Machine, &identity, Some(&token));
            machine.admitted().await;
            machines.push(machine);
        }
        let every = until(async || {
            let listed = served.read("/api/v1/machines", &root).await;
            let listed = listed.as_array()?.clone();
            let online = listed.iter().all(|machine| machine["online"] == true);
            (listed.len() == 3 && online).then_some(listed)
        })
        .await;
        let owners: Vec<_> = every.iter().map(|machine| &machine["owner"]).collect();
        let accounts = [json!({"account": "alice"}), json!({"account": "bob"})];
        assert_eq!(owners, [&json!("system"), &accounts[0], &accounts[1]]);
        let [system, own, bobs] = [0, 1, 2].map(|machine| every[machine].clone());

        let path =
            |machine: &Value, rest: &str| format!("/api/v1/machines/{}/{rest}", machine["id"]);
        let rename = async |machine: &Value, headers: &[Header]| {
            let name = json!({"name": "laptop"});
            let path = format!("/api/v1/machines/{}", machine["id"]);
            served
                .send(Method::PATCH, &path, headers, Some(&name))
                .await
        };
        let send = async |method: Method, path: &str, headers: &[Header]| {
            served.send(method, path, headers, None).await
        };
        let granted = send(Method::PUT, &path(&system, "grants/alice"), &root).await;
        assert_eq!(granted.status, StatusCode::NO_CONTENT);
        let listed = served.read("/api/v1/machines", &alice).await;
        assert_eq!(listed, json!([system, own]));
        assert_eq!(served.read("/api/v1/machines", &bob).await, json!([bobs]));

        let none = (StatusCode::NOT_FOUND, "no_machine");
        for machine in [&system, &bobs] {
            assert_eq!(rename(machine, &alice).await.refusal(), none);
            let revoked = send(Method::POST, &path(machine, "revoke"), &alice).await;
            assert_eq!(revoked.refusal(), none);
        }
        for (method, grant) in [(Method::PUT, "grants/bob"), (Method::GET, "grants")] {
            let refused = send(method, &path(&own, grant), &root).await;
            assert_eq!(refused.refusal(), none, "{grant}");
        }
        assert_eq!(rename(&own, &root).await.status, StatusCode::NO_CONTENT);
        assert_eq!(
            served.read("/api/v1/machines", &alice).await[1]["name"],
            "laptop"
        );
        let delete = format!("/api/v1/machines/{}", own["id"]);
        let enrolled = send(Method::DELETE, &delete, &alice).await;
        assert_eq!(enrolled.refusal(), (StatusCode::CONFLICT, "enrolled"));
        let revoked = send(Method::POST, &path(&own, "revoke"), &root).await;
        assert_eq!(revoked.status, StatusCode::NO_CONTENT);
        machines.remove(1).told(Refusal::Revoked).await;
        let listed = served.read("/api/v1/machines", &alice).await;
        let own = &listed[1];
        assert_eq!(
            (&own["name"], &own["status"], &own["online"]),
            (&json!("laptop"), &json!("revoked"), &json!(false))
        );
        assert_eq!(send(Method::DELETE, &delete, &bob).await.refusal(), none);
        let deleted = send(Method::DELETE, &delete, &alice).await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        assert_eq!(
            served.read("/api/v1/machines", &alice).await,
            json!([system])
        );
    }

    /// An account takes its own enrolment token, and lists and revokes its own clients;
    /// another account's are none of its. An admin lists every account's, rotates
    /// anyone's token, and deleting an account drops its clients and machines with it.
    #[tokio::test]
    async fn an_account_keeps_its_own_clients_and_an_admin_everyones() {
        let served = Served::at(URL).await;
        account(served.accounts(), "bob", Role::User).await;
        let (root, alice) = (served.bearer("root").await, served.bearer("alice").await);
        let bob = served.bearer("bob").await;
        let token = served.rotate("/api/v1/account/enrolment-token", &alice);
        let token = token.await;
        let mut client = peer(
            &served.app,
            Linked::Client,
            &Identity::generate(),
            Some(&token),
        );
        client.admitted().await;
        let own = served.online("/api/v1/clients", &alice).await;
        assert_eq!(own["account"], "alice");
        assert_eq!(served.read("/api/v1/clients", &root).await, json!([own]));
        assert_eq!(served.read("/api/v1/clients", &bob).await, json!([]));

        let revoke = format!("/api/v1/clients/{}/revoke", own["id"]);
        let anothers = served.send(Method::POST, &revoke, &bob, None).await;
        assert_eq!(anothers.refusal(), (StatusCode::NOT_FOUND, "no_client"));
        let revoked = served.send(Method::POST, &revoke, &alice, None).await;
        assert_eq!(revoked.status, StatusCode::NO_CONTENT);
        client.told(Refusal::Revoked).await;
        let own = served.read("/api/v1/clients", &alice).await;
        assert_eq!(
            (&own[0]["status"], &own[0]["online"]),
            (&json!("revoked"), &json!(false))
        );

        let token = served.rotate("/api/v1/accounts/alice/enrolment-token", &root);
        let token = token.await;
        let mut peers = Vec::new();
        for role in [Linked::Client, Linked::Machine] {
            let mut peer = peer(&served.app, role, &Identity::generate(), Some(&token));
            peer.admitted().await;
            peers.push(peer);
        }
        served.online("/api/v1/machines", &root).await;
        let deleted = served.send(Method::DELETE, "/api/v1/accounts/alice", &root, None);
        assert_eq!(deleted.await.status, StatusCode::NO_CONTENT);
        for peer in peers {
            peer.told(Refusal::Unknown).await;
        }
        assert_eq!(served.read("/api/v1/clients", &root).await, json!([]));
        assert_eq!(served.read("/api/v1/machines", &root).await, json!([]));
    }

    /// An account reads and changes its own configuration layer, which no other account
    /// reads, an admin's included; only an admin reads the system's. A refused change
    /// answers what is refused, where, and a path whose names are not printable text is
    /// unreadable. Deleting an account deletes its layer.
    #[tokio::test]
    async fn an_account_reads_its_own_configuration_layer_alone() {
        let served = Served::at("http://skyhook.example").await;
        account(served.accounts(), "bob", Role::User).await;
        let (root, alice) = (served.bearer("root").await, served.bearer("alice").await);
        let bob = served.bearer("bob").await;
        let put = async |path: &str, headers: &[Header], body: &str| {
            let body = json!({ "body": body });
            served.send(Method::PUT, path, headers, Some(&body)).await
        };
        let depth = "/api/v1/config/user/max_child_depth";
        assert_eq!(put(depth, &alice, "3").await.status, StatusCode::NO_CONTENT);
        let system = "/api/v1/config/system/max_child_depth";
        assert_eq!(put(system, &root, "2").await.status, StatusCode::NO_CONTENT);
        let values = |body: &str| json!({"entries": [], "values": [{"key": "max_child_depth", "body": body}]});
        let empty = json!({"entries": [], "values": []});
        assert_eq!(
            served.read("/api/v1/config/user", &alice).await,
            values("3")
        );
        assert_eq!(served.read("/api/v1/config/user", &bob).await, empty);
        assert_eq!(served.read("/api/v1/config/user", &root).await, empty);
        assert_eq!(
            served.read("/api/v1/config/system", &root).await,
            values("2")
        );

        let refused = put("/api/v1/config/user/providers/own", &alice, "dialect: [x]").await;
        assert_eq!(
            refused.refusal(),
            (StatusCode::UNPROCESSABLE_ENTITY, "invalid_config")
        );
        let diagnostic = &refused.body["diagnostics"][0];
        let place = json!({
            "layer": "user", "section": "providers", "name": "own", "line": 1, "column": 10,
            "path": "providers.own.dialect",
        });
        for (field, value) in place.as_object().unwrap() {
            assert_eq!(&diagnostic[field], value, "{field}: {diagnostic}");
        }
        // A section, an entry's name or a key is printable text, without the spaces
        // around it, or the path is unreadable.
        for path in [
            "mcp/a%0Ab%1B%5B31m",
            "mc%E2%80%AEp/own",
            "%20max_child_depth",
            &format!("mcp/{}", "a".repeat(201)),
        ] {
            let path = format!("/api/v1/config/user/{path}");
            let refused = put(&path, &alice, "{transport: stdio, start_command: [x]}").await;
            assert_eq!(
                refused.refusal(),
                (StatusCode::BAD_REQUEST, "request"),
                "{path}"
            );
        }
        assert_eq!(
            served.read("/api/v1/config/user", &alice).await,
            values("3")
        );

        let sql = "SELECT count(*) FROM document WHERE account IS NOT NULL";
        let held = async || {
            let count = move |db: &skyhook::db::Db| {
                db.query_row(sql, Vec::new(), |row| Ok(row.get::<i64>(0)?))
            };
            served.app.layers.system.read(count).await.unwrap()
        };
        assert_eq!(held().await, Some(1));
        let deleted = served.send(Method::DELETE, "/api/v1/accounts/alice", &root, None);
        assert_eq!(deleted.await.status, StatusCode::NO_CONTENT);
        assert_eq!(held().await, Some(0));
    }

    /// A daemon is downloaded by the name of its platform, from the directory the server
    /// was given, by a signed-in caller or with a current enrolment token, the system's
    /// or an account's, and by nobody else. A platform it has no file for is refused,
    /// and so is a name that is no platform's, which reads no file whatever it spells.
    #[tokio::test]
    async fn a_daemon_is_downloaded_by_its_platforms_name_alone() {
        let daemons = tempfile::tempdir().unwrap();
        std::fs::write(daemons.path().join("linux-x86_64"), "the daemon").unwrap();
        std::fs::write(daemons.path().join("other"), "another file").unwrap();
        std::fs::create_dir(daemons.path().join("linux-aarch64")).unwrap();
        let served = Served::carrying(URL, Some(daemons.path())).await;
        let alice = served.bearer("alice").await;
        let download = async |served: &Served, name: &str, headers: &[Header]| {
            let path = format!("/download/daemon/{name}");
            served.send(Method::GET, &path, headers, None).await
        };
        let root = served.bearer("root").await;
        let rotated = served.rotate("/api/v1/machines/enrolment-token", &root);
        let rotated = [(AUTHORIZATION, format!("Bearer {}", rotated.await))];
        let machines = served.rotate("/api/v1/machines/enrolment-token", &root);
        let machines = [(AUTHORIZATION, format!("Bearer {}", machines.await))];
        let alices = served.rotate("/api/v1/account/enrolment-token", &alice);
        let alices = [(AUTHORIZATION, format!("Bearer {}", alices.await))];
        let token = alice[0].1.trim_start_matches("Bearer ");
        let cookie = [(COOKIE, format!("skyhook_sign_in={token}"))];
        for (name, headers) in [
            ("linux-x86_64", &alice[..]),
            ("linux-amd64", &cookie[..]),
            ("linux-x86_64", &machines[..]),
            ("linux-x86_64", &alices[..]),
        ] {
            let answer = download(&served, name, headers).await;
            assert_eq!(
                (answer.status, &answer.body),
                (StatusCode::OK, &json!("the daemon")),
                "{headers:?}"
            );
            let saved = answer.headers[CONTENT_DISPOSITION].to_str().unwrap();
            assert_eq!(saved, "attachment; filename=\"skyhook-daemon\"", "{name}");
        }
        let signed_out = (StatusCode::UNAUTHORIZED, "signed_out");
        for headers in [&[][..], &rotated[..]] {
            let answer = download(&served, "linux-x86_64", headers).await;
            assert_eq!(answer.refusal(), signed_out, "{headers:?}");
        }
        let none = (StatusCode::NOT_FOUND, "no_daemon");
        for name in ["linux-aarch64", "windows-x86_64"] {
            assert_eq!(
                download(&served, name, &alice).await.refusal(),
                none,
                "{name}"
            );
        }
        let unnamed = (StatusCode::BAD_REQUEST, "request");
        for name in [
            "other",
            "linux",
            "linux-x86_64-other",
            "..%2Fother",
            "plan9-x86_64",
        ] {
            let answer = download(&served, name, &machines).await;
            assert_eq!(answer.refusal(), unnamed, "{name}");
        }
        let bare = Served::at(URL).await;
        let alice = bare.bearer("alice").await;
        assert_eq!(
            download(&bare, "linux-x86_64", &alice).await.refusal(),
            none
        );
    }

    /// A peer's connector reaches a listening server through the WebSocket that its
    /// request's connection is switched to: it is enrolled and listed as online there,
    /// and dropped when it is revoked. A request that asks for no WebSocket is refused.
    #[tokio::test]
    async fn a_peer_links_through_a_websocket_on_the_servers_port() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = Served::at(&url).await;
        let app = router(served.app.clone());
        let serving = tokio::spawn(async move { axum::serve(listener, app).await });
        let _serving = AbortOnDropHandle::new(serving);
        let root = served.bearer("root").await;
        let token = served.rotate("/api/v1/machines/enrolment-token", &root);
        let token = token.await;
        let machine = Presenting {
            role: Linked::Machine,
            identity: &Identity::generate(),
            token: Some(&token),
            name: "peer",
        };
        let mut machine = dialing(&url, WebSocket::default(), machine);
        machine.admitted().await;
        let listed = served.online("/api/v1/machines", &root).await;
        let revoke = format!("/api/v1/machines/{}/revoke", listed["id"]);
        let revoked = served.send(Method::POST, &revoke, &root, None).await;
        assert_eq!(revoked.status, StatusCode::NO_CONTENT);
        machine.told(Refusal::Revoked).await;

        let plain = served.send(Method::GET, "/link/machine", &[], None).await;
        assert_eq!(plain.refusal(), (StatusCode::BAD_REQUEST, "request"));
    }
}
