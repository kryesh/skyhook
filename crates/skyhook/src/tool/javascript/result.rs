//! Canonical public script result.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, transform::Transform};
use serde_json::{Map, Value};
use skyhook_tools::schema::Absence;

use crate::tool::ToolOutput;

/// Captures and images stay separate until publication. Only the terminal output
/// owner inserts captured-field placeholders into the wire result.
pub(crate) fn script_output(value: Value, failure: Option<Map<String, Value>>) -> ToolOutput {
    let mut result = Map::new();
    result.insert("value".into(), value);
    if let Some(failure) = failure {
        result.insert("failure".into(), Value::Object(failure));
    }
    ToolOutput::new(Value::Object(result))
}

/// Schema-only marker for the script tool's native result.
pub(crate) struct ScriptResult;

impl JsonSchema for ScriptResult {
    fn schema_name() -> Cow<'static, str> {
        "ScriptResult".into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        let mut text = schemars::json_schema!({"type": "string"});
        Absence::Text.transform(&mut text);
        // Arbitrary JSON is `{}`; the schema has no title.
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "value": {},
                "console": text,
                "stderr": text,
                "failure": {"type": "object"}
            },
            "required": ["value"],
            "additionalProperties": false
        })
    }
}
