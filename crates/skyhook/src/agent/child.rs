//! The agent tool: launching a child agent for a call, and restarting or resuming
//! one its owner's job runs again.

use crate::config::mode::Instructions;
use skyhook_display::session::TodoItem;
use std::sync::{Arc, Weak};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::tool::catalog::{RegistryError, TARGET, ToolOptions};
use crate::{
    session::{CoreState, Plan},
    tool::{ToolError, ToolRegistryBuilder, catalog},
};
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_base::job::JobId;
use skyhook_display::config::mode::Mode;
use skyhook_display::config::mode::ModeName;
use skyhook_display::identity::AgentId;
use skyhook_display::tool::policy::{Capability, CapabilitySet};
use skyhook_display::{
    provider::model::ModelRef,
    session::{Message, SessionEvent, UserPart},
};
use skyhook_tools::diagnostic::FailureSite;

use super::{
    AgentLaunch, HarnessError, Invocation, SessionRuntime, TurnFailure,
    launch::ChildAnswer,
    queue::Input,
    tools::{harness_error, runtime_unavailable},
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AgentArgs {
    /// Task and context for the child
    pub(super) prompt: String,
    /// Initial checklist for multi-step work
    pub(super) todos: Option<Vec<TodoItem>>,
    #[serde(default)]
    #[schemars(skip)]
    pub(super) depth: usize,
    #[schemars(skip)]
    pub(super) model: Option<String>,
    #[schemars(skip)]
    pub(super) mode: Option<String>,
    #[schemars(skip)]
    pub(super) target: Option<skyhook_config::target::TargetRef>,
    /// Child workspace override: absolute, or relative to the workspace selected by target;
    /// on root, created if missing
    pub(super) workspace: Option<skyhook_base::path::TargetPath>,
}

/// The brief in an agent call's stored arguments, which keep the envelope the executor took
/// off before the handler.
#[derive(Deserialize)]
pub(crate) struct Brief {
    pub(crate) prompt: String,
}

/// A nullable choice among `(name, description)` pairs; None without any.
fn choice_input(summary: &str, choices: &[(impl AsRef<str>, String)]) -> Option<Value> {
    if choices.is_empty() {
        return None;
    }
    let names = choices.iter().map(|(name, _)| json!(name.as_ref()));
    let names: Vec<Value> = names.chain([Value::Null]).collect();
    let lines = choices
        .iter()
        .map(|(name, text)| format!("\n- {}{text}", name.as_ref()));
    let description = format!("{summary}{}", lines.collect::<String>());
    Some(json!({"type": ["string", "null"], "enum": names, "description": description}))
}

pub(super) fn register_child_agent(
    builder: &mut ToolRegistryBuilder,
    runtime: Weak<SessionRuntime>,
    modes: &super::Modes,
) -> Result<(), RegistryError> {
    let modes = modes.modes.clone();
    builder.register(
        skyhook_display::tool::names::AGENT,
        "Start a child. Your children keep their names after completion. Reuse fails immediately and identifies the job. With `bg:true`, check for failure: an ID doesn't confirm startup. Later failures arrive as job events.

Foreground calls wait for completion. If the child asks, you get a question event and your blocked call moves to the background: `agent` returns the `waiting_input` child, `script` the running script. By default `await tool.agent(...)` still waits for the final JobView, so pool can bound concurrency. Interim replies arrive as events (background) or in `messages` (foreground).

`control({job,send})` delivers answers or follow-ups at the next model request or resumes a completed, failed, interrupted or cancelled child with history and job ID intact. Key merged answers by question header.",
        ToolOptions::default().job_role(skyhook_display::job::JobRole::Agent)
            .result::<crate::job::ChildResult>()
            .named()
            .requires(Capability::Agents)
            .computed_input("depth", |_, offer| {
                let deepest = offer.available_depth.checked_sub(1)?;
                Some(json!({
                    "type": "integer",
                    "description": "Levels of delegation the child may use; 0 means it cannot start children",
                    "minimum": 0,
                    "maximum": deepest,
                    "default": 0
                }))
            })
            .conditional_input(TARGET, Capability::Targets, skyhook_config::target::TargetRef::schema())
            .computed_input("model", move |_, offer| {
                let offered = offer.delegates.iter().flat_map(|delegates| delegates.iter());
                let choices: Vec<_> = offered.map(|(name, hint)| (name.to_string(), format!(": {hint}"))).collect();
                choice_input("Model for the child; omitted inherits yours", &choices)
            })
            .computed_input("mode", move |capabilities, _| {
                let offered = modes.iter().filter(|(_, mode)| mode.offered_to(capabilities));
                let choices: Vec<_> = offered
                    .map(|(name, mode)| {
                        let granted: Vec<_> = mode.capabilities.iter().map(|capability| capability.as_str()).collect();
                        let granted = if granted.is_empty() { "none".to_owned() } else { granted.join(", ") };
                        let hint = mode.hint.as_ref().map_or("", skyhook_base::newtype::Prose::as_str);
                        (name.as_str(), format!(" [{granted}]: {hint}"))
                    })
                    .collect();
                choice_input("Mode limiting what the child can do; omitted inherits what you can", &choices)
            })
            .background()
            .input(),
        move |input: AgentArgs| {
            let runtime = runtime.clone();
            let job = Some(crate::tool::catalog::JobLocation {
                target: input.target.clone(),
                workspace: input.workspace.clone(),
            });
            let invocation = catalog::Invocation::reply(move |context| async move {
                let runtime = runtime.upgrade().ok_or_else(runtime_unavailable)?;
                let owner = context.agent();
                let unstarted = || ToolError::failed("parent agent never started")
                    .operation(Operation::Lookup, Subject::Label(format!("parent agent {owner}"))).effects(Effects::NotStarted);
                let held = runtime.held(owner, |contract, _| {
                    let runs = super::Runs { model: contract.profile.name.clone(), delegation: contract.delegation.clone() };
                    (runs, contract.mode.clone())
                });
                let caller = held.ok_or_else(unstarted)?;
                let location = context.job_location().clone();
                // The call connected a remote target, approved with it, before this ran.
                let facts = Some(context.job_target()?.facts());
                let (launch, prompt) = child_launch(&runtime, input, (owner.depth(), context.capabilities()), caller, location, facts)?;
                let child = runtime.next_child(owner).await.ok_or_else(unstarted)?;
                let created = context.create_job_workspace().await?;
                let launched = runtime.launch_child(child.clone(), launch, context.job(), prompt);
                let launched = launched.await;
                let answer = launched.map_err(|error| {
                    skyhook_tools::builtins::atomic::left_by(created, launch_error(error, &child))
                })?;
                run_child_request(&runtime, &context, &child, answer).await
            });
            Ok(catalog::Admitted {
                job,
                ..catalog::Admitted::host(invocation)
            })
        },
    )?;
    Ok(())
}

/// Why a child agent could not start, or start again.
fn launch_error(error: HarnessError, child: &skyhook_display::identity::AgentId) -> ToolError {
    let subject = Subject::Label(format!("child agent {child}"));
    let error = match error {
        error if stopped_starting(&error) => (ToolError::interrupted()
            .operation(Operation::Prepare, subject))
        .effects(Effects::NotStarted),
        HarnessError::Job(error @ crate::job::JobError::NameTaken { .. }) => error.into(),
        error => {
            (harness_error(error).operation(Operation::Create, subject)).effects(Effects::Unknown)
        }
    };
    error.at(FailureSite::Host)
}

/// Check `input` as the launch its call makes, with the prompt that begins it,
/// against its caller's depth, what it now holds and what it runs on. The child is offered
/// what its caller is; the schema admitted only a depth the caller may give and a model it
/// is offered, which the catalog may no longer serve.
fn child_launch(
    runtime: &SessionRuntime,
    input: AgentArgs,
    (depth, caller): (usize, &CapabilitySet),
    (runs, inherited): (super::Runs, Option<crate::session::AppliedMode>),
    location: skyhook_tools::target::ExecutionLocation,
    facts: Option<skyhook_worker::target::Facts>,
) -> Result<(AgentLaunch, String), ToolError> {
    let super::Runs { model, delegation } = runs;
    let model = match input.model {
        Some(name) => {
            let served = |model: &ModelRef| runtime.harness.models.contains_key(model);
            let model = name.parse::<ModelRef>().ok().filter(served);
            model.ok_or_else(|| invalid_argument(["model"], format!("unknown model `{name}`")))?
        }
        None => model,
    };
    let modes = &runtime.harness.modes.modes;
    let name = match &input.mode {
        Some(name) => {
            let offered = |(_, mode): &(&ModeName, &Mode<Instructions>)| mode.offered_to(caller);
            let Some((name, _)) = modes.get_key_value(name.as_str()).filter(offered) else {
                return Err(invalid_argument(["mode"], format!("unknown mode `{name}`")));
            };
            Some(name)
        }
        // A hint opts into explicit selection only. Render an inherited template
        // for the child's own role, location and depth, not its parent's.
        None => inherited
            .as_ref()
            .map(|mode| &mode.name)
            .filter(|name| modes.contains_key(*name)),
    };
    let ceiling = &runtime.capabilities & caller;
    let (mode, capabilities) = if let Some(name) = name {
        let applied = runtime.applied(
            name,
            depth + 1,
            &location,
            input.depth,
            &ceiling,
            facts.clone(),
        );
        let (applied, granted) = applied.map_err(harness_error)?;
        (Some(applied), granted)
    } else {
        // A retained caller can still hold a mode the host no longer defines.
        (inherited, ceiling)
    };
    let launch = AgentLaunch::New {
        model,
        delegation,
        todos: input.todos,
        available_depth: input.depth,
        location,
        mode,
        capabilities,
        facts: facts.map(Box::new),
    };
    Ok((launch, input.prompt))
}

/// Run an agent call's installed child again with owner input, its loop started
/// again under its journaled contract if it parked or a restart left none, for
/// its owner as its journaled contract now lets it act. The runtime reference is
/// weak: jobs must not retain their own manager.
pub(super) fn child_resume_handler(
    runtime: Weak<SessionRuntime>,
    restarting: crate::job::Restarting,
) -> crate::job::ResumeHandler {
    Arc::new(move |value, input| {
        let (runtime, restarting) = (runtime.upgrade(), restarting.clone());
        Box::pin(async move {
            let runtime = runtime.ok_or_else(runtime_unavailable)?;
            let crate::job::Restarting {
                job,
                owner,
                parent,
                location,
                cancellation,
                restart: _,
            } = restarting;
            let cancelled = cancellation.clone();
            let resumed = async {
                let (journaled, (_, capabilities), _) =
                    (runtime.journaled(&owner).await).map_err(|error| not_restarted(job, error))?;
                let authorization = crate::tool::authorization::AuthorizationSubject {
                    agent: owner,
                    job,
                    parent,
                    capabilities,
                    cancellation,
                };
                let context = crate::tool::ToolContext::new(
                    authorization,
                    location,
                    journaled.contract.location,
                    input,
                    runtime.jobs.clone(),
                );
                let child = runtime.jobs.child_agent(job).await.ok_or_else(|| {
                    ToolError::failed("the call has no child to resume").at(FailureSite::Host)
                })?;
                let content = value.iter().map(owner_input).collect();
                let answer = restart_child(&runtime, job, &child, content).await?;
                run_child_request(&runtime, &context, &child, answer).await
            };
            // As dispatch ran the call: a cancellation requested before the restart
            // took its child stops the child starting, and is the outcome.
            let result = resumed.await.map(crate::job::Completion::Reply);
            crate::tool::executor::cancellation_result(result, cancelled.is_cancelled())
        })
    })
}

fn owner_input(value: &serde_json::Value) -> UserPart {
    let text = format!("Owner input: {value}");
    UserPart::ParentInput { text }
}

/// Start child agent `child`'s next invocation with owner input `content`,
/// releasing the answer the last one held as a reply. The receiver resolves with
/// the new invocation's answer.
async fn restart_child(
    runtime: &Arc<SessionRuntime>,
    job: JobId,
    child: &AgentId,
    content: Vec<UserPart>,
) -> Result<ChildAnswer, ToolError> {
    let started = child.clone();
    let restart =
        move |state: &CoreState| restart(state, job, started, content, std::convert::identity);
    let restarted = runtime.with_loops(child, restart).await;
    restarted.map_err(|error| not_restarted(job, error))
}

/// Owner input joining a child's next request, after anything it already holds.
fn update(content: Vec<UserPart>) -> Input {
    Input {
        options: Default::default(),
        content,
        attachments: Vec::new(),
    }
}

/// Transfer the call's mailbox backlog behind its launch prompt before the
/// child's loop can claim its first request.
pub(super) fn queue_launch_input(state: &mut CoreState, job: JobId, child: &AgentId) {
    let pending = state.jobs.launch_input(job);
    if !pending.is_empty() {
        state.agents.queue(
            child,
            vec![update(pending.iter().map(owner_input).collect())],
        );
    }
}

/// Give child agent `child` owner input: it joins the open invocation at its
/// next request boundary, or starts the next after an answer. An update
/// accepted before a stop and forwarded afterwards waits for resumption.
async fn owner_update(
    runtime: &Arc<SessionRuntime>,
    job: JobId,
    child: &AgentId,
    content: Vec<UserPart>,
) -> Result<Option<ChildAnswer>, ToolError> {
    let updated = child.clone();
    // A parked child has no facts until the change that starts its loop.
    let input = move |state: &CoreState| {
        let child = updated;
        let answered = match state.agents.get(&child) {
            Some(facts) => {
                facts.invocation == Invocation::Resolved && !state.agents.holding(&child)
            }
            None => state.stopped_turn(&child).is_none(),
        };
        if answered {
            return restart(state, job, child, content, Some);
        }
        Ok(Plan::new(Vec::new(), move |state, _| {
            state.agents.queue(&child, vec![update(content)]);
            None
        }))
    };
    let updated = runtime.with_loops(child, input).await;
    updated.map_err(|error| not_restarted(job, error))
}

/// What [`restart_child`] commits once `child`'s loop runs, its answer's
/// receiver passed `into` its result.
fn restart<T: Send + 'static>(
    state: &CoreState,
    job: JobId,
    child: AgentId,
    content: Vec<UserPart>,
    into: fn(ChildAnswer) -> T,
) -> Result<Plan<T>, HarnessError> {
    let mut events = crate::job::Jobs::release_answer(state, job)?;
    // An explicit follow-up normally opens the invocation as a launch's prompt
    // does. It must not overtake input the child still holds from before the stop.
    let mut prompt = (!content.is_empty()).then_some(content);
    if !state.agents.holds(&child)
        && let Some(content) = prompt.take()
    {
        events.push((
            child.clone(),
            SessionEvent::MessageCommitted {
                message: Message::User(content),
            },
        ));
    }
    Ok(Plan::new(events, move |state, _| {
        crate::job::woken(state, job);
        let (done, received) = oneshot::channel();
        let facts = (state.agents.get_mut(&child)).expect("the change runs its loop");
        facts.invocation = Invocation::Open;
        if let Some(content) = prompt {
            state.agents.queue(&child, vec![update(content)]);
        }
        state.agents.begin(&child, Some(done));
        into(received)
    }))
}

