//! The display endpoint: the WebSocket a signed-in account's front end opens, views and
//! drives its sessions through, speaking the library's display protocol in binary
//! messages, each a frame of it; and the same protocol on a tethered command line's
//! display connection, which the link's handshake admits instead of a sign-in.

use axum::{
    Router,
    extract::{Request, State},
    response::Response,
    routing::get,
};
use skyhook::display::{self, local};
use skyhook_display::Refusal;
use skyhook_display::wire::{BrowserHello, Roots, ServedPage, TerminalHello, TerminalTold};
use skyhook_link::{Messages, Offer, Socket, Terminal, messages};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{App, auth, websocket::switch};
use crate::{
    Error,
    account::{AccountName, Caller},
    link::{Accepted, Class, Owner, PeerId, Role},
    sessions::{Attached, Connection, Tethered},
};

pub(super) fn routes() -> Router<App> {
    Router::new().route("/display", get(display))
}

/// The most bytes of a frame the server reads from a signed-in client, which frames its
/// messages in pieces of this or less. The server sends frames within a link's message,
/// inside the message limits of common reverse proxies.
const FRAME: usize = 1024 * 1024;

/// Switch the connection of a request signed in as an account to a WebSocket, and serve
/// that account's sessions on it. Check the sign-in and any required cookie origin
/// before switching, so nothing from a refused request is read as the display protocol.
async fn display(State(app): State<App>, request: Request) -> Result<Response, Error> {
    let (parts, body) = request.into_parts();
    let refusing = |error: Error| {
        tracing::info!(reason = %error, "refused a display connection");
        error
    };
    let caller = auth::upgrading(&parts, &app).await.map_err(refusing)?;
    let request = Request::from_parts(parts, body);
    let served = app.clone();
    let serving = move |socket| serve(served, caller, socket);
    switch(&app, request, FRAME, serving).map_err(refusing)
}

/// Serve `caller`'s account its sessions on `socket`, until the client leaves or is
/// lost, the account is deleted, or the sign-in ends.
async fn serve(app: App, caller: Caller, socket: impl Socket) {
    let account = caller.account.name.clone();
    tracing::info!(%account, "a display connection started");
    let (sign_in, account_name) = (caller.sign_in, account.clone());
    let told = ServedPage {
        build: app.web.build(),
    };
    let Connection {
        sessions,
        departure,
        held,
    } = match app.connect(caller).await {
        Ok(connection) => connection,
        Err(refusal) => {
            return tracing::info!(%account, ended = %refusal, "a display connection was refused");
        }
    };
    let (ended, departed) = (held.ended(), departure.ended());
    let departure = async move {
        tokio::select! {
            why = departed => why,
            why = ended => why,
            displayed = app.accounts.displaying(sign_in) => match displayed {
                Ok(()) => Refusal::SignedOut,
                Err(error) => {
                    tracing::error!(%account_name, %error, "a display connection's use was not recorded");
                    Refusal::StoreFailed
                }
            },
        }
    };
    let left = "the client left or was lost";
    let departure = (departure, held.hushed());
    let ended = served::<BrowserHello>((sessions, told), socket, departure, left).await;
    drop(held);
    tracing::info!(%account, ended, "a display connection ended");
}

/// Serve `sessions` on `socket` to a client that greets with an `H`, telling it `told` as
/// it welcomes it, until the client leaves, which `left` says, or `departure` says why the
/// server ends the connection, pushed nothing once it is `hushed`: why it ended. Every
/// stream of the connection's viewers has ended by then, and what each ended with was
/// written before the socket closed, as far as the client took it.
async fn served<H: display::Hello>(
    (sessions, told): (local::Sessions, H::Told),
    socket: impl Socket,
    (departure, hushed): (
        impl Future<Output = Refusal> + Send + 'static,
        CancellationToken,
    ),
    left: &str,
) -> String {
    let Messages {
        incoming,
        outgoing,
        sent,
    } = messages(socket);
    let (telling, mut why) = oneshot::channel();
    let departure = async move {
        let departed = departure.await;
        drop(telling.send(departed.to_string()));
        departed
    };
    let ends = (departure, hushed);
    let served = display::serve::<H, _, _>(sessions, told, incoming, outgoing, ends);
    let served = served.await;
    let _ = sent.await;
    match (why.try_recv(), served) {
        (Ok(why), _) => why,
        (Err(_), Ok(())) => left.to_owned(),
        (Err(_), Err(error)) => error.to_string(),
    }
}

