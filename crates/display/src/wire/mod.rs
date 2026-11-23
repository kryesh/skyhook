//! The display interface on a connection: what each end sends the other, and how.
//!
//! A connection carries binary messages both ways, each a [frame](frames). A message
//! is one MessagePack value as the [codec](super::codec) encodes it; one larger than a
//! frame holds crosses as a sequence of pieces, between which frames of other messages
//! go, and is whole again before it is decoded. The client's first message is its
//! [`Versions`]; the server answers with the products whose sessions it serves, or with
//! its own versions and nothing more when they differ. After that a client sends
//! [requests](ClientMessage) and the server sends replies, updates and the ends of update
//! streams, and tells it when what its account holds changed. A reply carries the reply's
//! own encoding, decoded as the operation's reply where it was asked.
//!
//! This protocol shares nothing with the execution protocol but the MessagePack
//! library.
mod frames;

pub use frames::{Assembler, Message, Outbox, Posted, write};
pub use frames::{Oversized, Violation};

use super::codec;
use super::{Missed, Offered, Perform, Refusal, Update};
use crate::identity::{AgentId, HostName};
use bytes::Bytes;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// The display protocol's version. It changes, deliberately, with any change to what
/// crosses that an end of another version would read otherwise; ends of different
/// versions do not talk.
pub const VERSION: u32 = 1;

/// What an end speaks: the display protocol, and the number the sessions of the product
/// it reads carry, whose records cross in it. A client's first message is its own; a
/// server that speaks other ones answers with its own and nothing more. Their encoding
/// never changes, so ends of any two versions can tell each other theirs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Versions {
    pub display: u32,
    pub product: HostName,
    pub sessions: u32,
}

#[derive(Serialize, Deserialize)]
pub enum Greeting {
    /// The products whose sessions are served, each in the kind of place it is opened in:
    /// what a new session of one is offered is asked when it is needed, as a [`Draft`](super::Draft).
    Welcome { offered: Vec<Offered> },
    /// The server speaks these versions instead, and ends the connection.
    Mismatch(Versions),
}

/// A client's name for one of its calls, unique on its connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CallId(pub(crate) u64);

/// A client's name for one of its viewers, unique on its connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ViewerId(pub(crate) u64);

/// A client's name for one observation of a viewer's session, unique on its
/// connection: the stream of updates after its snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StreamId(pub u64);

/// What a client sends once the server has welcomed it. A call is answered by one
/// [`ServerMessage::Replied`] or [`ServerMessage::Refused`] naming it.
#[derive(Serialize, Deserialize)]
pub enum ClientMessage<'a> {
    /// A [`SessionsRequest`]'s encoding.
    Sessions {
        call: CallId,
        #[serde(borrow, with = "serde_bytes")]
        request: &'a [u8],
    },
    /// Open a session, as `viewer`, by an [`Opening`]'s encoding. The reply is its
    /// [`ViewerFacts`](super::ViewerFacts) and its [`Entry`](super::Entry).
    Open {
        call: CallId,
        viewer: ViewerId,
        #[serde(borrow, with = "serde_bytes")]
        opening: &'a [u8],
    },
    /// A [`ViewerRequest`]'s encoding, for `viewer`.
    Viewer {
        call: CallId,
        viewer: ViewerId,
        #[serde(borrow, with = "serde_bytes")]
        request: &'a [u8],
    },
    /// Observe `viewer`'s session. The reply is its snapshot; its updates follow on
    /// `stream`, which may carry some before the reply arrives.
    Observe {
        call: CallId,
        viewer: ViewerId,
        stream: StreamId,
    },
    /// Present `agent`'s responses on `stream`.
    Watch {
        stream: StreamId,
        agent: Option<AgentId>,
    },
    /// Send no more of `stream`.
    Unobserve { stream: StreamId },
    /// `viewer` is gone.
    Leave { viewer: ViewerId },
    /// The caller gave up on `call`: its reply is no longer awaited.
    Cancel { call: CallId },
}

