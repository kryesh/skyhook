//! What follows a session's live part as a viewer observes it, and why it stops.
use crate::identity::AgentId;
use crate::provider::protocol::{ItemKind, LiveBlock};
use crate::session::{ObservedEvent, ObservedResponse, RequestSeq};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;

/// What follows a snapshot, in the order the session published it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Update {
    /// Fold it with [`ObservationSnapshot::apply`](crate::session::ObservationSnapshot::apply).
    Event(ObservedEvent),
    /// Fold it with [`ObservationSnapshot::streamed`](crate::session::ObservationSnapshot::streamed)
    /// to tell whether to refresh the transcript.
    Response(Streamed),
}

/// How a response of the watched agent changed as it streamed. It may run ahead of the
/// updates still to come, which fold after it; it is never behind one already yielded.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Streamed {
    pub agent: AgentId,
    pub request: RequestSeq,
    pub change: Change,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Change {
    /// The response as it stands: the viewer's first sight of it, every sight once it
    /// has ended, any after a record of its agent, which can replace it, and the first
    /// after a new attempt or a failed journal replaced it.
    Whole(ObservedResponse),
    Grew(Growth),
}

/// What streamed into a response since a viewer was last sent it, as pieces of the
/// copy it was sent, in block order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Growth {
    /// How many bytes of text the copy holds.
    pub held: usize,
    pub pieces: Vec<Piece>,
    /// The index of the block the latest delta extended.
    pub current: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Piece {
    /// Text that streamed onto the end of the block at index `block`, of which the
    /// copy holds `at` bytes.
    Appended {
        block: usize,
        at: usize,
        text: String,
    },
    /// A block that began at index `block`, as it streamed so far.
    Began { block: usize, live: LiveBlock },
}

/// Which parts of the provisional presentation a successful stream read invalidated.
#[derive(Debug, PartialEq, Eq)]
pub enum Refresh {
    /// A replacement, which can reorder, discard or rewrite any block.
    Whole,
    /// Indices in arrival order whose visible text or timing changed. The rest
    /// keep their indices. Empty for growth of hidden tool arguments alone.
    Blocks(Vec<usize>),
}

impl Refresh {
    pub fn visible(&self) -> bool {
        !matches!(self, Self::Blocks(indices) if indices.is_empty())
    }

    /// Several reads can arrive between frames.
    pub fn include(&mut self, next: Self) {
        match (self, next) {
            (Self::Blocks(held), Self::Blocks(more)) => {
                held.extend(more);
                held.sort_unstable();
                held.dedup();
            }
            (held, _) => *held = Self::Whole,
        }
    }
}

impl Growth {
    /// Fold into `blocks`, reporting blocks whose content or timing changed.
    /// None, leaving the copy as it was, where the copy is
    /// of another length than the growth was cut from or a piece does not start where
    /// the copy ends, as a copy out of step with the session's does.
    pub(crate) fn extend(self, blocks: &mut Vec<LiveBlock>) -> Option<Vec<usize>> {
        let held: usize = blocks.iter().map(|block| block.text.len()).sum();
        let mut count = blocks.len();
        let fits = |piece: &Piece| match piece {
            Piece::Appended { block, at, .. } => blocks
                .get(*block)
                .is_some_and(|held| held.text.len() == *at),
            Piece::Began { block, .. } => {
                count += 1;
                count - 1 == *block
            }
        };
        let fits = held == self.held && self.pieces.iter().all(fits);
        if !fits || self.current >= count {
            return None;
        }
        let mut changed = Vec::new();
        for piece in self.pieces {
            match piece {
                Piece::Appended { block, text, .. } => {
                    let live = &mut blocks[block];
                    if live.kind != ItemKind::ToolCall && !text.is_empty() {
                        changed.push(block);
                    }
                    live.text.push_str(&text);
                }
                Piece::Began { block, live } => {
                    // Even an unseen call gives the preceding reasoning its end time.
                    if blocks
                        .last()
                        .is_some_and(|last| last.kind == ItemKind::Reasoning)
                    {
                        changed.push(block - 1);
                    }
                    if live.kind != ItemKind::ToolCall {
                        changed.push(block);
                    }
                    blocks.push(live);
                }
            }
        }
        Some(changed)
    }
}

/// Why a stream yields nothing more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Missed {
    /// The viewer fell further behind than the session keeps for it, or what it holds
    /// was replaced, as a failed journal replaces it: observe the session again, and
    /// read again what is shown of its history.
    Lagged,
    /// What the viewer viewed of the session closed, for this reason: open the session
    /// again to view it as it is.
    Closed(Closure),
    /// The connection to the process that serves the session ended.
    Disconnected,
}

impl From<RecvError> for Missed {
    fn from(error: RecvError) -> Self {
        match error {
            RecvError::Lagged(_) => Self::Lagged,
            RecvError::Closed => Self::Disconnected,
        }
    }
}

/// Why what a viewer viewed of its session closed under it: the viewer's stream ends
/// with it, and each later call of the viewer is refused with it. Opening the session
/// again views it as it is then, where it may be opened.
///
/// Reasons are ordered by how long each keeps the session from being opened again,
/// from the one that lets it be opened at once to the one that never does: where several
/// end one instance, the greatest is its reason, whichever came first.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, thiserror::Error,
)]
pub enum Closure {
    /// A viewer shut it down, or it closed with nobody left to view it.
    #[error("This session was stopped")]
    Stopped,
    /// The daemon of the machine it is rooted on stopped in order: it is opened at once,
    /// and its work waits for the daemon.
    #[error(
        "This session stopped: its machine's daemon stopped; continue it once the machine is back"
    )]
    MachineStopped,
    /// The machine it is rooted on was revoked: it is opened at once, and its work is
    /// refused.
    #[error("This session stopped: its machine was revoked")]
    MachineRevoked,
    #[error("The server is stopping: open this session again once it is back")]
    Stopping,
    #[error("This session stopped: the command line running it left")]
    Left,
    /// Its account's grant of the machine it is rooted on was withdrawn: it is opened
    /// again once an admin grants the machine again.
    #[error("This session stopped: its account may no longer use its machine")]
    MachineWithdrawn,
    #[error("This session stopped: the command line running it was revoked")]
    Revoked,
    /// The command line it is rooted on was deleted: it is read, and never runs again.
    #[error("This session stopped: its command line was deleted; it can be read but not run again")]
    ClientDeleted,
    /// The machine it is rooted on was deleted: it is read, and never runs again.
    #[error("This session stopped: its machine was deleted; it can be read but not run again")]
    MachineDeleted,
    #[error("This session's account was deleted")]
    AccountDeleted,
    #[error("This session was deleted")]
    Deleted,
}
