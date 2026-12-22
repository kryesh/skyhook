//! The server's end of a peer's control connection. On it the server asks the peer for
//! streams; the peer dials each as a connection of its own and names the request it
//! answers by the ticket the request carried.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use futures_util::{FutureExt as _, StreamExt as _, stream};
use serde::{Deserialize, Serialize};
use skyhook_base::{host::HostTotals, job::ScriptLeases};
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
    Held(Option<ScriptLeases>),
    /// Dial a stream, present `ticket` on it, and serve `root` there.
    Open {
        ticket: Ticket,
        root: String,
    },
    /// The server closes the connection after this.
    Part(Parting),
    Scripts(ScriptLeases),
    /// A large live set can span several messages. Only the final Held or
    /// Scripts message commits the set, including on reconnect.
    MoreScripts(HashMap<u64, String>),
}

/// What the server tells a peer that should not dial again.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum Parting {
    /// What a handshake answers this peer from now on.
    Refused(Refusal),
    /// The machine's orderly stop is complete.
    Stopped,
}

/// What a peer sends on its control connection.
#[derive(Deserialize, Serialize)]
pub(crate) enum Notice {
    /// The peer is stopping: the server ends what runs on its streams, ends them, and
    /// then acknowledges the stop, which the peer awaits before it exits.
    Stopping,
    /// The peer serves no stream under `ticket`: the server refused it, or the stream it
    /// served has ended. A stream the server still awaits under the ticket never arrives:
    /// one the server dropped before reading its ticket ends its serving, and this alone
    /// ends the server's wait for it.
    Unserved(Ticket),
    /// The peer's host's totals, as it read them last: told as the connection begins, and
    /// then as they change.
    Totals(HostTotals),
}

/// The streams a server has asked its peers for that have not arrived, each under the
/// key of the peer asked and its ticket. One is shared by a server's control
/// connections and its stream endpoint.
#[derive(Clone, Default)]
pub struct Tickets(Arc<Mutex<Awaited>>);

/// The stream and, for a machine, the daemon incarnation that serves it.
type Opened = (Transport, Option<[u8; 16]>);

/// Each stream awaited, with what ends it from the server's end.
type Awaited =
    HashMap<(PublicKey, Ticket), (oneshot::Sender<Opened>, WaitForCancellationFutureOwned)>;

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
        let (scripts, leases) = watch::channel(None);
        let (parting, parted) = watch::channel(None);
        let (stopping, told) = watch::channel(false);
        let (totals, reported) = watch::channel(None);
        let (challenge, challenged) = mpsc::channel(1);
        let closed = CancellationToken::new();
        let (sink, mut heard) = listen(socket);
        let notices = Notices {
            stopping,
            totals,
            tickets: self.clone(),
            key,
        };
        let control = Control {
            key,
            tickets: self.clone(),
            requests,
            scripts,
            parting,
            told,
            reported,
            challenge,
            alive: heard.alive(),
            closed: closed.clone(),
        };
        let connection = connection(
            sink,
            heard,
            (asked, leases),
            challenged,
            parted,
            notices,
            closed,
        );
        (control, connection)
    }

    /// Hand the stream connection `socket`, admitted for the peer holding `key`, to
    /// whoever asked that peer for the stream whose ticket it presents, which it has as
    /// long to present as a handshake's answer.
    pub async fn redeem<S: Socket>(&self, key: PublicKey, mut socket: S) -> Result<(), Unredeemed> {
        let (ticket, process) = decode(&receive(&mut socket).await?)?;
        let awaited = self.awaited().remove(&(key, ticket));
        let (arrived, ending) = awaited.ok_or(Unredeemed::Unissued)?;
        let stream = transport(socket, ending);
        arrived
            .send((stream, process))
            .map_err(|_| Unredeemed::Unissued)
    }
}

/// What a peer's notices on its control connection change.
struct Notices {
    /// Whether it said it is stopping.
    stopping: watch::Sender<bool>,
    /// The totals it told last: only the latest is kept.
    totals: watch::Sender<Option<HostTotals>>,
    /// The streams awaited of `key`, the peer's, none of which it serves once it says so.
    tickets: Tickets,
    key: PublicKey,
}

impl Notices {
    fn heard(&self, notice: Notice) {
        match notice {
            Notice::Stopping => drop(self.stopping.send_replace(true)),
            Notice::Unserved(ticket) => drop(self.tickets.awaited().remove(&(self.key, ticket))),
            Notice::Totals(totals) => drop(self.totals.send_replace(Some(totals))),
        }
    }
}

