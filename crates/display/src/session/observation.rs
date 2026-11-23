//! Observation: the live part of a session and the updates after it, which
//! share an atomic revision boundary.
use crate::identity::AgentId;
use crate::interaction::{ApprovalMode, Asked, PromptId};
use crate::mcp::McpServerStatus;
use crate::updates::{Change, Growth, Missed};
use crate::{
    job::{JobEnvelope, JobState},
    provider::protocol::{LiveBlock, LiveResponse, Step, UsageTotals},
    session::{
        EventRecord, Fact, MessageSeq, ModelPurpose, RecordSeq, RequestRecord, RequestSeq,
        ResidentLedger, SessionEvent, SessionPhase, TurnFailure, requests::Folded,
    },
};
use skyhook_worker::job::JobId;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AgentActivity {
    Idle,
    Working,
    Reconnecting {
        attempt: u64,
    },
    Tools,
    WaitingChildren,
    Compacting,
    /// The turn ended without an answer and can be continued.
    Stopped(TurnFailure),
}

impl AgentActivity {
    /// Whether the agent is mid-turn.
    pub fn is_busy(&self) -> bool {
        !matches!(self, Self::Idle | Self::Stopped(_))
    }

    /// Whether the last turn can be continued.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Stopped(_))
    }
}

/// An agent's activity and when it last started or stopped being busy (epoch
/// milliseconds): its turn start while busy, its turn end otherwise; what is queued
/// for its next request boundary, and whether a stop holds that for `continue` or a
/// new prompt: the root's, while its own turn is stopped or a link an interrupt kept
/// is held at any depth.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObservedActivity {
    pub state: AgentActivity,
    pub since: i64,
    pub queued: Vec<QueuedRow>,
    pub held: bool,
}

impl ObservedActivity {
    /// The rows a stop holds for `continue` or a new prompt.
    pub fn held_rows(&self) -> &[QueuedRow] {
        match self.held {
            true => &self.queued,
            false => &[],
        }
    }

    pub fn holds(&self) -> bool {
        !self.held_rows().is_empty()
    }
}

/// A message queued for an agent's next request boundary, as any viewer sees it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueuedRow {
    pub id: crate::agent::RowId,
    pub text: String,
    pub attachments: usize,
    pub model: Option<crate::provider::model::ModelRef>,
    pub mode: Option<crate::config::mode::ModeName>,
    /// A request boundary is taking it: it can no longer be taken back.
    pub claimed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContextUsage {
    pub tokens: u64,
    pub capacity: u64,
}

/// Each agent's context as its last committed response reported it, at the capacity of
/// that request's model, until a checkpoint replaces the agent's history: a fold of the
/// journal.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ContextGauge {
    usage: HashMap<AgentId, ContextUsage>,
}

impl ContextGauge {
    pub fn get(&self, agent: &AgentId) -> Option<&ContextUsage> {
        self.usage.get(agent)
    }

    /// The gauge of each agent's `gauged` request.
    pub fn opened(gauged: &[(RequestSeq, RequestRecord)]) -> Self {
        let usage = gauged.iter().filter_map(|(_, request)| {
            let tokens = request.phase.completed_usage()?.occupancy()?;
            Some((request.agent.clone(), ContextUsage::of(request, tokens)))
        });
        Self {
            usage: usage.collect(),
        }
    }

    /// Fold what a record of `agent` read of its gauge.
    fn fold(&mut self, agent: &AgentId, gauge: Option<Option<ContextUsage>>) {
        match gauge {
            Some(Some(usage)) => drop(self.usage.insert(agent.clone(), usage)),
            Some(None) => drop(self.usage.remove(agent)),
            None => {}
        }
    }
}

impl ContextUsage {
    /// `tokens` of `request`'s model's context.
    fn of(request: &RequestRecord, tokens: u64) -> Self {
        let capacity = request.profile.profile.max_context.get();
        Self { tokens, capacity }
    }
}

/// How a request's response settled, keyed by the journal sequence it produced.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Settlement {
    /// The assistant message committed at this sequence.
    Committed(MessageSeq),
    /// Nothing committed.
    Failed(TurnFailure),
}

/// One request's response as observers see it: provisional blocks while it streams,
/// the final provisional view once it has ended, then how it settled until its
/// commit replaces it.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ObservedResponse {
    Streaming(LiveResponse),
    Ended(Vec<LiveBlock>),
    Settled {
        blocks: Vec<LiveBlock>,
        how: Settlement,
    },
}

