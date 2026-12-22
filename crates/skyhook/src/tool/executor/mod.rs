//! Tool invocation entry points and shared execution services.

mod dispatch;
mod planning;
mod resolution;
mod results;

pub(crate) use dispatch::cancellation_result;
pub use results::ExecutionResult;
pub(crate) use results::failure_response;
pub(crate) use results::{Reported, StartedExecution};

use serde_json::Value;
use std::sync::Arc;

use crate::tool::{
    authorization::{Asking, AuthorizationError},
    catalog::{ExecutionEnvelope, InvocationKind, JobLaunch, ScriptBinding},
};
use crate::{
    job::JobManager,
    remote::{RemoteError, RemoteFault},
    target::TargetRouter,
    tool::authorization::AuthorizationSubject,
};
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_base::job::JobId;
use skyhook_config::target::TargetRef;
use skyhook_display::identity::AgentId;
use skyhook_display::job::{JobSpec, JobState};
use skyhook_display::tool::policy::{Capability, CapabilitySet, PermissionUse};
use skyhook_tools::spec::ReadTool;
use skyhook_tools::target::ExecutionLocation;
use skyhook_tools::{
    diagnostic,
    diagnostic::{Cause, FailureSite, PartialContext, PartialDiagnostic},
};

use super::catalog::{ToolPlacement, ToolResultPolicy};
use super::target_tools::ExecutionTarget;
use super::{ToolContext, ToolError, ToolOutput, ToolRegistry};
use resolution::Admission;

/// A call planned for its job: the call, and how far its paths have resolved.
struct InvocationPlan {
    call: PlannedCall,
    admission: Admission,
}

struct PlannedCall {
    agent: AgentId,
    tool: Arc<crate::tool::RegisteredTool>,
    authorization_arguments: crate::tool::authorization::AuthorizationArguments,
    caller_location: ExecutionLocation,
    execution_location: ExecutionLocation,
    /// Where the job reports it acts: the execution location, unless the input
    /// places it elsewhere, with its workspace as written.
    job_location: ExecutionLocation,
    parent: Option<JobId>,
    launch: JobLaunch,
    /// How much of a finished result the call's reads present: a script holds results whole.
    fit: crate::job::output::Fit,
    /// What the call runs, admitted once; its paths resolve in place where it runs.
    work: super::catalog::Work,
}

/// A call planned for its job, before the job exists.
pub(crate) struct PlannedInvocation {
    kind: InvocationKind,
    plan: InvocationPlan,
    spec: JobSpec,
}

/// A planned invocation whose job is published: the caller's outstanding work
/// from here on, before anything runs. Dropping it cancels the job.
pub(crate) struct CreatedInvocation {
    kind: InvocationKind,
    plan: InvocationPlan,
    lease: crate::job::JobLease,
}

impl CreatedInvocation {
    pub(crate) fn job(&self) -> JobId {
        self.lease.id()
    }

    /// Whether its call blocks on a job its turn may move to the background.
    pub(crate) fn movable(&self) -> bool {
        movable(&self.plan)
    }
}

#[derive(Clone)]
pub struct ToolExecutor {
    model_origin: Option<skyhook_display::session::ModelCallOrigin>,
    shared: Arc<ExecutorServices>,
    caller_location: ExecutionLocation,
    capabilities: CapabilitySet,
}

#[derive(Clone)]
struct ExecutorServices {
    registry: ToolRegistry,
    jobs: JobManager,
    root_location: ExecutionLocation,
    /// The session's root and targets, whose authorization coordinator approves
    /// every call.
    router: TargetRouter,
}

impl ToolExecutor {
    /// An executor of `registry`'s tools on `router`'s root and targets. `root` is what
    /// the root reported about itself: its workspace is its authorization root.
    #[must_use]
    pub(crate) fn new(
        registry: ToolRegistry,
        jobs: JobManager,
        router: TargetRouter,
        root: skyhook_worker::target::Facts,
    ) -> Self {
        let caller_location = ExecutionLocation::root(root.authorization_root);
        Self {
            model_origin: None,
            shared: Arc::new(ExecutorServices {
                registry,
                jobs,
                root_location: caller_location.clone(),
                router,
            }),
            caller_location,
            capabilities: CapabilitySet::default(),
        }
    }

    #[must_use]
    pub(crate) fn with_model_origin(
        mut self,
        origin: skyhook_display::session::ModelCallOrigin,
    ) -> Self {
        self.model_origin = Some(origin);
        self
    }

    #[must_use]
    pub(crate) fn with_location(mut self, location: ExecutionLocation) -> Self {
        self.caller_location = location;
        self
    }

