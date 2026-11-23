//! Registration: typed admission and the catalog builder.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;
use skyhook_tools::schema::input_schema_for;

use super::{
    Admitted, Arguments, RegisteredTool, RegistryError, ToolOptions, ToolPlacement,
    envelope::{NAME, TARGET, name_schema},
    options::SchemaOrigin,
    schema::{
        add_conditional, check_conditional, tags_first, validate_name, validate_output_schema,
        validate_schema,
    },
    surface::{CatalogTools, Compiled, GeneratedToolDefinition, OutputSchema, ToolRegistry},
};
use skyhook_display::tool::policy::{Capability, CapabilitySet};
use skyhook_tools::target::ExecutionLocation;
use skyhook_tools::{arguments::deserialize_arguments, error::AdmissionError};

#[derive(Default)]
pub struct ToolRegistryBuilder {
    pub(super) tools: CatalogTools,
}

impl ToolRegistryBuilder {
    /// Check names already claimed by builtin or host-supplied tools.
    pub fn contains_name(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn extend(&mut self, registry: &ToolRegistry) -> Result<&mut Self, RegistryError> {
        for (name, tool) in registry.tools.iter() {
            if self.tools.insert(name.clone(), tool.clone()).is_some() {
                return Err(RegistryError::Duplicate(name.clone()));
            }
        }
        Ok(self)
    }

    /// Register a tool whose typed input `I` admits into its call: `admit` refuses,
    /// before authorization, arguments the schema accepts but the call cannot hold,
    /// such as a combination of fields. Its schema compiles at its first call: a test
    /// compiles every built-in's.
    pub fn register<I: DeserializeOwned + JsonSchema + 'static>(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        options: ToolOptions,
        admit: impl Fn(I) -> Result<Admitted, AdmissionError> + Send + Sync + 'static,
    ) -> Result<&mut Self, RegistryError> {
        let schema = input_schema_for::<I>();
        let typed = schema.clone();
        let admit = move |arguments: &Arguments, _: &ExecutionLocation| {
            admit(deserialize_arguments::<I>(&typed, arguments)?)
        };
        self.register_schema(name, description, schema, options, admit)
    }

    /// Register a tool described by `input_schema`, whose arguments `admit` admits,
    /// before authorization, at the location the call runs at.
    pub fn register_schema(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
        mut options: ToolOptions,
        admit: impl Fn(&Arguments, &ExecutionLocation) -> Result<Admitted, AdmissionError>
        + Send
        + Sync
        + 'static,
    ) -> Result<&mut Self, RegistryError> {
        let all: CapabilitySet = Capability::ALL.into_iter().collect();
        // Only a typed schema with nothing computed into it is known to compile.
        let fixed = options.conditional_inputs.is_empty();
        let compiled = match (fixed, options.schema_origin) {
            (true, SchemaOrigin::Native) => Compiled::OnFirstUse,
            _ => Compiled::AsOffered,
        };
        let typed = match options.schema_origin {
            SchemaOrigin::Native => Compiled::OnFirstUse,
            SchemaOrigin::External => Compiled::AsOffered,
        };
        validate_schema(&input_schema, typed)?;
        if options.execution.placement == ToolPlacement::TargetedWorkspace {
            if input_schema["properties"].get(TARGET).is_some() {
                return Err(RegistryError::ReservedTarget);
            }
            options = options.conditional_input(
                TARGET,
                Capability::Targets,
                skyhook_config::target::TargetRef::schema(),
            );
        }
        let name = name.into();
        validate_name(&name)?;
        check_conditional(&input_schema, &options.conditional_inputs, "input")?;
        let ToolOptions {
            execution,
            supports_background,
            schema_origin,
            script_binding,
            required,
            root_required,
            conditional_inputs,
            conditional_outputs,
            output_schema,
        } = options;
        let output_schema = match output_schema {
            Some(base) if !conditional_outputs.is_empty() => {
                check_conditional(&base.generate(&all), &conditional_outputs, "output")?;
                Some(OutputSchema::Generated(Arc::new(move |capabilities| {
                    let mut schema = base.generate(capabilities);
                    add_conditional(&mut schema, &conditional_outputs, capabilities);
                    schema
                })))
            }
            output_schema => output_schema,
        };
        // Output roots do not vary with capabilities; validate the full one once.
        if let Some(schema) = &output_schema {
            validate_output_schema(&schema.generate(&all))?;
        }
        let supports_name = execution.supports_name;
        if supports_name && input_schema["properties"].get(NAME).is_some() {
            return Err(RegistryError::Schema(
                "named tools reserve the name argument for job metadata".to_owned(),
            ));
        }
        let schema = move |capabilities: &CapabilitySet| {
            let mut schema = input_schema.clone();
            if supports_name {
                super::schema::add_schema_property(&mut schema, NAME, name_schema());
            }
            if !add_conditional(&mut schema, &conditional_inputs, capabilities) {
                return None;
            }
            tags_first(&mut schema);
            Some(schema)
        };
        let definition = GeneratedToolDefinition {
            name,
            description: description.into(),
            input_schema: Arc::new(schema),
            output_schema,
            script_binding,
            supports_background,
            schema_origin,
            compiled,
            required,
            root_required,
        };
        if self.tools.contains_key(&definition.name) {
            return Err(RegistryError::Duplicate(definition.name));
        }
        self.tools.insert(
            definition.name.clone(),
            Arc::new(RegisteredTool {
                definition,
                execution,
                admit: Arc::new(admit),
            }),
        );
        Ok(self)
    }

