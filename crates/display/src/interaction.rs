//! What a session asks whoever attends it: approvals and questions, each a prompt that
//! takes one answer.
use crate::identity::AgentId;
use crate::{
    agent::{Question, QuestionReply},
    tool::policy::AuthorizationRequest,
};
use serde::{Deserialize, Serialize};
use skyhook_base::enums::NamedEnum;

/// Names one prompt among those a session asks while it stays open, in the order
/// asked. No two prompts of the session share one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PromptId(pub u64);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Asked {
    Approval(AuthorizationRequest),
    /// An agent's questions, each a choice among its suggestions or a written
    /// answer.
    Questions {
        questions: Vec<Question>,
        agent: AgentId,
        background: bool,
    },
}

/// Whether a session asks whoever attends it to approve what needs a person's approval,
/// or runs it unasked. A session holds one while it is loaded, in memory only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    #[default]
    Ask,
    Allow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalReply {
    Allow,
    Deny,
    Grant,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum PromptAnswer {
    Approval(ApprovalReply),
    Questions(QuestionReply),
    /// Leave it unanswered, for the reason whoever asked is told.
    Dismiss(Dismissed),
}

/// Why a prompt went unanswered, as whoever asked is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum Dismissed {
    #[error("questions cancelled")]
    Questions,
    /// A new user prompt replaced the questions.
    #[error("questions cancelled by a new user prompt")]
    Superseded,
    /// The prompt was dropped without an answer.
    #[error("interaction cancelled")]
    Dropped,
    #[error("interface closed")]
    Closed,
}
