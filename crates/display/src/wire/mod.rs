//! The display interface on a connection: what each end sends the other, and how.
//!
//! A connection carries binary messages both ways, each a [frame](frames). A message
//! is one MessagePack value as the [codec](super::codec) encodes it; one larger than a
//! frame holds crosses as a sequence of pieces, between which frames of other messages
//! go, and is whole again before it is decoded. The client's first message says what it
//! speaks, a browser's [`BrowserHello`] or a terminal's [`TerminalHello`]; the server answers
//! with the products whose sessions it serves and what it tells a client of that kind, or
//! with what it speaks itself and nothing more when they differ. After that a client sends
//! [requests](ClientMessage) and the server sends replies, the updates and pushes of its
//! streams and their ends. A reply
//! carries the reply's own encoding, decoded as the operation's reply where it was asked,
//! and a push its own, decoded as its subscription's.
//!
//! This protocol shares nothing with the execution protocol but the MessagePack
//! library.
mod frames;

pub use frames::{Assembler, Message, Outbox, Posted, write};
pub use frames::{Oversized, Violation};

use super::codec;
use super::{
    Draft, DraftPlace, ListQuery, MachineId, Missed, Offered, PageRows, Perform, Place, Refusal,
    Update,
};
use crate::config::row::Named;
use crate::config::skill::TheirSkills;
use crate::identity::{AgentId, HostName};
use crate::product::page::Disclosed;
use bytes::Bytes;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_with::{DeserializeFromStr, SerializeDisplay};
use skyhook_base::hex::Digest;
use skyhook_base::path::TargetPath;
use skyhook_base::workspace;
use std::fmt;

/// The display protocol's version. It changes with anything that crosses, session
/// records included, that an end of another version would read differently.
pub const VERSION: u32 = 4;

/// A terminal sends its display version and product first. A server of another
/// version answers with its own for that product and ends the connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalHello {
    pub display: u32,
    pub product: HostName,
}

impl TerminalHello {
    pub fn new(product: HostName) -> Self {
        Self {
            display: VERSION,
            product,
        }
    }
}

impl fmt::Display for TerminalHello {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "display version {} for {}", self.display, self.product)
    }
}

/// What a server tells a terminal it welcomes beside the sessions it serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalTold {
    pub roots: Roots,
}

/// Where the sessions a terminal opens are rooted, in the terminal's own directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Roots {
    /// In the terminal's own process: a session stops with the terminal that launched it.
    Own,
    /// On this machine, whose daemon serves them: a session runs on after the terminal
    /// that opened it leaves.
    Machine(MachineId),
}

impl Roots {
    /// Where a draft of a new session the terminal opens in `workspace`, its directory, is.
    pub fn draft(self, workspace: &str) -> DraftPlace {
        DraftPlace::from(&self.place(workspace))
    }

    /// Where a new session the terminal opens in `workspace`, its directory, is rooted.
    pub fn place(self, workspace: &str) -> Place {
        match self {
            Self::Own => Place::Own,
            Self::Machine(machine) => Place::Machine {
                machine,
                workspace: TargetPath::new(workspace),
            },
        }
    }
}

/// What a signed-in front end, such as a browser, speaks: the display protocol, since
/// everything it reads is a display type that version covers. Its first message is its
/// own; a server of another display protocol answers with its own and nothing more. A
/// test pins its encoding, so that ends of two versions read each other's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserHello {
    pub display: u32,
}

impl BrowserHello {
    pub const SPOKEN: Self = Self { display: VERSION };
}

impl fmt::Display for BrowserHello {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "display version {}", self.display)
    }
}

/// What a server tells a signed-in front end it welcomes: the build of the page it serves,
/// which a page of another build loads in place of itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServedPage {
    pub build: Build,
}

/// One build of the page a server serves: a digest of the files it is made of.
/// It reads and crosses as its 16 lowercase hex digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SerializeDisplay, DeserializeFromStr)]
pub struct Build(Digest<8>);

impl Build {
    pub const fn from_bytes(bytes: [u8; 8]) -> Self {
        Self(Digest::from_bytes(bytes))
    }
}

impl fmt::Display for Build {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Text that is no [`Build`]: anything but 16 lowercase hex digits.
#[derive(Debug, thiserror::Error)]
#[error("a build is 16 lowercase hex digits")]
pub struct InvalidBuild;

impl std::str::FromStr for Build {
    type Err = InvalidBuild;

