//! The agents' current-state rows the agent fold writes, and reading them back.

use std::collections::HashMap;

use crate::db::Cells;

use super::{Db, DbResult, Encoder, corrupt, decode::*, params, requests::reported};
use crate::session::agent_state::{AgentState, Decided, Last, LastKind, Marked, Rows};
use skyhook_display::identity::AgentId;
use skyhook_display::{
    provider::protocol::UsageTotals,
    session::{
        HostCursor, ResidentLedger,
        agent_state::{Outcome, OutcomeKind},
    },
};

/// The profile of the agent row `s` applies: its `profiled` entry's.
pub(super) const PROFILED: &str = "coalesce( \
    (SELECT profile FROM model_selection WHERE entry = s.profiled), \
    (SELECT profile FROM agent_start WHERE entry = s.profiled))";

/// A last action and an outcome each select a kind and three failure columns.
pub(super) fn last(cells: &mut Cells<'_>) -> DbResult<Option<Last>> {
    let last = match cells.read()? {
        None => None,
        Some(LastKind::Awaiting) => Some(Last::Awaiting),
        Some(LastKind::Answered) => Some(Last::Answered),
        Some(LastKind::Failed) => return Ok(Some(Last::Failed(cells.read()?))),
        Some(LastKind::Refused) => return Ok(Some(Last::Refused(cells.read()?))),
    };
    cells.skip(3);
    Ok(last)
}

pub(super) fn outcome(cells: &mut Cells<'_>) -> DbResult<Option<Outcome>> {
    let outcome = match cells.read()? {
        None => None,
        Some(OutcomeKind::Completed) => Some(Outcome::Completed),
        Some(OutcomeKind::Interrupted) => Some(Outcome::Interrupted),
        Some(OutcomeKind::Failed) => return Ok(Some(Outcome::Failed(cells.read()?))),
    };
    cells.skip(3);
    Ok(outcome)
}

fn marked<T>(value: Option<T>, cells: &mut Cells<'_>) -> DbResult<Option<Marked<T>>> {
    let Some(value) = value else {
        cells.skip(2);
        return Ok(None);
    };
    Ok(Some(Marked {
        value,
        entry: cells.read()?,
        millis: cells.read()?,
    }))
}

impl Encoder {
    /// Write each changed request's and agent's row, each new model context's and what
    /// the fold decided, as the folds leave them, in the transaction of the records that
    /// changed them.
    pub(in crate::session) fn write_rows(
        &mut self,
        db: &Db,
        rows: &Rows,
        ledger: &ResidentLedger,
    ) -> DbResult<()> {
        self.write_requests(db, &rows.requests)?;
        for (agent, state) in &rows.agents {
            let row = self.agent(db, agent)?;
            let last = (state.last.as_ref()).map(|last| last.value.kind());
            let outcome = (state.outcome.as_ref()).map(|outcome| outcome.value.kind());
            let usage = state.usage;
            db.execute(
                "INSERT OR REPLACE INTO agent_state (agent, profiled, granted, todos, checkpoint, \
                   request, awaiting, occupancy, gauged, last, last_entry, outcome, outcome_entry, \
                   turn, ended, finished, finished_entry, input_tokens, cached_input_tokens, \
                   cache_write_input_tokens, output_tokens, host_events, roots, tools) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, \
                   ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)",
                params![
                    row,
                    state.profiled,
                    state.granted,
                    state.todos,
                    state.checkpoint,
                    ledger.latest(agent),
                    ledger.awaits(agent),
                    state.reported.map(|(request, _)| request),
                    state.gauged,
                    last,
                    state.last.as_ref().map(|last| last.entry),
                    outcome,
                    state.outcome.as_ref().map(|outcome| outcome.entry),
                    state.turn,
                    state.ended,
                    state.finished.map(|(turn, _)| turn),
                    state.finished.map(|(_, ended)| ended),
                    usage.input_tokens,
                    usage.cached_input_tokens,
                    usage.cache_write_input_tokens,
                    usage.output_tokens,
                    state.host_events.map(|(message, _)| message),
                    state.jobs.roots,
                    state.jobs.tools
                ],
            )?;
        }
        for (agent, purpose, context) in &rows.contexts {
            let row = self.agent(db, agent)?;
            db.execute(
                "INSERT OR REPLACE INTO agent_context (agent, purpose, context) VALUES (?1, ?2, ?3)",
                params![row, *purpose, *context],
            )?;
        }
        for decided in &rows.decided {
            match *decided {
                Decided::Answer {
                    answer,
                    request,
                    turn,
                } => db.execute(
                    "INSERT INTO answer_turn (answer, request, turn) VALUES (?1, ?2, ?3)",
                    params![answer, request, turn],
                )?,
                Decided::Failed { turn } => {
                    db.execute("INSERT INTO failed_turn (entry) VALUES (?1)", params![turn])?
                }
                Decided::Retried {
                    request,
                    first,
                    last,
                } => db.execute(
                    "INSERT OR REPLACE INTO retried_run (request, first, last) VALUES (?1, ?2, ?3)",
                    params![request, first, last],
                )?,
            };
        }
        Ok(())
    }
}

