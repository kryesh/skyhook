//! Reopening a saved session: viewing it, and activating it on its first call.

use super::launch::PreparedAgentLaunch;
use super::queue::Input;
use super::{
    Activation, AgentLaunch, Flow, Harness, HarnessError, Open, Selection, SessionHandle,
    SessionRuntime, agents,
};
use crate::session::{Command, CoreState, Plan, SessionError, SessionStore, Wait};
use crate::target::TargetDefinition;
use skyhook_display::FirstMessage;
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::session::SessionEvent;
use std::sync::Arc;
use tokio::sync::oneshot;

impl Harness {
    /// Open a saved session to view, holding it until it is closed. Nothing is
    /// journaled and no agent runs until the first call that changes it, which
    /// first settles what the process that last ran it left open.
    pub async fn resume_session(&self, id: SessionId) -> Result<SessionHandle, HarnessError> {
        let inner = &self.inner;
        let opening = SessionStore::open(&inner.sessions, id, &inner.host, inner.schema);
        let store = opening.await?;
        let jobs = inner.jobs(store.clone());
        let open = Arc::new(Open(store.clone(), jobs.supervisor().clone()));
        let runtime = SessionRuntime::build(self.inner.clone(), store, jobs).await?;
        let root = AgentId::root(runtime.store.id());
        Ok(SessionHandle {
            runtime,
            root,
            _open: open,
            sets_up: false,
        })
    }
}

impl SessionHandle {
    /// Why this opening cannot be activated, even if its host comes online.
    pub(crate) fn read_only(&self) -> Option<&crate::remote::ConnectorError> {
        match &self.runtime.harness.root {
            super::Root::Gone(gone) => Some(gone),
            _ => None,
        }
    }

    /// Run the session, once it is only viewed: the first call starts its
    /// activation, which runs on even if that call gives up, and a call while it
    /// prepares the root or its product sets it up joins it. A root that cannot be
    /// prepared leaves the session viewed, with nothing journaled, and a set-up that
    /// fails leaves it running unset, each for the next call to try again. A session
    /// that no longer runs refuses the call.
    pub(super) async fn running(&self) -> Result<(), HarnessError> {
        self.running_on(None).await
    }

    /// Run the session as [`running`](Self::running) does, an activation this
    /// call starts resuming the root on `on` where named.
    pub(super) async fn running_on(&self, on: Option<ModelChoice>) -> Result<(), HarnessError> {
        if let Some(gone) = self.read_only() {
            let unreached = crate::remote::RemoteError::root(gone.clone());
            return Err(HarnessError::Unreachable(crate::mcp::RootUnreachable(
                unreached,
            )));
        }
        enum Activating {
            Decided(Result<(), SessionError>),
            Started,
            Joined,
        }
        loop {
            let (activated, outcome) = oneshot::channel();
            let (runtime, on) = (self.runtime.clone(), on.clone());
            let (open, sets_up) = (Arc::downgrade(&self._open), self.sets_up);
            let decide = move |state: &mut CoreState| {
                let viewed = match (state.phase(), state.agents.activation()) {
                    (_, Activation::Preparing) if sets_up => return Activating::Decided(Ok(())),
                    (_, Activation::Preparing) => return Activating::Joined,
                    (skyhook_display::session::SessionPhase::Viewing, Activation::Idle) => true,
                    (phase, Activation::Unset) if phase.runs() => false,
                    (phase, Activation::Idle) if phase.runs() => {
                        return Activating::Decided(Ok(()));
                    }
                    (_, _) => return Activating::Decided(Err(state.refusal())),
                };
                state.agents.set_activation(Activation::Preparing);
                let supervisor = runtime.jobs.supervisor().clone();
                let mut ends = EndsActivation(runtime.store.clone(), Activation::Idle);
                let activate = async move {
                    let prepared = match viewed {
                        true => runtime.clone().activate_root(on).await,
                        false => Ok(()),
                    };
                    let activation = match prepared {
                        Ok(()) => runtime.set_up(open).await,
                        unprepared => unprepared,
                    };
                    if let Err(HarnessError::SetUp(_)) = &activation {
                        ends.1 = Activation::Unset;
                    }
                    drop(ends);
                    activated.send(activation)
                };
                state.defer(move || drop(supervisor.spawn(activate)));
                Activating::Started
            };
            match self.runtime.store.live(decide).await {
                Activating::Decided(decided) => return Ok(decided?),
                Activating::Started => {
                    return match outcome.await {
                        Ok(activated) => activated,
                        Err(_) => Err(super::dropped_input(&self.runtime.store).await),
                    };
                }
                Activating::Joined => {
                    // Only a session-wide change ends it, which decides every wait.
                    let ended = |state: &CoreState| {
                        (state.agents.activation() != Activation::Preparing).then_some(())
                    };
                    self.runtime.store.until(Wait::on([], ended)).await?;
                }
            }
        }
    }
}

fn upserted(root: AgentId, targets: &[TargetDefinition]) -> Option<(AgentId, SessionEvent)> {
    let targets = crate::target::pins(targets);
    (!targets.is_empty()).then(|| (root, SessionEvent::TargetsUpserted { targets }))
}

/// Ends the activation however its task does, as it left the session, so the calls
/// that joined it decide again.
struct EndsActivation(crate::session::SessionStore, Activation);

impl Drop for EndsActivation {
    fn drop(&mut self) {
        let ended = self.1;
        (self.0).enqueue(move |state| state.agents.set_activation(ended));
    }
}

impl SessionRuntime {
    /// Close what a stopped process left open, in one transaction, before any agent
    /// resumes: jobs still running, attempts without an outcome, requests still
    /// waiting for an attempt (their first, or the retry after a failure), and
    /// committed calls without a result. Every turn it leaves open ends
    /// interrupted. Prepare saved results off the core while activation alone
    /// can journal, and commit their claims with them.
    /// What this closes is dated when the stopped process last did something.
    /// The same commit journals the root's `started` and `resume`s it, once it
    /// has settled them.
    pub(super) async fn activate(
        &self,
        started: Vec<(AgentId, SessionEvent)>,
        resume: impl FnOnce(&mut CoreState) + Send + 'static,
    ) -> Result<(), HarnessError> {
        let (mut events, outputs) = self.jobs.interrupt_running().await?;
        let answers = self.recover_calls().await?;
        let (root, jobs) = (AgentId::root(self.store.id()), self.jobs.clone());
        let activate = move |state: &crate::session::CoreState| {
            let targets = state.targets.reconfigured();
            events.extend(upserted(root, &targets));
            let ledger = &state.requests;
            for (request, record) in ledger.iter() {
                if let skyhook_display::session::RequestPhase::Open { attempt, .. } = record.phase {
                    let attempt = skyhook_display::session::AttemptRef { request, attempt };
                    let interrupted = SessionEvent::ModelAttemptInterrupted(attempt);
                    events.push((record.agent.clone(), interrupted));
                }
            }
            events.extend(answers);
            let open = ledger.open_turns().into_iter().cloned();
            events.extend(open.map(|agent| (agent, SessionEvent::AgentInterrupted)));
            events.extend(state.jobs.reopened());
            events.extend(started);
            // A reopened session waits for `continue` or a prompt, as an interrupted
            // one does: what it stopped, and the deliveries it closed with.
            let paused = move |state: &mut CoreState, _: &[_]| {
                state.agents.set_flow(Flow::Paused);
                for orphan in state.jobs.orphans() {
                    super::interrupt::settle_orphan(&jobs, state, &orphan);
                }
                resume(state);
            };
            Ok::<_, SessionError>((Plan::new(events, paused).defining(targets)).saving(outputs))
        };
        Ok(self.store.commit(Command::Activate, activate).await?)
    }

    /// Take `configured` as what the configuration gives the session now, as its root
    /// reads it. The targets a reopened session takes anew are journaled as it
    /// activates, or now if it already runs.
    pub(super) async fn configure_targets(
        &self,
        configured: crate::target::Configuration,
    ) -> Result<(), HarnessError> {
        let root = AgentId::root(self.store.id());
        let reopened = root.clone();
        let runs = self.store.live(move |state| {
            state.targets.configure(configured);
            state.phase().runs() && state.contracts.get(&reopened).is_some()
        });
        if runs.await {
            let journal = |state: &CoreState| {
                let targets = state.targets.reconfigured();
                let events = upserted(root, &targets).into_iter().collect();
                Ok::<_, SessionError>(Plan::journal(events).defining(targets))
            };
            self.store.commit(Command::Journal, journal).await?;
        }
        self.router.retire();
        Ok(())
    }
    /// A new session's root: on what the harness starts sessions on, in the configured
    /// mode, where its root, reached, says it works.
    pub(super) async fn new_root(&self) -> Result<AgentLaunch, HarnessError> {
        let location = self.tools().await?.executor.root_location().clone();
        let available_depth = self.harness.max_child_depth;
        let root = self.router.root();
        let facts = Some(root.facts(&crate::job::CancellationToken::new()).await?);
        let (name, ceiling) = (&self.harness.modes.default, &self.capabilities);
        let applied = self.applied(name, 0, &location, available_depth, ceiling, facts.clone());
        let (mode, capabilities) = applied?;
        let super::Runs { model, delegation } = self.runs(&self.harness.starts)?;
        Ok(AgentLaunch::New {
            model,
            delegation,
            todos: None,
            available_depth,
            location,
            mode: Some(mode),
            capabilities,
            facts: facts.map(Box::new),
        })
    }
    /// Start a new session's root on `launch`, holding `message` where one is given: it
    /// commits with the root's start, refused before as a request boundary would refuse
    /// it under the root's profile, so no journal holds the session without it.
    pub(super) async fn start_root(
        self: &Arc<Self>,
        launch: AgentLaunch,
        message: Option<FirstMessage>,
        open: Arc<Open>,
    ) -> Result<SessionHandle, HarnessError> {
        let root = AgentId::root(self.store.id());
        let prepared = PreparedAgentLaunch::prepare(self.clone(), root.clone(), None, launch);
        let prepared = prepared.await?;
        let opening = match message {
            Some(FirstMessage { text, attachments }) => {
                let input = Input::prompt(text, attachments, Selection::default())?;
                super::ImageBudget::admit(&input.attachments)?;
                let profile = &prepared.agent_loop.context.profile;
                Self::check_images(profile, input.images())?;
                Some(input)
            }
            None => None,
        };
        prepared.install(opening).await?;
        Ok(SessionHandle {
            runtime: self.clone(),
            root,
            _open: open,
            sets_up: false,
        })
    }
    /// Activate the viewed session as its root resumes, then let a later first
    /// call try again if it could not. The root is prepared first, so one that
    /// cannot be journals nothing; then one commit settles what the process that
    /// last ran the session left open and starts the root, parked as it read
    /// stopped, or on the deliveries the settlement leaves it, as the live turn
    /// would rest.
    pub(super) async fn activate_root(
        self: Arc<Self>,
        on: Option<ModelChoice>,
    ) -> Result<(), HarnessError> {
        // Settlement closes only what preparing already read as stopped.
        let root = AgentId::root(self.store.id());
        let picked = |choice: ModelChoice| {
            let held = |contract: &crate::session::Contract, _, _| {
                let current = (&contract.profile.name, contract.delegation.as_ref());
                self.picked(&choice, current)
            };
            let picked = self.held(&root, held);
            picked.unwrap_or_else(|| Err(HarnessError::NoRecordedModel(root.clone())))
        };
        let on = on.map(picked).transpose()?;
        let resume = AgentLaunch::Resume { on };
        let prepared = PreparedAgentLaunch::prepare(self.clone(), root, None, resume).await?;
        let started = prepared.started();
        let resume = move |state: &mut CoreState| {
            let held = agents::held_deliveries(state, &prepared.agent_loop.id);
            prepared.resting_on(held).run(state, None);
        };
        self.activate(started, resume).await
    }

