//! Public session submission, inspection, and shutdown API.

use super::{
    AgentCommand, Answer, ContinueOutcome, Flow, Harness, HarnessError, Open, RequestCompletion,
    Selection, SessionHandle, SessionRuntime, Submitted, Turn,
};
use crate::config::mode::Instructions;
use crate::job::{CancellationToken, JobManager};
use crate::session::{Command, CoreState, Key, Plan, SessionError, SessionStore, Wait};
use crate::tool::catalog::InvocationKind;
use crate::tool::executor::{CreatedInvocation, ToolExecutor};
use crate::tool::{ToolError, ToolOutput};
use serde_json::json;
use skyhook_base::job::JobId;
use skyhook_display::FirstMessage;
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::config::mode::{Mode, ModeName};
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::session::{SessionEvent, TitleSource};
use skyhook_display::tool::policy::CapabilitySet;
use std::sync::Arc;
use tokio::sync::oneshot;

impl Harness {
    /// A new session, kept as `id`.
    pub async fn new_session(&self, id: SessionId) -> Result<SessionHandle, HarnessError> {
        self.started(id, None).await
    }

    /// A new session, kept as `id`, its root started holding `message`, stopped short of
    /// an answer until the first turn this gives back with it begins.
    pub(crate) async fn new_session_holding(
        &self,
        id: SessionId,
        message: FirstMessage,
    ) -> Result<(SessionHandle, FirstTurn), HarnessError> {
        let session = self.started(id, Some(message)).await?;
        Ok((session.clone(), FirstTurn(session)))
    }

    async fn started(
        &self,
        id: SessionId,
        message: Option<FirstMessage>,
    ) -> Result<SessionHandle, HarnessError> {
        let inner = &self.inner;
        let (host, schema) = (inner.host.clone(), inner.schema);
        let store = SessionStore::create(&inner.sessions, id, host, schema).await?;
        let jobs = inner.jobs(store.clone());
        let open = Arc::new(Open(store.clone(), jobs.supervisor().clone()));
        let runtime = SessionRuntime::build(self.inner.clone(), store, jobs).await?;
        runtime
            .start_root(runtime.new_root().await?, message, open)
            .await
    }
}
/// The first turn of a session opened holding its first message, which runs once.
pub(crate) struct FirstTurn(SessionHandle);

impl FirstTurn {
    /// Run the root's first turn on the message the session was created holding: the
    /// root is busy from this step, as a `continue` makes it, so its viewers observe the
    /// turn running from here until it ends, and an interrupt before its loop takes it up
    /// parks it interrupted. What goes wrong from here fails that turn, which `continue`
    /// tries again on the same message.
    pub(crate) async fn begin(self) {
        let root = self.0.root.clone();
        let begin = move |state: &mut CoreState| begin_first(state, &root);
        self.0.runtime.store.live(begin).await;
    }
}

/// Make `root` busy with its first turn, which it takes up next.
fn begin_first(state: &mut CoreState, root: &AgentId) {
    if let Some(facts) = state.agents.get_mut(root) {
        drop(facts.set_turn(Turn::Busy));
        state.agents.begin(root, None);
    }
}

/// A host's script the session has taken on: its job exists, and [`end`](Self::end)
/// runs it.
pub(crate) struct StartedScript {
    session: SessionHandle,
    executor: ToolExecutor,
    created: CreatedInvocation,
}

impl StartedScript {
    pub(crate) fn job(&self) -> JobId {
        self.created.job()
    }

    pub(crate) async fn end(self) -> Result<ToolOutput, HarnessError> {
        let ran = self.executor.run(self.created).await;
        let ran = ran.map(|result| result.output);
        (self.session).outcome(ran.map_err(|error| self.session.refused(error)))
    }
}

impl SessionHandle {
    pub fn id(&self) -> SessionId {
        self.root.session()
    }

    pub fn host(&self) -> &skyhook_display::identity::HostName {
        self.store().host()
    }

    pub fn root_agent(&self) -> &AgentId {
        &self.root
    }

    /// Where the session's root works, as the root resolved it, once it is reached: a
    /// new session's was as it was created.
    pub(crate) async fn workspace(&self) -> Result<skyhook_base::path::TargetPath, HarnessError> {
        let tools = self.runtime.tools().await?;
        Ok(tools.executor.root_location().workspace.clone())
    }

    /// The root's files, handed for the root agent: what a viewer reads of them and saves
    /// to them.
    pub(crate) fn root_files(&self) -> crate::tool::RootFiles {
        self.runtime.router.root_files(&self.root)
    }

    /// An edit, unlike a read, first activates a viewed session.
    pub(crate) async fn editing(&self) -> Result<crate::tool::RootFiles, HarnessError> {
        self.running().await?;
        Ok(self.root_files())
    }

    /// Save what `content` reads at `path` as
    /// [`RootFiles::save`](crate::tool::RootFiles::save) does, once the session runs: what
    /// it journals, its root agent's next request tells it of.
    pub(crate) async fn save(
        &self,
        path: skyhook_base::path::TargetPath,
        content: impl tokio::io::AsyncRead + Send + 'static,
        expected: Option<skyhook_base::files::Expected>,
    ) -> Result<
        skyhook_worker::op::Answer<(), skyhook_base::failure::Failure, crate::tool::Unviewed>,
        HarnessError,
    > {
        Ok(self.editing().await?.save(path, content, expected).await?)
    }

    /// The session's journal: its observation, and its history, read in pages after
    /// observing.
    pub fn store(&self) -> &SessionStore {
        &self.runtime.store
    }

    /// The session's jobs, which a host reads in pages or by id.
    pub fn jobs(&self) -> &JobManager {
        &self.runtime.jobs
    }

    /// Every mode a message may send the root in, in configured order, with the
    /// grants it would receive under this session's ceiling and remaining depth.
    pub(crate) fn modes(
        &self,
    ) -> impl Iterator<Item = (&ModeName, &Mode<Instructions>, CapabilitySet)> {
        let runtime = &self.runtime;
        let depth = runtime
            .store
            .read(|state| Some(runtime.granted(state, &self.root)?.0));
        runtime
            .harness
            .modes
            .root_modes()
            .filter_map(move |(name, mode)| {
                Some((name, mode, mode.grants(&runtime.capabilities, depth?)))
            })
    }

    /// Whether sending the root agent's next message in `mode` changes what it runs:
    /// another mode, a configured redefinition of its own, or different grants. An
    /// unknown mode counts as a change, which sending it would refuse.
    pub(crate) fn changes_mode(&self, mode: &ModeName) -> bool {
        let facts = self.runtime.router.root().known_facts();
        let change = self.runtime.store.read(|state| {
            self.runtime
                .mode_change(state, &self.root, Some(mode), facts)
        });
        !matches!(change, Ok(None))
    }

