//! The prompts a viewer queues for its session's root agent, and takes back.
use crate::agent::{RowId, Seen};
use crate::config::delegation::ModelChoice;
use crate::config::mode::ModeName;
use serde::{Deserialize, Serialize};
use skyhook_media::Attachment;

/// One prompt for the session's queue, sent on `choice` and in `mode` where named.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Queued {
    pub text: String,
    pub attachments: Vec<Attachment>,
    pub choice: Option<ModelChoice>,
    pub mode: Option<ModeName>,
}

impl crate::Selection {
    /// A new prompt names both choices, even when following the root. Otherwise
    /// it could inherit a different selection queued for the same boundary.
    pub fn prompt(self, text: String, attachments: Vec<Attachment>) -> Queued {
        Queued {
            text,
            attachments,
            choice: Some(self.choice),
            mode: Some(self.mode),
        }
    }
}

/// Queue `prompts`, in order, for the root agent's next request boundary, from a
/// viewer that had `seen` what it did of the session when they were written. What is
/// queued is the session's: every viewer reads it in the root's activity, by row,
/// until a boundary takes it. Everything available when a boundary takes it is one
/// submission, committed whole or not at all. While a stop holds the root's queue,
/// prompts from a viewer that had not seen the stop wait behind what it holds; from
/// one that had, they redirect the root with what it holds. An available redirect
/// is checked up front. Behind an edit it queues first and redirects
/// when available; a refusal then leaves the queue stopped. A prompt naming
/// a model, a delegation or a mode the session does not have refuses the whole batch. No prompts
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

/// Take back the root's queued row `row`, which then never enters the history: the
/// reply is what it held, or none while edited, claimed by a boundary or gone.
#[derive(Serialize, Deserialize)]
pub struct Withdraw {
    pub row: RowId,
}

/// Hold a row for this viewer and read its original message. No boundary can
/// take its batch or a later row until the viewer finishes the edit or leaves.
#[derive(Serialize, Deserialize)]
pub struct EditRow {
    pub row: RowId,
}

/// End the edit of `row`. No end resumes a stopped queue. Only the viewer that began
/// the edit can finish it.
#[derive(Serialize, Deserialize)]
pub struct FinishEdit {
    pub row: RowId,
    pub end: EditEnd,
}

/// What an edit leaves in the queue.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum EditEnd<T = Queued> {
    /// The replacement, in the row's place.
    Save(T),
    /// The original, unchanged.
    Cancel,
    /// Nothing. The row goes in the step that ends the edit, so no boundary can take it.
    Remove,
}
