//! What the core keeps of each running agent: its turn, inbox and wake window. A
//! parked child holds nothing.
use super::inbox::Window;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    ops::Bound,
};

use super::{
    AgentCommand, HarnessError, TurnFailure,
    queue::{Input, Row},
};
use crate::session::{CoreState, Dirty, agent_state::Last};
use skyhook_display::agent::{RowId, Seen};
use skyhook_display::identity::AgentId;
use skyhook_display::provider::model::ModelRef;
use skyhook_display::session::{AgentActivity, ModelPurpose, ObservedActivity, RequestPhase};

/// The agents whose loops run, and whether they take deliveries. Every change
/// to a running agent's facts marks it for the waits that read it.
#[derive(Default)]
pub(crate) struct Agents {
    running: BTreeMap<AgentId, AgentFacts>,
    flow: Flow,
    activation: Activation,
    resuming: super::resume::Waiting,
    /// The asks each issuer is batching.
    questions: super::questions::Batches,
    /// How many loops of each child have ended.
    ended: HashMap<AgentId, u64>,
    /// The name the next queued row takes.
    rows: u64,
    /// The revision of the first publication that showed the root's queue held,
    /// while it is: a viewer whose snapshot holds it has seen the stop.
    shown: Option<u64>,
    /// Whether a stop held the root's queue as the waits last read it.
    holding: bool,
    dirty: Dirty,
}

/// Whether agents take their deliveries. An interrupt that stops anything pauses
/// the session until `continue` or new input opens it: what jobs deliver
/// meanwhile stays pending, and the next request carries it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Flow {
    #[default]
    Open,
    Paused,
}

/// Whether a reopened session is being activated: its root prepared to run, then its
/// product's set-up of it. A call that finds it so joins that activation rather than
/// starting it again, and does its work once the activation has ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Activation {
    #[default]
    Idle,
    Preparing,
    /// The session runs, but its product's set-up of it failed: the next call runs that
    /// again before its work.
    Unset,
}

impl std::ops::Deref for Agents {
    type Target = BTreeMap<AgentId, AgentFacts>;
    fn deref(&self) -> &Self::Target {
        &self.running
    }
}

pub(crate) struct AgentFacts {
    /// Changed only by `set_turn`, which keeps `since`.
    pub(super) turn: Turn,
    /// When the turn last began or stopped being busy (epoch milliseconds).
    pub(super) since: i64,
    /// Commands in arrival order: senders never wait for the agent.
    pub(super) inbox: VecDeque<AgentCommand>,
    pub(super) window: Window,
    pub(super) invocation: Invocation,
    /// The token of the work it last took, which an interrupt cancels.
    pub(super) turn_token: tokio_util::sync::CancellationToken,
    /// Input for its request boundaries, in the order it was queued.
    pub(super) queue: Vec<Row>,
    /// Whether the root's own turn an interrupt or a failure stopped holds its
    /// queue for `continue` or a new prompt. Never while its turn is busy: the turn
    /// going on takes it.
    pub(super) stopped: bool,
    /// The model chosen for the root while it was in a turn, for its work naming none.
    /// In memory only: the work it runs journals the switch.
    pub(super) chosen: super::selection::Chosen,
}

/// Where a turn that goes on rests again if what it took runs no turn.
#[derive(Clone, Debug)]
pub(super) struct Resting {
    pub(super) turn: Turn,
    stopped: bool,
}

impl AgentFacts {
    /// Move to `turn`, returning where it rested: entering or leaving a busy turn
    /// starts its time, and a turn that goes on takes the stop that held its queue.
    pub(super) fn set_turn(&mut self, turn: Turn) -> Resting {
        if turn.between_turns() != self.turn.between_turns() {
            self.since = chrono::Utc::now().timestamp_millis();
        }
        let stopped = match turn {
            Turn::Busy => std::mem::take(&mut self.stopped),
            _ => self.stopped,
        };
        let turn = std::mem::replace(&mut self.turn, turn);
        Resting { turn, stopped }
    }

    pub(super) fn resting(&self) -> Resting {
        let (turn, stopped) = (self.turn.clone(), self.stopped);
        Resting { turn, stopped }
    }

    /// Rest at `resting` again, as work that ran no turn leaves it: what it claimed
    /// is queued again, held where it was stopped.
    pub(super) fn rest_at(&mut self, resting: Resting) {
        self.set_turn(resting.turn);
        self.stopped = resting.stopped;
        self.queue.iter_mut().for_each(|row| row.claimed = false);
    }

