//! Schema annotations on tool results and the job views scripts read.
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};

use jsonschema::{JsonType, JsonTypeSet};
use serde_json::Value;

use super::{FieldPointer, FieldPresentation, PREVIEW, Presented, pointer::FieldPath};
use crate::schema::{
    ABSENT,
    navigate::{Node, Resolver, accepts, declared_types},
};

/// Project a job view for a script. Its result already carries the producer's and
/// result schema's presentations. Apply the view's own and fill absent members
/// according to both schemas, returning the values omitted members stand for.
pub fn project_view(
    value: &mut Value,
    presented: &mut Presented,
    view: &Value,
    result: Option<&Value>,
) -> BTreeMap<FieldPointer, Value> {
    let root = FieldPointer::root();
    annotate(value, &root, view, presented, None);
    let mut absent = BTreeMap::new();
    let path = FieldPath::Base(&root);
    if let (Some(schema), Some(result)) = (result, value.get_mut("result")) {
        ApplicableSchemas::root(schema, result, Branches::Unique).fill_absent(
            result,
            &FieldPath::Property(&path, "result"),
            &mut absent,
        );
    }
    ApplicableSchemas::root(view, value, Branches::Unique).fill_absent(value, &path, &mut absent);
    absent
}

/// The projection of a successful, settled job. The view treats its result as
/// opaque, so the session can project the envelope once for all delegated reads.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct SettledView {
    pub value: Value,
    pub presented: BTreeMap<FieldPointer, FieldPresentation>,
    pub absent: BTreeMap<FieldPointer, Value>,
}

impl SettledView {
    pub fn new(view: &Value) -> Self {
        // Keep the result's place in the object's key order.
        let mut value = serde_json::json!({"result": null});
        let mut presented = Presented::new();
        let absent = project_view(&mut value, &mut presented, view, None);
        Self::from_fields(value, presented, absent)
    }

    fn from_fields(
        value: Value,
        presented: Presented,
        absent: BTreeMap<FieldPointer, Value>,
    ) -> Self {
        Self {
            value,
            presented: presented
                .fields()
                .map(|(field, shown)| (field.clone(), shown))
                .collect(),
            absent,
        }
    }

    pub fn project(&self, mut result: Value, schema: &Value) -> Self {
        let mut presented = Presented::new();
        let field = FieldPointer::result();
        annotate(&result, &field, schema, &mut presented, None);
        presented.extend(self.presented.clone());
        let mut absent = self.absent.clone();
        ApplicableSchemas::root(schema, &result, Branches::Unique).fill_absent(
            &mut result,
            &FieldPath::Base(&field),
            &mut absent,
        );
        let mut value = self.value.clone();
        value["result"] = result;
        Self::from_fields(value, presented, absent)
    }
}

/// Apply the schema annotations in one walk, including those inside a complete
/// field (a script can extract them). Only finalization needs JSON candidates.
pub fn annotate(
    value: &Value,
    field: &FieldPointer,
    schema: &Value,
    presented: &mut Presented,
    mut candidates: Option<&mut BTreeSet<FieldPointer>>,
) {
    let branches = Branches::Matching {
        candidates: candidates.is_some(),
    };
    ApplicableSchemas::root(schema, value, branches).annotate(
        value,
        &FieldPath::Base(field),
        presented,
        &mut candidates,
    );
}

/// Which `anyOf`/`oneOf` branches apply to a value.
#[derive(Clone, Copy)]
enum Branches {
    /// Every branch the value may match: annotations hold wherever any may apply.
    Matching { candidates: bool },
    /// The branch only when it is the one the value matches.
    Unique,
}

/// Retain only the annotations and child declarations of the expanded schemas.
/// A single set of declarations, even through a reference, needs no spill vector.
struct ApplicableSchemas<'a> {
    root: &'a Value,
    branches: Branches,
    first: Option<Node<'a>>,
    more: Vec<Node<'a>>,
    presentation: Option<FieldPresentation>,
    json: bool,
    by_value: bool,
}

