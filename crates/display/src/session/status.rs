//! What an agent is doing, as its prompt, owner, turn and unfinished work show it.
use super::{AgentActivity, ObservationSnapshot, TurnFailure, Turns};
use crate::identity::AgentId;
use crate::interaction::Asked;
use crate::job::{JobEnvelope, JobRole, JobState, RunTiming};
use crate::words;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitReason {
    ParentInput,
    Permission,
    Input,
    Child,
    Event,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentDisplayState {
    Ready,
    Working,
    Reconnecting { attempt: u64 },
    Compacting,
    RunningTools,
    Waiting(WaitReason),
    Job(JobState),
}

impl AgentId {
    /// A child takes its owner's name, or its numbered name when not named.
    pub fn display_name(&self, owner: Option<&JobEnvelope>) -> String {
        owner
            .and_then(|job| job.spec.name.as_ref())
            .map_or_else(|| self.default_name(), ToString::to_string)
    }
}

impl AgentDisplayState {
    /// Waiting for a person, not the parent or another event.
    pub fn needs_you(self) -> bool {
        matches!(
            self,
            Self::Waiting(WaitReason::Input | WaitReason::Permission)
        )
    }

    /// A turn that ended without its answer, as its job would have ended.
    pub fn stopped(failure: &TurnFailure) -> Self {
        Self::Job(failure.ended())
    }

    /// The turn alone, before accounting for prompts and jobs.
    pub fn of_activity(activity: &AgentActivity) -> Self {
        match activity {
            AgentActivity::Idle => Self::Ready,
            AgentActivity::Working => Self::Working,
            AgentActivity::Reconnecting { attempt } => Self::Reconnecting { attempt: *attempt },
            AgentActivity::Compacting => Self::Compacting,
            AgentActivity::Stopped(failure) => Self::stopped(failure),
            AgentActivity::WaitingChildren => Self::Waiting(WaitReason::Child),
            AgentActivity::Tools => Self::RunningTools,
        }
    }

    /// Whether to count the agent as running. Waiting is not running, even mid-turn.
    pub fn running(self) -> bool {
        matches!(
            self,
            Self::Working | Self::Reconnecting { .. } | Self::Compacting | Self::RunningTools
        )
    }

    pub fn label(self) -> String {
        match self {
            Self::Ready => "Ready".into(),
            Self::Working => words::WORKING.into(),
            Self::Reconnecting { attempt } => words::retrying(attempt),
            Self::Compacting => words::COMPACTING.into(),
            Self::RunningTools => words::RUNNING_TOOLS.into(),
            Self::Waiting(reason) => match reason {
                WaitReason::ParentInput => "Waiting for parent input",
                WaitReason::Permission => "Waiting for permission",
                WaitReason::Input => "Waiting for input",
                WaitReason::Child => words::WAITING_ON_AGENTS,
                WaitReason::Event => "Waiting",
            }
            .into(),
            Self::Job(state) => state.word().into(),
        }
    }
}

impl ObservationSnapshot {
    /// An agent's clock follows its open turn, including waits for children. Between
    /// turns a child shows its owner's current run and the root its last finished turn.
    /// A terminal owner wins even if replay left the child mid-turn.
    pub fn agent_timing(
        &self,
        agent: &AgentId,
        owner: Option<&JobEnvelope>,
        turns: &Turns,
    ) -> RunTiming {
        let terminal = owner.is_some_and(|job| job.state.is_terminal());
        if !terminal
            && let Some(activity) = self.activity.get(agent)
            && activity.state.is_busy()
        {
            return RunTiming::Since(activity.since);
        }
        if let Some(job) = owner {
            return job.timing;
        }
        match turns.finished(agent) {
            Some((since, until)) => RunTiming::Took { since, until },
            None => RunTiming::Unstarted,
        }
    }

    /// `agent` as its owner job (if any) and this view's pending prompts leave it.
    /// Prompts come in the order asked; a view can have answered one already.
    pub fn agent_status<'a>(
        &self,
        agent: &AgentId,
        owner: Option<JobState>,
        prompts: impl Iterator<Item = &'a Arc<Asked>>,
    ) -> AgentDisplayState {
        use AgentDisplayState as State;
        for prompt in prompts {
            let (asking, reason) = match prompt.as_ref() {
                Asked::Approval(request) => (&request.agent, WaitReason::Permission),
                Asked::Questions { agent, .. } => (agent, WaitReason::Input),
            };
            if asking == agent {
                return State::Waiting(reason);
            }
        }
        // Replay can leave a child looking busy after its owner ended.
        if let Some(state) = owner {
            if state.is_terminal() {
                return State::Job(state);
            }
            if state == JobState::WaitingInput {
                return State::Waiting(WaitReason::ParentInput);
            }
        }
        let activity = self
            .activity
            .get(agent)
            .map_or(State::Ready, |activity| State::of_activity(&activity.state));
        if !matches!(activity, State::Ready | State::RunningTools) {
            return activity;
        }
        let jobs = self.jobs.values().filter(|job| &job.agent == agent);
        let mut children = false;
        let mut tools = false;
        let mut waiting = false;
        for job in jobs.filter(|job| !job.state.is_terminal()) {
            match (job.spec.role, job.state) {
                (JobRole::Question, _) | (_, JobState::WaitingInput) => {
                    return State::Waiting(WaitReason::Input);
                }
                (JobRole::Wait, JobState::Running) => waiting = true,
                (JobRole::Agent, _) => children = true,
                _ => tools = true,
            }
        }
        if waiting {
            State::Waiting(WaitReason::Event)
        } else if tools {
            State::RunningTools
        } else if children {
            State::Waiting(WaitReason::Child)
        } else {
            activity
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::SessionId;
    use crate::job::JobSpec;
    use crate::session::ObservedActivity;
    use crate::tool::policy::AuthorizationRequest;
    use skyhook_base::job::JobId;

    fn root() -> AgentId {
        AgentId::root(SessionId::from_bytes([1; 16]))
    }

    fn activity(state: AgentActivity) -> ObservedActivity {
        ObservedActivity {
            state,
            since: 0,
            queued: Vec::new(),
            held: false,
        }
    }

    fn job(agent: &AgentId, id: JobId, role: JobRole, state: JobState) -> JobEnvelope {
        JobEnvelope {
            id,
            agent: agent.clone(),
            spec: Arc::new(JobSpec {
                role,
                ..crate::job::tests::spec("fixture")
            }),
            invocation: Default::default(),
            timing: Default::default(),
            state,
            images: Vec::new(),
            outcome: None,
            diagnostic: None,
            resumable: false,
            moved: None,
        }
    }

    /// A new invocation doesn't inherit the child's previous turn. Once busy, even
    /// waiting on its own children, the child shows its turn until the owner ends.
    #[test]
    fn a_child_times_its_turn_within_its_owners_run() {
        use crate::session::{AgentOutline, AgentSummary, AgentsPage};
        use RunTiming::{Since, Took, Unstarted};
        let root = root();
        let child = root.child(1);
        let mut owner = job(
            &root,
            JobId::new(1).unwrap(),
            JobRole::Agent,
            JobState::Queued,
        );
        assert_eq!(child.display_name(Some(&owner)), "agent 1");
        Arc::make_mut(&mut owner.spec).name = Some("reader".parse().unwrap());
        assert_eq!(child.display_name(Some(&owner)), "reader");
        let turns = Turns::read(&AgentsPage {
            agents: vec![AgentSummary {
                agent: child.clone(),
                outline: AgentOutline {
                    model: "test/test".parse().unwrap(),
                    delegation: None,
                    mode: None,
                    capabilities: Default::default(),
                    location: owner.spec.location.clone(),
                    owner_job: Some(owner.id),
                    brief: None,
                    todos: Vec::new(),
                    failure: None,
                },
                finished: Some((1, 3)),
                turn: None,
            }],
            ..Default::default()
        });
        let mut live = ObservationSnapshot::default();
        let clock = |live: &ObservationSnapshot, owner: &JobEnvelope| {
            live.agent_timing(&child, Some(owner), &turns)
        };
        assert_eq!(clock(&live, &owner), Unstarted);
        owner.state = JobState::WaitingInput;
        owner.timing = Since(5);
        assert_eq!(clock(&live, &owner), Since(5));
        owner.state = JobState::Running;
        let mut turn = activity(AgentActivity::WaitingChildren);
        turn.since = 7;
        live.activity.insert(child.clone(), turn);
        assert_eq!(clock(&live, &owner), Since(7));
        owner.state = JobState::Completed;
        owner.timing = Took { since: 5, until: 9 };
        assert_eq!(clock(&live, &owner), owner.timing);
        owner.state = JobState::Cancelled;
        owner.timing = Unstarted;
        assert_eq!(clock(&live, &owner), Unstarted);
    }

    /// Each agent shows its first pending prompt, even while waiting on its parent.
    /// Once answered, the owner takes precedence over a still busy turn.
    #[test]
    fn prompts_then_owner_then_turn() {
        use AgentDisplayState::{Job, Waiting, Working};
        use JobState::{Completed, Running, WaitingInput};
        let root = root();
        let child = root.child(1);
        let question = |agent| {
            Arc::new(Asked::Questions {
                questions: Vec::new(),
                agent,
                background: true,
            })
        };
        let approval = Arc::new(Asked::Approval(AuthorizationRequest {
            agent: child.clone(),
            job: JobId::new(1).unwrap(),
            parent: None,
            tool: "exec".into(),
            permissions: Vec::new(),
            arguments: serde_json::Value::Null,
        }));
        let prompts = [question(root.clone()), approval, question(child.clone())];
        let mut live = ObservationSnapshot::default();
        live.activity
            .insert(child.clone(), activity(AgentActivity::Working));
        let status =
            |owner, answered| live.agent_status(&child, Some(owner), prompts.iter().skip(answered));
        assert_eq!(status(WaitingInput, 0), Waiting(WaitReason::Permission));
        assert_eq!(status(WaitingInput, 2), Waiting(WaitReason::Input));
        assert_eq!(status(WaitingInput, 3), Waiting(WaitReason::ParentInput));
        assert_eq!(status(Completed, 3), Job(Completed));
        assert_eq!(status(Running, 3), Working);
        assert_eq!(
            live.agent_status(&root, None, prompts.iter().skip(1)),
            AgentDisplayState::Ready
        );
    }

    /// A wait outranks other work, a question outranks a wait, and the order in
    /// which the agent created its jobs makes no difference.
    #[test]
    fn agent_status_follows_unfinished_work_in_priority_order() {
        use AgentDisplayState::{Ready, RunningTools, Waiting};
        use JobRole::{Agent, Question, Tool, Wait};
        use JobState::{Completed, Running, WaitingInput};
        let agent = root();
        for reverse in [false, true] {
            let mut live = ObservationSnapshot::default();
            let mut check = |id, role, state, expected| {
                let id = JobId::new(if reverse { 6 - id } else { id }).unwrap();
                live.jobs.insert(id, job(&agent, id, role, state));
                assert_eq!(
                    live.agent_status(&agent, None, live.views.prompts.values()),
                    expected
                );
            };
            check(1, Agent, Running, Waiting(WaitReason::Child));
            check(2, Tool, Running, RunningTools);
            check(3, Wait, Running, Waiting(WaitReason::Event));
            check(4, Question, Running, Waiting(WaitReason::Input));
            check(4, Question, Completed, Waiting(WaitReason::Event));
            check(1, Agent, WaitingInput, Waiting(WaitReason::Input));
            check(1, Agent, Completed, Waiting(WaitReason::Event));
            check(3, Wait, Completed, RunningTools);
            check(2, Tool, Completed, Ready);
            check(3, Wait, JobState::Queued, RunningTools);
            assert_eq!(
                live.agent_status(&agent.child(1), None, live.views.prompts.values()),
                Ready
            );
        }
    }

    #[test]
    fn only_active_work_counts_as_running() {
        use AgentActivity::{
            Compacting, Idle, Reconnecting, Stopped, Tools, WaitingChildren, Working,
        };
        let root = root();
        let mut live = ObservationSnapshot::default();
        let mut status = |state| {
            live.activity.insert(root.clone(), activity(state));
            live.agent_status(&root, None, live.views.prompts.values())
        };
        let stopped = status(Stopped(TurnFailure::Interrupted));
        assert_eq!(stopped, AgentDisplayState::Job(JobState::Interrupted));
        assert!(!stopped.running());
        assert!(!status(Idle).running());
        assert!(!status(WaitingChildren).running());
        for state in [Working, Compacting, Tools, Reconnecting { attempt: 3 }] {
            assert!(status(state).running());
        }
    }
}