    /// Stop the work it took, as an interrupt does: `Stopping` until its loop
    /// unwinds that work, or interrupted at once while that work is a
    /// `continue` claim its loop has yet to take, as only a claim queues one.
    pub(super) fn stop(&mut self) {
        let claimed =
            (self.inbox.iter()).any(|command| matches!(command, AgentCommand::Continue { .. }));
        self.set_turn(if claimed { INTERRUPTED } else { Turn::Stopping });
        self.turn_token.cancel();
    }
}

/// The turn an interrupt stopped.
pub(super) const INTERRUPTED: Turn = Turn::Parked(TurnFailure::Interrupted);

/// Where an agent's loop is, as interrupt and continue read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Turn {
    Idle,
    /// From taking work that begins a turn until that turn ends, or commits its answer with
    /// nothing left to carry. Only a busy turn requests, commits a response or
    /// makes calls.
    Busy,
    /// An interrupted turn still waiting on the foreground child invocations it
    /// holds. `continue` makes it busy again, as does cancelling a job it holds;
    /// a wait that ends otherwise parks it interrupted.
    Held,
    /// A turn an interrupt stopped whose loop has yet to unwind the work it
    /// took. It reads interrupted, but nothing claims it, or what it would
    /// hold, until its loop parks it so.
    Stopping,
    /// The last turn ended without an answer: only input or `continue` resumes
    /// it, and deliveries wait for that request. A turn whose tree its owner
    /// cancelled is parked `Cancelled` until it ends as it unwinds.
    Parked(TurnFailure),
    /// An idle or held turn whose tree was cancelled, as closing cancels every
    /// tree: it reads as it was and takes no work, so nothing makes it busy
    /// again. A held one ends interrupted once its wait does.
    Cancelled(Was),
}

/// What a turn was when its tree was cancelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Was {
    Idle,
    Held,
}

impl Turn {
    fn between_turns(&self) -> bool {
        !matches!(self, Self::Busy | Self::Held | Self::Cancelled(Was::Held))
    }

    /// Whether an interrupt stopped it, unwound or not.
    pub(super) fn interrupted(&self) -> bool {
        matches!(
            self,
            Self::Stopping | Self::Parked(TurnFailure::Interrupted)
        )
    }
}

/// `agent`'s loop is gone, which its owner's parking reads, and with a child's loop
/// its contract.
pub(super) fn end_loop(state: &mut CoreState, agent: &AgentId) -> Option<AgentFacts> {
    state.contracts.release(agent);
    state.agents.remove(agent)
}

/// Each agent's activity as the session's state reads: see [`activity`].
pub(crate) fn activities(state: &CoreState) -> HashMap<AgentId, ObservedActivity> {
    let activity = |agent: &AgentId| Some((agent.clone(), activity(state, agent)?));
    observed_agents(state).filter_map(activity).collect()
}

/// The agents with an activity: those that run, and the root, as its journal
/// leaves its last turn.
pub(crate) fn observed_agents(state: &CoreState) -> impl Iterator<Item = &AgentId> {
    let running = &state.agents.running;
    let held = (state.contracts.agents()).filter(|agent| !running.contains_key(*agent));
    running.keys().chain(held)
}

/// `agent`'s activity as the session's state reads: a running agent's from its
/// turn, its open request and its jobs; the root's, before it runs, as its
/// journal leaves it, since its last turn. A parked child has none. A session
/// that no longer runs reads a busy one as interrupted at its last activity.
pub(crate) fn activity(state: &CoreState, agent: &AgentId) -> Option<ObservedActivity> {
    let agents = &state.agents;
    let Some(facts) = agents.running.get(agent) else {
        state.contracts.get(agent)?;
        let since = state.agent_states.get(agent)?.last.as_ref()?.millis;
        let state = (state.stopped_turn(agent)).map_or(AgentActivity::Idle, AgentActivity::Stopped);
        let (queued, held) = (Vec::new(), false);
        return Some(ObservedActivity {
            state,
            since,
            queued,
            held,
        });
    };
    let stopped = state.phase().stopped_at(state.last_activity());
    let (queued, held) = (
        facts.queue.iter().map(Row::observed).collect(),
        agents.holding(agent),
    );
    Some(match (running(state, agent, facts), stopped) {
        (state, Some(since)) if state.is_busy() => ObservedActivity {
            state: interrupted(),
            since,
            queued,
            held,
        },
        (state, _) => ObservedActivity {
            state,
            since: facts.since,
            queued,
            held,
        },
    })
}

