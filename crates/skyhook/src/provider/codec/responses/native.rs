//! Native item shapes and field/argument validation.

use super::*;
use crate::provider::codec::common::{arguments_field, parse_tool_arguments, tagged};
use serde_json::Map;
use skyhook_base::enums::NamedEnum;

/// The output item types this protocol represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
enum ItemType {
    Message,
    Reasoning,
    FunctionCall,
}

/// An output item's own account of whether it finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub(super) enum ItemStatus {
    Completed,
    InProgress,
    Incomplete,
}

/// The readable content part types.
#[derive(Clone, Copy, Debug, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub(super) enum PartType {
    OutputText,
    Refusal,
    ReasoningText,
    SummaryText,
}

impl Decoder {
    /// An added, finished or terminal item, by its position. Hosted tools and
    /// other unknown types are ignored; a missing type is malformed.
    pub(super) fn output_item(
        &mut self,
        mut raw: Value,
        wire: Option<usize>,
        stated: bool,
    ) -> Result<Option<usize>, ProviderError> {
        let kind = match ItemType::parse(NATIVE.string(&raw, "type")?) {
            Some(ItemType::Message) => ItemKind::Text,
            Some(ItemType::Reasoning) => ItemKind::Reasoning,
            Some(ItemType::FunctionCall) => ItemKind::ToolCall,
            None => return Ok(None),
        };
        let id = NATIVE.string(&raw, "id")?;
        let status = match raw.get("status") {
            None | Some(Value::Null) => None,
            Some(status) => Some(
                status
                    .as_str()
                    .and_then(ItemStatus::parse)
                    .ok_or_else(|| NATIVE.error("unsupported output item status"))?,
            ),
        };
        let call = if kind == ItemKind::ToolCall {
            raw.get("call_id")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
        } else {
            None
        };
        let (at, item) = self.item(Some(id), wire, kind, call)?;
        if kind == ItemKind::ToolCall {
            item.function
                .header(call, raw.get("name").and_then(Value::as_str));
            if stated {
                let arguments = raw.get_mut("arguments").map(Value::take);
                item.function.state(arguments_field(arguments.as_ref()));
            }
        }
        if stated {
            item.state(raw, status);
        }
        Ok(Some(at))
    }
}

/// The text parts of a message or reasoning item, by part position.
pub(super) fn final_parts(
    item: &Value,
    kind: ItemKind,
) -> Result<BTreeMap<usize, String>, ProviderError> {
    match kind {
        ItemKind::Text if item.get("role").is_some_and(|role| role != "assistant") => {
            Err(NATIVE.error("output message role is not assistant"))
        }
        // Content parts other than text and refusals carry nothing representable,
        // and the parts beside them keep their places in the content.
        ItemKind::Text => item
            .get("content")
            .and_then(Value::as_array)
            .ok_or_else(|| NATIVE.error("missing or invalid content"))?
            .iter()
            .enumerate()
            .filter_map(|(position, part)| {
                let text = match tagged(part)? {
                    PartType::OutputText => NATIVE.string(part, "text"),
                    PartType::Refusal => NATIVE.string(part, "refusal"),
                    PartType::ReasoningText | PartType::SummaryText => return None,
                };
                Some(text.map(|text| (position, text.to_owned())))
            })
            .collect(),
        ItemKind::Reasoning => reasoning_parts(item),
        ItemKind::ToolCall => Err(NATIVE.error("a function call has no text parts")),
    }
}

/// The header can arrive before the first statement of the call. Likewise a
/// malformed statement can invalidate the latest input but cannot revoke the
/// evidence of a complete object. Only a matching object can repair it.
#[derive(Default)]
pub(super) struct Function {
    id: String,
    name: String,
    arguments: Arguments,
}

enum Arguments {
    Fragments(String),
    Valid(Map<String, Value>),
    Invalid(Map<String, Value>),
    Conflict,
}

impl Default for Arguments {
    fn default() -> Self {
        Self::Fragments(String::new())
    }
}

impl Function {
    fn header(&mut self, id: Option<&str>, name: Option<&str>) {
        for (current, field) in [(&mut self.id, id), (&mut self.name, name)] {
            if let Some(value) = field.filter(|value| !value.trim().is_empty()) {
                if current.is_empty() {
                    current.push_str(value);
                } else if current != value {
                    self.arguments = Arguments::Conflict;
                }
            }
        }
    }

