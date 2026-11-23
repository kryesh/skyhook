//! Automatic presentation of finished results, and the schema annotations it
//! reads: `x-skyhook-preview` declares fields never shortened or text keeping
//! both ends, and JSON-declared text is classified when saved.
use super::*;
use jsonschema::{JsonType, JsonTypeSet};
use skyhook_tools::output::{FieldPresentation, PREVIEW};
use skyhook_tools::schema::{
    ABSENT,
    navigate::{Node, Resolver, accepts, declared_types},
};

/// Preview the saved result within the budget, showing its complete fields and
/// presented diagnostics whole; none when the run saved no result.
pub(super) fn project(
    saved: &Saved,
    cancellation: &super::super::CancellationToken,
) -> Result<Option<preview::Preview>, ToolError> {
    let product = saved
        .product
        .as_ref()
        .ok_or_else(|| ToolError::failed("saved output is missing"))?;
    let document = product.document();
    let root = FieldPointer::result();
    let presented = &saved.presented;
    Ok(match &product.result {
        None => None,
        Some(_) if presented.complete().contains(&root) => Some(preview::Preview {
            value: hydrate(saved, document)?["result"].take(),
            shape: None,
            truncated: Vec::new(),
        }),
        Some(_) => {
            let reading = stream::Reading::Sampled { presented };
            let mut input = stream::json_text(saved, &root, &document["result"], reading)?;
            let clipped = input.take_clipped();
            Some(preview::preview(
                input,
                &root,
                presented,
                &clipped,
                cancellation,
            )?)
        }
    })
}

/// Fields of `value` at `field` whose presentation the schema declares, those
/// inside a complete field included, since scripts can extract them.
pub(crate) fn presented_fields(
    value: &Value,
    field: &FieldPointer,
    schema: &Value,
) -> BTreeMap<FieldPointer, FieldPresentation> {
    schema_fields(value, field, schema, |applicable, value| {
        applicable
            .presentation()
            .filter(|presentation| match presentation {
                FieldPresentation::Complete => true,
                FieldPresentation::Ends => value.is_string(),
            })
    })
}

/// String fields whose schema declares JSON content, which finalization classifies.
pub(crate) fn json_text_fields(
    value: &Value,
    field: &FieldPointer,
    schema: &Value,
) -> BTreeSet<FieldPointer> {
    schema_fields(value, field, schema, |applicable, value| {
        (value.is_string() && applicable.declares_json()).then_some(())
    })
    .into_keys()
    .collect()
}

/// Insert `null` for each member the schema declares but `value` at `field` lacks, where
/// the schema provably applies: a union branch counts only as the one that matches. A
/// member whose schema declares the value its absence stands for stays absent; that
/// value is returned under the member's pointer instead.
pub(crate) fn fill_absent(
    value: &mut Value,
    field: &FieldPointer,
    schema: &Value,
) -> BTreeMap<FieldPointer, Value> {
    fn visit<'a>(
        value: &mut Value,
        field: &FieldPointer,
        schemas: &[Node<'a>],
        root: &'a Value,
        standing: &mut BTreeMap<FieldPointer, Value>,
    ) {
        let applicable = ApplicableSchemas::new(schemas, root, value, Branches::Unique);
        match value {
            Value::Object(map) => {
                for key in applicable.declared() {
                    if map.contains_key(key) {
                        continue;
                    }
                    match applicable.absent(key) {
                        Some(stands) => drop(standing.insert(field.property(key), stands.clone())),
                        None => drop(map.insert(key.clone(), Value::Null)),
                    }
                }
                for (key, child) in map {
                    let schemas = applicable.property(key);
                    visit(child, &field.property(key), &schemas, root, standing);
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter_mut().enumerate() {
                    let schemas = applicable.item(index);
                    visit(child, &field.index(index), &schemas, root, standing);
                }
            }
            _ => {}
        }
    }
    let mut standing = BTreeMap::new();
    visit(value, field, &[Node::root(schema)], schema, &mut standing);
    standing
}

fn schema_fields<T>(
    value: &Value,
    field: &FieldPointer,
    schema: &Value,
    selects: impl Fn(&ApplicableSchemas<'_>, &Value) -> Option<T> + Copy,
) -> BTreeMap<FieldPointer, T> {
    fn visit<T>(
        value: &Value,
        field: &FieldPointer,
        schemas: &[Node<'_>],
        root: &Value,
        selects: impl Fn(&ApplicableSchemas<'_>, &Value) -> Option<T> + Copy,
        fields: &mut BTreeMap<FieldPointer, T>,
    ) {
        let applicable = ApplicableSchemas::new(schemas, root, value, Branches::Matching);
        if let Some(selected) = selects(&applicable, value) {
            fields.insert(field.clone(), selected);
        }
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    let schemas = applicable.property(key);
                    visit(child, &field.property(key), &schemas, root, selects, fields);
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    let schemas = applicable.item(index);
                    visit(child, &field.index(index), &schemas, root, selects, fields);
                }
            }
            _ => {}
        }
    }
    let mut fields = BTreeMap::new();
    visit(
        value,
        field,
        &[Node::root(schema)],
        schema,
        selects,
        &mut fields,
    );
    fields
}

/// Which `anyOf`/`oneOf` branches apply to a value.
#[derive(Clone, Copy)]
enum Branches {
    /// Every branch the value may match: annotations hold wherever any may apply.
    Matching,
    /// The branch only when it is the one the value matches.
    Unique,
}

// Share schema navigation across annotation queries over in-memory values.
struct ApplicableSchemas<'a>(Vec<Node<'a>>);

