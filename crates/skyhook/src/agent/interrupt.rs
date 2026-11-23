//! Interrupting agents: stopping their turns, settling what an interrupt left, and
//! breaking held links when a new prompt redirects the root.

use super::{
    AgentCommand, Flow, HarnessError, Selection, SessionRuntime, Submitted, Turn, Was, driver,
    refused_input,
};
use crate::job::CancelScope;
use crate::session::{Command, CoreState, Key, Plan, Wait};
use skyhook_display::agent::RowId;
use skyhook_display::identity::AgentId;
use skyhook_worker::job::JobId;
use std::sync::Arc;

impl SessionRuntime {
    /// Interrupt current turns without cancelling their owner jobs, in one step, and
    /// pause the session if that stopped anything. Each agent's part depends only on its own turn and work. A busy turn
    /// holding foreground child invocations is held on them, and any other is stopped.
    /// A child invocation yet to begin is stopped before it does, whether or not its
    /// owner's loop runs: the work that begins it runs as an interrupted turn. An agent
    /// between turns gives up the input it had yet to take, as a stopped turn gives up
    /// what was queued for it, and leaves its deliveries pending. An agent with no turn
    /// to stop gives up the foreground work its host started for it, such as a script,
    /// as a stopped turn gives up its own. Each of those counts once.
    ///
    /// Child agents are spared and restarted by `continue`; a holder keeps
    /// waiting for them, shown interrupted, until input redirects it (`redirect`).
    /// Foreground non-agent jobs have no resume point and are cancelled: the tool
    /// drain never observes the agent token, and job tokens descend from parent
    /// jobs, so the turn cannot unwind otherwise. Cancelling a script cancels what
    /// it launched.
    pub(super) fn stop_turns(&self, state: &mut CoreState, root: &AgentId) -> usize {
        let mut blocking = Vec::new();
        let mut count = state.jobs.preempt_unbegun();
        for agent in state.agents.within(root) {
            let work = state.jobs.live_work(&agent);
            // No turn of its own left such work running: its host started it.
            let hosted = state.jobs.uncancelled(&work.blocking);
            let takes = driver::takes_deliveries(state, &agent);
            let queued = state.agents.queued(&agent);
            let facts = state.agents.get_mut(&agent).expect("listed agents run");
            let stopped = match facts.turn {
                Turn::Busy if work.children => {
                    drop(facts.set_turn(Turn::Held));
                    // A held child keeps what it was sent for when its wait goes on.
                    if agent == *root {
                        state.agents.hold(&agent, None);
                    }
                    true
                }
                Turn::Busy => {
                    facts.stop();
                    state.agents.hand_back(&agent, &state.jobs);
                    state.agents.hold(&agent, None);
                    true
                }
                Turn::Held | Turn::Cancelled(Was::Held) => hosted,
                Turn::Idle | Turn::Stopping | Turn::Parked(_) | Turn::Cancelled(Was::Idle) => {
                    let waits = takes && facts.turn == Turn::Idle;
                    // What begins an invocation yet to begin stays: its owner counted it.
                    let rejected = state.agents.hand_back(&agent, &state.jobs);
                    if queued {
                        state.agents.hold(&agent, None);
                    }
                    rejected || waits || queued || hosted
                }
            };
            count += usize::from(stopped);
            // Blocking work is cancelled either way: a turn's commits an error result
            // that `continue` resumes from.
            blocking.extend(work.blocking);
        }
        (self.jobs).cancel_trees(state, blocking, CancelScope::Outcome);
        if count > 0 {
            state.agents.set_flow(Flow::Paused);
        }
        count
    }

    /// Wait for the agents an interrupt stopped to unwind the work they took,
    /// and for their jobs to publish their outcome: an interrupt cancels model
    /// futures before their loops have let go of that work, and before their
    /// owning jobs have finished journaling. Each such turn's token is cancelled
    /// and nothing admits it further, so it always ends. A held turn is not
    /// among them: it unwinds only once `continue` or new input moves it on. A
    /// launch the interrupt stopped before it began can still begin, parked
    /// interrupted, after this registers: its job is waited for too once it has.
    pub(super) async fn settle_interrupts(&self) {
        let running = |state: &mut CoreState| {
            let agents = state.agents.keys().cloned().collect::<Vec<_>>();
            (agents, state.jobs.preempted().collect::<Vec<_>>())
        };
        let published = |(agents, preempted): (Vec<AgentId>, Vec<JobId>)| {
            let agent_keys = agents.iter().cloned().map(Key::Agent);
            let keys = agent_keys.chain(preempted.iter().copied().map(Key::Job));
            let keys = keys.collect::<Vec<_>>();
            let published = move |state: &CoreState| {
                let turn = |agent: &&AgentId| (state.agents.get(*agent)).map(|facts| &facts.turn);
                if agents
                    .iter()
                    .any(|agent| turn(&agent) == Some(&Turn::Stopping))
                {
                    return None;
                }
                let interrupted = |agent: &&AgentId| turn(agent).is_some_and(Turn::interrupted);
                let interrupted = agents
                    .iter()
                    .filter(interrupted)
                    .cloned()
                    .collect::<Vec<_>>();
                state
                    .jobs
                    .interruptions_published(&interrupted, &preempted)
                    .then_some(())
            };
            Wait::on(keys, published)
        };
        let _ = self.store.until_after(running, published).await;
    }