fn interrupted() -> AgentActivity {
    AgentActivity::Stopped(TurnFailure::Interrupted)
}

/// Whether `agent`'s parked turn leaves `continue` something to try again: the
/// journal reads it short of an answer, a delivery waits, or a batch it held is
/// still held. One its owner cancelled always does.
pub(super) fn continues(state: &CoreState, agent: &AgentId) -> bool {
    let Some(facts) = state.agents.get(agent) else {
        return false;
    };
    match facts.turn {
        Turn::Parked(TurnFailure::Cancelled) => true,
        Turn::Parked(_) => {
            state.agents.holds(agent)
                || (state.stopped_turn(agent))
                    .or_else(|| held_deliveries(state, agent))
                    .is_some()
        }
        _ => false,
    }
}

/// Rest `agent`'s parked turn once nothing is left for `continue` to try again.
/// Whether it stays parked.
pub(super) fn settle_held(state: &mut CoreState, agent: &AgentId) -> bool {
    let continues = continues(state, agent);
    let Some(facts) = state.agents.get_mut(agent) else {
        return false;
    };
    if !continues && matches!(facts.turn, Turn::Parked(_)) {
        facts.set_turn(Turn::Idle);
    }
    continues
}

/// Why `agent`, with no turn to continue, rests parked on the deliveries
/// pending for it: the failure last reported since its turn, or an interruption.
pub(crate) fn held_deliveries(state: &CoreState, agent: &AgentId) -> Option<TurnFailure> {
    let last = state
        .agent_states
        .get(agent)
        .and_then(|held| held.last.as_ref());
    let held = match last.map(|last| &last.value) {
        Some(Last::Refused(failure)) => TurnFailure::Failed(failure.clone()),
        _ => TurnFailure::Interrupted,
    };
    state.jobs.has_pending(agent).then_some(held)
}

/// A running agent's activity: an answered child still waits on what it runs.
fn running(state: &CoreState, agent: &AgentId, facts: &AgentFacts) -> AgentActivity {
    match &facts.turn {
        Turn::Parked(failure) => AgentActivity::Stopped(failure.clone()),
        Turn::Stopping => interrupted(),
        Turn::Held | Turn::Cancelled(Was::Held) => AgentActivity::WaitingChildren,
        Turn::Idle | Turn::Cancelled(Was::Idle)
            if agent.parent().is_some() && state.jobs.has_live(agent) =>
        {
            AgentActivity::WaitingChildren
        }
        Turn::Idle | Turn::Cancelled(Was::Idle) => AgentActivity::Idle,
        Turn::Busy => match (state.requests.open(agent)).and_then(|r| state.requests.get(r)) {
            Some(request) => match (&request.phase, request.purpose) {
                (RequestPhase::Retrying { attempt, .. }, _) => AgentActivity::Reconnecting {
                    attempt: attempt.saturating_add(1),
                },
                (_, ModelPurpose::Compaction) => AgentActivity::Compacting,
                _ => AgentActivity::Working,
            },
            None => {
                let work = state.jobs.live_work(agent);
                if work.children && work.blocking.is_empty() {
                    AgentActivity::WaitingChildren
                } else if state.jobs.has_live(agent) {
                    AgentActivity::Tools
                } else {
                    AgentActivity::Working
                }
            }
        },
    }
}

/// Where a child's loop is, as work that needs it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChildLoop {
    Running,
    /// Let go while it had nothing to do: the job it answers through, which can
    /// still run it, runs it again, and how many of its loops have ended, which
    /// what a launch prepared for it reads.
    Parked(skyhook_worker::job::JobId, u64),
    /// The job it answers through can no longer run it.
    Stopped,
}

/// Where child `agent`'s loop is.
pub(super) fn child_loop(state: &CoreState, agent: &AgentId) -> ChildLoop {
    if state.agents.running.contains_key(agent) {
        return ChildLoop::Running;
    }
    let ended = state.agents.ended(agent);
    (state.jobs.resumes(agent)).map_or(ChildLoop::Stopped, |job| ChildLoop::Parked(job, ended))
}

