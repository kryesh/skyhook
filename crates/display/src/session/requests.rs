//! The lifecycle of model requests folded from the journal: how each request ended
//! and which committed message answered it. The fold keeps only each agent's newest
//! request and what its turn leaves open; the core writes each request's row as its
//! records change it, and what it decides of a record as a [`Fact`].
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    num::NonZeroU64,
};

use crate::config::mode::ModeName;
use crate::identity::AgentId;
use crate::{
    provider::{ProviderError, protocol::Usage},
    session::{
        AttemptFailure, AttemptRef, CompactionFailure, EventRecord, Message, MessageSeq,
        ModelCallOrigin, ModelPurpose, ProfileSnapshot, RecordSeq, RequestSeq, RetryDelay,
        SessionEvent,
    },
    session::{CompactionFault, Failure},
};
use skyhook_base::enums::Kinds;

/// Where a request is in its lifecycle. Requests are sequential per agent, so an
/// assistant message committed while the agent's newest request is open belongs to
/// it; `ResponseCompleted` confirms the link when its record lands. Times are epoch
/// milliseconds; a settled phase carries `at`, when the request left its last attempt.
#[derive(Clone, Debug, PartialEq, Eq, Kinds, serde::Serialize, serde::Deserialize)]
#[kinds(name = PhaseKind, serde(rename_all = "snake_case"))]
pub enum RequestPhase {
    /// Journaled, with no attempt started yet.
    Requested,
    /// An attempt is in flight. `message` is the assistant message it committed
    /// whose outcome has not been observed yet; `usage` what it reported.
    Open {
        attempt: u64,
        message: Option<MessageSeq>,
        usage: Option<Usage>,
    },
    /// The attempt failed and the next one starts at `due`. Only a provider
    /// failure is retried.
    Retrying {
        attempt: u64,
        failure: ProviderError,
        due: i64,
    },
    /// The last attempt failed, or none started before the request failed.
    Failed {
        attempt: Option<u64>,
        failure: RequestFailure,
        at: i64,
    },
    /// Superseded, cancelled or left open when the session stopped. `attempt` is
    /// the last one started, cut mid-stream or during its retry backoff.
    Interrupted { attempt: Option<u64>, at: i64 },
    /// `usage` is what the completed attempt reported; `reply` the message it
    /// committed, none for a summary, whose checkpoint is the record that completed it.
    Completed {
        attempt: u64,
        at: i64,
        usage: Option<Usage>,
        reply: Option<MessageSeq>,
    },
}

/// Why a request failed: its model attempt, or the compaction round it summarised for.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, serde::Serialize, serde::Deserialize)]
pub enum RequestFailure {
    #[error(transparent)]
    Model(#[from] Failure),
    #[error(transparent)]
    Compaction(#[from] CompactionFault),
}

impl ModelPurpose {
    pub fn word(self) -> &'static str {
        match self {
            Self::Agent => "Agent",
            Self::Compaction => "Compaction",
        }
    }
}

/// A request row needs neither the provider's error nor a copy of the response.
/// Backoff names the upcoming attempt, not the one that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestStatus {
    Pending,
    Receiving,
    Retrying { next: u64 },
    Failed,
    Interrupted,
    Completed,
}

impl RequestStatus {
    pub fn label(self) -> String {
        match self {
            Self::Pending => "Pending".into(),
            Self::Receiving => "Receiving".into(),
            Self::Retrying { next } => crate::words::retrying(next),
            Self::Failed => "Failed".into(),
            Self::Interrupted => "Interrupted".into(),
            Self::Completed => "Completed".into(),
        }
    }
}

impl RequestPhase {
    pub fn status(&self) -> RequestStatus {
        match self {
            Self::Requested => RequestStatus::Pending,
            Self::Open { .. } => RequestStatus::Receiving,
            Self::Retrying { attempt, .. } => RequestStatus::Retrying {
                next: attempt.saturating_add(1),
            },
            Self::Failed { .. } => RequestStatus::Failed,
            Self::Interrupted { .. } => RequestStatus::Interrupted,
            Self::Completed { .. } => RequestStatus::Completed,
        }
    }