    /// Give the root what was `submitted`, in one commit with the release of every
    /// link new input breaks: the foreground child invocations held turns wait
    /// on, at every depth, and the root's suspended ones. They go on in the
    /// background and the waits return. A held descendant has no input to join,
    /// so its turn ends interrupted. A released link ends as the interrupt left
    /// it: one whose child it held, or stopped before it began, ends interrupted
    /// in the same commit, so its call reads so. Queued input joins the root's
    /// turn at its next request; a direct prompt ends a turn that held what was
    /// released, to start the next. While a stop holds the root's queue, input
    /// queued by a caller that had not seen the stop waits with it and breaks
    /// nothing; from one that had, it is a new prompt, taken after what is held,
    /// with which it is admitted as one submission or refused whole, queueing
    /// nothing. A direct prompt runs ahead of what the stop holds, which joins
    /// its first request: refused where the session would refuse that. Refused as
    /// the session refuses input.
    pub(super) async fn redirect(
        self: &Arc<Self>,
        root: &AgentId,
        submitted: Submitted,
    ) -> Result<Vec<RowId>, HarnessError> {
        self.settle_interrupts().await;
        let (root, jobs, runtime) = (root.clone(), self.jobs.clone(), self.clone());
        let queue = move |state: &CoreState| {
            let admitted = state.admits(Command::Start);
            let Some(facts) = state.agents.get(&root).filter(|_| admitted.is_ok()) else {
                let refusal = || refused_input(state);
                if let Submitted::Prompt(command) = submitted {
                    command.refuse(refusal);
                }
                return Err(refusal());
            };
            // While a stop holds the queue, what a caller that had not seen it queues
            // waits with it; a new prompt, queued or direct, is admitted with it.
            let behind = matches!(&submitted,
                Submitted::Queued { seen, .. } if state.agents.behind(&root, *seen));
            let submitted = match submitted {
                Submitted::Queued { inputs, .. } if behind => {
                    let held =
                        move |state: &mut CoreState, _: &[_]| state.agents.queue(&root, inputs);
                    return Ok(Plan::new(Vec::new(), held));
                }
                submitted => submitted,
            };
            if state.agents.holding(&root) {
                // A direct prompt goes first, its selection moving the root before
                // what is held joins its request.
                let (ahead, more) = match &submitted {
                    Submitted::Queued { inputs, .. } => (None, inputs.as_slice()),
                    Submitted::Prompt(AgentCommand::Input { input, .. }) => (Some(input), &[][..]),
                    Submitted::Prompt(_) => (None, &[][..]),
                };
                runtime.admits_held(state, &root, (ahead, more), &Selection::default())?;
            }
            let held = state.agents.turned(&Turn::Held);
            let links = state.jobs.releases(&root, &held);
            let joins = matches!(submitted, Submitted::Queued { .. });
            let ends =
                !joins && facts.turn == Turn::Busy && links.iter().any(|(_, owner)| owner == &root);
            let released = crate::job::release_records(&links);
            Ok(Plan::new(released, move |state, _| {
                state.agents.set_flow(Flow::Open);
                let mut stopped = Vec::new();
                for agent in held.into_iter().chain(ends.then(|| root.clone())) {
                    let facts = state.agents.get_mut(&agent).expect("agents stay");
                    if agent == root && joins {
                        facts.set_turn(Turn::Busy);
                        continue;
                    }
                    // Cancelled before its wait returns: the released wait must not
                    // reach its request boundary as a running turn.
                    facts.stop();
                    stopped.push(agent);
                }
                // Each link the interrupt stopped ends interrupted now, so its
                // released wait returns that, and `continue` resumes it.
                jobs.conclude(state, crate::job::Concluding::Released(&links));
                match submitted {
                    Submitted::Prompt(command) => {
                        state.agents.send(&root, command);
                        Vec::new()
                    }
                    Submitted::Queued { inputs, .. } => {
                        let facts = state.agents.get_mut(&root).expect("the root runs");
                        facts.stopped = false;
                        state.agents.queue(&root, inputs)
                    }
                }
            }))
        };
        self.store.commit(Command::Journal, queue).await
    }

    /// Stop the tree under `root` for good, as its owner gave it up: each turn
    /// is cancelled, so nothing more it asks is admitted, and the jobs each agent
    /// owns are cancelled. A held turn waits on its children until those
    /// cancellations end them.
    pub(super) async fn interrupt_tree(&self, root: &AgentId) {
        let (root, jobs) = (root.clone(), self.jobs.clone());
        let interrupt = move |state: &mut CoreState| {
            let agents = state.agents.within(&root);
            state.agents.cancel_turns(&agents);
            jobs.cancel_owned(state, &agents, CancelScope::Outcome);
        };
        self.store.live(interrupt).await
    }
}

#[cfg(test)]
mod tests {
    use crate::agent::tests::*;
    use crate::tests::new_id;
    use skyhook_display::job::{JobEnd, JobState};
    use std::assert_matches;

