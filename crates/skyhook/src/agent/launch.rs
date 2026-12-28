//! Launching agents: preparing an agent's contract and context, installing its loop,
//! and restarting the child a job runs again.

use super::queue::Input;
use super::{
    AgentLaunch, AgentLoop, HarnessError, Invocation, Resumed, Runs, SessionRuntime, Turn, agents,
    child,
};
use crate::session::{
    Applied, AppliedDelegation, AppliedMode, Command, Contract, CoreState, Journaled, Plan,
};
use crate::target::TargetDefinition;
use skyhook_base::job::JobId;
use skyhook_display::identity::AgentId;
use skyhook_display::session::{SessionEvent, TodoItem, TurnFailure};
use skyhook_display::tool::policy::CapabilitySet;
use std::sync::Arc;
use tokio::sync::oneshot;

/// An agent's available depth and capabilities.
type Grants = (usize, CapabilitySet);

/// Journaled grants under the live ceiling and the depth the agent has left,
/// which may narrow them but never widen them: a lowered depth limit narrows
/// rather than refuses them.
fn resumed_grants(
    ceiling: &CapabilitySet,
    remaining: usize,
    (available_depth, capabilities): (usize, &CapabilitySet),
) -> Grants {
    let depth = available_depth.min(remaining);
    (depth, capabilities & &ceiling.for_agent(depth))
}

// One owner binds the resolved provider context, admitted capabilities, loop
// controls and initial journal publication to the same launch identity.
pub(super) struct PreparedAgentLaunch {
    runtime: Arc<SessionRuntime>,
    pub(super) agent_loop: AgentLoop,
    images: bool,
    mode: Option<AppliedMode>,
    available_depth: usize,
    /// What it is offered for its children.
    delegation: Option<AppliedDelegation>,
    start: Start,
}

/// Whether a prepared agent is journaled as it starts, with its initial todos and, for
/// the root of a new session, the targets the session starts with.
enum Start {
    New(Option<Vec<TodoItem>>, Option<Vec<TargetDefinition>>),
    /// Journaled before: resume as the journal, read beforehand, leaves it,
    /// without starting it again, read after how many of its loops had ended.
    Resume(Resumed, Box<Journaled>, u64),
}

impl Start {
    /// Whether it resumes on `profile` in place of its journaled model, which its
    /// start journals and the images its history holds must suit.
    fn moves_to(&self, profile: &skyhook_display::session::ProfileSnapshot) -> bool {
        matches!(self, Self::Resume(_, read, _) if read.contract.profile.name != profile.name)
    }

    /// Whether it resumes offered `delegation` in place of its journaled one, which its
    /// start journals and its tools are offered for.
    fn offers(&self, delegation: Option<&AppliedDelegation>) -> bool {
        matches!(self, Self::Resume(_, read, _) if read.contract.delegation.as_ref() != delegation)
    }
}

/// How an agent begins on the message committed with its start.
#[derive(Clone, Copy)]
pub(super) enum Prompted {
    /// A child answers its owner's call at once.
    Call(JobId),
    /// The root holds the message stopped short of an answer until its first turn.
    Opening,
}