    /// What `agent` holds now: its journaled capabilities, narrowed by the live
    /// capability ceiling and depth limit.
    pub(crate) fn agent_capabilities(&self, agent: &AgentId) -> Option<CapabilitySet> {
        let runtime = &self.runtime;
        runtime
            .store
            .read(|state| Some(runtime.granted(state, agent)?.1))
    }

    /// Name a session that has neither a title nor a first prompt to take one
    /// from, as a script it starts with; any other keeps its title.
    pub async fn set_title(&self, title: String) -> Result<(), HarnessError> {
        self.running().await?;
        let root = self.root.clone();
        let plan = move |state: &crate::session::CoreState| {
            let source = TitleSource::Prompt;
            let titled =
                (!state.titled()).then(|| (root, SessionEvent::TitleSet { title, source }));
            let entries = titled.into_iter().collect();
            Ok::<_, SessionError>(Plan::journal(entries))
        };
        Ok(self.runtime.store.commit(Command::Journal, plan).await?)
    }

    /// Give the session the user's title, or with `None` return it to its
    /// automatic title.
    pub async fn rename(&self, title: Option<String>) -> Result<(), HarnessError> {
        self.running().await?;
        let event = match title {
            Some(title) => SessionEvent::TitleSet {
                title,
                source: TitleSource::User,
            },
            None => SessionEvent::TitleCleared,
        };
        self.runtime.store.append(self.root.clone(), event).await?;
        Ok(())
    }

    /// Persist a host-facing status without adding it to the agent's model context.
    pub async fn record_status(&self, agent: AgentId, message: String) -> Result<(), HarnessError> {
        self.running().await?;
        self.runtime
            .store
            .append(agent, SessionEvent::Status { message })
            .await?;
        Ok(())
    }

    /// Inspect output and hydrate eligible automatic capture text: a running
    /// job's from each capture's last page. Host inspection is not bound to any
    /// turn: interrupting the agent never aborts a page the host is reading.
    /// What the root holds of a job's output that ran there is read as a viewer reads
    /// the root.
    /// What `query` reads of a job's output, as a viewer reads it through `reach`.
    pub(crate) async fn inspect_output_with_captures(
        &self,
        query: crate::job::JobOutputQuery,
        reach: &crate::job::output::ViewerReach,
    ) -> Result<crate::job::PresentedOutput, crate::tool::ToolError> {
        self.runtime
            .jobs
            .inspect_output_with_captures(
                query,
                CancellationToken::new(),
                &self.runtime.capabilities,
                Some(reach),
            )
            .await
    }

    /// How a viewer's call reaches what the session's root holds of its jobs' output.
    pub(crate) fn viewer_reach(&self) -> crate::job::output::ViewerReach {
        self.runtime.router.viewer_reach()
    }

    pub async fn cancel_job(
        &self,
        job: JobId,
    ) -> Result<skyhook_display::job::JobEnvelope, HarnessError> {
        self.running().await?;
        Ok(self.runtime.jobs.cancel(job).await?)
    }

    pub async fn prompt(&self, text: impl Into<String>) -> Result<String, HarnessError> {
        self.prompt_with_options(text, vec![], Selection::default())
            .await
    }

    /// Continue failed or interrupted work without duplicating its input. Check
    /// the root turn or held batch before restarting any children. A resting root answers
    /// once it takes the continuation; one waiting on its children takes the
    /// selection with the held batch when the wait ends.
    pub(crate) async fn continuation(
        &self,
        options: Selection,
        accepted: Option<super::Accepted>,
    ) -> Result<ContinueOutcome<Answer>, HarnessError> {
        self.outcome(self.continue_with(options, accepted).await)
    }

    async fn continue_with(
        &self,
        options: Selection,
        accepted: Option<super::Accepted>,
    ) -> Result<ContinueOutcome<Answer>, HarnessError> {
        self.resume_work().await?;
        self.running().await?;
        // An immediate resume must not miss children still journaling.
        self.runtime.settle_interrupts().await;
        let (runtime, root) = (self.runtime.clone(), self.root.clone());
        let (taken, answer) = oneshot::channel();
        let restart = move |state: &CoreState| {
            if super::agents::continues(state, &root) {
                runtime.admits_held(state, &root, Some(&options), &[])?;
            }
            let (running, restart) = runtime.jobs.continue_resumable(state);
            Ok::<_, HarnessError>(Plan::new(running, move |state, _| {
                state.agents.set_flow(Flow::Open);
                let resumed = restart(state);
                let mut accepted = accepted;
                let (goes_on, applied) =
                    super::agents::claim_root(state, &root, options, taken, &mut accepted);
                let mut wait_resumed = false;
                // A held wait resumes with its children: busy as they restart. One
                // whose script has ended since it was held is settled instead.
                for agent in state.agents.turned(&Turn::Held) {
                    if state.jobs.orphan(&agent) {
                        super::interrupt::settle_orphan(&runtime.jobs, state, &agent);
                        continue;
                    }
                    let facts = state.agents.get_mut(&agent).expect("listed agents run");
                    facts.set_turn(Turn::Busy);
                    wait_resumed |= agent == root;
                }
                // A resting root still has to admit its input in the driver. A held
                // root resumes in place; only a root continuation counts here.
                if resumed == 0
                    && (wait_resumed || applied)
                    && let Some(accepted) = accepted
                {
                    state.defer(accepted);
                }
                (resumed, goes_on, applied, wait_resumed)
            }))
        };
        let restarted = self.runtime.store.commit(Command::Start, restart);
        let (children_resumed, goes_on, applied, wait_resumed) = restarted.await?;
        let answer = match goes_on {
            true => Some(answer.await.map_err(|_| HarnessError::AgentStopped)??),
            false => None,
        };
        Ok(ContinueOutcome {
            answer,
            children_resumed,
            wait_resumed,
            applied,
        })
    }

    /// Have the root adopt the configuration's current definition of its mode, as
    /// work that runs it but commits no message must before it starts.
    async fn adopt_configured_mode(&self) -> Result<(), HarnessError> {
        if !self.runtime.root_outdated(&self.root) {
            return Ok(());
        }
        self.hand(Selection::default()).await
    }

