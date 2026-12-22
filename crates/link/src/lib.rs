//! The link between a Skyhook server and the peers that connect out to it, a machine's
//! daemon or a tethered command line, with both of its ends.
//!
//! A peer is its [`Identity`], a key pair. Every connection it makes is a WebSocket
//! that begins with one handshake: the peer proves it holds its key, and the server
//! decides from what it [proved](Proven) whether to admit it, and as whom. From then on
//! each end pings the other, and takes a connection on which it hears nothing for
//! lost.
//!
//! A peer's [`Connector`] keeps one control connection, and tells its owner the
//! [`State`] that connection is in. On it the server [asks](Control::open) for streams,
//! and the peer dials each as a connection of its own, which carries the bytes of
//! whatever protocol the two speak there. Nothing of that protocol is known here but
//! its version.
//!
//! A command line is [tethered](Tether) by two connections: its connector's, which
//! names the terminal it runs in, and a display connection of its own, which names
//! that terminal again and the directory it serves as its sessions' root, and then
//! carries the display protocol's [messages](messages). A client may run several
//! terminals on one key; the server tells their connections apart by the terminal.
//!
//! A command line may instead [attach](attach) to the server a daemon of its user on its
//! computer serves, by the daemon's key: one display connection, which roots nothing.
//!
//! What asks a process to [stop](stop) is here too: the server, the daemon and the
//! command line keep one rule for it, and the shim, which links none of this, stops on
//! no signal of its own.

#[cfg(unix)]
pub mod attach;
mod connector;
mod control;
mod dial;
pub mod download;
mod endpoint;
mod handshake;
mod identity;
mod sampler;
mod socket;
pub mod stop;
mod tether;

pub use connector::{Admission, Connector, State, admit};
pub use control::{CHALLENGE, Control, Parting, Reports, SAMPLE, Tickets, Unopened, Unredeemed};
pub use dial::{Dial, Tungstenite, WebSocket};
pub use endpoint::{Endpoint, InvalidServerUrl, Purpose, Role, ServerUrl, Version};
pub use handshake::{Presented, Proven, Refusal, Unadmitted, challenge};
pub use identity::{Identity, InvalidKey, KeyError, PublicKey};
pub use socket::{Heard, Messages, Sent, Socket, messages};
pub use tether::{Offer, Peer, Terminal, Tether, Tethered, Untethered};