impl<'a> ApplicableSchemas<'a> {
    fn root(root: &'a Value, value: &Value, branches: Branches) -> Self {
        Self::new(root, branches, [Node::root(root)], value)
    }

    fn new(
        root: &'a Value,
        branches: Branches,
        schemas: impl IntoIterator<Item = Node<'a>>,
        value: &Value,
    ) -> Self {
        let resolver = Resolver::new(root);
        let mut applicable = Self {
            root,
            branches,
            first: None,
            more: Vec::new(),
            presentation: None,
            json: false,
            by_value: false,
        };
        let mut refs = Vec::new();
        for schema in schemas {
            applicable.expand(&resolver, schema, value, &mut refs);
        }
        applicable
    }

    /// Fill only provably declared members. A member that stands for a value
    /// stays absent; record that value under the member's pointer instead.
    fn fill_absent(
        &self,
        value: &mut Value,
        path: &FieldPath<'_>,
        standing: &mut BTreeMap<FieldPointer, Value>,
    ) {
        match value {
            Value::Object(map) => {
                for key in self.declared() {
                    let field = FieldPath::Property(path, key);
                    if let Some(child) = map.get_mut(key) {
                        if child.is_object() || child.is_array() {
                            self.member(key, child).fill_absent(child, &field, standing);
                        }
                    } else if let Some(stands) =
                        self.property(key).find_map(|node| node.schema.get(ABSENT))
                    {
                        standing.insert(field.pointer(), stands.clone());
                    } else {
                        map.insert(key.clone(), Value::Null);
                    }
                }
            }
            Value::Array(items) => {
                self.items(items.iter_mut(), |index, child, schemas| {
                    schemas.fill_absent(child, &FieldPath::Index(path, index), standing);
                });
            }
            _ => {}
        }
    }

    fn annotate(
        &self,
        value: &Value,
        path: &FieldPath<'_>,
        presented: &mut Presented,
        candidates: &mut Option<&mut BTreeSet<FieldPointer>>,
    ) {
        if let Some(shown) = self.presentation
            && (shown == FieldPresentation::Complete || value.is_string())
        {
            presented.insert(path.pointer(), shown);
        }
        match value {
            Value::String(_) => {
                if let Some(candidates) = candidates
                    && self.json
                {
                    candidates.insert(path.pointer());
                }
            }
            Value::Object(map) => {
                for key in self.declared() {
                    if let Some(child) = map.get(key) {
                        let field = FieldPath::Property(path, key);
                        self.member(key, child)
                            .annotate(child, &field, presented, candidates);
                    }
                }
            }
            Value::Array(items) => {
                self.items(items.iter(), |index, child, schemas| {
                    let field = FieldPath::Index(path, index);
                    schemas.annotate(child, &field, presented, candidates);
                });
            }
            _ => {}
        }
    }

    fn member(&self, key: &str, value: &Value) -> Self {
        Self::new(self.root, self.branches, self.property(key), value)
    }

    // Follow schema references and applicable enum/union branches without making a
    // blanket rule for similarly named fields in other variants.
    fn expand(
        &mut self,
        resolver: &Resolver<'a>,
        node: Node<'a>,
        value: &Value,
        refs: &mut Vec<Node<'a>>,
    ) {
        // A partial result may omit required siblings. Their absence must not disable
        // annotations on fields that were successfully captured.
        self.include(node);
        if let Some(target) = resolver.target(node)
            && !refs.iter().any(|active| active.is(target))
        {
            refs.push(target);
            self.expand(resolver, target, value, refs);
            refs.pop();
        }
        for key in ["anyOf", "oneOf"] {
            let Some(alternatives) = node.schema.get(key).and_then(Value::as_array) else {
                continue;
            };
            self.by_value = true;
            // All matches must spend their share of the resolver budget before
            // expansion, even when more than one match rules out a unique branch.
            let mut matching_refs = Vec::new();
            let mut matching = alternatives
                .iter()
                .map(|branch| node.child(branch))
                .filter(|branch| matches(resolver, *branch, value, &mut matching_refs));
            let Some(first) = matching.next() else {
                continue;
            };
            match self.branches {
                Branches::Unique => {
                    if matching.count() == 0 {
                        self.expand(resolver, first, value, refs);
                    }
                }
                Branches::Matching { .. } => {
                    let rest: Vec<_> = matching.collect();
                    self.expand(resolver, first, value, refs);
                    for branch in rest {
                        self.expand(resolver, branch, value, refs);
                    }
                }
            }
        }
        for branch in node.branches(["allOf"]) {
            self.expand(resolver, branch, value, refs);
        }
    }

