//! What the core folds from the journal: the one in-memory copy of session state.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use super::{
    EventRecord, SessionError, SessionEvent,
    waits::{Dirty, Wait, Waits},
};
use crate::{
    job::{Jobs, Run},
    session::{
        agent_state::AgentStates,
        db::Opening,
        observation::{Replacements, Sent, seeded, since},
        todo::{self, AgentTodos},
    },
};
use skyhook_display::identity::AgentId;
use skyhook_display::mcp::McpServerStatus;
use skyhook_display::session::SessionPhase;
use skyhook_display::session::{JournalFailure, RootTurn};
use skyhook_display::{
    Change,
    job::Invocation,
    session::{
        EntryKind, Message, ObservationSnapshot, ObservedActivity, ObservedEvent, RecordSeq,
        RequestSeq, ResidentLedger, RuntimeEvent,
    },
};
use skyhook_worker::job::JobId;

#[derive(Default)]
pub(crate) struct CoreState {
    phase: SessionPhase,
    /// What stopped the session, once its journal failed, which its phase tells as text.
    failure: Option<Arc<SessionError>>,
    counters: Counters,
    /// Each agent's newest request and what its turn leaves open.
    pub(crate) requests: ResidentLedger,
    /// What the journal leaves of each started agent beside its requests.
    pub(crate) agent_states: AgentStates,
    pub(crate) todos: BTreeMap<AgentId, AgentTodos>,
    /// The root's contract, and each child's while its loop runs.
    pub(crate) contracts: crate::session::Contracts,
    pub(crate) jobs: Jobs,
    /// Never journaled: the agents whose loops run.
    pub(crate) agents: crate::agent::Agents,
    pub(crate) targets: crate::target::TargetRegistry,
    /// The spill files that are the session's own to read.
    pub(crate) spills: crate::session::OwnSpills,
    /// What a list row of the session shows beside its counters. Never journaled.
    pub(super) listed: super::Listed,
    /// The revision of the last record the commit being applied published, for its
    /// live step to read.
    pub(crate) published: u64,
    /// Registered predicates, never journaled: each resolves by replying, or goes
    /// once nobody waits for it.
    waits: Waits,
    /// What the records applied since the last settle touched.
    dirty: Dirty,
    /// Each agent's activity as of the last settle.
    activity: HashMap<AgentId, ObservedActivity>,
    /// What the change being applied does once its critical section ends. Effects
    /// carry futures that are not `Sync`, such as an agent loop's provider context:
    /// the lock keeps the state `Sync`, and only `get_mut` reaches it.
    deferred: std::sync::Mutex<Deferred>,
}

/// What a change defers: the replies of the waits it decided, which go ahead of its
/// effects.
#[derive(Default)]
struct Deferred {
    replies: Vec<Effect>,
    effects: Vec<Effect>,
}

/// What the journal's newest records leave, kept as each applies rather than read
/// back from the records.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::session) struct Counters {
    /// The newest record's sequence: journal sequences have no gaps.
    pub(in crate::session) newest: RecordSeq,
    /// When the newest record that is the session's activity was journaled.
    pub(in crate::session) last_activity: Option<i64>,
}

impl Counters {
    fn apply(&mut self, record: &EventRecord) {
        self.newest = record.sequence;
        if record.event.is_activity() {
            self.last_activity = Some(record.timestamp_millis);
        }
    }
}

/// A non-blocking step a change takes outside the critical section that applies it.
pub(crate) type Effect = Box<dyn FnOnce() + Send>;

/// What observers see beside the committed state: the views the runtime posts
/// without journaling them, as streaming deltas, and the revision every
/// publication takes.
#[derive(Default)]
pub(in crate::session) struct Observed {
    /// The newest record applied; journal sequences have no gaps.
    applied: RecordSeq,
    /// Counts the publications a snapshot folds, so an observer applies each one once.
    /// A notice changes nothing a snapshot folds, and takes the revision it follows.
    revision: u64,
    views: skyhook_display::session::Views,
    mcp: BTreeMap<String, McpServerStatus>,
    warnings: Vec<String>,
    /// The run of each job whose output changed after it was last read, as
    /// observers were told.
    unread: HashMap<JobId, Invocation>,
    /// The responses that streamed after they were last read, as observers were told.
    unread_responses: HashSet<(AgentId, RequestSeq)>,
    replaced: Replacements,
    /// Each open feed of an agent's records, in order as they apply.
    feeds: HashMap<AgentId, Vec<Feed>>,
    /// The latest of each capture whose target keeps what follows its rows while
    /// its command runs.
    pub(in crate::session) latest: HashMap<i64, crate::session::LiveTail>,
}

