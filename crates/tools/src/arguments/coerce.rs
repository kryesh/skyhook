//! Schema-guided repair of model tool arguments, such as `{"timeout": "30"}`
//! for an integer. Only lossless conversions to a type the destination
//! requires are tried, and a repair is kept only if the result validates.
use crate::schema::navigate::{MAX_DEPTH, Node, Resolver, accepts, declared_types, value_type};
use jsonschema::{JsonType, JsonTypeSet, Validator};
use serde::de::{self, Deserialize, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

/// 2^53: larger floats cannot be converted to integers exactly.
const MAX_EXACT_FLOAT_INTEGER: f64 = 9_007_199_254_740_992.0;

/// Try a repair without losing the original failure. JSON Schema accepts `3.0`
/// as an integer but typed tools do not. Only those numbers can need repair in
/// valid arguments; otherwise there is nothing to copy, walk or validate again.
pub(super) fn repair(
    schema: &Value,
    validator: &Validator,
    arguments: &Value,
    valid: bool,
) -> Option<Value> {
    if valid && !has_integral_float(arguments) {
        return None;
    }
    let mut repaired = arguments.clone();
    Walk::new(schema, valid).coerce_root(&mut repaired);
    validator.is_valid(&repaired).then_some(repaired)
}

fn has_integral_float(value: &Value) -> bool {
    match value {
        Value::Object(object) => object.values().any(has_integral_float),
        Value::Array(items) => items.iter().any(has_integral_float),
        Value::Number(number) if number.is_f64() => integer(number).is_some(),
        _ => false,
    }
}

fn integer(number: &Number) -> Option<i64> {
    let float = number.as_f64()?;
    (float.fract() == 0.0 && float.abs() < MAX_EXACT_FLOAT_INTEGER).then_some(float as i64)
}

struct Walk<'a> {
    resolver: Resolver<'a>,
    integral_only: bool,
}

impl<'a> Walk<'a> {
    fn new(root: &'a Value, integral_only: bool) -> Self {
        Self {
            resolver: Resolver::new(root),
            integral_only,
        }
    }

    fn coerce_root(&self, value: &mut Value) {
        self.coerce(self.resolver.root(), value, 0);
    }

    /// Convert `value` only when the schema's declared types reject it, then
    /// repair its contents. An untyped schema accepts anything as it is.
    fn coerce(&self, node: Node<'a>, value: &mut Value, depth: usize) {
        if let Some(kinds) = self.kinds(node, depth)
            && !accepts(kinds, value)
        {
            let conversion = |kind| {
                if self.integral_only && !(kind == JsonType::Integer && value.is_f64()) {
                    None
                } else {
                    convert(value, kind)
                }
            };
            match kinds.iter().find_map(conversion) {
                Some(converted) => *value = converted,
                None => return,
            }
        }
        self.descend(node, value, depth);
    }