/// Wait for `child`'s answer to the invocation whose answer arrives on `done_rx`,
/// passing on what its owner sends meanwhile.
async fn run_child_request(
    runtime: &Arc<SessionRuntime>,
    context: &crate::tool::ToolContext,
    child: &skyhook_display::identity::AgentId,
    mut done_rx: super::launch::ChildAnswer,
) -> Result<String, ToolError> {
    let job = context.job();
    // Resumption runs this outside dispatch, which would otherwise bind the host site.
    let failure = |operation, effects| {
        move |error: ToolError| {
            error
                .operation(operation, Subject::Job(job))
                .at(FailureSite::Host)
                .effects(effects)
        }
    };
    loop {
        tokio::select! {
            result = &mut done_rx => {
                let reply = result
                    .map_err(|_| failure(Operation::Receive, Effects::Unknown)(ToolError::failed("child agent stopped before returning a result")))?;
                // An interrupted invocation may still have accepted input in its
                // mailbox. Close it and queue that input before publishing the stop.
                let inputs = context.drain_input(reply.is_ok()).await;
                let content = inputs.iter().map(owner_input).collect();
                match reply {
                    Ok(reply) if inputs.is_empty() => return Ok(reply),
                    Ok(reply) => {
                        done_rx = restart_child(runtime, job, child, content).await
                            .map_err(|error| error.with_result(crate::job::Completion::Reply(reply).into()))?;
                    }
                    Err(error) => {
                        if !inputs.is_empty() {
                            drop(owner_update(runtime, job, child, content).await?);
                        }
                        return Err(failure(Operation::Wait, Effects::Unknown)(match error {
                            TurnFailure::Interrupted => ToolError::interrupted(),
                            other => ToolError::failed(other.told_parent()),
                        }));
                    }
                }
            }
            value = context.receive() => {
                let value = match value {
                    Ok(value) => value,
                    Err(error) => {
                        runtime.interrupt_tree(child).await;
                        return Err(failure(Operation::Receive, Effects::Unknown)(error));
                    }
                };
                // No answer to the child's questions reaches this mailbox.
                let sent = owner_update(runtime, job, child, vec![owner_input(&value)]).await;
                if let Some(restarted) = sent? {
                    done_rx = restarted;
                }
            }
        }
    }
}

