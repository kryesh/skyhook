//! A command line tethered to a server: what a client's connections say of the
//! terminal they belong to, and the two connections themselves.

use std::{io, sync::Arc};

use futures_util::{StreamExt as _, stream};
use serde::{Deserialize, Serialize};
use skyhook_config::shown::Shown;
use skyhook_worker::origin::transport::Transport;
use tokio::task::JoinSet;
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use crate::{
    connector::{Connector, State, admit},
    dial::Dial,
    endpoint::{Endpoint, Purpose, Role, ServerUrl},
    handshake::Unadmitted,
    identity::{Identity, random},
    socket::{Messages, Socket, decode, messages, receive, received, send},
};

/// One running command line among those its client's key runs, named by the command
/// line itself for as long as it runs. It admits nothing: both of a terminal's
/// connections are its client's by their key, and this only says which of that
/// client's terminals they belong to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Terminal(#[serde(with = "serde_bytes")] [u8; 16]);

impl Terminal {
    pub fn generate() -> Self {
        Self(random())
    }

    /// The terminal a client's control connection, admitted on `socket`, says it
    /// belongs to: its first message, which it has as long to send as a handshake's
    /// answer. None if the client closes the connection first, as one does that only
    /// proves its key.
    pub async fn heard(socket: &mut impl Socket) -> io::Result<Option<Self>> {
        received(socket)
            .await?
            .map(|message| decode(&message))
            .transpose()
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Peer {
    /// A machine's daemon.
    Machine([u8; 16]),
    /// A command line, running in this terminal.
    Client(Terminal),
}

impl Peer {
    /// One daemon incarnation across all its reconnects, never a credential.
    pub fn machine() -> Self {
        Self::Machine(random())
    }

    pub(crate) fn role(self) -> Role {
        match self {
            Self::Machine(_) => Role::Machine,
            Self::Client(_) => Role::Client,
        }
    }
}

/// What a display connection says first, each the name of the product whose sessions it
/// opens.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum Offer {
    /// A client's terminal: which of its client's terminals it belongs to, the directory
    /// that terminal serves as its sessions' root, and the targets and MCP servers of the
    /// configuration file it was started with, as a person is shown them, no secret's value
    /// or source among them. Nothing else of the file crosses.
    Terminal {
        terminal: Terminal,
        root: String,
        product: String,
        file: Shown,
    },
    /// A command line attached through a machine's key, which roots nothing itself.
    Machine { product: String },
}

impl Offer {
    /// The offer a display connection, admitted on `socket`, makes: its first message,
    /// which it has as long to send as a handshake's answer.
    pub async fn heard(socket: &mut impl Socket) -> io::Result<Self> {
        decode(&receive(socket).await?)
    }
}

pub struct Tether<D, F> {
    pub server: ServerUrl,
    pub identity: Identity,
    /// The name the server lists the command line by.
    pub name: String,
    /// The directory it serves as its sessions' root.
    pub root: String,
    /// The name of the product whose sessions it lists and resumes.
    pub product: String,
    /// The targets and MCP servers of its own file, as its offer shows them.
    pub file: Shown,
    /// The version of the protocol `serve` speaks on a stream.
    pub protocol: u32,
    /// The version of the display protocol its display connection carries.
    pub display: u32,
    pub dial: D,
    /// Serves one stream on the directory the server named, until the stream ends.
    pub serve: F,
}

#[derive(Debug, thiserror::Error)]
pub enum Untethered {
    #[error(transparent)]
    Control(Unadmitted),
    #[error(transparent)]
    Display(Unadmitted),
}

pub struct Tethered {
    /// Once its messages end, or are dropped, the control connection is closed.
    pub display: Messages,
    /// The connector keeping the control connection, which ends the first time that
    /// connection is lost, or once it is closed after the display connection, with why:
    /// the server's refusal, if it told one before the connection ended. The terminal's
    /// sessions are rooted through it, so it is not dialed again. It completes once every
    /// stream it served has ended and its serving has returned. Dropping this ends it and
    /// drops every stream's serving.
    pub control: AbortOnDropHandle<Unadmitted>,
}

impl<D, F, Serving> Tether<D, F>
where
    D: Dial + Send + 'static,
    F: Fn(String, Transport) -> Serving + Send + Sync + 'static,
    Serving: Future<Output = ()> + Send + 'static,
{
    /// Connect the command line, in a terminal of its own: its control connection
    /// first, and once the server has admitted that, its display connection. Failing
    /// to reach the server, or being refused by it, on either is this one's failure.
    pub async fn connect(self) -> Result<Tethered, Untethered> {
        let terminal = Terminal::generate();
        let connector = Arc::new(Connector {
            server: self.server,
            peer: Peer::Client(terminal),
            identity: self.identity,
            name: self.name,
            token: None,
            protocol: self.protocol,
            dial: self.dial,
            serve: self.serve,
            report: drop::<State>,
        });
        let socket = connector.control(&mut None).await;
        let socket = socket.map_err(Untethered::Control)?;
        let held = Arc::clone(&connector);
        let ended = CancellationToken::new();
        // It tells nothing, and closes the connection once its display connection ends.
        let left = stream::once(ended.clone().cancelled_owned());
        let left = left.filter_map(|()| std::future::ready(None::<io::Result<bytes::Bytes>>));
        // A stream's serving holds the cleanup of what it started, so its streams end
        // from this end and their serving is awaited, never dropped, before the
        // connection's end is told.
        let control = AbortOnDropHandle::new(tokio::spawn(async move {
            let (mut serving, ending) = (JoinSet::new(), CancellationToken::new());
            let mut sampler = crate::sampler::Sampler::new();
            let ended = held.held(socket, &mut serving, &ending, left, &mut sampler);
            // A terminal never asks the server to stop its machine.
            let ended = match ended.await {
                Ok(()) => io::Error::from(io::ErrorKind::InvalidData).into(),
                Err(ended) => ended,
            };
            ending.cancel();
            while serving.join_next().await.is_some() {}
            ended
        }));
        let endpoint = Endpoint {
            server: &connector.server,
            purpose: Purpose::Display,
            protocol: self.display,
        };
        let (dial, identity, name) = (&connector.dial, &connector.identity, &connector.name);
        let admitted = admit(dial, &endpoint, identity, name, None).await;
        let mut socket = admitted.map_err(Untethered::Display)?.socket;
        let (root, product, file) = (self.root, self.product, self.file);
        let offer = Offer::Terminal {
            terminal,
            root,
            product,
            file,
        };
        let offered = send(&mut socket, &offer).await;
        offered.map_err(|error| Untethered::Display(error.into()))?;
        let mut display = messages(socket);
        let ending = ended.clone().drop_guard();
        let end = stream::once(async move {
            drop(ending);
            None
        });
        let incoming = display.incoming.map(Some).chain(end);
        display.incoming = Box::pin(incoming.filter_map(std::future::ready));
        Ok(Tethered { display, control })
    }
}

#[cfg(test)]
mod tests {
    use tokio::{io::AsyncReadExt as _, sync::mpsc};