    /// Follow `$ref`s within the nearest `$id` resource (or the named one),
    /// spending one step per node.
    fn resolve(&self, node: Node<'a>, depth: usize) -> Option<Node<'a>> {
        if depth > MAX_DEPTH || !self.resolver.spend() {
            return None;
        }
        self.resolver.resolve(node)
    }

    /// The types a node declares, from its own `type`, `const` or `enum`, else
    /// from its `anyOf`/`oneOf` alternatives. `None` means untyped.
    fn kinds(&self, node: Node<'a>, depth: usize) -> Option<JsonTypeSet> {
        let node = self.resolve(node, depth)?;
        let schema = node.schema;
        if let Some(kinds) = declared_types(schema) {
            return Some(kinds);
        }
        let values = schema
            .get("const")
            .into_iter()
            .chain(schema["enum"].as_array().into_iter().flatten());
        let mut kinds = values
            .map(value_type)
            .fold(JsonTypeSet::empty(), JsonTypeSet::insert);
        if kinds.is_empty() {
            // Any untyped alternative accepts every value.
            for branch in node.branches(["anyOf", "oneOf"]) {
                kinds = kinds.union(self.kinds(branch, depth + 1)?);
            }
        }
        (!kinds.is_empty()).then_some(kinds)
    }

    fn descend(&self, node: Node<'a>, value: &mut Value, depth: usize) {
        let Some(node) = self.resolve(node, depth) else {
            return;
        };
        match value {
            Value::Object(object) => {
                let additional = node
                    .schema
                    .get("additionalProperties")
                    .filter(|schema| schema.is_object())
                    .map(|schema| node.child(schema));
                for (key, property) in object {
                    if let Some(schema) = node.property(key).or(additional) {
                        self.coerce(schema, property, depth + 1);
                    }
                }
                for all in node.branches(["allOf"]) {
                    self.descend(all, value, depth + 1);
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter_mut().enumerate() {
                    let Some(schema) = node.item(index) else {
                        break;
                    };
                    self.coerce(schema, item, depth + 1);
                }
            }
            _ => {}
        }
        // Refine through the first alternative that accepts the value and
        // whose discriminators (`const`/`enum` properties) it does not contradict.
        if let Some(branch) = node.branches(["anyOf", "oneOf"]).find(|branch| {
            self.kinds(*branch, depth + 1)
                .is_none_or(|kinds| accepts(kinds, value))
                && !self.contradicts(*branch, value, depth + 1)
        }) {
            self.descend(branch, value, depth + 1);
        }
    }

    /// Whether an object property's value is excluded by the alternative's
    /// `const` or `enum` for that property.
    fn contradicts(&self, node: Node<'a>, value: &Value, depth: usize) -> bool {
        let (Some(node), Value::Object(object)) = (self.resolve(node, depth), value) else {
            return false;
        };
        let Some(properties) = node.schema.get("properties").and_then(Value::as_object) else {
            return false;
        };
        properties.iter().any(|(key, property)| {
            let (Some(actual), Some(property)) = (
                object.get(key),
                self.resolve(node.child(property), depth + 1),
            ) else {
                return false;
            };
            let schema = property.schema;
            schema
                .get("const")
                .is_some_and(|expected| expected != actual)
                || schema
                    .get("enum")
                    .and_then(Value::as_array)
                    .is_some_and(|allowed| !allowed.contains(actual))
        })
    }
}

fn convert(value: &Value, kind: JsonType) -> Option<Value> {
    match (value, kind) {
        (Value::String(text), JsonType::Integer) => {
            let text = text.trim();
            text.parse::<i64>()
                .map(Value::from)
                .or_else(|_| text.parse::<u64>().map(Value::from))
                .ok()
        }
        (Value::String(text), JsonType::Number) => {
            let number: Number = serde_json::from_str(text.trim()).ok()?;
            Some(Value::Number(number))
        }
        (Value::Number(number), JsonType::Integer) => integer(number).map(Value::from),
        (Value::String(text), JsonType::Boolean) => match text.trim() {
            "true" => Some(Value::Bool(true)),
            "false" => Some(Value::Bool(false)),
            _ => None,
        },
        (Value::String(text), JsonType::Null) => (text.trim() == "null").then_some(Value::Null),
        (Value::String(text), JsonType::Object) => container(text, '{'),
        (Value::String(text), JsonType::Array) => container(text, '['),
        // Only integers: a float's spelling (`1.10` → `1.1`) is not preserved.
        (Value::Number(number), JsonType::String) if number.is_i64() || number.is_u64() => {
            Some(Value::String(number.to_string()))
        }
        (Value::Bool(flag), JsonType::String) => Some(Value::String(flag.to_string())),
        _ => None,
    }
}

fn container(text: &str, opening: char) -> Option<Value> {
    let text = text.trim();
    if !text.starts_with(opening) {
        return None;
    }
    let Unique(value) = serde_json::from_str(text).ok()?;
    Some(value)
}

/// Decode like `Value`, but never let a later member replace an earlier one,
/// even in an object nested inside an array. A failed conversion is a non-repair.
struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(UniqueVisitor).map(Self)
    }
}

