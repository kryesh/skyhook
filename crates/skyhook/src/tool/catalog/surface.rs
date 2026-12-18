//! The specs a capability set sees: generated per agent from registered definitions.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, PoisonError},
};

use serde_json::Value;

use super::{
    Arguments, InvocationKind, RegisteredTool, ScriptBinding, ToolPlacement,
    envelope::{BACKGROUND, NAME, TARGET, background_schema, name_schema},
    schema::{add_conditional, normalize_result_schema, prepare_input, sanitize_schema_inner},
};
use crate::tool::ToolError;
use skyhook_display::config::delegation::Delegates;
use skyhook_display::tool::ToolDefinition;
use skyhook_display::tool::policy::{Capability, CapabilitySet};
use skyhook_tools::{
    arguments::{ArgumentValidator, Author, admit_arguments, argument_validator},
    error::AdmissionError,
};

#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub supports_background: bool,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// Structural validation uses the declared schema before provider sanitization.
    /// The registration then admits the typed call.
    pub(crate) validator: Arc<ArgumentValidator>,
    /// Handler result, without the background job alternative.
    pub result_schema: Option<Arc<Value>>,
    pub script_binding: ScriptBinding,
}

impl ToolSpec {
    /// Admit a call's arguments against the schema this agent was shown. Only
    /// model output is repaired first; host and script callers must match exactly.
    pub fn admit(
        &self,
        kind: InvocationKind,
        arguments: Value,
    ) -> Result<Arguments, AdmissionError> {
        let validator = (self.validator.get()).map_err(|reason| {
            AdmissionError::failed(format!(
                "the tool's input schema does not compile: {reason}"
            ))
        })?;
        let author = match kind {
            InvocationKind::Model => Author::Model,
            InvocationKind::Host | InvocationKind::Script => Author::Program,
        };
        admit_arguments(&self.input_schema, validator, author, arguments)
    }
}

/// Which agent a spec is generated for: root-only requirements bind only the root.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentLevel {
    Root,
    Child,
}

impl AgentLevel {
    pub(crate) fn of(agent: &skyhook_display::identity::AgentId) -> Self {
        if agent.depth() == 0 {
            Self::Root
        } else {
            Self::Child
        }
    }
}

/// Why an agent's surface leaves a tool out.
#[derive(Debug, thiserror::Error)]
pub enum Withheld {
    /// The agent's capabilities do not grant the tool, or leave its schema nothing to offer.
    #[error("the tool is not offered to this agent")]
    Withdrawn,
    /// The schema surfaced for the agent's capabilities does not compile: a form that
    /// breaks the registration's contract, which registration checks only for the
    /// capabilities it knows.
    #[error("the tool's input schema for this agent does not compile: {0}")]
    Invalid(String),
}

impl RegisteredTool {
    /// The spec an agent at `level` holding `capabilities` and offered `offer` for its
    /// children sees.
    pub fn spec(
        &self,
        capabilities: &CapabilitySet,
        offer: Option<&Delegates>,
        level: AgentLevel,
    ) -> Result<ToolSpec, Withheld> {
        let options = &self.options;
        let root_required = (level == AgentLevel::Root).then_some(&options.root_required);
        let granted = options
            .requirements()
            .chain(root_required.into_iter().flatten())
            .all(|capability| capabilities.contains(capability));
        if !granted {
            return Err(Withheld::Withdrawn);
        }
        let mut description = self.description.clone();
        let mut input_schema = (*self.input_schema).clone();
        if options.supports_name {
            input_schema["properties"][NAME] = name_schema();
        }
        if !add_conditional(
            &mut input_schema,
            &options.conditional_inputs,
            capabilities,
            offer,
        ) {
            return Err(Withheld::Withdrawn);
        }
        if let Some((capability, restrict)) = &options.restriction
            && !capabilities.contains(capability)
        {
            restrict(&mut input_schema, &mut description);
        }
        // Narrowing a handler's input (e.g. to inline writes) can replace it
        // entirely. Add the destination to the resulting schema.
        if let ToolPlacement::Workspace(target) = options.placement
            && capabilities.contains(&Capability::Targets)
        {
            input_schema["properties"][TARGET] = target.schema();
        }
        if options.supports_background {
            input_schema["properties"][BACKGROUND] = background_schema();
        }
        prepare_input(&mut input_schema, options.schema_origin);
        // Admission checks the schema as declared; only what providers see is sanitized.
        let validator = Arc::new(if self.compile_on_offer {
            ArgumentValidator::Compiled(
                argument_validator(&input_schema).map_err(Withheld::Invalid)?,
            )
        } else {
            ArgumentValidator::Deferred(input_schema.clone(), Default::default())
        });
        sanitize_schema_inner(&mut input_schema, options.schema_origin);
        // The stored native payload's schema; every presentation wraps it.
        let result_schema = options.output_schema.clone().map(|mut schema| {
            add_conditional(
                &mut schema,
                &options.conditional_outputs,
                capabilities,
                None,
            );
            normalize_result_schema(&mut schema);
            Arc::new(schema)
        });
        Ok(ToolSpec {
            supports_background: options.supports_background,
            name: self.name.clone(),
            description,
            input_schema,
            validator,
            result_schema,
            script_binding: options.script_binding,
        })
    }
}