    /// Have the product set up what the reopened session runs with, on the session
    /// `open` holds while it is held, as the last step of its activation.
    async fn set_up(self: Arc<Self>, open: std::sync::Weak<Open>) -> Result<(), HarnessError> {
        let Some(open) = open.upgrade() else {
            return Ok(());
        };
        let id = self.store.id();
        let context = crate::product::SessionContext {
            sessions: &self.harness.sessions,
            opening: crate::product::Opening::Resume(id),
        };
        let session = SessionHandle {
            runtime: self.clone(),
            root: AgentId::root(id),
            _open: open,
            sets_up: true,
        };
        let opened = self.harness.extension.opened(&session, context).await;
        opened.map_err(HarnessError::SetUp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tests::*;
    use crate::session::Schema;
    use crate::session::tests::{attempt, committed, host, requested, text_message};
    use crate::tests::new_id;
    use skyhook_display::job::JobRole::{self, Tool};
    use skyhook_display::job::JobState;
    use skyhook_display::provider::ProviderErrorKind;
    use skyhook_display::session::TodoStatus;
    use std::assert_matches;

    /// What a process killed while `job` ran as `role` at `location` leaves
    /// journaled: the job, called from `origin` under `parent`, created, approved
    /// and running.
    fn left_running(
        agent: &AgentId,
        job: JobId,
        role: JobRole,
        (parent, origin): (
            Option<JobId>,
            Option<skyhook_display::session::ModelCallOrigin>,
        ),
        location: &Path,
    ) -> Vec<(AgentId, SessionEvent)> {
        use skyhook_display::job::JobTransition::{Pending, Running};
        let spec = skyhook_display::job::JobSpec {
            parent,
            origin,
            role,
            arguments: json!({"prompt": "work"}),
            accepts_input: role == JobRole::Agent,
            location: skyhook_tools::target::ExecutionLocation::root(crate::tests::text(location)),
            ..crate::tests::job_spec(role.as_str())
        };
        let created = SessionEvent::JobCreated {
            job,
            spec: Arc::new(spec),
        };
        let started = [Pending, Running].map(|state| SessionEvent::JobStateChanged { job, state });
        let events = std::iter::once(created).chain(started);
        events.map(|event| (agent.clone(), event)).collect()
    }

    /// A session list row's last activity.
    async fn last_millis(sessions: &Path, id: skyhook_display::identity::SessionId) -> i64 {
        SessionStore::summary(sessions, id, &host(), Schema::JOURNAL)
            .await
            .unwrap()
            .last_millis
    }

    /// A session answered once, shut down and reopened, ready to journal what a
    /// killed process leaves behind; `context` is its model context's sequence.
    struct Answered {
        root: tempfile::TempDir,
        sessions: PathBuf,
        requests: Requests,
        harness: Harness,
        store: SessionStore,
        agent: AgentId,
        id: skyhook_display::identity::SessionId,
        context: RecordSeq,
    }

    async fn answered_then_reopened() -> Answered {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let requests = Requests::default();
        let provider = scripted_provider(&requests, [answer("first")]);
        let harness = test_harness(root.path(), &sessions, provider).await;
        let session = harness.new_session(new_id()).await.unwrap();
        assert_eq!(session.prompt("hello").await.unwrap(), "first");
        let records = session.runtime.store.records();
        let context = (records.iter())
            .find(|record| matches!(record.event, SessionEvent::ModelContext { .. }))
            .unwrap()
            .sequence;
        let (id, agent) = (session.id(), session.root.clone());
        shutdown_session(session).await;
        let store = crate::session::tests::reopen(&sessions, id).await;
        Answered {
            root,
            sessions,
            requests,
            harness,
            store,
            agent,
            id,
            context,
        }
    }

    fn completed(job: JobId) -> SessionEvent {
        SessionEvent::JobFinished {
            job,
            state: skyhook_display::job::JobEnd::Completed,
            diagnostic: None,
            images: Vec::new(),
            outcome: None,
        }
    }

    /// A crash can leave an attempt without an outcome and committed calls
    /// without a result, some of whose jobs completed first. Resume settles them
    /// once, in one transaction dated when the crashed process last did
    /// something. Only the unfinished call is interrupted; the saved outcome
    /// answers its call, with no second delivery live or on replay.
    #[tokio::test]
    async fn resume_settles_interrupted_attempts_and_calls_exactly_once() {
        let Answered {
            root,
            sessions,
            harness,
            store,
            agent: root_agent,
            id,
            ..
        } = answered_then_reopened().await;
        // What a process killed mid-turn leaves behind: one call's job still
        // running, one finished, and one finished and read by a sibling.
        let append = async |event| {
            store
                .append(root_agent.clone(), event)
                .await
                .unwrap()
                .sequence
        };
        let read = |i, id: &str| tool_call(i, id, "read", json!({"path": "file"}));
        let calls =
            Message::Assistant(vec![read(0, "orphan"), read(1, "done"), read(2, "claimed")]);
        let launch = append(committed(calls)).await;
        let call = |call_id: &str| skyhook_display::session::ModelCallOrigin {
            message: launch.message(),
            call_id: call_id.into(),
        };
        let [job, done, claimed] = [1, 2, 3].map(|job| JobId::new(job).unwrap());
        let left =
            |job, call| left_running(&root_agent, job, Tool, (None, Some(call)), root.path());
        let mut journaled = left(job, call("orphan"));
        journaled.extend(left(done, call("done")));
        journaled.extend(left(claimed, call("claimed")));
        store.append_all(journaled).await.unwrap();
        let png = crate::tests::png(b"saved image").await;
        let image = store.store_image(None, &png).await.unwrap();
        let value = json!({"content": "saved", "nullable": null});
        let output = crate::tool::ToolOutput::new(value.clone()).with_images(vec![image.clone()]);
        let finished = crate::job::JobOutcome::Completed(output.into());
        let jobs = crate::job::JobManager::new(store.clone());
        jobs.finish(done, finished).await.unwrap();
        jobs.finish(claimed, crate::job::JobOutcome::NoResult)
            .await
            .unwrap();
        jobs.test_claim(claimed).await.unwrap();
        drop(jobs);
        // A compaction ahead of the calls' results, as one runs before tools.
        let context = crate::tests::model_context(
            skyhook_display::session::ModelPurpose::Compaction,
            crate::session::tests::profile(),
        );
        let compaction = append(SessionEvent::ModelContext { context }).await;
        let request = append(requested(compaction)).await.request();
        let last = store
            .append(root_agent.clone(), attempt(request, 1))
            .await
            .unwrap();
        drop(store);

        for resume in 0..2 {
            let opened = SessionStore::read_records(&sessions, id, &host(), Schema::JOURNAL)
                .await
                .unwrap()
                .len();
            let resumed = harness.resume_session(id).await.unwrap();
            resumed.running().await.unwrap();
            let records = resumed.runtime.store.records();
            let settled = &records[opened..];
            assert_eq!(settled.is_empty(), resume > 0, "{resume}");
            assert!(
                settled
                    .iter()
                    .all(|record| record.timestamp_millis == last.timestamp_millis)
            );
            let interrupted = events!(&records,
                SessionEvent::ModelAttemptInterrupted(attempt) => (attempt.request, attempt.attempt));
            assert_eq!(interrupted, [(request, 1)]);
            let answers = events!(&records,
                SessionEvent::MessageCommitted { message: Message::Tool(result) } => result);
            let [orphan, saved, read] = answers.as_slice() else {
                panic!("{answers:?}")
            };
            assert_eq!((orphan.call_id.as_str(), orphan.is_error), ("orphan", true));
            assert_eq!((saved.call_id.as_str(), saved.is_error), ("done", false));
            assert_eq!(saved.result, json!({"result": value}));
            assert_eq!(saved.images.as_slice(), std::slice::from_ref(&image));
            assert_eq!((read.call_id.as_str(), read.is_error), ("claimed", false));
            assert_eq!(read.result, json!({}));
            assert_eq!(
                count!(&records, SessionEvent::JobClaimed { job } if *job == claimed),
                1
            );
            // The settled turn stays continuable on every resume, not only the
            // one that settled it.
            let parked = turn(&resumed, &resumed.root);
            assert_matches!(parked, Turn::Parked(_), "{resume}");
            let replayed = resumed.runtime.jobs.test_replay();
            for jobs in [&resumed.runtime.jobs, &replayed] {
                assert!(!jobs.has_pending(&resumed.root), "{resume}");
            }
            shutdown_session(resumed).await;
        }
    }

    /// A process stopped after a response's results commit, before its next
    /// request, leaves the turn open: reopening ends it interrupted, in the one
    /// transaction that settles the reopen, so `continue` takes the results to the
    /// model without running the call again.
    #[tokio::test]
    async fn reopening_after_results_before_the_next_request_ends_the_turn() {
        let Answered {
            root,
            sessions,
            requests,
            harness: _answered,
            store,
            agent,
            id,
            context,
        } = answered_then_reopened().await;
        // A response whose call ran and whose results committed, and nothing after.
        let append = async |event| store.append(agent.clone(), event).await.unwrap().sequence;
        append(committed(text_message("go"))).await;
        let request = append(requested(context)).await.request();
        append(attempt(request, 1)).await;
        let call = tool_call(0, "s", "script", json!({"source": "return 42;"}));
        let message = append(committed(Message::Assistant(vec![call])))
            .await
            .message();
        append(SessionEvent::ResponseCompleted {
            attempt: skyhook_display::session::AttemptRef {
                request,
                attempt: 1,
            },
            message,
            outcome: skyhook_display::session::CompletedOutcome::ToolUse,
            reasoning: Vec::new(),
        })
        .await;
        let job = JobId::new(1).unwrap();
        let origin = skyhook_display::session::ModelCallOrigin {
            message,
            call_id: "s".into(),
        };
        let mut ran = left_running(&agent, job, Tool, (None, Some(origin)), root.path());
        ran.push((agent.clone(), completed(job)));
        let result = skyhook_display::provider::protocol::ToolResult {
            call_id: "s".into(),
            name: "script".into(),
            result: json!({"result": {"value": 42}}),
            images: Vec::new(),
            is_error: false,
        };
        ran.push((agent.clone(), committed(Message::Tool(result))));
        ran.push((agent.clone(), SessionEvent::JobClaimed { job }));
        store.append_all(ran).await.unwrap();
        let prefix = store.records().len();
        drop(store);

        let provider = scripted_provider(&requests, [answer("continued")]);
        let harness = test_harness(root.path(), &sessions, provider).await;
        let resumed = harness.resume_session(id).await.unwrap();
        resumed.running().await.unwrap();
        let records = resumed.runtime.store.records();
        assert_matches!(&records[prefix..], [only] if only.agent == agent
            && matches!(only.event, SessionEvent::AgentInterrupted));
        assert_eq!(bounded(continue_turn(&resumed)).await.unwrap(), "continued");
        let last = requests.lock().unwrap().last().unwrap().request.clone();
        let last = last.messages().rev().find(|message| {
            !matches!(message, Sent::User(parts) if parts.iter().all(SentPart::is_runtime))
        });
        assert_matches!(last, Some(Sent::Tool(results)) if results[0].call_id == "s");
        let jobs = resumed.runtime.jobs.list(&resumed.root).await.unwrap();
        assert_eq!(jobs.len(), 1);
        shutdown_session(resumed).await;
    }

    /// Cut the journal after each step of a retry. Viewing predicts the settlement
    /// activation commits, at the last activity, including the job cut short with it.
    #[tokio::test]
    async fn resume_settles_each_prefix_of_a_retry_at_the_last_activity() {
        use skyhook_display::session::{AttemptFailure, AttemptRef, RequestPhase};
        for (cut, last_attempt) in [None, Some(1), Some(1), Some(2)].into_iter().enumerate() {
            let Answered {
                root,
                sessions,
                harness,
                store,
                agent,
                id,
                context,
                ..
            } = answered_then_reopened().await;
            let job = JobId::new(1).unwrap();
            let running = left_running(&agent, job, Tool, (None, None), root.path());
            store.append_all(running).await.unwrap();
            let mut last = store
                .append(agent.clone(), requested(context))
                .await
                .unwrap();
            let request = last.sequence.request();
            let failed = SessionEvent::ModelFailed {
                attempt: AttemptRef {
                    request,
                    attempt: 1,
                },
                failure: AttemptFailure::Retrying {
                    message: "connection lost".into(),
                    kind: ProviderErrorKind::Transport,
                    delay: std::time::Duration::from_secs(60).into(),
                },
            };
            let retry = [attempt(request, 1), failed, attempt(request, 2)];
            for event in retry.into_iter().take(cut) {
                last = store.append(agent.clone(), event).await.unwrap();
            }
            let prefix = store.records().len();
            drop(store);
            let at = last.timestamp_millis;
            assert_eq!(last_millis(&sessions, id).await, at);
            crate::tests::past(at).await;
            let resumed = harness.resume_session(id).await.unwrap();
            let expected = RequestPhase::Interrupted {
                attempt: last_attempt,
                at,
            };
            let viewed = resumed.store().observe().snapshot.requests;
            assert_eq!(viewed.get(request).unwrap().phase, expected);
            resumed.running().await.unwrap();
            let records = resumed.runtime.store.records();
            let settled = crate::session::tests::fold(&records);
            assert_eq!(settled.requests[&request].phase, expected);
            let repairs = &records[prefix..];
            assert_eq!(count!(repairs, SessionEvent::AgentInterrupted), 1);
            assert_eq!(count!(repairs, SessionEvent::JobFinished { .. }), 1);
            assert!(repairs.iter().all(|record| record.timestamp_millis == at));
            shutdown_session(resumed).await;
            assert_eq!(last_millis(&sessions, id).await, at);
        }
    }

    /// Closing ends running work as a crash would: what it cuts short ends at the
    /// session's last activity, which closing leaves where it was.
    #[tokio::test]
    async fn closing_cuts_running_work_short_at_the_last_activity() {
        use skyhook_display::job::JobState;
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, Arc::new(HangingProvider)).await;
        let session = harness.new_session(new_id()).await.unwrap();
        let script = tokio::spawn({
            let session = session.clone();
            async move { session.run_script("await sleep(60000);").await }
        });
        let job = job_found(&session, &session.root, |job| {
            job.state == JobState::Running
        })
        .await;
        let id = session.id();
        let before = last_millis(&sessions, id).await;
        // Close strictly later, so an entry dated now would show.
        crate::tests::past(before).await;
        shutdown_session(session).await;
        assert!(bounded(script).await.unwrap().is_err());
        let records = SessionStore::read_records(&sessions, id, &host(), Schema::JOURNAL)
            .await
            .unwrap();
        let ended =
            events!(&records, SessionEvent::JobFinished { job: ended, .. } if *ended == job => ());
        assert_eq!(ended.len(), 1);
        assert!(
            records
                .iter()
                .all(|record| record.timestamp_millis <= before)
        );
        assert_eq!(last_millis(&sessions, id).await, before);
    }

    /// Closing stops agents in no particular order. A child stopping before the
    /// turn held on it is released leaves that turn releasable, and closing a
    /// settled interruption, with nothing left running, is not activity.
    #[tokio::test]
    async fn shutdown_releases_a_turn_whose_interrupted_child_stopped_first() {
        use skyhook_display::job::JobState;
        let (root, _, session, parent, job) = held_on_interrupted_child(
            [answer("child recovered"), answer("root continued")].map(Step::new),
        )
        .await;
        until(&session, job, |job| job.state == JobState::Interrupted).await;
        let sessions = root.path().join("sessions");
        let id = session.id();
        let before = last_millis(&sessions, id).await;
        // Close strictly later, so an entry dated now would show.
        crate::tests::past(before).await;
        let child = session.root.child(1);
        let shutdown = session.runtime.store.enter(Command::BeginShutdown);
        shutdown.await.unwrap();
        let key = Key::Agent(child.clone());
        let stopped = move |state: &CoreState| state.agents.get(&child).is_none().then_some(());
        bounded(session.runtime.store.until(Wait::on([key], stopped)))
            .await
            .unwrap();
        shutdown_session(session).await;
        assert!(bounded(parent).await.unwrap().is_err());
        assert_eq!(last_millis(&sessions, id).await, before);
    }

    /// A provider that cannot open a conversation.
    struct Unopenable;

    impl crate::provider::Provider for Unopenable {
        fn open_context(
            &self,
            _: skyhook_display::provider::protocol::ContextId,
        ) -> Result<
            Box<dyn crate::provider::ProviderContext>,
            skyhook_display::provider::ProviderError,
        > {
            Err(ProviderErrorKind::Transport.error("unreachable"))
        }
    }

    /// A reopened session journals nothing until a call changes it. One whose root
    /// cannot be prepared, its provider unable to open its context, stays viewed:
    /// every such call reports why, and what the crashed process left open is
    /// neither settled nor shown running, before its shutdown or after it, when
    /// every such call is refused.
    #[tokio::test]
    async fn a_resume_whose_root_cannot_start_commits_nothing() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let requests = Requests::default();
        let provider = scripted_provider(&requests, [answer("first")]);
        let harness = test_harness(root.path(), &sessions, provider).await;
        let session = harness.new_session(new_id()).await.unwrap();
        assert_eq!(session.prompt("hello").await.unwrap(), "first");
        let (id, agent) = (session.id(), session.root.clone());
        shutdown_session(session).await;
        let job = crashed_running(&sessions, id, &agent).await;
        let crashed = SessionStore::read_records(&sessions, id, &host(), Schema::JOURNAL)
            .await
            .unwrap();
        let harness = test_harness(root.path(), &sessions, Arc::new(Unopenable)).await;
        let resumed = harness.resume_session(id).await.unwrap();
        // Concurrent first calls join an activation, or try again once it failed.
        let (first, second) = tokio::join!(
            resumed.record_status(agent.clone(), "acted".into()),
            resumed.record_status(agent.clone(), "acted".into()),
        );
        for refused in [first, second] {
            assert!(
                matches!(&refused, Err(HarnessError::Provider(_))),
                "{refused:?}"
            );
            let viewed = resumed.store().observe().snapshot;
            assert_eq!(
                viewed.phase,
                skyhook_display::session::SessionPhase::Viewing
            );
            assert_eq!(
                viewed.jobs[&job].state,
                skyhook_display::job::JobState::Interrupted
            );
        }
        // Shut down, a viewed session is closed: it reads as it did, can no longer
        // be activated or journal, and is released for another open at once.
        resumed.shutdown().await.unwrap();
        let viewed = resumed.store().observe().snapshot;
        assert_eq!(
            viewed.jobs[&job].state,
            skyhook_display::job::JobState::Interrupted
        );
        let closed = skyhook_display::session::SessionPhase::Closed;
        let prompted = resumed.prompt("late").await.map(drop);
        let recorded = resumed.record_status(agent.clone(), "late".into()).await;
        for refused in [prompted, recorded] {
            assert!(
                matches!(&refused, Err(HarnessError::Session(SessionError::Refused(phase))) if *phase == closed),
                "{refused:?}"
            );
        }
        drop(
            SessionStore::open(&sessions, id, &host(), Schema::JOURNAL)
                .await
                .unwrap(),
        );
        resumed.close().await.unwrap();
        let journal = SessionStore::read_records(&sessions, id, &host(), Schema::JOURNAL)
            .await
            .unwrap();
        assert_eq!(journal, crashed);
    }

