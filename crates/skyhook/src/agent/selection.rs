//! Model, delegation and mode selection: adopting an input's selection, applying the
//! configured delegations and modes and what sending an agent into one changes, the
//! system prompt and context an agent opens with, and how the configuration has moved
//! on from the model, delegation and mode a reopened session recorded.

use super::context::{Conversation, Surface};
use super::queue::Input;
use super::{AgentContext, Boundary, HarnessError, Runs, Selection, SessionRuntime, TurnContext};
use crate::prompts::SystemPrompt;
use crate::session::{Applied, AppliedDelegation, AppliedMode, Command, CoreState, Plan};
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::config::mode::ModeName;
use skyhook_display::identity::AgentId;
use skyhook_display::provider::model::ModelRef;
use skyhook_display::session::{ProfileSnapshot, SessionEvent};
use skyhook_display::tool::policy::CapabilitySet;

/// A resolved model and mode selection, journaled with the input it applies to.
pub(super) struct Selected {
    events: Vec<SessionEvent>,
    replacement: Option<Conversation>,
    surface: Option<Surface>,
    mode: Option<ModeChange>,
}

impl Selected {
    /// Install what the journal now records: the replacement context and the
    /// mode with its grants.
    fn install(self, turn: &mut TurnContext<'_>, context: &mut AgentContext) {
        if let Some(replacement) = self.replacement {
            context.install(replacement);
        }
        if self.surface.is_some() {
            context.surface = self.surface;
        }
        if let Some(change) = self.mode {
            *turn.capabilities = change.capabilities;
        }
    }
}

/// A mode application that changes what an agent runs: a different mode, a new
/// edition of its own, or different grants under the live configuration.
pub(super) struct ModeChange {
    mode: AppliedMode,
    capabilities: CapabilitySet,
    /// The facts the mode rendered with, which the root's new prompt is built with too.
    facts: Option<skyhook_worker::target::Facts>,
}

impl ModeChange {
    fn event(&self) -> SessionEvent {
        SessionEvent::ModeChanged {
            mode: self.mode.selection(),
            capabilities: self.capabilities.clone(),
        }
    }
}

impl SessionRuntime {
    /// What `choice` runs on, as the harness serves it.
    pub(super) fn runs(&self, choice: &ModelChoice) -> Result<Runs, HarnessError> {
        let unknown = || match choice {
            ModelChoice::Model(model) => HarnessError::UnknownModel(model.clone()),
            ModelChoice::Delegation(name) => HarnessError::UnknownDelegation(name.clone()),
        };
        let (model, delegation) = self.harness.runs(choice).ok_or_else(unknown)?;
        let delegation = delegation.map(|(name, delegation)| Applied {
            name: name.clone(),
            definition: delegation.children.clone().into(),
        });
        let model = model.clone();
        Ok(Runs { model, delegation })
    }

    /// What `choice` moves an agent running on `current`, offered `held`, to: a delegation
    /// it is not in starts it on that delegation's model, and the one it is in keeps the
    /// model it runs on, while the harness serves that, offering the delegation as
    /// configured now. A delegation's model is what selecting it starts on.
    pub(super) fn picked(
        &self,
        choice: &ModelChoice,
        (current, held): (&ModelRef, Option<&AppliedDelegation>),
    ) -> Result<Runs, HarnessError> {
        let mut runs = self.runs(choice)?;
        let within = |name: &_| held.is_some_and(|held| held.name == *name);
        if let ModelChoice::Delegation(name) = choice
            && within(name)
            && self.harness.models.contains_key(current)
        {
            runs.model = current.clone();
        }
        Ok(runs)
    }

    /// The delegation `held` names as the configuration offers it now: `held` where it
    /// is that edition, none once it is not offered.
    pub(super) fn offered_now(&self, held: &AppliedDelegation) -> Option<AppliedDelegation> {
        let delegation = self.harness.delegations.get(&held.name)?;
        if *held.definition == delegation.children {
            return Some(held.clone());
        }
        let (name, definition) = (held.name.clone(), delegation.children.clone().into());
        Some(Applied { name, definition })
    }