    use super::*;
    use crate::{
        PublicKey, Refusal, Tickets, challenge,
        tests::{Dialer, Memory, PROTOCOL, Roster, bounded, server},
    };

    /// A command line tethered to a server played in memory, serving its streams with
    /// `serve`: its key, the server's ends of its control and display connections, and
    /// what it dials after them.
    async fn connected<Serving>(
        serve: impl Fn(String, Transport) -> Serving + Send + Sync + 'static,
    ) -> (
        Tethered,
        PublicKey,
        [Memory; 2],
        mpsc::UnboundedReceiver<(Purpose, Memory)>,
    )
    where
        Serving: Future<Output = ()> + Send + 'static,
    {
        let (identity, roster) = (Identity::generate(), Roster::default());
        let key = identity.public_key();
        roster.enrol(key);
        let (dial, mut dialed) = mpsc::unbounded_channel();
        let tether = Tether {
            server: server(),
            identity,
            name: "laptop".into(),
            root: "/work".into(),
            product: "skyhook".into(),
            file: Shown::default(),
            protocol: PROTOCOL,
            display: PROTOCOL,
            dial: Dialer(dial),
            serve,
        };
        let serving = async {
            let mut admitted = Vec::new();
            for purpose in [Purpose::Control(Role::Client), Purpose::Display] {
                let (dialed, socket) = dialed.recv().await.unwrap();
                assert_eq!(dialed, purpose);
                let endpoint = Endpoint {
                    server: &server(),
                    purpose,
                    protocol: PROTOCOL,
                };
                admitted.push(roster.accept(socket, &endpoint).await.unwrap().1);
            }
            admitted
        };
        let connected = bounded(async { tokio::join!(tether.connect(), serving) });
        let (tethered, admitted) = connected.await;
        let admitted = admitted.try_into().unwrap_or_else(|_| unreachable!());
        (tethered.unwrap(), key, admitted, dialed)
    }