struct UniqueVisitor;

impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON with unique object keys")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut object: A) -> Result<Value, A::Error> {
        let mut values = Map::new();
        while let Some((key, Unique(value))) = object.next_entry()? {
            if values.insert(key, value).is_some() {
                return Err(de::Error::custom("duplicate object key"));
            }
        }
        Ok(Value::Object(values))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut array: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(Unique(value)) = array.next_element()? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arguments::{Author, admit_arguments, argument_validator};
    use serde_json::json;

    fn coerced(schema: Value, arguments: Value) -> Value {
        let validator = argument_validator(&schema).unwrap();
        Value::Object(admit_arguments(&schema, &validator, Author::Model, arguments).unwrap())
    }

    #[test]
    fn only_models_get_lossless_atomic_repairs() {
        let cases = [
            ("integer", json!("30"), Some(json!(30))),
            (
                "integer",
                json!(u64::MAX.to_string()),
                Some(json!(u64::MAX)),
            ),
            ("integer", json!(3.0), Some(json!(3))),
            ("integer", json!("1.5"), None),
            ("integer", json!(3.5), None),
            ("number", json!("0.5"), Some(json!(0.5))),
            ("number", json!(2.0), Some(json!(2.0))),
            ("boolean", json!("true"), Some(json!(true))),
            ("boolean", json!("yes"), None),
            ("null", json!("null"), Some(Value::Null)),
            ("string", json!(42), Some(json!("42"))),
            ("string", json!(false), Some(json!("false"))),
            ("string", json!(1.10), None),
            ("string", json!(1e20), None),
            ("object", json!(r#"{"a":1,"a":2}"#), None),
            ("array", json!(r#"[{"a":1,"\u0061":2}]"#), None),
            ("object", json!(r#"{"a":[{"x":true,"x":true}]}"#), None),
            (
                "array",
                json!(r#"[{"x":1},{"x":18446744073709551615}]"#),
                Some(json!([{"x":1},{"x":u64::MAX}])),
            ),
        ];
        for (kind, value, expected) in cases {
            let schema = json!({"type":"object", "properties":{
                "items":{"type":"array", "prefixItems":[{"type":"boolean"}], "items":{"type":kind}},
                "either":{"type":["integer","number"]}
            }});
            let validator = argument_validator(&schema).unwrap();
            for flag in [json!(true), json!("true"), json!("yes")] {
                let arguments = json!({"items":[flag, value], "either":4.0});
                let admit = |author, input| {
                    admit_arguments(&schema, &validator, author, input).map(Value::Object)
                };
                let strict = admit(Author::Program, arguments.clone());
                assert_eq!(strict.is_ok(), validator.is_valid(&arguments));
                if let Ok(strict) = &strict {
                    assert_eq!(strict, &arguments);
                }
                let model = admit(Author::Model, arguments.clone());
                if let Some(expected) = &expected
                    && flag != "yes"
                {
                    let repaired = model.unwrap();
                    assert_eq!(repaired, json!({"items":[true, expected], "either":4.0}));
                    assert_eq!(admit(Author::Program, repaired.clone()).unwrap(), repaired);
                    assert_eq!(admit(Author::Model, repaired.clone()).unwrap(), repaired);
                } else {
                    // Even if the first failure could be fixed, explain the original input.
                    assert_eq!(
                        model.unwrap_err().diagnostic(),
                        strict.unwrap_err().diagnostic(),
                        "{arguments}"
                    );
                }
            }
        }
    }

    #[test]
    fn nested_objects_arrays_refs_and_unions_are_followed() {
        let schema = json!({"type":"object",
            "properties":{
                "items":{"type":"array", "items":{"$ref":"#/$defs/Item"}},
                "opt":{"anyOf":[{"$ref":"#/$defs/Item"}, {"type":"null"}]},
                "json":{"type":"object", "properties":{"x":{"type":"integer"}}},
                "list":{"type":"array", "items":{"type":"integer"}},
                "mode":{"enum":[1, 2]}
            },
            "$defs":{"Item":{"type":"object", "properties":{"size":{"type":"integer"}}}}
        });
        let arguments = json!({
            "items":[{"size":"4"}, {"size":5}],
            "opt":{"size":"6"},
            "json":"{\"x\":\"8\"}",
            "list":"[9, \"10\"]",
            "mode":"2"
        });
        assert_eq!(
            coerced(schema, arguments),
            json!({"items":[{"size":4}, {"size":5}], "opt":{"size":6},
                "json":{"x":8}, "list":[9, 10], "mode":2})
        );
    }

    #[test]
    fn recursive_and_branching_schemas_are_bounded() {
        // Returns the step budget left once the walk terminates.
        let steps_left = |schema: &Value, mut value: Value| {
            let walk = Walk::new(schema, false);
            walk.coerce_root(&mut value);
            walk.resolver.steps_left()
        };
        let schema = json!({"anyOf":[{"$ref":"#"},{"$ref":"#"}]});
        assert!(steps_left(&schema, json!({"x":"1"})) > 0, "depth-bounded");
        let mut defs = serde_json::Map::new();
        for n in 0..40 {
            let next = format!("#/$defs/D{}", n + 1);
            defs.insert(
                format!("D{n}"),
                json!({"anyOf":[{"$ref":next},{"$ref":next}]}),
            );
        }
        defs.insert("D40".into(), json!({"type":"integer"}));
        let chain = json!({"$ref":"#/$defs/D0", "$defs":defs});
        assert_eq!(steps_left(&chain, json!("1")), 0);
        let looping = json!({"$ref":"#/$defs/Loop", "$defs":{"Loop":{"$ref":"#/$defs/Loop"}}});
        assert!(steps_left(&looping, json!({"x":"1"})) > 0, "depth-bounded");
    }

    #[test]
    fn only_types_the_destination_rejects_are_converted() {
        // `b` makes the arguments invalid, so a repair runs; `a` is accepted by
        // an untyped alternative and `s` by a string type, so neither changes.
        let schema = json!({"type":"object", "properties":{
            "a":{"anyOf":[{"type":"integer"}, {}]},
            "s":{"type":["string","integer"]},
            "b":{"type":"integer"}
        }});
        let accepted = json!({"a":"5", "s":"6", "b":7});
        assert_eq!(coerced(schema.clone(), accepted.clone()), accepted);
        assert_eq!(
            coerced(schema, json!({"a":"5", "s":"6", "b":"7"})),
            accepted
        );
        // A root's own properties are repaired alongside its alternatives.
        let schema = json!({"type":"object",
            "properties":{"n":{"type":"integer"}},
            "anyOf":[{"required":["n"]}, {"required":["m"]}]});
        assert_eq!(coerced(schema, json!({"n":"5"})), json!({"n":5}));
    }

    #[test]
    fn union_branches_contradicted_by_a_discriminator_are_skipped() {
        // `t` makes the arguments invalid, so a repair runs. `kind: "b"` rules
        // out branch a, and branch b does not type `n`, so `n` is untouched.
        let schema = json!({"type":"object",
        "properties":{"t":{"type":"integer"}},
        "anyOf":[
            {"properties":{"kind":{"const":"a"}, "n":{"type":"integer"}}},
            {"properties":{"kind":{"const":"b"}}}
        ]});
        assert_eq!(
            coerced(schema.clone(), json!({"kind":"b", "n":"5", "t":"1"})),
            json!({"kind":"b", "n":"5", "t":1})
        );
        assert_eq!(
            coerced(schema, json!({"kind":"a", "n":"5", "t":"1"})),
            json!({"kind":"a", "n":5, "t":1})
        );
    }
}
