//! Frames on the wire: each a big-endian `u32` length, then its MessagePack bytes,
//! fields in order. Ends of one [`VERSION`](super::VERSION) need no field names. A
//! frame of a call's stream too large for one is sent as pieces of its bytes on that
//! stream, other streams' frames going between them. A reader holds at most
//! [`Unfinished::CONNECTION`] of frames whose pieces have begun and not ended, and room
//! for no more than has arrived of them. A frame's size is the bytes of its encoding, at
//! both ends: a writer begins a frame in pieces only once those it has begun leave room
//! for it whole, in bytes and in number, or none is begun. A frame may carry a
//! credential, so its bytes are held only where they are zeroed once written or
//! decoded, in buffers never grown in place, which so leave no copy behind.
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

use serde::{Deserialize, Serialize};
use skyhook_base::{limits::Unfinished, msgpack};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    sync::{mpsc, oneshot},
};
use zeroize::{Zeroize as _, Zeroizing};

use super::{CallId, CallIds, Carried, Frame, Set, Violation, WorkerFrame};

/// The most bytes a frame of a call's stream takes before it is sent in pieces.
const PART_BYTES: usize = 64 * 1024;
/// The most bytes a frame read takes: a piece and what wraps it, with room to spare.
const MAX_FRAME_BYTES: usize = 2 * PART_BYTES;
/// How many bytes of waiting frames a writer gathers into one write.
const WRITE_BYTES: usize = 64 * 1024;
/// The least room a reader takes for a piece where the ceiling leaves it, which the
/// pieces of a few bytes after it then share: no writer sends those, but a peer could.
const ROOM: usize = 4 * 1024;

fn too_large() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, "RPC frame is too large")
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, error)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What one frame on the wire carries: a frame whole, or a piece of the bytes of a
/// call's frame too large for one, more following on its stream until its last.
#[derive(Deserialize, Serialize)]
enum Sent<'a, F> {
    Whole(F),
    Piece {
        call: CallId,
        #[serde(with = "serde_bytes")]
        bytes: &'a [u8],
    },
    Last {
        call: CallId,
        #[serde(with = "serde_bytes")]
        bytes: &'a [u8],
    },
}

/// Append `value`'s bytes to `buffer`.
fn encode(buffer: &mut Vec<u8>, value: &impl Serialize) -> std::io::Result<()> {
    rmp_serde::encode::write(buffer, value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))
}

/// Append `sent` to `buffer` as one frame on the wire.
fn encode_into<F: Serialize>(buffer: &mut Vec<u8>, sent: &Sent<F>) -> std::io::Result<()> {
    let start = buffer.len();
    buffer.extend_from_slice(&[0; 4]);
    encode(buffer, sent)?;
    let length = u32::try_from(buffer.len() - start - 4).map_err(|_| too_large())?;
    buffer[start..start + 4].copy_from_slice(&length.to_be_bytes());
    Ok(())
}

/// Append `frame` to `buffer`, or when it is too large for one frame its first
/// piece, what is left of it returned to follow on its stream's later turns.
fn encode_frame<F: Frame>(
    buffer: &mut Vec<u8>,
    queued: Queued<F>,
) -> std::io::Result<Option<Pieces>> {
    let Queued { frame, length, .. } = queued;
    if length <= PART_BYTES {
        return encode_into(buffer, &Sent::Whole(frame)).map(|()| None);
    }
    let call = frame.call().ok_or_else(too_large)?;
    let mut bytes = Zeroizing::new(Vec::with_capacity(length));
    encode(&mut bytes, &frame)?;
    let sent = 0;
    Pieces { call, bytes, sent }.encode_next(buffer)
}

/// The bytes of a frame being sent in pieces, held once, and how many are sent.
struct Pieces {
    call: CallId,
    bytes: Zeroizing<Vec<u8>>,
    sent: usize,
}

impl Pieces {
    /// Append the next piece to `buffer`; what is left to follow it, if any is.
    fn encode_next(mut self, buffer: &mut Vec<u8>) -> std::io::Result<Option<Self>> {
        let left = &self.bytes[self.sent..];
        let bytes = &left[..left.len().min(PART_BYTES)];
        let (call, last) = (self.call, bytes.len() == left.len());
        let sent = match last {
            true => Sent::<()>::Last { call, bytes },
            false => Sent::Piece { call, bytes },
        };
        encode_into(buffer, &sent)?;
        self.sent += bytes.len();
        Ok((!last).then_some(self))
    }
}

