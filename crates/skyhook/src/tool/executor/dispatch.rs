//! Approve, connect and start jobs after planning.

use super::resolution::{CallReach, PlannedConnection, Resolution, Targets, stopped};
use super::*;
use crate::job::output::TargetFiles;
use crate::job::{JobOutcome, stage};
use crate::remote::PreparedConnection;
use skyhook_display::job::JobEnd;
use std::ops::ControlFlow::{Break, Continue};

impl ToolExecutor {
    pub(super) fn job_spec(
        &self,
        kind: InvocationKind,
        call: &PlannedCall,
        output_schema: Option<Arc<Value>>,
    ) -> JobSpec {
        JobSpec {
            role: call.tool.job_role(),
            origin: match kind {
                InvocationKind::Model => self.model_origin.clone(),
                InvocationKind::Host | InvocationKind::Script => None,
            },
            parent: call.parent,
            tool: call.tool.name().to_owned(),
            name: call.launch.name.clone(),
            arguments: Value::Object(call.authorization_arguments.tool.clone()),
            output_schema,
            accepts_input: call.tool.accepts_input(),
            background: call.launch.background,
            location: call.job_location.clone(),
        }
    }

    /// Authorize, prepare and launch one owned invocation. A failure is reported as
    /// preparing the call, unless it says otherwise.
    pub(super) async fn start(
        &self,
        kind: InvocationKind,
        plan: InvocationPlan,
        lease: crate::job::JobLease,
    ) -> Result<StartedExecution, ToolError> {
        let fallback = prepare_fallback(&plan);
        let started = match lease.pending().await {
            Ok(lease) => self.admit(kind, plan, lease).await,
            Err(error) => ended(error),
        };
        match started {
            Ok(StartedExecution::Failed(job, error)) => {
                Ok(StartedExecution::Failed(job, error.or(fallback)))
            }
            started => started.map_err(|error| error.or(fallback)),
        }
    }

    /// What restarts a call this executor made once an interruption ended it
    /// before it was accepted: it is planned and asked again, then runs as it
    /// would have. It holds the executor weakly, as jobs must not retain their
    /// own manager.
    pub(crate) fn relaunch(&self) -> crate::job::Relaunch {
        let (shared, model_origin) = (Arc::downgrade(&self.shared), self.model_origin.clone());
        let (caller_location, capabilities) =
            (self.caller_location.clone(), self.capabilities.clone());
        Arc::new(move |lease| {
            let executor = shared.upgrade().map(|shared| ToolExecutor {
                model_origin: model_origin.clone(),
                shared,
                caller_location: caller_location.clone(),
                capabilities: capabilities.clone(),
            });
            Box::pin(async move {
                let Some(executor) = executor else {
                    return;
                };
                let Ok(lease) = lease.reapprove().await else {
                    return;
                };
                match executor.replan(lease.id()).await {
                    Ok(plan) => drop(executor.admit(InvocationKind::Host, plan, lease).await),
                    Err(error) => drop(executor.fail_start(lease, error).await),
                }
            })
        })
    }

    /// Approve, connect and launch `plan`, whose job is pending. A call whose
    /// paths are all in this process was resolved as it was planned and is
    /// approved once. One that connects is approved for its routes alone before
    /// anything connects, which a root its host connects has none of; once
    /// connected, its targets resolve the paths it names, and the rest of its
    /// permissions are approved together. Its job runs once its last approval
    /// passes, or, approved in advance, before the flight that may perform it. A
    /// target the call names that is redefined before it connects replans the
    /// whole call, so the policy decides on current definitions.
    async fn admit(
        &self,
        kind: InvocationKind,
        mut plan: InvocationPlan,
        lease: crate::job::JobLease<stage::Pending>,
    ) -> Result<StartedExecution, ToolError> {
        let subject = AuthorizationSubject {
            agent: plan.call.agent.clone(),
            job: lease.id(),
            parent: plan.call.parent,
            capabilities: self.capabilities.clone(),
            cancellation: lease.cancellation_token(),
        };
        let mut replanned = false;
        let (subject, call, lease, connections, resolution) = loop {
            let InvocationPlan {
                mut call,
                admission,
            } = plan;
            let (connections, mut pending) = match admission {
                Admission::Resolved(resolution) => {
                    break (subject, call, Lease::Pending(lease), Vec::new(), resolution);
                }
                Admission::Routed {
                    connections,
                    pending,
                } => (connections, pending),
            };
            let routes = (connections.iter())
                .flat_map(|connection| connection.reach.permissions())
                .collect();
            let arguments = (&*call.tool, &call.authorization_arguments);
            let approved = self.approve(&subject, arguments, routes, Asking::Allowed, &[]);
            // None when a target is redefined before the call connects.
            let connected = match approved.await {
                Ok(()) => match self.connect(&connections, &subject).await {
                    Ok(connections) => Some(connections),
                    Err(RemoteError {
                        fault: RemoteFault::Authorization(AuthorizationError::TargetRedefined),
                        ..
                    }) if !replanned => None,
                    Err(RemoteError {
                        fault: RemoteFault::Cancelled,
                        ..
                    }) => return Ok(answered(lease.cancel_before_start().await)),
                    Err(error) => {
                        let error = ToolError::from(error).or(PartialContext::new(
                            Operation::Connect,
                            Subject::Tool(call.tool.name().to_owned()),
                        )
                        .at(FailureSite::Host));
                        return Ok(self.fail_start(lease, error).await);
                    }
                },
                Err(AuthorizationError::TargetRedefined) if !replanned => None,
                Err(error) => {
                    let refused = refusal(call.tool.name(), error);
                    return Ok(self.fail_start(lease, refused).await);
                }
            };
            let Some(connections) = connected else {
                replanned = true;
                plan = match self.replan(subject.job).await {
                    Ok(plan) => plan,
                    Err(error) => return Ok(self.fail_start(lease, error).await),
                };
                continue;
            };
            let targets = Targets(&connections);
            targets.place(&mut call, &mut pending);
            let preapproved = self
                .preapprove(&mut call, &pending, &targets, &subject)
                .await;
            // A call approved in advance may perform in the flight that resolves its
            // paths, which may change them as it spelled them.
            let (lease, flight) = match preapproved {
                None => (Lease::Pending(lease), None),
                Some(approved) => {
                    let running = match lease.run(changes(&mut call)).await {
                        Ok(running) => running,
                        Err(error) => return ended(error),
                    };
                    // Asking the root for its agent is still the caller's startup.
                    let environment = match self.agent(&call.tool, &call.execution_location) {
                        None => Default::default(),
                        Some(root) => match subject
                            .cancellation
                            .run_until_cancelled(root.agent_environment())
                            .await
                        {
                            Some(Ok(environment)) => environment,
                            Some(Err(error)) => {
                                return Ok(self.fail_start(running, error.into()).await);
                            }
                            None => return Ok(answered(running.cancel_before_start().await)),
                        },
                    };
                    (Lease::Running(running), Some((approved, environment)))
                }
            };
            // The worker may perform an approved operation before its reply reaches
            // us. The script can abandon a held call, but not one already performing.
            let independent = flight.is_some() && matches!(kind, InvocationKind::Script);
            let resolving = async move |executor: &Self| {
                let mut sent = None;
                let targets = Targets(&connections);
                let resolving = executor.resolve(&mut call, pending, targets, flight, &mut sent);
                let resolved = subject.cancellation.run_until_cancelled(resolving).await;
                match resolved {
                    Some(Ok(resolution)) if resolution.performing.is_none() => {
                        Continue((subject, call, lease, connections, resolution))
                    }
                    Some(Ok(resolution)) => Break(
                        executor
                            .launch(subject, call, lease, connections, resolution)
                            .await,
                    ),
                    Some(Err(error)) => Break(Ok(lease.fail(executor, error).await)),
                    None => {
                        let cancelled = stopped(sent, ToolError::cancelled_before_start());
                        Break(Ok(lease.fail(executor, cancelled).await))
                    }
                }
            };
            let resolved = if independent {
                let executor = self.clone();
                let starting = async move { resolving(&executor).await };
                match self.shared.jobs.supervisor().spawn(starting).await {
                    Ok(Some(result)) => result,
                    Ok(None) => return Err(ToolError::cancelled()),
                    Err(panicked) => std::panic::resume_unwind(panicked.into_panic()),
                }
            } else {
                resolving(self).await
            };
            match resolved {
                Continue(ready) => break ready,
                Break(started) => return started,
            }
        };
        self.launch(subject, call, lease, connections, resolution)
            .await
    }

    async fn launch(
        &self,
        subject: AuthorizationSubject,
        mut call: PlannedCall,
        lease: Lease,
        connections: Vec<PreparedConnection>,
        resolution: Resolution,
    ) -> Result<StartedExecution, ToolError> {
        let Resolution {
            target,
            job,
            source,
            permissions,
            path_facts,
            unresolved,
            performing,
        } = resolution;
        // A call performing as it flew was approved before it flew.
        if performing.is_none() {
            let admitted = Targets(&connections).admitted();
            let asking = Asking::for_unresolved(&unresolved);
            let arguments = (&*call.tool, &call.authorization_arguments);
            let approved = self.approve(&subject, arguments, permissions, asking, &admitted);
            if let Err(error) = approved.await {
                return Ok(lease.fail(self, refusal(call.tool.name(), error)).await);
            }
        }
        if let Some(unresolved) = unresolved {
            return Ok(lease.fail(self, unresolved).await);
        }
        let running = match lease.running(changes(&mut call)).await {
            Ok(running) => running,
            Err(error) => return ended(error),
        };
        if running.cancellation_token().is_cancelled() {
            let cancelled = stopped(performing, ToolError::cancelled_before_start());
            return Ok(self.fail_start(running, cancelled).await);
        }
        // A call that flew built its operation with what its process is given.
        let agent = (self.agent(&call.tool, &call.execution_location))
            .filter(|_| !call.work.flew())
            .cloned();
        let invocation = call.work.invoke();
        let result_policy = invocation.result_policy();
        let tool = call.tool;
        let (input, worker) = running.split();
        // What the call's own output keeps in files on its target, it reads there.
        let produced = (target.clone())
            .map(|target| TargetFiles::new(target, call.execution_location.clone()));
        let reach = CallReach {
            executor: self.clone(),
            tool: tool.clone(),
            arguments: call.authorization_arguments.tool,
            subject: subject.clone(),
        };
        let root = self.shared.router.root_files(&subject.agent);
        let mut context = ToolContext::new(
            subject,
            call.execution_location,
            call.caller_location,
            input,
            self.shared.jobs.clone(),
        )
        .invoked(target, Arc::new(reach), root)
        .with_fit(call.fit);
        if let Some(job) = job {
            context = context.placing(job.target, job.runs_in, job.creates);
        }
        let job = context.job();
        // The handle shows the job as launched, before its worker can finish it.
        let started = if call.launch.background {
            let launched = self.shared.jobs.snapshot(job).await.map_err(job_error)?;
            StartedExecution::Background(Box::new(launched))
        } else {
            StartedExecution::Foreground(job, result_policy, produced)
        };
        worker.launch(
            async move {
                let cancellation = context.cancellation_token();
                let fallback =
                    PartialContext::new(Operation::Execute, Subject::Tool(tool.name().to_owned()))
                        .at(tool.placement().site(context.execution_location()))
                        .paths(path_facts);
                let result = async {
                    if let Some(router) = agent {
                        context
                            .process_environment
                            .extend((router.agent_environment().await)?);
                    }
                    let source = match source {
                        Some(source) => Some(source.open(&context).await?),
                        None => None,
                    };
                    // Cancellation outranks how preparing the call ended.
                    if context.is_cancelled() {
                        return Err(stopped(performing, ToolError::cancelled_before_start()));
                    }
                    invocation.call(context.with_source(source)).await
                }
                .await;
                let outcome = crate::job::JobOutcome::from(
                    cancellation_result(result, cancellation.is_cancelled())
                        .map_err(|error| error.or(fallback)),
                );
                match result_policy {
                    ToolResultPolicy::Nothing => outcome.without_result(),
                    _ => outcome,
                }
            },
            "tool handler panicked",
        );
        Ok(started)
    }

