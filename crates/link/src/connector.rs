//! The peer's end of a link: one control connection to the server, kept up, and a
//! stream dialed for each the server asks for.

use std::{io, time::Duration};

use futures_util::{
    FutureExt as _, SinkExt as _, StreamExt as _,
    stream::{self, FuturesUnordered},
};
use skyhook_worker::{origin::transport::Transport, secret::Secret};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::{
    control::{Notice, Request, Ticket},
    dial::Dial,
    endpoint::{Endpoint, Purpose, ServerUrl},
    handshake::{Refusal, Unadmitted, present},
    identity::Identity,
    socket::{awaited, decode, encode, listen, pinged, send, transport},
    tether::Peer,
};

/// How long a connector waits before it dials again after a failure, and the most it
/// waits after several in a row, each wait twice the last.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LAST: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum State {
    /// Dialing the server and proving itself to it.
    Connecting,
    /// Held by the server, which asks for streams on it and lists this peer by `name`, as
    /// its admission said.
    Connected { name: String },
    /// Without a connection, after this failure to get one or to keep the one it had,
    /// until it dials again.
    Waiting(io::Error),
}

pub struct Connector<D, F, R> {
    pub server: ServerUrl,
    pub peer: Peer,
    pub identity: Identity,
    /// The name the server lists this peer by, such as its host name.
    pub name: String,
    /// Presented on control connections until the server first admits this peer, and
    /// forgotten then: from that admission on the server knows this peer's key, so
    /// whoever keeps a copy of the token for this peer may forget it too.
    pub token: Option<Secret>,
    /// The version of the protocol `serve` speaks on a stream.
    pub protocol: u32,
    pub dial: D,
    /// Serves one stream on the directory the server named, until the stream ends.
    pub serve: F,
    /// Told each state the control connection enters, as it enters it.
    pub report: R,
}

