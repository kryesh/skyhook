//! A session's history read a page at a time, each page in one snapshot of the
//! journal. A host subscribes first (observes the session), then reads pages: a
//! page sees at least what the observation applied, so a host that places updates by
//! their ordinals (counted from the observation's `entries`) skips those a page holds
//! and misses none.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use super::TodoItem;
use super::{
    AgentDisplayState, EventRecord, Fact, Failure, Message, MessageSeq, ObservationSnapshot,
    RecordSeq, RequestRecord, RequestSeq, SessionEvent,
};
use crate::config::delegation::{DelegationName, ModelChoice};
use crate::config::mode::ModeName;
use crate::identity::AgentId;
use crate::job::{JobEnvelope, JobState, JobTransition};
use crate::provider::{
    model::ModelRef,
    protocol::{AssistantItem, Position, ReasoningSpan, ToolResult},
};
use crate::session::UserPart;
use crate::tool::policy::CapabilitySet;
use skyhook_base::job::JobId;
use skyhook_tools::target::ExecutionLocation;

/// Where a page of an ordered list starts. Keys bound a page and are never on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Page<K> {
    First,
    After(K),
    Before(K),
    Last,
}

/// A page in a column's order, ties in key order in the same direction.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SortedPage<C, B> {
    pub direction: crate::Direction,
    pub start: SortedStart<C, B>,
}

/// At either end the column is given. Between pages it is the column of the bound,
/// as the previous page read it, whatever the row has become since.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SortedStart<C, B> {
    First(C),
    After(B),
    Before(B),
    Last(C),
}

impl<C, B> SortedPage<C, B> {
    /// The page's starting key, for a window that places rows by key.
    pub fn keys<K>(&self, key: impl FnOnce(&B) -> K) -> Page<K> {
        match &self.start {
            SortedStart::First(_) => Page::First,
            SortedStart::After(at) => Page::After(key(at)),
            SortedStart::Before(at) => Page::Before(key(at)),
            SortedStart::Last(_) => Page::Last,
        }
    }
}

impl<K> Page<K> {
    /// A page by key, in the order the rows were made.
    pub(crate) fn ascending<C, B>(self, column: C, at: impl FnOnce(K) -> B) -> SortedPage<C, B> {
        let start = match self {
            Self::First => SortedStart::First(column),
            Self::After(key) => SortedStart::After(at(key)),
            Self::Before(key) => SortedStart::Before(at(key)),
            Self::Last => SortedStart::Last(column),
        };
        SortedPage {
            direction: crate::Direction::Ascending,
            start,
        }
    }
}

/// A request as a page holds it: its place in the journal and its row.
pub type RequestRow = (RequestSeq, RequestRecord);

/// Consecutive entries of one agent's transcript, in order.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct TranscriptPage<R = Arc<EventRecord>> {
    /// The ordinal of the first entry; where the page would start when it is empty.
    pub first: u64,
    pub records: Vec<R>,
    /// What presenting the records reads of the journal beyond them.
    pub facts: PageFacts,
}

/// A page for a conversation viewer. Unlike [`TranscriptPage`], this holds no
/// runtime history, request tails, tool messages or provider replay payloads.
/// Every ordinal has one record, shown or not.
pub type ConversationPage = TranscriptPage<ConversationRecord>;

/// What a conversation retains of one transcript ordinal. Requests and jobs
/// have their own rows. A job nested under a script is read with its parent.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum ConversationRecord {
    Position(RecordSeq),
    Request(RecordSeq),
    Job(RecordSeq, JobId),
    /// Saved replies omit provider replay state and calls already shown by jobs.
    Reply {
        sequence: RecordSeq,
        items: Arc<Vec<AssistantItem>>,
        first_admitted: Option<Position>,
    },
    Completed {
        sequence: RecordSeq,
        message: MessageSeq,
        at: i64,
        reasoning: Vec<ReasoningSpan>,
    },
    Entry(Arc<EventRecord>),
}

impl ConversationRecord {
    /// Project a live record without copying message content.
    pub fn project(record: &Arc<EventRecord>) -> Self {
        match Presented::of(record) {
            Presented::Position => Self::Position(record.sequence),
            Presented::Request => Self::Request(record.sequence),
            Presented::Job(job) => Self::Job(record.sequence, job),
            _ => Self::Entry(record.clone()),
        }
    }