fn invalid_argument<S: AsRef<str>>(
    path: impl IntoIterator<Item = S>,
    message: impl std::fmt::Display,
) -> ToolError {
    ToolError::invalid_arguments(message)
        .operation(Operation::Validate, Subject::argument(path))
        .effects(Effects::NotStarted)
}

/// How job `job` reports that what runs it again could not start: an agent call
/// whose child or owner could not be started, as either restart kind finds it.
pub(super) fn not_restarted(job: JobId, error: crate::agent::HarnessError) -> ToolError {
    let error = match error {
        error if stopped_starting(&error) => ToolError::interrupted(),
        error => harness_error(error),
    };
    error
        .operation(Operation::Send, Subject::Job(job))
        .at(FailureSite::Host)
        .effects(Effects::NotStarted)
}

/// A session that no longer starts agents refused it, which interrupts the call.
fn stopped_starting(error: &HarnessError) -> bool {
    matches!(
        error,
        HarnessError::Session(crate::session::SessionError::Refused(_))
    )
}

#[cfg(test)]
mod tests {
    use crate::agent::tests::*;
    use crate::config::mode::Instructions;
    use crate::session::{Schema, tests::host};
    use crate::tests::bounded;
    use crate::tests::new_id;
    use skyhook_tools::target::ExecutionLocation;

