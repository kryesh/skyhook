//! What folding an agent's records shows of its turns: when its open turn began, the
//! occupancy its context gauge shows, and how its work last ended.
use std::collections::HashMap;

use crate::identity::AgentId;
use crate::session::{
    CompletedOutcome, EventRecord, Failure, ModelPurpose, RequestSeq, ResidentLedger, SessionEvent,
};
use skyhook_base::enums::Kinds;

/// How an agent's work last ended since its latest request: an idle root that was
/// interrupted completed.
#[derive(Clone, Debug, PartialEq, Kinds)]
#[kinds(name = OutcomeKind, serde(rename_all = "snake_case"))]
pub enum Outcome {
    Completed,
    Interrupted,
    Failed(Failure),
}

/// How a record moves its agent's turn.
pub enum TurnStep {
    Begins,
    Ends,
}

/// How `record`, which `ledger` has folded, moves its agent's turn: the first agent
/// request after the last turn ended begins one, and a response that calls no tools
/// or the agent stopping ends it.
pub fn turn_step(record: &EventRecord, ledger: &ResidentLedger) -> Option<TurnStep> {
    match &record.event {
        SessionEvent::ModelRequested { .. } => ledger
            .get(record.sequence.request())
            .filter(|request| request.purpose == ModelPurpose::Agent)
            .map(|_| TurnStep::Begins),
        SessionEvent::ResponseCompleted { outcome, .. }
            if *outcome != CompletedOutcome::ToolUse =>
        {
            Some(TurnStep::Ends)
        }
        SessionEvent::AgentCompleted
        | SessionEvent::AgentInterrupted
        | SessionEvent::AgentFailed { .. } => Some(TurnStep::Ends),
        _ => None,
    }
}

/// What `record`, which `ledger` has folded, makes its agent's context gauge show:
/// the completed request whose response reported its occupancy, with that occupancy,
/// or nothing once a checkpoint replaced the history it measured.
pub fn gauged<'a>(
    ledger: &'a ResidentLedger,
    record: &EventRecord,
) -> Option<Option<(RequestSeq, &'a crate::session::RequestRecord, u64)>> {
    match &record.event {
        SessionEvent::Compaction { .. } => Some(None),
        // Only an agent's own requests complete responses; a summary installs a checkpoint.
        SessionEvent::ResponseCompleted { attempt, .. } => {
            let request = ledger.get(attempt.request)?;
            let tokens = request.phase.completed_usage()?.occupancy()?;
            Some(Some((attempt.request, request, tokens)))
        }
        _ => None,
    }
}

/// Agents inside a turn, with when it began (epoch milliseconds): from the first
/// model request after the last turn ended, until a response ends it without
/// calling tools or the agent stops.
#[derive(Clone, Debug, Default)]
pub struct Turns(HashMap<AgentId, i64>);

impl Turns {
    /// Fold one record after `ledger` has, returning when the turn it ended began.
    pub fn observe(&mut self, record: &EventRecord, ledger: &ResidentLedger) -> Option<i64> {
        match turn_step(record, ledger)? {
            TurnStep::Begins => {
                (self.0)
                    .entry(record.agent.clone())
                    .or_insert(record.timestamp_millis);
                None
            }
            TurnStep::Ends => self.0.remove(&record.agent),
        }
    }

    /// When the agent's open turn began.
    pub fn started(&self, agent: &AgentId) -> Option<i64> {
        self.0.get(agent).copied()
    }
}

/// Agents inside a turn, with when it began.
impl FromIterator<(AgentId, i64)> for Turns {
    fn from_iter<I: IntoIterator<Item = (AgentId, i64)>>(turns: I) -> Self {
        Self(turns.into_iter().collect())
    }
}