    pub fn sequence(&self) -> RecordSeq {
        match self {
            Self::Position(at) | Self::Request(at) | Self::Job(at, _) => *at,
            Self::Reply { sequence, .. } | Self::Completed { sequence, .. } => *sequence,
            Self::Entry(record) => record.sequence,
        }
    }

    /// Present a saved page or a live update, borrowing the original content.
    pub fn presented(&self) -> Presented<'_> {
        match self {
            Self::Position(_) => Presented::Position,
            Self::Request(_) => Presented::Request,
            Self::Job(_, job) => Presented::Job(*job),
            Self::Reply {
                items,
                first_admitted,
                ..
            } => Presented::Assistant(Reply {
                items,
                first_admitted: *first_admitted,
            }),
            Self::Completed {
                message,
                reasoning,
                at,
                ..
            } => Presented::Completed {
                message: *message,
                reasoning,
                at: *at,
            },
            Self::Entry(entry) => Presented::of(entry),
        }
    }

    /// The jobs this row shows, including those named by notifications.
    pub fn shown(&self) -> impl Iterator<Item = JobId> {
        let (job, delivered) = match self {
            Self::Job(_, job) => (Some(*job), Vec::new()),
            Self::Entry(record) => (None, crate::shown(record)),
            _ => (None, Vec::new()),
        };
        job.into_iter().chain(delivered)
    }
}

