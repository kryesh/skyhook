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
use skyhook_display::{Refusal, wire::Changed};
use skyhook_link::{Messages, Offer, Socket, messages};
use tokio::sync::{broadcast, oneshot};

use super::{App, auth, websocket::switch};
use crate::{
    Error,
    account::Caller,
    link::{Accepted, Class},
    sessions::{Connection, Tethered},
};

pub(super) fn routes() -> Router<App> {
    Router::new().route("/display", get(display))
}

/// The most bytes of a frame the server reads from a signed-in client, which frames its
/// messages in pieces of this or less. The server sends frames within a link's message,
/// inside the message limits of common reverse proxies.
const FRAME: usize = 1024 * 1024;

/// Switch the connection of a request signed in as an account to a WebSocket, and serve
/// that account's sessions on it. A request that is not signed in, that presents the
/// cookie from another origin, or that asks for no WebSocket is refused, and nothing it
/// sends is read as the display protocol.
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
    let Connection {
        sessions,
        departure,
        held,
        changes,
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
    let ended = served((sessions, changes), socket, departure, left).await;
    drop(held);
    tracing::info!(%account, ended, "a display connection ended");
}

/// Serve `sessions` on `socket`, telling the client what `changes` says changed, until the
/// client leaves, which `left` says, or `departure` says why the server ends the
/// connection: why it ended. Every stream of the connection's viewers has ended by then,
/// and what each ended with was written before the socket closed, as far as the client
/// took it.
async fn served(
    (sessions, changes): (local::Sessions, broadcast::Receiver<Changed>),
    socket: impl Socket,
    departure: impl Future<Output = Refusal> + Send + 'static,
    left: &str,
) -> String {
    let Messages {
        incoming,
        outgoing,
        sent,
    } = messages(socket);
    let (told, mut why) = oneshot::channel();
    let departure = async move {
        let departed = departure.await;
        drop(told.send(departed.to_string()));
        departed
    };
    let served = display::serve(sessions, incoming, outgoing, departure, changes).await;
    let _ = sent.await;
    match (why.try_recv(), served) {
        (Ok(why), _) => why,
        (Err(_), Ok(())) => left.to_owned(),
        (Err(_), Err(error)) => error.to_string(),
    }
}

/// Serve the terminal of a client, admitted on `accepted` as a display connection, its
/// account's sessions, rooted in the directory the terminal offers first, of the product
/// it names there; until the terminal leaves or is lost, the client's enrolment ends or
/// its account is deleted.
pub(super) async fn tethered<S: Socket>(app: App, accepted: Accepted<S>) {
    let Accepted {
        peer, mut socket, ..
    } = accepted;
    let (client, name) = (peer.id, &peer.name);
    let Offer {
        terminal,
        root,
        product,
    } = match Offer::heard(&mut socket).await {
        Ok(offer) => offer,
        Err(error) => {
            return tracing::info!(peer = client.0, %name, %error, "a client offered no root");
        }
    };
    let Ok(product) = product.parse() else {
        return tracing::info!(peer = client.0, %name, %product, "a client named no product");
    };
    // The display endpoint admits clients alone.
    let Class::Client(_) = peer.class else {
        return tracing::warn!(peer = client.0, %name, "a machine reached the display endpoint");
    };
    let account = match app.links.display(client).await {
        Ok(Some(account)) => account,
        // Its next connection is told so.
        Ok(None) => {
            return tracing::warn!(peer = client.0, %name, "a client was revoked as it connected");
        }
        Err(error) => {
            return tracing::error!(peer = client.0, %error, "the store failed a client's display");
        }
    };
    let named = account.name.clone();
    tracing::info!(account = %named, peer = client.0, %name, "a command line's display connection started");
    // Once this connection goes while no control connection of the terminal is held,
    // the terminal is gone, and so are the sessions it roots.
    let displaying = app.links.online.displaying(client, terminal);
    let tethered = Tethered {
        account,
        client,
        terminal,
        root,
        product,
        gone: displaying.gone.clone(),
    };
    let Connection {
        sessions,
        departure,
        held,
        changes,
    } = match app.tethered(tethered).await {
        Ok(connection) => connection,
        Err(refusal) => {
            return tracing::info!(
                account = %named, peer = client.0, ended = %refusal,
                "a command line's display connection was refused"
            );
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
    let ended = served((sessions, changes), socket, departure, left).await;
    drop(held);
    tracing::info!(account = %named, peer = client.0, ended, "a command line's display connection ended");
}

#[cfg(test)]
mod tests {
    use axum::http::{
        Method, StatusCode,
        header::{AUTHORIZATION, COOKIE, ORIGIN},
    };
    use skyhook_display::Attendance::Attended;
    use skyhook_display::{List, Refusal};

    use crate::{account::tests::caller, sessions::tests::Hosted, tests::bounded};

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
        bounded(sessions.call(List)).await.unwrap();
    }

    /// A signed-in connection that keeps beginning messages it never finishes is
    /// disconnected once it holds more unfinished than a connection may.
    #[tokio::test]
    async fn a_connection_holding_too_many_unfinished_messages_is_disconnected() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use skyhook_base::limits::Unfinished;
        use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest as _};
        let hosted = Hosted::start().await;
        let url = format!("{}/display", hosted.origin().replace("http://", "ws://"));
        let mut request = url.into_client_request().unwrap();
        let (name, bearer) = hosted.bearer("alice").await;
        request.headers_mut().insert(name, bearer.parse().unwrap());
        let address = hosted.origin().replace("http://", "");
        let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
        let (mut socket, _) = tokio_tungstenite::client_async(request, tcp).await.unwrap();
        let mut hello = vec![0u8];
        let versions = crate::sessions::tests::plain();
        hello.extend(skyhook_display::codec::encode(&versions).unwrap());
        socket.send(Message::Binary(hello.into())).await.unwrap();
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
            let listed = sessions.call(List).await;
            listed.err().filter(|refusal| refusal == why)
        };
        let signed_out = Refusal::SignedOut;
        crate::tests::until(async || lost(&ending, &signed_out).await).await;

        bounded(deleted.call(List)).await.unwrap();
        let root = [hosted.bearer("root").await];
        let path = "/api/v1/accounts/alice";
        let deleting = crate::http::tests::answered(&hosted.app, Method::DELETE, path, &root, None);
        assert_eq!(deleting.await.status, StatusCode::NO_CONTENT);
        let deleted_too = Refusal::Closed(skyhook_display::Closure::AccountDeleted);
        crate::tests::until(async || lost(&deleted, &deleted_too).await).await;
    }
}