/// Write `value` as one frame, in one write.
pub async fn write_frame<W, T>(writer: &mut W, value: &T) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let whole = Sent::Whole(value);
    let mut frame = Zeroizing::new(Vec::with_capacity(4 + encoded_bytes(&whole)));
    encode_into(&mut frame, &whole)?;
    writer.write_all(&frame).await?;
    writer.flush().await
}

/// Where one end of a connection sends its frames, for its [`FrameWriter`] alone to
/// write, within what its peer holds unfinished. Sending never waits, so dropping a
/// sender can never cut a frame.
pub struct Outbox<F> {
    waiting: Weak<Mutex<Waiting<F>>>,
    wake: mpsc::Sender<()>,
}

/// A frame waiting for the writer, the bytes of its encoding, and what it drops once it
/// has written the frame.
struct Queued<F> {
    frame: F,
    length: usize,
    written: Option<oneshot::Sender<()>>,
}

impl<F: Frame> Queued<F> {
    fn of(frame: F) -> Self {
        let length = encoded_bytes(&frame);
        Self {
            frame,
            length,
            written: None,
        }
    }
}

impl<F> Clone for Outbox<F> {
    fn clone(&self) -> Self {
        Self {
            waiting: self.waiting.clone(),
            wake: self.wake.clone(),
        }
    }
}

impl<F: Frame> Outbox<F> {
    /// A connection end's outbox and the writer of what it sends.
    pub fn new() -> (Self, FrameWriter<F>) {
        Self::within(Unfinished::CONNECTION)
    }

    /// [`new`](Self::new), its peer holding at most `ceiling` of the frames it has begun.
    fn within(ceiling: Unfinished) -> (Self, FrameWriter<F>) {
        let waiting = Arc::new(Mutex::new(Waiting {
            acknowledgements: VecDeque::new(),
            streams: VecDeque::new(),
            ceiling,
        }));
        let (wake, woken) = mpsc::channel(1);
        let outbox = Self {
            waiting: Arc::downgrade(&waiting),
            wake,
        };
        (outbox, FrameWriter { waiting, woken })
    }

    /// Change what waits for the writer, and wake it. Once the writer has stopped,
    /// the connection is failing and nothing waits.
    fn queue<T>(&self, change: impl FnOnce(&mut Waiting<F>) -> T) -> Option<T> {
        let waiting = self.waiting.upgrade()?;
        let changed = change(&mut lock(&waiting));
        let _ = self.wake.try_send(());
        Some(changed)
    }

    /// Send `frame` after every frame sent before it on its stream. Once the writer
    /// has stopped, the frame is dropped.
    pub fn send(&self, frame: F) {
        let queued = Queued::of(frame);
        self.queue(|waiting| waiting.push(queued));
    }

    /// [`send`](Self::send) a frame of a stream's data; what this returns waits until
    /// the writer has written it, or it was taken back. What the stream produces
    /// meanwhile gathers into its next frame, rather than each piece of it taking a
    /// frame and a credit of its own.
    pub fn send_data(&self, frame: F) -> impl Future<Output = ()> + use<F> {
        let length = encoded_bytes(&frame);
        self.send_measured(frame, length)
    }

    fn send_measured(&self, frame: F, length: usize) -> impl Future<Output = ()> + use<F> {
        let (taken, written) = oneshot::channel::<()>();
        let queued = Queued {
            frame,
            length,
            written: Some(taken),
        };
        self.queue(|waiting| waiting.push(queued));
        async move {
            let _ = written.await;
        }
    }

    /// Send credit for a call's stream ahead of the frames waiting: returning
    /// credit never waits behind another call's data.
    pub fn acknowledge(&self, frame: F) {
        let queued = Queued::of(frame);
        self.queue(|waiting| waiting.acknowledgements.push_back(queued));
    }

    /// Take back the frames of `call`'s stream that still wait whole for the writer,
    /// its acknowledgements dropped with them. A frame the writer has begun is
    /// written to its end.
    pub fn withdraw(&self, call: CallId) -> Vec<F> {
        (self.queue(|waiting| waiting.withdraw(call))).unwrap_or_default()
    }
}

