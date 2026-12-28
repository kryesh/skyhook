//! Session event schema: the in-memory form of normalized session database rows.

use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::identity::AgentId;
use crate::tool::policy::CapabilitySet;
use crate::{job::JobSpec, tool::ToolDefinition};
use crate::{
    job::{JobEnd, JobTransition},
    provider::{
        ProviderErrorKind,
        model::{ModelProfile, ModelRef},
        protocol::{
            CutReason, HistoryLifetime, ModelRequest, Outcome, ReasoningSpan, ResponseSchema,
            SystemSegment, Usage,
        },
    },
    session::{CompactionFault, CompactionSummary, Failure, Handover},
    session::{Message, UserPart},
};
use skyhook_base::enums::{Kinds, NamedEnum};
use skyhook_base::job::JobId;
use skyhook_base::path::TargetPath;
use skyhook_config::target::{Revisions, TargetRef};
use skyhook_media::ImageRef;
use skyhook_tools::target::ExecutionLocation;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, Hash, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum ModelPurpose {
    Agent,
    Compaction,
}

/// Where a session title came from. A title the user set is never replaced by
/// an automatic one.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum TitleSource {
    /// The session's first prompt.
    Prompt,
    User,
    /// A summary of the conversation.
    Generated,
}

/// Why a completed response ended early. A refusal fails the turn instead, so it
/// is never journaled as a completed response.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum Truncation {
    MaxTokens,
    Incomplete,
}

/// How a response that completed the turn ended.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, Kinds, Deserialize)]
#[serde(rename_all = "snake_case")]
#[kinds(name = ResponseOutcome)]
pub enum CompletedOutcome {
    Answer,
    ToolUse,
    Cut(Truncation),
}

/// The model refused: the cut that fails the turn instead of completing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused;

impl TryFrom<Outcome> for CompletedOutcome {
    type Error = Refused;

    fn try_from(outcome: Outcome) -> Result<Self, Refused> {
        Ok(match outcome {
            Outcome::Answer => Self::Answer,
            Outcome::ToolUse => Self::ToolUse,
            Outcome::Cut(CutReason::MaxTokens) => Self::Cut(Truncation::MaxTokens),
            Outcome::Cut(CutReason::Incomplete) => Self::Cut(Truncation::Incomplete),
            Outcome::Cut(CutReason::Refusal) => return Err(Refused),
        })
    }
}

