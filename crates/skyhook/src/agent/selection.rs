//! Model and mode selection: adopting an input's selection, applying the configured
//! modes and what sending an agent into one changes, the system prompt and context
//! an agent opens with, and how the configuration has moved on from the model and
//! mode a reopened session recorded.

use super::{AgentContext, Boundary, HarnessError, Selection, SessionRuntime, TurnContext};
use crate::provider::ModelEntry;
use crate::session::{AppliedMode, Command, CoreState, Plan};
use skyhook_display::config::mode::ModeName;
use skyhook_display::identity::AgentId;
use skyhook_display::provider::model::ModelRef;
use skyhook_display::provider::protocol::SystemSegment;
use skyhook_display::session::Message;
use skyhook_display::session::SessionEvent;
use skyhook_display::tool::policy::CapabilitySet;

/// The model last chosen for an agent's work that names none, from the next work it
/// takes, until a submission that names its own supersedes it.
#[derive(Clone, Default)]
pub(super) struct Chosen(Option<super::SessionModel>);

impl Chosen {
    /// Choose `model`, in place of an older choice.
    pub(super) fn choose(&mut self, model: super::SessionModel) {
        self.0 = Some(model);
    }

    /// Take a submission under `selection`, whose model, where it names one, is newer
    /// than the choice.
    pub(super) fn submitted(&mut self, selection: &Selection) {
        if selection.model.is_some() {
            self.0 = None;
        }
    }

    /// The model work that names `named` runs on: that one, as it was selected when
    /// the work was sent, else the choice.
    pub(super) fn over(&self, named: Option<ModelRef>) -> Option<ModelRef> {
        named.or_else(|| self.0.as_ref().map(|model| model.name.clone()))
    }
}

/// A resolved model and mode selection, journaled with the input it applies to.
pub(in crate::agent) struct Selected {
    pub(super) events: Vec<(AgentId, SessionEvent)>,
    pub(super) replacement: Option<AgentContext>,
    pub(super) mode: Option<ModeChange>,
}

impl Selected {
    /// Install what the journal now records: the replacement context and the
    /// mode with its grants.
    pub(super) fn install(self, turn: &mut TurnContext<'_>, context: &mut AgentContext) {
        if let Some(replacement) = self.replacement {
            *context = replacement;
        }
        if let Some(ModeChange {
            mode, capabilities, ..
        }) = self.mode
        {
            (turn.settings.mode, turn.settings.capabilities) = (Some(mode), capabilities);
        }
    }
}

/// A mode application that changes what an agent runs: a different mode, a new
/// edition of its own, or different grants under the live configuration.
pub(super) struct ModeChange {
    pub(super) mode: AppliedMode,
    pub(super) depth: usize,
    pub(super) capabilities: CapabilitySet,
    /// The facts the mode rendered with, which the root's new prompt is built with too.
    pub(super) facts: Option<skyhook_worker::target::Facts>,
}

impl ModeChange {
    pub(super) fn event(&self) -> SessionEvent {
        SessionEvent::ModeChanged {
            mode: self.mode.selection(),
            capabilities: self.capabilities.clone(),
        }
    }
}

impl SessionRuntime {
    /// What sending `agent`, which runs `current`, into the configured `name` changes;
    /// `None` when it already runs the edition it renders now with what it grants now.
    /// Its prompt was rendered for the grant last journaled, so a live ceiling that
    /// narrows or widens that grant, as a host without the user does, changes it too.
    /// Only a root changes mode, and the mode renders with the `facts` its machine
    /// reported, where they are known.
    pub(super) fn mode_change(
        &self,
        agent: &AgentId,
        current: Option<&AppliedMode>,
        name: &ModeName,
        facts: Option<skyhook_worker::target::Facts>,
    ) -> Result<Option<ModeChange>, HarnessError> {
        let held = self.store.read(|state| {
            let location = state.contracts.get(agent)?.location.clone();
            let (depth, _) = self.granted(state, agent)?;
            Some((
                location,
                depth,
                state.agent_states.get(agent)?.capabilities.clone(),
            ))
        });
        let (location, depth, rendered) =
            held.ok_or_else(|| HarnessError::NoRecordedModel(agent.clone()))?;
        let (mode, granted) = self.applied(
            name,
            agent.depth(),
            &location,
            depth,
            &self.capabilities,
            facts.clone(),
        )?;
        let unchanged = current == Some(&mode) && rendered == granted;
        Ok((!unchanged).then_some(ModeChange {
            mode,
            depth,
            capabilities: granted,
            facts,
        }))
    }