impl PreparedAgentLaunch {
    pub(super) async fn prepare(
        runtime: Arc<SessionRuntime>,
        id: AgentId,
        owner_job: Option<JobId>,
        launch: AgentLaunch,
    ) -> Result<Self, HarnessError> {
        if id.depth() > runtime.harness.max_child_depth {
            return Err(HarnessError::ChildDepth);
        }
        let (contract, (available_depth, capabilities), start, facts) = match launch {
            AgentLaunch::New {
                model,
                delegation,
                todos,
                available_depth,
                location,
                mode,
                capabilities,
                facts,
            } => {
                let contract = Contract {
                    profile: runtime.profile(model)?,
                    mode,
                    delegation,
                    location,
                    context: None,
                };
                let grants = (available_depth, capabilities.for_agent(available_depth));
                let facts = facts.map(|facts| *facts);
                // Every entry references an agent, so a new session starts with its
                // root, the only agent that starts rather than resumes without an owner.
                let session = match id.parent() {
                    None => {
                        runtime.tools().await?;
                        Some((runtime.router).targets(crate::target::TargetRegistry::reconfigured))
                    }
                    Some(_) => None,
                };
                (contract, grants, Start::New(todos, session), Some(facts))
            }
            // Resumed as its journal leaves its last turn.
            AgentLaunch::Resume { on } => {
                let ended = runtime.store.read(|state| state.agents.ended(&id));
                let (journaled, grants, stopped) = runtime.journaled(&id).await?;
                let resumed = stopped.map_or(Resumed::Idle, Resumed::Parked);
                let mut contract = journaled.contract.clone();
                // A child keeps its own delegation across parent switches, but
                // offers only its current models. A missing model falls back to
                // the root's; only the root can wait for a selection to replace it.
                if id.parent().is_some() {
                    contract.delegation = contract
                        .delegation
                        .as_ref()
                        .and_then(|held| runtime.offered_now(held));
                    if !runtime.harness.models.contains_key(&contract.profile.name) {
                        contract.profile = runtime.profile(runtime.root_model())?;
                    }
                }
                if let Some(Runs { model, delegation }) = on {
                    if model != contract.profile.name {
                        contract.profile = runtime.profile(model)?;
                    }
                    contract.delegation = delegation;
                }
                let start = Start::Resume(resumed, journaled.into(), ended);
                (contract, grants, start, None)
            }
        };
        let Contract {
            profile,
            mode,
            delegation,
            location,
            ..
        } = contract;
        let conversation = runtime.open_conversation(&id, profile)?;
        let surface = match (facts, &location.target) {
            // Even a rename activates the root. Only its first work reaches the
            // workspace, rendering the prompt under the selection that work makes.
            (None, _) if id.parent().is_none() => None,
            (facts, target) => {
                // A restarted child has no call approving a new connection to a
                // named target. The root's facts are the session's own to read.
                let facts = match (facts, target) {
                    (Some(facts), _) => facts,
                    (None, skyhook_config::target::TargetRef::Root) => {
                        let unstopped = crate::job::CancellationToken::new();
                        Some(runtime.router.root().facts(&unstopped).await?)
                    }
                    (None, skyhook_config::target::TargetRef::Named(_)) => None,
                };
                let system = runtime
                    .system_prompt(
                        &id,
                        &location,
                        (available_depth, &capabilities),
                        mode.as_ref(),
                        facts,
                    )
                    .await?;
                let grants = (available_depth, &capabilities);
                Some(
                    runtime
                        .surface(&id, system, grants, delegation.as_ref())
                        .await?,
                )
            }
        };
        let (context, images) =
            super::AgentContext::open(&id, conversation, surface, &runtime.store).await?;
        // A journaled profile ran the history it resumes; another must suit it.
        if start.moves_to(&context.profile) {
            SessionRuntime::check_images(&context.profile, images)?;
        }
        Ok(Self {
            runtime,
            images,
            mode,
            agent_loop: AgentLoop {
                id,
                owner_job,
                context,
                location,
                capabilities,
            },
            available_depth,
            delegation,
            start,
        })
    }

    /// Whether it resumes as its journal was read once `ended` of its loops had ended.
    fn read_after(&self, ended: u64) -> bool {
        matches!(self.start, Start::Resume(.., at) if at == ended)
    }

    /// Parked on `held`, the deliveries its idle resumption would rest on.
    pub(super) fn resting_on(mut self, held: Option<TurnFailure>) -> Self {
        if let (Start::Resume(at @ Resumed::Idle, ..), Some(failure)) = (&mut self.start, held) {
            *at = Resumed::Parked(failure);
        }
        self
    }

