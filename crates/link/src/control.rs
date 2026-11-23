//! The server's end of a peer's control connection. On it the server asks the peer for
//! streams; the peer dials each as a connection of its own and names the request it
//! answers by the ticket the request carried.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _, stream};
use serde::{Deserialize, Serialize};
use skyhook_worker::origin::transport::Transport;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::{
    handshake::Refusal,
    identity::{PublicKey, random},
    socket::{Sent, Socket, decode, encode, listen, receive, sent, transport},
};

/// Names one stream a server asked a peer for. It is random and admits nothing by
/// itself: a stream is the peer's by its key, and the ticket only says which.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct Ticket(#[serde(with = "serde_bytes")] [u8; 32]);

/// What a server sends on a control connection.
#[derive(Deserialize, Serialize)]
pub(crate) enum Request {
    /// The server holds this connection as its peer's, and asks for streams on it from
    /// now on. It is the first request on a connection, and one the server refuses
    /// instead is never sent it.
    Held,
    /// Dial a stream, present `ticket` on it, and serve `root` there.
    Open { ticket: Ticket, root: String },
    /// What a handshake answers this peer from now on. The connection closes after it.
    Refused(Refusal),
}

/// What a peer sends on its control connection.
#[derive(Deserialize, Serialize)]
pub(crate) enum Notice {
    /// The peer is stopping: the server ends what runs on its streams, ends them, and
    /// then closes the connection, which the peer awaits before it exits.
    Stopping,
    /// The peer serves no stream under `ticket`: the server refused it, or the stream it
    /// served has ended. A stream the server still awaits under the ticket never arrives.
    Unserved(Ticket),
}

/// The streams a server has asked its peers for that have not arrived, each under the
/// key of the peer asked and its ticket. One is shared by a server's control
/// connections and its stream endpoint.
#[derive(Clone, Default)]
pub struct Tickets(Arc<Mutex<Awaited>>);

/// Each stream awaited, with what ends it from the server's end.
type Awaited =
    HashMap<(PublicKey, Ticket), (oneshot::Sender<Transport>, WaitForCancellationFutureOwned)>;

/// Why a stream asked of a peer did not arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Unopened {
    /// With the control connection it was asked on.
    #[error("the peer's control connection was lost")]
    Lost,
    /// The peer said it serves no stream under the request's ticket; its control
    /// connection stands.
    #[error("the peer did not deliver the stream")]
    Unserved,
}

#[derive(Debug, thiserror::Error)]
pub enum Unredeemed {
    /// The socket failed, or what arrived on it was no ticket.
    #[error(transparent)]
    Socket(#[from] std::io::Error),
    /// Nobody waits for a stream of this peer's under the ticket it presented: the
    /// ticket was another peer's, was redeemed already, or its request is gone.
    #[error("the peer was asked for no stream under the ticket it presented")]
    Unissued,
}

impl Tickets {
    fn awaited(&self) -> MutexGuard<'_, Awaited> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The server's end of the control connection `socket`, admitted for the peer
    /// holding `key`: a handle to ask that peer for streams, and the connection itself,
    /// which is to be awaited and ends once the peer is gone, having closed the
    /// connection or fallen silent on it, or the handle is dropped.
    pub fn control<S: Socket>(
        &self,
        key: PublicKey,
        socket: S,
    ) -> (Control, impl Future<Output = ()> + Send + use<S>) {
        let (requests, asked) = mpsc::channel(1);
        let (refusal, refused) = watch::channel(None);
        let (stopping, told) = watch::channel(false);
        let (challenge, challenged) = mpsc::channel(1);
        let closed = CancellationToken::new();
        let (sink, heard) = listen(socket);
        let notices = Notices {
            stopping,
            tickets: self.clone(),
            key,
        };
        let control = Control {
            key,
            tickets: self.clone(),
            requests,
            refusal,
            told,
            challenge,
            alive: heard.alive(),
            closed: closed.clone(),
        };
        let connection = connection(sink, heard, asked, challenged, refused, notices, closed);
        (control, connection)
    }