impl Default for ObservedResponse {
    fn default() -> Self {
        Self::Streaming(LiveResponse::default())
    }
}

impl ObservedResponse {
    /// Blocks in arrival order.
    pub fn blocks(&self) -> &[LiveBlock] {
        match self {
            Self::Streaming(live) => live.blocks(),
            Self::Ended(blocks) | Self::Settled { blocks, .. } => blocks,
        }
    }

    /// Whether `block` is the one still being streamed.
    pub fn streaming(&self, block: &LiveBlock) -> bool {
        matches!(self, Self::Streaming(live) if live.current() == Some(&block.block))
    }

    pub fn settlement(&self) -> Option<&Settlement> {
        match self {
            Self::Settled { how, .. } => Some(how),
            Self::Streaming(_) | Self::Ended(_) => None,
        }
    }

    /// Whether the response settled without becoming a complete answer.
    pub fn incomplete(&self) -> bool {
        matches!(self.settlement(), Some(Settlement::Failed(_)))
    }

    /// Fold what streamed into it, as a whole copy read since would hold it; none
    /// where the growth was not cut from this copy.
    fn grow(&mut self, growth: Growth) -> Option<()> {
        match self {
            Self::Streaming(live) => live.grow(growth),
            Self::Ended(blocks) | Self::Settled { blocks, .. } => growth.extend(blocks).map(drop),
        }
    }

    fn settle(&mut self, how: Settlement) {
        let blocks = match std::mem::take(self) {
            Self::Streaming(live) => live.blocks().to_vec(),
            Self::Ended(blocks) | Self::Settled { blocks, .. } => blocks,
        };
        *self = Self::Settled { blocks, how };
    }

    fn interrupt(&mut self) {
        if self.settlement().is_none() {
            self.settle(Settlement::Failed(TurnFailure::Interrupted));
        }
    }
}

/// The live part of a session: what its work can still change without being
/// addressed, bounded by that work rather than by its history. History is read in
/// pages, from the journal the host keeps.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ObservationSnapshot {
    /// Where the session is in its life. Once its work stops, as a crash stops
    /// it, every turn, request, response and job it left going reads as
    /// interrupted at its last activity, as reopening settles them.
    pub phase: SessionPhase,
    pub revision: u64,
    /// The newest record the slice folds. Every later record arrives as an update.
    pub applied: RecordSeq,
    /// When the newest record that is the session's activity was journaled.
    pub last_activity: Option<i64>,
    /// Each agent's newest request, whatever its phase.
    pub requests: ResidentLedger,
    /// The jobs the session holds, as the updates leave them.
    pub jobs: BTreeMap<JobId, JobEnvelope>,
    pub activity: HashMap<AgentId, ObservedActivity>,
    pub views: Views,
    /// The usage each agent's requests reported.
    pub usage: BTreeMap<AgentId, UsageTotals>,
    /// What each MCP server the session gets came to on its root.
    pub mcp: BTreeMap<String, McpServerStatus>,
    /// What starting the session warned of: its configuration, instructions, skills
    /// and connections, never part of any agent's context.
    pub warnings: Vec<String>,
}

/// What observers fold from each committed record beside the record itself and the
/// requests it moved, and what the session asks whoever attends it.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Views {
    pub responses: HashMap<(AgentId, RequestSeq), ObservedResponse>,
    pub context: ContextGauge,
    /// How many entries each agent's transcript holds, for every agent the session
    /// started: the ordinal its next entry takes.
    pub entries: BTreeMap<AgentId, u64>,
    /// The prompts the session asks and nobody has answered, in the order asked.
    pub prompts: BTreeMap<PromptId, Arc<Asked>>,
    /// The approval mode its viewers switch; none where no viewer switches one.
    pub approvals: Option<ApprovalMode>,
}

type Responses = HashMap<(AgentId, RequestSeq), ObservedResponse>;

/// What folding a record into the views reads of the requests as it leaves them, so
/// the fold can wait for the record's commit.
pub struct ViewRead {
    gauge: Option<Option<ContextUsage>>,
    /// The record requests a response of its agent's own.
    agent_request: bool,
}

