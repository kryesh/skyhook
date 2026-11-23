//! What the journal leaves of each started agent beside its requests: the records its
//! profile, grants and todos come from, where its last turn stands, how its work last
//! ended, the occupancy it reported and its usage, and what the fold decided of its
//! answers, retried failures and failed turns. The core folds it as records commit and
//! writes each agent's row in their transaction; hosts fold [`Turns`](skyhook_display::session::Turns) alone.
use std::collections::{BTreeMap, BTreeSet, HashMap};

use skyhook_base::enums::Kinds;
use skyhook_display::identity::AgentId;
use skyhook_display::session::agent_state::{Outcome, TurnStep, gauged, turn_step};
use skyhook_display::tool::policy::CapabilitySet;
use skyhook_display::{
    provider::protocol::{Usage, UsageTotals},
    session::{
        AttemptFailure, EventRecord, Fact, Failure, HostCursor, ModelPurpose, RecordSeq,
        RequestPhase, RequestRecord, RequestSeq, ResidentLedger, SessionEvent, TurnFailure,
        requests::Folded,
    },
};

/// Where an agent's journal leaves its last turn: its newest message awaits the model
/// or answers it, a failure since stopped it, or one was reported with nothing open to
/// continue.
#[derive(Clone, Debug, PartialEq, Kinds)]
#[kinds(name = LastKind, serde(rename_all = "snake_case"))]
pub(crate) enum Last {
    Awaiting,
    Answered,
    Failed(Failure),
    Refused(Failure),
}

/// A fact, and the record that left it with when it was journaled.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Marked<T> {
    pub(crate) value: T,
    pub(crate) entry: RecordSeq,
    pub(crate) millis: i64,
}

impl<T> Marked<T> {
    fn at(record: &EventRecord, value: T) -> Self {
        Self {
            value,
            entry: record.sequence,
            millis: record.timestamp_millis,
        }
    }
}

/// One started agent as its records leave it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AgentState {
    /// The start or model change whose profile it runs.
    pub(crate) profiled: RecordSeq,
    /// The start or mode change whose grants it holds, and those grants.
    pub(crate) granted: RecordSeq,
    pub(crate) capabilities: CapabilitySet,
    pub(crate) available_depth: usize,
    /// The replacement or checkpoint that set its todos, and its latest checkpoint.
    pub(crate) todos: Option<RecordSeq>,
    pub(crate) checkpoint: Option<RecordSeq>,
    /// The message holding the latest host event it was given, and how far that went.
    pub(crate) host_events: Option<(RecordSeq, HostCursor)>,
    /// What its last completed response reported, which its next request compacts
    /// for, while no checkpoint answered it and its model and mode are unchanged since.
    pub(crate) reported: Option<(RequestSeq, Usage)>,
    /// The completed request whose occupancy its context gauge shows.
    pub(crate) gauged: Option<RequestSeq>,
    pub(crate) last: Option<Marked<Last>>,
    pub(crate) outcome: Option<Marked<Outcome>>,
    /// The agent request that began its open turn.
    pub(crate) turn: Option<RequestSeq>,
    /// The latest record that ended a turn, whether or not one was open.
    pub(crate) ended: Option<RecordSeq>,
    /// Its latest finished turn: the request that began it and the record that ended it.
    pub(crate) finished: Option<(RequestSeq, RecordSeq)>,
    pub(crate) usage: UsageTotals,
}

impl AgentState {
    fn started(at: RecordSeq, capabilities: CapabilitySet, available_depth: usize) -> Self {
        Self {
            profiled: at,
            granted: at,
            capabilities,
            available_depth,
            todos: None,
            checkpoint: None,
            host_events: None,
            reported: None,
            gauged: None,
            last: None,
            outcome: None,
            turn: None,
            ended: None,
            finished: None,
            usage: UsageTotals::default(),
        }
    }

    /// Why its journal leaves its last turn short of an answer, so resuming has
    /// something to continue: a failure since its newest message, or that message, or
    /// its newest request in `ledger`, still awaiting the model.
    pub(crate) fn stopped(&self, agent: &AgentId, ledger: &ResidentLedger) -> Option<TurnFailure> {
        let request = ledger.latest(agent).and_then(|request| ledger.get(request));
        let incomplete =
            request.is_some_and(|request| !matches!(request.phase, RequestPhase::Completed { .. }));
        stopped(self.last.as_ref().map(|last| &last.value), incomplete)
    }

