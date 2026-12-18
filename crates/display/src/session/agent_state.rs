//! What folding an agent's records shows of its turns: when its open turn began, the
//! occupancy its context gauge shows, and how its work last ended.
use std::collections::HashMap;

use crate::identity::AgentId;
use crate::session::{
    AgentSummary, AgentsPage, CompletedOutcome, EventRecord, Failure, ModelPurpose, RequestSeq,
    ResidentLedger, SessionEvent,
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

/// Each agent's turns as its records leave them (epoch milliseconds): one runs from the
/// first model request after the last turn ended until a response ends it without calling
/// tools or the agent stops, each record's own time, so a turn reads the same live and
/// read again.
#[derive(Clone, Debug, Default)]
pub struct Turns {
    /// When each agent inside a turn began it.
    open: HashMap<AgentId, i64>,
    /// When each agent's latest finished turn began and ended.
    finished: HashMap<AgentId, (i64, i64)>,
}

impl Turns {
    /// The turns `page` read.
    pub fn read(page: &AgentsPage) -> Self {
        let mut turns = Self::default();
        for AgentSummary {
            agent,
            turn,
            finished,
            ..
        } in &page.agents
        {
            turns.open.extend(turn.map(|turn| (agent.clone(), turn)));
            (turns.finished).extend(finished.map(|finished| (agent.clone(), finished)));
        }
        turns
    }

    /// Fold one record after `ledger` has.
    pub fn observe(&mut self, record: &EventRecord, ledger: &ResidentLedger) {
        match turn_step(record, ledger) {
            Some(TurnStep::Begins) => {
                (self.open)
                    .entry(record.agent.clone())
                    .or_insert(record.timestamp_millis);
            }
            Some(TurnStep::Ends) => {
                if let Some(began) = self.open.remove(&record.agent) {
                    let turn = (began, record.timestamp_millis);
                    self.finished.insert(record.agent.clone(), turn);
                }
            }
            None => {}
        }
    }

    /// When the agent's open turn began.
    pub fn started(&self, agent: &AgentId) -> Option<i64> {
        self.open.get(agent).copied()
    }

    /// When the agent's latest finished turn began and ended.
    pub fn finished(&self, agent: &AgentId) -> Option<(i64, i64)> {
        self.finished.get(agent).copied()
    }
}