    /// A tethered command line ends once its control connection alone is lost, with the
    /// failure that lost it, and dials it no more. Once its display connection ends, it
    /// closes its control connection and reads on: a refusal the server tells before its
    /// own close ends it with that refusal.
    #[tokio::test]
    async fn a_tethered_command_line_ends_once_either_connection_ends() {
        let (tethered, _, [control, _display], mut dialed) = connected(|_, _| async {}).await;
        drop(control);
        let ended = bounded(tethered.control).await.unwrap();
        assert!(matches!(ended, Unadmitted::Socket(_)), "{ended:?}");
        assert!(dialed.try_recv().is_err());

        let (mut tethered, _, [mut control, display], _dialed) = connected(|_, _| async {}).await;
        drop(display);
        bounded(async { while tethered.display.incoming.next().await.is_some() {} }).await;
        // The command line has closed its control connection before the server tells it.
        bounded(async { while control.received.recv().await.is_some() {} }).await;
        let key = Identity::generate().public_key();
        let (refusing, connection) = Tickets::default().control(key, control);
        refusing.part(crate::Parting::Refused(Refusal::Revoked));
        let _connection = tokio::spawn(connection);
        let ended = bounded(tethered.control).await.unwrap();
        assert!(
            matches!(ended, Unadmitted::Refused(Refusal::Revoked)),
            "{ended:?}"
        );
    }

    /// A tethered command line whose control connection is lost ends the streams it
    /// serves from its own end, and ends only once their serving has finished: what that
    /// does once its stream ends is done before the loss is told, though the server's end
    /// of the stream stays open.
    #[tokio::test]
    async fn a_lost_tether_ends_once_its_streams_serving_has_finished() {
        let (begun, mut beginning) = mpsc::unbounded_channel();
        let (finished, mut finishing) = mpsc::unbounded_channel();
        let serve = move |_, stream: Transport| {
            let (_, finished) = (begun.send(()), finished.clone());
            async move {
                let Transport {
                    input,
                    mut output,
                    owner,
                } = stream;
                let _ = output.read_to_end(&mut Vec::new()).await;
                drop((input, owner));
                // Cleanup that waits on something of its own.
                tokio::task::yield_now().await;
                let _ = finished.send(());
            }
        };
        let (tethered, key, [mut control, _display], mut dialed) = connected(serve).await;
        bounded(Terminal::heard(&mut control))
            .await
            .unwrap()
            .unwrap();
        let tickets = Tickets::default();
        let (asking, connection) = tickets.control(key, control);
        let connection = AbortOnDropHandle::new(tokio::spawn(connection));
        let redeeming = async {
            let (purpose, socket) = dialed.recv().await.unwrap();
            let proven = challenge(socket, purpose, Some(&server())).await.unwrap();
            let socket = proven.admit("laptop".parse().unwrap()).await.unwrap();
            tickets.redeem(key, socket).await.unwrap();
        };
        let opening = asking.open("/work".into(), CancellationToken::new().cancelled_owned());
        let (opened, ()) = bounded(async { tokio::join!(opening, redeeming) }).await;
        let _stream = opened.unwrap();
        bounded(beginning.recv()).await.unwrap();
        drop(connection);
        let ended = bounded(tethered.control).await.unwrap();
        assert!(matches!(ended, Unadmitted::Socket(_)), "{ended:?}");
        assert!(
            finishing.try_recv().is_ok(),
            "the loss was told before its stream's serving finished"
        );
    }
}