/// A journal sequence only the store's append and the database decoder mint;
/// everything else holds one it received from a record. This crate's own tests
/// mint through `From<u64>`; tests elsewhere append to a store.
macro_rules! sequence {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(
            Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(u64);

        impl $name {
            /// The number, for storage and wire formats that carry it as one.
            pub const fn get(self) -> u64 {
                self.0
            }

            /// The sequence before this one, if any.
            pub const fn preceding(self) -> Option<Self> {
                match self.0.checked_sub(1) {
                    Some(sequence) => Some(Self(sequence)),
                    None => None,
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

sequence! {
    /// The sequence of any journal record.
    RecordSeq
}
sequence! {
    /// The sequence of a `ModelRequested` record.
    RequestSeq
}
sequence! {
    /// The sequence of a `MessageCommitted` record.
    MessageSeq
}

impl RecordSeq {
    pub const fn new(sequence: u64) -> Self {
        Self(sequence)
    }

    /// The sequence the next record takes.
    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    /// This record's sequence as the request it is; the caller matched the event.
    pub const fn request(self) -> RequestSeq {
        RequestSeq(self.0)
    }

    /// This record's sequence as the commit it is; the caller matched the event.
    pub const fn message(self) -> MessageSeq {
        MessageSeq(self.0)
    }
}

impl From<RequestSeq> for RecordSeq {
    fn from(sequence: RequestSeq) -> Self {
        Self(sequence.0)
    }
}

impl From<MessageSeq> for RecordSeq {
    fn from(sequence: MessageSeq) -> Self {
        Self(sequence.0)
    }
}

/// One provider invocation of a frozen logical request: the `ModelRequested`
/// sequence and the 1-based attempt number.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, Hash, Deserialize)]
pub struct AttemptRef {
    pub request: RequestSeq,
    pub attempt: u64,
}

/// The backoff before a failed attempt's retry, kept to the millisecond.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct RetryDelay(u64);

impl RetryDelay {
    pub fn millis(self) -> u64 {
        self.0
    }
}

impl From<std::time::Duration> for RetryDelay {
    fn from(delay: std::time::Duration) -> Self {
        Self(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX))
    }
}

/// How a failed attempt leaves its request: failed, or retrying a transient
/// provider failure, the only kind that retries.
#[derive(Clone, Debug, Serialize, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptFailure {
    Final(Failure),
    /// The next attempt is due `delay` after the failure.
    Retrying {
        message: String,
        kind: ProviderErrorKind,
        delay: RetryDelay,
    },
}

impl AttemptFailure {
    /// Why the attempt failed, whether or not its request retries.
    pub fn failure(&self) -> Failure {
        match self {
            Self::Final(failure) => failure.clone(),
            Self::Retrying { message, kind, .. } => Failure::Provider(message.clone(), *kind),
        }
    }
}

/// How far a failed compaction round got before it failed.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionFailure {
    BeforeRequest,
    Requested(RequestSeq),
    Attempted(AttemptRef),
}

impl CompactionFailure {
    /// What a person is told of a compaction that failed.
    pub const STATUS: &'static str = "Compaction failed; previous context retained";

    pub fn request(self) -> Option<RequestSeq> {
        match self {
            Self::BeforeRequest => None,
            Self::Requested(request) => Some(request),
            Self::Attempted(attempt) => Some(attempt.request),
        }
    }

    pub fn attempt(self) -> Option<AttemptRef> {
        match self {
            Self::Attempted(attempt) => Some(attempt),
            Self::BeforeRequest | Self::Requested(_) => None,
        }
    }
}

/// A named model profile exactly as it was applied, independent of later configuration.
#[derive(Clone, Debug, Serialize, PartialEq, Eq, Deserialize)]
pub struct ProfileSnapshot {
    pub name: ModelRef,
    pub profile: ModelProfile,
}

/// Durable replacement of one agent's model-visible history.
#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
pub struct CompactionCheckpoint {
    pub frontier: RecordSeq,
    /// The summary the replacement history opens with.
    pub summary: CompactionSummary,
    /// The jobs the summary selected that no retained message or other selected job
    /// already shows, each as handed over.
    pub handover: Vec<Handover>,
    /// The agent's jobs under way during the summary that no model call started, in id
    /// order.
    pub launched: Vec<JobId>,
    /// Reconciled owner todos, activated atomically with this history replacement.
    pub todos: Vec<crate::session::TodoItem>,
    pub retained: Vec<MessageSeq>,
    /// The summary attempt that produced this checkpoint.
    pub attempt: AttemptRef,
    pub trigger: CompactionTrigger,
}

/// What made an agent compact.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTrigger {
    /// The completed response reported this occupancy, over the threshold.
    Occupancy(u64),
    /// A request overflowed the model's context window.
    Overflow,
}

impl CompactionTrigger {
    /// What a person is told of the compaction it made.
    pub fn status(self) -> String {
        match self {
            Self::Occupancy(tokens) => {
                format!(
                    "Context compacted at {} tokens",
                    crate::words::count(tokens)
                )
            }
            Self::Overflow => "Context compacted after it overflowed".to_owned(),
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, Hash, Deserialize)]
pub struct ModelCallOrigin {
    pub message: MessageSeq,
    pub call_id: String,
}

/// A script call the root completed successfully and already delivered to JavaScript.
/// Both times are milliseconds on the root's clock, not the session's journal clock.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecordedRun {
    pub started: i64,
    pub ended: i64,
}

/// Shared settings of every request in one model context. History and tail are
/// journaled per request; provider, model, reasoning and output budget come from
/// the profile.
#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
pub struct ModelContext {
    pub purpose: ModelPurpose,
    pub profile: ProfileSnapshot,
    pub system: Vec<SystemSegment>,
    pub tools: Vec<Arc<ToolDefinition>>,
    pub response_schema: Option<ResponseSchema>,
}

impl ModelContext {
    /// The history-free request these settings describe.
    pub fn template(&self) -> ModelRequest {
        let profile = &self.profile.profile;
        ModelRequest {
            model: profile.model.clone(),
            system: self.system.clone(),
            context: Vec::new(),
            history_lifetime: HistoryLifetime::default(),
            tools: self.tools.clone(),
            response_schema: self.response_schema.clone(),
            reasoning: profile.reasoning,
            max_output_tokens: profile.max_output,
            blobs: Default::default(),
        }
    }
}

/// What an entry applies of something named whose editions the session keeps. An entry
/// whose definition differs from the name's latest edition records a new edition; one
/// without names the latest. Sessions run the configured definitions, so earlier
/// editions only show what entries ran under.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Edited<N, E> {
    pub name: N,
    #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
    pub definition: Option<E>,
}

