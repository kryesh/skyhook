//! A link's endpoints: each a WebSocket that a request's connection is switched to, and
//! from then on a connection of the link.

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    response::Response,
    routing::get,
};
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use skyhook_base::limits::MESSAGE_BYTES;
use skyhook_link::{Purpose, Role, Socket, Tungstenite};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        handshake::server::create_response_with_body,
        protocol::{Role as End, WebSocketConfig},
    },
};

use super::{App, display};
use crate::Error;

pub(super) fn routes() -> Router<App> {
    let purposes = [
        Purpose::Control(Role::Machine),
        Purpose::Control(Role::Client),
        Purpose::Stream,
        Purpose::Display,
    ];
    purposes.into_iter().fold(Router::new(), |routes, purpose| {
        // Nothing waits on the peer between the switch and the link's handshake, which
        // gives a peer only so long to prove itself.
        let upgrade = move |State(app): State<App>, request| async move {
            let served = app.clone();
            switch(&app, request, MESSAGE_BYTES, move |socket| {
                serve(served, purpose, socket)
            })
        };
        routes.route(purpose.path(), get(upgrade))
    })
}

/// Agree to switch `request`'s connection to a WebSocket that reads no message larger
/// than `limit`, and serve it by `serve` once the switch is made.
pub(super) fn switch<F>(
    app: &App,
    mut request: Request,
    limit: usize,
    serve: impl FnOnce(Tungstenite<TokioIo<Upgraded>>) -> F + Send + 'static,
) -> Result<Response, Error>
where
    F: Future<Output = ()> + Send,
{
    let agreed = create_response_with_body(&request, Body::empty);
    let response = agreed.map_err(|_| Error::NotWebSocket)?;
    let switched = request.extensions_mut().remove::<OnUpgrade>();
    let switched = switched.ok_or(Error::NotWebSocket)?;
    let endpoint = request.uri().path().to_owned();
    // Its reads end as the server closes its connections, before the connection under it
    // is cut, so whatever serves it closes it with a close.
    let closing = app.connections.closing.clone().cancelled_owned();
    app.connections.serve(async move {
        match switched.await {
            Ok(connection) => serve(socket(TokioIo::new(connection), limit, closing).await).await,
            Err(error) => {
                tracing::info!(endpoint, %error, "a connection was not switched to a WebSocket");
            }
        }
    });
    Ok(response)
}

pub(crate) async fn serve(app: App, purpose: Purpose, socket: impl Socket) {
    let Some(accepted) = app.links.admit(purpose, socket).await else {
        return;
    };
    match purpose {
        Purpose::Control(_) => app.links.control(accepted).await,
        Purpose::Stream => app.links.redeem(accepted).await,
        Purpose::Display => display::tethered(app, accepted).await,
    }
}

/// The server's end of a WebSocket on `stream`, whose opening exchange is done: it reads
/// no message larger than `limit`, and nothing once `closing` completes.
async fn socket<T>(
    stream: T,
    limit: usize,
    closing: impl Future<Output = ()> + Send + 'static,
) -> Tungstenite<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let limits = WebSocketConfig::default()
        .max_message_size(Some(limit))
        .max_frame_size(Some(limit));
    let socket = WebSocketStream::from_raw_socket(stream, End::Server, Some(limits));
    Tungstenite::ending(socket.await, closing)
}

#[cfg(test)]
pub(super) mod tests {
    use skyhook_link::{Identity, WebSocket};
    use tokio::io::DuplexStream;

    use super::*;
    use crate::{
        account::tests::caller,
        link::{
            Enrols,
            tests::{Presenting, dialing},
        },
        sessions::tests::Hosted,
    };

    /// The two ends of a WebSocket in memory, a peer's and the server's.
    pub(crate) async fn sockets() -> (Tungstenite<DuplexStream>, Tungstenite<DuplexStream>) {
        let (peer, server) = tokio::io::duplex(MESSAGE_BYTES);
        let peer = WebSocketStream::from_raw_socket(peer, End::Client, None);
        (
            Tungstenite::new(peer.await),
            socket(server, MESSAGE_BYTES, std::future::pending()).await,
        )
    }

    /// A stopping server closes its connections as WebSockets are closed: a daemon's
    /// control connection ends with the server's close, not as a connection reset.
    #[tokio::test]
    async fn a_stopping_server_closes_its_connections_with_a_close() {
        let mut hosted = Hosted::start().await;
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let token = hosted.app.links.rotate(root, Enrols::System).await.unwrap();
        let (identity, token) = (Identity::generate(), token.reveal());
        let peer = Presenting {
            role: Role::Machine,
            identity: &identity,
            token: Some(&token),
            name: "peer",
        };
        let mut daemon = dialing(&hosted.origin(), WebSocket::default(), peer);
        daemon.admitted().await;
        hosted.stop().await;
        let lost = daemon.lost().await;
        assert_eq!(lost.kind(), std::io::ErrorKind::UnexpectedEof, "{lost}");
    }
}