/// The jobs and requests an update read as interrupted because the session's
/// work stopped, which no update of their own reports.
#[derive(Debug, Default)]
pub struct StoppedReading {
    pub jobs: Vec<JobId>,
    pub requests: Vec<RequestSeq>,
}

/// What folding an update changed beyond what the update carries.
#[derive(Debug, Default)]
pub struct Applied {
    /// The ordinal its record took in its agent's transcript: none for an update that
    /// is not a record, or a record the slice already folds.
    pub entry: Option<u64>,
    pub stopped: StoppedReading,
    /// The requests its record changed.
    pub requests: Vec<RequestSeq>,
    /// The request of its agent that a newer one replaced, as it left it: the slice
    /// holds each agent's newest request only.
    pub superseded: Option<(RequestSeq, RequestRecord)>,
    /// What the fold decided of its record that presenting it reads.
    pub fact: Option<Fact>,
    /// The jobs the session let go of, as they left them.
    pub unheld: Vec<JobEnvelope>,
}

impl ObservationSnapshot {
    /// Whether any job the session holds has yet to end.
    pub fn open_jobs(&self) -> bool {
        self.jobs.values().any(|job| !job.state.is_terminal())
    }

    /// Whether continuing the session has something to try again: a turn that stopped
    /// short of its answer, prompts held for it, or a job it would restart.
    pub fn continuable(&self) -> bool {
        (self.activity.values()).any(|activity| activity.state.is_retryable() || activity.holds())
            || self.jobs.values().any(JobEnvelope::retryable)
    }

    /// Fold `update`, once and in revision order.
    pub fn apply(&mut self, update: ObservedEvent) -> Applied {
        if update.revision <= self.revision {
            return Applied::default();
        }
        self.revision = update.revision;
        let mut applied = match update.event {
            RuntimeEvent::Record(record) => self.record(&record),
            RuntimeEvent::Job(job) => {
                self.jobs.insert(job.id, *job);
                Applied::default()
            }
            RuntimeEvent::JobsUnheld(jobs) => Applied {
                unheld: (jobs.iter())
                    .filter_map(|job| self.jobs.remove(job))
                    .collect(),
                ..Applied::default()
            },
            RuntimeEvent::Phase(phase) => {
                self.phase = phase;
                Applied::default()
            }
            RuntimeEvent::Prepared { mcp, warnings } => {
                (self.mcp, self.warnings) = (mcp, warnings);
                Applied::default()
            }
            event => {
                let applied = self.applied;
                let committed = |sequence: RecordSeq| sequence <= applied;
                live(&mut self.views, Some(&mut self.activity), committed, event);
                Applied::default()
            }
        };
        applied.stopped = self.read_phase();
        applied
    }

    /// Fold how `agent`'s response to `request` changed as it streamed. The read may
    /// run ahead of updates still to come, which fold after it. A growth that does not
    /// fit the copy held is a stream out of step, which the copy follows no more, as
    /// updates lost do: observe the session again.
    pub fn streamed(
        &mut self,
        agent: AgentId,
        request: RequestSeq,
        change: Change,
    ) -> Result<(), Missed> {
        match change {
            Change::Whole(mut response) => {
                if !self.phase.runs() {
                    response.interrupt();
                }
                self.views.responses.insert((agent, request), response);
                Ok(())
            }
            Change::Grew(growth) => (self.views.responses.get_mut(&(agent, request)))
                .and_then(|response| response.grow(growth))
                .ok_or(Missed::Lagged),
        }
    }

    /// Fold `record`: what it changed, nothing for one the slice already folds.
    fn record(&mut self, record: &EventRecord) -> Applied {
        // What the slice already folds, a read of the journal may deliver again.
        if record.sequence <= self.applied {
            return Applied::default();
        }
        self.applied = record.sequence;
        if record.event.is_activity() {
            self.last_activity = Some(record.timestamp_millis);
        }
        if let SessionEvent::Usage { usage, .. } = &record.event {
            (self.usage.entry(record.agent.clone()).or_default()).add(*usage);
        }
        let Folded {
            changed,
            superseded,
            fact,
        } = self.requests.fold(record);
        self.views
            .record(Views::read(&self.requests, record), record);
        Applied {
            entry: Some(self.views.count(record)),
            requests: changed.into_iter().flatten().collect(),
            superseded,
            fact,
            ..Applied::default()
        }
    }