    fn from_str(text: &str) -> Result<Self, InvalidBuild> {
        Digest::from_lowercase_hex(text)
            .map(Self)
            .ok_or(InvalidBuild)
    }
}

/// The server's answer to a client's first message, which said it speaks a `Hello`: a
/// client it welcomes is told a `Told` beside the sessions it serves.
#[derive(Serialize, Deserialize)]
pub enum Greeting<Hello, Told> {
    /// The products whose sessions are served, each in the kind of place it is opened in:
    /// what a new session of one is offered is asked when it is needed, as a [`Draft`](super::Draft).
    /// What the client is told crosses as fields beside `offered`, so one told nothing
    /// (`()`) is welcomed with `offered` alone.
    Welcome {
        offered: Vec<Offered>,
        #[serde(flatten)]
        told: Told,
    },
    /// The server speaks this instead, and ends the connection.
    Mismatch(Hello),
    /// The server serves the client nothing, for this, and ends the connection: what
    /// admitted the connection no longer stands.
    Refused(Refusal),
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
    /// Begin, observe on `stream`, then outline and load together. `request` encodes
    /// `(Begin, Load)`. Each stage has its own replies as above; a refusal skips all
    /// later stages. As for other calls, the reads can be cancelled independently.
    Visit {
        viewer: ViewerId,
        stream: StreamId,
        begin: CallId,
        observe: CallId,
        outline: CallId,
        load: CallId,
        #[serde(borrow, with = "serde_bytes")]
        request: &'a [u8],
    },
    /// Present `agent`'s responses on `stream`.
    Watch {
        stream: StreamId,
        agent: Option<AgentId>,
    },
    /// Subscribe on `stream` by a [`Subscription`]'s encoding. The reply is what it
    /// holds first, and what changes of that follows on `stream`, which may carry some
    /// before the reply arrives.
    Subscribe {
        call: CallId,
        stream: StreamId,
        #[serde(borrow, with = "serde_bytes")]
        subscription: &'a [u8],
    },
    /// Subscribe on `stream` to what `viewer`'s session shows, by a
    /// [`ViewerSubscription`]'s encoding, as [`Subscribe`](Self::Subscribe) subscribes.
    ViewerSubscribe {
        call: CallId,
        viewer: ViewerId,
        stream: StreamId,
        #[serde(borrow, with = "serde_bytes")]
        subscription: &'a [u8],
    },
    /// Hold `rows` more of the list subscribed on `stream`, which follow on it.
    Extend { stream: StreamId, rows: PageRows },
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
    /// What changed of what `stream` subscribed to: its subscription's push's encoding.
    Pushed {
        stream: StreamId,
        #[serde(borrow, with = "serde_bytes")]
        push: &'a [u8],
    },
    Ended {
        stream: StreamId,
        missed: Missed,
    },
    /// Why the server ends the connection, its last message: every call unanswered and
    /// every later one is refused with it.
    Departed(Refusal),
}

/// What a client subscribes to: what it holds of it first, which the subscription's call
/// answers, then each change of that, pushed on its stream as it happens. One that falls
/// behind what changes is pushed what it holds afresh, told it lagged.
#[derive(Serialize, Deserialize)]
pub enum Subscription {
    /// The list `query` asks for: its first page ([`ListPage`](super::ListPage)), then
    /// [`ListPush`](super::ListPush)es that keep it as the list is, up to the last row
    /// the subscriber holds, which [`ClientMessage::Extend`] moves on.
    Sessions(ListQuery),
    /// No snapshot (`()`), then batches of [`SessionActivity`](super::SessionActivity)
    /// across the connection's whole listing. A fresh subscription never replays changes.
    Activity,
    /// Every account the connection may see ([`AccountRecord`](crate::accounts::AccountRecord)s),
    /// then [`AccountsPush`](crate::accounts::AccountsPush)es that keep them as they are.
    Accounts,
    /// The hosts the connection's account lists ([`Hosts`](super::Hosts)), then
    /// [`HostsPush`](super::HostsPush)es that keep them as they are.
    Hosts,
    /// The signed-in account's saved directories, then [`WorkspacePush`](super::WorkspacePush)es.
    SavedWorkspaces,
    Recent,
    Selection(super::PreferencesFor),
    /// The configuration of the document the account's sessions run with
    /// ([`Configuration`](crate::config::effective::Configuration)), with or without every
    /// other account's skills, then
    /// [`ConfigurationPush`](crate::config::effective::ConfigurationPush)es that keep it as
    /// it is.
    Configuration(Named, TheirSkills),
    /// The catalog the draft asks for ([`DraftCatalog`](super::DraftCatalog)), then what
    /// the draft answers again, the catalog or its refusal, each time that is another as
    /// what new sessions launch from changes.
    Draft(Draft),
}

/// What a client subscribes to of one viewer's session, as a [`Subscription`] is
/// subscribed to: it holds nothing of the viewer, and ends as the session closes.
#[derive(Serialize, Deserialize)]
pub enum ViewerSubscription {
    /// The product's view `view` of the session, with records and detail supplied for what
    /// `open` shows: the page as its product supplies it
    /// ([`Supplied`](super::Supplied)), then the page again each time it is another. What
    /// is open changes by subscribing again.
    Page { view: usize, open: Disclosed },
    /// [`FilesPush`](super::FilesPush)es for the [`Diff`](super::Diff): first a whole
    /// answer or why it went unanswered, then updates as the workspace is read each time
    /// the session journals a change of files, an `exec` job ends or a turn completes.
    Files(super::Diff),
    /// A job's output as [`Output`](super::Output) selects it: that read first, then
    /// [`OutputPush`](super::OutputPush)es.
    Output(super::Output),
}

/// The request enum naming every operation of one side, from which a client's encoding
/// and a server's dispatch both follow: an operation is called on either side only once
/// it is listed here.
macro_rules! operations {
    ($(#[$doc:meta])* $Request:ident: $($Op:ident => $Reply:ty),+ $(,)?) => {
        $(#[$doc])*
        #[derive(Serialize, Deserialize)]
        pub enum $Request {
            $($Op(super::$Op)),+
        }

        $(impl super::Operation for super::$Op {
            type Reply = $Reply;
        }

        impl From<super::$Op> for $Request {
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
    SessionsRequest:
    List => super::ListPage,
    SaveWorkspace => super::SavedWorkspace,
    ForgetWorkspace => (),
    Draft => super::DraftCatalog,
    Sidebar => bool,
    SetSidebar => (),
    Stats => crate::session::stats::SessionStats,
    StatsList => Vec<crate::session::stats::StatsRow>,
    Survey => crate::product::page::Page,
    Inspect => crate::product::page::Page,
    Account => super::Accounted,
    Directories => skyhook_base::files::DirectoryNames,
);

operations!(
    ViewerRequest:
    Begin => Option<crate::product::form::ScopeForm>,
    Outline => super::Outlined,
    JobViews => Vec<crate::job::JobEnvelope>,
    Replies => Vec<(i64, crate::job::AgentMessage)>,
    Load => super::Loaded,
    Title => Option<crate::session::SessionTitle>,
    Output => super::Inspected,
    Outcome => crate::job::Ended,
    Grants => super::AgentGrants,
    Blob => serde_bytes::ByteBuf,
    Note => super::Noted,
    SetTitle => (),
    Rename => (),
    CancelJob => crate::job::JobState,
    Interrupt => usize,
    StartScript => super::Scripted,
    Prompt => String,
    Continue => super::Continued,
    Activate => (),
    Enqueue => super::Enqueued,
    Withdraw => Option<super::Queued>,
    EditRow => super::Queued,
    FinishEdit => (),
    Answer => (),
    Shutdown => (),
    SetApprovals => (),
    Tree => Result<workspace::Listing, workspace::Refusal>,
    ReadFile => Result<super::FileRead, skyhook_base::failure::Failure>,
    Find => Result<workspace::Found, workspace::Refusal>,
    Diff => Result<workspace::Diffed, workspace::Refusal>,
    Edits => Vec<super::Edit>,
    WorkspaceEdit => Result<(), skyhook_base::failure::Failure>,
    Save => Result<super::Saved, skyhook_base::failure::Failure>,
    SavePiece => Result<super::Saved, skyhook_base::failure::Failure>,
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

    /// Ends of different display versions must still read each other's first message
    /// and mismatch reply.
    #[test]
    fn the_greetings_and_a_mismatch_never_change() {
        let terminal = TerminalHello {
            display: 2,
            product: "skyhook".parse().unwrap(),
        };
        let pinned = [
            (
                wire(&terminal),
                "0082a7646973706c617902a770726f64756374a7736b79686f6f6b",
            ),
            (
                wire(&Greeting::<_, TerminalTold>::Mismatch(terminal)),
                "0081a84d69736d6174636882a7646973706c617902a770726f64756374a7736b79686f6f6b",
            ),
            (wire(&BrowserHello { display: 1 }), "0081a7646973706c617901"),
            (
                wire(&Greeting::<_, ServedPage>::Mismatch(BrowserHello {
                    display: 2,
                })),
                "0081a84d69736d6174636881a7646973706c617902",
            ),
        ];
        for (index, (bytes, pinned)) in pinned.into_iter().enumerate() {
            assert_eq!(
                bytes, pinned,
                "message {index} crosses as other bytes, which no other version reads"
            );
        }
    }
}