    fn end(&mut self, at: RecordSeq) {
        self.ended = Some(at);
        if let Some(turn) = self.turn.take() {
            self.finished = Some((turn, at));
        }
    }
}

/// Why a turn whose journal leaves it at `last`, with its newest request `incomplete`,
/// stopped short of an answer, if it did.
pub(crate) fn stopped(last: Option<&Last>, incomplete: bool) -> Option<TurnFailure> {
    match last {
        Some(Last::Failed(failure)) => Some(TurnFailure::Failed(failure.clone())),
        Some(Last::Awaiting) => Some(TurnFailure::Interrupted),
        Some(Last::Answered | Last::Refused(_)) | None => {
            incomplete.then_some(TurnFailure::Interrupted)
        }
    }
}

/// Every started agent's [`AgentState`], with the rows its records and the ledger's
/// fold of them changed.
#[derive(Clone, Debug, Default)]
pub(crate) struct AgentStates {
    agents: HashMap<AgentId, AgentState>,
    /// The agents whose rows changed since they were last written: their state, their
    /// newest request, or whether they await their model.
    unwritten: BTreeSet<AgentId>,
    /// The requests changed since their rows were last written, as the records leave them.
    requests: BTreeMap<RequestSeq, RequestRecord>,
    /// The model contexts journaled since their rows were last written.
    contexts: Vec<(AgentId, ModelPurpose, RecordSeq)>,
    /// What the fold decided of the records since, for their rows.
    decided: Vec<Decided>,
}

/// What the fold decided of one record, which presenting it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Decided {
    /// An answer, the request it committed under, and the request that began its turn.
    Answer {
        answer: RecordSeq,
        request: RequestSeq,
        turn: Option<RequestSeq>,
    },
    /// A failed turn, which its request's failure ended.
    Failed { turn: RecordSeq },
    /// A retried failure, which ends its request's run of alike failures from `first`.
    Retried {
        request: RequestSeq,
        first: u64,
        last: u64,
    },
}

impl AgentStates {
    /// The states the rows hold.
    pub(crate) fn opened(agents: HashMap<AgentId, AgentState>) -> Self {
        Self {
            agents,
            ..Self::default()
        }
    }

    pub(crate) fn get(&self, agent: &AgentId) -> Option<&AgentState> {
        self.agents.get(agent)
    }

    /// How far the latest host event `agent` was given went.
    pub(crate) fn host_cursor(&self, agent: &AgentId) -> Option<HostCursor> {
        (self.agents.get(agent)?.host_events).map(|(_, through)| through)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&AgentId, &AgentState)> {
        self.agents.iter()
    }

    /// Fold `record` into `ledger`, then into the agents' states, keeping every row it
    /// changed; returns what the ledger decided of it.
    pub(crate) fn apply(
        &mut self,
        record: &EventRecord,
        ledger: &mut ResidentLedger,
    ) -> Option<Fact> {
        let Folded {
            changed,
            superseded,
            fact,
        } = ledger.fold(record);
        for request in changed.into_iter().flatten() {
            let changed = match &superseded {
                Some((replaced, left)) if *replaced == request => Some(left),
                _ => ledger.get(request),
            };
            if let Some(changed) = changed {
                self.requests.insert(request, changed.clone());
            }
        }
        self.fold(record, ledger, fact);
        fact
    }

