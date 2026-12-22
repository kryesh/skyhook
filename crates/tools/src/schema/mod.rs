//! How tool input and result schemas are generated from their types.

pub mod navigate;

use schemars::{
    JsonSchema,
    generate::SchemaSettings,
    transform::{RecursiveTransform, Transform},
};
use serde_json::{Map, Value};
use std::{
    any::TypeId,
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError},
};

/// The schema keyword declaring the value a result's absent member stands for, which a script
/// reads in its place; serialized, the member stays absent.
pub const ABSENT: &str = "x-skyhook-absent";

/// The empty value a result's member stands for when it is absent, declared on the member:
/// `#[schemars(transform = Absence::List)]` on a field.
#[derive(Clone, Copy)]
pub enum Absence {
    Text,
    List,
    Zero,
    False,
}

impl Transform for Absence {
    fn transform(&mut self, schema: &mut schemars::Schema) {
        let stands = match self {
            Self::Text => Value::from(""),
            Self::List => Value::Array(Vec::new()),
            Self::Zero => Value::from(0),
            Self::False => Value::Bool(false),
        };
        schema.insert(ABSENT.into(), stands);
    }
}

/// Typed arguments keep the deserialization contract: defaults and `Option`
/// fields remain omissible even when the output type would emit the same fields.
pub fn input_schema_for<I: JsonSchema + 'static>() -> Value {
    (*shared_input_schema::<I>()).clone()
}

/// The unmodified input schema shared by registrations of the same type.
pub fn shared_input_schema<I: JsonSchema + 'static>() -> Arc<Value> {
    static INPUTS: Schemas<Arc<Value>> = LazyLock::new(Mutex::default);
    generated::<I, _>(&INPUTS, input_settings)
}

/// How tool input schemas are generated: by the deserialization contract, each
/// description reflowed from its doc comment. A type that is also a result declares what
/// its absent members stand for only there.
pub fn input_settings() -> SchemaSettings {
    SchemaSettings::default()
        .for_deserialize()
        .with_transform(RecursiveTransform(reflow_description))
        .with_transform(RecursiveTransform(|schema: &mut schemars::Schema| {
            schema.remove(ABSENT);
        }))
}

/// A registration checks conditional fields against the declaration and shares
/// its normalized schema across all callers, including a connected root.
#[derive(Clone)]
pub struct ResultSchema {
    declared: Arc<Value>,
    normalized: Arc<OnceLock<Arc<Value>>>,
}

impl From<Value> for ResultSchema {
    fn from(schema: Value) -> Self {
        Self {
            declared: Arc::new(schema),
            normalized: Arc::default(),
        }
    }
}

impl ResultSchema {
    pub fn of<O: JsonSchema + 'static>() -> Self {
        static RESULTS: Schemas<ResultSchema> = LazyLock::new(Mutex::default);
        generated::<O, _>(&RESULTS, || {
            SchemaSettings::default()
                .for_serialize()
                .with_transform(RecursiveTransform(omit_null))
                .with_transform(RecursiveTransform(reflow_description))
        })
    }

    pub fn declared(&self) -> &Value {
        &self.declared
    }

    pub fn normalized(&self) -> &Arc<Value> {
        self.normalized
            .get_or_init(|| normalized(self.declared.clone()))
    }

    /// After checking conditional fields, an unshared declaration can normalize in place.
    pub fn into_normalized(self) -> Arc<Value> {
        self.normalized
            .get_or_init(|| normalized(self.declared))
            .clone()
    }
}

fn normalized(mut schema: Arc<Value>) -> Arc<Value> {
    normalize_result_schema(Arc::make_mut(&mut schema));
    schema
}

/// Results never reach providers, and a title names its type in tool descriptions.
pub fn normalize_result_schema(value: &mut Value) {
    strip_annotations(value, &["$schema", "format"]);
}

