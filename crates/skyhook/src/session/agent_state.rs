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
        AttemptFailure, ChangeAuthor, EventRecord, Fact, Failure, HostCursor, ModelPurpose,
        RecordSeq, RequestPhase, RequestRecord, RequestSeq, ResidentLedger, SessionEvent,
        TurnFailure, requests::Folded,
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
    pub(crate) jobs: skyhook_display::session::JobTally,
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
            jobs: Default::default(),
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
    saves: Saves,
}

/// Where a person's saves stand against what the root agent was told of them: facts of
/// the journal itself, which a session reads as it opens and its records then move.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Saves {
    /// The latest save.
    pub(crate) latest: Option<RecordSeq>,
    /// The latest message that told the root of saves: it was told of each before it.
    pub(crate) told: Option<RecordSeq>,
}

/// The saves the root agent was not told of: those after the message that last told it,
/// or after none, through the latest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Untold {
    pub(crate) after: Option<RecordSeq>,
    pub(crate) through: RecordSeq,
}

impl Saves {
    fn untold(self) -> Option<Untold> {
        let through = self.latest?;
        let after = self.told;
        (after < Some(through)).then_some(Untold { after, through })
    }

    fn fold(&mut self, record: &EventRecord) {
        match &record.event {
            SessionEvent::FilesChanged {
                by: ChangeAuthor::Viewer,
                ..
            } => self.latest = Some(record.sequence),
            SessionEvent::MessageCommitted { message } if message.tells_edits() => {
                self.told = Some(record.sequence);
            }
            _ => {}
        }
    }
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
    /// The states the rows hold, and where the journal leaves a person's saves.
    pub(crate) fn opened(agents: HashMap<AgentId, AgentState>, saves: Saves) -> Self {
        Self {
            agents,
            saves,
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

    /// The saves a person made that the root agent was not yet told of.
    pub(crate) fn untold(&self) -> Option<Untold> {
        self.saves.untold()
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
        self.saves.fold(record);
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
            SessionEvent::JobCreated { spec, .. } => {
                let Some(counted) = skyhook_display::session::JobTally::of(spec) else {
                    return;
                };
                state.jobs += counted;
            }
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
    use crate::session::tests::{self, attempt, profile, requested};
    use skyhook_display::identity::SessionId;
    use skyhook_display::provider::{ProviderErrorKind, protocol::AssistantItem};
    use skyhook_display::session::*;

    /// One agent's records folded into a ledger, its turns and its state, each
    /// stamped with its sequence.
    #[derive(Clone)]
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

        /// Fold `event`, returning its sequence and when the turn it ended began and ended.
        fn observe(&mut self, event: SessionEvent) -> (RecordSeq, Option<(i64, i64)>) {
            let record = EventRecord {
                agent: self.agent.clone(),
                sequence: RecordSeq::new(self.next),
                timestamp_millis: self.next as i64,
                event,
            };
            self.next += 1;
            self.states.apply(&record, &mut self.ledger);
            let before = self.turns.finished(&self.agent);
            self.turns.observe(&record, &self.ledger);
            let ended = self
                .turns
                .finished(&self.agent)
                .filter(|_| before != self.turns.finished(&self.agent));
            (record.sequence, ended)
        }

        /// A request for `purpose`, and when it was made.
        fn request(&mut self, purpose: ModelPurpose) -> (RequestSeq, i64) {
            let context = crate::tests::model_context(purpose, profile());
            let (context, _) = self.observe(SessionEvent::ModelContext { context });
            let (request, _) = self.observe(requested(context));
            (request.request(), request.get() as i64)
        }

        fn complete(
            &mut self,
            request: RequestSeq,
            outcome: CompletedOutcome,
        ) -> Option<(i64, i64)> {
            let completed = SessionEvent::ResponseCompleted {
                attempt: AttemptRef {
                    request,
                    attempt: 1,
                },
                message: RecordSeq::new(self.next).message(),
                outcome,
                reasoning: Vec::new(),
            };
            self.observe(completed).1
        }

        fn state(&self) -> &AgentState {
            self.states.get(&self.agent).unwrap()
        }
    }

    /// A turn starts at the first agent request after the last one ended, runs
    /// through tool use, and ends with an answer or when the agent stops, which
    /// makes it the agent's latest finished turn.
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
        let took = Some((start, answer.get() as i64));
        assert_eq!(fold.complete(second, CompletedOutcome::Answer), took);
        assert_eq!(fold.turns.started(&fold.agent), None);
        // Stopping with no turn open, as an idle root does at shutdown, finishes none.
        assert_eq!(fold.observe(SessionEvent::AgentInterrupted).1, None);
        assert_eq!(fold.state().finished, Some((first, answer)));
        let failed = SessionEvent::AgentFailed {
            failure: Failure::Other("boom".into()),
        };
        for stop in [SessionEvent::AgentInterrupted, failed] {
            let (_, start) = fold.request(ModelPurpose::Agent);
            let at = fold.next as i64;
            assert_eq!(fold.observe(stop).1, Some((start, at)));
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

    /// All sequences of up to three retries (two failure kinds), with zero, one
    /// or two reports on each attempt. Count reports independently of the fold:
    /// all contribute to the bill, only the answering attempt to occupancy.
    #[test]
    fn retries_keep_all_usage_but_only_the_answer_reports_occupancy() {
        fn check(
            mut fold: Fold,
            request: RequestSeq,
            failures: &mut Vec<ProviderErrorKind>,
            prior: u64,
        ) {
            let number = failures.len() as u64 + 1;
            let attempt = AttemptRef {
                request,
                attempt: number,
            };
            fold.observe(SessionEvent::ModelAttemptStarted(attempt));
            let counts = |n| Usage::prompted(4 * n, 3 * n, 2 * n, n);
            for reports in 0..=2 {
                if reports > 0 {
                    fold.observe(SessionEvent::Usage {
                        request,
                        usage: counts(1),
                    });
                }
                let total = prior + reports;
                let reported = (reports > 0).then(|| counts(reports));
                let mut done = fold.clone();
                let message = Message::Assistant(vec![AssistantItem::text("answer", 0, "hi")]);
                let (reply, _) = done.observe(SessionEvent::MessageCommitted { message });
                let reply = reply.message();
                assert_eq!(
                    done.ledger.get(request).unwrap().phase,
                    RequestPhase::Open {
                        attempt: number,
                        message: Some(reply),
                        usage: reported,
                    }
                );
                let (end, _) = done.observe(SessionEvent::ResponseCompleted {
                    attempt,
                    message: reply,
                    outcome: CompletedOutcome::Answer,
                    reasoning: Vec::new(),
                });
                let requests = done.states.take_unwritten().requests;
                let row = &requests[&request];
                assert_eq!(
                    row.phase,
                    RequestPhase::Completed {
                        attempt: number,
                        at: end.get() as i64,
                        usage: reported,
                        reply: Some(reply),
                    }
                );
                let bill = if total == 0 {
                    Usage::default()
                } else {
                    counts(total)
                };
                assert_eq!((row.attempts, row.usage), (number, bill));
                assert_eq!(row.number, RequestNumber::FIRST);
                assert_eq!(done.ledger.open(&done.agent), None);
                assert_eq!(done.ledger.latest(&done.agent), Some(request));
                assert_eq!(
                    done.state().reported,
                    reported.map(|usage| (request, usage))
                );
                assert_eq!(done.state().usage.output_tokens, total);
                let expected = failures.chunk_by(|a, b| a == b);
                assert_eq!(row.retried.len(), expected.count());
                let retried = row.retried.iter().flat_map(|run| {
                    run.delays
                        .iter()
                        .map(move |delay| (run.failure.kind(), delay.millis()))
                });
                assert!(retried.eq(failures.iter().copied().zip(1_u64..)));
                if number == 4 {
                    continue;
                }
                for kind in [ProviderErrorKind::Timeout, ProviderErrorKind::Transport] {
                    let mut retry = fold.clone();
                    let failure = AttemptFailure::Retrying {
                        message: "lost".into(),
                        kind,
                        delay: std::time::Duration::from_millis(number).into(),
                    };
                    let (at, _) = retry.observe(SessionEvent::ModelFailed { attempt, failure });
                    assert_eq!(retry.ledger.open(&retry.agent), Some(request));
                    assert_eq!(
                        retry.ledger.get(request).unwrap().phase,
                        RequestPhase::Retrying {
                            attempt: number,
                            failure: kind.error("lost"),
                            due: (at.get() + number) as i64,
                        }
                    );
                    failures.push(kind);
                    check(retry, request, failures, total);
                    failures.pop();
                }
            }
        }
        let mut fold = Fold::new();
        let (request, at) = fold.request(ModelPurpose::Agent);
        let row = fold.ledger.get(request).unwrap();
        assert_eq!(row.phase, RequestPhase::Requested);
        assert_eq!(row.requested_millis, at);
        check(fold, request, &mut Vec::new(), 0);
    }

    /// A later request, including a summary, supersedes and numbers from only
    /// its own agent's prior request, leaving both rows to write.
    #[test]
    fn requests_supersede_and_number_per_agent() {
        let mut fold = Fold::new();
        let root = fold.agent.clone();
        let child = root.child(1);
        fold.agent = child.clone();
        fold.observe(tests::agent_started(std::path::Path::new("/")));
        for agent in [&root, &child] {
            fold.agent = agent.clone();
            let (first, _) = fold.request(ModelPurpose::Agent);
            fold.observe(attempt(first, 1));
        }
        fold.states.take_unwritten();
        for agent in [child, root] {
            fold.agent = agent;
            let prior = fold.ledger.open(&fold.agent).unwrap();
            let (next, at) = fold.request(ModelPurpose::Compaction);
            let rows = fold.states.take_unwritten().requests;
            assert_eq!(
                rows[&prior].phase,
                RequestPhase::Interrupted {
                    attempt: Some(1),
                    at
                }
            );
            assert_eq!(rows[&next].number.0.get(), 2);
            assert_eq!(fold.ledger.open(&fold.agent), Some(next));
        }
    }

    #[test]
    fn settled_requests_ignore_later_interruptions() {
        let mut fold = Fold::new();
        let (request, _) = fold.request(ModelPurpose::Agent);
        fold.observe(attempt(request, 1));
        let attempt = AttemptRef {
            request,
            attempt: 1,
        };
        let refused = Failure::Refused("boom".into());
        let (end, _) = fold.observe(SessionEvent::ModelFailed {
            attempt,
            failure: AttemptFailure::Final(refused.clone()),
        });
        let failed = RequestPhase::Failed {
            attempt: Some(1),
            failure: refused.into(),
            at: end.get() as i64,
        };
        assert_eq!(fold.ledger.get(request).unwrap().phase, failed);
        let (summary, _) = fold.request(ModelPurpose::Compaction);
        let error = CompactionFault::Checkpoint(CheckpointError::StaleTodos);
        let (end, _) = fold.observe(SessionEvent::CompactionFailed {
            failure: CompactionFailure::Requested(summary),
            error: error.clone(),
        });
        assert_eq!(
            fold.ledger.get(summary).unwrap().phase,
            RequestPhase::Failed {
                attempt: None,
                failure: error.into(),
                at: end.get() as i64,
            }
        );
        let (summary, _) = fold.request(ModelPurpose::Compaction);
        let attempt = AttemptRef {
            request: summary,
            attempt: 1,
        };
        fold.observe(SessionEvent::ModelAttemptStarted(attempt));
        let checkpoint = CompactionCheckpoint {
            frontier: RecordSeq::new(1),
            summary: Default::default(),
            handover: Vec::new(),
            launched: Vec::new(),
            todos: Vec::new(),
            retained: Vec::new(),
            attempt,
            trigger: CompactionTrigger::Occupancy(100),
        };
        let (end, _) = fold.observe(SessionEvent::Compaction { checkpoint });
        fold.states.take_unwritten();
        fold.observe(SessionEvent::AgentInterrupted);
        assert_eq!(
            fold.ledger.get(summary).unwrap().phase,
            RequestPhase::Completed {
                attempt: 1,
                at: end.get() as i64,
                usage: None,
                reply: None,
            }
        );
        assert!(fold.states.take_unwritten().requests.is_empty());
    }
}