    /// An agent may name only the models its delegation offers, with their hints in its
    /// order, and the modes offered to it, which it is told per agent; with none to name,
    /// as on a model alone, the input is absent. A chosen mode is the child's. A child must
    /// get less depth than its parent has, so only zero is offered when a lowered limit
    /// leaves a reopened agent with one level.
    #[tokio::test]
    async fn children_take_only_their_delegations_models_and_modes_their_parent_could_hold() {
        use skyhook_display::config::delegation::Delegation;
        use skyhook_display::config::mode::Mode;
        let root = tempfile::tempdir().unwrap();
        let requests = Requests::default();
        let agent_input = |index: usize, name: &str| {
            let requests = requests.lock().unwrap();
            let agent = requests[index]
                .tools
                .iter()
                .find(|tool| tool.name == "agent");
            agent.unwrap().input_schema["properties"][name].clone()
        };
        let plain = |max_child_depth| {
            Harness::new(HarnessConfig {
                max_child_depth,
                ..builder(root.path(), requests.clone())
            })
        };
        let session = open_session(&plain(2).await.unwrap()).await;
        session.prompt("root request").await.unwrap();
        assert!(agent_input(0, "model").is_null() && agent_input(0, "mode").is_null());
        let depth_bounds = |index| {
            let offered = agent_input(index, "depth");
            ["minimum", "maximum", "default"].map(|bound| offered[bound].clone())
        };
        assert_eq!(depth_bounds(0), [0, 1, 0]);
        let id = session.id();
        shutdown_session(session).await;
        let session = plain(1).await.unwrap().resume_session(id).await.unwrap();
        session.prompt("root request").await.unwrap();
        assert_eq!(depth_bounds(1), [0, 0, 0]);
        shutdown_session(session).await;
        requests.lock().unwrap().clear();

        let mode = |capabilities: &[Capability], hint: Option<&str>| Mode {
            capabilities: listed(capabilities),
            instructions: Some(format!("Holds {}.", capabilities.len()).parse().unwrap()),
            hint: hint.map(|hint| hint.parse().unwrap()),
            description: None,
        };
        let (read, agents) = (Capability::Read, Capability::Agents);
        let modes = [
            (
                "work",
                mode(
                    &[read.clone(), Capability::Write, agents.clone()],
                    Some("Works"),
                ),
            ),
            (
                "scout",
                mode(&[read.clone(), agents.clone()], Some("Delegates reading")),
            ),
            ("idle", mode(&[], Some("Thinks"))),
            (
                "online",
                mode(
                    &[read.clone(), Capability::Network],
                    Some("Looks things up"),
                ),
            ),
        ];
        let served = ["cheap", "spare"].map(|name| (name, crate::tests::profile(name, false)));
        let provider = scripted_provider(&requests, (0..3).map(|_| answer("done")));
        let modes = modes.map(|(name, mode)| (name.parse().unwrap(), mode));
        let hinted = |name: &str, hint: &str| (model_ref(name), hint.parse().unwrap());
        let pair = Delegation {
            model: model_ref("test"),
            children: [hinted("cheap", "Cheap"), hinted("test", "Deep")]
                .into_iter()
                .collect(),
        };
        let name: skyhook_display::config::delegation::DelegationName = "pair".parse().unwrap();
        let harness = Harness::new(HarnessConfig {
            max_child_depth: 2,
            modes: Modes::of(modes.into(), mode_name("work")),
            delegations: [(name.clone(), pair)].into(),
            starts: ModelChoice::Delegation(name),
            ..serving(root.path(), provider, served)
        });
        let harness = harness.await.unwrap();
        let session = open_session(&harness).await;
        session.prompt("root request").await.unwrap();
        let offered = agent_input(0, "model");
        assert_eq!(offered["enum"], json!(["test/cheap", "test/test", null]));
        assert_eq!(
            offered["description"],
            "Model for the child; omitted inherits yours\n- test/cheap: Cheap\n- test/test: Deep"
        );
        // Only the modes offered to it are named: `work` holds no network.
        let offered = agent_input(0, "mode");
        assert_eq!(offered["enum"], json!(["work", "scout", "idle", null]));
        let description = offered["description"].as_str().unwrap();
        assert!(description.contains("\n- scout [read, agents]: Delegates reading"));
        assert!(description.contains("\n- idle [none]: Thinks"));
        assert!(!description.contains("interactive"));

        // Choices outside the offered enums are refused at admission.
        for refused in ["{mode:'online'}", "{model:'test'}", "{model:'test/spare'}"] {
            let script =
                format!("return (await tool.agent({{prompt:'no', ...{refused}}})).unwrap();");
            assert!(session.run_script(script).await.is_err(), "{refused}");
        }
        let child =
            "return await tool.agent({prompt:'go', depth:1, mode:'scout', model:'test/cheap'});";
        assert_eq!(
            session.run_script(child).await.unwrap().value["value"]["result"]["reply"],
            "done"
        );
        // The child holds less than its parent, so it is offered less.
        assert_eq!(
            agent_input(1, "mode")["enum"],
            json!(["scout", "idle", null])
        );
        let child = requests.lock().unwrap()[1].clone();
        assert_eq!(child.model.as_str(), "cheap");
        assert!(
            child.system[0]
                .text
                .contains("<mode name=\"scout\">\nHolds 2.")
        );
        let records = session.runtime.store.records();
        let started = events!(&records, SessionEvent::AgentStarted { mode, capabilities, .. } => (mode.clone().map(|mode| mode.name), capabilities.clone()));
        // Interaction follows the parent; the mode grants the rest.
        let held = [read.clone(), agents.clone(), Capability::Interactive]
            .into_iter()
            .collect();
        assert_eq!(started[1], (Some(mode_name("scout")), held));
        shutdown_session(session).await;
    }

