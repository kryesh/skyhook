//! Frames: what one binary message of a connection carries. Its first byte says which:
//!
//! - `0`, then a message whole;
//! - `1`, then a big-endian `u32` naming a message, then the next piece of its bytes;
//! - `2`, the same for its last piece;
//! - `3`, then a `u32` naming a message whose pieces stop, and which is never whole.
//!
//! A message takes pieces only when it is larger than one frame holds. An end sends the
//! frames of its waiting messages in turn, one each, so no message waits behind more
//! than one piece of another however large that is, except one that must arrive after
//! it: an update after the update before it in its stream, and the connection's last
//! message after every frame of everything sent before it.
//!
//! An end holds at most a ceiling, [`Unfinished::CONNECTION`] on every connection, of
//! messages whose pieces have begun and not ended; a peer that sends more breaks the
//! protocol. A message's size is the bytes of its encoding, at both ends: a sender
//! refuses one larger than the ceiling, and begins a message in pieces only once those
//! it has begun leave room for it whole, in bytes and in number.
use super::super::codec::{self, CodecError};
use bytes::{BufMut, Bytes, BytesMut};
use futures_util::{Sink, SinkExt};
use serde::Serialize;
use skyhook_base::limits::{MESSAGE_BYTES, Unfinished};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use tokio::sync::{Notify, OwnedSemaphorePermit};

const WHOLE: u8 = 0;
const PIECE: u8 = 1;
const LAST: u8 = 2;
const ABANDONED: u8 = 3;

/// The most bytes of a message one frame carries, beside its framing: every frame fits
/// one message of a link.
const PIECE_BYTES: usize = MESSAGE_BYTES - FRAMING;

/// A frame no end of this protocol sends: the connection ends.
#[derive(Debug, thiserror::Error)]
#[error("the peer broke the display protocol: {0}")]
pub struct Violation(pub String);

impl From<CodecError> for Violation {
    fn from(error: CodecError) -> Self {
        Self(error.to_string())
    }
}

/// A message larger than a connection carries, which its peer would have to end the
/// connection for: it is never sent.
#[derive(Debug, thiserror::Error)]
#[error("the message is larger than the {} MiB a connection carries", .ceiling >> 20)]
pub struct Oversized {
    pub ceiling: usize,
}

/// A message to send: its encoding, behind the byte that frames it whole.
pub struct Message(pub(crate) Vec<u8>);

impl Message {
    pub fn of(value: &impl Serialize) -> Result<Self, CodecError> {
        let mut bytes = vec![WHOLE];
        codec::write(&mut bytes, value)?;
        Ok(Self(bytes))
    }

    fn size(&self) -> usize {
        self.0.len() - 1
    }

    /// The message as one frame, as a short one is sent before the connection is set.
    pub fn whole(self) -> Bytes {
        Bytes::from(self.0)
    }
}

/// What one end of a connection has to send, for its writer to frame and send in turn,
/// within what its peer holds unfinished. Clones are the same queue.
#[derive(Clone)]
pub struct Outbox(Arc<Queue>);

struct Queue {
    waiting: Mutex<Waiting>,
    ready: Notify,
    ceiling: Unfinished,
}

#[derive(Default)]
struct Waiting {
    /// The writer takes a frame of each lane's first message in turn.
    lanes: VecDeque<Lane>,
    next: u32,
    end: End,
}

#[derive(Default)]
enum End {
    #[default]
    Open,
    /// Nothing more is posted: `last` goes once every lane is empty, alone, and the
    /// outbox is done once it has.
    Ending { last: Option<Message> },
}

/// Messages sent one after another, each whole before the next begins.
struct Lane {
    kept: Option<u64>,
    messages: VecDeque<Outgoing>,
}

struct Outgoing {
    id: u32,
    sending: Sending,
}

enum Sending {
    Message {
        bytes: Vec<u8>,
        sent: usize,
        /// What its sender holds until it is sent.
        _held: Option<OwnedSemaphorePermit>,
    },
    /// Its pieces stop, and its receiver is told so: until then it holds the `size`
    /// of the message whose pieces began.
    Abandoned { size: usize },
}