    #[must_use]
    pub(crate) fn with_capabilities(mut self, capabilities: CapabilitySet) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub(super) fn root_machine(&self) -> &crate::target::RootMachine {
        self.shared.router.root_machine()
    }

    /// Only reads offered at this call site, registered as built-ins, and
    /// allowed independently of their arguments can bypass per-call approval.
    pub(super) fn script_reads(&self, surface: &super::catalog::ToolSurface) -> Vec<ReadTool> {
        let policy = self.shared.router.authorization().policy();
        if !self.caller_location.is_root() || !policy.delegates_script_reads() {
            return Vec::new();
        }
        surface
            .specs()
            .filter_map(|tool| match tool.script_binding {
                ScriptBinding::RootRead(read) => Some(read),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn root_location(&self) -> &ExecutionLocation {
        &self.shared.root_location
    }

    /// Generate model and JavaScript tools for the receiving agent, offered what its
    /// contract offers it for its children.
    #[must_use]
    pub fn surface_for_agent(&self, agent: &AgentId) -> Arc<crate::tool::catalog::ToolSurface> {
        let offer = self.shared.jobs.store().offered(agent);
        let registry = &self.shared.registry;
        registry.surface_for_agent(&self.capabilities, offer.as_ref(), agent)
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.shared.registry
    }

    pub(crate) fn diagnostic_viewer(&self) -> diagnostic::DiagnosticViewer<'_> {
        diagnostic::DiagnosticViewer::new(self.capabilities.target_view(), &self.caller_location)
    }

    pub fn jobs(&self) -> &JobManager {
        &self.shared.jobs
    }

    pub async fn execute(
        &self,
        agent: AgentId,
        name: &str,
        arguments: Value,
        parent: Option<JobId>,
    ) -> Result<ExecutionResult, ToolError> {
        self.execute_as(InvocationKind::Host, agent, name, arguments, parent)
            .await
    }

    pub(crate) async fn execute_as(
        &self,
        kind: InvocationKind,
        agent: AgentId,
        name: &str,
        arguments: Value,
        parent: Option<JobId>,
    ) -> Result<ExecutionResult, ToolError> {
        let created = self.create(kind, agent, name, arguments, parent).await?;
        self.run(created).await
    }

    /// Plan a call and publish its job without running it.
    pub(crate) fn create<'a>(
        &'a self,
        kind: InvocationKind,
        agent: AgentId,
        name: &'a str,
        arguments: Value,
        parent: Option<JobId>,
    ) -> futures_util::future::BoxFuture<'a, Result<CreatedInvocation, ToolError>> {
        Box::pin(async move {
            let planned = self.plan(kind, agent, name, arguments, parent).await;
            let mut created = self.publish(vec![planned]).await;
            created.pop().expect("a creation per plan")
        })
    }

