//! The server's one port: a health check, the management API under `/api/v1`, sign-in
//! by OIDC under `/sign-in/oidc`, the link's endpoints under `/link`, the daemon binaries
//! under `/download`, and the web client at every other path.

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
    http::{HeaderMap, header::ACCEPT_ENCODING},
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
mod web;
mod websocket;

pub(crate) use auth::OwnOrigin;
pub(crate) use web::Site;
pub use web::WebClient;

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
        .merge(web::routes(app.web.clone()))
        .method_not_allowed_fallback(async || crate::Error::NoMethod)
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn(logged))
        .with_state(app)
}

/// Whether `Accept-Encoding` names `encoding` at a weight above zero.
fn accepts_encoding(headers: &HeaderMap, encoding: &str) -> bool {
    let accepted = headers.get_all(ACCEPT_ENCODING).iter();
    let codings = accepted.filter_map(|value| value.to_str().ok());
    codings.flat_map(|value| value.split(',')).any(|coding| {
        let mut parts = coding.split(';').map(str::trim);
        let named = parts
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(encoding));
        let weight = parts.find_map(|part| part.strip_prefix("q="));
        named && weight.is_none_or(|weight| weight.parse::<f32>().is_ok_and(|q| q > 0.0))
    })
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
    pub(crate) use super::websocket::serve as link;
    use std::{
        net::Ipv4Addr,
        path::{Path, PathBuf},
    };

    use axum::{
        body::Body,
        http::{
            HeaderMap, HeaderName, Method, StatusCode,
            header::{
                AUTHORIZATION, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_TYPE,
                COOKIE, ETAG, IF_NONE_MATCH, ORIGIN, SET_COOKIE, VARY,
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
        pub(super) routes: Router,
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
                routes: router(app.clone()),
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
            let web = crate::WebClient::default();
            let (app, _) = Server::start(settings, read, products, web).await.unwrap();
            Self {
                _directory: data,
                data: directory,
                routes: router(app.clone()),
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
            dispatch(self.routes.clone(), method, path, headers, body).await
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

        /// The one machine listed for `headers`, once it is connected.
        async fn online(&self, headers: &[Header]) -> Value {
            until(async || {
                let listed = self.read("/api/v1/machines", headers).await;
                (!listed[0]["connected"].is_null()).then(|| listed[0].clone())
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
        dispatch(router(app.clone()), method, path, headers, body).await
    }

    async fn dispatch(
        routes: Router,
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
        let response = routes.oneshot(request.unwrap());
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

    /// A stranger, who presents no sign-in or one that does not stand, is told only how
    /// to sign in and the build of the page. The holder of a sign-in is also told the server's version, the public URL as
    /// its peers name it, and the platforms the server has a daemon for; an admin, also
    /// whether roles follow the OIDC provider. Where OIDC alone signs in, no password is
    /// offered.
    #[tokio::test]
    async fn the_server_tells_a_stranger_its_sign_in_methods_and_a_holder_more() {
        const OIDC: [(&str, &str); 3] = [
            ("SKYHOOK_OIDC_ISSUER", "https://id.example"),
            ("SKYHOOK_OIDC_CLIENT_ID", "skyhook"),
            ("SKYHOOK_OIDC_CLIENT_SECRET", "secret"),
        ];
        let daemons = tempfile::tempdir().unwrap();
        std::fs::write(daemons.path().join("linux-x86_64"), "the daemon").unwrap();
        let directory = daemons.path().to_str().unwrap();
        let served = Served::started(&[
            ("SKYHOOK_PUBLIC_URL", "HTTPS://Skyhook.Example/hosted/"),
            ("SKYHOOK_DAEMONS_DIR", directory),
            ("SKYHOOK_OIDC_ADMIN_ROLE", "admins"),
            OIDC[0],
            OIDC[1],
            OIDC[2],
        ])
        .await;
        account(served.accounts(), "root", Role::Admin).await;
        account(served.accounts(), "alice", Role::User).await;
        let build = served.app.web.build().to_string();
        let stranger = json!({"sign_in": {"oidc": true, "password": true}, "build": build});
        let unknown = [(AUTHORIZATION, format!("Bearer {}", "0".repeat(64)))];
        for headers in [&[][..], &unknown] {
            assert_eq!(served.read("/api/v1/server", headers).await, stranger);
        }
        let mut held = stranger.clone();
        held["version"] = json!(env!("CARGO_PKG_VERSION"));
        held["public_url"] = json!("https://skyhook.example/hosted");
        held["daemons"] = json!([{"os": "linux", "arch": "x86_64"}]);
        let alice = served.bearer("alice").await;
        assert_eq!(served.read("/api/v1/server", &alice).await, held);
        let mut administered = held;
        administered["roles_follow_oidc"] = json!(true);
        let root = served.bearer("root").await;
        assert_eq!(served.read("/api/v1/server", &root).await, administered);

        let only = [("SKYHOOK_SIGN_IN", "oidc")];
        let only = Served::started(&[&only[..], &OIDC].concat()).await;
        let methods = only.read("/api/v1/server", &[]).await;
        assert_eq!(
            methods,
            json!({"sign_in": {"oidc": true, "password": false}, "build": build})
        );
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

    /// A configured public origin is required for changes by cookie. A bearer token
    /// says nothing of where it comes from, and counts alone when presented.
    #[tokio::test]
    async fn a_configured_origin_is_required_for_changes_by_cookie_but_not_by_bearer() {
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
        let depth = json!({"value": 3});
        for (method, path, body) in [
            (Method::GET, "/api/v1/accounts", None),
            (Method::POST, "/api/v1/accounts", Some(&new)),
            (Method::DELETE, "/api/v1/accounts/root", None),
            (Method::PUT, "/api/v1/accounts/alice/role", Some(&role)),
            (Method::PUT, "/api/v1/accounts/root/password", Some(&reset)),
            (Method::POST, "/api/v1/accounts/root/enrolment-token", None),
            (Method::POST, "/api/v1/machines/enrolment-token", None),
            (Method::GET, "/api/v1/machines/enrolment-token", None),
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

    /// A user is listed the machines an admin granted its account and no others, as ones
    /// it uses, with nothing of whom else they are granted to. An admin reads the system's
    /// enrolment token, is listed every machine, with whom each of the system's is granted
    /// to and that it uses none it was not granted, and sets a machine's name, workspace
    /// and whether it is a target with one change, each given leaving the others.
    #[tokio::test]
    async fn a_user_is_listed_the_machines_granted_to_its_account() {
        let served = Served::at(URL).await;
        let (root, alice) = (served.bearer("root").await, served.bearer("alice").await);
        let token = served.read("/api/v1/machines/enrolment-token", &root).await;
        let token = token["token"].as_str();
        let identity = Identity::generate();
        let mut machine = peer(&served.app, Linked::Machine, &identity, token);
        machine.admitted().await;
        let listed = served.online(&root).await;
        assert_eq!(listed["key"], identity.public_key().to_string());
        assert_eq!(
            (&listed["uses"], &listed["grants"]),
            (&json!(false), &json!([]))
        );
        let granted = async || served.read("/api/v1/machines", &alice).await;
        assert_eq!(granted().await, json!([]));

        let machine = format!("/api/v1/machines/{}", listed["id"]);
        let change = async |method: Method, path: &str, body: Option<Value>| {
            let path = format!("{machine}/{path}");
            served.send(method, &path, &root, body.as_ref()).await
        };
        let grant = change(Method::PUT, "grants/alice", None).await;
        assert_eq!(grant.status, StatusCode::NO_CONTENT);
        let alices = granted().await;
        let shown = json!([listed["id"], listed["key"], true, null]);
        let alices = &alices[0];
        let alices = json!([
            alices["id"],
            alices["key"],
            alices["uses"],
            alices["grants"]
        ]);
        assert_eq!(alices, shown);
        let roots = served.read("/api/v1/machines", &root).await;
        assert_eq!(roots[0]["grants"], json!(["alice"]));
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
            let online = listed.iter().all(|machine| !machine["connected"].is_null());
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
        let ids = |listed: Value| {
            Vec::from_iter(listed.as_array().unwrap().iter().map(|m| m["id"].clone()))
        };
        let listed = served.read("/api/v1/machines", &alice).await;
        assert_eq!(ids(listed), [system["id"].clone(), own["id"].clone()]);
        let listed = served.read("/api/v1/machines", &bob).await;
        assert_eq!(ids(listed), [bobs["id"].clone()]);

        let none = (StatusCode::NOT_FOUND, "no_machine");
        for machine in [&system, &bobs] {
            assert_eq!(rename(machine, &alice).await.refusal(), none);
            let revoked = send(Method::POST, &path(machine, "revoke"), &alice).await;
            assert_eq!(revoked.refusal(), none);
        }
        let refused = send(Method::PUT, &path(&own, "grants/bob"), &root).await;
        assert_eq!(refused.refusal(), none);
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
        // Listed offline once the server has let go of the connection it refused.
        let own = until(async || {
            let listed = served.read("/api/v1/machines", &alice).await;
            let own = listed[1].clone();
            own["connected"].is_null().then_some(own)
        })
        .await;
        assert_eq!(
            (&own["name"], &own["status"]),
            (&json!("laptop"), &json!("revoked"))
        );
        assert_eq!(send(Method::DELETE, &delete, &bob).await.refusal(), none);
        let deleted = send(Method::DELETE, &delete, &alice).await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        let listed = served.read("/api/v1/machines", &alice).await;
        assert_eq!(ids(listed), [system["id"].clone()]);
    }

    /// An account reads its own enrolment token, and lists and revokes its own clients;
    /// another account's are none of its. An admin lists every account's, rotates
    /// anyone's token, and deleting an account drops its clients and machines with it.
    #[tokio::test]
    async fn an_account_keeps_its_own_clients_and_an_admin_everyones() {
        let served = Served::at(URL).await;
        account(served.accounts(), "bob", Role::User).await;
        let (root, alice) = (served.bearer("root").await, served.bearer("alice").await);
        let bob = served.bearer("bob").await;
        let token = served.read("/api/v1/account/enrolment-token", &alice).await;
        let mut client = peer(
            &served.app,
            Linked::Client,
            &Identity::generate(),
            token["token"].as_str(),
        );
        client.admitted().await;
        let own = served.read("/api/v1/clients", &alice).await[0].clone();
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
            (&own[0]["status"], &own[0]["terminals"]),
            (&json!("revoked"), &json!([]))
        );

        let token = served.rotate("/api/v1/accounts/alice/enrolment-token", &root);
        let token = token.await;
        let mut peers = Vec::new();
        for role in [Linked::Client, Linked::Machine] {
            let mut peer = peer(&served.app, role, &Identity::generate(), Some(&token));
            peer.admitted().await;
            peers.push(peer);
        }
        served.online(&root).await;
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
    /// answers what is refused, at its row and the path of the setting, and a path whose
    /// names are not printable text is unreadable. Deleting an account deletes its layer.
    #[tokio::test]
    async fn an_account_reads_its_own_configuration_layer_alone() {
        let served = Served::at("http://skyhook.example").await;
        account(served.accounts(), "bob", Role::User).await;
        let (root, alice) = (served.bearer("root").await, served.bearer("alice").await);
        let bob = served.bearer("bob").await;
        let put = async |path: &str, headers: &[Header], body: &str| {
            let body = json!({ "value": skyhook_config::yaml::from_str(body).unwrap() });
            served.send(Method::PUT, path, headers, Some(&body)).await
        };
        let depth = "/api/v1/config/user/max_child_depth";
        assert_eq!(put(depth, &alice, "3").await.status, StatusCode::NO_CONTENT);
        let system = "/api/v1/config/system/max_child_depth";
        assert_eq!(put(system, &root, "2").await.status, StatusCode::NO_CONTENT);
        let values = |value: u64| json!({"entries": [], "values": [{"key": "max_child_depth", "value": value, "revision": "1"}]});
        let empty = json!({"entries": [], "values": []});
        assert_eq!(served.read("/api/v1/config/user", &alice).await, values(3));
        assert_eq!(served.read("/api/v1/config/user", &bob).await, empty);
        assert_eq!(served.read("/api/v1/config/user", &root).await, empty);
        assert_eq!(served.read("/api/v1/config/system", &root).await, values(2));

        let refused = put("/api/v1/config/user/providers/own", &alice, "dialect: [x]").await;
        assert_eq!(
            refused.refusal(),
            (StatusCode::UNPROCESSABLE_ENTITY, "invalid_config")
        );
        let diagnostic = &refused.body["diagnostics"][0];
        let place = json!({
            "layer": "user", "section": "providers", "name": "own",
            "path": ["providers", "own", "dialect"],
        });
        for (field, value) in place.as_object().unwrap() {
            assert_eq!(&diagnostic[field], value, "{field}: {diagnostic}");
        }
        assert!(diagnostic.get("line").is_none(), "{diagnostic}");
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
        assert_eq!(served.read("/api/v1/config/user", &alice).await, values(3));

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

    /// The identity tag for the bytes `the daemon`.
    const DAEMON_TAG: &str =
        "\"sha256-9d94efdbb674fe17c0baa6c0e8eb29b40e33b6b43a288f014c2903560d8de9f8\"";

    /// A daemon is downloaded by the name of its platform, from the directory the server
    /// was given, by a signed-in caller or with a current enrolment token, the system's
    /// or an account's. A platform it has no file for is refused,
    /// and so is a name that is no platform's, which reads no file whatever it spells.
    #[tokio::test]
    async fn a_daemon_is_downloaded_by_its_platforms_name_alone() {
        let daemons = tempfile::tempdir().unwrap();
        std::fs::write(daemons.path().join("linux-x86_64"), "the daemon").unwrap();
        std::fs::write(daemons.path().join("other"), "another file").unwrap();
        std::fs::create_dir(daemons.path().join("linux-aarch64")).unwrap();
        let served = Served::carrying(URL, Some(daemons.path())).await;
        std::fs::write(daemons.path().join("linux-x86_64"), "replacement").unwrap();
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
            assert_eq!(answer.headers[ETAG], DAEMON_TAG);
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

    /// The same request identifies the machine and checks for a changed daemon.
    /// Neither its previous tag nor a client key lets it through when not enrolled.
    #[tokio::test]
    async fn a_machine_can_download_and_revalidate_only_while_enrolled() {
        use skyhook_link::download::authorization;

        let daemons = tempfile::tempdir().unwrap();
        std::fs::write(daemons.path().join("linux-x86_64"), "current").unwrap();
        let served = Served::carrying(URL, Some(daemons.path())).await;
        let path = "/download/daemon/linux-x86_64";
        let machine = Identity::generate();
        let client = Identity::generate();
        let proof = (AUTHORIZATION, authorization(&machine, path));
        let download =
            async |headers: &[Header]| served.send(Method::GET, path, headers, None).await;
        let refused = (StatusCode::UNAUTHORIZED, "signed_out");
        assert_eq!(
            download(std::slice::from_ref(&proof)).await.refusal(),
            refused
        );

        let alice = served.bearer("alice").await;
        let token = served
            .rotate("/api/v1/account/enrolment-token", &alice)
            .await;
        for (role, identity) in [(Linked::Machine, &machine), (Linked::Client, &client)] {
            peer(&served.app, role, identity, Some(&token))
                .admitted()
                .await;
        }
        let wrong = [(AUTHORIZATION, authorization(&client, path))];
        assert_eq!(download(&wrong).await.refusal(), refused);

        let stale = (IF_NONE_MATCH, format!("\"sha256-{}\"", "0".repeat(64)));
        let current = download(&[proof.clone(), stale]).await;
        assert_eq!(current.status, StatusCode::OK);
        assert_eq!(current.body, "current");
        assert_eq!(current.headers[CACHE_CONTROL], "private, no-cache");
        let tag = current.headers[ETAG].to_str().unwrap();
        let check = [proof, (IF_NONE_MATCH, tag.to_owned())];
        let unchanged = download(&check).await;
        assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
        assert_eq!(unchanged.body, "");
        assert_eq!(unchanged.headers[ETAG], tag);
        assert_eq!(unchanged.headers[CACHE_CONTROL], "private, no-cache");
        assert_eq!(download(&check[1..]).await.refusal(), refused);

        let listed = served.read("/api/v1/machines", &alice).await;
        let revoke = format!("/api/v1/machines/{}/revoke", listed[0]["id"]);
        let revoked = served.send(Method::POST, &revoke, &alice, None).await;
        assert_eq!(revoked.status, StatusCode::NO_CONTENT);
        assert_eq!(download(&check).await.refusal(), refused);
    }

    /// Both tags validate the installed executable. Only the identity tag is strong.
    #[tokio::test]
    async fn a_compressed_daemon_validates_the_executable_across_encodings() {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write as _;

        let daemons = tempfile::tempdir().unwrap();
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(b"the daemon").unwrap();
        let gzip = encoder.finish().unwrap();
        std::fs::write(daemons.path().join("windows-x86_64.gz"), &gzip).unwrap();
        let served = Served::carrying(URL, Some(daemons.path())).await;
        let path = "/download/daemon/windows-x86_64";
        let alice = served.bearer("alice").await;
        let plain = served.send(Method::GET, path, &alice, None).await;
        assert_eq!(plain.status, StatusCode::OK);
        assert_eq!(plain.body, "the daemon");
        assert_eq!(
            plain.headers[CONTENT_DISPOSITION],
            "attachment; filename=\"skyhook-daemon.exe\""
        );
        assert_eq!(plain.headers[VARY], "Accept-Encoding");
        assert_eq!(plain.headers[ETAG], DAEMON_TAG);

        let request = Request::builder()
            .uri(path)
            .header(AUTHORIZATION, &alice[0].1)
            .header(ACCEPT_ENCODING, "gzip, br")
            .body(Body::empty())
            .unwrap();
        let encoded = served.routes.clone().oneshot(request).await.unwrap();
        assert_eq!(encoded.status(), StatusCode::OK);
        assert_eq!(encoded.headers()[CONTENT_ENCODING], "gzip");
        let tag = plain.headers[ETAG].to_str().unwrap();
        let weak = format!("W/{tag}");
        assert_eq!(encoded.headers()[ETAG], weak);
        assert_eq!(encoded.headers()[VARY], "Accept-Encoding");
        let body = axum::body::to_bytes(encoded.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body, gzip);

        for (accept, condition, expected) in [
            ("gzip", tag, weak.as_str()),
            ("gzip;q=0", weak.as_str(), tag),
        ] {
            let headers = [
                alice[0].clone(),
                (ACCEPT_ENCODING, accept.to_owned()),
                (IF_NONE_MATCH, condition.to_owned()),
            ];
            let unchanged = served.send(Method::GET, path, &headers, None).await;
            assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
            assert_eq!(unchanged.headers[ETAG], expected);
            assert_eq!(unchanged.headers[VARY], "Accept-Encoding");
        }
    }

    /// With no public URL, a browser and a daemon can both use a different address
    /// from the listener. The daemon is enrolled and listed as online until revoked.
    /// A request that asks for no WebSocket is refused.
    #[tokio::test]
    async fn a_peer_links_through_a_websocket_on_the_servers_port() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://{address}");
        let served = Served::started(&[
            ("SKYHOOK_HTTP_IP", "0.0.0.0"),
            ("SKYHOOK_HTTP_PORT", &address.port().to_string()),
            ("SKYHOOK_ADMIN_NAME", "root"),
            crate::tests::ROOT_PASSWORD,
        ])
        .await;
        let app = served.routes.clone();
        let serving = tokio::spawn(async move { axum::serve(listener, app).await });
        let _serving = AbortOnDropHandle::new(serving);

        let cookie = format!("skyhook_sign_in={}", served.token("root").await);
        let root = [(COOKIE, cookie.clone())];
        use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
        let mut request = format!("ws://{address}/display")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert(COOKIE, cookie.parse().unwrap());
        request.headers_mut().insert(ORIGIN, url.parse().unwrap());
        let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
        let upgrade = tokio_tungstenite::client_async(request, tcp);
        let (mut display, _) = crate::tests::bounded(upgrade).await.unwrap();
        display.close(None).await.unwrap();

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
        let listed = served.online(&root).await;
        let revoke = format!("/api/v1/machines/{}/revoke", listed["id"]);
        let revoked = served.send(Method::POST, &revoke, &root, None).await;
        assert_eq!(revoked.status, StatusCode::NO_CONTENT);
        machine.told(Refusal::Revoked).await;

        let plain = served.send(Method::GET, "/link/machine", &[], None).await;
        assert_eq!(plain.refusal(), (StatusCode::BAD_REQUEST, "request"));
    }
}
