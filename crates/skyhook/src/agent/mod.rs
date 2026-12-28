//! The provider-neutral agent harness: [`Harness`] builds sessions, [`SessionHandle`]
//! drives one, and the session runtime runs its agents' loops over the session core.

mod error;
mod interaction;

pub use error::{CompactionError, HarnessError};
pub use interaction::{
    HostSession, HostStateFuture, QuestionError, QuestionFuture, QuestionHandler,
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, Weak},
};

use tokio::sync::oneshot;

use crate::{
    job::{CancellationToken, JobManager},
    mcp::manager::McpManager,
    remote::RemoteManager,
    session::{Command, CoreState, Plan, SessionStore},
    tool::{ToolRegistryBuilder, builtins::register_coding_tools, executor::ToolExecutor},
};
use skyhook_base::job::JobId;
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::config::mode::ModeName;
use skyhook_display::identity::AgentId;
use skyhook_display::session::{TodoItem, TurnFailure};
use skyhook_display::tool::policy::CapabilitySet;
use skyhook_display::{
    provider::model::ModelRef,
    session::{AttemptRef, Message, RecordSeq, SessionEvent},
};

mod activation;
mod agents;
mod calls;
mod child;
mod handle;
mod inbox;
mod instructions;
mod interrupt;
mod launch;
mod selection;
use crate::session::{AppliedDelegation, AppliedMode};
use agents::{Activation, Flow, Invocation, Turn, Was};
pub(crate) use agents::{Agents, activities, activity, observed_agents};
mod compact;
mod context;
use context::AgentContext;
mod questions;
mod queue;
pub(crate) use handle::FirstTurn;
pub(crate) use queue::QueueEditor;
mod config;
mod tools;
pub(crate) use child::Brief;
mod wait;
use calls::CreatedCall;
use wait::Boundary;
mod driver;
mod foreground;
mod recovery;
mod resume;
mod turn;
pub use config::{HarnessConfig, Modes, Root};
pub use instructions::HostInstructions;

/// The images one submission carries: a message's attachments, or one tool result's
/// images. It takes at most [`MAX_IMAGES`](Self::MAX_IMAGES) images of at most
/// [`MAX_BYTES`](Self::MAX_BYTES) in all.
#[derive(Default)]
pub(crate) struct ImageBudget {
    images: usize,
    bytes: u64,
}

impl ImageBudget {
    pub(crate) const MAX_IMAGES: usize = 8;
    pub(crate) const MAX_BYTES: u64 = 32 * 1024 * 1024;

    /// Check one message before storing any of its attachments.
    fn admit(attachments: &[skyhook_media::Attachment]) -> Result<(), HarnessError> {
        let mut budget = Self::default();
        for attachment in attachments {
            if let skyhook_media::Attachment::Image { image, .. } = attachment
                && !budget.take(image.bytes().len() as u64)
            {
                return Err(HarnessError::ImageLimit);
            }
        }
        Ok(())
    }

    /// Whether it takes no further image, whatever its size.
    pub(crate) fn full(&self) -> bool {
        self.images >= Self::MAX_IMAGES
    }

    /// Take an image of `bytes`; false, taking nothing, past either limit.
    pub(crate) fn take(&mut self, bytes: u64) -> bool {
        let total = self.bytes.saturating_add(bytes);
        if self.full() || total > Self::MAX_BYTES {
            return false;
        }
        (self.images, self.bytes) = (self.images + 1, total);
        true
    }
}

#[derive(Clone)]
pub struct Harness {
    inner: Arc<HarnessConfig>,
}

#[derive(Clone)]
pub struct SessionHandle {
    runtime: Arc<SessionRuntime>,
    root: AgentId,
    _open: Arc<Open>,
    /// Whether the handle is the one the product's set-up of the session is given, and
    /// its clones: its calls run within the activation that set-up ends, not wait for it.
    sets_up: bool,
}

/// What every handle holds: once the last is gone, the session closes as a crash
/// would leave it, and everything it runs stops.
struct Open(SessionStore, crate::job::Supervisor);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.close_soon();
        self.1.stop();
    }
}

type Answer = oneshot::Receiver<Result<String, HarnessError>>;

/// What a continue attempt actually did. A child-only continue leaves a live or
/// waiting root untouched, so a caller cannot assume the root turn ran.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ContinueOutcome<A> {
    /// Where the root turn itself was continued, its answer, or as the continuation is
    /// taken the [`Answer`] to come. Resumed children keep their own model, unless
    /// it is gone and they move to the root's.
    pub answer: Option<A>,
    /// The root was held on a child. Its wait can resume without restarting
    /// any job or taking a selection, even with nothing queued.
    wait_resumed: bool,
    /// Retained child agents restarted by this call.
    pub children_resumed: usize,
    /// Whether the requested model and mode apply: to the root's turn that went on,
    /// or to what the root held, which takes them whatever its turn runs.
    pub applied: bool,
}

impl<A> ContinueOutcome<A> {
    /// True when there was nothing to continue.
    pub fn is_empty(&self) -> bool {
        !self.wait_resumed && !self.applied && self.children_resumed == 0
    }
}

/// What a message or continuation names, admitted by the receiving session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Selection {
    pub(crate) model: Option<ModelChoice>,
    pub(crate) mode: Option<ModeName>,
}

/// What an agent runs on: its model, and the delegation it is offered for its children.
#[derive(Clone)]
struct Runs {
    model: ModelRef,
    delegation: Option<AppliedDelegation>,
}

struct SessionRuntime {
    /// This runtime, for the tools that reach it without keeping it.
    this: Weak<Self>,
    harness: Arc<HarnessConfig>,
    /// The most any agent can hold: the harness's, whatever the session held when it
    /// last ran.
    capabilities: CapabilitySet,
    store: SessionStore,
    jobs: JobManager,
    /// What the session reads from its root, and the tools that offers: sealed once,
    /// when its root is at hand.
    tools: tokio::sync::OnceCell<Tools>,
    /// Host-only diagnostics of the session's drift from the configuration.
    drift: Vec<String>,
    router: crate::target::TargetRouter,
    questions: Arc<questions::QuestionCoordinator>,
    /// What the session's first work here waits for.
    gate: resume::Gate,
}

/// What a session reads from its root and the tools that offers, fixed for as long as
/// the session stays open.
struct Tools {
    executor: ToolExecutor,
    mcp: Arc<McpManager>,
    /// The instruction texts every agent is given: the user's, then the workspace's as
    /// the session read it through its root.
    instructions: Vec<String>,
    /// Host-only diagnostics of the configuration, the instructions and skills, and MCP
    /// connections.
    warnings: Vec<String>,
    // Keeps the script tool's weak executor lookup alive without an executor/registry cycle.
    _script: Arc<OnceLock<ToolExecutor>>,
}

type ChildCompletion = oneshot::Sender<Result<String, TurnFailure>>;

/// Who waits for an input's answer: the session's own prompt, which receives the
/// full error, or an owning job's waiter.
enum RequestCompletion {
    Root(oneshot::Sender<Result<String, HarnessError>>),
    Child(ChildCompletion),
}

impl RequestCompletion {
    fn settle(self, result: Result<String, HarnessError>) {
        match self {
            Self::Root(done) => drop(done.send(result)),
            Self::Child(done) => drop(done.send(result.map_err(|error| (&error).into()))),
        }
    }
}

/// Run at admission, before replying, even if the caller has stopped waiting.
pub(crate) type Accepted = Box<dyn FnOnce() + Send + Sync>;

enum AgentCommand {
    Input {
        input: queue::Input,
        done: Option<RequestCompletion>,
    },
    /// The root's direct input has a place in its queue until this command
    /// takes it with the preceding rows.
    Prompt {
        id: skyhook_display::agent::RowId,
        done: Option<RequestCompletion>,
    },
    /// Begin the invocation whose prompt the change that opened it committed: its
    /// first request, whose answer a child's `done` hears. Not input, so it opens no
    /// coalescing window.
    Begin(Option<ChildCompletion>),
    /// Adopt `options` without input or a turn, as a root between turns does a model
    /// it is activated on, and as work that runs the root but commits no message,
    /// such as a host script, must before it starts.
    Select {
        options: Selection,
        done: oneshot::Sender<Result<(), HarnessError>>,
    },
    /// Continue the root's turn, made busy from `resting` as it claimed this,
    /// taking the selection with its queue: `taken` hears once the turn goes on,
    /// with its answer to come, or why it does not.
    Continue {
        resting: Box<agents::Resting>,
        accepted: Option<Accepted>,
        taken: oneshot::Sender<Result<Answer, HarnessError>>,
    },
}

/// What is submitted to the root: a direct prompt, or input for its queue from a
/// caller that had folded the session's observation through revision `seen`.
enum Submitted {
    Prompt {
        input: queue::Input,
        done: RequestCompletion,
    },
    /// Input already queued behind an edit that has since ended.
    Released,
    Queued {
        inputs: Vec<queue::Input>,
        accepted: Option<Accepted>,
        seen: skyhook_display::agent::Seen,
    },
}

impl AgentCommand {
    /// The selection it was submitted under.
    fn selection(&self) -> Option<&Selection> {
        match self {
            Self::Input { input, .. } => Some(&input.options),
            Self::Select { options, .. } => Some(options),
            Self::Prompt { .. } | Self::Continue { .. } | Self::Begin(_) => None,
        }
    }

    fn refuse(self, error: impl Fn() -> HarnessError) {
        match self {
            Self::Input { done, .. } | Self::Prompt { done, .. } => {
                if let Some(done) = done {
                    done.settle(Err(error()));
                }
            }
            Self::Begin(Some(done)) => RequestCompletion::Child(done).settle(Err(error())),
            Self::Begin(None) => {}
            Self::Select { done, .. } => {
                let _ = done.send(Err(error()));
            }
            Self::Continue { taken, .. } => {
                let _ = taken.send(Err(error()));
            }
        }
    }
}

#[derive(Clone)]
enum AgentLaunch {
    /// An agent journaled as it starts.
    New {
        model: ModelRef,
        /// What it is offered for its children: a child is offered its parent's.
        delegation: Option<AppliedDelegation>,
        todos: Option<Vec<TodoItem>>,
        available_depth: usize,
        location: skyhook_tools::target::ExecutionLocation,
        /// The agent's mode, inherited unless the parent chose another.
        mode: Option<AppliedMode>,
        /// The most this agent may hold: its mode's set, or its parent's current set.
        capabilities: CapabilitySet,
        /// What its target's machine reported about itself as it launched.
        facts: Option<Box<skyhook_worker::target::Facts>>,
    },
    /// An agent that started before, under its journaled contract narrowed to the
    /// live configuration, on what `on` names where it names something.
    Resume { on: Option<Runs> },
}

