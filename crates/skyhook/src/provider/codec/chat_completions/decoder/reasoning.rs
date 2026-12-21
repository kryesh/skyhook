//! Native reasoning objects: thinking blocks and reasoning details, kept whole
//! for replay beside the text they carry.
use super::super::{ReasoningFormat, wire};
use super::{Block, Decoder, NativeShape, Source};
use crate::provider::codec::common::{self, replay};
use serde_json::{Map, Value, json};
use skyhook_display::provider::protocol::{Binding, ItemKind, Replay, ReplayFormat, ResponseEvent};
use std::borrow::Cow;

/// Plain text streams until the first readable native object. Native fragments
/// may then repeat that stream before adding to it, regardless of where the
/// answer began. The cursor advances only over the plain blocks.
#[derive(Clone, Copy)]
pub(super) enum Reasoning {
    Plain,
    Restating {
        native: usize,
        block: usize,
        offset: usize,
    },
    Continued {
        plain: usize,
        native: usize,
    },
    Native,
}

impl Reasoning {
    pub(super) fn plain(self, delta: &wire::Delta) -> Option<Cow<'_, str>> {
        match self {
            Self::Plain => delta.reasoning_text(),
            _ => None,
        }
    }

    /// A new object of the same kind can carry the next part of a restatement.
    /// Otherwise leave the cursor with the object still receiving its fragments.
    fn fragment<'a>(
        &mut self,
        blocks: &'a mut [Block],
        id: usize,
        new: &'a str,
    ) -> (usize, &'a str) {
        let (start, offset, interleaved) = match *self {
            Self::Plain => (0, 0, None),
            Self::Restating {
                native,
                block,
                offset,
            } => {
                let prior = (native != id).then(|| blocks[native].native().unwrap().shape);
                (block, offset, prior)
            }
            Self::Continued { plain, native } if native == id => return (plain, new),
            Self::Continued { .. } | Self::Native => return (id, new),
        };
        let (before, [Block::Native(current), ..]) = blocks.split_at_mut(id) else {
            unreachable!()
        };
        let full = current.shape.text(&current.object);
        if let Some(prior) = interleaved
            && (full.len() != new.len() || prior.detail_kind() != current.shape.detail_kind())
        {
            return (id, new);
        }
        let matched = self.match_plain(before, start, offset, new);
        if interleaved.is_some() && matched.is_none() {
            return (id, new);
        }
        // A provider can repeat just the latest plain item. Retry from the object's
        // start since earlier fragments may have matched both candidates.
        if let Some((item, rest)) = matched.or_else(|| {
            let latest = before
                .iter()
                .rposition(|block| matches!(block, Block::Reasoning(_)))?;
            self.match_plain(before, latest, 0, full)
        }) {
            current.repeated = full.len() - rest.len();
            return (item, rest);
        }
        *self = Self::Native;
        current.repeated = 0;
        (id, full)
    }

    fn match_plain<'a>(
        &mut self,
        before: &[Block],
        start: usize,
        mut offset: usize,
        mut new: &'a str,
    ) -> Option<(usize, &'a str)> {
        let native = before.len();
        let mut last = None;
        for (block, prior) in before.iter().enumerate().skip(start) {
            let Block::Reasoning(plain) = prior else {
                continue;
            };
            let remaining = &plain[offset..];
            if let Some(rest) = new.strip_prefix(remaining) {
                new = rest;
                offset = 0;
                last = Some(block);
            } else if remaining.starts_with(new) {
                *self = Self::Restating {
                    native,
                    block,
                    offset: offset + new.len(),
                };
                return Some((native, ""));
            } else {
                return None;
            }
        }
        let plain = last?;
        *self = Self::Continued { plain, native };
        Some((plain, new))
    }
}

/// A native object retained whole for replay, including any prefix already
/// shown as plain reasoning.
pub(super) struct Native {
    object: Map<String, Value>,
    shape: NativeShape,
    /// Bytes of text already shown as plain reasoning.
    repeated: usize,
}

impl Native {
    pub(super) fn text(&self) -> &str {
        self.shape.text(&self.object)
    }

    fn visible(&self) -> &str {
        &self.text()[self.repeated..]
    }

    fn replay(&self, items: &ReasoningItems<'_>) -> Replay {
        let signed = match self.shape {
            NativeShape::Thinking { signed, .. } | NativeShape::Redacted { signed } => signed,
            NativeShape::Detail { .. } => items.details_signed,
        };
        replay(
            items.decoder.format.replay(),
            &items.decoder.model,
            &items.decoder.scope,
            Value::Object(self.object.clone()),
            if signed {
                Binding::Conversation
            } else {
                Binding::Free
            },
        )
    }
}

impl Block {
    fn native(&self) -> Option<&Native> {
        match self {
            Self::Native(native) => Some(native),
            _ => None,
        }
    }
}

impl Decoder {
    /// A whole message can repeat the native sequence and add more objects.
    /// As for plain text, keep the stream if the snapshot disagrees.
    pub(super) fn unstreamed_native(&self, message: wire::Delta, missing: &mut wire::Delta) {
        match self.format {
            ReasoningFormat::ThinkingBlocks => {
                missing.thinking_blocks = self.native_suffix(message.thinking_blocks);
            }
            ReasoningFormat::Details => {
                missing.reasoning_details = self.native_suffix(message.reasoning_details);
            }
            ReasoningFormat::Text => {}
        }
    }