    /// The mode the root runs next: the one `requested`, else its own as configured
    /// now, or the default mode once the configuration no longer has its own.
    pub(super) fn root_mode(
        &self,
        current: Option<&AppliedMode>,
        requested: Option<ModeName>,
    ) -> ModeName {
        requested.unwrap_or_else(|| {
            let modes = &self.harness.modes;
            let kept = current.filter(|current| modes.modes.contains_key(&current.name));
            kept.map_or(&modes.default, |current| &current.name).clone()
        })
    }

    /// Whether the root runs a mode the configuration has since changed, which
    /// the next work that runs it adopts, or a model it no longer has, which
    /// refuses that work.
    pub(super) fn root_outdated(&self, root: &AgentId) -> bool {
        let held = self.held(root, |contract, _, _| {
            let gone = !self.harness.models.contains_key(&contract.profile.name);
            (contract.mode.clone(), gone)
        });
        let Some((current, gone)) = held else {
            return false;
        };
        let current = current.as_ref();
        gone || {
            let name = self.root_mode(current, None);
            let facts = self.router.root().known_facts();
            !matches!(self.mode_change(root, current, &name, facts), Ok(None))
        }
    }

    /// Warnings that the configuration has moved on from the selection the reopened
    /// `root` last ran under: it no longer has the model, which another must replace
    /// before the root runs again; its mode renders for it otherwise or is gone, which
    /// the next work that runs the root adopts; or its mode no longer renders for it,
    /// which fails that work. A selection the root has replaced warns no more.
    pub(super) fn drift_warnings(&self, root: &AgentId) -> Vec<String> {
        let held = self.held(root, |contract, _, _| {
            (contract.profile.name.clone(), contract.mode.clone())
        });
        let Some((model, running)) = held else {
            return Vec::new();
        };
        let model = (!self.harness.models.contains_key(&model)).then(|| {
            format!(
                "The configuration no longer has model `{model}`, which this session last ran \
                 on; the root agent runs only once another is chosen."
            )
        });
        let Some(running) = running else {
            return model.into_iter().collect();
        };
        let name = &running.name;
        let modes = &self.harness.modes;
        let facts = self.router.root().known_facts();
        let mode = if modes.modes.contains_key(name) {
            match self.mode_change(root, Some(&running), name, facts) {
                Ok(change) => change
                    .is_some_and(|change| change.mode != running)
                    .then(|| {
                        format!(
                            "The configuration has changed mode `{name}` since this session last \
                         ran; the root agent adopts it when it next runs."
                        )
                    }),
                Err(error) => Some(format!(
                    "Mode `{name}`, which this session last ran in, no longer renders for the \
                     root agent: {error}. Running the root agent in it fails until it does."
                )),
            }
        } else {
            Some(format!(
                "The configuration no longer has mode `{name}`, which this session last ran \
                 in; the root agent moves to the default mode `{}` when it next runs.",
                modes.default
            ))
        };
        model.into_iter().chain(mode).collect()
    }
}

/// The messages an adoption journals with its selection.
pub(in crate::agent) enum Adopting {
    /// What the agent took itself: a selection alone, or the input that begins
    /// its turn, which commits even when an interrupt stopped that turn first.
    Taken(Option<Message>),
    /// Queued input joining the turn, refused once it is no longer busy.
    Joins(Vec<Message>),
}

impl SessionRuntime {
    /// A model this runtime's catalog serves. Journaled names are checked here on
    /// resume, since the catalog may have changed since they were recorded.
    /// The profile an agent running `current` runs on `model`, if named, refused
    /// where it cannot take the images the context it runs then `holds`: those its
    /// history holds, and those of every input that commits to it before or with it.
    /// Admission and the boundary both ask this, so neither admits what the other
    /// refuses.
    pub(super) fn profile_for(
        &self,
        current: &skyhook_display::session::ProfileSnapshot,
        model: Option<&ModelRef>,
        holds: bool,
    ) -> Result<skyhook_display::session::ProfileSnapshot, HarnessError> {
        let snapshot = match model.filter(|name| **name != current.name) {
            Some(name) => skyhook_display::session::ProfileSnapshot {
                name: name.clone(),
                profile: self.model_entry(name)?.profile,
            },
            None => current.clone(),
        };
        if holds && !snapshot.profile.supports_images {
            let model = snapshot.profile.model.clone();
            return Err(HarnessError::ImagesUnsupported(model));
        }
        Ok(snapshot)
    }