/// A feed of one agent's records of the kinds its subscriber folds.
struct Feed {
    kinds: fn(EntryKind) -> bool,
    records: std::sync::mpsc::Sender<Arc<EventRecord>>,
}

/// The views the newest publication left, which the state does not hold.
pub(in crate::session) struct Posted {
    revision: u64,
    applied: RecordSeq,
    views: skyhook_display::session::Views,
    mcp: BTreeMap<String, McpServerStatus>,
    warnings: Vec<String>,
}

impl CoreState {
    /// Why `agent`'s journal leaves its last turn short of an answer, if it does.
    pub(crate) fn stopped_turn(
        &self,
        agent: &AgentId,
    ) -> Option<skyhook_display::session::TurnFailure> {
        self.agent_states.get(agent)?.stopped(agent, &self.requests)
    }

    /// Open the state the journal's rows leave, with `counters` from its index.
    pub(in crate::session) fn open(
        counters: Counters,
        opening: Opening,
    ) -> Result<(Self, Observed), SessionError> {
        let Opening {
            ledger,
            agents,
            records,
            children,
            todos,
            gauged,
            jobs,
            seeds,
            title,
            entries,
            spills,
            targets,
        } = opening;
        let mut state = Self {
            counters,
            requests: ledger,
            agent_states: AgentStates::opened(agents),
            todos,
            contracts: crate::session::Contracts::opened(&records, children),
            targets: crate::target::TargetRegistry::opened(targets),
            spills: crate::session::OwnSpills::opened(spills),
            ..Self::default()
        };
        let root = state
            .contracts
            .agents()
            .find(|agent| agent.parent().is_none());
        let mode = root.and_then(|root| state.root_mode(root));
        state.listed = super::Listed {
            mode,
            title,
            ..super::Listed::default()
        };
        let views = skyhook_display::session::Views {
            entries,
            context: skyhook_display::session::ContextGauge::opened(&gauged),
            ..Default::default()
        };
        let observed = Observed {
            applied: counters.newest,
            views,
            ..Observed::default()
        };
        state.jobs.open(seeds, crate::job::Settled::of(jobs)?);
        // Nothing waits yet.
        state.take_dirty();
        Ok((state, observed))
    }

    /// The mode `root` runs in, as its contract holds it.
    fn root_mode(&self, root: &AgentId) -> Option<skyhook_display::config::mode::ModeName> {
        let mode = self.contracts.get(root)?.mode.as_ref();
        mode.map(|mode| mode.name.clone())
    }

    /// Whether the session has a title its list row shows.
    pub(crate) fn titled(&self) -> bool {
        self.listed.title.is_some()
    }

    /// The list row of the session, as it stands.
    pub(crate) fn summary(&self) -> skyhook_display::session::SessionSummary {
        self.listed.summary(&self.counters)
    }

    /// The sequence the next record takes.
    pub(crate) fn next_sequence(&self) -> RecordSeq {
        self.counters.newest.next()
    }

    /// When the newest record that is the session's activity was journaled.
    pub(crate) fn last_activity(&self) -> Option<i64> {
        self.counters.last_activity
    }

    /// Fold one record its transaction journals, with the definitions of `defined` it
    /// pins, into the whole state, ahead of its COMMIT. Returns the job whose lifecycle
    /// it moved, and what the views observers fold once it commits read of the requests;
    /// a transition its job's phase does not admit is refused, before it changes anything.
    pub(super) fn apply(
        &mut self,
        record: &Arc<EventRecord>,
        defined: &[crate::target::TargetDefinition],
    ) -> Result<(Option<JobId>, skyhook_display::session::ViewRead), SessionError> {
        let job = self.jobs.apply(record)?;
        let fact = self.agent_states.apply(record, &mut self.requests);
        if let Some(skyhook_display::session::Fact::Answered(response)) = fact
            && let SessionEvent::MessageCommitted {
                message: Message::Tool(result),
            } = &record.event
        {
            let call = skyhook_display::session::ModelCallOrigin {
                message: response,
                call_id: result.call_id.clone(),
            };
            self.jobs.answer(&record.agent, call);
        }
        let read = skyhook_display::session::Views::read(&self.requests, record);
        self.contracts.observe(record);
        todo::apply(&mut self.todos, record);
        self.targets.apply(&record.event, defined);
        self.dirty.agent(&record.agent);
        let moded = matches!(
            record.event,
            SessionEvent::AgentStarted { .. } | SessionEvent::ModeChanged { .. }
        );
        if moded && record.agent.parent().is_none() {
            self.listed.mode = self.root_mode(&record.agent);
        }
        Ok((job, read))
    }

