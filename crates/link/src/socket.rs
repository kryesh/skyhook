//! A WebSocket as a link uses it: binary messages, each a typed message of the
//! handshake or of a control connection, or a piece of a stream's bytes, and the pings
//! by which each end keeps an idle connection open through a proxy and knows the
//! other is still there.

use std::{
    io,
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{
    Sink, SinkExt as _, Stream, StreamExt as _,
    stream::{self, SplitSink, SplitStream},
};
use serde::{Deserialize, Serialize};
use skyhook_base::{limits::MESSAGE_BYTES, msgpack};
use skyhook_worker::origin::transport::Transport;
use tokio::{
    io::AsyncWrite,
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, Interval, MissedTickBehavior, Sleep},
};
use tokio_util::{io::StreamReader, sync::PollSender};

#[derive(Debug, PartialEq, Eq)]
pub enum Sent {
    Binary(Bytes),
    /// A ping, which the other end's WebSocket answers by itself.
    Ping,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Heard {
    Binary(Bytes),
    /// A ping or the answer to one: nothing to read, but the other end is there.
    Alive,
}

/// A WebSocket, as whatever implements it is adapted for a link. As a stream it yields
/// what is heard, a ping and the answer to one too, and ends once the other end has
/// closed the socket; a socket lost without a close fails. As a sink it sends what a
/// link sends, and closing it closes the socket.
pub trait Socket:
    Stream<Item = io::Result<Heard>> + Sink<Sent, Error = io::Error> + Send + Unpin + 'static
{
}

impl<T> Socket for T where
    T: Stream<Item = io::Result<Heard>> + Sink<Sent, Error = io::Error> + Send + Unpin + 'static
{
}

/// How often each end of an admitted connection pings the other: well inside the idle
/// timeouts of common reverse proxies, the shortest of which are 30 seconds.
const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// How long an end waits on the other. An end that hears nothing at all on an admitted
/// connection for this long, though two of the other's pings and the answers to two of
/// its own were due and had ten seconds more to arrive, takes the connection for lost.
/// An end that awaits an answer, to its dialing or within a handshake, gives the other
/// as long for it, and as long to take what it is sent.
pub(crate) const SILENCE: Duration = Duration::from_secs(2 * KEEP_ALIVE.as_secs() + 10);

pub(crate) fn keep_alive() -> Interval {
    let mut pings = tokio::time::interval_at(Instant::now() + KEEP_ALIVE, KEEP_ALIVE);
    pings.set_missed_tick_behavior(MissedTickBehavior::Delay);
    pings
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

/// What the other end answers, unless it takes longer than [`SILENCE`] over it.
pub(crate) async fn awaited<T>(answer: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    let late = |_| Err(io::ErrorKind::TimedOut.into());
    (tokio::time::timeout(SILENCE, answer).await).unwrap_or_else(late)
}

/// Send `sent`, unless the other end takes longer than [`SILENCE`] to take it: an end
/// that takes nothing holds a connection as one that says nothing does.
pub(crate) async fn deliver(
    socket: &mut (impl Sink<Sent, Error = io::Error> + Unpin),
    sent: Sent,
) -> io::Result<()> {
    awaited(socket.send(sent)).await
}

pub(crate) async fn send(
    socket: &mut (impl Sink<Sent, Error = io::Error> + Unpin),
    message: &impl Serialize,
) -> io::Result<()> {
    deliver(socket, Sent::Binary(encode(message)?)).await
}

pub(crate) fn encode(message: &impl Serialize) -> io::Result<Bytes> {
    rmp_serde::to_vec(message).map(Bytes::from).map_err(invalid)
}

/// Send each message `outgoing` yields, and a ping whenever one is due between them,
/// each delivered as [`deliver`] does, until `outgoing` ends or a send fails.
pub(crate) async fn pinged(
    sink: &mut (impl Sink<Sent, Error = io::Error> + Unpin),
    outgoing: impl Stream<Item = io::Result<Bytes>>,
) -> io::Result<()> {
    sent(sink, outgoing.map(|message| message.map(Sent::Binary))).await
}

/// [`pinged`], for what `outgoing` yields to send as it is: a message, or a ping asked
/// for out of turn.
pub(crate) async fn sent(
    sink: &mut (impl Sink<Sent, Error = io::Error> + Unpin),
    outgoing: impl Stream<Item = io::Result<Sent>>,
) -> io::Result<()> {
    let mut outgoing = std::pin::pin!(outgoing);
    let mut keep_alive = keep_alive();
    loop {
        let sent = tokio::select! {
            sent = outgoing.next() => match sent {
                Some(sent) => sent?,
                None => return Ok(()),
            },
            _ = keep_alive.tick() => Sent::Ping,
        };
        deliver(sink, sent).await?;
    }
}

/// The binary message a handshake awaits next. Whatever else the other end sends
/// meanwhile gains it no time, and a socket closed instead has failed.
pub(crate) async fn receive(socket: &mut impl Socket) -> io::Result<Bytes> {
    let received = received(socket).await?;
    received.ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
}

/// [`receive`], but none once the other end has closed the socket.
pub(crate) async fn received(socket: &mut impl Socket) -> io::Result<Option<Bytes>> {
    awaited(async {
        loop {
            match socket.next().await {
                Some(Ok(Heard::Binary(message))) => return Ok(Some(message)),
                Some(Ok(Heard::Alive)) => {}
                Some(Err(error)) => return Err(error),
                None => return Ok(None),
            }
        }
    })
    .await
}

/// The typed message `message` holds. One that holds none fails as invalid data and
/// says no more: the decoder's own words quote the message, which the other end wrote.
pub(crate) fn decode<'a, T: Deserialize<'a>>(message: &'a [u8]) -> io::Result<T> {
    msgpack::decode(message).map_err(|_| io::ErrorKind::InvalidData.into())
}

pub(crate) fn listen<S: Socket>(socket: S) -> (SplitSink<S, Sent>, Listening<SplitStream<S>>) {
    let (sink, heard) = socket.split();
    let silence = Box::pin(tokio::time::sleep(SILENCE));
    (
        sink,
        Listening {
            heard,
            silence,
            alive: None,
        },
    )
}

/// The binary messages heard on an admitted connection, which is lost, failing as
/// timed out, once nothing at all has been heard on it for [`SILENCE`].
pub(crate) struct Listening<H> {
    heard: H,
    /// Ends [`SILENCE`] after the last thing heard.
    silence: Pin<Box<Sleep>>,
    alive: Option<tokio::sync::watch::Sender<()>>,
}

impl<H> Listening<H> {
    /// Told whenever anything at all is heard from now on, a ping's answer included.
    pub(crate) fn alive(&mut self) -> tokio::sync::watch::Receiver<()> {
        self.alive
            .get_or_insert_with(|| tokio::sync::watch::Sender::new(()))
            .subscribe()
    }
}

impl<H: Stream<Item = io::Result<Heard>> + Unpin> Stream for Listening<H> {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            // What has arrived is heard before the silence is measured, so a reader
            // that was slow to come back finds the other end no less alive for it.
            let heard = match self.heard.poll_next_unpin(cx) {
                Poll::Ready(Some(Ok(heard))) => heard,
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error))),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => {
                    ready!(self.silence.as_mut().poll(cx));
                    return Poll::Ready(Some(Err(io::ErrorKind::TimedOut.into())));
                }
            };
            self.silence.as_mut().reset(Instant::now() + SILENCE);
            if let Some(alive) = &self.alive {
                alive.send_replace(());
            }
            if let Heard::Binary(message) = heard {
                return Poll::Ready(Some(Ok(message)));
            }
        }
    }
}