    /// Journal what a crash leaves in session `id`: a job running.
    async fn crashed_running(sessions: &Path, id: SessionId, agent: &AgentId) -> JobId {
        let store = crate::session::tests::reopen(sessions, id).await;
        let job = JobId::new(1).unwrap();
        let running = left_running(agent, job, Tool, (None, None), Path::new("."));
        store.append_all(running).await.unwrap();
        job
    }

    /// Under a harness that has model `test/gone`, which new sessions start on in
    /// delegation `deep`, offering it, a session whose root failed, having delegated a
    /// child that failed first where it `delegates`: the session and its root.
    async fn failed_on_gone(
        root: &Path,
        requests: &Requests,
        delegates: bool,
        attachments: Vec<skyhook_media::Attachment>,
    ) -> SessionId {
        let failed = || Step::fail(ProviderErrorKind::Protocol.error("not retried"));
        let delegated = Step::new(response(vec![delegation("child", 0)]));
        let steps = match delegates {
            true => vec![delegated, failed(), failed()],
            false => vec![failed()],
        };
        let provider = Script::new(steps, requests);
        let gone = crate::tests::profile("gone-model", true);
        let children = [(model_ref("gone"), "Gone".parse().unwrap())];
        let deep = skyhook_display::config::delegation::Delegation {
            model: model_ref("gone"),
            children: children.into_iter().collect(),
        };
        let name: skyhook_display::config::delegation::DelegationName = "deep".parse().unwrap();
        let config = HarnessConfig {
            delegations: [(name.clone(), deep)].into(),
            starts: ModelChoice::Delegation(name),
            ..serving(root, provider, [("gone", gone)])
        };
        let harness = Harness::new(config).await.unwrap();
        let session = harness.new_session(new_id()).await.unwrap();
        session
            .prompt_with_options("hello", attachments, Selection::default())
            .await
            .unwrap_err();
        let id = session.id();
        shutdown_session(session).await;
        id
    }

    /// The harness that no longer has `test/gone`, answering "recovered": it
    /// has `test/test`, `test/vision` and `broken/unreachable`, whose provider cannot open.
    async fn without_gone(root: &Path, requests: &Requests) -> Harness {
        let answers = std::array::from_fn::<_, 4, _>(|_| answer("recovered"));
        let provider = scripted_provider(requests, answers);
        let unreachable = crate::tests::profile("unreachable", false);
        let vision = crate::tests::profile("vision", true);
        let mut config = serving(root, provider, [("vision", vision)]);
        let broken = models(
            "broken",
            Arc::new(Unopenable),
            [("unreachable", unreachable)],
        );
        config.models.extend(broken);
        Harness::new(config).await.unwrap()
    }

    /// Once `continue` has restarted child `agent`, journaled since `since`, and
    /// its loop parks again.
    async fn restarted(session: &SessionHandle, agent: &AgentId, since: RecordSeq) {
        let started = agent.clone();
        found(session, [Key::Agent(agent.clone())], move |state| {
            let profiled = state.agent_states.get(&started)?.profiled;
            (profiled > since).then_some(())
        })
        .await;
        until_parked(session, agent).await;
    }

    /// The models `agent` changed to, as `session` journaled them.
    fn model_changes(session: &SessionHandle, agent: &AgentId) -> Vec<String> {
        let records = session.runtime.store.records();
        let changes = records.iter().filter(|record| &record.agent == agent);
        events!(changes, SessionEvent::ModelChanged { profile, .. } => profile.name.to_string())
    }