    /// Plan a call for its job without publishing it. Plans share nothing, so
    /// the calls of one response plan concurrently.
    ///
    /// Boxed, as [`publish`](Self::publish) is, so agent loops prove these
    /// futures `Send` at this boundary rather than through every type planning
    /// and publishing hold.
    pub(crate) fn plan<'a>(
        &'a self,
        kind: InvocationKind,
        agent: AgentId,
        name: &'a str,
        arguments: Value,
        parent: Option<JobId>,
    ) -> futures_util::future::BoxFuture<'a, Result<PlannedInvocation, ToolError>> {
        Box::pin(async move {
            let (plan, output_schema) = self
                .plan_registered(kind, agent, name, arguments, parent)
                .await
                .map_err(|error| {
                    let placement = (self.shared.registry.get(name))
                        .map_or(ToolPlacement::Host, |tool| tool.placement());
                    error.or(PartialContext::new(
                        Operation::Validate,
                        Subject::Tool(name.to_owned()),
                    )
                    .at(placement.site(&self.caller_location)))
                })?;
            let spec = self.job_spec(kind, &plan.call, output_schema);
            Ok(PlannedInvocation { kind, plan, spec })
        })
    }

    /// Publish the jobs of `planned`'s plans, in order, in one commit, so the
    /// calls of one response are all outstanding before any of them runs. A
    /// failed plan passes through as its call's result; a refusal refuses each
    /// planned call as it would have refused it alone.
    pub(crate) fn publish(
        &self,
        planned: Vec<Result<PlannedInvocation, ToolError>>,
    ) -> futures_util::future::BoxFuture<'_, Vec<Result<CreatedInvocation, ToolError>>> {
        Box::pin(async move {
            let mut specs = Vec::with_capacity(planned.len());
            let calls: Vec<_> = (planned.into_iter())
                .map(|planned| {
                    planned.map(|PlannedInvocation { kind, plan, spec }| {
                        specs.push((plan.call.agent.clone(), spec));
                        (kind, plan)
                    })
                })
                .collect();
            let leases = match specs.is_empty() {
                true => Ok(Vec::new()),
                false => self.shared.jobs.create_all(specs).await,
            };
            match leases {
                Ok(leases) => {
                    let mut leases = leases.into_iter();
                    (calls.into_iter())
                        .map(|call| {
                            call.map(|(kind, plan)| CreatedInvocation {
                                kind,
                                plan,
                                lease: leases.next().expect("a lease per planned call"),
                            })
                        })
                        .collect()
                }
                Err(error) => (calls.into_iter())
                    .map(|call| {
                        call.and_then(
                            |(_, plan)| Err(job_error(&error).or(prepare_fallback(&plan))),
                        )
                    })
                    .collect(),
            }
        })
    }

    /// Authorize, launch and collect a created invocation for the host,
    /// acknowledging what its result reports as it returns: the host journals
    /// no result to acknowledge it with.
    pub(crate) async fn run(
        &self,
        created: CreatedInvocation,
    ) -> Result<ExecutionResult, ToolError> {
        let Reported {
            outcome,
            acknowledges,
            ..
        } = self.run_reported(created, None).await;
        let acknowledged = self.shared.jobs.acknowledge(acknowledges);
        acknowledged.await.map_err(job_error)?;
        outcome
    }

    /// Authorize, launch and collect a created invocation, with the delivery
    /// its result reports for the caller to acknowledge with its record, held
    /// for job `reader` as it is collected when a job reads it.
    pub(crate) fn run_reported(
        &self,
        created: CreatedInvocation,
        reader: Option<JobId>,
    ) -> futures_util::future::BoxFuture<'_, Reported> {
        Box::pin(async move {
            let CreatedInvocation { kind, plan, lease } = created;
            if matches!(kind, InvocationKind::Model) {
                return self.run_model_call(plan, lease).await;
            }
            let started = match self.start(kind, plan, lease).await {
                Ok(started) => started,
                Err(error) => return Err(error).into(),
            };
            self.collect_result(started, kind, reader).await
        })
    }

    /// Start and collect the model's call. Its turn may move a movable call to the
    /// background while it is still starting, connecting to its target included: the
    /// start then goes on under the supervisor, which owns its lease, and the call
    /// returns the moved job at once.
    async fn run_model_call(&self, plan: InvocationPlan, lease: crate::job::JobLease) -> Reported {
        let started = match movable(&plan) {
            false => self.start(InvocationKind::Model, plan, lease).await,
            true => {
                let (job, executor) = (lease.id(), self.clone());
                let fallback = prepare_fallback(&plan);
                let jobs = &self.shared.jobs;
                let starting =
                    async move { executor.start(InvocationKind::Model, plan, lease).await };
                let mut starting = jobs.supervisor().spawn(starting);
                tokio::select! {
                    biased;
                    started = &mut starting => match started {
                        Ok(Some(started)) => started,
                        Ok(None) => Err(ToolError::cancelled_before_start().or(fallback)),
                        Err(panicked) => std::panic::resume_unwind(panicked.into_panic()),
                    },
                    moved = jobs.until_moved(job) => return match moved {
                        Ok(envelope) => Ok(results::released_call(job, &envelope)).into(),
                        Err(error) => Err(job_error(error)).into(),
                    },
                }
            }
        };
        match started {
            Ok(started) => {
                self.collect_result(started, InvocationKind::Model, None)
                    .await
            }
            Err(error) => Err(error).into(),
        }
    }
}

/// Whether `plan`'s call blocks on a job its turn may move to the background: a
/// foreground call of a tool that can run there, but never a question for a person.
fn movable(plan: &InvocationPlan) -> bool {
    let call = &plan.call;
    !call.launch.background
        && call.tool.supports_background()
        && call.tool.job_role() != skyhook_display::job::JobRole::Question
}

/// Job state lives on the session host; the caller names the failed stage.
fn job_error(error: impl std::borrow::Borrow<crate::job::JobError>) -> ToolError {
    ToolError::from(error.borrow()).or(PartialContext::default().at(FailureSite::Host))
}

fn prepare_fallback(plan: &InvocationPlan) -> PartialContext {
    let call = &plan.call;
    PartialContext::new(
        Operation::Prepare,
        Subject::Tool(call.tool.name().to_owned()),
    )
    .at(call.tool.placement().site(&call.execution_location))
}