    /// Root → child → grandchild, interrupted while the grandchild streams beside
    /// the child's blocking `exec`: the exec is cancelled, the grandchild retained,
    /// and the child's and root's turns stay held on it. `after` scripts the
    /// requests that follow the interrupted three. Only a `durable` session can be
    /// reopened.
    async fn held_chain(
        durable: bool,
        after: impl IntoIterator<Item = Step>,
    ) -> (
        tempfile::TempDir,
        Harness,
        Arc<Script>,
        SessionHandle,
        tokio::task::JoinHandle<Result<String, HarnessError>>,
    ) {
        let sleep = tool_call(1, "sleep", "exec", json!({"command": "sleep 30"}));
        let steps = [
            Step::new(response(vec![delegation("child", 1)])),
            Step::new(response(vec![delegation("grandchild", 0), sleep])),
            Step::new(Vec::new()).midstream(),
        ];
        let requests = Requests::default();
        let provider = Script::new(steps.into_iter().chain(after), &requests);
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, provider.clone()).await;
        let session = if durable {
            harness.new_session(new_id()).await.unwrap()
        } else {
            ephemeral_session(&harness).await
        };
        let parent = spawn_prompt(&session, "delegate");
        provider.held(2).await;
        let child = session.root.child(1);
        let running = |job: &skyhook_display::job::JobEnvelope| {
            job.spec.tool == "exec" && job.state == JobState::Running
        };
        let exec = job_found(&session, &child, running).await;
        assert_eq!(session.interrupt().await, 3);
        assert_eq!(turn(&session, &child), Turn::Held);
        assert_eq!(turn(&session, &session.root), Turn::Held);
        until(&session, exec, |job| job.state == JobState::Cancelled).await;
        (root, harness, provider, session, parent)
    }

    /// An interrupt stops the script a host started for a root with no turn to stop,
    /// and the child agent the script launched, as it stops a turn's: each agent once,
    /// and nothing an interrupt after it finds left.
    #[tokio::test]
    async fn interrupt_stops_a_host_script_and_what_it_launched() {
        let requests = Requests::default();
        let provider = Script::new([Step::new(Vec::new()).midstream()], &requests);
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, provider.clone()).await;
        let session = ephemeral_session(&harness).await;
        let script = session.start_script("await tool.agent({prompt: 'child'});");
        let script = bounded(script).await.unwrap();
        let job = script.job();
        let ended = tokio::spawn(script.end());
        provider.held(0).await;
        assert_eq!(turn(&session, &session.root), Turn::Idle);
        assert_eq!(session.interrupt().await, 2);
        assert_matches!(
            bounded(ended).await.unwrap(),
            Err(HarnessError::Execution(_))
        );
        let launched = job_found(&session, &session.root, |job| job.spec.tool == "agent").await;
        for job in [job, launched] {
            until(&session, job, |job| job.state == JobState::Cancelled).await;
        }
        assert_eq!(session.interrupt().await, 0);
        session.shutdown().await.unwrap();
    }

    /// An interrupt takes nothing from what `continue` restarts: a child that had
    /// already failed under the foreground script it cancels is restarted by a
    /// continue, live and once the session is reopened alike.
    #[tokio::test]
    async fn continue_restarts_the_failed_child_of_a_script_an_interrupt_cancelled() {
        use skyhook_display::provider::ProviderErrorKind;
        let source = "await tool.agent({prompt: 'child', depth: 0}); await sleep(60000);";
        for reopened in [false, true] {
            let call = tool_call(0, "script", "script", json!({"source": source}));
            let steps = vec![
                Step::new(response(vec![call])),
                Step::fail(ProviderErrorKind::Protocol.error("not retried")),
                Step::new(answer("continued")),
                Step::new(answer("child resumed")),
            ];
            let provider = Script::new(steps, &Requests::default());
            let root = tempfile::tempdir().unwrap();
            let sessions = root.path().join("sessions");
            let harness = test_harness(root.path(), &sessions, provider.clone()).await;
            let session = harness.new_session(new_id()).await.unwrap();
            let prompted = spawn_prompt(&session, "delegate");
            let failed = |job: &skyhook_display::job::JobEnvelope| {
                job.spec.tool == "agent" && job.state == JobState::Failed
            };
            job_found(&session, &session.root, failed).await;
            session.interrupt().await;
            drop(bounded(prompted).await);
            let session = match reopened {
                true => {
                    let id = session.id();
                    bounded(session.shutdown()).await.unwrap();
                    session.close().await.unwrap();
                    harness.resume_session(id).await.unwrap()
                }
                false => session,
            };
            let continued = bounded(session.continue_turn_with(Selection::default())).await;
            assert_eq!(
                continued.unwrap().children_resumed,
                1,
                "reopened: {reopened}"
            );
            shutdown_session(session).await;
        }
    }

    /// Continuing a held chain restarts the grandchild, and the whole tree answers
    /// through the preserved waits. Continue resumes every holder's wait, not only
    /// the root's: the child's resumed turn is busy again, so a second interrupt
    /// stops it.
    #[tokio::test]
    async fn continue_resumes_a_turn_held_on_a_retained_child_beside_cancelled_work() {
        let (_root, _harness, provider, session, parent) = held_chain(
            false,
            [
                Step::new(answer("grandchild recovered")),
                Step::new(Vec::new()).midstream(),
                Step::new(answer("child done")),
                Step::new(answer("parent done")),
            ],
        )
        .await;
        assert_eq!(bounded(session.continue_turn()).await.unwrap(), "");
        let resumed = rendered(&provider.request(4).await);
        assert!(resumed.contains("grandchild recovered"), "{resumed}");
        let child = session.root.child(1);
        assert_eq!(turn(&session, &child), Turn::Busy);
        // The root holding the interrupted child shows interrupted again.
        assert_eq!(session.interrupt().await, 2);
        assert!(turn(&session, &child).interrupted());
        assert_eq!(bounded(session.continue_turn()).await.unwrap(), "");
        assert_eq!(bounded(parent).await.unwrap().unwrap(), "parent done");
        // The interrupt journals how the exec it stopped ended, and no cancellation.
        let records = session.runtime.store.records();
        let ended = count!(
            &records,
            SessionEvent::JobFinished {
                state: JobEnd::Cancelled,
                ..
            }
        );
        let recorded = count!(&records, SessionEvent::JobCancelRequested { .. });
        assert_eq!((ended, recorded), (1, 0));
        session.shutdown().await.unwrap();
    }

    /// Closing leaves every link of a held chain interrupted, as it leaves any
    /// interruption: a continue once closing has begun is refused and journals
    /// nothing, and reopened, `continue` restarts the child and grandchild.
    #[tokio::test]
    async fn shutdown_leaves_a_held_chain_resumable() {
        let recovered = (0..8).map(|_| Step::new(answer("recovered")));
        let (_root, harness, _provider, session, parent) = held_chain(true, recovered).await;
        let id = session.id();
        bounded(session.shutdown()).await.unwrap();
        assert!(bounded(parent).await.unwrap().is_err());
        let closed = session.runtime.store.records();
        let refused = bounded(session.continue_turn()).await;
        assert!(
            matches!(
                refused,
                Err(HarnessError::Session(SessionError::Refused(
                    skyhook_display::session::SessionPhase::ShuttingDown
                )))
            ),
            "{refused:?}"
        );
        assert_eq!(session.runtime.store.records(), closed);
        session.close().await.unwrap();
        let resumed = harness.resume_session(id).await.unwrap();
        let child = resumed.root.child(1);
        let delegated = async |owner: &AgentId| {
            let jobs = resumed.runtime.jobs.list(owner).await.unwrap();
            jobs.into_iter()
                .find(|job| job.spec.tool == "agent")
                .unwrap()
        };
        for owner in [&resumed.root, &child] {
            let state = delegated(owner).await.state;
            assert_eq!(state, JobState::Interrupted, "{owner}");
        }
        bounded(resumed.continue_turn()).await.unwrap();
        for owner in [&resumed.root, &child] {
            let job = delegated(owner).await.id;
            let state = terminal(&resumed, job).await.state;
            assert_eq!(state, JobState::Completed, "{owner}");
        }
        shutdown_session(resumed).await;
    }

    /// A new prompt breaks the link at every depth: the held child ends its turn
    /// interrupted rather than asking its model, so each link is retained
    /// interrupted and the prompt answers.
    #[tokio::test]
    async fn prompt_redirects_a_chain_held_on_a_retained_grandchild() {
        let (_root, _harness, provider, session, parent) =
            held_chain(false, [Step::new(answer("redirected"))]).await;
        assert_eq!(
            bounded(session.prompt("new direction")).await.unwrap(),
            "redirected"
        );
        assert!(bounded(parent).await.unwrap().is_err());
        let child = session.root.child(1);
        for owner in [&session.root, &child] {
            let jobs = session.runtime.jobs.list(owner).await.unwrap();
            let agent = jobs.iter().find(|job| job.spec.tool == "agent").unwrap();
            until(&session, agent.id, |job| job.state == JobState::Interrupted).await;
        }
        assert_eq!(turn(&session, &child), INTERRUPTED);
        let records = session.runtime.store.records();
        let released = records.iter().filter(|record| record.agent == child);
        let released = count!(released, SessionEvent::MessageCommitted { message: Message::Tool(result) }
            if result.call_id == "grandchild");
        assert_eq!(released, 1);
        let redirected = rendered(&provider.request(3).await);
        assert!(
            redirected.contains("interrupted") && redirected.contains("new direction"),
            "{redirected}"
        );
        session.shutdown().await.unwrap();
    }

    /// A child launched by a foreground script dies with it, so the interrupt
    /// holds nothing: the root's turn ends interrupted instead of taking the
    /// script's cancellation to its model.
    #[tokio::test]
    async fn interrupt_ends_a_turn_whose_child_dies_with_its_script() {
        let source = json!({"source": "return await tool.agent({prompt: 'work', depth: 0});"});
        let steps = [
            Step::new(response(vec![tool_call(0, "script", "script", source)])),
            Step::new(Vec::new()).midstream(),
            Step::new(answer("unprompted")),
        ];
        let provider = Script::new(steps, &Requests::default());
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, provider.clone()).await;
        let session = ephemeral_session(&harness).await;
        let parent = spawn_prompt(&session, "delegate");
        provider.request(1).await;
        assert_eq!(session.interrupt().await, 2);
        let ended = bounded(parent).await.unwrap();
        assert_matches!(ended, Err(HarnessError::Interrupted));
        assert!(!provider.requested_from(2));
        session.shutdown().await.unwrap();
    }

    /// A holder whose held child is cancelled on request runs on, making calls
    /// again, and a second interrupt stops it.
    #[tokio::test]
    async fn cancelling_a_held_child_lets_its_holder_run_on() {
        let script = json!({"source": "return 1;"});
        let after = [
            Step::new(response(vec![tool_call(0, "script", "script", script)])),
            Step::new(Vec::new()).midstream(),
        ];
        let root = tempfile::tempdir().unwrap();
        let (_harness, session, provider, _, parent, job) =
            held_on_interrupted_child(root.path(), false, after).await;
        session.runtime.jobs.cancel(job).await.unwrap();
        provider.request(3).await;
        let jobs = session.runtime.jobs.list(&session.root).await.unwrap();
        assert!(jobs.iter().any(|job| job.spec.tool == "script"), "{jobs:?}");
        assert_eq!(session.interrupt().await, 1);
        let ended = bounded(parent).await.unwrap();
        assert_matches!(ended, Err(HarnessError::Interrupted));
        session.shutdown().await.unwrap();
    }

    /// A held turn whose tree is cancelled never runs on, whether a cancellation
    /// of the job it holds lands before or after: it asks nothing more and ends
    /// interrupted.
    #[tokio::test]
    async fn a_held_turn_whose_tree_is_cancelled_never_runs_on() {
        for tree_first in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let after = [Step::new(answer("must not run"))];
            let (_harness, session, provider, _, parent, job) =
                held_on_interrupted_child(root.path(), false, after).await;
            let cancel = session.runtime.jobs.cancel(job);
            let tree = session.runtime.interrupt_tree(&session.root);
            match tree_first {
                true => drop(tokio::join!(tree, cancel)),
                false => drop(tokio::join!(cancel, tree)),
            }
            let ended = bounded(parent).await.unwrap();
            assert!(
                matches!(ended, Err(HarnessError::Interrupted)),
                "{tree_first}: {ended:?}"
            );
            assert!(
                !provider.requested_from(2),
                "{tree_first}: the held turn ran on"
            );
            session.shutdown().await.unwrap();
        }
    }

    /// A held turn whose wait ends without `continue` or a cancellation parks
    /// interrupted, its results committed: it asks its model only once continued.
    #[tokio::test]
    async fn a_held_turn_whose_wait_ends_parks_interrupted() {
        // A launch its tool refuses, after the interrupt held the root on it.
        let refused = json!({"prompt": "too deep", "depth": 9});
        let steps = [
            Step::new(response(vec![tool_call(0, "child", "agent", refused)])),
            Step::new(answer("root done")),
        ];
        let provider = Script::new(steps, &Requests::default());
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, provider.clone()).await;
        let session = ephemeral_session(&harness).await;
        let delegated: fn(&SessionEvent) -> bool =
            |event| matches!(event, SessionEvent::JobCreated { .. });
        let interrupted = interrupt_on(&session, &session.root, delegated).await;
        let parent = spawn_prompt(&session, "delegate");
        assert_eq!(bounded(interrupted).await, 2);
        let ended = bounded(parent).await.unwrap();
        assert_matches!(ended, Err(HarnessError::Interrupted));
        assert_eq!(turn(&session, &session.root), INTERRUPTED);
        assert!(!provider.requested_from(1), "the held turn ran on");
        assert_eq!(bounded(session.continue_turn()).await.unwrap(), "root done");
        assert!(rendered(&provider.request(1).await).contains("available depth"));
        session.shutdown().await.unwrap();
    }

    /// Its owner is held on a child that answered while work of its own keeps
    /// its invocation open, though no turn of the child's runs. What that work
    /// then delivers waits with the paused session, and `continue` lets the
    /// child take it, answer and complete through the preserved wait.
    #[tokio::test]
    async fn interrupt_holds_the_owner_of_an_answered_child_still_open() {
        let (_root, requests, session) =
            scripted_session(answered_child_with_work("child done")).await;
        let child = session.root.child(1);
        let mut events = session.runtime.store.observe().updates;
        let parent = spawn_prompt(&session, "delegate");
        bounded(async {
            while !matches!(events.recv().await.unwrap().event,
                RuntimeEvent::TurnCompleted { agent } if agent == child)
            {}
        })
        .await;
        assert_eq!(session.interrupt().await, 1);
        assert_eq!(turn(&session, &session.root), Turn::Held);
        let jobs = &session.runtime.jobs;
        let work = jobs.list(&child).await.unwrap()[0].id;
        jobs.send(work, json!("released")).await.unwrap();
        until_pending(&session, &child).await;
        assert_eq!(turn(&session, &child), Turn::Idle, "it took a delivery");
        assert_eq!(requests.lock().unwrap().len(), 3);
        assert_eq!(bounded(session.continue_turn()).await.unwrap(), "");
        assert_eq!(bounded(parent).await.unwrap().unwrap(), "root done");
        session.shutdown().await.unwrap();
    }

    /// An interrupt that lands before a child begins its invocation, launched or
    /// not, stops it: its first take parks it without a request, its parent is
    /// held and makes no more calls, and `continue` resumes the child from the
    /// prompt its launch committed.
    #[tokio::test]
    async fn interrupt_stops_a_child_that_has_yet_to_begin() {
        // The record the interrupt lands behind, and whose record it is.
        type Landing = (fn(&SessionEvent) -> bool, fn(&AgentId) -> AgentId);
        let delegated: Landing = (
            |event| matches!(event, SessionEvent::JobCreated { spec, .. } if spec.tool == "agent"),
            AgentId::clone,
        );
        let launched: Landing = (
            |event| matches!(event, SessionEvent::AgentStarted { .. }),
            |root| root.child(1),
        );
        let child = json!({"prompt": "child task", "depth": 0});
        // What the interrupt stops: an installed child also gives up its
        // owner's input.
        for ((landing, lander), stopped) in [(delegated, 2), (launched, 3)] {
            let steps = [
                Step::new(response(vec![tool_call(
                    0,
                    "child",
                    "agent",
                    child.clone(),
                )])),
                Step::new(answer("child done")),
                Step::new(answer("root done")),
            ];
            let provider = Script::new(steps, &Requests::default());
            let root = tempfile::tempdir().unwrap();
            let sessions = root.path().join("sessions");
            let harness = test_harness(root.path(), &sessions, provider.clone()).await;
            let session = ephemeral_session(&harness).await;
            // Owner input behind the launch goes with the stopped turn; the work
            // that begins the child does not.
            let input = queue::Input {
                content: vec![skyhook_display::session::UserPart::Text {
                    text: "owner input".into(),
                }],
                attachments: Vec::new(),
                options: Selection::default(),
            };
            let (child, queued) = (session.root.child(1), vec![input]);
            // Both queued behind the landing commit, ahead of the child's first take.
            let interrupting = session.clone();
            let lander = lander(&session.root);
            let interrupted = on_commit(&session.runtime.store, &lander, landing, move || {
                interrupting.runtime.store.enqueue(move |state| {
                    state.agents.queue(&child, queued);
                });
                async move { interrupting.interrupt().await }
            });
            let interrupted = interrupted.await;
            let parent = spawn_prompt(&session, "delegate");
            assert_eq!(bounded(interrupted).await, stopped);
            assert_eq!(turn(&session, &session.root), Turn::Held);
            let jobs = session.runtime.jobs.list(&session.root).await.unwrap();
            let delegation = jobs.iter().find(|job| job.spec.tool == "agent").unwrap().id;
            until(&session, delegation, |job| {
                job.state == JobState::Interrupted
            })
            .await;
            assert!(!provider.requested_from(1), "the child requested");
            assert_eq!(turn(&session, &session.root.child(1)), INTERRUPTED);
            assert_eq!(bounded(session.continue_turn()).await.unwrap(), "");
            assert_eq!(bounded(parent).await.unwrap().unwrap(), "root done");
            let resumed = provider.request(1).await;
            let inputs = crate::agent::queue::tests::parent_inputs(resumed.messages());
            assert_eq!(inputs, ["child task"]);
            session.shutdown().await.unwrap();
        }
    }

    /// A chain three deep, stopped as the last link's launch is created or
    /// installs its child. An interrupt holds every link above it, so a
    /// redirect resolves them all. A shutdown alone, as a crash would, leaves
    /// every delegation interrupted: reopened, `continue` completes those whose
    /// child was installed, the last from the prompt its launch committed, and a
    /// call that installed none, never accepted, asks again and then launches.
    #[tokio::test]
    async fn every_link_above_a_child_yet_to_begin_stops_and_resumes() {
        type Landing = fn(&SessionEvent) -> bool;
        let created: Landing = |event| matches!(event, SessionEvent::JobCreated { spec, .. } if spec.arguments["prompt"] == "last");
        let installed: Landing = |event| {
            matches!(event, SessionEvent::MessageCommitted { message: Message::User(parts) }
            if matches!(parts.as_slice(), [UserPart::Text { text }] if text == "last"))
        };
        let depth: u32 = 3;
        // Whether the last launch installed its child, and what follows.
        for (accepted, redirect) in [(false, true), (false, false), (true, false)] {
            let landing = if accepted { installed } else { created };
            let delegate = |link: u32| {
                let prompt = match link + 1 == depth {
                    true => "last".to_owned(),
                    false => format!("link {link}"),
                };
                let arguments = json!({"prompt": prompt, "depth": depth - 1 - link});
                Step::new(response(vec![tool_call(0, "delegate", "agent", arguments)]))
            };
            let done = (0..4 * depth + 4).map(|_| Step::new(answer("done")));
            let provider = Script::new((0..depth).map(delegate).chain(done), &Requests::default());
            let root = tempfile::tempdir().unwrap();
            let sessions = root.path().join("sessions");
            let harness = test_harness(root.path(), &sessions, provider.clone()).await;
            let session = if redirect {
                ephemeral_session(&harness).await
            } else {
                harness.new_session(new_id()).await.unwrap()
            };
            let links: Vec<_> =
                std::iter::successors(Some(session.root.clone()), |link| Some(link.child(1)))
                    .take(depth as usize)
                    .collect();
            let last = links.last().unwrap();
            let lander = if accepted {
                last.child(1)
            } else {
                last.clone()
            };
            if redirect {
                // Queued behind the last delegation, ahead of its launch.
                let interrupted = interrupt_on(&session, &lander, landing).await;
                let parent = spawn_prompt(&session, "delegate");
                assert_eq!(bounded(interrupted).await, depth as usize + 1);
                for link in &links {
                    assert_eq!(turn(&session, link), Turn::Held, "{link}");
                }
                assert_eq!(bounded(session.prompt("redirect")).await.unwrap(), "done");
                assert!(bounded(parent).await.unwrap().is_err());
                session.shutdown().await.unwrap();
                continue;
            }
            let closing = session.clone();
            let store = &session.runtime.store;
            let shutdown = on_commit(store, &lander, landing, move || async move {
                closing.shutdown().await
            });
            let shutdown = shutdown.await;
            let parent = spawn_prompt(&session, "delegate");
            bounded(shutdown).await.unwrap();
            assert!(bounded(parent).await.unwrap().is_err());
            let id = session.id();
            session.close().await.unwrap();
            drop(session);
            let resumed = harness.resume_session(id).await.unwrap();
            let delegation = async |owner: &AgentId| {
                let jobs = resumed.runtime.jobs.list(owner).await.unwrap().into_iter();
                jobs.into_iter()
                    .find(|job| job.spec.tool == "agent")
                    .unwrap()
            };
            for link in &links {
                let delegated = delegation(link).await;
                assert_eq!(delegated.state, JobState::Interrupted, "{link}");
                assert!(delegated.resumable, "{link}");
            }
            let served = provider.requests.lock().unwrap().len();
            bounded(resumed.continue_turn()).await.unwrap();
            let (last, above) = links.split_last().unwrap();
            for link in above {
                let state = terminal(&resumed, delegation(link).await.id).await.state;
                assert_eq!(state, JobState::Completed, "{link}");
            }
            let state = terminal(&resumed, delegation(last).await.id).await.state;
            assert_eq!(state, JobState::Completed, "{last}");
            let records = resumed.runtime.store.records();
            let started = count!(&records, SessionEvent::AgentStarted { .. });
            assert_eq!(started, depth as usize + 1, "every link launched once");
            let child = ContextId::from(&last.child(1));
            let first = (provider.requests.lock().unwrap()[served..].iter())
                .find(|served| served.context_id == child)
                .map(|served| rendered(&served.request));
            assert!(first.unwrap().contains("last"));
            shutdown_session(resumed).await;
        }
    }

    /// An interrupt hands back the prompts an agent had yet to take, and the root
    /// holds its queued input, its turn as it was, until a direct prompt runs ahead
    /// of it and takes it at its first request. Between turns that is a prompt and
    /// a queued batch, sent in the interrupt's own step, as when the agent's loop
    /// has yet to come back for them; behind a turn the interrupt stops, a prompt
    /// that would have followed it.
    #[tokio::test]
    async fn interrupt_hands_back_untaken_prompts_and_holds_queued_input() {
        let steps = [
            Step::new(Vec::new()).midstream(),
            Step::new(answer("unprompted")),
        ];
        let provider = Script::new(steps, &Requests::default());
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, provider.clone()).await;
        let session = ephemeral_session(&harness).await;
        let (runtime, root) = (session.runtime.clone(), session.root.clone());
        let (done, prompted) = oneshot::channel();
        let interrupt = move |state: &mut CoreState| {
            let prompt = AgentCommand::Input {
                input: queue::Input {
                    content: Vec::new(),
                    attachments: Vec::new(),
                    options: Selection::default(),
                },
                done: Some(RequestCompletion::Root(done)),
            };
            let input = queue::Input {
                content: vec![skyhook_display::session::UserPart::Text {
                    text: "queued".into(),
                }],
                attachments: Vec::new(),
                options: Selection::default(),
            };
            state.agents.send(&root, prompt);
            state.agents.queue(&root, vec![input]);
            runtime.stop_turns(state, &root)
        };
        assert_eq!(session.runtime.store.live(interrupt).await, 1);
        let interrupted = |result| matches!(result, Ok(Err(HarnessError::Interrupted)));
        assert!(interrupted(
            bounded(prompted).await.map(|answer| answer.map(drop))
        ));
        assert_eq!(turn(&session, &session.root), Turn::Idle);
        let root = session.root.clone();
        let held = |state: &CoreState| state.agents.held(&root);
        assert_eq!(session.runtime.store.read(held).unwrap(), ["queued"]);

        let first = spawn_prompt(&session, "first");
        provider.held(0).await;
        assert!(rendered(&provider.request(0).await).contains("queued"));
        let second = spawn_prompt(&session, "second");
        until_queued(&session, &session.root).await;
        assert_eq!(session.interrupt().await, 1);
        for stopped in [first, second] {
            let ended = bounded(stopped).await.unwrap();
            assert_matches!(ended, Err(HarnessError::Interrupted));
        }
        assert_eq!(turn(&session, &session.root), INTERRUPTED);
        assert_eq!(inbox(&session, &session.root), 0);
        assert!(!provider.requested_from(1), "the prompt behind it ran");
        session.shutdown().await.unwrap();
    }

    /// A root whose turn holds an embedder's agent call that is still preparing
    /// its child until the returned gate has a permit; the root's prompt.
    async fn preparing_delegate() -> (
        tempfile::TempDir,
        SessionHandle,
        Arc<tokio::sync::Semaphore>,
        tokio::task::JoinHandle<Result<String, HarnessError>>,
    ) {
        let root = tempfile::tempdir().unwrap();
        let delegate = tool_call(0, "delegate", "delegate", json!({}));
        let steps = [
            response(vec![delegate]),
            answer("redirected"),
            answer("delivered"),
        ];
        let provider = scripted_provider(&Requests::default(), steps);
        let mut tools = ToolRegistryBuilder::default();
        let options = crate::tool::catalog::ToolOptions::default()
            .job_role(skyhook_display::job::JobRole::Agent)
            .input();
        let prepared = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = prepared.clone();
        let preparing = move |_, _| {
            let gate = gate.clone();
            async move {
                gate.acquire().await.unwrap().forget();
                Ok(crate::tool::ToolOutput::default())
            }
        };
        let registered = tools.register::<skyhook_tools::arguments::Arguments>(
            "delegate",
            "Delegate.",
            options.result::<serde_json::Value>(),
            crate::tests::producing(preparing),
        );
        registered.unwrap();
        let sessions = root.path().join("sessions");
        let harness = Harness::new(HarnessConfig {
            tools: tools.build(),
            ..test_config(root.path(), &sessions, provider, false)
        });
        let session = ephemeral_session(&harness.await.unwrap()).await;
        let parent = spawn_prompt(&session, "delegate");
        let running = |job: &skyhook_display::job::JobEnvelope| {
            job.spec.tool == "delegate" && job.state == JobState::Running
        };
        job_found(&session, &session.root, running).await;
        (root, session, prepared, parent)
    }

    async fn delegated(session: &SessionHandle) -> Option<skyhook_display::job::JobEnvelope> {
        let jobs = session.runtime.jobs.list(&session.root).await.unwrap();
        jobs.into_iter().find(|job| job.spec.tool == "delegate")
    }

    /// A redirect ends a link an interrupt stopped before its child began, here
    /// an embedder's agent call still preparing it, interrupted in the commit
    /// that releases it: its caller reads it so. The call is stopped as a crash
    /// stops it, and `continue` asks for it again, as a reopen would. A continue
    /// before the redirect lets the stopped invocation begin, counting it, so the
    /// next interrupt stops it again.
    #[tokio::test]
    async fn a_redirect_ends_a_link_stopped_before_its_child_began() {
        let (_root, session, prepared, parent) = preparing_delegate().await;
        // The held root and the call yet to begin.
        assert_eq!(session.interrupt().await, 2);
        let continued = bounded(session.continue_turn_with(Selection::default())).await;
        assert_eq!(continued.unwrap().children_resumed, 1);
        assert_eq!(session.interrupt().await, 2);
        // Queued, the redirect joins the root's turn, which runs on.
        let redirect = QueuedPrompt {
            text: "redirect".into(),
            ..Default::default()
        };
        bounded(enqueue_prompts(&session, vec![redirect]))
            .await
            .unwrap();
        assert_eq!(bounded(parent).await.unwrap().unwrap(), "redirected");
        let job = delegated(&session).await.unwrap();
        assert_eq!(job.state, JobState::Interrupted);
        // The root between turns has nothing to continue: the children alone
        // resume, without the selection.
        let test = session.selection(Some(&model_ref("test")), None).unwrap();
        let continued = bounded(session.continue_turn_with(test)).await.unwrap();
        assert!(continued.children_resumed == 1 && continued.answer.is_none());
        assert!(!continued.applied);
        // Only the call asked for again still waits for the permit.
        prepared.add_permits(1);
        assert_eq!(terminal(&session, job.id).await.state, JobState::Completed);
        session.shutdown().await.unwrap();
    }

    /// A background child that `continue` restarts is stopped by an interrupt
    /// landing before it begins, as it would be once begun, and stays resumable.
    #[tokio::test]
    async fn interrupt_stops_a_restarted_background_child_yet_to_begin() {
        let steps = [
            Step::new(Vec::new()).midstream(),
            Step::new(answer("child done")),
        ];
        let provider = Script::new(steps, &Requests::default());
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        // No turn is scripted for the completion: the held window keeps it.
        let harness = Harness::new(HarnessConfig {
            coalescing: inbox::Coalescing::held().0,
            ..test_config(root.path(), &sessions, provider.clone(), false)
        });
        let harness = harness.await.unwrap();
        let session = ephemeral_session(&harness).await;
        let arguments = json!({"prompt": "child task", "bg": true});
        let executor = session.runtime.executor();
        let launched = executor.execute(session.root.clone(), "agent", arguments, None);
        let job = launched.await.unwrap().job;
        provider.held(0).await;
        assert_eq!(session.interrupt().await, 1);
        until(&session, job, |job| job.state == JobState::Interrupted).await;
        let restarted: fn(&SessionEvent) -> bool =
            |event| matches!(event, SessionEvent::JobStateChanged { .. });
        // Queued behind the restart, ahead of the child taking its input.
        let interrupted = interrupt_on(&session, &session.root, restarted).await;
        let continued = tokio::spawn({
            let session = session.clone();
            async move { session.continue_turn().await }
        });
        assert_eq!(bounded(interrupted).await, 1);
        bounded(continued).await.unwrap().unwrap();
        until(&session, job, |job| job.state == JobState::Interrupted).await;
        assert!(!provider.requested_from(1), "the child requested");
        bounded(session.continue_turn()).await.unwrap();
        assert_eq!(terminal(&session, job).await.state, JobState::Completed);
        session.shutdown().await.unwrap();
    }

    /// So is a restarted grandchild whose owner has parked, so that no loop of
    /// either runs when the interrupt lands.
    #[tokio::test]
    async fn interrupt_stops_a_restarted_grandchild_under_a_parked_owner() {
        let answers = [
            "grandchild done",
            "child done",
            "root done",
            "grandchild again",
        ];
        let delegations = [delegation("child", 1), delegation("grandchild", 0)];
        let steps = (delegations.map(|call| Step::new(response(vec![call]))))
            .into_iter()
            .chain(answers.map(|text| Step::new(answer(text))));
        let provider = Script::new(steps, &Requests::default());
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, provider.clone()).await;
        let session = ephemeral_session(&harness).await;
        assert_eq!(session.prompt("delegate").await.unwrap(), "root done");
        let child = session.root.child(1);
        // A child parks only once nothing below it runs.
        until_parked(&session, &child).await;
        let owned = session.runtime.jobs.list(&child).await.unwrap();
        let job = owned
            .iter()
            .find(|job| job.spec.tool == "agent")
            .unwrap()
            .id;
        let restarted: fn(&SessionEvent) -> bool =
            |event| matches!(event, SessionEvent::JobStateChanged { .. });
        let interrupted = interrupt_on(&session, &child, restarted).await;
        session.runtime.jobs.send(job, json!("more")).await.unwrap();
        assert_eq!(bounded(interrupted).await, 1);
        until(&session, job, |job| job.state == JobState::Interrupted).await;
        assert!(!provider.requested_from(5), "the grandchild requested");
        session.shutdown().await.unwrap();
    }

    /// A launch an interrupt stopped before it began can begin, parked
    /// interrupted, after that interrupt's settling registered and while another
    /// child's interruption is still publishing: settling waits for the
    /// launch's interruption too.
    #[tokio::test]
    async fn settling_an_interrupt_waits_for_a_preempted_launch_that_begins_later() {
        use crate::agent::wait::tests::{answer, call, start, tracking};
        use crate::job::tests::hold_finish;
        use futures_util::FutureExt;
        let child = |prompt, bg| json!({"prompt": prompt, "model": "wait-test/child", "bg": bg});
        let tracking = tracking(vec![
            ("root", call("first", "agent", child("first", true))),
            ("child", answer()),
            ("root", call("second", "agent", child("second", false))),
        ]);
        let (_root, session) = start(&tracking).await;
        let parent = spawn_prompt(&session, "delegate");
        tracking.pass(0).await;
        tracking.request(1).await;
        let (first, second) = (session.root.child(1), session.root.child(2));
        let store = &session.runtime.store;
        let hold = |child: &AgentId, held| {
            let child = child.clone();
            store.live(move |state| hold_finish(state, &child, held))
        };
        // The first child's interruption publishes only once let go, and so does
        // the second's once it begins parked: that wait registers ahead of it.
        hold(&first, true).await;
        let parked = {
            let (parked, held) = (second.clone(), second.clone());
            let decide = move |state: &CoreState| {
                (state.agents.get(&parked)?.turn == INTERRUPTED).then_some(())
            };
            let take = move |state: &mut CoreState, ()| hold_finish(state, &held, true);
            let (wait, store) = (
                Wait::taking([Key::Agent(second.clone())], decide, take),
                store.clone(),
            );
            let mut parked = Box::pin(async move { store.until(wait).await });
            assert!(parked.as_mut().now_or_never().is_none());
            tokio::spawn(parked)
        };
        // Interrupt, and register its settling, right behind the second call's
        // creation and ahead of its launch.
        let created = |event: &SessionEvent| matches!(event, SessionEvent::JobCreated { spec, .. } if spec.arguments["prompt"] == "second");
        let (interrupting, runtime) = (session.clone(), session.runtime.clone());
        let interrupted = on_commit(store, &session.root, created, move || {
            let mut interrupted = Box::pin(async move { interrupting.interrupt().await });
            assert!(interrupted.as_mut().now_or_never().is_none());
            let mut settled = Box::pin(async move { runtime.settle_interrupts().await });
            assert!(settled.as_mut().now_or_never().is_none());
            async move { (interrupted.await, settled) }
        })
        .await;
        tracking.release(2);
        let (_, mut settled) = bounded(interrupted).await;
        bounded(parked).await.unwrap().unwrap();
        let delegated = session.runtime.jobs.list(&session.root).await.unwrap()[0].id;
        hold(&first, false).await;
        until(&session, delegated, |job| job.state.is_terminal()).await;
        let early = settled.as_mut().now_or_never().is_some();
        hold(&second, false).await;
        assert!(!early, "settled before the preempted launch published");
        bounded(settled).await;
        session.shutdown().await.unwrap();
        let _ = bounded(parent).await;
    }

    /// A failed journal stops the session as a crash does. The call that met the
    /// failure, the call it cut short and every later call report it; no agent
    /// loop runs, every job is stopped, nothing more is journaled, and observers
    /// read the session stopped. Shutdown and closing report it and free the
    /// session, and reopening settles it as after a crash: the held child is
    /// released, interrupted and resumable.
    #[tokio::test]
    async fn a_journal_failure_stops_the_session_as_a_crash_does() {
        let recovered = (0..8).map(|_| Step::new(answer("recovered")));
        let (_root, harness, _provider, session, parent) = held_chain(true, recovered).await;
        let (id, store, jobs) = (session.id(), &session.runtime.store, &session.runtime.jobs);
        let launch = json!({"command": "sleep 30", "bg": true});
        let executor = session.runtime.executor();
        let exec = executor.execute(session.root.clone(), "exec", launch, None);
        let exec = exec.await.unwrap().job;
        until(&session, exec, |job| job.state == JobState::Running).await;
        let cancellation = jobs.cancellation_token(exec).await.unwrap();
        // Nothing commits once the next commit fails.
        let _refused = crate::session::tests::refuse(store, "BEFORE INSERT ON entry");
        let records = store.records();
        let failed = |result: Result<String, HarnessError>| {
            matches!(
                result,
                Err(HarnessError::Session(SessionError::JournalFailed(_)))
            )
        };
        // The redirect's release meets the failure.
        let queued = QueuedPrompt {
            text: "new direction".into(),
            ..QueuedPrompt::default()
        };
        let queued = bounded(enqueue_prompts(&session, vec![queued])).await;
        assert!(failed(queued.map(|_| String::new())));
        assert!(failed(bounded(session.prompt("new direction")).await));
        assert!(failed(bounded(parent).await.unwrap()));
        assert!(failed(session.continue_turn().await));
        assert!(session.runtime.agents(|agents| agents.is_empty()));
        assert!(cancellation.is_cancelled());
        assert_eq!(store.records(), records);
        let viewed = session.store().observe().snapshot;
        assert!(viewed.phase.failure().is_some());
        let interrupted =
            skyhook_display::session::AgentActivity::Stopped(TurnFailure::Interrupted);
        assert_eq!(viewed.activity[&session.root].state, interrupted);
        assert_eq!(viewed.jobs[&exec].state, JobState::Interrupted);
        // Remote startups stop with the rest of the session's work.
        let build = crate::target::tests::definition("build", "/build", None);
        let name = build.name.clone();
        let targets = crate::target::TargetRegistry::from_definitions([build]).unwrap();
        let subject = crate::tool::authorization::AuthorizationSubject {
            agent: session.root.clone(),
            job: exec,
            parent: None,
            capabilities: Default::default(),
            cancellation: Default::default(),
        };
        let route = targets.route(&name).unwrap().into();
        let remote = (session.runtime.router).prepare(route, Vec::new(), &subject);
        let stopped = remote.await.err().map(|stopped| stopped.fault);
        assert_matches!(stopped, Some(crate::remote::RemoteFault::Cancelled));
        assert!(failed(
            bounded(session.shutdown()).await.map(|()| String::new())
        ));
        assert!(failed(session.close().await.map(|()| String::new())));
        let resumed = harness.resume_session(id).await.unwrap();
        resumed.running().await.unwrap();
        let records = resumed.runtime.store.records();
        let released = events!(&records, SessionEvent::JobReleased { job } => *job);
        let held = resumed.runtime.jobs.list(&resumed.root).await.unwrap();
        let held = held
            .into_iter()
            .find(|job| job.spec.tool == "agent")
            .unwrap();
        assert!(released.contains(&held.id));
        assert_eq!(held.state, JobState::Interrupted);
        // Its call is answered as the released job, not as a failure.
        let answered = records.iter().find_map(|record| match &record.event {
            SessionEvent::MessageCommitted {
                message: skyhook_display::session::Message::Tool(result),
            } if record.agent == resumed.root && result.name == "agent" => Some(result),
            _ => None,
        });
        let answered = answered.unwrap();
        let notice = skyhook_display::job::Notice::ChildReleased.as_str();
        let view =
            json!({"id": held.id, "state": "interrupted", "presentation": {"notice": notice}});
        assert_eq!(answered.result, view);
        assert!(!answered.is_error);
        bounded(resumed.continue_turn()).await.unwrap();
        assert_eq!(terminal(&resumed, held.id).await.state, JobState::Completed);
        shutdown_session(resumed).await;
    }

    fn row(text: &str) -> crate::agent::QueuedPrompt {
        crate::agent::QueuedPrompt {
            text: text.into(),
            ..Default::default()
        }
    }

    fn released(session: &SessionHandle) -> Vec<JobId> {
        let records = session.runtime.store.records();
        events!(&records, SessionEvent::JobReleased { job } => *job)
    }

    /// What every viewer reads the root to hold, once a stop holds it.
    fn shown_held(session: &SessionHandle) -> Option<Vec<String>> {
        let snapshot = session.store().observe().snapshot;
        let root = snapshot
            .activity
            .get(&session.root)
            .filter(|root| root.held)?;
        Some(root.queued.iter().map(|row| row.text.clone()).collect())
    }

    /// An interrupt that holds only a background agent's link stops the session,
    /// though the root was idle: a row from a viewer that had not seen it waits,
    /// shown held to every viewer, and the link stays, until a new prompt takes the
    /// row and itself and breaks the link.
    #[tokio::test]
    async fn a_late_row_waits_with_a_link_an_idle_roots_interrupt_held() {
        let steps = [
            Step::new(response(vec![delegation("grandchild", 0)])),
            Step::new(Vec::new()).midstream(),
            Step::new(answer("root on both")),
        ];
        let provider = Script::new(steps, &Requests::default());
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, provider.clone()).await;
        let session = ephemeral_session(&harness).await;
        let arguments = json!({"prompt": "child task", "bg": true, "depth": 1});
        let executor = session.runtime.executor();
        let launched = executor.execute(session.root.clone(), "agent", arguments, None);
        launched.await.unwrap();
        provider.held(1).await;
        let child = session.root.child(1);
        activity_is(&session, &child, |state| {
            matches!(
                state,
                skyhook_display::session::AgentActivity::WaitingChildren
            )
        })
        .await;
        assert!(session.interrupt().await >= 1);
        assert_eq!(turn(&session, &session.root), Turn::Idle);
        bounded(
            session.enqueue_prompts(vec![row("late-row")], skyhook_display::agent::Seen::At(0)),
        )
        .await
        .unwrap();
        assert_eq!(turn(&session, &child), Turn::Held);
        assert!(released(&session).is_empty());
        assert_eq!(shown_held(&session).unwrap(), ["late-row"]);
        bounded(enqueue_prompts(&session, vec![row("new-prompt")]))
            .await
            .unwrap();
        let request = rendered(&provider.request(2).await);
        let (late, new) = (request.find("late-row"), request.find("new-prompt"));
        assert!(late.is_some() && late < new, "{request}");
        assert_eq!(released(&session).len(), 1);
        session.shutdown().await.unwrap();
    }

    /// Cancelling one of two children a held root waits on leaves it held on the
    /// other: a row from a viewer that had not seen the interrupt waits, and the
    /// other link stays.
    #[tokio::test]
    async fn cancelling_one_of_two_held_children_keeps_the_root_held_on_the_other() {
        let calls = vec![
            tool_call(0, "a", "agent", json!({"prompt": "a task", "depth": 0})),
            tool_call(1, "b", "agent", json!({"prompt": "b task", "depth": 0})),
        ];
        let steps = [
            Step::new(response(calls)),
            Step::new(Vec::new()).midstream(),
            Step::new(Vec::new()).midstream(),
        ];
        let provider = Script::new(steps, &Requests::default());
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, provider.clone()).await;
        let session = ephemeral_session(&harness).await;
        let _parent = spawn_prompt(&session, "delegate twice");
        provider.held(1).await;
        provider.held(2).await;
        root_waiting(&session).await;
        assert!(session.interrupt().await >= 1);
        let jobs = session.runtime.jobs.list(&session.root).await.unwrap();
        let agents: Vec<_> = jobs.iter().filter(|job| job.spec.tool == "agent").collect();
        session.runtime.jobs.cancel(agents[0].id).await.unwrap();
        assert_eq!(turn(&session, &session.root), Turn::Held);
        bounded(
            session.enqueue_prompts(vec![row("late-row")], skyhook_display::agent::Seen::At(0)),
        )
        .await
        .unwrap();
        assert!(released(&session).is_empty());
        assert_eq!(shown_held(&session).unwrap(), ["late-row"]);
        session.shutdown().await.unwrap();
    }

    /// Once the last link that held the queue ends through another agent, as a
    /// person cancels the background holder's child and the holder runs on, the
    /// idle root takes the row the hold held.
    #[tokio::test]
    async fn a_late_row_runs_once_the_hold_that_held_it_ends() {
        let steps = [
            Step::new(response(vec![delegation("grandchild", 0)])),
            Step::new(Vec::new()).midstream(),
            Step::new(Vec::new()).midstream(),
            Step::new(Vec::new()).midstream(),
        ];
        let provider = Script::new(steps, &Requests::default());
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, provider.clone()).await;
        let session = ephemeral_session(&harness).await;
        let arguments = json!({"prompt": "child task", "bg": true, "depth": 1});
        let executor = session.runtime.executor();
        let launched = executor.execute(session.root.clone(), "agent", arguments, None);
        launched.await.unwrap();
        provider.held(1).await;
        let child = session.root.child(1);
        activity_is(&session, &child, |state| {
            matches!(
                state,
                skyhook_display::session::AgentActivity::WaitingChildren
            )
        })
        .await;
        assert!(session.interrupt().await >= 1);
        let late =
            session.enqueue_prompts(vec![row("late-row")], skyhook_display::agent::Seen::At(0));
        bounded(late).await.unwrap();
        assert_eq!(shown_held(&session).unwrap(), ["late-row"]);
        let jobs = session.runtime.jobs.list(&child).await.unwrap();
        let grandchild = jobs.iter().find(|job| job.spec.tool == "agent").unwrap().id;
        session.runtime.jobs.cancel(grandchild).await.unwrap();
        // The holder's run-on request and the root's, in either order.
        let requests = [provider.request(2).await, provider.request(3).await];
        assert!(
            requests
                .iter()
                .any(|request| rendered(request).contains("late-row"))
        );
        session.shutdown().await.unwrap();
    }

    /// Cancelling every child a held root waits on, one right after the other, runs
    /// the root on once, with their results.
    #[tokio::test]
    async fn cancelling_every_held_child_runs_the_root_on() {
        for children in [2, 3] {
            let call = |index: u32| {
                let id = format!("child-{index}");
                let arguments = json!({"prompt": format!("{id} task"), "depth": 0});
                tool_call(index, &id, "agent", arguments)
            };
            let calls = (0..children).map(call).collect();
            let held = (0..children).map(|_| Step::new(Vec::new()).midstream());
            let steps = std::iter::once(Step::new(response(calls)))
                .chain(held)
                .chain([Step::new(answer("ran on"))]);
            let provider = Script::new(steps, &Requests::default());
            let root = tempfile::tempdir().unwrap();
            let sessions = root.path().join("sessions");
            let harness = test_harness(root.path(), &sessions, provider.clone()).await;
            let session = ephemeral_session(&harness).await;
            let parent = spawn_prompt(&session, "delegate");
            for request in 1..=children {
                provider.held(request as usize).await;
            }
            root_waiting(&session).await;
            assert!(session.interrupt().await >= 1);
            let jobs = session.runtime.jobs.list(&session.root).await.unwrap();
            for job in jobs.iter().filter(|job| job.spec.tool == "agent") {
                session.runtime.jobs.cancel(job.id).await.unwrap();
            }
            assert_eq!(bounded(parent).await.unwrap().unwrap(), "ran on");
            session.shutdown().await.unwrap();
        }
    }
}
