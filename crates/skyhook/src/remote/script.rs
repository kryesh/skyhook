//! Only a script has a lifetime beyond the stream that started it. Its callers
//! still consume a single Running, including across lost starts and endings.

use std::{io, sync::Arc, time::Duration};

use bytes::Bytes;
use skyhook_base::job::ScriptId;
use skyhook_root::script::{Attach, Chunk, Frame, Script, Window, packet};
use skyhook_worker::{
    op::{Answer, CHUNK_BYTES, Input, Operation, Running},
    origin::error::TransportError,
    protocol::Violation,
};
use tokio::{
    io::AsyncReadExt,
    sync::{mpsc, watch},
    time::Instant,
};
use tokio_util::{io::simplex, sync::CancellationToken, task::AbortOnDropHandle};

use super::{Caller, ConnectedRoot, RemoteError, RemoteFault, error::Unreached};

const RETRY_INTERVAL: Duration = Duration::from_millis(100);

type End = Answer<<Script as Operation>::End, String, RemoteError>;

impl ConnectedRoot {
    pub(crate) async fn script(
        &self,
        mut script: Script,
        session: &str,
        stop: CancellationToken,
    ) -> Result<Running<Script, RemoteError>, RemoteError> {
        let Some(lease) = self.connector.script(session) else {
            return self.run(script, &stop, Caller::Session).await;
        };
        let (events, received) = mpsc::channel(1);
        let input = std::mem::take(&mut script.input);
        let stream = Stream {
            id: lease.id,
            session: session.to_owned(),
            start: Some(Arc::new(script)),
            events,
            received: 0,
            replies: Window::default(),
        };
        let root = self.clone();
        let running = AbortOnDropHandle::new(tokio::spawn(stream.run(root, input, stop)));
        let end = async move { skyhook_base::joined(running.await).await };
        Ok(Running::new(received, end, lease))
    }
}

struct Stream {
    id: ScriptId,
    session: String,
    start: Option<Arc<Script>>,
    events: mpsc::Sender<Chunk>,
    received: u64,
    replies: Window<Bytes>,
}

fn detached(error: &RemoteError) -> bool {
    let RemoteFault::Unreached { fault, .. } = &error.fault else {
        return false;
    };
    match &**fault {
        Unreached::Transport(TransportError::Io(error)) => !matches!(
            error.kind.io(),
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput
        ),
        Unreached::Transport(TransportError::Protocol(Violation::ClosedBeforeReply)) => true,
        _ => false,
    }
}

impl Stream {
    async fn run(mut self, root: ConnectedRoot, input: Input, stop: CancellationToken) -> End {
        let mut process = None;
        let mut generation = 0;
        let mut input = input.into_reader();
        let mut submitted = false;
        let mut retry = None;
        loop {
            let reattaching = submitted;
            let end = async {
                let connection = root.connection(&stop, Caller::Session).await?;
                if stop.is_cancelled() {
                    return Err(RemoteFault::Cancelled.into());
                }
                let Some(daemon) = connection.connection.daemon else {
                    return Ok(Err("script root is not a daemon".into()));
                };
                if *process.get_or_insert(daemon) != daemon {
                    return Ok(Err("daemon restarted; script state was lost".into()));
                }
                generation += 1;
                let (writer, reader) = simplex::new(CHUNK_BYTES);
                let request = Attach {
                    id: self.id,
                    reconcile: if generation == 1 {
                        root.connector.offline_scripts()
                    } else {
                        None
                    },
                    session: self.session.clone(),
                    generation,
                    received: self.received,
                    start: self.start.clone(),
                    input: Input::new(reader),
                };
                let running = connection.run_root(request)?;
                // The daemon can start the script even if its acknowledgement is lost.
                submitted = true;
                self.transfer(running, writer, &mut input).await
            }
            .await;
            match end {
                Err(error) if detached(&error) => {}
                Err(error) if reattaching => return Err(error.reattaching()),
                end => return end,
            }
            // Reconnect immediately after progress. A new handshake or the
            // same opening acknowledgement can repeat without moving a byte.
            let progress = (self.received, self.replies.acknowledged());
            if let Some((previous, next)) = retry
                && previous == progress
            {
                stop.run_until_cancelled(tokio::time::sleep_until(next))
                    .await
                    .ok_or(RemoteFault::Cancelled)?;
            }
            retry = Some((progress, Instant::now() + RETRY_INTERVAL));
        }
    }

