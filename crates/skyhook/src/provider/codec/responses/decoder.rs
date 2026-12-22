//! Native events onto output items. Each item keeps what streamed for it and the
//! latest native statement of it: its `output_item.done`, then its entry in the
//! terminal output.
use super::events::Event;
use super::native::{Function, ItemStatus, PartType};
use super::*;
use crate::provider::codec::{
    common::{parse_tool_arguments, tagged, take_string},
    errors,
};
use crate::provider::http::transport::SseEvent;
use skyhook_base::enums::NamedEnum;
use skyhook_display::provider::ProviderErrorKind;
use std::collections::HashMap;

pub(super) struct Item {
    pub(super) id: ItemId,
    pub(super) kind: ItemKind,
    wire: Option<usize>,
    /// Text by part position before the latest statement: streamed, replaced by a
    /// part's done event or by what an earlier statement said.
    pub(super) parts: BTreeMap<usize, String>,
    pub(super) function: Function,
    pub(super) statement: Option<Value>,
    /// The last status a statement named.
    pub(super) status: Option<ItemStatus>,
}

pub(crate) struct Decoder {
    metadata_events: &'static [&'static str],
    errors: ErrorSignals,
    pub(super) model: String,
    pub(super) scope: Scope,
    pub(super) items: BTreeMap<usize, Item>,
    /// Each item's position, by native ID and by the first output index it came with.
    ids: HashMap<ItemId, usize>,
    wires: HashMap<usize, usize>,
    /// A server may regenerate an item ID while keeping the call ID.
    calls: HashMap<String, usize>,
    pub(super) completed: bool,
}

fn optional_index(value: &Value, key: &str) -> Result<Option<usize>, ProviderError> {
    value.get(key).map(|_| NATIVE.index(value, key)).transpose()
}

impl Decoder {
    pub(crate) fn new(
        model: String,
        scope: Scope,
        dialect: &Dialect,
        errors: ErrorSignals,
    ) -> Self {
        Self {
            metadata_events: dialect.metadata_events,
            errors,
            model,
            scope,
            items: BTreeMap::new(),
            ids: HashMap::new(),
            wires: HashMap::new(),
            calls: HashMap::new(),
            completed: false,
        }
    }

    pub(crate) fn decode(&mut self, event: &SseEvent) -> Result<Vec<ResponseEvent>, ProviderError> {
        let data = event.data();
        if data.trim() == "[DONE]" {
            return if self.completed {
                Ok(vec![])
            } else {
                Err(NATIVE.error("[DONE] before terminal response"))
            };
        }
        let value: Value =
            serde_json::from_str(data).map_err(|_| NATIVE.error("invalid SSE JSON"))?;
        let kind = value.get("type").and_then(Value::as_str);
        if kind.is_some_and(|kind| self.metadata_events.contains(&kind)) {
            return Ok(vec![]);
        }
        if let Some(name) = event.name()
            && !name.is_empty()
            && name != "message"
            && Some(name) != kind
        {
            return Err(NATIVE.error("SSE event name disagrees with payload type"));
        }
        self.feed(value)
    }