/// The turn state an agent resumes in.
#[derive(Clone)]
enum Resumed {
    Idle,
    /// Its journaled turn stopped short of an answer, for this reason.
    Parked(TurnFailure),
}

struct AgentLoop {
    id: AgentId,
    owner_job: Option<JobId>,
    context: AgentContext,
    location: skyhook_tools::target::ExecutionLocation,
    capabilities: CapabilitySet,
}

struct TurnContext<'a> {
    agent: &'a AgentId,
    owner_job: Option<JobId>,
    cancellation: &'a CancellationToken,
    streaming: Option<recovery::Attempt>,
    location: &'a skyhook_tools::target::ExecutionLocation,
    /// What the agent runs under as of this request; a consumed input may change it.
    capabilities: &'a mut CapabilitySet,
}

impl TurnContext<'_> {
    fn diagnostic_viewer(&self) -> skyhook_tools::diagnostic::DiagnosticViewer<'_> {
        skyhook_tools::diagnostic::DiagnosticViewer::new(
            self.capabilities.target_view(),
            self.location,
        )
    }
}

/// Why the root takes no input: the session's refusal once its phase refuses
/// input, which is what ends the root's loop, or else its agent stopped.
fn refused_input(state: &CoreState) -> HarnessError {
    let refused = state.admits(Command::Start);
    refused.map_or_else(Into::into, |_| HarnessError::AgentStopped)
}

/// Why input whose reply was dropped was not taken.
async fn dropped_input(store: &SessionStore) -> HarnessError {
    store.behind(refused_input).await
}

impl SessionRuntime {
    /// Read the running agents as the core last left them.
    fn agents<T>(&self, read: impl FnOnce(&Agents) -> T) -> T {
        self.store.read(|state| read(&state.agents))
    }

    /// Only a busy turn can journal its request, an attempt or the state it
    /// carries. A turn an interrupt stopped, held or cancelled ends interrupted.
    async fn journal_turn<T: Send + 'static>(
        &self,
        agent: &AgentId,
        command: Command,
        plan: impl FnOnce(&CoreState, AgentId) -> Result<Plan<T>, HarnessError> + Send + 'static,
    ) -> Result<T, HarnessError> {
        let agent = agent.clone();
        let journal = move |state: &CoreState| {
            if !state.agents.busy(&agent) {
                return Err(HarnessError::Interrupted);
            }
            plan(state, agent)
        };
        self.store.commit(command, journal).await
    }

    /// Journal `agent`'s model request, made under `context`, with a record of
    /// that context unless it is the agent's latest, and the request's first
    /// attempt, in one commit: requests sharing a record keep their reported
    /// prompts comparable. The commit authorizes the invocation; it does not
    /// transmit the request. Returns the attempt, or none if steering displaced a retry.
    async fn journal_request<'a>(
        &self,
        agent: &AgentId,
        context: skyhook_display::session::ModelContext,
        requested: impl FnOnce(RecordSeq) -> SessionEvent + Send + 'static,
        todos: Option<RecordSeq>,
        last: &'a mut Option<AttemptRef>,
    ) -> Result<Option<&'a mut AttemptRef>, HarnessError> {
        let events = move |state: &CoreState, agent: &AgentId| {
            let latest = (state.contracts.get(agent))
                .and_then(|contract| contract.context.as_deref())
                .filter(|(_, latest)| *latest == context);
            let next = state.next_sequence();
            let mut entries = Vec::with_capacity(if latest.is_some() { 2 } else { 3 });
            let (context, request) = match latest {
                Some((recorded, _)) => (*recorded, next),
                None => {
                    entries.push((agent.clone(), SessionEvent::ModelContext { context }));
                    (next, next.next())
                }
            };
            entries.push((agent.clone(), requested(context)));
            (entries, request.request())
        };
        let started = self.start_attempt(agent, events, todos, *last).await?;
        Ok(started.map(|first| last.insert(first)))
    }

    /// Commit a call's result with the acknowledgement of the delivery it
    /// reports, in one transaction: a result that never commits leaves it pending.
    async fn commit_result(
        &self,
        agent: &AgentId,
        result: skyhook_display::provider::protocol::ToolResult,
        acknowledges: Option<crate::job::Delivery>,
    ) -> Result<(), HarnessError> {
        let message = Message::Tool(result);
        let mut entries = vec![(agent.clone(), SessionEvent::MessageCommitted { message })];
        let commit = move |state: &CoreState| {
            entries.extend(acknowledges.and_then(|delivery| delivery.claim(state)));
            Ok::<_, crate::job::JobError>(Plan::journal(entries))
        };
        Ok(self.store.commit(Command::Journal, commit).await?)
    }
}

/// The directory a session works in when its root is its own, kept beside its journal.
pub const SCRATCH: &str = "scratch";

/// `store`'s session's own directory under `sessions`, made canonical, and made, for the
/// host's user alone, as the session first opens.
async fn scratch(sessions: &Path, store: &SessionStore) -> Result<PathBuf, HarnessError> {
    let scratch = sessions.join(store.id().to_string()).join(SCRATCH);
    let made = tokio::fs::DirBuilder::new()
        .mode(0o700)
        .create(&scratch)
        .await;
    match made {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(error.into()),
        _ => config::spelled(&scratch).await,
    }
}

impl SessionRuntime {
    pub(super) async fn build(
        harness: Arc<HarnessConfig>,
        store: SessionStore,
        jobs: JobManager,
    ) -> Result<Arc<Self>, HarnessError> {
        let capabilities = harness.modes.ceiling(harness.questions.is_some());
        let authorization = crate::tool::authorization::AuthorizationCoordinator::new(
            harness.policy.clone(),
            store.clone(),
        );
        // Read as the session reads what configures its targets.
        let passwords = crate::target::ConfiguredPasswords::default();
        let (catalog, shutdown) = (harness.shims.clone(), store.root().child_token());
        let machines = harness.machines.clone();
        // A root in this process serves a directory of the host's, or its scratch place,
        // which reads no repository.
        type Serving = fn(skyhook_worker::local::Local) -> skyhook_root::Root;
        let root = match &harness.root {
            Root::Local(workspace) => Ok((workspace.clone(), skyhook_root::Root::from as Serving)),
            Root::Scratch => {
                let scratch = scratch(&harness.sessions, &store).await?;
                Ok((scratch, skyhook_root::Root::scratch as Serving))
            }
            Root::Remote(connector) => Err(connector.clone()),
            Root::Gone(gone) => Err(Arc::new(crate::remote::backend::Gone(gone.clone())) as _),
        };
        let (remote, root) = match root {
            // A root in this process keeps its jobs' spills where the session's go.
            Ok((workspace, served)) => {
                let root = skyhook_worker::local::Local::new(workspace)
                    .spilling_in(jobs.spill().root.clone());
                let agents = root.authentication().clone();
                let passwords = passwords.clone();
                let remote = RemoteManager::new(
                    catalog,
                    passwords,
                    shutdown,
                    agents,
                    machines,
                    jobs.clone(),
                );
                (remote, crate::target::RootMachine::Here(served(root)))
            }
            Err(connector) => {
                let passwords = passwords.clone();
                let (remote, root) = RemoteManager::connected(
                    catalog,
                    passwords,
                    shutdown,
                    connector,
                    machines,
                    jobs.clone(),
                );
                (remote, crate::target::RootMachine::Connected(root))
            }
        };
        let router =
            crate::target::TargetRouter::new(store.clone(), remote, authorization, passwords, root);
        let questions = Arc::new(questions::QuestionCoordinator::new(
            jobs.clone(),
            harness.questions.clone(),
        ));
        let runtime = Arc::new_cyclic(|this| {
            let mut runtime = Self {
                this: this.clone(),
                harness,
                capabilities,
                store,
                jobs,
                tools: tokio::sync::OnceCell::new(),
                drift: Vec::new(),
                router,
                questions,
                gate: resume::Gate::default(),
            };
            runtime.drift = runtime.drift_warnings(&AgentId::root(runtime.store.id()));
            runtime
        });
        // A root in this process is at hand as the session opens; viewers of one reached
        // otherwise are told what it will be until its tools are prepared.
        match runtime.router.root() {
            crate::target::Machine::Here(_) => drop(runtime.tools().await?),
            _ => runtime.store.post(runtime.prepared()),
        }
        let restarter: Arc<dyn crate::job::Restarter> = runtime.clone();
        runtime.jobs.restart_with(Arc::downgrade(&restarter));
        Ok(runtime)
    }

    /// What the session reads from its root, and the tools that offers, read when first
    /// asked for with the root at hand: as the session opens on a root in this process,
    /// and otherwise as it is created or its first work begins. A read that fails keeps
    /// nothing, so the next reads again.
    pub(super) async fn tools(&self) -> Result<&Tools, HarnessError> {
        let mut sealed = false;
        let sealing = || {
            sealed = true;
            self.seal()
        };
        let tools = self.tools.get_or_try_init(sealing).await?;
        if sealed {
            self.store.post(self.prepared());
        }
        Ok(tools)
    }

    /// What viewers are told of the session's MCP servers on its root, and its
    /// host-only diagnostics of the configuration, instructions, skills, MCP connections
    /// and the session's drift from them, which never reach agent context: until its
    /// tools are prepared, each of its host's servers it will start unstarted and the
    /// host's warnings.
    fn prepared(&self) -> skyhook_display::session::RuntimeEvent {
        let (mcp, warnings) = match self.tools.get() {
            Some(tools) => (tools.mcp.servers(), &tools.warnings),
            None => {
                let (servers, capabilities) = (&self.harness.mcp, self.server_capabilities());
                let unstarted = crate::mcp::manager::McpManager::unstarted(servers, &capabilities);
                (unstarted, &self.harness.warnings)
            }
        };
        let warnings = warnings.iter().chain(&self.drift).cloned().collect();
        skyhook_display::session::RuntimeEvent::Prepared { mcp, warnings }
    }