    #[tokio::test]
    async fn child_target_lookup_preserves_safe_admission_diagnostics() {
        use skyhook_base::failure::{Effects, Operation, Subject};
        use skyhook_tools::diagnostic::Cause;

        let root = tempfile::tempdir().unwrap();
        let harness = Harness::new(HarnessConfig {
            modes: granting(&Capability::ALL),
            ..builder(root.path(), Requests::default())
        });
        let harness = harness.await.unwrap();
        let session = open_session(&harness).await;
        for inherited in [false, true] {
            let mut executor = session.runtime.executor().clone();
            let mut args = json!({"prompt":"no"});
            if inherited {
                executor = executor
                    .with_capabilities(CapabilitySet::default())
                    .with_location(ExecutionLocation::named(
                        "private-missing-target".parse().unwrap(),
                        crate::tests::text(root.path()),
                    ));
            } else {
                executor = executor.with_capabilities(Capability::ALL.into_iter().collect());
                args["target"] = json!("private-missing-target");
            }
            let error = bounded(executor.execute(session.root.clone(), "agent", args, None))
                .await
                .unwrap_err();
            let diagnostic = error.diagnostic();
            assert_eq!(
                diagnostic.cause,
                Cause::InvalidArguments("unknown target".into())
            );
            assert_eq!(diagnostic.context.operation, Operation::Lookup);
            assert_eq!(diagnostic.context.subject, Subject::argument(["target"]));
            assert_eq!(diagnostic.context.effects, Effects::NotStarted);
            assert!(
                !diagnostic
                    .render(CapabilitySet::default().target_view())
                    .contains("private-missing-target")
            );
        }
        shutdown_session(session).await;
    }