    /// Fold `record`, after `ledger` has, which decided `fact` of it. Each record that
    /// moves the agent's newest request or whether it awaits its model marks its row.
    fn fold(&mut self, record: &EventRecord, ledger: &ResidentLedger, fact: Option<Fact>) {
        let (agent, at) = (&record.agent, record.sequence);
        let state = match &record.event {
            SessionEvent::AgentStarted {
                capabilities,
                available_depth,
                ..
            } => {
                let started =
                    AgentState::started(at, capabilities.clone(), *available_depth as usize);
                self.agents.insert(agent.clone(), started);
                self.unwritten.insert(agent.clone());
                return;
            }
            SessionEvent::ModelContext { context } => {
                self.contexts.push((agent.clone(), context.purpose, at));
                return;
            }
            SessionEvent::ModelFailed {
                attempt,
                failure: AttemptFailure::Retrying { .. },
            } => {
                let request = attempt.request;
                let run = ledger.get(request).and_then(|record| record.retried.last());
                self.decided.extend(run.map(|run| Decided::Retried {
                    request,
                    first: run.first,
                    last: run.last,
                }));
                return;
            }
            _ if let Some(state) = self.agents.get_mut(agent) => state,
            _ => return,
        };
        match &record.event {
            SessionEvent::ModelChanged { .. } => {
                state.profiled = at;
                state.reported = None;
            }
            SessionEvent::ModeChanged { capabilities, .. } => {
                state.granted = at;
                state.capabilities.clone_from(capabilities);
                state.reported = None;
            }
            SessionEvent::TodosReplaced { .. } => state.todos = Some(at),
            SessionEvent::Compaction { .. } => {
                (state.todos, state.checkpoint) = (Some(at), Some(at));
                (state.reported, state.gauged) = (None, None);
            }
            // A summary round a fresh one could pass leaves the need.
            SessionEvent::CompactionFailed { error, .. } if error.keeps_need() => return,
            SessionEvent::CompactionFailed { .. } => state.reported = None,
            SessionEvent::ModelRequested { .. } => {
                state.outcome = None;
                if let Some(TurnStep::Begins) = turn_step(record, ledger) {
                    state.turn.get_or_insert(at.request());
                }
            }
            SessionEvent::ResponseCompleted { attempt, .. } => {
                let completed = ledger.get(attempt.request);
                if let Some(usage) = completed.and_then(|request| request.phase.completed_usage()) {
                    state.reported = Some((attempt.request, usage));
                }
                if let Some(Some((request, ..))) = gauged(ledger, record) {
                    state.gauged = Some(request);
                }
                if let Some(TurnStep::Ends) = turn_step(record, ledger) {
                    state.end(at);
                }
            }
            SessionEvent::MessageCommitted { message } => {
                if let Some(Fact::Answers(request)) = fact {
                    let (answer, turn) = (at, state.turn);
                    (self.decided).push(Decided::Answer {
                        answer,
                        request,
                        turn,
                    });
                }
                if let Some(through) = message.host_cursor() {
                    state.host_events = Some((at, through));
                }
                let last = match message.answers() {
                    true => Last::Answered,
                    false => Last::Awaiting,
                };
                state.last = Some(Marked::at(record, last));
            }
            // Only a failure that ends an open turn stops it: one with nothing left to
            // continue is reported, and the agent rests.
            SessionEvent::AgentFailed { failure } => {
                if let Some(Fact::EndedOn) = fact {
                    self.decided.push(Decided::Failed { turn: at });
                }
                let last = match state.stopped(agent, ledger) {
                    Some(_) => Last::Failed(failure.clone()),
                    None => Last::Refused(failure.clone()),
                };
                state.last = Some(Marked::at(record, last));
                state.outcome = Some(Marked::at(record, Outcome::Failed(failure.clone())));
                state.end(at);
            }
            SessionEvent::AgentInterrupted => {
                if state.outcome.is_none() {
                    let idle = agent.parent().is_none() && state.turn.is_none();
                    let outcome = match idle {
                        true => Outcome::Completed,
                        false => Outcome::Interrupted,
                    };
                    state.outcome = Some(Marked::at(record, outcome));
                }
                state.end(at);
            }
            SessionEvent::AgentCompleted => {
                state.outcome = Some(Marked::at(record, Outcome::Completed));
                state.end(at);
            }
            SessionEvent::Usage { usage, .. } => state.usage.add(*usage),
            _ => return,
        }
        self.unwritten.insert(agent.clone());
    }

    /// The rows changed since the last take: the requests, the started agents as they
    /// are now, the model contexts journaled since and what the fold decided.
    pub(crate) fn take_unwritten(&mut self) -> Rows<'_> {
        let agents = std::mem::take(&mut self.unwritten).into_iter();
        Rows {
            requests: std::mem::take(&mut self.requests),
            agents: agents
                .filter_map(|agent| self.agents.get_key_value(&agent))
                .collect(),
            contexts: std::mem::take(&mut self.contexts),
            decided: std::mem::take(&mut self.decided),
        }
    }

    /// Whether every change has been taken for its row.
    pub(crate) fn written(&self) -> bool {
        (self.unwritten.is_empty() && self.requests.is_empty())
            && (self.contexts.is_empty() && self.decided.is_empty())
    }
}