    fn include(&mut self, node: Node<'a>) {
        let Some(schema) = node.schema.as_object() else {
            return;
        };
        let mut children = false;
        for (key, value) in schema {
            match key.as_str() {
                "properties" => children |= value.as_object().is_some_and(|map| !map.is_empty()),
                "items" | "prefixItems" => children = true,
                PREVIEW if matches!(self.branches, Branches::Matching { .. }) => {
                    if self.presentation != Some(FieldPresentation::Complete)
                        && let Some(shown) = value.as_str().and_then(|s| s.parse().ok())
                    {
                        self.presentation = Some(shown);
                    }
                }
                "contentMediaType"
                    if matches!(self.branches, Branches::Matching { candidates: true }) =>
                {
                    self.json |= value == "application/json";
                }
                _ => {}
            }
        }
        if children {
            if self.first.is_some() {
                self.more.push(node);
            } else {
                self.first = Some(node);
            }
        }
    }

    fn nodes(&self) -> impl Iterator<Item = Node<'a>> + '_ {
        self.first.into_iter().chain(self.more.iter().copied())
    }

    /// Visit a member once even when several schemas declare it. Its schemas
    /// must be expanded together, in declaration order, with one resolver.
    fn declared(&self) -> impl Iterator<Item = &'a String> {
        let mut seen = BTreeSet::new();
        self.nodes()
            .filter_map(|node| node.schema.get("properties")?.as_object())
            .flat_map(serde_json::Map::keys)
            .filter(move |&key| self.more.is_empty() || seen.insert(key))
    }

    fn property<'s>(&'s self, key: &'s str) -> impl Iterator<Item = Node<'a>> + 's {
        self.nodes().filter_map(move |node| node.property(key))
    }

    fn needed(&self) -> bool {
        match self.branches {
            Branches::Unique => self.first.is_some(),
            Branches::Matching { candidates } => {
                self.presentation.is_some()
                    || self.json
                    || self
                        .nodes()
                        .any(|node| may_annotate(node.schema, candidates))
            }
        }
    }

    fn items<T: Borrow<Value>>(
        &self,
        items: impl Iterator<Item = T>,
        mut visit: impl FnMut(usize, T, &Self),
    ) {
        let prefix = self
            .nodes()
            .map(|node| node.items().0.len())
            .max()
            .unwrap_or(0);
        let mut items = items.enumerate();
        while let Some((index, child)) = items.next() {
            let schemas = self.nodes().filter_map(|node| node.item(index));
            let applicable = Self::new(self.root, self.branches, schemas, child.borrow());
            // After every tuple prefix the schemas repeat. Expansion is independent
            // of the item unless it tested a union, even through nested `$ref`s.
            if index >= prefix && !applicable.by_value {
                if !applicable.needed() {
                    return;
                }
                visit(index, child, &applicable);
                for (index, child) in items {
                    visit(index, child, &applicable);
                }
                return;
            }
            visit(index, child, &applicable);
        }
    }
}