impl<S: Set> Outbox<WorkerFrame<S>> {
    /// The batch has already been measured, apart from the frame around it.
    pub(super) fn send_events<O: Carried<S>>(
        &self,
        id: CallId,
        (batch, bytes): (Vec<O::Event>, usize),
    ) -> impl Future<Output = ()> + use<S, O> {
        let frame = |batch| WorkerFrame::<S>::Events {
            id,
            events: O::into_events(batch),
        };
        // Every set wraps the events in a Vec. Beyond the empty array's header,
        // MessagePack stores a 16- or 32-bit count once it no longer fits in four bits.
        let count_bytes = match batch.len() {
            0..=15 => 0,
            16..=65_535 => 2,
            _ => 4,
        };
        let length = encoded_bytes(&frame(Vec::new())) + count_bytes + bytes;
        self.send_measured(frame(batch), length)
    }
}

/// The frames waiting to be written: acknowledgements, then the streams with any, in
/// the order they take turns. Each turn writes one frame of a stream, or one piece
/// of a frame it sends in pieces, so a large frame holds up no other stream's; one to
/// send in pieces waits its turns until those begun leave room for it within `ceiling`.
struct Waiting<F> {
    acknowledgements: VecDeque<Queued<F>>,
    streams: VecDeque<Stream<F>>,
    ceiling: Unfinished,
}

/// A stream's waiting frames: what is left of the one it is sending in pieces, then
/// those sent after it.
struct Stream<F> {
    call: Option<CallId>,
    pieces: Option<Pieces>,
    frames: VecDeque<Queued<F>>,
}

/// What the writer takes to write next: a frame, or the next piece of one.
enum Taken<F> {
    Frame(Queued<F>),
    Pieces(Pieces),
}

impl<F: Frame> Waiting<F> {
    /// `call`'s stream, which takes its turn last when nothing of it was waiting.
    fn stream(&mut self, call: Option<CallId>) -> &mut Stream<F> {
        let waiting = self.streams.iter().position(|stream| stream.call == call);
        let at = waiting.unwrap_or_else(|| {
            let (pieces, frames) = (None, VecDeque::new());
            self.streams.push_back(Stream {
                call,
                pieces,
                frames,
            });
            self.streams.len() - 1
        });
        &mut self.streams[at]
    }

    fn push(&mut self, queued: Queued<F>) {
        self.stream(queued.frame.call()).frames.push_back(queued);
    }

    /// The next to write: an acknowledgement, else what the next stream that may write
    /// writes in its turn, which passes on. A stream sending a frame in pieces goes on,
    /// one whose next frame is whole goes, and one whose next frame takes pieces waits
    /// until those begun leave room for it, or none is begun: some stream always may.
    /// A frame larger than a connection carries is so sent alone, and its reader ends
    /// the connection for it. What is left of a frame taken to send in pieces is
    /// [`kept`](Self::keep) before the next is taken.
    fn take(&mut self) -> Option<Taken<F>> {
        if let Some(acknowledgement) = self.acknowledgements.pop_front() {
            return Some(Taken::Frame(acknowledgement));
        }
        let begun = self
            .streams
            .iter()
            .filter_map(|stream| stream.pieces.as_ref());
        let (count, bytes) = begun.fold((0, 0), |(count, bytes), pieces| {
            (count + 1, bytes + pieces.bytes.len())
        });
        let ceiling = self.ceiling;
        let room = |length: usize| {
            count == 0 || (count < ceiling.messages && bytes + length <= ceiling.bytes)
        };
        let ready = self.streams.iter().position(|stream| {
            stream.pieces.is_some()
                || (stream.frames.front())
                    .is_some_and(|next| next.length <= PART_BYTES || room(next.length))
        })?;
        let mut stream = self.streams.remove(ready)?;
        let taken = match stream.pieces.take() {
            Some(pieces) => Taken::Pieces(pieces),
            None => Taken::Frame(stream.frames.pop_front()?),
        };
        if !stream.frames.is_empty() {
            self.streams.push_back(stream);
        }
        Some(taken)
    }