/// The rows a transaction's records changed.
pub(crate) struct Rows<'a> {
    pub(crate) requests: BTreeMap<RequestSeq, RequestRecord>,
    pub(crate) agents: Vec<(&'a AgentId, &'a AgentState)>,
    pub(crate) contexts: Vec<(AgentId, ModelPurpose, RecordSeq)>,
    pub(crate) decided: Vec<Decided>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::{self, attempt, profile, record, requested};
    use skyhook_display::identity::SessionId;
    use skyhook_display::session::*;
    use skyhook_display::session::{AttemptRef, CompactionFailure, CompactionFault};
    use std::sync::Arc;

    /// One agent's records folded into a ledger, its turns and its state, each
    /// stamped with its sequence.
    struct Fold {
        agent: AgentId,
        ledger: ResidentLedger,
        turns: Turns,
        states: AgentStates,
        next: u64,
    }

    impl Fold {
        fn new() -> Self {
            let agent = AgentId::root(SessionId::from_bytes([3; 16]));
            let mut fold = Self {
                agent,
                ledger: ResidentLedger::default(),
                turns: Turns::default(),
                states: AgentStates::default(),
                next: 1,
            };
            fold.observe(tests::agent_started(std::path::Path::new("/")));
            fold
        }

        /// Fold `event`, returning its sequence and when the turn it ended began.
        fn observe(&mut self, event: SessionEvent) -> (RecordSeq, Option<i64>) {
            let mut record = record(&self.agent, self.next, event);
            Arc::make_mut(&mut record).timestamp_millis = self.next as i64;
            self.next += 1;
            self.states.apply(&record, &mut self.ledger);
            let ended = self.turns.observe(&record, &self.ledger);
            (record.sequence, ended)
        }

        /// A request for `purpose`, and when it was made.
        fn request(&mut self, purpose: ModelPurpose) -> (RequestSeq, i64) {
            let context = crate::tests::model_context(purpose, profile());
            let (context, _) = self.observe(SessionEvent::ModelContext { context });
            let (request, _) = self.observe(requested(context));
            (request.request(), request.get() as i64)
        }

        fn complete(&mut self, request: RequestSeq, outcome: CompletedOutcome) -> Option<i64> {
            let completed = SessionEvent::ResponseCompleted {
                attempt: AttemptRef {
                    request,
                    attempt: 1,
                },
                message: RecordSeq::new(self.next).message(),
                outcome,
            };
            self.observe(completed).1
        }

        fn state(&self) -> &AgentState {
            self.states.get(&self.agent).unwrap()
        }
    }

    /// A turn starts at the first agent request after the last one ended, runs
    /// through tool use, and ends with an answer or when the agent stops.
    #[test]
    fn turns_run_from_an_agent_request_until_an_answer_or_a_stop() {
        let mut fold = Fold::new();
        fold.request(ModelPurpose::Compaction);
        assert_eq!(fold.turns.started(&fold.agent), None);
        let (first, start) = fold.request(ModelPurpose::Agent);
        assert_eq!(fold.complete(first, CompletedOutcome::ToolUse), None);
        let (second, _) = fold.request(ModelPurpose::Agent);
        assert_eq!(fold.turns.started(&fold.agent), Some(start));
        let answer = RecordSeq::new(fold.next);
        assert_eq!(fold.complete(second, CompletedOutcome::Answer), Some(start));
        assert_eq!(fold.turns.started(&fold.agent), None);
        // Stopping with no turn open, as an idle root does at shutdown, finishes none.
        fold.observe(SessionEvent::AgentInterrupted);
        assert_eq!(fold.state().finished, Some((first, answer)));
        let failed = SessionEvent::AgentFailed {
            failure: Failure::Other("boom".into()),
        };
        for stop in [SessionEvent::AgentInterrupted, failed] {
            let (_, start) = fold.request(ModelPurpose::Agent);
            assert_eq!(fold.observe(stop).1, Some(start));
            assert_eq!(fold.turns.started(&fold.agent), None);
        }
    }

    /// A committed response over the threshold leaves the need through failed summary
    /// rounds a fresh summary could pass, but not through an overflowing one: that
    /// round already shrank its summary, so the next request decides.
    #[test]
    fn only_a_summary_failure_a_retry_could_pass_keeps_the_need() {
        let mut fold = Fold::new();
        let (request, _) = fold.request(ModelPurpose::Agent);
        fold.observe(attempt(request, 1));
        fold.observe(SessionEvent::Usage {
            request,
            usage: tests::usage(1_000, 0, 10),
        });
        fold.complete(request, CompletedOutcome::Answer);
        let failed = |error| SessionEvent::CompactionFailed {
            failure: CompactionFailure::BeforeRequest,
            error,
        };
        for (error, keeps) in [
            (CompactionFault::Interrupted, true),
            (CompactionFault::Truncated, true),
            (CompactionFault::Overflowed, false),
        ] {
            fold.observe(failed(error.clone()));
            assert_eq!(fold.state().reported.is_some(), keeps, "{error:?}");
        }
    }
}