/// Serve the command line admitted on `accepted` as a display connection the sessions it
/// reaches of its account, of the product it names in what it offers first: a client's
/// terminal those rooted in the directory it offers, and a command line attached through
/// the key of one of its account's own machines those rooted on that machine; until it
/// leaves or is lost, its peer's enrolment ends or its account is deleted. Each kind of
/// offer is a peer's of one class, and any other ends the connection.
pub(super) async fn peer<S: Socket>(app: App, accepted: Accepted<S>) {
    let Accepted {
        peer, mut socket, ..
    } = accepted;
    let (id, name) = (peer.id, &peer.name);
    let offer = match Offer::heard(&mut socket).await {
        Ok(offer) => offer,
        Err(error) => {
            return tracing::info!(peer = id.0, %name, %error, "a command line offered nothing");
        }
    };
    let (Offer::Terminal { product, .. } | Offer::Machine { product }) = &offer;
    let Ok(product) = product.parse() else {
        return tracing::info!(peer = id.0, %name, %product, "a command line named no product");
    };
    let account = match app.links.display(id).await {
        Ok(Some(account)) => account,
        Ok(None) => {
            tracing::warn!(peer = id.0, %name, "a peer was revoked as it connected");
            let Messages {
                incoming,
                outgoing,
                sent,
            } = messages(socket);
            display::refuse::<TerminalHello, _, _>(incoming, outgoing, Refusal::KeyRevoked).await;
            let _ = sent.await;
            return;
        }
        Err(error) => {
            return tracing::error!(peer = id.0, %error, "the store failed a peer's display");
        }
    };
    let named = account.name.clone();
    tracing::info!(account = %named, peer = id.0, %name, "a command line's display connection started");
    let connected = chrono::Utc::now().timestamp_millis();
    match (offer, peer.class) {
        (
            Offer::Terminal {
                terminal,
                root,
                file,
                ..
            },
            Class::Client(_),
        ) => {
            // Once this connection goes while no control connection of the terminal is
            // held, the terminal is gone, and so are the sessions it roots.
            let shown = skyhook_display::Terminal {
                connected,
                serving: Some(skyhook_display::Serving {
                    root: root.clone(),
                    file,
                }),
            };
            let host = (Role::Client, id);
            let displaying = app.links.displaying(host, terminal, shown).await;
            let tethered = Tethered {
                account,
                client: id,
                terminal,
                root,
                product,
                gone: displaying.gone.clone(),
            };
            serve_peer(
                app.tethered(tethered).await,
                Roots::Own,
                socket,
                (id, &named),
            )
            .await;
            app.links.undisplayed(host, displaying).await;
        }
        (Offer::Machine { .. }, Class::Machine(Owner::Account(_))) => {
            // Shown on the machine's row while it lasts, as a terminal that serves nothing.
            let shown = skyhook_display::Terminal {
                connected,
                serving: None,
            };
            let host = (Role::Machine, id);
            let displaying = app
                .links
                .displaying(host, Terminal::generate(), shown)
                .await;
            let attached = Attached {
                account,
                machine: id,
                product,
            };
            let roots = Roots::Machine(id.into());
            serve_peer(app.attached(attached).await, roots, socket, (id, &named)).await;
            app.links.undisplayed(host, displaying).await;
        }
        (_, class) => {
            tracing::warn!(peer = id.0, ?class, %name, "a peer offered what its kind does not");
        }
    }
}

/// Serve the display connection `socket` of the command line of the peer `id`, of the
/// account named `named`, as `connection` says, telling it its sessions are rooted as
/// `roots` says, until it leaves or is lost, its peer's enrolment ends or its account is
/// deleted; or, where the server holds it no more, telling it why it is served nothing.
async fn serve_peer(
    connection: Result<Connection, Refusal>,
    roots: Roots,
    socket: impl Socket,
    (id, named): (PeerId, &AccountName),
) {
    let Connection {
        sessions,
        departure,
        held,
    } = match connection {
        Ok(connection) => connection,
        Err(refusal) => {
            tracing::info!(
                account = %named, peer = id.0, ended = %refusal,
                "a command line's display connection was refused"
            );
            let Messages {
                incoming,
                outgoing,
                sent,
            } = messages(socket);
            display::refuse::<TerminalHello, _, _>(incoming, outgoing, refusal).await;
            let _ = sent.await;
            return;
        }
    };
    let (ended, departed) = (held.ended(), departure.ended());
    let departure = async move {
        tokio::select! {
            why = departed => why,
            why = ended => why,
        }
    };
    let left = "the command line left or was lost";
    let departure = (departure, held.hushed());
    let told = TerminalTold { roots };
    let ended = served::<TerminalHello>((sessions, told), socket, departure, left).await;
    drop(held);
    tracing::info!(
        account = %named, peer = id.0, ended,
        "a command line's display connection ended"
    );
}

