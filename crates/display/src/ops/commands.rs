//! What a viewer asks a session to do.
use crate::Operation;
use crate::config::mode::ModeName;
use crate::identity::AgentId;
use crate::job::JobState;
use crate::product::form::ScopeForm;
use crate::provider::model::ModelRef;
use serde::{Deserialize, Serialize};
use skyhook_media::Attachment;
use skyhook_worker::job::JobId;

/// Begin a session just opened, before its first input: the product sets up what the
/// session needs, the root switches to `model` if one is named, a root in a turn with
/// the next work it takes that names no model, which the reply does not wait for, and
/// the reply is the scope the session runs under, as the catalog's form holding those
/// values.
#[derive(Serialize, Deserialize)]
pub struct Begin {
    pub model: Option<ModelRef>,
}

impl Operation for Begin {
    type Reply = Option<ScopeForm>;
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

impl Operation for Note {
    type Reply = Noted;
}

/// Name a session that has neither a title nor a first prompt to take one from, as a
/// script it starts with; any other keeps its title.
#[derive(Serialize, Deserialize)]
pub struct SetTitle {
    pub title: String,
}

impl Operation for SetTitle {
    type Reply = ();
}

/// Give the session the user's title, or with none return it to its automatic title.
#[derive(Serialize, Deserialize)]
pub struct Rename {
    pub title: Option<String>,
}

impl Operation for Rename {
    type Reply = ();
}

/// Cancel a job, which cannot then be continued; the reply is the state that left it in.
#[derive(Serialize, Deserialize)]
pub struct CancelJob {
    pub job: JobId,
}

impl Operation for CancelJob {
    type Reply = JobState;
}

/// Stop the session's active turns, keeping their child jobs for [`Continue`], and the
/// scripts its front ends started, with what those launched. The reply counts the turns
/// and unbegun child agents it stopped, the agents whose scripts it stopped, and the
/// calls it withdrew.
#[derive(Serialize, Deserialize)]
pub struct Interrupt;

impl Operation for Interrupt {
    type Reply = usize;
}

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

impl Operation for StartScript {
    type Reply = Scripted;
}

/// Submit a user message, on `model` and in `mode` where named, and wait for the turn
/// it starts: the reply is the root's answer.
#[derive(Serialize, Deserialize)]
pub struct Prompt {
    pub text: String,
    pub attachments: Vec<Attachment>,
    pub model: Option<ModelRef>,
    pub mode: Option<ModeName>,
}

impl Operation for Prompt {
    type Reply = String;
}

/// Continue failed or interrupted work for a front end whose next message would go out
/// on `model` in `mode`. The root's turn takes each only where the root runs another,
/// and both where a stop holds its queue, which is tried under them, or refused, with
/// nothing restarted, where the session would refuse it. The call answers once the
/// continuation is taken, as [`Enqueue`](super::queue::Enqueue) does: how a continued
/// turn ends, the session's updates say, as they say of every turn.
#[derive(Serialize, Deserialize)]
pub struct Continue {
    pub model: ModelRef,
    pub mode: ModeName,
}

/// What a [`Continue`] took. Where it took anything, `revision` is one the session's
/// observation had reached by then: a viewer that has folded it has seen what it
/// restarted run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Continued {
    /// No retained turn was failed or interrupted.
    Nothing,
    /// Only child agents restarted, `resumed` of them: a root still running or waiting
    /// on children is left alone and keeps its model and mode, which `unapplied` says
    /// the front end's differ from.
    Children {
        resumed: usize,
        unapplied: bool,
        revision: u64,
    },
    /// The root's turn went on.
    Root { revision: u64 },
}

impl Operation for Continue {
    type Reply = Continued;
}

/// Run the session with its root on `model`, as one whose root's model the
/// configuration no longer has must before the root runs again; a root in the middle of
/// a turn switches with the next work it takes that names no model, which the reply
/// does not wait for.
#[derive(Serialize, Deserialize)]
pub struct Activate {
    pub model: ModelRef,
}

impl Operation for Activate {
    type Reply = ();
}

/// Stop the session for every viewer, as its front end leaving it does: its work stops
/// as a crash would stop it, what it accepted drains, and its journal is closed,
/// releasing it to be opened again at once. What its viewers viewed of it closes,
/// [stopped](crate::Closure::Stopped), this viewer's included; the reply is how
/// stopping its work went. A session only viewed stops nothing and is closed.
#[derive(Serialize, Deserialize)]
pub struct Shutdown;

impl Operation for Shutdown {
    type Reply = ();
}
