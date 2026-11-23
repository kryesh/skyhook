//! What a session asks whoever attends it, the answer one of them gives, and whether it
//! asks approval at all.
use crate::Operation;
use crate::interaction::{ApprovalMode, PromptAnswer, PromptId};
use serde::{Deserialize, Serialize};

/// Answer the prompt `prompt`, one of those the session's observation holds
/// ([`Views::prompts`](crate::session::Views)). The first answer to arrive is the
/// prompt's answer, and closes the prompt for every viewer. One that arrives later,
/// or once whoever asked gave up, is refused as
/// [`Refusal::Answered`](crate::Refusal::Answered), which only its caller is told. An answer of another kind than the prompt asks for is refused
/// and leaves the prompt asked. A dismissal is an answer.
#[derive(Serialize, Deserialize)]
pub struct Answer {
    pub prompt: PromptId,
    pub answer: PromptAnswer,
}

impl Operation for Answer {
    type Reply = ();
}

/// Switch the session's approval mode to `mode`, for every viewer
/// ([`Views::approvals`](crate::session::Views)). In [`ApprovalMode::Allow`] what would
/// ask approval runs unasked, and what asks it already is allowed and withdrawn. The
/// mode lasts while the session stays loaded. Refused for a session no viewer switches
/// one of, as a host's own policy approves its calls.
#[derive(Serialize, Deserialize)]
pub struct SetApprovals {
    pub mode: ApprovalMode,
}

impl Operation for SetApprovals {
    type Reply = ();
}
