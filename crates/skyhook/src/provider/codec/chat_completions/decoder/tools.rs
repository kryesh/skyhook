//! Assemble sequential tool-call fragments into calls with usable IDs.
use super::super::{NATIVE, wire};
use super::{Block, Decoder, Settlement};
use crate::provider::codec::common::{self, parse_tool_arguments};
use serde_json::{Map, Value};
use skyhook_display::provider::{
    ProviderError,
    protocol::{ItemKind, ResponseEvent, ToolCall},
};
use std::collections::BTreeMap;

/// Hex digits of the digest that derived call IDs share.
const CALL_ID_ORIGIN_LEN: usize = 16;

#[derive(Default)]
pub(super) struct Tool {
    id: String,
    name: String,
    arguments: String,
}

/// Supplied IDs belong to their first occurrence. Derived IDs already differ
/// by block position, so they need only avoid the supplied IDs.
pub(super) struct CallIds<'a> {
    supplied: BTreeMap<&'a str, usize>,
    origin: Option<String>,
}

impl Decoder {
    /// Apply a delta's tool fragments.
    pub(super) fn tool_deltas(
        &mut self,
        calls: &[wire::ToolDelta],
        events: &mut Vec<ResponseEvent>,
    ) {
        for call in calls {
            let index = self.tool_index(call);
            // One delta may carry a header and argument fragments for the
            // same index. Apply each entry in wire order, not as a map.
            let id = *self.tool_ids.entry(index).or_insert_with(|| {
                let id = self.blocks.len();
                self.blocks.push(Block::Tool(Tool::default()));
                id
            });
            self.last_tool = Some(index);
            let Block::Tool(tool) = &mut self.blocks[id] else {
                unreachable!()
            };
            let id_fragment = call.id.as_deref();
            let name_fragment = call.function.name.as_deref();
            // A late ID can identify an anonymous header. With an explicit
            // index, the first ID says nothing about the name fragments.
            let header_repeated = !tool.arguments.is_empty()
                || call.function.arguments.is_some()
                || id_fragment.is_some_and(|fragment| {
                    !fragment.is_empty() && (call.index.is_none() || fragment == tool.id)
                });
            for (current, fragment) in
                [(&mut tool.id, id_fragment), (&mut tool.name, name_fragment)]
            {
                if let Some(fragment) = fragment
                    && !(header_repeated && fragment == current.as_str())
                {
                    current.push_str(fragment);
                }
            }
            if let Some(fragment) = &call.function.arguments {
                tool.arguments.push_str(fragment);
                if !fragment.is_empty() {
                    events.push(common::delta(id, ItemKind::ToolCall, fragment.clone()));
                }
            }
        }
    }

    /// A whole list names the calls that stand. Match IDs before positions so
    /// additions and reordered calls do not displace calls we already know.
    pub(super) fn whole_calls(
        &mut self,
        calls: Vec<wire::ToolDelta>,
        events: &mut Vec<ResponseEvent>,
    ) -> Result<(), ProviderError> {
        self.last_tool = None;
        let mut positions = std::mem::take(&mut self.tool_ids);
        let mut named: BTreeMap<_, _> = calls
            .iter()
            .filter_map(|call| call.id.as_ref())
            .filter(|id| !id.trim().is_empty())
            .map(|id| (id.clone(), None))
            .collect();
        positions.retain(|_, block| {
            let Block::Tool(tool) = &self.blocks[*block] else {
                unreachable!()
            };
            let Some(first) = named.get_mut(&tool.id) else {
                return true;
            };
            *first.get_or_insert(*block) != *block
        });
        for (slot, call) in (0..).zip(calls) {
            let index = call.index.unwrap_or(slot);
            let id = call.id.filter(|id| !id.trim().is_empty());
            let existing = id.as_ref().and_then(|id| named[id]).or_else(|| {
                let block = *positions.get(&index)?;
                let Block::Tool(tool) = &self.blocks[block] else {
                    unreachable!()
                };
                if id.as_deref().is_some_and(|id| !tool.can_identify_as(id)) {
                    return None;
                }
                positions.remove(&index)
            });
            let block = existing.unwrap_or_else(|| {
                self.blocks.push(Block::Tool(Tool::default()));
                self.blocks.len() - 1
            });
            let Block::Tool(tool) = &mut self.blocks[block] else {
                unreachable!()
            };
            let fragment = tool.complete(id, call.function)?;
            if self.settlement != Settlement::Open && (existing.is_none() || !fragment.is_empty()) {
                return Err(NATIVE.error("output received after finish_reason"));
            }
            if !fragment.is_empty() {
                events.push(common::delta(
                    block,
                    ItemKind::ToolCall,
                    fragment.to_owned(),
                ));
            }
            if let Some(first) = named.get_mut(&tool.id) {
                first.get_or_insert(block);
            }
            self.tool_ids.insert(index, block);
            self.last_tool = Some(index);
        }
        for block in positions.into_values() {
            self.blocks[block] = Block::Omitted;
        }
        Ok(())
    }