impl Sending {
    /// The size of the message, once its pieces have begun and until they end.
    fn begun(&self) -> Option<usize> {
        match self {
            Self::Message { sent: 0, .. } => None,
            Self::Message { bytes, .. } => Some(bytes.len() - 1),
            Self::Abandoned { size } => Some(*size),
        }
    }
}

pub struct Posted(u32);

impl Outbox {
    /// An outbox whose peer holds at most `ceiling` of the messages it has begun.
    pub fn within(ceiling: Unfinished) -> Self {
        Self(Arc::new(Queue {
            waiting: Mutex::default(),
            ready: Notify::new(),
            ceiling,
        }))
    }

    /// Send `message`, holding `held` until it is sent, unless it is larger than the
    /// connection carries; once the outbox has ended, it is never sent. Messages posted
    /// in one `lane` arrive in the order they were posted; any other goes beside them,
    /// its frames taking turns with theirs.
    pub fn post(
        &self,
        message: Message,
        lane: Option<u64>,
        held: Option<OwnedSemaphorePermit>,
    ) -> Result<Posted, Oversized> {
        self.fits(&message)?;
        let mut waiting = self.0.waiting.lock().unwrap();
        let id = match waiting.end {
            End::Open => waiting.push(message, lane, held),
            End::Ending { .. } => waiting.id(),
        };
        drop(waiting);
        self.0.ready.notify_one();
        Ok(Posted(id))
    }

    /// End the connection: `last`, unless it is larger than the connection carries, is
    /// sent after every frame of everything posted before, nothing is sent after it, and
    /// the writer then closes its sink. Only the first end counts.
    pub fn end(&self, last: Option<Message>) -> Result<(), Oversized> {
        let fits = last.as_ref().map_or(Ok(()), |last| self.fits(last));
        let last = last.filter(|_| fits.is_ok());
        let mut waiting = self.0.waiting.lock().unwrap();
        if let End::Open = waiting.end {
            waiting.end = End::Ending { last };
        }
        drop(waiting);
        self.0.ready.notify_one();
        fits
    }

    fn fits(&self, message: &Message) -> Result<(), Oversized> {
        let ceiling = self.0.ceiling.bytes;
        match message.size() > ceiling {
            true => Err(Oversized { ceiling }),
            false => Ok(()),
        }
    }

    /// Send what is left of `posted` no more. Whether all of it was sent already.
    pub fn withdraw(&self, Posted(id): Posted) -> bool {
        let mut waiting = self.0.waiting.lock().unwrap();
        let mut lanes = waiting.lanes.iter_mut().enumerate();
        let found = lanes.find_map(|(lane, kept)| {
            let message = kept
                .messages
                .iter()
                .position(|outgoing| outgoing.id == id)?;
            Some((lane, message))
        });
        let Some((lane, message)) = found else {
            return true;
        };
        let messages = &mut waiting.lanes[lane].messages;
        let sending = &mut messages[message].sending;
        match sending.begun() {
            None => drop(messages.remove(message)),
            Some(size) => *sending = Sending::Abandoned { size },
        }
        if messages.is_empty() {
            waiting.lanes.remove(lane);
        }
        false
    }

    /// The next frame, none once the outbox has ended and everything is sent.
    async fn next(&self) -> Option<Bytes> {
        loop {
            let ready = self.0.ready.notified();
            if let Poll::Ready(frame) = self.take() {
                return frame;
            }
            ready.await;
        }
    }