    /// Count `record`, applied and committed, as the journal's newest, fold it into
    /// the views by what it `read`, and hand it to observers' feeds.
    pub(super) fn applied(
        &mut self,
        observed: &mut Observed,
        record: &Arc<EventRecord>,
        read: skyhook_display::session::ViewRead,
    ) {
        self.counters.apply(record);
        observed.applied = record.sequence;
        if observed.views.record(read, record) {
            *observed.replaced.entry(record.agent.clone()).or_default() += 1;
        }
        observed.views.count(record);
        observed.feed(record);
        // The finish tells observers of the run's last output.
        if let SessionEvent::JobFinished { job, .. } = &record.event {
            observed.unread.remove(job);
        }
        // A record can replace what observers fold of its agent's responses, so what
        // streams into them next is news.
        (observed.unread_responses).retain(|(agent, _)| agent != &record.agent);
    }

    pub(crate) fn phase(&self) -> &SessionPhase {
        &self.phase
    }

    pub(crate) fn failure(&self) -> Option<&Arc<SessionError>> {
        self.failure.as_ref()
    }

    /// Move to `phase`, which decides every wait again.
    pub(in crate::session) fn set_phase(&mut self, phase: SessionPhase) {
        if self.phase != phase {
            self.phase = phase;
            self.dirty.session();
        }
    }

    /// Run `effect` once the change being applied leaves its critical section,
    /// after the effects deferred before it.
    pub(crate) fn defer(&mut self, effect: impl FnOnce() + Send + 'static) {
        self.deferred().effects.push(Box::new(effect));
    }

    /// Send a decided wait's reply once the change's critical section ends, ahead of
    /// the effects it deferred.
    pub(super) fn reply(&mut self, send: impl FnOnce() + Send + 'static) {
        self.deferred().replies.push(Box::new(send));
    }

    fn take_deferred(&mut self) -> Vec<Effect> {
        let Deferred {
            mut replies,
            mut effects,
        } = std::mem::take(self.deferred());
        replies.append(&mut effects);
        replies
    }

    fn deferred(&mut self) -> &mut Deferred {
        (self.deferred.get_mut()).unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Register `wait`, replying on `reply` once it decides.
    pub(in crate::session) fn wait<T: Send + 'static>(
        &mut self,
        wait: Wait<T>,
        reply: tokio::sync::oneshot::Sender<T>,
    ) {
        if self.decides() {
            self.waits.register(wait, reply);
        }
    }

    /// Whether the session still decides: not once it closed or failed.
    pub(crate) fn decides(&self) -> bool {
        !matches!(self.phase, SessionPhase::Closed | SessionPhase::Failed(_))
    }

    /// Register a [`standing`](Wait::standing) wait.
    pub(crate) fn stand(&mut self, wait: Wait<()>) {
        self.wait(wait, tokio::sync::oneshot::channel().0);
    }

    /// How many registered waits read `key`.
    #[cfg(test)]
    pub(crate) fn waits_reading(&self, key: &super::waits::Key) -> usize {
        self.waits.reading(key)
    }

    /// What every change since the last settle touched.
    fn take_dirty(&mut self) -> Dirty {
        let mut dirty = std::mem::take(&mut self.dirty);
        dirty.absorb(self.jobs.take_dirty());
        dirty.absorb(self.agents.take_dirty());
        dirty
    }

    /// Resolve the waits the change just applied wakes, again while what they
    /// consume wakes more; then read the activity of each agent it touched.
    /// Returns the replies and effects it deferred, in order, and the activities
    /// that changed.
    pub(super) fn settle(&mut self) -> (Vec<Effect>, Vec<(AgentId, Option<ObservedActivity>)>) {
        let (mut touched, mut everyone) = (std::collections::HashSet::new(), false);
        // Held out of the state while they decide, so a wait that panics drops
        // every wait with it.
        let mut waits = std::mem::take(&mut self.waits);
        loop {
            waits.absorb(std::mem::take(&mut self.waits));
            let dirty = self.take_dirty();
            everyone |= dirty.is_session();
            touched.extend(dirty.agents().cloned());
            let woken = waits.woken(&dirty);
            if woken.is_empty() {
                break;
            }
            for id in woken {
                let Some(mut registered) = waits.take(id) else {
                    continue;
                };
                if registered.waiter.resolve(self) {
                    waits.forget(id, registered);
                } else {
                    waits.restore(id, registered);
                }
            }
        }
        self.waits = waits;
        self.jobs.sweep();
        let activity = self.observe_activity(everyone, touched);
        (self.take_deferred(), activity)
    }