    /// Journal the agent's start, if new, with its first `input`, and run its loop
    /// from the same commit. For a call, that commit accepts the call: unless its job
    /// ended or its name belongs to another installed child of its owner, it installs
    /// the child with its prompt, so the start record alone marks a call that can run
    /// again. Returns where the child's answer arrives.
    pub(super) async fn install(
        mut self,
        input: Option<Input>,
    ) -> Result<Option<ChildAnswer>, HarnessError> {
        let started = self.started();
        let targets = match &mut self.start {
            Start::New(_, Some(targets)) => std::mem::take(targets),
            _ => Vec::new(),
        };
        let store = self.runtime.store.clone();
        let agent = self.agent_loop.id.clone();
        let owner = self.agent_loop.owner_job;
        self.images |= input.as_ref().is_some_and(Input::images);
        let prompted = input
            .as_ref()
            .map(|_| owner.map_or(Prompted::Opening, Prompted::Call));
        let mut plan =
            Plan::new(started, move |state, _| self.run(state, prompted)).defining(targets);
        if let Some(input) = input {
            plan.user(agent, input.content, input.attachments);
        }
        let launch = move |state: &CoreState| {
            if let Some(Prompted::Call(job)) = prompted {
                state.jobs.accepts(job)?;
            }
            Ok::<_, HarnessError>(plan)
        };
        store.commit(Command::Start, launch).await
    }

    /// What journals a new agent's start with its seeded todos, or for one that
    /// resumes, the model it moves to, if any.
    pub(super) fn started(&self) -> Vec<(AgentId, SessionEvent)> {
        let (runtime, agent_loop) = (&self.runtime, &self.agent_loop);
        let delegation = self.delegation.as_ref();
        let Start::New(todos, session) = &self.start else {
            let profile = &agent_loop.context.profile;
            let moves = self.start.moves_to(profile) || self.start.offers(delegation);
            let moved = moves.then(|| {
                let profile = profile.clone();
                let delegation = delegation.map(Applied::selection);
                let changed = SessionEvent::ModelChanged {
                    profile,
                    delegation,
                };
                (agent_loop.id.clone(), changed)
            });
            return moved.into_iter().collect();
        };
        let started = SessionEvent::AgentStarted {
            owner_job: agent_loop.owner_job,
            profile: agent_loop.context.profile.clone(),
            available_depth: u32::try_from(self.available_depth).unwrap_or(u32::MAX),
            mode: self.mode.as_ref().map(AppliedMode::selection),
            delegation: delegation.map(Applied::selection),
            capabilities: agent_loop.capabilities.clone(),
            location: agent_loop.location.clone(),
        };
        let id = &agent_loop.id;
        let session = session
            .as_deref()
            .map(|targets| SessionEvent::SessionStarted {
                host: runtime.store.host().clone(),
                targets: crate::target::pins(targets),
                blocked: runtime.harness.blocked.clone(),
            });
        // The seed lands with the start, so the child never shows an empty list.
        let seeded = (todos.clone()).map(|items| SessionEvent::TodosReplaced { items });
        let events = session.into_iter().chain([started]).chain(seeded);
        events.map(|event| (id.clone(), event)).collect()
    }

