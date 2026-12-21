//! Registration options: how a tool is exposed, bound, authorized and described.

use std::{
    collections::BTreeSet,
    sync::{Arc, OnceLock},
};

use schemars::JsonSchema;
use serde_json::Value;

use skyhook_display::config::delegation::Delegates;
use skyhook_display::job::JobRole;

use super::{
    RegistryError, ScriptBinding, ToolPlacement,
    schema::{add_conditional, check_conditional, normalize_result_schema, validate_output_schema},
};
use skyhook_display::tool::policy::{Capability, CapabilitySet, ResourceId};
use skyhook_tools::schema::result_schema;

/// (object pointer, property name, the property's schema for an agent)
pub(super) type ConditionalProperty = (String, String, ComputedSchema);
/// A schema, or `None` when what the agent holds and is offered for its children leaves
/// nothing to offer.
type ComputedSchema =
    Box<dyn Fn(&CapabilitySet, Option<&Delegates>) -> Option<Value> + Send + Sync>;

fn gated(capability: Capability, schema: Value) -> ComputedSchema {
    Box::new(move |capabilities, _| capabilities.contains(&capability).then(|| schema.clone()))
}

type Restriction = fn(&mut Value, &mut String);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SchemaOrigin {
    /// Generated for a Skyhook handler: a documented default permits omission,
    /// and the dialect is the provider's.
    #[default]
    Native,
    /// Supplied by an external tool, whose required fields stay required even
    /// with defaults (defaults are annotations, not values Skyhook supplies) and
    /// whose declared dialect is retained.
    External,
}

/// Whether a tool description needs a generated result type.
#[derive(Clone, Copy, Debug, Default)]
pub enum ResultDocs {
    /// Append a compact `Result:` line from the registered schema.
    #[default]
    Generated,
    /// Use the supplied description as is.
    Described,
}

/// A result schema shared across registrations and their surfaces.
#[derive(Clone)]
pub struct ResultSchema {
    schema: Arc<Value>,
    normalized: Arc<OnceLock<Arc<Value>>>,
}

impl From<Value> for ResultSchema {
    fn from(schema: Value) -> Self {
        Self {
            schema: Arc::new(schema),
            normalized: Arc::default(),
        }
    }
}

impl ResultSchema {
    // A clone can still be registered with conditional properties. Normalize in place
    // only when the declaration is ours alone, and share one copy otherwise.
    fn normalize(&mut self) {
        self.schema = self
            .normalized
            .get_or_init(|| {
                normalize_result_schema(Arc::make_mut(&mut self.schema));
                self.schema.clone()
            })
            .clone();
    }
}

#[derive(Default)]
pub struct ToolOptions {
    pub(super) job_role: JobRole,
    pub(super) capabilities: Vec<Capability>,
    pub(super) accepts_input: bool,
    pub(super) supports_name: bool,
    pub(super) placement: ToolPlacement,
    pub(super) permission_resource: Option<ResourceId>,
    pub(super) managed_agent: bool,
    pub(super) supports_background: bool,
    pub(super) schema_origin: SchemaOrigin,
    pub(super) script_binding: ScriptBinding,
    pub(super) required: BTreeSet<Capability>,
    pub(super) root_required: BTreeSet<Capability>,
    pub(super) conditional_inputs: Vec<ConditionalProperty>,
    pub(super) restriction: Option<(Capability, Restriction)>,
    /// Like `conditional_inputs`, for properties of the result schema.
    conditional_outputs: Vec<ConditionalProperty>,
    output_schema: Option<ResultSchema>,
    pub(super) result_docs: ResultDocs,
}

impl ToolOptions {
    #[must_use]
    pub const fn job_role(mut self, role: JobRole) -> Self {
        self.job_role = role;
        self
    }

    #[must_use]
    pub const fn placement(mut self, placement: ToolPlacement) -> Self {
        self.placement = placement;
        self
    }

    /// Expose an optional kebab-case job label, handled by the executor.
    #[must_use]
    pub const fn named(mut self) -> Self {
        self.supports_name = true;
        self
    }

    /// The handler spawns processes that receive the session's managed SSH agent
    /// with the `Targets` capability.
    #[must_use]
    pub const fn managed_agent(mut self) -> Self {
        self.managed_agent = true;
        self
    }

    #[must_use]
    pub fn new(capabilities: Vec<Capability>) -> Self {
        Self {
            capabilities,
            ..Self::default()
        }
    }

    pub(super) fn requirements(&self) -> impl Iterator<Item = &Capability> {
        self.capabilities.iter().chain(&self.required)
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
        self.accepts_input = true;
        self
    }

    #[must_use]
    pub fn requires(mut self, capability: Capability) -> Self {
        self.required.insert(capability);
        self
    }

    /// Narrow the input and its description together when a capability is missing.
    #[must_use]
    pub(crate) fn without(mut self, capability: Capability, restrict: Restriction) -> Self {
        self.restriction = Some((capability, restrict));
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
        mut schema: Value,
    ) -> Self {
        normalize_result_schema(&mut schema);
        self.conditional_outputs
            .push((pointer.into(), name.into(), gated(capability, schema)));
        self
    }

    /// An input whose schema, or absence, follows the agent's capabilities and what it is
    /// offered for its children.
    #[must_use]
    pub fn computed_input(
        mut self,
        name: impl Into<String>,
        schema: impl Fn(&CapabilitySet, Option<&Delegates>) -> Option<Value> + Send + Sync + 'static,
    ) -> Self {
        self.conditional_inputs
            .push((String::new(), name.into(), Box::new(schema)));
        self
    }

    #[must_use]
    pub fn script_unavailable(mut self) -> Self {
        self.script_binding = ScriptBinding::Unavailable;
        self
    }

    #[must_use]
    pub fn output_schema(mut self, schema: impl Into<ResultSchema>) -> Self {
        self.output_schema = Some(schema.into());
        self
    }

    #[must_use]
    pub const fn result_docs(mut self, docs: ResultDocs) -> Self {
        self.result_docs = docs;
        self
    }

    pub(super) fn prepare_output(&mut self) -> Result<(), RegistryError> {
        let Some(output) = &mut self.output_schema else {
            return Ok(());
        };
        // Check the declaration before normalization turns `true` into `{}`.
        check_conditional(&output.schema, &self.conditional_outputs, "output")?;
        output.normalize();
        // A location must also survive removal of annotations.
        check_conditional(&output.schema, &self.conditional_outputs, "output")?;
        validate_output_schema(&output.schema)
    }

    pub(super) fn output_for(&self, capabilities: &CapabilitySet) -> Option<Arc<Value>> {
        let mut output = self.output_schema.as_ref()?.schema.clone();
        if !self.conditional_outputs.is_empty() {
            let schema = Arc::make_mut(&mut output);
            add_conditional(schema, &self.conditional_outputs, capabilities, None);
        }
        Some(output)
    }

    /// Register results by `O`'s serialization contract: an absent field is a
    /// skipped `Option<T>`, described as `T`.
    #[must_use]
    pub fn result<O: JsonSchema + 'static>(self) -> Self {
        self.output_schema(result_schema::<O>())
    }

    #[must_use]
    pub fn permission_resource(mut self, resource: ResourceId) -> Self {
        self.permission_resource = Some(resource);
        self
    }
}
