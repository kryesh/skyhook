//! Dispatch a delta's output by block kind, assemble visible text, and build
//! the completed items.
use super::super::{NATIVE, ReasoningFormat, wire};
use super::{Block, Decoder, Settlement, Source};
use crate::provider::codec::common;
use skyhook_display::provider::{
    ProviderError,
    protocol::{AssistantItem, ItemKind, ResponseEvent},
};

impl Decoder {
    pub(super) fn output(
        &mut self,
        source: Source,
        delta: &wire::Delta,
        events: &mut Vec<ResponseEvent>,
    ) -> Result<(), ProviderError> {
        if delta.is_noop(self.format) {
            return Ok(());
        }
        if self.settlement != Settlement::Open {
            return Err(NATIVE.error("output received after finish_reason"));
        }
        match self.format {
            ReasoningFormat::ThinkingBlocks => {
                for block in &delta.thinking_blocks {
                    self.thinking_block(source, block, events);
                }
            }
            ReasoningFormat::Details => {
                for detail in &delta.reasoning_details {
                    self.detail(source, detail, events);
                }
            }
            ReasoningFormat::Text => {}
        }
        if let Some(text) = self.reasoning.plain(delta) {
            self.visible_delta(&text, true, events);
        }
        for text in [delta.content.as_deref(), delta.refusal.as_deref()]
            .into_iter()
            .flatten()
        {
            if !text.is_empty() {
                self.visible_delta(text, false, events);
            }
        }
        if let Some(calls) = &delta.tool_calls {
            self.tool_deltas(calls, events);
        }
        Ok(())
    }

    /// The part of a full message not already streamed. A message that
    /// repeats or extends the stream adds only what is new; one that differs
    /// (trimmed, reformatted) leaves the streamed content as it is.
    pub(super) fn unstreamed(&self, message: wire::Delta) -> wire::Delta {
        if self.blocks.is_empty() {
            return message;
        }
        let remainder = |reasoning: bool, full: &str| {
            let mut rest = full;
            for block in &self.blocks {
                match (block, reasoning) {
                    (Block::Text(text), false) | (Block::Reasoning(text), true) => {
                        rest = rest.strip_prefix(text)?;
                    }
                    _ => {}
                }
            }
            (!rest.is_empty()).then(|| rest.to_owned())
        };
        let visible = [message.content.as_deref(), message.refusal.as_deref()]
            .into_iter()
            .flatten()
            .collect::<String>();
        let mut missing = wire::Delta {
            reasoning_content: self
                .reasoning
                .plain(&message)
                .and_then(|text| remainder(true, &text)),
            content: remainder(false, &visible),
            ..Default::default()
        };
        self.unstreamed_native(message, &mut missing);
        missing
    }

    /// Continue the text or plain reasoning block that received the latest output,
    /// or open one.
    fn visible_delta(&mut self, text: &str, reasoning: bool, events: &mut Vec<ResponseEvent>) {
        let same = self.blocks.len().checked_sub(1).filter(|id| {
            matches!(
                (&self.blocks[*id], reasoning),
                (Block::Reasoning(_), true) | (Block::Text(_), false)
            )
        });
        let id = if let Some(id) = same {
            id
        } else {
            let id = self.blocks.len();
            self.blocks.push(if reasoning {
                Block::Reasoning(String::new())
            } else {
                Block::Text(String::new())
            });
            id
        };
        match &mut self.blocks[id] {
            Block::Text(full) | Block::Reasoning(full) => full.push_str(text),
            _ => unreachable!(),
        }
        let kind = if reasoning {
            ItemKind::Reasoning
        } else {
            ItemKind::Text
        };
        events.push(common::delta(id, kind, text));
    }