/// Every started agent's state, as its row holds it; `agents` names them by row.
pub(in crate::session) fn agent_states(
    db: &Db,
    agents: &HashMap<i64, AgentId>,
) -> DbResult<HashMap<AgentId, AgentState>> {
    let mut capabilities = grouped(
        db,
        "SELECT s.agent, c.capability FROM agent_state s \
         JOIN agent_capability c ON c.entry = s.granted",
        |_, cells| cells.read(),
    )?;
    let mut states = HashMap::with_capacity(agents.len());
    db.scan(
        "SELECT s.agent, a.available_depth, s.profiled, s.granted, s.todos, s.checkpoint, \
           s.occupancy, o.reported, o.reported_input_tokens, o.reported_cached_input_tokens, \
           o.reported_cache_write_input_tokens, o.reported_output_tokens, s.gauged, s.last, \
           lf.failure, lf.provider, lf.detail, s.last_entry, l.created_millis, s.outcome, \
           xf.failure, xf.provider, xf.detail, s.outcome_entry, x.created_millis, s.turn, \
           s.ended, s.finished, s.finished_entry, s.input_tokens, s.cached_input_tokens, \
           s.cache_write_input_tokens, s.output_tokens, s.host_events, s.roots, s.tools, \
           (SELECT h.cursor FROM message_commit hm JOIN user_part hp ON hp.message = hm.message \
             JOIN user_part_job_event h ON h.part = hp.id AND h.kind = 'host' \
             WHERE hm.entry = s.host_events) \
         FROM agent_state s JOIN agent a ON a.id = s.agent \
         LEFT JOIN request_state o ON o.request = s.occupancy \
         LEFT JOIN entry l ON l.seq = s.last_entry LEFT JOIN failure lf ON lf.entry = s.last_entry \
         LEFT JOIN entry x ON x.seq = s.outcome_entry \
         LEFT JOIN failure xf ON xf.entry = s.outcome_entry",
        Vec::new(),
        |row| {
            let mut cells = Cells::of(row);
            let id = cells.integer()?;
            let available_depth = usize::try_from(cells.integer()?).unwrap_or_default();
            let (profiled, granted, todos, checkpoint, occupancy) = cells.read()?;
            let unreported = || corrupt("an agent's occupancy names no reported request");
            let reported = match occupancy {
                Some(request) => Some((request, reported(&mut cells)?.ok_or_else(unreported)?)),
                None => {
                    cells.skip(5);
                    None
                }
            };
            let mut state = AgentState {
                profiled,
                granted,
                available_depth,
                todos,
                checkpoint,
                reported,
                capabilities: take(&mut capabilities, id).into_iter().collect(),
                gauged: cells.read()?,
                last: marked(last(&mut cells)?, &mut cells)?,
                outcome: marked(outcome(&mut cells)?, &mut cells)?,
                turn: cells.read()?,
                ended: cells.read()?,
                finished: cells
                    .read::<Option<super::RequestSeq>>()?
                    .zip(cells.read()?),
                usage: UsageTotals {
                    input_tokens: u64_of(cells.integer()?),
                    cached_input_tokens: u64_of(cells.integer()?),
                    cache_write_input_tokens: u64_of(cells.integer()?),
                    output_tokens: u64_of(cells.integer()?),
                },
                host_events: None,
                jobs: Default::default(),
            };
            let message = cells.read()?;
            state.jobs = skyhook_display::session::JobTally {
                roots: u64_of(cells.integer()?),
                tools: u64_of(cells.integer()?),
            };
            state.host_events = match (message, cells.read::<Option<i64>>()?) {
                (Some(message), Some(through)) => Some((
                    message,
                    HostCursor::try_from(through).map_err(|error| corrupt(error.to_string()))?,
                )),
                (None, None) => None,
                _ => return Err(corrupt("an agent's host events name no host event")),
            };
            let agent = agents.get(&id).cloned();
            let agent = agent.ok_or_else(|| corrupt("an agent's state names no agent"))?;
            states.insert(agent, state);
            DbResult::Ok(std::ops::ControlFlow::Continue(()))
        },
    )?;
    Ok(states)
}