    /// Hand the stream connection `socket`, admitted for the peer holding `key`, to
    /// whoever asked that peer for the stream whose ticket it presents, which it has as
    /// long to present as a handshake's answer.
    pub async fn redeem<S: Socket>(&self, key: PublicKey, mut socket: S) -> Result<(), Unredeemed> {
        let ticket = decode(&receive(&mut socket).await?)?;
        let awaited = self.awaited().remove(&(key, ticket));
        let (arrived, ending) = awaited.ok_or(Unredeemed::Unissued)?;
        let stream = transport(socket, ending);
        arrived.send(stream).map_err(|_| Unredeemed::Unissued)
    }
}

/// What a peer's notices on its control connection change.
struct Notices {
    /// Whether it said it is stopping.
    stopping: watch::Sender<bool>,
    /// The streams awaited of `key`, the peer's, none of which it serves once it says so.
    tickets: Tickets,
    key: PublicKey,
}

impl Notices {
    fn heard(&self, notice: Notice) {
        match notice {
            Notice::Stopping => drop(self.stopping.send_replace(true)),
            Notice::Unserved(ticket) => drop(self.tickets.awaited().remove(&(self.key, ticket))),
        }
    }
}

/// Send what the server asks on a control connection, pinging between, until the peer
/// is gone, nothing is left to ask, the peer is refused, or the connection is `closed`;
/// the peer's `notices` are heeded meanwhile.
async fn connection<S: Socket>(
    mut sink: futures_util::stream::SplitSink<S, Sent>,
    mut heard: crate::socket::Listening<futures_util::stream::SplitStream<S>>,
    mut asked: mpsc::Receiver<Request>,
    mut challenged: mpsc::Receiver<()>,
    mut refused: watch::Receiver<Option<Refusal>>,
    notices: Notices,
    closed: CancellationToken,
) {
    let requests = stream::poll_fn(|cx| asked.poll_recv(cx));
    let requests = requests.map(|request| encode(&request).map(Sent::Binary));
    let pings = stream::poll_fn(|cx| challenged.poll_recv(cx)).map(|()| Ok(Sent::Ping));
    let outgoing = stream::select(requests, pings);
    let refusal = async { *refused.wait_for(Option::is_some).await.ok()? };
    // What is heard but a notice is the peer's close, its loss or its silence.
    let hearing = async {
        while let Some(Ok(message)) = heard.next().await {
            match decode(&message) {
                Ok(notice) => notices.heard(notice),
                Err(_) => return,
            }
        }
    };
    let refused = tokio::select! {
        // Told before whatever else ended the connection with it: the handle that
        // refuses is dropped at once, and a terminal closes this connection once its
        // display connection ends, and reads on to hear why.
        biased;
        Some(refusal) = refusal => Some(refusal),
        () = closed.cancelled() => None,
        _ = sent(&mut sink, outgoing) => None,
        () = hearing => None,
    };
    // Those waiting for streams learn of the end first, whatever the socket still takes.
    drop(asked);
    if let Some(told) = refused.and_then(|refusal| encode(&Request::Refused(refusal)).ok()) {
        let _ = sink.send(Sent::Binary(told)).now_or_never();
    }
}

pub struct Control {
    key: PublicKey,
    tickets: Tickets,
    requests: mpsc::Sender<Request>,
    refusal: watch::Sender<Option<Refusal>>,
    /// Whether the peer said it is stopping.
    told: watch::Receiver<bool>,
    /// Asks the peer, out of turn, for a ping's answer.
    challenge: mpsc::Sender<()>,
    /// Told whenever anything is heard from the peer.
    alive: watch::Receiver<()>,
    closed: CancellationToken,
}

/// How long a peer challenged has to answer a ping before it is taken for lost: long
/// enough for a round trip over a slow network, short beside the silence that takes an
/// unchallenged connection for lost.
pub const CHALLENGE: std::time::Duration = std::time::Duration::from_secs(5);

impl Control {
    /// Whether the peer answers, within [`CHALLENGE`], a ping sent now: anything heard
    /// from it meanwhile is its answer. A ping asked for again before it is sent is sent
    /// once.
    pub async fn alive(&self) -> bool {
        let mut alive = self.alive.clone();
        alive.mark_unchanged();
        let _ = self.challenge.try_send(());
        matches!(
            tokio::time::timeout(CHALLENGE, alive.changed()).await,
            Ok(Ok(()))
        )
    }