    pub fn build(self) -> ToolRegistry {
        ToolRegistry::new(self.tools)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::catalog::AgentLevel;
    use serde::Serialize;

    #[derive(serde::Deserialize, JsonSchema)]
    struct Empty {}

    /// Inputs follow the deserialization contract and results the serialization
    /// one: an always-emitted `Option` is required and nullable, a skipped one is
    /// optional, and every value the type serializes validates.
    #[test]
    fn typed_schemas_use_their_respective_serde_contracts() {
        #[derive(serde::Deserialize, JsonSchema)]
        struct Input {
            #[serde(default, rename = "defaulted")]
            _defaulted: bool,
            #[serde(rename = "optional")]
            _optional: Option<String>,
        }
        #[derive(Serialize, JsonSchema)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum Choice {
            Empty,
            Value { value: Option<u64> },
        }
        #[derive(Serialize, JsonSchema)]
        struct Output {
            emitted: Option<String>,
            #[serde(default)]
            defaulted: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            skipped: Option<String>,
            choice: Choice,
        }
        let mut builder = ToolRegistryBuilder::default();
        builder
            .register::<Input>(
                "contracts",
                "serde contracts",
                ToolOptions::default().result::<Output>(),
                crate::tests::serving::<Input, Output, _>(|_, _| async {
                    unreachable!("schema-only fixture")
                }),
            )
            .unwrap();
        let tool = builder.build().get("contracts").unwrap();
        let spec = tool
            .spec(&CapabilitySet::default(), AgentLevel::Root)
            .unwrap();

        let input = jsonschema::validator_for(&spec.input_schema).unwrap();
        assert!(input.is_valid(&serde_json::json!({})));
        assert!(input.is_valid(&serde_json::json!({"optional": null})));

        let schema = spec.result_schema.unwrap();
        let required = schema["required"].as_array().unwrap();
        for field in ["emitted", "defaulted", "choice"] {
            assert!(required.contains(&Value::String(field.into())), "{schema}");
        }
        assert!(!required.contains(&Value::String("skipped".into())));
        assert_eq!(
            schema["properties"]["skipped"],
            serde_json::json!({"type": "string"})
        );
        let output = jsonschema::validator_for(&schema).unwrap();
        for value in [
            Output {
                emitted: None,
                defaulted: false,
                skipped: None,
                choice: Choice::Empty,
            },
            Output {
                emitted: Some("present".into()),
                defaulted: true,
                skipped: Some("present".into()),
                choice: Choice::Value { value: None },
            },
        ] {
            let value = serde_json::to_value(value).unwrap();
            assert!(output.is_valid(&value), "{value} rejected by {schema}");
        }
        assert!(!output.is_valid(&serde_json::json!({
            "defaulted": false, "choice": {"kind": "empty"}
        })));
    }