    /// The root, for a call of `tool` at `location` whose process is given the SSH
    /// agent the root offers: one on the root by a caller that manages targets, for
    /// whom alone it replaces an agent the process would inherit.
    pub(super) fn agent(
        &self,
        tool: &crate::tool::RegisteredTool,
        location: &ExecutionLocation,
    ) -> Option<&TargetRouter> {
        let managed = location.is_root()
            && tool.managed_agent()
            && self.capabilities.contains(&Capability::Targets);
        managed.then_some(&self.shared.router)
    }

    /// Open the call's connections in order: a failed one stops before any later
    /// one opens.
    async fn connect(
        &self,
        connections: &[PlannedConnection],
        subject: &AuthorizationSubject,
    ) -> Result<Vec<PreparedConnection>, RemoteError> {
        let mut prepared = Vec::with_capacity(connections.len());
        for PlannedConnection { reach, workspace } in connections {
            let router = &self.shared.router;
            prepared.push(
                router
                    .prepare(reach.clone(), workspace.clone(), subject)
                    .await?,
            );
        }
        Ok(prepared)
    }

    /// Authorize `permissions` of `tool`'s call, from connections `admitted` along
    /// those routes.
    pub(super) fn approve<'a>(
        &'a self,
        subject: &'a AuthorizationSubject,
        (tool, arguments): (
            &'a crate::tool::RegisteredTool,
            &'a crate::tool::authorization::AuthorizationArguments,
        ),
        permissions: Vec<PermissionUse>,
        asking: Asking,
        admitted: &'a [skyhook_config::target::Revisions],
    ) -> impl Future<Output = Result<(), AuthorizationError>> + Send + 'a {
        (self.shared.router.authorization()).authorize(
            subject,
            tool.name(),
            permissions,
            arguments,
            admitted,
            asking,
        )
    }

    /// Plan job `id`'s call again against the current targets, as it was
    /// journaled and admitted once, unless the location its job journaled no
    /// longer holds.
    async fn replan(&self, id: JobId) -> Result<InvocationPlan, ToolError> {
        let call = self.shared.jobs.snapshot(id).await.map_err(job_error)?;
        let spec = &call.spec;
        let arguments = spec.arguments.clone();
        let planned = self.plan_registered(
            InvocationKind::Host,
            call.agent,
            &spec.tool,
            arguments,
            spec.parent,
        );
        let (mut plan, _) = planned
            .await
            .map_err(|error| error.effects(Effects::NotStarted))?;
        // A script's call keeps its whole results when it is planned again.
        if let Some(parent) = spec.parent
            && self
                .shared
                .jobs
                .snapshot(parent)
                .await
                .map_err(job_error)?
                .spec
                .role
                == skyhook_display::job::JobRole::Script
        {
            plan.call.fit = crate::job::output::Fit::Whole;
        }
        if plan.call.job_location != call.spec.location {
            return Err(refusal(
                plan.call.tool.name(),
                AuthorizationError::TargetRedefined,
            ));
        }
        Ok(plan)
    }

    /// End a start with `error`, which its call reports as its job's end. One that
    /// ends its job cancelled answers as every cancelled call does, with its job as
    /// it ended.
    async fn fail_start<S>(
        &self,
        lease: crate::job::JobLease<S>,
        error: ToolError,
    ) -> StartedExecution {
        let outcome = JobOutcome::from(ToolError::from_facts(error.facts().clone(), None));
        let cancelled = outcome.end() == JobEnd::Cancelled;
        let job = lease.id();
        lease.fail(outcome).await;
        match cancelled {
            true => answered(job),
            false => StartedExecution::Failed(job, error),
        }
    }
}

/// What `call` may change on its target, by its paths as they stand: none where it
/// writes none.
fn changes(call: &mut PlannedCall) -> Option<crate::job::Changes> {
    let target = call.execution_location.target.clone();
    crate::job::Changes::of(target, crate::tool::admission::changes(call.work.paths()))
}

/// What a start answers once its job has ended: the job as it ended.
fn answered(job: JobId) -> StartedExecution {
    StartedExecution::Foreground(job, ToolResultPolicy::Value, None)
}

/// A start whose job ended under it, as a cancellation's watchdog ends one its start
/// is slow to stop, answers with the job as it ended.
fn ended(error: crate::job::JobError) -> Result<StartedExecution, ToolError> {
    match error {
        crate::job::JobError::AlreadyTerminal(job) => Ok(answered(job)),
        error => Err(job_error(error)),
    }
}

/// A job's lease up to its call's last approval: it runs once that passes, or
/// before the flight of a call approved in advance.
enum Lease {
    Pending(crate::job::JobLease<stage::Pending>),
    Running(crate::job::JobLease<stage::Running>),
}

impl Lease {
    /// Running, launched to change `changes`, as its target resolved them.
    async fn running(
        self,
        changes: Option<crate::job::Changes>,
    ) -> Result<crate::job::JobLease<stage::Running>, crate::job::JobError> {
        match self {
            Self::Pending(lease) => lease.run(changes).await,
            Self::Running(lease) => lease.changing(changes).await,
        }
    }

    async fn fail(self, executor: &ToolExecutor, error: ToolError) -> StartedExecution {
        match self {
            Self::Pending(lease) => executor.fail_start(lease, error).await,
            Self::Running(lease) => executor.fail_start(lease, error).await,
        }
    }
}

/// How a call reports an authorization that refused it before it started.
pub(super) fn refusal(tool: &str, error: AuthorizationError) -> ToolError {
    if let AuthorizationError::Cancelled = error {
        return ToolError::cancelled_before_start();
    }
    ToolError::from(skyhook_tools::error::AdmissionError::from(error)).or(PartialContext::new(
        Operation::Authorize,
        Subject::Tool(tool.to_owned()),
    )
    .at(FailureSite::Host)
    .effects(Effects::NotStarted))
}

/// Cancellation determines the outcome, not whether already observed effects or
/// output happened. Apply its precedence once, before binding failure facts.
pub(crate) fn cancellation_result<T: Into<ToolOutput>>(
    result: Result<T, ToolError>,
    cancelled: bool,
) -> Result<T, ToolError> {
    if !cancelled {
        return result;
    }
    let (mut diagnostic, output) = match result {
        Err(error) => error.into_facts(),
        Ok(output) => (
            PartialDiagnostic::new(PartialContext::default(), Cause::Cancelled),
            Some(output.into()),
        ),
    };
    diagnostic.cause = Cause::Cancelled;
    Err(ToolError::from_facts(diagnostic, output))
}

#[cfg(test)]
mod tests {
    use super::super::planning::tests::build;
    use super::*;
    use crate::tool::catalog::{Admitted, TargetInput, ToolOptions};
    use crate::{tests::bounded, tool::ToolRegistryBuilder};
    use skyhook_base::failure::Effects;
    use skyhook_display::{job::JobTransition, session::SessionEvent};
    use skyhook_tools::{arguments::Arguments, diagnostic::Cause};

    /// Poll `call` one commit of the session's at a time until one of its jobs is in
    /// `state`: that job. The call is answered the commit that put it there, but not
    /// polled past it.
    async fn stepped_until<F: Future>(
        runtime: &crate::tests::TestRuntime,
        mut call: std::pin::Pin<&mut F>,
        state: JobState,
    ) -> JobId {
        bounded(async {
            loop {
                // The writer held, a commit the call sends is answered only once it lets go.
                let (release, released) = std::sync::mpsc::channel::<()>();
                let held = move |core: &mut crate::session::CoreState| {
                    core.defer(move || {
                        let _ = released.recv();
                    });
                };
                runtime.store.enqueue(held);
                assert!(futures_util::poll!(call.as_mut()).is_pending());
                drop(release);
                runtime.store.live(|_| ()).await;
                let jobs = runtime.jobs.list(&runtime.agent).await.unwrap();
                if let Some(job) = jobs.iter().find(|job| job.state == state) {
                    break job.id;
                }
            }
        })
        .await
    }

    /// `tools`, reaching targets through `router`, for a caller holding the targets
    /// capability.
    fn remote_executor(
        runtime: &crate::tests::TestRuntime,
        tools: ToolRegistryBuilder,
        router: &TargetRouter,
    ) -> ToolExecutor {
        let mut capabilities = CapabilitySet::default();
        capabilities.insert(Capability::Targets);
        (runtime.routed_executor(tools, router.clone())).with_capabilities(capabilities)
    }

    fn remote_tool(capabilities: Vec<Capability>) -> ToolRegistryBuilder {
        let mut builder = ToolRegistryBuilder::default();
        builder
            .register::<Arguments>(
                "custom_remote",
                "test",
                ToolOptions::new(capabilities)
                    .placement(ToolPlacement::Workspace(TargetInput::Execution))
                    .result::<serde_json::Value>(),
                crate::tests::producing(|_, _| async {
                    panic!("remote job must not execute locally")
                }),
            )
            .unwrap();
        builder
    }

    fn spawn_remote(
        executor: &ToolExecutor,
        agent: &AgentId,
    ) -> tokio::task::JoinHandle<Result<ExecutionResult, ToolError>> {
        let (executor, agent) = (executor.clone(), agent.clone());
        let arguments = serde_json::json!({"target":"build"});
        tokio::spawn(async move { executor.run_host(&agent, "custom_remote", arguments).await })
    }

    /// The builtins, run on a target this process's own worker serves: `build`,
    /// whose workspace and authorization root is `workspace`.
    async fn served(
        runtime: &crate::tests::TestRuntime,
        workspace: &std::path::Path,
        policy: Arc<dyn crate::tool::policy::Policy>,
    ) -> (ToolExecutor, TargetRouter) {
        let (executor, router, _) = serving(runtime, workspace, policy).await;
        (executor, router)
    }