/// Whether child `agent`'s loop has nothing to do until its job runs it again,
/// so it parks: its invocation resolved, its turn idle or failed with nothing in
/// its inbox, window or queue, and it neither owns work nor runs a child,
/// either of which would deliver to it. Its journal tells a failed one apart
/// when it starts again.
pub(super) fn quiescent(state: &CoreState, agent: &AgentId) -> bool {
    let agents = &state.agents;
    let Some(facts) = agents.running.get(agent) else {
        return false;
    };
    let idle = facts.invocation == Invocation::Resolved
        && matches!(
            facts.turn,
            Turn::Idle | Turn::Parked(TurnFailure::Failed(_))
        )
        && facts.inbox.is_empty()
        && facts.queue.is_empty()
        && facts.window.settled();
    idle && !state.jobs.owns_work(agent) && !agents.runs_within(agent)
}

/// Where owner input to a child goes: into its open invocation, or, once that
/// resolved, into a new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Invocation {
    Open,
    Resolved,
}

impl Agents {
    /// `agent`'s running facts, to change: the agent is marked for the waits
    /// that read it.
    pub(crate) fn get_mut(&mut self, agent: &AgentId) -> Option<&mut AgentFacts> {
        let facts = self.running.get_mut(agent)?;
        self.dirty.agent(agent);
        Some(facts)
    }

    /// Run `agent` with `facts`: only the change that finds it without a loop
    /// starts one.
    pub(super) fn insert(&mut self, agent: AgentId, facts: AgentFacts) {
        self.dirty.agent(&agent);
        self.running.insert(agent, facts);
    }

    /// `agent`'s loop is gone, which its owner's parking reads.
    fn remove(&mut self, agent: &AgentId) -> Option<AgentFacts> {
        self.dirty.agent(agent);
        if let Some(owner) = agent.parent() {
            self.dirty.agent(&owner);
            *self.ended.entry(agent.clone()).or_default() += 1;
        }
        self.running.remove(agent)
    }

    /// Whether a descendant of `agent` runs its loop.
    fn runs_within(&self, agent: &AgentId) -> bool {
        let after = (Bound::Excluded(agent), Bound::Unbounded);
        let next = self.running.range::<AgentId, _>(after).next();
        next.is_some_and(|(next, _)| next.is_within(agent))
    }

    pub(super) fn flow(&self) -> Flow {
        self.flow
    }

    /// Let agents take their deliveries, or not: every wait decides again.
    pub(super) fn set_flow(&mut self, flow: Flow) {
        if self.flow != flow {
            self.flow = flow;
            self.dirty.session();
        }
    }

    pub(super) fn activation(&self) -> Activation {
        self.activation
    }

    pub(super) fn set_activation(&mut self, activation: Activation) {
        if self.activation != activation {
            self.activation = activation;
            self.dirty.session();
        }
    }

    /// Drop every question batch: its asks see it stopped.
    pub(crate) fn drop_batches(&mut self) {
        self.questions = Default::default();
    }

    pub(super) fn batches_mut(&mut self) -> &mut super::questions::Batches {
        &mut self.questions
    }

    pub(super) fn resuming(&self) -> &super::resume::Waiting {
        &self.resuming
    }

    pub(super) fn resuming_mut(&mut self) -> &mut super::resume::Waiting {
        &mut self.resuming
    }

    /// Withdraw every call waiting to begin work, as an interrupt does, and
    /// count them: each decides again.
    pub(super) fn withdraw_resumes(&mut self) -> usize {
        let withdrawn = self.resuming.withdraw();
        if withdrawn > 0 {
            self.dirty.session();
        }
        withdrawn
    }

    /// What every change since the last take touched, the root's too where that
    /// moved whether a stop holds its queue: what it is ready to take and what its
    /// activity shows read every agent's turn. Rows a stop let go arrive as input,
    /// as rows queued open do.
    pub(crate) fn take_dirty(&mut self) -> Dirty {
        let first = self.dirty.agents().next().map(AgentId::session);
        if let Some(root) = first.map(AgentId::root) {
            let holding = self.holding(&root);
            if std::mem::replace(&mut self.holding, holding) != holding {
                let queued = self.queued(&root);
                if let Some(facts) = self.get_mut(&root)
                    && queued
                {
                    facts.window.input();
                }
            }
        }
        std::mem::take(&mut self.dirty)
    }

    /// How many of `agent`'s loops have ended.
    pub(super) fn ended(&self, agent: &AgentId) -> u64 {
        self.ended.get(agent).copied().unwrap_or_default()
    }