    /// Read what a session whose work stopped left going as interrupted at its
    /// last activity.
    pub fn read_phase(&mut self) -> StoppedReading {
        let Some(at) = self.phase.stopped_at(self.last_activity) else {
            return StoppedReading::default();
        };
        (self.views.responses.values_mut()).for_each(ObservedResponse::interrupt);
        let jobs = self
            .jobs
            .values_mut()
            .filter(|job| !job.state.is_terminal())
            .map(|job| {
                job.state = JobState::Interrupted;
                job.timing = job.timing.after(JobState::Interrupted, at);
                job.id
            });
        StoppedReading {
            jobs: jobs.collect(),
            requests: self.requests.stop(at),
        }
    }
}

impl Views {
    /// Count committed `record` in its agent's transcript: the ordinal it takes.
    pub fn count(&mut self, record: &EventRecord) -> u64 {
        let length = self.entries.entry(record.agent.clone()).or_default();
        *length += 1;
        *length - 1
    }

    /// What folding `record` reads of `ledger`, which has already observed it.
    pub fn read(ledger: &ResidentLedger, record: &EventRecord) -> ViewRead {
        let gauge = crate::session::agent_state::gauged(ledger, record);
        let gauge = gauge
            .map(|gauged| gauged.map(|(_, request, tokens)| ContextUsage::of(request, tokens)));
        let agent_request = matches!(record.event, SessionEvent::ModelRequested { .. })
            && (ledger.get(record.sequence.request()))
                .is_some_and(|request| request.purpose == ModelPurpose::Agent);
        ViewRead {
            gauge,
            agent_request,
        }
    }

    /// Fold `record`, given what it [`read`](Self::read) of the requests: whether it
    /// replaced a response of its agent, which no copy of the one replaced then fits.
    pub fn record(&mut self, read: ViewRead, record: &EventRecord) -> bool {
        let agent = &record.agent;
        self.context.fold(agent, read.gauge);
        match &record.event {
            // An agent's responses are its latest turn's: its next agent request lets go
            // of what earlier requests left settled, as an open seeds them only from its
            // latest agent request.
            SessionEvent::ModelRequested { .. } if read.agent_request => {
                let request = record.sequence.request();
                self.responses.retain(|(owner, at), response| {
                    owner != agent || *at >= request || response.settlement().is_none()
                });
            }
            SessionEvent::ModelAttemptStarted(attempt) => {
                // One logical request survives retries; native item/block
                // IDs may be reused. Clear only the displayed response,
                // never the journal's per-attempt audit records.
                let key = (agent.clone(), attempt.request);
                return (self.responses.insert(key, ObservedResponse::default())).is_some();
            }
            SessionEvent::ModelFailed { attempt, failure } => {
                // The runtime's own settlement is authoritative and may
                // arrive before or after this record.
                let response = self.responses.entry((agent.clone(), attempt.request));
                let response = response.or_default();
                if response.settlement().is_none() {
                    response.settle(Settlement::Failed(failure.failure().into()));
                }
            }
            SessionEvent::MessageCommitted { .. } => {
                self.responses.retain(|_, response| {
                    !matches!(
                        response.settlement(),
                        Some(Settlement::Committed(message))
                            if RecordSeq::from(*message) == record.sequence
                    )
                });
            }
            _ => {}
        }
        false
    }
}

/// Fold `event`, streamed for `request`, into its response.
pub fn stream(
    responses: &mut Responses,
    request: (AgentId, RequestSeq),
    event: crate::provider::protocol::ResponseEvent,
) {
    let response = responses.entry(request).or_default();
    if let ObservedResponse::Streaming(live) = response {
        *response = match std::mem::take(live).push(event) {
            Step::Open(live) => ObservedResponse::Streaming(live),
            Step::Ended { blocks, .. } => ObservedResponse::Ended(blocks),
        };
    }
}