    /// The change to the requested mode, else the current mode as configured
    /// now. Only an absent choice defaults. No change for the same edition and grants.
    /// Its prompt was rendered for the grant last journaled, so a live ceiling that
    /// narrows or widens that grant, as a host without the user does, changes it too.
    /// Only a root changes mode, and the mode renders with the `facts` its machine
    /// reported, where they are known.
    pub(super) fn mode_change(
        &self,
        state: &CoreState,
        agent: &AgentId,
        requested: Option<&ModeName>,
        facts: Option<skyhook_worker::target::Facts>,
    ) -> Result<Option<ModeChange>, HarnessError> {
        let missing = || HarnessError::NoRecordedModel(agent.clone());
        let contract = state.contracts.get(agent).ok_or_else(missing)?;
        let current = contract.mode.as_ref();
        let modes = &self.harness.modes;
        let name = requested
            .or_else(|| current.map(|mode| &mode.name))
            .unwrap_or(&modes.default);
        modes.sent(name)?;
        let location = &contract.location;
        let started = state.agent_states.get(agent).ok_or_else(missing)?;
        let (depth, _) = self.granted(state, agent).ok_or_else(missing)?;
        let (mode, granted) = self.applied(
            name,
            agent.depth(),
            location,
            depth,
            &self.capabilities,
            facts.clone(),
        )?;
        if requested.is_none()
            && current.is_some()
            && let Some(added) = granted.mode_additions(&started.capabilities)
        {
            return Err(HarnessError::WiderMode {
                mode: name.clone(),
                added: added.map(|cap| cap.as_str()).collect::<Vec<_>>().join(", "),
            });
        }
        let unchanged = current == Some(&mode) && started.capabilities == granted;
        Ok((!unchanged).then_some(ModeChange {
            mode,
            capabilities: granted,
            facts,
        }))
    }

    /// Whether work without a message must first resolve the recorded selection.
    pub(super) fn root_outdated(&self, root: &AgentId) -> bool {
        self.store.read(|state| {
            let Some(contract) = state.contracts.get(root) else {
                return false;
            };
            let moved = |held: &AppliedDelegation| self.offered_now(held).as_ref() != Some(held);
            let facts = self.router.root().known_facts();
            !self.harness.models.contains_key(&contract.profile.name)
                || contract.delegation.as_ref().is_some_and(moved)
                || !matches!(self.mode_change(state, root, None, facts), Ok(None))
        })
    }

    /// Viewing warns about changed definitions and missing selections; it neither
    /// switches the root nor requires a replacement to read the session.
    pub(super) fn drift_warnings(&self, root: &AgentId) -> Vec<String> {
        let held = self.held(root, |contract, _| {
            let held = (contract.profile.name.clone(), contract.delegation.clone());
            (held, contract.mode.clone())
        });
        let Some(((model, delegation), running)) = held else {
            return Vec::new();
        };
        let delegation = delegation.and_then(|held| {
            let name = &held.name;
            match self.harness.delegations.get(name) {
                None => Some(format!(
                    "The configuration no longer offers delegation `{name}`, which this session \
                     last ran in; choose a model or delegation before running the root agent."
                )),
                Some(configured) if configured.children != *held.definition => Some(format!(
                    "The configuration has changed delegation `{name}` since this session last \
                     ran; the root agent adopts it when it next runs."
                )),
                Some(_) => None,
            }
        });
        let model = (!self.harness.models.contains_key(&model)).then(|| {
            format!(
                "The configuration no longer has model `{model}`, which this session last ran \
                 on; the root agent runs only once another is chosen."
            )
        });
        let model = model.into_iter().chain(delegation);
        let Some(running) = running else {
            return model.collect();
        };
        let name = &running.name;
        let facts = self.router.root().known_facts();
        let mode = match self
            .store
            .read(|state| self.mode_change(state, root, None, facts))
        {
            Ok(Some(change)) if change.mode != running => Some(format!(
                "The configuration has changed mode `{name}` since this session last ran; \
                 the root agent adopts its current instructions and capabilities when it next runs."
            )),
            Ok(_) => None,
            Err(error @ HarnessError::WiderMode { .. }) => Some(error.to_string()),
            Err(HarnessError::UnknownMode(_)) => Some(format!(
                "The configuration no longer has mode `{name}` available to the root agent; \
                 choose a mode before running it again."
            )),
            Err(error) => Some(format!(
                "Mode `{name}`, which this session last ran in, no longer renders for the \
                 root agent: {error}. Running the root agent in it fails until it does."
            )),
        };
        model.chain(mode).collect()
    }
}