    /// Schedule `agent`'s window for work to collect.
    pub(crate) fn wake(&mut self, agent: &AgentId) {
        if let Some(facts) = self.get_mut(agent) {
            facts.window.schedule();
        }
    }

    /// Whether `agent` is between turns, so that it takes a command as it is sent.
    pub(super) fn between_turns(&self, agent: &AgentId) -> bool {
        (self.running.get(agent)).is_some_and(|facts| facts.turn.between_turns())
    }

    /// Queue `command` for `agent`, a model it names superseding the one chosen for
    /// it; false once its loop is gone, when the command's waiters see it stopped.
    pub(super) fn send(&mut self, agent: &AgentId, command: AgentCommand) -> bool {
        let Some(facts) = self.get_mut(agent) else {
            return false;
        };
        if let Some(selection) = command.selection() {
            facts.chosen.submitted(selection);
        }
        facts.window.input();
        facts.inbox.push_back(command);
        true
    }

    /// The model `agent`'s next work, naming `named`, runs on: `None` for its own.
    pub(super) fn runs_on(&self, agent: &AgentId, named: Option<ModelRef>) -> Option<ModelRef> {
        match self.running.get(agent) {
            Some(facts) => facts.chosen.over(named),
            None => named,
        }
    }

    /// Queue `inputs` for `agent`'s next request boundary, as the rows returned, a
    /// model one names superseding the one chosen for it; while a stop holds what is
    /// queued, they wait with it. Once its loop is gone
    /// those waiting on them see it stopped.
    pub(super) fn queue(&mut self, agent: &AgentId, inputs: Vec<Input>) -> Vec<RowId> {
        let holding = self.holding(agent);
        let rows = &mut self.rows;
        let Some(facts) = self.running.get_mut(agent) else {
            return Vec::new();
        };
        self.dirty.agent(agent);
        if !holding {
            facts.window.input();
        }
        let row = |input: Input| {
            facts.chosen.submitted(&input.options);
            *rows += 1;
            let (id, claimed) = (RowId(*rows), false);
            facts.queue.push(Row { id, input, claimed });
            id
        };
        inputs.into_iter().map(row).collect()
    }

    /// Put `input`, which `agent` took and could not begin, back at the head of its
    /// queue, for the stop of the turn that took it to hold.
    pub(super) fn retake(&mut self, agent: &AgentId, input: Input) {
        let Some(facts) = self.running.get_mut(agent) else {
            return;
        };
        self.dirty.agent(agent);
        self.rows += 1;
        let (id, claimed) = (RowId(self.rows), false);
        facts.queue.insert(0, Row { id, input, claimed });
    }

    /// Begin `agent`'s invocation, opened in this change with its prompt
    /// committed, answering `done`.
    pub(super) fn begin(&mut self, agent: &AgentId, done: super::ChildCompletion) {
        let facts = self.get_mut(agent).expect("the change runs its loop");
        facts.inbox.push_back(AgentCommand::Begin(done));
    }

    /// Claim every input queued for `agent`, unless a stop holds them: what they
    /// say, for its boundary to take. The boundary has seen the commands its
    /// inbox holds.
    pub(super) fn claim(&mut self, agent: &AgentId) -> Vec<Input> {
        let holding = self.holding(agent);
        let Some(facts) = self.get_mut(agent) else {
            return Vec::new();
        };
        facts.window.observed_inputs = facts.window.inputs;
        if holding {
            return Vec::new();
        }
        let claim = |row: &mut Row| {
            row.claimed = true;
            row.input.clone()
        };
        facts.queue.iter_mut().map(claim).collect()
    }

    /// Stop `agent` taking what is queued for it, as a stop of its turn does: the
    /// root holds it, what a boundary claimed queued again, until its turn goes on,
    /// seen from `at` where a record shows the stop first. A child's queue is its
    /// owner's input to the turn that stopped, which the owner's call reports: it
    /// goes with that turn.
    pub(super) fn hold(&mut self, agent: &AgentId, at: Option<u64>) {
        let Some(facts) = self.get_mut(agent) else {
            return;
        };
        if agent.parent().is_some() {
            return facts.queue.clear();
        }
        facts.queue.iter_mut().for_each(|row| row.claimed = false);
        facts.stopped = true;
        if let Some(at) = at {
            self.shown.get_or_insert(at);
        }
    }