    async fn transfer(
        &mut self,
        mut running: Running<Attach, RemoteError>,
        writer: simplex::Sender,
        input: &mut (impl tokio::io::AsyncRead + Unpin),
    ) -> End {
        let accepted = match running.event().await {
            Some(Frame::Ack(accepted)) => accepted,
            Some(Frame::Data(_)) => return Ok(Err("missing script acknowledgement".into())),
            None => return running.end().await,
        };
        self.start = None;
        let (ack, cursor) = watch::channel((self.received, accepted));
        let send = send(&mut self.replies, writer, input, cursor);
        let receive = async {
            while let Some(frame) = running.event().await {
                match frame {
                    Frame::Data(chunk) => {
                        let chunk = Arc::into_inner(chunk).expect("decoded event");
                        if self.events.send(chunk).await.is_err() {
                            return Err(RemoteFault::Cancelled.into());
                        }
                        self.received += 1;
                        ack.send_modify(|cursor| cursor.0 = self.received);
                    }
                    Frame::Ack(accepted) => ack.send_modify(|cursor| cursor.1 = accepted),
                }
            }
            running.end().await
        };
        tokio::select! {
            // The stream can end before the sender sees the last acknowledgement.
            end = receive => match self.replies.acknowledge(ack.borrow().1) {
                Ok(()) => end,
                Err(error) => Ok(Err(error.to_string())),
            },
            Err(error) = send => Ok(Err(error.to_string())),
        }
    }
}

