//! The peer's end of a link: one control connection to the server, kept up, and a
//! stream dialed for each the server asks for.

use std::{io, time::Duration};

use futures_util::{
    FutureExt as _, SinkExt as _, StreamExt as _,
    stream::{self, FuturesUnordered},
};
use skyhook_base::host::HostTotals;
use skyhook_worker::{origin::transport::Transport, secret::Secret};
use tokio::{task::JoinSet, time::MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::{
    control::{Notice, Parting, Request, SAMPLE, Ticket},
    dial::Dial,
    endpoint::{Endpoint, Purpose, ServerUrl},
    handshake::{Refusal, Unadmitted, present},
    identity::Identity,
    sampler::Sampler,
    socket::{awaited, decode, encode, listen, pinged, send, transport},
    tether::Peer,
};

/// How long a connector waits before it dials again after a failure, and the most it
/// waits after several in a row, each wait twice the last.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LAST: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum State {
    /// The server's live script leases on this daemon.
    Scripts(skyhook_base::job::ScriptLeases),
    /// Dialing the server and proving itself to it.
    Connecting,
    /// Held by the server, which asks for streams on it and lists this peer by `name`, as
    /// its admission said.
    Connected {
        name: skyhook_config::target::MachineName,
    },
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
    /// is, on one dialed at once. This answers none once the server acknowledges the
    /// stop, or once there is neither a control connection nor a stream still served.
    /// A stream outlives the control connection it was asked on; every stream's serving
    /// is dropped when this ends or is dropped.
    pub async fn run(mut self, stop: impl Future<Output = ()>) -> Option<Refusal> {
        let mut token = self.token.take();
        let (mut serving, kept) = (JoinSet::new(), CancellationToken::new());
        // Kept across connections, so that the first share each tells is since the last.
        let mut sampler = Sampler::new();
        let stopping = CancellationToken::new();
        let stopped = async {
            stop.await;
            stopping.cancel();
            std::future::pending().await
        };
        // Until the server acknowledges the stop it may still have work on a stream
        // asked for on a lost connection. Once none is left there is no need to redial.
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
                        self.held(control, &mut serving, &kept, told, &mut sampler)
                            .await
                    }
                    Err(unadmitted) => Err(unadmitted),
                };
                let failure = match ended {
                    Ok(()) if stopping.is_cancelled() => return None,
                    Ok(()) => io::ErrorKind::InvalidData.into(),
                    Err(Unadmitted::Refused(refusal)) => return Some(refusal),
                    Err(Unadmitted::Socket(failure)) => failure,
                };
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
    /// server's parting or silence, or a stream that could not be dialed. What `told`
    /// yields is sent to the server, and so is what changes of the host's totals as
    /// `sampler` reads them ([`totals`]). Once `told` ends the connection is closed from
    /// this end, and once a send fails nothing more is sent; either way it is read on to
    /// its end, so that what the server tells before its own close is heard, and a
    /// parting told there ends it rather than the failure. Only an acknowledged stop
    /// succeeds. Each stream is served on `serving`, and ends from this end once `ending`
    /// is cancelled; the server is told of each it asked for that is not served, as it
    /// cannot know it waits in vain: one it refused, and one whose serving ended.
    pub(crate) async fn held(
        &self,
        control: Admission<D::Socket>,
        serving: &mut JoinSet<Ticket>,
        ending: &CancellationToken,
        told: impl futures_util::Stream<Item = io::Result<bytes::Bytes>>,
        sampler: &mut Sampler,
    ) -> Result<(), Unadmitted> {
        let Admission { socket, name } = control;
        let (mut sink, mut heard) = listen(socket);
        let mut dialing = FuturesUnordered::new();
        let (unserved, mut gone) = tokio::sync::mpsc::unbounded_channel();
        let gone = stream::poll_fn(|cx| gone.poll_recv(cx));
        // Ends as `told` does.
        let told = stream::select(
            told.map(Some).chain(stream::once(async { None })),
            stream::select(
                gone.map(|ticket| Some(encode(&Notice::Unserved(ticket)))),
                totals(sampler).map(Some),
            ),
        );
        let told = told.take_while(|told| std::future::ready(told.is_some()));
        let told = told.filter_map(std::future::ready);
        let pinging = async {
            pinged(&mut sink, told).await?;
            awaited(sink.close()).await?;
            std::future::pending::<io::Result<()>>().await
        };
        let mut pinging = std::pin::pin!(pinging.fuse());
        let mut extra = std::collections::HashMap::new();
        let parted = loop {
            tokio::select! {
                message = heard.next() => {
                    let message = message.ok_or_else(|| {
                        io::Error::new(io::ErrorKind::UnexpectedEof, "the server closed the connection")
                    })??;
                    let mut request = decode(&message)?;
                    if let Request::Scripts(leases) | Request::Held(Some(leases)) = &mut request
                        && !extra.is_empty() {
                        leases.sessions = std::mem::take(&mut extra);
                    }
                    match request {
                        Request::Held(scripts) => {
                            if let Some(leases) = scripts { (self.report)(State::Scripts(leases)); }
                            (self.report)(State::Connected { name: name.clone() });
                        }
                        Request::Open { ticket, root } => {
                            dialing.push(self.stream(ticket, root, ending.clone()));
                        }
                        Request::Scripts(leases) => (self.report)(State::Scripts(leases)),
                        Request::MoreScripts(part) => extra.extend(part),
                        Request::Part(parting) => break parting,
                    }
                }
                // A send fails as the server closes the connection, so what it told before
                // its close, however late it is read, decides how the connection ended.
                Err(failed) = &mut pinging => {
                    break parting(&mut heard).await.ok_or(failed)?;
                }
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
                    Err(failed) => return Err(failed),
                },
                Some(served) = serving.join_next() => {
                    if let Ok(ticket) = served {
                        let _ = unserved.send(ticket);
                    }
                }
            }
        };
        match parted {
            Parting::Refused(refusal) => Err(Unadmitted::Refused(refusal)),
            Parting::Stopped => Ok(()),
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
            let process = match self.peer {
                Peer::Machine(process) => Some(process),
                Peer::Client(_) => None,
            };
            send(&mut socket, &(ticket, process)).await?;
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

/// The parting the server tells in what is still heard on a control connection, read on
/// to its end: none if the connection ends, fails or falls silent without one.
async fn parting(
    heard: &mut (impl futures_util::Stream<Item = io::Result<bytes::Bytes>> + Unpin),
) -> Option<Parting> {
    loop {
        match heard.next().await?.and_then(|message| decode(&message)) {
            Ok(Request::Part(parting)) => return Some(parting),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
}

/// The notices of this host's totals on one connection: what of `sampler`'s readings is
/// [told](told), read at once and then every [`SAMPLE`]. None is read while the
/// connection takes nothing, so none waits behind a slow one.
fn totals(sampler: &mut Sampler) -> impl futures_util::Stream<Item = io::Result<bytes::Bytes>> {
    let mut ticks = tokio::time::interval(SAMPLE);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let readings = stream::unfold((ticks, sampler), |(mut ticks, sampler)| async move {
        ticks.tick().await;
        Some((sampler.sample(), (ticks, sampler)))
    });
    told(readings).map(|totals| encode(&Notice::Totals(totals)))
}

/// Each of `readings` that changed from the one told before it
/// ([`HostTotals::changed_from`]), the first among them; a reading that failed is
/// skipped.
fn told(
    readings: impl futures_util::Stream<Item = io::Result<HostTotals>>,
) -> impl futures_util::Stream<Item = HostTotals> {
    let mut told: Option<HostTotals> = None;
    readings.filter_map(move |reading| {
        let news = reading
            .ok()
            .filter(|totals| told.as_ref().is_none_or(|told| totals.changed_from(told)));
        if let Some(news) = &news {
            told = Some(news.clone());
        }
        std::future::ready(news)
    })
}

/// A connection a server admitted, and the name it lists its peer by.
pub struct Admission<S> {
    pub socket: S,
    pub name: skyhook_config::target::MachineName,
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
        tests::{Dialer, Link, PROTOCOL, bounded, pair, server, silenced},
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

    /// Of a peer's readings, it tells the first, then each that changed from the one it
    /// told last, skipping one that failed.
    #[tokio::test]
    async fn a_peer_tells_only_the_readings_that_changed() {
        use skyhook_base::host::{Cpu, Memory, Permille};
        let reading = |used| HostTotals {
            cpu: Cpu {
                share: Permille::WHOLE,
                cores: 1,
                load: None,
            },
            memory: Memory {
                used,
                total: 1000,
                swap: None,
            },
            storage: None,
        };
        let readings = [
            Ok(reading(100)),
            Ok(reading(105)),
            Err(io::ErrorKind::NotFound.into()),
            Ok(reading(109)),
            Ok(reading(110)),
            Ok(reading(111)),
        ];
        let told: Vec<_> = told(stream::iter(readings)).collect().await;
        assert_eq!(told, [reading(100), reading(110)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_large_script_set_arrives_whole_before_the_next_open() {
        use skyhook_base::job::{ScriptId, ScriptLeases};
        use std::sync::{Arc, Mutex};
        let mut link = Link::run(Identity::generate());
        let (control, _connection) = link.control().await;
        let leases = ScriptLeases {
            through: ScriptId {
                server: [0; 16],
                number: 2048,
            },
            sessions: (1..=2048).map(|id| (id, format!("{id:032x}"))).collect(),
        };
        let [State::Connecting, State::Connected { .. }] = link.states().await else {
            panic!("not connected")
        };
        control.scripts(Arc::new(Mutex::new(leases.clone())));
        let [State::Scripts(live)] = link.states().await else {
            panic!("missing leases")
        };
        assert_eq!(live.sessions, leases.sessions);
        link.open(&control).await;
    }

    /// A held peer tells the server its host's totals, and tells them again on its next
    /// connection, to which nothing was told yet.
    #[tokio::test(start_paused = true)]
    async fn a_held_peer_reports_its_host_totals() {
        let mut link = Link::run(Identity::generate());
        for _ in 0..2 {
            let (control, _connection) = link.control().await;
            assert!(bounded(control.reports().changed()).await);
            assert!(control.told().is_some_and(|told| told.cpu.cores > 0));
        }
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
        control.part(Parting::Refused(Refusal::Revoked));
        assert_eq!(bounded(link.running).await.unwrap(), Some(Refusal::Revoked));
    }

    /// A send that fails as the server closes the connection, its refusal still on the
    /// way, does not end the connection before the refusal is heard: the peer is refused,
    /// not lost, and so does not dial again.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_told_before_the_close_outlasts_a_failed_send() {
        let connector = Connector {
            server: server(),
            peer: Peer::machine(),
            identity: Identity::generate(),
            name: "peer".into(),
            token: None,
            protocol: PROTOCOL,
            dial: Dialer(tokio::sync::mpsc::unbounded_channel().0),
            serve: |_, _| async {},
            report: drop::<State>,
        };
        let (near, mut far) = pair();
        far.received.close();
        // Dropped as the peer takes what it sends, which fails in that same poll.
        let (sending, sent) = tokio::sync::oneshot::channel::<()>();
        let told = stream::once(async move {
            drop(sending);
            encode(&Notice::Stopping)
        })
        .chain(stream::pending());
        let control = Admission {
            socket: near,
            name: "peer".parse().unwrap(),
        };
        let (mut serving, ending, mut sampler) =
            (JoinSet::new(), CancellationToken::new(), Sampler::new());
        let held = connector.held(control, &mut serving, &ending, told, &mut sampler);
        let refusing = async {
            let _ = sent.await;
            let _ = send(&mut far, &Request::Part(Parting::Refused(Refusal::Revoked))).await;
            drop(far);
        };
        let (ended, ()) = bounded(async { tokio::join!(held, refusing) }).await;
        assert!(
            matches!(ended, Err(Unadmitted::Refused(Refusal::Revoked))),
            "{ended:?}"
        );
    }

    /// A connector asked to stop tells the server so on its control connection, and its
    /// streams still carry until the server acknowledges the stop. Even if the server
    /// lost a stream whose serving has yet to return, the connector ends at once.
    #[tokio::test(start_paused = true)]
    async fn an_acknowledged_stop_ends_the_connector_even_with_a_stream_still_served() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut link = Link::run(Identity::generate());
        let (control, _connection) = link.control().await;
        let mut here = link.open(&control).await;
        let (_, mut there, serving) = bounded(link.served.recv()).await.unwrap();
        link.stop();
        bounded(control.stopping()).await;
        here.input.write_all(b"still").await.unwrap();
        let mut read = [0; 5];
        bounded(there.output.read_exact(&mut read)).await.unwrap();
        assert_eq!(&read, b"still");
        drop(here);
        assert_eq!(bounded(there.output.read(&mut read)).await.unwrap(), 0);
        assert!(!serving.is_closed());
        control.part(Parting::Stopped);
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
    /// the server to end that stream. Losing that connection before the acknowledgement
    /// while the stream is still served calls for another dial.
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
        control.close();
        let (control, _connection) = link.control().await;
        bounded(control.stopping()).await;
        drop(serving);
        control.part(Parting::Stopped);
        assert_eq!(bounded(&mut link.running).await.unwrap(), None);
    }
}