    /// The wire index of a tool fragment. Unindexed fragments continue the latest
    /// call unless their ID, name, or a new object shows a different call.
    fn tool_index(&self, call: &wire::ToolDelta) -> u64 {
        if let Some(index) = call.index {
            return index;
        }
        // Server indices are arbitrary; never overflow.
        let next = || {
            self.tool_ids
                .keys()
                .next_back()
                .map_or(Some(0), |index| index.checked_add(1))
                .unwrap_or_else(|| {
                    (0..)
                        .find(|index| !self.tool_ids.contains_key(index))
                        .expect("fewer calls than indices")
                })
        };
        let Some(index) = self.last_tool else {
            return next();
        };
        let Block::Tool(tool) = &self.blocks[self.tool_ids[&index]] else {
            unreachable!()
        };
        if tool.starts_new(call) { next() } else { index }
    }

    pub(super) fn call_ids(&self) -> CallIds<'_> {
        let mut supplied = BTreeMap::new();
        for (index, block) in self.blocks.iter().enumerate() {
            if let Block::Tool(tool) = block
                && !tool.id.trim().is_empty()
            {
                supplied.entry(tool.id.as_str()).or_insert(index);
            }
        }
        CallIds {
            supplied,
            origin: None,
        }
    }

    pub(super) fn tool_call(
        &self,
        index: usize,
        ids: &mut CallIds<'_>,
        tool: &Tool,
    ) -> Result<ToolCall, ProviderError> {
        let id = if ids.supplied.get(tool.id.as_str()) == Some(&index) {
            tool.id.clone()
        } else {
            let origin = ids.origin.get_or_insert_with(|| self.call_id_origin());
            std::iter::once(format!("call_{origin}_{index}"))
                .chain((1..).map(|n| format!("call_{origin}_{index}_{n}")))
                .find(|candidate| !ids.supplied.contains_key(candidate.as_str()))
                .expect("an unused ID exists")
        };
        ToolCall::new(id, &tool.name, Value::Object(tool.input()?))
            .map_err(|error| NATIVE.error(error))
    }

    /// Deterministic origin for missing IDs: a digest of the request and the
    /// response ID (or content), so IDs differ across turns and stay hex.
    fn call_id_origin(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(self.request.to_bytes());
        hasher.update(self.model.as_bytes());
        match &self.response_id {
            Some(id) => {
                hasher.update(b"i");
                hasher.update(id.as_bytes());
            }
            None => {
                for block in &self.blocks {
                    let (tag, parts): (&[u8], [&str; 3]) = match block {
                        Block::Omitted => continue,
                        Block::Text(text) => (b"t", [text, "", ""]),
                        Block::Reasoning(text) => (b"r", [text, "", ""]),
                        Block::Native { object, shape } => (b"r", [shape.text(object), "", ""]),
                        Block::Tool(tool) => (b"c", [&tool.id, &tool.name, &tool.arguments]),
                    };
                    hasher.update(tag);
                    for part in parts {
                        hasher.update((part.len() as u64).to_le_bytes());
                        hasher.update(part.as_bytes());
                    }
                }
            }
        }
        let digest = skyhook_media::BlobDigest::from_bytes(hasher.finalize().into());
        digest.to_string()[..CALL_ID_ORIGIN_LEN].to_owned()
    }
}

impl Tool {
    /// Position can supply a late ID or finish a fragment, but cannot rename
    /// a complete call.
    fn can_identify_as(&self, id: &str) -> bool {
        self.id.trim().is_empty() || (id.starts_with(&self.id) && self.complete_input().is_none())
    }

    fn complete_input(&self) -> Option<Map<String, Value>> {
        (!self.arguments.trim().is_empty())
            .then(|| parse_tool_arguments(&self.arguments))
            .flatten()
    }

    /// Only the unstreamed suffix needs a delta. The completed object must
    /// agree even when its JSON spelling changed.
    fn complete(
        &mut self,
        id: Option<String>,
        function: wire::Function,
    ) -> Result<&str, ProviderError> {
        if let Some(id) = id {
            self.id = id;
        }
        let name = function
            .name
            .filter(|name| *name != self.name && !name.trim().is_empty());
        let full = function
            .arguments
            .filter(|args| *args != self.arguments && !args.trim().is_empty());
        if name.is_none() && full.is_none() {
            return Ok("");
        }
        let input = self.complete_input();
        if let Some(name) = name {
            if !self.name.trim().is_empty() && (input.is_some() || !name.starts_with(&self.name)) {
                return Err(NATIVE.error("conflicting tool call headers"));
            }
            self.name = name;
        }
        let Some(full) = full else {
            return Ok("");
        };
        if let Some(input) = input {
            return if parse_tool_arguments(&full).as_ref() == Some(&input) {
                Ok("")
            } else {
                Err(NATIVE.error("conflicting tool call arguments"))
            };
        }
        let start = if full.starts_with(&self.arguments) {
            self.arguments.len()
        } else {
            full.len()
        };
        self.arguments = full;
        Ok(&self.arguments[start..])
    }