    /// The completed items in block order. Tool calls are dropped when the finish
    /// does not authorize them, and otherwise must be complete and well formed.
    pub(super) fn items(&self, discard_tools: bool) -> Result<Vec<AssistantItem>, ProviderError> {
        let mut ids = self.call_ids();
        let reasoning = self.reasoning_items();
        let mut items = Vec::new();
        for (index, block) in self.blocks.iter().enumerate() {
            let position = common::position(index)?;
            let id = index.to_string();
            items.push(match block {
                Block::Text(text) => AssistantItem::text(id, position, text.clone()),
                Block::Reasoning(_) | Block::Native(_) => {
                    let Some((text, replay)) = reasoning.item(index) else {
                        continue;
                    };
                    AssistantItem::reasoning(id, position, text, replay)
                }
                Block::Omitted => continue,
                Block::Tool(_) if discard_tools => continue,
                Block::Tool(tool) => {
                    AssistantItem::tool_call(id, position, self.tool_call(index, &mut ids, tool)?)
                }
            });
        }
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use serde_json::json;
    use skyhook_display::provider::protocol::{ItemKind, Outcome};

    #[test]
    fn content_refusal_reasoning_and_tools_decode_as_ordered_items() {
        for (frames, expected_outcome, expected) in [
            // A singleton choice without an index is read like choice zero.
            (
                vec![
                    event(json!({"choices":[{"delta":{"reasoning_content":"loading"}}]})),
                    end("stop"),
                ],
                Outcome::Answer,
                vec![reasoning("loading")],
            ),
            // Refusal is visible completed output.
            (
                vec![
                    delta(json!({"refusal":"I cannot "})),
                    delta(json!({"refusal":"help with that."})),
                    end("stop"),
                ],
                Outcome::Answer,
                vec![text("I cannot help with that.")],
            ),
            // Equal reasoning aliases are not duplicated, and null fields are no-ops.
            (
                vec![
                    delta(json!({"reasoning":"same","reasoning_content":"same"})),
                    delta(
                        json!({"role":null,"content":null,"reasoning":null,"function_call":null}),
                    ),
                    end("stop"),
                ],
                Outcome::Answer,
                vec![reasoning("same")],
            ),
            // Conflicting reasoning aliases prefer `reasoning_content`.
            (
                vec![
                    delta(json!({"reasoning":"alias","reasoning_content":"primary"})),
                    delta(json!({"reasoning":{}, "content":[{"type":"text","text":"answer"}]})),
                    end("stop"),
                ],
                Outcome::Answer,
                vec![reasoning("primary"), text("answer")],
            ),
            // One delta repeats an index for a header and its sequential arguments.
            (
                vec![
                    tool_delta(json!([
                        {"index":0,"id":"call-a","type":"function","function":{"name":"inspect","arguments":""}},
                        {"index":0,"function":{"arguments":"{\"path\":"}},
                        {"index":1,"id":"call-b","function":{"name":"other","arguments":"{}"}},
                        {"index":0,"function":{"arguments":"\"file\"}"}}
                    ])),
                    end("tool_calls"),
                ],
                Outcome::ToolUse,
                vec![
                    tool("call-a", "inspect", json!({"path":"file"})),
                    tool("call-b", "other", json!({})),
                ],
            ),
            // Alternating reasoning and text remain separate and ordered.
            (
                vec![
                    delta(
                        json!({"role":"assistant", "content":null, "reasoning_content":"first thought"}),
                    ),
                    delta(json!({"content":"hello "})),
                    delta(json!({"reasoning":"second thought"})),
                    delta(json!({"content":"世界"})),
                    end("stop"),
                ],
                Outcome::Answer,
                vec![
                    reasoning("first thought"),
                    text("hello "),
                    reasoning("second thought"),
                    text("世界"),
                ],
            ),
        ] {
            let (items, _, outcome) = decode(frames);
            assert_eq!(outcome, expected_outcome);
            assert_eq!(contents(&items), expected);
            for (position, item) in items.iter().enumerate() {
                assert_eq!(item.position().get(), u32::try_from(position).unwrap());
                assert_eq!(item.replay().is_some(), item.kind() == ItemKind::Reasoning);
            }
        }
    }
}