    /// A child in a mode is held to it: depth still withholds `agents`, a mode it could
    /// not hold is unknown to it, and a restart returns it to the mode it started in.
    #[tokio::test]
    async fn a_child_keeps_its_mode_through_depth_delegation_and_restart() {
        use skyhook_display::config::mode::Mode;
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let requests = Requests::default();
        let mode = |capabilities: &[Capability], instructions: &str| Mode {
            capabilities: listed(capabilities),
            instructions: Some(instructions.parse().unwrap()),
            hint: Some("Hinted".parse().unwrap()),
            description: None,
        };
        let (read, write, agents) = (Capability::Read, Capability::Write, Capability::Agents);
        let build = |scout: Mode<Instructions>, responses: Vec<Vec<ResponseEvent>>| {
            let provider = scripted_provider(&requests, responses);
            let modes = [
                (
                    "work",
                    mode(&[read.clone(), write.clone(), agents.clone()], "Work."),
                ),
                ("scout", scout),
            ];
            // No turn is scripted for the completions: the held window keeps them.
            let modes = modes.map(|(name, mode)| (name.parse().unwrap(), mode));
            Harness::new(HarnessConfig {
                coalescing: inbox::Coalescing::OPEN,
                max_child_depth: 2,
                modes: Modes::of(modes.into(), mode_name("work")),
                ..test_config(root.path(), &sessions, provider, false)
            })
        };
        let scout = mode(&[read.clone(), agents.clone()], "Scout.");
        let widen = tool_call(0, "widen", "agent", json!({"prompt": "no", "mode": "work"}));
        let responses = vec![answer("leaf"), response(vec![widen]), answer("held")];
        let session = build(scout.clone(), responses).await.unwrap();
        let session = session.new_session(new_id()).await.unwrap();
        let spawn = |depth: usize| {
            format!("return await tool.agent({{prompt:'go', mode:'scout', depth:{depth}}});")
        };
        assert_eq!(
            session.run_script(spawn(0)).await.unwrap().value["value"]["result"]["reply"],
            "leaf"
        );
        assert_eq!(
            session.run_script(spawn(1)).await.unwrap().value["value"]["result"]["reply"],
            "held"
        );
        let records = session.runtime.store.records();
        let started = events!(&records, SessionEvent::AgentStarted { mode: Some(mode), capabilities, .. } if mode.name.as_str() == "scout" => capabilities.clone());
        let interactive = Capability::Interactive;
        assert_eq!(
            started,
            [
                CapabilitySet::from_iter([read.clone(), interactive.clone()]),
                CapabilitySet::from_iter([read.clone(), agents.clone(), interactive.clone()])
            ]
        );
        let job = events!(&records, SessionEvent::JobCreated { job, spec, .. } if spec.tool == "agent" => *job)
            [1];
        {
            let captured = requests.lock().unwrap();
            let offers = |index: usize| {
                captured[index]
                    .tools
                    .iter()
                    .any(|tool| tool.name == "agent")
            };
            assert_eq!((offers(0), offers(1)), (false, true));
            let Some(skyhook_display::provider::protocol::Message::Tool(results)) =
                captured[2].messages().last()
            else {
                panic!("expected the refused delegation");
            };
            assert!(results[0].is_error, "{}", results[0].result);
        }
        let id = session.id();
        shutdown_session(session).await;

        // The configuration now widens `scout`; the retained child keeps the edition
        // it started in.
        let widened = mode(&[read.clone(), write.clone(), agents.clone()], "Changed.");
        let responses = vec![answer("again"), answer("fresh")];
        let harness = build(widened.clone(), responses).await.unwrap();
        let resumed = harness.resume_session(id).await.unwrap();
        resumed.running().await.unwrap();
        resumed.runtime.jobs.send(job, json!("more")).await.unwrap();
        assert_eq!(
            terminal(&resumed, job).await.state,
            skyhook_display::job::JobState::Completed
        );
        let child = requests.lock().unwrap().last().unwrap().clone();
        assert!(
            child.system[0].text.contains("Scout.") && !child.system[0].text.contains("Changed.")
        );
        assert!(!child.tools.iter().any(|tool| tool.name == "write"));
        let agent = child
            .tools
            .iter()
            .find(|tool| tool.name == "agent")
            .unwrap();
        // Neither of today's modes is within this child's retained grant.
        assert!(agent.input_schema["properties"]["mode"].is_null());
        // A child starting now runs the configured definition.
        let fresh = resumed.run_script(spawn(0)).await.unwrap();
        assert_eq!(fresh.value["value"]["result"]["reply"], "fresh");
        let child = requests.lock().unwrap().last().unwrap().clone();
        assert!(child.system[0].text.contains("Changed."));
        shutdown_session(resumed).await;
        // As decoded from the journal: the first child recorded `scout`'s first
        // edition, with its hint, and the new child its second.
        let opened =
            crate::session::SessionStore::open(&sessions, id, &host(), Schema::JOURNAL).await;
        let records = opened.unwrap().records();
        let recorded = events!(&records, SessionEvent::AgentStarted { mode: Some(mode), .. } if mode.name.as_str() == "scout" => mode.definition.clone());
        assert_eq!(
            recorded,
            [Some(edition(&scout)), None, Some(edition(&widened))]
        );
    }