    /// Hand the root `options`. A model for a root in a turn is chosen for the work
    /// naming none that it takes from then on, answered at once; the root adopts
    /// anything else as it takes it, between turns, answered once it has.
    async fn hand(&self, options: Selection) -> Result<(), HarnessError> {
        let (done, adopted) = oneshot::channel();
        let root = self.root.clone();
        let hand = move |state: &mut CoreState| {
            if !state.agents.between_turns(&root)
                && let Some(choice) = options.model
            {
                state.agents.choose(&root, choice)?;
                return Some(None);
            }
            let command = AgentCommand::Select { options, done };
            state.agents.send(&root, command).then_some(Some(adopted))
        };
        match self.runtime.store.live(hand).await {
            None => Err((self.runtime.store).read(super::refused_input)),
            Some(None) => Ok(()),
            Some(Some(adopted)) => adopted.await.map_err(|_| HarnessError::AgentStopped)?,
        }
    }

    /// Take a JavaScript workflow on as the root's work, through the session's
    /// registered `script` tool: its job exists once this answers, and an interrupt
    /// from then on stops it.
    pub(crate) async fn start_script(
        &self,
        source: impl Into<String>,
    ) -> Result<StartedScript, HarnessError> {
        let source = source.into();
        let start = async {
            self.resume_work().await?;
            self.running().await?;
            self.adopt_configured_mode().await?;
            // A host script is the root agent's work: it runs under the root's current mode.
            let running = self
                .runtime
                .agents(|agents| agents.contains_key(&self.root));
            let root = running.then(|| self.runtime.held(&self.root, |_, _, granted| granted));
            let root = root.flatten();
            let capabilities =
                root.ok_or_else(|| (self.runtime.store).read(super::refused_input))?;
            let executor =
                (self.runtime.tools().await?.executor.clone()).with_capabilities(capabilities);
            let source = json!({"source": source});
            let created = executor.create(
                InvocationKind::Host,
                self.root.clone(),
                "script",
                source,
                None,
            );
            let created = created.await.map_err(|error| self.refused(error))?;
            Ok(StartedScript {
                session: self.clone(),
                executor,
                created,
            })
        };
        self.outcome(start.await)
    }

    /// Execute a JavaScript workflow through the session's registered `script` tool,
    /// to its end.
    pub async fn run_script(&self, source: impl Into<String>) -> Result<ToolOutput, HarnessError> {
        self.start_script(source).await?.end().await
    }

    /// A refusal is the session's own, whichever layer met it: its phase only moves
    /// on to refuse more, so it still refuses jobs.
    fn refused(&self, error: ToolError) -> HarnessError {
        let phase = |state: &CoreState| state.admits(Command::Start).err();
        (self.runtime.store.read(phase)).map_or(HarnessError::Execution(error), Into::into)
    }

    /// Run the session with its root on `choice`, as one whose root's model the
    /// configuration no longer has must before the root runs again: a viewed
    /// session activates with the switch journaled in that commit, and a running
    /// one's root between turns adopts it as this answers. A root in a turn runs the
    /// work naming none that it takes next on it, which this does not wait for: the
    /// turn may wait on a person its caller has yet to show it to.
    pub(crate) async fn activate_on(&self, choice: &ModelChoice) -> Result<(), HarnessError> {
        let selection = self.selection(Some(choice), None)?;
        self.running_on(Some(choice.clone())).await?;
        self.hand(selection).await
    }

    /// Submit a user message and wait for the resulting turn to finish.
    /// Explicit request-boundary enqueues may change the model during that turn.
    pub(crate) async fn prompt_with_options(
        &self,
        text: impl Into<String>,
        attachments: Vec<skyhook_media::Attachment>,
        options: Selection,
    ) -> Result<String, HarnessError> {
        let submitted = async {
            super::ImageBudget::admit(&attachments)?;
            let input = super::queue::Input::prompt(text.into(), attachments, options)?;
            self.resume_work().await?;
            self.running().await?;
            (self.runtime.store).read(|state| state.admits(Command::Start).map(drop))?;
            let (done, answer) = oneshot::channel();
            let prompt = Submitted::Prompt {
                input,
                done: RequestCompletion::Root(done),
            };
            self.runtime.redirect(&self.root, prompt).await?;
            answer.await.map_err(|_| HarnessError::AgentStopped)?
        };
        self.outcome(submitted.await)
    }

    /// What a call the session's failure cut short returns: that failure,
    /// however the call itself ended.
    fn outcome<T>(&self, result: Result<T, HarnessError>) -> Result<T, HarnessError> {
        let failed = || self.runtime.store.read(|state| state.failed());
        result.map_err(|error| failed().map_or_else(Into::into, |()| error))
    }

    /// Where the session is in its life.
    pub(crate) fn phase(&self) -> skyhook_display::session::SessionPhase {
        self.runtime.store.read(|state| state.phase().clone())
    }

    /// The selection a message or continued turn can carry: a `provider/model` or a
    /// delegation the harness has and one of this session's modes, each omitted to
    /// retain the active one. Rejected here, before anything is stored.
    pub(crate) fn selection(
        &self,
        choice: Option<&ModelChoice>,
        mode: Option<&ModeName>,
    ) -> Result<Selection, HarnessError> {
        if let Some(choice) = choice {
            self.runtime.runs(choice)?;
        }
        if let Some(name) = mode {
            self.runtime.harness.modes.sent(name)?;
        }
        Ok(Selection {
            model: choice.cloned(),
            mode: mode.cloned(),
        })
    }

    /// The selection a front end whose next message would go out on `choice` in `mode`
    /// continues the root with: each only where the root runs another next, as a root
    /// left alone keeps its own, and both where it holds a refused batch, which retries
    /// under them whatever the turn runs.
    pub(crate) fn continuing(
        &self,
        choice: &ModelChoice,
        mode: &ModeName,
    ) -> Result<Selection, HarnessError> {
        let root = &self.root;
        let (choice, mode) = self.runtime.store.read(|state| {
            let holds = state.agents.holds(root);
            let contract = state.contracts.get(root);
            let chosen = state
                .agents
                .get(root)
                .and_then(|facts| facts.chosen())
                .cloned();
            let runs = chosen.or_else(|| contract.map(crate::session::Contract::choice));
            // A person can reselect a widened edition under the same name.
            let facts = self.runtime.router.root().known_facts();
            let within = matches!(
                self.runtime.mode_change(state, root, Some(mode), facts),
                Ok(None)
            );
            (
                (holds || runs.as_ref() != Some(choice)).then_some(choice),
                (holds || !within).then_some(mode),
            )
        });
        self.selection(choice, mode)
    }