    /// Whether a stop holds what is queued for `agent`: only the root's queue is
    /// held, while its own turn is stopped or an interrupt holds a link at any
    /// depth, until a `continue` or a new prompt takes that up.
    pub(super) fn holding(&self, agent: &AgentId) -> bool {
        let held = |facts: &AgentFacts| facts.turn == Turn::Held;
        agent.parent().is_none()
            && ((self.running.get(agent)).is_some_and(|facts| facts.stopped)
                || self.running.values().any(held))
    }

    /// Whether what a caller that had `seen` what it did queues for `agent` waits
    /// with what a stop holds: it had not seen that stop.
    pub(super) fn behind(&self, agent: &AgentId, seen: Seen) -> bool {
        let unseen = match seen {
            Seen::At(seen) => self.shown.is_none_or(|at| seen < at),
            Seen::Held => true,
        };
        unseen && self.holding(agent)
    }

    /// Whether input no boundary claimed waits for `agent`'s next, rather than held.
    pub(super) fn queued(&self, agent: &AgentId) -> bool {
        let unclaimed = |facts: &AgentFacts| facts.queue.iter().any(|row| !row.claimed);
        !self.holding(agent) && self.running.get(agent).is_some_and(unclaimed)
    }

    /// Input a request boundary can take, or a between-turn command no request
    /// has observed yet. Queue rows, not the input count, decide whether
    /// request-boundary input is pending: a row may have been taken or withdrawn.
    pub(super) fn has_input(&self, agent: &AgentId) -> bool {
        let command = self.running.get(agent).is_some_and(|facts| {
            !facts.inbox.is_empty() && facts.window.inputs != facts.window.observed_inputs
        });
        self.queued(agent) || command
    }

    /// Whether a stop holds input for `agent`, for `continue`.
    pub(super) fn holds(&self, agent: &AgentId) -> bool {
        let queued = |facts: &AgentFacts| !facts.queue.is_empty();
        self.holding(agent) && self.running.get(agent).is_some_and(queued)
    }

    /// What a stop holds for `agent`, once one does, but for what a boundary claimed.
    #[cfg(test)]
    pub(super) fn held(&self, agent: &AgentId) -> Option<Vec<String>> {
        let facts = self.running.get(agent).filter(|_| self.holding(agent))?;
        let held = facts.queue.iter().filter(|row| !row.claimed);
        Some(held.map(|row| row.input.text()).collect())
    }

    /// `agent`'s activity was published as `revision`, showing its queue `held`
    /// or not: the root's stop is seen from the first that shows it.
    pub(crate) fn published(&mut self, agent: &AgentId, revision: u64, held: bool) {
        if agent.parent().is_none() {
            self.shown = held.then(|| self.shown.unwrap_or(revision));
        }
    }

    pub(super) fn committed(&mut self, agent: &AgentId) {
        if let Some(facts) = self.get_mut(agent) {
            facts.queue.retain(|row| !row.claimed);
        }
    }

    /// Take back `agent`'s queued row `id`, unless a boundary claimed it.
    pub(super) fn withdraw(&mut self, agent: &AgentId, id: RowId) -> Option<Input> {
        let facts = self.get_mut(agent)?;
        let at = (facts.queue.iter()).position(|row| row.id == id && !row.claimed)?;
        Some(facts.queue.remove(at).input)
    }

    /// Whether `agent` may do its turn's model work: request, commit a response
    /// or make calls. A turn an interrupt stopped or held may not, nor one whose
    /// tree was cancelled, nor one that already answered.
    pub(crate) fn busy(&self, agent: &AgentId) -> bool {
        (self.running.get(agent)).is_none_or(|facts| facts.turn == Turn::Busy)
    }

    /// `agent` committed a response without calls. Its turn does no more model
    /// work, so an interrupt finds it between turns.
    pub(crate) fn answered(&mut self, agent: &AgentId) {
        if let Some(facts) = self.get_mut(agent)
            && facts.turn == Turn::Busy
        {
            facts.set_turn(Turn::Idle);
        }
    }