    /// Children starting at once in a mode the session has not used record its
    /// edition once.
    #[tokio::test(flavor = "multi_thread")]
    async fn children_starting_together_record_their_mode_once() {
        use skyhook_display::config::mode::Mode;
        let root = tempfile::tempdir().unwrap();
        let requests = Requests::default();
        let mode = |capabilities: &[Capability]| Mode {
            capabilities: listed(capabilities),
            instructions: None,
            hint: Some("Hinted".parse().unwrap()),
            description: None,
        };
        let modes = [
            ("work", mode(&[Capability::Read, Capability::Agents])),
            ("look", mode(&[Capability::Read])),
        ];
        let provider = scripted_provider(&requests, (0..8).map(|_| answer("done")));
        let modes = modes.map(|(name, mode)| (name.parse().unwrap(), mode));
        let harness = Harness::new(HarnessConfig {
            max_child_depth: 1,
            modes: Modes::of(modes.into(), mode_name("work")),
            ..test_config(root.path(), &root.path().join("sessions"), provider, false)
        });
        let harness = harness.await.unwrap();
        let session = open_session(&harness).await;
        let script = "const all = [...Array(8)].map(() => tool.agent({prompt:'go', mode:'look'})); \
                      return (await Promise.all(all)).length;";
        assert_eq!(session.run_script(script).await.unwrap().value["value"], 8);
        let records = session.runtime.store.records();
        let looks = events!(&records, SessionEvent::AgentStarted { mode: Some(mode), .. } if mode.name.as_str() == "look" => mode.definition.is_some());
        assert_eq!(
            (
                looks.len(),
                looks.iter().filter(|recorded| **recorded).count()
            ),
            (8, 1)
        );
        shutdown_session(session).await;
    }