// Rule out a walk over an entire array of plain records. A reference could
// reach annotations outside this subschema; leave resolution to the visitor.
fn may_annotate(schema: &Value, candidates: bool) -> bool {
    match schema {
        Value::Object(map) => map.iter().any(|(key, value)| {
            key == PREVIEW
                || key == "$ref"
                || (candidates && key == "contentMediaType")
                || may_annotate(value, candidates)
        }),
        Value::Array(items) => items.iter().any(|value| may_annotate(value, candidates)),
        _ => false,
    }
}

// A sound match never rejects a value its schema accepts, so it follows JSON
// Schema rather than how typed tools read values: an integral number is an
// integer, numbers are equal by value, and `required` applies only to objects.
fn instance_of(types: JsonTypeSet, value: &Value) -> bool {
    accepts(types, value)
        || (types.contains(JsonType::Integer) && value.as_f64().is_some_and(|n| n.fract() == 0.0))
}

fn equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => left.as_f64() == right.as_f64(),
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| equal(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && (left.iter())
                    .all(|(key, left)| right.get(key).is_some_and(|right| equal(left, right)))
        }
        _ => left == right,
    }
}

fn matches<'a>(
    resolver: &Resolver<'a>,
    node: Node<'a>,
    value: &Value,
    refs: &mut Vec<Node<'a>>,
) -> bool {
    let schema = node.schema;
    if schema == &Value::Bool(false) {
        return false;
    }
    if let Some(target) = resolver.target(node)
        && !refs.iter().any(|active| active.is(target))
    {
        refs.push(target);
        let applies = matches(resolver, target, value, refs);
        refs.pop();
        if !applies {
            return false;
        }
    }
    if let Some(constant) = schema.get("const")
        && !equal(constant, value)
    {
        return false;
    }
    if let Some(variants) = schema.get("enum").and_then(Value::as_array)
        && !variants.iter().any(|variant| equal(variant, value))
    {
        return false;
    }
    if declared_types(schema).is_some_and(|types| !instance_of(types, value)) {
        return false;
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array)
        && value.is_object()
        && required
            .iter()
            .filter_map(Value::as_str)
            .any(|key| value.get(key).is_none())
    {
        return false;
    }
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (key, property) in properties {
            if let Some(child) = value.get(key)
                && !matches(resolver, node.child(property), child, refs)
            {
                return false;
            }
        }
    }
    // Any branch of a union suffices, which keeps the match lax but sound.
    for key in ["allOf", "anyOf", "oneOf"] {
        if let Some(branches) = schema.get(key).and_then(Value::as_array) {
            let mut matching = branches
                .iter()
                .map(|branch| matches(resolver, node.child(branch), value, refs));
            let applies = if key == "allOf" {
                matching.all(|applies| applies)
            } else {
                matching.any(|applies| applies)
            };
            if !applies {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_members_follow_their_own_tuple_and_union_branches() {
        use serde_json::json;
        let schema = json!({
            "$defs": {"row": {"anyOf": [
                {"type": "string", PREVIEW: "ends", "contentMediaType": "application/json"},
                {"type": "object", "properties": {"missing": {}, "n": {ABSENT: 0}}}
            ]}},
            "prefixItems": [{PREVIEW: "complete"}],
            "items": {"$ref": "#/$defs/row"}
        });
        let mut value = json!({"result": ["head", null, {}, "[]", {"n": null}]});
        let mut presented = Presented::new();
        let mut candidates = BTreeSet::new();
        annotate(
            &value["result"],
            &FieldPointer::result(),
            &schema,
            &mut presented,
            Some(&mut candidates),
        );
        let absent = project_view(&mut value, &mut presented, &json!({}), Some(&schema));
        let field = |index| FieldPointer::result().index(index);
        assert_eq!(presented.complete(), &BTreeSet::from([field(0)]));
        assert_eq!(presented.ends(), &BTreeSet::from([field(3)]));
        assert_eq!(candidates, *presented.ends());
        assert_eq!(absent, BTreeMap::from([(field(2).property("n"), json!(0))]));
        assert_eq!(
            value["result"],
            json!(["head", null, {"missing":null}, "[]", {"n":null, "missing":null}])
        );
    }

    #[test]
    fn overlapping_array_schemas_apply_once_to_each_declared_member() {
        use serde_json::json;
        let schema = json!({
            "allOf": [
                {"items": [{}, {}], "additionalItems": {"properties": {
                    "a/~": {PREVIEW: "complete"}, "missing": {ABSENT: 1}
                }}},
                {"items": {"properties": {
                    "a/~": {PREVIEW: "ends"}, "missing": {ABSENT: 2}
                }}}
            ]
        });
        let mut value = json!([false, {"a/~":"a"}, null, {"a/~":"b"}]);
        let mut presented = Presented::new();
        let absent = project_view(&mut value, &mut presented, &schema, None);
        let pointer = |s: &str| s.parse::<FieldPointer>().unwrap();
        assert_eq!(presented.ends(), &BTreeSet::from([pointer("/1/a~1~0")]));
        assert_eq!(presented.complete(), &BTreeSet::from([pointer("/3/a~1~0")]));
        assert_eq!(
            absent,
            BTreeMap::from([
                (pointer("/1/missing"), json!(2)),
                (pointer("/3/missing"), json!(1))
            ])
        );
    }

    /// A member whose schema declares what its absence stands for is left absent and
    /// reported with that value, here in the branch that applies and nested in it.
    #[test]
    fn absent_members_fill_only_where_one_branch_provably_applies() {
        let tagged = serde_json::json!({"oneOf": [
            {"type":"object", "required":["kind"], "properties":{
                "kind":{"const":"a"}, "x":{}, "done":{ABSENT:true},
                "nested":{"type":"object", "properties":{"y":{}, "count":{ABSENT:0}}},
            }},
            {"type":"object", "required":["kind"], "properties":{"kind":{"const":"b"}, "z":{ABSENT:1}}},
        ]});
        let mut value = serde_json::json!({"kind":"a", "nested":{}});
        let fill =
            |value: &mut Value, schema| project_view(value, &mut Presented::new(), schema, None);
        let standing = fill(&mut value, &tagged);
        assert_eq!(
            value,
            serde_json::json!({"kind":"a", "nested":{"y":null}, "x":null})
        );
        let pointer = |pointer: &str| pointer.parse::<FieldPointer>().unwrap();
        assert_eq!(
            standing,
            BTreeMap::from([
                (pointer("/done"), Value::Bool(true)),
                (pointer("/nested/count"), serde_json::json!(0)),
            ])
        );
        // Either branch accepts the value, so neither is known to apply.
        let untagged = serde_json::json!({"anyOf": [
            {"type":"object", "properties":{"lines":{}}},
            {"type":"object", "properties":{"next":{}}},
        ]});
        let mut value = serde_json::json!({"lines":1});
        fill(&mut value, &untagged);
        assert_eq!(value, serde_json::json!({"lines":1}));
        // JSON Schema accepts 3.0 as the constant 3, so neither branch is unique.
        let numeric = serde_json::json!({"anyOf": [
            {"properties":{"n":{"const":3}, "a":{}}},
            {"properties":{"b":{}}},
        ]});
        let mut value = serde_json::json!({"n":3.0});
        fill(&mut value, &numeric);
        assert_eq!(value, serde_json::json!({"n":3.0}));
        // A branch discriminated through its own composition is told apart too.
        let composed = serde_json::json!({"anyOf": [
            {"allOf": [{"properties":{"kind":{"const":"a"}}, "required":["kind"]}], "properties":{"x":{}}},
            {"allOf": [{"properties":{"kind":{"const":"b"}}, "required":["kind"]}], "properties":{"y":{}}},
        ]});
        let mut value = serde_json::json!({"kind":"a"});
        fill(&mut value, &composed);
        assert_eq!(value, serde_json::json!({"kind":"a", "x":null}));
    }
}