impl<D, F, R, Serving> Connector<D, F, R>
where
    D: Dial,
    F: Fn(String, Transport) -> Serving,
    R: Fn(State),
    Serving: Future<Output = ()> + Send + 'static,
{
    /// Keep a control connection to the server, dialing again whenever it is lost, and
    /// serve each stream the server asks for, until the server refuses this peer, in the
    /// handshake of a control connection or on the one it holds, with the server's
    /// reason, which this answers: dialing again would meet the same refusal. Once `stop` completes
    /// the server is told this peer is stopping, on the connection held or, while none
    /// is, on one dialed at once, and this answers none once no stream is served any
    /// more and the server has closed the connection, or none is held.
    /// A stream outlives the control connection it was asked on; every stream's serving
    /// is dropped when this ends or is dropped.
    pub async fn run(mut self, stop: impl Future<Output = ()>) -> Option<Refusal> {
        let mut token = self.token.take();
        let (mut serving, kept) = (JoinSet::new(), CancellationToken::new());
        let stopping = CancellationToken::new();
        let stopped = async {
            stop.await;
            stopping.cancel();
            std::future::pending().await
        };
        // Once stopping, a stream an earlier connection was asked for and still serves is
        // ended by the server, told on a connection: only once none is left is there
        // nothing more to tell it.
        let idle = async |serving: &mut JoinSet<Ticket>| {
            stopping.cancelled().await;
            while serving.join_next().await.is_some() {}
        };
        let running = async {
            let mut wait = RETRY_FIRST;
            loop {
                let dialed = async {
                    (self.report)(State::Connecting);
                    self.control(&mut token).await
                };
                let control = tokio::select! {
                    // Nothing left to tell is found before a dial is begun.
                    biased;
                    () = idle(&mut serving) => return None,
                    control = dialed => control,
                };
                let ended = match control {
                    Ok(control) => {
                        wait = RETRY_FIRST;
                        let told = stream::once(stopping.cancelled())
                            .map(|()| encode(&Notice::Stopping))
                            .chain(stream::pending());
                        self.held(control, &mut serving, &kept, told).await
                    }
                    Err(unadmitted) => unadmitted,
                };
                match ended {
                    Unadmitted::Refused(refusal) => return Some(refusal),
                    Unadmitted::Socket(failure) => {
                        // A stop cuts short the pause it comes in, to tell the server at
                        // once; from then on the pauses are kept while there is still
                        // something to tell.
                        let stopped = stopping.is_cancelled();
                        let paused = async {
                            (self.report)(State::Waiting(failure));
                            tokio::select! {
                                () = tokio::time::sleep(wait) => {}
                                () = stopping.cancelled(), if !stopped => {}
                            }
                        };
                        tokio::select! {
                            // As before a dial: a peer that has nothing left to tell
                            // waits for nothing.
                            biased;
                            () = idle(&mut serving) => return None,
                            () = paused => {}
                        }
                        wait = (wait * 2).min(RETRY_LAST);
                    }
                }
            }
        };
        tokio::select! {
            ended = running => ended,
            ended = stopped => ended,
        }
    }

    /// A control connection the server admitted. `token` is forgotten once it is.
    pub(crate) async fn control(
        &self,
        token: &mut Option<Secret>,
    ) -> Result<Admission<D::Socket>, Unadmitted> {
        let presented = token.as_ref().map(|token| token.as_str());
        let purpose = Purpose::Control(self.peer.role());
        let mut control = self.admitted(purpose, presented).await?;
        // A client's says which of its terminals it is, as that terminal's display
        // connection does.
        if let Peer::Client(terminal) = &self.peer {
            send(&mut control.socket, terminal).await?;
        }
        *token = None;
        Ok(control)
    }

    /// Serve what the server asks on `control` until what ends it: its close, the
    /// server's refusal or silence, or a stream that could not be dialed. What `told`
    /// yields is sent to the server; once it ends the connection is closed from this end,
    /// and read on to its end, so that what the server tells before its own close is
    /// heard. Each stream is served on `serving`, and ends from this end once `ending` is
    /// cancelled; the server is told of each it asked for that is not served, as it
    /// cannot know it waits in vain: one it refused, and one whose serving ended.
    pub(crate) async fn held(
        &self,
        control: Admission<D::Socket>,
        serving: &mut JoinSet<Ticket>,
        ending: &CancellationToken,
        told: impl futures_util::Stream<Item = io::Result<bytes::Bytes>>,
    ) -> Unadmitted {
        let Admission { socket, name } = control;
        let (mut sink, mut heard) = listen(socket);
        let mut dialing = FuturesUnordered::new();
        let (unserved, mut gone) = tokio::sync::mpsc::unbounded_channel();
        let gone = stream::poll_fn(|cx| gone.poll_recv(cx));
        // Ends as `told` does.
        let told = stream::select(
            told.map(Some).chain(stream::once(async { None })),
            gone.map(|ticket| Some(encode(&Notice::Unserved(ticket)))),
        );
        let told = told.take_while(|told| std::future::ready(told.is_some()));
        let told = told.filter_map(std::future::ready);
        let pinging = async {
            pinged(&mut sink, told).await?;
            awaited(sink.close()).await?;
            std::future::pending::<io::Result<()>>().await
        };
        let mut pinging = std::pin::pin!(pinging.fuse());
        loop {
            tokio::select! {
                message = heard.next() => {
                    let closed = || {
                        let closed = "the server closed the connection";
                        Err(io::Error::new(io::ErrorKind::UnexpectedEof, closed))
                    };
                    match message.unwrap_or_else(closed).and_then(|message| decode(&message)) {
                        Ok(Request::Held) => {
                            (self.report)(State::Connected { name: name.clone() });
                        }
                        Ok(Request::Open { ticket, root }) => {
                            dialing.push(self.stream(ticket, root, ending.clone()));
                        }
                        Ok(Request::Refused(refusal)) => return Unadmitted::Refused(refusal),
                        Err(error) => return error.into(),
                    }
                }
                Err(error) = &mut pinging => return error.into(),
                Some((ticket, dialed)) = dialing.next() => match dialed {
                    Ok((root, stream)) => {
                        let served = (self.serve)(root, stream);
                        serving.spawn(async move { served.await; ticket });
                    }
                    // The server that refused it decides what becomes of this peer.
                    Err(Unadmitted::Refused(_)) => {
                        let _ = unserved.send(ticket);
                    }
                    // So too does a connection that cannot carry a stream end, its opens
                    // failing with it, and the next is dialed after the usual pause.
                    Err(failed) => return failed,
                },
                Some(served) = serving.join_next() => {
                    if let Ok(ticket) = served {
                        let _ = unserved.send(ticket);
                    }
                }
            }
        }
    }

    async fn stream(
        &self,
        ticket: Ticket,
        root: String,
        ending: CancellationToken,
    ) -> (Ticket, Result<(String, Transport), Unadmitted>) {
        let dialed = async {
            let mut socket = self.admitted(Purpose::Stream, None).await?.socket;
            send(&mut socket, &ticket).await?;
            Ok((root, transport(socket, ending.cancelled_owned())))
        };
        (ticket, dialed.await)
    }

    async fn admitted(
        &self,
        purpose: Purpose,
        token: Option<&str>,
    ) -> Result<Admission<D::Socket>, Unadmitted> {
        let endpoint = Endpoint {
            server: &self.server,
            purpose,
            protocol: self.protocol,
        };
        admit(&self.dial, &endpoint, &self.identity, &self.name, token).await
    }
}