/// The unmodified result schema shared by calls returning the same type.
pub fn shared_result_schema<O: JsonSchema + 'static>() -> Arc<Value> {
    ResultSchema::of::<O>().declared
}

/// A doc comment's wrapped lines joined into the description a model reads.
pub fn reflow_description(schema: &mut schemars::Schema) {
    if let Some(serde_json::Value::String(description)) = schema.get_mut("description") {
        *description = skyhook_base::schema::reflow(description);
    }
}

type Schemas<S> = LazyLock<Mutex<HashMap<TypeId, S>>>;

/// Every registry declaring the type shares its schema for that contract.
fn generated<T: JsonSchema + 'static, S: Clone + From<Value>>(
    schemas: &Schemas<S>,
    settings: fn() -> SchemaSettings,
) -> S {
    let generated = || schemas.lock().unwrap_or_else(PoisonError::into_inner);
    let key = TypeId::of::<T>();
    if let Some(schema) = generated().get(&key) {
        return schema.clone();
    }
    let schema = settings().into_generator().into_root_schema_for::<T>();
    // Serialization puts keywords in schemars' canonical order, the order tools are offered in.
    let schema = serde_json::to_value(schema).expect("generated schemas serialize");
    let schema = S::from(schema);
    generated().entry(key).or_insert(schema).clone()
}

/// schemars gives every `Option` a null alternative, but a result omits `None`:
/// an optional property declares only the schema of its present value.
fn omit_null(schema: &mut schemars::Schema) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    let required = object.get("required").cloned().unwrap_or_default();
    let required = required.as_array().map(Vec::as_slice).unwrap_or_default();
    let Some(Value::Object(properties)) = object.get_mut("properties") else {
        return;
    };
    for (name, property) in properties {
        if required.iter().any(|required| required == name) {
            continue;
        }
        let Value::Object(property) = property else {
            continue;
        };
        if let Some(Value::Array(types)) = property.get_mut("type") {
            types.retain(|kind| kind != "null");
            if let [kind] = types.as_slice() {
                let kind = kind.clone();
                property.insert("type".to_owned(), kind);
            }
        } else if let Some(Value::Array(options)) = property.get("anyOf")
            && let [Value::Object(present), null] = options.as_slice()
            && null == &serde_json::json!({"type": "null"})
        {
            let mut present = present.clone();
            property.shift_remove("anyOf");
            present.append(property);
            *property = present;
        }
    }
}

/// Remove `annotations` from every subschema. `true` becomes `{}` because some provider-side
/// converters (including llama.cpp) only accept the object form; `false` stays, since internal
/// validation relies on closed-object flags.
pub fn strip_annotations(value: &mut Value, annotations: &[&str]) {
    for_each_subschema(value, &mut |schema| {
        if schema.as_bool() == Some(true) {
            *schema = Value::Object(Map::new());
        } else if let Some(object) = schema.as_object_mut() {
            for annotation in annotations {
                object.remove(*annotation);
            }
        }
    });
}

/// Visit `schema` and every nested schema node, never literal
/// default/enum/example payloads or property names.
pub fn for_each_subschema(schema: &mut Value, visit: &mut impl FnMut(&mut Value)) {
    visit(schema);
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    for (key, child) in object {
        match (key.as_str(), child) {
            (
                "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas"
                | "dependencies",
                Value::Object(children),
            ) => {
                for child in children.values_mut() {
                    for_each_subschema(child, visit);
                }
            }
            (
                "items"
                | "additionalItems"
                | "additionalProperties"
                | "unevaluatedItems"
                | "unevaluatedProperties"
                | "contains"
                | "propertyNames"
                | "not"
                | "if"
                | "then"
                | "else"
                | "contentSchema"
                | "allOf"
                | "anyOf"
                | "oneOf"
                | "prefixItems",
                child,
            ) => match child {
                Value::Array(children) => {
                    for child in children {
                        for_each_subschema(child, visit);
                    }
                }
                child => for_each_subschema(child, visit),
            },
            _ => {}
        }
    }
}