/// The ledger's fold, as the core's fold of each agent drives it.
#[cfg(test)]
mod ledger {
    use super::*;
    use crate::session::{
        agent_state::AgentStates,
        tests::{self, usage},
    };
    use skyhook_display::identity::SessionId;
    use skyhook_display::session::*;
    use skyhook_display::{
        provider::{ProviderErrorKind, protocol::AssistantItem},
        session::{AttemptRef, CompactionCheckpoint, CompletedOutcome},
    };

    /// Appends records for one agent, stamped `at(sequence)`, keeping every request
    /// as the rows do and what the fold decided of each record.
    struct Journal {
        agent: AgentId,
        ledger: ResidentLedger,
        states: AgentStates,
        requests: BTreeMap<RequestSeq, RequestRecord>,
        facts: HashMap<RecordSeq, Fact>,
        /// What the last record changed.
        changed: Vec<RequestSeq>,
        next: u64,
    }

    impl Journal {
        fn new() -> Self {
            Self {
                agent: AgentId::root(SessionId::from_bytes([7; 16])),
                ledger: ResidentLedger::default(),
                states: AgentStates::default(),
                requests: BTreeMap::new(),
                facts: HashMap::new(),
                changed: Vec::new(),
                next: 1,
            }
        }

        fn record(&mut self, event: SessionEvent) -> RecordSeq {
            let sequence = RecordSeq::new(self.next);
            self.next += 1;
            let record = EventRecord {
                sequence,
                timestamp_millis: at(sequence),
                agent: self.agent.clone(),
                event,
            };
            let fact = self.states.apply(&record, &mut self.ledger);
            self.facts.extend(fact.map(|fact| (sequence, fact)));
            let changed = self.states.take_unwritten().requests;
            self.changed = changed.keys().copied().collect();
            self.requests.extend(changed);
            sequence
        }

        fn changed(&self) -> Vec<RequestSeq> {
            self.changed.clone()
        }

        /// A request against a fresh context for `purpose`.
        fn request(&mut self, purpose: ModelPurpose) -> RequestSeq {
            let context = self.record(SessionEvent::ModelContext {
                context: crate::tests::model_context(purpose, tests::profile()),
            });
            self.record(tests::requested(context)).request()
        }

        /// A request whose first attempt has started.
        fn attempted(&mut self, purpose: ModelPurpose) -> RequestSeq {
            let request = self.request(purpose);
            self.attempt(request, 1);
            request
        }

        fn attempt(&mut self, request: RequestSeq, attempt: u64) {
            self.record(SessionEvent::ModelAttemptStarted(attempt_ref(
                request, attempt,
            )));
        }

        fn failed(
            &mut self,
            request: RequestSeq,
            attempt: u64,
            failure: fn(String) -> Failure,
        ) -> RecordSeq {
            self.record(SessionEvent::ModelFailed {
                attempt: attempt_ref(request, attempt),
                failure: AttemptFailure::Final(failure("boom".into())),
            })
        }