    pub(super) fn model_entry(&self, model: &ModelRef) -> Result<ModelEntry, HarnessError> {
        self.harness
            .models
            .get(model)
            .cloned()
            .ok_or_else(|| HarnessError::UnknownModel(model.clone()))
    }
    /// The model the root has committed to.
    pub(super) fn root_model(&self) -> ModelRef {
        let root = AgentId::root(self.store.id());
        let committed = |state: &CoreState| {
            let held = state.contracts.get(&root);
            held.map(|contract| contract.profile.name.clone())
        };
        let committed = self.store.read(committed);
        committed.expect("the root's journal is held from its start")
    }
    /// The edition of `name` the configuration defines now, as an agent at `depth` and
    /// `location`, delegating `available_depth` deep under `ceiling`, enters it, with what
    /// it grants that agent.
    pub(super) fn applied(
        &self,
        name: &ModeName,
        depth: usize,
        location: &skyhook_tools::target::ExecutionLocation,
        available_depth: usize,
        ceiling: &CapabilitySet,
        facts: Option<skyhook_worker::target::Facts>,
    ) -> Result<(AppliedMode, CapabilitySet), HarnessError> {
        let definition = self.harness.modes.modes.get(name);
        let definition = definition.ok_or_else(|| HarnessError::UnknownMode(name.clone()))?;
        let capabilities = definition.grants(ceiling, available_depth);
        let grants = (available_depth, &capabilities);
        let agent = self.prompt_agent(depth, location, grants, Some(name), facts)?;
        let definition = self.harness.prompts.edition(definition, &agent)?.into();
        let name = name.clone();
        Ok((AppliedMode { name, definition }, capabilities))
    }
    /// The contract of an agent at `depth` and `location` holding `grants` in `mode`, as
    /// its prompt describes it.
    fn prompt_agent<'a>(
        &'a self,
        depth: usize,
        location: &'a skyhook_tools::target::ExecutionLocation,
        (available_depth, capabilities): (usize, &'a CapabilitySet),
        mode: Option<&'a ModeName>,
        facts: Option<skyhook_worker::target::Facts>,
    ) -> Result<crate::prompts::Agent<'a>, HarnessError> {
        let definition = match &location.target {
            skyhook_config::target::TargetRef::Root => None,
            skyhook_config::target::TargetRef::Named(name) => {
                Some(self.router.targets(|targets| targets.get(name))?)
            }
        };
        Ok(crate::prompts::Agent {
            depth,
            available_depth,
            capabilities,
            mode,
            modes: &self.harness.modes.modes,
            workspace: &location.workspace,
            target: &location.target,
            definition,
            facts,
            rooting: self.harness.root.rooting(),
        })
    }
    pub(super) async fn system_prompt(
        &self,
        agent: &AgentId,
        location: &skyhook_tools::target::ExecutionLocation,
        available_depth: usize,
        mode: Option<&AppliedMode>,
        capabilities: &CapabilitySet,
        facts: Option<skyhook_worker::target::Facts>,
    ) -> Result<Vec<SystemSegment>, HarnessError> {
        let files = &self.tools().await?.instructions;
        let grants = (available_depth, capabilities);
        let name = mode.map(|mode| &mode.name);
        let agent = self.prompt_agent(agent.depth(), location, grants, name, facts)?;
        let instructions = mode.and_then(|mode| mode.definition.instructions.as_ref());
        let text = self.harness.prompts.system(&agent, instructions, files)?;
        Ok(vec![SystemSegment { text, cache: true }])
    }
    /// Open a context for `profile` on the live provider of its model, offering the
    /// live tool surface, or `pinned` tools journaled earlier. A pinned tool runs
    /// against its live definition, which validates the arguments; one the live
    /// surface no longer offers stays visible to the model but fails when called.
    /// While the configuration no longer has the model, only the root opens, with
    /// no provider, until a selection replaces it: a child refused here starts
    /// again on the root's model once it has one.
    pub(super) async fn open_agent_context(
        &self,
        agent: &AgentId,
        profile: skyhook_display::session::ProfileSnapshot,
        system: Vec<SystemSegment>,
        capabilities: &CapabilitySet,
        pinned: Option<Vec<std::sync::Arc<skyhook_display::tool::ToolDefinition>>>,
    ) -> Result<AgentContext, HarnessError> {
        let id = skyhook_display::provider::protocol::ContextId::from(agent);
        let provider = match self.harness.models.get(&profile.name) {
            Some(entry) => Some(entry.provider.open_context(id)?),
            None if agent.parent().is_none() => None,
            None => return Err(HarnessError::UnknownModel(profile.name)),
        };
        let tools = match pinned {
            Some(pinned) => pinned,
            None => {
                let executor = self.tools().await?.executor.clone();
                let executor = executor.with_capabilities(capabilities.clone());
                crate::tool::catalog::definitions(&executor.surface_for_agent(agent))
            }
        };
        let model = skyhook_display::session::ModelContext {
            purpose: skyhook_display::session::ModelPurpose::Agent,
            profile,
            system,
            tools,
            response_schema: None,
        };
        Ok(AgentContext::open(agent, model, provider, &self.store).await?)
    }
    /// Resolve an input's model, else the one chosen for the agent, and its mode,
    /// where given and different, without journaling anything: a rejected selection
    /// changes nothing, and a refused choice stays chosen. A mode is the root
    /// agent's capabilities, the tools they allow and its instructions; children it
    /// already started keep their own. The root also adopts the configuration's
    /// current definition of the mode it runs, or the default mode once its own is
    /// gone, when the input names none, which waits for the root to be reached and
    /// fails with why it cannot be. An agent whose model the configuration no
    /// longer has is refused unless another is named for it, and `images`, what the
    /// input brings, rejects an unsupported profile, as the history does a profile
    /// that replaces the context, before any provider context opens.
    // Boxed as a `dyn` future: proving the agent loop `Send` through this body
    // otherwise exceeds the compiler's recursion limit. Exclusive borrows keep it
    // `Send` without requiring the context to be `Sync`.
    pub(in crate::agent) fn select<'a>(
        &'a self,
        turn: &'a mut TurnContext<'_>,
        context: &'a mut AgentContext,
        options: Selection,
        images: bool,
    ) -> futures_util::future::BoxFuture<'a, Result<Selected, HarnessError>> {
        Box::pin(async move {
            let agent = turn.agent;
            let named = options.model.map(|model| model.name);
            let model = self.agents(|agents| agents.runs_on(agent, named));
            // An agent whose model is gone runs only on another named for it.
            if model.is_none() {
                context.provider()?;
            }
            let model = model.filter(|name| name != &context.model.profile.name);
            let snapshot = self.profile_for(&context.model.profile, model.as_ref(), images)?;
            let requested = options.mode.map(|mode| mode.name);
            let current = turn.settings.mode.as_ref();
            let mode = if agent.depth() != 0 {
                // A child keeps the mode it started in.
                None
            } else {
                let name = self.root_mode(current, requested);
                let facts = self.router.root().facts(turn.cancellation).await?;
                self.mode_change(agent, current, &name, Some(facts))?
            };
            if mode.is_some() || model.is_some() {
                // The context replacing this one takes over its history, images and all.
                context.refresh(&self.store, agent).await?;
                self.profile_for(&snapshot, None, context.holds_images())?;
            }
            let replacement = if let Some(change) = &mode {
                let (mode, capabilities) = (Some(&change.mode), &change.capabilities);
                let (location, facts) = (turn.location, change.facts.clone());
                let system =
                    self.system_prompt(agent, location, change.depth, mode, capabilities, facts);
                let system = system.await?;
                let context = self
                    .open_agent_context(agent, snapshot.clone(), system, capabilities, None)
                    .await?;
                Some(context)
            } else if model.is_some() {
                let system = context.model.system.clone();
                // The tools stay pinned across a model change.
                let tools = Some(context.model.tools.clone());
                let capabilities = &turn.settings.capabilities;
                let opening =
                    self.open_agent_context(agent, snapshot.clone(), system, capabilities, tools);
                Some(opening.await?)
            } else {
                None
            };
            let mut events = Vec::new();
            if model.is_some() {
                let profile = snapshot;
                events.push((agent.clone(), SessionEvent::ModelChanged { profile }));
            }
            if let Some(change) = &mode {
                events.push((agent.clone(), change.event()));
            }
            Ok(Selected {
                events,
                replacement,
                mode,
            })
        })
    }
    /// Journal `selected` and the messages it applies to in one transaction,
    /// admitted as a submission when there are any, then install them.
    /// `ModelChanged` and `ModeChanged` precede those messages.
    pub(in crate::agent) async fn adopt(
        &self,
        turn: &mut TurnContext<'_>,
        context: &mut AgentContext,
        mut selected: Selected,
        adopting: Adopting,
    ) -> Result<(), HarnessError> {
        let (messages, joins) = match adopting {
            Adopting::Taken(message) => (Vec::from_iter(message), false),
            Adopting::Joins(messages) => (messages, true),
        };
        let command = if messages.is_empty() {
            Command::Journal
        } else {
            Command::Start
        };
        let mut events = std::mem::take(&mut selected.events);
        let messages = messages.into_iter();
        let messages = messages.map(|message| SessionEvent::MessageCommitted { message });
        events.extend(messages.map(|message| (turn.agent.clone(), message)));
        if !events.is_empty() {
            let agent = turn.agent.clone();
            let plan = move |state: &CoreState| {
                if joins && !state.agents.busy(&agent) {
                    return Err(HarnessError::Interrupted);
                }
                // The queued inputs leave their queue in the step that commits them.
                let commits = move |state: &mut CoreState, _: &[_]| {
                    joins.then(|| state.agents.committed(&agent));
                };
                Ok(Plan::new(events, commits))
            };
            self.store.commit(command, plan).await?;
        }
        // No await between installation and its routing projection.
        selected.install(turn, context);
        Ok(())
    }
    /// Deliver the owner's pending events with the selection its next turn makes
    /// unasked, the root's configured mode, in one transaction. A selection that
    /// cannot be prepared delivers nothing: the events stay pending for the input
    /// that resumes the agent. None when nothing was pending, or an interrupt
    /// stopped the turn first, which leaves them pending.
    pub(in crate::agent) async fn deliver_selected(
        &self,
        turn: &mut TurnContext<'_>,
        context: &mut AgentContext,
    ) -> Option<Result<(), HarnessError>> {
        let options = Selection::default();
        let mut selected = match self.select(turn, context, options, false).await {
            Ok(selected) => selected,
            Err(error) => return Some(Err(error)),
        };
        let preceding: Vec<_> = std::mem::take(&mut selected.events)
            .into_iter()
            .map(|(_, event)| event)
            .collect();
        // The delivery commits after the selection, so it is presented under the
        // grants the selection gives.
        let capabilities = (selected.mode.as_ref())
            .map_or(&turn.settings.capabilities, |change| &change.capabilities);
        let viewer = skyhook_tools::diagnostic::DiagnosticViewer::new(
            capabilities.target_view(),
            turn.location,
        );
        let delivery = self.deliver_events(turn.agent, viewer, &preceding, Boundary::Jobs);
        match delivery.await {
            Ok(None) | Err(HarnessError::Interrupted) => None,
            Ok(Some(_)) => {
                selected.install(turn, context);
                Some(Ok(()))
            }
            Err(error) => Some(Err(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::agent::queue::tests::*;
    use crate::agent::tests::*;
    use crate::tests::bounded;

    struct DepthState;

    impl crate::product::SessionExtension for DepthState {
        fn state<'a>(
            &'a self,
            _: crate::agent::HostSession<'a>,
            agent: &'a skyhook_display::identity::AgentId,
        ) -> crate::agent::HostStateFuture<'a> {
            let depth = agent.depth();
            Box::pin(async move { Some(format!("depth: {depth}").parse().unwrap()) })
        }
    }

    /// The host's persona renders for every agent from its context and the host's
    /// section, and the host's state section reaches every agent's request.
    #[tokio::test]
    async fn persona_and_host_state_reach_root_and_child_requests() {
        let root = tempfile::tempdir().unwrap();
        let requests = Requests::default();
        let provider = scripted_provider(
            &requests,
            [
                response(vec![tool_call(
                    0,
                    "delegate",
                    "agent",
                    json!({"prompt": "work"}),
                )]),
                answer("child done"),
                answer("root done"),
            ],
        );
        let harness = Harness::new(HarnessConfig {
            prompts: persona_prompts(),
            schema: crate::session::tests::TABLES,
            extension: Arc::new(DepthState),
            ..test_config(root.path(), &root.path().join("sessions"), provider, false)
        });
        let harness = harness.await.unwrap();
        let session = ephemeral_session(&harness).await;
        assert_eq!(
            bounded(session.prompt("delegate")).await.unwrap(),
            "root done"
        );
        let captured = requests.lock().unwrap().clone();
        assert_eq!(captured.len(), 3);
        for (request, (role, depth)) in
            (captured.iter()).zip([("root", 0), ("child", 1), ("root", 0)])
        {
            let persona = format!("Persona of a {role}, custom.");
            assert!(request.system[0].text.contains(&persona), "{persona}");
            assert!(request_runtime_state(request).ends_with(&format!("\nhost:\ndepth: {depth}")));
        }
        shutdown_session(session).await;
    }

    /// A host persona reading the agent's role.
    fn persona_prompts() -> crate::prompts::Prompts {
        let persona = "Persona of a {{ role }}, custom.";
        let sources = [("host/persona.md", crate::prompts::Source::Template(persona))];
        let templates = crate::prompts::Templates::with(sources, &[], &[]).unwrap();
        let persona = "host/persona.md".parse().unwrap();
        crate::prompts::Prompts::host(&templates, persona)
    }

    #[tokio::test]
    async fn running_child_parent_inputs_are_fifo_once_after_tool_or_final_responses() {
        for first_calls_tool in [true, false] {
            running_child_receives_parent_inputs(first_calls_tool).await;
        }
    }

    async fn running_child_receives_parent_inputs(first_calls_tool: bool) {
        let (_root, tracking, session) = start(first_calls_tool).await;
        let runtime = &session.runtime;
        let launch = "return await tool.agent({prompt:'test:child-initial',name:'kid',bg:true});";
        let launched = bounded(session.run_script(launch)).await.unwrap();
        let job: JobId = serde_json::from_value(launched.value["value"]["id"].clone()).unwrap();
        let initial = tracking.request(0).await;
        assert_eq!(texts(initial.messages()), ["test:child-initial"]);
        let child = {
            let agents = runtime.agents(|agents| agents.within(&session.root));
            let mut children = agents.into_iter().filter(|id| id != &session.root);
            let child = children.next().unwrap();
            assert!(children.next().is_none());
            child
        };
        // A send acknowledgement alone does not prove forwarding: observe the child's inbox.
        let forwarded = async |count| {
            let (key, child) = (Key::Agent(child.clone()), child.clone());
            found(&session, [key], move |state| {
                (state.agents.get(&child)?.queue.len() == count).then_some(())
            })
            .await
        };

        // Exercise the public script send as well as the underlying job mailbox.
        let first = json!({"instruction": "test:parent-one", "nested": [1, true]});
        let second = json!("test:parent-two");
        let send = format!("return (await tool.control({{job:{job}, send:{first}}})).unwrap();");
        let accepted = bounded(session.run_script(send)).await.unwrap();
        assert_eq!(accepted.value["value"], serde_json::Value::Null);
        forwarded(1).await;
        let send = runtime.jobs.send(job, second.clone());
        bounded(send).await.unwrap();
        forwarded(2).await;
        assert_eq!(count(&tracking), 1);

        // Keep wakeups out of the script-driven parent loop; the child mailbox stays live.
        let root_inbox = quiet_root(&session);

        tracking.release(0);
        let next = tracking.request(1).await;
        let (first, second) = (
            format!("Owner input: {first}"),
            format!("Owner input: {second}"),
        );
        assert_eq!(parent_inputs(next.messages()), [first, second]);
        assert_eq!(texts(next.messages()), ["test:child-initial"]);
        if first_calls_tool {
            assert!(next.messages().any(todo_finished));
        } else {
            assert!(next.messages().any(|message| matches!(message,
                Sent::Assistant(items) if items == &vec![AssistantItem::text("text/0", 0, "answer-0")])));
        }
        let state = runtime.jobs.snapshot(job).await.unwrap().state;
        // The child must answer the parent updates first.
        assert!(!state.is_terminal());

        tracking.release(1);
        let completed = bounded(runtime.jobs.wait(job, true)).await.unwrap();
        assert_eq!(completed.state, skyhook_display::job::JobState::Completed);
        assert_eq!(completed.output, Some(json!({"reply": "answer-1"})));
        drop(root_inbox);
        stop(&session).await;
        assert_eq!(count(&tracking), 2);
    }

    #[tokio::test]
    async fn queued_fifo_images_and_the_last_model_commit_before_next_request() {
        let (root, tracking, session) = start(true).await;
        let first_png = crate::tests::png(b"first image fixture").await;
        let second_png = crate::tests::png(b"second image fixture").await;
        let image = |name: &str, image: &skyhook_media::Image| skyhook_media::Attachment::Image {
            file: Some(root.path().join(name)),
            image: image.clone(),
        };
        let turn = spawn_prompt(&session, "test:initial");
        let in_flight = tracking.request(0).await;
        assert_eq!(in_flight.model.as_str(), "first-model");

        let first_image = vec![image("first.png", &first_png)];
        let second = Some("queue-test/second");
        let first = queued(&session, "test:queued-one", first_image, second);
        enqueue_batch(&session, vec![first]).await;
        let second_image = vec![image("second.png", &second_png)];
        let third = Some("queue-test/third");
        let second = queued(&session, "test:queued-two", second_image, third);
        enqueue_batch(&session, vec![second]).await;
        buffered(&session, 2).await;
        assert_eq!(texts(&committed(&session)), ["test:initial"]);
        assert_eq!(count(&tracking), 1);

        tracking.release(0);
        let next = tracking.request(1).await;
        assert_eq!(next.model.as_str(), "third-model");
        let expected = ["test:initial", "test:queued-one", "test:queued-two"];
        assert_eq!(texts(next.messages()), expected);
        let blocks = next.messages().flat_map(|message| match message {
            Sent::User(blocks) => blocks.as_slice(),
            _ => &[],
        });
        let images = blocks.filter_map(|block| match block {
            SentPart::Attachment {
                attachment: skyhook_media::AttachmentRef::Image(image),
            } => Some(next.blobs.get(&image.blob).unwrap()),
            _ => None,
        });
        let expected_images = [first_png.bytes(), second_png.bytes()];
        assert_eq!(images.collect::<Vec<_>>(), expected_images);
        // The ongoing tool call must finish normally.
        assert!(next.messages().any(todo_finished));
        // Both batches are one submission: only the selection it ends with is journaled.
        assert_eq!(model_changes(&session), ["queue-test/third"]);
        tracking.release(1);
        bounded(turn).await.unwrap().unwrap();
        stop(&session).await;
        // Queued inputs must not become additional turns.
        assert_eq!(count(&tracking), 2);
        assert_eq!(texts(&committed(&session)), expected);
    }

    #[tokio::test]
    async fn ordinary_prompt_still_waits_for_its_own_turn() {
        let (_root, tracking, session) = start(true).await;
        let turn = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let ordinary = spawn_prompt(&session, "test:ordinary");
        buffered(&session, 1).await;
        tracking.release(0);
        let next = tracking.request(1).await;
        assert_eq!(texts(next.messages()), ["test:initial"]);
        assert!(!ordinary.is_finished() && !turn.is_finished());
        tracking.release(1);
        assert_eq!(bounded(turn).await.unwrap().unwrap(), "answer-1");
        assert_eq!(bounded(ordinary).await.unwrap().unwrap(), "answer-2");
        let last = tracking.request(2).await;
        assert_eq!(texts(last.messages()), ["test:initial", "test:ordinary"]);
        stop(&session).await;
        assert_eq!(count(&tracking), 3);
    }

    fn model(name: &str) -> ModelRef {
        format!("queue-test/{name}").parse().unwrap()
    }

    /// Models chosen while the root's turn runs are answered at once, and an older
    /// choice does not outlast a newer one that is the model the root runs: the next
    /// work runs on that, switching nothing. One chosen between turns is adopted as it
    /// is answered.
    #[tokio::test]
    async fn a_newer_choice_of_the_model_in_force_replaces_an_older_choice() {
        let (_root, tracking, session) = start(false).await;
        let turn = spawn_prompt(&session, "test:first");
        tracking.request(0).await;
        for name in ["second", "first"] {
            bounded(session.activate_on(&model(name))).await.unwrap();
        }
        tracking.release(0);
        bounded(turn).await.unwrap().unwrap();
        let next = spawn_prompt(&session, "test:next");
        assert_eq!(tracking.pass(1).await.model.as_str(), "first-model");
        bounded(next).await.unwrap().unwrap();
        assert!(model_changes(&session).is_empty());
        bounded(session.activate_on(&model("second")))
            .await
            .unwrap();
        assert_eq!(model_changes(&session), ["queue-test/second"]);
        stop(&session).await;
    }

    /// A row naming its own model, queued after a model was chosen while the turn
    /// runs, supersedes the choice: it joins the turn's next request on its model,
    /// and the work after the turn runs on it too.
    #[tokio::test]
    async fn a_row_naming_its_model_supersedes_an_earlier_choice() {
        let (_root, tracking, session) = start(true).await;
        let turn = spawn_prompt(&session, "test:first");
        tracking.request(0).await;
        bounded(session.activate_on(&model("second")))
            .await
            .unwrap();
        let row = queued(&session, "test:third", vec![], Some("queue-test/third"));
        enqueue_batch(&session, vec![row]).await;
        tracking.release(0);
        assert_eq!(tracking.pass(1).await.model.as_str(), "third-model");
        bounded(turn).await.unwrap().unwrap();
        let next = spawn_prompt(&session, "test:after");
        assert_eq!(tracking.request(2).await.model.as_str(), "third-model");
        bounded(next).await.unwrap().unwrap();
        assert_eq!(model_changes(&session), ["queue-test/third"]);
        stop(&session).await;
    }

    /// A model chosen while the turn runs that the history cannot take refuses the
    /// work the root takes next, as a message sent on it would be: a prompt is refused
    /// to its caller, and a queued one fails the turn, held for a retry on another
    /// model. Between turns, such a choice is refused to its caller.
    #[tokio::test]
    async fn a_choice_the_history_cannot_take_refuses_the_next_work() {
        use std::assert_matches;
        let (_root, tracking, session) = start(false).await;
        let image = queued(&session, "test:image", vec![unsupported().await], None);
        enqueue_batch(&session, vec![image]).await;
        tracking.request(0).await;
        bounded(session.activate_on(&model("blind"))).await.unwrap();
        tracking.release(0);
        let prompted = bounded(async {
            tokio::select! {
                prompted = session.prompt("test:direct") => prompted,
                _ = tracking.request(1) => panic!("the prompt went out on the model in force"),
            }
        });
        assert_matches!(prompted.await, Err(HarnessError::ImagesUnsupported(_)));
        let row = queued(&session, "test:row", vec![], None);
        enqueue_batch(&session, vec![row]).await;
        until_held(&session, &["test:row"]).await;
        assert_eq!(failures(&session).len(), 1);
        let retried = retry(&session, "queue-test/second");
        let request = tracking.pass(1).await;
        assert_eq!(request.model.as_str(), "second-model");
        assert_eq!(texts(request.messages()), ["test:image", "test:row"]);
        assert_eq!(bounded(retried).await.unwrap().unwrap(), "answer-1");
        let idle = bounded(session.activate_on(&model("blind"))).await;
        assert_matches!(idle, Err(HarnessError::ImagesUnsupported(_)));
        stop(&session).await;
    }

    /// A row naming its own model, queued before a model is chosen while the turn
    /// runs, joins the turn on the model it was sent on.
    #[tokio::test]
    async fn a_row_sent_before_a_choice_runs_on_its_own_model() {
        let (_root, tracking, session) = start(true).await;
        let turn = spawn_prompt(&session, "test:first");
        tracking.request(0).await;
        let row = queued(&session, "test:third", vec![], Some("queue-test/third"));
        enqueue_batch(&session, vec![row]).await;
        bounded(session.activate_on(&model("second")))
            .await
            .unwrap();
        tracking.release(0);
        assert_eq!(tracking.pass(1).await.model.as_str(), "third-model");
        bounded(turn).await.unwrap().unwrap();
        stop(&session).await;
    }

    /// A continue of a root held on an interrupted child, naming a model, supersedes
    /// one chosen while it was held: what it holds runs on the model the continue
    /// named, and so does the work after it that names none.
    #[tokio::test]
    async fn a_held_roots_continue_runs_on_the_model_it_names() {
        let root = tempfile::tempdir().unwrap();
        let child = json!({"prompt": "child task", "depth": 0});
        let delegate = Step::new(response(vec![tool_call(0, "agent-0", "agent", child)]));
        let steps = [
            delegate,
            Step::new(Vec::new()).midstream(),
            Step::new(answer("child done")),
            Step::new(answer("root done")),
            Step::new(answer("after")),
        ];
        let provider = Script::new(steps, &Requests::default());
        let second = crate::tests::profile("second-model", true);
        let config = serving(root.path(), provider.clone(), [("second", second)]);
        let harness = Harness::new(config).await.unwrap();
        let session = ephemeral_session(&harness).await;
        let parent = spawn_prompt(&session, "delegate");
        provider.request(1).await;
        root_waiting(&session).await;
        assert_eq!(session.interrupt().await, 2);
        bounded(session.activate_on(&model_ref("second")))
            .await
            .unwrap();
        let row = queued(&session, "test:late", vec![], None);
        let late = session.enqueue_prompts(vec![row], skyhook_display::agent::Seen::At(0));
        bounded(late).await.unwrap();
        let named = session.selection(Some(&model_ref("test")), None).unwrap();
        bounded(session.continuation(named)).await.unwrap();
        let request = provider.request(3).await;
        assert_eq!(texts(request.messages()), ["test:late"]);
        assert_eq!(request.model.as_str(), "test");
        bounded(parent).await.unwrap().unwrap();
        let next = spawn_prompt(&session, "test:after");
        assert_eq!(provider.request(4).await.model.as_str(), "test");
        bounded(next).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }
}