/// The messages an adoption journals with its selection.
pub(in crate::agent) enum Adopting {
    /// What the agent took itself: a selection alone, or the input that begins
    /// its turn, which commits even when an interrupt stopped that turn first.
    Taken(Option<Input>),
    /// Queued input joining the turn, refused once it is no longer busy.
    Joins(Vec<Input>),
}

/// Changing a model alone runs no work and cannot choose a replacement mode.
#[derive(Clone, Copy)]
pub(super) enum Selecting {
    ModelOnly,
    Work { images: bool },
}

/// What the agent would run after the submission, before opening a provider.
pub(super) struct Resolved {
    profile: ProfileSnapshot,
    offer: Option<AppliedDelegation>,
    offers: bool,
    available_depth: usize,
    mode: Option<ModeChange>,
}

impl SessionRuntime {
    /// Resolve the whole submission under its last explicit choices. A pending
    /// model applies only when the submission names none of its own.
    pub(super) fn resolve(
        &self,
        state: &CoreState,
        agent: &AgentId,
        options: &Selection,
        selecting: Selecting,
        facts: Option<skyhook_worker::target::Facts>,
    ) -> Result<Resolved, HarnessError> {
        let missing = || HarnessError::NoRecordedModel(agent.clone());
        let contract = state.contracts.get(agent).ok_or_else(missing)?;
        let running = state.agents.get(agent).ok_or_else(missing)?;
        let mut profile = contract.profile.clone();
        let mut offer = contract.delegation.clone();
        if let Some(choice) = options.model.as_ref().or(running.chosen()) {
            let runs = self.picked(choice, (&profile.name, offer.as_ref()))?;
            if runs.model != profile.name {
                profile = self.profile(runs.model)?;
            }
            offer = runs.delegation;
        } else {
            if !self.harness.models.contains_key(&profile.name) {
                return Err(HarnessError::UnknownModel(profile.name));
            }
            if agent.depth() == 0
                && let Some(held) = &offer
            {
                // A child can lose an offer on restart. The root needs a fresh choice.
                offer = Some(
                    self.offered_now(held)
                        .ok_or_else(|| HarnessError::UnknownDelegation(held.name.clone()))?,
                );
            }
        }
        let images = matches!(selecting, Selecting::Work { images: true });
        Self::check_images(&profile, running.last_image.is_some() || images)?;
        let mode = if agent.depth() == 0 && matches!(selecting, Selecting::Work { .. }) {
            self.mode_change(state, agent, options.mode.as_ref(), facts)?
        } else {
            None
        };
        let offers = offer != contract.delegation;
        Ok(Resolved {
            profile,
            offer,
            offers,
            available_depth: running.available_depth,
            mode,
        })
    }

    pub(super) fn check_images(profile: &ProfileSnapshot, holds: bool) -> Result<(), HarnessError> {
        if holds && !profile.profile.supports_images {
            return Err(HarnessError::ImagesUnsupported(
                profile.profile.model.clone(),
            ));
        }
        Ok(())
    }