        /// A transport failure of `attempt`, retried after `delay_millis`.
        fn retried(&mut self, request: RequestSeq, attempt: u64, delay_millis: u64) {
            self.record(SessionEvent::ModelFailed {
                attempt: attempt_ref(request, attempt),
                failure: AttemptFailure::Retrying {
                    message: "boom".into(),
                    kind: ProviderErrorKind::Transport,
                    delay: std::time::Duration::from_millis(delay_millis).into(),
                },
            });
        }

        fn reply(&mut self) -> MessageSeq {
            self.record(SessionEvent::MessageCommitted {
                message: Message::Assistant(vec![AssistantItem::text("answer", 0, "hi")]),
            })
            .message()
        }

        fn usage(&mut self, request: RequestSeq, usage: Usage) {
            self.record(SessionEvent::Usage { request, usage });
        }

        fn record_of(&self, request: RequestSeq) -> &RequestRecord {
            &self.requests[&request]
        }

        fn phase(&self, request: RequestSeq) -> &RequestPhase {
            &self.record_of(request).phase
        }

        /// When the last record landed.
        fn now(&self) -> i64 {
            at(RecordSeq::new(self.next - 1))
        }

        fn open(&self) -> Option<RequestSeq> {
            self.ledger.open(&self.agent)
        }

        fn request_of(&self, message: MessageSeq) -> Option<RequestSeq> {
            match self.facts.get(&message.into())? {
                Fact::Answers(request) => Some(*request),
                _ => None,
            }
        }
    }

    fn at(sequence: impl Into<RecordSeq>) -> i64 {
        sequence.into().get() as i64 * 1000
    }

    fn attempt_ref(request: RequestSeq, attempt: u64) -> AttemptRef {
        AttemptRef { request, attempt }
    }

    #[test]
    fn a_request_retries_through_its_journaled_failure_and_completes() {
        let mut journal = Journal::new();
        let request = journal.request(ModelPurpose::Agent);
        assert_eq!(journal.phase(request), &RequestPhase::Requested);
        assert_eq!(journal.open(), Some(request));
        assert_eq!(journal.record_of(request).requested_millis, at(request));

        journal.attempt(request, 1);
        journal.usage(request, usage(5, 0, 0));
        journal.retried(request, 1, 250);
        assert_eq!(journal.changed(), [request]);
        let retrying = RequestPhase::Retrying {
            attempt: 1,
            failure: ProviderErrorKind::Transport.error("boom"),
            due: journal.now() + 250,
        };
        assert_eq!(journal.phase(request), &retrying);
        assert_eq!(journal.open(), Some(request));

        journal.attempt(request, 2);
        let open = |message, usage| RequestPhase::Open {
            attempt: 2,
            message,
            usage,
        };
        assert_eq!(journal.phase(request), &open(None, None));
        journal.usage(request, usage(10, 2, 3));
        journal.usage(request, usage(1, 1, 1));
        let message = journal.reply();
        // Only the attempt that answers reports for its response.
        let answered = Some(usage(11, 3, 4));
        assert_eq!(journal.phase(request), &open(Some(message), answered));
        assert_eq!(journal.request_of(message), Some(request));
        let completed = journal.record(SessionEvent::ResponseCompleted {
            attempt: attempt_ref(request, 2),
            message,
            outcome: CompletedOutcome::Answer,
        });
        let record = journal.record_of(request);
        let at = at(completed);
        let completed = RequestPhase::Completed {
            attempt: 2,
            at,
            usage: answered,
        };
        assert_eq!(record.phase, completed);
        assert_eq!((record.attempts, record.usage), (2, usage(16, 3, 4)));
        assert_eq!(journal.open(), None);
        assert_eq!(journal.ledger.latest(&journal.agent), Some(request));
    }

    /// Each agent numbers its own requests, compaction included; a retry is the same
    /// request, so it keeps its number.
    #[test]
    fn requests_number_per_agent_through_retries() {
        let mut journal = Journal::new();
        let (root, child) = (journal.agent.clone(), journal.agent.child(1));
        let mut numbered = Vec::new();
        for (agent, purpose) in [
            (&root, ModelPurpose::Agent),
            (&child, ModelPurpose::Agent),
            (&child, ModelPurpose::Compaction),
            (&root, ModelPurpose::Compaction),
            (&root, ModelPurpose::Agent),
            (&child, ModelPurpose::Agent),
        ] {
            journal.agent = agent.clone();
            let request = journal.attempted(purpose);
            journal.retried(request, 1, 5);
            journal.attempt(request, 2);
            numbered.push((agent, request));
        }
        let numbers: Vec<_> = (numbered.iter())
            .map(|&(agent, request)| (agent, journal.record_of(request).number.0.get()))
            .collect();
        let expected = [
            (&root, 1),
            (&child, 1),
            (&child, 2),
            (&root, 2),
            (&root, 3),
            (&child, 3),
        ];
        assert_eq!(numbers, expected);
    }