/// The content of a conversation row, including timing for an earlier reply.
#[derive(Debug, PartialEq)]
pub enum Presented<'a> {
    Position,
    Request,
    User(&'a Arc<EventRecord>, &'a [UserPart]),
    Assistant(Reply<'a>),
    Job(JobId),
    Completed {
        message: MessageSeq,
        reasoning: &'a [ReasoningSpan],
        at: i64,
    },
    Compaction(&'a super::CompactionCheckpoint),
    Status(&'a str),
    AgentFailed(&'a super::Failure, i64),
    CompactionFailed(&'a super::CompactionFault),
}

impl<'a> Presented<'a> {
    fn of(entry: &'a Arc<EventRecord>) -> Self {
        match &entry.event {
            SessionEvent::ModelRequested { .. } => Self::Request,
            SessionEvent::JobCreated { job, spec, .. } if !spec.nests() => Self::Job(*job),
            SessionEvent::MessageCommitted {
                message: Message::User(parts),
            } => Self::User(entry, parts),
            SessionEvent::MessageCommitted {
                message: Message::Assistant(items),
            } => Self::Assistant(Reply {
                items,
                first_admitted: None,
            }),
            SessionEvent::ResponseCompleted {
                message, reasoning, ..
            } => Self::Completed {
                message: *message,
                reasoning,
                at: entry.timestamp_millis,
            },
            SessionEvent::Compaction { checkpoint } => Self::Compaction(checkpoint),
            SessionEvent::Status { message } => Self::Status(message),
            SessionEvent::AgentFailed { failure } => {
                Self::AgentFailed(failure, entry.timestamp_millis)
            }
            SessionEvent::CompactionFailed { error, .. } => Self::CompactionFailed(error),
            _ => Self::Position,
        }
    }
}

/// An admitted call still counts as a call and can still lead a reply, even
/// though its row now belongs to its job.
#[derive(Debug, PartialEq)]
pub struct Reply<'a> {
    pub items: &'a [AssistantItem],
    first_admitted: Option<Position>,
}

impl<'a> Reply<'a> {
    pub fn answers(&self) -> bool {
        self.first_admitted.is_none() && !self.items.iter().any(|item| item.call().is_some())
    }

    /// The first item, unless omitted.
    pub fn first(&self) -> Option<&'a AssistantItem> {
        let first = self.items.first()?;
        self.first_admitted
            .is_none_or(|at| at > first.position())
            .then_some(first)
    }
}

/// What presenting a page's records reads beyond them, keyed by the records it
/// concerns, as the journal leaves it when the page is read. The updates after the
/// read extend it through [`PageFacts::observe`] for history, or
/// [`PageFacts::observe_conversation`] for conversation pages.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PageFacts {
    /// Requests made, answered or superseded here, and any earlier request whose
    /// latest phase began on this page.
    pub requests: BTreeMap<RequestSeq, RequestRecord>,
    /// Each assistant message's request, and when the turn it answers began.
    pub answers: HashMap<MessageSeq, Answer>,
    /// Results for calls made on this page, and results on this page answering
    /// earlier calls without jobs, by assistant message and call id. On a
    /// [`ConversationPage`], excludes all calls with jobs.
    pub results: HashMap<(MessageSeq, String), ToolResult>,
    /// The calls its assistant messages made that started a job, whose card shows them.
    /// A [`ConversationPage`] also includes earlier calls admitted on this page.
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
    /// Merge an overlapping page with the facts already observed. A request
    /// can have moved while the read was in flight; the other facts are final.
    pub fn merge(&mut self, page: Self) {
        for (key, row) in page.requests {
            if self
                .requests
                .get(&key)
                .is_none_or(|held| held.phased < row.phased)
            {
                self.requests.insert(key, row);
            }
        }
        self.answers.extend(page.answers);
        self.results.extend(page.results);
        self.admitted.extend(page.admitted);
        self.reported.extend(page.reported);
    }

    /// Merge a [`ConversationPage`]. An admission can arrive after the answer
    /// when the page covers a gap in the updates, or was still in flight.
    pub fn merge_conversation(&mut self, mut page: Self) {
        page.results.retain(|call, _| !self.admitted.contains(call));
        for call in &page.admitted {
            self.results.remove(call);
        }
        self.merge(page);
    }

    /// Like [`Self::observe`], but leave admitted calls to their job cards.
    pub fn observe_conversation(
        &mut self,
        record: &EventRecord,
        fact: Option<Fact>,
        turn: Option<i64>,
        holds: impl Fn(RecordSeq) -> bool,
    ) -> Option<(MessageSeq, String)> {
        self.fold(record, fact, turn, holds, false)
    }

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
        self.fold(record, fact, turn, holds, true)
    }

    fn fold(
        &mut self,
        record: &EventRecord,
        fact: Option<Fact>,
        turn: Option<i64>,
        holds: impl Fn(RecordSeq) -> bool,
        historical: bool,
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
                if !historical && self.admitted.contains(&call) {
                    return None;
                }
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

/// Every agent's outline as a read of them left it, and as each record folded after moves
/// it. A front end reads the outlines after it subscribes, so what it was sent meanwhile
/// holds records the read already covers: one of those folds nothing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Outlines {
    /// The newest record the read covers.
    through: RecordSeq,
    agents: BTreeMap<AgentId, AgentOutline>,
}

/// What folding a record the read did not cover did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Folded {
    /// It started its agent, whose outline is now the one its start gives.
    Started,
    /// It moved its agent's outline, where one is held, as it moves one.
    Later,
}

impl Outlines {
    /// The outlines `page` read.
    pub fn read(page: AgentsPage) -> Self {
        let agents = (page.agents.into_iter())
            .map(|summary| (summary.agent, summary.outline))
            .collect();
        Self {
            through: page.through,
            agents,
        }
    }

    /// The newest record the read covers.
    pub fn through(&self) -> RecordSeq {
        self.through
    }

    pub fn get(&self, agent: &AgentId) -> Option<&AgentOutline> {
        self.agents.get(agent)
    }

    /// Each agent's outline, in the order of their ids.
    pub fn iter(&self) -> impl Iterator<Item = (&AgentId, &AgentOutline)> {
        self.agents.iter()
    }

    /// The child the job `job` runs, once the session has started it.
    pub fn child(&self, job: JobId) -> Option<(&AgentId, &AgentOutline)> {
        self.iter()
            .find(|(_, outline)| outline.owner_job == Some(job))
    }

    /// What a person is shown beside the error of the job `job`, now `state`, that ran a
    /// child: the provider failure that failed it, which that error tells the parent's
    /// model by class alone. Any other failure is told there in full.
    pub fn untold(&self, job: JobId, state: JobState) -> Option<&Failure> {
        if state != JobState::Failed {
            return None;
        }
        let (_, outline) = self.child(job)?;
        (outline.failure.as_ref()).filter(|failure| matches!(failure, Failure::Provider(..)))
    }