    /// A session whose root's model the configuration no longer has activates for
    /// what only writes, such as a title, warning of the model. Only running the
    /// root is refused, journaling nothing: a message, direct or queued, keeping
    /// that model, a continuation of its turn and a host script, until one
    /// selects another.
    #[tokio::test]
    async fn a_session_whose_root_model_is_gone_runs_its_root_only_on_another() {
        let (root, requests) = (tempfile::tempdir().unwrap(), Requests::default());
        let id = failed_on_gone(root.path(), &requests, false, vec![]).await;
        let harness = without_gone(root.path(), &requests).await;
        let resumed = harness.resume_session(id).await.unwrap();
        let warnings = resumed.store().observe().snapshot.warnings.join("\n");
        assert!(
            warnings.contains("no longer has model `test/gone`"),
            "{warnings}"
        );
        resumed.rename(Some("renamed".into())).await.unwrap();
        let (before, asked) = (
            resumed.runtime.store.records(),
            requests.lock().unwrap().len(),
        );
        let gone = model_ref("gone");
        let unknown = |result: Result<(), HarnessError>| matches!(result, Err(HarnessError::UnknownModel(model)) if model == gone);
        assert!(unknown(resumed.prompt("refused").await.map(drop)));
        assert!(unknown(continue_turn(&resumed).await.map(drop)));
        assert!(unknown(resumed.run_script("return 1;").await.map(drop)));
        let queued = vec![Queued::default(), Queued::default()];
        let seen = resumed.store().revision();
        let refused = crate::agent::tests::enqueue_at(
            &resumed,
            queued,
            skyhook_display::agent::Seen::At(seen),
        )
        .await;
        assert_matches!(refused, Err(HarnessError::UnknownModel(model)) if model == gone);
        assert_eq!(resumed.runtime.store.records(), before);
        assert_eq!(requests.lock().unwrap().len(), asked);
        let test = resumed
            .selection(Some(&model_choice("test")), None)
            .unwrap();
        let continued = continue_turn_with(&resumed, test).await.unwrap();
        assert_eq!(continued.answer.as_deref(), Some("recovered"));
        shutdown_session(resumed).await;
        let resumed = harness.resume_session(id).await.unwrap();
        assert!(resumed.store().observe().snapshot.warnings.is_empty());
        shutdown_session(resumed).await;
    }

    /// The gone session of [`failed_on_gone`] that delegated, activated on
    /// `test/vision` after refusing a broken provider and the missing root model.
    async fn activated_on_vision(
        root: &Path,
        requests: &Requests,
        image: &skyhook_media::Attachment,
    ) -> SessionHandle {
        let id = failed_on_gone(root, requests, true, vec![image.clone()]).await;
        let harness = without_gone(root, requests).await;
        let resumed = harness.resume_session(id).await.unwrap();
        let before = resumed.runtime.store.records();
        let refused = resumed
            .activate_on(&"broken/unreachable".parse::<ModelRef>().unwrap().into())
            .await;
        assert!(
            matches!(refused, Err(HarnessError::Provider(_))),
            "{refused:?}"
        );
        assert_eq!(
            resumed.phase(),
            skyhook_display::session::SessionPhase::Viewing
        );
        assert_eq!(resumed.runtime.store.records(), before);
        // No held rows: even here, a root that has no model cannot restart
        // its child. Activation itself first settles the previous process.
        resumed.running().await.unwrap();
        let before = resumed.store().applied();
        let refused = continue_turn(&resumed).await;
        assert_matches!(refused, Err(HarnessError::UnknownModel(model)) if model == model_ref("gone"));
        assert_eq!(resumed.store().applied(), before);
        resumed.activate_on(&model_choice("vision")).await.unwrap();
        assert_eq!(model_changes(&resumed, &resumed.root), ["test/vision"]);
        resumed
    }

    /// A new request uses the current instructions and chosen delegation even when
    /// another opening intervened. The first request still replays as sent.
    #[tokio::test]
    async fn a_root_resumed_into_another_delegation_is_offered_its_models() {
        let root = tempfile::tempdir().unwrap();
        let steps = [
            Step::new(answer("first")).model("large"),
            Step::new(answer("next")).model("coder"),
        ];
        let provider = Script::new(steps, &Requests::default());
        let config = || two_delegations(root.path(), provider.clone());
        let instructions = root.path().join("AGENTS.md");
        std::fs::write(&instructions, "Original instructions.").unwrap();
        let session = Harness::new(config()).await.unwrap();
        let session = session.new_session(new_id()).await.unwrap();
        assert_eq!(session.prompt("first").await.unwrap(), "first");
        let id = session.id();
        shutdown_session(session).await;
        let resumed = Harness::new(config()).await.unwrap();
        let resumed = resumed.resume_session(id).await.unwrap();
        let beta = ModelChoice::Delegation("beta".parse().unwrap());
        resumed.activate_on(&beta).await.unwrap();
        shutdown_session(resumed).await;
        std::fs::write(instructions, "New instructions.").unwrap();
        let resumed = Harness::new(config()).await.unwrap();
        let resumed = resumed.resume_session(id).await.unwrap();
        assert_eq!(resumed.prompt("next").await.unwrap(), "next");
        let next = provider.request(1).await;
        let original = provider.request(0).await;
        assert!(original.system[0].text.contains("Original instructions."));
        assert!(next.system[0].text.contains("New instructions."));
        assert!(!next.system[0].text.contains("Original instructions."));
        let store = &resumed.runtime.store;
        let records = store.records();
        let first = records
            .iter()
            .find(|record| matches!(record.event, SessionEvent::ModelRequested { .. }))
            .unwrap();
        let replayed = store
            .reconstruct_model_request(first.sequence.request())
            .await
            .unwrap();
        assert_eq!(replayed.1, original);
        assert_eq!(
            offered_models(&next),
            json!(["test/coder", "test/mini", null])
        );
        shutdown_session(resumed).await;
    }

    /// The delegations `agent` is offered from each of its model changes, as `session`
    /// journaled them.
    fn offer_changes(session: &SessionHandle, agent: &AgentId) -> Vec<Option<String>> {
        let records = session.runtime.store.records();
        let changes = records.iter().filter(|record| &record.agent == agent);
        events!(changes, SessionEvent::ModelChanged { delegation, .. } => {
            delegation.as_ref().map(|offered| offered.name.to_string())
        })
    }

    /// Refusing a continuation for the root's missing model, an oversized
    /// submission or incompatible history leaves the same child to restart,
    /// on the new root model without its vanished delegation.
    #[tokio::test]
    async fn a_refused_root_batch_restarts_no_child() {
        let (root, requests) = (tempfile::tempdir().unwrap(), Requests::default());
        let image = skyhook_media::Attachment::Image {
            file: None,
            image: crate::tests::png(b"").await,
        };
        let resumed = activated_on_vision(root.path(), &requests, &image).await;
        let many = Queued {
            text: "many".into(),
            attachments: vec![image; crate::agent::ImageBudget::MAX_IMAGES + 1],
            ..Queued::default()
        };
        enqueue_prompts(&resumed, vec![many]).await.unwrap();
        let parked = Turn::Parked(skyhook_display::session::TurnFailure::from(
            &HarnessError::ImageLimit,
        ));
        let (key, agent) = (Key::Agent(resumed.root.clone()), resumed.root.clone());
        found(&resumed, [key], move |state| {
            (state.agents.get(&agent)?.turn == parked).then_some(())
        })
        .await;
        let held = || crate::agent::queue::tests::held(&resumed);
        assert_eq!(held().unwrap(), ["many"]);
        let since = resumed.store().applied();
        let refused = continue_turn(&resumed).await;
        assert_matches!(refused, Err(HarnessError::ImageLimit));
        assert_eq!(resumed.store().applied(), since);
        assert_eq!(held().unwrap(), ["many"]);

        // After withdrawing the oversized row, only the reopened history needs vision.
        let text = Queued {
            text: "new".into(),
            ..Queued::default()
        };
        enqueue_at(&resumed, vec![text], skyhook_display::agent::Seen::Held)
            .await
            .unwrap();
        assert!(crate::agent::queue::tests::withdraw(&resumed, "many").await);
        let blind = resumed
            .selection(Some(&model_choice("test")), None)
            .unwrap();
        let refused = continue_turn_with(&resumed, blind).await;
        assert_matches!(refused, Err(HarnessError::ImagesUnsupported(_)));
        assert_eq!(resumed.store().applied(), since);
        assert_eq!(held().unwrap(), ["new"]);
        let continued = continue_turn_with(&resumed, Selection::default()).await;
        assert_eq!(continued.unwrap().children_resumed, 1);
        let child = resumed.root.child(1);
        restarted(&resumed, &child, since).await;
        assert_eq!(model_changes(&resumed, &child), ["test/vision"]);
        assert_eq!(offer_changes(&resumed, &child), [None]);
        assert_eq!(offer_changes(&resumed, &resumed.root), [None]);
        assert_eq!(requests.lock().unwrap().len(), 5);
        shutdown_session(resumed).await;
    }