    /// Feed a native Responses event. Only consumed fields are interpreted;
    /// reasoning statements stay whole, including vendor extensions used by replay.
    pub(crate) fn feed(&mut self, mut event: Value) -> Result<Vec<ResponseEvent>, ProviderError> {
        if self.completed {
            return Err(NATIVE.error("event after terminal response"));
        }
        let mut events = Vec::new();
        let event = &mut event;
        let wire = optional_index(event, "output_index")?;
        let name = NATIVE.string(event, "type")?;
        // New event types (hosted tools, progress, ...) carry nothing we use.
        let Some(kind) = Event::parse(name) else {
            return Ok(events);
        };
        let failure = |native| {
            let reading = errors::read::<errors::Code>(native);
            errors::classify(None, native, reading, self.errors, None)
        };
        match kind {
            Event::ItemAdded | Event::ItemDone => {
                let raw = event
                    .get_mut("item")
                    .ok_or_else(|| NATIVE.error("missing item"))?
                    .take();
                self.output_item(raw, wire, kind == Event::ItemDone)?;
            }
            Event::TextDelta
            | Event::RefusalDelta
            | Event::ReasoningDelta
            | Event::SummaryDelta
            | Event::ArgumentsDelta => {
                let (item, part) = self.part(event, kind, wire)?;
                let text = NATIVE.take_string(event, "delta")?;
                match kind {
                    Event::ArgumentsDelta => item.function.delta(&text),
                    _ => item.parts.entry(part).or_default().push_str(&text),
                }
                return Ok(vec![item.delta(event, part, text)]);
            }
            Event::ArgumentsDone => {
                let (item, _) = self.part(event, kind, wire)?;
                let text = NATIVE.string(event, "arguments")?;
                item.function.state(parse_tool_arguments(text));
            }
            Event::TextDone | Event::RefusalDone | Event::ReasoningDone | Event::SummaryDone => {
                let (item, part) = self.part(event, kind, wire)?;
                let text = match kind {
                    Event::ReasoningDone => reasoning_text(event)?,
                    Event::RefusalDone => NATIVE.string(event, "refusal")?,
                    _ => NATIVE.string(event, "text")?,
                };
                item.parts.insert(part, text.into());
            }
            Event::PartAdded
            | Event::PartDone
            | Event::ReasoningPartAdded
            | Event::ReasoningPartDone
            | Event::SummaryPartAdded
            | Event::SummaryPartDone => {
                let (item, part) = self.part(event, kind, wire)?;
                let content = event
                    .get("part")
                    .ok_or_else(|| NATIVE.error("missing content part"))?;
                let text = match (item.kind, tagged(content)) {
                    (ItemKind::ToolCall, _) => {
                        return Err(NATIVE.error("content part on function item"));
                    }
                    (ItemKind::Reasoning, _) => readable_reasoning(content, kind.is_summary())?,
                    (ItemKind::Text, Some(PartType::OutputText)) => {
                        NATIVE.string(content, "text")?
                    }
                    (ItemKind::Text, Some(PartType::Refusal)) => {
                        NATIVE.string(content, "refusal")?
                    }
                    (ItemKind::Text, _) => return Err(NATIVE.error("unsupported content part")),
                };
                if kind.is_done() {
                    item.parts.insert(part, text.into());
                } else if !text.is_empty() {
                    item.parts.entry(part).or_default().push_str(text);
                    let text = text.to_owned();
                    return Ok(vec![item.delta(event, part, text)]);
                }
            }
            Event::Completed | Event::Incomplete => self.terminal(event, kind, &mut events)?,
            // The failed response is the envelope around its `error`, which a
            // server may annotate beside it.
            Event::Failed => {
                let response = event
                    .get("response")
                    .ok_or_else(|| NATIVE.error("missing failed response"))?;
                if response.get("error").is_none() {
                    return Err(NATIVE.error("missing response error"));
                }
                return Err(failure(response));
            }
            Event::Error => return Err(failure(event)),
            // The service gave up on the response; retrying the request is standard.
            Event::Aborted => {
                return Err(ProviderErrorKind::Unavailable
                    .error(format!("the service ended the response with {name}")));
            }
        }
        Ok(events)
    }

    fn find(&self, id: Option<&str>, wire: Option<usize>) -> Option<usize> {
        match id {
            Some(id) => self.ids.get(id),
            None => self.wires.get(&wire?),
        }
        .copied()
    }

    /// The item an event names: by native ID, which opens it when new; else by
    /// output index; else the one item of its kind not yet stated.
    pub(super) fn item(
        &mut self,
        id: Option<&str>,
        wire: Option<usize>,
        kind: ItemKind,
        call: Option<&str>,
    ) -> Result<(usize, &mut Item), ProviderError> {
        let previous = call.and_then(|call| self.calls.get(call).copied());
        let at = match (self.find(id, wire), id) {
            (Some(at), _) => at,
            (None, Some(id)) => {
                let id = ItemId::try_from(id.to_owned())
                    .map_err(|_| NATIVE.error("empty output item ID"))?;
                if let Some(at) = previous {
                    self.items.get_mut(&at).expect("resolved call").id = id.clone();
                    self.ids.insert(id, at);
                    at
                } else {
                    let at = match wire {
                        Some(wire) if !self.items.contains_key(&wire) => wire,
                        _ => self.items.last_key_value().map_or(Ok(0), |(at, _)| {
                            at.checked_add(1)
                                .ok_or_else(|| NATIVE.error("output index overflow"))
                        })?,
                    };
                    self.ids.insert(id.clone(), at);
                    let item = Item {
                        id,
                        kind,
                        wire: None,
                        parts: BTreeMap::new(),
                        function: Function::default(),
                        statement: None,
                        status: None,
                    };
                    self.items.insert(at, item);
                    at
                }
            }
            (None, None) => {
                let mut open = self
                    .items
                    .iter()
                    .filter(|(_, item)| item.kind == kind && item.statement.is_none());
                let (Some((&at, _)), None) = (open.next(), open.next()) else {
                    return Err(NATIVE.error("ambiguous or missing output item reference"));
                };
                at
            }
        };
        if previous.is_some_and(|other| other != at) {
            return Err(NATIVE.error("conflicting function call IDs"));
        }
        if let (Some(call), None) = (call, previous) {
            self.calls.insert(call.to_owned(), at);
        }
        let item = self.items.get_mut(&at).expect("resolved item");
        if item.kind != kind {
            return Err(NATIVE.error("event does not match output item kind"));
        }
        if let (None, Some(wire)) = (item.wire, wire) {
            item.wire = Some(wire);
            self.wires.entry(wire).or_insert(at);
        }
        Ok((at, item))
    }