    #[test]
    fn failures_settle_by_kind() {
        let mut journal = Journal::new();
        let refused = journal.attempted(ModelPurpose::Agent);
        journal.failed(refused, 1, Failure::Refused);
        let declined = RequestPhase::Failed {
            attempt: Some(1),
            failure: Failure::Refused("boom".into()).into(),
            at: journal.now(),
        };
        assert_eq!(journal.phase(refused), &declined);

        // A message outside an open attempt belongs to no request.
        let stray = journal.reply();
        assert_eq!(journal.request_of(stray), None);

        let unattempted = journal.request(ModelPurpose::Compaction);
        let fault =
            CompactionFault::Checkpoint(skyhook_display::session::CheckpointError::StaleTodos);
        journal.record(SessionEvent::CompactionFailed {
            failure: CompactionFailure::Requested(unattempted),
            error: fault.clone(),
        });
        let failed = RequestPhase::Failed {
            attempt: None,
            failure: RequestFailure::Compaction(fault),
            at: journal.now(),
        };
        assert_eq!(journal.phase(unattempted), &failed);
    }

    #[test]
    fn interruptions_close_only_pending_requests() {
        let mut journal = Journal::new();
        let requested = journal.request(ModelPurpose::Agent);
        let stop = journal.record(SessionEvent::AgentInterrupted);
        let unattempted = RequestPhase::Interrupted {
            attempt: None,
            at: at(stop),
        };
        assert_eq!(journal.phase(requested), &unattempted);
        assert_eq!(journal.changed(), [requested]);
        // A settled request is left alone by a later interruption.
        journal.record(SessionEvent::AgentInterrupted);
        assert_eq!(journal.phase(requested), &unattempted);
        assert_eq!(journal.changed(), []);

        let after_attempt = |journal: &Journal| RequestPhase::Interrupted {
            attempt: Some(1),
            at: journal.now(),
        };
        let retrying = journal.attempted(ModelPurpose::Agent);
        journal.retried(retrying, 1, 5);
        journal.record(SessionEvent::AgentInterrupted);
        assert_eq!(journal.phase(retrying), &after_attempt(&journal));

        let cut = journal.attempted(ModelPurpose::Agent);
        journal.record(SessionEvent::ModelAttemptInterrupted(attempt_ref(cut, 1)));
        assert_eq!(journal.phase(cut), &after_attempt(&journal));

        // A newer request supersedes whatever the previous one left open, which the
        // ledger then lets go of.
        let open = journal.attempted(ModelPurpose::Agent);
        let next = journal.request(ModelPurpose::Agent);
        assert_eq!(journal.changed(), [open, next]);
        assert!(journal.ledger.get(open).is_none());
        assert_eq!(journal.phase(open), &after_attempt(&journal));
        assert_eq!(journal.phase(next).settled_at(), None);
        assert_eq!(journal.open(), Some(next));
    }

    #[test]
    fn a_checkpoint_completes_its_summary_request() {
        let mut journal = Journal::new();
        let checkpointed = journal.attempted(ModelPurpose::Compaction);
        journal.record(SessionEvent::Compaction {
            checkpoint: CompactionCheckpoint {
                frontier: RecordSeq::new(1),
                message: Message::User(Vec::new()),
                todos: Vec::new(),
                retained: Vec::new(),
                attempt: attempt_ref(checkpointed, 1),
                trigger: skyhook_display::session::CompactionTrigger::Occupancy(100),
            },
        });
        let completed = RequestPhase::Completed {
            attempt: 1,
            at: journal.now(),
            usage: None,
        };
        assert_eq!(journal.phase(checkpointed), &completed);
        let record = journal.record_of(checkpointed);
        assert_eq!(record.purpose, ModelPurpose::Compaction);
    }
}