    /// When a settled request left its last attempt; `None` while it may still
    /// produce an outcome.
    pub fn settled_at(&self) -> Option<i64> {
        match self {
            Self::Requested | Self::Open { .. } | Self::Retrying { .. } => None,
            Self::Failed { at, .. } | Self::Interrupted { at, .. } | Self::Completed { at, .. } => {
                Some(*at)
            }
        }
    }

    /// What the completed attempt reported, once the request completed.
    pub fn completed_usage(&self) -> Option<Usage> {
        match self {
            Self::Completed { usage, .. } => *usage,
            _ => None,
        }
    }

    pub fn last_attempt(&self) -> Option<u64> {
        match self {
            Self::Requested => None,
            Self::Open { attempt, .. }
            | Self::Retrying { attempt, .. }
            | Self::Completed { attempt, .. } => Some(*attempt),
            Self::Failed { attempt, .. } | Self::Interrupted { attempt, .. } => *attempt,
        }
    }
}

/// Consecutive attempts of a request, `first` through `last`, that failed alike and
/// were retried, each after its delay, in order.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailureRun {
    pub failure: ProviderError,
    pub first: u64,
    pub last: u64,
    pub delays: Vec<RetryDelay>,
}

/// A request's place among its agent's requests, compaction included, from 1. Every
/// attempt of a request keeps its number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RequestNumber(pub NonZeroU64);

impl RequestNumber {
    pub const FIRST: Self = Self(NonZeroU64::MIN);

    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl std::fmt::Display for RequestNumber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RequestRecord {
    pub agent: AgentId,
    pub number: RequestNumber,
    /// The model context it was sent under.
    pub context: RecordSeq,
    pub purpose: ModelPurpose,
    pub profile: ProfileSnapshot,
    /// The mode its agent ran in when it was requested, when it had one.
    pub mode: Option<ModeName>,
    /// The last message its history held.
    pub through: Option<MessageSeq>,
    pub requested_millis: i64,
    pub attempts: u64,
    /// Every usage report for the request, over all its attempts.
    pub usage: Usage,
    /// Its attempts' retried failures, oldest first, a run per change of failure.
    pub retried: Vec<FailureRun>,
    pub phase: RequestPhase,
    /// The record that moved it to its phase: the request itself, its attempt's start,
    /// or what settled it or failed the attempt it retries, which the phase reads.
    pub phased: RecordSeq,
}

/// A run of retries, or the final failure, which may precede the first attempt.
#[derive(Clone, Copy)]
pub enum FailedAttempts<'a> {
    Retried(&'a FailureRun),
    Final(Option<u64>, &'a RequestFailure),
}

impl FailedAttempts<'_> {
    pub fn label(self) -> String {
        match self {
            Self::Retried(run) => crate::words::attempts(run.first, run.last),
            Self::Final(Some(attempt), _) => crate::words::attempts(attempt, attempt),
            Self::Final(None, _) => String::new(),
        }
    }

    pub fn error(self) -> String {
        match self {
            Self::Retried(run) => run.failure.to_string(),
            Self::Final(_, failure) => failure.to_string(),
        }
    }

    pub fn waited(self) -> Option<String> {
        let Self::Retried(run) = self else {
            return None;
        };
        let delays: Vec<_> = run
            .delays
            .iter()
            .map(|delay| crate::words::duration(delay.millis() as i64))
            .collect();
        (!delays.is_empty()).then(|| format!("retried after {}", delays.join(", then ")))
    }
}

impl RequestRecord {
    /// Read a pending request as interrupted without advancing its phase record.
    pub fn stop(&mut self, at: i64) -> bool {
        if self.phase.settled_at().is_some() {
            return false;
        }
        self.phase = RequestPhase::Interrupted {
            attempt: self.phase.last_attempt(),
            at,
        };
        true
    }