    /// Keep what is left of the frame a stream is sending in pieces, ahead of the
    /// frames sent after it.
    fn keep(&mut self, pieces: Pieces) {
        let stream = self.stream(Some(pieces.call));
        stream.pieces = Some(pieces);
    }

    fn withdraw(&mut self, call: CallId) -> Vec<F> {
        (self.acknowledgements).retain(|queued| queued.frame.call() != Some(call));
        let waiting = |stream: &Stream<F>| stream.call == Some(call);
        let Some(at) = self.streams.iter().position(waiting) else {
            return Vec::new();
        };
        let frames = std::mem::take(&mut self.streams[at].frames);
        if self.streams[at].pieces.is_none() {
            self.streams.remove(at);
        }
        frames.into_iter().map(|queued| queued.frame).collect()
    }
}

/// The one writer of a connection end's frames, and the owner of those waiting to
/// be written: they go with it when it stops.
pub struct FrameWriter<F> {
    waiting: Arc<Mutex<Waiting<F>>>,
    woken: mpsc::Receiver<()>,
}

impl<F: Frame> FrameWriter<F> {
    /// Write what the outbox sends to `output`, acknowledgements first, then each
    /// stream's frames in turn, gathering the frames already waiting into each write,
    /// until every outbox is dropped and its frames are written.
    async fn write(mut self, mut output: impl AsyncWrite + Unpin) -> std::io::Result<()> {
        // Never grown: it is written once it holds a write's bytes, and no frame takes
        // more than a read does.
        let mut buffer = Zeroizing::new(Vec::with_capacity(WRITE_BYTES + 4 + MAX_FRAME_BYTES));
        let mut written = Vec::new();
        loop {
            let taken = lock(&self.waiting).take();
            let idle = taken.is_none();
            let left = match taken {
                Some(Taken::Frame(mut queued)) => {
                    written.extend(queued.written.take());
                    encode_frame(&mut buffer, queued)?
                }
                Some(Taken::Pieces(pieces)) => pieces.encode_next(&mut buffer)?,
                None => None,
            };
            if let Some(pieces) = left {
                lock(&self.waiting).keep(pieces);
            }
            if idle && buffer.is_empty() {
                if self.woken.recv().await.is_none() {
                    return Ok(());
                }
            } else if idle || buffer.len() >= WRITE_BYTES {
                write(&mut output, &mut buffer).await?;
                written.clear();
            }
        }
    }
}

impl<F: Frame + Send + 'static> FrameWriter<F> {
    /// [`write`](Self::write) on a task of its own, so that encoding and writing frames
    /// never waits on the work of the connection end it writes for; dropping what this
    /// returns stops it.
    pub fn spawn(
        self,
        output: impl AsyncWrite + Unpin + Send + 'static,
    ) -> impl Future<Output = std::io::Result<()>> + Send {
        let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(self.write(output)));
        async move { task.await.map_err(std::io::Error::other)? }
    }
}

/// Write `buffer` whole, then zero and empty it.
async fn write(
    output: &mut (impl AsyncWrite + Unpin),
    buffer: &mut Vec<u8>,
) -> std::io::Result<()> {
    output.write_all(buffer).await?;
    output.flush().await?;
    buffer.as_mut_slice().zeroize();
    buffer.clear();
    Ok(())
}

/// How many bytes `value` takes in a frame.
pub(crate) fn encoded_bytes(value: &impl Serialize) -> usize {
    let mut counted = skyhook_base::limits::ByteCount {
        bytes: 0,
        limit: usize::MAX,
    };
    let _ = rmp_serde::encode::write(&mut counted, value);
    counted.bytes
}

/// The frames a stream carries, read in large reads, those sent in pieces put back
/// together.
pub struct FrameReader<R> {
    reader: R,
    buffer: Zeroizing<Vec<u8>>,
    /// The bytes read and not yet decoded; every other byte of the buffer is zero.
    start: usize,
    end: usize,
    parts: Parts,
}

/// Who issues the calls whose frames a reader receives.
pub enum Calls {
    /// Its peer: a piece may begin the frame of a call this end has not heard of.
    Peer,
    /// This end, by these: a piece of a call they never issued breaks the protocol.
    Own(CallIds),
}

