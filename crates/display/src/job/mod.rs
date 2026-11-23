//! What a front end and a model read of a session's jobs.
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::identity::AgentId;
use crate::session::MessageSeq;
use skyhook_base::enums::NamedEnum;
use skyhook_media::ImageRef;
use skyhook_tools::diagnostic::Diagnostic;
use skyhook_tools::target::ExecutionLocation;
use skyhook_worker::job::JobId;

mod entry;
mod name;
pub mod output;
mod views;

pub use entry::{Invocation, RunTiming};
pub use name::{InvalidJobName, JobName, NAME_PATTERN};
pub use output::{
    CaptureDescriptor, Continuation, ElementPage, FieldFile, FilePlace, LinePage, Match, MatchPage,
    MemberPage, OutputPreview, OutputTruncation, PageUnit,
};
pub use views::{
    JOB_VIEW_SCHEMAS, JobEnvelope, JobListing, JobMetadata, JobView, JobViewSchemas, MoveTrigger,
    Notice, Presentation, Release, ViewKind,
};

#[derive(Clone, Copy, Debug, JsonSchema, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    #[schemars(skip)]
    Pending,
    Running,
    WaitingInput,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl JobState {
    /// Agent-facing projection; authorization remains a host concern.
    #[must_use]
    pub const fn presented(self) -> Self {
        match self {
            Self::Pending => Self::Queued,
            state => state,
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Interrupted
        )
    }
}

/// A live state a job is journaled entering; `Queued` is only ever created into.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum JobTransition {
    Pending,
    Running,
    WaitingInput,
}

/// How a job's invocation ended.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum JobEnd {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

/// How a job ended, with the failure facts its end left, which every viewer renders
/// under its own capabilities.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ended {
    pub end: JobEnd,
    pub diagnostic: Option<Diagnostic>,
}

impl From<JobTransition> for JobState {
    fn from(transition: JobTransition) -> Self {
        match transition {
            JobTransition::Pending => Self::Pending,
            JobTransition::Running => Self::Running,
            JobTransition::WaitingInput => Self::WaitingInput,
        }
    }
}

impl From<JobEnd> for JobState {
    fn from(end: JobEnd) -> Self {
        match end {
            JobEnd::Completed => Self::Completed,
            JobEnd::Failed => Self::Failed,
            JobEnd::Cancelled => Self::Cancelled,
            JobEnd::Interrupted => Self::Interrupted,
        }
    }
}

/// A visible child reply identified by its source MessageCommitted sequence.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct AgentMessage {
    pub id: JobId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<JobName>,
    /// Delivery bookkeeping for the journal and the TUI, which the model is not
    /// [sent](Self::sent).
    pub message: MessageSeq,
    pub text: String,
}

/// A reply as its owner's model reads it: without the sequence it was committed at.
#[derive(Serialize)]
pub struct SentMessage<'a> {
    id: JobId,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a JobName>,
    text: &'a str,
}

impl AgentMessage {
    pub fn sent(&self) -> SentMessage<'_> {
        SentMessage {
            id: self.id,
            name: self.name.as_ref(),
            text: &self.text,
        }
    }
}

/// Semantic execution role, independent of extensible tool names.
#[derive(Clone, Copy, Debug, Default, JsonSchema, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum JobRole {
    #[default]
    Tool,
    Agent,
    Script,
    Question,
    /// A `wait`: the agent pauses for events rather than doing work.
    Wait,
}

/// What a job is created with; its owner and when are its record's.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobSpec {
    pub parent: Option<JobId>,
    pub origin: Option<crate::session::ModelCallOrigin>,
    pub tool: String,
    pub role: JobRole,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<JobName>,
    pub arguments: Value,
    pub output_schema: Option<Arc<Value>>,
    pub accepts_input: bool,
    /// Launched in the background, which is not whether it still is.
    pub background: bool,
    pub location: ExecutionLocation,
}

impl JobSpec {
    /// Whether it shows under its parent, as one its owner's script issued: a job a
    /// model call launched names the calling agent's own job as its parent, so it is a
    /// root of the calling agent's view, as is one without a parent.
    pub fn nests(&self) -> bool {
        self.parent.is_some() && self.origin.is_none()
    }
}

/// A child agent's durable progress: committed turns and jobs it created.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct AgentProgress {
    pub turns: u64,
    pub tool_calls: u64,
}

#[cfg(test)]
impl JobSpec {
    pub fn test(tool: impl Into<String>) -> Self {
        Self {
            origin: None,
            output_schema: None,
            parent: None,
            tool: tool.into(),
            role: JobRole::Tool,
            name: None,
            arguments: Value::Object(serde_json::Map::new()),
            accepts_input: false,
            background: false,
            location: ExecutionLocation::root(".".into()),
        }
    }
}
