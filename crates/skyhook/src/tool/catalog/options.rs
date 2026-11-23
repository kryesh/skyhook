//! Registration options: how a tool is exposed, bound, authorized and described.

use std::{collections::BTreeSet, sync::Arc};

use schemars::JsonSchema;
use serde_json::Value;

use skyhook_display::job::JobRole;

use super::{ScriptBinding, ToolExecution, ToolPlacement, surface::OutputSchema};
use skyhook_display::tool::policy::{Capability, CapabilitySet, ResourceId};
use skyhook_tools::schema::result_schema;

/// (object pointer, property name, the property's schema under an agent's capabilities)
pub(super) type ConditionalProperty = (String, String, ComputedSchema);
/// A schema, or `None` when the agent's capabilities leave nothing to offer.
pub(super) type ComputedSchema = Arc<dyn Fn(&CapabilitySet) -> Option<Value> + Send + Sync>;

fn gated(capability: Capability, schema: Value) -> ComputedSchema {
    Arc::new(move |capabilities: &CapabilitySet| {
        capabilities.contains(&capability).then(|| schema.clone())
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SchemaOrigin {
    /// Generated for a Skyhook handler: a documented default permits omission,
    /// and the dialect is the provider's.
    Native,
    /// Supplied by an external tool, whose required fields stay required even
    /// with defaults (defaults are annotations, not values Skyhook supplies) and
    /// whose declared dialect is retained.
    External,
}

pub struct ToolOptions {
    pub(super) execution: ToolExecution,
    pub(super) supports_background: bool,
    pub(super) schema_origin: SchemaOrigin,
    pub(super) script_binding: ScriptBinding,
    pub(super) required: BTreeSet<Capability>,
    pub(super) root_required: BTreeSet<Capability>,
    pub(super) conditional_inputs: Vec<ConditionalProperty>,
    /// Like `conditional_inputs`, for properties of the result schema.
    pub(super) conditional_outputs: Vec<ConditionalProperty>,
    /// The result schema tool descriptions document.
    pub(super) output_schema: Option<OutputSchema>,
}

impl ToolOptions {
    #[must_use]
    pub const fn job_role(mut self, role: JobRole) -> Self {
        self.execution.job_role = role;
        self
    }

    #[must_use]
    pub const fn placement(mut self, placement: ToolPlacement) -> Self {
        self.execution.placement = placement;
        self
    }

    /// Expose an optional kebab-case job label, handled by the executor.
    #[must_use]
    pub const fn named(mut self) -> Self {
        self.execution.supports_name = true;
        self
    }

    /// The handler spawns processes that receive the session's managed SSH agent
    /// with the `Targets` capability.
    #[must_use]
    pub const fn managed_agent(mut self) -> Self {
        self.execution.managed_agent = true;
        self
    }

    #[must_use]
    pub fn new(capabilities: Vec<Capability>) -> Self {
        let required = capabilities.iter().cloned().collect();
        Self {
            supports_background: false,
            schema_origin: SchemaOrigin::Native,
            execution: ToolExecution {
                capabilities,
                ..ToolExecution::default()
            },
            script_binding: ScriptBinding::TopLevel,
            required,
            root_required: BTreeSet::new(),
            conditional_inputs: Vec::new(),
            conditional_outputs: Vec::new(),
            output_schema: None,
        }
    }

    /// Require a capability only for root agents. Child-to-parent communication
    /// can remain available without granting the child host-interaction rights.
    /// Like `requires`, this is an availability gate, not an execution permission.
    #[must_use]
    pub fn requires_for_root(mut self, capability: Capability) -> Self {
        self.root_required.insert(capability);
        self
    }

    /// The input schema is externally supplied: see [`SchemaOrigin::External`].
    #[must_use]
    pub fn external_schema(mut self) -> Self {
        self.schema_origin = SchemaOrigin::External;
        self
    }

    #[must_use]
    pub fn background(mut self) -> Self {
        self.supports_background = true;
        self
    }

    #[must_use]
    pub const fn input(mut self) -> Self {
        self.execution.accepts_input = true;
        self
    }

    #[must_use]
    pub fn requires(mut self, capability: Capability) -> Self {
        self.required.insert(capability);
        self
    }

    #[must_use]
    pub fn conditional_input(
        self,
        name: impl Into<String>,
        capability: Capability,
        schema: Value,
    ) -> Self {
        self.conditional_nested_input("", name, capability, schema)
    }

    /// Like `conditional_input`, for a property of the object schema at a JSON
    /// pointer, such as a nested definition (`/$defs/Options`).
    #[must_use]
    pub fn conditional_nested_input(
        mut self,
        pointer: impl Into<String>,
        name: impl Into<String>,
        capability: Capability,
        schema: Value,
    ) -> Self {
        self.conditional_inputs
            .push((pointer.into(), name.into(), gated(capability, schema)));
        self
    }

    /// A result property present only with `capability`, at the object schema
    /// at `pointer`, such as a nested definition (`/$defs/Options`).
    #[must_use]
    pub fn conditional_output(
        mut self,
        pointer: impl Into<String>,
        name: impl Into<String>,
        capability: Capability,
        schema: Value,
    ) -> Self {
        self.conditional_outputs
            .push((pointer.into(), name.into(), gated(capability, schema)));
        self
    }

    /// An input whose schema, or absence, follows the agent's capabilities.
    #[must_use]
    pub fn computed_input(
        mut self,
        name: impl Into<String>,
        schema: impl Fn(&CapabilitySet) -> Option<Value> + Send + Sync + 'static,
    ) -> Self {
        self.conditional_inputs
            .push((String::new(), name.into(), Arc::new(schema)));
        self
    }

    #[must_use]
    pub fn script_unavailable(mut self) -> Self {
        self.script_binding = ScriptBinding::Unavailable;
        self
    }

    #[must_use]
    pub fn output_schema(mut self, schema: Value) -> Self {
        self.output_schema = Some(OutputSchema::Static(schema));
        self
    }

    /// Describe results by `O`'s serialization contract: an absent field is a
    /// skipped `Option<T>`, described as `T`.
    #[must_use]
    pub fn result<O: JsonSchema + 'static>(self) -> Self {
        self.output_schema(result_schema::<O>())
    }

    #[must_use]
    pub fn permission_resource(mut self, resource: ResourceId) -> Self {
        self.execution.permission_resource = Some(resource);
        self
    }
}

impl Default for ToolOptions {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}
