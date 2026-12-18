//! Errors surfaced by harness construction and agent execution.

use thiserror::Error;

use crate::target::TargetError;
use crate::tool::catalog::RegistryError;
use crate::{job::JobError, session::SessionError, tool::ToolError};
use skyhook_display::provider::ProviderError;
use skyhook_display::session::{CompactionFault, Failure, TurnFailure};

#[derive(Debug, Error)]
pub enum HarnessError {
    #[error("workspace or configuration I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Registry(#[from] RegistryError),
    #[error(transparent)]
    Target(#[from] TargetError),
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error(transparent)]
    Execution(ToolError),
    /// The session's root could not be reached for what the session reads there itself,
    /// as a person is told it; a model reading it is told it in its own words.
    #[error("{}", .0.0.clone().told::<()>(crate::remote::Reader::Person))]
    Unreachable(crate::mcp::RootUnreachable),
    #[error(transparent)]
    Job(JobError),
    #[error("host capability `{0}` has not been declared")]
    UndeclaredHostCapability(skyhook_display::tool::policy::HostCapability),
    /// Tools name the workspace as text, which this one is not.
    #[error("workspace {} is not valid Unicode", .0.display())]
    UnspelledWorkspace(std::path::PathBuf),
    #[error("unknown model `{0}`")]
    UnknownModel(skyhook_display::provider::model::ModelRef),
    #[error("agent `{0}` has no journaled model to resume under")]
    NoRecordedModel(skyhook_display::identity::AgentId),
    #[error("unknown mode `{0}`")]
    UnknownMode(skyhook_display::config::mode::ModeName),
    #[error(
        "The configuration has changed mode `{mode}` to grant additional capabilities: {added}. Select this mode again or choose another before running the root agent."
    )]
    WiderMode {
        mode: skyhook_display::config::mode::ModeName,
        added: String,
    },
    #[error("unknown delegation `{0}`")]
    UnknownDelegation(skyhook_display::config::delegation::DelegationName),
    #[error(transparent)]
    Prompt(#[from] crate::prompts::TemplateError),
    #[error("invalid model `{model}`: {error}")]
    InvalidModel {
        model: skyhook_display::provider::model::ModelRef,
        error: skyhook_display::provider::model::LimitsError,
    },
    #[error("compaction failed: {0}")]
    Compaction(#[from] CompactionError),
    #[error("agent stopped before completing the request")]
    AgentStopped,
    #[error("the output limit was reached before any answer or tool call")]
    OutputLimit,
    #[error("the model declined to respond: {0}")]
    Refused(String),
    #[error("agent turn was interrupted")]
    Interrupted,
    /// The session's [extension](crate::product::SessionExtension::events) could not read
    /// an agent's events; the request they would ride is not made.
    #[error("host events could not be read: {0}")]
    HostEvents(Box<dyn std::error::Error + Send + Sync>),
    /// The session's [extension](crate::product::SessionExtension::opened) could not set
    /// up what a reopened session runs with.
    #[error("{0}")]
    SetUp(crate::product::Error),
    #[error("child-agent nesting limit reached")]
    ChildDepth,
    #[error("image limits were exceeded")]
    ImageLimit,
    #[error("text attachment exceeds {} MiB", skyhook_media::MAX_BLOB_BYTES >> 20)]
    TextAttachmentTooLarge,
    #[error("model `{0}` does not support image inputs")]
    ImagesUnsupported(skyhook_display::provider::protocol::WireModel),
}

impl HarnessError {
    /// Whether this is the failure of the session's journal, which stopped it.
    pub fn journal_failed(&self) -> bool {
        matches!(
            self,
            Self::Session(crate::session::SessionError::JournalFailed(_))
        )
    }
}

/// A session error reaches the host in one shape, whichever layer met it.
impl From<JobError> for HarnessError {
    fn from(error: JobError) -> Self {
        match error {
            JobError::Session(error) => Self::Session(error),
            JobError::Interrupted => Self::Interrupted,
            error => Self::Job(error),
        }
    }
}

/// The session's root could not be reached for what the session reads there itself:
/// a wait that an interrupt or the session's end stopped is that interruption.
impl From<crate::remote::RemoteError> for HarnessError {
    fn from(error: crate::remote::RemoteError) -> Self {
        match error.fault {
            crate::remote::RemoteFault::Cancelled => Self::Interrupted,
            _ => Self::Unreachable(error.into()),
        }
    }
}

/// Why a compaction attempt installed no checkpoint.
#[derive(Debug, Error)]
pub enum CompactionError {
    #[error("summarization was truncated; original history is retained")]
    Truncated,
    #[error("summarizer returned a tool call; no tools were executed")]
    ToolCall,
    #[error("invalid structured continuation: {0}")]
    Continuation(#[source] serde_json::Error),
    #[error("unknown handover job {0}")]
    UnknownJob(skyhook_base::job::JobId),
    #[error("handover job {job} output cannot be presented: {source}")]
    HandoverOutput {
        job: skyhook_base::job::JobId,
        #[source]
        source: ToolError,
    },
    #[error(transparent)]
    Checkpoint(#[from] skyhook_display::session::CheckpointError),
}

impl From<&HarnessError> for CompactionFault {
    fn from(error: &HarnessError) -> Self {
        match error {
            HarnessError::Interrupted => Self::Interrupted,
            HarnessError::Provider(error)
                if error.kind()
                    == skyhook_display::provider::ProviderErrorKind::ContextWindowExceeded =>
            {
                Self::Overflowed
            }
            HarnessError::Compaction(compaction) => match compaction {
                CompactionError::Truncated => Self::Truncated,
                CompactionError::ToolCall => Self::ToolCall,
                CompactionError::Continuation(error) => Self::Continuation(error.to_string()),
                CompactionError::UnknownJob(_) => Self::UnknownJob,
                CompactionError::HandoverOutput { .. } => Self::HandoverOutput,
                CompactionError::Checkpoint(reason) => Self::Checkpoint(*reason),
            },
            error => match Failure::from(error) {
                Failure::Other(detail) => Self::Other(detail),
                failure => Self::Summary(failure.kind()),
            },
        }
    }
}

impl From<&HarnessError> for Failure {
    fn from(error: &HarnessError) -> Self {
        match error {
            HarnessError::Refused(detail) => Self::Refused(detail.clone()),
            HarnessError::OutputLimit => Self::OutputLimit,
            HarnessError::Provider(error) => error.into(),
            error => Self::Other(error.to_string()),
        }
    }
}

impl From<&HarnessError> for TurnFailure {
    fn from(error: &HarnessError) -> Self {
        match error {
            HarnessError::Interrupted => Self::Interrupted,
            error => Self::Failed(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_display::session::FailureKind;

    #[test]
    fn only_a_model_failure_is_a_summary_fault() {
        let refused = HarnessError::Refused("no".into());
        let summary = CompactionFault::Summary(FailureKind::Refused);
        assert_eq!(CompactionFault::from(&refused), summary);
        let depth = HarnessError::ChildDepth;
        let other = CompactionFault::from(&depth);
        assert_eq!(other, CompactionFault::Other(depth.to_string()));
    }
}