    fn part(
        &mut self,
        event: &Value,
        kind: Event,
        wire: Option<usize>,
    ) -> Result<(&mut Item, usize), ProviderError> {
        let id = event
            .get("item_id")
            .map(|_| NATIVE.string(event, "item_id"))
            .transpose()?;
        // Generic part events can also address reasoning items: the item named
        // decides, and only a new one is judged by its part's type.
        let expected = kind.item_kind().unwrap_or_else(|| {
            self.find(id, wire).map_or_else(
                || match event.get("part").and_then(tagged) {
                    Some(PartType::ReasoningText | PartType::SummaryText) => ItemKind::Reasoning,
                    _ => ItemKind::Text,
                },
                |at| self.items[&at].kind,
            )
        });
        let (_, item) = self.item(id, wire, expected, None)?;
        if expected == ItemKind::ToolCall {
            return Ok((item, 0));
        }
        let summary = kind.is_summary();
        let key = if summary {
            "summary_index"
        } else {
            "content_index"
        };
        let index = match optional_index(event, key)? {
            Some(index) => index,
            // An omitted index names the one part of its namespace already begun.
            None => {
                let mut begun = item.parts.keys().filter_map(|&part| match expected {
                    ItemKind::Reasoning => (in_content(part) != summary).then_some(part / 2),
                    _ => Some(part),
                });
                match (begun.next(), begun.next()) {
                    (None, _) => 0,
                    (Some(only), None) => only,
                    _ => return Err(NATIVE.error("ambiguous missing content index")),
                }
            }
        };
        let part = match expected {
            ItemKind::Reasoning => reasoning_position(index, !summary)?,
            _ => index,
        };
        Ok((item, part))
    }

    pub(crate) fn finish(&mut self) -> Result<Vec<ResponseEvent>, ProviderError> {
        if !self.completed {
            return Err(NATIVE.error("stream ended before a terminal response"));
        }
        Ok(vec![])
    }
}

impl Item {
    /// The latest statement stands only in what it says: what it is silent on (a
    /// part it leaves out, arguments it leaves blank, its status) keeps what was
    /// said before.
    pub(super) fn state(&mut self, raw: Value, status: Option<ItemStatus>) {
        self.status = status.or(self.status);
        if let Some(earlier) = self.statement.replace(raw)
            && self.kind != ItemKind::ToolCall
            && let Ok(parts) = final_parts(&earlier, self.kind)
        {
            self.parts
                .extend(parts.into_iter().filter(|(_, text)| !text.is_empty()));
        }
    }