    /// Consecutive attempts that failed alike share a line. The terminal failure
    /// always gets its own line, even when it matches the last retry.
    pub fn failures(&self) -> impl Iterator<Item = FailedAttempts<'_>> {
        let retried = self.retried.iter().map(FailedAttempts::Retried);
        let failed = match &self.phase {
            RequestPhase::Failed {
                attempt, failure, ..
            } => Some(FailedAttempts::Final(*attempt, failure)),
            _ => None,
        };
        retried.chain(failed)
    }

    /// Count `attempt`, whose failure its phase retries after `delay`, into its runs.
    fn retry(&mut self, attempt: u64, delay: RetryDelay) {
        let RequestPhase::Retrying { failure, .. } = &self.phase else {
            return;
        };
        match self.retried.last_mut() {
            Some(run) if run.failure == *failure && run.last + 1 == attempt => {
                run.last = attempt;
                run.delays.push(delay);
            }
            _ => self.retried.push(FailureRun {
                failure: failure.clone(),
                first: attempt,
                last: attempt,
                delays: vec![delay],
            }),
        }
    }

    /// How long it took from its request to when it settled; none while it may still
    /// produce an outcome.
    pub fn took_millis(&self) -> Option<i64> {
        let settled = self.phase.settled_at()?;
        Some(settled.saturating_sub(self.requested_millis).max(0))
    }
}

/// Each agent's newest request and what its turn leaves open: the part of the
/// ledger live work reads, bounded by the session's agents rather than its history.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ResidentLedger {
    /// Each agent's newest request, whatever its phase.
    latest: HashMap<AgentId, RequestSeq>,
    /// Those requests.
    requests: BTreeMap<RequestSeq, RequestRecord>,
    /// Calls without a result, by agent and call id, with the message that made
    /// each and its tool name, in commit order.
    unanswered: indexmap::IndexMap<(AgentId, String), (MessageSeq, String)>,
    /// Agents whose newest history is input their model has yet to answer: a
    /// prompt, a notification or results, until a response or the turn's end.
    awaiting: BTreeSet<AgentId>,
    /// Each agent's newest model context of each purpose: the only one its next
    /// request of that purpose may name.
    contexts: HashMap<AgentId, HashMap<ModelPurpose, (RecordSeq, ProfileSnapshot)>>,
    /// The mode each agent runs in, of those that run in one.
    modes: HashMap<AgentId, ModeName>,
    /// The previous record, when it failed a request for good, with that request.
    failure: Option<(RecordSeq, RequestSeq)>,
}

/// What folding a record decided that presenting it reads beyond the record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Fact {
    /// An assistant message, committed under this request.
    Answers(RequestSeq),
    /// A tool result, answering a call of this assistant message.
    Answered(MessageSeq),
    /// A failed turn, ended on its request's failure, which reports it.
    EndedOn,
}

/// What one record changed of a [`ResidentLedger`].
#[derive(Default)]
pub struct Folded {
    /// The requests it changed: one it interrupted, then one it named.
    pub changed: [Option<RequestSeq>; 2],
    /// The agent's previous request, which a newer one replaced, as it left it.
    pub superseded: Option<(RequestSeq, RequestRecord)>,
    pub fact: Option<Fact>,
}

/// Ledgers are equal when they hold the same requests and turns; a failure is
/// decided by the record right after it.
impl PartialEq for ResidentLedger {
    fn eq(&self, other: &Self) -> bool {
        (self.latest == other.latest)
            && (self.requests == other.requests)
            && (self.unanswered == other.unanswered)
            && (self.awaiting == other.awaiting)
            && (self.contexts == other.contexts)
            && (self.modes == other.modes)
    }
}