fn pieces(mut request: Request) -> impl Iterator<Item = Request> {
    // One entry is at most a u64 and a 32-digit session id. Leave room for
    // the map header and envelope in every message, including the last.
    const PER_MESSAGE: usize = skyhook_base::limits::MESSAGE_BYTES / 64;
    let mut remaining = match &mut request {
        Request::Scripts(set) | Request::Held(Some(set)) if set.sessions.len() > PER_MESSAGE => {
            Some(std::mem::take(&mut set.sessions).into_iter())
        }
        _ => None,
    };
    let mut last = Some(request);
    std::iter::from_fn(move || {
        if let Some(entries) = &mut remaining
            && entries.len() != 0
        {
            return Some(Request::MoreScripts(
                entries.by_ref().take(PER_MESSAGE).collect(),
            ));
        }
        last.take()
    })
}

type Live = Arc<Mutex<ScriptLeases>>;

/// Send what the server asks on a control connection, pinging between, until the peer
/// is gone, nothing is left to ask, the server parts with it, or it is `closed`;
/// the peer's `notices` are heeded meanwhile.
async fn connection<S: Socket>(
    mut sink: futures_util::stream::SplitSink<S, Sent>,
    mut heard: crate::socket::Listening<futures_util::stream::SplitStream<S>>,
    (mut asked, leases): (mpsc::Receiver<Request>, watch::Receiver<Option<Live>>),
    mut challenged: mpsc::Receiver<()>,
    mut parted: watch::Receiver<Option<Parting>>,
    notices: Notices,
    closed: CancellationToken,
) {
    // Check for retirements *after* taking an Open: even when both are ready,
    // every change published before that Open must reach the peer first.
    let requests = stream::unfold(
        (&mut asked, leases, true),
        |(asked, mut leases, first)| async move {
            let open = tokio::select! {
                biased;
                open = asked.recv() => Some(open?),
                changed = leases.changed() => { changed.ok()?; None },
            };
            let update = if open.is_none() || leases.has_changed().ok()? {
                let live = leases.borrow_and_update().clone();
                let scripts = live.map(|live| live.lock().unwrap().clone());
                if first {
                    Some(Request::Held(scripts))
                } else {
                    scripts.map(Request::Scripts)
                }
            } else {
                None
            };
            Some((update.into_iter().chain(open), (asked, leases, false)))
        },
    );
    let requests = requests
        .flat_map(|batch| stream::iter(batch.flat_map(pieces)))
        .map(|request| encode(&request).map(Sent::Binary));
    let pings = stream::poll_fn(|cx| challenged.poll_recv(cx)).map(|()| Ok(Sent::Ping));
    let outgoing = stream::select(requests, pings);
    let parting = async { *parted.wait_for(Option::is_some).await.ok()? };
    // What is heard but a notice is the peer's close, its loss or its silence.
    let hearing = async {
        while let Some(Ok(message)) = heard.next().await {
            match decode(&message) {
                Ok(notice) => notices.heard(notice),
                Err(_) => return,
            }
        }
    };
    let parted = tokio::select! {
        // Told before whatever else ended the connection with it: the handle that
        // refuses is dropped at once, and a terminal closes this connection once its
        // display connection ends, and reads on to hear why.
        biased;
        Some(parting) = parting => Some(parting),
        () = closed.cancelled() => None,
        _ = sent(&mut sink, outgoing) => None,
        () = hearing => None,
    };
    // Those waiting for streams learn of the end first, whatever the socket still takes.
    drop(asked);
    if let Some(parting) = parted {
        let request = Request::Part(parting);
        let telling = crate::socket::send(&mut sink, &request);
        match parting {
            Parting::Stopped => drop(telling.await),
            Parting::Refused(_) => drop(telling.now_or_never()),
        }
    }
}