    /// Completes once the peer says it is stopping, and never if it does not: it then
    /// waits for the server to close the connection.
    pub fn stopping(&self) -> impl Future<Output = ()> + Send + use<> {
        let mut told = self.told.clone();
        async move {
            if told.wait_for(|told| *told).await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// Close the connection, telling the peer nothing, and fail as lost the streams
    /// awaited on it, whoever holds this.
    pub fn close(&self) {
        self.closed.cancel();
    }

    /// Tell the peer the server holds this connection as its own. Nothing is asked on a
    /// connection before it is held, so this is its first request and is never kept
    /// waiting.
    pub fn held(&self) {
        let _ = self.requests.try_send(Request::Held);
    }

    /// Tell the peer what a handshake answers it from now on, and close the connection,
    /// failing as lost the streams awaited on it. The peer is told only if its socket
    /// takes the message at once: it is a courtesy, and nothing the peer does keeps the
    /// connection.
    pub fn refuse(&self, refusal: Refusal) {
        self.refusal.send_replace(Some(refusal));
    }

    /// Ask the peer for a stream serving `root`, a directory of its machine: the byte
    /// stream, once the peer has dialed it and it is admitted and redeemed, which ends
    /// from this end once `ending` completes. Dropping this withdraws the request.
    pub async fn open(
        &self,
        root: String,
        ending: WaitForCancellationFutureOwned,
    ) -> Result<Transport, Unopened> {
        let ticket = Ticket(random());
        let (arrived, arriving) = oneshot::channel();
        let at = (self.key, ticket);
        self.tickets.awaited().insert(at, (arrived, ending));
        let _withdrawn = Withdraw(&self.tickets, at);
        let request = Request::Open { ticket, root };
        self.requests
            .send(request)
            .await
            .map_err(|_| Unopened::Lost)?;
        tokio::select! {
            transport = arriving => transport.map_err(|_| Unopened::Unserved),
            () = self.requests.closed() => Err(Unopened::Lost),
        }
    }
}

struct Withdraw<'a>(&'a Tickets, (PublicKey, Ticket));

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        self.0.awaited().remove(&self.1);
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio_util::task::AbortOnDropHandle;

    use super::*;
    use crate::{
        Identity,
        socket::{SILENCE, send},
        tests::{Link, bounded, pair},
    };

    /// A stream the server opens is served by the peer, with the root asked for, on a
    /// byte stream whose other end is the one the server was handed. The control
    /// connection and the stream each stay up through a spell in which nothing but
    /// pings crosses them.
    #[tokio::test(start_paused = true)]
    async fn an_open_is_served_on_a_stream_to_the_servers_end() {
        let mut link = Link::run(Identity::generate());
        let (control, _connection) = link.control().await;
        tokio::time::sleep(2 * SILENCE).await;
        let mut here = link.open(&control).await;
        let (root, mut there, _serving) = bounded(link.served.recv()).await.unwrap();
        assert_eq!(root, "/work");
        tokio::time::sleep(2 * SILENCE).await;
        carried(&mut here, &mut there, b"asked").await;
        carried(&mut there, &mut here, b"served").await;
    }

    /// What `from` writes, `to` reads.
    async fn carried(from: &mut Transport, to: &mut Transport, bytes: &[u8]) {
        from.input.write_all(bytes).await.unwrap();
        let mut read = vec![0; bytes.len()];
        bounded(to.output.read_exact(&mut read)).await.unwrap();
        assert_eq!(read, bytes);
    }

