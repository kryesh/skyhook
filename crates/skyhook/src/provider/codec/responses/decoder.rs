//! Native events onto output items. Each item keeps what streamed for it and the
//! latest native statement of it: its `output_item.done`, then its entry in the
//! terminal output.
use super::events::Event;
use super::native::{self, ItemStatus, NativeItem, PartType, is_foreign};
use super::*;
use crate::provider::codec::{common::tagged, errors};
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
    pub(super) arguments: String,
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
            completed: false,
        }
    }

    pub(crate) fn decode(&mut self, event: &SseEvent) -> Result<Vec<ResponseEvent>, ProviderError> {
        if event.data.trim() == "[DONE]" {
            return if self.completed {
                Ok(vec![])
            } else {
                Err(NATIVE.error("[DONE] before terminal response"))
            };
        }
        let value: Value =
            serde_json::from_str(&event.data).map_err(|_| NATIVE.error("invalid SSE JSON"))?;
        let kind = value.get("type").and_then(Value::as_str);
        if kind.is_some_and(|kind| self.metadata_events.contains(&kind)) {
            return Ok(vec![]);
        }
        if let Some(name) = &event.event
            && !name.is_empty()
            && name != "message"
            && Some(name.as_str()) != kind
        {
            return Err(NATIVE.error("SSE event name disagrees with payload type"));
        }
        self.feed(value)
    }

    /// Feed a native Responses event. Only consumed fields are interpreted;
    /// statements stay whole, including unknown vendor extensions used by replay.
    pub(crate) fn feed(&mut self, event: Value) -> Result<Vec<ResponseEvent>, ProviderError> {
        if self.completed {
            return Err(NATIVE.error("event after terminal response"));
        }
        let mut events = Vec::new();
        let event = &event;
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
                    .get("item")
                    .ok_or_else(|| NATIVE.error("missing item"))?;
                if is_foreign(raw) {
                    return Ok(events);
                }
                let native = NativeItem::parse(raw)?;
                let at = self.item(Some(native.id), wire, native.kind)?;
                if kind == Event::ItemDone {
                    let item = self.items.get_mut(&at).expect("resolved item");
                    item.state(raw, native.status);
                }
            }
            Event::TextDelta
            | Event::RefusalDelta
            | Event::ReasoningDelta
            | Event::SummaryDelta
            | Event::ArgumentsDelta => {
                let (at, part) = self.part(event, kind, wire)?;
                let text = NATIVE.string(event, "delta")?;
                let item = &mut self.items.get_mut(&at).expect("resolved item");
                match kind {
                    Event::ArgumentsDelta => item.arguments.push_str(text),
                    _ => item.parts.entry(part).or_default().push_str(text),
                }
                events.push(item.delta(part, text));
            }
            Event::ArgumentsDone => {
                let (at, _) = self.part(event, kind, wire)?;
                let text = NATIVE.string(event, "arguments")?;
                // A placeholder `done` carries no input.
                if !arguments(text).is_ok_and(|arguments| arguments.is_empty()) {
                    self.items.get_mut(&at).expect("resolved item").arguments = text.into();
                }
            }
            Event::TextDone | Event::RefusalDone | Event::ReasoningDone | Event::SummaryDone => {
                let (at, part) = self.part(event, kind, wire)?;
                let text = match kind {
                    Event::ReasoningDone => reasoning_text(event)?,
                    Event::RefusalDone => NATIVE.string(event, "refusal")?,
                    _ => NATIVE.string(event, "text")?,
                };
                let item = self.items.get_mut(&at).expect("resolved item");
                item.parts.insert(part, text.into());
            }
            Event::PartAdded
            | Event::PartDone
            | Event::ReasoningPartAdded
            | Event::ReasoningPartDone
            | Event::SummaryPartAdded
            | Event::SummaryPartDone => {
                let (at, part) = self.part(event, kind, wire)?;
                let content = event
                    .get("part")
                    .ok_or_else(|| NATIVE.error("missing content part"))?;
                let item = self.items.get_mut(&at).expect("resolved item");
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
                    events.push(item.delta(part, text));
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
    ) -> Result<usize, ProviderError> {
        let at = match (self.find(id, wire), id) {
            (Some(at), _) => at,
            (None, Some(id)) => {
                let id = ItemId::try_from(id.to_owned())
                    .map_err(|_| NATIVE.error("empty output item ID"))?;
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
                    arguments: String::new(),
                    statement: None,
                    status: None,
                };
                self.items.insert(at, item);
                at
            }
            (None, None) => {
                let open: Vec<_> = self
                    .items
                    .iter()
                    .filter(|(_, item)| item.kind == kind && item.statement.is_none())
                    .map(|(at, _)| *at)
                    .collect();
                let [at] = open[..] else {
                    return Err(NATIVE.error("ambiguous or missing output item reference"));
                };
                at
            }
        };
        let item = self.items.get_mut(&at).expect("resolved item");
        if item.kind != kind {
            return Err(NATIVE.error("event does not match output item kind"));
        }
        if let (None, Some(wire)) = (item.wire, wire) {
            item.wire = Some(wire);
            self.wires.entry(wire).or_insert(at);
        }
        Ok(at)
    }

    fn part(
        &mut self,
        event: &Value,
        kind: Event,
        wire: Option<usize>,
    ) -> Result<(usize, usize), ProviderError> {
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
        let at = self.item(id, wire, expected)?;
        if expected == ItemKind::ToolCall {
            return Ok((at, 0));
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
                let begun: Vec<_> = self.items[&at]
                    .parts
                    .keys()
                    .filter_map(|&part| match expected {
                        ItemKind::Reasoning => (in_content(part) != summary).then_some(part / 2),
                        _ => Some(part),
                    })
                    .collect();
                match begun[..] {
                    [] => 0,
                    [only] => only,
                    _ => return Err(NATIVE.error("ambiguous missing content index")),
                }
            }
        };
        let part = match expected {
            ItemKind::Reasoning => reasoning_position(index, !summary)?,
            _ => index,
        };
        Ok((at, part))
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
    pub(super) fn state(&mut self, raw: &Value, status: Option<ItemStatus>) {
        self.status = status.or(self.status);
        let Some(earlier) = self.statement.replace(raw.clone()) else {
            return;
        };
        match self.kind {
            ItemKind::ToolCall => {
                if let Ok(arguments) = native::item_arguments(&earlier)
                    && !arguments.is_empty()
                {
                    self.arguments = Value::Object(arguments).to_string();
                }
            }
            kind => {
                let said = final_parts(raw, kind).unwrap_or_default();
                if let Ok(parts) = final_parts(&earlier, kind) {
                    let unsaid = parts
                        .into_iter()
                        .filter(|(part, _)| !said.contains_key(part));
                    self.parts.extend(unsaid);
                }
            }
        }
    }

    pub(super) fn block_ref(&self, part: usize) -> BlockRef {
        BlockRef {
            item: self.id.clone(),
            block: BlockId::try_from(super::native::part_id(self.kind, part))
                .expect("part ids are nonblank"),
        }
    }

    fn delta(&self, part: usize, text: &str) -> ResponseEvent {
        ResponseEvent::Delta {
            block: self.block_ref(part),
            kind: self.kind,
            text: text.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use crate::provider::http::transport::tests::sse;
    use skyhook_display::provider::ProviderErrorKind;
    use skyhook_display::provider::protocol::Position;

    fn feed_into(
        decoder: &mut Decoder,
        events: &mut Vec<ResponseEvent>,
        frames: impl IntoIterator<Item = Value>,
    ) {
        for frame in frames {
            events.extend(decoder.feed(frame).unwrap());
        }
    }

    #[test]
    fn malformed_calls_are_discarded_only_on_abnormal_stop() {
        let call = |arguments: Option<&str>| {
            let mut call =
                json!({"type":"function_call", "id":"f", "call_id":"call", "name":"run"});
            if let Some(arguments) = arguments {
                call["arguments"] = json!(arguments);
            }
            call
        };
        for (reason, cut) in [
            ("max_output_tokens", CutReason::MaxTokens),
            ("content_filter", CutReason::Refusal),
        ] {
            let mut decoder = decoder();
            let mut events = Vec::new();
            feed_into(
                &mut decoder,
                &mut events,
                [
                    added(0, call(None)),
                    json!({"type":"response.function_call_arguments.delta", "item_id":"f", "delta":"{"}),
                    json!({"type":"response.function_call_arguments.done", "item_id":"f", "arguments":"{"}),
                    done(0, call(Some("{"))),
                ],
            );
            events.extend(
                decoder
                    .feed(json!({"type":"response.incomplete", "response":{
                    "status":"incomplete", "output":[], "incomplete_details":{"reason":reason}}}))
                    .unwrap(),
            );
            let reduced = reduce(events);
            // The call streamed but never became executable.
            assert_eq!(reduced.streamed(ItemKind::ToolCall), ["{"]);
            assert_eq!(reduced.completion.outcome(), Outcome::Cut(cut));
            assert!(reduced.items().is_empty());
        }
        // A normal terminal fails them, restated or omitted.
        for output in [vec![call(Some("{"))], vec![]] {
            let mut decoder = decoder();
            decoder.feed(added(0, call(Some("{")))).unwrap();
            assert!(decoder.feed(done(0, call(Some("{")))).unwrap().is_empty());
            assert!(decoder.feed(completed(output)).is_err());
        }
        // Truncated arguments under a final item that omits them are discarded by
        // an abnormal stop, and fail a normal one.
        let mut final_item = function("fc_1", "call_1", "");
        final_item.as_object_mut().unwrap().remove("arguments");
        let prefix = || {
            vec![
                added(0, function("fc_1", "call_1", "")),
                json!({"type":"response.function_call_arguments.delta", "output_index":0,
                    "item_id":"fc_1", "delta":"{\"path\":"}),
                done(0, final_item.clone()),
            ]
        };
        let mut events = prefix();
        events.push(
            json!({"type":"response.incomplete", "response":{"status":"incomplete",
            "incomplete_details":{"reason":"max_output_tokens"}, "output":[final_item.clone()]}}),
        );
        let reduced = assemble(events).unwrap();
        assert_eq!(
            (reduced.completion.outcome(), reduced.items().len()),
            (Outcome::Cut(CutReason::MaxTokens), 0)
        );
        let mut events = prefix();
        events.push(completed(vec![final_item.clone()]));
        assert!(assemble(events).is_err());
    }

    #[test]
    fn out_of_order_items_keep_provider_indices_and_authoritative_blocks() {
        let mut decoder = decoder();
        let mut events = Vec::new();
        let reasoning = reasoning_item();
        let text = message("msg_1", "authoritative");
        feed_into(
            &mut decoder,
            &mut events,
            [
                added(1, message("msg_1", "")),
                added(0, reasoning.clone()),
                json!({"type":"response.output_text.delta", "output_index":1, "item_id":"msg_1", "content_index":0, "delta":"authoritative"}),
                done(1, text.clone()),
                completed(vec![reasoning, text]),
            ],
        );
        let reduced = reduce(events);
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
        assert!(decoder.finish().unwrap().is_empty());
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
    fn a_final_item_without_arguments_keeps_the_streamed_ones() {
        let streamed = |final_arguments: Option<Value>, done_event: bool| {
            let mut final_item = function("fc_1", "call_1", "");
            match final_arguments {
                Some(arguments) => final_item["arguments"] = arguments,
                None => {
                    final_item.as_object_mut().unwrap().remove("arguments");
                }
            }
            let mut events = vec![
                added(0, function("fc_1", "call_1", "")),
                json!({"type":"response.function_call_arguments.delta", "output_index":0,
                    "item_id":"fc_1", "delta":"{\"path\":\"/etc\"}"}),
            ];
            if done_event {
                events.push(json!({"type":"response.function_call_arguments.done",
                    "output_index":0, "item_id":"fc_1", "arguments":"{\"path\":\"/etc\"}"}));
            }
            events.extend([done(0, final_item.clone()), completed(vec![final_item])]);
            let reduced = assemble(events).unwrap();
            assert_eq!(reduced.completion.outcome(), Outcome::ToolUse);
            let call = reduced.items()[0].call().expect("expected a tool call");
            Value::Object(call.arguments().clone())
        };
        // Missing, blank, and placeholder values that decode to `{}`.
        for final_arguments in [None, Some(json!("")), Some(json!("{}"))] {
            for done_event in [false, true] {
                assert_eq!(
                    streamed(final_arguments.clone(), done_event),
                    json!({"path":"/etc"}),
                    "{final_arguments:?}"
                );
            }
        }
        // Arguments sent as a decoded object are the call's input.
        assert_eq!(
            streamed(Some(json!({"path":"/etc"})), false),
            json!({"path":"/etc"})
        );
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
    fn arguments_must_be_an_object_or_its_text() {
        let item = |arguments: Value| {
            json!({"type":"function_call", "id":"fc_1", "call_id":"call_1",
                "name":"lookup", "arguments":arguments, "status":"completed"})
        };
        // Terminal-only output with object arguments.
        let reduced = assemble(vec![completed(vec![item(json!({"path":"/etc"}))])]).unwrap();
        let call = reduced.items()[0].call().expect("expected a tool call");
        assert_eq!(
            Value::Object(call.arguments().clone()),
            json!({"path":"/etc"})
        );
        // Other non-string types are not arguments.
        for arguments in [json!([1]), json!(5), json!(true)] {
            assert!(
                assemble(vec![completed(vec![item(arguments.clone())])]).is_err(),
                "{arguments}"
            );
        }
    }

    #[test]
    fn placeholder_arguments_done_is_ignored_before_or_after_real_arguments() {
        let delta = |text: &str| {
            json!({"type":"response.function_call_arguments.delta", "output_index":0,
                "item_id":"fc_1", "delta":text})
        };
        let args_done = |text: &str| {
            json!({"type":"response.function_call_arguments.done", "output_index":0,
                "item_id":"fc_1", "arguments":text})
        };
        let real = function("fc_1", "call_1", "{\"p\":1}");
        for events in [
            vec![delta("{\"p\":1}"), args_done("{\"p\":1}"), args_done("{}")],
            vec![args_done("{}"), delta("{\"p\":1}")],
            vec![args_done("{}")],
        ] {
            let mut all = vec![added(0, function("fc_1", "call_1", ""))];
            all.extend(events);
            all.extend([done(0, real.clone()), completed(vec![real.clone()])]);
            let reduced = assemble(all).unwrap();
            let call = reduced.items()[0].call().expect("expected a tool call");
            assert_eq!(Value::Object(call.arguments().clone()), json!({"p":1}));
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
    fn tool_argument_events_resolve_by_native_item_id() {
        let call = function("function", "call-stable", r#"{"key":"value"}"#);
        let arguments = |kind: &str, field: &str, value: Value| json!({"type":format!("response.function_call_arguments.{kind}"), "item_id":"function", field:value});
        let reduced = assemble(vec![
            added(0, function("function", "call-stable", "")),
            arguments("delta", "delta", json!("{\"key\":")),
            arguments("delta", "delta", json!("\"value\"}")),
            arguments("done", "arguments", call["arguments"].clone()),
            unindexed_done(call.clone()),
            completed(vec![call]),
        ])
        .unwrap();
        assert_eq!(reduced.completion.outcome(), Outcome::ToolUse);
        assert_eq!(
            reduced.streamed(ItemKind::ToolCall),
            ["{\"key\":\"value\"}"]
        );
        let call = reduced.items()[0].call().unwrap();
        assert_eq!(call.id(), "call-stable");
        assert_eq!(
            Value::Object(call.arguments().clone()),
            json!({"key":"value"})
        );
        // By output index, with the call's identity arriving only at item end.
        let arguments = json!("{\"query\":\"rust\"}");
        let reduced = assemble(vec![
            added(
                0,
                json!({"id":"fc_1","type":"function_call","arguments":""}),
            ),
            json!({"type":"response.function_call_arguments.delta", "output_index":0,
                "item_id":"fc_1", "delta":arguments}),
            json!({"type":"response.function_call_arguments.done", "output_index":0,
                "item_id":"fc_1", "arguments":arguments}),
            done(0, call_item()),
            completed(vec![call_item()]),
        ])
        .unwrap();
        assert_eq!(reduced.completion.outcome(), Outcome::ToolUse);
        assert_eq!(
            reduced.streamed(ItemKind::ToolCall),
            [arguments.as_str().unwrap()]
        );
        assert_eq!(reduced.items()[0].call().unwrap().name(), "search");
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
        let streamed = |items: &[Value]| -> Vec<Value> {
            items
                .iter()
                .enumerate()
                .flat_map(|(position, item)| {
                    [added(position, item.clone()), done(position, item.clone())]
                })
                .collect()
        };
        let with = |mut events: Vec<Value>, terminal: Vec<Value>| {
            events.push(completed(terminal));
            events
        };
        let mut cases = vec![
            // A terminal entry cannot take an ID owned by another item kind.
            with(
                streamed(&[
                    message("text", "checking"),
                    function("function", "call-stable", "{}"),
                ]),
                vec![
                    message("function", "checking"),
                    function("text", "call-stable", "{}"),
                ],
            ),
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
        let same = |id| message(id, "same");
        let pair = |a, b| vec![same(a), same(b)];
        let (first, second) = (
            message("message-a", "first"),
            message("message-b", "second"),
        );
        let (retained, fresh) = (same("retained"), same("fresh"));
        // Expected (id, position when asserted, text).
        let cases = vec![
            // Missing output indices preserve distinct identity and order.
            (
                vec![
                    unindexed_added(message("message-a", "")),
                    unindexed_added(message("message-b", "")),
                    delta("message-b", "second"),
                    delta("message-a", "first"),
                    unindexed_done(second.clone()),
                    unindexed_done(first.clone()),
                    completed(vec![first, second]),
                ],
                vec![
                    ("message-a", Some(0), "first"),
                    ("message-b", Some(1), "second"),
                ],
            ),
            // A lazy text start from a delta needs no added event.
            (
                vec![
                    json!({"type":"response.output_text.delta", "output_index":0,
                        "item_id":"lazy-message", "delta":"hello "}),
                    delta("lazy-message", "world"),
                    completed(vec![message("lazy-message", "hello world")]),
                ],
                vec![("lazy-message", None, "hello world")],
            ),
            // An omitted output index can be established later by identity.
            (
                vec![
                    unindexed_added(message("msg", "")),
                    json!({"type":"response.output_text.delta","item_id":"msg","output_index":7,"delta":"hello"}),
                    done(7, message("msg", "hello")),
                    completed(vec![message("msg", "hello")]),
                ],
                vec![("msg", Some(0), "hello")],
            ),
            // An explicit wire owner precedes unbound items.
            (
                vec![
                    added(0, message("first", "")),
                    unindexed_added(message("second", "")),
                    json!({"type":"response.output_text.delta","output_index":0,"delta":"hello"}),
                    done(0, message("first", "hello")),
                    unindexed_done(message("second", "world")),
                    completed(vec![message("first", "hello"), message("second", "world")]),
                ],
                vec![("first", None, "hello"), ("second", None, "world")],
            ),
            // An unbound item takes local position 0; a later wire index 0 names
            // a different item, which takes the next local position.
            (
                vec![
                    unindexed_added(message("first", "")),
                    added(0, message("second", "")),
                    json!({"type":"response.output_text.delta","output_index":0,"item_id":"second","delta":"world"}),
                    delta("first", "hello"),
                    unindexed_done(message("first", "hello")),
                    done(0, message("second", "world")),
                    completed(vec![message("first", "hello"), message("second", "world")]),
                ],
                vec![("first", Some(0), "hello"), ("second", Some(1), "world")],
            ),
            // Equal terminal-only, done-only (with or without indices) and
            // unchanged streamed items remain distinct.
            (
                vec![completed(pair("first", "second"))],
                vec![("first", None, "same"), ("second", None, "same")],
            ),
            (
                vec![
                    done(0, same("first")),
                    done(1, same("second")),
                    completed(pair("first", "second")),
                ],
                vec![("first", None, "same"), ("second", None, "same")],
            ),
            (
                vec![
                    unindexed_done(same("first")),
                    unindexed_done(same("second")),
                    completed(pair("first", "second")),
                ],
                vec![("first", None, "same"), ("second", None, "same")],
            ),
            (
                vec![
                    added(0, same("first")),
                    done(0, same("first")),
                    added(1, same("second")),
                    done(1, same("second")),
                    completed(pair("first", "second")),
                ],
                vec![("first", None, "same"), ("second", None, "same")],
            ),
            // A stable terminal id keeps its item and a new one is another item,
            // in the terminal's order.
            (
                vec![
                    added(0, retained.clone()),
                    done(0, retained.clone()),
                    completed(vec![fresh, retained]),
                ],
                vec![("fresh", None, "same"), ("retained", None, "same")],
            ),
        ];
        for (index, (events, expected)) in cases.into_iter().enumerate() {
            let reduced = assemble(events).unwrap();
            assert_eq!(reduced.completion.outcome(), Outcome::Answer);
            let items = reduced.items();
            assert_eq!(items.len(), expected.len(), "case {index}");
            for (item, (id, position, text)) in items.iter().zip(expected) {
                assert_eq!(item.id().as_str(), id, "case {index}");
                assert_eq!(item.text_content().as_deref(), Some(text), "case {index}");
                if let Some(position) = position {
                    assert_eq!(item.position(), Position::from(position), "case {index}");
                }
            }
        }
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