    fn starts_new(&self, call: &wire::ToolDelta) -> bool {
        let id_differs = call
            .id
            .as_deref()
            .is_some_and(|id| !id.is_empty() && id != self.id);
        let new_name = call
            .function
            .name
            .as_deref()
            .filter(|name| !name.is_empty());
        if (id_differs && !self.id.is_empty())
            || new_name.is_some_and(|new_name| !self.name.is_empty() && new_name != self.name)
        {
            return true;
        }
        // Only a late ID or a named object could start another call here.
        // Ordinary argument fragments never need the accumulated JSON parsed.
        let new_object = new_name.is_some()
            && call
                .function
                .arguments
                .as_deref()
                .is_some_and(|fragment| fragment.trim_start().starts_with('{'));
        (id_differs || new_object) && self.complete_input().is_some()
    }

    pub(super) fn input(&self) -> Result<Map<String, Value>, ProviderError> {
        if self.name.trim().is_empty() {
            return Err(NATIVE.error("tool call has no function name"));
        }
        parse_tool_arguments(&self.arguments)
            .ok_or_else(|| NATIVE.error("invalid tool arguments JSON"))
    }
}

#[cfg(test)]
mod tests {
    use super::super::ReasoningFormat;
    use super::super::tests::*;
    use serde_json::{Value, json};
    use skyhook_display::provider::protocol::{ItemKind, Outcome};
    use std::collections::BTreeSet;

    #[test]
    fn unusable_tool_calls_are_rejected_at_the_finish() {
        for function in [
            json!({"arguments":"{}"}),
            json!({"name":"run","arguments":"{"}),
            json!({"name":"run","arguments":[1]}),
            json!({"name":"run","arguments":5}),
            json!({"name":"run","arguments":true}),
        ] {
            let mut decoder = decoder();
            decoder
                .decode(&tool_delta(json!([{"function": function}])))
                .unwrap();
            assert!(decoder.decode(&end("tool_calls")).is_err(), "{function}");
            assert!(decoder.finish().is_err());
        }
    }

    #[test]
    fn loose_tool_calls_are_repaired() {
        let calls = json!([
            {"index":"0","type":"custom","id":"a","function":{"name":"server.tool","arguments":""}},
            {"index":null,"id":"b","function":{"name":"two","arguments":{"n":1}},"unknown":1}
        ]);
        let (items, _, _) = decode(vec![tool_delta(calls), end("tool_calls")]);
        assert_eq!(
            contents(&items),
            [
                tool("a", "server.tool", json!({})),
                tool("b", "two", json!({"n":1}))
            ]
        );
    }