    fn native_suffix<T>(&self, objects: Vec<wire::Native<T>>) -> Vec<wire::Native<T>> {
        let mut objects = objects.into_iter();
        for native in self.blocks.iter().filter_map(Block::native) {
            if objects.next().is_none_or(|next| next.raw != native.object) {
                return Vec::new();
            }
        }
        objects.collect()
    }

    /// A `thinking_blocks` entry. Thinking fragments continue the block
    /// receiving output, and a completing entry completes the latest open block
    /// whatever output came since; redacted thinking stands alone. A completing
    /// entry re-sends either the block's text so far (a snapshot, of which only
    /// the unstreamed part is new) or an empty marker; any other text it carries
    /// is a fragment.
    pub(super) fn thinking_block(
        &mut self,
        source: Source,
        block: &wire::Native<wire::ThinkingBlock>,
        events: &mut Vec<ResponseEvent>,
    ) {
        let signed = block.view.is_signed();
        let open = |block: &Block| match block.native().map(|native| native.shape) {
            Some(NativeShape::Thinking { complete, .. }) => !complete,
            _ => false,
        };
        let complete = block.view.completes();
        let (open, shape) = match block.view {
            wire::ThinkingBlock::Other => return,
            wire::ThinkingBlock::Thinking { .. } => {
                let id = if source == Source::Message {
                    None
                } else if complete {
                    self.blocks.iter().rposition(open)
                } else {
                    self.blocks
                        .len()
                        .checked_sub(1)
                        .filter(|id| open(&self.blocks[*id]))
                };
                (id, NativeShape::Thinking { complete, signed })
            }
            wire::ThinkingBlock::Redacted { .. } => (None, NativeShape::Redacted { signed }),
        };
        let fragment = block.view.text().unwrap_or("");
        if open.is_none() && fragment.is_empty() && !complete {
            return;
        }
        let id = open.unwrap_or_else(|| self.open_native(shape));
        let Block::Native(current) = &mut self.blocks[id] else {
            unreachable!()
        };
        let new = if complete {
            fragment.trim_prefix(current.text())
        } else {
            fragment
        };
        current.shape = shape;
        self.native_fragment(id, new, &block.raw, events);
    }

    /// A `reasoning_details` entry, continuing an unsealed detail it fits. Its text
    /// continues the latest detail at its index among the native objects receiving
    /// output; a signature alone seals the latest it fits, whatever output came
    /// since. Every entry is replayed, even an empty one.
    pub(super) fn detail(
        &mut self,
        source: Source,
        detail: &wire::Native<wire::Detail>,
        events: &mut Vec<ResponseEvent>,
    ) {
        let view = &detail.view;
        let fits = |native: &Native| match native.shape {
            NativeShape::Detail {
                index,
                kind,
                signed: false,
            } => view.continues(index, kind, native.object.get("id").and_then(Value::as_str)),
            _ => false,
        };
        let open = if source == Source::Message {
            None
        } else if view.signed && view.text.as_deref().is_none_or(str::is_empty) {
            self.blocks
                .iter()
                .rposition(|block| block.native().is_some_and(fits))
        } else {
            self.blocks
                .iter()
                .enumerate()
                .rev()
                .map_while(|(id, block)| Some((id, block.native()?)))
                .find(|(_, native)| match native.shape {
                    NativeShape::Detail { index, .. } => {
                        view.index.is_none() || index == view.index
                    }
                    _ => false,
                })
                .filter(|(_, native)| fits(native))
                .map(|(id, _)| id)
        };
        let id = open.unwrap_or_else(|| {
            self.open_native(NativeShape::Detail {
                index: view.index,
                kind: view.kind,
                signed: false,
            })
        });
        let Block::Native(Native {
            shape: NativeShape::Detail { signed, .. },
            ..
        }) = &mut self.blocks[id]
        else {
            unreachable!()
        };
        *signed |= view.signed;
        let new = view.text.as_deref().unwrap_or("");
        self.native_fragment(id, new, &detail.raw, events);
    }

    fn open_native(&mut self, shape: NativeShape) -> usize {
        let id = self.blocks.len();
        self.blocks.push(Block::Native(Native {
            repeated: 0,
            object: Map::new(),
            shape,
        }));
        id
    }

    /// Merge a fragment's fields into its native object (later values win),
    /// except for the text so far: a text fragment extends it by `new`, and a
    /// fragment without text leaves it as it is.
    fn native_fragment(
        &mut self,
        id: usize,
        new: &str,
        raw: &Map<String, Value>,
        events: &mut Vec<ResponseEvent>,
    ) {
        let Block::Native(Native { object, shape, .. }) = &mut self.blocks[id] else {
            unreachable!()
        };
        for (name, value) in raw {
            match object.get_mut(name) {
                Some(Value::String(text)) if Some(name.as_str()) == shape.text_field() => {
                    if value.is_string() {
                        text.push_str(new);
                    }
                }
                _ => {
                    object.insert(name.clone(), value.clone());
                }
            }
        }
        if !new.is_empty() {
            let (item, delta) = self.reasoning.fragment(&mut self.blocks, id, new);
            if !delta.is_empty() {
                events.push(common::delta(item, ItemKind::Reasoning, delta));
            }
        }
    }