    /// Stop runtime producers and drain their accepted work. The journal stays
    /// open so a host can record its final status after observing shutdown errors,
    /// then [`close`](Self::close) it.
    pub async fn shutdown(&self) -> Result<(), HarnessError> {
        // What started or resumed before this is running work; nothing does after
        // it. Closing stops the session as a crash would, in one commit: every turn
        // is interrupted, every child invocation still live ends interrupted and
        // stays resumable, the waits held on them are released, and only other
        // running work is cancelled. Either way, the calls waiting to begin work
        // are withdrawn.
        let (runtime, root) = (self.runtime.clone(), self.root.clone());
        let stop = move |state: &CoreState| {
            // A viewed session runs nothing, so it stops nothing.
            if !state.phase().runs() {
                let withdraw = |state: &mut CoreState, _: &[_]| {
                    state.agents.withdraw_resumes();
                    true
                };
                return Ok(Plan::new(Vec::new(), withdraw));
            }
            let agents = state.agents.within(&root);
            let released = crate::job::release_records(&state.jobs.releases(&root, &agents));
            Ok::<_, SessionError>(Plan::new(released, move |state, _| {
                runtime.stop_turns(state, &root);
                state.agents.withdraw_resumes();
                runtime.jobs.conclude(state, crate::job::Concluding::Every);
                runtime.jobs.cancel_running(state);
                state.agents.cancel_turns(&agents);
                false
            }))
        };
        let stopped = async {
            let viewed = (self.runtime.store)
                .commit(Command::BeginShutdown, stop)
                .await?;
            if viewed {
                return Ok(());
            }
            // Each loop ends as it finds its turn refused, and each cancellation settles.
            let running = |state: &mut CoreState| state.agents.keys().cloned().collect::<Vec<_>>();
            let quiescent = |running: Vec<AgentId>| {
                let quiescent = |state: &CoreState| state.agents.is_empty().then_some(());
                Wait::on(running.into_iter().map(Key::Agent), quiescent)
            };
            self.runtime.store.until_after(running, quiescent).await?;
            Ok::<_, HarnessError>(self.runtime.jobs.cancel_and_drain().await?)
        };
        // A failed session's work is already stopped; its connections still close.
        let stopped = stopped.await;
        self.runtime.gate.ended().await;
        if let Some(tools) = self.runtime.tools.get() {
            tools.mcp.shutdown().await;
        }
        self.runtime.router.shutdown().await;
        stopped?;
        Ok(self.runtime.store.drain().await?)
    }

    /// Close the journal of a session already shut down, so it can be opened
    /// again at once rather than when every handle has dropped.
    pub async fn close(&self) -> Result<(), HarnessError> {
        Ok(self.runtime.store.close().await?)
    }

    /// Interrupt active turns while retaining child jobs for retry, and report
    /// how many turns and unbegun child invocations that stopped, and calls it
    /// withdrew from waiting to begin work. Having stopped any turn or
    /// invocation, the session is paused: deliveries start no turn until
    /// `continue` or new input. Cancelling a job remains the non-resumable
    /// cancellation path.
    pub async fn interrupt(&self) -> usize {
        let (runtime, root) = (self.runtime.clone(), self.root.clone());
        let interrupt = move |state: &mut CoreState| {
            runtime.stop_turns(state, &root) + state.agents.withdraw_resumes()
        };
        self.runtime.store.live(interrupt).await
    }
}

#[cfg(test)]
pub(super) mod tests {
    use crate::tests::new_id;

    use crate::agent::tests::*;
    use crate::session::{Schema, tests::host};
    use std::assert_matches;

    /// [`continuation`](SessionHandle::continuation), then the root's answer where its
    /// turn went on.
    pub(in crate::agent) async fn continue_turn_with(
        session: &SessionHandle,
        options: Selection,
    ) -> Result<ContinueOutcome<String>, HarnessError> {
        let taken = session.continuation(options, None).await?;
        let answer = match taken.answer {
            Some(answer) => {
                let answer = answer.await.unwrap_or(Err(HarnessError::AgentStopped));
                Some(session.outcome(answer)?)
            }
            None => None,
        };
        Ok(ContinueOutcome {
            answer,
            children_resumed: taken.children_resumed,
            wait_resumed: taken.wait_resumed,
            applied: taken.applied,
        })
    }

    /// Continue the session's turn on its active selection, returning the root's answer
    /// (empty if none).
    pub(in crate::agent) async fn continue_turn(
        session: &SessionHandle,
    ) -> Result<String, HarnessError> {
        let outcome = continue_turn_with(session, Selection::default()).await?;
        Ok(outcome.answer.unwrap_or_default())
    }