    /// Install the agent in `state`, begun on what it was `prompted` where that is a
    /// call, and run its loop once the change applies.
    pub(super) fn run(
        self,
        state: &mut CoreState,
        prompted: Option<Prompted>,
    ) -> Option<ChildAnswer> {
        let Self {
            runtime,
            agent_loop,
            images,
            mode: _,
            available_depth,
            delegation,
            start,
        } = self;
        // A resumed agent's last invocation resolved: only input opens the next.
        let (turn, invocation, read) = match start {
            Start::New(..) => match prompted {
                Some(Prompted::Opening) => (
                    Turn::Parked(TurnFailure::Interrupted),
                    Invocation::Open,
                    None,
                ),
                _ => (Turn::Idle, Invocation::Open, None),
            },
            Start::Resume(Resumed::Idle, read, ..) => {
                (Turn::Idle, Invocation::Resolved, Some(read))
            }
            Start::Resume(Resumed::Parked(failure), read, ..) => {
                (Turn::Parked(failure), Invocation::Resolved, Some(read))
            }
        };
        // As of its start, which journals the model it moves to and what it is offered.
        let read = read.map(|mut read| {
            read.contract.profile = agent_loop.context.profile.clone();
            read.contract.delegation = delegation;
            *read
        });
        let id = agent_loop.id.clone();
        let facts = agents::AgentFacts {
            turn,
            since: chrono::Utc::now().timestamp_millis(),
            inbox: Default::default(),
            window: Default::default(),
            invocation,
            available_depth,
            turn_token: runtime.jobs.supervisor().token(),
            last_image: images.then_some(agent_loop.context.through()),
            queue: Vec::new(),
            stopped: false,
            chosen: Default::default(),
        };
        state.contracts.hold(&id, read);
        state.agents.insert(id.clone(), facts);
        let answer = match prompted {
            Some(Prompted::Call(job)) => {
                child::queue_launch_input(state, job, &id);
                let (done, answer) = oneshot::channel();
                state.agents.begin(&id, Some(done));
                Some(answer)
            }
            _ => None,
        };
        if let Some(job) = agent_loop.owner_job {
            runtime.jobs.hold_handles(state, job);
        }
        state.defer(move || {
            let supervisor = runtime.jobs.supervisor().clone();
            supervisor.spawn(async move { runtime.run_agent(agent_loop).await });
        });
        answer
    }
}

/// Where a child's answer to the invocation an input began arrives.
pub(super) type ChildAnswer = oneshot::Receiver<Result<String, TurnFailure>>;

impl SessionRuntime {
    /// Start child `id` for `job`, accepting the call as its child is installed.
    pub(super) async fn launch_child(
        self: &Arc<Self>,
        id: AgentId,
        launch: AgentLaunch,
        job: JobId,
        prompt: String,
    ) -> Result<ChildAnswer, HarnessError> {
        let prepared = PreparedAgentLaunch::prepare(self.clone(), id, Some(job), launch);
        let input = Input::prompt(prompt, Vec::new(), Default::default())?;
        let answer = prepared.await?.install(Some(input)).await?;
        Ok(answer.expect("a call's child answers it"))
    }
}

impl crate::job::Restarter for SessionRuntime {
    /// Under its owner's journaled contract, as the owner would resume: a child
    /// runs again with its owner's input, and a call stopped before it was
    /// accepted is asked for again, once its owner's loop runs to take what it
    /// delivers.
    fn resume(self: Arc<Self>, restarting: crate::job::Restarting) -> Option<crate::job::Resume> {
        let runtime = Arc::downgrade(&self);
        Some(match restarting.restart {
            crate::job::Restart::Child => {
                crate::job::Resume::Child(child::child_resume_handler(runtime, restarting))
            }
            crate::job::Restart::Call => crate::job::Resume::Call(Arc::new(move |lease| {
                let (runtime, owner) = (runtime.upgrade(), restarting.owner.clone());
                let job = restarting.job;
                Box::pin(async move {
                    let Some(runtime) = runtime else {
                        return;
                    };
                    let owned = |_: &CoreState| Ok(Plan::journal(Vec::new()));
                    let started = async {
                        runtime.with_loops(&owner, owned).await?;
                        let executor = runtime.tools().await?.executor.clone();
                        let (journaled, grants, _) = runtime.journaled(&owner).await?;
                        Ok((executor, journaled, grants))
                    };
                    match started.await {
                        Ok((executor, journaled, (_, capabilities))) => {
                            let relaunch = executor
                                .with_location(journaled.contract.location)
                                .with_capabilities(capabilities)
                                .relaunch();
                            relaunch(lease).await;
                        }
                        Err(error) => lease.fail(child::not_restarted(job, error).into()).await,
                    }
                })
            })),
        })
    }
}

/// What a change that needs loops found.
enum Looped<T, P> {
    Ran(T),
    /// These were parked without a loop prepared for them, which the change hands
    /// back with those it was given and the plan it did not make.
    Parked(Vec<(AgentId, JobId)>, Vec<PreparedAgentLaunch>, P),
}