    #[test]
    fn conditional_nested_inputs_follow_capabilities_and_must_name_objects() {
        #[derive(serde::Deserialize, JsonSchema)]
        struct Inner {
            #[serde(rename = "value")]
            _value: String,
        }
        #[derive(serde::Deserialize, JsonSchema)]
        struct Input {
            #[serde(rename = "inner")]
            _inner: Inner,
        }
        let options = |pointer: &str| {
            let extra = serde_json::json!({"type": "boolean"});
            ToolOptions::default().conditional_nested_input(
                pointer,
                "extra",
                Capability::Targets,
                extra,
            )
        };
        let mut builder = ToolRegistryBuilder::default();
        let handler = |_, _: Input| async { Ok(String::new()) };
        builder
            .register::<Input>(
                "nested",
                "Nested input",
                options("/$defs/Inner").result::<String>(),
                crate::tests::serving(handler),
            )
            .unwrap();
        let missing = options("/$defs/Missing");
        assert!(
            builder
                .register::<Input>(
                    "bad",
                    "Bad",
                    missing.result::<String>(),
                    crate::tests::serving(handler)
                )
                .is_err()
        );
        let registry = builder.build();
        let extra = |capabilities: &CapabilitySet| {
            let spec = registry
                .get("nested")
                .unwrap()
                .spec(capabilities, AgentLevel::Root);
            spec.unwrap().input_schema["$defs"]["Inner"]["properties"]
                .get("extra")
                .is_some()
        };
        let mut capabilities = CapabilitySet::default();
        assert!(!extra(&capabilities));
        capabilities.insert(Capability::Targets);
        assert!(extra(&capabilities));
    }

    /// schemars lists an internally tagged variant's fields before its tag; the
    /// registered schema leads with the tag so a schema-constrained decoder can
    /// still choose that variant after writing the tag.
    #[test]
    fn registered_schemas_lead_tagged_variants_with_their_tag() {
        #[derive(serde::Deserialize, JsonSchema)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum Auth {
            Agent,
            Key {
                #[serde(rename = "path")]
                _path: String,
            },
        }
        #[derive(serde::Deserialize, JsonSchema)]
        struct Input {
            #[serde(rename = "auth")]
            _auth: Auth,
        }
        let mut builder = ToolRegistryBuilder::default();
        let handler = |_, _: Input| async { Ok(String::new()) };
        let options = ToolOptions::default();
        builder
            .register::<Input>(
                "tagged",
                "Tagged",
                options.result::<String>(),
                crate::tests::serving(handler),
            )
            .unwrap();
        builder
            .register::<Empty>(
                "computed",
                "Computed tagged input",
                ToolOptions::default()
                    .computed_input("operation", |_| {
                        Some(serde_json::json!({
                            "oneOf":[{"type":"object","properties":{
                                "value":{"type":"string"},"action":{"const":"record"}
                            },"required":["value","action"]},{"type":"object","properties":{
                                "value":{"type":"string"},"mode":{"enum":["x"]}
                            }}]
                        }))
                    })
                    .result::<String>(),
                crate::tests::serving(|_, _| async { Ok(String::new()) }),
            )
            .unwrap();
        let registry = builder.build();
        let spec = |name| {
            registry
                .get(name)
                .unwrap()
                .spec(&CapabilitySet::default(), AgentLevel::Root)
                .unwrap()
        };
        let variants = spec("tagged").input_schema["$defs"]["Auth"]["oneOf"]
            .as_array()
            .unwrap()
            .clone();
        let key = variants
            .iter()
            .find(|variant| variant["properties"]["kind"]["const"] == "key")
            .unwrap();
        let keys: Vec<_> = key["properties"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["kind", "path"]);
        let computed = spec("computed").input_schema["properties"]["operation"]["oneOf"].clone();
        let keys = |variant: usize| -> Vec<String> {
            computed[variant]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        };
        assert_eq!(keys(0), ["action", "value"]);
        assert_eq!(keys(1), ["mode", "value"]);
    }
}