    #[test]
    fn synthesized_ids_never_collide_with_supplied_ones() {
        let calls = json!([{"index":0,"id":"call_1","function":{"name":"one"}},
                           {"index":1,"function":{"name":"two"}},
                           {"index":2,"id":"call_1","function":{"name":"three"}}]);
        let (items, _, _) = decode(vec![tool_delta(calls), end("tool_calls")]);
        let ids: BTreeSet<_> = items.iter().map(|item| item.call().unwrap().id()).collect();
        assert_eq!(ids.len(), 3);
        assert_eq!(items[0].call().unwrap().id(), "call_1");
        let derived_for = |request: Value, response: Option<&str>, arguments: &str| {
            let mut chunk = json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"function":{"name":"x","arguments":arguments}}]}}]});
            if let Some(response) = response {
                chunk["id"] = json!(response);
            }
            let mut decoder = decoder();
            decoder.request = skyhook_media::BlobDigest::of(request.to_string().as_bytes());
            let mut events = Vec::new();
            for frame in [event(chunk), end("tool_calls"), done()] {
                events.extend(decoder.decode(&frame).unwrap());
            }
            let reduced = crate::provider::codec::common::tests::reduce(events);
            reduced.items()[0].call().unwrap().id().to_owned()
        };
        let derived = |response, arguments| derived_for(json!({"turn":1}), response, arguments);
        let id = derived(Some("chatcmpl-x.y:z"), "{}");
        assert!(id.starts_with("call_") && id.ends_with("_0"), "{id}");
        assert!(
            id.chars().all(crate::tool::catalog::is_tool_name_char),
            "{id}"
        );
        assert_eq!(id, derived(Some("chatcmpl-x.y:z"), "{}"));
        assert_ne!(
            derived(Some("chatcmpl-9"), "{}"),
            derived(Some("chatcmpl-10"), "{}")
        );
        assert_eq!(derived(None, "{}"), derived(None, "{}"));
        assert_ne!(derived(None, "{}"), derived(None, "{\"a\":1}"));
        for response in [None, Some("constant")] {
            assert_ne!(
                derived_for(json!({"turn":1}), response, "{}"),
                derived_for(json!({"turn":2}), response, "{}")
            );
        }
    }

    /// Every split, including empty fragments and a nested object, reconstructs
    /// the same call with or without repeated headers, indices or frame breaks.
    #[test]
    fn argument_fragments_are_independent_of_packet_boundaries() {
        let input = json!({"key":{"雪":1}});
        let raw = input.to_string();
        for split in (0..=raw.len()).filter(|&i| raw.is_char_boundary(i)) {
            let (left, right) = raw.split_at(split);
            for index in [None, Some(u64::MAX)] {
                let first =
                    json!({"index":index,"id":"a","function":{"name":"run","arguments":left}});
                for second in [
                    json!({"index":index,"function":{"arguments":right}}),
                    json!({"index":index,"id":"a","function":{"name":"run","arguments":right}}),
                ] {
                    let together = vec![tool_delta(json!([first, second]))];
                    let mut apart = vec![tool_delta(json!([first]))];
                    apart.extend(noop_packets().into_iter().map(event));
                    apart.push(tool_delta(json!([second])));
                    for mut frames in [together, apart] {
                        frames.push(tool_delta(
                            json!([{"id":"b","function":{"name":"run","arguments":"{}"}}]),
                        ));
                        frames.push(end("tool_calls"));
                        frames.push(event(phantom_usage_chunk()));
                        let (items, usage, outcome) = decode(frames);
                        assert_eq!((usage, outcome), (USAGE, Outcome::ToolUse));
                        assert_eq!(
                            contents(&items),
                            [tool("a", "run", input.clone()), tool("b", "run", json!({}))],
                            "{first} {second}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn anonymous_fragments_continue_until_a_new_call_is_identifiable() {
        let named = |arguments: &str| json!({"function":{"name":"same","arguments":arguments}});
        let late = json!({"id":"late","function":{"name":"same"}});
        let other = json!({"function":{"name":"other"}});
        for (first, second, whole) in [
            (named("{"), named("}"), json!([named("{}")])),
            (
                named(r#"{"a":1}"#),
                named(r#"{"b":2}"#),
                json!([named(r#"{"a":1}"#), named(r#"{"b":2}"#)]),
            ),
            (named("{}"), named("{}"), json!([named("{}"), named("{}")])),
            (named(""), other.clone(), json!([named(""), other])),
            (named(""), late.clone(), json!([late])),
            (named("{}"), late.clone(), json!([named("{}"), late])),
        ] {
            // Whole messages are positional, so they also give us the expected
            // derived IDs, independent of the stream's header inference.
            let expected = decode(vec![
                event(json!({"choices":[{"index":0,"message":{"tool_calls":whole}}]})),
                end("tool_calls"),
            ]);
            for mut frames in [
                vec![tool_delta(json!([first, second]))],
                vec![tool_delta(json!([first])), tool_delta(json!([second]))],
            ] {
                frames.push(end("tool_calls"));
                assert_eq!(decode(frames), expected, "{first} {second}");
            }
        }
    }

    #[test]
    fn interleaved_tools_keep_first_seen_order_and_split_headers() {
        for id_at in 0..3 {
            let name = json!({"index":2,"function":{"name":"go"}});
            let mut parts = [
                name.clone(),
                name,
                json!({"index":2,"function":{"arguments":"{}"}}),
            ];
            parts[id_at]["id"] = json!("call-b");
            let frames = vec![
                tool_delta(json!([
                    {"index":7,"id":"call-","function":{"name":"fir","arguments":"{\"a\":"}},
                    parts[0]
                ])),
                delta(json!({"content":"working"})),
                tool_delta(json!([
                    parts[1], parts[2],
                    {"index":7,"id":"a","function":{"name":"st","arguments":"1}"}}
                ])),
                end("tool_calls"),
                done(),
            ];
            let reduced = reduced_as(ReasoningFormat::Text, frames);
            assert_eq!(reduced.completion.outcome(), Outcome::ToolUse);
            assert_eq!(reduced.streamed(ItemKind::ToolCall), [r#"{"a":1}"#, "{}"]);
            assert_eq!(
                contents(reduced.items()),
                [
                    tool("call-a", "first", json!({"a":1})),
                    tool("call-b", "gogo", json!({})),
                    text("working"),
                ],
                "{parts:?}"
            );
        }
    }
}