// Read no further than a window beyond what the daemon retained. Losing the
// writer discards only the physical packet in flight, not the chunk it carries.
async fn send(
    replies: &mut Window<Bytes>,
    mut writer: simplex::Sender,
    input: &mut (impl tokio::io::AsyncRead + Unpin),
    mut cursor: watch::Receiver<(u64, u64)>,
) -> io::Result<()> {
    let (mut received, accepted) = *cursor.borrow_and_update();
    replies.acknowledge(accepted)?;
    for data in replies.pending() {
        if packet(&mut writer, received, Some(data)).await.is_err() {
            return Ok(());
        }
    }
    let mut cancelled = false;
    let mut bytes = vec![0; skyhook_root::script::PAYLOAD];
    loop {
        let data = tokio::select! {
            changed = cursor.changed() => {
                if changed.is_err() { return Ok(()); }
                let (next, accepted) = *cursor.borrow_and_update();
                replies.acknowledge(accepted)?;
                if next == received { continue }
                received = next;
                Some(&[][..])
            }
            read = input.read(&mut bytes), if !cancelled && !replies.full() => {
                let n = read?;
                if n == 0 { cancelled = true; None } else {
                    replies.push(Bytes::copy_from_slice(&bytes[..n]));
                    Some(&bytes[..n])
                }
            }
        };
        if packet(&mut writer, received, data).await.is_err() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        remote::{
            ConnectorError, Lent, RootConnector, ScriptLease,
            manager::tests::{connected, exchange_versions, facts},
        },
        tests::{TestRuntime, bounded},
    };
    use futures_util::future::BoxFuture;
    use skyhook_worker::{
        origin::transport::Transport,
        protocol::{Calls, ClientFrame, FrameReader, WorkerFrame, write_frame},
    };
    use tokio::io::DuplexStream;

    struct Daemon(mpsc::UnboundedSender<DuplexStream>);

    impl RootConnector for Daemon {
        fn connect(&self, _: Caller) -> BoxFuture<'_, Result<Lent, ConnectorError>> {
            Box::pin(async move {
                let (client, peer) = tokio::io::duplex(CHUNK_BYTES);
                self.0.send(peer).unwrap();
                let (output, input) = tokio::io::split(client);
                let transport = Transport {
                    input: Box::new(input),
                    output: Box::new(output),
                    owner: Box::new(()),
                };
                Ok(Lent {
                    daemon: Some([1; 16]),
                    ..transport.into()
                })
            })
        }

        fn script(&self, _: &str) -> Option<ScriptLease> {
            Some(ScriptLease {
                id: ScriptId {
                    server: [2; 16],
                    number: 1,
                },
                owner: Box::new(()),
            })
        }
    }

    /// Lose the stream just after the opening frames or acknowledging a reply.
    async fn lose(peer: DuplexStream, frames: Vec<Frame>, reply_ack: Option<u64>) {
        type Request = ClientFrame<skyhook_root::Operations>;
        type Answer = WorkerFrame<skyhook_root::Operations>;
        let (mut input, mut output) = tokio::io::split(peer);
        exchange_versions(&mut input, &mut output, skyhook_root::VERSION)
            .await
            .unwrap();
        write_frame(&mut output, &Answer::Ready(facts()))
            .await
            .unwrap();
        let mut input = FrameReader::new(input, Calls::Peer);
        let Some(Request::Call { id, .. }) = input.next::<Request>().await.unwrap() else {
            panic!("expected an attachment")
        };
        let events = skyhook_root::EventFrame::Attach(frames);
        write_frame(&mut output, &Answer::Events { id, events })
            .await
            .unwrap();
        if let Some(received) = reply_ack {
            loop {
                match input.next::<Request>().await.unwrap().unwrap() {
                    Request::EventAck { .. } => continue,
                    Request::Input { .. } => break,
                    _ => panic!("expected a reply"),
                }
            }
            let events = skyhook_root::EventFrame::Attach(vec![Frame::Ack(received)]);
            write_frame(&mut output, &Answer::Events { id, events })
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn script_reconnects_are_paced_only_while_stalled() {
        let runtime = TestRuntime::new().await;
        let (send, mut peers) = mpsc::unbounded_channel();
        let root = connected(&runtime, Arc::new(Daemon(send)));
        let stop = CancellationToken::new();
        let script = Script {
            source: String::new(),
            config: String::new(),
            scope: None,
            input: Input::new(&b"reply"[..]),
        };
        tokio::time::pause();
        let running = root.script(script, "s", stop.clone()).await.unwrap();
        let mut next = async || bounded(peers.recv()).await.unwrap();
        let start = Instant::now();
        drop(next().await);
        drop(next().await);
        assert_eq!(start.elapsed(), Duration::ZERO);
        let peer = next().await;
        assert!(start.elapsed() >= RETRY_INTERVAL);
        let stalled = Instant::now();
        bounded(lose(peer, vec![Frame::Ack(0)], None)).await;
        let peer = next().await;
        assert!(stalled.elapsed() >= RETRY_INTERVAL);
        let resumed = Instant::now();
        bounded(lose(peer, vec![Frame::Ack(0)], Some(1))).await;
        let peer = next().await;
        assert_eq!(resumed.elapsed(), Duration::ZERO);
        let chunk = Frame::Data(Arc::new(Chunk::More(Bytes::from_static(b"x"))));
        bounded(lose(peer, vec![Frame::Ack(1), chunk], None)).await;
        drop(next().await);
        assert_eq!(resumed.elapsed(), Duration::ZERO);
        // Cancel during the next pacing interval, not during the lost handshake.
        assert!(
            tokio::time::timeout(RETRY_INTERVAL / 2, next())
                .await
                .is_err()
        );
        let cancelled = Instant::now();
        stop.cancel();
        assert!(matches!(
            bounded(running.end()).await.unwrap_err().fault,
            RemoteFault::Cancelled
        ));
        assert_eq!(cancelled.elapsed(), Duration::ZERO);
        assert!(peers.try_recv().is_err());
    }
}