#[cfg(test)]
mod tests {
    use axum::http::{
        Method, StatusCode,
        header::{AUTHORIZATION, COOKIE, ORIGIN},
    };
    use futures_util::{SinkExt as _, StreamExt as _};
    use skyhook_display::Attendance::Attended;
    use skyhook_display::wire::{BrowserHello, Greeting, ServedPage};
    use skyhook_display::{List, Refusal, codec};
    use tokio::net::TcpStream;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest as _};

    use crate::{account::tests::caller, sessions::tests::Hosted, tests::bounded};

    /// A WebSocket to the display endpoint signed in as alice, on which nothing is said yet.
    async fn opened(hosted: &Hosted) -> WebSocketStream<TcpStream> {
        let url = format!("{}/display", hosted.origin().replace("http://", "ws://"));
        let mut request = url.into_client_request().unwrap();
        let (name, bearer) = hosted.bearer("alice").await;
        request.headers_mut().insert(name, bearer.parse().unwrap());
        let address = hosted.origin().replace("http://", "");
        let tcp = TcpStream::connect(address).await.unwrap();
        tokio_tungstenite::client_async(request, tcp)
            .await
            .unwrap()
            .0
    }

    /// `hello` as the whole message it is on the wire.
    fn greeting(hello: BrowserHello) -> Message {
        let mut message = vec![0u8];
        message.extend(codec::encode(&hello).unwrap());
        Message::Binary(message.into())
    }

    /// A display connection is served to a sign-in alone: a client presenting none is
    /// refused, and so is a browser's cookie from another origin than the server's, or
    /// from none; the cookie from the server's own origin, like a bearer, is served.
    #[tokio::test]
    async fn a_display_connection_needs_a_sign_in_and_the_cookie_its_own_origin() {
        let hosted = Hosted::start().await;
        assert_eq!(
            hosted.display(&[]).await.err(),
            Some(StatusCode::UNAUTHORIZED)
        );
        let cookie = (
            COOKIE,
            format!("skyhook_sign_in={}", hosted.token("alice").await),
        );
        let refused = Some(StatusCode::FORBIDDEN);
        assert_eq!(
            hosted.display(std::slice::from_ref(&cookie)).await.err(),
            refused
        );
        let elsewhere = (ORIGIN, "http://elsewhere.example".to_owned());
        let elsewhere = [cookie.clone(), elsewhere];
        assert_eq!(hosted.display(&elsewhere).await.err(), refused);
        let own = [cookie, (ORIGIN, hosted.origin())];
        let sessions = hosted.display(&own).await.unwrap();
        bounded(sessions.call(List::newest())).await.unwrap();
    }

    /// A signed-in connection that keeps beginning messages it never finishes is
    /// disconnected once it holds more unfinished than a connection may.
    #[tokio::test]
    async fn a_connection_holding_too_many_unfinished_messages_is_disconnected() {
        use skyhook_base::limits::Unfinished;
        let hosted = Hosted::start().await;
        let mut socket = opened(&hosted).await;
        socket.send(greeting(BrowserHello::SPOKEN)).await.unwrap();
        while !matches!(bounded(socket.next()).await, Some(Ok(Message::Binary(_)))) {}
        for id in 0..=Unfinished::CONNECTION.messages as u32 {
            let mut piece = vec![1u8];
            piece.extend(id.to_be_bytes());
            piece.push(7);
            socket.send(Message::Binary(piece.into())).await.unwrap();
        }
        let ended = async {
            loop {
                match socket.next().await {
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
        };
        bounded(ended).await;
    }

    /// A browser is compared by the display protocol alone: one of another is answered
    /// with the server's, and the connection ends; one of the server's is welcomed and
    /// told the build of the page the server serves.
    #[tokio::test]
    async fn a_browser_of_another_display_protocol_is_told_the_servers_and_one_of_its_own_the_build()
     {
        let hosted = Hosted::start().await;
        let answer = async |hello: BrowserHello| {
            let mut socket = opened(&hosted).await;
            socket.send(greeting(hello)).await.unwrap();
            let Some(Ok(Message::Binary(answer))) = bounded(socket.next()).await else {
                panic!("a browser speaking {hello} is answered");
            };
            let answer = codec::decode(&answer[1..]).unwrap();
            (answer, socket)
        };
        let other = BrowserHello {
            display: BrowserHello::SPOKEN.display + 1,
        };
        let (mismatch, mut socket) = answer(other).await;
        assert!(matches!(
            mismatch,
            Greeting::<_, ServedPage>::Mismatch(told) if told == BrowserHello::SPOKEN
        ));
        match bounded(socket.next()).await {
            Some(Ok(Message::Close(_)) | Err(_)) | None => {}
            Some(Ok(message)) => panic!("{message:?} followed a mismatch"),
        }
        let (welcome, _) = answer(BrowserHello::SPOKEN).await;
        let build = hosted.app.web.build();
        assert!(matches!(
            welcome,
            Greeting::<BrowserHello, _>::Welcome { told: ServedPage { build: told }, .. } if told == build
        ));
    }

    /// A connection ends as its sign-in does, a stream it observes with it, and as its
    /// account is deleted, its client told which.
    #[tokio::test]
    async fn a_connection_ends_with_its_sign_in_and_its_account() {
        use skyhook_display::Opening;
        let hosted = Hosted::start().await;
        let token = hosted.token("alice").await;
        let bearer = (AUTHORIZATION, format!("Bearer {token}"));
        let ending = hosted.display(std::slice::from_ref(&bearer)).await.unwrap();
        let deleted = hosted.connect("alice").await;
        let session = crate::sessions::tests::chat(&deleted, None)
            .await
            .facts()
            .id;
        let watching = bounded(ending.open(Opening::resume(session, Attended)))
            .await
            .unwrap();
        let mut updates = bounded(watching.observe()).await.unwrap().updates;
        let alice = caller(&hosted.app.accounts, "alice").await;
        let parsed = crate::token::Token::parse(&token).unwrap();
        let signed_in = hosted
            .app
            .accounts
            .authenticate(&parsed, chrono::Utc::now());
        let signed_in = signed_in.await.unwrap().unwrap();
        let ended = hosted
            .app
            .accounts
            .sign_out(alice.leave(), signed_in.sign_in);
        ended.await.unwrap();
        bounded(async { while updates.recv().await.is_ok() {} }).await;
        let lost = async |sessions: &skyhook::display::Sessions, why: &Refusal| {
            let listed = sessions.call(List::newest()).await;
            listed.err().filter(|refusal| refusal == why)
        };
        let signed_out = Refusal::SignedOut;
        crate::tests::until(async || lost(&ending, &signed_out).await).await;

        bounded(deleted.call(List::newest())).await.unwrap();
        let root = [hosted.bearer("root").await];
        let path = "/api/v1/accounts/alice";
        let deleting = crate::http::tests::answered(&hosted.app, Method::DELETE, path, &root, None);
        assert_eq!(deleting.await.status, StatusCode::NO_CONTENT);
        let deleted_too = Refusal::Closed(skyhook_display::Closure::AccountDeleted);
        crate::tests::until(async || lost(&deleted, &deleted_too).await).await;
    }

    /// A command line's display connection is served only as what its peer is: an own
    /// machine's key that offers a terminal, and a client's key that offers to attach, are
    /// each ended before the server welcomes them, while each served as what it is is
    /// welcomed.
    #[tokio::test]
    async fn a_command_line_is_served_only_as_what_its_key_is() {
        use skyhook_display::wire::TerminalTold;
        use skyhook_link::{Endpoint, Identity, Offer, Purpose, Sent, WebSocket, admit, messages};
        let hosted = Hosted::start().await;
        let bench = crate::sessions::tests::owned(&hosted, "alice", "bench").await;
        let client = crate::sessions::tests::registered(&hosted, "alice").await;
        let server = hosted.origin().parse().unwrap();
        let endpoint = Endpoint {
            server: &server,
            purpose: Purpose::Display,
            protocol: skyhook_display::wire::VERSION,
        };
        let welcomed = async |identity: &Identity, offer: Offer| {
            let dial = WebSocket::default();
            let admitted = admit(&dial, &endpoint, identity, "peer", None);
            let mut socket = bounded(admitted).await.unwrap().socket;
            let offer = skyhook_display::codec::encode(&offer).unwrap();
            socket.send(Sent::Binary(offer.into())).await.unwrap();
            let display = messages(socket);
            let hello = crate::sessions::tests::plain();
            let connected = skyhook_display::remote::Sessions::connect(
                display.incoming,
                display.outgoing,
                hello,
            );
            let connected: Result<(_, TerminalTold, _), _> = bounded(connected).await;
            connected.is_ok()
        };
        let terminal = || Offer::Terminal {
            terminal: skyhook_link::Terminal::generate(),
            root: "/w".to_owned(),
            product: "skyhook".to_owned(),
            file: skyhook_config::shown::Shown::default(),
        };
        let machine = || Offer::Machine {
            product: "skyhook".to_owned(),
        };
        assert!(!welcomed(&bench.identity, terminal()).await);
        assert!(!welcomed(&client, machine()).await);
        assert!(welcomed(&bench.identity, machine()).await);
        assert!(welcomed(&client, terminal()).await);
    }
}