    /// [`served`], with the worker's record of the operations it was called for.
    async fn serving(
        runtime: &crate::tests::TestRuntime,
        workspace: &std::path::Path,
        policy: Arc<dyn crate::tool::policy::Policy>,
    ) -> (
        ToolExecutor,
        TargetRouter,
        Arc<crate::remote::tests::ServingFactory>,
    ) {
        let mut builder = ToolRegistryBuilder::default();
        crate::tool::target_tools::register(&mut builder).unwrap();
        let workspace = crate::tests::text(workspace);
        let definition = crate::target::tests::definition("build", workspace, None);
        let router = TargetRouter::test(runtime, [definition], policy).await;
        let factory = Arc::new(crate::remote::tests::ServingFactory::default());
        let router = router.with_connection_factory(factory.clone());
        (remote_executor(runtime, builder, &router), router, factory)
    }

    /// A remote call is approved for its route alone before it connects, then in
    /// advance for its path resolving inside the root, then, as it resolved outside,
    /// for the path its target resolved; its output and images persist on the host,
    /// and a source it holds streams to another machine.
    #[tokio::test]
    async fn remote_calls_resolve_on_their_target_between_two_approvals() {
        use skyhook_worker::{op::CHUNK_BYTES, protocol::flow::WINDOW};
        let runtime = crate::tests::TestRuntime::new().await;
        let scratch = tempfile::tempdir().unwrap();
        let scratch = std::fs::canonicalize(scratch.path()).unwrap();
        let workspace = scratch.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let policy = crate::tests::RecordingPolicy::allowing();
        let (executor, router) = served(&runtime, &workspace, policy.clone()).await;
        let agent = &runtime.agent;
        let requests = || std::mem::take(&mut *policy.requests.lock().unwrap());

        let text = "aé🦀\n".repeat(20_000);
        let outside = scratch.join("outside.txt");
        std::fs::write(&outside, &text).unwrap();
        let arguments = serde_json::json!({"path": outside, "target": "build"});
        let read = executor.run_host(agent, "read", arguments).await.unwrap();
        let saved = runtime.jobs.output(read.job).await;
        assert_eq!(
            saved.test_bytes("/result/content").unwrap(),
            text.as_bytes()
        );
        let [route, inside, tool] = requests().try_into().unwrap();
        let is_route = |p: &PermissionUse| p.capability == Capability::Targets;
        assert!(route.permissions.iter().all(is_route));
        let path = crate::tests::path_resource(&"build".parse().unwrap(), &outside);
        assert!(!tool.permissions.iter().any(is_route));
        assert!(!inside.permissions.iter().any(|p| p.resource == path));
        assert!(tool.permissions.iter().any(|p| p.resource == path));

        let image = crate::tests::png(b"remote source bytes").await;
        std::fs::write(workspace.join("image.png"), image.bytes()).unwrap();
        let arguments = serde_json::json!({"path": "image.png", "target": "build"});
        let read = executor.run_host(agent, "read", arguments).await.unwrap();
        let images = runtime.jobs.snapshot(read.job).await.unwrap().images;
        let [image_ref] = images.try_into().unwrap();
        let stored = (runtime.store)
            .read_blob(&image_ref.blob, skyhook_media::MAX_IMAGE_BYTES as usize)
            .await
            .unwrap();
        assert_eq!(stored, image.bytes());

        let binary: Vec<u8> = (0..CHUNK_BYTES * (WINDOW + 2) + 11)
            .map(|index| (index % 253) as u8)
            .collect();
        std::fs::write(workspace.join("remote.bin"), &binary).unwrap();
        let arguments = serde_json::json!({
            "from": {"path": "remote.bin", "target": "build"}, "to": {"path": "copy.bin"},
        });
        executor.run_host(agent, "copy", arguments).await.unwrap();
        assert_eq!(
            std::fs::read(runtime.root.path().join("copy.bin")).unwrap(),
            binary
        );

        router.shutdown().await;
    }

    /// A read fails only after the destination has made the directory and requested
    /// its file. The call reports both the source's failure and the destination's change.
    #[tokio::test]
    async fn cross_target_copy_reports_partial_changes_when_the_source_fails() {
        let runtime = crate::tests::TestRuntime::new().await;
        let workspace = tempfile::tempdir().unwrap();
        let policy = Arc::new(crate::tool::policy::AllowAll);
        let (executor, router) = served(&runtime, workspace.path(), policy).await;
        let root = executor.root_location();
        let build = ExecutionLocation::named(
            "build".parse().unwrap(),
            crate::tests::text(workspace.path()),
        );
        for (from, to) in [(root, &build), (&build, root)] {
            let tree = from.workspace.native().join("tree");
            std::fs::create_dir(&tree).unwrap();
            let file = tree.join("live.db");
            std::fs::write(&file, "data").unwrap();
            let _held =
                skyhook_worker::fs::live::Held::new(&file, std::time::Duration::ZERO).unwrap();
            let copy = serde_json::json!({
                "from": {"path": "tree", "target": from.target.as_str()},
                "to": {"path": "out", "target": to.target.as_str()},
            });
            let result = bounded(executor.run_host(&runtime.agent, "copy", copy)).await;
            let context = result.unwrap_err().diagnostic().context;
            assert!(to.workspace.native().join("out").is_dir());
            assert_eq!(context.operation, Operation::Read);
            assert_eq!(context.subject, Subject::path(crate::tests::text(file)));
            assert_eq!(context.site, FailureSite::Execution(from.clone()));
            assert_eq!(context.effects, Effects::PartialChange);
        }
        router.shutdown().await;
    }

