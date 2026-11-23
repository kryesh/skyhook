//! A session's history read a page at a time, each page in one snapshot of the
//! journal. A host subscribes first (observes the session), then reads pages: a
//! page sees at least what the observation applied, so a host that places updates by
//! their ordinals (counted from the observation's `entries`) skips those a page holds
//! and misses none.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use super::TodoItem;
use super::{
    EventRecord, Fact, Message, MessageSeq, RecordSeq, RequestRecord, RequestSeq, SessionEvent,
};
use crate::config::mode::ModeName;
use crate::identity::AgentId;
use crate::provider::{model::ModelRef, protocol::ToolResult};
use crate::tool::policy::CapabilitySet;
use skyhook_config::target::TargetRef;
use skyhook_worker::job::JobId;

/// Where a page of an ordered list starts. Keys bound a page and are never on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Page<K> {
    First,
    After(K),
    Before(K),
    Last,
}

/// Consecutive entries of one agent's transcript, in order.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct TranscriptPage {
    /// The ordinal of the first entry; where the page would start when it is empty.
    pub first: u64,
    pub records: Vec<Arc<EventRecord>>,
    /// What presenting the records reads of the journal beyond them.
    pub facts: PageFacts,
}

/// What presenting a page's records reads beyond them, keyed by the records it
/// concerns, as the journal leaves it when the page is read. The updates after the
/// read extend it through [`PageFacts::observe`].
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PageFacts {
    /// The requests its records make or answer, as their rows hold them.
    pub requests: BTreeMap<RequestSeq, RequestRecord>,
    /// Each assistant message's request, and when the turn it answers began.
    pub answers: HashMap<MessageSeq, Answer>,
    /// The result that answered each call its assistant messages made, by message and
    /// call id.
    pub results: HashMap<(MessageSeq, String), ToolResult>,
    /// The calls its assistant messages made that started a job, whose card shows them.
    pub admitted: HashSet<(MessageSeq, String)>,
    /// Its failed turns that ended on a request's failure, whose card reports them.
    pub reported: HashSet<RecordSeq>,
}

/// The request an assistant message committed under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Answer {
    pub request: RequestSeq,
    /// When the turn it answers began (epoch milliseconds), if one was open.
    pub turn: Option<i64>,
}

impl PageFacts {
    /// Fold an update's record, which the live slice decided `fact` of (see
    /// [`Applied`](crate::session::Applied)), its agent's open turn having begun at
    /// `turn`, into what presenting the records `holds` holds reads. Returns the call
    /// it answered or admitted.
    pub fn observe(
        &mut self,
        record: &EventRecord,
        fact: Option<Fact>,
        turn: Option<i64>,
        holds: impl Fn(RecordSeq) -> bool,
    ) -> Option<(MessageSeq, String)> {
        let at = record.sequence;
        match (&record.event, fact) {
            (SessionEvent::MessageCommitted { .. }, Some(Fact::Answers(request))) if holds(at) => {
                self.answers.insert(at.message(), Answer { request, turn });
                None
            }
            (
                SessionEvent::MessageCommitted {
                    message: Message::Tool(result),
                },
                Some(Fact::Answered(message)),
            ) if holds(message.into()) => {
                let call = (message, result.call_id.clone());
                self.results.insert(call.clone(), result.clone());
                Some(call)
            }
            (SessionEvent::JobCreated { spec, .. }, _)
                if let Some(origin) = &spec.origin
                    && holds(origin.message.into()) =>
            {
                let call = (origin.message, origin.call_id.clone());
                self.admitted.insert(call.clone());
                Some(call)
            }
            (SessionEvent::AgentFailed { .. }, Some(Fact::EndedOn)) if holds(at) => {
                self.reported.insert(at);
                None
            }
            _ => None,
        }
    }
}

/// Every agent the session started, each as the records that say what a host shows
/// of it, read through `through`.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct AgentsPage {
    pub through: RecordSeq,
    pub agents: Vec<AgentSummary>,
}

/// One agent as the whole journal leaves it.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct AgentSummary {
    pub agent: AgentId,
    pub outline: AgentOutline,
    /// When its latest finished turn began and ended (epoch milliseconds).
    pub finished: Option<(i64, i64)>,
    /// When its open turn began, if one is.
    pub turn: Option<i64>,
}

/// What a host shows of an agent beside its conversation: the model and mode it runs
/// in, what it may do, where, for which job, and its todos, as its start and its
/// latest model change, mode change and todos (a replacement or a checkpoint) leave
/// them.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AgentOutline {
    pub model: ModelRef,
    /// The mode it runs in, when it has one.
    pub mode: Option<ModeName>,
    pub capabilities: CapabilitySet,
    pub target: TargetRef,
    pub owner_job: Option<JobId>,
    pub todos: Vec<TodoItem>,
}

impl AgentOutline {
    /// The outline an agent's start gives it, if `event` is one.
    pub fn started(event: &SessionEvent) -> Option<Self> {
        let SessionEvent::AgentStarted {
            owner_job,
            profile,
            mode,
            capabilities,
            location,
            ..
        } = event
        else {
            return None;
        };
        Some(Self {
            model: profile.name.clone(),
            mode: mode.as_ref().map(|mode| mode.name.clone()),
            capabilities: capabilities.clone(),
            target: location.target.clone(),
            owner_job: *owner_job,
            todos: Vec::new(),
        })
    }

    /// Fold `event`, a later record of the agent's own.
    pub fn apply(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::ModelChanged { profile } => self.model = profile.name.clone(),
            SessionEvent::ModeChanged { mode, capabilities } => {
                self.mode = Some(mode.name.clone());
                self.capabilities.clone_from(capabilities);
            }
            SessionEvent::TodosReplaced { items } => self.todos.clone_from(items),
            SessionEvent::Compaction { checkpoint } => self.todos.clone_from(&checkpoint.todos),
            _ => {}
        }
    }

    /// The outline an agent's `records`, in order, leave it with: none without its start.
    pub fn folded<'a>(records: impl IntoIterator<Item = &'a EventRecord>) -> Option<Self> {
        let mut outline = None;
        for record in records {
            match (&mut outline, Self::started(&record.event)) {
                (_, Some(started)) => outline = Some(started),
                (Some(outline), None) => outline.apply(&record.event),
                (None, None) => {}
            }
        }
        outline
    }
}