    /// Whether `agent`'s answered turn goes on at the boundary after its answer,
    /// busy again, for the work an agent between turns would take: input queued
    /// for it, or `deliveries` it takes. One whose tree was cancelled ends
    /// instead, as does one whose inbox holds a command, which no turn joins: the
    /// turn the command begins takes that work.
    pub(super) fn rejoin(&mut self, agent: &AgentId, deliveries: bool) -> bool {
        let queued = self.queued(agent);
        let Some(facts) = self.get_mut(agent) else {
            return false;
        };
        let answered = matches!(facts.turn, Turn::Idle | Turn::Busy);
        let rejoins = answered && facts.inbox.is_empty() && (queued || deliveries);
        if rejoins {
            facts.set_turn(Turn::Busy);
        }
        rejoins
    }

    /// Whether an interrupt stopped `agent`'s turn.
    pub(crate) fn stopped(&self, agent: &AgentId) -> bool {
        (self.running.get(agent)).is_some_and(|facts| facts.turn.interrupted())
    }

    /// Hand back the commands `agent` has yet to take, as interrupted, apart from
    /// the work that begins its invocation yet to begin: that runs as the
    /// invocation's first turn. Whether it handed any back.
    pub(crate) fn hand_back(&mut self, agent: &AgentId, jobs: &crate::job::Jobs) -> bool {
        let Some(facts) = self.get_mut(agent) else {
            return false;
        };
        let begins = jobs.unbegun(agent).is_some()
            && matches!(facts.inbox.front(), Some(AgentCommand::Begin(_)));
        let handed: Vec<_> = facts.inbox.drain(usize::from(begins)..).collect();
        let untaken = !handed.is_empty();
        (handed.into_iter()).for_each(|command| command.refuse(|| HarnessError::Interrupted));
        untaken
    }

    /// Settle `agent`'s busy turn at `turn`, unless an interrupt stopped it
    /// first; whether it did.
    pub(super) fn rest(&mut self, agent: &AgentId, resting: Resting) -> bool {
        let busy = self.get_mut(agent).filter(|facts| facts.turn == Turn::Busy);
        busy.map(|facts| facts.rest_at(resting)).is_some()
    }

    /// End `agent`'s work that ran no turn: busy, it rests as it was; stopped,
    /// its loop has unwound, and it parks interrupted.
    pub(super) fn unwind(&mut self, agent: &AgentId, resting: Resting) {
        let Some(facts) = self.get_mut(agent) else {
            return;
        };
        match facts.turn {
            Turn::Busy => facts.rest_at(resting),
            Turn::Stopping => drop(facts.set_turn(INTERRUPTED)),
            _ => {}
        }
    }

    /// A job `agent` held was cancelled on request: its held turn runs on.
    pub(crate) fn run_on(&mut self, agent: &AgentId) {
        if let Some(facts) = self.get_mut(agent)
            && facts.turn == Turn::Held
        {
            facts.set_turn(Turn::Busy);
        }
    }

    /// The agents whose turn is `turn`.
    pub(super) fn turned(&self, turn: &Turn) -> Vec<AgentId> {
        let agents = self.running.iter().filter(|(_, facts)| &facts.turn == turn);
        agents.map(|(agent, _)| agent.clone()).collect()
    }

    /// Stop every agent, refusing what each had yet to take with `error`.
    pub(crate) fn stop(&mut self, error: impl Fn() -> HarnessError) {
        self.drop_batches();
        for (agent, facts) in std::mem::take(&mut self.running) {
            self.dirty.agent(&agent);
            (facts.inbox.into_iter()).for_each(|command| command.refuse(&error));
        }
    }

    /// Cancel the work each of `agents` last took for good, so nothing more its
    /// turn asks is admitted: a busy turn is parked `Cancelled`, and an idle or
    /// held one is never made busy again.
    pub(super) fn cancel_turns(&mut self, agents: &[AgentId]) {
        for agent in agents {
            let Some(facts) = self.get_mut(agent) else {
                continue;
            };
            let cancelled = match facts.turn {
                Turn::Busy => Some(Turn::Parked(TurnFailure::Cancelled)),
                Turn::Idle => Some(Turn::Cancelled(Was::Idle)),
                Turn::Held => Some(Turn::Cancelled(Was::Held)),
                Turn::Stopping | Turn::Parked(_) | Turn::Cancelled(_) => None,
            };
            if let Some(turn) = cancelled {
                facts.set_turn(turn);
            }
            facts.turn_token.cancel();
        }
    }

    /// The agents within `root`.
    pub(super) fn within(&self, root: &AgentId) -> Vec<AgentId> {
        let agents = self.running.keys().filter(|agent| agent.is_within(root));
        agents.cloned().collect()
    }
}