/// The mode an entry applies.
pub type ModeSelection = Edited<crate::config::mode::ModeName, crate::config::mode::Edition>;

/// The delegation an entry offers its agent for the agent's children.
pub type DelegationSelection =
    Edited<crate::config::delegation::DelegationName, crate::config::delegation::Delegates>;

/// Who changed a session's files: a job, as its call, the host, as its own code, or a
/// person viewing the session, as their save.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Kinds)]
#[serde(rename_all = "snake_case")]
#[kinds(name = ChangeAuthorKind)]
pub enum ChangeAuthor {
    Job(JobId),
    Host,
    Viewer,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Written,
    Removed,
}

/// A file written or removed, at the path its target resolved: a removed
/// directory is one change, whatever it held.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileChange {
    pub path: TargetPath,
    pub kind: ChangeKind,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Kinds)]
#[serde(tag = "type", rename_all = "snake_case")]
#[kinds(
    name = EntryKind,
    doc = "The journal's name for each event, also the entry's subtype table selector."
)]
pub enum SessionEvent {
    /// The creating host and the target revisions the session started with. A record
    /// names each target revision it pins; the journal keeps their definitions beside it.
    /// What it blocks no agent of the session is granted: chosen as the session is created.
    SessionStarted {
        host: crate::identity::HostName,
        targets: Revisions,
        blocked: crate::tool::policy::ModeCapabilities,
    },
    TitleSet {
        title: String,
        source: TitleSource,
    },
    /// The user's titles no longer apply; the automatic title shows again.
    TitleCleared,
    TargetsUpserted {
        targets: Revisions,
    },
    AgentStarted {
        #[serde(skip_serializing_if = "Option::is_none")]
        owner_job: Option<JobId>,
        profile: ProfileSnapshot,
        available_depth: u32,
        /// The mode the agent starts in, when it has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<ModeSelection>,
        /// The delegation it is offered for its children; none offers no model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delegation: Option<DelegationSelection>,
        capabilities: CapabilitySet,
        location: ExecutionLocation,
    },
    AgentCompleted,
    AgentInterrupted,
    /// A turn ended in a terminal failure that retains the agent for an external
    /// retry. Journaled so a resumed session re-arms its retry affordance instead
    /// of appearing idle; the agent itself never retries on this signal.
    AgentFailed {
        failure: Failure,
    },
    /// The model and the delegation offered, none offering no model, applied to a
    /// submitted user turn.
    ModelChanged {
        profile: ProfileSnapshot,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delegation: Option<DelegationSelection>,
    },
    /// Mode applied to a submitted user turn, with the capabilities it granted.
    ModeChanged {
        mode: ModeSelection,
        capabilities: CapabilitySet,
    },
    TodosReplaced {
        items: Vec<crate::session::TodoItem>,
    },
    MessageCommitted {
        message: Message,
    },
    /// Host-facing conversation status, excluded from model-visible history.
    Status {
        message: String,
    },
    ModelContext {
        context: ModelContext,
    },
    /// A provider call with exact ordered messages, independent of future state/configuration.
    ModelRequested {
        context: RecordSeq,
        /// The compaction whose message opens the history, when the agent has one.
        checkpoint: Option<RecordSeq>,
        /// History after the checkpoint is its retained messages, then the agent's
        /// later commits up to `through`.
        through: Option<MessageSeq>,
        /// Where full history resumes after an overflow. Between the opening exchange
        /// and this message only user, parent and assistant dialogue is sent.
        from: Option<MessageSeq>,
        /// Request-specific messages sent after history.
        tail: Vec<Message>,
        history_lifetime: HistoryLifetime,
    },
    /// A new attempt starts for an existing frozen logical request. This resets
    /// its live output in host projections without changing model history.
    ModelAttemptStarted(AttemptRef),
    ModelFailed {
        attempt: AttemptRef,
        failure: AttemptFailure,
    },
    /// An attempt ended without an outcome: cancelled, or open when the session stopped.
    ModelAttemptInterrupted(AttemptRef),
    ResponseCompleted {
        attempt: AttemptRef,
        /// The committed assistant message this response produced.
        message: MessageSeq,
        outcome: CompletedOutcome,
        /// How long each reasoning item of the message streamed, as its viewers saw it.
        reasoning: Vec<ReasoningSpan>,
    },
    Usage {
        request: RequestSeq,
        usage: Usage,
    },
    Compaction {
        checkpoint: CompactionCheckpoint,
    },
    CompactionFailed {
        failure: CompactionFailure,
        error: CompactionFault,
    },
    JobCreated {
        job: JobId,
        #[serde(flatten)]
        spec: Arc<JobSpec>,
        #[serde(skip_serializing_if = "Option::is_none")]
        recorded: Option<RecordedRun>,
    },
    JobStateChanged {
        job: JobId,
        state: JobTransition,
    },
    JobFinished {
        job: JobId,
        state: JobEnd,
        #[serde(skip_serializing_if = "Option::is_none")]
        diagnostic: Option<skyhook_tools::diagnostic::Diagnostic>,
        images: Vec<ImageRef>,
        /// What its result says of how it went.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<crate::job::Outcome>,
    },
    JobClaimed {
        job: JobId,
    },
    /// Cancellation was requested of a job something could restart, running or
    /// finished: once it has ended, only input to it does.
    JobCancelRequested {
        job: JobId,
    },
    /// The job's foreground holder let go of it; it goes on in the background.
    JobReleased {
        job: JobId,
    },
    /// The child's held answer went to its owner as a reply, its invocation going on.
    JobMessageReleased {
        job: JobId,
    },
    /// The job's outcome was delivered to its owner.
    JobInjected {
        job: JobId,
    },
    /// The child reply committed at `source` reached the owner in `notification`,
    /// or, with none, as the result a call read before a restart superseded it.
    JobMessageDelivered {
        job: JobId,
        source: MessageSeq,
        notification: Option<MessageSeq>,
    },
    /// The files the invocation of `job` running now may change on `target`, journaled
    /// as it launches: its finish journals them changed, unless its end proves them
    /// unchanged, however its process ended.
    JobChanging {
        job: JobId,
        target: TargetRef,
        changes: Vec<FileChange>,
    },
    /// Files `by` changed on `target`, journaled once the change is made: a job's
    /// with its finish, the host's and a viewer's after each operation.
    FilesChanged {
        by: ChangeAuthor,
        target: TargetRef,
        changes: Vec<FileChange>,
    },
}

