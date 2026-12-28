pub mod agent_state;
mod compaction;
mod content;
mod event;
mod failure;
mod observation;
mod pages;
mod phase;
pub mod requests;
pub mod stats;
mod status;
mod summary;
mod todo;

pub use agent_state::Turns;
pub use compaction::{CheckpointBody, CheckpointPart, CompactionSummary, Handover, SummarySection};
pub use content::{
    EventSource, HostCursor, HostEvent, HostView, JobEvent, Message, NegativeCursor, RuntimeState,
    Sender, StateJob, StateJobKind, UserBlock, UserPart, ViewNamesKind,
};
pub use content::{
    JOB_EVENTS, JobEventKind, MessageRole, PENDING_RESPONSE, STATE, Tag, UserPartKind, cell,
    path_cell,
};
pub use event::EntryKind;
pub use event::{
    AttemptFailure, AttemptRef, ChangeAuthor, ChangeAuthorKind, ChangeKind, CompactionCheckpoint,
    CompactionFailure, CompactionTrigger, CompletedOutcome, DelegationSelection, Edited,
    EventRecord, FileChange, MessageSeq, ModeSelection, ModelCallOrigin, ModelContext,
    ModelPurpose, ProfileSnapshot, RecordSeq, RecordedRun, Refused, RequestSeq, ResponseOutcome,
    RetryDelay, SessionEvent, TitleSource, Truncation,
};
pub use failure::FaultKind;
pub use failure::{
    CheckpointError, CompactionFault, Failure, FailureKind, FailureReport, TurnFailure,
    TurnFailureKind,
};
pub use observation::{
    AgentActivity, Applied, ContextGauge, ContextUsage, JobTally, ObservationSnapshot,
    ObservedActivity, ObservedEvent, ObservedResponse, QueueState, QueuedRow, RuntimeEvent,
    Settlement, StoppedReading, Views,
};
pub use observation::{ViewRead, live, stream};
pub use pages::{
    AgentOutline, AgentSummary, AgentsPage, Answer, ConversationPage, ConversationRecord, Folded,
    Outlines, Page, PageFacts, Presented, Reply, RequestRow, SortedPage, SortedStart,
    TranscriptPage,
};
pub use phase::{JournalFailure, SessionPhase};
pub use requests::{
    Fact, FailedAttempts, FailureRun, RequestFailure, RequestNumber, RequestPhase, RequestRecord,
    RequestStatus, ResidentLedger,
};
pub use status::{AgentDisplayState, WaitReason};
pub use summary::{
    Asking, FirstPrompt, NotAFirstPrompt, NotALine, ReplyLine, RootTurn, SessionSummary,
    SessionTitle, TurnKind,
};
pub use todo::{TodoItem, TodoStatus};

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::provider::protocol::Usage;

    pub(crate) fn profile() -> ProfileSnapshot {
        ProfileSnapshot {
            name: "test/test".parse().unwrap(),
            profile: crate::tests::profile("test", false),
        }
    }

    pub(crate) fn usage(input: u64, cached: u64, output: u64) -> Usage {
        Usage::prompted(input, cached, 0, output)
    }

    /// A request against `context` with no checkpoint or history range.
    pub(crate) fn requested(context: RecordSeq) -> SessionEvent {
        SessionEvent::ModelRequested {
            context,
            checkpoint: None,
            through: None,
            from: None,
            tail: Vec::new(),
            history_lifetime: Default::default(),
        }
    }

    pub(crate) fn attempt(request: RequestSeq, attempt: u64) -> SessionEvent {
        SessionEvent::ModelAttemptStarted(AttemptRef { request, attempt })
    }

    pub(crate) fn record(
        agent: &crate::identity::AgentId,
        sequence: u64,
        event: SessionEvent,
    ) -> std::sync::Arc<EventRecord> {
        std::sync::Arc::new(EventRecord {
            sequence: RecordSeq::new(sequence),
            timestamp_millis: 0,
            agent: agent.clone(),
            event,
        })
    }
}