impl<'a> ApplicableSchemas<'a> {
    fn new(schemas: &[Node<'a>], root: &'a Value, value: &Value, branches: Branches) -> Self {
        let resolver = Resolver::new(root);
        let mut applicable = Vec::new();
        for schema in schemas {
            expand(
                &resolver,
                *schema,
                value,
                branches,
                &mut applicable,
                &mut Vec::new(),
            );
        }
        Self(applicable)
    }

    fn declared(&self) -> impl Iterator<Item = &'a String> {
        (self.0.iter())
            .filter_map(|node| node.schema.get("properties")?.as_object())
            .flat_map(serde_json::Map::keys)
    }

    /// The presentation these schemas declare: complete when any does.
    fn presentation(&self) -> Option<FieldPresentation> {
        let declared = (self.0.iter()).filter_map(|node| {
            node.schema[PREVIEW]
                .as_str()?
                .parse::<FieldPresentation>()
                .ok()
        });
        declared.min_by_key(|presentation| *presentation != FieldPresentation::Complete)
    }

    /// The value the member `key` stands for when absent, as its schemas declare it.
    fn absent(&self, key: &str) -> Option<&'a Value> {
        (self.property(key).into_iter()).find_map(|node| node.schema.get(ABSENT))
    }

    fn declares_json(&self) -> bool {
        self.0
            .iter()
            .any(|node| node.schema["contentMediaType"] == "application/json")
    }

    fn property(&self, key: &str) -> Vec<Node<'a>> {
        self.0
            .iter()
            .filter_map(|node| Some(node.child(node.schema.get("properties")?.get(key)?)))
            .collect()
    }

    fn item(&self, index: usize) -> Vec<Node<'a>> {
        self.0
            .iter()
            .filter_map(|node| {
                let schema = node.schema;
                let item = (schema.get("prefixItems").and_then(|items| items.get(index)))
                    .or_else(|| schema.get("items"))?;
                Some(node.child(item))
            })
            .collect()
    }
}