    /// A peer challenged is alive once it answers the ping sent, and taken for lost once
    /// it has not within [`CHALLENGE`]; those asking together share one ping.
    #[tokio::test(start_paused = true)]
    async fn a_challenged_peer_is_alive_only_if_it_answers_in_time() {
        let (near, mut far) = pair();
        let key = Identity::generate().public_key();
        let (control, connection) = Tickets::default().control(key, near);
        let _connection = AbortOnDropHandle::new(tokio::spawn(connection));
        let answering = async {
            assert!(matches!(
                bounded(far.received.recv()).await,
                Some(Sent::Ping)
            ));
            far.send(Sent::Ping).await.unwrap();
        };
        let (first, second, ()) = tokio::join!(control.alive(), control.alive(), answering);
        assert!(first && second);
        assert!(far.received.try_recv().is_err());
        let started = tokio::time::Instant::now();
        assert!(!control.alive().await);
        assert_eq!(started.elapsed(), CHALLENGE);
    }

    /// A stream the peer says it does not serve fails the open that asked for it at once,
    /// and the control connection serves on: the next open is redeemed.
    #[tokio::test(start_paused = true)]
    async fn an_open_the_peer_does_not_serve_fails_alone() {
        let tickets = Tickets::default();
        let holder = Identity::generate().public_key();
        let (near, mut far) = pair();
        let (control, connection) = tickets.control(holder, near);
        let _connection = AbortOnDropHandle::new(tokio::spawn(connection));
        let asked = async |far: &mut crate::tests::Memory| {
            let request = bounded(receive(far)).await.unwrap();
            let Ok(Request::Open { ticket, .. }) = decode(&request) else {
                panic!("the server asked for a stream");
            };
            ticket
        };
        let open = || control.open("/work".into(), CancellationToken::new().cancelled_owned());
        let unserved = async {
            let ticket = asked(&mut far).await;
            send(&mut far, &Notice::Unserved(ticket)).await.unwrap();
        };
        let (opened, ()) = bounded(async { tokio::join!(open(), unserved) }).await;
        assert_eq!(opened.map(drop), Err(Unopened::Unserved));
        let redeemed = async {
            let (mut peer, server) = pair();
            send(&mut peer, &asked(&mut far).await).await.unwrap();
            tickets.redeem(holder, server).await.unwrap();
        };
        bounded(async { tokio::join!(open(), redeemed) })
            .await
            .0
            .unwrap();
    }

    /// A ticket is redeemed once, and only by the peer it was issued to.
    #[tokio::test(start_paused = true)]
    async fn a_ticket_is_redeemed_once_by_the_peer_it_was_issued_to() {
        let tickets = Tickets::default();
        let [holder, other] = [(); 2].map(|()| Identity::generate().public_key());
        let (near, mut far) = pair();
        let (control, connection) = tickets.control(holder, near);
        let _connection = AbortOnDropHandle::new(tokio::spawn(connection));
        let ending = CancellationToken::new();
        let opening = tokio::spawn(async move {
            control
                .open("/work".into(), ending.cancelled_owned())
                .await
                .map(drop)
        });
        let request = bounded(receive(&mut far)).await.unwrap();
        let Ok(Request::Open { ticket, .. }) = decode(&request) else {
            panic!("the server asked for a stream");
        };
        let redeem = async |key| {
            let (mut peer, server) = pair();
            send(&mut peer, &ticket).await.unwrap();
            bounded(tickets.redeem(key, server)).await
        };
        assert!(matches!(redeem(other).await, Err(Unredeemed::Unissued)));
        redeem(holder).await.unwrap();
        bounded(opening).await.unwrap().unwrap();
        assert!(matches!(redeem(holder).await, Err(Unredeemed::Unissued)));
    }
}