    /// Read again the activity of every agent in `touched`, and of every agent
    /// once the session moved, keeping what changed; none for an agent whose
    /// activity ended.
    fn observe_activity(
        &mut self,
        everyone: bool,
        mut touched: std::collections::HashSet<AgentId>,
    ) -> Vec<(AgentId, Option<ObservedActivity>)> {
        if everyone {
            touched.extend(crate::agent::observed_agents(self).cloned());
        }
        let mut changed = Vec::new();
        for agent in touched {
            let activity = crate::agent::activity(self, &agent);
            if agent.parent().is_none() {
                self.listed.root = RootTurn::of(activity.as_ref().map(|activity| &activity.state));
            }
            if self.activity.get(&agent) != activity.as_ref() {
                match &activity {
                    Some(activity) => self.activity.insert(agent.clone(), activity.clone()),
                    None => self.activity.remove(&agent),
                };
                changed.push((agent, activity));
            }
        }
        changed
    }

    /// Seed every agent's activity, as nothing settled reads it yet.
    pub(super) fn seed_activity(&mut self) {
        self.take_dirty();
        self.activity = crate::agent::activities(self);
        let root = self
            .activity
            .iter()
            .find(|(agent, _)| agent.parent().is_none());
        self.listed.root = RootTurn::of(root.map(|(_, activity)| &activity.state));
    }

    /// Drop every wait and question batch, whose asks see it stopped: a closed
    /// session decides nothing more.
    pub(super) fn close(&mut self) {
        self.waits.clear();
        self.agents.drop_batches();
    }

    /// Stop for `cause` as reopening the session shows it: as `opened` from the
    /// journal's rows, or holding nothing if they could not be read. No agent runs, and
    /// nothing waits or follows from the change that failed. Returns the state it
    /// replaced, whose jobs observers let go of.
    pub(super) fn fail(
        &mut self,
        observed: &mut Observed,
        cause: Arc<SessionError>,
        opened: Result<(Self, Observed), SessionError>,
    ) -> Self {
        let failed = SessionError::JournalFailed(cause.clone());
        let told = JournalFailure::from(failed.to_string());
        (self.agents).stop(|| SessionError::JournalFailed(cause.clone()).into());
        let counters = self.counters;
        let (mut state, reopened) = match opened {
            Ok(opened) => opened,
            // Unread, it holds nothing past the newest record it applied.
            Err(_) => (
                Self {
                    counters,
                    ..Self::default()
                },
                Observed::default(),
            ),
        };
        // Observers read each activity again, ending those it no longer has.
        state.activity = std::mem::take(&mut self.activity);
        (state.activity.keys()).for_each(|agent| state.dirty.agent(agent));
        state.jobs.let_go(&self.jobs);
        state.set_phase(SessionPhase::Failed(told));
        state.failure = Some(cause);
        // What the session still asks, and how it approves, stays: nothing journals it.
        state.listed.asking = observed.asking();
        for (agent, _) in observed.views.responses.keys() {
            *observed.replaced.entry(agent.clone()).or_default() += 1;
        }
        let prompts = std::mem::take(&mut observed.views.prompts);
        observed.applied = state.counters.newest;
        observed.views = skyhook_display::session::Views {
            prompts,
            approvals: observed.views.approvals,
            ..reopened.views
        };
        observed.unread_responses.clear();
        std::mem::replace(self, state)
    }

    /// The live part of the committed state, beside the views `posted` with it.
    pub(in crate::session) fn snapshot(&self, posted: Posted) -> ObservationSnapshot {
        ObservationSnapshot {
            phase: self.phase.clone(),
            revision: posted.revision,
            applied: posted.applied,
            last_activity: self.last_activity(),
            requests: self.requests.clone(),
            jobs: self.jobs.views(),
            activity: self.activity.clone(),
            views: posted.views,
            usage: (self.agent_states.iter())
                .map(|(agent, state)| (agent.clone(), state.usage))
                .collect(),
            mcp: posted.mcp,
            warnings: posted.warnings,
        }
    }
}

impl Observed {
    /// Fold an update the journal does not carry. Returns whether it changed whether a
    /// prompt stands.
    pub(in crate::session) fn post(&mut self, event: RuntimeEvent) -> bool {
        if let RuntimeEvent::Prepared { mcp, warnings } = event {
            (self.mcp, self.warnings) = (mcp, warnings);
            return false;
        }
        let (asking, applied) = (self.asking(), self.applied);
        let committed = |sequence| sequence <= applied;
        skyhook_display::session::live(&mut self.views, None, committed, event);
        self.asking() != asking
    }