/// The binary messages of a connection, for a protocol that frames itself in them.
pub struct Messages {
    /// What is heard, until the other end closes the connection, fails it or falls
    /// silent.
    pub incoming: Pin<Box<dyn Stream<Item = Bytes> + Send>>,
    /// Where to send, each message within what the other end reads. Pings go between
    /// them, and once this is dropped the connection is closed after what was sent. It
    /// fails once the other end has taken nothing for as long as it may fall silent.
    pub outgoing: Pin<Box<dyn Sink<Bytes, Error = io::Error> + Send>>,
    /// Completes once `outgoing` is dropped and what was sent on it has been written,
    /// the connection closed after it, as far as the other end took it.
    pub sent: JoinHandle<()>,
}

/// The binary messages `socket` carries, pinged while it is open.
pub fn messages<S: Socket>(socket: S) -> Messages {
    let (mut sink, heard) = listen(socket);
    let incoming = futures_util::stream::unfold(heard, async |mut heard| {
        let message = heard.next().await?.ok()?;
        Some((message, heard))
    });
    let (sending, mut written) = mpsc::channel::<Bytes>(1);
    let sent = tokio::spawn(async move {
        let written = stream::poll_fn(|cx| written.poll_recv(cx)).map(Ok);
        if pinged(&mut sink, written).await.is_ok() {
            let _ = awaited(sink.close()).await;
        }
    });
    let outgoing = PollSender::new(sending).sink_map_err(closed);
    Messages {
        incoming: Box::pin(incoming),
        outgoing: Box::pin(outgoing),
        sent,
    }
}

