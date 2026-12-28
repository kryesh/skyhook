//! Interrupting agents: stopping their turns, settling what an interrupt left, and
//! breaking held links when a new prompt redirects the root.

use super::{
    AgentCommand, Flow, HarnessError, SessionRuntime, Submitted, Turn, Was, driver, refused_input,
};
use crate::job::CancelScope;
use crate::session::{Command, CoreState, Key, Plan, Wait};
use skyhook_base::job::JobId;
use skyhook_display::agent::RowId;
use skyhook_display::identity::AgentId;
use skyhook_display::session::SessionEvent;
use std::sync::Arc;

impl Submitted {
    fn accept(self, state: &mut CoreState, root: &AgentId, redirect: bool) -> Vec<RowId> {
        match self {
            Self::Prompt { input, done } => {
                let command = AgentCommand::Input {
                    input,
                    done: Some(done),
                };
                state.agents.submit(root, command, redirect);
                Vec::new()
            }
            Self::Queued {
                inputs, accepted, ..
            } => {
                let rows = state.agents.queue_batch(root, inputs, redirect);
                if let Some(accepted) = accepted {
                    state.defer(accepted);
                }
                rows
            }
            Self::Released => Vec::new(),
        }
    }
}

/// Stop `agent`'s busy or held turn, giving back what it took.
fn stop_turn(state: &mut CoreState, agent: &AgentId) {
    let facts = state.agents.get_mut(agent).expect("listed agents run");
    facts.stop();
    state.agents.hand_back(agent, &state.jobs);
    state.agents.hold(agent, None);
}

/// Settle `agent`, whose script has ended, wherever a session settles its held
/// work: nothing waits on it, so it is never held. A turn it runs stops, ending
/// it interrupted, and the children it waited on are cancelled. Whether it had a
/// turn to stop.
pub(super) fn settle_orphan(
    jobs: &crate::job::JobManager,
    state: &mut CoreState,
    agent: &AgentId,
) -> bool {
    let children = state.jobs.live_work(agent).children;
    let turn = state.agents.get(agent).map(|facts| &facts.turn);
    let running = matches!(turn, Some(Turn::Busy | Turn::Held));
    if running {
        stop_turn(state, agent);
    }
    jobs.cancel_trees(state, children, CancelScope::Outcome);
    running
}