    pub(super) fn profile(&self, name: ModelRef) -> Result<ProfileSnapshot, HarnessError> {
        let Some(entry) = self.harness.models.get(&name) else {
            return Err(HarnessError::UnknownModel(name));
        };
        Ok(ProfileSnapshot {
            name,
            profile: entry.profile.clone(),
        })
    }
    /// The model the root has committed to.
    pub(super) fn root_model(&self) -> ModelRef {
        let root = AgentId::root(self.store.id());
        self.store.read(|state| {
            let held = state
                .contracts
                .get(&root)
                .expect("root contract held from start");
            held.profile.name.clone()
        })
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
    /// The system prompt of an agent holding `grants`.
    pub(super) async fn system_prompt(
        &self,
        agent: &AgentId,
        location: &skyhook_tools::target::ExecutionLocation,
        grants: (usize, &CapabilitySet),
        mode: Option<&AppliedMode>,
        facts: Option<skyhook_worker::target::Facts>,
    ) -> Result<SystemPrompt, HarnessError> {
        let files = &self.tools().await?.instructions;
        let name = mode.map(|mode| &mode.name);
        let agent = self.prompt_agent(agent.depth(), location, grants, name, facts)?;
        let instructions = mode.and_then(|mode| mode.definition.instructions.as_ref());
        let prompts = &self.harness.prompts;
        Ok(prompts.system(&agent, instructions, files)?)
    }
    pub(super) async fn surface(
        &self,
        agent: &AgentId,
        system: SystemPrompt,
        (available_depth, capabilities): (usize, &CapabilitySet),
        delegation: Option<&AppliedDelegation>,
    ) -> Result<Surface, HarnessError> {
        let registry = self.tools().await?.executor.registry();
        let offer = crate::tool::catalog::ChildOffer {
            delegates: delegation.map(|delegation| delegation.definition.clone()),
            available_depth,
        };
        let surface = registry.surface_for_agent(capabilities, offer, agent);
        let tools = crate::tool::catalog::definitions(&surface);
        Ok(Surface { system, tools })
    }

    /// Open a context for `profile` on the live provider of its model.
    /// While the configuration no longer has the model, only the root opens, with
    /// no provider, until a selection replaces it: a child refused here starts
    /// again on the root's model once it has one.
    pub(super) fn open_conversation(
        &self,
        agent: &AgentId,
        profile: ProfileSnapshot,
    ) -> Result<Conversation, HarnessError> {
        let id = skyhook_display::provider::protocol::ContextId::from(agent);
        let provider = match self.harness.models.get(&profile.name) {
            Some(entry) => Some(entry.provider.open_context(id)?),
            None if agent.parent().is_none() => None,
            None => return Err(HarnessError::UnknownModel(profile.name)),
        };
        Ok(Conversation { profile, provider })
    }
    /// Prepare what the boundary will install. Only the boundary reaches
    /// the root and opens a replacement provider; neither runs on the core.
    // Boxed as a `dyn` future: proving the agent loop `Send` through this body
    // otherwise exceeds the compiler's recursion limit. Exclusive borrows keep it
    // `Send` without requiring the context to be `Sync`.
    pub(in crate::agent) fn select<'a>(
        &'a self,
        turn: &'a mut TurnContext<'_>,
        context: &'a mut AgentContext,
        options: &'a Selection,
        selecting: Selecting,
    ) -> futures_util::future::BoxFuture<'a, Result<Selected, HarnessError>> {
        Box::pin(async move {
            let agent = turn.agent;
            let work = matches!(selecting, Selecting::Work { .. });
            let facts = if agent.depth() == 0 && work {
                Some(self.router.root().facts(turn.cancellation).await?)
            } else {
                None
            };
            let Resolved {
                profile: snapshot,
                offer,
                offers,
                available_depth,
                mode,
            } = self
                .store
                .read(|state| self.resolve(state, agent, options, selecting, facts.clone()))?;
            let changed = snapshot.name != context.profile.name || offers;
            let offered = offer.as_ref();
            // Model activation alone must not force the workspace read of a reopened root.
            let refresh = if context.surface.is_none() {
                work
            } else {
                mode.is_some() || offers
            };
            let surface = if refresh {
                let (system, capabilities) = if let Some(change) = &mode {
                    let system = self.system_prompt(
                        agent,
                        turn.location,
                        (available_depth, &change.capabilities),
                        Some(&change.mode),
                        change.facts.clone(),
                    );
                    (system.await?, &change.capabilities)
                } else if let Some(surface) = &context.surface {
                    (surface.system.clone(), &*turn.capabilities)
                } else {
                    let mode = self
                        .held(agent, |contract, _| contract.mode.clone())
                        .ok_or_else(|| HarnessError::NoRecordedModel(agent.clone()))?;
                    let system = self.system_prompt(
                        agent,
                        turn.location,
                        (available_depth, turn.capabilities),
                        mode.as_ref(),
                        facts,
                    );
                    (system.await?, &*turn.capabilities)
                };
                let grants = (available_depth, capabilities);
                Some(self.surface(agent, system, grants, offered).await?)
            } else {
                None
            };
            let replacement = (changed || mode.is_some())
                .then(|| self.open_conversation(agent, snapshot.clone()))
                .transpose()?;
            let model = changed.then(|| SessionEvent::ModelChanged {
                profile: snapshot,
                delegation: offered.map(Applied::selection),
            });
            let events = model
                .into_iter()
                .chain(mode.as_ref().map(ModeChange::event))
                .collect();
            Ok(Selected {
                events,
                replacement,
                surface,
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
        let (inputs, joins) = match adopting {
            Adopting::Taken(input) => (Vec::from_iter(input), false),
            Adopting::Joins(inputs) => (inputs, true),
        };
        if !selected.events.is_empty() || !inputs.is_empty() {
            let command = if inputs.is_empty() {
                Command::Journal
            } else {
                Command::Start
            };
            // The queued inputs leave their queue in the step that commits them.
            let agent = turn.agent.clone();
            let entries = selected
                .events
                .drain(..)
                .map(|event| (agent.clone(), event));
            let events = entries.collect();
            let mut plan = Plan::new(events, move |state, _| {
                joins.then(|| state.agents.committed(&agent));
            });
            for input in inputs {
                plan.user(turn.agent.clone(), input.content, input.attachments);
            }
            let agent = turn.agent.clone();
            self.store
                .commit(command, move |state| {
                    if joins && !state.agents.busy(&agent) {
                        return Err(HarnessError::Interrupted);
                    }
                    Ok(plan)
                })
                .await?;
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
        let selected = match self
            .select(turn, context, &options, Selecting::Work { images: false })
            .await
        {
            Ok(selected) => selected,
            Err(error) => return Some(Err(error)),
        };
        // The delivery commits after the selection, so it is presented under the
        // grants the selection gives.
        let capabilities =
            (selected.mode.as_ref()).map_or(&*turn.capabilities, |change| &change.capabilities);
        let viewer = skyhook_tools::diagnostic::DiagnosticViewer::new(
            capabilities.target_view(),
            turn.location,
        );
        let delivery = self.deliver_events(turn.agent, viewer, &selected.events, Boundary::Jobs);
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
        let session = open_session(&harness).await;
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

    /// Switching models changes whether the prompt explains runtime state, without
    /// changing the rest of the agent's instructions.
    #[tokio::test]
    async fn the_state_explanation_follows_model_switches() {
        use skyhook_display::provider::{model::StateMode, protocol::StateLifetime};

        let root = tempfile::tempdir().unwrap();
        let requests = Requests::default();
        let provider =
            scripted_provider(&requests, [answer("one"), answer("two"), answer("three")]);
        let mut quiet = crate::tests::profile("quiet", false);
        quiet.state_mode = StateMode::None;
        let harness = Harness::new(serving(root.path(), provider, [("quiet", quiet)]));
        let session = open_session(&harness.await.unwrap()).await;
        session.prompt("start").await.unwrap();
        session.activate_on(&model_choice("quiet")).await.unwrap();
        session.prompt("without state").await.unwrap();
        let back = session
            .selection(Some(&model_choice("test")), None)
            .unwrap();
        session
            .prompt_with_options("with state", vec![], back)
            .await
            .unwrap();
        shutdown_session(session).await;

        let captured = requests.lock().unwrap();
        let open = skyhook_display::session::STATE.open();
        for (request, model) in captured.iter().zip(["test", "quiet", "test"]) {
            assert_eq!(request.model.as_str(), model);
            let current =
                crate::tests::states(request).any(|s| s.lifetime == StateLifetime::Current);
            assert_eq!(current, model != "quiet");
            assert_eq!(request.system[0].text.contains(&open), current);
        }
        assert_eq!(captured[0].system, captured[2].system);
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
    async fn ordinary_prompt_still_waits_for_its_own_turn() {
        let (_root, tracking, session) = start(true).await;
        let turn = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let ordinary = spawn_prompt(&session, "test:ordinary");
        until_queued(&session, &session.root).await;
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

    fn model(name: &str) -> ModelChoice {
        format!("queue-test/{name}")
            .parse::<ModelRef>()
            .unwrap()
            .into()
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
        assert!(model_changes(&session.store().records()).is_empty());
        bounded(session.activate_on(&model("second")))
            .await
            .unwrap();
        assert_eq!(
            model_changes(&session.store().records()),
            ["queue-test/second"]
        );
        stop(&session).await;
    }

    /// An explicit row always runs as sent. Only a choice made after the
    /// row was queued survives for the next submission naming no model.
    #[tokio::test]
    async fn a_queued_model_supersedes_only_earlier_choices() {
        for (before, edit) in [(false, false), (true, false), (false, true), (true, true)] {
            let (_root, tracking, session) = start(true).await;
            let turn = spawn_prompt(&session, "test:first");
            tracking.request(0).await;
            let third = "queue-test/third";
            let row = queued("test:third", vec![], (!edit).then_some(third));
            let choice = model("second");
            if before {
                bounded(session.activate_on(&choice)).await.unwrap();
            }
            let ids = bounded(enqueue_prompts(&session, vec![row])).await.unwrap();
            if !before {
                bounded(session.activate_on(&choice)).await.unwrap();
            }
            if edit {
                let editor = QueueEditor::default();
                let mut row = bounded(session.edit_row(ids[0], editor.clone()))
                    .await
                    .unwrap();
                row.choice = Some(model("third"));
                bounded(session.finish_edit(ids[0], editor, EditEnd::Save(row)))
                    .await
                    .unwrap();
            }
            tracking.release(0);
            assert_eq!(tracking.pass(1).await.model.as_str(), "third-model");
            bounded(turn).await.unwrap().unwrap();
            let next = spawn_prompt(&session, "test:after");
            let expected = if before {
                "third-model"
            } else {
                "second-model"
            };
            assert_eq!(tracking.request(2).await.model.as_str(), expected);
            bounded(next).await.unwrap().unwrap();
            stop(&session).await;
        }
    }

    /// A model chosen while the turn runs that the history cannot take refuses the
    /// work the root takes next, as a message sent on it would be: a prompt is refused
    /// to its caller, and a queued one fails the turn, held for a retry on another
    /// model. Between turns, such a choice is refused to its caller.
    #[tokio::test]
    async fn a_choice_the_history_cannot_take_refuses_the_next_work() {
        use std::assert_matches;
        let (_root, tracking, session) = start(false).await;
        let image = queued("test:image", vec![unsupported().await], None);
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
        let row = queued("test:row", vec![], None);
        enqueue_batch(&session, vec![row]).await;
        until_held(&session, &["test:row"]).await;
        assert_eq!(failures(&session.store().records()).len(), 1);
        let retried = retry(&session, "queue-test/second");
        let request = tracking.pass(1).await;
        assert_eq!(request.model.as_str(), "second-model");
        assert_eq!(texts(request.messages()), ["test:image", "test:row"]);
        assert_eq!(bounded(retried).await.unwrap().unwrap(), "answer-1");
        let idle = bounded(session.activate_on(&model("blind"))).await;
        assert_matches!(idle, Err(HarnessError::ImagesUnsupported(_)));
        stop(&session).await;
    }

    /// A root switched into another delegation is offered its models from its next
    /// request, under the prompt it held, while a tree it started before keeps what it
    /// was offered: a grandchild started after the switch is offered the delegation its
    /// parent was, and its calls are admitted against that, not against the root's.
    #[tokio::test]
    async fn a_running_child_keeps_its_offer_across_a_switch() {
        let root = tempfile::tempdir().unwrap();
        let child = json!({"prompt": "child", "model": "test/small", "depth": 2, "bg": true});
        let grand = json!({"prompt": "grand", "model": "test/large", "depth": 1});
        let refused = json!({"prompt": "refused", "model": "test/coder"});
        let great = json!({"prompt": "great", "model": "test/small"});
        let call = |id, arguments| response(vec![tool_call(0, id, "agent", arguments)]);
        let steps = [
            Step::new(call("child", child)).model("large"),
            Step::new(answer("started")).model("large"),
            Step::new(call("grand", grand)).model("small").gated(),
            Step::new(call("refused", refused)).model("large"),
            Step::new(call("great", great)).model("large"),
            Step::new(answer("great done")).model("small"),
            Step::new(answer("grand done")).model("large"),
            Step::new(answer("child done")).model("small"),
            Step::new(answer("switched")).model("coder"),
            Step::new(answer("told")).model("coder"),
        ];
        let provider = Script::new(steps, &Requests::default());
        let harness = Harness::new(two_delegations(root.path(), provider.clone()));
        let session = open_session(&harness.await.unwrap()).await;
        assert_eq!(bounded(session.prompt("start")).await.unwrap(), "started");
        let first = provider.request(0).await;
        let alpha = json!(["test/large", "test/small", null]);
        assert_eq!(offered_models(&first), alpha);
        let beta = ModelChoice::Delegation("beta".parse().unwrap());
        let switch = session.selection(Some(&beta), None).unwrap();
        let switched = session.prompt_with_options("switch", vec![], switch);
        assert_eq!(bounded(switched).await.unwrap(), "switched");
        let switched = provider.request(8).await;
        let offers_beta = json!(["test/coder", "test/mini", null]);
        assert_eq!(offered_models(&switched), offers_beta);
        assert_eq!(switched.system, first.system);
        let named = "return (await tool.agent({prompt: 'no', model: 'test/small'})).unwrap();";
        let named = bounded(session.run_script(named))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            named.contains("/model") && named.contains("test/coder"),
            "{named}"
        );
        // The tree started in `alpha` stays in it.
        assert_eq!(offered_models(&provider.pass(2).await), alpha);
        let grandchild = provider.request(3).await;
        assert_eq!(grandchild.model.as_str(), "large");
        assert_eq!(offered_models(&grandchild), alpha);
        assert_eq!(provider.request(5).await.model.as_str(), "small");
        provider.request(9).await;
        let records = session.runtime.store.records();
        let started = events!(&records, SessionEvent::AgentStarted { profile, delegation, .. } => {
            let offered = delegation.as_ref().map(|offered| offered.name.to_string());
            (profile.name.to_string(), offered)
        });
        let alpha = || Some("alpha".to_owned());
        assert_eq!(
            started,
            [
                ("test/large".to_owned(), alpha()),
                ("test/small".to_owned(), alpha()),
                ("test/large".to_owned(), alpha()),
                ("test/small".to_owned(), alpha()),
            ]
        );
        shutdown_session(session).await;
    }

    /// A reopened root keeps the model it runs on when the configuration moves its
    /// delegation's model: naming the delegation it is in, as a front end preselecting
    /// its outline does, moves nothing, as naming nothing does. Once the delegation is
    /// no longer offered, even running on the same model alone needs a new selection.
    #[tokio::test]
    async fn a_reopened_root_keeps_its_model_and_waits_for_a_missing_delegation() {
        use skyhook_display::config::delegation::Delegation;
        let root = tempfile::tempdir().unwrap();
        let steps = (0..4).map(|index| Step::new(answer(format!("r{index}"))).model("large"));
        let provider = Script::new(steps, &Requests::default());
        let served = ["large", "small"].map(|name| (name, crate::tests::profile(name, false)));
        let alpha: skyhook_display::config::delegation::DelegationName = "alpha".parse().unwrap();
        let harness = async |model: Option<&str>| {
            let delegation = model.map(|model| {
                let children = [(model_ref("large"), "Deep".parse().unwrap())];
                let children = children.into_iter().collect();
                let model = model_ref(model);
                (alpha.clone(), Delegation { model, children })
            });
            let mut config = serving(root.path(), provider.clone(), served.clone());
            config.delegations = delegation.into_iter().collect();
            if model.is_some() {
                config.starts = ModelChoice::Delegation(alpha.clone());
            }
            Harness::new(config).await.unwrap()
        };
        let id = crate::tests::new_id();
        let session = harness(Some("large")).await.new_session(id).await.unwrap();
        assert_eq!(bounded(session.prompt("first")).await.unwrap(), "r0");
        shutdown_session(session).await;
        let preselected = |session: &SessionHandle| {
            let records = session.store().records();
            let root = records.iter().filter(|record| record.agent == session.root);
            let outline =
                skyhook_display::session::AgentOutline::folded(root.map(|record| &**record))
                    .unwrap();
            outline.choice()
        };
        let changes = |session: &SessionHandle| {
            let records = session.store().records();
            events!(&records, SessionEvent::ModelChanged { profile, delegation } => {
                let offered = delegation.as_ref().map(|offered| offered.name.to_string());
                (profile.name.to_string(), offered)
            })
        };
        // The delegation now starts on `small`.
        let resumed = harness(Some("small"))
            .await
            .resume_session(id)
            .await
            .unwrap();
        assert!(resumed.store().observe().snapshot.warnings.is_empty());
        let choice = preselected(&resumed);
        assert_eq!(choice, ModelChoice::Delegation(alpha.clone()));
        let named = resumed.selection(Some(&choice), None).unwrap();
        let named = resumed.prompt_with_options("named", vec![], named);
        assert_eq!(bounded(named).await.unwrap(), "r1");
        assert_eq!(bounded(resumed.prompt("unnamed")).await.unwrap(), "r2");
        assert!(changes(&resumed).is_empty());
        shutdown_session(resumed).await;
        // The delegation is gone. Viewing and a refused run leave the selection intact.
        let resumed = harness(None).await.resume_session(id).await.unwrap();
        let warnings = resumed.store().observe().snapshot.warnings;
        assert!(
            warnings
                .join("\n")
                .contains("no longer offers delegation `alpha`")
        );
        assert_eq!(
            preselected(&resumed),
            ModelChoice::Delegation(alpha.clone())
        );
        let refused = bounded(resumed.prompt("unnamed")).await;
        assert!(matches!(refused, Err(HarnessError::UnknownDelegation(name)) if name == alpha));
        assert!(changes(&resumed).is_empty());
        let choice = model_choice("large");
        let alone = resumed.selection(Some(&choice), None).unwrap();
        let alone = resumed.prompt_with_options("alone", vec![], alone);
        assert_eq!(bounded(alone).await.unwrap(), "r3");
        assert_eq!(changes(&resumed), [("test/large".to_owned(), None)]);
        let request = provider.request(3).await;
        let agent = request.tools.iter().find(|tool| tool.name == "agent");
        assert!(
            agent.unwrap().input_schema["properties"]
                .get("model")
                .is_none()
        );
        shutdown_session(resumed).await;
    }

    /// Continue names a model and mode after the rows it resumes. A later
    /// row can supersede either field. Withdrawing the last resumed row
    /// takes the continuation out of the batch, not a later selection.
    #[tokio::test]
    async fn a_held_roots_continue_runs_on_the_model_it_names() {
        use skyhook_display::agent::Seen;
        for (withdrawn, name_model, name_mode) in [
            (false, false, false),
            (false, true, false),
            (false, false, true),
            (false, true, true),
            (true, true, false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let child = json!({"prompt": "child task", "depth": 0});
            let steps = [
                Step::new(response(vec![tool_call(0, "agent-0", "agent", child)])),
                Step::new(Vec::new()).midstream(),
                Step::new(answer("child done")).gated(),
                Step::new(answer("root done")),
                Step::new(answer("after")),
            ];
            let provider = Script::new(steps, &Requests::default());
            let second = crate::tests::profile("second-model", true);
            let mut config = serving(root.path(), provider.clone(), [("second", second)]);
            let look = mode_name("look");
            config
                .modes
                .modes
                .insert(look.clone(), mode(&[Capability::Read], None));
            let harness = Harness::new(config).await.unwrap();
            let session = open_session(&harness).await;
            let parent = spawn_prompt(&session, "delegate");
            provider.request(1).await;
            root_waiting(&session).await;
            assert_eq!(session.interrupt().await, 2);
            let rows = vec![
                queued("test:held", vec![], Some("test/second")),
                queued("test:withdrawn", vec![], None),
            ];
            let ids = bounded(enqueue_at(&session, rows, Seen::Held))
                .await
                .unwrap();
            bounded(session.activate_on(&model_choice("second")))
                .await
                .unwrap();
            let named = session.continuing(&model_choice("test"), &look).unwrap();
            let resumed = bounded(session.continuation(named, None)).await.unwrap();
            assert!(resumed.answer.is_none() && resumed.applied);
            provider.request(2).await;
            let waiting = &session.store().observe().snapshot.activity[&session.root];
            assert_eq!(waiting.queued[0].choice, Some(model_choice("second")));
            assert_eq!(waiting.queued[0].mode, None);
            let mut texts_sent = vec!["test:held"];
            if name_model || name_mode {
                let mut late = queued("test:late", vec![], name_model.then_some("test/second"));
                // Only the later model can take this image.
                if name_model {
                    late.attachments.push(unsupported().await);
                }
                late.mode = name_mode.then(crate::config::default_mode);
                enqueue_batch(&session, vec![late]).await;
                texts_sent.push("test:late");
            }
            // Dropping a row at the cutoff must not move the continuation
            // past later rows or lose it while an earlier row still survives.
            bounded(session.withdraw(ids[1])).await.unwrap();
            if withdrawn {
                let input = bounded(session.withdraw(ids[0])).await.unwrap();
                assert_eq!(input.options.model, Some(model_choice("second")));
                texts_sent.remove(0);
            }
            provider.release(2);
            let request = provider.request(3).await;
            let model = if name_model { "second-model" } else { "test" };
            assert_eq!(texts(request.messages()), texts_sent);
            assert_eq!(request.images().count(), usize::from(name_model));
            assert_eq!(request.model.as_str(), model);
            assert_eq!(session.changes_mode(&look), withdrawn || name_mode);
            bounded(parent).await.unwrap().unwrap();
            let next = spawn_prompt(&session, "test:after");
            assert_eq!(provider.request(4).await.model.as_str(), model);
            bounded(next).await.unwrap().unwrap();
            session.shutdown().await.unwrap();
        }
    }
}
