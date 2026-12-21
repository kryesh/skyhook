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

impl Asked {
    pub fn approval_job(&self) -> Option<skyhook_base::job::JobId> {
        match self {
            Self::Approval(approval) => Some(approval.job),
            Self::Questions { .. } => None,
        }
    }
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

impl ApprovalMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::Allow => "Allow",
        }
    }

    pub fn explanation(self, draft: bool) -> String {
        use crate::words::APPROVAL_LIFETIME;
        match self {
            Self::Ask => "Ask for approval".into(),
            Self::Allow if draft => format!("Skip approval prompts {APPROVAL_LIFETIME}"),
            Self::Allow => format!("Approve pending and future requests {APPROVAL_LIFETIME}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalReply {
    Allow,
    /// Refuse it, telling the agent that asked why where a reason is given.
    Deny {
        reason: Option<DenyReason>,
    },
    Grant,
}

/// Why a reason for a denial is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a reason for a denial must not be blank")]
pub struct DenyReasonError;

skyhook_base::string_newtype! {
    /// What a person who denied an approval says of why, which the agent that asked reads
    pub struct DenyReason(DenyReasonError) = |reason| match reason.trim().is_empty() {
        true => Err(DenyReasonError),
        false => Ok(()),
    }, schema = schemars::json_schema!({
        "type": "string", "minLength": 1, "pattern": "\\S",
    });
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
    /// The prompt was dropped without an answer.
    #[error("interaction cancelled")]
    Dropped,
    #[error("interface closed")]
    Closed,
}