    /// The job `job`, an agent's owner, as the newer of how `read` holds it (the owners read
    /// with these outlines, and what the session let go of since) and how `live` holds it.
    /// The read is the newer until the live slice has applied every record the read covers;
    /// from then on, the slice is.
    pub fn owner<'a>(
        &self,
        live: &'a ObservationSnapshot,
        read: &'a HashMap<JobId, JobEnvelope>,
        job: &JobId,
    ) -> Option<&'a JobEnvelope> {
        let (held, read) = (live.jobs.get(job), read.get(job));
        match live.applied >= self.through {
            true => held.or(read),
            false => read.or(held),
        }
    }

    /// Fold `record`: none where the read already covers it.
    pub fn fold(&mut self, record: &EventRecord) -> Option<Folded> {
        if record.sequence <= self.through {
            return None;
        }
        // The parent journals the restart, which can fail before the child asks again.
        if let SessionEvent::JobStateChanged {
            job,
            state: JobTransition::Running,
        } = record.event
            && let Some(child) = self
                .agents
                .values_mut()
                .find(|agent| agent.owner_job == Some(job))
        {
            child.failure = None;
        }
        let held = self.agents.get_mut(&record.agent);
        match AgentOutline::fold(held, &record.event) {
            Some(started) => {
                self.agents.insert(record.agent.clone(), started);
                Some(Folded::Started)
            }
            None => Some(Folded::Later),
        }
    }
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
/// in, the delegation it is offered, what it may do, where, for which job, what it was
/// asked, its todos and how its work failed, as its start, its first user message and its
/// latest model change, mode change, todos (a replacement or a checkpoint) and outcome
/// leave them.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AgentOutline {
    pub model: ModelRef,
    /// The delegation it is offered for its children: none on a model alone.
    pub delegation: Option<DelegationName>,
    /// The mode it runs in, when it has one.
    pub mode: Option<ModeName>,
    pub capabilities: CapabilitySet,
    /// The target it runs on and its workspace there.
    pub location: ExecutionLocation,
    pub owner_job: Option<JobId>,
    /// The text of the first message it was given with text, once it was given one: a
    /// child's brief, the root's first prompt.
    pub brief: Option<String>,
    pub todos: Vec<TodoItem>,
    /// Why its work failed, until it asks again, completes or its owner job restarts.
    pub failure: Option<Failure>,
}

impl AgentOutline {
    /// The outline an agent's start gives it, if `event` is one.
    pub fn started(event: &SessionEvent) -> Option<Self> {
        let SessionEvent::AgentStarted {
            owner_job,
            profile,
            mode,
            delegation,
            capabilities,
            location,
            ..
        } = event
        else {
            return None;
        };
        Some(Self {
            model: profile.name.clone(),
            delegation: delegation.as_ref().map(|offered| offered.name.clone()),
            mode: mode.as_ref().map(|mode| mode.name.clone()),
            capabilities: capabilities.clone(),
            location: location.clone(),
            owner_job: *owner_job,
            brief: None,
            todos: Vec::new(),
            failure: None,
        })
    }