/// The byte stream `socket`'s binary messages carry, pinged while it is open. The
/// other end's close is the stream's end, and its silence fails the stream's reads as
/// timed out. Either direction failing ends both: reads fail as it did, and writes fail.
/// Dropping the transport closes the socket: what was flushed has been sent, and the
/// close follows it if the socket takes it at once. Once `ending` completes the stream
/// ends from this end, as though the other had closed it, and its writes fail.
pub(crate) fn transport<S: Socket>(
    socket: S,
    ending: impl Future<Output = ()> + Send + 'static,
) -> Transport {
    let (chunks, written) = mpsc::channel(1);
    let (heard, hearing) = mpsc::channel(1);
    let (ended, end) = oneshot::channel();
    let (owner, dropped) = oneshot::channel();
    tokio::spawn(pump(socket, written, heard, ended, dropped, ending));
    // What was heard, then how the stream ended: a pump stopped without saying cut it
    // short.
    let read = futures_util::stream::unfold((hearing, Some(end)), async |(mut hearing, end)| {
        if let Some(heard) = hearing.recv().await {
            return Some((Ok(heard), (hearing, end)));
        }
        let ended = end?
            .await
            .unwrap_or(Err(io::ErrorKind::UnexpectedEof.into()));
        Some((Err(ended.err()?), (hearing, None)))
    });
    Transport {
        input: Box::new(Writer {
            chunks: PollSender::new(chunks),
            flush: Flush::Done,
        }),
        output: Box::new(StreamReader::new(Box::pin(read))),
        owner: Box::new(owner),
    }
}

/// Carry `socket` both ways: send `written` chunks, pinging between
/// them, then close the socket; and hand what is heard to `heard` as it is read. The
/// stream ends once the other end closes it or either direction fails, which `ended`
/// is told and neither direction outlasts, as it is once `ending` completes. All of it
/// only until `dropped` completes, or for as long as the socket takes it without waiting.
async fn pump<S: Socket>(
    socket: S,
    mut written: mpsc::Receiver<Bytes>,
    heard: mpsc::Sender<Bytes>,
    ended: oneshot::Sender<io::Result<()>>,
    dropped: oneshot::Receiver<!>,
    ending: impl Future<Output = ()>,
) {
    let (sink, mut listening) = listen(socket);
    let writing = async {
        // A write spanning two messages still takes one flush. Never wait for
        // another write to fill a message or to flush it.
        let mut sink = sink.with_flat_map(|mut sent| {
            let first = match &mut sent {
                Sent::Binary(bytes) if bytes.len() > MESSAGE_BYTES => {
                    Some(Sent::Binary(bytes.split_to(MESSAGE_BYTES)))
                }
                _ => None,
            };
            stream::iter(first.into_iter().chain([sent]).map(Ok))
        });
        // An empty chunk is a writer's flush mark.
        let chunks = stream::poll_fn(|cx| written.poll_recv(cx))
            .filter(|chunk| std::future::ready(!chunk.is_empty()))
            .map(Ok);
        pinged(&mut sink, chunks).await?;
        awaited(sink.close()).await?;
        // Shut down: what the other end still sends is read on to its end.
        std::future::pending::<io::Result<()>>().await
    };
    let reading = async {
        // The socket is read only as the reader wants it, so the silence is measured
        // only while it does.
        while let Ok(read) = heard.reserve().await {
            match listening.next().await {
                Some(message) => read.send(message?),
                None => return Ok(()),
            }
        }
        // A reader that has gone leaves the writing to go on.
        std::future::pending::<io::Result<()>>().await
    };
    // An end from this one is taken before what either direction does next.
    let end = tokio::select! {
        biased;
        _ = dropped => return,
        () = ending => Ok(()),
        end = writing => end,
        end = reading => end,
    };
    let _ = ended.send(end);
}