impl ResidentLedger {
    /// The ledger the rows hold: each agent's newest `requests`, its newest model
    /// contexts and the mode it runs in, the calls no result answers yet, and the agents
    /// `awaiting` their model.
    pub fn opened(
        requests: BTreeMap<RequestSeq, RequestRecord>,
        contexts: HashMap<AgentId, HashMap<ModelPurpose, (RecordSeq, ProfileSnapshot)>>,
        modes: HashMap<AgentId, ModeName>,
        unanswered: indexmap::IndexMap<(AgentId, String), (MessageSeq, String)>,
        awaiting: BTreeSet<AgentId>,
    ) -> Self {
        let latest = (requests.iter())
            .map(|(request, record)| (record.agent.clone(), *request))
            .collect();
        Self {
            latest,
            requests,
            unanswered,
            awaiting,
            contexts,
            modes,
            failure: None,
        }
    }

    /// Fold one record, returning what it changed.
    pub fn fold(&mut self, record: &EventRecord) -> Folded {
        let (at, agent, by) = (record.timestamp_millis, &record.agent, record.sequence);
        let mut folded = Folded::default();
        let failed = self.failure.take();
        // The request the record names, and a pending one it interrupted.
        let (mut named, mut interrupted) = (None, None);
        match &record.event {
            SessionEvent::AgentStarted {
                mode: Some(mode), ..
            }
            | SessionEvent::ModeChanged { mode, .. } => {
                self.modes.insert(agent.clone(), mode.name.clone());
            }
            SessionEvent::ModelContext { context } => {
                let newest = (record.sequence, context.profile.clone());
                let contexts = self.contexts.entry(agent.clone()).or_default();
                contexts.insert(context.purpose, newest);
            }
            SessionEvent::ModelRequested {
                context, through, ..
            } => {
                let named_context = (self.contexts.get(agent).into_iter().flatten())
                    .find(|(_, (newest, _))| newest == context);
                let Some((&purpose, (_, profile))) = named_context else {
                    return folded;
                };
                let profile = profile.clone();
                // A newer request supersedes whatever the previous one left pending.
                interrupted = self.interrupt(agent, record);
                let number = self
                    .latest_number(agent)
                    .map_or(RequestNumber::FIRST, RequestNumber::next);
                let request = record.sequence.request();
                self.requests.insert(
                    request,
                    RequestRecord {
                        agent: agent.clone(),
                        number,
                        context: *context,
                        purpose,
                        profile,
                        mode: self.modes.get(agent).cloned(),
                        through: *through,
                        requested_millis: at,
                        attempts: 0,
                        usage: Usage::default(),
                        retried: Vec::new(),
                        phase: RequestPhase::Requested,
                        phased: record.sequence,
                    },
                );
                if let Some(previous) = self.latest.insert(agent.clone(), request) {
                    folded.superseded = self.requests.remove_entry(&previous);
                }
                named = Some(request);
            }
            SessionEvent::ModelAttemptStarted(attempt)
                if let Some(request) = self.requests.get_mut(&attempt.request) =>
            {
                named = Some(attempt.request);
                request.attempts += 1;
                request.phase = RequestPhase::Open {
                    attempt: attempt.attempt,
                    message: None,
                    usage: None,
                };
                request.phased = record.sequence;
            }
            SessionEvent::MessageCommitted {
                message: Message::Assistant(items),
            } => {
                self.awaiting.remove(agent);
                for call in items.iter().filter_map(|item| item.call()) {
                    let key = (agent.clone(), call.id().to_owned());
                    let made = (record.sequence.message(), call.name().to_owned());
                    self.unanswered.insert(key, made);
                }
                if let Some(&request) = self.latest.get(agent)
                    && let Some(open) = self.requests.get_mut(&request)
                    && let RequestPhase::Open { message, .. } = &mut open.phase
                {
                    *message = Some(record.sequence.message());
                    folded.fact = Some(Fact::Answers(request));
                    named = Some(request);
                }
            }
            SessionEvent::ModelFailed { attempt, failure } => {
                let (attempt, request) = (attempt.attempt, attempt.request);
                named = self.settle(request, by, |_| match failure {
                    AttemptFailure::Final(failure) => RequestPhase::Failed {
                        attempt: Some(attempt),
                        failure: failure.clone().into(),
                        at,
                    },
                    AttemptFailure::Retrying {
                        message,
                        kind,
                        delay,
                    } => RequestPhase::Retrying {
                        attempt,
                        failure: kind.error(message.clone()),
                        due: at.saturating_add_unsigned(delay.millis()),
                    },
                });
                match failure {
                    AttemptFailure::Final(_) => self.failure = Some((by, request)),
                    AttemptFailure::Retrying { delay, .. } => {
                        if let Some(record) = self.requests.get_mut(&request) {
                            record.retry(attempt, *delay);
                        }
                    }
                }
            }
            SessionEvent::ModelAttemptInterrupted(attempt) => {
                named = self.settle(attempt.request, by, |_| RequestPhase::Interrupted {
                    attempt: Some(attempt.attempt),
                    at,
                });
            }
            // The response's commit, in the same transaction, attributed its message.
            SessionEvent::ResponseCompleted {
                attempt, message, ..
            } => {
                named = self.complete(*attempt, record, Some(*message));
            }
            SessionEvent::Compaction { checkpoint } => {
                named = self.complete(checkpoint.attempt, record, None);
            }
            SessionEvent::CompactionFailed { failure, error } => {
                let (request, attempt) = match failure {
                    CompactionFailure::BeforeRequest => return folded,
                    CompactionFailure::Requested(request) => (*request, None),
                    CompactionFailure::Attempted(attempt) => {
                        (attempt.request, Some(attempt.attempt))
                    }
                };
                if *error != CompactionFault::Interrupted {
                    self.failure = Some((by, request));
                }
                // What a summary attempt settled itself, such as its model failure, stands.
                if self.open(agent) == Some(request) {
                    named = self.settle(request, by, |_| match error {
                        CompactionFault::Interrupted => RequestPhase::Interrupted { attempt, at },
                        error => RequestPhase::Failed {
                            attempt,
                            failure: error.clone().into(),
                            at,
                        },
                    });
                }
            }
            SessionEvent::Usage { request, usage }
                if let Some(record) = self.requests.get_mut(request) =>
            {
                record.usage.accumulate(*usage);
                if let RequestPhase::Open {
                    usage: reported, ..
                } = &mut record.phase
                {
                    reported.get_or_insert_default().accumulate(*usage);
                }
                named = Some(*request);
            }
            SessionEvent::MessageCommitted {
                message: Message::Tool(result),
            } => {
                let key = (agent.clone(), result.call_id.clone());
                if let Some((message, _)) = self.unanswered.shift_remove(&key) {
                    folded.fact = Some(Fact::Answered(message));
                }
                self.awaiting.insert(agent.clone());
            }
            SessionEvent::MessageCommitted {
                message: Message::User(_) | Message::State(_),
            } => {
                self.awaiting.insert(agent.clone());
            }
            SessionEvent::AgentFailed { failure } => {
                self.awaiting.remove(agent);
                // A correction can displace a retry but fail admission before
                // another request supersedes it.
                interrupted = self.interrupt(agent, record);
                let ended = failed.filter(|(failed, request)| {
                    failed.next() == by && self.ended_on(agent, *request, failure)
                });
                folded.fact = ended.map(|_| Fact::EndedOn);
            }
            SessionEvent::AgentInterrupted => {
                self.awaiting.remove(agent);
                interrupted = self.interrupt(agent, record);
            }
            _ => {}
        }
        folded.changed = [interrupted, named];
        folded
    }