impl SessionRuntime {
    /// Interrupt current turns without cancelling their owner jobs, in one step, and
    /// pause the session if that stopped anything. Each agent's part depends only on its own turn and work. A busy turn
    /// holding foreground child invocations is held on them, and any other is stopped.
    /// A child invocation yet to begin is stopped before it does, whether or not its
    /// owner's loop runs: the work that begins it runs as an interrupted turn. An agent
    /// between turns gives up untaken commands and holds queued input, as
    /// a stopped turn does, and leaves its deliveries pending. An agent with no turn
    /// to stop gives up the foreground work its host started for it, such as a script,
    /// as a stopped turn gives up its own. Each of those counts once.
    ///
    /// Child agents are spared and restarted by `continue`; a holder keeps
    /// waiting for them, shown interrupted, unless redirected or its wait ends.
    /// Foreground non-agent jobs have no resume point and are cancelled: the tool
    /// drain never observes the agent token, and job tokens descend from parent
    /// jobs, so the turn cannot unwind otherwise. Cancelling a script cancels what
    /// it launched.
    pub(super) fn stop_turns(&self, state: &mut CoreState, root: &AgentId) -> usize {
        let mut blocking = Vec::new();
        let mut count = state.jobs.preempt_unbegun();
        let mut held = false;
        for agent in state.agents.within(root) {
            let work = state.jobs.live_work(&agent);
            // No turn of its own left such work running: its host started it.
            let hosted = state.jobs.uncancelled(&work.blocking);
            let takes = driver::takes_deliveries(state, &agent);
            let holding = state.agents.holding(&agent);
            if state.jobs.orphan(&agent) && settle_orphan(&self.jobs, state, &agent) {
                count += 1;
                blocking.extend(work.blocking);
                continue;
            }
            let facts = state.agents.get_mut(&agent).expect("listed agents run");
            // A second interrupt can stop a redirect waiting on an edit even
            // when the turn and its links are still held by the first one.
            let redirect = facts.stopped && facts.queue.iter().any(|row| row.redirect);
            let stopped = match facts.turn {
                Turn::Busy if !work.children.is_empty() => {
                    drop(facts.set_turn(Turn::Held));
                    held = true;
                    true
                }
                Turn::Busy => {
                    stop_turn(state, &agent);
                    true
                }
                Turn::Held | Turn::Cancelled(Was::Held) => {
                    if redirect {
                        state.agents.hand_back(&agent, &state.jobs);
                    }
                    hosted
                }
                Turn::Idle | Turn::Stopping | Turn::Parked(_) | Turn::Cancelled(Was::Idle) => {
                    let waits = takes && facts.turn == Turn::Idle;
                    // An edit can be the only reason an idle root has not
                    // taken its queue yet. Ending it must not undo this stop.
                    let queued = !holding && !facts.queue.is_empty();
                    // What begins an invocation yet to begin stays: its owner counted it.
                    let rejected = state.agents.hand_back(&agent, &state.jobs);
                    if queued {
                        state.agents.hold(&agent, None);
                    }
                    rejected || waits || queued || hosted
                }
            };
            if redirect {
                state.agents.hold(&agent, None);
            }
            count += usize::from(stopped || redirect);
            // Blocking work is cancelled either way: a turn's commits an error result
            // that `continue` resumes from.
            blocking.extend(work.blocking);
        }
        // The root queue stays stopped even if cancellation later settles
        // the last held link, including one held by a background agent.
        if held {
            state.agents.hand_back(root, &state.jobs);
            state.agents.hold(root, None);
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
    /// among them: it may still be waiting for a retained child. A
    /// launch the interrupt stopped before it began can still begin, parked
    /// interrupted, after this registers. Wait for its job once it has begun,
    /// or once a redirect has claimed its finish instead.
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
                let mut interrupted = Vec::new();
                for agent in &agents {
                    match state.agents.get(agent).map(|facts| &facts.turn) {
                        Some(Turn::Stopping) => return None,
                        Some(turn) if turn.interrupted() => interrupted.push(agent.clone()),
                        _ => {}
                    }
                }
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
    /// which it is admitted with before releasing links. Behind an edit it
    /// queues without releasing anything until its batch is available. Direct
    /// prompts follow the same ordering and admission as viewer submissions.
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
                return Err(refused_input(state));
            };
            if facts.stopped && !matches!(submitted, Submitted::Released) {
                let redirect = match &submitted {
                    Submitted::Queued { seen, .. } => state.agents.saw_stop(*seen),
                    _ => true,
                };
                if !redirect || facts.available().len() < facts.queue.len() {
                    return Ok(Plan::new(Vec::new(), move |state, _| {
                        submitted.accept(state, &root, redirect)
                    }));
                }
            }
            let (more, pending) = match &submitted {
                Submitted::Queued { inputs, .. } => (inputs.as_slice(), None),
                Submitted::Prompt { input, .. } => (std::slice::from_ref(input), None),
                Submitted::Released => {
                    // Recheck at commit: the redirect may have been withdrawn, edited
                    // again, or overtaken by another prompt or continuation.
                    let Some(row) = facts.redirect() else {
                        return Ok(Plan::new(Vec::new(), |_, _| Vec::new()));
                    };
                    let prompt = matches!(row.state, super::queue::State::Prompt);
                    (&[][..], prompt.then_some(row.id))
                }
            };
            let joins = !matches!(submitted, Submitted::Prompt { .. }) && pending.is_none();
            let (orphans, held): (Vec<_>, Vec<_>) = (state.agents.turned(&Turn::Held).into_iter())
                .partition(|agent| state.jobs.orphan(agent));
            let links = state.jobs.releases(&root, &held);
            if (!links.is_empty() || facts.stopped)
                && let Err(error) = runtime.admits_held(state, &root, None, more)
            {
                if !matches!(submitted, Submitted::Released) {
                    return Err(error);
                }
                let mut events = Vec::new();
                if pending.is_none() {
                    // The sender already has the rows. Report the refusal to
                    // all viewers without ending the turn held on its links.
                    let message = format!("Queued input remains stopped: {error}");
                    events.push((root.clone(), SessionEvent::Status { message }));
                }
                return Ok(Plan::new(events, move |state, _| {
                    let facts = state.agents.get_mut(&root).expect("root admitted input");
                    facts.clear_redirect();
                    if let Some(id) = pending {
                        facts.refuse_prompt(id, error);
                        runtime.edit_released(state, root);
                    }
                    Vec::new()
                }));
            }
            let ends =
                !joins && facts.turn == Turn::Busy && links.iter().any(|(_, owner)| owner == &root);
            let released = crate::job::release_records(&links);
            Ok(Plan::new(released, move |state, _| {
                state.agents.set_flow(Flow::Open);
                for orphan in &orphans {
                    settle_orphan(&jobs, state, orphan);
                }
                let rows = submitted.accept(state, &root, false);
                if pending.is_some() {
                    let facts = state.agents.get_mut(&root).expect("root admitted input");
                    let index = facts.reserve().len();
                    facts.queue[index].redirect = false;
                }
                for agent in held.into_iter().chain(ends.then(|| root.clone())) {
                    let facts = state.agents.get_mut(&agent).expect("agents stay");
                    if agent == root && joins {
                        facts.reserve();
                        facts.set_turn(Turn::Busy);
                        continue;
                    }
                    // Cancelled before its wait returns: the released wait must not
                    // reach its request boundary as a running turn.
                    facts.stop();
                }
                // Each link the interrupt stopped ends interrupted now, so its
                // released wait returns that, and `continue` resumes it.
                jobs.conclude(state, crate::job::Concluding::Released(&links));
                if joins {
                    state
                        .agents
                        .get_mut(&root)
                        .expect("the root runs")
                        .release_queue();
                }
                rows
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
    use crate::agent::queue::tests::{
        count, enqueue_batch, enqueue_seen, queued, texts, unsupported, until_held,
    };
    use crate::agent::tests::*;
    use skyhook_display::agent::{RowId, Seen};
    use skyhook_display::job::{JobEnd, JobState};
    use std::assert_matches;

    /// Root → child → grandchild, interrupted while the grandchild streams beside
    /// the child's blocking `exec`: the exec is cancelled, the grandchild retained,
    /// and the child's and root's turns stay held on it. `after` scripts the
    /// requests that follow the interrupted three.
    async fn held_chain(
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
        let session = open_session(&harness).await;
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
        let (_root, provider, session) = stepped_session([Step::new(Vec::new()).midstream()]).await;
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

    /// A background script still running when an interrupt stops the child it
    /// waits on has that child restarted by a continue, and returns its result.
    #[tokio::test]
    async fn continue_restarts_a_running_scripts_child_for_the_script() {
        let source = "return (await tool.agent({prompt: 'child', model: 'p/child'})).result.reply;";
        let call = tool_call(0, "script", "script", json!({"source": source, "bg": true}));
        let mut steps = vec![
            Step::new(response(vec![call])).model("root"),
            Step::new(Vec::new()).midstream().model("child"),
        ];
        steps.extend((0..4).map(|_| Step::new(answer("root done")).model("root")));
        steps.push(Step::new(answer("child resumed")).model("child"));
        let provider = Script::new(steps, &Requests::default());
        let root = tempfile::tempdir().unwrap();
        let harness = Harness::new(delegating(root.path(), "p", provider.clone(), false));
        let session = open_session(&harness.await.unwrap()).await;
        let prompted = spawn_prompt(&session, "delegate");
        provider.held(1).await;
        session.interrupt().await;
        drop(bounded(prompted).await);
        let continued = bounded(continue_turn_with(&session, Selection::default())).await;
        assert_eq!(continued.unwrap().children_resumed, 1);
        let returned = terminal(&session, JobId::new(1).unwrap())
            .await
            .output
            .unwrap();
        assert_eq!(returned["value"], "child resumed");
        shutdown_session(session).await;
    }

    /// Nothing waits on an agent whose script has ended, so it is never held on
    /// its children, wherever a session settles its held work: an interrupt stops
    /// its turn, ending it interrupted, and cancels the child it waited on; a
    /// continue or a redirect does so to one held while its script ran; a close
    /// does so too, releasing neither, whether or not an interrupt came first, and
    /// a reopen, after a close or a crash, reads the same.
    /// Its call reads the child cancelled, but after a crash, which leaves the call
    /// to the reopen. A continue restarts neither.
    #[tokio::test]
    async fn an_agent_whose_script_has_ended_is_never_held() {
        #[derive(PartialEq)]
        enum Settled {
            Interrupted,
            Continued,
            Redirected,
            Closed,
            ClosedInterrupted,
            Crashed,
        }
        let cases = [
            Settled::Interrupted,
            Settled::Continued,
            Settled::Redirected,
            Settled::Closed,
            Settled::ClosedInterrupted,
            Settled::Crashed,
        ];
        for settled in cases {
            let launch =
                "tool.agent({prompt: 'kid', model: 'p/child', depth: 1}).then(() => {}, () => {});";
            // Held while its script still ran, the script then ending: a script that
            // outlives the interrupt runs in the background, until it is sent input.
            // Any other runs in the foreground, which takes no input, until a call it
            // awaits returns, which the test lets through once the agent has begun.
            let held_first = matches!(settled, Settled::Continued | Settled::Redirected);
            let source = match held_first {
                true => format!("{launch} await receive(); return 'early';"),
                false => format!(
                    "{launch} await tool.agent({{prompt: 'gate', model: 'p/root'}}); return 'early';"
                ),
            };
            let script = json!({"source": source, "bg": held_first});
            let call = tool_call(0, "script", "script", script);
            let grandchild = json!({"prompt": "grandchild", "model": "p/child"});
            let delegate = response(vec![tool_call(0, "grandchild", "agent", grandchild)]);
            let mut steps = vec![Step::new(response(vec![call])).model("root")];
            // The root waits on its foreground script, so the gate takes the next
            // root step.
            let gate = (!held_first).then(|| {
                steps.push(Step::new(answer("gate")).model("root").gated());
                steps.len() - 1
            });
            let kid = steps.len();
            steps.push(Step::new(delegate).model("child").gated());
            steps.push(Step::new(Vec::new()).midstream().model("child"));
            steps.extend((0..6).map(|_| Step::new(answer("root done")).model("root")));
            let unprompted = steps.len();
            steps.extend((0..2).map(|_| Step::new(answer("unprompted")).model("child")));
            let provider = Script::new(steps, &Requests::default());
            let root = tempfile::tempdir().unwrap();
            let harness = Harness::new(delegating(root.path(), "p", provider.clone(), false));
            let harness = harness.await.unwrap();
            let session = open_session(&harness).await;
            let prompted = spawn_prompt(&session, "delegate");
            let script = JobId::new(1).unwrap();
            let end_script = async |session: &SessionHandle| {
                match gate {
                    Some(gate) => provider.release(gate),
                    None => {
                        let jobs = &session.runtime.jobs;
                        jobs.send(script, json!("end")).await.unwrap();
                    }
                }
                until(session, script, |job| job.state.is_terminal()).await;
            };
            provider.request(kid).await;
            let kid_job =
                |job: &skyhook_display::job::JobEnvelope| job.spec.arguments["prompt"] == "kid";
            let orphan = job_found(&session, &session.root, kid_job).await;
            if !held_first {
                end_script(&session).await;
            }
            provider.release(kid);
            provider.held(kid + 1).await;
            let kid_agent = session.runtime.jobs.child_agent(orphan).await.unwrap();
            let held = job_found(&session, &kid_agent, |job| job.spec.tool == "agent").await;
            drop(bounded(prompted).await);
            let settled_states = async |session: &SessionHandle| {
                until(session, orphan, |job| job.state == JobState::Interrupted).await;
                until(session, held, |job| job.state == JobState::Cancelled).await;
            };
            // What a close journals releases neither.
            let unreleased = |session: &SessionHandle| {
                let records = session.runtime.store.records();
                !records.iter().any(|record| {
                    matches!(record.event, SessionEvent::JobReleased { job } if job == orphan || job == held)
                })
            };
            let session = match settled {
                Settled::Interrupted => {
                    session.interrupt().await;
                    settled_states(&session).await;
                    session
                }
                Settled::Continued | Settled::Redirected => {
                    session.interrupt().await;
                    until(&session, held, |job| job.state == JobState::Interrupted).await;
                    end_script(&session).await;
                    if settled == Settled::Redirected {
                        bounded(session.prompt("redirect")).await.unwrap();
                        settled_states(&session).await;
                    }
                    session
                }
                Settled::Closed | Settled::ClosedInterrupted => {
                    if settled == Settled::ClosedInterrupted {
                        session.interrupt().await;
                        settled_states(&session).await;
                    }
                    let id = session.id();
                    bounded(session.shutdown()).await.unwrap();
                    assert!(unreleased(&session));
                    session.close().await.unwrap();
                    let session = harness.resume_session(id).await.unwrap();
                    settled_states(&session).await;
                    session
                }
                // Dropped unclosed, as a crash leaves it.
                Settled::Crashed => {
                    let id = session.id();
                    drop(session);
                    let session = bounded(harness.resume_session(id)).await.unwrap();
                    bounded(session.running()).await.unwrap();
                    settled_states(&session).await;
                    session
                }
            };
            let continued = bounded(continue_turn_with(&session, Selection::default())).await;
            assert_eq!(continued.unwrap().children_resumed, 0);
            settled_states(&session).await;
            assert!(!provider.requested_from(unprompted));
            // Its call reads the child cancelled, as it ended, unless a crash left
            // the call to the reopen to answer.
            let records = session.runtime.store.records();
            let called = records.iter().find_map(|record| match &record.event {
                SessionEvent::MessageCommitted {
                    message: Message::Tool(result),
                } if result.call_id == "grandchild" => Some(result.result["state"].clone()),
                _ => None,
            });
            let read = if settled == Settled::Crashed {
                "failed"
            } else {
                "cancelled"
            };
            assert_eq!(called, Some(json!(read)));
            shutdown_session(session).await;
        }
    }

    /// Continuing a held chain restarts the grandchild, and the whole tree answers
    /// through the preserved waits. Continue resumes every holder's wait, not only
    /// the root's: the child's resumed turn is busy again, so a second interrupt
    /// stops it.
    #[tokio::test]
    async fn continue_resumes_a_turn_held_on_a_retained_child_beside_cancelled_work() {
        let (_root, _harness, provider, session, parent) = held_chain([
            Step::new(answer("grandchild recovered")),
            Step::new(Vec::new()).midstream(),
            Step::new(answer("child done")),
            Step::new(answer("parent done")),
        ])
        .await;
        assert_eq!(bounded(continue_turn(&session)).await.unwrap(), "");
        let resumed = rendered(&provider.request(4).await);
        assert!(resumed.contains("grandchild recovered"), "{resumed}");
        let child = session.root.child(1);
        assert_eq!(turn(&session, &child), Turn::Busy);
        // The root holding the interrupted child shows interrupted again.
        assert_eq!(session.interrupt().await, 2);
        assert!(turn(&session, &child).interrupted());
        assert_eq!(bounded(continue_turn(&session)).await.unwrap(), "");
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
        let (_root, harness, _provider, session, parent) = held_chain(recovered).await;
        let id = session.id();
        bounded(session.shutdown()).await.unwrap();
        assert!(bounded(parent).await.unwrap().is_err());
        let closed = session.runtime.store.records();
        let refused = bounded(continue_turn(&session)).await;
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
        bounded(continue_turn(&resumed)).await.unwrap();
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
            held_chain([Step::new(answer("redirected"))]).await;
        assert_eq!(
            bounded(session.prompt("new direction")).await.unwrap(),
            "redirected"
        );
        assert!(bounded(parent).await.unwrap().is_err());
        // Releasing the links can publish both job outcomes before the child
        // finishes committing the grandchild's result and parks.
        bounded(session.runtime.settle_interrupts()).await;
        let child = session.root.child(1);
        for owner in [&session.root, &child] {
            let jobs = session.runtime.jobs.list(owner).await.unwrap();
            let agent = jobs.iter().find(|job| job.spec.tool == "agent").unwrap();
            assert_eq!(agent.state, JobState::Interrupted, "{owner}");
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

    async fn edit_held(
        session: &SessionHandle,
        editor: &QueueEditor,
        text: &str,
    ) -> (RowId, Queued) {
        let pending = enqueue_at(session, vec![row(text)], Seen::Held);
        let id = bounded(pending).await.unwrap()[0];
        let edited = bounded(session.edit_row(id, editor.clone())).await.unwrap();
        (id, edited)
    }

    #[tokio::test]
    async fn a_queued_redirect_waits_for_the_edit_before_releasing_held_links() {
        let (_root, _harness, provider, session, parent) =
            held_chain([Step::new(answer("redirected"))]).await;
        let editor = QueueEditor::default();
        let (id, _) = edit_held(&session, &editor, "test:original").await;
        enqueue_batch(&session, vec![row("test:redirect")]).await;
        assert_eq!(turn(&session, &session.root), Turn::Held);
        assert!(released(&session).is_empty());
        assert_eq!(
            shown_held(&session).unwrap(),
            ["test:original", "test:redirect"]
        );
        assert_eq!(count(&provider), 3);

        // A later edit still blocks an image this model cannot take. It
        // must neither veto the redirect nor join its request.
        let image = queued("test:later", vec![unsupported().await], None);
        let later = bounded(enqueue_prompts(&session, vec![image]))
            .await
            .unwrap()[0];
        bounded(session.edit_row(later, editor.clone()))
            .await
            .unwrap();
        bounded(session.finish_edit(id, editor, EditEnd::Save(row("test:edited"))))
            .await
            .unwrap();
        assert_eq!(bounded(parent).await.unwrap().unwrap(), "redirected");
        let request = provider.request(3).await;
        assert_eq!(texts(request.messages()), ["test:edited", "test:redirect"]);
        assert_eq!(released(&session).len(), 2);
        session.shutdown().await.unwrap();
    }

    /// A direct call waits behind an edit just as a viewer enqueue does.
    /// Its caller hears a refusal without the held wait being released.
    #[tokio::test]
    async fn direct_redirection_waits_for_the_edited_batch() {
        let (_root, provider, session, parent, _) =
            held_on_interrupted_child([Step::new(answer("redirected"))]).await;
        let editor = QueueEditor::default();
        let (id, mut edited) = edit_held(&session, &editor, "test:original").await;
        let direct = spawn_prompt(&session, "test:direct");
        until_held(&session, &["test:original", "test:direct"]).await;
        edited.attachments.push(unsupported().await);
        bounded(session.finish_edit(id, editor.clone(), EditEnd::Save(edited)))
            .await
            .unwrap();
        assert_matches!(
            bounded(direct).await.unwrap(),
            Err(HarnessError::ImagesUnsupported(_))
        );
        assert_eq!(shown_held(&session).unwrap(), ["test:original"]);
        assert_eq!(turn(&session, &session.root), Turn::Held);
        assert!(released(&session).is_empty());

        bounded(session.edit_row(id, editor.clone())).await.unwrap();
        let direct = spawn_prompt(&session, "test:direct");
        until_held(&session, &["test:original", "test:direct"]).await;
        enqueue_batch(&session, vec![row("test:later")]).await;
        bounded(session.finish_edit(id, editor, EditEnd::Save(row("test:fixed"))))
            .await
            .unwrap();
        assert_eq!(bounded(direct).await.unwrap().unwrap(), "redirected");
        assert!(bounded(parent).await.unwrap().is_err());
        assert_eq!(
            texts(provider.request(2).await.messages()),
            ["test:fixed", "test:direct", "test:later"]
        );
        session.shutdown().await.unwrap();
    }

    async fn until_image_refused(session: &SessionHandle) {
        let store = session.store();
        let refused = crate::session::tests::on_records(store, &session.root, |records| {
            records.iter().any(|record| matches!(&record.event,
                SessionEvent::Status { message } if message.contains("does not support image inputs")))
                .then_some(())
        });
        bounded(store.until(refused)).await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_queued_redirect_leaves_a_later_direct_prompt_waiting_for_its_edit() {
        let (_root, provider, session, parent, child) =
            held_on_interrupted_child([Step::new(answer("redirected"))]).await;
        let editor = QueueEditor::default();
        let (first, mut edited) = edit_held(&session, &editor, "test:first").await;
        enqueue_batch(&session, vec![row("test:redirect")]).await;
        let (later, _) = edit_held(&session, &editor, "test:later").await;
        let direct = spawn_prompt(&session, "test:direct");
        until_held(
            &session,
            &["test:first", "test:redirect", "test:later", "test:direct"],
        )
        .await;

        edited.attachments.push(unsupported().await);
        bounded(session.finish_edit(first, editor.clone(), EditEnd::Save(edited)))
            .await
            .unwrap();
        until_image_refused(&session).await;
        bounded(session.edit_row(first, editor.clone()))
            .await
            .unwrap();
        bounded(session.finish_edit(first, editor.clone(), EditEnd::Save(row("test:fixed"))))
            .await
            .unwrap();
        assert_eq!(turn(&session, &session.root), Turn::Held);
        assert!(released(&session).is_empty());

        bounded(session.finish_edit(later, editor, EditEnd::Cancel))
            .await
            .unwrap();
        assert_eq!(bounded(direct).await.unwrap().unwrap(), "redirected");
        assert_matches!(
            bounded(parent).await.unwrap(),
            Err(HarnessError::Interrupted)
        );
        assert_eq!(released(&session), [child]);
        assert_eq!(
            texts(provider.request(2).await.messages()),
            ["test:fixed", "test:redirect", "test:later", "test:direct"]
        );
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_refusal_or_interrupt_stops_a_redirect_waiting_on_an_edit() {
        let (_root, provider, session, parent, _) =
            held_on_interrupted_child([Step::new(answer("redirected"))]).await;
        let editor = QueueEditor::default();
        let (id, mut edited) = edit_held(&session, &editor, "test:original").await;
        enqueue_batch(&session, vec![row("test:second")]).await;
        edited.attachments.push(unsupported().await);
        bounded(session.finish_edit(id, editor.clone(), EditEnd::Save(edited)))
            .await
            .unwrap();
        until_image_refused(&session).await;
        assert_eq!(session.interrupt().await, 0);
        let saved = bounded(session.edit_row(id, editor.clone())).await.unwrap();
        assert_eq!(saved.attachments.len(), 1);
        enqueue_batch(&session, vec![row("test:third")]).await;
        assert_eq!(session.interrupt().await, 1);
        bounded(session.finish_edit(id, editor, EditEnd::Save(row("test:fixed"))))
            .await
            .unwrap();
        until_held(&session, &["test:fixed", "test:second", "test:third"]).await;
        assert_eq!(turn(&session, &session.root), Turn::Held);
        assert!(released(&session).is_empty());
        enqueue_batch(&session, vec![row("test:go")]).await;
        assert_eq!(bounded(parent).await.unwrap().unwrap(), "redirected");
        assert_eq!(
            texts(provider.request(2).await.messages()),
            ["test:fixed", "test:second", "test:third", "test:go"]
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
        let (_root, provider, session) = stepped_session(steps).await;
        let parent = spawn_prompt(&session, "delegate");
        provider.request(1).await;
        assert_eq!(session.interrupt().await, 2);
        let ended = bounded(parent).await.unwrap();
        assert_matches!(ended, Err(HarnessError::Interrupted));
        assert!(!provider.requested_from(2));
        session.shutdown().await.unwrap();
    }

    /// Cancelling a held child settles the wait but leaves the parent stopped.
    #[tokio::test]
    async fn cancelling_a_held_child_leaves_its_holder_interrupted() {
        let after = [Step::new(answer("redirected"))];
        let (_root, provider, session, parent, job) = held_on_interrupted_child(after).await;
        session.runtime.jobs.cancel(job).await.unwrap();
        until(&session, job, |job| job.state == JobState::Cancelled).await;
        assert_matches!(
            bounded(parent).await.unwrap(),
            Err(HarnessError::Interrupted)
        );
        assert_eq!(turn(&session, &session.root), INTERRUPTED);
        assert!(!provider.requested_from(2));
        assert_eq!(
            bounded(session.prompt("new task")).await.unwrap(),
            "redirected"
        );
        let request = rendered(&provider.request(2).await);
        assert!(
            request.contains("cancelled") && request.contains("new task"),
            "{request}"
        );
        session.shutdown().await.unwrap();
    }

    /// A redirect just after cancellation can join the held turn or start
    /// the next, but the end of the old turn must not stop it again.
    #[tokio::test]
    async fn a_queued_redirect_runs_as_the_last_held_child_is_cancelled() {
        let after = [Step::new(answer("redirected"))];
        let (_root, provider, session, parent, job) = held_on_interrupted_child(after).await;
        session.runtime.jobs.cancel(job).await.unwrap();
        until(&session, job, |job| job.state == JobState::Cancelled).await;
        enqueue_batch(&session, vec![row("new task")]).await;
        let request = rendered(&provider.request(2).await);
        assert!(request.contains("cancelled"), "{request}");
        assert_eq!(request.matches("new task").count(), 1);
        match bounded(parent).await.unwrap() {
            Ok(answer) => assert_eq!(answer, "redirected"),
            Err(error) => assert_matches!(error, HarnessError::Interrupted),
        }
        session.shutdown().await.unwrap();
    }

    /// A held turn whose tree is cancelled never runs on, whether a cancellation
    /// of the job it holds lands before or after: it asks nothing more and ends
    /// interrupted.
    #[tokio::test]
    async fn a_held_turn_whose_tree_is_cancelled_never_runs_on() {
        for tree_first in [false, true] {
            let after = [Step::new(answer("must not run"))];
            let (_root, provider, session, parent, job) = held_on_interrupted_child(after).await;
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

    /// A held turn whose wait ends without `continue` parks interrupted,
    /// its results committed: it asks its model only once continued.
    #[tokio::test]
    async fn a_held_turn_whose_wait_ends_parks_interrupted() {
        use crate::agent::wait::tests::call_view;
        let refused = json!({"prompt": "unplaced", "workspace": "blocked"});
        let steps = [
            Step::new(response(vec![tool_call(0, "child", "agent", refused)])),
            Step::new(answer("root done")),
        ];
        let (root, provider, session) = stepped_session(steps).await;
        let delegated = |event: &SessionEvent| matches!(event, SessionEvent::JobCreated { .. });
        let workspace = root.path().join("blocked");
        let interrupting = session.clone();
        let interrupted = on_commit(
            &session.runtime.store,
            &session.root,
            delegated,
            move || {
                // Block workspace creation after planning, so the held launch fails.
                std::fs::write(workspace, "").unwrap();
                async move { interrupting.interrupt().await }
            },
        )
        .await;
        let parent = spawn_prompt(&session, "delegate");
        assert_eq!(bounded(interrupted).await, 2);
        let ended = bounded(parent).await.unwrap();
        assert_matches!(ended, Err(HarnessError::Interrupted));
        assert_eq!(turn(&session, &session.root), INTERRUPTED);
        assert!(!provider.requested_from(1), "the held turn ran on");
        assert_eq!(bounded(continue_turn(&session)).await.unwrap(), "root done");
        let (failed, view) = call_view(&provider.request(1).await, "child");
        assert!(failed, "{view}");
        let error = view["error"].as_str().unwrap();
        assert!(error.contains("create directories"), "{error}");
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
        assert!(!session.store().observe().snapshot.continuable());
        assert_eq!(session.interrupt().await, 1);
        assert_eq!(turn(&session, &session.root), Turn::Held);
        let jobs = &session.runtime.jobs;
        let work = jobs.list(&child).await.unwrap()[0].id;
        jobs.send(work, json!("released")).await.unwrap();
        until_pending(&session, &child).await;
        assert_eq!(turn(&session, &child), Turn::Idle, "it took a delivery");
        assert_eq!(requests.lock().unwrap().len(), 3);
        assert!(session.store().observe().snapshot.continuable());
        let continued = bounded(session.continuation(Selection::default(), None))
            .await
            .unwrap();
        assert!(!continued.is_empty());
        assert_eq!(bounded(parent).await.unwrap().unwrap(), "root done");
        session.shutdown().await.unwrap();
    }

    /// An interrupt that lands before a child begins its invocation, launched or
    /// not, stops it: its first take parks it without a request, its parent is
    /// held and makes no more calls, and `continue` resumes the child from the
    /// prompt its launch committed and any owner input queued behind it.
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
        // Only an installed child has a queue to accept the correction.
        for ((landing, lander), installed) in [(delegated, false), (launched, true)] {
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
            let (_root, provider, session) = stepped_session(steps).await;
            let child = session.root.child(1);
            // Queue behind the launch commit, ahead of the child's first take.
            let interrupting = session.clone();
            let lander = lander(&session.root);
            let interrupted = on_commit(&session.runtime.store, &lander, landing, move || {
                if installed {
                    let correction = queue::Input::prompt(
                        "owner input".into(),
                        Vec::new(),
                        Selection::default(),
                    )
                    .unwrap();
                    interrupting.runtime.store.enqueue(move |state| {
                        state.agents.queue(&child, vec![correction]);
                    });
                }
                async move { interrupting.interrupt().await }
            });
            let interrupted = interrupted.await;
            let parent = spawn_prompt(&session, "delegate");
            assert_eq!(bounded(interrupted).await, 2 + usize::from(installed));
            assert_eq!(turn(&session, &session.root), Turn::Held);
            let jobs = session.runtime.jobs.list(&session.root).await.unwrap();
            let delegation = jobs.iter().find(|job| job.spec.tool == "agent").unwrap().id;
            until(&session, delegation, |job| {
                job.state == JobState::Interrupted
            })
            .await;
            assert!(!provider.requested_from(1), "the child requested");
            let child = session.root.child(1);
            assert_eq!(turn(&session, &child), INTERRUPTED);
            if installed {
                let held = session
                    .runtime
                    .store
                    .read(|state| state.agents.held(&child));
                assert_eq!(held.unwrap(), ["owner input"]);
            }
            assert_eq!(bounded(continue_turn(&session)).await.unwrap(), "");
            assert_eq!(bounded(parent).await.unwrap().unwrap(), "root done");
            let resumed = provider.request(1).await;
            let inputs = crate::agent::queue::tests::parent_inputs(resumed.messages());
            if installed {
                assert_eq!(inputs, ["child task", "owner input"]);
            } else {
                assert_eq!(inputs, ["child task"]);
            }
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
            let session = open_session(&harness).await;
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
            bounded(continue_turn(&resumed)).await.unwrap();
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
    /// holds its queued input, its turn as it was, until a direct prompt follows
    /// it in the first request. Between turns that is a prompt and
    /// a queued batch, sent in the interrupt's own step, as when the agent's loop
    /// has yet to come back for them; behind a turn the interrupt stops, a prompt
    /// that would have followed it.
    #[tokio::test]
    async fn interrupt_hands_back_untaken_prompts_and_holds_queued_input() {
        let steps = [
            Step::new(Vec::new()).midstream(),
            Step::new(answer("unprompted")),
        ];
        let (_root, provider, session) = stepped_session(steps).await;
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
        JobId,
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
        let preparing = move |context: crate::tool::ToolContext, _| {
            let gate = gate.clone();
            async move {
                gate.acquire().await.unwrap().forget();
                Ok(context.drain_input(false).await)
            }
        };
        let registered = tools.register::<skyhook_tools::arguments::Arguments>(
            "delegate",
            "Delegate.",
            options.result::<serde_json::Value>(),
            crate::tests::serving(preparing),
        );
        registered.unwrap();
        let sessions = root.path().join("sessions");
        let harness = Harness::new(HarnessConfig {
            tools: tools.build(),
            ..test_config(root.path(), &sessions, provider, false)
        });
        let session = open_session(&harness.await.unwrap()).await;
        let parent = spawn_prompt(&session, "delegate");
        let running = |job: &skyhook_display::job::JobEnvelope| {
            job.spec.tool == "delegate" && job.state == JobState::Running
        };
        let job = job_found(&session, &session.root, running).await;
        (root, session, job, prepared, parent)
    }

    /// A redirect ends a link an interrupt stopped before its child began, here
    /// an embedder's agent call still preparing it, interrupted in the commit
    /// that releases it: its caller reads it so. `continue` asks for it again,
    /// giving it its unread corrections once, in order. A continue before the
    /// redirect lets the stopped invocation begin, counting it, so the next
    /// interrupt stops it again.
    #[tokio::test]
    async fn a_redirect_ends_a_link_stopped_before_its_child_began() {
        let (_root, session, job, prepared, parent) = preparing_delegate().await;
        let jobs = &session.runtime.jobs;
        jobs.send(job, json!("first")).await.unwrap();
        // The held root and the call yet to begin.
        assert_eq!(session.interrupt().await, 2);
        let continued = bounded(continue_turn_with(&session, Selection::default())).await;
        assert_eq!(continued.unwrap().children_resumed, 1);
        jobs.send(job, json!("second")).await.unwrap();
        assert_eq!(session.interrupt().await, 2);
        // Hold up publication while the redirect claims the interrupted finish.
        let mailbox = jobs.test_mailbox(job).try_lock_owned().unwrap();
        // Queued, the redirect joins the root's turn, which runs on.
        enqueue_batch(&session, vec![row("redirect")]).await;
        // An immediate continuation must wait for the interrupted invocation,
        // not count its abandoned worker as resumed. Drain behind registration.
        let mut settled = std::pin::pin!(session.runtime.settle_interrupts());
        assert!(futures_util::poll!(&mut settled).is_pending());
        bounded(session.store().drain()).await.unwrap();
        assert!(futures_util::poll!(&mut settled).is_pending());
        drop(mailbox);
        bounded(settled).await;
        assert_eq!(bounded(parent).await.unwrap().unwrap(), "redirected");
        assert_eq!(
            jobs.snapshot(job).await.unwrap().state,
            JobState::Interrupted
        );
        // No child queue or running job keeps the session open for the last
        // viewer. The corrections alone must prevent an automatic unload.
        activity_is(&session, &session.root, |state| !state.is_busy()).await;
        assert!(!session.store().read(CoreState::can_unload));
        // The root between turns has nothing to continue: the children alone
        // resume, without the selection.
        let test = session
            .selection(Some(&model_choice("test")), None)
            .unwrap();
        let continued = bounded(continue_turn_with(&session, test)).await.unwrap();
        assert!(continued.children_resumed == 1 && continued.answer.is_none());
        assert!(!continued.applied);
        // Only the call asked for again still waits for the permit.
        prepared.add_permits(1);
        let ended = terminal(&session, job).await;
        assert_eq!(ended.state, JobState::Completed);
        assert_eq!(ended.output, Some(json!(["first", "second"])));
        session.shutdown().await.unwrap();
    }

    /// A follow-up can itself relaunch the call. The first request takes the
    /// launch prompt, the input accepted while preparing and the follow-up.
    #[tokio::test]
    async fn input_relaunching_a_redirected_call_follows_its_earlier_corrections() {
        let steps = [
            Step::new(Vec::new()).midstream(),
            Step::new(answer("redirected")),
            Step::new(answer("child done")),
            Step::new(answer("delivered")),
        ];
        let (_root, provider, session) = stepped_session(steps).await;
        let parent = spawn_prompt(&session, "delegate");
        provider.held(0).await;
        // Keep the running lease, before its worker can install the child.
        let jobs = &session.runtime.jobs;
        let spec = skyhook_display::job::JobSpec {
            role: skyhook_display::job::JobRole::Agent,
            arguments: json!({"prompt": "child task"}),
            accepts_input: true,
            location: session.runtime.executor().root_location().clone(),
            ..crate::tests::job_spec("agent")
        };
        let lease = jobs.test_running(&session.root, spec).await;
        let job = lease.id();
        jobs.send(job, json!("correction")).await.unwrap();
        assert_eq!(session.interrupt().await, 2);
        assert_eq!(
            bounded(session.prompt("redirect")).await.unwrap(),
            "redirected"
        );
        assert!(bounded(parent).await.unwrap().is_err());
        until(&session, job, |job| job.state == JobState::Interrupted).await;
        drop(lease);
        jobs.send(job, json!("resume")).await.unwrap();
        let resumed = provider.request(2).await;
        assert_eq!(
            crate::agent::queue::tests::parent_inputs(resumed.messages()),
            [
                "child task",
                r#"Owner input: "correction""#,
                r#"Owner input: "resume""#
            ]
        );
        assert_eq!(terminal(&session, job).await.state, JobState::Completed);
        session.shutdown().await.unwrap();
    }

    /// A background child that `continue` restarts is stopped by an interrupt
    /// landing before it begins. A correction its job accepted before the first
    /// interrupt survives both stops and reaches its model once, before
    /// the follow-up that resumes it.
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
            coalescing: inbox::Coalescing::OPEN,
            ..test_config(root.path(), &sessions, provider.clone(), false)
        });
        let harness = harness.await.unwrap();
        let session = open_session(&harness).await;
        let arguments = json!({"prompt": "child task", "bg": true});
        let executor = session.runtime.executor();
        let launched = executor.execute(session.root.clone(), "agent", arguments, None);
        let job = launched.await.unwrap().job;
        provider.held(0).await;
        session
            .runtime
            .jobs
            .send(job, json!("correction"))
            .await
            .unwrap();
        assert_eq!(session.interrupt().await, 1);
        until(&session, job, |job| job.state == JobState::Interrupted).await;
        let restarted: fn(&SessionEvent) -> bool =
            |event| matches!(event, SessionEvent::JobStateChanged { .. });
        // Queued behind the restart, ahead of the child taking its input.
        let interrupted = interrupt_on(&session, &session.root, restarted).await;
        let continued = tokio::spawn({
            let session = session.clone();
            async move { continue_turn(&session).await }
        });
        assert_eq!(bounded(interrupted).await, 1);
        bounded(continued).await.unwrap().unwrap();
        until(&session, job, |job| job.state == JobState::Interrupted).await;
        assert!(!provider.requested_from(1), "the child requested");
        session
            .runtime
            .jobs
            .send(job, json!("resume"))
            .await
            .unwrap();
        assert_eq!(terminal(&session, job).await.state, JobState::Completed);
        let resumed = provider.request(1).await;
        let inputs = crate::agent::queue::tests::parent_inputs(resumed.messages());
        assert_eq!(
            inputs,
            [
                "child task",
                r#"Owner input: "correction""#,
                r#"Owner input: "resume""#
            ]
        );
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
        let (_root, provider, session) = stepped_session(steps).await;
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
        let (_root, harness, _provider, session, parent) = held_chain(recovered).await;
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
        let queued = bounded(enqueue_prompts(&session, vec![row("new direction")])).await;
        assert!(failed(queued.map(|_| String::new())));
        assert!(failed(bounded(session.prompt("new direction")).await));
        assert!(failed(bounded(parent).await.unwrap()));
        assert!(failed(continue_turn(&session).await));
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
        assert_eq!(*answered.result, view);
        assert!(!answered.is_error);
        bounded(continue_turn(&resumed)).await.unwrap();
        assert_eq!(terminal(&resumed, held.id).await.state, JobState::Completed);
        shutdown_session(resumed).await;
    }

    fn row(text: &str) -> skyhook_display::Queued {
        skyhook_display::Queued {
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

    /// A background agent's interrupted link holds even an idle root's queue
    /// for redirection, whether or not the user cancels the job first.
    #[tokio::test]
    async fn an_idle_root_keeps_a_late_row_held_until_redirected() {
        for cancel in [false, true] {
            let steps = [
                Step::new(response(vec![delegation("grandchild", 0)])),
                Step::new(Vec::new()).midstream(),
                Step::new(answer("root on both")),
            ];
            let (_root, provider, session) = stepped_session(steps).await;
            let arguments = json!({"prompt": "child task", "bg": true, "depth": 1});
            let executor = session.runtime.executor();
            let launched = executor.execute(session.root.clone(), "agent", arguments, None);
            let job = launched.await.unwrap().job;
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
            enqueue_seen(&session, vec![row("late-row")], 0).await;
            assert_eq!(turn(&session, &child), Turn::Held);
            assert!(released(&session).is_empty());
            assert_eq!(shown_held(&session).unwrap(), ["late-row"]);
            if cancel {
                let jobs = session.runtime.jobs.list(&child).await.unwrap();
                let grandchild = jobs.iter().find(|job| job.spec.tool == "agent").unwrap().id;
                session.runtime.jobs.cancel(grandchild).await.unwrap();
                until(&session, job, |job| job.state == JobState::Interrupted).await;
                assert!(!provider.requested_from(2));
                assert_eq!(shown_held(&session).unwrap(), ["late-row"]);
            }
            enqueue_batch(&session, vec![row("new-prompt")]).await;
            let request = rendered(&provider.request(2).await);
            let (late, new) = (request.find("late-row"), request.find("new-prompt"));
            assert!(late.is_some() && late < new, "{request}");
            assert_eq!(released(&session).len(), usize::from(!cancel));
            session.shutdown().await.unwrap();
        }
    }

    /// The last cancellation ends the wait, not the stop. Even a row sent
    /// before the caller saw the stop waits for an explicit continuation.
    #[tokio::test]
    async fn cancelling_every_held_child_leaves_the_root_stopped_until_continue() {
        for (children, late) in [(2, false), (2, true), (3, false), (3, true)] {
            let call = |index: u32| {
                let id = format!("child-{index}");
                let arguments = json!({"prompt": format!("{id} task"), "depth": 0});
                tool_call(index, &id, "agent", arguments)
            };
            let calls = (0..children).map(call).collect();
            let held = (0..children).map(|_| Step::new(Vec::new()).midstream());
            let steps = std::iter::once(Step::new(response(calls)))
                .chain(held)
                .chain([Step::new(answer("continued"))]);
            let (_root, provider, session) = stepped_session(steps).await;
            let parent = spawn_prompt(&session, "delegate");
            for request in 1..=children {
                provider.held(request as usize).await;
            }
            root_waiting(&session).await;
            assert!(session.interrupt().await >= 1);
            let jobs = session.runtime.jobs.list(&session.root).await.unwrap();
            let agents = jobs.iter().filter(|job| job.spec.tool == "agent");
            for (i, job) in agents.enumerate() {
                session.runtime.jobs.cancel(job.id).await.unwrap();
                until(&session, job.id, |job| job.state == JobState::Cancelled).await;
                if i + 1 < children as usize {
                    assert_eq!(turn(&session, &session.root), Turn::Held);
                    if late {
                        if i == 0 {
                            enqueue_seen(&session, vec![row("late-row")], 0).await;
                        }
                        assert_eq!(shown_held(&session).unwrap(), ["late-row"]);
                    }
                    assert!(released(&session).is_empty());
                }
            }
            assert_matches!(
                bounded(parent).await.unwrap(),
                Err(HarnessError::Interrupted)
            );
            assert_eq!(turn(&session, &session.root), INTERRUPTED);
            assert!(!provider.requested_from(children as usize + 1));
            if late {
                assert_eq!(shown_held(&session).unwrap(), ["late-row"]);
            }
            assert_eq!(bounded(continue_turn(&session)).await.unwrap(), "continued");
            let next = provider.request(children as usize + 1).await;
            assert_eq!(
                rendered(&next).matches("late-row").count(),
                usize::from(late)
            );
            session.shutdown().await.unwrap();
        }
    }
}
