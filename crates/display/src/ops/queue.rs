//! The prompts a viewer queues for its session's root agent, and takes back.
use crate::Operation;
use crate::agent::{RowId, Seen};
use crate::config::mode::ModeName;
use crate::provider::model::ModelRef;
use serde::{Deserialize, Serialize};
use skyhook_media::Attachment;

/// One prompt for the session's queue, sent on `model` and in `mode` where named.
#[derive(Clone, Serialize, Deserialize)]
pub struct Queued {
    pub text: String,
    pub attachments: Vec<Attachment>,
    pub model: Option<ModelRef>,
    pub mode: Option<ModeName>,
}

/// Queue `prompts`, in order, for the root agent's next request boundary, from a
/// viewer that had `seen` what it did of the session when they were written. What is
/// queued is the session's: every viewer reads it in the root's activity, by row,
/// until a boundary takes it. Everything queued when a boundary takes it is one
/// submission, committed whole or not at all. While a stop holds the root's queue,
/// prompts from a viewer that had not seen the stop wait behind what it holds; from
/// one that had, they are a new prompt, which takes what is held and then them, and
/// is refused, queueing nothing, where the session would refuse that. A prompt naming
/// a model or a mode the session does not have refuses the whole batch. No prompts
/// queue nothing and are no new prompt.
#[derive(Serialize, Deserialize)]
pub struct Enqueue {
    pub prompts: Vec<Queued>,
    pub seen: Seen,
}

/// What an [`Enqueue`] queued: its rows, which the session's observation shows from
/// `revision` until a boundary takes them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enqueued {
    pub rows: Vec<RowId>,
    pub revision: u64,
}

impl Operation for Enqueue {
    type Reply = Enqueued;
}

/// Take back the root's queued row `row`, which then never enters the history: the
/// reply is what it held, or none where a boundary is taking it or it is gone. A row
/// a stop held, or queued again, can be taken back once its viewer reads the stop.
#[derive(Serialize, Deserialize)]
pub struct Withdraw {
    pub row: RowId,
}

impl Operation for Withdraw {
    type Reply = Option<Queued>;
}