impl EntryKind {
    pub fn is_activity(self) -> bool {
        !matches!(self, Self::AgentInterrupted)
    }

    /// Whether an agent's history fold reads this kind after its checkpoint's frontier.
    pub const fn history_folded(self) -> bool {
        matches!(
            self,
            Self::ModelRequested
                | Self::ResponseCompleted
                | Self::MessageCommitted
                | Self::ModeChanged
        )
    }
}

impl SessionEvent {
    /// Create a job whose invocation the session will run.
    pub fn job_created(job: JobId, spec: Arc<JobSpec>) -> Self {
        Self::JobCreated {
            job,
            spec,
            recorded: None,
        }
    }

    /// A usage report for `request`; none when the provider reported nothing, so a
    /// missing report never reads as a measured zero.
    #[must_use]
    pub fn usage(request: RequestSeq, usage: Usage) -> Option<Self> {
        (usage != Usage::default()).then_some(Self::Usage { request, usage })
    }

    /// Whether this record is the session's activity, as the session list orders
    /// by. Closing a session is not: it interrupts its agents.
    pub fn is_activity(&self) -> bool {
        self.kind().is_activity()
    }

    /// Changes to the files a viewer reads on the session's root. A named target
    /// can have the very same paths on a different machine.
    pub fn root_changes(&self) -> Option<&[FileChange]> {
        match self {
            Self::FilesChanged {
                target: TargetRef::Root,
                changes,
                ..
            } => Some(changes),
            _ => None,
        }
    }

