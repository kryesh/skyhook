//! Registration: typed admission and the catalog builder.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;
use skyhook_tools::schema::shared_input_schema;

use super::{
    Admitted, Arguments, RegisteredTool, RegistryError, ToolOptions, ToolPlacement,
    envelope::{NAME, TARGET},
    options::SchemaOrigin,
    schema::{check_conditional, validate_name, validate_schema},
    surface::{CatalogTools, ToolRegistry},
};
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
        if let Some(name) = registry.tools.keys().find(|name| self.contains_name(name)) {
            return Err(RegistryError::Duplicate(name.clone()));
        }
        self.tools.extend(
            registry
                .tools
                .iter()
                .map(|(name, tool)| (name.clone(), tool.clone())),
        );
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
        self.register_at(name, description, options, move |input, _| admit(input))
    }

    pub(crate) fn register_at<I: DeserializeOwned + JsonSchema + 'static>(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        options: ToolOptions,
        admit: impl Fn(I, &ExecutionLocation) -> Result<Admitted, AdmissionError>
        + Send
        + Sync
        + 'static,
    ) -> Result<&mut Self, RegistryError> {
        let schema = shared_input_schema::<I>();
        let typed = schema.clone();
        let admit = move |arguments: &Arguments, location: &ExecutionLocation| {
            admit(deserialize_arguments::<I>(&typed, arguments)?, location)
        };
        self.register_schema(name, description, schema, options, admit)
    }

    /// Register a tool described by `input_schema`, whose arguments `admit` admits,
    /// before authorization, at the location the call runs at.
    pub fn register_schema(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: impl Into<Arc<Value>>,
        mut options: ToolOptions,
        admit: impl Fn(&Arguments, &ExecutionLocation) -> Result<Admitted, AdmissionError>
        + Send
        + Sync
        + 'static,
    ) -> Result<&mut Self, RegistryError> {
        let input_schema = input_schema.into();
        validate_schema(&input_schema, options.schema_origin)?;
        // Fixed native inputs, including the standard target argument, are
        // known to compile; validate other inputs as offered to each agent.
        let compile_on_offer = options.schema_origin == SchemaOrigin::External
            || !options.conditional_inputs.is_empty()
            || options.restriction.is_some();
        if matches!(options.placement, ToolPlacement::Workspace(_))
            && input_schema["properties"].get(TARGET).is_some()
        {
            return Err(RegistryError::ReservedTarget);
        }
        let name = name.into();
        validate_name(&name)?;
        check_conditional(&input_schema, &options.conditional_inputs, "input")?;
        let output_schema = options.prepare_output()?;
        if options.supports_name && input_schema["properties"].get(NAME).is_some() {
            return Err(RegistryError::Schema(
                "named tools reserve the name argument for job metadata".to_owned(),
            ));
        }
        if self.contains_name(&name) {
            return Err(RegistryError::Duplicate(name));
        }
        self.tools.insert(
            name.clone(),
            Arc::new(RegisteredTool {
                name,
                description: description.into(),
                input_schema,
                output_schema,
                compile_on_offer,
                options,
                admit: Box::new(admit),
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
    use serde_json::json;
    use skyhook_display::tool::policy::{Capability, CapabilitySet};

    #[derive(serde::Deserialize, JsonSchema)]
    struct Empty {}

    /// One typed registration, inspected but never run.
    fn tool<I: DeserializeOwned + JsonSchema + 'static>(
        options: ToolOptions,
    ) -> Result<Arc<RegisteredTool>, RegistryError> {
        let mut builder = ToolRegistryBuilder::default();
        builder.register::<I>("test", "", options, |_| unreachable!())?;
        Ok(builder.build().get("test").unwrap())
    }

    #[test]
    fn duplicate_extension_preserves_the_original_registry() {
        let mut builder = ToolRegistryBuilder::default();
        let mut other = ToolRegistryBuilder::default();
        let admit =
            |_: Empty| -> Result<Admitted, AdmissionError> { unreachable!("registration only") };
        builder
            .register("b", "original", ToolOptions::default().background(), admit)
            .unwrap();
        for name in ["a", "b"] {
            other
                .register(name, "incoming", ToolOptions::default(), admit)
                .unwrap();
        }
        assert!(
            matches!(builder.extend(&other.build()), Err(RegistryError::Duplicate(name)) if name == "b")
        );
        let registry = builder.build();
        assert!(registry.get("b").unwrap().supports_background());
        assert!(registry.get("a").is_none());
    }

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
        let tool = tool::<Input>(ToolOptions::default().result::<Output>()).unwrap();
        let spec = tool
            .spec(&CapabilitySet::default(), None, AgentLevel::Root)
            .unwrap();

        let input = jsonschema::validator_for(&spec.input_schema).unwrap();
        assert!(input.is_valid(&json!({})));
        assert!(input.is_valid(&json!({"optional": null})));

        let schema = spec.result_schema.unwrap();
        let required = schema["required"].as_array().unwrap();
        for field in ["emitted", "defaulted", "choice"] {
            assert!(required.contains(&Value::String(field.into())), "{schema}");
        }
        assert!(!required.contains(&Value::String("skipped".into())));
        assert_eq!(schema["properties"]["skipped"], json!({"type": "string"}));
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
        assert!(!output.is_valid(&json!({
            "defaulted": false, "choice": {"kind": "empty"}
        })));
    }

    #[test]
    fn handwritten_results_keep_the_same_normalized_schema() {
        use crate::tool::catalog::{ResultDocs, definitions};
        use skyhook_display::identity::{AgentId, SessionId};

        let root = AgentId::root(SessionId::from_bytes([1; 16]));
        let manual = "Read.\n\nResult: the saved text.";
        let options = ToolOptions::default().result_docs(ResultDocs::Described);
        let mut shared = None;
        for (options, description, expected) in [
            (options, manual, manual),
            (
                ToolOptions::default(),
                "Read.",
                "Read.\n\nResult: `JobView<string>`",
            ),
        ] {
            let mut builder = ToolRegistryBuilder::default();
            let options = options.result::<String>();
            builder
                .register::<Empty>("read", description, options, |_| unreachable!())
                .unwrap();
            let surface = builder
                .build()
                .surface_for_agent(&CapabilitySet::default(), None, &root);
            let spec = surface.get("read").unwrap();
            let schema = spec.result_schema.as_ref().unwrap();
            let first = shared.get_or_insert_with(|| schema.clone());
            assert!(Arc::ptr_eq(first, schema));
            assert_eq!(schema["type"], "string");
            assert!(schema.get("$schema").is_none());
            assert_eq!(definitions(&surface)[0].description, expected);
        }
    }

    #[test]
    fn conditional_outputs_must_name_objects_before_and_after_normalization() {
        let schema = crate::tool::catalog::ResultSchema::from(json!({
            "properties": {"payload": true}, "format": {}
        }));
        let options = || ToolOptions::default().output_schema(schema.clone());
        tool::<Empty>(options()).unwrap();
        for pointer in ["/properties/payload", "/format"] {
            let conditional =
                options().conditional_output(pointer, "extra", Capability::Targets, json!({}));
            assert!(matches!(
                tool::<Empty>(conditional),
                Err(RegistryError::Schema(_))
            ));
        }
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
        let nested = |pointer: &str| {
            let extra = json!({"type": "boolean"});
            tool::<Input>(ToolOptions::default().conditional_nested_input(
                pointer,
                "extra",
                Capability::Targets,
                extra,
            ))
        };
        assert!(matches!(
            nested("/$defs/Missing"),
            Err(RegistryError::Schema(_))
        ));
        let tool = nested("/$defs/Inner").unwrap();
        let extra = |capabilities: &CapabilitySet| {
            let spec = tool.spec(capabilities, None, AgentLevel::Root).unwrap();
            spec.input_schema
                .pointer("/$defs/Inner/properties/extra")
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
        let options = ToolOptions::default().computed_input("operation", |_, _| {
            Some(json!({"oneOf":[
                {"type":"object", "properties":{
                    "value":{"type":"string"}, "action":{"const":"record"}
                }, "required":["value","action"]},
                {"type":"object", "properties":{
                    "value":{"type":"string"}, "mode":{"enum":["x"]}
                }}
            ]}))
        });
        let tool = tool::<Input>(options).unwrap();
        let spec = tool
            .spec(&CapabilitySet::default(), None, AgentLevel::Root)
            .unwrap();
        fn keys(variant: &Value) -> Vec<&String> {
            variant["properties"].as_object().unwrap().keys().collect()
        }
        let variants = spec.input_schema["$defs"]["Auth"]["oneOf"]
            .as_array()
            .unwrap();
        let key = variants
            .iter()
            .find(|variant| variant["properties"]["kind"]["const"] == "key")
            .unwrap();
        assert_eq!(keys(key), ["kind", "path"]);
        let computed = &spec.input_schema["properties"]["operation"]["oneOf"];
        assert_eq!(keys(&computed[0]), ["action", "value"]);
        assert_eq!(keys(&computed[1]), ["mode", "value"]);
    }
}