/// The version of this crate's own messages: the handshake, what a server asks
/// on a control connection, how a stream names its ticket, and what a client's display
/// connection offers. It changes with every breaking change to them, and a peer of
/// another is refused as out of date.
pub const VERSION: u32 = 3;

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        collections::HashMap,
        io,
        pin::Pin,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        task::{Context, Poll, ready},
        time::Duration,
    };

    use futures_util::{Sink, Stream};
    use skyhook_worker::origin::transport::Transport;
    use tokio::sync::mpsc;
    use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
    use zeroize::Zeroizing;

    use super::*;

    /// How long a test waits for what should happen at once.
    const STALLED: Duration = Duration::from_secs(20);

    /// Await `future`, failing the test at the caller if it takes longer than `limit`.
    #[track_caller]
    fn within<T>(limit: Duration, future: impl Future<Output = T>) -> impl Future<Output = T> {
        let caller = std::panic::Location::caller();
        async move {
            tokio::time::timeout(limit, future)
                .await
                .unwrap_or_else(|_| panic!("test synchronization timed out at {caller}"))
        }
    }

    /// Await `future`, failing the test at the caller if it stalls.
    #[track_caller]
    pub(crate) fn bounded<T>(future: impl Future<Output = T>) -> impl Future<Output = T> {
        within(STALLED, future)
    }

    /// Await `future`, which ends once a connection has been silent too long, failing
    /// the test at the caller if it stalls beyond that.
    #[track_caller]
    pub(crate) fn silenced<T>(future: impl Future<Output = T>) -> impl Future<Output = T> {
        within(socket::SILENCE + STALLED, future)
    }

    /// One end of a socket in memory, which shows what the other end sent, pings too.
    pub(crate) struct Memory {
        pub(crate) received: mpsc::UnboundedReceiver<Sent>,
        sending: Option<mpsc::UnboundedSender<Sent>>,
        /// Whether what either end sends, its close too, is lost on its way, unknown to
        /// both.
        severed: Arc<AtomicBool>,
    }

    /// The two ends of a socket in memory.
    pub(crate) fn pair() -> (Memory, Memory) {
        let (near, far) = (mpsc::unbounded_channel(), mpsc::unbounded_channel());
        let severed = Arc::new(AtomicBool::new(false));
        let end = |sending, received| Memory {
            received,
            sending: Some(sending),
            severed: severed.clone(),
        };
        (end(near.0, far.1), end(far.0, near.1))
    }

    impl Stream for Memory {
        type Item = io::Result<Heard>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let heard = ready!(self.received.poll_recv(cx)).map(|sent| match sent {
                Sent::Binary(bytes) => Heard::Binary(bytes),
                Sent::Ping => Heard::Alive,
            });
            match heard {
                None if self.severed.load(Ordering::Relaxed) => Poll::Pending,
                heard => Poll::Ready(heard.map(Ok)),
            }
        }
    }

    impl Sink<Sent> for Memory {
        type Error = io::Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, sent: Sent) -> io::Result<()> {
            let sending = self.sending.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
            if self.severed.load(Ordering::Relaxed) {
                return Ok(());
            }
            sending
                .send(sent)
                .map_err(|_| io::ErrorKind::BrokenPipe.into())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.sending = None;
            Poll::Ready(Ok(()))
        }
    }

    /// The version of the protocol the fixtures' streams carry.
    pub(crate) const PROTOCOL: u32 = 7;
    /// The token a [`Roster`] enrols an unknown key for.
    pub(crate) const TOKEN: &str = "enrol";

    pub(crate) fn server() -> ServerUrl {
        "https://skyhook.example".parse().unwrap()
    }

    /// A server's peers in memory: each is its key, enrolled by [`TOKEN`] until it is
    /// revoked.
    #[derive(Default)]
    pub(crate) struct Roster(Mutex<HashMap<PublicKey, bool>>);

    impl Roster {
        pub(crate) fn enrol(&self, key: PublicKey) {
            self.0.lock().unwrap().insert(key, false);
        }

        pub(crate) fn revoke(&self, key: PublicKey) {
            self.0.lock().unwrap().insert(key, true);
        }

        /// The server's half of the handshake on `socket`, at `endpoint`: the key it
        /// admitted, listed by its text.
        pub(crate) async fn accept<S: Socket>(
            &self,
            socket: S,
            endpoint: &Endpoint<'_>,
        ) -> Result<(PublicKey, S), Unadmitted> {
            let proven = challenge(socket, endpoint.purpose, Some(endpoint.server)).await?;
            let Presented { key, version, .. } = proven.presented;
            let standing = self.0.lock().unwrap().get(&key).copied();
            let refusal = match (standing, proven.presented.token.as_deref()) {
                (Some(false), _) => None,
                (Some(true), _) => Some(Refusal::Revoked),
                (None, Some(TOKEN)) => {
                    self.enrol(key);
                    None
                }
                (None, Some(_)) => Some(Refusal::Token),
                (None, None) => Some(Refusal::Unknown),
            };
            let server = endpoint.version();
            match refusal.or((version != server).then_some(Refusal::Version { server })) {
                Some(refusal) => Err(proven.refuse(refusal).await),
                None => Ok((key, proven.admit(key.to_string().parse().unwrap()).await?)),
            }
        }
    }

    /// Dials in memory: the other end of each socket arrives, with its purpose, where a
    /// test plays the server.
    pub(crate) struct Dialer(pub(crate) mpsc::UnboundedSender<(Purpose, Memory)>);

    impl Dial for Dialer {
        type Socket = Memory;

        async fn dial(&self, _: &ServerUrl, purpose: Purpose) -> io::Result<Memory> {
            let (near, far) = pair();
            let unreachable = |_| io::ErrorKind::ConnectionRefused;
            self.0.send((purpose, far)).map_err(unreachable)?;
            Ok(near)
        }
    }

    /// A connector running as a machine that enrols with [`TOKEN`], and the server a
    /// test plays for it.
    pub(crate) struct Link {
        pub(crate) roster: Roster,
        pub(crate) tickets: Tickets,
        pub(crate) dialed: mpsc::UnboundedReceiver<(Purpose, Memory)>,
        /// Whether the connection dialed last is severed.
        severed: Arc<AtomicBool>,
        /// The streams the connector was handed to serve, each with its root and what
        /// ends its serving once dropped.
        pub(crate) served:
            mpsc::UnboundedReceiver<(String, Transport, tokio::sync::oneshot::Sender<()>)>,
        pub(crate) reported: mpsc::UnboundedReceiver<State>,
        /// Dropped, the connector is asked to stop.
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        pub(crate) running: AbortOnDropHandle<Option<Refusal>>,
    }

    impl Link {
        pub(crate) fn run(identity: Identity) -> Self {
            let (dial, dialed) = mpsc::unbounded_channel();
            let (serve, served) = mpsc::unbounded_channel();
            let (report, reported) = mpsc::unbounded_channel();
            let (stop, stopped) = tokio::sync::oneshot::channel();
            let connector = Connector {
                server: server(),
                peer: Peer::machine(),
                identity,
                name: "peer".into(),
                token: Some(Zeroizing::new(TOKEN.to_owned())),
                protocol: PROTOCOL,
                dial: Dialer(dial),
                serve: move |root, stream| {
                    let (serving, served) = tokio::sync::oneshot::channel();
                    let _ = serve.send((root, stream, serving));
                    async {
                        let _ = served.await;
                    }
                },
                report: move |state| drop(report.send(state)),
            };
            Self {
                roster: Roster::default(),
                tickets: Tickets::default(),
                dialed,
                severed: Arc::default(),
                served,
                reported,
                stop: Some(stop),
                running: AbortOnDropHandle::new(tokio::spawn(connector.run(async {
                    let _ = stopped.await;
                }))),
            }
        }

        /// Ask the connector to stop, as its process is.
        pub(crate) fn stop(&mut self) {
            self.stop = None;
        }

        /// The next `N` states the connector reported, in order.
        pub(crate) async fn states<const N: usize>(&mut self) -> [State; N] {
            let mut states = Vec::new();
            for _ in 0..N {
                states.push(bounded(self.reported.recv()).await.unwrap());
            }
            states.try_into().expect("N states were taken")
        }

        /// The server's end of the connection the connector dials next, which is for
        /// `purpose`.
        pub(crate) async fn dialed(&mut self, purpose: Purpose) -> Memory {
            let (dialed, socket) = bounded(self.dialed.recv()).await.unwrap();
            assert_eq!(dialed, purpose);
            self.severed = socket.severed.clone();
            socket
        }

        /// From now on, lose whatever either end sends on the connection dialed last,
        /// which neither end is told.
        pub(crate) fn sever(&self) {
            self.severed.store(true, Ordering::Relaxed);
        }

        /// The server's half of the handshake on the connection the connector dials
        /// next.
        pub(crate) async fn accept(
            &mut self,
            purpose: Purpose,
        ) -> Result<(PublicKey, Memory), Unadmitted> {
            let socket = self.dialed(purpose).await;
            let (server, protocol) = (&server(), PROTOCOL);
            let endpoint = Endpoint {
                server,
                purpose,
                protocol,
            };
            bounded(self.roster.accept(socket, &endpoint)).await
        }

        /// The server's end of the control connection the connector dials next, which
        /// lasts until what this returns with it is dropped.
        pub(crate) async fn control(&mut self) -> (Control, AbortOnDropHandle<()>) {
            let (key, socket) = self.accept(Purpose::Control(Role::Machine)).await.unwrap();
            let (control, connection) = self.tickets.control(key, socket);
            control.held(None);
            (control, AbortOnDropHandle::new(tokio::spawn(connection)))
        }

        /// The server's end of a stream opened on `control`, once the server has
        /// admitted the connection the connector dials for it.
        pub(crate) async fn open(&mut self, control: &Control) -> Transport {
            let redeeming = async {
                let (key, socket) = self.accept(Purpose::Stream).await.unwrap();
                let redeemed = self.tickets.redeem(key, socket);
                redeemed.await.unwrap();
            };
            let opening = control.open("/work".into(), CancellationToken::new().cancelled_owned());
            let (opened, ()) = bounded(async { tokio::join!(opening, redeeming) }).await;
            opened.unwrap().0
        }
    }
}
