//! The host's tool registry: registration, execution metadata, capability-scoped
//! surfaces, and what models see of it.

mod docs;
mod envelope;
mod options;
mod registration;
mod schema;
mod surface;

pub(crate) use docs::{definitions, job_view_type};
pub use envelope::{BACKGROUND, split_envelope};
pub use envelope::{ExecutionEnvelope, JobLaunch, TARGET};
pub use options::ToolOptions;
pub use registration::ToolRegistryBuilder;
pub use schema::{MAX_TOOL_NAME_BYTES, is_tool_name_char, is_valid_tool_name};
pub use surface::AgentLevel;
pub use surface::{ToolRegistry, ToolSpec, ToolSurface};

use std::{future::Future, sync::Arc};

use skyhook_tools::{arguments::Arguments, path::PathArgument};

use futures_util::future::BoxFuture;
use serde_json::Value;
use thiserror::Error;

use crate::job::{Completion, output::PresentedOutput};
use crate::remote::{Landed, PreparedConnection};
use crate::tool::target_tools::{FlightSite, TargetCall};
use crate::tool::{ToolContext, ToolError, ToolOutput};
use skyhook_display::job::JobRole;
use skyhook_display::tool::policy::{Capability, CapabilitySet, PermissionUse, ResourceId};
use skyhook_tools::diagnostic::FailureSite;
use skyhook_tools::target::{ExecutionLocation, TargetedPath};

use skyhook_tools::error::AdmissionError;

/// Whether an admitted call returns a native value, a manager-produced job view,
/// or nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolResultPolicy {
    Value,
    JobView,
    Nothing,
}

/// Where a tool runs: in the session's own process, on no machine, or on the machine
/// where its caller works, or on the one its `target` selects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolPlacement {
    #[default]
    Host,
    InheritWorkspace,
    TargetedWorkspace,
}

impl ToolPlacement {
    /// Where a tool so placed fails: the host, or `location`, where it runs.
    pub fn site(self, location: &ExecutionLocation) -> FailureSite {
        match self {
            Self::Host => FailureSite::Host,
            Self::InheritWorkspace | Self::TargetedWorkspace => {
                FailureSite::Execution(location.clone())
            }
        }
    }
}

/// A native value serialized as a tool's output.
pub fn serialized(value: impl serde::Serialize) -> Result<ToolOutput, ToolError> {
    Ok(ToolOutput::new(serde_json::to_value(value)?))
}

pub struct RegisteredTool {
    definition: surface::GeneratedToolDefinition,
    execution: ToolExecution,
    admit: ArgumentAdmission,
}

type InvocationFuture = BoxFuture<'static, Result<Completion, ToolError>>;

/// A one-shot handler with its admitted input retained, not reconstructed from JSON.
/// The closure erases the input type without a downcast or a mismatched tool/input pair.
/// The constructor that makes an invocation decides its result policy, so a handler
/// states its result's kind once.
pub struct Invocation {
    run: Box<dyn FnOnce(ToolContext) -> InvocationFuture + Send>,
    policy: ToolResultPolicy,
}