// Follow schema references and applicable enum/union branches without making a
// blanket rule for similarly named fields in other variants.
fn expand<'a>(
    resolver: &Resolver<'a>,
    node: Node<'a>,
    value: &Value,
    branches: Branches,
    out: &mut Vec<Node<'a>>,
    refs: &mut Vec<Node<'a>>,
) {
    // A partial result may omit required siblings. Their absence must not disable
    // annotations on fields that were successfully captured.
    out.push(node);
    if let Some(target) = resolver.target(node)
        && !refs.iter().any(|active| active.is(target))
    {
        refs.push(target);
        expand(resolver, target, value, branches, out, refs);
        refs.pop();
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        let Some(alternatives) = node.schema.get(key).and_then(Value::as_array) else {
            continue;
        };
        let applies: Vec<_> = (alternatives.iter().map(|branch| node.child(branch)))
            .filter(|branch| key == "allOf" || matches(resolver, *branch, value, &mut Vec::new()))
            .collect();
        if key == "allOf" || matches!(branches, Branches::Matching) || applies.len() == 1 {
            for branch in applies {
                expand(resolver, branch, value, branches, out, refs);
            }
        }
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
    use crate::{
        job::{
            JobOutcome,
            output::preview::{SAMPLE_TEXT_BYTES, TEXT_BYTES},
        },
        tool::ToolOutput,
    };

    /// A job of `manager` that saved `value` under `schema`, failing with `error`
    /// when one is given.
    async fn fixture(
        manager: &JobManager,
        agent: &crate::job::AgentId,
        value: Value,
        schema: Value,
        error: Option<String>,
    ) -> JobId {
        let output = ToolOutput::new(value);
        let outcome = match error {
            Some(message) => ToolError::failed(message).with_result(output).into(),
            None => JobOutcome::Completed(output.into()),
        };
        super::super::tests::fixture_with(manager, agent, Some(schema), Some(outcome)).await
    }

    /// Follows a truncation marker or page continuation as a new field query.
    fn continuation(id: JobId, position: &Value) -> OutputArgs {
        let mut args = OutputArgs::new(id);
        args.field = Some(
            position["field"]
                .as_str()
                .unwrap_or("/result/stdout")
                .parse()
                .unwrap(),
        );
        args.start = Some(position["next_start"].as_u64().unwrap() as usize);
        args.offset = Some(position["next_offset"].as_u64().unwrap_or(0) as usize);
        args
    }

    fn marker<'a>(view: &'a Value, field: &str) -> &'a Value {
        view["presentation"]["truncated"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["field"] == field)
            .unwrap()
    }

    /// Record text fields keep their own limits outside the JSON budget; strings
    /// inside samples are clipped. Errors and complete fields stay whole, and views
    /// replay unchanged after resume.
    #[tokio::test]
    async fn text_fields_keep_their_limits_and_views_survive_resume() {
        let value = json!({"content":"line\n".repeat(250), "stdout":"é\\\"".repeat(TEXT_BYTES),
            "stderr":"e".repeat(2 * TEXT_BYTES), "extra":["z".repeat(2 * TEXT_BYTES)],
            "instructions":"i".repeat(2 * TEXT_BYTES), "exit":{"code":7}});
        let schema = json!({"type":"object","properties":{"instructions":{PREVIEW:"complete"}}});
        let error = "failure details ".repeat(2000);
        let crate::tests::TestRuntime {
            root,
            jobs: manager,
            agent,
            ..
        } = crate::tests::TestRuntime::on_disk().await;
        let id = fixture(&manager, &agent, value.clone(), schema, Some(error.clone())).await;
        let view = manager
            .present_output(OutputArgs::new(id), &Default::default())
            .await
            .unwrap();
        let result = &view["result"];
        assert_eq!(result["content"], "line\n".repeat(200));
        for field in ["stdout", "stderr"] {
            assert_eq!(result[field].as_str().unwrap().len(), TEXT_BYTES);
        }
        // A string inside an array keeps a sample's prefix once it exceeds the budget.
        assert_eq!(
            result["extra"][0].as_str().unwrap().len(),
            SAMPLE_TEXT_BYTES[0]
        );
        for field in ["instructions", "exit"] {
            assert_eq!(result[field], value[field]);
        }
        let rendered_error = ToolError::failed(error)
            .diagnostic()
            .render(skyhook_tools::diagnostic::TargetView::Hidden);
        assert_eq!(view["error"], rendered_error);
        // Only strings were cut, so there is no shape. What was cut is read first.
        assert!(view["presentation"]["shape"].is_null());
        let text = view.to_string();
        assert!(text.find("\"presentation\"").unwrap() < text.find("\"result\"").unwrap());
        let cut: Vec<_> = view["presentation"]["truncated"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["field"].as_str().unwrap())
            .collect();
        assert_eq!(
            cut,
            [
                "/result/content",
                "/result/stdout",
                "/result/stderr",
                "/result/extra/0"
            ]
        );
        assert_eq!(
            manager.test_snapshot(id).await.unwrap().output.unwrap(),
            value
        );
        let restored = crate::job::tests::reopen(manager, root.path()).await;
        assert_eq!(
            restored
                .present_output(OutputArgs::new(id), &Default::default())
                .await
                .unwrap(),
            view
        );
        for (field, expected, line, offset) in [
            ("/result/content", "line", 201, 0),
            ("/result/stderr", "e", 1, TEXT_BYTES),
            ("/result/extra/0", "z", 1, SAMPLE_TEXT_BYTES[0]),
        ] {
            let entry = marker(&view, field);
            assert_eq!(entry["next_start"], line);
            assert_eq!(entry["next_offset"].as_u64().unwrap_or(0) as usize, offset);
            let page = restored
                .present_output(continuation(id, entry), &Default::default())
                .await
                .unwrap();
            assert!(
                page["presentation"]["preview"]["lines"][0]
                    .as_str()
                    .unwrap()
                    .starts_with(expected)
            );
        }
    }

    /// A stream its schema declares to keep both ends reads its last lines from
    /// storage, and the record continues at the gap.
    #[tokio::test]
    async fn declared_streams_keep_their_last_lines_from_storage() {
        let line = |line: usize| format!("line {line}\n");
        let stdout: String = (1..=20_000).map(line).collect();
        let value = json!({"stdout": stdout, "stderr": "warning\n", "exit": {"code": 1}});
        let ends = json!({"type":"string", PREVIEW:"ends"});
        let schema = json!({"type":"object","properties":{"stdout":ends,"stderr":ends}});
        let (_root, manager, agent) = crate::job::tests::runtime().await;
        let id = fixture(&manager, &agent, value.clone(), schema, None).await;
        let view = manager
            .present_output(OutputArgs::new(id), &Default::default())
            .await
            .unwrap();
        let head: String = (1..=60).map(line).collect();
        let tail: String = (19_861..=20_000).map(line).collect();
        assert_eq!(
            view["result"]["stdout"],
            format!("{head}… lines 61–19860 omitted …\n{tail}")
        );
        assert_eq!(view["result"]["stderr"], value["stderr"]);
        assert_eq!(
            view["presentation"]["truncated"],
            json!([{"field":"/result/stdout","total_lines":20_000,"next_start":61,"tail_start":19_861}])
        );
        let gap = marker(&view, "/result/stdout");
        let page = manager
            .present_output(continuation(id, gap), &Default::default())
            .await
            .unwrap();
        assert_eq!(page["presentation"]["preview"]["lines"][0], "line 61");
    }

    #[tokio::test]
    async fn initial_positions_read_remaining_service_and_container_lines_without_gaps() {
        let schema = json!(true);
        let (_root, manager, agent) = crate::job::tests::runtime().await;
        for (width, count) in [
            (40, 300),
            (223, 150),
            (TEXT_BYTES / 2 + 1, 3),
            (TEXT_BYTES - 1, 2),
        ] {
            let text: String = (1..=count)
                .map(|line| format!("{line:0width$}\r\n"))
                .collect();
            let id = fixture(
                &manager,
                &agent,
                json!({"stdout":text}),
                schema.clone(),
                None,
            )
            .await;
            let view = manager
                .present_output(OutputArgs::new(id), &Default::default())
                .await
                .unwrap();
            let position = marker(&view, "/result/stdout");
            assert_eq!(position["total_lines"], count);
            let prefix = view["result"]["stdout"].as_str().unwrap();
            assert!(text.starts_with(prefix));
            let mut query = continuation(id, position);
            let mut remaining = String::new();
            loop {
                let page = manager
                    .present_output(query.clone(), &Default::default())
                    .await
                    .unwrap();
                let preview = &page["presentation"]["preview"];
                for (index, row) in preview["lines"].as_array().unwrap().iter().enumerate() {
                    remaining.push_str(row.as_str().unwrap());
                    let line = query.start.unwrap() + index;
                    if preview["next_start"].as_u64() != Some(line as u64)
                        || preview["next_offset"] == 0
                    {
                        remaining.push_str("\r\n");
                    }
                }
                if preview["next_start"].is_null() {
                    break;
                }
                query = continuation(id, preview);
            }
            assert_eq!(format!("{prefix}{remaining}"), text);
        }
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
        let fill = |value: &mut Value, schema| fill_absent(value, &FieldPointer::root(), schema);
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