    /// Once closing has begun, a host script is refused before its job exists,
    /// and input the root holds, or never takes, as the session's refusal, not
    /// as a stopped agent.
    #[tokio::test]
    async fn shutdown_drains_before_final_host_status_without_closing_journal() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, Arc::new(HangingProvider)).await;
        let session = harness.new_session(new_id()).await.unwrap();
        let begin = Command::BeginShutdown;
        (session.runtime.store).enter(begin).await.unwrap();
        let closing = skyhook_display::session::SessionPhase::ShuttingDown;
        let refused = |result: Result<_, HarnessError>| matches!(result, Err(HarnessError::Session(SessionError::Refused(phase))) if phase == closing);
        assert!(refused(session.run_script("return 1;").await.map(drop)));
        // Once held by the root's loop, then never taken once it ended.
        for _ in 0..2 {
            assert!(refused(bounded(session.prompt("")).await.map(drop)));
        }
        session.shutdown().await.unwrap();
        // Hosts record final status after shutdown so drain errors are not hidden.
        let status = session.record_status(session.root.clone(), "Completed".into());
        status.await.unwrap();
        let durable =
            SessionStore::read_records(&sessions, session.id(), &host(), Schema::JOURNAL).await;
        let durable = durable.unwrap();
        assert_matches!(&durable.last().unwrap().event,
            SessionEvent::Status { message } if message == "Completed");
        assert_eq!(session.runtime.store.records(), durable);
    }

    /// A caller that gives up on a new session, at any of its awaits, leaves it
    /// closed: a session that journaled nothing is removed, and one whose root
    /// started stays, released for another open.
    #[tokio::test]
    async fn a_new_session_given_up_on_is_closed() {
        use std::task::{Context, Poll, Wake, Waker};
        struct Woken(tokio::sync::Notify);
        impl Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.notify_one();
            }
        }
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, Arc::new(HangingProvider)).await;
        let closed = async || loop {
            let mut open = 0;
            for entry in std::fs::read_dir(&sessions).into_iter().flatten() {
                let name = entry.unwrap().file_name();
                let id = name.to_str().unwrap().parse().unwrap();
                let records =
                    SessionStore::read_records(&sessions, id, &host(), Schema::JOURNAL).await;
                let journaled = records.is_ok_and(|records| !records.is_empty());
                if !journaled || SessionStore::is_open(&sessions, id).await.unwrap() {
                    open += 1;
                }
            }
            if open == 0 {
                return;
            }
            tokio::task::yield_now().await;
        };
        for awaits in 0.. {
            let woken = Arc::new(Woken(tokio::sync::Notify::new()));
            let waker = Waker::from(woken.clone());
            let mut start = Box::pin(harness.new_session(new_id()));
            let mut started = None;
            for _ in 0..awaits {
                match start.as_mut().poll(&mut Context::from_waker(&waker)) {
                    Poll::Ready(session) => {
                        started = Some(session.unwrap());
                        break;
                    }
                    Poll::Pending => bounded(woken.0.notified()).await,
                }
            }
            drop(start);
            let finished = started.is_some();
            if let Some(session) = started {
                shutdown_session(session).await;
            }
            bounded(closed()).await;
            if finished {
                return;
            }
        }
    }

    /// A new session holding its first message commits it with its root's start, which
    /// rests stopped short of an answer, as reading the journal leaves it, and nothing
    /// runs on it until its first turn begins. That turn failing fails it, and continuing
    /// asks again on the same message, committed once. A message the root's model cannot
    /// take is refused before anything is journaled, and leaves no session.
    #[tokio::test]
    async fn a_new_session_holds_its_first_message_and_continues_the_turn_that_failed() {
        use skyhook_display::provider::protocol::CutReason;
        use skyhook_display::session::{Message, TurnFailure};
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let requests = Requests::default();
        let refused = Step::new(cut(Vec::new(), CutReason::Refusal)).gated();
        let provider = Script::new([refused, Step::new(answer("found"))], &requests);
        let harness = test_harness(root.path(), &sessions, provider.clone()).await;
        let message = |attachments| skyhook_display::FirstMessage {
            text: "find the walrus".to_owned(),
            attachments,
        };
        let image = skyhook_media::Attachment::Image {
            file: None,
            image: crate::tests::png(b"").await,
        };
        let id = new_id();
        let refused = harness.new_session_holding(id, message(vec![image])).await;
        assert!(matches!(refused, Err(HarnessError::ImagesUnsupported(_))));
        assert!(!sessions.join(id.to_string()).exists());

        let clue = skyhook_media::Attachment::Text {
            file: None,
            content: "tusks".into(),
        };
        let opened = harness.new_session_holding(new_id(), message(vec![clue]));
        let (session, first) = opened.await.unwrap();
        let store = session.store();
        let said = |records: &[Arc<EventRecord>]| {
            count!(
                records,
                SessionEvent::MessageCommitted {
                    message: Message::User(_)
                }
            )
        };
        assert_eq!(said(&store.records()), 1);
        let stopped = || store.read(|state| state.stopped_turn(&session.root));
        assert_eq!(stopped(), Some(TurnFailure::Interrupted));
        let parked = Turn::Parked(TurnFailure::Interrupted);
        assert_eq!(turn(&session, &session.root), parked);
        assert!(requests.lock().unwrap().is_empty());
        let mut updates = store.observe().updates;
        bounded(first.begin()).await;
        let activity = store.observe().snapshot.activity[&session.root]
            .state
            .clone();
        assert!(activity.is_busy(), "{activity:?}");
        provider.release(0);
        bounded(async {
            while !matches!(stopped(), Some(TurnFailure::Failed(_))) {
                updates.recv().await.unwrap();
            }
        })
        .await;
        assert_eq!(bounded(continue_turn(&session)).await.unwrap(), "found");
        let asked = requests.lock().unwrap().clone();
        assert_eq!(asked.len(), 2);
        let clue = skyhook_media::BlobRef::of(b"tusks");
        for request in &asked {
            assert_eq!(rendered(request).matches("find the walrus").count(), 1);
            assert_eq!(request.blobs.get(&clue).unwrap(), b"tusks");
        }
        assert_eq!(said(&store.records()), 1);
        shutdown_session(session).await;
    }

    /// The root's first turn is busy from the step that begins it, and an interrupt that
    /// reaches it before its loop takes it up stops it: nothing is requested, it rests
    /// interrupted, and a `continue` asks once on the message it holds.
    #[tokio::test]
    async fn an_interrupt_before_the_root_takes_its_first_turn_stops_it() {
        use skyhook_display::session::{AgentActivity, TurnFailure};
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let requests = Requests::default();
        let provider = scripted_provider(&requests, [answer("found")]);
        let harness = test_harness(root.path(), &sessions, provider).await;
        let message = skyhook_display::FirstMessage {
            text: "find the walrus".to_owned(),
            attachments: Vec::new(),
        };
        let opened = harness.new_session_holding(new_id(), message).await;
        let (session, _first) = opened.unwrap();
        let (runtime, agent) = (session.runtime.clone(), session.root.clone());
        // Busy as it is begun, before its loop could take it up.
        let begun_and_stopped = move |state: &mut CoreState| {
            super::begin_first(state, &agent);
            let activity = crate::agent::activity(state, &agent);
            let busy = activity.is_some_and(|activity| activity.state.is_busy());
            (busy, runtime.stop_turns(state, &agent))
        };
        let stopped = session.runtime.store.live(begun_and_stopped);
        assert_eq!(bounded(stopped).await, (true, 1));
        let state = session.store().observe().snapshot.activity[&session.root]
            .state
            .clone();
        assert_eq!(state, AgentActivity::Stopped(TurnFailure::Interrupted));
        assert!(requests.lock().unwrap().is_empty());
        assert_eq!(bounded(continue_turn(&session)).await.unwrap(), "found");
        let asked = requests.lock().unwrap().clone();
        assert_eq!(asked.len(), 1);
        assert_eq!(rendered(&asked[0]).matches("find the walrus").count(), 1);
        shutdown_session(session).await;
    }

    /// Dropping the last handle stops the session's work where it stands, as a
    /// crash would, a worker that ignores its cancellation included.
    #[tokio::test]
    async fn dropping_the_last_handle_stops_a_worker_that_ignores_cancellation() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, Arc::new(HangingProvider)).await;
        let session = open_session(&harness).await;
        let jobs = session.runtime.jobs.clone();
        let spec = crate::tests::job_spec("stubborn");
        let (_input, worker) = jobs.test_running(&session.root, spec).await.split();
        let ignores = std::future::pending::<crate::job::JobOutcome>();
        worker.launch(ignores, "tool handler panicked");
        drop(session);
        bounded(jobs.supervisor().drain()).await;
    }

    /// A mode decides the root agent's capabilities, tools and instructions from the
    /// input that selects it. A child gets what its parent holds when it starts. A
    /// switch pins its prompt and tools with a context of its own, even one equal to
    /// the previous mode's.
    #[tokio::test]
    async fn modes_switch_the_root_contract_and_survive_resume() {
        use skyhook_display::tool::policy::Capability;
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let requests = Requests::default();
        let look = mode(&[Capability::Read, Capability::Agents], Some("Only look."));
        // A mode is a set however it is listed.
        let work = [
            Capability::Write,
            Capability::Read,
            Capability::Agents,
            Capability::Read,
        ];
        let modes: indexmap::IndexMap<_, _> = [
            (mode_name("look"), look.clone()),
            (mode_name("work"), mode(&work, None)),
            (mode_name("same"), look),
        ]
        .into();
        let config = |provider| HarnessConfig {
            modes: Modes::of(modes.clone(), mode_name("look")),
            ..test_config(root.path(), &sessions, provider, false)
        };
        let delegate = tool_call(0, "delegate", "agent", json!({"prompt": "work"}));
        let responses = [
            response(vec![delegate]),
            answer("child done"),
            answer("first"),
            answer("second"),
            answer("third"),
        ];
        let provider = scripted_provider(&requests, responses);
        let session = Harness::new(config(provider))
            .await
            .unwrap()
            .new_session(new_id())
            .await
            .unwrap();
        assert_eq!(session.prompt("delegate").await.unwrap(), "first");
        let payload = json!({"signature": "bound to the look conversation"});
        let signed = envelope(
            ReplayFormat::Messages,
            "test",
            payload,
            Binding::Conversation,
        );
        // Reasoning rides a turn that says something; alone it would be no turn.
        let signed = AssistantItem::reasoning("signed", 0, "visible", Some(signed));
        let signed = Message::Assistant(vec![signed, AssistantItem::text("t", 1, "noted")]);
        session.runtime.commit(&session.root, signed).await.unwrap();
        let work = session.selection(None, Some(&mode_name("work"))).unwrap();
        let prompt = session.prompt_with_options("write", vec![], work.clone());
        assert_eq!(prompt.await.unwrap(), "second");
        let prompt = session.prompt_with_options("again", vec![], work);
        assert_eq!(prompt.await.unwrap(), "third");
        let unknown = session.selection(None, Some(&mode_name("missing")));
        assert!(
            matches!(unknown, Err(HarnessError::UnknownMode(mode)) if mode == mode_name("missing"))
        );

        let captured = requests.lock().unwrap().clone();
        let offers = |request: &ModelRequest, tool: &str| {
            request
                .tools
                .iter()
                .any(|definition| definition.name == tool)
        };
        let prompt = |request: &ModelRequest| request.system[0].text.clone();
        let (looking, child, working) = (&captured[0], &captured[1], &captured[3]);
        assert!(prompt(looking).contains("Only look."));
        assert!(offers(looking, "read") && !offers(looking, "write"));
        // Even without a hint the child inherits the mode and its instructions.
        assert!(prompt(child).contains("Only look.") && !offers(child, "write"));
        assert!(!prompt(working).contains("Only look.") && offers(working, "write"));
        assert_eq!(captured[4].system, working.system);
        // The switch replaced the conversation its signed reasoning was bound to.
        let replays = |request: &ModelRequest| {
            let items = request.messages().filter_map(|message| match message {
                Sent::Assistant(items) => Some(items),
                _ => None,
            });
            let signed = items.flatten().find(|item| item.id().as_str() == "signed");
            signed.unwrap().replay().is_some()
        };
        assert!(!replays(working) && !replays(&captured[4]));

        let records = session.runtime.store.records();
        let changes = events!(&records, SessionEvent::ModeChanged { mode, capabilities } => (mode.clone(), capabilities.clone()));
        let granted = [
            Capability::Read,
            Capability::Write,
            Capability::Agents,
            Capability::Interactive,
        ];
        // A mode's first use records its first edition.
        let first_edition = |name: &str| skyhook_display::session::ModeSelection {
            name: mode_name(name),
            definition: Some(edition(&modes[name])),
        };
        assert_eq!(
            changes,
            [(first_edition("work"), granted.into_iter().collect())]
        );
        let started = events!(&records, SessionEvent::AgentStarted { mode, .. } => mode.clone());
        assert_eq!(
            started,
            [
                Some(first_edition("look")),
                Some(skyhook_display::session::ModeSelection {
                    name: mode_name("look"),
                    definition: None
                })
            ]
        );
        let id = session.id();
        shutdown_session(session).await;

        // The launch's default mode does not replace the journaled one.
        let rejected = skyhook_display::provider::ProviderErrorKind::InvalidRequest
            .error("scripted rejection");
        let steps = [
            Step::new(answer("resumed")),
            Step::fail(rejected),
            Step::new(answer("continued")),
            Step::new(answer("same")),
        ];
        let provider = Script::new(steps, &requests);
        let harness = Harness::new(config(provider));
        let harness = harness.await.unwrap();
        let resumed = harness.resume_session(id).await.unwrap();
        assert_eq!(resumed.prompt("continue").await.unwrap(), "resumed");
        let captured = requests.lock().unwrap().clone();
        let last = captured.last().unwrap();
        assert_eq!(
            (&last.system, &last.tools),
            (&working.system, &working.tools)
        );
        let records = resumed.runtime.store.records();
        assert_eq!(count!(&records, SessionEvent::ModeChanged { .. }), 1);

        // Continuing a failed turn can change the mode it continues in.
        assert!(resumed.prompt("fails").await.is_err());
        let look = resumed.selection(None, Some(&mode_name("look"))).unwrap();
        let outcome = continue_turn_with(&resumed, look).await.unwrap();
        assert_eq!(outcome.answer.as_deref(), Some("continued"));
        let captured = requests.lock().unwrap().clone();
        assert_eq!(captured.last().unwrap().system, looking.system);
        let records = resumed.runtime.store.records();
        assert_eq!(count!(&records, SessionEvent::ModeChanged { .. }), 2);

        let same = resumed.selection(None, Some(&mode_name("same"))).unwrap();
        let prompt = resumed.prompt_with_options("same", vec![], same);
        assert_eq!(prompt.await.unwrap(), "same");
        let records = resumed.runtime.store.records();
        let switched = records
            .iter()
            .rposition(|record| matches!(record.event, SessionEvent::ModeChanged { .. }))
            .unwrap();
        let repinned = records[switched..].iter().any(|record| {
            matches!(&record.event, SessionEvent::ModelContext { context }
                if context.purpose == skyhook_display::session::ModelPurpose::Agent)
        });
        assert!(repinned);
        shutdown_session(resumed).await;
    }

    /// A mode consumed at a request boundary narrows the root's next tool call and its
    /// host scripts, while a child it already started keeps what it was given.
    #[tokio::test]
    async fn a_mid_turn_mode_switch_narrows_the_root_but_not_its_running_child() {
        use skyhook_display::tool::policy::Capability;
        let call = |id: &str, name: &str, arguments: serde_json::Value| {
            let call = ToolCall::new(id, name, arguments).unwrap();
            response(vec![AssistantItem::tool_call(id, 0, call)])
        };
        let write = |path: &str| json!({"path": path, "content": "written"});
        let launch = json!({"prompt": "child task", "model": "test/child", "bg": true});
        let done = || Step::new(answer("done")).model("root");
        let tracking = Script::new(
            [
                Step::new(call("launch", "agent", launch)).model("root"),
                Step::new(call("child-write", "write", write("child.txt")))
                    .model("child")
                    .gated(),
                done().gated(),
                Step::new(call("root-write", "write", write("root.txt")))
                    .model("root")
                    .gated(),
                Step::new(answer("child done")).model("child"),
                done().gated(),
                // The child's completion reaches the root as one more request.
                done(),
            ],
            &Default::default(),
        );
        let root = tempfile::tempdir().unwrap();
        let work = mode(
            &[Capability::Read, Capability::Write, Capability::Agents],
            None,
        );
        let modes = [
            (mode_name("work"), work),
            (mode_name("look"), mode(&[Capability::Read], None)),
        ];
        let harness = Harness::new(HarnessConfig {
            modes: Modes::of(modes.into(), mode_name("work")),
            ..delegating(root.path(), "test", tracking.clone(), false)
        });
        let harness = harness.await.unwrap();
        let session = Arc::new(open_session(&harness).await);
        let turn = spawn_prompt(&session, "delegate, then write");
        // The background call can return before the child inherits the root's mode.
        // Wait for the child's first request and the root's next one before switching.
        tracking.request(1).await;
        tracking.request(2).await;
        let queued = Queued {
            text: "only look from here".into(),
            mode: Some(mode_name("look")),
            ..Default::default()
        };
        bounded(enqueue_prompts(&session, vec![queued]))
            .await
            .unwrap();
        tracking.release(2);
        let narrowed = tracking.request(3).await;
        let offered: Vec<_> = narrowed
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert!(offered.contains(&"read"), "{offered:?}");
        assert!(
            !offered.contains(&"write") && !offered.contains(&"agent"),
            "{offered:?}"
        );
        // The model calls `write` regardless: it is refused.
        tracking.release(3);
        tracking.request(5).await;
        assert!(!root.path().join("root.txt").exists());
        // The child started under `work` and still writes. Its reply and completion
        // are both pending before the root's answer, so they reach it together.
        tracking.release(1);
        let records = session.runtime.store.records();
        let child = events!(&records, SessionEvent::JobCreated { job, spec, .. } if spec.tool == "agent" => *job)
            [0];
        terminal(&session, child).await;
        assert!(root.path().join("child.txt").exists());
        tracking.release(5);
        bounded(turn).await.unwrap().unwrap();
        let script =
            "return (await tool.write({path: 'script.txt', content: 'written'})).unwrap();";
        assert!(session.run_script(script).await.is_err());
        assert!(!root.path().join("script.txt").exists());
        let records = session.runtime.store.records();
        assert_eq!(count!(&records, SessionEvent::ModeChanged { .. }), 1);
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_title_is_set_once_and_listed_without_decoding() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let requests = Requests::default();
        let provider = scripted_provider(&requests, [answer("done"), answer("done")]);
        let harness = test_harness(root.path(), &sessions, provider).await;
        let title = async |session: &SessionHandle| {
            let id = session.id();
            let summary = SessionStore::summary(&sessions, id, &host(), Schema::JOURNAL).await;
            summary.unwrap().title.map(|title| title.text)
        };
        // A first prompt is the session's automatic title.
        let prompted = harness.new_session(new_id()).await.unwrap();
        prompted.prompt("list me by my first prompt").await.unwrap();
        prompted.set_title("script title".into()).await.unwrap();
        let listed = title(&prompted).await;
        assert_eq!(listed.as_deref(), Some("list me by my first prompt"));
        shutdown_session(prompted).await;

        let session = harness.new_session(new_id()).await.unwrap();
        session.set_title("first title".into()).await.unwrap();
        session.set_title("second title".into()).await.unwrap();
        session.prompt("a later prompt").await.unwrap();
        assert_eq!(title(&session).await.as_deref(), Some("first title"));
        shutdown_session(session).await;
    }

    #[tokio::test]
    async fn switching_models_preserves_image_history_and_reports_unsupported_images() {
        let root = tempfile::tempdir().unwrap();
        let image = skyhook_media::Attachment::Image {
            file: Some(root.path().join("sample.png")),
            image: crate::tests::png(b"image fixture").await,
        };
        let requests = Requests::default();
        let responses = [answer("Image received"), answer("Image still present")];
        let provider = scripted_provider(&requests, responses);
        let vision = crate::tests::profile("vision-model", true);
        let harness = Harness::new(serving(root.path(), provider, [("vision", vision)]));
        let harness = harness.await.unwrap();
        let session = open_session(&harness).await;
        let model = |name: &str| {
            session
                .selection(Some(&name.parse::<ModelRef>().unwrap().into()), None)
                .unwrap()
        };
        let before = session.store().applied();
        let oversized = crate::tests::over_limit_images().await;
        let rejected =
            session.prompt_with_options("Oversized image", oversized, model("test/vision"));
        assert_matches!(rejected.await, Err(HarnessError::ImageLimit));
        assert_eq!(session.store().applied(), before);
        let direct = session.prompt_with_options("Look", vec![image.clone()], Selection::default());
        let error = direct.await.unwrap_err();
        assert!(
            matches!(error, HarnessError::ImagesUnsupported(_)),
            "{error}"
        );
        assert_eq!(session.store().applied(), before);
        let with_image =
            session.prompt_with_options("Look at this", vec![image], model("test/vision"));
        with_image.await.unwrap();
        let error = session.prompt_with_options("Go on", vec![], model("test/test"));
        let error = error.await.unwrap_err();
        assert!(
            matches!(error, HarnessError::ImagesUnsupported(_)),
            "{error}"
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
        let again = session.prompt_with_options("Use vision again", vec![], model("test/vision"));
        again.await.unwrap();
        assert!(
            requests.lock().unwrap()[1]
                .messages()
                .any(|message| matches!(message,
            Sent::User(parts) if parts.iter().any(|part| matches!(part,
                SentPart::Attachment { attachment: skyhook_media::AttachmentRef::Image(_) }))))
        );
        session.shutdown().await.unwrap();
    }

    /// A response that streams far more than an observer's backlog holds tells an
    /// observer reading nothing once, so it never lags, and it reads the response whole.
    #[tokio::test]
    async fn a_long_stream_tells_an_idle_observer_once() {
        use skyhook_display::provider::protocol::{BlockRef, ItemKind};
        let root = tempfile::tempdir().unwrap();
        let requests = Requests::default();
        let delta = || ResponseEvent::Delta {
            block: BlockRef::single("answer"),
            kind: ItemKind::Text,
            text: "x".into(),
        };
        let mut events: Vec<_> = std::iter::repeat_with(delta).take(4096).collect();
        events.extend(answer("x".repeat(4096)));
        let provider = Script::new([Step::new(events).midstream()], &requests);
        let harness =
            test_harness(root.path(), &root.path().join("sessions"), provider.clone()).await;
        let session = open_session(&harness).await;
        let store = session.runtime.store.clone();
        let mut updates = store.observe().updates;
        let task = spawn_prompt(&session, "stream");
        provider.held(0).await;
        let mut told = Vec::new();
        let drained = loop {
            match updates.try_recv() {
                Ok(update) => {
                    if let RuntimeEvent::ResponseChanged { agent, request } = update.event {
                        told.push((agent, request));
                    }
                }
                Err(error) => break error,
            }
        };
        assert_eq!(drained, tokio::sync::broadcast::error::TryRecvError::Empty);
        let [told] = told.try_into().unwrap();
        let read = store.responses().read(&told, &mut Default::default());
        let Some(skyhook_display::Change::Whole(response)) = read else {
            panic!("a first read is whole");
        };
        assert_eq!(response.blocks()[0].text, "x".repeat(4096));
        provider.release(0);
        assert_eq!(task.await.unwrap().unwrap(), "x".repeat(4096));
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn continuing_interrupted_turn_retains_input_once_and_shutdown_is_idempotent() {
        let root = tempfile::tempdir().unwrap();
        let requests = Requests::default();
        // The first response reports usage, then hangs mid-stream.
        let mut initial = answer("initial");
        let spent = usage(7, 0, 1);
        initial.insert(0, ResponseEvent::Usage(spent));
        let steps = [
            Step::new(initial).midstream(),
            Step::new(answer("jobs handled")),
        ];
        let provider = Script::new(steps, &requests);
        let harness =
            test_harness(root.path(), &root.path().join("sessions"), provider.clone()).await;
        let session = open_session(&harness).await;
        let task = spawn_prompt(&session, "retained input");
        let mut events = session.runtime.store.observe().updates;
        provider.request(0).await;
        bounded(async {
            while !matches!(
                events.recv().await.unwrap().event,
                RuntimeEvent::ResponseChanged { .. }
            ) {}
        })
        .await;
        session.interrupt().await;
        assert!(task.await.unwrap().is_err());
        // The interrupted stream journals its usage and attempt, and commits nothing.
        let records = session.runtime.store.records();
        let recorded = events!(&records, SessionEvent::Usage { usage, .. } => *usage);
        assert_eq!(recorded, [spent]);
        let interrupted = count!(
            &records,
            SessionEvent::ModelAttemptInterrupted(skyhook_display::session::AttemptRef {
                attempt: 1,
                ..
            })
        );
        assert_eq!((interrupted, assistant_commits(&records)), (1, 0));
        let status = session.record_status(session.root.clone(), "Interrupted".into());
        status.await.unwrap();
        // Background work owned by the interrupted root completes afterwards. It
        // does not wake the root, whose turn would spend the scripted answer: it
        // reaches the model with the next request instead.
        let arguments = json!({"source": "return 1", "bg": true});
        let executor = session.runtime.executor();
        let running = executor.execute(session.root.clone(), "script", arguments, None);
        let job = running.await.unwrap().job;
        bounded(session.runtime.jobs.wait_settled(job))
            .await
            .unwrap();
        assert_eq!(continue_turn(&session).await.unwrap(), "jobs handled");
        let records = session.runtime.store.records();
        let retained = count!(&records, SessionEvent::MessageCommitted { message: Message::User(blocks) }
            if blocks.iter().any(|block| matches!(block, UserPart::Text { text } if text == "retained input")));
        let interrupted =
            count!(&records, SessionEvent::Status { message } if message == "Interrupted");
        assert_eq!((retained, interrupted), (1, 1));
        let captured = requests.lock().unwrap().clone();
        assert_eq!(captured.len(), 2);
        let delivered = |message: &&Sent| {
            matches!(message, Sent::User(blocks) if blocks.iter().any(|block|
                matches!(block, SentPart::Runtime { text } if crate::tests::tag_body(&skyhook_display::session::JOB_EVENTS, text).is_some())))
        };
        assert_eq!(captured[1].messages().filter(delivered).count(), 1);
        let continued = captured[1].messages().filter(|message| !delivered(message));
        assert!(captured[0].messages().eq(continued));
        session.shutdown().await.unwrap();
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn selecting_a_model_with_an_equal_profile_switches_its_provider() {
        let root = tempfile::tempdir().unwrap();
        let requests = Default::default();
        let (first, second) = (
            scripted_provider(&requests, [answer("from a")]),
            scripted_provider(&requests, [answer("from b")]),
        );
        let profile = crate::tests::profile("same", false);
        let sessions = root.path().join("sessions");
        let workspace = Root::Local(root.path().into());
        let mut models = models("a", first.clone(), [("m", profile.clone())]);
        models.extend(super::super::tests::models(
            "b",
            second.clone(),
            [("m", profile)],
        ));
        let host = "test".parse().unwrap();
        let config = HarnessConfig::new(
            workspace,
            sessions,
            host,
            models,
            "a/m".parse::<ModelRef>().unwrap(),
        );
        let harness = Harness::new(config).await.unwrap();
        let session = open_session(&harness).await;
        assert_eq!(session.prompt("test:first").await.unwrap(), "from a");
        let options = session
            .selection(Some(&"b/m".parse::<ModelRef>().unwrap().into()), None)
            .unwrap();
        let switched = session.prompt_with_options("test:second", vec![], options);
        assert_eq!(bounded(switched).await.unwrap(), "from b");
        assert_eq!((first.remaining(), second.remaining()), (0, 0));
        session.shutdown().await.unwrap();
    }
}