    fn delta(&self, event: &mut Value, part: usize, text: String) -> ResponseEvent {
        // An old ID may still address a call after its server reissued it.
        let item = match take_string(event, "item_id") {
            Some(id) if id == self.id.as_str() => ItemId::try_from(id).expect("validated item ID"),
            _ => self.id.clone(),
        };
        ResponseEvent::Delta {
            block: BlockRef {
                item,
                block: native::part_id(self.kind, part),
            },
            kind: self.kind,
            text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use crate::provider::http::transport::tests::sse;
    use skyhook_display::provider::ProviderErrorKind;

    #[test]
    fn out_of_order_items_keep_provider_indices_and_authoritative_blocks() {
        let reasoning = reasoning_item();
        let text = message("msg_1", "authoritative");
        let reduced = assemble(vec![
            added(1, message("msg_1", "")),
            added(0, reasoning.clone()),
            json!({"type":"response.output_text.delta", "output_index":1, "item_id":"msg_1", "content_index":0, "delta":"authoritative"}),
            done(1, text.clone()),
            completed(vec![reasoning, text]),
        ]).unwrap();
        let items = reduced.items();
        assert_eq!(items[0].id().as_str(), "rs_1");
        assert_eq!(items[1].text_content().as_deref(), Some("authoritative"));
        let usage = reduced.usage;
        let tokens = (
            usage.input_tokens.unwrap(),
            usage.cached_input_tokens.unwrap(),
            usage.output_tokens.unwrap(),
        );
        assert_eq!(
            (tokens, reduced.completion.outcome()),
            ((8, 12, 7), Outcome::Answer)
        );
    }

    #[test]
    fn sse_validation_eof_and_errors_are_not_silent_success() {
        let mut decoder = decoder();
        assert!(decoder.finish().is_err());
        for event in [
            sse(None, "[DONE]"),
            sse(None, "{"),
            sse(
                Some("response.created"),
                "{\"type\":\"response.completed\"}",
            ),
        ] {
            assert!(decoder.decode(&event).is_err());
        }
        let details = json!({"code":"context_length_exceeded", "message":"details"});
        for event in [
            json!({"type":"error", "code":"context_length_exceeded", "message":"details"}),
            json!({"type":"response.error", "error":details}),
        ] {
            let error = decoder.feed(event).unwrap_err();
            assert!(error.message.ends_with(": details"));
            assert_eq!(error.kind(), ProviderErrorKind::ContextWindowExceeded);
        }
        let terminal = sse(Some("response.completed"), completed(vec![]).to_string());
        decoder.decode(&terminal).unwrap();
        assert!(decoder.decode(&sse(None, "[DONE]")).unwrap().is_empty());
        assert!(decoder.feed(completed(vec![])).is_err());
    }

    #[test]
    fn identical_item_done_and_empty_event_name_decode_one_item() {
        let output = message("msg", "hello");
        let reduced = assemble(vec![
            done(0, output.clone()),
            done(0, output.clone()),
            completed(vec![output]),
        ])
        .unwrap();
        assert_eq!(reduced.items().len(), 1);
        assert_eq!(reduced.items()[0].text_content().as_deref(), Some("hello"));
        // An empty SSE event name means default message framing.
        let mut decoder = decoder();
        let event = sse(
            Some(""),
            completed(vec![message("msg", "hello")]).to_string(),
        );
        let reduced = reduce(decoder.decode(&event).unwrap());
        assert_eq!(reduced.items()[0].text_content().as_deref(), Some("hello"));
    }

    #[test]
    fn unknown_events_and_output_item_types_are_ignored() {
        let hosted = json!({"type":"web_search_call", "id":"ws_1", "status":"completed"});
        let mut decoder = decoder();
        for event in [
            json!({"type":"response.future_unknown"}),
            json!({"type":"response.output_item.added", "output_index":0, "item":hosted}),
            json!({"type":"response.web_search_call.in_progress", "output_index":0, "item_id":"ws_1"}),
            json!({"type":"response.output_item.done", "output_index":0, "item":hosted}),
        ] {
            assert!(decoder.feed(event).unwrap().is_empty());
        }
        let output = json!([hosted, {"type":"message", "id":"msg", "role":"assistant",
            "content":[{"type":"output_text", "text":"answer"}, {"type":"output_audio"}]}]);
        let reduced = reduce(
            decoder
                .feed(json!({"type":"response.completed",
                "response":{"status":"completed", "output":output}}))
                .unwrap(),
        );
        assert_eq!(reduced.completion.outcome(), Outcome::Answer);
        // Incomplete for an unnamed reason ends without executable tools.
        let reduced = assemble(vec![
            added(0, function("fc_1", "call_1", "")),
            done(0, function("fc_1", "call_1", "{}")),
            json!({"type":"response.incomplete",
                "response":{"status":"incomplete", "output":[function("fc_1", "call_1", "{}")]}}),
        ])
        .unwrap();
        assert_eq!(
            (reduced.completion.outcome(), reduced.items().len()),
            (Outcome::Cut(CutReason::Incomplete), 0)
        );
    }

    #[test]
    fn untyped_items_and_abnormal_top_level_events_fail() {
        let untyped = json!({"id":"fc_1", "call_id":"call_1", "name":"lookup", "arguments":"{}"});
        assert!(decoder().feed(added(0, untyped.clone())).is_err());
        assert!(
            decoder()
                .feed(json!({"type":"response.completed",
                    "response":{"status":"completed", "output":[untyped]}}))
                .is_err()
        );
        for name in ["response.aborted", "response.cancelled"] {
            assert!(decoder().feed(json!({"type":name})).is_err(), "{name}");
        }
        // An aborted response is a failure to retry.
        let aborted = decoder()
            .feed(json!({"type":"response.aborted"}))
            .unwrap_err();
        assert_eq!(aborted.kind(), ProviderErrorKind::Unavailable);
        // A failed response is an error of the kind its code names.
        let failed = json!({"type":"response.failed", "response":{"error":{"code":"invalid_request_error"}}});
        let error = decoder().feed(failed).unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
        // Sub-events of hosted tools are not the response ending.
        let hosted = json!({"type":"response.web_search_call.failed", "item_id":"ws_1"});
        assert!(decoder().feed(hosted).unwrap().is_empty());
    }

    #[test]
    fn only_nonempty_argument_statements_replace_streamed_input() {
        let delta = json!({"type":"response.function_call_arguments.delta", "item_id":"f", "delta":r#"{"n":1}"#});
        let stated = |args: &str| json!({"type":"response.function_call_arguments.done", "item_id":"f", "arguments":args});
        for (stream, expected) in [
            (vec![], json!({})),
            (vec![delta.clone()], json!({"n":1})),
            (vec![stated("{}"), delta.clone()], json!({"n":1})),
            (
                vec![stated(r#"{"n":1}"#), stated("{"), stated(r#"{"n":1}"#)],
                json!({"n":1}),
            ),
            (
                vec![delta, stated(r#"{"n":1}"#), stated("{}")],
                json!({"n":1}),
            ),
        ] {
            for field in [
                None,
                Some(Value::Null),
                Some(json!("")),
                Some(json!("{}")),
                Some(json!({})),
            ] {
                let mut item = function("f", "call", "");
                match field {
                    Some(value) => item["arguments"] = value,
                    None => {
                        item.as_object_mut().unwrap().remove("arguments");
                    }
                }
                let mut frames = vec![added(0, function("f", "call", ""))];
                frames.extend(stream.iter().cloned());
                frames.extend([done(0, item.clone()), completed(vec![item.clone()])]);
                let reduced = assemble(frames).unwrap();
                assert_eq!(reduced.completion.outcome(), Outcome::ToolUse);
                let call = ToolCall::new("call", "lookup", expected.clone()).unwrap();
                assert_eq!(
                    reduced.items(),
                    [AssistantItem::tool_call("f", 0, call)],
                    "{stream:?} {item}"
                );
            }
        }
    }

    /// A terminal entry that is silent on what the item's `done` said, with or without
    /// some of it streamed first, keeps what the `done` said.
    #[test]
    fn a_later_statement_keeps_what_an_earlier_one_said_where_it_is_silent() {
        let unsaid = [
            function("f", "call", ""),
            json!({"type":"message", "id":"m", "role":"assistant", "content":[]}),
            json!({"type":"reasoning", "id":"r", "summary":[]}),
        ];
        let said = [
            function("f", "call", r#"{"path":"notes"}"#),
            message("m", "hello"),
            reasoning("r", "plan"),
        ];
        let partial = [
            json!({"type":"response.function_call_arguments.delta", "item_id":"f", "delta":"{\"path\":"}),
            delta("m", "hel"),
            json!({"type":"response.reasoning_summary_text.delta", "item_id":"r", "delta":"pl"}),
        ];
        for streamed in [false, true] {
            let mut events = Vec::new();
            for (position, (unsaid, said)) in unsaid.iter().zip(&said).enumerate() {
                events.push(added(position, unsaid.clone()));
                if streamed {
                    events.push(partial[position].clone());
                }
                events.push(done(position, said.clone()));
            }
            events.push(completed(unsaid.to_vec()));
            let reduced = assemble(events).unwrap();
            let items = reduced.items();
            let call = items[0].call().expect("expected a tool call");
            assert_eq!(
                Value::Object(call.arguments().clone()),
                json!({"path":"notes"}),
                "{streamed}"
            );
            assert_eq!(items[1].text_content().as_deref(), Some("hello"));
            assert_eq!(
                crate::tests::reasoning_text(&items[2]).as_deref(),
                Some("plan")
            );
            assert_eq!(items[2].replay().unwrap().payload, said[2]);
        }
    }

    #[test]
    fn output_messages_must_be_from_the_assistant() {
        let mut item = message("msg", "hello");
        item["role"] = json!("user");
        assert!(assemble(vec![completed(vec![item.clone()])]).is_err());
        item.as_object_mut().unwrap().remove("role");
        assert!(assemble(vec![completed(vec![item])]).is_ok());
    }

    #[test]
    fn missing_part_indices_select_the_single_or_streamed_part() {
        for (native, family, part_family, part) in [
            (
                message("item", "visible"),
                "output_text",
                "content_part",
                json!({"type":"output_text", "text":"visible"}),
            ),
            (
                reasoning("item", "visible"),
                "reasoning_summary_text",
                "reasoning_summary_part",
                json!({"type":"summary_text", "text":"visible"}),
            ),
        ] {
            let reduced = assemble(vec![
                added(0, native.clone()),
                json!({"type":format!("response.{part_family}.added"), "item_id":"item",
                    "part":{"type":part["type"], "text":""}}),
                json!({"type":format!("response.{family}.delta"), "item_id":"item", "delta":"visible"}),
                json!({"type":format!("response.{family}.done"), "item_id":"item", "text":"visible"}),
                json!({"type":format!("response.{part_family}.done"), "item_id":"item", "part":part}),
                unindexed_done(native.clone()),
                completed(vec![native]),
            ])
            .unwrap();
            let items = reduced.items();
            assert_eq!(items.len(), 1);
            let text = items[0]
                .text_content()
                .or_else(|| crate::tests::reasoning_text(&items[0]));
            assert_eq!(text.as_deref(), Some("visible"));
            assert_eq!(reduced.streamed(items[0].kind()), ["visible"]);
        }
        // An omitted part index selects the unique part already streamed.
        let mut native = message("message", "first");
        native["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"output_text", "text":"second"}));
        let reduced = assemble(vec![
            added(0, message("message", "")),
            json!({"type":"response.output_text.delta", "output_index":0, "item_id":"message",
                "content_index":1, "delta":"sec"}),
            delta("message", "ond"),
            completed(vec![native]),
        ])
        .unwrap();
        let AssistantItem::Text { blocks, .. } = &reduced.items()[0] else {
            panic!("expected a text item")
        };
        let texts: Vec<_> = blocks.iter().map(|block| block.text.as_str()).collect();
        assert_eq!(texts, ["first", "second"]);
        assert_eq!(reduced.streamed(ItemKind::Text), ["second"]);
    }

    #[test]
    fn tool_argument_events_resolve_by_native_item_id_or_index() {
        let raw = r#"{"key":"value"}"#;
        let expected = ToolCall::new("call", "lookup", json!({"key":"value"})).unwrap();
        for reference in [
            json!({"item_id":"f"}),
            json!({"output_index":0}),
            json!({"item_id":"f", "output_index":0}),
        ] {
            let part = |kind: &str, field: &str, value: &str| {
                let mut part = reference.clone();
                part["type"] = json!(format!("response.function_call_arguments.{kind}"));
                part[field] = json!(value);
                part
            };
            for header in [
                function("f", "call", ""),
                json!({"id":"f","type":"function_call","arguments":""}),
            ] {
                for split in 0..=raw.len() {
                    let (left, right) = raw.split_at(split);
                    let call = function("f", "call", raw);
                    let reduced = assemble(vec![
                        added(0, header.clone()),
                        part("delta", "delta", left),
                        part("delta", "delta", right),
                        part("done", "arguments", raw),
                        unindexed_done(call.clone()),
                        completed(vec![call]),
                    ])
                    .unwrap();
                    assert_eq!(reduced.streamed(ItemKind::ToolCall), [raw]);
                    assert_eq!(reduced.completion.outcome(), Outcome::ToolUse);
                    assert_eq!(reduced.items()[0].call(), Some(&expected));
                }
            }
        }
    }

    /// Feeds events without calling finish: an unrelated missing-terminal error could
    /// mask accidental acceptance of the invalid reference under test.
    fn fails_while_feeding(events: Vec<Value>) -> bool {
        let mut decoder = decoder();
        events.into_iter().any(|event| match decoder.feed(event) {
            Err(error) => {
                assert_eq!(error.kind(), ProviderErrorKind::Protocol, "{error:?}");
                true
            }
            Ok(_) => false,
        })
    }

    #[test]
    fn unresolvable_references_are_a_protocol_error() {
        let text = message("text", "checking");
        let call = function("function", "call-stable", "{}");
        let mut cases = vec![
            // A terminal entry cannot take an ID owned by another item kind.
            vec![
                added(0, text.clone()),
                done(0, text),
                added(1, call.clone()),
                done(1, call),
                completed(vec![
                    message("function", "checking"),
                    function("text", "call-stable", "{}"),
                ]),
            ],
            // Omitted item references, or invented positions, cannot pick among items.
            vec![
                added(0, message("first", "")),
                added(1, message("second", "")),
                json!({"type":"response.output_text.delta", "content_index":0, "delta":"ambiguous"}),
            ],
            vec![
                unindexed_added(message("first", "")),
                unindexed_added(message("second", "")),
                json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"ambiguous"}),
            ],
        ];
        for (native, family, index_key) in [
            (message("item", ""), "output_text", "content_index"),
            (
                reasoning("item", ""),
                "reasoning_summary_text",
                "summary_index",
            ),
        ] {
            let mut events = vec![added(0, native)];
            for position in 0..2 {
                let mut delta = json!({"type":format!("response.{family}.delta"),
                    "output_index":0, "item_id":"item", "delta":"part"});
                delta[index_key] = json!(position);
                events.push(delta);
            }
            events.push(json!({"type":format!("response.{family}.delta"), "item_id":"item", "delta":"ambiguous"}));
            cases.push(events);
        }
        // Invalid explicit indices are never treated as missing.
        for invalid in [
            Value::Null,
            json!("0"),
            json!(-1),
            json!(0.5),
            json!(true),
            json!({}),
            json!([]),
        ] {
            for key in ["output_index", "content_index"] {
                let mut delta = json!({"type":"response.output_text.delta", "output_index":0,
                    "content_index":0, "item_id":"text", "delta":"x"});
                delta[key] = invalid.clone();
                cases.push(vec![
                    added(0, message("text", "")),
                    delta,
                    completed(vec![message("text", "x")]),
                ]);
            }
            let mut summary = json!({"type":"response.reasoning_summary_text.delta", "output_index":0,
                "summary_index":0, "item_id":"reason", "delta":"x"});
            summary["summary_index"] = invalid.clone();
            cases.push(vec![
                added(0, reasoning("reason", "")),
                summary,
                completed(vec![reasoning("reason", "x")]),
            ]);
            let mut start = added(0, message("text", "x"));
            start["output_index"] = invalid;
            cases.push(vec![start, completed(vec![message("text", "x")])]);
        }
        for (index, events) in cases.into_iter().enumerate() {
            assert!(fails_while_feeding(events), "case {index} was accepted");
        }
    }

    #[test]
    fn generic_reasoning_parts_infer_kind_from_explicit_wire_owner() {
        let output = json!({"type":"reasoning","id":"r","content":[{"type":"output_text","text":"thinking"}]});
        let part = |kind: &str| {
            json!({"type":format!("response.content_part.{kind}"),"output_index":0,"content_index":0,
                "part":{"type":"output_text","text":"thinking"}})
        };
        let reduced = assemble(vec![
            added(0, json!({"type":"reasoning","id":"r"})),
            part("added"),
            part("done"),
            done(0, output.clone()),
            completed(vec![output.clone()]),
        ])
        .unwrap();
        let item = &reduced.items()[0];
        assert_eq!(
            crate::tests::reasoning_text(item).as_deref(),
            Some("thinking")
        );
        assert_eq!(item.replay().unwrap().payload, output);
    }

    #[test]
    fn compatible_references_assemble_distinct_items_in_order() {
        let check = |mut frames: Vec<Value>, start: u32, expected: &[(&str, &str)]| {
            let output = expected
                .iter()
                .map(|&(id, text)| message(id, text))
                .collect();
            frames.push(completed(output));
            let reduced = assemble(frames).unwrap();
            assert_eq!(reduced.completion.outcome(), Outcome::Answer);
            assert_eq!(reduced.items().len(), expected.len());
            for live in &reduced.blocks {
                assert!(expected.contains(&(live.block.item.as_str(), live.text.as_str())));
            }
            for ((item, &(id, text)), at) in reduced.items().iter().zip(expected).zip(start..) {
                assert_eq!(item.id().as_str(), id);
                assert_eq!(item.position().get(), at);
                assert_eq!(item.text_content().as_deref(), Some(text));
            }
        };
        // The owner of wire index 0 can arrive before or after an unindexed
        // item. Without indices, even reversed fragments resolve by ID.
        let pair = [("a", "first"), ("b", "second")];
        for (owner, by_index) in [(None, false), (Some("a"), true), (Some("b"), false)] {
            let bind = |id, mut frame: Value| {
                if owner == Some(id) {
                    frame["output_index"] = json!(0);
                    if by_index {
                        frame.as_object_mut().unwrap().remove("item_id");
                    }
                }
                frame
            };
            let starts = pair.map(|(id, _)| bind(id, unindexed_added(message(id, ""))));
            let fragments = pair.map(|(id, text)| bind(id, delta(id, text)));
            let ends = pair.map(|(id, text)| bind(id, unindexed_done(message(id, text))));
            let frames = starts
                .into_iter()
                .chain(fragments.into_iter().rev())
                .chain(ends.into_iter().rev())
                .collect();
            check(frames, 0, &pair);
        }
        // No added event is necessary. A late wire index binds the identity
        // without moving the local position assigned when it opened.
        let mut first = delta("a", "hello ");
        first["output_index"] = json!(0);
        check(vec![first, delta("a", "world")], 0, &[("a", "hello world")]);
        let mut late = delta("a", "hello");
        late["output_index"] = json!(7);
        let frames = vec![
            unindexed_added(message("a", "")),
            late,
            done(7, message("a", "hello")),
        ];
        check(frames, 0, &[("a", "hello")]);

        // Equal content never joins different identities, even if one or
        // both appear only at the terminal, or only in done events before it.
        let a = message("a", "same");
        let b = message("b", "same");
        for frames in [
            vec![],
            vec![done(0, a.clone()), done(1, b.clone())],
            vec![unindexed_done(a.clone()), unindexed_done(b.clone())],
            vec![
                added(0, a.clone()),
                done(0, a.clone()),
                added(1, b.clone()),
                done(1, b),
            ],
        ] {
            check(frames, 0, &[("a", "same"), ("b", "same")]);
        }
        check(
            vec![added(0, a.clone()), done(0, a)],
            1,
            &[("fresh", "same"), ("a", "same")],
        );
    }

    #[test]
    fn lazy_item_done_starts_all_supported_item_kinds() {
        let output = vec![
            reasoning("reason", "plan"),
            message("text", "checking"),
            function("function", "call-stable", r#"{"key":"value"}"#),
        ];
        let mut events: Vec<_> = output.iter().cloned().map(unindexed_done).collect();
        events.push(completed(output));
        let reduced = assemble(events).unwrap();
        assert_eq!(reduced.completion.outcome(), Outcome::ToolUse);
        let items = reduced.items();
        assert_eq!(items.len(), 3);
        assert_eq!(
            crate::tests::reasoning_text(&items[0]).as_deref(),
            Some("plan")
        );
        assert_eq!(items[1].text_content().as_deref(), Some("checking"));
        assert_eq!(items[2].call().unwrap().id(), "call-stable");
    }

    #[test]
    fn a_delta_naming_an_earlier_id_streams_under_the_current_call_item() {
        let mut decoder = decoder();
        for id in ["earlier", "current"] {
            decoder
                .feed(added(0, function(id, "same-call", "")))
                .unwrap();
        }
        let events = decoder
            .feed(json!({"type":"response.function_call_arguments.delta",
            "item_id":"earlier", "delta":"{}"}))
            .unwrap();
        let [ResponseEvent::Delta { block, .. }] = events.as_slice() else {
            panic!()
        };
        assert_eq!(block.item.as_str(), "current");
    }

    #[test]
    fn terminal_regenerated_ids_replace_the_streamed_items() {
        let streamed = [
            reasoning("reason-stream", "plan"),
            message("text-stream", "checking"),
            function("function-stream", "call-stable", r#"{"a":1,"b":2}"#),
        ];
        let mut terminal = vec![
            reasoning("reason-terminal", "plan"),
            message("text-terminal", "checking"),
            function("function-terminal", "call-stable", r#"{ "b": 2, "a": 1 }"#),
        ];
        terminal[1]["content"][0]["annotations"] =
            json!([{"type":"url_citation", "url":"https://example.invalid/"}]);
        let mut events = Vec::new();
        for (position, item) in streamed.iter().enumerate() {
            events.push(added(position, item.clone()));
            events.push(done(position, item.clone()));
        }
        events.push(completed(terminal));
        let reduced = assemble(events).unwrap();
        assert_eq!(reduced.completion.outcome(), Outcome::ToolUse);
        let items = reduced.items();
        let ids: Vec<_> = items.iter().map(|item| item.id().as_str()).collect();
        assert_eq!(
            ids,
            ["reason-terminal", "text-terminal", "function-terminal"]
        );
        let call = items[2].call().unwrap();
        assert_eq!(call.id(), "call-stable");
        assert_eq!(
            Value::Object(call.arguments().clone()),
            json!({"a":1, "b":2})
        );
    }

    /// A cut stream whose message part was announced empty and never filled holds a
    /// message with no text, which is refused.
    #[test]
    fn a_cut_stream_whose_part_was_announced_empty_is_refused() {
        let text = json!({"type":"message", "id":"msg", "role":"assistant", "content":[]});
        let refused = assemble(vec![
            added(0, text),
            json!({"type":"response.content_part.added", "item_id":"msg", "output_index":0,
                "content_index":0, "part":{"type":"output_text", "text":""}}),
            json!({"type":"response.incomplete", "response":{"status":"incomplete",
                "incomplete_details":{"reason":"max_output_tokens"}, "output":[]}}),
        ]);
        let kind = refused.err().map(|error| error.kind());
        assert_eq!(kind, Some(ProviderErrorKind::Protocol));
    }
}