    pub fn pins(&self) -> &[(skyhook_config::target::TargetName, u64)] {
        match self {
            Self::SessionStarted { targets, .. } | Self::TargetsUpserted { targets } => targets,
            _ => &[],
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
pub struct EventRecord {
    pub sequence: RecordSeq,
    pub timestamp_millis: i64,
    pub agent: AgentId,
    pub event: SessionEvent,
}

impl EventRecord {
    /// Whether it may give its session another title, `untitled` or not: a title set or
    /// cleared, or while it is untitled, the root's prompt with text, which an untitled
    /// session is named after.
    pub fn retitles(&self, untitled: bool) -> bool {
        match &self.event {
            SessionEvent::TitleSet { .. } | SessionEvent::TitleCleared => true,
            SessionEvent::MessageCommitted {
                message: Message::User(parts),
            } => {
                untitled
                    && self.agent.parent().is_none()
                    && (parts.iter()).any(|part| matches!(part, UserPart::Text { .. }))
            }
            _ => false,
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    macro_rules! minted {
        ($($name:ident),*) => {$(
            impl From<u64> for $name {
                fn from(sequence: u64) -> Self {
                    Self(sequence)
                }
            }
        )*};
    }
    minted!(RecordSeq, RequestSeq, MessageSeq);

    /// A context with no system prompt, tools or response schema.
    pub(in crate::session) fn context(
        purpose: ModelPurpose,
        profile: ProfileSnapshot,
    ) -> ModelContext {
        ModelContext {
            purpose,
            profile,
            system: Vec::new(),
            tools: Vec::new(),
            response_schema: None,
        }
    }

    /// A title set or cleared retitles a session; a prompt only while it is untitled, and
    /// only the root's with text in it.
    #[test]
    fn a_record_retitles_by_a_title_or_an_untitled_roots_prompt_with_text() {
        let root = AgentId::root(crate::identity::SessionId::from_bytes([3; 16]));
        let prompt = |agent: &AgentId, parts| EventRecord {
            sequence: RecordSeq(1),
            timestamp_millis: 0,
            agent: agent.clone(),
            event: SessionEvent::MessageCommitted {
                message: Message::User(parts),
            },
        };
        let text = || vec![UserPart::Text { text: "hi".into() }];
        let delivered = vec![UserPart::JobEvents { events: Vec::new() }];
        let cleared = EventRecord {
            event: SessionEvent::TitleCleared,
            ..prompt(&root, text())
        };
        let retitles = [
            cleared.retitles(false),
            prompt(&root, text()).retitles(true),
            prompt(&root, text()).retitles(false),
            prompt(&root.child(1), text()).retitles(true),
            prompt(&root, delivered).retitles(true),
        ];
        assert_eq!(retitles, [true, true, false, false, false]);
    }
}