impl SessionRuntime {
    /// Commit what `plan` makes, which needs `agent`'s loop and that of each
    /// child above it, whose owner takes what it delivers. The change that
    /// commits it starts each of them that is parked, prepared beforehand, so
    /// none runs two loops or parks between the check and the change. A child
    /// whose job can no longer run it is stopped; the root's loop is its own.
    pub(super) fn with_loops<'a, T, P>(
        self: &'a Arc<Self>,
        agent: &'a AgentId,
        plan: P,
    ) -> futures_util::future::BoxFuture<'a, Result<T, HarnessError>>
    where
        T: Send + 'static,
        P: FnOnce(&CoreState) -> Result<Plan<T>, HarnessError> + Send + 'static,
    {
        Box::pin(async move {
            let (mut prepared, mut plan) = (Vec::new(), plan);
            loop {
                let agent = agent.clone();
                let mut launches: Vec<PreparedAgentLaunch> = std::mem::take(&mut prepared);
                let looped = move |state: &CoreState| {
                    let (mut parked, mut starts) = (Vec::new(), Vec::new());
                    let chain = std::iter::successors(Some(agent.clone()), AgentId::parent);
                    for child in chain.filter(|child| child.parent().is_some()) {
                        match agents::child_loop(state, &child) {
                            agents::ChildLoop::Running => {}
                            agents::ChildLoop::Parked(job, ended) => {
                                let launch = launches.iter().position(|l| l.agent_loop.id == child);
                                // One read before its last loop ended is stale.
                                match launch.map(|at| launches.swap_remove(at)) {
                                    Some(launch) if launch.read_after(ended) => starts.push(launch),
                                    _ => parked.push((child, job)),
                                }
                            }
                            agents::ChildLoop::Stopped if child == agent => {
                                return Err(HarnessError::AgentStopped);
                            }
                            agents::ChildLoop::Stopped => {}
                        }
                    }
                    if !parked.is_empty() {
                        launches.append(&mut starts);
                        let parked = Looped::Parked(parked, launches, plan);
                        return Ok(Plan::new(Vec::new(), move |_, _| parked));
                    }
                    if !starts.is_empty() {
                        state.admits(Command::Start)?;
                    }
                    let moved = starts
                        .iter()
                        .flat_map(PreparedAgentLaunch::started)
                        .collect();
                    let start = move |state: &mut CoreState| {
                        starts
                            .into_iter()
                            .for_each(|start| drop(start.run(state, None)));
                    };
                    Ok(plan(state)?.after(moved, start, Looped::Ran))
                };
                match self.store.commit(Command::Journal, looped).await? {
                    Looped::Ran(value) => return Ok(value),
                    Looped::Parked(parked, launches, unplanned) => {
                        (prepared, plan) = (launches, unplanned);
                        let prepare = parked.into_iter().map(|(child, job)| {
                            let resume = AgentLaunch::Resume { on: None };
                            PreparedAgentLaunch::prepare(self.clone(), child, Some(job), resume)
                        });
                        for launch in futures_util::future::join_all(prepare).await {
                            prepared.push(launch?);
                        }
                    }
                }
            }
        })
    }

    /// What `agent`'s journal leaves of its contract, its grants, and why its last
    /// turn stopped short of an answer, if it did: the contract is held while it
    /// runs, as the root's always is, and otherwise read from the records its state
    /// names.
    pub(super) async fn journaled(
        &self,
        agent: &AgentId,
    ) -> Result<(Journaled, Grants, Option<TurnFailure>), HarnessError> {
        let recorded = self.store.contract(agent).await?;
        let recorded = recorded.ok_or_else(|| HarnessError::NoRecordedModel(agent.clone()))?;
        let journaled = (recorded.available_depth, &recorded.capabilities);
        let grants = self.narrowed(agent, journaled);
        Ok((recorded.journaled, grants, recorded.stopped))
    }

    /// The depth and capabilities `state` journaled for `agent`, under the live
    /// configuration.
    pub(super) fn granted(&self, state: &CoreState, agent: &AgentId) -> Option<Grants> {
        let started = state.agent_states.get(agent)?;
        Some(self.narrowed(agent, (started.available_depth, &started.capabilities)))
    }

    /// `agent`'s `journaled` grants under the live configuration.
    fn narrowed(&self, agent: &AgentId, journaled: (usize, &CapabilitySet)) -> Grants {
        let remaining = self.harness.max_child_depth.saturating_sub(agent.depth());
        resumed_grants(&self.capabilities, remaining, journaled)
    }

    /// What `pick` reads of `agent`'s journaled contract, given what it holds, while
    /// its journal is held.
    pub(super) fn held<T>(
        &self,
        agent: &AgentId,
        pick: impl FnOnce(&Contract, CapabilitySet) -> T,
    ) -> Option<T> {
        self.store.read(|state| {
            let contract = state.contracts.get(agent)?;
            let (_, capabilities) = self.granted(state, agent)?;
            Some(pick(contract, capabilities))
        })
    }
}