#[derive(Serialize, Deserialize)]
pub enum ServerMessage<'a> {
    /// The reply to `call`: its own encoding.
    Replied {
        call: CallId,
        #[serde(borrow, with = "serde_bytes")]
        reply: &'a [u8],
    },
    Refused {
        call: CallId,
        refusal: Refusal,
    },
    Update {
        stream: StreamId,
        update: Update,
    },
    Ended {
        stream: StreamId,
        missed: Missed,
    },
    /// Why the server ends the connection, its last message: every call unanswered and
    /// every later one is refused with it.
    Departed(Refusal),
    /// Something of what the connection's account holds changed: what is shown of it is
    /// asked again. It says nothing of what changed, and may be told again for what one
    /// answer shows; a connection that falls behind is told everything changed.
    Changed(Changed),
}

/// What a [`ServerMessage::Changed`] says changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Changed {
    /// What [`List`](super::List) answers.
    Sessions,
    /// What [`Machines`](super::Machines) answers.
    Machines,
    /// What a [`Draft`](super::Draft) answers, and what the account's configuration reads.
    Configuration,
}

impl Changed {
    pub const EVERY: [Self; 3] = [Self::Sessions, Self::Machines, Self::Configuration];
}

/// The request enum naming every operation of one side, from which a client's encoding
/// and a server's dispatch both follow: an operation is called on either side only once
/// it is listed here.
macro_rules! operations {
    ($(#[$doc:meta])* $Request:ident: $($Op:ident),+ $(,)?) => {
        $(#[$doc])*
        #[derive(Serialize, Deserialize)]
        pub enum $Request {
            $($Op(super::$Op)),+
        }

        $(impl From<super::$Op> for $Request {
            fn from(op: super::$Op) -> Self {
                Self::$Op(op)
            }
        })+

        impl $Request {
            pub async fn perform<On>(self, on: &On) -> Result<Vec<u8>, Refusal>
            where
                $(super::$Op: Perform<On>,)+
            {
                match self {
                    $(Self::$Op(op) => encoded(&op.perform(on).await?),)+
                }
            }
        }
    };
}

operations!(
    SessionsRequest: List, Machines, Draft, Stats, StatsList, Survey, Inspect,
    Account
);

operations!(
    ViewerRequest: Begin, Outline, Load, Title, Output, Outcome, Grants,
    Paged, Note, SetTitle, Rename, CancelJob, Interrupt, StartScript, Prompt,
    Continue, Activate, Enqueue, Withdraw, Answer, Shutdown, SetApprovals
);

fn encoded(value: &impl Serialize) -> Result<Vec<u8>, Refusal> {
    Ok(codec::encode(value)?)
}

/// The most bytes of a message decoded on the async workers: a larger one, which an
/// image makes, is decoded on the blocking pool, as an image is fully decoded with it.
const INLINE_DECODE: usize = 64 * 1024;

pub async fn decoded<T>(message: Bytes) -> Result<T, Refusal>
where
    T: DeserializeOwned + Send + 'static,
{
    if message.len() <= INLINE_DECODE {
        return Ok(codec::decode(&message)?);
    }
    let decoding = skyhook_base::blocking(move || codec::decode(&message));
    Ok(decoding.await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `value` is as a message on the wire, in hex.
    fn wire(value: &impl Serialize) -> String {
        let Message(bytes) = Message::of(value).unwrap();
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// The versions a client opens with, and the answer of a server that speaks others,
    /// cross as they always have: ends of any two versions read them.
    #[test]
    fn the_versions_and_a_mismatch_never_change() {
        let pinned = [
            (
                wire(&Versions {
                    display: 1,
                    product: "skyhook".parse().unwrap(),
                    sessions: 33,
                }),
                "0083a7646973706c617901a770726f64756374a7736b79686f6f6ba873657373696f6e7321",
            ),
            (
                wire(&Greeting::Mismatch(Versions {
                    display: 2,
                    product: "skyhook".parse().unwrap(),
                    sessions: 34,
                })),
                "0081a84d69736d6174636883a7646973706c617902a770726f64756374a7736b79686f6f6b
                 a873657373696f6e7322",
            ),
        ];
        for (index, (bytes, pinned)) in pinned.into_iter().enumerate() {
            let pinned: String = pinned.split_whitespace().collect();
            assert_eq!(
                bytes, pinned,
                "message {index} crosses as other bytes, which no other version reads"
            );
        }
    }
}