    /// A copy reads from its caller by default, even when it writes elsewhere.
    /// The route comes first, then both files on their respective machines. Ends on one
    /// machine that name it differently are copied there.
    #[tokio::test]
    async fn mutations_select_their_destination_independently_of_the_source() {
        use serde_json::json;
        use skyhook_display::tool::policy::ResourceId;
        let runtime = crate::tests::TestRuntime::new().await;
        let scratch = tempfile::tempdir().unwrap();
        let scratch = std::fs::canonicalize(scratch.path()).unwrap();
        let workspace = scratch.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::os::unix::fs::symlink(&scratch, workspace.join("out")).unwrap();
        let policy = crate::tests::RecordingPolicy::allowing();
        let (executor, router) = served(&runtime, &workspace, policy.clone()).await;
        let agent = &runtime.agent;
        let local = runtime.root.path().join("file");
        std::fs::write(&local, "original").unwrap();
        let remote = scratch.join("file");
        let build =
            ExecutionLocation::named("build".parse().unwrap(), crate::tests::text(&workspace));
        let copy = json!({"from": {"path": "file"}, "to": {"path": "out/file", "target": "build"}});
        executor
            .run_host(agent, "copy", copy.clone())
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&remote).unwrap(), "original");
        let requests = std::mem::take(&mut *policy.requests.lock().unwrap());
        let [route, files] = requests.try_into().unwrap();
        assert_eq!(route.arguments["route"]["destination"], "build");
        assert_eq!(route.arguments["tool"], copy);
        assert_eq!(route.arguments["source"]["target"], "root");
        let connects = |p: &PermissionUse| p.capability == Capability::Targets;
        assert!(route.permissions.iter().all(connects));
        let path = crate::tests::path_resource(&build.target, &remote);
        let root = ResourceId::workspace(&TargetRef::Root, &executor.root_location().workspace);
        let read = PermissionUse::new(Capability::Read, root);
        let write = PermissionUse::exact(Capability::Write, path);
        assert!(files.permissions.contains(&read));
        assert!(files.permissions.contains(&write));
        let twin = json!({"from": {"path": "file"}, "to": {"path": "twin", "target": "root"}});
        executor.run_host(agent, "copy", twin).await.unwrap();
        let twin = std::fs::read_to_string(runtime.root.path().join("twin"));
        assert_eq!(twin.unwrap(), "original");

        let replace = json!({
            "path": "out/file", "old": "original", "new": "edited", "target": "build"
        });
        executor.run_host(agent, "replace", replace).await.unwrap();
        assert_eq!(std::fs::read_to_string(&remote).unwrap(), "edited");
        let remove = json!({"path": "file", "target": "root"});
        let caller = executor.with_location(build);
        caller.run_host(agent, "remove", remove).await.unwrap();
        assert!(!local.exists());
        router.shutdown().await;
    }

    /// What a job's target holds of its output is read on that target with the
    /// session's readers let go, a page of it and a script's whole view alike: while
    /// the target leaves the read unanswered, other saved output is read, and
    /// cancelling the call ends its read there too. A caller that cannot reach the
    /// target is told the output is unavailable, and so is every caller once the target
    /// is redefined: the file is on the machine its run reached.
    #[tokio::test]
    async fn a_read_on_a_jobs_target_holds_no_session_reader_and_stops_when_cancelled() {
        use crate::tests::bounded;
        let runtime = crate::tests::TestRuntime::new().await.spilling_past(4096);
        let scratch = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(scratch.path()).unwrap();
        let text: String = (1..=12_000).map(|line| format!("line {line}\n")).collect();
        std::fs::write(workspace.join("big.log"), &text).unwrap();
        let tools = || {
            let mut builder = ToolRegistryBuilder::default();
            crate::tool::target_tools::register(&mut builder).unwrap();
            crate::tool::builtins::jobs::register(&mut builder, runtime.jobs.clone()).unwrap();
            builder
        };
        let definition =
            crate::target::tests::definition("build", crate::tests::text(&workspace), None);
        let policy = Arc::new(crate::tool::policy::AllowAll);
        let defined = [definition.clone()];
        let router = TargetRouter::test(&runtime, defined, policy.clone()).await;
        let spills = tempfile::tempdir().unwrap();
        let factory = Arc::new(crate::remote::tests::ServingFactory::spilling_in(
            spills.path(),
        ));
        let router = router.with_connection_factory(factory.clone());
        let executor = remote_executor(&runtime, tools(), &router);
        let agent = &runtime.agent;
        let read = serde_json::json!({"path": "big.log", "target": "build"});
        let read = executor.run_model(agent, "read", read).await.unwrap();
        std::fs::remove_file(workspace.join("big.log")).unwrap();
        let head = runtime
            .jobs
            .output(read.job)
            .await
            .test_bytes("/result/content")
            .unwrap();
        assert_eq!(head, &text.as_bytes()[..4096]);
        let page = serde_json::json!({
            "job": read.job, "field": "/result/content", "start": 11_000, "limit": 2,
        });
        let paged = executor.run_model(agent, "jobs", page.clone()).await;
        let paged = paged.unwrap();
        let lines = &paged.output.value["presentation"]["preview"]["lines"];
        assert_eq!(*lines, serde_json::json!(["line 11000", "line 11001"]));

        factory.served();
        let mut selected = page.clone();
        selected["pattern"] = "line 12000".into();
        let matched = executor
            .run_model(agent, "jobs", selected.clone())
            .await
            .unwrap();
        let lines = &matched.output.value["presentation"]["preview"]["lines"];
        assert_eq!(
            *lines,
            serde_json::json!([{"line":12000,"text":"line 12000"}])
        );

        // Neither selector reaches this named target, even when a JSONPath
        // over the enclosing result needs the entire text snapshot.
        assert_eq!(factory.served(), ["Read"]);
        let query = serde_json::json!({"job":read.job,"query":"$.content"});
        let queried = executor.run_model(agent, "jobs", query).await.unwrap();
        let preview = &queried.output.value["presentation"]["preview"];
        assert_eq!(preview["matches"][0]["at"], "/result/content");
        assert_eq!(factory.served(), ["Read"]);
        factory.hold_reads();
        let spec = JobSpec {
            background: true,
            role: skyhook_display::job::JobRole::Script,
            ..crate::tests::job_spec("script")
        };
        let script = runtime.jobs.create(agent, spec).await.unwrap().id();
        let whole = serde_json::json!({"job": read.job});
        let mut reading = script;
        for (kind, arguments, parent) in [
            (InvocationKind::Model, selected, None),
            (InvocationKind::Script, whole, Some(script)),
        ] {
            let call = {
                let (executor, agent) = (executor.clone(), agent.clone());
                let call = async move {
                    executor
                        .execute_as(kind, agent, "jobs", arguments, parent)
                        .await
                };
                tokio::spawn(call)
            };
            factory.read_held().await;
            let shown = crate::job::output::OutputArgs::new(read.job);
            let capabilities = Default::default();
            let shown = bounded(runtime.jobs.present_output(shown, &capabilities)).await;
            let shown = shown.unwrap()["result"]["content"].to_string();
            assert!(shown.starts_with("\"line 1\\nline 2\\n"), "{shown}");
            reading = JobId::new(reading.get() + 1).unwrap();
            runtime.jobs.cancel(reading).await.unwrap();
            let cancelled = bounded(call).await.unwrap().unwrap();
            assert_eq!(cancelled.output.value["state"], "cancelled");
            factory.call_cancelled().await;
        }

        let unrouted = remote_executor(
            &runtime,
            tools(),
            &TargetRouter::over(&runtime.jobs, runtime.root.path(), policy),
        );
        let unreachable = unrouted
            .run_model(agent, "jobs", page.clone())
            .await
            .unwrap();
        let unreachable = unreachable.output.value["error"].as_str().unwrap();
        let plain = "saved output for /result/content is no longer available";
        assert!(unreachable.ends_with(plain), "{unreachable}");
        let subject = runtime.subject(script, crate::job::CancellationToken::new());
        router.add(definition, &subject).await.unwrap();
        let redefined = bounded(executor.run_model(agent, "jobs", page))
            .await
            .unwrap();
        let redefined = redefined.output.value["error"].as_str().unwrap();
        assert!(redefined.ends_with(plain), "{redefined}");
        router.shutdown().await;
    }

    /// A remote job's workspace is journaled as written and resolved where the job
    /// runs; one missing there refuses the connection.
    #[tokio::test]
    async fn remote_job_workspaces_resolve_where_they_run() {
        let runtime = crate::tests::TestRuntime::new().await;
        let scratch = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(scratch.path()).unwrap();
        let policy = crate::tests::RecordingPolicy::allowing();
        let definition =
            crate::target::tests::definition("build", crate::tests::text(&workspace), None);
        let router = TargetRouter::test(&runtime, [definition], policy.clone()).await;
        let router = router
            .with_connection_factory(Arc::new(crate::remote::tests::ServingFactory::default()));
        let mut builder = ToolRegistryBuilder::default();
        let placed = |arguments: &Arguments| crate::tool::catalog::JobLocation {
            target: Some("build".parse().unwrap()),
            workspace: arguments
                .get("workspace")
                .and_then(Value::as_str)
                .map(Into::into),
        };
        let place = crate::tests::producing(|context, _| async move {
            let runs_in = &context.job_location().workspace;
            Ok(ToolOutput::new(serde_json::json!(runs_in)))
        });
        let options = ToolOptions::default().result::<Value>();
        let admit = move |arguments: Arguments| {
            let job = Some(placed(&arguments));
            Ok(Admitted {
                job,
                ..place(arguments)?
            })
        };
        builder.register("place", "test", options, admit).unwrap();
        let executor = remote_executor(&runtime, builder, &router);
        let arguments = serde_json::json!({"workspace": "sub"});
        let refused = (executor.run_host(&runtime.agent, "place", arguments.clone())).await;
        let refused = refused.unwrap_err().diagnostic().cause;
        let fault = skyhook_tools::diagnostic::ConnectionFault::Refused;
        assert!(
            matches!(refused, Cause::Connection { fault: kept, .. } if kept == fault),
            "{refused:?}"
        );
        std::fs::create_dir(workspace.join("sub")).unwrap();
        let placed = (executor.run_host(&runtime.agent, "place", arguments))
            .await
            .unwrap();
        assert_eq!(
            placed.output.value,
            serde_json::json!(workspace.join("sub"))
        );
        let journaled = runtime.jobs.snapshot(placed.job).await.unwrap();
        assert_eq!(journaled.spec.location.workspace, "sub".into());
        router.shutdown().await;
    }

    /// Losing a script while fetching the root's agent, or when the worker
    /// held an outside write for approval, can still abandon the call.
    #[tokio::test]
    async fn a_script_can_abandon_remote_work_that_has_not_started() {
        use crate::interaction::{UiInteraction, policy::HostApprovalPolicy};
        use skyhook_display::interaction::ApprovalMode;
        use std::sync::atomic::Ordering::SeqCst;
        let runtime = crate::tests::TestRuntime::new().await;
        let (directory, root) = served_root();
        let connector = crate::remote::tests::ServingConnector::serving(directory.path());
        let (ui, mut prompts) = UiInteraction::new();
        let (switch, mode) = tokio::sync::watch::channel(ApprovalMode::Allow);
        let policy = Arc::new(HostApprovalPolicy { ui, mode });
        let (mut executor, router) = connected(&runtime, connector.clone(), root, policy);
        executor.capabilities.insert(Capability::Targets);
        let warm = serde_json::json!({"path":"inside.txt"});
        executor
            .run_host(&runtime.agent, "read", warm)
            .await
            .unwrap();
        connector.served();
        let start = async |tool: &str, args| {
            let kind = InvocationKind::Script;
            let call = executor
                .create(kind, runtime.agent.clone(), tool, args, None)
                .await
                .unwrap();
            let job = call.job();
            let executor = executor.clone();
            (
                job,
                tokio::spawn(async move { executor.run_reported(call, None).await }),
            )
        };
        let abandon = async |(job, call): (JobId, tokio::task::JoinHandle<Reported>)| {
            call.abort();
            let ended = bounded(runtime.jobs.wait(job, true)).await.unwrap();
            assert_eq!(ended.state, JobState::Cancelled);
        };
        let gate = &connector.answers;
        gate.holding.store(true, SeqCst);
        let command = start("exec", serde_json::json!({"command":"true"})).await;
        bounded(gate.entered.notified()).await;
        abandon(command).await;
        gate.holding.store(false, SeqCst);
        gate.permits.add_permits(1);

        switch.send(ApprovalMode::Ask).unwrap();
        let outside = runtime.root.path().join("outside");
        let args = serde_json::json!({"path":outside, "content":"not written"});
        let write = start("write", args).await;
        let _prompt = bounded(prompts.recv()).await.unwrap();
        abandon(write).await;
        assert_eq!(connector.served(), ["Agent", "ContainedWrite"]);
        assert!(!outside.exists());
        router.shutdown().await;
    }

    /// An approved command can already be executing before the host hears
    /// Performing. Failing its script then must not cancel or repeat it.
    #[tokio::test]
    async fn a_remote_command_survives_its_script_failing_before_its_flight_lands() {
        use std::sync::atomic::Ordering::SeqCst;
        let runtime = crate::tests::TestRuntime::new().await;
        let scratch = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(scratch.path()).unwrap();
        let policy = crate::tests::RecordingPolicy::allowing();
        let build = crate::target::tests::definition("build", crate::tests::text(&workspace), None);
        let router = TargetRouter::test(&runtime, [build], policy).await;
        let factory = Arc::new(crate::remote::tests::ServingFactory::default());
        let router = router.with_connection_factory(factory.clone());
        let mut builder = ToolRegistryBuilder::default();
        crate::tool::target_tools::exec(&mut builder).unwrap();
        let jobs = &runtime.jobs;
        let facts = router.root().known_facts().unwrap();
        let (mut executor, _slot) =
            crate::tests::script_executor(jobs.clone(), builder, router.clone(), facts);
        executor.capabilities.insert(Capability::Targets);

        // Connect and resolve the workspace before holding the worker's replies.
        let warm = serde_json::json!({"command":"true", "target":"build"});
        executor
            .run_host(&runtime.agent, "exec", warm)
            .await
            .unwrap();
        factory.served();
        factory.answers.holding.store(true, SeqCst);
        let source = r#"
            const command = "echo started >> calls; while [ ! -e release ]; do sleep 0.01; done; echo done";
            await Promise.race([tool.exec({target:"build", command, bg:true}), receive()]);
            throw new Error("stop script");
        "#;
        let script = crate::tests::script(&executor, &runtime.agent, source.into(), true)
            .await
            .job;
        bounded(factory.answers.entered.notified()).await;
        let calls = workspace.join("calls");
        bounded(async {
            while !calls.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let job = jobs.list(&runtime.agent).await.unwrap().last().unwrap().id;
        jobs.send(script, Value::Null).await.unwrap();
        let ended = bounded(jobs.wait(script, true)).await.unwrap();
        assert_eq!(ended.state, JobState::Failed);
        factory.answers.holding.store(false, SeqCst);
        factory.answers.permits.add_permits(1);
        std::fs::write(workspace.join("release"), "").unwrap();
        let ended = bounded(jobs.wait(job, true)).await.unwrap();
        assert_eq!(ended.state, JobState::Completed);
        let saved = jobs.output(job).await;
        assert_eq!(saved.test_bytes("/result/stdout").unwrap(), b"done\n");
        assert_eq!(factory.served(), ["ContainedExec"]);
        assert_eq!(std::fs::read_to_string(calls).unwrap(), "started\n");
        router.shutdown().await;
    }

    /// Remote output is live, and cancelling the call keeps what was cut. Its
    /// capability is scoped to the workspace as the target reports it, not as
    /// the target's definition spells it.
    #[tokio::test]
    async fn remote_output_is_live_and_cancellation_preserves_cut_streams() {
        use skyhook_display::tool::policy::ResourceId;
        let runtime = crate::tests::TestRuntime::new().await;
        let scratch = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(scratch.path()).unwrap();
        let spelled = workspace.join(".");
        let policy = crate::tests::RecordingPolicy::allowing();
        let (executor, router) = served(&runtime, &spelled, policy.clone()).await;
        let command = ["/bin/sh", "-c", "printf before; exec sleep 3600"];
        let arguments = serde_json::json!({"command": command, "target": "build"});
        let (calling, agent) = (executor.clone(), runtime.agent.clone());
        let call = tokio::spawn(async move { calling.run_host(&agent, "exec", arguments).await });
        // Files and saved output have no change notification, so this waits by polling.
        let poll = std::time::Duration::from_millis(10);
        let job = bounded(async {
            loop {
                if let Some(job) = runtime.jobs.list(&runtime.agent).await.unwrap().first() {
                    break job.id;
                }
                tokio::time::sleep(poll).await;
            }
        })
        .await;
        let saved = runtime.jobs.output(job).await;
        bounded(async {
            while saved.test_bytes("/result/stdout").as_deref() != Some(b"before") {
                tokio::time::sleep(poll).await;
            }
        })
        .await;
        assert!(
            !runtime
                .jobs
                .snapshot(job)
                .await
                .unwrap()
                .state
                .is_terminal()
        );
        runtime.jobs.cancel(job).await.unwrap();
        drop(bounded(call).await.unwrap());
        bounded(runtime.jobs.wait_settled(job)).await.unwrap();
        assert_eq!(
            runtime.jobs.snapshot(job).await.unwrap().state,
            JobState::Cancelled
        );
        assert_eq!(saved.test_captures_complete(), Some(false));
        assert_eq!(saved.test_bytes("/result/stdout").unwrap(), b"before");
        let reported = crate::tests::text(&workspace);
        let scope = ResourceId::workspace(&"build".parse().unwrap(), &reported);
        let requests = policy.requests.lock().unwrap().clone();
        let exec = |p: &PermissionUse| p.capability == Capability::Exec;
        let scoped = (requests.iter())
            .flat_map(|request| &request.permissions)
            .filter(|p| exec(p));
        assert!(scoped.map(|p| &p.resource).eq([&scope]), "{requests:?}");
        router.shutdown().await;
    }

    #[test]
    fn cancellation_retains_output_and_failure_context() {
        use skyhook_base::failure::{Operation, Subject};
        use skyhook_tools::diagnostic::{Cause, RequestEffects};

        for error in [
            ToolError::cancelled(),
            ToolError::failed("transport closed"),
        ] {
            let error = error
                .operation(Operation::Receive, Subject::Process)
                .request(RequestEffects::MayHaveExecuted)
                .with_result(ToolOutput::new(serde_json::json!({"partial":true})));
            let context = error.diagnostic().context;
            let (diagnostic, output) = cancellation_result::<ToolOutput>(Err(error), true)
                .unwrap_err()
                .into_parts();
            assert_eq!(diagnostic.cause, Cause::Cancelled);
            assert_eq!(diagnostic.context, context);
            assert_eq!(output.unwrap().value, serde_json::json!({"partial":true}));
        }
        let (diagnostic, output) = cancellation_result(
            Ok(ToolOutput::new(serde_json::json!({"partial":true}))),
            true,
        )
        .unwrap_err()
        .into_parts();
        assert_eq!(diagnostic.cause, Cause::Cancelled);
        // Only a sender claims that its request may have executed.
        assert_eq!(diagnostic.context.request, RequestEffects::Unknown);
        assert_eq!(output.unwrap().value, serde_json::json!({"partial":true}));
    }

    /// A unit tool has no result, even when cancelled after completing or when
    /// its failure carries output.
    #[tokio::test]
    async fn unit_calls_never_have_a_result() {
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct Unit {
            fail: bool,
        }
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct Empty {}
        let runtime = crate::tests::TestRuntime::new().await;
        let (entered, mut started) = tokio::sync::mpsc::unbounded_channel();
        let mut builder = ToolRegistryBuilder::default();
        builder
            .register::<Unit>(
                "unit",
                "gated",
                ToolOptions::default(),
                crate::tests::completing(move |call, input: Unit| {
                    let entered = entered.clone();
                    async move {
                        if input.fail {
                            let partial = ToolOutput::new(serde_json::json!({"partial":true}));
                            return Err(ToolError::failed("failed").with_result(partial));
                        }
                        entered.send(call.job()).unwrap();
                        call.cancellation_token().cancelled().await;
                        Ok(())
                    }
                }),
            )
            .unwrap();
        builder
            .register::<Empty>(
                "noop",
                "Do nothing.",
                ToolOptions::default(),
                crate::tests::completing(|_, _| async { Ok(()) }),
            )
            .unwrap();
        let executor = runtime.executor(builder);
        for fail in [false, true] {
            let (executor, agent) = (executor.clone(), runtime.agent.clone());
            let arguments = serde_json::json!({"fail": fail});
            let running =
                tokio::spawn(async move { executor.run_host(&agent, "unit", arguments).await });
            if !fail {
                let job = bounded(started.recv()).await.unwrap();
                runtime.jobs.cancel(job).await.unwrap();
            }
            let (_, output) = bounded(running).await.unwrap().unwrap_err().into_parts();
            assert!(output.is_none());
        }
        let jobs = runtime.jobs.list(&runtime.agent).await.unwrap();
        assert_eq!(jobs.len(), 2);
        for job in jobs {
            assert_eq!(
                runtime.jobs.test_snapshot(job.id).await.unwrap().output,
                None
            );
        }
        // A script's unit call completes with nothing in place of a result.
        let response = executor
            .execute_as(
                InvocationKind::Script,
                runtime.agent.clone(),
                "noop",
                serde_json::json!({}),
                None,
            )
            .await
            .unwrap();
        assert_eq!(response.output.value, serde_json::json!({}));
    }

    /// A start whose job its cancellation's watchdog ended before the start reached
    /// the job's next transition reads as every cancelled call does: its job as it ended.
    #[tokio::test]
    async fn a_start_whose_job_ended_under_it_reads_as_its_job() {
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct Empty {}
        let runtime = crate::tests::TestRuntime::new().await;
        let mut builder = ToolRegistryBuilder::default();
        let noop = crate::tests::completing(|_, _: Empty| async { Ok(()) });
        (builder.register::<Empty>("noop", "Do nothing.", ToolOptions::default(), noop)).unwrap();
        let executor = runtime.executor(builder);
        let (model, agent) = (InvocationKind::Model, runtime.agent.clone());
        let noop = executor.execute_as(model, agent, "noop", serde_json::json!({}), None);
        let mut call = std::pin::pin!(noop);
        let job = stepped_until(&runtime, call.as_mut(), JobState::Pending).await;
        runtime.jobs.cancel(job).await.unwrap();
        // Held up by the unpolled start, the cancellation is settled by its watchdog.
        crate::tests::elapse(crate::job::tests::CANCELLATION_GRACE).await;
        bounded(runtime.jobs.wait_settled(job)).await.unwrap();
        let read = match bounded(call).await {
            Ok(result) => result.output.value,
            Err(error) => failure_response(error, executor.diagnostic_viewer()).value,
        };
        assert_eq!(read["state"], "cancelled", "{read}");
        assert_eq!(read["id"], job.get());
    }

    /// A host call that places its job on a remote opens that route only once it is
    /// approved with the call: denied, the call fails before anything connects;
    /// approved, it runs with the facts the connection's handshake reported.
    #[tokio::test]
    async fn a_host_call_connects_where_it_places_its_job_once_approved() {
        use crate::remote::tests::ShimFactory;
        use crate::tool::catalog::JobLocation;
        use crate::tool::policy::PolicyDecision;
        use std::sync::atomic::Ordering;

        for approved in [false, true] {
            let runtime = crate::tests::TestRuntime::new().await;
            let policy = crate::tests::RecordingPolicy::deciding(move |request| {
                let route = |p: &PermissionUse| p.capability == Capability::Targets;
                match approved || !request.permissions.iter().any(route) {
                    true => PolicyDecision::allow(),
                    false => PolicyDecision::refused(None),
                }
            });
            let factory = ShimFactory::answering();
            let router = TargetRouter::test(&runtime, build(), policy.clone()).await;
            let router = router.with_connection_factory(factory.clone());
            let mut builder = ToolRegistryBuilder::default();
            let placed = |arguments: &Arguments| JobLocation {
                target: arguments
                    .get("target")
                    .and_then(|t| t.as_str()?.parse().ok()),
                workspace: None,
            };
            let place = crate::tests::producing(|context, _| async move {
                let zone = context.job_target()?.facts().zone.name;
                Ok(ToolOutput::new(serde_json::json!(zone)))
            });
            let options = ToolOptions::default().result::<serde_json::Value>();
            let admit = move |arguments: Arguments| {
                let job = Some(placed(&arguments));
                Ok(Admitted {
                    job,
                    ..place(arguments)?
                })
            };
            builder.register("place", "test", options, admit).unwrap();
            let executor = remote_executor(&runtime, builder, &router);
            let arguments = serde_json::json!({"target": "build"});
            let placed = executor.run_host(&runtime.agent, "place", arguments).await;
            match approved {
                false => {
                    let diagnostic = placed.unwrap_err().diagnostic();
                    assert!(
                        matches!(diagnostic.cause, Cause::Denied(_)),
                        "{diagnostic:?}"
                    );
                    assert_eq!(factory.starts.load(Ordering::SeqCst), 0);
                }
                true => {
                    assert_eq!(placed.unwrap().output.value, "Europe/Berlin");
                    assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
                }
            }
            router.shutdown().await;
        }
    }

    /// Routed calls approved for their routes stay pending while their shared
    /// connection starts up; cancelled then, none of them started.
    #[tokio::test]
    async fn approved_remote_jobs_are_pending_until_their_shared_connection_starts() {
        use crate::remote::tests::ShimFactory;
        use std::sync::atomic::Ordering;

        let runtime = crate::tests::TestRuntime::new().await;
        let factory = ShimFactory::new();
        let policy = Arc::new(crate::tool::policy::AllowAll);
        let router = TargetRouter::test(&runtime, build(), policy).await;
        let router = router.with_connection_factory(factory.clone());
        let executor = remote_executor(&runtime, remote_tool(vec![Capability::Exec]), &router);
        let mut updates = runtime.store.observe().updates;
        let tasks: Vec<_> = (0..5)
            .map(|_| spawn_remote(&executor, &runtime.agent))
            .collect();
        // The factory never completes a handshake, so every job is still connecting.
        let mut pending = std::collections::HashSet::new();
        while pending.len() < 5 {
            let update = bounded(updates.recv()).await.unwrap();
            if let skyhook_display::session::RuntimeEvent::Record(record) = update.event
                && let SessionEvent::JobStateChanged {
                    job,
                    state: JobTransition::Pending,
                } = record.event
            {
                pending.insert(job);
            }
        }
        factory.wait_for_handshake().await;
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
        let jobs = runtime.jobs.list(&runtime.agent).await.unwrap();
        assert!(jobs.iter().all(|job| job.state == JobState::Pending));
        assert_eq!(
            runtime
                .jobs
                .cancel_all(&runtime.agent, crate::job::CancelScope::Outcome)
                .await,
            5
        );
        for task in tasks {
            let diagnostic = task.await.unwrap().unwrap_err().diagnostic();
            assert_eq!(diagnostic.cause, Cause::Cancelled);
            assert_eq!(diagnostic.context.effects, Effects::NotStarted);
        }
        router.shutdown().await;
    }

    /// A call cancelled while its target resolves its paths, in the flight that would
    /// start its operation with them and that it sends running, ends at once, cancelled,
    /// however long the target takes to answer: one that may only read changed nothing,
    /// any other may have acted.
    #[tokio::test]
    async fn a_call_cancelled_while_its_target_resolves_ends_at_once() {
        use crate::remote::tests::ShimFactory;
        use skyhook_tools::diagnostic::RequestEffects;

        let runtime = crate::tests::TestRuntime::new().await;
        let factory = ShimFactory::answering();
        let policy = Arc::new(crate::tool::policy::AllowAll);
        let router = TargetRouter::test(&runtime, build(), policy).await;
        let router = router.with_connection_factory(factory.clone());
        let mut builder = ToolRegistryBuilder::default();
        crate::tool::target_tools::register(&mut builder).unwrap();
        let on_build = ExecutionLocation::named("build".parse().unwrap(), "/build".into());
        let executor = remote_executor(&runtime, builder, &router).with_location(on_build);
        let read = serde_json::json!({"path": "file"});
        let write = serde_json::json!({"path": "file", "content": "written"});
        for (tool, arguments, effects) in [
            ("read", read, Effects::NotStarted),
            ("write", write, Effects::Unknown),
        ] {
            let (calling, agent) = (executor.clone(), runtime.agent.clone());
            let call = tokio::spawn(async move { calling.run_host(&agent, tool, arguments).await });
            // The shim answers no call, so the flight never lands.
            factory.wait_for_call().await;
            let jobs = runtime.jobs.list(&runtime.agent).await.unwrap();
            let job = jobs.iter().find(|job| !job.state.is_terminal()).unwrap();
            // The flight that may perform its operation is sent once its job runs.
            assert_eq!(job.state, JobState::Running, "{tool}");
            runtime.jobs.cancel(job.id).await.unwrap();
            let diagnostic = bounded(call).await.unwrap().unwrap_err().diagnostic();
            assert_eq!(diagnostic.cause, Cause::Cancelled, "{tool}");
            assert_eq!(diagnostic.context.effects, effects, "{tool}");
            let acted = diagnostic.context.request == RequestEffects::MayHaveExecuted;
            assert_eq!(acted, tool == "write", "{tool}");
        }
        // One cancelled once its job runs, before its flight is sent, did not start.
        let write = serde_json::json!({"path": "file", "content": "written"});
        let mut call = std::pin::pin!(executor.run_host(&runtime.agent, "write", write));
        let job = stepped_until(&runtime, call.as_mut(), JobState::Running).await;
        runtime.jobs.cancel(job).await.unwrap();
        let diagnostic = bounded(call).await.unwrap_err().diagnostic();
        assert_eq!(diagnostic.cause, Cause::Cancelled);
        assert_eq!(diagnostic.context.effects, Effects::NotStarted);
        router.shutdown().await;
    }

    /// A model's call cancelled while its root connects reads as every cancelled call
    /// does: its job's view, cancelled and not started, which its result claims.
    #[tokio::test]
    async fn a_call_cancelled_while_it_connects_reads_as_its_cancelled_job() {
        let runtime = crate::tests::TestRuntime::new().await;
        let root = crate::remote::tests::ShimFactory::new();
        let policy = Arc::new(crate::tool::policy::AllowAll);
        let router = TargetRouter::connected(&runtime.jobs, root.clone(), policy);
        let mut builder = ToolRegistryBuilder::default();
        crate::tool::target_tools::exec(&mut builder).unwrap();
        let facts = skyhook_worker::local::Local::new(std::env::temp_dir()).facts();
        let (registry, jobs) = (builder.build(), runtime.jobs.clone());
        let executor = ToolExecutor::new(registry, jobs, router.clone(), facts);
        let (calling, agent) = (executor.clone(), runtime.agent.clone());
        let command = serde_json::json!({"command": "true"});
        let call = tokio::spawn(async move {
            let model = InvocationKind::Model;
            calling
                .execute_as(model, agent, "exec", command, None)
                .await
        });
        root.wait_for_handshake().await;
        let job = runtime.jobs.list(&runtime.agent).await.unwrap()[0].id;
        runtime.jobs.cancel(job).await.unwrap();
        // What the model reads, as its turn renders the call's outcome.
        let read = match bounded(call).await.unwrap() {
            Ok(result) => result.output.value,
            Err(error) => failure_response(error, executor.diagnostic_viewer()).value,
        };
        assert_eq!(read["state"], "cancelled", "{read}");
        assert_eq!(read["id"], job.get());
        let ended = runtime.jobs.snapshot(job).await.unwrap().diagnostic;
        assert_eq!(ended.unwrap().context.effects, Effects::NotStarted);
        let claimed = SessionEvent::JobClaimed { job };
        let records = runtime.store.records();
        assert!(records.iter().any(|record| record.event == claimed));
        router.shutdown().await;
    }

    /// A remote call approved unasked for its paths resolving inside the workspace
    /// runs in the flight that resolves them, approved before it flew. One whose path
    /// resolves outside, as spelled or through a link, is held there, asks for that
    /// path as before, and performs where it was held once approved; one whose policy
    /// would ask resolves first.
    #[tokio::test]
    async fn remote_calls_inside_their_workspace_run_in_one_flight() {
        use skyhook_display::tool::policy::ResourceId;
        let runtime = crate::tests::TestRuntime::new().await;
        let scratch = tempfile::tempdir().unwrap();
        let scratch = std::fs::canonicalize(scratch.path()).unwrap();
        let workspace = scratch.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join("inside.txt"), "inside").unwrap();
        std::fs::write(scratch.join("outside.txt"), "outside").unwrap();
        std::os::unix::fs::symlink(&scratch, workspace.join("link")).unwrap();
        let asks = |p: &PermissionUse| p.capability == Capability::Write;
        let policy = crate::tests::RecordingPolicy::asking(asks);
        let (executor, router, factory) = serving(&runtime, &workspace, policy.clone()).await;
        let on_build =
            ExecutionLocation::named("build".parse().unwrap(), crate::tests::text(&workspace));
        let remote = executor.clone().with_location(on_build);
        let read = |path: &str| serde_json::json!({"path": path, "target": "build"});
        let outside = crate::tests::text(scratch.join("outside.txt"));
        let (inside, outside, linked) = (
            read("inside.txt"),
            read(outside.as_str()),
            read("link/outside.txt"),
        );
        let write = serde_json::json!({"path": "written.txt", "content": "written"});
        let flown = &["ContainedRead"][..];
        // The route's request, then the call's, or the one it made before it flew and
        // then its own.
        for (executor, tool, arguments, served, text, requested) in [
            (&executor, "read", inside, flown, "inside", 2),
            (&executor, "read", outside, flown, "outside", 3),
            (&executor, "read", linked, flown, "outside", 3),
            (&remote, "write", write, &["Resolve", "Write"], "", 3),
        ] {
            let called = executor.run_host(&runtime.agent, tool, arguments).await;
            assert_eq!(factory.served(), served);
            let output = runtime.jobs.output(called.unwrap().job).await;
            let content = output.test_bytes("/result/content").unwrap_or_default();
            assert_eq!(content, text.as_bytes());
            let requests = std::mem::take(&mut *policy.requests.lock().unwrap());
            assert_eq!(requests.len(), requested);
            let asked = requests.last().unwrap();
            let path = |p: &PermissionUse| matches!(p.resource, ResourceId::Path { .. });
            assert_eq!(asked.permissions.iter().any(path), text == "outside");
        }
        let written = std::fs::read_to_string(workspace.join("written.txt")).unwrap();
        assert_eq!(written, "written");
        router.shutdown().await;
    }

    /// Under the host's own policy a write inside a remote target's workspace is
    /// asked about no more than one inside the root's: once its route is approved, it
    /// runs in the flight that resolves its path.
    #[tokio::test]
    async fn a_write_inside_an_approved_remote_workspace_flies_unasked() {
        use crate::interaction::{UiInteraction, policy::HostApprovalPolicy};
        use skyhook_display::interaction::{ApprovalMode, ApprovalReply, Asked, PromptAnswer};
        let runtime = crate::tests::TestRuntime::new().await;
        let scratch = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(scratch.path()).unwrap();
        let (ui, mut prompts) = UiInteraction::new();
        let mode = tokio::sync::watch::channel(ApprovalMode::Ask).1;
        let policy = Arc::new(HostApprovalPolicy { ui, mode });
        let (executor, router, factory) = serving(&runtime, &workspace, policy).await;
        let on_build =
            ExecutionLocation::named("build".parse().unwrap(), crate::tests::text(&workspace));
        let (calling, agent) = (executor.with_location(on_build), runtime.agent.clone());
        let write = serde_json::json!({"path": "written.txt", "content": "written"});
        let mut call = tokio::spawn(async move { calling.run_host(&agent, "write", write).await });
        let prompt = bounded(prompts.recv()).await.unwrap();
        let Asked::Approval(request) = &*prompt.asked else {
            panic!("expected the route's approval");
        };
        let route = |p: &PermissionUse| p.capability == Capability::Targets;
        assert!(request.permissions.iter().all(route));
        let allow = PromptAnswer::Approval(ApprovalReply::Allow);
        prompt.answer(allow).unwrap();
        let written = bounded(async {
            tokio::select! {
                written = &mut call => written.unwrap(),
                _ = prompts.recv() => panic!("the write was asked about"),
            }
        });
        written.await.unwrap();
        assert_eq!(factory.served(), ["ContainedWrite"]);
        let written = std::fs::read_to_string(workspace.join("written.txt")).unwrap();
        assert_eq!(written, "written");
        router.shutdown().await;
    }

    /// A write approved in advance records the file it changed by its path as its
    /// target resolved it in the flight that performed it. One cancelled while that
    /// flight is out records the file it may have changed, by its path as the call
    /// spelled it, and tells the model nothing more than any cancellation that may have
    /// performed.
    #[tokio::test]
    async fn a_write_cancelled_in_its_flight_records_what_it_may_have_changed() {
        use skyhook_display::session::{ChangeAuthor, ChangeKind};
        use skyhook_tools::diagnostic::RequestEffects;
        let runtime = crate::tests::TestRuntime::new().await;
        let scratch = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(scratch.path()).unwrap();
        let policy = crate::tests::RecordingPolicy::allowing();
        let (executor, router, factory) = serving(&runtime, &workspace, policy).await;
        let on_build =
            ExecutionLocation::named("build".parse().unwrap(), crate::tests::text(&workspace));
        let (calling, agent) = (executor.with_location(on_build), runtime.agent.clone());
        let done = serde_json::json!({"path": "done.txt", "content": "done"});
        calling.run_host(&agent, "write", done).await.unwrap();
        factory.hold_writes();
        let write = serde_json::json!({"path": "written.txt", "content": "written"});
        let call = tokio::spawn(async move { calling.run_host(&agent, "write", write).await });
        factory.write_held().await;
        let job = runtime.jobs.list(&runtime.agent).await.unwrap()[1].id;
        runtime.jobs.cancel(job).await.unwrap();
        drop(bounded(call).await.unwrap());
        bounded(runtime.jobs.wait_settled(job)).await.unwrap();
        let ended = runtime.jobs.snapshot(job).await.unwrap();
        assert_eq!(ended.state, JobState::Cancelled);
        let context = ended.diagnostic.unwrap().context;
        let effects = (context.effects, context.request);
        assert_eq!(effects, (Effects::Unknown, RequestEffects::MayHaveExecuted));
        let changed =
            Vec::from_iter(runtime.store.records().iter().filter_map(
                |record| match &record.event {
                    SessionEvent::FilesChanged { by, changes, .. } => Some((*by, changes.clone())),
                    _ => None,
                },
            ));
        let paths = Vec::from_iter(changed.iter().map(|(by, changes)| {
            let paths = changes
                .iter()
                .map(|change| (change.path.to_string(), change.kind));
            (*by, Vec::from_iter(paths))
        }));
        let written = |job, path: &str| {
            (
                ChangeAuthor::Job(job),
                vec![(path.to_owned(), ChangeKind::Written)],
            )
        };
        let resolved = crate::tests::text(workspace.join("done.txt")).to_string();
        let first = runtime.jobs.list(&runtime.agent).await.unwrap()[0].id;
        assert_eq!(
            paths,
            [written(first, &resolved), written(job, "written.txt")]
        );
        router.shutdown().await;
    }

    /// A target whose definition spells its workspace through a link runs its calls
    /// in the workspace it resolved: a path inside is inside, so the call flies and a
    /// source there needs no permission of its own. A copy from it resolves its source
    /// and runs one offer there, and a copy within it is one call that resolves both
    /// its paths.
    #[tokio::test]
    async fn a_workspace_spelled_through_a_link_holds_its_paths() {
        use skyhook_display::tool::policy::ResourceId;
        let runtime = crate::tests::TestRuntime::new().await;
        let scratch = tempfile::tempdir().unwrap();
        let scratch = std::fs::canonicalize(scratch.path()).unwrap();
        std::fs::create_dir_all(scratch.join("real/workspace")).unwrap();
        std::fs::write(scratch.join("real/workspace/inside.txt"), "inside").unwrap();
        std::os::unix::fs::symlink(scratch.join("real"), scratch.join("alias")).unwrap();
        let policy = crate::tests::RecordingPolicy::allowing();
        let spelled = scratch.join("alias/workspace");
        let (executor, router, factory) = serving(&runtime, &spelled, policy.clone()).await;
        let agent = &runtime.agent;
        let source = serde_json::json!({"path": "inside.txt", "target": "build"});
        let read = executor.run_host(agent, "read", source.clone()).await;
        assert_eq!(factory.served(), ["ContainedRead"]);
        let output = runtime.jobs.output(read.unwrap().job).await;
        assert_eq!(output.test_bytes("/result/content").unwrap(), b"inside");
        let copy = serde_json::json!({"from": source, "to": {"path": "copy.txt"}});
        executor.run_host(agent, "copy", copy).await.unwrap();
        assert_eq!(factory.served(), ["Resolve", "Offer"]);
        let copied = std::fs::read(runtime.root.path().join("copy.txt")).unwrap();
        assert_eq!(copied, b"inside");
        let within = serde_json::json!({
            "from": {"path": ".", "target": "build"}, "to": {"path": "twin/", "target": "build"},
        });
        let within = executor.run_host(agent, "copy", within).await.unwrap();
        assert_eq!(factory.served(), ["ContainedCopy"]);
        assert_eq!(within.output.value["copied"], 1);
        assert!(scratch.join("real/workspace/twin/inside.txt").exists());
        let requests = std::mem::take(&mut *policy.requests.lock().unwrap());
        let path = |p: &PermissionUse| matches!(p.resource, ResourceId::Path { .. });
        let mut requested = requests.iter().flat_map(|request| &request.permissions);
        assert!(!requested.any(path), "{requests:?}");
        router.shutdown().await;
    }

    /// A model's call its turn moves while it is still connecting returns the moved job
    /// at once; its start goes on, owning the job, and a cancellation still ends it.
    #[tokio::test]
    async fn a_call_moved_while_connecting_returns_at_once() {
        use crate::remote::tests::ShimFactory;

        let runtime = crate::tests::TestRuntime::new().await;
        let factory = ShimFactory::new();
        let policy = Arc::new(crate::tool::policy::AllowAll);
        let router = TargetRouter::test(&runtime, build(), policy).await;
        let router = router.with_connection_factory(factory.clone());
        let mut builder = ToolRegistryBuilder::default();
        builder
            .register::<Arguments>(
                "custom_remote",
                "test",
                ToolOptions::new(vec![Capability::Exec])
                    .placement(ToolPlacement::Workspace(TargetInput::Execution))
                    .background()
                    .result::<serde_json::Value>(),
                crate::tests::producing(|_, _| async {
                    panic!("remote job must not execute locally")
                }),
            )
            .unwrap();
        let executor = remote_executor(&runtime, builder, &router);
        let (calling, agent) = (executor.clone(), runtime.agent.clone());
        let arguments = serde_json::json!({"target": "build"});
        let call = tokio::spawn(async move {
            let model = InvocationKind::Model;
            calling
                .execute_as(model, agent, "custom_remote", arguments, None)
                .await
        });
        // The factory never completes a handshake, so the call is still connecting.
        factory.wait_for_handshake().await;
        let job = runtime.jobs.list(&runtime.agent).await.unwrap()[0].id;
        runtime
            .jobs
            .move_calls(vec![job], skyhook_display::job::MoveTrigger::Event)
            .await
            .unwrap();
        let moved = bounded(call).await.unwrap().unwrap();
        let view = moved.output.value;
        assert_eq!(view["state"], "queued");
        let notice = skyhook_display::job::Notice::MovedOnEvent.to_string();
        assert_eq!(view["presentation"]["notice"], notice.as_str());
        runtime.jobs.cancel(job).await.unwrap();
        bounded(runtime.jobs.wait_settled(job)).await.unwrap();
        let state = runtime.jobs.snapshot(job).await.unwrap().state;
        assert_eq!(state, JobState::Cancelled);
        router.shutdown().await;
    }

    #[tokio::test]
    async fn route_approval_uses_the_job_subject_while_its_job_is_pending() {
        let runtime = crate::tests::TestRuntime::new().await;
        let (prompts, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let policy = Arc::new(crate::tests::PromptingPolicy(prompts));
        let router = TargetRouter::test(&runtime, build(), policy.clone()).await;
        let executor = remote_executor(&runtime, remote_tool(Vec::new()), &router);
        let running = spawn_remote(&executor, &runtime.agent);
        let (tool_request, _reply) = bounded(asked.recv()).await.unwrap();
        assert_eq!(tool_request.agent, runtime.agent);
        assert!(
            tool_request
                .permissions
                .iter()
                .any(|p| p.capability == Capability::Targets)
        );
        let arguments = &tool_request.arguments;
        assert_eq!(arguments["tool"]["target"], "build");
        assert_eq!(
            arguments["route"],
            serde_json::json!({"destination": "build", "origin": null,
                "route": [{"name": "build", "host": "build.example.com"}]})
        );
        let state = runtime.jobs.snapshot(tool_request.job).await.unwrap().state;
        assert_eq!(state, JobState::Pending);
        runtime.jobs.cancel(tool_request.job).await.unwrap();
        let failed = bounded(running).await.unwrap().unwrap_err();
        assert_eq!(failed.diagnostic().cause, Cause::Cancelled);
        let state = runtime.jobs.snapshot(tool_request.job).await.unwrap().state;
        assert_eq!(state, JobState::Cancelled);
    }

    /// A routed call is pending through its route's approval, its connection, its
    /// paths' resolution and their approval, and runs once that last one passes:
    /// denied there, it fails without ever having run.
    #[tokio::test]
    async fn a_routed_call_runs_once_its_last_approval_passes() {
        for allowed in [true, false] {
            let runtime = crate::tests::TestRuntime::new().await;
            let scratch = tempfile::tempdir().unwrap();
            let workspace = std::fs::canonicalize(scratch.path()).unwrap();
            std::fs::write(workspace.join("file.txt"), "text").unwrap();
            let (prompts, mut asked) = tokio::sync::mpsc::unbounded_channel();
            let policy = Arc::new(crate::tests::PromptingPolicy(prompts));
            let (executor, router) = served(&runtime, &workspace, policy).await;
            let (calling, agent) = (executor.clone(), runtime.agent.clone());
            let read = serde_json::json!({"path": "file.txt", "target": "build"});
            let call = tokio::spawn(async move { calling.run_host(&agent, "read", read).await });
            let mut job = None;
            for last in [false, true] {
                let (request, reply) = bounded(asked.recv()).await.unwrap();
                let state = runtime.jobs.snapshot(request.job).await.unwrap().state;
                assert_eq!(state, JobState::Pending);
                job = Some(request.job);
                if allowed || !last {
                    reply.send(()).unwrap();
                }
            }
            let called = bounded(call).await.unwrap();
            assert_eq!(called.is_ok(), allowed);
            let job = job.unwrap();
            let states =
                runtime
                    .store
                    .records()
                    .into_iter()
                    .filter_map(|record| match record.event {
                        SessionEvent::JobStateChanged {
                            job: changed,
                            state,
                        } if changed == job => Some(state),
                        _ => None,
                    });
            let states = Vec::from_iter(states);
            match allowed {
                true => assert_eq!(states, [JobTransition::Pending, JobTransition::Running]),
                false => assert_eq!(states, [JobTransition::Pending]),
            }
            router.shutdown().await;
        }
    }

    /// A redefinition of the target a call would connect to plans the call again:
    /// it is asked once more, about the whole call on the new definition. One
    /// landing while its approval is pending withdraws the prompt, an answer that
    /// arrives after one is refused, and one landing while it connects stops the
    /// startup. One that moves the job's journaled workspace fails, not started.
    #[tokio::test]
    async fn a_call_whose_target_is_redefined_before_it_connects_asks_again() {
        enum Redefined {
            Asking,
            /// Journaled without the router, so nothing revokes the decision.
            Answering,
            Connecting,
        }
        for (redefined, moved) in [
            (Redefined::Asking, false),
            (Redefined::Asking, true),
            (Redefined::Answering, false),
            (Redefined::Connecting, false),
            (Redefined::Connecting, true),
        ] {
            let runtime = crate::tests::TestRuntime::new().await;
            let (prompts, mut asked) = tokio::sync::mpsc::unbounded_channel();
            let policy = Arc::new(crate::tests::PromptingPolicy(prompts));
            let factory = crate::remote::tests::ShimFactory::new();
            let router = TargetRouter::test(&runtime, build(), policy)
                .await
                .with_connection_factory(factory.clone());
            let executor = remote_executor(&runtime, remote_tool(Vec::new()), &router);
            let running = spawn_remote(&executor, &runtime.agent);
            let (stale, reply) = bounded(asked.recv()).await.unwrap();
            let host = |asked: &skyhook_display::tool::policy::AuthorizationRequest| {
                asked.arguments["route"]["route"][0]["host"].clone()
            };
            assert_eq!(host(&stale), "build.example.com");
            let workspace = if moved { "/moved" } else { "/build" };
            let mut replacement = crate::target::tests::definition("build", workspace, None);
            crate::target::tests::remote_mut(&mut replacement).host =
                "replacement.example.test".into();
            let subject = runtime.subject(stale.job, crate::job::CancellationToken::new());
            match redefined {
                Redefined::Asking => {
                    router.add(replacement, &subject).await.unwrap();
                    let mut reply = reply;
                    bounded(reply.closed()).await;
                }
                Redefined::Answering => {
                    let targets = router.targets(|targets| targets.upsert(replacement));
                    let (store, agent) = (&runtime.store, runtime.agent.clone());
                    crate::session::tests::define(store, agent, vec![targets.unwrap()]).await;
                    reply.send(()).unwrap();
                }
                Redefined::Connecting => {
                    reply.send(()).unwrap();
                    factory.wait_for_handshake().await;
                    router.add(replacement, &subject).await.unwrap();
                }
            }
            if moved {
                let error = bounded(running).await.unwrap().unwrap_err().diagnostic();
                let redefined =
                    skyhook_tools::diagnostic::Cause::Message("target was redefined".into());
                assert_eq!(error.cause, redefined);
                assert_eq!(error.context.effects, Effects::NotStarted);
                router.shutdown().await;
                continue;
            }
            let (current, reply) = bounded(asked.recv()).await.unwrap();
            assert_eq!((current.job, &current.tool), (stale.job, &stale.tool));
            assert_eq!(host(&current), "replacement.example.test");
            assert_ne!(current.permissions, stale.permissions, "a new revision");
            // It asks again pending, never having run.
            let state = runtime.jobs.snapshot(current.job).await.unwrap().state;
            assert_eq!(state, JobState::Pending);
            let states =
                runtime
                    .store
                    .records()
                    .into_iter()
                    .filter_map(|record| match record.event {
                        SessionEvent::JobStateChanged { state, .. } => Some(state),
                        _ => None,
                    });
            assert_eq!(Vec::from_iter(states), [JobTransition::Pending]);
            reply.send(()).unwrap();
            factory.wait_for_handshake().await;
            runtime.jobs.cancel(current.job).await.unwrap();
            assert!(bounded(running).await.unwrap().is_err());
            router.shutdown().await;
        }
    }

    /// Without Targets, exec keeps the SSH agent it inherited instead of the managed one.
    #[tokio::test]
    async fn exec_without_targets_keeps_the_inherited_agent() {
        let runtime = crate::tests::TestRuntime::new().await;
        let policy = Arc::new(crate::tool::policy::AllowAll);
        let router = TargetRouter::test(&runtime, [], policy).await;
        let mut builder = ToolRegistryBuilder::default();
        crate::tool::target_tools::exec(&mut builder).unwrap();
        let executor = runtime.routed_executor(builder, router.clone());
        let command = ["/bin/sh", "-c", r#"printf '%s' "$SSH_AUTH_SOCK""#];
        let output = executor
            .run_host(
                &runtime.agent,
                "exec",
                serde_json::json!({"command":command}),
            )
            .await
            .unwrap();
        let stdout = output.output.value["stdout"].as_str().unwrap_or_default();
        assert_eq!(stdout, std::env::var("SSH_AUTH_SOCK").unwrap_or_default());
        router.shutdown().await;
    }

    /// A command a caller managing targets runs on a root its host connects is given
    /// the SSH agent that root offers, which the root itself is asked for.
    #[tokio::test]
    async fn exec_on_a_connected_root_is_given_the_agent_its_root_offers() {
        let runtime = crate::tests::TestRuntime::new().await;
        let root = crate::remote::tests::ShimFactory::answering();
        let policy = Arc::new(crate::tool::policy::AllowAll);
        let router = TargetRouter::connected(&runtime.jobs, root.clone(), policy);
        let facts = bounded(router.root().facts(&Default::default())).await;
        let mut builder = ToolRegistryBuilder::default();
        crate::tool::target_tools::exec(&mut builder).unwrap();
        let (registry, jobs) = (builder.build(), runtime.jobs.clone());
        let mut managing = CapabilitySet::default();
        managing.insert(Capability::Targets);
        let executor = ToolExecutor::new(registry, jobs, router.clone(), facts.unwrap())
            .with_capabilities(managing);
        let agent = runtime.agent.clone();
        let command = serde_json::json!({"command": "ssh-add"});
        let call = tokio::spawn(async move { executor.run_host(&agent, "exec", command).await });
        // The root answers no command, so the one it was sent holds all it was given.
        let skyhook_root::Op::Exec(sent) = root.wait_for_call().await else {
            panic!("expected the command");
        };
        let offered = [(
            "SSH_AUTH_SOCK".into(),
            crate::remote::tests::ShimFactory::AGENT.into(),
        )];
        assert_eq!(sent.env, offered.into());
        let job = runtime.jobs.list(&runtime.agent).await.unwrap()[0].id;
        runtime.jobs.cancel(job).await.unwrap();
        assert!(bounded(call).await.unwrap().is_err());
        router.shutdown().await;
    }

    /// The builtins on a root `connector` reaches, which reported `root` of itself,
    /// approving with `policy`.
    fn connected(
        runtime: &crate::tests::TestRuntime,
        connector: Arc<crate::remote::tests::ServingConnector>,
        root: skyhook_worker::target::Facts,
        policy: Arc<dyn crate::tool::policy::Policy>,
    ) -> (ToolExecutor, TargetRouter) {
        let mut builder = ToolRegistryBuilder::default();
        crate::tool::target_tools::register(&mut builder).unwrap();
        let router = TargetRouter::connected(&runtime.jobs, connector, policy);
        let (registry, jobs) = (builder.build(), runtime.jobs.clone());
        (
            ToolExecutor::new(registry, jobs, router.clone(), root),
            router,
        )
    }

    /// A directory another machine might serve as a session's root, holding
    /// `inside.txt`, and what its worker reports of it.
    fn served_root() -> (tempfile::TempDir, skyhook_worker::target::Facts) {
        let directory = tempfile::tempdir().unwrap();
        let served = std::fs::canonicalize(directory.path()).unwrap();
        std::fs::write(served.join("inside.txt"), "served").unwrap();
        let root = skyhook_worker::local::Local::new(served).facts();
        (directory, root)
    }

    /// A call on a root its host connects runs over the session's connection to it,
    /// with no route to approve: a read in its workspace is one call there, which
    /// resolves its path and reads it.
    #[tokio::test]
    async fn a_workspace_read_on_a_connected_root_is_one_contained_call() {
        let runtime = crate::tests::TestRuntime::new().await.spilling_past(4096);
        let (directory, root) = served_root();
        let spills = tempfile::tempdir().unwrap();
        let connector =
            crate::remote::tests::ServingConnector::spilling(directory.path(), spills.path());
        let original = "served\n".repeat(2000);
        let path = directory.path().join("inside.txt");
        std::fs::write(&path, &original).unwrap();
        let policy = crate::tests::RecordingPolicy::allowing();
        let (executor, router) = connected(&runtime, connector.clone(), root, policy.clone());
        let read = serde_json::json!({"path": "inside.txt"});
        let read = bounded(executor.run_model(&runtime.agent, "read", read))
            .await
            .unwrap();
        assert_eq!(connector.served(), ["ContainedRead"]);
        std::fs::remove_file(path).unwrap();
        let mut args = crate::job::output::OutputArgs::new(read.job);
        args.field = Some("/result/content".parse().unwrap());
        args.start = Some(1999);
        let viewer = router.viewer_reach();
        let page = runtime
            .jobs
            .inspect_output_with_captures(
                args,
                Default::default(),
                &Default::default(),
                Some(&viewer),
            )
            .await
            .unwrap();
        let [kept] = &page.files[..] else {
            panic!("missing snapshot")
        };
        assert!(kept.path.native().starts_with(spills.path()));
        assert_eq!(
            std::fs::read_to_string(kept.path.native()).unwrap(),
            original
        );
        let shown = page.into_inspection().unwrap().view.presentation.unwrap();
        let Some(skyhook_display::job::output::OutputPreview::Lines(lines)) = shown.preview else {
            panic!("missing page")
        };
        assert_eq!(lines.lines(), ["served", "served"]);
        let requests = std::mem::take(&mut *policy.requests.lock().unwrap());
        let mut asked = requests.iter().flat_map(|request| &request.permissions);
        assert!(
            asked.all(|p| p.capability == Capability::Read),
            "{requests:?}"
        );
        assert_eq!(connector.connects(), 1);
        router.shutdown().await;
    }

    /// A call on a root its connector cannot connect fails as one on any target that
    /// cannot be reached: its job fails with what kept the root, nothing started.
    #[tokio::test]
    async fn a_failing_connector_fails_the_call_before_it_starts() {
        use skyhook_tools::diagnostic::ConnectionFault;
        let runtime = crate::tests::TestRuntime::new().await;
        let (directory, root) = served_root();
        let connector = crate::remote::tests::ServingConnector::serving(directory.path());
        connector.fail(true);
        let policy = Arc::new(crate::tool::policy::AllowAll);
        let (executor, router) = connected(&runtime, connector, root, policy);
        let read = serde_json::json!({"path": "inside.txt"});
        let failed = bounded(executor.run_host(&runtime.agent, "read", read)).await;
        let diagnostic = failed.unwrap_err().diagnostic();
        let fault = ConnectionFault::Connector;
        assert!(
            matches!(&diagnostic.cause, Cause::Connection { fault: kept, .. } if *kept == fault),
            "{diagnostic:?}"
        );
        assert_eq!(diagnostic.context.effects, Effects::NotStarted);
        let [job] = (runtime.jobs.list(&runtime.agent).await.unwrap())
            .try_into()
            .unwrap();
        assert_eq!(job.state, JobState::Failed);
        router.shutdown().await;
    }
}