impl Invocation {
    pub fn new<Fut>(run: impl FnOnce(ToolContext) -> Fut + Send + 'static) -> Self
    where
        Fut: Future<Output = Result<ToolOutput, ToolError>> + Send + 'static,
    {
        Self::completing(move |context| {
            let run = run(context);
            async move { run.await.map(Into::into) }
        })
    }

    /// An invocation completing with what `run` completes with.
    pub fn completing<Fut>(run: impl FnOnce(ToolContext) -> Fut + Send + 'static) -> Self
    where
        Fut: Future<Output = Result<Completion, ToolError>> + Send + 'static,
    {
        Self {
            run: Box::new(move |context| Box::pin(run(context))),
            policy: ToolResultPolicy::Value,
        }
    }

    pub(crate) fn result_policy(&self) -> ToolResultPolicy {
        self.policy
    }

    /// A child agent call's invocation, which completes with its child's final reply.
    pub(crate) fn reply<Fut>(run: impl FnOnce(ToolContext) -> Fut + Send + 'static) -> Self
    where
        Fut: Future<Output = Result<String, ToolError>> + Send + 'static,
    {
        Self::completing(move |context| {
            let run = run(context);
            async move { run.await.map(Completion::Reply) }
        })
    }

    pub fn call(self, context: ToolContext) -> InvocationFuture {
        (self.run)(context)
    }

    /// An invocation responding with another job's presented view.
    pub(crate) fn job_view<Fut>(run: impl FnOnce(ToolContext) -> Fut + Send + 'static) -> Self
    where
        Fut: Future<Output = Result<PresentedOutput, ToolError>> + Send + 'static,
    {
        let invocation =
            Self::new(move |context| async move { Ok(run(context).await?.into_output()) });
        invocation.with_policy(ToolResultPolicy::JobView)
    }

    /// An invocation producing nothing: its job completes without a result.
    pub fn unit<Fut>(run: impl FnOnce(ToolContext) -> Fut + Send + 'static) -> Self
    where
        Fut: Future<Output = Result<(), ToolError>> + Send + 'static,
    {
        let invocation = Self::new(move |context| {
            let run = run(context);
            async move { run.await.map(|()| ToolOutput::new(Value::Null)) }
        });
        invocation.with_policy(ToolResultPolicy::Nothing)
    }

    fn with_policy(self, policy: ToolResultPolicy) -> Self {
        Self { policy, ..self }
    }
}

type ArgumentAdmission =
    Arc<dyn Fn(&Arguments, &ExecutionLocation) -> Result<Admitted, AdmissionError> + Send + Sync>;

/// A call admitted before authorization: what it runs, and what its input decides
/// beside that, once.
pub struct Admitted {
    pub(crate) work: Work,
    /// Derived from the input; they replace static permissions of the same capability.
    pub(crate) permissions: Vec<PermissionUse>,
    /// Where the input places a host tool's job, selected before the job exists, so
    /// even a background handle reports it.
    pub(crate) job: Option<JobLocation>,
    /// The file whose bytes the call reads, on whichever target holds it: the executor
    /// authorizes and loads it with the call.
    pub(crate) source: Option<TargetedPath>,
    /// The schema the call's stored result follows, chosen from its input: it describes
    /// the result to detection, presentation and scripts, but tool descriptions leave
    /// it out, documenting only a declared output schema.
    pub(crate) result_schema: Option<Value>,
}

impl Admitted {
    pub fn host(invocation: Invocation) -> Self {
        Self {
            work: Work::Host(invocation),
            permissions: Vec::new(),
            job: None,
            source: None,
            result_schema: None,
        }
    }

    #[must_use]
    pub fn with_result_schema(self, schema: Value) -> Self {
        Self {
            result_schema: Some(schema),
            ..self
        }
    }
}

/// What an admitted call runs: a host tool's invocation, which names no path, or a
/// target tool's call, whose paths resolve in place where it runs.
pub(crate) enum Work {
    Host(Invocation),
    Target(Box<dyn TargetCall>),
}

impl Work {
    pub(crate) fn paths(&mut self) -> Vec<PathArgument<'_>> {
        match self {
            Self::Host(_) => Vec::new(),
            Self::Target(call) => call.paths(),
        }
    }

    /// Start the call's operation on `connection`, at `site`, in the flight that
    /// resolves its paths there, where they landed: none starts for a call naming no
    /// path. A flown call's invocation runs that operation, as it performs or resumed
    /// once held there.
    pub(crate) fn fly<'a>(
        &'a mut self,
        connection: &'a PreparedConnection,
        site: FlightSite,
    ) -> Option<BoxFuture<'a, Result<Landed, AdmissionError>>> {
        match self {
            Self::Host(_) => None,
            Self::Target(call) => call.fly(connection, site),
        }
    }

    /// Whether the call's operation started in such a flight, built for its site.
    pub(crate) fn flew(&self) -> bool {
        matches!(self, Self::Target(call) if call.flew())
    }

    pub(crate) fn invoke(self) -> Invocation {
        match self {
            Self::Host(invocation) => invocation,
            Self::Target(call) => call.invoke(),
        }
    }
}

/// Where a host tool's input places its job, as the caller would select it: a
/// target, and a workspace absolute or relative to the target's.
pub struct JobLocation {
    pub target: Option<skyhook_config::target::TargetRef>,
    pub workspace: Option<skyhook_worker::op::TargetPath>,
}

/// Who an invocation comes from: the host, a model's tool call, or a script.
#[derive(Clone, Copy)]
pub enum InvocationKind {
    Host,
    Model,
    Script,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptBinding {
    TopLevel,
    Unavailable,
}

#[derive(Clone, Default)]
struct ToolExecution {
    job_role: JobRole,
    capabilities: Vec<Capability>,
    accepts_input: bool,
    supports_name: bool,
    placement: ToolPlacement,
    permission_resource: Option<ResourceId>,
    managed_agent: bool,
}

impl RegisteredTool {
    pub const fn job_role(&self) -> JobRole {
        self.execution.job_role
    }

    pub fn output_schema(&self, capabilities: &CapabilitySet) -> Option<Value> {
        self.definition
            .output_schema
            .as_ref()
            .map(|schema| schema.generate(capabilities))
    }

    /// Admit a call at `location` before allocating a job or requesting approval.
    pub(crate) fn admit(
        &self,
        arguments: &Arguments,
        location: &ExecutionLocation,
    ) -> Result<Admitted, AdmissionError> {
        (self.admit)(arguments, location)
    }

    pub fn capabilities(&self) -> Vec<Capability> {
        self.execution.capabilities.clone()
    }

    pub fn name(&self) -> &str {
        &self.definition.name
    }

    pub const fn placement(&self) -> ToolPlacement {
        self.execution.placement
    }

    pub const fn supports_background(&self) -> bool {
        self.definition.supports_background
    }

    pub const fn accepts_input(&self) -> bool {
        self.execution.accepts_input
    }

    pub(crate) fn permission_resource(&self) -> Option<&ResourceId> {
        self.execution.permission_resource.as_ref()
    }

    pub const fn managed_agent(&self) -> bool {
        self.execution.managed_agent
    }
}

#[derive(Debug, Error)]
pub enum RegistryError {
    #[error("invalid tool name `{0}`")]
    InvalidName(String),
    #[error("duplicate tool `{0}`")]
    Duplicate(String),
    #[error("tool schema is invalid: {0}")]
    Schema(String),
    #[error("`bg` is reserved by the harness")]
    ReservedBackground,
    #[error("`target` is reserved for structurally targeted tools")]
    ReservedTarget,
}