    /// Fold `event`, a later record of the agent's own.
    fn apply(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::ModelChanged {
                profile,
                delegation,
            } => {
                self.model = profile.name.clone();
                self.delegation = delegation.as_ref().map(|offered| offered.name.clone());
            }
            SessionEvent::ModeChanged { mode, capabilities } => {
                self.mode = Some(mode.name.clone());
                self.capabilities.clone_from(capabilities);
            }
            SessionEvent::TodosReplaced { items } => self.todos.clone_from(items),
            SessionEvent::Compaction { checkpoint } => self.todos.clone_from(&checkpoint.todos),
            SessionEvent::AgentFailed { failure } => self.failure = Some(failure.clone()),
            SessionEvent::ModelRequested { .. } | SessionEvent::AgentCompleted => {
                self.failure = None;
            }
            SessionEvent::MessageCommitted {
                message: Message::User(parts),
            } if self.brief.is_none() => {
                let texts: Vec<_> = (parts.iter())
                    .filter_map(|part| match part {
                        UserPart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                self.brief = (!texts.is_empty()).then(|| texts.join("\n\n"));
            }
            _ => {}
        }
    }

    /// Why it failed, where its row shows it so as `state`: one interrupted or cancelled
    /// since says that alone.
    pub fn failed(&self, state: AgentDisplayState) -> Option<&Failure> {
        (self.failure.as_ref()).filter(|_| state == AgentDisplayState::Job(JobState::Failed))
    }

    /// The recorded selection, independent of whether it is still available.
    pub fn choice(&self) -> ModelChoice {
        match &self.delegation {
            Some(name) => ModelChoice::Delegation(name.clone()),
            None => ModelChoice::Model(self.model.clone()),
        }
    }

    pub fn mode_status(&self, catalog: &crate::Catalog) -> crate::ModeStatus {
        self.mode.as_ref().map_or(crate::ModeStatus::Ready, |mode| {
            catalog.mode_status(mode, Some(&self.capabilities))
        })
    }

    /// Fold `event`, one of the agent's own records, into the outline `held`: answers the
    /// outline it gives where it starts the agent, and otherwise moves the one held.
    pub fn fold(held: Option<&mut Self>, event: &SessionEvent) -> Option<Self> {
        let started = Self::started(event);
        if let (None, Some(held)) = (&started, held) {
            held.apply(event);
        }
        started
    }

    /// The outline an agent's `records`, in order, leave it with: none without its start.
    pub fn folded<'a>(records: impl IntoIterator<Item = &'a EventRecord>) -> Option<Self> {
        let mut outline = None;
        for record in records {
            if let Some(started) = Self::fold(outline.as_mut(), &record.event) {
                outline = Some(started);
            }
        }
        outline
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::SessionId;
    use crate::session::tests::{profile, record};

    /// An owner job read with the outlines stands over the live slice's until the slice has
    /// applied every record the read covers, and the slice's after; either stands alone.
    #[test]
    fn an_owner_read_stands_until_the_live_slice_catches_up() {
        let session = SessionId::from_bytes([1; 16]);
        let job = JobId::new(1).unwrap();
        let envelope = |state| JobEnvelope {
            id: job,
            agent: AgentId::root(session),
            spec: Arc::new(crate::job::tests::spec("agent")),
            invocation: Default::default(),
            timing: Default::default(),
            state,
            images: Vec::new(),
            outcome: None,
            diagnostic: None,
            resumable: false,
            moved: None,
        };
        let outlines = Outlines {
            through: RecordSeq::new(5),
            agents: BTreeMap::new(),
        };
        let read = HashMap::from([(job, envelope(crate::job::JobState::Completed))]);
        let mut live = ObservationSnapshot::default();
        live.jobs
            .insert(job, envelope(crate::job::JobState::Running));
        let state = |live: &ObservationSnapshot, read| {
            outlines.owner(live, read, &job).map(|job| job.state)
        };
        assert_eq!(state(&live, &read), Some(crate::job::JobState::Completed));
        live.applied = RecordSeq::new(5);
        assert_eq!(state(&live, &read), Some(crate::job::JobState::Running));
        let unread = HashMap::new();
        assert_eq!(state(&live, &unread), Some(crate::job::JobState::Running));
        live.jobs.clear();
        assert_eq!(state(&live, &read), Some(crate::job::JobState::Completed));
    }

    /// An outline keeps where its agent's start placed it, and takes the text of the
    /// first message it was given as its brief, whatever it was given after.
    #[test]
    fn an_outline_keeps_the_starts_workspace_and_takes_the_first_message_as_its_brief() {
        let agent = AgentId::root(SessionId::from_bytes([3; 16]));
        let location = ExecutionLocation::root("/work".into());
        let started = SessionEvent::AgentStarted {
            owner_job: None,
            profile: profile(),
            available_depth: 0,
            mode: None,
            delegation: None,
            capabilities: CapabilitySet::empty(),
            location: location.clone(),
        };
        let told = |text: &str| SessionEvent::MessageCommitted {
            message: Message::User(vec![UserPart::Text { text: text.into() }]),
        };
        let records = [started, told("find the bug"), told("and fix it")];
        let records: Vec<_> = (records.into_iter().enumerate())
            .map(|(at, event)| record(&agent, at as u64 + 1, event))
            .collect();
        let outline = AgentOutline::folded(records.iter().map(|record| &**record)).unwrap();
        assert_eq!(outline.location, location);
        assert_eq!(outline.brief.as_deref(), Some("find the bug"));
    }

    /// A row shows a failure only where its job stands failed, and a parent's card only
    /// where the job's own error leaves it out.
    #[test]
    fn a_failure_shows_while_its_agent_and_job_stand_failed() {
        use crate::provider::ProviderErrorKind;
        let agent = AgentId::root(SessionId::from_bytes([3; 16])).child(1);
        let job = JobId::new(1).unwrap();
        let mut at = 0;
        let mut outlines = Outlines::default();
        let mut fold = |outlines: &mut Outlines, event| {
            at += 1;
            outlines.fold(&record(&agent, at, event));
        };
        let started = SessionEvent::AgentStarted {
            owner_job: Some(job),
            profile: profile(),
            available_depth: 0,
            mode: None,
            delegation: None,
            capabilities: CapabilitySet::empty(),
            location: ExecutionLocation::root("/work".into()),
        };
        fold(&mut outlines, started);
        let limited = Failure::Provider("slow down".into(), ProviderErrorKind::RateLimited);
        for (failure, untold) in [(Failure::OutputLimit, false), (limited, true)] {
            let failed = SessionEvent::AgentFailed {
                failure: failure.clone(),
            };
            fold(&mut outlines, failed);
            let shown = |state| {
                let row = outlines.get(&agent).unwrap();
                let row = row.failed(AgentDisplayState::Job(state));
                (row, outlines.untold(job, state))
            };
            let told = untold.then_some(&failure);
            assert_eq!(shown(JobState::Failed), (Some(&failure), told));
            assert_eq!(shown(JobState::Interrupted), (None, None));
        }
        let requested = SessionEvent::ModelRequested {
            context: RecordSeq::new(1),
            checkpoint: None,
            through: None,
            from: None,
            tail: Vec::new(),
            history_lifetime: Default::default(),
        };
        fold(&mut outlines, requested);
        assert_eq!(outlines.get(&agent).unwrap().failure, None);
    }

    /// Outlines read through a record fold only what comes after it: a record the read
    /// covers, sent before the read was made, moves nothing, and a later one, or a later
    /// start, does.
    #[test]
    fn outlines_fold_only_the_records_after_their_read() {
        let agent = AgentId::root(SessionId::from_bytes([3; 16]));
        let started = SessionEvent::AgentStarted {
            owner_job: None,
            profile: profile(),
            available_depth: 0,
            mode: None,
            delegation: None,
            capabilities: CapabilitySet::empty(),
            location: ExecutionLocation::root("/work".into()),
        };
        let item = |text: &str| TodoItem {
            text: text.parse().unwrap(),
            status: crate::session::TodoStatus::Pending,
        };
        let todos = |text: &str| SessionEvent::TodosReplaced {
            items: vec![item(text)],
        };
        let mut read = AgentOutline::started(&started).unwrap();
        read.apply(&todos("read"));
        let mut outlines = Outlines::read(AgentsPage {
            through: RecordSeq::new(2),
            agents: vec![AgentSummary {
                agent: agent.clone(),
                outline: read.clone(),
                finished: None,
                turn: None,
            }],
        });
        let todos_of = |outlines: &Outlines| outlines.get(&agent).unwrap().todos.clone();
        assert_eq!(outlines.fold(&record(&agent, 1, todos("before"))), None);
        assert_eq!(outlines.fold(&record(&agent, 2, started.clone())), None);
        assert_eq!(todos_of(&outlines), read.todos);
        let later = Some(Folded::Later);
        assert_eq!(outlines.fold(&record(&agent, 3, todos("after"))), later);
        assert_eq!(todos_of(&outlines), [item("after")]);
        let again = Some(Folded::Started);
        assert_eq!(outlines.fold(&record(&agent, 4, started)), again);
        assert!(todos_of(&outlines).is_empty());
    }
}