/// Fold a live update the journal does not carry; `committed` tells whether a
/// record is in the journal yet.
pub fn live(
    views: &mut Views,
    activities: Option<&mut HashMap<AgentId, ObservedActivity>>,
    committed: impl Fn(RecordSeq) -> bool,
    event: RuntimeEvent,
) {
    let responses = &mut views.responses;
    match event {
        RuntimeEvent::Record(_)
        | RuntimeEvent::Job(_)
        | RuntimeEvent::JobsUnheld(_)
        | RuntimeEvent::TurnCompleted { .. }
        | RuntimeEvent::OutputChanged { .. }
        | RuntimeEvent::ResponseChanged { .. }
        | RuntimeEvent::Phase(_)
        | RuntimeEvent::Prepared { .. } => {}
        RuntimeEvent::ResponseSettled {
            agent,
            request,
            settlement,
        } => {
            let key = (agent, request);
            match settlement {
                Settlement::Committed(message) if committed(message.into()) => {
                    responses.remove(&key);
                }
                how => responses.entry(key).or_default().settle(how),
            }
        }
        RuntimeEvent::Activity { agent, activity } => {
            if let Some(AgentActivity::Stopped(failure)) = activity.as_ref().map(|a| &a.state) {
                for ((owner, _), response) in responses.iter_mut() {
                    if owner == &agent && response.settlement().is_none() {
                        response.settle(Settlement::Failed(failure.clone()));
                    }
                }
            }
            if let Some(activities) = activities {
                match activity {
                    Some(activity) => activities.insert(agent, activity),
                    None => activities.remove(&agent),
                };
            }
        }
        RuntimeEvent::Asked { prompt, asked } => drop(views.prompts.insert(prompt, asked)),
        RuntimeEvent::Unasked(prompt) => drop(views.prompts.remove(&prompt)),
        RuntimeEvent::Approvals(mode) => views.approvals = Some(mode),
    }
}