    pub(super) fn delta(&mut self, text: &str) {
        match &mut self.arguments {
            Arguments::Fragments(raw) => raw.push_str(text),
            Arguments::Valid(_) if !text.trim().is_empty() => self.state(None),
            _ => {}
        }
    }

    pub(super) fn state(&mut self, input: Option<Map<String, Value>>) {
        if input.as_ref().is_some_and(Map::is_empty) {
            return;
        }
        let previous = match &mut self.arguments {
            Arguments::Fragments(raw) => parse_tool_arguments(raw).unwrap_or_default(),
            Arguments::Valid(object) | Arguments::Invalid(object) => std::mem::take(object),
            Arguments::Conflict => return,
        };
        self.arguments = match input {
            None => Arguments::Invalid(previous),
            Some(input) if !previous.is_empty() && previous != input => Arguments::Conflict,
            Some(input) => Arguments::Valid(input),
        };
    }

    pub(super) fn finish(self, item: &Value) -> Result<ToolCall, ProviderError> {
        let input = match self.arguments {
            Arguments::Fragments(raw) => parse_tool_arguments(&raw),
            Arguments::Valid(input) => Some(input),
            Arguments::Invalid(_) => None,
            Arguments::Conflict => return Err(NATIVE.error("conflicting function calls")),
        }
        .ok_or_else(|| NATIVE.error("function arguments must be a JSON object"))?;
        let id = NATIVE.string(item, "call_id")?;
        let name = NATIVE.string(item, "name")?;
        ToolCall::new(id, name, Value::Object(input)).map_err(|error| NATIVE.error(error))
    }
}

pub(super) fn part_id(kind: ItemKind, position: usize) -> BlockId {
    let id = match kind {
        ItemKind::Text => format!("content_{position}"),
        ItemKind::Reasoning if position.is_multiple_of(2) => format!("summary_{}", position / 2),
        ItemKind::Reasoning => format!("content_{}", position / 2),
        ItemKind::ToolCall => format!("arguments_{position}"),
    };
    BlockId::try_from(id).expect("part ids are nonblank")
}

#[cfg(test)]
mod tests {
    use super::super::tests::{added, assemble, completed, message};
    use super::*;
    use skyhook_display::provider::ProviderErrorKind;

    /// A text part is numbered among all the parts of its content, as the events
    /// that streamed it number it, so its final text replaces what streamed.
    #[test]
    fn a_text_part_keeps_its_place_among_unrepresented_parts() {
        let mut stated = message("msg", "answer");
        let content = stated["content"].as_array_mut().unwrap();
        content.insert(0, json!({"type":"output_audio"}));
        let reduced = assemble(vec![
            added(0, message("msg", "")),
            json!({"type":"response.output_text.delta", "item_id":"msg",
                "content_index":1, "delta":"ans"}),
            completed(vec![stated]),
        ])
        .unwrap();
        assert_eq!(reduced.items()[0].text_content().as_deref(), Some("answer"));
    }

    /// A completed call needs an identity and object arguments, but its name
    /// follows no Chat rules.
    #[test]
    fn completed_function_calls_need_an_identity_and_object_arguments() {
        let item =
            json!({"type":"function_call", "id":"f", "call_id":"call", "name":"vendor.tool/雪"});
        let complete = |item| {
            assemble(vec![
                json!({"type":"response.function_call_arguments.delta", "item_id":"f", "delta":r#"{"n":"#}),
                completed(vec![item]),
            ])
        };
        let expected = ToolCall::new("call", "vendor.tool/雪", json!({"n":1})).unwrap();
        for field in [json!({"n":1}), json!(r#"{"n":1}"#)] {
            let mut item = item.clone();
            item["arguments"] = field;
            assert_eq!(complete(item).unwrap().items()[0].call(), Some(&expected));
        }
        for (field, value) in [
            ("call_id", json!("")),
            ("name", json!("")),
            ("arguments", json!("[]")),
            ("arguments", json!([1])),
            ("arguments", json!(5)),
            ("arguments", json!(true)),
        ] {
            let mut item = item.clone();
            item[field] = value;
            assert_eq!(
                complete(item).err().unwrap().kind(),
                ProviderErrorKind::Protocol,
                "{field}"
            );
        }
    }
}