    /// A first call starts the activation and need not see it through: its root
    /// is prepared, and the session activated, without it.
    #[tokio::test]
    async fn a_first_call_given_up_on_still_activates_the_session() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let requests = Requests::default();
        let provider = scripted_provider(&requests, [answer("first"), answer("again")]);
        let harness = test_harness(root.path(), &sessions, provider).await;
        let session = harness.new_session(new_id()).await.unwrap();
        assert_eq!(session.prompt("hello").await.unwrap(), "first");
        let (id, agent) = (session.id(), session.root.clone());
        shutdown_session(session).await;
        // Something to settle, so activating commits.
        crashed_running(&sessions, id, &agent).await;
        let resumed = harness.resume_session(id).await.unwrap();
        let mut first = Box::pin(resumed.running());
        assert!(futures_util::poll!(&mut first).is_pending());
        drop(first);
        let running = |state: &CoreState| state.phase().runs().then_some(());
        bounded(resumed.runtime.store.until(Wait::on([], running)))
            .await
            .unwrap();
        assert_eq!(bounded(resumed.prompt("go")).await.unwrap(), "again");
        shutdown_session(resumed).await;
    }

    /// A turn that failed or was interrupted before the session closed reopens
    /// stopped for that reason and is continued; a finished one leaves nothing to
    /// continue.
    #[tokio::test]
    async fn reopened_failed_or_interrupted_turn_continues() {
        use skyhook_display::session::{AgentActivity, Failure, TurnFailure};
        let stopped = async |session: &SessionHandle| {
            let activity = session.store().observe().snapshot.activity;
            match &activity[&session.root].state {
                AgentActivity::Stopped(failure) => Some(failure.clone()),
                _ => None,
            }
        };
        let root = tempfile::tempdir().unwrap();
        let requests = Requests::default();
        let failure = skyhook_display::provider::ProviderErrorKind::Protocol.error("not retried");
        let steps = [
            Step::fail(failure),
            Step::new(answer("recovered")),
            Step::new(answer("never released")).midstream(),
            Step::new(answer("continued")),
        ];
        let script = Script::new(steps, &requests);
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, script.clone()).await;
        let session = harness.new_session(new_id()).await.unwrap();
        let id = session.id();
        session.prompt("fails").await.unwrap_err();
        shutdown_session(session).await;

        let resumed = harness.resume_session(id).await.unwrap();
        let failed = stopped(&resumed).await;
        assert_matches!(failed, Some(TurnFailure::Failed(Failure::Provider(..))));
        assert_eq!(continue_turn(&resumed).await.unwrap(), "recovered");
        let interrupted = resumed.prompt("interrupted");
        let interrupt = async {
            script.held(2).await;
            resumed.interrupt().await;
        };
        let (result, _) = tokio::join!(interrupted, interrupt);
        result.unwrap_err();
        shutdown_session(resumed).await;

        let resumed = harness.resume_session(id).await.unwrap();
        assert_eq!(stopped(&resumed).await, Some(TurnFailure::Interrupted));
        assert_eq!(continue_turn(&resumed).await.unwrap(), "continued");
        shutdown_session(resumed).await;

        let resumed = harness.resume_session(id).await.unwrap();
        assert_eq!(stopped(&resumed).await, None);
        assert_eq!(continue_turn(&resumed).await.unwrap(), "");
        assert_eq!(requests.lock().unwrap().len(), 4);
        shutdown_session(resumed).await;
    }

    /// A resumed child sees the current instructions and only tools it can run:
    /// its original grants narrowed by the live ceiling.
    #[tokio::test]
    async fn resumed_agents_offer_only_tools_within_their_live_grants() {
        use skyhook_display::tool::policy::Capability;
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let requests = Requests::default();
        let delegate = tool_call(0, "delegate", "agent", json!({"prompt": "work"}));
        let responses = [response(vec![delegate]), answer("child"), answer("first")];
        let provider = scripted_provider(&requests, responses);
        let started = [
            Capability::Read,
            Capability::Write,
            Capability::Exec,
            Capability::Network,
            Capability::Agents,
            Capability::Mcp,
        ];
        let harness = Harness::new(HarnessConfig {
            modes: granting(&started),
            ..test_config(root.path(), &sessions, provider, false)
        });
        let session = harness.await.unwrap().new_session(new_id()).await.unwrap();
        session.prompt("hello").await.unwrap();
        let records = session.runtime.store.records();
        let job = events!(&records, SessionEvent::JobCreated { job, spec, .. } if spec.tool == "agent" => *job)
            [0];
        let id = session.id();
        shutdown_session(session).await;
        let original = requests.lock().unwrap()[1].clone();
        std::fs::write(root.path().join("AGENTS.md"), "Current instructions.").unwrap();

        // `started` without `write`, with `targets`.
        let narrowed = [
            Capability::Read,
            Capability::Exec,
            Capability::Network,
            Capability::Targets,
            Capability::Agents,
            Capability::Mcp,
        ];
        let write = json!({"path": "must-not-exist", "content": "unsafe"});
        let responses = [
            response(vec![tool_call(0, "write", "write", write)]),
            answer("done"),
        ];
        let provider = scripted_provider(&requests, responses);
        let resumed = Harness::new(HarnessConfig {
            modes: granting(&narrowed),
            ..test_config(root.path(), &sessions, provider, false)
        })
        .await
        .unwrap()
        .resume_session(id)
        .await
        .unwrap();
        resumed.running().await.unwrap();
        let sent = resumed.runtime.jobs.send(job, json!("write it"));
        sent.await.unwrap();
        terminal(&resumed, job).await;
        let captured = requests.lock().unwrap().clone();
        assert!(original.tools.iter().any(|tool| tool.name == "write"));
        assert!(captured[3].system[0].text.contains("Current instructions."));
        let tools = &captured[3].tools;
        assert!(tools.iter().any(|tool| tool.name == "read"));
        assert!(
            !tools
                .iter()
                .any(|tool| matches!(tool.name.as_str(), "write" | "target_add"))
        );
        let Some(Sent::Tool(results)) = captured[4].messages().last() else {
            panic!("expected the write result");
        };
        assert!(results[0].is_error);
        assert!(results[0].result.to_string().contains("unavailable"));
        assert!(!root.path().join("must-not-exist").exists());
        let records = resumed.runtime.store.records();
        assert_eq!(count!(&records, SessionEvent::ModelChanged { .. }), 0);
        shutdown_session(resumed).await;
    }

    /// An implicit selection may narrow, but adding a grant to the same name
    /// requires a fresh selection. Both transitions journal the actual grant.
    #[tokio::test]
    async fn a_wider_mode_needs_reselection_before_the_root_runs() {
        use skyhook_display::tool::policy::Capability::{Read, Write};
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let requests = Requests::default();
        let look = mode_name("look");
        let build = |capabilities: &[_]| {
            let provider = scripted_provider(&requests, [answer("done")]);
            let definition = mode(capabilities, None);
            Harness::new(HarnessConfig {
                modes: Modes::of([(look.clone(), definition)].into(), look.clone()),
                ..test_config(root.path(), &sessions, provider, false)
            })
        };
        let id = new_id();
        let first = build(&[Read, Write])
            .await
            .unwrap()
            .new_session(id)
            .await
            .unwrap();
        first.prompt("start").await.unwrap();
        shutdown_session(first).await;

        let narrower = build(&[Read])
            .await
            .unwrap()
            .resume_session(id)
            .await
            .unwrap();
        narrower.prompt("narrow").await.unwrap();
        shutdown_session(narrower).await;

        let wider = build(&[Read, Write])
            .await
            .unwrap()
            .resume_session(id)
            .await
            .unwrap();
        let warning = wider.store().observe().snapshot.warnings.join("\n");
        assert!(
            warning.contains("changed mode `look`") && warning.contains("write"),
            "{warning}"
        );
        // Model activation can replace a lost model, but it doesn't grant the new mode.
        wider.activate_on(&model_choice("test")).await.unwrap();
        assert_matches!(
            wider.run_script("return 1;").await,
            Err(HarnessError::WiderMode { .. })
        );
        assert_matches!(
            wider.prompt("implicit").await,
            Err(HarnessError::WiderMode { .. })
        );
        assert_eq!(requests.lock().unwrap().len(), 2);
        let selected = wider.selection(None, Some(&look)).unwrap();
        wider
            .prompt_with_options("explicit", vec![], selected)
            .await
            .unwrap();
        let records = wider.store().records();
        let writes = events!(&records, SessionEvent::ModeChanged { capabilities, .. } => capabilities.contains(&Write));
        assert_eq!(writes, [false, true]);
        shutdown_session(wider).await;
    }

    /// A reopened session runs the configured modes and capabilities, wider or
    /// narrower than when it last ran. Viewing it, or work that does not run the
    /// root, only warns of a changed mode; the next work that runs the root decides
    /// its mode once, with the message it commits or before a script, moving onto
    /// the configured edition or requiring a choice once its own is gone. A grant
    /// that changes as someone can be asked or not switches it into its own mode under
    /// that grant, prompted for the role it gives; an unchanged grant switches
    /// nothing. The journal keeps every edition it applied.
    #[tokio::test]
    async fn resume_follows_the_configured_modes_and_journals_their_editions() {
        use skyhook_display::config::mode::Mode;
        use skyhook_display::tool::policy::Capability;
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let requests = Requests::default();
        let build = |asked: bool,
                     modes: &[(&str, Mode<crate::config::mode::Instructions>)],
                     reply: &str| {
            let provider = scripted_provider(&requests, [answer(reply)]);
            let default = mode_name(modes[0].0);
            let modes = modes.iter().cloned();
            let modes = modes.map(|(name, mode)| (name.parse().unwrap(), mode));
            Harness::new(HarnessConfig {
                modes: Modes::of(modes.collect(), default),
                questions: asked.then(|| Arc::new(RecordingQuestions::default()) as _),
                ..test_config(root.path(), &sessions, provider, false)
            })
        };
        let look = ("look", mode(&[Capability::Read], Some("Look.")));
        let work = (
            "work",
            mode(&[Capability::Read, Capability::Write], Some("Work.")),
        );
        let narrow = ("work", mode(&[Capability::Read], Some("Work.")));
        let harness = build(false, &[look.clone(), narrow], "one").await;
        let session = harness.unwrap().new_session(new_id()).await.unwrap();
        session.prompt("start").await.unwrap();
        let id = session.id();
        shutdown_session(session).await;

        let named = |name: &str, definition: Option<&Mode<crate::config::mode::Instructions>>| {
            skyhook_display::session::ModeSelection {
                name: mode_name(name),
                definition: definition.map(edition),
            }
        };
        let held = |session: &SessionHandle| session.agent_capabilities(session.root_agent());
        let in_mode = |session: &SessionHandle, mode: &str| {
            session.selection(None, Some(&mode_name(mode))).unwrap()
        };
        let mut expected = Vec::new();
        // A wider configuration widens the session: `work` now grants write.
        let harness = build(true, &[look.clone(), work.clone()], "two");
        let resumed = harness.await.unwrap().resume_session(id).await.unwrap();
        assert!(resumed.store().observe().snapshot.warnings.is_empty());
        // The root's own mode now grants more too, but the message names `work`:
        // that is the one change.
        assert!(resumed.changes_mode(&mode_name("look")));
        let prompt = resumed.prompt_with_options("widen", vec![], in_mode(&resumed, "work"));
        assert_eq!(prompt.await.unwrap(), "two");
        let widened = held(&resumed).unwrap();
        assert!(widened.contains(&Capability::Write));
        expected.push((named("work", Some(&work.1)), widened));
        shutdown_session(resumed).await;

        // Redefining `look`, which the root no longer runs, warns of nothing; its
        // next use records the configured edition.
        let relook = ("look", mode(&[], Some("Changed.")));
        let harness = build(true, &[relook.clone(), work.clone()], "three");
        let resumed = harness.await.unwrap().resume_session(id).await.unwrap();
        assert!(resumed.store().observe().snapshot.warnings.is_empty());
        assert!(resumed.changes_mode(&mode_name("look")));
        assert!(!resumed.changes_mode(&mode_name("work")));
        // Activating work that does not run the root leaves its mode alone.
        let root = resumed.root_agent().clone();
        resumed.rename(Some("renamed".into())).await.unwrap();
        resumed.record_status(root, "noted".into()).await.unwrap();
        let prompt = resumed.prompt_with_options("next", vec![], in_mode(&resumed, "look"));
        assert_eq!(prompt.await.unwrap(), "three");
        expected.push((named("look", Some(&relook.1)), held(&resumed).unwrap()));
        shutdown_session(resumed).await;

        // Removing `look` must not put the root in `work`, even for a script.
        let harness = build(true, std::slice::from_ref(&work), "four");
        let resumed = harness.await.unwrap().resume_session(id).await.unwrap();
        let warnings = resumed.store().observe().snapshot.warnings.join("\n");
        assert!(warnings.contains("no longer has mode `look`"), "{warnings}");
        assert_matches!(resumed.run_script("return 1;").await, Err(HarnessError::UnknownMode(name)) if name == mode_name("look"));
        assert_matches!(resumed.prompt("last").await, Err(HarnessError::UnknownMode(name)) if name == mode_name("look"));
        assert!(!held(&resumed).unwrap().contains(&Capability::Write));
        let prompt = resumed.prompt_with_options("last", vec![], in_mode(&resumed, "work"));
        assert_eq!(prompt.await.unwrap(), "four");
        expected.push((named("work", None), held(&resumed).unwrap()));
        shutdown_session(resumed).await;
        // Adopted, it warns no more.
        let harness = build(true, std::slice::from_ref(&work), "unused");
        let resumed = harness.await.unwrap().resume_session(id).await.unwrap();
        assert!(resumed.store().observe().snapshot.warnings.is_empty());
        shutdown_session(resumed).await;

        for (reply, switches, interactive) in [
            ("five", true, false),
            ("six", true, true),
            ("seven", false, true),
        ] {
            let harness = build(interactive, std::slice::from_ref(&work), reply);
            let resumed = harness.await.unwrap().resume_session(id).await.unwrap();
            assert_eq!(resumed.prompt("again").await.unwrap(), reply);
            let granted = held(&resumed).unwrap();
            assert_eq!(granted.contains(&Capability::Interactive), interactive);
            if switches {
                expected.push((named("work", None), granted));
            }
            let system = requests.lock().unwrap().last().unwrap().system[0]
                .text
                .clone();
            let child = system.contains("Complete your assigned task");
            assert_eq!(child, !interactive, "{reply}: {system}");
            shutdown_session(resumed).await;
        }

        let records = SessionStore::open(&sessions, id, &host(), Schema::JOURNAL)
            .await
            .unwrap()
            .records();
        let changes = events!(&records, SessionEvent::ModeChanged { mode, capabilities } => (mode.clone(), capabilities.clone()));
        assert_eq!(changes, expected);
        // Every change committed with a message.
        for [earlier, later] in records.array_windows() {
            if matches!(earlier.event, SessionEvent::ModeChanged { .. }) {
                assert_matches!(
                    &later.event,
                    SessionEvent::MessageCommitted {
                        message: skyhook_display::session::Message::User(_),
                    }
                );
            }
        }
        let captured = requests.lock().unwrap().clone();
        let prompt = |index: usize| captured[index].system[0].text.clone();
        assert!(prompt(2).contains("Changed.") && !prompt(2).contains("Look."));
        assert!(prompt(3).contains("Work."));

        // A delegation the configuration has changed since is adopted with the next
        // message, and one it no longer offers needs a replacement; each
        // is said as the session is viewed, and once adopted no more.
        use skyhook_display::config::delegation::{Delegates, Delegation, DelegationName};
        let pair: DelegationName = "pair".parse().unwrap();
        let offering = |hint: Option<&str>| -> Option<Delegates> {
            hint.map(|hint| {
                [(model_ref("test"), hint.parse().unwrap())]
                    .into_iter()
                    .collect()
            })
        };
        let delegating = |hint: Option<&str>, reply: &str| {
            let provider = scripted_provider(&requests, [answer(reply)]);
            let delegation = offering(hint).map(|children| {
                let model = model_ref("test");
                (pair.clone(), Delegation { model, children })
            });
            Harness::new(HarnessConfig {
                modes: Modes::of(
                    [(mode_name("work"), work.1.clone())].into(),
                    mode_name("work"),
                ),
                delegations: delegation.into_iter().collect(),
                ..test_config(sessions.parent().unwrap(), &sessions, provider, false)
            })
        };
        let viewed = async |hint: Option<&str>, reply: &str| {
            let harness = delegating(hint, reply).await.unwrap();
            let resumed = harness.resume_session(id).await.unwrap();
            let warnings = resumed.store().observe().snapshot.warnings;
            (resumed, warnings)
        };
        let (resumed, warnings) = viewed(Some("Deep"), "eight").await;
        assert!(warnings.is_empty(), "{warnings:?}");
        let chosen = ModelChoice::Delegation(pair.clone());
        let chosen = resumed.selection(Some(&chosen), None).unwrap();
        let prompt = resumed.prompt_with_options("delegate", vec![], chosen);
        assert_eq!(prompt.await.unwrap(), "eight");
        shutdown_session(resumed).await;
        let (resumed, warnings) = viewed(Some("Deeper"), "nine").await;
        assert_eq!(
            warnings,
            [
                "The configuration has changed delegation `pair` since this session last ran; \
              the root agent adopts it when it next runs."
            ]
        );
        assert_eq!(resumed.prompt("adopt").await.unwrap(), "nine");
        shutdown_session(resumed).await;
        let (resumed, warnings) = viewed(None, "ten").await;
        assert!(
            warnings
                .join("\n")
                .contains("no longer offers delegation `pair`")
        );
        let alone = resumed
            .selection(Some(&model_choice("test")), None)
            .unwrap();
        let prompt = resumed.prompt_with_options("alone", vec![], alone);
        assert_eq!(prompt.await.unwrap(), "ten");
        shutdown_session(resumed).await;
        let (resumed, warnings) = viewed(None, "unused").await;
        assert!(warnings.is_empty(), "{warnings:?}");
        let records = resumed.store().records();
        let offered =
            events!(&records, SessionEvent::ModelChanged { delegation, .. } => delegation.clone());
        let edited = |hint: Option<&str>| skyhook_display::session::DelegationSelection {
            name: pair.clone(),
            definition: offering(hint),
        };
        assert_eq!(
            offered,
            [
                Some(edited(Some("Deep"))),
                Some(edited(Some("Deeper"))),
                None
            ]
        );
        shutdown_session(resumed).await;
    }

    /// A retained child accepts owner input after a restart: its loop starts again
    /// under its journaled contract and continues its own history. The events
    /// delivered to its reopened root, which runs a redefined mode, commit in one
    /// transaction with the mode change its turn makes, ahead of the delivery.
    #[tokio::test]
    async fn a_retained_child_resumes_after_a_restart_and_reaches_its_reopened_root() {
        use skyhook_display::config::mode::Mode;
        use skyhook_display::tool::policy::Capability;
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let requests = Requests::default();
        let look = |instructions: &str| Mode {
            capabilities: listed(&[Capability::Read, Capability::Agents]),
            instructions: Some(instructions.parse().unwrap()),
            hint: None,
            description: None,
        };
        let build = |provider, instructions: &str| {
            let modes = [(mode_name("look"), look(instructions))]
                .into_iter()
                .collect();
            Harness::new(HarnessConfig {
                modes: Modes::of(modes, mode_name("look")),
                ..test_config(root.path(), &sessions, provider, false)
            })
        };
        let delegate = tool_call(
            0,
            "delegate",
            "agent",
            json!({"prompt": "work", "name": "worker"}),
        );
        let responses = [
            response(vec![delegate]),
            answer("child done"),
            answer("root done"),
        ];
        let provider = scripted_provider(&requests, responses);
        let session = build(provider, "Look.")
            .await
            .unwrap()
            .new_session(new_id())
            .await;
        let session = session.unwrap();
        assert_eq!(session.prompt("delegate").await.unwrap(), "root done");
        let id = session.id();
        shutdown_session(session).await;

        // Owner input runs the retained child, whose answer reaches the idle root.
        let responses = [answer("child resumed"), answer("root again")];
        let provider = scripted_provider(&requests, responses);
        let harness = build(provider, "Changed.").await.unwrap();
        let resumed = harness.resume_session(id).await.unwrap();
        // The root answered, so continuing only opens the session: it sends the
        // root no input that could carry the mode change first.
        let continued = continue_turn_with(&resumed, Selection::default()).await;
        assert!(continued.unwrap().answer.is_none());
        // A later commit beside the journaled child leaves its activity alone.
        let last = resumed
            .runtime
            .store
            .records()
            .last()
            .unwrap()
            .timestamp_millis;
        crate::tests::past(last).await;
        let mut updates = resumed.store().observe().updates;
        resumed.rename(Some("renamed".into())).await.unwrap();
        let child = resumed.root.child(1);
        while let Ok(event) = updates.try_recv() {
            assert!(!matches!(event.event, RuntimeEvent::Activity { agent, .. } if agent == child));
        }
        let input = json!({"job": "worker", "send": "more"});
        let executor = resumed.runtime.executor();
        executor
            .run_host(&resumed.root, "control", input)
            .await
            .unwrap();
        let answered = move |records: &[Arc<skyhook_display::session::EventRecord>]| {
            let answers = records.iter().filter(|record| {
                matches!(
                    &record.event,
                    SessionEvent::MessageCommitted {
                        message: Message::Assistant(_),
                    }
                )
            });
            (answers.count() == 3).then_some(())
        };
        let answered =
            crate::session::tests::on_records(&resumed.runtime.store, &resumed.root, answered);
        bounded(resumed.runtime.store.until(answered))
            .await
            .unwrap();
        let records = resumed.runtime.store.records();
        let changed = (records.iter())
            .position(|record| matches!(record.event, SessionEvent::ModeChanged { .. }))
            .unwrap();
        let (change, delivery) = (&records[changed], &records[changed + 1]);
        let SessionEvent::ModeChanged { mode, .. } = &change.event else {
            unreachable!()
        };
        assert_eq!(mode.definition, Some(edition(&look("Changed."))));
        let SessionEvent::MessageCommitted {
            message: Message::User(parts),
        } = &delivery.event
        else {
            panic!("the delivery follows its mode change: {:?}", delivery.event);
        };
        assert_matches!(parts[..], [UserPart::JobEvents { .. }]);
        // One commit dates every entry it journals alike.
        assert_eq!(change.timestamp_millis, delivery.timestamp_millis);
        let captured = requests.lock().unwrap().clone();
        let last = captured.last().unwrap();
        assert!(last.system[0].text.contains("Changed."));
        let child = captured
            .iter()
            .rev()
            .find(|request| request.context_id == ContextId::from(&child))
            .expect("the child made a request after the restart");
        let history = serde_json::to_string(&child.context).unwrap();
        assert!(history.contains("work") && history.contains("child done"));
        assert!(history.contains("Owner input"));
        shutdown_session(resumed).await;
    }

    /// Reopened, every child is parked. `continue` restarts a failed grandchild,
    /// which starts its loop and that of the completed child it delivers to in
    /// one change: the child takes the delivery on its own history, and both
    /// park again once nothing is left.
    #[tokio::test]
    async fn continue_starts_a_restarted_grandchild_with_the_parked_child_it_delivers_to() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let requests = Requests::default();
        let steps = [
            Step::new(response(vec![delegation("child", 1)])),
            Step::new(response(vec![delegation("grandchild", 0)])),
            Step::fail(skyhook_display::provider::ProviderErrorKind::Protocol.error("not retried")),
            Step::new(answer("child gave up")),
            Step::new(answer("root done")),
        ];
        let provider = Script::new(steps, &requests);
        let harness = test_harness(root.path(), &sessions, provider).await;
        let session = harness.new_session(new_id()).await.unwrap();
        assert_eq!(session.prompt("delegate").await.unwrap(), "root done");
        let id = session.id();
        shutdown_session(session).await;

        let steps = ["grandchild recovered", "child again"];
        let provider = Script::new(steps.map(|text| Step::new(answer(text))), &requests);
        let harness = test_harness(root.path(), &sessions, provider.clone()).await;
        let resumed = harness.resume_session(id).await.unwrap();
        let (child, grandchild) = (resumed.root.child(1), resumed.root.child(1).child(1));
        let parked = |agent: &AgentId| {
            let found = resumed
                .runtime
                .store
                .read(|state| agents::child_loop(state, agent));
            matches!(found, agents::ChildLoop::Parked(..))
        };
        assert!(parked(&child) && parked(&grandchild));
        let continued = bounded(continue_turn_with(&resumed, Selection::default())).await;
        assert_eq!(continued.unwrap().children_resumed, 1);
        provider.request(1).await;
        let captured = requests.lock().unwrap().clone();
        let [.., recovered, delivered] = &captured[..] else {
            panic!("two requests after the restart");
        };
        assert_eq!(recovered.context_id, ContextId::from(&grandchild));
        assert_eq!(delivered.context_id, ContextId::from(&child));
        let history = rendered(delivered);
        assert!(history.contains("child gave up") && history.contains("grandchild recovered"));
        until_parked(&resumed, &grandchild).await;
        until_parked(&resumed, &child).await;
        shutdown_session(resumed).await;
    }

    /// A session reopened on a root that is gone is read and never runs again: whatever
    /// would run it is refused with the host's reason, and nothing is journaled.
    #[tokio::test]
    async fn a_session_whose_root_is_gone_refuses_whatever_would_run_it() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let provider = scripted_provider(&Requests::default(), [answer("done")]);
        let harness = test_harness(root.path(), &sessions, provider).await;
        let session = harness.new_session(new_id()).await.unwrap();
        session.prompt("start").await.unwrap();
        let id = session.id();
        shutdown_session(session).await;
        let gone = crate::remote::tests::Said("its machine was deleted".into()).into();
        let provider = scripted_provider(&Requests::default(), []);
        let config = test_config_as(host(), Root::Gone(gone), &sessions, provider, false);
        let harness = Harness::new(config).await.unwrap();
        let resumed = harness.resume_session(id).await.unwrap();
        let before = resumed.store().applied();
        let queued = vec![Queued {
            text: "queued".into(),
            ..Default::default()
        }];
        let refused = [
            resumed.prompt("again").await.map(drop),
            continue_turn(&resumed).await.map(drop),
            crate::agent::tests::enqueue_at(&resumed, queued, skyhook_display::agent::Seen::At(0))
                .await
                .map(drop),
            resumed.rename(Some("renamed".into())).await,
            (resumed.record_status(resumed.root.clone(), "noted".into())).await,
        ];
        for refused in refused {
            let refused = refused.unwrap_err().to_string();
            assert!(refused.contains("its machine was deleted"), "{refused}");
        }
        assert_eq!(resumed.store().applied(), before);
        shutdown_session(resumed).await;
    }

    /// A host template's edition is the text it rendered for the root: reopened where it
    /// renders otherwise, the mode has changed; where it renders the same, nothing has.
    /// Where it no longer renders, the session opens warning of it, and running the root in
    /// it fails.
    #[tokio::test]
    async fn a_template_mode_drifts_when_it_renders_otherwise() {
        use crate::{
            config::mode::Instructions,
            prompts::{Prompts, Source, Templates},
        };
        use skyhook_display::config::mode::Mode;
        use skyhook_display::tool::policy::Capability;
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let build = |look| {
            let sources = [
                ("host/persona.md", Source::Template("Persona.")),
                ("host/look.md", Source::Template(look)),
            ];
            let templates = Templates::with(sources, &[], &[]).unwrap();
            let persona = "host/persona.md".parse().unwrap();
            let prompts = Prompts::host(&templates, persona);
            let look = Mode {
                capabilities: listed(&[Capability::Read]),
                instructions: Some(Instructions::Template("host/look.md".parse().unwrap())),
                hint: None,
                description: None,
            };
            let provider = scripted_provider(&Requests::default(), [answer("done")]);
            Harness::new(HarnessConfig {
                modes: Modes::of([(mode_name("look"), look)].into(), mode_name("look")),
                prompts,
                ..test_config(root.path(), &sessions, provider, false)
            })
        };
        let session = build("Live.")
            .await
            .unwrap()
            .new_session(new_id())
            .await
            .unwrap();
        session.prompt("start").await.unwrap();
        let id = session.id();
        shutdown_session(session).await;
        for (look, changed) in [("Live.", false), ("Quiet.", true)] {
            let resumed = build(look).await.unwrap().resume_session(id).await.unwrap();
            let warnings = resumed.store().observe().snapshot.warnings.join("\n");
            assert_eq!(
                warnings.contains("changed mode `look`"),
                changed,
                "{warnings}"
            );
            assert_eq!(resumed.changes_mode(&mode_name("look")), changed);
            shutdown_session(resumed).await;
        }
        let resumed = build("").await.unwrap().resume_session(id).await.unwrap();
        let warnings = resumed.store().observe().snapshot.warnings.join("\n");
        assert!(
            warnings.contains("Mode `look`") && warnings.contains("renders blank"),
            "{warnings}"
        );
        let run = resumed.prompt("again").await;
        assert_matches!(run, Err(HarnessError::Prompt(_)));
        shutdown_session(resumed).await;
    }

    /// A session whose turn in `look` ended as `last` says, reopened to answer
    /// `replies` after the configuration redefined `look`.
    async fn reopened_in_a_redefined_mode<const N: usize>(
        root: &Path,
        sessions: &Path,
        last: Step,
        replies: [Step; N],
    ) -> SessionHandle {
        use skyhook_display::config::mode::Mode;
        use skyhook_display::tool::policy::Capability;
        let requests = Requests::default();
        let build = |provider, instructions: &str| {
            let look = Mode {
                capabilities: listed(&[Capability::Read]),
                instructions: Some(instructions.parse().unwrap()),
                hint: None,
                description: None,
            };
            let modes = [(mode_name("look"), look)].into_iter().collect();
            Harness::new(HarnessConfig {
                modes: Modes::of(modes, mode_name("look")),
                ..test_config(root, sessions, provider, false)
            })
        };
        let provider = Script::new([last], &requests);
        let session = build(provider, "Look.")
            .await
            .unwrap()
            .new_session(new_id())
            .await;
        let session = session.unwrap();
        let _ = session.prompt("start").await;
        let id = session.id();
        shutdown_session(session).await;
        let provider = Script::new(replies, &requests);
        let resumed = build(provider, "Changed.")
            .await
            .unwrap()
            .resume_session(id)
            .await;
        let resumed = resumed.unwrap();
        let warnings = resumed.store().observe().snapshot.warnings.join("\n");
        assert!(warnings.contains("changed mode `look`"), "{warnings}");
        resumed.running().await.unwrap();
        assert!(resumed.changes_mode(&mode_name("look")));
        resumed
    }

    /// While a script's mode change commits, a reopened root whose turn failed
    /// stays parked, so a `continue` issued then still resumes that turn.
    #[tokio::test]
    async fn a_continue_during_a_scripts_mode_change_resumes_the_parked_turn() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let rejected =
            skyhook_display::provider::ProviderErrorKind::InvalidRequest.error("rejected");
        let replies = [Step::new(answer("continued"))];
        let resumed =
            reopened_in_a_redefined_mode(root.path(), &sessions, Step::fail(rejected), replies)
                .await;
        let changed: fn(&SessionEvent) -> bool =
            |event| matches!(event, SessionEvent::ModeChanged { .. });
        // Queued behind the change: it finds the root still parked.
        let continuing = resumed.clone();
        let continued = on_commit(
            &resumed.runtime.store,
            &resumed.root,
            changed,
            move || async move { continue_turn_with(&continuing, Selection::default()).await },
        );
        let continued = continued.await;
        let script = tokio::spawn({
            let resumed = resumed.clone();
            async move { resumed.run_script("return 1;").await }
        });
        let continued = bounded(continued).await.unwrap();
        assert_eq!(continued.answer.as_deref(), Some("continued"));
        bounded(script).await.unwrap().unwrap();
        let records = resumed.runtime.store.records();
        assert_eq!(count!(&records, SessionEvent::ModeChanged { .. }), 1);
        shutdown_session(resumed).await;
    }

    /// How a process was killed while a foreground child worked.
    #[derive(Clone, Copy, Debug)]
    enum Crash {
        /// With the root's call to it open.
        Unanswered,
        /// With the root's call answered as interrupted while the child, restarted,
        /// went on: the answer never let go of it.
        Answered,
        /// With the host's script that called it running.
        HostCalled,
    }

    /// A process killed while a foreground child works leaves its call waiting.
    /// Nothing waits across a restart: resume answers an open call with the
    /// child's released job, not a failure, and lets go of a child an agent
    /// launched, which retry restarts. One a script launched that the crash ended
    /// waits for input, which restarts it for the root. Either way its answer
    /// reaches the root as an event.
    #[tokio::test]
    async fn retry_after_a_crash_delivers_a_retained_foreground_childs_answer() {
        for crash in [Crash::Unanswered, Crash::Answered, Crash::HostCalled] {
            crash_then_retry(crash).await;
        }
    }

    async fn crash_then_retry(crash: Crash) {
        let Answered {
            root,
            sessions,
            requests,
            harness: _answered,
            store,
            agent: root_agent,
            id,
            ..
        } = answered_then_reopened().await;
        // What a process killed while its foreground child worked leaves behind.
        let running = |job, role, called| left_running(&root_agent, job, role, called, root.path());
        let script = skyhook_base::job::JobId::new(1).unwrap();
        let (job, parent, origin) = match crash {
            Crash::HostCalled => {
                let host = running(script, JobRole::Script, (None, None));
                store.append_all(host).await.unwrap();
                (
                    skyhook_base::job::JobId::new(2).unwrap(),
                    Some(script),
                    None,
                )
            }
            Crash::Unanswered | Crash::Answered => {
                let call = ToolCall::new("delegate", "agent", json!({"prompt": "work"})).unwrap();
                let call = AssistantItem::tool_call("delegate", 0, call);
                let message = SessionEvent::MessageCommitted {
                    message: Message::Assistant(vec![call]),
                };
                let launch = store.append(root_agent.clone(), message).await.unwrap();
                let origin = skyhook_display::session::ModelCallOrigin {
                    message: launch.sequence.message(),
                    call_id: "delegate".into(),
                };
                (
                    skyhook_base::job::JobId::new(1).unwrap(),
                    None,
                    Some(origin),
                )
            }
        };
        let agent = running(job, JobRole::Agent, (parent, origin));
        store.append_all(agent).await.unwrap();
        let location =
            skyhook_tools::target::ExecutionLocation::root(crate::tests::text(root.path()));
        let started = crate::session::tests::child_started(Some(job), location);
        store.append(root_agent.child(1), started).await.unwrap();
        let read = skyhook_base::job::JobId::new(3).unwrap();
        if let Crash::HostCalled = crash {
            store
                .append_all(running(read, Tool, (None, None)))
                .await
                .unwrap();
            store
                .append(root_agent.clone(), completed(read))
                .await
                .unwrap();
        }
        if let Crash::Answered = crash {
            let result = skyhook_display::provider::protocol::ToolResult {
                call_id: "delegate".into(),
                name: "agent".into(),
                result: json!({"error": "interrupted"}),
                images: Vec::new(),
                is_error: true,
            };
            let events = vec![
                (
                    root_agent.clone(),
                    SessionEvent::JobFinished {
                        job,
                        state: skyhook_display::job::JobEnd::Interrupted,
                        diagnostic: Some(crate::tool::ToolError::interrupted().diagnostic()),
                        images: Vec::new(),
                        outcome: None,
                    },
                ),
                (
                    root_agent.clone(),
                    SessionEvent::MessageCommitted {
                        message: Message::Tool(result),
                    },
                ),
                (
                    root_agent.clone(),
                    SessionEvent::JobStateChanged {
                        job,
                        state: skyhook_display::job::JobTransition::Running,
                    },
                ),
            ];
            store.append_all(events).await.unwrap();
        }
        drop(store);

        // Steps serve requests in arrival order; the root's continuation and the
        // restarted child race, so every answer reads the same.
        let steps = [(); 3].map(|()| Step::new(answer("recovered")));
        let provider = Script::new(steps, &requests);
        let harness = test_harness(root.path(), &sessions, provider).await;
        let resumed = harness.resume_session(id).await.unwrap();
        resumed.running().await.unwrap();
        if let Crash::Unanswered = crash {
            let records = resumed.runtime.store.records();
            let answers = events!(&records,
                SessionEvent::MessageCommitted { message: Message::Tool(result) } => result.clone());
            let [answer] = &answers[..] else {
                panic!("one delegation answered once: {answers:?}");
            };
            assert!(!answer.is_error, "{answer:?}");
            assert_eq!(answer.result["id"], json!(job));
            assert_eq!(answer.result["state"], "interrupted");
            let state = resumed.store().observe().snapshot.jobs[&job].state;
            assert_eq!(state, skyhook_display::job::JobState::Interrupted);
        }
        // A child the host's script launched reports to nobody once the crash
        // ended that script; any other is let go to report to the root.
        let released = !matches!(crash, Crash::HostCalled);
        assert_eq!(
            resumed.runtime.jobs.is_background(job).await.unwrap(),
            released
        );
        // What the host never read, cut short or not, reports to the root as well.
        for unread in parent.into_iter().chain(parent.map(|_| read)) {
            assert!(resumed.runtime.jobs.is_background(unread).await.unwrap());
        }
        bounded(continue_turn(&resumed)).await.unwrap();
        if let Crash::HostCalled = crash {
            let left = resumed.runtime.jobs.snapshot(job).await.unwrap();
            let interrupted = skyhook_display::job::JobState::Interrupted;
            assert_eq!((left.state, left.resumable), (interrupted, true));
            resumed
                .runtime
                .jobs
                .send(job, json!("go on"))
                .await
                .unwrap();
        }
        // The child's answer reaches the root as a job event, which the root answers.
        let owner = resumed.root.clone();
        let reports = move |events: &[skyhook_display::session::JobEvent]| {
            events.iter().any(|event| event.job() == Some(job))
        };
        let answered = move |records: &[Arc<skyhook_display::session::EventRecord>]| {
            let mut messages = (records.iter()).filter_map(|record| match &record.event {
                SessionEvent::MessageCommitted { message } => Some(message),
                _ => None,
            });
            messages.position(|message| {
                let Message::User(parts) = message else {
                    return false;
                };
                (parts.iter())
                    .any(|part| matches!(part, UserPart::JobEvents { events } if reports(events)))
            })?;
            messages
                .any(|message| matches!(message, Message::Assistant(_)))
                .then_some(())
        };
        let answered = crate::session::tests::on_records(&resumed.runtime.store, &owner, answered);
        bounded(resumed.runtime.store.until(answered))
            .await
            .unwrap();
        let delivered = requests.lock().unwrap().iter().any(|request| {
            let history = rendered(request);
            history.contains("job_events") && history.contains("recovered")
        });
        assert!(delivered);
        let records = resumed.runtime.store.records();
        assert_eq!(count!(&records, SessionEvent::AgentStarted { .. }), 2);
        shutdown_session(resumed).await;
    }

    #[tokio::test]
    async fn compaction_resume_restores_todos_and_the_first_provider_request() {
        let root = tempfile::tempdir().unwrap();
        let requests = Requests::default();
        let reconciled = vec![
            todo("Inspect queue", TodoStatus::Completed),
            todo("Verify queue fix", TodoStatus::Pending),
        ];
        let mut summary = summary_json();
        summary["todo_reconciliation"] = json!(["Inspection finished"]);
        summary["todos"] = json!(reconciled);
        let mut completed = answer("checkpoint installed");
        let usage = usage(48_000, 2_000, 3_914);
        completed.insert(completed.len() - 1, ResponseEvent::Usage(usage));
        let summary = answer(summary.to_string());
        let responses = [
            completed,
            summary,
            answer("checkpoint used"),
            answer("resumed"),
        ];
        let provider = scripted_provider(&requests, responses);
        let profile = ModelProfile {
            max_context: crate::tests::limit(64_000),
            ..crate::tests::profile("test", false)
        };
        let config = serving(root.path(), provider, [("test", profile)]);
        let harness = Harness::new(config).await.unwrap();
        let session = harness.new_session(new_id()).await.unwrap();
        let todos = &session.runtime.store;
        let root_todos = vec![todo("Inspect queue", TodoStatus::InProgress)];
        todos
            .replace_todos(&session.root, root_todos)
            .await
            .unwrap();
        let child = start_child(&session, 1, None).await;
        let child_todos = vec![todo("Independent child work", TodoStatus::InProgress)];
        todos
            .replace_todos(&child, child_todos.clone())
            .await
            .unwrap();
        // Exceed the retention tail; only the high-usage response triggers the checkpoint.
        let history = AssistantItem::text("history", 0, "research ".repeat(40_000));
        let history = Message::Assistant(vec![history]);
        session
            .runtime
            .commit(&session.root, history)
            .await
            .unwrap();
        let answer = session.prompt("Compact this investigation.").await.unwrap();
        assert_eq!(answer, "checkpoint installed");
        // The answer's compaction runs before the next turn's first request.
        let next = session.prompt("Keep going.").await.unwrap();
        assert_eq!(next, "checkpoint used");
        let records = session.runtime.store.records();
        let checkpoints =
            events!(records, SessionEvent::Compaction { checkpoint } => checkpoint.clone());
        let checkpoint = checkpoints.into_iter().next().unwrap();
        let prior_request = {
            let captured = requests.lock().unwrap();
            assert_eq!(captured.len(), 3);
            captured[0].clone()
        };
        let id = session.id();
        shutdown_session(session).await;

        let resumed = harness.resume_session(id).await.unwrap();
        let todos = &resumed.runtime.store;
        let found = todos.inspect_todos(&resumed.root);
        assert_eq!(found, reconciled);
        let found = todos.inspect_todos(&child);
        assert_eq!(found, child_todos);
        assert_eq!(resumed.prompt("Continue.").await.unwrap(), "resumed");
        {
            let captured = requests.lock().unwrap();
            assert_eq!(captured.len(), 4, "exactly one resumed provider invocation");
            let first = &captured[3];
            let persisted = skyhook_display::provider::protocol::StateLifetime::Persisted;
            let opening = checkpoint.message.entry(persisted);
            assert_eq!(first.context.first(), Some(&opening));
            assert_eq!(first.system, prior_request.system);
            assert_eq!(first.tools, prior_request.tools);
            assert_eq!(first.model, prior_request.model);
            // do not leak the summary schema
            assert!(first.response_schema.is_none());
            let runtime = request_runtime_state(first);
            // A status vector addresses the entire list in this order, even after resume.
            assert!(
                runtime.find("Inspect queue").unwrap() < runtime.find("Verify queue fix").unwrap()
            );
            assert!(runtime.contains("completed") && runtime.contains("pending"));
        }
        shutdown_session(resumed).await;
    }

    /// A reopened session asks no model for what was delivered as it closed: the
    /// delivery stays pending, the root reads as interrupted, and continuing
    /// carries the delivery in its request. A batch refused in the meantime parks
    /// the root on its failure, which reopening keeps while the delivery waits;
    /// with nothing else to continue, the reopened root, its batch gone, is idle.
    #[tokio::test]
    async fn reopening_parks_the_root_on_a_pending_delivery_for_continue() {
        let requests = Requests::default();
        let provider = scripted_provider(&requests, [answer("first"), answer("second")]);
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, provider).await;
        let session = harness.new_session(new_id()).await.unwrap();
        assert_eq!(session.prompt("hello").await.unwrap(), "first");
        let arguments = json!({"source": "return await receive();", "bg": true});
        let executor = session.runtime.executor();
        let launched = executor.execute(session.root.clone(), "script", arguments, None);
        let job = launched.await.unwrap().job;
        until(&session, job, |job| job.state == JobState::Running).await;
        let id = session.id();
        shutdown_session(session).await;
        let resumed = harness.resume_session(id).await.unwrap();
        resumed.running().await.unwrap();
        assert!(pending(&resumed, &resumed.root));
        assert_eq!(turn(&resumed, &resumed.root), INTERRUPTED);
        let activity = resumed.store().observe().snapshot.activity;
        assert!(activity[&resumed.root].state.is_retryable());
        let held = Turn::Parked(TurnFailure::from(&HarnessError::ImageLimit));
        let resumed = refuse_and_reopen(&harness, resumed, held.clone()).await;
        assert_eq!(turn(&resumed, &resumed.root), held);
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert_eq!(continue_turn(&resumed).await.unwrap(), "second");
        let carried = rendered(&requests.lock().unwrap()[1].request);
        assert!(carried.contains(&job.to_string()), "{carried}");
        // Live, the root holds the refused batch for continue; reopened, it is gone.
        let resumed = refuse_and_reopen(&harness, resumed, held).await;
        assert_eq!(turn(&resumed, &resumed.root), Turn::Idle);
        assert_eq!(continue_turn(&resumed).await.unwrap(), "");
        assert_eq!(requests.lock().unwrap().len(), 2);
        shutdown_session(resumed).await;
    }

    /// Queue a batch the session refuses, wait for `session`'s root to rest at
    /// `rests`, then close and reopen it.
    async fn refuse_and_reopen(
        harness: &Harness,
        session: SessionHandle,
        rests: Turn,
    ) -> SessionHandle {
        let refused = Queued {
            text: "oversized".into(),
            attachments: crate::tests::over_limit_images().await,
            ..Queued::default()
        };
        let failed = |session: &SessionHandle| {
            count!(
                &session.runtime.store.records(),
                SessionEvent::AgentFailed { .. }
            )
        };
        let before = failed(&session);
        let seen = session.store().revision();
        crate::agent::tests::enqueue_at(
            &session,
            vec![refused],
            skyhook_display::agent::Seen::At(seen),
        )
        .await
        .unwrap();
        let (key, root) = (Key::Agent(session.root.clone()), session.root.clone());
        found(&session, [key], move |state| {
            (state.agents.get(&root)?.turn == rests).then_some(())
        })
        .await;
        assert_eq!(failed(&session), before + 1);
        let id = session.id();
        shutdown_session(session).await;
        let resumed = harness.resume_session(id).await.unwrap();
        resumed.running().await.unwrap();
        resumed
    }

    /// A product whose set-up of a reopened session is counted, held at `gate`, fails
    /// once where `fails` says, and otherwise journals a status as its last step, from a
    /// task of its own.
    struct SetUp {
        fails: std::sync::atomic::AtomicBool,
        runs: std::sync::atomic::AtomicUsize,
        entered: tokio::sync::Notify,
        gate: tokio::sync::Semaphore,
    }

    impl crate::product::SessionExtension for SetUp {
        fn opened<'a>(
            &'a self,
            session: &'a SessionHandle,
            context: crate::product::SessionContext<'a>,
        ) -> crate::product::HookFuture<'a, ()> {
            use std::sync::atomic::Ordering::SeqCst;
            Box::pin(async move {
                if let crate::product::Opening::Resume(_) = context.opening {
                    self.runs.fetch_add(1, SeqCst);
                    self.entered.notify_one();
                    self.gate.acquire().await.unwrap().forget();
                    if self.fails.swap(false, SeqCst) {
                        return Err("set-up failed".into());
                    }
                    let (session, root) = (session.clone(), session.root_agent().clone());
                    let journaled =
                        async move { session.record_status(root, "set up".into()).await };
                    tokio::spawn(journaled).await.unwrap()?;
                }
                Ok(())
            })
        }
    }

    /// A reopened session's product sets it up as the last step of its activation,
    /// journaling through the handle it is given from another task as it does: another
    /// call made meanwhile does its work only once the set-up has ended; and a set-up
    /// that failed, which refuses the call that activated the session, is run again by
    /// the next call.
    #[tokio::test]
    async fn a_reopened_session_is_set_up_before_any_work_and_again_after_a_failure() {
        use std::sync::atomic::Ordering::SeqCst;
        for fails in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let sessions = root.path().join("sessions");
            let provider = scripted_provider(&Requests::default(), [answer("first")]);
            let extension = Arc::new(SetUp {
                fails: fails.into(),
                runs: Default::default(),
                entered: tokio::sync::Notify::new(),
                gate: tokio::sync::Semaphore::new(usize::from(fails) << 8),
            });
            let harness = Harness::new(HarnessConfig {
                extension: extension.clone(),
                ..test_config(root.path(), &sessions, provider, false)
            });
            let harness = harness.await.unwrap();
            let session = harness.new_session(new_id()).await.unwrap();
            let id = session.id();
            shutdown_session(session).await;
            let resumed = harness.resume_session(id).await.unwrap();
            if fails {
                let first = resumed.set_title("first".into()).await;
                assert!(matches!(first, Err(HarnessError::SetUp(_))), "{first:?}");
                bounded(resumed.set_title("second".into())).await.unwrap();
                assert_eq!(extension.runs.load(SeqCst), 2);
            } else {
                let activating = tokio::spawn({
                    let resumed = resumed.clone();
                    async move { resumed.set_title("first".into()).await }
                });
                bounded(extension.entered.notified()).await;
                let (store, caller) = (resumed.store().clone(), resumed.clone());
                let second = caller.record_status(resumed.root_agent().clone(), "worked".into());
                let mut second = std::pin::pin!(second);
                // Each poll queues the call's next step on the session's core, which a
                // change queued behind it waits out: its second is its wait or its work.
                for _ in 0..2 {
                    let poll = |cx: &mut std::task::Context<'_>| {
                        std::task::Poll::Ready(second.as_mut().poll(cx))
                    };
                    assert!(std::future::poll_fn(poll).await.is_pending());
                    store.live(|_| ()).await;
                }
                extension.gate.add_permits(1);
                bounded(activating).await.unwrap().unwrap();
                bounded(second).await.unwrap();
                let records = store.records();
                let at = |said: &str| {
                    let status = |event: &SessionEvent| matches!(event, SessionEvent::Status { message } if message == said);
                    records
                        .iter()
                        .position(|record| status(&record.event))
                        .unwrap()
                };
                assert!(at("set up") < at("worked"), "work before the set-up ended");
            }
            shutdown_session(resumed).await;
        }
    }
}
