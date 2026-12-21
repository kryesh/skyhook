//! What a viewer asks a session to do.
use crate::config::delegation::ModelChoice;
use crate::config::mode::ModeName;
use crate::identity::AgentId;
use serde::{Deserialize, Serialize};
use skyhook_base::{files::Expected, job::JobId, path::TargetPath};
use skyhook_media::Attachment;

/// Begin a session just opened, before its first input: the product sets up what the
/// session needs, the root switches to `choice` if one is named, a root in a turn with
/// the next work it takes that names none, which the reply does not wait for, and
/// the reply is the scope the session runs under, as the catalog's form holding those
/// values.
#[derive(Serialize, Deserialize)]
pub struct Begin {
    pub choice: Option<ModelChoice>,
}

/// Leave `message` in `agent`'s conversation as its host's status, which is never part
/// of any agent's context.
#[derive(Serialize, Deserialize)]
pub struct Note {
    pub agent: AgentId,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Noted {
    Journaled,
    /// The session journals nothing, as it is only viewed or no longer runs: the note
    /// is its front end's to show.
    Shown,
}

/// Name a session that has neither a title nor a first prompt to take one from, as a
/// script it starts with; any other keeps its title.
#[derive(Serialize, Deserialize)]
pub struct SetTitle {
    pub title: String,
}

/// Give the session the user's title, or with none return it to its automatic title.
#[derive(Serialize, Deserialize)]
pub struct Rename {
    pub title: Option<String>,
}

/// Cancel a job, which cannot then be continued; the reply is the state that left it in.
#[derive(Serialize, Deserialize)]
pub struct CancelJob {
    pub job: JobId,
}

/// Stop the session's active turns, keeping their child jobs for [`Continue`], and the
/// scripts its front ends started, with what those launched. The reply counts the turns
/// and unbegun child agents it stopped, the agents whose scripts it stopped, and the
/// calls it withdrew.
#[derive(Serialize, Deserialize)]
pub struct Interrupt;

/// Start a JavaScript workflow as the root agent's work. The call answers once the
/// session has taken the script on, as [`Enqueue`](super::queue::Enqueue) does of a
/// prompt, so an [`Interrupt`] asked once it has answered stops the script: how it
/// ends, [`Outcome`](super::reads::Outcome) answers.
#[derive(Serialize, Deserialize)]
pub struct StartScript {
    pub source: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scripted {
    pub job: JobId,
}

/// Submit a user message, on `choice` and in `mode` where named, and wait for the turn
/// it starts: the reply is the root's answer. Earlier held messages precede this one in
/// the same submission, which waits for any earlier edit.
#[derive(Serialize, Deserialize)]
pub struct Prompt {
    pub text: String,
    pub attachments: Vec<Attachment>,
    pub choice: Option<ModelChoice>,
    pub mode: Option<ModeName>,
}

/// Continue failed or interrupted work for a front end whose next message would go out
/// on `choice` in `mode`. The root's turn takes each only where the root runs another,
/// and both where a stop holds its queue, which is tried under them, or refused, with
/// nothing restarted, where the session would refuse it. The call answers once the
/// continuation is taken, as [`Enqueue`](super::queue::Enqueue) does: how a continued
/// turn ends, the session's updates say, as they say of every turn.
#[derive(Serialize, Deserialize)]
pub struct Continue {
    pub choice: ModelChoice,
    pub mode: ModeName,
}

/// What a [`Continue`] took. Where it took anything, `revision` is one the session's
/// observation had reached by then: a viewer that has folded it has seen the
/// continuation take effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Continued {
    /// No turn, held queue or child to continue.
    Nothing,
    /// Only child agents restarted, `resumed` of them: a root still running or waiting
    /// on children is left alone and keeps its model and mode, which `unapplied` says
    /// the front end's differ from.
    Children {
        resumed: usize,
        unapplied: bool,
        revision: u64,
    },
    /// The root's turn went on or its queue resumed, possibly waiting on an edit.
    Root { revision: u64 },
}

/// Run the session with its root on `choice`, as one whose root's model the
/// configuration no longer has must before the root runs again; a root in the middle of
/// a turn switches with the next work it takes that names none, which the reply does not
/// wait for.
#[derive(Serialize, Deserialize)]
pub struct Activate {
    pub choice: ModelChoice,
}

/// Stop the session for every viewer, as its front end leaving it does: its work stops
/// as a crash would stop it, what it accepted drains, and its journal is closed,
/// releasing it to be opened again at once. What its viewers viewed of it closes,
/// [stopped](crate::Closure::Stopped), this viewer's included; the reply is how
/// stopping its work went. A session only viewed stops nothing and is closed.
#[derive(Serialize, Deserialize)]
pub struct Shutdown;

/// Edit entries on the session's root as its viewer. Relative paths resolve in the
/// workspace. Creates and renames never replace an existing entry. Renaming or
/// deleting a link acts on the link itself; deleting a directory removes its tree.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum WorkspaceEdit {
    CreateFile { path: TargetPath },
    CreateFolder { path: TargetPath },
    Rename { path: TargetPath, to: TargetPath },
    Delete { path: TargetPath },
}

/// Replace the file `path` on the session's root with `content`, and the pieces that
/// follow it while `rest` says more follows, as the person viewing the session: a path
/// that is not absolute resolves in the session's workspace. A save is refused, changing
/// nothing, where the file no longer holds what `expected` says it held, as
/// [`Fault::Changed`](skyhook_base::failure::Fault::Changed) alone tells; none replaces
/// whatever is there. A file read by pages is expected to hold the SHA-256 of every page's
/// bytes in order.
///
/// Content larger than one message carries is sent in pieces: this with the first, then a
/// [`SavePiece`] with each of the rest, each sent once the one before it is answered. The
/// file is replaced as the last is taken, never before: a save whose pieces stop, as its
/// viewer cancels a piece's call or leaves, or its connection or session ends, replaces
/// nothing. A save the session journals is listed among its [edits](crate::Edits) as a
/// viewer's, and its root agent is told of it with its next request.
#[derive(Serialize, Deserialize)]
pub struct Save {
    pub path: TargetPath,
    pub content: serde_bytes::ByteBuf,
    pub expected: Option<Expected>,
    pub rest: Rest,
}

/// The next piece of the content of `save`, one of its viewer's saves in progress.
#[derive(Serialize, Deserialize)]
pub struct SavePiece {
    pub save: SaveId,
    pub content: serde_bytes::ByteBuf,
    pub rest: Rest,
}

/// Whether more of a save's content follows a piece.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rest {
    Last,
    More,
}

/// What a piece of a save came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Saved {
    /// It was the last: the file holds the content.
    Replaced,
    /// It was taken: the next names this save.
    Taken(SaveId),
}

/// One of a viewer's saves in progress, as its session names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SaveId(pub u64);