/// One publication of a session. `revision` counts those a snapshot folds; a notice
/// that something is to be read again changes nothing a snapshot folds, and carries
/// the revision it follows.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ObservedEvent {
    pub revision: u64,
    pub event: RuntimeEvent,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum RuntimeEvent {
    Record(Arc<EventRecord>),
    /// A job as the record that follows leaves it.
    Job(Box<crate::job::JobEnvelope>),
    /// Jobs the session no longer holds: what last moved them is their last view,
    /// until a record moves one again, which reports it anew.
    JobsUnheld(Vec<JobId>),
    /// A notice that `request`'s response streamed after it was last read, which a
    /// viewer's stream answers with the response where the viewer watches its agent
    /// ([`Update::Response`](crate::Update::Response)). No further one is
    /// posted for it until it is read again, or a record of its agent applies.
    ResponseChanged {
        agent: AgentId,
        request: RequestSeq,
    },
    ResponseSettled {
        agent: AgentId,
        request: RequestSeq,
        settlement: Settlement,
    },
    /// An agent's activity moved, as the session's state reads it; none once the
    /// agent no longer runs, as a parked child does not.
    Activity {
        agent: AgentId,
        activity: Option<ObservedActivity>,
    },
    TurnCompleted {
        agent: AgentId,
    },
    /// A notice that run `invocation` of `job` captured output after its output was
    /// last read. No further one is posted for that run until its output is read
    /// again or the run finishes.
    OutputChanged {
        job: JobId,
        invocation: crate::job::Invocation,
    },
    /// The phase the session moved to.
    Phase(crate::session::SessionPhase),
    /// What the session's MCP servers came to and what starting it warned of, once its
    /// root's tools are prepared. Until then a session reopened on a root its host
    /// connects holds each server it will start as unstarted, and the host's warnings.
    Prepared {
        mcp: BTreeMap<String, McpServerStatus>,
        warnings: Vec<String>,
    },
    /// The session asks whoever attends it `asked`, until `prompt` is
    /// [`Unasked`](Self::Unasked). A viewer answers it with
    /// [`Answer`](crate::Answer).
    Asked {
        prompt: PromptId,
        asked: Arc<Asked>,
    },
    /// The prompt is no longer asked: it was answered, or whoever asked gave up.
    Unasked(PromptId),
    Approvals(ApprovalMode),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::SessionId;
    use crate::provider::protocol::{BlockRef, ItemKind, ResponseEvent};
    use crate::session::Failure;
    use crate::session::{
        AttemptFailure, AttemptRef, Message, ModelContext, ModelPurpose,
        tests::{self, attempt, requested},
    };

    /// An observer fed updates one at a time.
    type Hub = std::cell::RefCell<ObservationSnapshot>;

    /// Apply `event` to `hub` as its next update.
    fn send(hub: &Hub, event: RuntimeEvent) -> ObservedEvent {
        let revision = hub.borrow().revision + 1;
        let update = ObservedEvent { revision, event };
        hub.borrow_mut().apply(update.clone());
        update
    }

    /// A fresh observer's fold of the records among `updates`.
    fn replayed<'a>(updates: impl IntoIterator<Item = &'a ObservedEvent>) -> ObservationSnapshot {
        let hub = Hub::default();
        for update in updates {
            if let RuntimeEvent::Record(record) = &update.event {
                send(&hub, RuntimeEvent::Record(record.clone()));
            }
        }
        hub.into_inner()
    }

    /// Journals `event` at `sequence` seconds past the epoch.
    fn record(hub: &Hub, agent: &AgentId, sequence: u64, event: SessionEvent) -> ObservedEvent {
        let mut record = tests::record(agent, sequence, event);
        std::sync::Arc::make_mut(&mut record).timestamp_millis = sequence as i64 * 1000;
        send(hub, RuntimeEvent::Record(record))
    }

    /// Journals request `request` for `purpose`, its context just before it.
    fn request(
        hub: &Hub,
        agent: &AgentId,
        request: u64,
        purpose: ModelPurpose,
    ) -> [ObservedEvent; 2] {
        let context = ModelContext::test(purpose, tests::profile());
        let context = SessionEvent::ModelContext { context };
        [
            record(hub, agent, request - 1, context),
            record(hub, agent, request, requested((request - 1).into())),
        ]
    }

    fn failed(request: u64, attempt: u64, error: &str) -> SessionEvent {
        SessionEvent::ModelFailed {
            attempt: AttemptRef {
                request: request.into(),
                attempt,
            },
            failure: AttemptFailure::Final(transport(error)),
        }
    }

    /// A failure the runtime retries a second later.
    fn retried(request: u64, attempt: u64) -> SessionEvent {
        SessionEvent::ModelFailed {
            attempt: AttemptRef {
                request: request.into(),
                attempt,
            },
            failure: AttemptFailure::Retrying {
                message: "connection lost".into(),
                kind: crate::provider::ProviderErrorKind::Transport,
                delay: std::time::Duration::from_secs(1).into(),
            },
        }
    }

    fn committed() -> SessionEvent {
        SessionEvent::MessageCommitted {
            message: Message::Assistant(vec![]),
        }
    }

    /// A retryable failure.
    fn transport(error: &str) -> Failure {
        Failure::Provider(error.into(), crate::provider::ProviderErrorKind::Transport)
    }

    fn lost() -> Settlement {
        Settlement::Failed(transport("connection lost").into())
    }

    /// Streams `text` into `request`'s text block, telling observers as the session does.
    fn delta(hub: &Hub, agent: &AgentId, request: u64, text: &str) -> ObservedEvent {
        let block = BlockRef::single("text");
        let (kind, text) = (ItemKind::Text, text.into());
        let event = ResponseEvent::Delta { block, kind, text };
        let key = (agent.clone(), request.into());
        stream(&mut hub.borrow_mut().views.responses, key, event);
        let (agent, request) = (agent.clone(), request.into());
        ObservedEvent {
            revision: hub.borrow().revision,
            event: RuntimeEvent::ResponseChanged { agent, request },
        }
    }

    /// The gauge shows the occupancy a committed response's own attempt reported, at
    /// its model's capacity: never a failed attempt's, never output alone, and nothing
    /// once a checkpoint replaces the history.
    #[test]
    fn the_gauge_reads_the_committed_attempts_reported_occupancy() {
        use crate::provider::protocol::Usage;
        use crate::session::{CompactionCheckpoint, CompactionTrigger, CompletedOutcome};
        let hub = Hub::default();
        let agent = AgentId::root(SessionId::from_bytes([7; 16]));
        let gauge = |hub: &Hub| {
            let snapshot = hub.borrow();
            (snapshot.views.context.get(&agent)).map(|usage| (usage.tokens, usage.capacity))
        };
        let usage = |request: u64, usage| SessionEvent::Usage {
            request: request.into(),
            usage,
        };
        let done = |request: u64, attempt| AttemptRef {
            request: request.into(),
            attempt,
        };
        let completed = |attempt, message: u64| SessionEvent::ResponseCompleted {
            attempt,
            message: RecordSeq::from(message).message(),
            outcome: CompletedOutcome::Answer,
        };
        request(&hub, &agent, 2, ModelPurpose::Agent);
        record(&hub, &agent, 3, attempt(2.into(), 1));
        record(&hub, &agent, 4, usage(2, tests::usage(2_000, 0, 20_000)));
        record(&hub, &agent, 5, failed(2, 1, "connection lost"));
        record(&hub, &agent, 6, attempt(2.into(), 2));
        record(&hub, &agent, 7, committed());
        record(&hub, &agent, 8, completed(done(2, 2), 7));
        assert_eq!(gauge(&hub), None, "a retry that reported nothing");
        request(&hub, &agent, 10, ModelPurpose::Agent);
        record(&hub, &agent, 11, attempt(10.into(), 1));
        let output = Usage {
            output_tokens: Some(7),
            ..Usage::default()
        };
        record(&hub, &agent, 12, usage(10, output));
        record(&hub, &agent, 13, committed());
        record(&hub, &agent, 14, completed(done(10, 1), 13));
        assert_eq!(gauge(&hub), None, "output alone");
        request(&hub, &agent, 16, ModelPurpose::Agent);
        record(&hub, &agent, 17, attempt(16.into(), 1));
        record(&hub, &agent, 18, usage(16, tests::usage(1_000, 0, 10)));
        record(&hub, &agent, 19, committed());
        record(&hub, &agent, 20, completed(done(16, 1), 19));
        let capacity = tests::profile().profile.max_context.get();
        assert_eq!(gauge(&hub), Some((1_010, capacity)));
        let checkpoint = CompactionCheckpoint {
            frontier: 20.into(),
            message: Message::User(Vec::new()),
            todos: Vec::new(),
            retained: Vec::new(),
            attempt: done(16, 1),
            trigger: CompactionTrigger::Overflow,
        };
        record(&hub, &agent, 21, SessionEvent::Compaction { checkpoint });
        assert_eq!(gauge(&hub), None, "after a checkpoint");
    }

    #[test]
    fn snapshot_handoff_and_commit_do_not_duplicate_streams() {
        let hub = Hub::default();
        let agent = AgentId::root(SessionId::from_bytes([1; 16]));
        let key = (agent.clone(), 7.into());
        delta(&hub, &agent, 7, "hello");
        let mut observer = hub.borrow().clone();
        let text = |snapshot: &ObservationSnapshot| {
            snapshot.views.responses[&key].blocks()[0].text.clone()
        };
        assert_eq!(text(&observer), "hello");
        let settled = RuntimeEvent::ResponseSettled {
            agent: agent.clone(),
            request: 7.into(),
            settlement: Settlement::Committed(3.into()),
        };
        let changed = delta(&hub, &agent, 7, "!");
        let streamed = hub.borrow().views.responses[&key].clone();
        let updates = [
            changed,
            send(&hub, settled),
            record(&hub, &agent, 3, committed()),
        ];
        for update in updates {
            let changed = matches!(update.event, RuntimeEvent::ResponseChanged { .. });
            observer.apply(update.clone());
            observer.apply(update);
            // Told the response changed, the observer reads it as it streamed so far.
            if changed {
                (observer.streamed(agent.clone(), 7.into(), Change::Whole(streamed.clone())))
                    .unwrap();
                assert_eq!(text(&observer), "hello!");
            }
        }
        assert!(observer.views.responses.is_empty());
        assert_eq!(observer.applied, 3.into());
        assert_eq!(observer.revision, 2);
    }

    #[test]
    fn a_retry_keeps_the_failed_partial_output_until_its_next_attempt() {
        let hub = Hub::default();
        let agent = AgentId::root(SessionId::from_bytes([2; 16]));
        let key = (agent.clone(), 7.into());
        let mut journal = Vec::from(request(&hub, &agent, 7, ModelPurpose::Agent));
        delta(&hub, &agent, 7, "partial answer");
        let recovery = record(&hub, &agent, 8, retried(7, 1));
        journal.push(recovery.clone());
        let snapshot = hub.borrow().clone();
        let response = &snapshot.views.responses[&key];
        assert_eq!(response.settlement(), Some(&lost()));
        assert_eq!(response.blocks()[0].text, "partial answer");
        journal.push(record(&hub, &agent, 10, attempt(7.into(), 2)));
        // Duplicate journal delivery cannot roll a newer response back.
        send(&hub, recovery.event);
        let started = hub.borrow().clone();
        for response in [
            &started.views.responses[&key],
            &replayed(&journal).views.responses[&key],
        ] {
            assert!(response.settlement().is_none());
            assert!(response.blocks().is_empty());
        }
    }

    /// The runtime's settlement is authoritative in either order against the
    /// journal's `ModelFailed`, and a stop settles only still-open responses.
    #[test]
    fn settlement_survives_its_failure_record_and_stops_settle_open_responses_only() {
        let hub = Hub::default();
        let agent = AgentId::root(SessionId::from_bytes([5; 16]));
        let settle = |request: u64, settlement| {
            send(
                &hub,
                RuntimeEvent::ResponseSettled {
                    agent: agent.clone(),
                    request: request.into(),
                    settlement,
                },
            );
        };
        let response = |request: u64| {
            let key = (agent.clone(), request.into());
            hub.borrow().clone().views.responses.get(&key).cloned()
        };
        let settlement = |request| response(request).and_then(|r| r.settlement().cloned());
        // A record-driven failure yields to the runtime's later settlement.
        record(&hub, &agent, 5, failed(8, 1, "connection lost"));
        assert_eq!(settlement(8), Some(lost()));
        settle(8, Settlement::Committed(6.into()));
        assert_eq!(settlement(8), Some(Settlement::Committed(6.into())));
        // A stop settles the open response but leaves settled ones alone.
        delta(&hub, &agent, 9, "open");
        let state = AgentActivity::Stopped(TurnFailure::Interrupted);
        let activity = ObservedActivity {
            state,
            since: 0,
            queued: Vec::new(),
            held: false,
        };
        let agent_ = agent.clone();
        send(
            &hub,
            RuntimeEvent::Activity {
                agent: agent_,
                activity: Some(activity),
            },
        );
        let interrupted = Settlement::Failed(TurnFailure::Interrupted);
        assert_eq!(settlement(9), Some(interrupted));
        assert_eq!(settlement(8), Some(Settlement::Committed(6.into())));
        // A failure record for a request never observed live still registers.
        record(&hub, &agent, 45, failed(46, 1, "connection lost"));
        assert!(settlement(46).is_some());
    }

    /// A growth folds into the copy it was cut from; one cut from a copy holding other
    /// text, or with a piece that does not start where the copy ends, is refused as a
    /// stream out of step, which the viewer observes again for.
    #[test]
    fn a_growth_folds_only_into_the_copy_it_was_cut_from() {
        use crate::updates::Piece;
        let agent = AgentId::root(SessionId::from_bytes([1; 16]));
        let (request, other) = (RecordSeq::new(1).request(), RecordSeq::new(2).request());
        let block = |id: &str, text: &str| LiveBlock {
            block: BlockRef::single(id),
            kind: ItemKind::Text,
            text: text.into(),
        };
        let held = || {
            let mut client = ObservationSnapshot::default();
            let whole = ObservedResponse::Ended(vec![block("t", "ab")]);
            (client.streamed(agent.clone(), request, Change::Whole(whole))).unwrap();
            client
        };
        let appended = |block, at| Piece::Appended {
            block,
            at,
            text: "c".into(),
        };
        let began = |at| Piece::Began {
            block: at,
            live: block("u", "q"),
        };
        let growth = |held, pieces| {
            Change::Grew(Growth {
                held,
                pieces,
                current: 0,
            })
        };
        let mut client = held();
        let fits = growth(2, vec![began(1), appended(0, 2)]);
        (client.streamed(agent.clone(), request, fits)).unwrap();
        let response = &client.views.responses[&(agent.clone(), request)];
        assert_eq!(response.blocks(), [block("t", "abc"), block("u", "q")]);
        for (request, unfit) in [
            (request, growth(1, vec![began(1)])),
            (request, growth(2, vec![appended(0, 1)])),
            (request, growth(2, vec![appended(1, 0)])),
            (request, growth(2, vec![began(2)])),
            (request, growth(2, vec![appended(0, 2), began(5)])),
            (other, growth(2, vec![appended(0, 2)])),
        ] {
            let mut client = held();
            let refused = client.streamed(agent.clone(), request, unfit);
            assert_eq!(refused, Err(Missed::Lagged));
            // Refused, it leaves the copy as it was.
            assert_eq!(client.views.responses, held().views.responses);
        }
    }
}