    /// The next frame of the first lane that may send one: a message whose pieces have
    /// begun goes on, one that fits a frame goes whole, and one that needs pieces waits
    /// until those begun leave room for it. Some lane always may, as a message begun
    /// always goes on and one alone always fits. With every lane empty, an ended
    /// outbox's last message goes, and then it is done.
    fn take(&self) -> Poll<Option<Bytes>> {
        let Queue {
            waiting, ceiling, ..
        } = &*self.0;
        let mut waiting = waiting.lock().unwrap();
        if waiting.lanes.is_empty() {
            let End::Ending { last } = &mut waiting.end else {
                return Poll::Pending;
            };
            let Some(last) = last.take() else {
                return Poll::Ready(None);
            };
            waiting.push(last, None, None);
        }
        let begun = waiting.lanes.iter().filter_map(|lane| lane.first().begun());
        let (count, bytes) = begun.fold((0, 0), |(count, bytes), size| (count + 1, bytes + size));
        let room = |size: usize| count < ceiling.messages && bytes + size <= ceiling.bytes;
        let ready = waiting.lanes.iter().position(|lane| match lane.first() {
            Sending::Message { bytes, sent: 0, .. } => {
                let size = bytes.len() - 1;
                size <= PIECE_BYTES || room(size)
            }
            Sending::Message { .. } | Sending::Abandoned { .. } => true,
        });
        let Some(ready) = ready else {
            return Poll::Pending;
        };
        let mut lane = waiting.lanes.remove(ready).expect("a lane that may send");
        let frame = lane.take();
        if !lane.messages.is_empty() {
            waiting.lanes.push_back(lane);
        }
        Poll::Ready(Some(frame))
    }
}

impl Waiting {
    fn id(&mut self) -> u32 {
        let id = self.next;
        self.next = id.wrapping_add(1);
        id
    }

    fn push(
        &mut self,
        message: Message,
        lane: Option<u64>,
        held: Option<OwnedSemaphorePermit>,
    ) -> u32 {
        let id = self.id();
        let sending = Sending::Message {
            bytes: message.0,
            sent: 0,
            _held: held,
        };
        let outgoing = Outgoing { id, sending };
        let kept = lane.and_then(|lane| {
            let mut lanes = self.lanes.iter_mut();
            lanes.find(|kept| kept.kept == Some(lane))
        });
        match kept {
            Some(kept) => kept.messages.push_back(outgoing),
            None => self.lanes.push_back(Lane {
                kept: lane,
                messages: VecDeque::from([outgoing]),
            }),
        }
        id
    }
}

impl Lane {
    fn first(&self) -> &Sending {
        &self.messages.front().expect("a lane waits").sending
    }

    fn take(&mut self) -> Bytes {
        let Outgoing { id, mut sending } = self.messages.pop_front().expect("a lane waits");
        let Sending::Message { bytes, sent, .. } = &mut sending else {
            return framed(ABANDONED, id, &[]);
        };
        let left = &bytes[1 + *sent..];
        if *sent == 0 && left.len() <= PIECE_BYTES {
            return Bytes::from(std::mem::take(bytes));
        }
        let piece = &left[..left.len().min(PIECE_BYTES)];
        let last = piece.len() == left.len();
        let frame = framed(if last { LAST } else { PIECE }, id, piece);
        *sent += piece.len();
        if !last {
            self.messages.push_front(Outgoing { id, sending });
        }
        frame
    }
}

/// The bytes a frame of a piece spends on its framing: its tag and its message's id.
const FRAMING: usize = 5;

fn framed(tag: u8, id: u32, bytes: &[u8]) -> Bytes {
    let mut frame = BytesMut::with_capacity(FRAMING + bytes.len());
    frame.put_u8(tag);
    frame.put_u32(id);
    frame.put_slice(bytes);
    frame.freeze()
}

/// Send what `outbox` is given to `sink`, framed, until the sink takes no more, or until
/// the outbox has ended and everything is sent: then the sink is closed.
pub async fn write<O>(outbox: &Outbox, sink: &mut O)
where
    O: Sink<Bytes> + Unpin,
{
    while let Some(frame) = outbox.next().await {
        if sink.send(frame).await.is_err() {
            return;
        }
    }
    let _ = sink.close().await;
}