/// A stream's writing end: each write is a chunk for the pump to send.
struct Writer {
    chunks: PollSender<Bytes>,
    flush: Flush,
}

/// How far what was written is from flushed.
enum Flush {
    /// Everything written has been sent.
    Done,
    Written,
    /// Both places (one sending, one waiting) taken in a single write.
    Pair,
    /// An empty chunk follows what was written. The pump sends each chunk whole before
    /// it takes the next, so once it has taken this one, what was written has been sent.
    Marked,
}

fn closed<T>(_: T) -> io::Error {
    io::ErrorKind::BrokenPipe.into()
}

impl AsyncWrite for Writer {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buffer.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if matches!(self.flush, Flush::Pair) {
            ready!(self.as_mut().poll_flush(cx))?;
        }
        ready!(self.chunks.poll_reserve(cx)).map_err(closed)?;
        // A full worker piece and its framing spill just into a second message.
        // Hand both off together when neither place is in use.
        let pair = matches!(self.flush, Flush::Done) && buffer.len() > MESSAGE_BYTES;
        let room = if pair {
            2 * MESSAGE_BYTES
        } else {
            MESSAGE_BYTES
        };
        let chunk = &buffer[..buffer.len().min(room)];
        (self.chunks.send_item(Bytes::copy_from_slice(chunk))).map_err(closed)?;
        self.flush = if pair { Flush::Pair } else { Flush::Written };
        Poll::Ready(Ok(chunk.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if matches!(self.flush, Flush::Written | Flush::Pair) {
            ready!(self.chunks.poll_reserve(cx)).map_err(closed)?;
            self.chunks.send_item(Bytes::new()).map_err(closed)?;
            self.flush = Flush::Marked;
        }
        if matches!(self.flush, Flush::Marked) {
            // The one place a chunk waits is free again once the pump has taken the mark.
            ready!(self.chunks.poll_reserve(cx)).map_err(closed)?;
            self.flush = Flush::Done;
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.as_mut().poll_flush(cx))?;
        // The slot the flush reserved holds the channel open: given back, the pump
        // hears the end.
        self.chunks.close();
        self.chunks.abort_send();
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::tests::{bounded, pair, silenced};

    /// Bytes written at one end are read at the other in order, however the writes and
    /// reads are sized against the messages that carry them; what was flushed before an
    /// end was dropped arrives, and then the stream ends.
    #[tokio::test(start_paused = true)]
    async fn bytes_cross_message_boundaries_and_a_close_ends_the_stream() {
        let (near, far) = pair();
        let (mut near, mut far) = (transport(near, pending()), transport(far, pending()));
        let sent: Vec<u8> = (0..2 * MESSAGE_BYTES + 5).map(|byte| byte as u8).collect();
        let writing = sent.clone();
        let written = tokio::spawn(async move {
            near.input.write_all(&writing).await.unwrap();
            near.input.flush().await.unwrap();
            let mut answer = [0; 6];
            near.output.read_exact(&mut answer).await.unwrap();
            near.input.write_all(b"last").await.unwrap();
            near.input.flush().await.unwrap();
            answer
        });
        let mut received = vec![0; sent.len()];
        for piece in received.chunks_mut(1000) {
            bounded(far.output.read_exact(piece)).await.unwrap();
        }
        assert_eq!(received, sent);
        far.input.write_all(b"answer").await.unwrap();
        assert_eq!(&bounded(written).await.unwrap(), b"answer");
        let mut rest = Vec::new();
        bounded(far.output.read_to_end(&mut rest)).await.unwrap();
        assert_eq!(rest, b"last");
    }

    /// A flush returns once the socket has what was written.
    #[tokio::test(start_paused = true)]
    async fn a_flush_returns_once_the_socket_has_what_was_written() {
        let (near, mut far) = pair();
        let mut stream = transport(near, pending());
        stream.input.write_all(b"written").await.unwrap();
        bounded(stream.input.flush()).await.unwrap();
        let written = Sent::Binary(Bytes::from_static(b"written"));
        assert_eq!(far.received.try_recv().ok(), Some(written));
        let bytes = vec![3; MESSAGE_BYTES + 1];
        stream.input.write_all(&bytes).await.unwrap();
        bounded(stream.input.flush()).await.unwrap();
        for chunk in bytes.chunks(MESSAGE_BYTES) {
            let sent = Sent::Binary(Bytes::copy_from_slice(chunk));
            assert_eq!(far.received.try_recv().ok(), Some(sent));
        }
    }

    /// A shutdown is the stream's end to the other end, which reads what was written
    /// before it and then the end, while this end is kept.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_is_an_end_the_other_end_reads() {
        let (near, far) = pair();
        let (mut near, mut far) = (transport(near, pending()), transport(far, pending()));
        near.input.write_all(b"last").await.unwrap();
        bounded(near.input.shutdown()).await.unwrap();
        let mut read = Vec::new();
        bounded(far.output.read_to_end(&mut read)).await.unwrap();
        assert_eq!(read, b"last");
    }

    /// A socket that takes nothing it is sent, and hears what a test feeds it.
    struct Stalled(mpsc::UnboundedReceiver<io::Result<Heard>>);

    impl Stream for Stalled {
        type Item = io::Result<Heard>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.0.poll_recv(cx)
        }
    }