    /// Move `request` to `phase` as the record `by` does. Returns the request when the
    /// ledger has it.
    fn settle(
        &mut self,
        request: RequestSeq,
        by: RecordSeq,
        phase: impl FnOnce(&RequestPhase) -> RequestPhase,
    ) -> Option<RequestSeq> {
        let record = self.requests.get_mut(&request)?;
        record.phase = phase(&record.phase);
        record.phased = by;
        Some(request)
    }

    /// Complete `attempt` with the usage it reported and the message it committed, as
    /// `by` does.
    fn complete(
        &mut self,
        attempt: AttemptRef,
        by: &EventRecord,
        reply: Option<MessageSeq>,
    ) -> Option<RequestSeq> {
        self.settle(attempt.request, by.sequence, |phase| {
            RequestPhase::Completed {
                attempt: attempt.attempt,
                at: by.timestamp_millis,
                usage: match phase {
                    RequestPhase::Open { usage, .. } => *usage,
                    _ => None,
                },
                reply,
            }
        })
    }

    /// Close the agent's pending request, if any, as interrupted by `by`, returning it.
    fn interrupt(&mut self, agent: &AgentId, by: &EventRecord) -> Option<RequestSeq> {
        let request = self.open(agent)?;
        self.settle(request, by.sequence, |phase| RequestPhase::Interrupted {
            attempt: phase.last_attempt(),
            at: by.timestamp_millis,
        })
    }

