//! Incremental journal indexes, agent lifecycle state, and usage totals.

use super::entries::Dep;
use crate::tui::format::Timing;
use serde_json::Value;
use skyhook_base::job::JobId;
use skyhook_config::target::TargetRef;
use skyhook_display::identity::AgentId;
use skyhook_display::job::{JobEnvelope, JobRole, JobState, RunTiming};
use skyhook_display::session::{AgentOutline, ObservationSnapshot, SessionEvent};
use skyhook_display::session::{AgentsPage, EventRecord, RecordSeq, Turns};
use skyhook_display::session::{Folded, Outlines};
use skyhook_display::session::{RequestSeq, StoppedReading};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Keep newly completed agents discoverable briefly in the live tree.
pub const COMPLETED_AGENT_GRACE: Duration = Duration::from_secs(2);

/// Terminality and its optional live-tree grace cannot disagree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AgentLifecycle {
    #[default]
    Active,
    Terminal {
        /// When the owner job's run ended (epoch milliseconds), when known: another
        /// ending is another run, however many records folded it into one update.
        until: Option<i64>,
        grace_started: Option<Instant>,
    },
}

impl AgentLifecycle {
    /// Ended at `until` (epoch milliseconds), when known: discoverable for what is
    /// left of its grace, so an ending read long after it happened shows none.
    fn ended(until: Option<i64>) -> Self {
        let age = |until: i64| {
            let millis = chrono::Utc::now().timestamp_millis().saturating_sub(until);
            Duration::from_millis(u64::try_from(millis).unwrap_or_default())
        };
        let grace_started = (until.map(age))
            .filter(|age| *age < COMPLETED_AGENT_GRACE)
            .and_then(|age| Instant::now().checked_sub(age));
        Self::Terminal {
            until,
            grace_started,
        }
    }

    fn retire_grace(&mut self, now: Instant) -> bool {
        if let Self::Terminal { grace_started, .. } = self
            && grace_started.is_some_and(|started| {
                now.saturating_duration_since(started) >= COMPLETED_AGENT_GRACE
            })
        {
            *grace_started = None;
            return true;
        }
        false
    }

    fn within_grace(self) -> bool {
        matches!(self, Self::Terminal { grace_started: Some(started), .. } if started.elapsed() < COMPLETED_AGENT_GRACE)
    }
}

#[derive(Clone)]
pub struct AgentInfo {
    pub id: AgentId,
    pub name: String,
    pub lifecycle: AgentLifecycle,
}
impl AgentInfo {
    /// `agent`, just started: named after the product when it is the root.
    fn started(agent: AgentId, host: &skyhook_display::identity::HostName) -> Self {
        Self {
            name: match agent.path().is_empty() {
                true => host.to_string(),
                false => agent.default_name(),
            },
            id: agent,
            lifecycle: AgentLifecycle::Active,
        }
    }

    pub fn terminal(&self) -> bool {
        matches!(self.lifecycle, AgentLifecycle::Terminal { .. })
    }
}

#[derive(Clone)]
pub struct Projection {
    host: skyhook_display::identity::HostName,
    /// Presentation rows in outline order, keeping each completion clock by agent id.
    pub agents: Vec<AgentInfo>,
    outlines: Outlines,
    /// What records and job views folded since the last `take_changes` touched.
    changes: HashSet<Dep>,
    turns: Turns,
    /// Jobs as the session last showed them beside the live slice: as it let go of
    /// them, as the agents' summaries read their owners, or as the view's pages read
    /// them; kept while an agent or the view shows them.
    seen: HashMap<JobId, JobEnvelope>,
    /// Moves on with each start or mode change folded: what an agent runs under.
    pub contract: RecordSeq,
}
impl Projection {
    /// Nothing folded yet; `host` names the root agent once it starts.
    pub fn empty(host: &skyhook_display::identity::HostName) -> Self {
        Self {
            host: host.clone(),
            agents: Vec::new(),
            outlines: Outlines::default(),
            changes: HashSet::new(),
            turns: Turns::default(),
            seen: HashMap::new(),
            contract: RecordSeq::default(),
        }
    }

    /// What `summaries` say of every agent, with the owner jobs `owners` read after
    /// them, and the jobs `live` holds.
    pub fn new(
        summaries: AgentsPage,
        owners: Vec<JobEnvelope>,
        live: &ObservationSnapshot,
        host: &skyhook_display::identity::HostName,
    ) -> Self {
        let mut projection = Self {
            seen: owners.into_iter().map(|job| (job.id, job)).collect(),
            turns: Turns::read(&summaries),
            ..Self::empty(host)
        };
        projection.outlines = Outlines::read(summaries);
        projection.contract = projection.outlines.through();
        projection.reconcile(live);
        projection
    }