    async fn seal(&self) -> Result<Tools, HarnessError> {
        let (harness, router) = (&self.harness, &self.router);
        let root = &router.root();
        // Only giving the read up stops its wait for the root.
        let facts = root.facts(&CancellationToken::new()).await?;
        let workspace = &facts.authorization_root;
        use futures_util::TryFutureExt;
        use skyhook_display::product::Rooting;
        let instructions = harness.instructions.with_workspace(root, workspace);
        let skills = async {
            let skills = harness.skills.clone();
            match harness.root.rooting() {
                Rooting::Workspace => skills.with_root(root, workspace).await,
                // The scratch place is the host's directory, and so is each above it.
                Rooting::Scratch => Ok(skills),
            }
        };
        let ((instructions, mut warnings), skills, file) = tokio::try_join!(
            biased;
            instructions.map_err(HarnessError::Execution),
            skills.map_err(HarnessError::from),
            router.root_file().map_err(HarnessError::from),
        )?;
        warnings.extend(skills.warnings().iter().map(ToString::to_string));
        warnings.extend_from_slice(&harness.warnings);
        let host = harness.targets.definitions()?;
        let workspace = harness.workspace.clone();
        let files = [file.targets, workspace.targets];
        let targets = router.configure(host, files).await?;
        self.configure_targets(targets).await?;
        let script = Arc::new(OnceLock::new());
        let mut builder = ToolRegistryBuilder::default();
        register_coding_tools(
            &mut builder,
            self.store.clone(),
            self.jobs.clone(),
            skills,
            router.clone(),
            facts.platform.os,
        )?;
        crate::tool::builtins::install_script_tool(&mut builder, Arc::downgrade(&script))?;
        tools::register(&mut builder, self.this.clone(), &harness.modes)?;
        builder.extend(&harness.tools)?;
        // The workspace's servers replace the root's own of their names whole.
        let mcp = file.mcp.into_iter().chain(workspace.mcp).collect();
        let (mcp, connection) = self.connect_mcp(&mut builder, mcp).await?;
        warnings.extend(connection);
        let executor = ToolExecutor::new(builder.build(), self.jobs.clone(), router.clone(), facts);
        // The slot is new, so the set cannot find a value.
        let _ = script.set(executor.clone());
        Ok(Tools {
            executor,
            mcp,
            instructions,
            warnings,
            _script: script,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::tests::new_id;
    use skyhook_display::agent::RowId;
    use skyhook_display::agent::Seen;

    pub(super) use std::{
        path::Path,
        sync::{
            Mutex as StdMutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    pub(super) use futures_util::{TryStreamExt, stream};

    pub(super) use super::handle::tests::{continue_turn, continue_turn_with};
    pub(super) use super::*;
    pub(super) use crate::{
        provider::Provider,
        session::{Key, SessionError, Wait},
    };
    pub(super) use crate::{
        provider::{ProviderContext, ResponseStream, codec::common::tests::envelope},
        session::tests::{on_commit, usage},
        tests::bounded,
    };
    pub(super) use futures_util::StreamExt as _;
    pub(super) use serde_json::json;
    pub(crate) use skyhook_display::provider::protocol::{
        Message as Sent, UserContent as SentPart,
    };
    pub(super) use skyhook_display::{
        EditEnd, Queued,
        agent::Question,
        provider::protocol::{
            AssistantItem, Binding, BlockRef, ContextId, ItemKind, ReplayFormat, ResponseEvent,
            ToolCall,
        },
        session::UserPart,
    };
    pub(super) use skyhook_display::{
        provider::{
            ProviderError,
            model::{ModelProfile, ProviderName},
            protocol::{CutReason, ModelRequest, ToolResult, Usage},
        },
        session::{EventRecord, Failure, MessageSeq, RuntimeEvent, Settlement},
        tool::policy::Capability,
    };
    pub(super) use tokio::fs;

    /// A committed conversation message as the provider receives it.
    pub(crate) fn sent(message: &Message) -> Sent {
        use skyhook_display::provider::protocol::{Entry, StateLifetime};
        let Entry::Message(sent) = message.entry(StateLifetime::Persisted) else {
            panic!("a conversation message")
        };
        sent
    }

    /// A request as the scripted context that received it saw it.
    #[derive(Debug, PartialEq)]
    pub(crate) struct Served {
        pub(super) context_id: ContextId,
        pub(super) request: ModelRequest,
    }

    impl std::ops::Deref for Served {
        type Target = ModelRequest;
        fn deref(&self) -> &ModelRequest {
            &self.request
        }
    }

    pub(crate) type Requests = Arc<StdMutex<Vec<Arc<Served>>>>;

    /// Counts records (or record references) whose event matches a pattern.
    macro_rules! count {
        ($records:expr, $pattern:pat $(if $guard:expr)?) => {
            IntoIterator::into_iter($records)
                .filter(|record| matches!(&record.event, $pattern $(if $guard)?))
                .count()
        };
    }
    /// Collects a value bound by a pattern from each matching record event.
    macro_rules! events {
        ($records:expr, $pattern:pat $(if $guard:expr)? => $value:expr) => {
            IntoIterator::into_iter($records)
                .filter_map(|record| match &record.event {
                    $pattern $(if $guard)? => Some($value),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
    }
    /// Implements `Provider` for cloneable fixture contexts.
    macro_rules! cloned_provider {
        ($($provider:ty),+) => {$(
            impl crate::provider::Provider for $provider {
                fn open_context(
                    &self,
                    _: skyhook_display::provider::protocol::ContextId,
                ) -> Result<Box<dyn crate::provider::ProviderContext>, skyhook_display::provider::ProviderError> {
                    Ok(Box::new(self.clone()))
                }
            }
        )+};
    }
    pub(crate) use {count, events};

    type Events = Vec<Result<ResponseEvent, ProviderError>>;

    /// One scripted response, served to the first unserved request it matches.
    pub(crate) struct Step {
        model: Option<&'static str>,
        response: StdMutex<Option<Result<Events, ProviderError>>>,
        gate: tokio::sync::Semaphore,
        midstream: bool,
    }

    impl Step {
        pub(super) fn stream(events: Events) -> Self {
            Self {
                model: None,
                response: StdMutex::new(Some(Ok(events))),
                gate: tokio::sync::Semaphore::new(1),
                midstream: false,
            }
        }

        pub(crate) fn new(events: Vec<ResponseEvent>) -> Self {
            Self::stream(events.into_iter().map(Ok).collect())
        }

        /// The invocation itself fails, before any stream exists.
        pub(super) fn fail(error: ProviderError) -> Self {
            let step = Self::stream(Vec::new());
            *step.response.lock().unwrap() = Some(Err(error));
            step
        }

        /// Serve only requests for this model.
        pub(super) fn model(mut self, model: &'static str) -> Self {
            self.model = Some(model);
            self
        }

        /// Hold the response until `Script::release`.
        pub(crate) fn gated(mut self) -> Self {
            self.gate = tokio::sync::Semaphore::new(0);
            self
        }

        /// Stream every event but the terminal one, then hold it until `Script::release`.
        pub(super) fn midstream(mut self) -> Self {
            self.midstream = true;
            self.gated()
        }
    }

    /// A provider answering from `steps`, shared by every context it opens.
    pub(crate) struct Script {
        steps: Vec<Step>,
        served: StdMutex<Vec<Option<Arc<Served>>>>,
        /// Midstream steps whose stream reached its held terminal event.
        held: StdMutex<Vec<usize>>,
        changed: tokio::sync::Notify,
        pub(super) requests: Requests,
        pub(super) opened: AtomicUsize,
        dropped: StdMutex<Vec<ContextId>>,
        this: Weak<Script>,
    }

    impl Script {
        pub(crate) fn new(steps: impl IntoIterator<Item = Step>, requests: &Requests) -> Arc<Self> {
            let steps = steps.into_iter().collect::<Vec<_>>();
            let served = vec![None; steps.len()];
            Arc::new_cyclic(|this| Self {
                steps,
                served: StdMutex::new(served),
                held: StdMutex::default(),
                changed: tokio::sync::Notify::new(),
                requests: requests.clone(),
                opened: AtomicUsize::new(0),
                dropped: StdMutex::default(),
                this: this.clone(),
            })
        }

        /// What `found` yields, once it yields.
        async fn when<T>(&self, found: impl Fn(&Self) -> Option<T>) -> T {
            bounded(async {
                loop {
                    let notified = self.changed.notified();
                    if let Some(found) = found(self) {
                        return found;
                    }
                    notified.await;
                }
            })
            .await
        }

        /// The request that `step` served, once it arrives.
        pub(crate) async fn request(&self, step: usize) -> ModelRequest {
            let served = |script: &Self| script.served.lock().unwrap()[step].clone();
            self.when(served).await.request.clone()
        }

        /// Once midstream `step` has streamed all but its held terminal event.
        pub(super) async fn held(&self, step: usize) {
            let held = |script: &Self| script.held.lock().unwrap().contains(&step).then_some(());
            self.when(held).await;
        }

        /// Replace the response of `step`, before it is served.
        pub(super) fn respond(&self, step: usize, events: Vec<ResponseEvent>) {
            let events = events.into_iter().map(Ok).collect();
            *self.steps[step].response.lock().unwrap() = Some(Ok(events));
        }

        pub(crate) fn release(&self, step: usize) {
            self.steps[step].gate.add_permits(1);
        }

        /// Waits for a step's request, then lets its response through.
        pub(super) async fn pass(&self, step: usize) -> ModelRequest {
            let request = self.request(step).await;
            self.release(step);
            request
        }

        /// Whether any step at or after `step` has been requested.
        pub(super) fn requested_from(&self, step: usize) -> bool {
            let served = self.served.lock().unwrap();
            served.iter().skip(step).any(Option::is_some)
        }

        pub(super) fn remaining(&self) -> usize {
            self.served
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request.is_none())
                .count()
        }

        pub(super) fn dropped(&self, context: &ContextId) -> bool {
            self.dropped.lock().unwrap().contains(context)
        }

        /// Once a context opened as `context` has been dropped.
        pub(super) async fn released(&self, context: &ContextId) {
            self.when(|script| script.dropped(context).then_some(()))
                .await;
        }
    }

    impl Provider for Script {
        fn open_context(
            &self,
            context: ContextId,
        ) -> Result<Box<dyn ProviderContext>, ProviderError> {
            self.opened.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(ScriptContext(
                self.this.upgrade().unwrap(),
                context,
            )))
        }
    }

    struct ScriptContext(Arc<Script>, ContextId);

    impl Drop for ScriptContext {
        fn drop(&mut self) {
            self.0.dropped.lock().unwrap().push(self.1.clone());
            self.0.changed.notify_waiters();
        }
    }

    impl ProviderContext for ScriptContext {
        fn invoke(&mut self, request: ModelRequest) -> ResponseStream {
            let script = self.0.clone();
            let step = {
                let mut served = script.served.lock().unwrap();
                let free = |(index, step): &(usize, &Step)| {
                    step.model
                        .is_none_or(|model| request.model.as_str() == model)
                        && served[*index].is_none()
                };
                let (step, _) = script
                    .steps
                    .iter()
                    .enumerate()
                    .find(free)
                    .expect("scripted response");
                let request = Arc::new(Served {
                    context_id: self.1.clone(),
                    request,
                });
                script.requests.lock().unwrap().push(request.clone());
                served[step] = Some(request);
                step
            };
            script.changed.notify_waiters();
            let started = async move {
                let gate = async move |script: Arc<Script>| {
                    script.steps[step].gate.acquire().await.unwrap().forget();
                };
                let midstream = script.steps[step].midstream;
                if !midstream {
                    gate(script.clone()).await;
                }
                let mut events = script.steps[step]
                    .response
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap()?;
                let split = if midstream {
                    events.len().saturating_sub(1)
                } else {
                    0
                };
                let rest = events.split_off(split);
                let held = stream::once(async move {
                    if midstream {
                        script.held.lock().unwrap().push(step);
                        script.changed.notify_waiters();
                        gate(script).await;
                    }
                    stream::iter(rest)
                });
                Ok::<_, ProviderError>(
                    Box::pin(stream::iter(events).chain(held.flatten())) as ResponseStream
                )
            };
            Box::pin(stream::once(started).try_flatten())
        }
    }

    pub(super) fn scripted_provider(
        requests: &Requests,
        responses: impl IntoIterator<Item = Vec<ResponseEvent>>,
    ) -> Arc<Script> {
        Script::new(responses.into_iter().map(Step::new), requests)
    }

    /// The root delegates to a child that launches a background script awaiting
    /// input, answers early, then answers `last`; the root then answers.
    pub(super) fn answered_child_with_work(last: &str) -> [Vec<ResponseEvent>; 5] {
        let script = json!({"source": "return await receive();", "bg": true});
        [
            response(vec![tool_call(
                0,
                "agent",
                "agent",
                json!({"prompt": "work"}),
            )]),
            response(vec![tool_call(0, "script", "script", script)]),
            answer("premature child answer"),
            answer(last),
            answer("root done"),
        ]
    }

    /// A session over `root` (sessions in `root/sessions`) answering from a script.
    pub(super) async fn scripted_session(
        responses: impl IntoIterator<Item = Vec<ResponseEvent>>,
    ) -> (tempfile::TempDir, Requests, SessionHandle) {
        let (root, script, session) = stepped_session(responses.into_iter().map(Step::new)).await;
        (root, script.requests.clone(), session)
    }

    /// A session whose provider can pause or fail at each requested step.
    pub(super) async fn stepped_session(
        steps: impl IntoIterator<Item = Step>,
    ) -> (tempfile::TempDir, Arc<Script>, SessionHandle) {
        let root = tempfile::tempdir().unwrap();
        let script = Script::new(steps, &Requests::default());
        let harness =
            test_harness(root.path(), &root.path().join("sessions"), script.clone()).await;
        (root, script, open_session(&harness).await)
    }

    /// A new session of `harness`, as a host creates one.
    pub(crate) async fn open_session(harness: &Harness) -> SessionHandle {
        harness.new_session(new_id()).await.unwrap()
    }

    impl SessionRuntime {
        /// The session's executor, sealed as it opened on a root in this process.
        pub(super) fn executor(&self) -> &ToolExecutor {
            &self
                .tools
                .get()
                .expect("a session whose tools are sealed")
                .executor
        }
    }

    #[derive(Clone)]
    pub(super) struct HangingProvider;

    #[derive(Default)]
    pub(super) struct RecordingQuestions {
        pub(super) batches: Arc<StdMutex<Vec<Vec<Question>>>>,
        pub(super) backgrounds: Arc<StdMutex<Vec<bool>>>,
        /// Every question's answer.
        pub(super) answer: String,
        /// Fail every batch, as a host dismissing it would.
        pub(super) cancel: bool,
    }

    cloned_provider!(HangingProvider);

    impl ProviderContext for HangingProvider {
        fn invoke(&mut self, _request: ModelRequest) -> ResponseStream {
            Box::pin(stream::pending())
        }
    }

    impl QuestionHandler for RecordingQuestions {
        fn ask(
            &self,
            _agent: AgentId,
            questions: Vec<Question>,
            background: bool,
        ) -> crate::agent::QuestionFuture {
            self.backgrounds.lock().unwrap().push(background);
            let answer = if self.cancel {
                Err(crate::agent::QuestionError::Failed(
                    "question cancelled".into(),
                ))
            } else {
                let answer = skyhook_display::agent::QuestionAnswer::Text(self.answer.clone());
                let reply = questions
                    .iter()
                    .map(|q| (q.header.clone(), answer.clone()))
                    .collect();
                self.batches.lock().unwrap().push(questions);
                Ok(reply)
            };
            Box::pin(async move { answer })
        }
    }

    /// Every message of a request, as the JSON text assertions search.
    pub(super) fn rendered(request: &ModelRequest) -> String {
        serde_json::to_string(&request.context).unwrap()
    }

    /// A leaf child of the root on the default test profile, in the session workspace.
    pub(super) fn child_launch(
        session: &SessionHandle,
        todos: Option<Vec<TodoItem>>,
    ) -> AgentLaunch {
        AgentLaunch::New {
            model: session.runtime.root_model(),
            delegation: None,
            todos,
            available_depth: 0,
            location: session.runtime.executor().root_location().clone(),
            mode: None,
            capabilities: session.runtime.capabilities.clone(),
            facts: None,
        }
    }

    /// Poll `future`, which stays pending throughout, until `ready` holds.
    pub(super) async fn pending_until<F: Future + ?Sized>(
        future: &mut std::pin::Pin<Box<F>>,
        mut ready: impl AsyncFnMut() -> bool,
    ) {
        bounded(async {
            loop {
                assert!(futures_util::poll!(future.as_mut()).is_pending());
                if ready().await {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    pub(super) fn turn(session: &SessionHandle, agent: &AgentId) -> Turn {
        session
            .runtime
            .agents(|agents| agents.get(agent).unwrap().turn.clone())
    }

    use super::agents::ChildLoop;
    pub(super) use super::agents::INTERRUPTED;

    /// Queue `command` for `agent`, as an owner or the host would.
    pub(super) async fn send(session: &SessionHandle, agent: &AgentId, command: AgentCommand) {
        let agent = agent.clone();
        let send = move |state: &mut CoreState| state.agents.send(&agent, command);
        assert!(session.runtime.store.live(send).await, "the agent runs");
    }

    /// Begin child `agent`'s invocation, as a launch whose prompt is committed does.
    pub(super) async fn begin(session: &SessionHandle, agent: &AgentId, done: ChildCompletion) {
        let agent = agent.clone();
        let begin = move |state: &mut CoreState| state.agents.begin(&agent, Some(done));
        session.runtime.store.live(begin).await;
    }

    /// Queue `command` for child `agent` in the change that starts its parked loop.
    pub(super) async fn unpark(session: &SessionHandle, agent: &AgentId, command: AgentCommand) {
        let target = agent.clone();
        let send = move |_: &CoreState| {
            Ok(Plan::new(Vec::new(), move |state, _| {
                state.agents.send(&target, command)
            }))
        };
        let sent = bounded(session.runtime.with_loops(agent, send)).await;
        assert!(sent.unwrap(), "the agent runs");
    }

    /// Wait until child `agent`'s loop parks.
    pub(super) async fn until_parked(session: &SessionHandle, agent: &AgentId) {
        let (key, agent) = (Key::Agent(agent.clone()), agent.clone());
        let parked = move |state: &CoreState| {
            let found = super::agents::child_loop(state, &agent);
            matches!(found, ChildLoop::Parked(..)).then_some(())
        };
        found(session, [key], parked).await;
    }

    impl SessionRuntime {
        /// Journal `message` as `agent`'s, whatever its turn.
        pub(super) async fn commit(
            &self,
            agent: &AgentId,
            message: Message,
        ) -> Result<MessageSeq, SessionError> {
            let event = SessionEvent::MessageCommitted { message };
            let committed = self.store.append(agent.clone(), event).await?;
            Ok(committed.sequence.message())
        }
    }

    /// How many commands `agent` has yet to take.
    pub(super) fn inbox(session: &SessionHandle, agent: &AgentId) -> usize {
        session
            .runtime
            .agents(|agents| agents.get(agent).unwrap().inbox.len())
    }

    /// Whether `agent` has deliveries pending.
    pub(super) fn pending(session: &SessionHandle, agent: &AgentId) -> bool {
        session
            .runtime
            .store
            .read(|state| state.jobs.has_pending(agent))
    }

    /// Wait until `agent` has deliveries pending.
    pub(super) async fn until_pending(session: &SessionHandle, agent: &AgentId) {
        let (key, agent) = (Key::Agent(agent.clone()), agent.clone());
        found(session, [key], move |state| {
            state.jobs.has_pending(&agent).then_some(())
        })
        .await;
    }

    /// Wait until a command or queued input waits for `agent`.
    pub(super) async fn until_queued(session: &SessionHandle, agent: &AgentId) {
        let (key, agent) = (Key::Agent(agent.clone()), agent.clone());
        found(session, [key], move |state| {
            let facts = state.agents.get(&agent)?;
            (!facts.inbox.is_empty() || !facts.queue.is_empty()).then_some(())
        })
        .await;
    }

    pub(super) fn assistant_commits(records: &[Arc<EventRecord>]) -> usize {
        count!(
            records,
            SessionEvent::MessageCommitted {
                message: Message::Assistant(_)
            }
        )
    }

    /// The rendered runtime state at the end of the request, without its tags.
    pub(super) fn request_runtime_state(request: &ModelRequest) -> String {
        use skyhook_display::provider::protocol::{Entry, State, StateLifetime};
        let Some(Entry::State(State {
            text: state,
            lifetime: StateLifetime::Current,
        })) = request.context.last()
        else {
            panic!("expected the request's own state at its end");
        };
        (crate::tests::tag_body(&skyhook_display::session::STATE, state))
            .expect("rendered state is tagged")
            .to_owned()
    }

    pub(super) fn test_config(
        workspace: &Path,
        sessions: &Path,
        provider: Arc<dyn Provider>,
        supports_images: bool,
    ) -> HarnessConfig {
        let (host, root) = ("test".parse().unwrap(), Root::Local(workspace.into()));
        test_config_as(host, root, sessions, provider, supports_images)
    }

    /// `test_config` for the application `host`, its sessions working at `root`.
    pub(super) fn test_config_as(
        host: skyhook_display::identity::HostName,
        root: Root,
        sessions: &Path,
        provider: Arc<dyn Provider>,
        supports_images: bool,
    ) -> HarnessConfig {
        let profile = ModelProfile {
            max_output: crate::tests::limit(16_384),
            ..crate::tests::profile("test", supports_images)
        };
        let models = models("test", provider, [("test", profile)]);
        HarnessConfig {
            coalescing: inbox::Coalescing::NONE,
            questions: Some(Arc::new(RecordingQuestions::default())),
            ..HarnessConfig::new(root, sessions, host, models, model_ref("test"))
        }
    }

    /// A test harness configuration whose `test` provider also serves `entries`.
    pub(super) fn serving<const N: usize>(
        root: &Path,
        provider: Arc<dyn Provider>,
        entries: [(&str, ModelProfile); N],
    ) -> HarnessConfig {
        let mut config = test_config(root, &root.join("sessions"), provider.clone(), false);
        config.models.extend(models("test", provider, entries));
        config
    }

    /// A root held on a child it interrupted mid-response, and the root's
    /// prompt; `after` scripts the requests that follow.
    pub(super) async fn held_on_interrupted_child(
        after: impl IntoIterator<Item = Step>,
    ) -> (
        tempfile::TempDir,
        Arc<Script>,
        SessionHandle,
        tokio::task::JoinHandle<Result<String, HarnessError>>,
        JobId,
    ) {
        let child = json!({"prompt": "child task", "depth": 0});
        let delegate = Step::new(response(vec![tool_call(0, "agent-0", "agent", child)]));
        let steps = [delegate, Step::new(Vec::new()).midstream()];
        let (root, provider, session) = stepped_session(steps.into_iter().chain(after)).await;
        let parent = spawn_prompt(&session, "delegate");
        provider.request(1).await;
        root_waiting(&session).await;
        assert_eq!(session.interrupt().await, 2);
        assert_eq!(turn(&session, &session.root), Turn::Held);
        let job = session.runtime.jobs.list(&session.root).await.unwrap()[0].id;
        (root, provider, session, parent, job)
    }

    /// Interrupt right behind the commit of the first record of `agent` from
    /// here on that `matches` accepts; how many it stopped.
    pub(super) async fn interrupt_on(
        session: &SessionHandle,
        agent: &AgentId,
        matches: fn(&SessionEvent) -> bool,
    ) -> impl Future<Output = usize> + use<> {
        let (interrupting, store) = (session.clone(), &session.runtime.store);
        on_commit(store, agent, matches, move || async move {
            interrupting.interrupt().await
        })
        .await
    }

    /// The root's child 1, spawned under a running owner job.
    pub(super) async fn spawned_child(session: &SessionHandle) -> (AgentId, JobId) {
        let child = session.root.child(1);
        let owner = owner(session, false).await;
        spawn_child(session, &child, owner).await;
        (child, owner)
    }

    /// Start `child` under `owner`, on its parent's model and prompted with nothing.
    pub(super) async fn spawn_child(session: &SessionHandle, child: &AgentId, owner: JobId) {
        let launch = child_launch(session, None);
        let runtime = session.runtime.clone();
        let prepared =
            launch::PreparedAgentLaunch::prepare(runtime, child.clone(), Some(owner), launch);
        prepared.await.unwrap().install(None).await.unwrap();
    }

    pub(super) fn input(
        text: &str,
        options: Selection,
        done: Option<ChildCompletion>,
    ) -> AgentCommand {
        AgentCommand::Input {
            input: queue::Input::prompt(text.into(), Vec::new(), options).unwrap(),
            done: done.map(RequestCompletion::Child),
        }
    }

    pub(super) async fn child_input(
        session: &SessionHandle,
        child: &AgentId,
        done: Option<ChildCompletion>,
    ) {
        send(session, child, input("task", Selection::default(), done)).await;
    }

    /// Prompt the root from a task.
    pub(super) fn spawn_prompt(
        session: &SessionHandle,
        text: &'static str,
    ) -> tokio::task::JoinHandle<Result<String, HarnessError>> {
        let session = session.clone();
        tokio::spawn(async move { session.prompt(text).await })
    }

    /// Wait until `find` finds what it looks for in the session's core state,
    /// which only what `keys` names changes.
    pub(super) async fn found<T: Send + 'static>(
        session: &SessionHandle,
        keys: impl IntoIterator<Item = Key>,
        find: impl Fn(&CoreState) -> Option<T> + Send + Sync + 'static,
    ) -> T {
        let wait = Wait::on(keys, find);
        bounded(session.runtime.store.until(wait)).await.unwrap()
    }

    /// Wait until `agent`'s activity is one `wanted` accepts.
    pub(super) async fn activity_is(
        session: &SessionHandle,
        agent: &AgentId,
        wanted: fn(&skyhook_display::session::AgentActivity) -> bool,
    ) {
        let (key, agent) = (Key::Agent(agent.clone()), agent.clone());
        let activity = move |state: &CoreState| {
            let activity = crate::agent::activity(state, &agent)?;
            wanted(&activity.state).then_some(())
        };
        found(session, [key], activity).await;
    }

    /// Wait until the root runs tools or waits on children.
    pub(super) async fn root_waiting(session: &SessionHandle) {
        use skyhook_display::session::AgentActivity::{Tools, WaitingChildren};
        let waiting = |state: &_| matches!(state, Tools | WaitingChildren);
        activity_is(session, &session.root, waiting).await;
    }

    /// Job `job` once `predicate` accepts it.
    pub(super) async fn until(
        session: &SessionHandle,
        job: JobId,
        predicate: impl Fn(&skyhook_display::job::JobEnvelope) -> bool + Send + Sync + 'static,
    ) -> skyhook_display::job::JobEnvelope {
        found(session, [Key::Job(job)], move |state| {
            crate::job::tests::job_snapshot(state, job).filter(&predicate)
        })
        .await
    }

    /// The first of `owner`'s jobs that `find` accepts, once there is one.
    pub(super) async fn job_found(
        session: &SessionHandle,
        owner: &AgentId,
        find: impl Fn(&skyhook_display::job::JobEnvelope) -> bool + Send + Sync + 'static,
    ) -> JobId {
        let first = move |_: &CoreState, jobs: Vec<skyhook_display::job::JobEnvelope>| {
            jobs.into_iter().find(|job| find(job)).map(|job| job.id)
        };
        jobs_found(session, owner, [], first).await
    }

    /// Wait until `find` finds what it looks for in the session's core state and
    /// what `owner`'s jobs are shown as, which only `owner` and what `keys` name
    /// change.
    pub(super) async fn jobs_found<T: Send + 'static>(
        session: &SessionHandle,
        owner: &AgentId,
        keys: impl IntoIterator<Item = Key>,
        find: impl Fn(&CoreState, Vec<skyhook_display::job::JobEnvelope>) -> Option<T>
        + Send
        + Sync
        + 'static,
    ) -> T {
        let owner = owner.clone();
        let keys: Vec<_> = std::iter::once(Key::Agent(owner.clone()))
            .chain(keys)
            .collect();
        let found = session.store().until_read(move |journal| {
            let shown = crate::job::tests::Shown::read(journal, owner);
            Wait::on(keys, move |state| find(state, shown.jobs(state)))
        });
        bounded(found).await.unwrap()
    }

    pub(super) async fn terminal(
        session: &SessionHandle,
        job: JobId,
    ) -> crate::job::tests::Hydrated {
        until(session, job, |job| job.state.is_terminal()).await;
        session.runtime.jobs.wait(job, true).await.unwrap()
    }

    /// Journal the start of the root's child `index`, as the agent tool would.
    pub(super) async fn start_child(
        session: &SessionHandle,
        index: u32,
        owner: Option<JobId>,
    ) -> AgentId {
        let workspace = &session.runtime.executor().root_location().workspace;
        let (store, workspace) = (&session.runtime.store, Path::new(workspace.as_str()));
        crate::session::tests::start_child(store, &session.root, index, owner, workspace).await
    }

    /// A running Agent-role job owning retained children and their questions.
    pub(super) async fn owner(session: &SessionHandle, background: bool) -> JobId {
        let jobs = &session.runtime.jobs;
        let spec = skyhook_display::job::JobSpec {
            accepts_input: true,
            background,
            role: skyhook_display::job::JobRole::Agent,
            ..crate::tests::job_spec("agent")
        };
        jobs.test_running(&session.root, spec).await.into_test_id()
    }

    /// Parks the root, so while it lives the idle root leaves a child's responses
    /// pending rather than consuming them.
    pub(super) struct QuietRoot<'a>(&'a SessionHandle);

    impl Drop for QuietRoot<'_> {
        fn drop(&mut self) {
            set_root_turn(self.0, Turn::Idle);
        }
    }

    pub(super) fn set_root_turn(session: &SessionHandle, turn: Turn) {
        let root = session.root.clone();
        let set = move |state: &mut CoreState| {
            // A failed session runs no agent.
            if let Some(facts) = state.agents.get_mut(&root) {
                facts.set_turn(turn);
            }
        };
        session.runtime.store.enqueue(set);
    }

    pub(super) fn quiet_root(session: &SessionHandle) -> QuietRoot<'_> {
        set_root_turn(session, Turn::Parked(TurnFailure::Cancelled));
        QuietRoot(session)
    }

    pub(super) async fn test_harness(
        workspace: &Path,
        sessions: &Path,
        provider: Arc<dyn Provider>,
    ) -> Harness {
        let config = test_config(workspace, sessions, provider, false);
        Harness::new(config).await.unwrap()
    }

    pub(super) async fn shutdown_session(session: SessionHandle) {
        bounded(session.shutdown()).await.unwrap();
        session.close().await.unwrap();
    }

    pub(crate) fn mode_name(name: &str) -> ModeName {
        name.parse().unwrap()
    }

    /// The edition of `mode`, whose instructions are text.
    pub(super) fn edition(
        mode: &skyhook_display::config::mode::Mode<crate::config::mode::Instructions>,
    ) -> skyhook_display::config::mode::Edition {
        use skyhook_display::config::mode::Written;
        skyhook_display::config::mode::Edition {
            capabilities: mode.capabilities.clone(),
            instructions: (mode.instructions.as_ref()).map(|text| text.written().unwrap().clone()),
            hint: mode.hint.clone(),
        }
    }

    /// A mode granting `capabilities`, with its `instructions` written out.
    pub(crate) fn mode(
        capabilities: &[Capability],
        instructions: Option<&str>,
    ) -> skyhook_display::config::mode::Mode<crate::config::mode::Instructions> {
        skyhook_display::config::mode::Mode {
            capabilities: listed(capabilities),
            instructions: instructions.map(|text| text.parse().unwrap()),
            hint: None,
            description: None,
        }
    }

    /// Modes of one, `held`, which grants `capabilities` but interaction, which the
    /// harness's question handler gives.
    pub(super) fn granting(capabilities: &[Capability]) -> Modes {
        let listed = capabilities
            .iter()
            .filter(|c| **c != Capability::Interactive);
        let held = mode(&listed.cloned().collect::<Vec<_>>(), None);
        Modes::of([(mode_name("held"), held)].into(), mode_name("held"))
    }

    pub(super) fn listed(
        capabilities: &[Capability],
    ) -> skyhook_display::tool::policy::ModeCapabilities {
        let set: CapabilitySet = capabilities.iter().cloned().collect();
        set.try_into().unwrap()
    }

    /// A model under the `test` provider.
    pub(super) fn model_ref(name: &str) -> ModelRef {
        format!("test/{name}").parse().unwrap()
    }

    /// [`model_ref`], chosen alone.
    pub(super) fn model_choice(name: &str) -> ModelChoice {
        model_ref(name).into()
    }

    /// Sessions served by `provider` as `test`'s `large`, `small`, `coder` and `mini`,
    /// started in `alpha`, which starts on `large` and offers it and `small`, beside
    /// `beta`, which starts on `coder` and offers it and `mini`.
    pub(in crate::agent) fn two_delegations(
        workspace: &Path,
        provider: Arc<dyn Provider>,
    ) -> HarnessConfig {
        use skyhook_display::config::delegation::Delegation;
        let served = ["large", "small", "coder", "mini"];
        let served = served.map(|name| (name, crate::tests::profile(name, false)));
        let delegation = |name: &str, model: &str, children: [(&str, &str); 2]| {
            let children = children.map(|(name, hint)| (model_ref(name), hint.parse().unwrap()));
            let delegation = Delegation {
                model: model_ref(model),
                children: children.into_iter().collect(),
            };
            (name.parse().unwrap(), delegation)
        };
        let delegations = [
            delegation("alpha", "large", [("large", "Deep"), ("small", "Quick")]),
            delegation("beta", "coder", [("coder", "Edits"), ("mini", "Bulk")]),
        ];
        HarnessConfig {
            delegations: delegations.into(),
            starts: ModelChoice::Delegation("alpha".parse().unwrap()),
            ..serving(workspace, provider, served)
        }
    }

    /// The models `request`'s agent tool offers for a child.
    pub(in crate::agent) fn offered_models(request: &ModelRequest) -> serde_json::Value {
        let agent = request.tools.iter().find(|tool| tool.name == "agent");
        agent.unwrap().input_schema["properties"]["model"]["enum"].clone()
    }

    /// Sessions on `provider`'s `root` and `child` models, both served by `served`, whose
    /// roots start on `root` in a delegation offering both, each hinted by its own name.
    pub(in crate::agent) fn delegating(
        workspace: &Path,
        provider: &str,
        served: Arc<dyn Provider>,
        supports_images: bool,
    ) -> HarnessConfig {
        let names = ["root", "child"];
        let profiles = names.map(|model| (model, crate::tests::profile(model, supports_images)));
        let models = models(provider, served, profiles);
        let model = |model: &str| format!("{provider}/{model}").parse::<ModelRef>().unwrap();
        let children = names.map(|name| (model(name), name.parse().unwrap()));
        let delegation = skyhook_display::config::delegation::Delegation {
            model: model("root"),
            children: children.into_iter().collect(),
        };
        let name: skyhook_display::config::delegation::DelegationName = "both".parse().unwrap();
        let (host, root) = ("test".parse().unwrap(), Root::Local(workspace.into()));
        let sessions = workspace.join("sessions");
        HarnessConfig {
            delegations: [(name.clone(), delegation)].into(),
            ..HarnessConfig::new(root, sessions, host, models, ModelChoice::Delegation(name))
        }
    }

    /// `entries`, served by `provider` as the provider `name`, each named `name/model`.
    pub(crate) fn models<const N: usize>(
        name: &str,
        provider: Arc<dyn Provider>,
        entries: [(&str, ModelProfile); N],
    ) -> indexmap::IndexMap<ModelRef, crate::provider::ModelEntry> {
        let name: ProviderName = name.parse().unwrap();
        let entry = |(model, profile): (&str, ModelProfile)| {
            let provider = provider.clone();
            let model = ModelRef::new(name.clone(), model.parse().unwrap());
            (model, crate::provider::ModelEntry { profile, provider })
        };
        entries.into_iter().map(entry).collect()
    }

    /// A normal finish: tool use when any item is a call, otherwise an answer.
    pub(crate) fn response(items: Vec<AssistantItem>) -> Vec<ResponseEvent> {
        vec![ResponseEvent::End(
            skyhook_display::provider::protocol::Completion::finished(items).unwrap(),
        )]
    }

    /// An abnormal end keeping `items`, which must not include calls.
    pub(super) fn cut(items: Vec<AssistantItem>, reason: CutReason) -> Vec<ResponseEvent> {
        vec![ResponseEvent::End(
            skyhook_display::provider::protocol::Completion::cut(items, reason).unwrap(),
        )]
    }

    pub(crate) fn answer(text: impl Into<String>) -> Vec<ResponseEvent> {
        response(vec![AssistantItem::text("answer", 0, text)])
    }

    pub(super) async fn next_recovery(
        events: &mut tokio::sync::broadcast::Receiver<skyhook_display::session::ObservedEvent>,
    ) -> Arc<skyhook_display::session::EventRecord> {
        bounded(async {
            loop {
                if let RuntimeEvent::Record(record) = events.recv().await.unwrap().event
                    && matches!(
                        record.event,
                        SessionEvent::ModelFailed {
                            failure: skyhook_display::session::AttemptFailure::Retrying { .. },
                            ..
                        }
                    )
                {
                    return record;
                }
            }
        })
        .await
    }

    /// A provisional delta into the single block of item `item`.
    pub(super) fn delta(item: &str, kind: ItemKind, text: &str) -> ResponseEvent {
        ResponseEvent::Delta {
            block: BlockRef::single(item),
            kind,
            text: text.into(),
        }
    }

    /// A tool call item `tool-{position}` invoking `name` with call id `id`.
    pub(crate) fn tool_call(
        position: u32,
        id: &str,
        name: &str,
        arguments: serde_json::Value,
    ) -> AssistantItem {
        let call = ToolCall::new(id, name, arguments).unwrap();
        AssistantItem::tool_call(format!("tool-{position}"), position, call)
    }

    /// An `agent` call `id` delegating "`id` task" with `depth` levels below it.
    pub(super) fn delegation(id: &str, depth: u32) -> AssistantItem {
        let arguments = json!({"prompt": format!("{id} task"), "depth": depth});
        tool_call(0, id, "agent", arguments)
    }

    pub(super) fn todo(text: &str, status: skyhook_display::session::TodoStatus) -> TodoItem {
        TodoItem {
            text: text.parse().unwrap(),
            status,
        }
    }

    /// Enqueue one batch, as a caller that has seen everything so far.
    pub(crate) async fn enqueue_prompts(
        session: &SessionHandle,
        prompts: Vec<Queued>,
    ) -> Result<Vec<RowId>, HarnessError> {
        enqueue_at(session, prompts, Seen::At(session.store().revision())).await
    }

    /// Admit one batch and enqueue it, as a caller that had `seen` what it did.
    pub(crate) async fn enqueue_at(
        session: &SessionHandle,
        prompts: Vec<Queued>,
        seen: Seen,
    ) -> Result<Vec<RowId>, HarnessError> {
        session.enqueue(prompts, seen, None).await
    }

    pub(super) fn recoverable() -> ProviderError {
        skyhook_display::provider::ProviderErrorKind::Transport.error("scripted connection lost")
    }

    /// Run `operation`, letting each retried failure's backoff elapse once it is
    /// journaled: what a retry does is under test, not how long it waits.
    pub(super) async fn retrying<T>(
        session: &SessionHandle,
        operation: impl Future<Output = T>,
    ) -> T {
        let mut updates = session.store().observe().updates;
        let mut operation = std::pin::pin!(operation);
        loop {
            tokio::select! {
                output = &mut operation => return output,
                update = updates.recv() => {
                    if let RuntimeEvent::Record(record) = update.expect("the observer keeps up").event {
                        elapse_backoff(&record).await;
                    }
                }
            }
        }
    }

    /// Let the backoff a retried failure `record` waits out elapse.
    pub(super) async fn elapse_backoff(record: &EventRecord) {
        let backoff = match &record.event {
            SessionEvent::ModelFailed {
                failure: skyhook_display::session::AttemptFailure::Retrying { delay, .. },
                ..
            } => Duration::from_millis(delay.millis()),
            // The record does not say which attempt failed: the longest backoff.
            SessionEvent::CompactionFailed { error, .. } if error.retryable() => {
                compact::RETRY_BACKOFF * u32::from(compact::MAX_COMPACTION_ATTEMPTS)
            }
            _ => return,
        };
        crate::tests::elapse(backoff).await;
    }

    /// A valid, otherwise empty compaction continuation.
    pub(super) fn summary_json() -> serde_json::Value {
        json!({
            "objective": "Continue the user's task.", "user_instructions": [],
            "session_rules": [], "plan": [], "resumption_point": "Continue the user's task.",
            "completed_work": [], "findings": [], "decisions": [], "open_issues": [],
            "next_actions": [], "running_work": [], "recovery_details": [], "jobs": [],
            "additional_context": [], "todo_reconciliation": [], "todos": []
        })
    }

    pub(super) fn last_tool_results(request: &ModelRequest) -> &[ToolResult] {
        let Some(Sent::Tool(results)) = request.messages().last() else {
            panic!("expected tool results at the end of the history");
        };
        results
    }

    pub(super) fn builder(root: &Path, requests: Requests) -> HarnessConfig {
        let provider = scripted_provider(&requests, [answer("done"), answer("done")]);
        HarnessConfig {
            max_child_depth: 1,
            ..test_config(root, &root.join("sessions"), provider, false)
        }
    }

    /// A harness whose sessions work on a root a connector reaches, answering from a
    /// script. The root is served from `directory`, which holds an instruction file and
    /// a skill of its own, and is neither where this process works nor where the
    /// sessions are kept.
    pub(super) struct ServedRoot {
        _scratch: tempfile::TempDir,
        pub(super) directory: PathBuf,
        pub(super) connector: Arc<crate::remote::tests::ServingConnector>,
        pub(super) requests: Requests,
        pub(super) harness: Harness,
    }

    impl ServedRoot {
        /// Stop serving `session`'s root, as a worker that went away does, once the
        /// session's end of the connection has read that it is gone.
        pub(super) async fn cut(&self, session: &SessionHandle) {
            self.connector.cut();
            let crate::target::Machine::Root(root) = session.runtime.router.root() else {
                panic!("a served session's root is reached through its connector");
            };
            root.until_lost().await;
        }
    }

    pub(super) async fn served_root(
        responses: impl IntoIterator<Item = Vec<ResponseEvent>>,
    ) -> ServedRoot {
        served_root_with(responses, Default::default(), |config, _| config).await
    }

    /// What a root keeps of a configuration file that writes `text`.
    pub(super) fn root_file(text: &str) -> skyhook_config::file::RootFile {
        let file = skyhook_config::yaml::read(text, None).unwrap();
        crate::config::workspace::root_file(&file, None).unwrap()
    }

    /// [`served_root`], its root keeping `file` of its configuration file, its harness
    /// as `configured` for the directory served.
    pub(super) async fn served_root_with(
        responses: impl IntoIterator<Item = Vec<ResponseEvent>>,
        file: skyhook_config::file::RootFile,
        configured: impl FnOnce(HarnessConfig, &Path) -> HarnessConfig,
    ) -> ServedRoot {
        let scratch = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(scratch.path())
            .unwrap()
            .join("served");
        let skill = directory.join(".agents/skills/demo");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "Demo instructions.").unwrap();
        std::fs::write(directory.join("AGENTS.md"), "served rules").unwrap();
        let connector = crate::remote::tests::ServingConnector::configured(&directory, file, None);
        let requests = Requests::default();
        let provider = scripted_provider(&requests, responses);
        let (host, root) = ("test".parse().unwrap(), Root::Remote(connector.clone()));
        let sessions = scratch.path().join("sessions");
        let config = test_config_as(host, root, &sessions, provider, false);
        let harness = Harness::new(configured(config, &directory));
        ServedRoot {
            harness: harness.await.unwrap(),
            _scratch: scratch,
            directory,
            connector,
            requests,
        }
    }

    /// A session in the scratch place is offered the host's skills alone: the directories
    /// above its scratch directory are the host's, not a workspace's.
    #[tokio::test]
    async fn a_scratch_session_is_offered_no_skill_above_its_directory() {
        let above = tempfile::tempdir().unwrap();
        let skill = above.path().join(".agents/skills/operator");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "The operator's own.").unwrap();
        let provider = scripted_provider(&Requests::default(), []);
        let (host, sessions) = ("test".parse().unwrap(), above.path().join("sessions"));
        let config = test_config_as(host, Root::Scratch, &sessions, provider, false);
        let harness = Harness::new(config).await.unwrap();
        let session = open_session(&harness).await;
        let capabilities = skyhook_display::tool::policy::Capability::ALL
            .into_iter()
            .collect();
        let registry = session.runtime.executor().registry();
        let surface = registry.surface_for_agent(&capabilities, Default::default(), &session.root);
        let offered: Vec<_> = surface.every().map(|(tool, _)| tool).collect();
        assert!(!offered.contains(&"skill"), "{offered:?}");
        shutdown_session(session).await;
    }

    /// The scratch place reads no repository: whatever `.git` a session writes in its
    /// scratch directory, naming another directory as its git directory, its common
    /// directory or its objects' alternates, the directory is diffed as in no repository,
    /// listed with no marks, `.git` an ordinary entry, and searched with no ignore rules,
    /// so the host's process reads nothing the redirect names.
    #[tokio::test]
    async fn a_scratch_place_reads_no_repository() {
        use skyhook_base::workspace::{Diffed, Node};
        use skyhook_root::Base;
        let above = tempfile::tempdir().unwrap();
        let provider = scripted_provider(&Requests::default(), []);
        let (host, sessions) = ("test".parse().unwrap(), above.path().join("sessions"));
        let config = test_config_as(host, Root::Scratch, &sessions, provider, false);
        let harness = Harness::new(config).await.unwrap();
        let session = open_session(&harness).await;
        let files = session.runtime.router.root_files(&session.root);
        let facts = session.runtime.router.root().known_facts().unwrap();
        let scratch = std::path::PathBuf::from(facts.authorization_root.as_str());
        let elsewhere = above.path().join("elsewhere");
        let skeleton = |dir: &std::path::Path| {
            std::fs::create_dir_all(dir.join("objects/info")).unwrap();
            std::fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        };
        skeleton(&elsewhere);
        let dot = scratch.join(".git");
        let gitdir = |dot: &std::path::Path| {
            std::fs::write(dot, format!("gitdir: {}\n", elsewhere.display())).unwrap();
        };
        let common = |dot: &std::path::Path| {
            std::fs::create_dir(dot).unwrap();
            std::fs::write(dot.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(dot.join("commondir"), elsewhere.to_str().unwrap()).unwrap();
        };
        let alternates = |dot: &std::path::Path| {
            skeleton(dot);
            let objects = elsewhere.join("objects");
            std::fs::write(
                dot.join("objects/info/alternates"),
                objects.to_str().unwrap(),
            )
            .unwrap();
        };
        let dir = skyhook_base::path::TargetPath::new(scratch.to_str().unwrap());
        std::fs::write(scratch.join(".gitignore"), "*\n").unwrap();
        let redirects: [&dyn Fn(&std::path::Path); 3] = [&gitdir, &common, &alternates];
        for redirect in redirects {
            redirect(&dot);
            let diffed = files
                .diff(Base::Head(Default::default()), Default::default())
                .await
                .unwrap();
            assert!(matches!(diffed, Ok(Diffed::NotARepository)), "{diffed:?}");
            let listing = files.tree(dir.clone()).await.unwrap().unwrap();
            assert_eq!(listing.changed, None);
            let mut names: Vec<_> = (listing.nodes.iter())
                .map(|node| match node {
                    Node::Held {
                        entry, mark: None, ..
                    } => entry.name.as_str(),
                    marked => panic!("{marked:?}"),
                })
                .collect();
            names.sort();
            assert_eq!(names, [".git", ".gitignore"]);
            let found = files
                .find(dir.clone(), ".gitignore".to_owned())
                .await
                .unwrap();
            assert_eq!(found.unwrap().paths, [".gitignore"]);
            match dot.is_dir() {
                true => std::fs::remove_dir_all(&dot).unwrap(),
                false => std::fs::remove_file(&dot).unwrap(),
            }
        }
        shutdown_session(session).await;
    }

    /// A session on a root its host connects gets the machines its host links as targets,
    /// the host's targets over them and the targets of the configuration file that root
    /// was given over both, handed over by it, each replacing one of its name. A target
    /// whose route is refused beside the others is no part of it, nor is one routed
    /// through it. The name of the machine the session is rooted on, which is no target
    /// of its, means the session's root as an origin, and nothing in another session.
    #[tokio::test]
    async fn a_connected_root_gets_its_hosts_machines_and_its_own_files_targets() {
        struct Linked(Option<&'static str>);
        impl crate::remote::MachineHost for Linked {
            fn machines(
                &self,
            ) -> futures_util::future::BoxFuture<
                '_,
                Result<crate::remote::Machines, crate::remote::ConnectorError>,
            > {
                let mut targets = vec![
                    crate::target::tests::daemon("gpu", 1),
                    crate::target::tests::daemon("build", 2),
                ];
                let root = self.0.map(|name| {
                    targets.push(crate::target::tests::daemon(name, 3));
                    skyhook_base::machine::MachineId(3)
                });
                Box::pin(async move { Ok(crate::remote::Machines { targets, root }) })
            }

            fn connect(
                &self,
                _: crate::remote::MachineRequest,
            ) -> futures_util::future::BoxFuture<
                '_,
                Result<crate::remote::Lent, crate::remote::ConnectorError>,
            > {
                Box::pin(async { Err(crate::remote::tests::Said("never connected".into()).into()) })
            }
        }
        let host = "build:\n  host: host.example\n  transport: {ssh: {}}\nlab:\n  host: lab.example\n  transport: {ssh: {}}\n  origin: gpu\nhomed:\n  host: homed.example\n  transport: {ssh: {}}\n  origin: home\n";
        let file = "targets:\n  deep:\n    host: deep.example\n    transport: {ssh: {}}\n    origin: far\n  far:\n    host: far.example\n    transport: {ssh: {}}\n    via: nowhere\n";
        for (rooted, listed) in [
            (Some("home"), &["build", "gpu", "homed", "lab"][..]),
            (None, &["build", "gpu", "lab"]),
        ] {
            let host: crate::target::TargetsConfig = skyhook_config::yaml::parse(host).unwrap();
            let served = served_root_with([], root_file(file), |config, _| HarnessConfig {
                targets: host,
                machines: Some(Arc::new(Linked(rooted))),
                ..config
            })
            .await;
            let session = bounded(served.harness.new_session(new_id())).await.unwrap();
            let targets = (session.runtime.router).targets(crate::target::TargetRegistry::list);
            let names = Vec::from_iter(targets.iter().map(|target| target.name.as_str()));
            assert_eq!(names, listed, "{rooted:?}");
            let reached = |name: &str| {
                let target = targets.iter().find(|target| target.name.as_str() == name);
                let target = target.unwrap();
                (
                    target.endpoint.clone(),
                    target.origin().map(ToString::to_string),
                )
            };
            let build = reached("build").0;
            assert!(
                matches!(build, skyhook_config::target::Endpoint::Remote(_)),
                "{build:?}"
            );
            let gpu = skyhook_config::target::Endpoint::Daemon(skyhook_base::machine::MachineId(1));
            assert_eq!(reached("gpu"), (gpu, None));
            assert_eq!(reached("lab").1.as_deref(), Some("gpu"));
            if rooted.is_some() {
                assert_eq!(reached("homed").1, None);
            }
            shutdown_session(session).await;
        }
    }

    /// What a session's workspace's file gives it is laid over its root's own file: a
    /// target or an MCP server of a name both define is the workspace's whole, and every
    /// other of either is kept.
    #[tokio::test]
    async fn a_workspaces_targets_and_servers_are_laid_over_the_roots_own() {
        let target = |name: &str, host: &str| {
            format!("  {name}:\n    host: {host}\n    transport: {{ssh: {{}}}}\n")
        };
        let server = |name: &str, url: &str| {
            format!("  {name}: {{transport: streamable_http, url: '{url}'}}\n")
        };
        let own = format!(
            "targets:\n{}{}mcp:\n{}{}",
            target("db", "db.example"),
            target("jump", "jump.example"),
            server("docs", "http://127.0.0.1:1/own"),
            server("own", "http://127.0.0.1:1/own")
        );
        let workspace = format!(
            "targets:\n{}{}mcp:\n{}",
            target("db", "db.internal"),
            target("web", "web.internal"),
            "  docs: {transport: stdio, start_command: [skyhook-workspace-docs]}\n"
        );
        let workspace = root_file(&workspace);
        let given = |config, _: &Path| HarnessConfig {
            workspace,
            ..config
        };
        let served = served_root_with([], root_file(&own), given).await;
        let session = bounded(served.harness.new_session(new_id())).await.unwrap();
        bounded(session.runtime.tools()).await.unwrap();
        let targets = (session.runtime.router).targets(crate::target::TargetRegistry::list);
        let hosts = targets.iter().map(|target| {
            let host = target.remote().map(|remote| remote.host.to_string());
            (target.name.to_string(), host.unwrap_or_default())
        });
        let hosts = Vec::from_iter(hosts);
        let expected = [
            ("db", "db.internal"),
            ("jump", "jump.example"),
            ("web", "web.internal"),
        ];
        let expected = expected.map(|(name, host)| (name.to_owned(), host.to_owned()));
        assert_eq!(hosts, expected);
        // The workspace's `docs` starts a command where the root's reached an address.
        let servers = session.store().observe().snapshot.mcp;
        let failed = |name: &str| match &servers[name] {
            skyhook_display::mcp::McpServerStatus::Failed(why) => why.to_string(),
            status => panic!("{name} failed to start: {status:?}"),
        };
        assert_eq!(
            Vec::from_iter(servers.keys().map(String::as_str)),
            ["docs", "own"]
        );
        assert!(failed("docs").contains("not found"), "{servers:?}");
        assert!(failed("own").contains("connection refused"), "{servers:?}");
        shutdown_session(session).await;
    }

    /// A target of the system's layer routed through one the root's own file redefines is
    /// no part of a session rooted there; one of the system's that is routed through
    /// nothing else is.
    #[tokio::test]
    async fn a_system_target_routed_through_the_root_files_redefinition_is_left_out() {
        let host = "bastion:\n  host: bastion.example\n  transport: {ssh: {}}\nkept:\n  host: kept.example\n  transport: {ssh: {}}\nprod:\n  host: prod.example\n  transport: {ssh: {}}\n  origin: bastion\n";
        let mut host: crate::target::TargetsConfig = skyhook_config::yaml::parse(host).unwrap();
        for entry in host.entries.values_mut() {
            entry.layer = skyhook_base::decode::Layer::System;
        }
        let file = "targets:\n  bastion:\n    host: mine.example\n    transport: {ssh: {}}\n";
        let targets = |config, _: &Path| HarnessConfig {
            targets: host,
            ..config
        };
        let served = served_root_with([], root_file(file), targets).await;
        let session = bounded(served.harness.new_session(new_id())).await.unwrap();
        let targets = (session.runtime.router).targets(crate::target::TargetRegistry::list);
        let targets = Vec::from_iter(targets.into_iter().map(|target| target.name.to_string()));
        assert_eq!(targets, ["bastion", "kept"]);
        let warnings = session.store().observe().snapshot.warnings;
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("`prod`") && warning.contains("system")),
            "{warnings:?}"
        );
        shutdown_session(session).await;
    }

    /// A reopened session's configured targets are what its configuration now gives it,
    /// judged as a new session's are: one the configuration no longer defines is gone,
    /// one it now leaves out is left out, and one the session added itself stays unless
    /// its route passes through one of those. A displaced route is distinguished from a
    /// removed target. One defined otherwise is taken at its next revision, one defined
    /// alike stays at its own, and each reads the password the configuration now gives.
    #[tokio::test]
    async fn a_reopened_session_has_the_configured_targets_its_configuration_now_gives() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let build = |targets: &str, system: &[&str]| {
            let mut targets: crate::target::TargetsConfig =
                skyhook_config::yaml::parse(targets).unwrap();
            for name in system {
                targets.entries.get_mut(*name).unwrap().layer = skyhook_base::decode::Layer::System;
            }
            let provider = scripted_provider(&Requests::default(), [answer("done")]);
            Harness::new(HarnessConfig {
                targets,
                ..test_config(root.path(), &sessions, provider, false)
            })
        };
        let target = |name: &str, host: &str| {
            format!("{name}:\n  host: {host}\n  transport: {{ssh: {{}}}}\n")
        };
        let secret = |name: &str, host: &str, password: &str| {
            format!("{name}:\n  host: {host}\n  transport: {{ssh: {{password: {password}}}}}\n")
        };
        let prod = format!("{}  origin: bastion\n", target("prod", "prod.example"));
        let before = [
            secret("bastion", "system.example", "old"),
            secret("steady", "steady.example", "first"),
            target("gone", "gone.example"),
        ];
        let session = build(
            &[prod.clone(), before.concat()].concat(),
            &["bastion", "prod"],
        );
        let session = session.await.unwrap().new_session(new_id()).await.unwrap();
        bounded(session.prompt("start")).await.unwrap();
        let subject = crate::tool::authorization::AuthorizationSubject {
            agent: AgentId::root(session.id()),
            job: JobId::new(1).unwrap(),
            parent: None,
            capabilities: Default::default(),
            cancellation: Default::default(),
        };
        for (name, origin) in [("own", None), ("behind", Some("gone"))] {
            let config =
                json!({"host": "mine.example", "transport": {"ssh": {}}, "origin": origin});
            let config: skyhook_config::target::TargetConfig =
                serde_json::from_value(config).unwrap();
            let added = config
                .check(name.into(), crate::target::Source::Session)
                .unwrap();
            bounded(session.runtime.router.add(added, &subject))
                .await
                .unwrap();
        }
        let id = session.id();
        shutdown_session(session).await;
        let after = [
            prod,
            secret("bastion", "user.example", "new"),
            secret("steady", "steady.example", "second"),
        ];
        let after = after.concat();
        let resumed = build(&after, &["prod"])
            .await
            .unwrap()
            .resume_session(id)
            .await
            .unwrap();
        assert_eq!(bounded(resumed.prompt("again")).await.unwrap(), "done");
        let targets = (resumed.runtime.router).targets(crate::target::TargetRegistry::list);
        let targets = Vec::from_iter(targets.into_iter().map(|target| target.name.to_string()));
        assert_eq!(targets, ["bastion", "own", "steady"]);
        let held = |name: &str| {
            let (router, name) = (&resumed.runtime.router, name.parse().unwrap());
            let revision = router.resolve(&name).unwrap().destination.revision;
            (revision, router.password(&name))
        };
        let literal =
            |text: &str| Some(Ok(skyhook_worker::secret::Credential::Literal(text.into())));
        assert_eq!(held("bastion"), (2, literal("new")));
        assert_eq!(held("steady"), (1, literal("second")));
        let mut granted = CapabilitySet::default();
        granted.insert(Capability::Targets);
        let executor = resumed
            .runtime
            .executor()
            .clone()
            .with_capabilities(granted);
        let failure = async |target: &str| {
            let read = json!({"path": "file", "target": target});
            let failed = executor.execute(resumed.root.clone(), "read", read, None);
            let failed = bounded(failed).await.unwrap_err().diagnostic();
            failed.render(CapabilitySet::default().target_view())
        };
        let unknown = failure("unknown").await;
        assert_eq!(failure("gone").await, unknown);
        for (target, cause) in [("prod", "system"), ("behind", "origin")] {
            let failed = failure(target).await;
            assert!(
                failed.contains("unavailable") && failed.contains(cause),
                "{failed}"
            );
        }
        shutdown_session(resumed).await;
    }

    /// A new session on a root its host connects is told where that root says it
    /// works, and given the instruction file and the skills the root keeps there: none
    /// of it is read on this process's machine.
    #[tokio::test]
    async fn a_new_session_reads_its_workspace_on_a_connected_root() {
        let served = served_root([answer("done")]).await;
        let session = bounded(served.harness.new_session(new_id())).await.unwrap();
        assert_eq!(bounded(session.prompt("go")).await.unwrap(), "done");
        let request = served.requests.lock().unwrap()[0].clone();
        let system = &request.system[0].text;
        let workspace = format!("workspace:{}", served.directory.display());
        assert!(system.contains(&workspace), "{system}");
        let instructions = "workspace AGENTS.md:\nserved rules";
        assert!(system.contains(instructions), "{system}");
        assert!(request.tools.iter().any(|tool| tool.name == "skill"));
        assert_eq!(served.connector.connects(), 1);
        shutdown_session(session).await;
    }
}