/// The pieces so far of each call's frame sent in pieces, within what a reader may
/// hold: each in room of its own size, which is the room a writer's pieces take, or of
/// [`ROOM`] at least.
struct Parts {
    held: HashMap<CallId, Vec<Zeroizing<Vec<u8>>>>,
    /// The room every piece held takes.
    reserved: usize,
    calls: Calls,
    ceiling: Unfinished,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(reader: R, calls: Calls) -> Self {
        Self {
            reader,
            buffer: Zeroizing::new(vec![0; 4 + MAX_FRAME_BYTES]),
            start: 0,
            end: 0,
            parts: Parts {
                held: HashMap::new(),
                reserved: 0,
                calls,
                ceiling: Unfinished::CONNECTION,
            },
        }
    }

    /// The next frame, or none once the stream ends between frames; one that ends
    /// inside a frame, or between the pieces of one, fails. Dropping the future loses
    /// nothing: what it read stays for the next call.
    pub async fn next<F: Frame>(&mut self) -> std::io::Result<Option<F>> {
        loop {
            if let Some(frame) = self.decoded()? {
                return Ok(Some(frame));
            }
            if !self.fill().await? {
                return match self.start == self.end && self.parts.held.is_empty() {
                    true => Ok(None),
                    false => Err(std::io::ErrorKind::UnexpectedEof.into()),
                };
            }
        }
    }

    /// Read more of the stream into the buffer; false at its end.
    async fn fill(&mut self) -> std::io::Result<bool> {
        if self.end == self.buffer.len() {
            let kept = self.end - self.start;
            self.buffer.copy_within(self.start..self.end, 0);
            self.buffer[kept..self.end].zeroize();
            (self.end, self.start) = (kept, 0);
        }
        let read = self.reader.read(&mut self.buffer[self.end..]).await?;
        self.end += read;
        Ok(read > 0)
    }

    /// The next frame the bytes read hold, if they hold one whole or the last piece
    /// of one, the pieces before it gathered.
    fn decoded<F: Frame>(&mut self) -> std::io::Result<Option<F>> {
        loop {
            let read = &self.buffer[self.start..self.end];
            let Some(length) = read.first_chunk::<4>() else {
                return Ok(None);
            };
            let length = usize::try_from(u32::from_be_bytes(*length)).map_err(|_| too_large())?;
            if length > MAX_FRAME_BYTES {
                return Err(too_large());
            }
            let whole = 4 + length;
            if read.len() < whole {
                return Ok(None);
            }
            let sent = &mut self.buffer[self.start..self.start + whole];
            self.start += whole;
            let frame = match msgpack::decode(&sent[4..]) {
                Ok(Sent::Whole(frame)) => Ok(Some(frame)),
                Ok(Sent::Piece { call, bytes }) => self.parts.gather(call, bytes).map(|()| None),
                Ok(Sent::Last { call, bytes }) => self.parts.finish(call, bytes).map(Some),
                Err(error) => Err(invalid(error)),
            };
            sent.zeroize();
            if let Some(frame) = frame? {
                return Ok(Some(frame));
            }
        }
    }
}

impl Parts {
    /// Hold `bytes` of `call`'s frame: in the room its last piece has left, else in
    /// room of their own, never grown, the frame's earlier pieces kept where they are.
    fn gather(&mut self, call: CallId, bytes: &[u8]) -> std::io::Result<()> {
        self.issued(call)?;
        let begun = self.held.contains_key(&call);
        if !begun && self.held.len() == self.ceiling.messages {
            return Err(invalid(Violation::UnfinishedFrames));
        }
        let pieces = self.held.entry(call).or_default();
        if let Some(last) = pieces.last_mut()
            && last.capacity() - last.len() >= bytes.len()
        {
            last.extend_from_slice(bytes);
            return Ok(());
        }
        let left = self.ceiling.bytes - self.reserved;
        if bytes.len() > left {
            return Err(invalid(Violation::UnfinishedBytes));
        }
        let room = match ROOM <= left {
            true => bytes.len().max(ROOM),
            false => bytes.len(),
        };
        let mut piece = Zeroizing::new(Vec::new());
        piece.try_reserve_exact(room).map_err(|_| too_large())?;
        piece.extend_from_slice(bytes);
        self.reserved += piece.capacity();
        pieces.push(piece);
        Ok(())
    }