    /// Whether `agent`'s turn, failing with `failure` right behind the record that
    /// failed `request`, ended on that request's failure. A turn ends on a request's
    /// failure only in its record's commit, and only as that failure: one a turn
    /// recovered from can sit right ahead of the end of another, such as a refusal at
    /// the boundary after it.
    fn ended_on(&self, agent: &AgentId, request: RequestSeq, failure: &Failure) -> bool {
        self.requests.get(&request).is_some_and(|request| {
            &request.agent == agent
                && match &request.phase {
                    RequestPhase::Failed {
                        failure: RequestFailure::Model(ended),
                        ..
                    } => ended == failure,
                    RequestPhase::Failed { .. } => true,
                    _ => false,
                }
        })
    }

    /// Read every pending request as interrupted at `at`, as a session whose
    /// work stopped leaves it, returning those it changed.
    pub fn stop(&mut self, at: i64) -> Vec<RequestSeq> {
        self.requests
            .iter_mut()
            .filter_map(|(request, record)| record.stop(at).then_some(*request))
            .collect()
    }

    /// `request`, while it is its agent's newest.
    pub fn get(&self, request: RequestSeq) -> Option<&RequestRecord> {
        self.requests.get(&request)
    }

    /// A page can see a commit before the observation does. Prefer the live
    /// request on a tie: stopping the session settles it without a new record.
    pub fn freshest<'a>(
        &'a self,
        request: RequestSeq,
        page: Option<&'a RequestRecord>,
    ) -> Option<&'a RequestRecord> {
        match (self.get(request), page) {
            (Some(live), Some(page)) if page.phased > live.phased => Some(page),
            (live, page) => live.or(page),
        }
    }

    /// Each agent's newest request, in sequence order.
    pub fn iter(&self) -> impl Iterator<Item = (RequestSeq, &RequestRecord)> {
        self.requests.iter().map(|(seq, record)| (*seq, record))
    }

    /// The agent's newest request, whatever its phase.
    pub fn latest(&self, agent: &AgentId) -> Option<RequestSeq> {
        self.latest.get(agent).copied()
    }

    /// The newest number also counts all requests so far, including compactions.
    pub fn latest_number(&self, agent: &AgentId) -> Option<RequestNumber> {
        self.get(self.latest(agent)?).map(|request| request.number)
    }

    /// The agent's newest request while it is still pending.
    pub fn open(&self, agent: &AgentId) -> Option<RequestSeq> {
        self.latest(agent)
            .filter(|request| self.requests[request].phase.settled_at().is_none())
    }

    /// Whether a model selection can steer the agent out of retry backoff.
    pub fn retrying(&self, agent: &AgentId) -> bool {
        self.latest(agent).is_some_and(|request| {
            matches!(self.requests[&request].phase, RequestPhase::Retrying { .. })
        })
    }

    /// The agent's newest model context of `purpose`.
    pub fn context(&self, agent: &AgentId, purpose: ModelPurpose) -> Option<RecordSeq> {
        let contexts = self.contexts.get(agent)?;
        contexts.get(&purpose).map(|(context, _)| *context)
    }

    /// Whether the agent's newest history is input its model has yet to answer.
    pub fn awaits(&self, agent: &AgentId) -> bool {
        self.awaiting.contains(agent)
    }

    /// Calls committed responses made that no result answers yet, with the
    /// message that made them and their tool names, in commit order.
    pub fn unanswered(&self) -> impl Iterator<Item = (&AgentId, ModelCallOrigin, &str)> {
        let calls = self.unanswered.iter();
        calls.map(|((agent, call), (message, name))| {
            let origin = ModelCallOrigin {
                message: *message,
                call_id: call.clone(),
            };
            (agent, origin, name.as_str())
        })
    }

    /// The agents whose turn the journal leaves open: a request without its
    /// outcome, a call without its result, or input not yet answered.
    pub fn open_turns(&self) -> BTreeSet<&AgentId> {
        let requesting = (self.latest.keys()).filter(|agent| self.open(agent).is_some());
        let calling = self.unanswered.keys().map(|(agent, _)| agent);
        requesting.chain(calling).chain(&self.awaiting).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::SessionId;
    use crate::provider::protocol::{AssistantItem, ToolCall, ToolResult};
    use crate::session::tests::{attempt, profile, record, requested};

    /// One agent's records, each folded into a ledger as it is appended.
    struct Journal {
        agent: AgentId,
        ledger: ResidentLedger,
        next: u64,
    }

    impl Journal {
        fn new() -> Self {
            Self {
                agent: AgentId::root(SessionId::from_bytes([7; 16])),
                ledger: ResidentLedger::default(),
                next: 1,
            }
        }

        /// Append `event`: where it landed and what the ledger decided of it.
        fn record(&mut self, event: SessionEvent) -> (RecordSeq, Option<Fact>) {
            let record = record(&self.agent, self.next, event);
            self.next += 1;
            (record.sequence, self.ledger.fold(&record).fact)
        }

        /// An agent request whose first attempt fails for good with `failure`.
        fn failed(&mut self, failure: Failure) {
            let context = crate::session::event::tests::context(ModelPurpose::Agent, profile());
            let (context, _) = self.record(SessionEvent::ModelContext { context });
            let request = self.record(requested(context)).0.request();
            self.record(attempt(request, 1));
            self.record(SessionEvent::ModelFailed {
                attempt: AttemptRef {
                    request,
                    attempt: 1,
                },
                failure: AttemptFailure::Final(failure),
            });
        }
    }

    #[test]
    fn a_stop_overrides_the_pages_open_attempt_without_a_new_record() {
        let mut journal = Journal::new();
        let context = crate::session::event::tests::context(ModelPurpose::Agent, profile());
        let (context, _) = journal.record(SessionEvent::ModelContext { context });
        let request = journal.record(requested(context)).0.request();
        journal.record(attempt(request, 1));
        let page = journal.ledger.get(request).unwrap().clone();
        journal.ledger.stop(3000);
        let shown = journal.ledger.freshest(request, Some(&page)).unwrap();
        assert_eq!(
            shown.phase,
            RequestPhase::Interrupted {
                attempt: Some(1),
                at: 3000
            }
        );
    }

    /// A turn ends on its request's failure only as that failure: another one
    /// right behind a failure the turn recovered from, such as a refusal at
    /// the boundary after an overflow, is not that request's.
    #[test]
    fn a_turn_ends_on_a_request_failure_only_as_that_failure() {
        let mut journal = Journal::new();
        let boom = || Failure::Other("boom".into());
        journal.failed(boom());
        let refused = Failure::Other("refused".into());
        let (_, fact) = journal.record(SessionEvent::AgentFailed { failure: refused });
        assert_eq!(fact, None);
        journal.failed(boom());
        let (_, fact) = journal.record(SessionEvent::AgentFailed { failure: boom() });
        assert_eq!(fact, Some(Fact::EndedOn));
    }

    #[test]
    fn retries_keep_the_request_number_and_a_final_failure_is_separate() {
        use crate::provider::ProviderErrorKind;
        let mut journal = Journal::new();
        let context = crate::session::event::tests::context(ModelPurpose::Agent, profile());
        let (context, _) = journal.record(SessionEvent::ModelContext { context });
        let request = journal.record(requested(context)).0.request();
        assert_eq!(
            journal.ledger.get(request).unwrap().phase.status().label(),
            "Pending"
        );
        for (n, seconds) in [(1, 4), (2, 9)] {
            journal.record(attempt(request, n));
            assert_eq!(
                journal.ledger.get(request).unwrap().phase.status().label(),
                "Receiving"
            );
            journal.record(SessionEvent::ModelFailed {
                attempt: AttemptRef {
                    request,
                    attempt: n,
                },
                failure: AttemptFailure::Retrying {
                    message: "over capacity".into(),
                    kind: ProviderErrorKind::Unavailable,
                    delay: std::time::Duration::from_secs(seconds).into(),
                },
            });
        }
        assert_eq!(
            journal.ledger.get(request).unwrap().phase.status().label(),
            "Retrying · attempt 3"
        );
        assert_eq!(
            journal.ledger.latest_number(&journal.agent),
            Some(RequestNumber::FIRST)
        );
        journal.record(attempt(request, 3));
        journal.record(SessionEvent::ModelFailed {
            attempt: AttemptRef {
                request,
                attempt: 3,
            },
            failure: AttemptFailure::Final(Failure::Other("stopped".into())),
        });
        let lines: Vec<_> = journal.ledger.get(request).unwrap().failures().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].label(), "attempts 1–2");
        assert_eq!(
            lines[0].waited().as_deref(),
            Some("retried after 4.0s, then 9.0s")
        );
        assert_eq!(lines[1].label(), "attempt 3");
        assert_eq!(lines[1].error(), "stopped");
        let context = crate::session::event::tests::context(ModelPurpose::Compaction, profile());
        let (context, _) = journal.record(SessionEvent::ModelContext { context });
        let early = journal.record(requested(context)).0.request();
        journal.record(SessionEvent::CompactionFailed {
            failure: CompactionFailure::Requested(early),
            error: CompactionFault::Other("before sending".into()),
        });
        let early = journal.ledger.get(early).unwrap();
        assert_eq!(early.number, RequestNumber::FIRST.next());
        assert_eq!(early.attempts, 0);
        let failure = early.failures().next().unwrap();
        assert_eq!(failure.label(), "");
        assert_eq!(failure.error(), "before sending");
    }

    /// A result answers its agent's unanswered call of that id.
    #[test]
    fn results_answer_the_calls_they_name() {
        let mut journal = Journal::new();
        let call = |id: &str, index| {
            let call = ToolCall::new(id, "exec", serde_json::json!({})).unwrap();
            AssistantItem::tool_call(id, index, call)
        };
        let (made, _) = journal.record(SessionEvent::MessageCommitted {
            message: Message::Assistant(vec![call("a", 0), call("b", 1)]),
        });
        let result = |id: &str| SessionEvent::MessageCommitted {
            message: Message::Tool(ToolResult {
                call_id: id.into(),
                name: "exec".into(),
                result: serde_json::Value::Null.into(),
                images: Vec::new(),
                is_error: false,
            }),
        };
        let (_, fact) = journal.record(result("b"));
        assert_eq!(fact, Some(Fact::Answered(made.message())));
        let unanswered: Vec<_> = (journal.ledger.unanswered())
            .map(|(agent, origin, name)| (agent, origin.call_id, name))
            .collect();
        assert_eq!(unanswered, [(&journal.agent, "a".to_owned(), "exec")]);
    }
}