#[derive(Default)]
pub struct ToolSurface {
    pub(super) tools: BTreeMap<String, ToolSpec>,
    /// Every other registered tool, with why it is left out.
    withheld: BTreeMap<String, Withheld>,
    /// What the model sees of `tools`, once asked for.
    pub(super) definitions: std::sync::OnceLock<Vec<Arc<ToolDefinition>>>,
}

impl ToolSurface {
    pub fn get(&self, name: &str) -> Option<&ToolSpec> {
        self.tools.get(name)
    }

    /// The offered specs, by name.
    pub fn specs(&self) -> impl Iterator<Item = &ToolSpec> {
        self.tools.values()
    }

    /// The spec a call to tool `name` is admitted against, or why the call fails.
    pub fn offered(&self, name: &str) -> Result<&ToolSpec, ToolError> {
        match (self.tools.get(name), self.withheld.get(name)) {
            (Some(spec), _) => Ok(spec),
            (None, Some(Withheld::Withdrawn)) => Err(ToolError::unavailable(name)),
            (None, Some(invalid)) => Err(ToolError::failed(format!("`{name}`: {invalid}"))),
            (None, None) => Err(ToolError::unknown_tool(name)),
        }
    }
}

pub(super) type CatalogTools = BTreeMap<String, Arc<RegisteredTool>>;

type Surfaces = HashMap<(CapabilitySet, Option<Arc<Delegates>>, AgentLevel), Arc<ToolSurface>>;

#[derive(Clone, Default)]
pub struct ToolRegistry {
    pub(super) tools: Arc<CatalogTools>,
    /// Surfaces generated so far; the tools never change, so neither do they.
    surfaces: Arc<Mutex<Surfaces>>,
}

impl ToolRegistry {
    /// Static requirements of every registration, including tools absent from a surface.
    pub fn required_capabilities(&self) -> impl Iterator<Item = &Capability> {
        self.tools.values().flat_map(|tool| {
            tool.options
                .requirements()
                .chain(&tool.options.root_required)
        })
    }

    pub(super) fn new(tools: CatalogTools) -> Self {
        Self {
            tools: Arc::new(tools),
            surfaces: Arc::default(),
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<RegisteredTool>> {
        self.tools.get(name).cloned()
    }

    /// Generate a surface for the receiving agent, holding `capabilities` and offered
    /// `offer` for its children, preserving root-only requirements. A tool whose schema
    /// does not compile is left out too; a call to it reports why.
    #[must_use]
    pub fn surface_for_agent(
        &self,
        capabilities: &CapabilitySet,
        offer: Option<&Arc<Delegates>>,
        agent: &skyhook_display::identity::AgentId,
    ) -> Arc<ToolSurface> {
        let key = (capabilities.clone(), offer.cloned(), AgentLevel::of(agent));
        let mut surfaces = self.surfaces.lock().unwrap_or_else(PoisonError::into_inner);
        let surface = surfaces
            .entry(key)
            .or_insert_with_key(|(capabilities, offer, level)| {
                let mut surface = ToolSurface::default();
                for (name, tool) in self.tools.iter() {
                    match tool.spec(capabilities, offer.as_deref(), *level) {
                        Ok(spec) => drop(surface.tools.insert(name.clone(), spec)),
                        Err(withheld) => drop(surface.withheld.insert(name.clone(), withheld)),
                    }
                }
                Arc::new(surface)
            });
        surface.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;
    use crate::tool::catalog::{ToolOptions, ToolRegistryBuilder};

    impl ToolSurface {
        /// Every registered tool, with its spec or why it is withheld.
        pub(crate) fn every(&self) -> impl Iterator<Item = (&str, Result<&ToolSpec, &Withheld>)> {
            let offered = (self.tools.iter()).map(|(name, spec)| (name.as_str(), Ok(spec)));
            offered.chain((self.withheld.iter()).map(|(name, why)| (name.as_str(), Err(why))))
        }
    }

    /// A computed property may not compile: the surface tells that apart from a
    /// withdrawal.
    #[test]
    fn uncompilable_computed_schemas_are_withheld() {
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct Empty {}
        let mut builder = ToolRegistryBuilder::default();
        builder
            .register::<Empty>(
                "property",
                "Capability-gated property",
                ToolOptions::default().computed_input("extra", |_, _| {
                    Some(serde_json::json!({"type": "string", "pattern": "("}))
                }),
                |_| unreachable!(),
            )
            .unwrap();
        let registry = builder.build();
        assert_matches!(
            (registry.get("property").unwrap()).spec(
                &CapabilitySet::empty(),
                None,
                AgentLevel::Root
            ),
            Err(Withheld::Invalid(_))
        );
    }
}