    impl Sink<Sent> for Stalled {
        type Error = io::Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }

        fn start_send(self: Pin<&mut Self>, _: Sent) -> io::Result<()> {
            unreachable!("a stalled socket is never ready")
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    /// A stream whose reads fail ends its writes too, though the socket holds them up:
    /// what waits to be written fails, and the reads fail as the socket did.
    #[tokio::test(start_paused = true)]
    async fn a_failed_read_fails_the_writes_a_stalled_socket_holds_up() {
        let (feeding, heard) = mpsc::unbounded_channel();
        let mut stream = transport(Stalled(heard), pending());
        let written = vec![0; 3 * MESSAGE_BYTES];
        let writing = stream.input.write_all(&written);
        feeding
            .send(Err(io::ErrorKind::ConnectionReset.into()))
            .unwrap();
        let failed = bounded(writing).await.unwrap_err();
        assert_eq!(failed.kind(), io::ErrorKind::BrokenPipe);
        let read = bounded(stream.output.read(&mut [0])).await;
        assert_eq!(read.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
    }

    /// A stream whose socket takes nothing is lost once it has taken nothing for as long
    /// as an end may fall silent, though the other end is heard all the while.
    #[tokio::test(start_paused = true)]
    async fn a_stream_its_socket_takes_nothing_of_is_lost() {
        let (feeding, heard) = mpsc::unbounded_channel();
        let mut stream = transport(Stalled(heard), pending());
        let _alive = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            while feeding.send(Ok(Heard::Alive)).is_ok() {
                tokio::time::sleep(KEEP_ALIVE).await;
            }
        }));
        let read = silenced(stream.output.read(&mut [0])).await;
        assert_eq!(read.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    /// A connection's messages are sent only while its other end takes them: once it
    /// reads nothing, sending fails after as long as the end may fall silent, rather
    /// than holding the connection open.
    #[tokio::test(start_paused = true)]
    async fn messages_fail_once_the_other_end_stops_reading() {
        use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
        let (near, _far) = tokio::io::duplex(1024);
        let near = WebSocketStream::from_raw_socket(near, Role::Server, None).await;
        let Messages { mut outgoing, .. } = messages(crate::Tungstenite::new(near));
        let sending = async {
            loop {
                if outgoing.send(Bytes::from(vec![0; 4096])).await.is_err() {
                    return;
                }
            }
        };
        silenced(sending).await;
    }

    /// An idle stream is pinged, so a proxy between its ends sees it alive; and a
    /// stream that hears nothing from its other end, which neither pings nor closes, is
    /// lost: its reads fail as timed out rather than end.
    #[tokio::test(start_paused = true)]
    async fn an_idle_stream_is_pinged_and_a_silent_one_is_lost() {
        let (near, mut far) = pair();
        let mut stream = transport(near, pending());
        assert_eq!(bounded(far.received.recv()).await, Some(Sent::Ping));
        let read = silenced(stream.output.read(&mut [0])).await;
        assert_eq!(read.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}