    /// Whether a prompt it holds stands unanswered.
    pub(super) fn asking(&self) -> bool {
        !self.views.prompts.is_empty()
    }

    /// Fold `event`, streamed for `request`, returning the notice telling observers
    /// the response changed, unless they were told since it was last read.
    pub(super) fn stream(
        &mut self,
        (agent, request): (AgentId, RequestSeq),
        event: skyhook_display::provider::protocol::ResponseEvent,
    ) -> Option<ObservedEvent> {
        let key = (agent, request);
        skyhook_display::session::stream(&mut self.views.responses, key.clone(), event);
        let told = !self.unread_responses.insert(key.clone());
        (!told).then(|| {
            self.notice(RuntimeEvent::ResponseChanged {
                agent: key.0,
                request,
            })
        })
    }

    /// How `request`'s response changed for a viewer that holds `sent` of it, which
    /// observers are now told of what streams next.
    pub(in crate::session) fn response(
        &mut self,
        request: &(AgentId, RequestSeq),
        sent: &mut Sent,
    ) -> Option<Change> {
        self.unread_responses.remove(request);
        since(&self.views, &self.replaced, request, sent)
    }

    pub(in crate::session) fn responses(
        &mut self,
        agent: &AgentId,
        sent: &mut Sent,
    ) -> Vec<(RequestSeq, Change)> {
        self.unread_responses.retain(|(owner, _)| owner != agent);
        let held = self.views.responses.keys();
        let held = held.filter(|(owner, _)| owner == agent);
        let mut since = |request| since(&self.views, &self.replaced, request, sent);
        held.filter_map(|request| Some((request.1, since(request)?)))
            .collect()
    }

    /// The views as of the newest publication. Whoever takes them has read every
    /// response, so what streams next is news.
    pub(in crate::session) fn posted(&mut self) -> Posted {
        self.unread_responses.clear();
        Posted {
            revision: self.revision,
            applied: self.applied,
            views: self.views.clone(),
            mcp: self.mcp.clone(),
            warnings: self.warnings.clone(),
        }
    }

    /// What a viewer sent the views holds of the responses streaming in them.
    pub(in crate::session) fn seeded(&self) -> Sent {
        seeded(&self.views, &self.replaced)
    }

    /// The notice telling observers `run` captured output, unless they were
    /// told since its output was last read.
    pub(super) fn output_changed(&mut self, Run(job, invocation): Run) -> Option<ObservedEvent> {
        let told = self.unread.insert(job, invocation) == Some(invocation);
        (!told).then(|| self.notice(RuntimeEvent::OutputChanged { job, invocation }))
    }

    /// `run`'s output is being read: tell observers of what it captures next.
    pub(in crate::session) fn output_read(&mut self, Run(job, invocation): Run) {
        if self.unread.get(&job) == Some(&invocation) {
            self.unread.remove(&job);
        }
    }

    /// The newest record applied: each feed has taken every record through it.
    pub(in crate::session) fn applied(&self) -> RecordSeq {
        self.applied
    }

    /// The newest record applied, and a feed of every record of `agent` applied after
    /// it whose kind `kinds` takes.
    pub(in crate::session) fn subscribe(
        &mut self,
        agent: &AgentId,
        kinds: fn(EntryKind) -> bool,
    ) -> (RecordSeq, std::sync::mpsc::Receiver<Arc<EventRecord>>) {
        let (records, feed) = std::sync::mpsc::channel();
        let feeds = self.feeds.entry(agent.clone()).or_default();
        feeds.push(Feed { kinds, records });
        (self.applied, feed)
    }

    /// Hand `record` to its agent's feeds that take its kind, forgetting those whose
    /// subscriber is gone.
    fn feed(&mut self, record: &Arc<EventRecord>) {
        let Some(feeds) = self.feeds.get_mut(&record.agent) else {
            return;
        };
        let kind = record.event.kind();
        feeds.retain(|feed| !(feed.kinds)(kind) || feed.records.send(Arc::clone(record)).is_ok());
        if feeds.is_empty() {
            self.feeds.remove(&record.agent);
        }
    }

    pub(in crate::session) fn revision(&self) -> u64 {
        self.revision
    }

    /// The next publication a snapshot folds.
    pub(in crate::session) fn publish(&mut self, event: RuntimeEvent) -> ObservedEvent {
        self.revision += 1;
        self.notice(event)
    }

    /// `event` as a publication no snapshot folds.
    fn notice(&self, event: RuntimeEvent) -> ObservedEvent {
        ObservedEvent {
            revision: self.revision,
            event,
        }
    }
}