pub struct Control {
    key: PublicKey,
    tickets: Tickets,
    requests: mpsc::Sender<Request>,
    scripts: watch::Sender<Option<Live>>,
    parting: watch::Sender<Option<Parting>>,
    /// Whether the peer said it is stopping.
    told: watch::Receiver<bool>,
    reported: watch::Receiver<Option<HostTotals>>,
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
    /// waits for the server to acknowledge the stop.
    pub fn stopping(&self) -> impl Future<Output = ()> + Send + use<> {
        let mut told = self.told.clone();
        async move {
            if told.wait_for(|told| *told).await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// The totals the peer told last of its host, none before it has.
    pub fn told(&self) -> Option<HostTotals> {
        self.reported.borrow().clone()
    }

    /// The changes of the totals the peer tells, from now on.
    pub fn reports(&self) -> Reports {
        Reports {
            totals: self.reported.clone(),
            next: tokio::time::Instant::now(),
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
    pub fn held(&self, scripts: Option<Live>) {
        self.scripts.send_replace(scripts);
    }

    /// Reconcile the machine's scripts. Take one snapshot when the connection
    /// can send it, however many releases have accumulated by then.
    pub fn scripts(&self, leases: Live) {
        self.scripts.send_replace(Some(leases));
    }

    /// Tell the peer why it need not dial again, and close the connection. A refusal
    /// is a courtesy sent only if the socket takes it at once: unlike a stop, the next
    /// handshake gives the same answer.
    pub fn part(&self, parting: Parting) {
        self.parting.send_replace(Some(parting));
    }

    /// Ask the peer for a stream serving `root`, a directory of its machine: the byte
    /// stream, once the peer has dialed it and it is admitted and redeemed, which ends
    /// from this end once `ending` completes. Dropping this withdraws the request.
    pub async fn open(
        &self,
        root: String,
        ending: WaitForCancellationFutureOwned,
    ) -> Result<Opened, Unopened> {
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

/// How often a peer reads its host's totals, and the most often a server follows a change
/// of them.
pub const SAMPLE: std::time::Duration = std::time::Duration::from_secs(5);

/// The changes of the totals a peer tells, followed at most once each [`SAMPLE`]: however
/// often the peer tells them, whoever follows them is woken no more often, and never for
/// less than the latest, which alone is kept.
pub struct Reports {
    totals: watch::Receiver<Option<HostTotals>>,
    /// No sooner than when the next change is followed.
    next: tokio::time::Instant,
}

impl Reports {
    /// Once the totals have changed since this last completed, and no sooner than
    /// [`SAMPLE`] after that; false once the connection has ended, after which they change
    /// no more.
    pub async fn changed(&mut self) -> bool {
        tokio::time::sleep_until(self.next).await;
        let changed = self.totals.changed().await.is_ok();
        self.next = tokio::time::Instant::now() + SAMPLE;
        changed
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
    use futures_util::SinkExt as _;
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

    #[tokio::test(start_paused = true)]
    async fn an_open_cannot_overtake_a_pending_retirement() {
        let (near, mut far) = pair();
        let key = Identity::generate().public_key();
        let (control, connection) = Tickets::default().control(key, near);
        let _connection = AbortOnDropHandle::new(tokio::spawn(connection));
        let live = Arc::new(Mutex::new(ScriptLeases {
            through: skyhook_base::job::ScriptId {
                server: [1; 16],
                number: 3,
            },
            sessions: (1..=3).map(|i| (i, i.to_string())).collect(),
        }));
        let retire = |number| {
            let mut set = live.lock().unwrap();
            set.through.number += 1;
            set.sessions.remove(&number);
            drop(set);
            control.scripts(live.clone());
        };
        control.held(Some(live.clone()));
        let next = async |far: &mut crate::tests::Memory| {
            decode::<Request>(&bounded(receive(far)).await.unwrap()).unwrap()
        };
        assert!(matches!(next(&mut far).await, Request::Held(Some(_))));
        retire(1);
        assert!(matches!(next(&mut far).await, Request::Scripts(_)));

        // Queue both retirements and the Open without yielding to the writer.
        retire(2);
        retire(3);
        let opening = control.open("/work".into(), CancellationToken::new().cancelled_owned());
        let mut opening = std::pin::pin!(opening);
        assert!(opening.as_mut().now_or_never().is_none());
        assert!(
            matches!(next(&mut far).await, Request::Scripts(set) if set.through.number == 6 && set.sessions.is_empty())
        );
        assert!(matches!(next(&mut far).await, Request::Open { .. }));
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
            send(&mut peer, &(asked(&mut far).await, [0u8; 16]))
                .await
                .unwrap();
            tickets.redeem(holder, server).await.unwrap();
        };
        bounded(async { tokio::join!(open(), redeemed) })
            .await
            .0
            .unwrap();
    }

    /// However often a peer tells its totals, whoever follows them is woken at most once
    /// each [`SAMPLE`], and then holds the latest.
    #[tokio::test(start_paused = true)]
    async fn a_peers_totals_are_followed_at_most_once_each_sample() {
        use skyhook_base::host::{Cpu, Memory, Permille};
        let (near, mut far) = pair();
        let key = Identity::generate().public_key();
        let (control, connection) = Tickets::default().control(key, near);
        let _connection = AbortOnDropHandle::new(tokio::spawn(connection));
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
        let mut reports = control.reports();
        send(&mut far, &Notice::Totals(reading(1))).await.unwrap();
        assert!(bounded(reports.changed()).await);
        assert_eq!(control.told(), Some(reading(1)));
        let woken = tokio::time::Instant::now();
        for used in 2..=100 {
            send(&mut far, &Notice::Totals(reading(used)))
                .await
                .unwrap();
        }
        assert!(bounded(reports.changed()).await);
        assert!(woken.elapsed() >= SAMPLE, "{:?}", woken.elapsed());
        assert_eq!(control.told(), Some(reading(100)));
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
            send(&mut peer, &(ticket, [0u8; 16])).await.unwrap();
            bounded(tickets.redeem(key, server)).await
        };
        assert!(matches!(redeem(other).await, Err(Unredeemed::Unissued)));
        redeem(holder).await.unwrap();
        bounded(opening).await.unwrap().unwrap();
        assert!(matches!(redeem(holder).await, Err(Unredeemed::Unissued)));
    }
}