    /// `call`'s frame, its pieces put together in room taken once, each zeroed as it
    /// goes.
    fn finish<F: Frame>(&mut self, call: CallId, bytes: &[u8]) -> std::io::Result<F> {
        self.issued(call)?;
        if self.reserved + bytes.len() > self.ceiling.bytes {
            return Err(invalid(Violation::UnfinishedBytes));
        }
        let pieces = self.held.remove(&call).unwrap_or_default();
        self.reserved -= pieces.iter().map(|piece| piece.capacity()).sum::<usize>();
        let gathered = pieces.iter().map(|piece| piece.len()).sum::<usize>();
        let mut whole = Zeroizing::new(Vec::new());
        whole
            .try_reserve_exact(gathered + bytes.len())
            .map_err(|_| too_large())?;
        for piece in pieces {
            whole.extend_from_slice(&piece);
        }
        whole.extend_from_slice(bytes);
        msgpack::decode(&whole).map_err(invalid)
    }

    fn issued(&self, call: CallId) -> std::io::Result<()> {
        match &self.calls {
            Calls::Own(ids) if !ids.issued(call) => Err(invalid(Violation::UnissuedCall(call))),
            Calls::Own(_) | Calls::Peer => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op::{Read, ReadEnd, ReadEvent};
    use crate::protocol::tests::call_id;
    use crate::protocol::{Wire as _, WorkerFrame};
    use crate::tests::bounded;

    const LARGE: usize = PART_BYTES + 5;

    /// What a worker sends for read `id`: `bytes` of its file, or its end naming the
    /// file in `bytes` characters, or credit for its input.
    fn events(id: u64, bytes: usize) -> WorkerFrame {
        let events = Read::event_frame(vec![ReadEvent::Bytes(vec![7; bytes])]);
        let id = call_id(id);
        WorkerFrame::Events { id, events }
    }

    fn done(id: u64, bytes: usize) -> WorkerFrame {
        let shown = "x".repeat(bytes);
        let outcome = Read::outcome(Ok(ReadEnd::File { shown }));
        let id = call_id(id);
        WorkerFrame::Done { id, outcome }
    }

    fn acknowledgement(id: u64) -> WorkerFrame {
        let id = call_id(id);
        WorkerFrame::InputAck { id }
    }

    /// A frame's measured length must match its encoding exactly: it decides which
    /// frames can begin in pieces and how much room to take without growing.
    #[test]
    fn event_sizes_include_the_call_and_array_header() {
        let (outbox, writer) = Outbox::<WorkerFrame>::new();
        for (id, count, size) in [(1, 15, 1), (128, 16, 3), (u64::MAX, 1, LARGE)] {
            let batch: Vec<_> = (0..count)
                .map(|_| ReadEvent::Bytes(vec![7; size]))
                .collect();
            let bytes = batch.iter().map(encoded_bytes).sum();
            let _written = outbox.send_events::<Read>(call_id(id), (batch, bytes));
            let Some(Taken::Frame(queued)) = lock(&writer.waiting).take() else {
                panic!("event frame not queued");
            };
            assert_eq!(
                queued.length,
                rmp_serde::to_vec(&queued.frame).unwrap().len()
            );
        }
    }

    /// Frames arrive whole and in order however the stream splits them, several in
    /// one read or one across many, events and ends too large for one frame in
    /// pieces put back together, and an acknowledgement sent after them first, the
    /// reader's copy of each zeroed once it is decoded; a stream ending inside a frame
    /// fails rather than ending.
    #[tokio::test]
    async fn frames_arrive_whole_however_they_are_split() {
        let sent = || [events(1, 1), done(1, 1), events(2, LARGE), done(2, LARGE)];
        let (outbox, writer) = Outbox::new();
        sent().into_iter().for_each(|frame| outbox.send(frame));
        outbox.acknowledge(acknowledgement(3));
        drop(outbox);
        let mut stream = Vec::new();
        bounded(writer.write(&mut stream)).await.unwrap();
        let expected = [acknowledgement(3)].into_iter().chain(sent());
        let expected: Vec<_> = expected.map(|frame| format!("{frame:?}")).collect();
        for chunk in [3, stream.len()] {
            let (mut writer, reader) = tokio::io::duplex(chunk);
            let writing = stream.clone();
            let written = tokio::spawn(async move {
                for piece in writing.chunks(chunk) {
                    writer.write_all(piece).await.unwrap();
                }
            });
            let mut frames = FrameReader::new(reader, Calls::Peer);
            let mut received = Vec::new();
            while let Some(frame) = bounded(frames.next::<WorkerFrame>()).await.unwrap() {
                received.push(format!("{frame:?}"));
            }
            assert_eq!(received, expected);
            assert!(frames.buffer.iter().all(|byte| *byte == 0));
            bounded(written).await.unwrap();
        }
        let mut frames = FrameReader::new(&stream[..stream.len() - 1], Calls::Peer);
        let mut last = frames.next::<WorkerFrame>().await;
        while let Ok(Some(_)) = last {
            last = frames.next().await;
        }
        assert_eq!(last.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
    }

    /// A frame sent in parts holds up no other call's: the frames another call sends
    /// once its first piece is written go between its pieces, arriving before it does.
    /// Withdrawing its stream then takes back what waits behind it, and it arrives whole.
    #[tokio::test]
    async fn a_frame_in_parts_holds_up_no_other_call() {
        let large = || events(1, 16 * PART_BYTES);
        let small = || (1..=3).map(|bytes| events(2, bytes)).chain([done(2, 1)]);
        let (outbox, writer) = Outbox::new();
        // The writer waits on its output once it holds a piece or two.
        let (output, input) = tokio::io::duplex(2 * PART_BYTES);
        let writing = tokio::spawn(writer.write(output));
        bounded(outbox.send_data(large())).await;
        small().for_each(|frame| outbox.send(frame));
        outbox.send(done(1, 1));
        outbox.acknowledge(acknowledgement(1));
        assert_eq!(outbox.withdraw(call_id(1)).len(), 1);
        drop(outbox);
        let mut frames = FrameReader::new(input, Calls::Peer);
        let mut received = Vec::new();
        while let Some(frame) = bounded(frames.next::<WorkerFrame>()).await.unwrap() {
            received.push(frame);
        }
        let calls = received.iter().map(|frame| frame.call().unwrap());
        assert_eq!(calls.collect::<Vec<_>>(), [2, 2, 2, 2, 1].map(call_id));
        let mut whole = received.iter().zip(small().chain([large()]));
        assert!(whole.all(|(frame, sent)| format!("{frame:?}") == format!("{sent:?}")));
        bounded(writing).await.unwrap().unwrap();
    }

    /// Append `frame` to `stream`, in pieces when it is too large for one frame.
    fn encoded(stream: &mut Vec<u8>, frame: WorkerFrame) {
        let mut pieces = encode_frame(stream, Queued::of(frame)).unwrap();
        while let Some(left) = pieces {
            pieces = left.encode_next(stream).unwrap();
        }
    }

    /// Append to `stream` a piece of call `id`'s frame, more to follow.
    fn piece(stream: &mut Vec<u8>, id: u64, bytes: &[u8]) {
        let call = call_id(id);
        encode_into(stream, &Sent::<()>::Piece { call, bytes }).unwrap();
    }

    /// A reader of `stream` that holds at most `bytes` in `messages` unfinished frames.
    fn holding(stream: &[u8], calls: Calls, bytes: usize, messages: usize) -> FrameReader<&[u8]> {
        let mut frames = FrameReader::new(stream, calls);
        frames.parts.ceiling = Unfinished { bytes, messages };
        frames
    }

    async fn violation(frames: &mut FrameReader<&[u8]>) -> Violation {
        let error = bounded(frames.next::<WorkerFrame>()).await.unwrap_err();
        error.downcast::<Violation>().unwrap()
    }

    /// Read `frames` to the end of their stream, which comes between the pieces of a
    /// frame.
    async fn cut(frames: &mut FrameReader<&[u8]>) {
        let ended = bounded(frames.next::<WorkerFrame>()).await;
        assert_eq!(ended.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
    }

    /// A frame of as many bytes as a reader may hold unfinished arrives whole from many
    /// pieces; a piece past that hold, its own or beside another's, breaks the protocol.
    #[tokio::test]
    async fn unfinished_frames_hold_no_more_bytes_than_the_ceiling() {
        let large = |id| events(id, 4 * PART_BYTES);
        let size = encoded_bytes(&large(1));
        let mut stream = Vec::new();
        encoded(&mut stream, large(1));
        piece(&mut stream, 2, &[0]);
        encoded(&mut stream, large(3));
        let mut frames = holding(&stream, Calls::Peer, size, 2);
        let first = bounded(frames.next::<WorkerFrame>()).await.unwrap();
        assert_eq!(format!("{first:?}"), format!("{:?}", Some(large(1))));
        assert_eq!(violation(&mut frames).await, Violation::UnfinishedBytes);
    }

    /// A writer begins a frame in pieces only once those begun leave room for it whole,
    /// in number and in bytes, sending whole frames meanwhile, so that its reader,
    /// holding as much, takes every frame, one as large as it holds too.
    #[tokio::test]
    async fn a_writer_sends_no_frame_its_reader_must_refuse() {
        let large = |id| events(id, 4 * PART_BYTES);
        let size = encoded_bytes(&large(1));
        let alone = Unfinished {
            bytes: size,
            messages: 64,
        };
        let two = Unfinished {
            bytes: 3 * size,
            messages: 2,
        };
        for ceiling in [alone, two] {
            let (outbox, writer) = Outbox::within(ceiling);
            (1..=3).for_each(|id| outbox.send(large(id)));
            outbox.send(events(4, 1));
            drop(outbox);
            let mut stream = Vec::new();
            bounded(writer.write(&mut stream)).await.unwrap();
            let mut frames = holding(&stream, Calls::Peer, ceiling.bytes, ceiling.messages);
            let mut calls = Vec::new();
            while let Some(frame) = bounded(frames.next::<WorkerFrame>()).await.unwrap() {
                calls.push(frame.call().unwrap());
            }
            assert_eq!(calls, [4, 1, 2, 3].map(call_id));
        }
    }

    /// A reader holds as many unfinished frames as it may; one more breaks the protocol.
    #[tokio::test]
    async fn unfinished_frames_are_no_more_than_the_ceiling() {
        let mut stream = Vec::new();
        (1..=3).for_each(|id| piece(&mut stream, id, &[1; 16]));
        let mut frames = holding(&stream, Calls::Peer, 1024, 2);
        assert_eq!(violation(&mut frames).await, Violation::UnfinishedFrames);
    }

    /// Unfinished frames reserve no more room than the ceiling, which counts the room
    /// their pieces take: pieces of a few bytes share theirs, and one past the room left
    /// breaks the protocol though the bytes held would fit. A stream that ends with frames
    /// unfinished fails.
    #[tokio::test]
    async fn unfinished_frames_reserve_no_more_than_the_ceiling() {
        let mut stream = Vec::new();
        for id in [1, 1, 2] {
            piece(&mut stream, id, &[1; 16]);
        }
        let mut frames = holding(&stream, Calls::Peer, 2 * ROOM, 2);
        cut(&mut frames).await;
        assert!(frames.parts.held.values().all(|pieces| pieces.len() == 1));
        piece(&mut stream, 2, &[1; ROOM]);
        let mut frames = holding(&stream, Calls::Peer, 2 * ROOM, 2);
        assert_eq!(violation(&mut frames).await, Violation::UnfinishedBytes);
        let pieces = frames.parts.held.values().flatten();
        let reserved: usize = pieces.map(|piece| piece.capacity()).sum();
        assert!(reserved <= 2 * ROOM, "{reserved} bytes reserved");
    }

    /// The end that issues calls takes pieces of those it issued alone; the end whose
    /// peer issues them takes a piece of a call it has not heard of, which begins one.
    #[tokio::test]
    async fn pieces_belong_to_issued_calls() {
        let mut stream = Vec::new();
        piece(&mut stream, 1, &[1; 16]);
        piece(&mut stream, 2, &[1; 16]);
        let ids = CallIds::default();
        ids.next();
        let mut frames = FrameReader::new(&stream[..], Calls::Own(ids));
        assert_eq!(
            violation(&mut frames).await,
            Violation::UnissuedCall(call_id(2))
        );
        let mut frames = FrameReader::new(&stream[..], Calls::Peer);
        cut(&mut frames).await;
        assert_eq!(frames.parts.held.len(), 2);
    }
}