pub struct Assembler {
    /// The bytes so far of each message begun, in room that doubles as it fills, as far
    /// as the ceiling leaves it.
    partial: HashMap<u32, Vec<u8>>,
    /// The room every message begun takes.
    reserved: usize,
    ceiling: Unfinished,
}

impl Assembler {
    /// An end that holds at most `ceiling` of the messages its peer has begun.
    pub fn within(ceiling: Unfinished) -> Self {
        Self {
            partial: HashMap::new(),
            reserved: 0,
            ceiling,
        }
    }

    /// Take in `frame`: the message it makes whole, if it makes one.
    pub fn take(&mut self, mut frame: Bytes) -> Result<Option<Bytes>, Violation> {
        let Some(&tag) = frame.first() else {
            return Err(Violation("an empty frame".to_owned()));
        };
        if tag == WHOLE {
            return Ok(Some(frame.split_off(1)));
        }
        let Some(id) = frame.get(1..5) else {
            return Err(Violation("a frame too short for its framing".to_owned()));
        };
        let id = u32::from_be_bytes(id.try_into().expect("four bytes"));
        let bytes = &frame[5..];
        match tag {
            PIECE => self.gather(id, bytes)?,
            LAST => {
                self.gather(id, bytes)?;
                return Ok(self.withdraw(id).map(Bytes::from));
            }
            ABANDONED => drop(self.withdraw(id)),
            tag => return Err(Violation(format!("a frame of unknown kind {tag}"))),
        }
        Ok(None)
    }

    /// Hold `bytes` of message `id`. Room grows by doubling as far as the ceiling leaves
    /// it, every message's spare room given back first where a piece needs it, so what
    /// the ceiling allows is never refused.
    fn gather(&mut self, id: u32, bytes: &[u8]) -> Result<(), Violation> {
        let begun = self.partial.contains_key(&id);
        if !begun && self.partial.len() == self.ceiling.messages {
            return Err(Violation("too many unfinished messages".to_owned()));
        }
        let (len, room) =
            (self.partial.get(&id)).map_or((0, 0), |held| (held.len(), held.capacity()));
        let held = len + bytes.len();
        if held > room + self.ceiling.bytes - self.reserved {
            for partial in self.partial.values_mut() {
                let spare = partial.capacity();
                partial.shrink_to_fit();
                self.reserved -= spare - partial.capacity();
            }
            if held > len + self.ceiling.bytes - self.reserved {
                return Err(Violation(
                    "too many bytes in unfinished messages".to_owned(),
                ));
            }
        }
        let partial = self.partial.entry(id).or_default();
        let room = partial.capacity();
        if held > room {
            let grown = held
                .max(2 * room)
                .min(room + self.ceiling.bytes - self.reserved);
            partial.reserve_exact(grown - partial.len());
            self.reserved += partial.capacity() - room;
        }
        partial.extend_from_slice(bytes);
        Ok(())
    }