impl SessionRuntime {
    /// Reserve running `parent`'s next child id, before the launch that journals
    /// it.
    pub(super) async fn next_child(&self, parent: &AgentId) -> Option<AgentId> {
        let parent = parent.clone();
        self.store
            .live(move |state| state.contracts.next_child(&parent))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::queue::tests::{count, parent_inputs, start, stop};
    use crate::agent::tests::*;

    /// A call's launch is one commit: a fault refusing it leaves no child, seed or
    /// prompt, never part of them; a sync failing after it committed starts no agent.
    #[tokio::test]
    async fn launch_faults_never_install_a_live_agent() {
        for sync_fails in [false, true] {
            let (_root, _, session) = scripted_session([]).await;
            let runtime = &session.runtime;
            let todos = Some(vec![todo(
                "seed",
                skyhook_display::session::TodoStatus::Pending,
            )]);
            let id = runtime.next_child(&session.root).await.unwrap();
            let job = owner(&session, false).await;
            let launch = child_launch(&session, todos);
            let launch = PreparedAgentLaunch::prepare(runtime.clone(), id, Some(job), launch)
                .await
                .unwrap();
            let agent = launch.agent_loop.id.clone();
            let input = Input::prompt("child task".into(), Vec::new(), Default::default()).unwrap();
            let refuse = |store| crate::session::tests::refuse(store, "BEFORE INSERT ON entry");
            let refused = (!sync_fails).then(|| refuse(&runtime.store));
            if sync_fails {
                runtime.store.fail_syncs();
            }
            assert!(bounded(launch.install(Some(input))).await.is_err());
            drop(refused);
            assert!(runtime.agents(|agents| agents.get(&agent).is_none()));
            if !sync_fails {
                assert!(runtime.jobs.child_agent(job).await.is_none());
                let seeded = runtime.store.inspect_todos(&agent);
                assert!(seeded.is_empty());
                let visible = runtime.store.observe().snapshot;
                assert!(!visible.views.entries.contains_key(&agent));
            }
            let _ = bounded(session.shutdown()).await;
        }
    }

    #[tokio::test]
    async fn child_first_request_includes_parent_supplied_todos() {
        let todos = json!([
            {"text": "Inspect the implementation", "status": "completed"},
            {"text": "Make the change", "status": "in_progress"},
            {"text": "Run relevant checks", "status": "pending"},
            {"text": "Check \"quoted\" text\nand Unicode: café", "status": "pending"},
            {"text": "Keep the original order", "status": "completed"}
        ]);
        let arguments = json!({"prompt": "work", "todos": todos.clone()});
        let (_root, requests, session) = scripted_session([
            response(vec![tool_call(0, "delegate", "agent", arguments)]),
            answer("child done"),
            answer("root done"),
        ])
        .await;
        assert_eq!(session.prompt("delegate").await.unwrap(), "root done");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let child_request = &requests[1];
        let state = request_runtime_state(child_request);
        assert!(
            state.contains("\nin_progress:\n  Make the change\n"),
            "{state}"
        );
        let seeded: Vec<skyhook_display::session::TodoItem> =
            serde_json::from_value(todos).unwrap();
        let child = session.root.child(1);
        let journaled = session.runtime.store.inspect_todos(&child);
        assert_eq!(journaled, seeded);
    }

    /// A delegation deeper than the caller's budget, and any from a leaf child,
    /// directly or from a script, is refused without starting an agent.
    #[tokio::test]
    async fn leaf_children_cannot_invoke_agent_directly_or_from_scripts() {
        let too_deep = json!({"prompt":"too deep", "depth":4});
        let too_deep_script =
            json!({"source":"return await tool.agent({prompt:'too deep', depth:4}).unwrap();"});
        let script = json!({"source":"return tool.agent({prompt: 'escape'});"});
        let hidden = json!({"prompt":"try hidden delegation"});
        let (_root, requests, session) = scripted_session([
            response(vec![
                tool_call(0, "agent-too-deep", "agent", too_deep),
                tool_call(1, "script-too-deep", "script", too_deep_script),
            ]),
            response(vec![tool_call(0, "root-agent", "agent", hidden)]),
            response(vec![
                tool_call(0, "hidden-agent", "agent", json!({"prompt":"escape"})),
                tool_call(1, "script-agent", "script", script),
            ]),
            answer("child done"),
            answer("root done"),
        ])
        .await;
        assert_eq!(session.prompt("delegate").await.unwrap(), "root done");
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            5,
            "refused delegations must not start agents"
        );
        let results = last_tool_results(&requests[1]);
        assert_eq!(results.len(), 2);
        for result in results {
            let error = result.result["error"].as_str().unwrap();
            assert!(
                error.contains("depth") && error.contains("maximum 3"),
                "{error}"
            );
        }
        let results = last_tool_results(&requests[3]);
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|result| result.is_error));
        let error = results[0].result["error"].as_str().unwrap();
        assert!(error.contains("unavailable"));
    }

    /// Resumed grants are the exact journaled set, never the defaults, narrowed by
    /// the live ceiling and depth limit but never widened: a depth reduced to zero
    /// drops only the ability to delegate.
    #[test]
    fn resumed_grants_narrow_exact_journaled_capabilities() {
        use Capability::{Agents, Interactive, Mcp, Read};
        let set = |capabilities: &[Capability]| -> CapabilitySet {
            capabilities.iter().cloned().collect()
        };
        let (all, defaults) = (set(&Capability::ALL), CapabilitySet::default());
        let delegating = set(&[Read, Agents, Mcp, Interactive]);
        let delegated = set(&[Read, Mcp, Interactive]);
        let delegator = set(&[Read, Agents]);
        // (journaled, journaled depth, live ceiling, depth left) -> contract
        let cases = [
            (set(&[]), 1, defaults.clone(), 1, set(&[]), 1),
            (set(&[Read]), 1, all.clone(), 1, set(&[Read]), 1),
            (defaults, 1, delegator.clone(), 1, delegator, 1),
            (delegating.clone(), 1, all.clone(), 0, delegated, 0),
            (delegating.clone(), 1, all, 2, delegating, 1),
        ];
        for (journaled, depth, ceiling, left, capabilities, available_depth) in cases {
            assert_eq!(
                resumed_grants(&ceiling, left, (depth, &journaled)),
                (available_depth, capabilities),
                "{journaled:?} at depth {depth} with {left} left"
            );
        }
    }

    #[tokio::test]
    async fn child_names_are_owner_scoped_and_survive_completion_but_not_failed_launches() {
        use crate::tool::catalog::InvocationKind;
        use skyhook_display::job::JobState;
        let (root, tracking, session) = start(false).await;
        let runtime = &session.runtime;
        let root_inbox = quiet_root(&session);
        // Each invocation is a separate script, but the caller owns its children.
        let call = async |owner: &AgentId, source: &str| {
            bounded(runtime.executor().execute(
                owner.clone(),
                "script",
                json!({"source":source}),
                None,
            ))
            .await
            .unwrap()
            .output
            .value["value"]
                .clone()
        };
        let launch = |name| {
            format!("return await tool.agent({{prompt:'test:{name}',name:'{name}',bg:true}});")
        };
        let id =
            |view: &serde_json::Value| serde_json::from_value::<JobId>(view["id"].clone()).unwrap();
        let refused = |view: &serde_json::Value, existing: JobId| {
            assert_eq!(view["state"], "failed");
            assert!(view["id"].is_null(), "{view}");
            let error = view["error"].as_str().unwrap();
            assert!(error.contains("already exists"), "{error}");
            assert!(
                error.contains(&format!("control({{job: {existing}, send: ...}})")),
                "{error}"
            );
        };

        // A background handle is for the job, not proof the child was installed.
        // A later launch failure reaches the owner and leaves the name free.
        let executor = runtime.executor();
        let args = json!({"prompt":"unplaced", "name":"worker", "workspace":"blocked", "bg":true});
        let planned = executor.create(
            InvocationKind::Host,
            session.root.clone(),
            "agent",
            args,
            None,
        );
        let planned = bounded(planned).await.unwrap();
        std::fs::write(root.path().join("blocked"), "").unwrap();
        let unplaced = bounded(executor.run(planned)).await.unwrap();
        assert_eq!(unplaced.output.value["state"], "running");
        let unplaced = unplaced.job;
        until_pending(&session, &session.root).await;
        let pending = runtime.jobs.pending_delivery(&session.root).await;
        let event = pending.views().next().unwrap();
        assert_eq!(event.id, Some(unplaced));
        assert_eq!(event.state, Some(JobState::Failed));
        let error = event.error.as_ref().unwrap();
        assert!(error.contains("create directories"), "{error}");
        runtime.jobs.test_claim(unplaced).await.unwrap();
        let first = call(&session.root, &launch("worker")).await;
        assert_ne!(first["state"], "failed", "{first}");
        let first = id(&first);
        tracking.request(0).await;
        let duplicate = "return await tool.agent({prompt:'duplicate',name:'worker'});";
        refused(&call(&session.root, &launch("worker")).await, first);

        // A second caller may install its own worker while the root's worker is
        // still active. Resolve its identity from the actual installation record.
        let manager = id(&call(
            &session.root,
            "return await tool.agent({prompt:'test:manager',name:'manager',depth:1,bg:true});",
        )
        .await);
        tracking.request(1).await;
        let records = runtime.store.records();
        let manager = records
            .iter()
            .find_map(|record| match &record.event {
                SessionEvent::AgentStarted {
                    owner_job: Some(job),
                    ..
                } if *job == manager => Some(record.agent.clone()),
                _ => None,
            })
            .unwrap();
        let second = call(&manager, &launch("worker")).await;
        assert_ne!(second["state"], "failed", "{second}");
        let second = id(&second);
        assert_ne!(first, second);
        tracking.request(2).await;
        let completed = bounded(runtime.jobs.wait(second, true)).await.unwrap();
        assert_eq!(completed.state, JobState::Completed);
        refused(&call(&manager, duplicate).await, second);

        tracking.release(0);
        let completed = bounded(runtime.jobs.wait(first, true)).await.unwrap();
        assert_eq!(completed.state, JobState::Completed);
        // A parked child keeps its name.
        until_parked(&session, &runtime.jobs.child_agent(first).await.unwrap()).await;
        refused(&call(&session.root, duplicate).await, first);
        // Rejecting a duplicate does not interfere with the intended follow-up
        // path: the original child resumes under its existing ID and history.
        bounded(runtime.jobs.send(first, json!("test:resume")))
            .await
            .unwrap();
        let resumed = tracking.request(3).await;
        assert!(
            parent_inputs(resumed.messages())
                .iter()
                .any(|text| text.contains("test:resume"))
        );
        let completed = bounded(runtime.jobs.wait(first, true)).await.unwrap();
        assert_eq!(completed.output, Some(json!({"reply": "answer-3"})));
        drop(root_inbox);
        stop(&session).await;
        assert_eq!(count(&tracking), 4);
    }
}