    /// A background handle reports the child's workspace as written, not where
    /// the tool runs; the child runs where it resolves.
    #[tokio::test]
    async fn background_child_handle_reports_the_childs_workspace() {
        use crate::tool::catalog::InvocationKind;
        use skyhook_base::failure::{Effects, Subject};
        let root = tempfile::tempdir().unwrap();
        let provider = scripted_provider(&Requests::default(), [answer("child done")]);
        // No turn is scripted for the completion: the held window keeps it.
        let harness = Harness::new(HarnessConfig {
            coalescing: inbox::Coalescing::OPEN,
            ..test_config(root.path(), &root.path().join("sessions"), provider, false)
        });
        let session = open_session(&harness.await.unwrap()).await;
        let workspace = std::fs::canonicalize(root.path()).unwrap();
        std::fs::create_dir(workspace.join("sub")).unwrap();
        std::os::unix::fs::symlink("sub", workspace.join("alias")).unwrap();
        let arguments = json!({"prompt":"work", "workspace":"alias", "bg":true, "name":"worker"});
        let executor = session.runtime.executor();
        // Plan one call before its competitor installs the child. Neither planning
        // nor creating the job reserves the name.
        let duplicate = json!({"prompt":"work", "workspace":"fresh", "name":"worker"});
        let racing = executor.create(
            InvocationKind::Host,
            session.root.clone(),
            "agent",
            duplicate.clone(),
            None,
        );
        let racing = bounded(racing).await.unwrap();
        let launched = executor.execute(session.root.clone(), "agent", arguments, None);
        let launched = launched.await.unwrap();
        let written = workspace.join("alias");
        let handle = launched.output.value;
        assert_eq!(
            handle["meta"]["workspace"],
            written.to_string_lossy().as_ref()
        );
        let job = terminal(&session, launched.job).await;
        assert_eq!(job.spec.location.workspace, crate::tests::text(&written));
        let records = session.runtime.store.records();
        let started = events!(&records, SessionEvent::AgentStarted { owner_job: Some(_), location, .. } => location.workspace.clone());
        let resolved = std::fs::canonicalize(workspace.join("sub")).unwrap();
        assert_eq!(started, [crate::tests::text(resolved)]);
        let fresh = workspace.join("fresh");
        let refused = executor.execute(session.root.clone(), "agent", duplicate, None);
        let refused = bounded(refused).await.unwrap_err();
        assert_eq!(refused.diagnostic().context.effects, Effects::NotStarted);
        assert!(!fresh.exists());
        // A call that passed planning can still lose at installation, after
        // creating its workspace. It reports what it changed.
        let refused = bounded(executor.run(racing)).await.unwrap_err();
        let diagnostic = refused.diagnostic();
        assert_eq!(diagnostic.context.subject, Subject::Job(launched.job));
        assert_eq!(diagnostic.context.effects, Effects::PartialChange);
        assert!(fresh.is_dir());
        shutdown_session(session).await;
    }

    #[tokio::test]
    async fn a_parent_is_told_only_the_class_of_its_childs_provider_failure() {
        use skyhook_display::provider::ProviderErrorKind;
        use skyhook_display::session::Failure;
        let message = "HTTP 401 invalid x-api-key for model `fixture-large`; run `auth login`";
        let requests = Requests::default();
        let delegate = response(vec![tool_call(
            0,
            "delegate",
            "agent",
            json!({"prompt":"work"}),
        )]);
        let child = Step::fail(ProviderErrorKind::Authentication.error(message));
        let steps = [Step::new(delegate), child, Step::new(answer("root done"))];
        let provider = Script::new(steps, &requests);
        let root = tempfile::tempdir().unwrap();
        let harness = test_harness(root.path(), &root.path().join("sessions"), provider).await;
        let session = open_session(&harness).await;
        assert_eq!(session.prompt("delegate").await.unwrap(), "root done");
        let records = session.runtime.store.records();
        let results = events!(&records, SessionEvent::MessageCommitted { message: Message::Tool(result) } => result.clone());
        let told = results
            .iter()
            .find(|result| result.name == "agent")
            .unwrap();
        assert_eq!(
            told.result["error"],
            "wait job 1 failed: the child's model request failed: Authentication"
        );
        let journaled = events!(&records, SessionEvent::AgentFailed { failure } => failure.clone());
        let kept = Failure::Provider(message.into(), ProviderErrorKind::Authentication);
        assert_eq!(journaled, [kept]);
        shutdown_session(session).await;
    }
}
