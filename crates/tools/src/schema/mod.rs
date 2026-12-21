//! How tool input and result schemas are generated from their types.

pub mod navigate;

use schemars::{
    JsonSchema,
    generate::SchemaSettings,
    transform::{RecursiveTransform, Transform},
};
use serde_json::Value;
use std::sync::Arc;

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
    generated::<I>(Contract::Input, || {
        input_settings()
            .into_generator()
            .into_root_schema_for::<I>()
    })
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

/// Results are described by their serialization contract.
pub fn result_schema<O: JsonSchema + 'static>() -> Value {
    let schema = generated::<O>(Contract::Result, || {
        SchemaSettings::default()
            .for_serialize()
            .with_transform(RecursiveTransform(omit_null))
            .with_transform(RecursiveTransform(reflow_description))
            .into_generator()
            .into_root_schema_for::<O>()
    });
    (*schema).clone()
}

/// A doc comment's wrapped lines joined into the description a model reads.
pub fn reflow_description(schema: &mut schemars::Schema) {
    if let Some(serde_json::Value::String(description)) = schema.get_mut("description") {
        *description = skyhook_base::schema::reflow(description);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Contract {
    Input,
    Result,
}

/// `T`'s schema under `contract`, generated once per process: every registry
/// declaring the type shares it.
fn generated<T: 'static>(
    contract: Contract,
    generate: impl FnOnce() -> schemars::Schema,
) -> Arc<Value> {
    use std::{
        any::TypeId,
        collections::HashMap,
        sync::{LazyLock, Mutex, PoisonError},
    };
    type Schemas = HashMap<(TypeId, Contract), Arc<Value>>;
    static GENERATED: LazyLock<Mutex<Schemas>> = LazyLock::new(Mutex::default);
    let generated = || GENERATED.lock().unwrap_or_else(PoisonError::into_inner);
    let key = (TypeId::of::<T>(), contract);
    if let Some(schema) = generated().get(&key) {
        return schema.clone();
    }
    let schema = Arc::new(schema_value(generate()));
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

/// Serialized rather than unwrapped: serialization puts keywords in schemars'
/// canonical order, the order tools are offered in.
fn schema_value(schema: schemars::Schema) -> Value {
    serde_json::to_value(schema).expect("generated schemas serialize")
}