/// A connection a server admitted, and the name it lists its peer by.
pub struct Admission<S> {
    pub socket: S,
    pub name: String,
}

/// A connection `dial` makes to `endpoint`, which the server admitted as whoever holds
/// `identity`, called `name`, presenting `token` should the server not know the key;
/// the server answered the dialing and each step of the handshake in time.
pub async fn admit<D: Dial>(
    dial: &D,
    endpoint: &Endpoint<'_>,
    identity: &Identity,
    name: &str,
    token: Option<&str>,
) -> Result<Admission<D::Socket>, Unadmitted> {
    let mut socket = awaited(dial.dial(endpoint.server, endpoint.purpose)).await?;
    let name = present(&mut socket, endpoint, identity, name, token).await?;
    Ok(Admission { socket, name })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Unopened::{Lost, Unserved},
        tests::{Link, bounded, silenced},
    };

    /// Losing a control connection fails the streams the server awaits on it, and the
    /// connector dials another, on which the server opens streams again: when the
    /// connection ends, and when it falls silent with neither end told that it has.
    /// The connector reports each state it enters, and with a loss the failure that
    /// ended the connection.
    #[tokio::test(start_paused = true)]
    async fn a_lost_control_connection_fails_its_opens_and_is_dialed_again() {
        let mut link = Link::run(Identity::generate());
        let (control, connection) = link.control().await;
        let states = link.states().await;
        assert!(matches!(
            states,
            [State::Connecting, State::Connected { .. }]
        ));
        let opening = tokio::spawn(async move {
            control
                .open("/work".into(), CancellationToken::new().cancelled_owned())
                .await
                .map(drop)
        });
        // The stream is dialed and never admitted, so its open is still awaited.
        let _stream = link.dialed(Purpose::Stream).await;
        drop(connection);
        assert_eq!(bounded(opening).await.unwrap(), Err(Lost));

        let (control, _connection) = link.control().await;
        reconnected(&mut link, io::ErrorKind::UnexpectedEof).await;
        link.sever();
        let opened =
            silenced(control.open("/work".into(), CancellationToken::new().cancelled_owned()))
                .await;
        assert_eq!(opened.map(drop), Err(Lost));

        let (control, _connection) = link.control().await;
        reconnected(&mut link, io::ErrorKind::TimedOut).await;
        link.open(&control).await;

        // A stream whose connection fails before it is admitted ends the control
        // connection too, and only the next control connection is dialed after it.
        let opening = control.open("/work".into(), CancellationToken::new().cancelled_owned());
        let failing = async { drop(link.dialed(Purpose::Stream).await) };
        let (opened, ()) = bounded(async { tokio::join!(opening, failing) }).await;
        assert_eq!(opened.map(drop), Err(Lost));
        let (_control, _connection) = link.control().await;
        reconnected(&mut link, io::ErrorKind::UnexpectedEof).await;
    }

    /// The connector reported that it lost its connection to a failure of `kind`, and
    /// then that it dialed and was admitted again.
    async fn reconnected(link: &mut Link, kind: io::ErrorKind) {
        let states = link.states().await;
        assert!(
            matches!(
                &states,
                [State::Waiting(lost), State::Connecting, State::Connected { .. }] if lost.kind() == kind
            ),
            "{states:?}"
        );
    }

    /// A stream the connector does not serve fails only the open that asked for it, and
    /// the control connection carries on with the streams it serves: one served and
    /// ended before the server took it, as one lost after its ticket was sent, and one
    /// whose handshake the server refused, as a revocation refuses a stream asked for
    /// just before it. The connector stops once the server refuses it on the control
    /// connection, with the server's reason.
    #[tokio::test(start_paused = true)]
    async fn a_stream_not_served_fails_its_own_open_alone() {
        let identity = Identity::generate();
        let key = identity.public_key();
        let mut link = Link::run(identity);
        let (control, _connection) = link.control().await;
        let _here = link.open(&control).await;
        let (_, _there, serving) = bounded(link.served.recv()).await.unwrap();
        let open = || control.open("/work".into(), CancellationToken::new().cancelled_owned());
        let lost = async {
            let (_, unread) = link.accept(Purpose::Stream).await.unwrap();
            drop(bounded(link.served.recv()).await.unwrap());
            unread
        };
        let (opened, _unread) = bounded(async { tokio::join!(open(), lost) }).await;
        assert_eq!(opened.map(drop), Err(Unserved));
        link.roster.revoke(key);
        let refusing = async {
            let refused = link.accept(Purpose::Stream).await;
            assert!(matches!(
                refused,
                Err(Unadmitted::Refused(Refusal::Revoked))
            ));
        };
        let (opened, ()) = bounded(async { tokio::join!(open(), refusing) }).await;
        assert_eq!(opened.map(drop), Err(Unserved));
        assert!(!serving.is_closed() && !link.running.is_finished());
        control.refuse(Refusal::Revoked);
        assert_eq!(bounded(link.running).await.unwrap(), Some(Refusal::Revoked));
    }

    /// A connector asked to stop tells the server so on its control connection, and its
    /// streams still carry until the server closes that connection: it then ends at once,
    /// and dials no more, having been held by the server as all it reports.
    #[tokio::test(start_paused = true)]
    async fn a_stopping_connector_tells_the_server_and_ends_once_it_closes() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut link = Link::run(Identity::generate());
        let (control, _connection) = link.control().await;
        let mut here = link.open(&control).await;
        let (_, mut there, _serving) = bounded(link.served.recv()).await.unwrap();
        link.stop();
        bounded(control.stopping()).await;
        here.input.write_all(b"still").await.unwrap();
        let mut read = [0; 5];
        bounded(there.output.read_exact(&mut read)).await.unwrap();
        assert_eq!(&read, b"still");
        drop(_serving);
        control.close();
        let closed = tokio::time::Instant::now();
        assert_eq!(bounded(&mut link.running).await.unwrap(), None);
        assert!(closed.elapsed() < RETRY_FIRST, "{:?}", closed.elapsed());
        assert!(link.dialed.try_recv().is_err());
        let reported: Vec<_> = std::iter::from_fn(|| link.reported.try_recv().ok()).collect();
        assert!(
            matches!(reported[..], [State::Connecting, State::Connected { .. }]),
            "{reported:?}"
        );
    }

    /// A stopping connector that cannot reach the server, a stream of an earlier
    /// connection still served, waits between dials as it does otherwise.
    #[tokio::test(start_paused = true)]
    async fn a_stopping_connector_that_cannot_reach_the_server_waits_between_dials() {
        let mut link = Link::run(Identity::generate());
        let (control, connection) = link.control().await;
        let _here = link.open(&control).await;
        let (_, _there, _serving) = bounded(link.served.recv()).await.unwrap();
        drop(connection);
        link.stop();
        drop(
            link.dialed(Purpose::Control(crate::endpoint::Role::Machine))
                .await,
        );
        let failed = tokio::time::Instant::now();
        drop(
            link.dialed(Purpose::Control(crate::endpoint::Role::Machine))
                .await,
        );
        assert!(
            failed.elapsed() >= RETRY_FIRST,
            "dialed again {:?} after",
            failed.elapsed()
        );
    }

    /// A connector asked to stop while its control connection is lost, a stream asked for
    /// on it still served, dials again at once and tells the server it is stopping, for
    /// the server to end that stream; it ends once that is done and the server closes the
    /// connection.
    #[tokio::test(start_paused = true)]
    async fn a_connector_stopping_while_it_reconnects_tells_the_server_on_its_next_connection() {
        let mut link = Link::run(Identity::generate());
        let (control, connection) = link.control().await;
        let _here = link.open(&control).await;
        let (_, _there, serving) = bounded(link.served.recv()).await.unwrap();
        drop(connection);
        link.stop();
        let (control, _connection) = link.control().await;
        bounded(control.stopping()).await;
        drop(serving);
        control.close();
        assert_eq!(bounded(&mut link.running).await.unwrap(), None);
    }
}