    /// Message `id`'s bytes, held no more.
    fn withdraw(&mut self, id: u32) -> Option<Vec<u8>> {
        let partial = self.partial.remove(&id)?;
        self.reserved -= partial.capacity();
        Some(partial)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Messages of one lane arrive in the order they were posted, a short one behind
    /// a long one too, while one of no lane goes between the long one's pieces; a
    /// message withdrawn part way is never whole.
    #[test]
    fn a_lane_keeps_its_order_others_go_beside_it() {
        let outbox = Outbox::within(Unfinished::CONNECTION);
        let post = |text: &str, lane| {
            let message = Message::of(&text).unwrap();
            outbox.post(message, lane, None).unwrap()
        };
        let long = "x".repeat(3 * PIECE_BYTES);
        let long = long.as_str();
        post(long, Some(1));
        post("after it", Some(1));
        let withdrawn = post(long, None);
        post("beside", None);
        let mut assembler = Assembler::within(Unfinished::CONNECTION);
        let mut arrived = Vec::new();
        let mut take = || {
            let Poll::Ready(Some(frame)) = outbox.take() else {
                return None;
            };
            assert!(frame.len() <= MESSAGE_BYTES);
            Some(assembler.take(frame).unwrap())
        };
        take().unwrap();
        take().unwrap();
        assert!(!outbox.withdraw(withdrawn));
        while let Some(whole) = take() {
            arrived.extend(whole.map(|whole| codec::decode::<String>(&whole).unwrap()));
        }
        assert_eq!(arrived, ["beside", long, "after it"]);
        assert!(assembler.partial.is_empty());
    }

    /// An outbox's last message arrives after every frame of everything posted before it,
    /// a message part way through its pieces among them, and nothing arrives after it: one
    /// posted once the outbox ended is never sent, and an end after the first changes
    /// nothing, before its last message is taken or after.
    #[test]
    fn the_last_message_follows_everything_posted_before_it() {
        let outbox = Outbox::within(Unfinished::CONNECTION);
        let post = |text: &str| outbox.post(Message::of(&text).unwrap(), None, None);
        let long = "x".repeat(3 * PIECE_BYTES);
        post(&long).unwrap();
        post("beside").unwrap();
        let mut assembler = Assembler::within(Unfinished::CONNECTION);
        let Poll::Ready(Some(piece)) = outbox.take() else {
            panic!("the long message's first piece");
        };
        assert!(assembler.take(piece).unwrap().is_none());
        outbox.end(Some(Message::of(&"last").unwrap())).unwrap();
        outbox.end(None).unwrap();
        post("after the end").unwrap();
        let mut arrived = Vec::new();
        let mut drain = |arrived: &mut Vec<String>| {
            while let Poll::Ready(Some(frame)) = outbox.take() {
                let whole = assembler.take(frame).unwrap();
                arrived.extend(whole.map(|whole| codec::decode::<String>(&whole).unwrap()));
            }
        };
        drain(&mut arrived);
        outbox.end(Some(Message::of(&"another").unwrap())).unwrap();
        drain(&mut arrived);
        let lengths: Vec<_> = arrived.iter().map(String::len).collect();
        assert!(arrived == ["beside", &long, "last"], "lengths {lengths:?}");
        assert!(matches!(outbox.take(), Poll::Ready(None)));
    }

    /// A message of as many bytes as a connection carries is sent, and whole again from
    /// many pieces, and one a byte larger is refused where it is posted; at the receiver,
    /// a piece past that hold, its own or beside another's, breaks the protocol.
    #[test]
    fn unfinished_messages_hold_no_more_bytes_than_the_ceiling() {
        let text = "x".repeat(2 * PIECE_BYTES);
        let message = Message::of(&text).unwrap();
        let ceiling = Unfinished {
            bytes: message.size(),
            messages: 2,
        };
        let outbox = Outbox::within(ceiling);
        outbox.post(message, None, None).unwrap();
        let larger = Message::of(&"x".repeat(2 * PIECE_BYTES + 1)).unwrap();
        assert!(outbox.post(larger, None, None).is_err());
        let mut assembler = Assembler::within(ceiling);
        let mut whole = None;
        while let Poll::Ready(Some(frame)) = outbox.take() {
            whole = assembler.take(frame).unwrap();
        }
        assert_eq!(codec::decode::<String>(&whole.unwrap()).unwrap(), text);
        let held = vec![0; ceiling.bytes];
        assert!(assembler.take(framed(PIECE, 1, &held)).is_ok());
        assert!(assembler.take(framed(PIECE, 2, &[0])).is_err());
    }

    /// A message begins in pieces only once those begun leave room for it whole, in
    /// number and in bytes, so its receiver is never made to hold more; one that fits a
    /// frame goes meanwhile.
    #[test]
    fn a_message_begins_in_pieces_once_there_is_room_for_it() {
        let text = "x".repeat(2 * PIECE_BYTES);
        let size = Message::of(&text).unwrap().size();
        let few = Unfinished {
            bytes: 3 * size,
            messages: 2,
        };
        let small = Unfinished {
            bytes: size * 3 / 2,
            messages: 64,
        };
        for ceiling in [few, small] {
            let outbox = Outbox::within(ceiling);
            let post = |text: &str| outbox.post(Message::of(&text).unwrap(), None, None);
            for _ in 0..3 {
                post(&text).unwrap();
            }
            post("short").unwrap();
            let mut assembler = Assembler::within(ceiling);
            let mut arrived = Vec::new();
            while let Poll::Ready(Some(frame)) = outbox.take() {
                let whole = assembler.take(frame).unwrap();
                arrived.extend(whole.map(|whole| codec::decode::<String>(&whole).unwrap()));
            }
            assert_eq!(arrived, ["short", &text, &text, &text]);
        }
    }

    /// An end holds as many unfinished messages as it may, an abandoned one making room;
    /// one more breaks the protocol.
    #[test]
    fn unfinished_messages_are_no_more_than_the_ceiling() {
        let mut assembler = Assembler::within(Unfinished {
            bytes: 1024,
            messages: 2,
        });
        let mut take = |tag, id| assembler.take(framed(tag, id, &[1]));
        assert!(take(PIECE, 1).unwrap().is_none());
        assert!(take(PIECE, 2).unwrap().is_none());
        assert!(take(ABANDONED, 1).unwrap().is_none());
        assert!(take(PIECE, 3).unwrap().is_none());
        assert!(take(PIECE, 4).is_err());
    }

    /// Unfinished messages whose pieces arrive between each other's are kept as long as
    /// the bytes they hold fit the ceiling, and what is reserved for them never passes it.
    #[test]
    fn unfinished_messages_reserve_no_more_than_the_ceiling() {
        let ceiling = 96 * 1024;
        let mut assembler = Assembler::within(Unfinished {
            bytes: ceiling,
            messages: 2,
        });
        for id in (0..3).flat_map(|_| [1, 2]) {
            let taken = assembler.take(framed(PIECE, id, &[1; 16 * 1024]));
            assert!(taken.unwrap().is_none());
            let reserved: usize = assembler.partial.values().map(Vec::capacity).sum();
            assert!(reserved <= ceiling, "{reserved} bytes reserved");
        }
        assert!(assembler.take(framed(PIECE, 1, &[1])).is_err());
    }

    /// What the writer admits, every message posted within the ceiling, is put together
    /// by the reader. In 256ths of the ceiling, here an eighth of a connection's: a
    /// message of 129, and one of 1 posted once the first has sent more than 128; three
    /// of 70 posted at once; and two of 100.
    #[test]
    fn honest_traffic_within_the_ceiling_is_kept() {
        let ceiling = Unfinished {
            bytes: Unfinished::CONNECTION.bytes / 8,
            ..Unfinished::CONNECTION
        };
        let part = ceiling.bytes / 256;
        // Each message: its size in parts, and how many frames the outbox has sent when
        // it is posted.
        let shapes: [&[(usize, usize)]; 3] = [
            &[(129, 0), (1, 128 * part / PIECE_BYTES + 1)],
            &[(70, 0), (70, 0), (70, 0)],
            &[(100, 0), (100, 0)],
        ];
        for messages in shapes {
            let outbox = Outbox::within(ceiling);
            let mut assembler = Assembler::within(ceiling);
            let (mut sent, mut whole) = (0, 0);
            let mut waiting = messages.to_vec();
            loop {
                waiting.retain(|&(size, at)| {
                    let post = at <= sent;
                    if post {
                        let mut bytes = vec![WHOLE; 1 + size * part];
                        bytes[1..].fill(7);
                        outbox.post(Message(bytes), None, None).unwrap();
                    }
                    !post
                });
                let Poll::Ready(Some(frame)) = outbox.take() else {
                    break;
                };
                sent += 1;
                if frame[0] != WHOLE {
                    whole += usize::from(assembler.take(frame).unwrap().is_some());
                }
            }
            assert_eq!(whole, messages.len());
        }
    }
}