    pub(super) fn reasoning_items(&self) -> ReasoningItems<'_> {
        // A continuation can replay with the plain item only if it doesn't
        // jump ahead of another native object.
        let attached = match self.reasoning {
            Reasoning::Continued { plain, native } => self.blocks[plain + 1..native]
                .iter()
                .all(|block| block.native().is_none())
                .then_some(native),
            _ => None,
        };
        // Details replay as one sequence, so one signed detail binds them all.
        let details_signed = self
            .blocks
            .iter()
            .filter_map(Block::native)
            .any(|native| matches!(native.shape, NativeShape::Detail { signed: true, .. }));
        ReasoningItems {
            decoder: self,
            attached,
            details_signed,
        }
    }
}

pub(super) struct ReasoningItems<'a> {
    decoder: &'a Decoder,
    attached: Option<usize>,
    details_signed: bool,
}

impl ReasoningItems<'_> {
    /// Project the same text and identity as the deltas. Only native objects
    /// replay once any has readable text; unmatched plain text stays local.
    pub(super) fn item(&self, index: usize) -> Option<(String, Option<Replay>)> {
        let decoder = self.decoder;
        match &decoder.blocks[index] {
            Block::Reasoning(text) => {
                let mut text = text.clone();
                let replay = match decoder.reasoning {
                    Reasoning::Plain => Some(replay(
                        ReplayFormat::ChatText,
                        &decoder.model,
                        &decoder.scope,
                        json!({"text": text}),
                        Binding::Free,
                    )),
                    Reasoning::Continued { plain, native } if plain == index => {
                        let object = decoder.blocks[native].native().unwrap();
                        text.push_str(object.visible());
                        (self.attached == Some(native)).then(|| object.replay(self))
                    }
                    _ => None,
                };
                Some((text, replay))
            }
            Block::Native(_) if self.attached == Some(index) => None,
            Block::Native(object) => {
                let text = match decoder.reasoning {
                    Reasoning::Continued { native, .. } if native == index => "",
                    _ => object.visible(),
                };
                Some((text.to_owned(), Some(object.replay(self))))
            }
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::ReasoningFormat;
    use super::super::tests::*;
    use crate::provider::codec::common::tests::Reduced;
    use serde_json::{Value, json};
    use skyhook_display::provider::protocol::{AssistantItem, Binding, ItemKind, Outcome};

    /// The payload and binding of each reasoning item, all of `format`.
    fn native_replays(reduced: &Reduced, format: ReasoningFormat) -> Vec<(Value, Binding)> {
        reduced
            .items()
            .iter()
            .filter_map(AssistantItem::replay)
            .map(|replay| {
                assert_eq!(replay.provenance.format, format.replay());
                (replay.payload.clone(), replay.binding)
            })
            .collect()
    }

    #[test]
    fn thinking_blocks_and_vendor_fields_decode() {
        let chunk = |delta: Value| {
            event(json!({"id":"chatcmpl-1","created":1,"model":"model-a",
                "object":"chat.completion.chunk","choices":[{"index":0,"delta":delta}],
                "provider_specific_fields":{}}))
        };
        let frames = vec![
            chunk(
                json!({"reasoning_content":"","thinking_blocks":[{"type":"thinking","thinking":""}],
                "provider_specific_fields":{"reasoningContent":{"text":""}},"content":"","role":"assistant"}),
            ),
            chunk(
                json!({"reasoning_content":"Compare.","thinking_blocks":[{"type":"thinking","thinking":"Compare."}],
                "provider_specific_fields":{"reasoningContent":{"text":"Compare."}},"content":""}),
            ),
            chunk(
                json!({"reasoning_content":"","thinking_blocks":[{"type":"thinking","signature":"sig","thinking":""}],
                "provider_specific_fields":{"reasoningContent":{"signature":"sig"}},"content":""}),
            ),
            chunk(json!({"content":"399 is larger."})),
            chunk(
                json!({"content":"","tool_calls":[{"id":"tooluse_1","function":{"arguments":"","name":"run"},"type":"function","index":0}]}),
            ),
            chunk(
                json!({"content":"","tool_calls":[{"function":{"arguments":""},"type":"function","index":0}]}),
            ),
            chunk(
                json!({"content":"","tool_calls":[{"function":{"arguments":"{\"cmd\": \"ls\"}"},"type":"function","index":0}]}),
            ),
            chunk(
                json!({"content":"","tool_calls":[{"id":"tooluse_2","function":{"arguments":"","name":"list_jobs"},"type":"function","index":1}]}),
            ),
            chunk(
                json!({"content":"","tool_calls":[{"function":{"arguments":"{}"},"type":"function","index":1}]}),
            ),
            event(
                json!({"choices":[{"finish_reason":"tool_calls","index":0,"delta":{}}],"provider_specific_fields":{}}),
            ),
            event(
                json!({"choices":[{"index":0,"delta":{}}],"usage":{"completion_tokens":84,"prompt_tokens":447,
                "total_tokens":531,"completion_tokens_details":{"reasoning_tokens":0,"text_tokens":84},
                "prompt_tokens_details":{"cached_tokens":0,"text_tokens":447,"cache_creation_tokens":0},
                "cache_creation_input_tokens":0,"cache_read_input_tokens":0}}),
            ),
            done(),
        ];
        let (items, usage, outcome) = decode(frames.clone());
        assert_eq!(outcome, Outcome::ToolUse);
        assert_eq!(
            (usage.input_tokens.unwrap(), usage.output_tokens.unwrap()),
            (447, 84)
        );
        let expected = [
            reasoning("Compare."),
            text("399 is larger."),
            tool("tooluse_1", "run", json!({"cmd":"ls"})),
            tool("tooluse_2", "list_jobs", json!({})),
        ];
        assert_eq!(contents(&items), expected);
        let text_replay = items[0].replay().unwrap();
        assert_eq!(
            text_replay.provenance.format,
            ReasoningFormat::Text.replay()
        );
        assert_eq!(text_replay.payload, json!({"text":"Compare."}));
        // A dialect replaying thinking blocks keeps each signed block whole and
        // binds it to the conversation. An empty completing marker keeps the
        // text streamed before it. An unknown or malformed entry leaves the
        // open block as it is.
        let frames: Vec<_> = frames
            .into_iter()
            .take(3)
            .chain([
                chunk(json!({"thinking_blocks":[{"type":"thinking","thinking":"Again"}]})),
                chunk(json!({"thinking_blocks":[{"type":"future_block","thinking":"x"},
                    {"type":"redacted_thinking","thinking":"y"},{"type":"thinking","thinking":"!"}]})),
                chunk(
                    json!({"thinking_blocks":[{"type":"thinking","thinking":"","signature":"sig2"}]}),
                ),
                chunk(json!({"thinking_blocks":[{"type":"redacted_thinking","data":"opaque"}]})),
                chunk(json!({"content":"399 is larger."})),
                end("stop"),
            ])
            .collect();
        let reduced = reduced_as(ReasoningFormat::ThinkingBlocks, frames);
        assert_eq!(
            contents(reduced.items()),
            [
                reasoning("Compare."),
                reasoning("Again!"),
                reasoning(""),
                text("399 is larger."),
            ]
        );
        assert_eq!(
            native_replays(&reduced, ReasoningFormat::ThinkingBlocks),
            [
                (
                    json!({"type":"thinking","thinking":"Compare.","signature":"sig"}),
                    Binding::Conversation
                ),
                (
                    json!({"type":"thinking","thinking":"Again!","signature":"sig2"}),
                    Binding::Conversation
                ),
                (
                    json!({"type":"redacted_thinking","data":"opaque"}),
                    Binding::Conversation
                ),
            ]
        );
    }

    #[test]
    fn a_signature_entry_resending_the_block_text_adds_none() {
        // Each thinking delta carries its fragment, and the signature delta
        // re-sends the block's text so far.
        let thinking = |text: &str| {
            delta(
                json!({"reasoning_content":text,"thinking_blocks":[{"type":"thinking","thinking":text}]}),
            )
        };
        let signed = |text: &str, signature: &str| {
            delta(json!({"reasoning_content":"",
                "thinking_blocks":[{"type":"thinking","thinking":text,"signature":signature}]}))
        };
        let frames = vec![
            // A block without thinking deltas: its signature arrives with empty text.
            signed("", "sig1"),
            thinking("Weigh "),
            thinking("both."),
            signed("Weigh both.", "sig2"),
            delta(json!({"thinking_blocks":[{"type":"redacted_thinking","data":"opaque"}]})),
            delta(json!({"content":"399."})),
            end("stop"),
        ];
        let reduced = reduced_as(ReasoningFormat::ThinkingBlocks, frames.clone());
        assert_eq!(reduced.streamed(ItemKind::Reasoning), ["Weigh both."]);
        assert_eq!(
            contents(reduced.items()),
            [
                reasoning(""),
                reasoning("Weigh both."),
                reasoning(""),
                text("399."),
            ]
        );
        let block = |text: &str, signature: &str| json!({"type":"thinking","thinking":text,"signature":signature});
        let bound = Binding::Conversation;
        assert_eq!(
            native_replays(&reduced, ReasoningFormat::ThinkingBlocks),
            [
                (block("", "sig1"), bound),
                (block("Weigh both.", "sig2"), bound),
                (json!({"type":"redacted_thinking","data":"opaque"}), bound),
            ]
        );
        // Where the blocks are not replayed, the snapshot adds no text either.
        let (items, _, _) = self::decode(frames);
        assert_eq!(contents(&items), [reasoning("Weigh both."), text("399.")]);
    }

    #[test]
    fn native_restatements_continue_the_plain_item_across_fragments_and_answer_text() {
        for (format, field, text_field, base) in [
            (
                ReasoningFormat::Details,
                "reasoning_details",
                "text",
                json!({"type":"reasoning.text","index":0}),
            ),
            (
                ReasoningFormat::ThinkingBlocks,
                "thinking_blocks",
                "thinking",
                json!({"type":"thinking"}),
            ),
        ] {
            let entry = |text: Value, signature: Value| {
                let mut entry = base.clone();
                entry[text_field] = text;
                entry["signature"] = signature;
                entry
            };
            let fragment =
                |text: Value, signature: Value| delta(json!({ field: [entry(text, signature)] }));
            let signed = entry(json!("Weigh both."), json!("sig"));
            for frames in [
                vec![
                    // The first fragment already extends the plain prefix.
                    delta(json!({"reasoning":"Wei"})),
                    fragment(json!("Weigh "), Value::Null),
                    fragment(Value::Null, Value::Null),
                    fragment(json!("both."), Value::Null),
                    fragment(Value::Null, json!("sig")),
                    delta(json!({"content":"399."})),
                    end("stop"),
                ],
                vec![
                    // The repeated prefix spans fragments, including one without text.
                    delta(json!({"reasoning":"Weigh "})),
                    fragment(json!("Wei"), Value::Null),
                    fragment(Value::Null, Value::Null),
                    fragment(json!("gh bo"), Value::Null),
                    fragment(json!("th."), Value::Null),
                    fragment(Value::Null, json!("sig")),
                    delta(json!({"content":"399."})),
                    end("stop"),
                ],
                vec![
                    delta(json!({"reasoning_content":"Weigh both."})),
                    delta(json!({"content":"399."})),
                    event(json!({"choices":[{"finish_reason":"stop", "message":{
                        "reasoning":"Weigh both.", field: [signed], "content":"399."
                    }}]})),
                ],
            ] {
                let reduced = reduced_as(format, frames);
                assert_eq!(reduced.streamed(ItemKind::Reasoning), ["Weigh both."]);
                assert_eq!(reduced.streamed(ItemKind::Text), ["399."]);
                assert_eq!(
                    contents(reduced.items()),
                    [reasoning("Weigh both."), text("399.")]
                );
                for (live, item) in reduced.blocks.iter().zip(reduced.items()) {
                    assert_eq!(&live.block.item, item.id());
                }
                assert_eq!(
                    native_replays(&reduced, format),
                    [(signed.clone(), Binding::Conversation)]
                );
            }
        }
    }

    #[test]
    fn native_text_can_continue_the_whole_plain_stream_or_just_the_latest_item() {
        for (first, prefix, rest) in [
            ("First.", "First.", "Second."),
            ("First.", "Second.", ""),
            ("Second option.", "Sec", "ond."),
        ] {
            let detail = |text: &str| json!({"type":"reasoning.text","text":text});
            let signed =
                |text: &str| json!({"type":"reasoning.text","text":text,"signature":"sig"});
            let reduced = reduced_as(
                ReasoningFormat::Details,
                vec![
                    delta(json!({"reasoning":first})),
                    delta(json!({"content":"Answer."})),
                    delta(json!({"reasoning":"Second."})),
                    delta(json!({"content":"Checking."})),
                    tool_delta(
                        json!([{"index":0,"id":"c1","function":{"name":"run","arguments":"{}"}}]),
                    ),
                    delta(json!({"reasoning_details":[detail(prefix)]})),
                    delta(json!({"reasoning_details":[detail(rest)]})),
                    delta(json!({"reasoning_details":[signed(" More.")]})),
                    end("tool_calls"),
                ],
            );
            assert_eq!(
                reduced.streamed(ItemKind::Reasoning),
                [first, "Second. More."]
            );
            assert_eq!(
                contents(reduced.items()),
                [
                    reasoning(first),
                    text("Answer."),
                    reasoning("Second. More."),
                    text("Checking."),
                    tool("c1", "run", json!({})),
                ]
            );
            assert_eq!(&reduced.blocks[2].block.item, reduced.items()[2].id());
            assert_eq!(
                native_replays(&reduced, ReasoningFormat::Details),
                [(
                    signed(&format!("{prefix}{rest} More.")),
                    Binding::Conversation
                )]
            );
        }
    }

    /// A native object repeated by the final message is kept once, and one the
    /// message alone carries is kept; redacted thinking has no readable text,
    /// whatever its other keys say.
    #[test]
    fn native_objects_repeated_by_the_final_message_are_kept_once() {
        let redacted =
            json!({"type":"redacted_thinking","data":"opaque","thinking":"not-display-text"});
        let message = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop",
            "message":{"content":"answer","thinking_blocks":[redacted]}}]});
        let streamed = delta(json!({ "thinking_blocks": [redacted] }));
        for frames in [
            vec![
                streamed.clone(),
                delta(json!({"content":"answer"})),
                end("stop"),
            ],
            vec![streamed, event(message.clone())],
            vec![event(message)],
        ] {
            let reduced = reduced_as(ReasoningFormat::ThinkingBlocks, frames);
            assert!(reduced.streamed(ItemKind::Reasoning).is_empty());
            assert_eq!(contents(reduced.items()), [reasoning(""), text("answer")]);
            assert_eq!(
                native_replays(&reduced, ReasoningFormat::ThinkingBlocks),
                [(redacted.clone(), Binding::Conversation)]
            );
        }
    }

    /// Native fields carrying nothing, or outside the replayed one, leave the plain
    /// reasoning text as it streamed.
    #[test]
    fn native_fields_outside_the_replayed_one_add_no_text() {
        for replay in [ReasoningFormat::ThinkingBlocks, ReasoningFormat::Details] {
            let reduced = reduced_as(
                replay,
                vec![
                    delta(
                        json!({"reasoning_content":"Weigh.","thinking_blocks":[],"reasoning_details":[]}),
                    ),
                    delta(json!({"content":"answer"})),
                    end("stop"),
                ],
            );
            assert_eq!(
                contents(reduced.items()),
                [reasoning("Weigh."), text("answer")]
            );
        }
        for replay in [ReasoningFormat::Text, ReasoningFormat::Details] {
            let reduced = reduced_as(
                replay,
                vec![
                    delta(json!({"reasoning_content":"Weigh."})),
                    event(
                        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop",
                        "message":{"content":"answer","reasoning_content":"Weigh.",
                        "thinking_blocks":[{"type":"thinking","thinking":"Weigh."}]}}]}),
                    ),
                ],
            );
            assert_eq!(
                contents(reduced.items()),
                [reasoning("Weigh."), text("answer")]
            );
        }
    }

    #[test]
    fn reasoning_details_accumulate_by_index_and_bind_as_one_sequence() {
        let frames = vec![
            delta(json!({"reasoning":"Weigh ","reasoning_details":[
                {"type":"reasoning.text","text":"Weigh ","format":"anthropic-claude-v1","index":0}]})),
            delta(json!({"reasoning":"both.","reasoning_details":[
                {"type":"reasoning.text","text":"both.","format":"anthropic-claude-v1","index":0}]})),
            delta(json!({"reasoning_details":[
                {"type":"reasoning.text","text":"","signature":"sig","index":0},
                {"type":"reasoning.encrypted","data":"opaque","id":"rs_1","index":1}]})),
            delta(json!({"content":"399."})),
            end("stop"),
        ];
        let reduced = reduced_as(ReasoningFormat::Details, frames.clone());
        assert_eq!(
            contents(reduced.items()),
            [reasoning("Weigh both."), reasoning(""), text("399.")]
        );
        let bound = Binding::Conversation;
        assert_eq!(
            native_replays(&reduced, ReasoningFormat::Details),
            [
                (
                    json!({"type":"reasoning.text","text":"Weigh both.","format":"anthropic-claude-v1","signature":"sig","index":0}),
                    bound
                ),
                (
                    json!({"type":"reasoning.encrypted","data":"opaque","id":"rs_1","index":1}),
                    bound
                ),
            ]
        );
        // One signed detail binds the whole sequence; an unsigned sequence
        // replays freely.
        let summary = json!({"type":"reasoning.summary","summary":"Sum","index":0});
        let encrypted = json!({"type":"reasoning.encrypted","data":"opaque","index":1});
        for (sequence, binding) in [
            (
                vec![summary.clone(), encrypted.clone()],
                Binding::Conversation,
            ),
            (vec![summary.clone()], Binding::Free),
        ] {
            let reduced = reduced_as(
                ReasoningFormat::Details,
                vec![
                    delta(json!({ "reasoning_details": sequence })),
                    delta(json!({"content":"399."})),
                    end("stop"),
                ],
            );
            let expected: Vec<_> = sequence
                .into_iter()
                .map(|detail| (detail, binding))
                .collect();
            assert_eq!(native_replays(&reduced, ReasoningFormat::Details), expected);
        }
        // Without the convention, the `reasoning` alias is the text and details are ignored.
        let (items, _, _) = self::decode(frames);
        assert_eq!(contents(&items), [reasoning("Weigh both."), text("399.")]);
        assert_eq!(
            items[0].replay().unwrap().payload,
            json!({"text":"Weigh both."})
        );
    }

    #[test]
    fn a_new_type_or_id_at_a_reused_index_starts_the_next_detail() {
        // OpenRouter's ai-sdk-provider issue-519 fixture: every entry at index 0.
        let summary = |text: &str| json!({"type":"reasoning.summary","summary":text,"format":"openai-responses-v1","index":0});
        let encrypted = |data: &str, id: &str| json!({"type":"reasoning.encrypted","data":data,"id":id,"index":0});
        let frames = vec![
            delta(json!({"role":"assistant","content":"","reasoning_details":[summary("a")]})),
            delta(json!({"reasoning_details":[summary("b")]})),
            delta(json!({"reasoning_details":[encrypted("BLOB1", "rs_1")]})),
            delta(json!({"reasoning_details":[summary("c")]})),
            delta(json!({"reasoning_details":[encrypted("BLOB2", "rs_2")]})),
            delta(json!({"content":"done"})),
            end("stop"),
        ];
        let reduced = reduced_as(ReasoningFormat::Details, frames);
        assert_eq!(
            contents(reduced.items()),
            [
                reasoning("ab"),
                reasoning(""),
                reasoning("c"),
                reasoning(""),
                text("done"),
            ]
        );
        let details = [
            summary("ab"),
            encrypted("BLOB1", "rs_1"),
            summary("c"),
            encrypted("BLOB2", "rs_2"),
        ];
        let bound = details
            .iter()
            .map(|detail| (detail.clone(), Binding::Conversation));
        assert_eq!(
            native_replays(&reduced, ReasoningFormat::Details),
            bound.collect::<Vec<_>>()
        );
        use super::super::super::{ReasoningReplay, encode, encoder::tests::*};
        let mut request = crate::provider::codec::common::tests::request("test-model");
        let turn =
            skyhook_display::provider::protocol::Message::Assistant(reduced.items().to_vec());
        (request.context).extend(crate::tests::entries([turn]));
        let router = native_dialect(ReasoningReplay::Details, "reasoning_details", replayed());
        let body = encode(&request, Default::default(), &router).unwrap();
        assert_eq!(body["messages"][1]["reasoning_details"], json!(details));
        // So does another id on a detail of the same type; an encrypted entry is
        // whole, so one without an id never continues another.
        let null_id =
            |data: &str| json!({"type":"reasoning.encrypted","data":data,"id":null,"index":0});
        for blobs in [
            [encrypted("BLOB1", "rs_1"), encrypted("BLOB2", "rs_2")],
            [null_id("BLOB1"), null_id("BLOB2")],
        ] {
            let reduced = reduced_as(
                ReasoningFormat::Details,
                vec![delta(json!({ "reasoning_details": blobs })), end("stop")],
            );
            let replays = native_replays(&reduced, ReasoningFormat::Details);
            let payloads: Vec<_> = replays.into_iter().map(|(payload, _)| payload).collect();
            assert_eq!(payloads, blobs);
        }
        // Returning to an earlier ID at a reused index starts another detail,
        // even when the earlier one is still unsigned.
        let part =
            |id: &str, text: &str| json!({"type":"reasoning.text","index":0,"id":id,"text":text});
        let parts = [part("a", "One."), part("b", "Two."), part("a", "Three.")];
        let reduced = reduced_as(
            ReasoningFormat::Details,
            vec![delta(json!({"reasoning_details":parts})), end("stop")],
        );
        assert_eq!(
            reduced.streamed(ItemKind::Reasoning),
            ["One.", "Two.", "Three."]
        );
        assert_eq!(
            native_replays(&reduced, ReasoningFormat::Details),
            parts.map(|part| (part, Binding::Free))
        );
        // An interleaved summary can match the start or the remaining suffix of
        // the plain text without continuing the text detail's restatement.
        let text = |part: &str| json!({"type":"reasoning.text","text":part,"index":0});
        let summary = |part: &str| json!({"type":"reasoning.summary","summary":part,"index":1});
        for (prefix, rest, first, last) in [
            ("a", "b", "a", "t"),
            ("Check ", "config", "config", " loaded"),
        ] {
            let plain = format!("{prefix}{rest}");
            let combined = format!("{first}{last}");
            let reduced = reduced_as(
                ReasoningFormat::Details,
                vec![
                    delta(json!({"reasoning":plain})),
                    delta(json!({"reasoning_details":[text(prefix), summary(first), text(rest)]})),
                    delta(json!({"reasoning_details":[summary(last)]})),
                    end("stop"),
                ],
            );
            assert_eq!(
                contents(reduced.items()),
                [reasoning(&plain), reasoning(&combined)]
            );
            assert_eq!(
                reduced.streamed(ItemKind::Reasoning),
                [plain.as_str(), combined.as_str()]
            );
            for (live, item) in reduced.blocks.iter().zip(reduced.items()) {
                assert_eq!(&live.block.item, item.id());
            }
            assert_eq!(
                native_replays(&reduced, ReasoningFormat::Details),
                [
                    (text(&plain), Binding::Free),
                    (summary(&combined), Binding::Free),
                ]
            );
        }
        // Readable fragments without an index continue the latest detail of their type.
        let text = |text: &str| {
            delta(json!({"reasoning_details":[{"type":"reasoning.text","text":text}]}))
        };
        let reduced = reduced_as(
            ReasoningFormat::Details,
            vec![
                text("Weigh "),
                text("both."),
                delta(json!({"reasoning_details":[{"type":"reasoning.summary","summary":"Sum"}]})),
                text("Again"),
                end("stop"),
            ],
        );
        assert_eq!(
            contents(reduced.items()),
            [
                reasoning("Weigh both."),
                reasoning("Sum"),
                reasoning("Again")
            ]
        );
    }

    /// A response's readable details take the place of its plain reasoning, which a
    /// provider may stream and then send whole as a detail. Both the live response
    /// and the completed one show it once, under the same identity.
    #[test]
    fn readable_details_take_the_place_of_plain_reasoning_per_response() {
        let signed = json!({"type":"reasoning.text","text":"Weigh both.","signature":"sig"});
        let reduced = reduced_as(
            ReasoningFormat::Details,
            vec![
                delta(json!({"reasoning":"Weigh "})),
                delta(json!({"reasoning":"both."})),
                delta(json!({"reasoning":"Weigh both.","reasoning_details":[signed]})),
                delta(json!({"reasoning":"Later."})),
                delta(json!({"content":"399."})),
                end("stop"),
            ],
        );
        assert_eq!(reduced.streamed(ItemKind::Reasoning), ["Weigh both."]);
        assert_eq!(&reduced.blocks[0].block.item, reduced.items()[0].id());
        assert_eq!(
            contents(reduced.items()),
            [reasoning("Weigh both."), text("399.")]
        );
        assert_eq!(
            native_replays(&reduced, ReasoningFormat::Details),
            [(signed, Binding::Conversation)]
        );
        // Without readable details, the plain reasoning stays beside them.
        let opaque = json!({"type":"reasoning.encrypted","data":""});
        let reduced = reduced_as(
            ReasoningFormat::Details,
            vec![
                delta(json!({"reasoning":"Weigh.","reasoning_details":[opaque]})),
                delta(json!({"content":"399."})),
                end("stop"),
            ],
        );
        assert_eq!(
            contents(reduced.items()),
            [reasoning(""), reasoning("Weigh."), text("399.")]
        );
    }

    #[test]
    fn whole_message_completes_a_streamed_opaque_prefix_with_signed_reasoning() {
        let opaque = json!({"type":"reasoning.encrypted","data":"opaque"});
        let signed = json!({"type":"reasoning.text","text":"Weigh.","signature":"sig"});
        let reduced = reduced_as(
            ReasoningFormat::Details,
            vec![
                delta(json!({"reasoning":"Weigh.","reasoning_details":[opaque]})),
                delta(json!({"content":"Answer."})),
                event(json!({"choices":[{"finish_reason":"stop", "message":{
                    "reasoning_details":[opaque, signed], "content":"Answer."
                }}]})),
            ],
        );
        assert_eq!(reduced.streamed(ItemKind::Reasoning), ["Weigh."]);
        assert_eq!(
            contents(reduced.items()),
            [reasoning(""), reasoning("Weigh."), text("Answer.")]
        );
        assert_eq!(
            native_replays(&reduced, ReasoningFormat::Details),
            [
                (opaque, Binding::Conversation),
                (signed, Binding::Conversation)
            ]
        );
    }

    #[test]
    fn a_diverging_native_prefix_keeps_both_texts_but_only_native_replay() {
        let reduced = reduced_as(
            ReasoningFormat::Details,
            vec![
                delta(json!({"reasoning":"Weigh both."})),
                delta(
                    json!({"reasoning_details":[{"type":"reasoning.summary","summary":"Weigh "}]}),
                ),
                delta(
                    json!({"reasoning_details":[{"type":"reasoning.summary","summary":"three."}]}),
                ),
                end("stop"),
            ],
        );
        assert_eq!(
            reduced.streamed(ItemKind::Reasoning),
            ["Weigh both.", "Weigh three."]
        );
        assert_eq!(
            contents(reduced.items()),
            [reasoning("Weigh both."), reasoning("Weigh three.")]
        );
        assert_eq!(
            native_replays(&reduced, ReasoningFormat::Details),
            [(
                json!({"type":"reasoning.summary","summary":"Weigh three."}),
                Binding::Free,
            )]
        );
    }

    #[test]
    fn restatement_across_objects_preserves_the_signed_sequence() {
        let details = [
            json!({"type":"reasoning.text","text":"Weigh ","index":0}),
            json!({"type":"reasoning.encrypted","data":"opaque","index":1}),
            // A whole object is not a fragment of the earlier text at this index.
            json!({"type":"reasoning.text","text":"both.","index":0,"signature":"sig"}),
            json!({"type":"reasoning.summary","summary":"More.","index":3}),
        ];
        let reduced = reduced_as(
            ReasoningFormat::Details,
            vec![
                delta(json!({"reasoning":"Weigh bo"})),
                delta(json!({"content":"399."})),
                delta(json!({"reasoning_details":[details[0], details[1]]})),
                event(json!({"choices":[{"finish_reason":"stop", "message":{
                    "reasoning_details": details, "content":"399."
                }}]})),
            ],
        );
        assert_eq!(
            reduced.streamed(ItemKind::Reasoning),
            ["Weigh both.", "More."]
        );
        assert_eq!(
            contents(reduced.items()),
            [
                reasoning("Weigh both."),
                text("399."),
                reasoning(""),
                reasoning(""),
                reasoning(""),
                reasoning("More.")
            ]
        );
        assert_eq!(&reduced.blocks[0].block.item, reduced.items()[0].id());
        assert_eq!(&reduced.blocks[2].block.item, reduced.items()[5].id());
        assert_eq!(
            native_replays(&reduced, ReasoningFormat::Details),
            details.map(|object| (object, Binding::Conversation))
        );
    }

    /// Text continues a detail only while it receives output and before its
    /// signature; a signature alone seals the latest open detail across output since.
    /// Thinking blocks complete the same way. Fragments may carry no index or reuse one.
    #[test]
    fn a_signed_detail_is_never_extended() {
        let call = |index: u64, id: &str| {
            delta(
                json!({"tool_calls":[{"index":index,"id":id,"function":{"name":"run","arguments":"{}"}}]}),
            )
        };
        let content = |text: &str| delta(json!({ "content": text }));
        for index in [Value::Null, json!(0)] {
            let detail = |text: &str, signature: Option<&str>| {
                let mut detail = json!({"type":"reasoning.text","text":text,"index":index});
                if let Some(signature) = signature {
                    detail["signature"] = json!(signature);
                }
                delta(json!({ "reasoning_details": [detail] }))
            };
            let reduced = reduced_as(
                ReasoningFormat::Details,
                vec![
                    detail("First.", None),
                    detail("", Some("s1")),
                    call(0, "c1"),
                    detail("Second.", None),
                    detail("", Some("s2")),
                    detail("Third.", None),
                    content("ok"),
                    detail("Fourth.", None),
                    content("more"),
                    detail("", Some("s4")),
                    detail("Fifth.", None),
                    call(1, "c2"),
                    detail("", Some("s5")),
                    end("stop"),
                ],
            );
            let texts: Vec<_> = native_replays(&reduced, ReasoningFormat::Details)
                .into_iter()
                .map(|(payload, _)| (payload["text"].clone(), payload.get("signature").cloned()))
                .collect();
            assert_eq!(
                texts,
                [
                    (json!("First."), Some(json!("s1"))),
                    (json!("Second."), Some(json!("s2"))),
                    (json!("Third."), None),
                    (json!("Fourth."), Some(json!("s4"))),
                    (json!("Fifth."), Some(json!("s5"))),
                ],
                "{index}"
            );
        }
        let thinking =
            |text: &str| delta(json!({"thinking_blocks":[{"type":"thinking","thinking":text}]}));
        let sealed =
            delta(json!({"thinking_blocks":[{"type":"thinking","thinking":"","signature":"sig"}]}));
        for between in [content("Hi"), call(0, "c1")] {
            let reduced = reduced_as(
                ReasoningFormat::ThinkingBlocks,
                vec![thinking("Think."), between, sealed.clone(), end("stop")],
            );
            assert_eq!(
                native_replays(&reduced, ReasoningFormat::ThinkingBlocks),
                [(
                    json!({"type":"thinking","thinking":"Think.","signature":"sig"}),
                    Binding::Conversation
                )]
            );
        }
    }
}