    /// A job as the session last showed it: as the live slice holds it, or as it was
    /// last seen beside it.
    pub fn job<'a>(
        &'a self,
        live: &'a ObservationSnapshot,
        job: &JobId,
    ) -> Option<&'a JobEnvelope> {
        live.jobs.get(job).or_else(|| self.seen.get(job))
    }

    /// Keep `jobs`, which the session let go of, as it left them. Returns whether
    /// there were any.
    pub fn release(&mut self, jobs: Vec<JobEnvelope>) -> bool {
        let released = !jobs.is_empty();
        self.seen.extend(jobs.into_iter().map(|job| (job.id, job)));
        released
    }

    /// Keep `jobs` as a page read them, but where the session let go of one since:
    /// what the updates since the read left stays.
    pub fn read(&mut self, jobs: Vec<JobEnvelope>) {
        for job in jobs {
            self.seen.entry(job.id).or_insert(job);
        }
    }

    /// Let go of the jobs kept beside the live slice that neither an agent nor `shown`
    /// shows.
    pub fn retain_seen(&mut self, shown: &HashSet<JobId>) {
        let owners: HashSet<_> = (self.outlines.iter())
            .filter_map(|(_, outline)| outline.owner_job)
            .collect();
        (self.seen).retain(|job, _| shown.contains(job) || owners.contains(job));
    }

    /// When `agent`'s open turn began.
    pub fn turn_started(&self, agent: &AgentId) -> Option<i64> {
        self.turns.started(agent)
    }

    /// Note a job's view as it arrives, before the record that moved it.
    pub fn observe_job(&mut self, job: JobId) {
        self.changes.insert(Dep::Job(job));
    }

    /// A stop interrupts jobs and requests without their own updates. Treat it as a
    /// record for reconciliation when it changed anything.
    pub fn changed(&mut self, requests: Vec<RequestSeq>, stopped: StoppedReading) -> bool {
        let interrupted = !stopped.jobs.is_empty() || !stopped.requests.is_empty();
        self.changes.extend(stopped.jobs.into_iter().map(Dep::Job));
        let requests = requests.into_iter().chain(stopped.requests);
        self.changes.extend(requests.map(Dep::Request));
        interrupted
    }

    pub(super) fn agent_name(&self, agent: &AgentId) -> &str {
        let index = self.agents.binary_search_by(|row| row.id.cmp(agent));
        index.map_or("Agent", |i| self.agents[i].name.as_str())
    }

    /// Returns true once when grace is retired, so idle UI ticks stop redrawing.
    pub fn retire_completed_grace(&mut self) -> bool {
        let now = Instant::now();
        let mut changed = false;
        for agent in &mut self.agents {
            changed |= agent.lifecycle.retire_grace(now);
        }
        changed
    }

    /// Everything folded since the last call touched, for history to rebuild.
    pub fn take_changes(&mut self) -> HashSet<Dep> {
        std::mem::take(&mut self.changes)
    }

    fn owner<'a>(
        &'a self,
        agent: &AgentId,
        live: &'a ObservationSnapshot,
    ) -> Option<&'a JobEnvelope> {
        let job = self.outline(agent)?.owner_job?;
        self.outlines.owner(live, &self.seen, &job)
    }

    /// The job running this child, falling back to its recorded end if no longer held.
    pub fn owner_state(
        &self,
        agent: &AgentInfo,
        snapshot: &ObservationSnapshot,
    ) -> Option<JobState> {
        self.owner(&agent.id, snapshot)
            .map(|job| job.state)
            .or_else(|| agent.terminal().then_some(JobState::Completed))
    }

    pub fn timing(&self, agent: &AgentInfo, snapshot: &ObservationSnapshot) -> Timing {
        let owner = self.owner(&agent.id, snapshot);
        snapshot.agent_timing(&agent.id, owner, &self.turns).into()
    }

    /// What `agent` runs on and in, as the outlines hold it.
    pub fn outline(&self, agent: &AgentId) -> Option<&AgentOutline> {
        self.outlines.get(agent)
    }

    /// The target `agent` runs on, as its row names it after its name.
    pub fn target_suffix(&self, agent: &AgentId) -> String {
        (self.outline(agent)).map_or_else(String::new, |outline| {
            super::target_suffix(&outline.location.target)
        })
    }

    /// Fold an update's record, after `snapshot` has: one the outlines' read covers folds
    /// nothing.
    pub fn observe(&mut self, record: &EventRecord, snapshot: &ObservationSnapshot) {
        let Some(folded) = self.outlines.fold(record) else {
            return;
        };
        self.turns.observe(record, &snapshot.requests);
        let held = self.outlines.get(&record.agent);
        match folded {
            Folded::Started => {
                self.contract = record.sequence;
                // The owner job's card shows where its agent runs.
                (self.changes).extend(held.and_then(|outline| outline.owner_job).map(Dep::Job));
            }
            Folded::Later => {
                if held.is_some() && matches!(record.event, SessionEvent::ModeChanged { .. }) {
                    self.contract = record.sequence;
                }
            }
        }
    }

    /// Bring agents in line with their owner jobs: named after them, ended while they
    /// are, and running again once they run. A child ends with its owner job, never
    /// with what records happened to be seen; the root, which none owns, never ends.
    pub fn reconcile(&mut self, live: &ObservationSnapshot) {
        // Outlines only grow between reads. A new id can sort before an old one;
        // insert there without giving the newcomer its neighbour's grace.
        for (index, (id, outline)) in self.outlines.iter().enumerate() {
            if self.agents.get(index).is_none_or(|row| &row.id != id) {
                self.agents
                    .insert(index, AgentInfo::started(id.clone(), &self.host));
            }
            let Some(owner) = outline.owner_job else {
                continue;
            };
            let Some(job) = self.outlines.owner(live, &self.seen, &owner) else {
                continue;
            };
            let agent = &mut self.agents[index];
            if let Some(name) = &job.spec.name {
                name.as_str().clone_into(&mut agent.name);
            }
            let until = match job.timing {
                RunTiming::Took { until, .. } => Some(until),
                _ => None,
            };
            match (job.state.is_terminal(), agent.lifecycle) {
                (true, AgentLifecycle::Terminal { until: ended, .. }) if ended == until => {}
                (true, _) => agent.lifecycle = AgentLifecycle::ended(until),
                (false, _) => agent.lifecycle = AgentLifecycle::Active,
            }
        }
    }
    pub fn has_active_children(&self) -> bool {
        self.agents
            .iter()
            .any(|agent| !agent.id.path().is_empty() && !agent.terminal())
    }
    /// Where a child of `caller` runs, given the agent call's `target` argument;
    /// a requested target that does not parse is returned as given.
    pub(super) fn child_target<'a>(
        &self,
        caller: &AgentId,
        target: Option<&'a Value>,
    ) -> Result<TargetRef, &'a str> {
        match target.and_then(Value::as_str) {
            Some(requested) => requested.parse().map_err(|_| requested),
            None => Ok(self
                .outline(caller)
                .map_or(TargetRef::Root, |outline| outline.location.target.clone())),
        }
    }
    pub(super) fn job_target<'a>(&self, job: &'a JobEnvelope) -> Result<TargetRef, &'a str> {
        if job.spec.role == JobRole::Agent {
            self.outlines
                .iter()
                .find(|(_, outline)| outline.owner_job == Some(job.id))
                .map_or_else(
                    || {
                        self.child_target(
                            &job.agent,
                            job.spec.arguments.get(skyhook::tool::catalog::TARGET),
                        )
                    },
                    |(_, outline)| Ok(outline.location.target.clone()),
                )
        } else {
            Ok(job.spec.location.target.clone())
        }
    }
    /// Why `job` failed, as its agent's capabilities render it.
    pub(super) fn job_error(&self, job: &JobEnvelope) -> Option<String> {
        job.error_text(
            self.outline(&job.agent)
                .map(|outline| &outline.capabilities),
        )
    }
    /// An agent's footer statistics.
    pub fn agent_stats(&self, snapshot: &ObservationSnapshot, agent: &AgentId) -> [String; 3] {
        let usage = snapshot.usage.get(agent).copied().unwrap_or_default();
        let context = snapshot.views.context.get(agent);
        super::super::format::footer_stats(usage, context)
    }
    /// Indices of the agents a tree lists: the root, every unfinished agent and those in their
    /// completion grace, and the `viewed` agent with its ancestors when there is one.
    pub fn visible<'a>(&'a self, viewed: Option<&'a AgentId>) -> impl Iterator<Item = usize> + 'a {
        let shown = move |a: &AgentInfo| {
            a.id.path().is_empty()
                || !a.terminal()
                || viewed.is_some_and(|viewed| viewed.is_within(&a.id))
                || a.lifecycle.within_grace()
        };
        let agents = self.agents.iter().enumerate();
        agents.filter_map(move |(index, agent)| shown(agent).then_some(index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::bounded;
    use crate::tui::app::tests::{observe_seen_find, observe_seen_until, seen};
    use crate::tui::app::{
        App,
        tests::viewing,
        tests::{
            activity, answer_child, answered, ask, at, call, children, completed, count, exchange,
            job_finished, job_state, next_turn, observe_find, observe_record, observe_until,
            played_fixture, recorded, requested,
        },
    };
    use crate::tui::model::Tab;
    use serde_json::json;
    use skyhook_display::job::JobTransition;
    use skyhook_display::provider::protocol::{AssistantItem, ContextId};
    use skyhook_display::session::{AgentActivity, AgentDisplayState, TurnFailure, WaitReason};
    use std::sync::Arc;

    fn agent(projection: &Projection, id: &AgentId) -> AgentInfo {
        let mut agents = projection.agents.iter();
        agents.find(|agent| &agent.id == id).unwrap().clone()
    }

    /// The job `app` last saw created for `tool`, once there is one.
    fn job_for(app: &App, tool: &str) -> Option<JobId> {
        let mut jobs = app.snapshot.jobs.values().rev();
        jobs.find(|job| job.spec.tool == tool).map(|job| job.id)
    }

    /// An agent no job owns (the root) shows its last finished turn once idle.
    #[tokio::test]
    async fn an_idle_root_shows_its_last_turn() {
        let (_root, mut app, mut model, _session) = played_fixture().await;
        let root = app.root_agent().clone();
        let answer = vec![AssistantItem::text("text", 0, "done")];
        exchange(&mut app, &mut model, "question", answer).await;
        let took = observe_seen_find(&mut app, |app, seen| {
            if activity(&app.snapshot, &root) != Some(&AgentActivity::Idle) {
                return None;
            }
            Some(Timing::Took {
                since: at(seen, requested)?,
                until: at(seen, completed)?,
            })
        })
        .await;
        let shown = agent(&app.projection, &root);
        assert_eq!(app.projection.timing(&shown, &app.snapshot), took);
        // An app opening the session later reads it from the root's summary.
        let opened = viewing(&app, Tab::Conversation).await;
        let shown = agent(&opened.projection, &root);
        assert_eq!(opened.projection.timing(&shown, &opened.snapshot), took);
    }

    /// Stopping a session stops its root mid-turn, and what it runs: a reopen
    /// resumes the root, which shows how it resumes, viewed and once running, never
    /// completed.
    #[tokio::test]
    async fn a_stopped_root_resumes_rather_than_completing() {
        use crate::tui::app::{
            SlotKey,
            tests::{attach, shut_down},
            tests::{played_fixture, sleeping_script},
        };
        let (_root, mut app, mut model, session) = played_fixture().await;
        let _asked = ask(app.viewer().unwrap(), "question");
        let _turn = model.turn().await;
        let _script = sleeping_script(app.viewer().unwrap());
        observe_until(&mut app, |app| app.snapshot.open_jobs()).await;
        shut_down(&app).await;
        let viewer = app.resume(session.id()).await;
        attach(&mut app, viewer.clone()).await;
        let stopped = AgentDisplayState::stopped(&TurnFailure::Interrupted);
        assert_eq!(app.peer(SlotKey::default(), true).state, stopped);
        // A title runs the viewed session without running its root.
        let title = Some("reopened".to_owned());
        let renamed = viewer.call(skyhook_display::Rename { title });
        bounded(renamed).await.unwrap();
        let reopened = |event: &SessionEvent| matches!(event, SessionEvent::TitleSet { .. });
        observe_record(&mut app, reopened).await;
        assert_eq!(app.peer(SlotKey::default(), true).state, stopped);
        shut_down(&app).await;
    }

    /// A completed child stays briefly in the tree and retires once. Input to its
    /// finished owner job runs it again, as open work its owner waits on, also as a
    /// fresh projection shows it, and its next completion starts another grace.
    #[tokio::test]
    async fn completion_grace_retires_once_and_running_owner_reopens() {
        let (_root, mut app, mut model, session) = played_fixture().await;
        let root = app.root_agent().clone();
        let _asked = ask(app.viewer().unwrap(), "delegate");
        let task = json!({"prompt": "work", "bg": true});
        model
            .turn()
            .await
            .end(vec![call("agent-0", "agent", task, 0)]);
        // The root goes on beside its background child, and notes its completion.
        let mut turns = [model.turn().await, model.turn().await];
        if turns[0].context != ContextId::from(&root) {
            turns.swap(0, 1);
        }
        let [root_turn, child_turn] = turns;
        root_turn.answer("waiting");
        let agent_completed = |event: &SessionEvent| matches!(event, SessionEvent::AgentCompleted);
        let settled = |answers| {
            let root = &root;
            move |app: &App, seen: &[Arc<EventRecord>]| {
                count(seen, answered) == answers
                    && activity(&app.snapshot, root) == Some(&AgentActivity::Idle)
            }
        };
        observe_seen_until(&mut app, settled(1)).await;
        child_turn.answer("done");
        model.turn().await.answer("noted");
        observe_seen_until(&mut app, settled(3)).await;
        let journal = seen(&app).await;
        assert!(recorded(&journal, agent_completed));
        let child = children(&journal).remove(0);
        let index = |app: &App| {
            let mut agents = app.projection.agents.iter();
            agents.position(|agent| agent.id == child).unwrap()
        };
        assert!(app.projection.agents[index(&app)].terminal());
        assert!(!app.projection.has_active_children());
        let visible = |projection: &Projection, at: usize, selected: &AgentId| {
            let mut visible = projection.visible(Some(selected));
            visible.any(|visible| visible == at)
        };
        let at = index(&app);
        assert!(visible(&app.projection, at, &root));
        app.projection.agents[at].lifecycle = expired_grace();
        assert!(app.projection.retire_completed_grace());
        assert!(!app.projection.retire_completed_grace());
        assert!(!visible(&app.projection, at, &root));
        // A retired agent stays in the tree while a descendant is selected.
        assert!(visible(&app.projection, at, &child.child(2)));
        let owner = app.projection.outline(&child).unwrap().owner_job.unwrap();
        // A whole later run folded into one update, never seen running, still shows its
        // own ending.
        let mut burst = app.snapshot.clone();
        if let Some(RunTiming::Took { until, .. }) =
            burst.jobs.get_mut(&owner).map(|job| &mut job.timing)
        {
            *until = chrono::Utc::now().timestamp_millis();
        }
        let at = index(&app);
        app.projection.agents[at].lifecycle = expired_grace();
        app.projection.reconcile(&burst);
        assert!(visible(&app.projection, index(&app), &root));
        let subscribed = app.snapshot.clone();
        answer_child(app.viewer().unwrap(), owner, "'more'").await;
        let running = job_state(owner, JobTransition::Running);
        observe_seen_until(&mut app, |_, seen| count(seen, &running) == 2).await;
        // Subscribed before it ran again and summarised after: the updates since the
        // subscription leave it running.
        let agents = bounded(session.store().agents()).await.unwrap();
        let owners = bounded(session.jobs().views(vec![owner])).await.unwrap();
        let mut fresh = Projection::new(agents, owners, &subscribed, session.host());
        fresh.reconcile(&subscribed);
        // The clock reads the copy of the owner the shared rule chooses, as reconcile does.
        let chosen = fresh.outlines.owner(&subscribed, &fresh.seen, &owner);
        let chosen = Timing::from(chosen.unwrap().timing);
        assert_eq!(fresh.timing(&agent(&fresh, &child), &subscribed), chosen);
        let journal = seen(&app).await;
        for record in journal
            .iter()
            .filter(|record| record.sequence > subscribed.applied)
        {
            fresh.observe(record, &app.snapshot);
        }
        fresh.reconcile(&app.snapshot);
        assert!(!agent(&fresh, &child).terminal());
        let sent = observe_find(&mut app, |app| job_for(app, "script")).await;
        observe_record(&mut app, job_finished(sent)).await;
        assert!(!app.projection.agents[index(&app)].terminal());
        // As an app opening the session now shows it.
        let viewer = app.viewer().unwrap();
        let outlined = bounded(viewer.call(skyhook_display::Outline)).await;
        let skyhook_display::Outlined { agents, owners } = outlined.unwrap();
        let fresh = Projection::new(agents, owners, &app.snapshot, session.host());
        let state = |projection: &Projection| {
            projection.owner_state(&agent(projection, &child), &app.snapshot)
        };
        assert_eq!(state(&app.projection), state(&fresh));
        assert!(app.projection.has_active_children() && app.snapshot.open_jobs());
        let waiting = app.agent_status(&agent(&app.projection, &root));
        assert_eq!(waiting, AgentDisplayState::Waiting(WaitReason::Child));

        next_turn(&mut model, &child).await.answer("done again");
        // The row ends with its owner job, which ends after the agent's completion.
        observe_seen_until(&mut app, |_, seen| count(seen, job_finished(owner)) == 2).await;
        assert!(app.projection.agents[index(&app)].terminal());
        assert!(visible(&app.projection, index(&app), &root));
    }

    fn expired_grace() -> AgentLifecycle {
        AgentLifecycle::Terminal {
            until: None,
            grace_started: Instant::now().checked_sub(COMPLETED_AGENT_GRACE),
        }
    }
}
